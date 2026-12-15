"""Opt-in handoff from native training receipts into the player game gallery.

Each training job publishes exactly one small registration file. Unlike a
shared JSON catalog this has no read/modify/write race across independent
Hub and local learning jobs. Games are still played by the real native Level.
"""

from pathlib import Path

from native_training_artifacts import atomic_json, read_json_snapshot


def register_playable(save_root: Path, game_id: str, title: str, receipt: Path):
    if (not isinstance(game_id, str) or not 1 <= len(game_id) <= 40 or
            any(c not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_" for c in game_id)):
        raise ValueError("native game ID requires 1..40 ASCII letters, numbers, hyphen or underscore")
    if (not isinstance(title, str) or not title.strip() or len(title.encode("utf-8")) > 120 or
            any(ord(c) < 32 for c in title)):
        raise ValueError("native game title requires 1..120 printable characters")
    if not Path(save_root).is_dir():
        raise ValueError("native player save root must already exist")
    receipt = Path(receipt).resolve(strict=True)
    _, data = read_json_snapshot(receipt, 16 * 1024 * 1024)
    kind = data.get("kind")
    counter = ("training_step" if kind == "native_continual_champion_playable"
               else "completed_rounds")
    if (data.get("schema_version") != 1 or
            kind not in ("native_training_latest_playable",
                         "native_training_best_evaluated",
                         "native_continual_champion_playable") or
            type(data.get(counter)) is not int or data[counter] < 0):
        raise ValueError("only a completed native playable checkpoint receipt can be registered")

    # Only the game's private registration directory is mutated. Training
    # jobs never share a writable aggregate manifest or copy model weights.
    directory = Path(save_root).resolve() / "trained-models.d"
    directory.mkdir(exist_ok=True)
    path = directory / (game_id + ".json")
    value = {"schema_version": 1, "id": game_id, "title": title,
             "receipt": str(receipt)}
    if path.is_symlink():
        raise ValueError("native game registration cannot be a symbolic link")
    try:
        atomic_json(path, value, create_only=True)
    except FileExistsError:
        if path.is_symlink():
            raise ValueError("native game registration cannot be a symbolic link")
        _, previous = read_json_snapshot(path, 64 * 1024)
        if previous != value:
            raise FileExistsError(f"native game ID already registered with different content: {game_id}")
    return path
