"""Keep one local native learner process resident across session rounds."""

import argparse
from contextlib import redirect_stderr, redirect_stdout
import json
import os
from pathlib import Path
import secrets
import socketserver
import sys
import threading
import traceback

if __name__ == "__main__":
    sys.dont_write_bytecode = True
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

    # The session controller owns the write end of stdin. If it exits or
    # crashes, retire this process even while it is busy optimizing. A raw
    # descriptor read avoids holding Python's buffered stdin lock at exit.
    def _watch_session_controller():
        try:
            os.read(0, 1)
        finally:
            os._exit(1)

    threading.Thread(target=_watch_session_controller, daemon=True).start()

from train_policy_capture import clear_resident_learner, main as train_capture
from native_training_artifacts import atomic_json


def release_unused_device_memory():
    """Return unused allocator blocks between rounds while retaining learner state."""
    import torch

    if torch.cuda.is_initialized():
        torch.cuda.empty_cache()


def run_resident_capture(argv):
    train_capture(argv)
    release_unused_device_memory()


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

        failed = False
        try:
            if log_path is None:
                self.server.train_capture(argv)
            else:
                with open(log_path, "w", encoding="utf-8") as log, redirect_stdout(log), redirect_stderr(log):
                    self.server.train_capture(argv)
        except SystemExit as error:
            clear_resident_learner()
            code = error.code if type(error.code) is int else int(error.code is not None)
            failed = True
            response = code or 1, "resident learner exited during the round"
        except BaseException as error:
            clear_resident_learner()
            failed = True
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
        if failed:
            # A failed update can leave device state partially advanced or
            # the accelerator context unusable. Exit after replying so the
            # session can restore a fresh learner from its durable checkpoint.
            raise SystemExit(1)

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
    train_capture = staticmethod(run_resident_capture)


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
        atomic_json(args.ready_file, {
            "host": "127.0.0.1", "port": server.server_address[1], "token": token,
            "learner_gpus": 1,
        }, create_only=True, private=True)
        try:
            server.serve_forever(poll_interval=0.25)
        finally:
            args.ready_file.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
