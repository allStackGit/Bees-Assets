"""Keep one local native learner process resident across session rounds."""

import argparse
from contextlib import redirect_stderr, redirect_stdout
import json
import os
from pathlib import Path
import secrets
import socketserver
import sys
import traceback

from train_policy_capture import clear_resident_learner, main as train_capture


class _LearnerHandler(socketserver.StreamRequestHandler):
    def handle(self):
        # Bound the request handshake without imposing a deadline on training.
        self.connection.settimeout(30)
        try:
            raw = self.rfile.readline(1_048_577)
        except OSError:
            return
        finally:
            self.connection.settimeout(None)
        if not raw.endswith(b"\n") or len(raw) > 1_048_576:
            self._respond(2, "learner request is too large or incomplete")
            return
        try:
            request = json.loads(raw)
            if not isinstance(request, dict):
                raise ValueError("invalid resident learner request")
            argv = request["argv"]
            log_path = request.get("log_path")
            token = request.get("token")
            if (not isinstance(token, str) or not token.isascii() or
                    not secrets.compare_digest(token, self.server.session_token) or
                    not isinstance(argv, list) or
                    any(not isinstance(value, str) for value in argv) or
                    log_path is not None and not isinstance(log_path, str)):
                raise ValueError("invalid resident learner request")
        except (ValueError, TypeError, KeyError, json.JSONDecodeError) as error:
            self._respond(2, str(error))
            return

        try:
            if log_path is None:
                train_capture(argv)
            else:
                with open(log_path, "w", encoding="utf-8") as log, redirect_stdout(log), redirect_stderr(log):
                    train_capture(argv)
        except SystemExit as error:
            clear_resident_learner()
            code = error.code if type(error.code) is int else int(error.code is not None)
            response = code, "resident learner exited during the round"
        except BaseException as error:
            clear_resident_learner()
            if log_path is not None:
                try:
                    with open(log_path, "a", encoding="utf-8") as failed_log:
                        traceback.print_exc(file=failed_log)
                except OSError:
                    traceback.print_exc()
            else:
                traceback.print_exc()
            response = 1, f"{type(error).__name__}: {error}"
        else:
            response = 0, None
        self._respond(*response)

    def _respond(self, returncode, error=None):
        response = {"returncode": returncode}
        if error is not None:
            response["error"] = error[:1000]
        try:
            self.wfile.write(json.dumps(response).encode("utf-8") + b"\n")
            self.wfile.flush()
        except OSError:
            # The durable round may already have committed. A lost response
            # must not discard the successfully updated resident learner.
            pass


class _LearnerServer(socketserver.TCPServer):
    allow_reuse_address = True
    request_queue_size = 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ready-file", type=Path, required=True)
    args = parser.parse_args()
    if args.ready_file.exists():
        raise FileExistsError(f"resident learner ready file already exists: {args.ready_file}")
    token = os.environ.pop("BEES_NATIVE_LEARNER_SERVICE_TOKEN", None)
    if not isinstance(token, str) or len(token) != 64:
        raise ValueError("resident learner service has no valid session token")
    args.ready_file.parent.mkdir(parents=True, exist_ok=True)
    with _LearnerServer(("127.0.0.1", 0), _LearnerHandler) as server:
        server.session_token = token
        temporary = args.ready_file.with_name(
            args.ready_file.name + f".{os.getpid()}.pending"
        )
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
        if hasattr(os, "O_BINARY"):
            flags |= os.O_BINARY
        descriptor = os.open(temporary, flags, 0o600)
        with os.fdopen(descriptor, "w", encoding="utf-8") as stream:
            stream.write(
                json.dumps({
                    "host": "127.0.0.1", "port": server.server_address[1],
                    "token": token,
                }) + "\n"
            )
        os.replace(temporary, args.ready_file)
        try:
            server.serve_forever(poll_interval=0.25)
        finally:
            args.ready_file.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
