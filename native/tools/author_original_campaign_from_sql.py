#!/usr/bin/env python3
"""Author one complete native original campaign from a Unity save.

This composes the existing Unity-source/database scene author and native
campaign packager. It does not require a Unity runtime capture or a separate
scene bundle. The save may be read from SQL or an already extracted directory.
When the save directory lacks shared settings or level catalogs, a SQL dump
can supply those source records without replacing the user's saved fleet.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from author_original_unity_level import _campaign_default_progress

ROOT = Path(__file__).resolve().parents[2]
SCENE_AUTHOR = ROOT / "native/tools/author_original_campaign_scene.py"
CAMPAIGN_AUTHOR = ROOT / "native/tools/author_campaign.py"
COLLECTION_AUTHOR = ROOT / "native/tools/author_original_mission_collection.py"
SAVE_EXTRACTOR = ROOT / "native/tools/extract-unity-sql-save.py"
MAX_RUN_SEED = (1 << 64) - 1
MAX_NATIVE_ROUNDS = (1 << 63) - 1


def author_campaign(sql_dump: Path | None, save_directory: Path | None,
                    user_id: int | None, output: Path,
                    seed: int, title: str, complete_game: bool = False,
                    fresh_campaign: bool = False) -> None:
    if fresh_campaign and (sql_dump is None or save_directory is not None or user_id is not None):
        raise ValueError("--fresh-campaign requires --sql-dump and cannot be combined with --save-directory or --user-id")
    if sql_dump is None and save_directory is None:
        raise ValueError("provide a SQL dump, an extracted Unity save directory, or both")
    if sql_dump is not None and save_directory is None and not fresh_campaign and (user_id is None or user_id <= 0):
        raise ValueError("SQL save user ID must be positive")
    if save_directory is not None and user_id is not None:
        raise ValueError("--user-id is only used when extracting a save from SQL")
    if type(seed) is not int or seed < 0 or seed > MAX_RUN_SEED - 11:
        raise ValueError("base seed must leave room for all twelve native u64 mission seeds")
    if sql_dump is not None:
        sql_dump = sql_dump.resolve(strict=True)
        if not sql_dump.is_file():
            raise ValueError("SQL dump must be a regular file")
    if save_directory is not None:
        save_directory = save_directory.resolve(strict=True)
        if not save_directory.is_dir():
            raise ValueError("Unity save source must be a directory")
    output = Path(os.path.abspath(output))
    if output.exists() or output.is_symlink():
        raise ValueError(f"native campaign output already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(
        prefix=".bees-original-campaign-", dir=output.parent,
    ) as temporary:
        staging = Path(temporary)
        if complete_game:
            # The source manifest is derived entirely from the checked-in
            # twelve-mission catalog and the supplied save/source records.
            # The collection author consumes one staged save, authors the campaign,
            # installs Challenge, and includes the source FreePlay settings
            # in that same native game library.
            save = staging / "unity-save"
            if fresh_campaign:
                prepare_fresh_campaign_save(sql_dump, save, staging)
            elif save_directory is not None:
                shutil.copytree(save_directory, save, symlinks=True)
                if sql_dump is not None:
                    merge_source_sql(sql_dump, save, staging)
            else:
                subprocess.run([
                    sys.executable, str(SAVE_EXTRACTOR), str(sql_dump), str(save),
                    "--user-id", str(user_id),
                ], cwd=ROOT, check=True)
            manifest = staging / "source-manifest.json"
            manifest.write_text(json.dumps({
                "schema_version": 1,
                "campaign_save_directory": "unity-save",
                "source_sql_sha256": file_sha256(sql_dump),
                "stock_freeplay": {
                    "configuration": "unity-save/configuration.json",
                    "starting_settings": "unity-save/starting-settings.json",
                },
                "missions": [
                    {
                        "source_campaign_mission_id": mission_id,
                        "seed": seed + mission_id,
                        # Source campaigns have no practical mission timer.
                        "max_rounds": MAX_NATIVE_ROUNDS,
                    }
                    for mission_id in range(12)
                ],
            }, sort_keys=True) + "\n", encoding="utf-8")
            options = staging / "campaign-options.json"
            options.write_text(json.dumps({
                "schema_version": 1,
                "title": title,
                "arguments": [],
            }, sort_keys=True) + "\n", encoding="utf-8")
            package = staging / "package"
            subprocess.run([
                sys.executable, str(COLLECTION_AUTHOR),
                str(manifest), str(package),
                "--original-campaign-options", str(options),
                "--source-manifest-label",
                ("fresh campaign from checked-in Unity defaults and SQL source data" if fresh_campaign else
                 f"SQL save user {user_id}" if save_directory is None else
                 "extracted Unity save directory" +
                 (" plus shared SQL source data" if sql_dump is not None else "")) +
                "; checked-in Campaign, Challenge, and FreePlay sources",
            ], cwd=ROOT, check=True)
            os.replace(package, output)
            return

        scenes = staging / "scenes"
        runs = staging / "runs"
        scenes.mkdir()
        runs.mkdir()
        save = staging / "unity-save"
        if fresh_campaign:
            prepare_fresh_campaign_save(sql_dump, save, staging)
        elif save_directory is not None:
            shutil.copytree(save_directory, save, symlinks=True)
            if sql_dump is not None:
                merge_source_sql(sql_dump, save, staging)
        else:
            subprocess.run([
                sys.executable, str(SAVE_EXTRACTOR), str(sql_dump), str(save),
                "--user-id", str(user_id),
            ], cwd=ROOT, check=True)
        mission_runs = []
        for mission_id in range(12):
            scene = scenes / f"mission-{mission_id:02}.json"
            run = runs / f"mission-{mission_id:02}.json"
            subprocess.run([
                sys.executable, str(SCENE_AUTHOR),
                "--save-directory", str(save),
                "--mission-id", str(mission_id),
                "--seed", str(seed + mission_id), str(scene),
                "--run-output", str(run),
            ], cwd=ROOT, check=True)
            mission_runs.append(run)

        package = staging / "package"
        command = [
            sys.executable, str(CAMPAIGN_AUTHOR),
            "--original-campaign", "--title", title,
        ]
        for run in mission_runs:
            command.extend(("--mission", str(run)))
        command.append(str(package))
        subprocess.run(command, cwd=ROOT, check=True)
        # The package and destination share a filesystem. Publish only after
        # all twelve source scenes and the complete catalog validate.
        os.replace(package, output)


def merge_source_sql(sql_dump: Path, save: Path, staging: Path) -> None:
    """Fill absent source catalogs/settings from SQL without replacing a save."""
    source = staging / "shared-source"
    subprocess.run([
        sys.executable, str(SAVE_EXTRACTOR), str(sql_dump), str(source),
        "--source-only",
    ], cwd=ROOT, check=True)
    for candidate in source.glob("*.json"):
        destination = save / candidate.name
        if not destination.exists() and not destination.is_symlink():
            shutil.copyfile(candidate, destination)


def prepare_fresh_campaign_save(sql_dump: Path, save: Path, staging: Path) -> None:
    """Build the minimal save that Unity's first-campaign path creates."""
    save.mkdir()
    merge_source_sql(sql_dump, save, staging)
    (save / "user_progress.json").write_text(
        json.dumps(_campaign_default_progress(), sort_keys=True) + "\n",
        encoding="utf-8",
    )
    (save / "campaign_fleet_data.json").write_text("[]\n", encoding="utf-8")
    (save / "campaign_saved_squads_data.json").write_text("[]\n", encoding="utf-8")


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sql-dump", type=Path,
                        help="Unity database dump; alone it must contain a complete persisted save, or with --save-directory it supplies shared settings/catalogs")
    parser.add_argument("--save-directory", type=Path,
                        help="already extracted Unity save files; combine with --sql-dump to fill missing shared source data")
    parser.add_argument("--user-id", type=int,
                        help="account ID selecting one complete save from the SQL dump")
    parser.add_argument("--fresh-campaign", action="store_true",
                        help="author from Unity's first-campaign defaults and the SQL dump's source settings, without a player save")
    parser.add_argument("--output", type=Path, required=True,
                        help="new native campaign directory; existing paths are never overwritten")
    parser.add_argument("--seed", type=int, default=1985,
                        help="base deterministic mission seed (each mission adds its source ID)")
    parser.add_argument("--title", default="Original Campaign")
    parser.add_argument("--complete-game", action="store_true",
                        help="also author all original encounters and install the ten-level Challenge career from the same Unity save")
    args = parser.parse_args()
    try:
        author_campaign(args.sql_dump, args.save_directory, args.user_id, args.output,
                        args.seed, args.title, args.complete_game, args.fresh_campaign)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
    result_kind = "complete native game collection" if args.complete_game else "complete native campaign"
    print(f"Authored {result_kind}: {args.output.resolve()}")


if __name__ == "__main__":
    main()
