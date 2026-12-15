#!/usr/bin/env python3
"""Create an isolated native learner environment for a selected backend."""

import argparse
import os
from pathlib import Path
import platform
import subprocess
import sys
import venv


TORCH_INDEX = {
    "cpu": "https://download.pytorch.org/whl/cpu",
    "cuda": "https://download.pytorch.org/whl/cu121",
    "rocm": "https://download.pytorch.org/whl/rocm5.6",
}
TORCH_BUILD = {"cpu": "2.1.1+cpu", "cuda": "2.1.1+cu121", "rocm": "2.1.1+rocm5.6"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=TORCH_INDEX, required=True)
    parser.add_argument("--venv", type=Path, required=True,
                        help="new environment directory")
    parser.add_argument("--wheelhouse", type=Path,
                        help="install exclusively from this local wheel directory")
    args = parser.parse_args()
    if sys.platform not in ("linux", "win32") or platform.machine().lower() not in (
            "x86_64", "amd64"):
        parser.error("the pinned learner wheels require x86-64 Windows or Linux")
    if sys.version_info[:2] not in ((3, 10), (3, 11)):
        parser.error("use Python 3.10 or 3.11 for the pinned learner wheels")
    if args.backend == "rocm" and sys.platform != "linux":
        parser.error("the pinned ROCm learner requires Linux")
    if args.venv.exists() or args.venv.is_symlink():
        parser.error("the environment directory must not already exist")
    wheel_options = None
    if args.wheelhouse is not None:
        wheelhouse = args.wheelhouse.resolve(strict=True)
        if not wheelhouse.is_dir():
            parser.error("wheelhouse must be a directory")
        wheel_options = ["--no-index", "--find-links", str(wheelhouse)]
    root = Path(__file__).resolve().parents[2]
    dependencies = root / "Training" / "bees_native_learner_dependencies.txt"
    if not dependencies.is_file():
        parser.error("native learner dependencies are missing")
    destination = args.venv.absolute()
    venv.EnvBuilder(with_pip=True).create(destination)
    python = destination / ("Scripts/python.exe" if os.name == "nt" else "bin/python")

    def run(*arguments):
        subprocess.run([str(python), *arguments], check=True)

    # Install the selected Torch build first. The remaining dependencies do
    # not select or replace Torch, including for local wheelhouse installs.
    torch_source = wheel_options or ["--index-url", TORCH_INDEX[args.backend]]
    try:
        run("-m", "pip", "install", *torch_source, "torch==" + TORCH_BUILD[args.backend])
        run("-m", "pip", "install", *(wheel_options or []), "-r", str(dependencies))
        run("-m", "pip", "check")
        run("-c", "import sys, torch; "
            "backend = 'rocm' if torch.version.hip else "
            "'cuda' if torch.version.cuda else 'cpu'; "
            "print('Torch', torch.__version__, 'backend', backend); "
            "sys.exit(0 if backend == sys.argv[1] else 1)", args.backend)
        # Exercise the same imports used by the resident learner. Torch's
        # backend check alone cannot detect missing native runtime packages.
        # Importing does not initialize a device or perform an update.
        run("-B", "-c", """
import importlib.abc
import sys

class RejectLegacyTrainer(importlib.abc.MetaPathFinder):
    def find_spec(self, fullname, path=None, target=None):
        if fullname.split('.', 1)[0] in ('mlagents', 'mlagents_envs'):
            raise ImportError('native learner requires legacy package: ' + fullname)

sys.meta_path.insert(0, RejectLegacyTrainer())
sys.path[:0] = sys.argv[1:3]
import yaml
import train_policy_capture
import bees_native_actor
import bees_native_critic
import bees_native_poca_optimizer
import bees_native_poca_update
print('Native learner runtime imports succeeded')
""", str(root / "native" / "tools"), str(root / "Training"))
    except subprocess.CalledProcessError:
        print(f"Installation failed. The partial environment remains at {destination}",
              file=sys.stderr)
        raise
    print(f"Native learner environment: {python}")


if __name__ == "__main__":
    main()
