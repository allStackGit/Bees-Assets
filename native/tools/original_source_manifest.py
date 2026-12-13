"""Repository inputs that define the built-in original game collections."""

from __future__ import annotations

import hashlib
from pathlib import Path


CHALLENGE_AUTHORING_FILES = (
    "Scripts/Data/challenge_levels.json",
    "native/tools/author-challenge.py",
    "native/tools/author-battle.py",
    "native/tools/assemble-challenge.py",
    "native/tools/author_original_mission_collection.py",
    "native/tools/native_training_artifacts.py",
    "native/tools/original_source_manifest.py",
    "native/assets/unity-freeplay-environment.json",
    "native/assets/unity-freeplay-maps.json",
    "native/assets/unity-freeplay-hulls.json",
    "native/examples/native-queen.scene.json",
    "native/examples/native-skirmish.run.json",
)


def challenge_authoring_sha256(root: Path) -> dict[str, str]:
    """Hash the checked-in Unity Challenge and every native authoring input."""
    root = root.resolve(strict=True)
    result = {}
    for name in CHALLENGE_AUTHORING_FILES:
        path = root / name
        if (path.is_symlink() or not path.is_file() or
                not path.resolve().is_relative_to(root)):
            raise ValueError(f"Challenge authoring source is unavailable: {name}")
        digest = hashlib.sha256()
        with path.open("rb") as source:
            for block in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(block)
        result[name] = digest.hexdigest()
    return result
