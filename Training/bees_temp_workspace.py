#!/usr/bin/env python3
"""Run an ad hoc build/check in a disposable RAM-backed workspace."""

import os
import signal
import subprocess
import sys
import tempfile


def main(argv):
    if not argv:
        print("Usage: bees_temp_workspace.py COMMAND [ARG ...]", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory(prefix="bees-build-", dir="/tmp") as workspace:
        env = os.environ.copy()
        env["BEES_TEMP_WORKSPACE"] = workspace
        env["CARGO_TARGET_DIR"] = os.path.join(workspace, "cargo-target")
        env["TMPDIR"] = workspace

        child = subprocess.Popen(argv, env=env, start_new_session=True)
        received = None

        def forward(signum, _frame):
            nonlocal received
            received = signum
            try:
                os.killpg(child.pid, signum)
            except ProcessLookupError:
                pass

        signals = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
        previous = {sig: signal.signal(sig, forward) for sig in signals}
        try:
            status = child.wait()
        finally:
            if child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(child.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    child.wait()
            for sig, handler in previous.items():
                signal.signal(sig, handler)

        return 128 + received if received else (status if status >= 0 else 128 - status)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
