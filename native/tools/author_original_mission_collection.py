#!/usr/bin/env python3
"""Build authentic multi-mission native game sources from source data.

Each entry is a complete immutable Level + Stage + authored mission contract.
Reuse author_original_unity_level.py for the actual scene/gameplay authoring:
there is no second physics, weapon, AI or campaign serializer.
"""

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from author_original_unity_level import (
    _source_ship_stat_type_values, _source_ship_type_values, author,
    capture_from_index,
)
from native_release_stock import (
    CARRIER_STOCK_KEYS, stock_collision_matrix, stock_configuration, stock_starting_settings,
)
from native_training_artifacts import atomic_json, file_sha256, sync_directory
from native_campaign_catalog import load_original_campaign_catalog
from original_source_manifest import challenge_authoring_sha256


@dataclass(frozen=True)
class MissionSourceArtifacts:
    scene: Path
    scene_sha256: str
    physical_schema_version: int
    physics_matrix_sha256: str | None = None
    stage_palette_sha256: str | None = None
    bundle_sha256: str | None = None
    physics_matrix: Path | None = None
    stage_palette: Path | None = None


def load_manifest(path: Path) -> dict:
    manifest = json.loads(path.read_text(encoding="utf-8"))
    if (not isinstance(manifest, dict) or
            not {"schema_version", "missions"} <= manifest.keys() or
            set(manifest) - {"schema_version", "physics_matrix", "missions", "stock_freeplay",
                             "campaign_save_directory", "campaign_save_sql_dump", "source_sql_sha256",
                             "campaign_save_user_id"} or
            manifest["schema_version"] != 1 or
            ("physics_matrix" in manifest and
             (not isinstance(manifest["physics_matrix"], str) or
              not manifest["physics_matrix"])) or
            not isinstance(manifest["missions"], list) or
            not 1 <= len(manifest["missions"]) <= 128 or
            ("campaign_save_directory" in manifest and
             (not isinstance(manifest["campaign_save_directory"], str) or
              not manifest["campaign_save_directory"])) or
            ("campaign_save_sql_dump" in manifest and
             (not isinstance(manifest["campaign_save_sql_dump"], str) or
              not manifest["campaign_save_sql_dump"])) or
            ("campaign_save_user_id" in manifest and
             (type(manifest["campaign_save_user_id"]) is not int or
              manifest["campaign_save_user_id"] <= 0)) or
            ("source_sql_sha256" in manifest and
             (not isinstance(manifest["source_sql_sha256"], str) or
              re.fullmatch(r"[0-9a-f]{64}", manifest["source_sql_sha256"]) is None)) or
            (("campaign_save_sql_dump" in manifest) !=
             ("campaign_save_user_id" in manifest)) or
            ("campaign_save_directory" in manifest and
             "campaign_save_sql_dump" in manifest)):
        raise ValueError("Original campaign collection needs source manifest schema 1 and 1..128 missions")
    required = {"seed", "max_rounds"}
    optional = {"source", "source_capture", "source_campaign_mission_id",
                "level_contract", "hivemind_config", "ai_tactics",
                "broadphase_cell_size", "physics_workers", "navigation_workers",
                "deferred_hivemind", "stage_palette"}
    for index, mission in enumerate(manifest["missions"], start=1):
        if (not isinstance(mission, dict) or
                not required.issubset(mission) or
                set(mission) - required - optional or
                sum(field in mission for field in (
                    "source", "source_capture", "source_campaign_mission_id",
                )) != 1 or
                ("source_campaign_mission_id" in mission and
                 (type(mission["source_campaign_mission_id"]) is not int or
                  not 0 <= mission["source_campaign_mission_id"] < 12)) or
                ("stage_palette" in mission and
                 (not isinstance(mission["stage_palette"], str) or
                  not mission["stage_palette"])) or
                ("source" in mission and
                    (not isinstance(mission["source"], str) or not mission["source"])) or
                ("source_capture" in mission and
                    (not isinstance(mission["source_capture"], dict) or
                     set(mission["source_capture"]) - {
                         "index", "source_level_options_id", "sha256", "bundle_sha256",
                     } or
                     not {"index", "source_level_options_id"}.issubset(
                         mission["source_capture"]
                     ) or
                     not isinstance(mission["source_capture"]["index"], str) or
                     not mission["source_capture"]["index"] or
                     type(mission["source_capture"]["source_level_options_id"]) is not int or
                     mission["source_capture"]["source_level_options_id"] < 0 or
                     ("sha256" in mission["source_capture"] and
                      (not isinstance(mission["source_capture"]["sha256"], str) or
                       re.fullmatch(r"[0-9a-f]{64}",
                           mission["source_capture"]["sha256"]) is None)) or
                     ("bundle_sha256" in mission["source_capture"] and
                      (not isinstance(mission["source_capture"]["bundle_sha256"], str) or
                       re.fullmatch(r"[0-9a-f]{64}",
                           mission["source_capture"]["bundle_sha256"]) is None)))) or
                any(field in mission and
                    (not isinstance(mission[field], str) or not mission[field])
                    for field in ("level_contract", "hivemind_config")) or
                ("deferred_hivemind" in mission and
                 type(mission["deferred_hivemind"]) is not bool)):
            raise ValueError(f"Original mission {index} lacks a required physical source or has unknown fields")
    if "stock_freeplay" in manifest:
        stock = manifest["stock_freeplay"]
        if (not isinstance(stock, dict) or
                set(stock) != {"configuration", "starting_settings"} or
                any(not isinstance(value, str) or not value.strip() for value in stock.values())):
            raise ValueError("original stock FreePlay needs Unity configuration and starting-settings paths")
    return manifest


def source_capture_path(
    base: Path, reference: dict, indexes: dict[Path, dict],
    index_digests: dict[Path, str],
) -> MissionSourceArtifacts:
    """Resolve one content-addressed Unity export through its batch index."""
    index_path = (base / reference["index"]).resolve(strict=True)
    index = indexes.get(index_path)
    if index is None:
        if not index_path.is_file():
            raise ValueError("native physical capture index must be a file")
        index_bytes = index_path.read_bytes()
        index = json.loads(index_bytes)
        if not isinstance(index, dict):
            raise ValueError("native physical capture index must be a JSON object")
        if (index.get("schema_version") != 1 or
                index.get("kind") != "bees_native_physical_capture_index" or
                not isinstance(index.get("captures"), list)):
            raise ValueError("unsupported native physical capture index")
        indexes[index_path] = index
        index_digests[index_path] = hashlib.sha256(index_bytes).hexdigest()
    captures = index["captures"]
    source_id = reference["source_level_options_id"]
    requested_digest = reference.get("sha256")
    requested_bundle = reference.get("bundle_sha256")
    matches = [entry for entry in captures
        if isinstance(entry, dict) and
        type(entry.get("source_level_options_id")) is int and
        entry["source_level_options_id"] == source_id and
        (requested_digest is None or entry.get("sha256") == requested_digest) and
        (requested_bundle is None or entry.get("bundle_sha256") == requested_bundle)]
    if len(matches) != 1:
        raise ValueError(
            f"capture index must contain exactly one selected source mission {source_id}"
            + (f" with bundle SHA-256 {requested_bundle}" if requested_bundle is not None else
               f" with scene SHA-256 {requested_digest}" if requested_digest is not None else
               "; specify bundle_sha256 when selecting among physical variants"))
    entry = matches[0]
    name, digest = entry.get("file"), entry.get("sha256")
    if (not isinstance(name, str) or not name or Path(name).name != name or
            not name.endswith(".json") or not isinstance(digest, str) or
            re.fullmatch(r"[0-9a-f]{64}", digest) is None):
        raise ValueError(f"invalid physical capture index entry for mission {source_id}")
    source = (index_path.parent / name).resolve(strict=True)
    if not source.is_relative_to(index_path.parent.resolve(strict=True)):
        raise ValueError(f"physical capture for mission {source_id} escaped its index folder")
    raw = source.read_bytes()
    if hashlib.sha256(raw).hexdigest() != digest:
        raise ValueError(f"physical capture for mission {source_id} changed after export")
    bundle_digest = requested_bundle or entry.get("bundle_sha256")
    verified_scene, matrix, palette = capture_from_index(
        index_path, source_id, expected_bundle_sha256=bundle_digest,
    )
    if verified_scene != source:
        raise ValueError(f"selected bundle scene disagrees for mission {source_id}")
    snapshot = json.loads(raw)
    if (not isinstance(snapshot, dict) or
            type(entry.get("source_level_map_index")) is not int or
            type(snapshot.get("source_level_options_id")) is not int or
            snapshot.get("source_level_options_id") != source_id or
            type(snapshot.get("source_level_map_index")) is not int or
            snapshot.get("source_level_map_index") != entry.get("source_level_map_index") or
            snapshot.get("source_level_options_name") != entry.get("source_level_options_name")):
        raise ValueError(f"physical capture index metadata disagrees for mission {source_id}")
    return MissionSourceArtifacts(
        scene=source,
        scene_sha256=digest,
        physical_schema_version=snapshot["schema_version"],
        physics_matrix_sha256=file_sha256(matrix),
        stage_palette_sha256=file_sha256(palette),
        bundle_sha256=bundle_digest,
        physics_matrix=matrix,
        stage_palette=palette,
    )


def validate_original_campaign_sources(configuration: dict, sources: list[Path]) -> None:
    """Reject wrong or reordered original missions before native authoring work."""
    definitions = load_original_campaign_catalog()
    if len(configuration["missions"]) != len(definitions):
        raise ValueError("original CampaignMissionCatalog no longer matches the twelve-mission authoring contract")
    player_side = None
    for source, definition in zip(sources, definitions):
        mission_id, name, map_index = (
            definition["id"], definition["name"], definition["map_index"]
        )
        snapshot = json.loads(source.read_text(encoding="utf-8"))
        if isinstance(snapshot, dict) and snapshot.get("native_game_schema") == 1:
            actual_side = snapshot.get("human_side")
            if (snapshot.get("map_background") !=
                    ("pluto", "neptune", "titania", "uranus")[map_index] or
                    type(actual_side) is not int or actual_side not in (1, 2) or
                    snapshot.get("bee_side") != 3 - actual_side):
                raise ValueError(
                    f"native campaign GameScene {mission_id} is not source mission "
                    f"{name!r} on the configured player-side map"
                )
        else:
            context = snapshot.get("targeting_context") if isinstance(snapshot, dict) else None
            actual_side = context.get("user_side") if isinstance(context, dict) else None
            if (not isinstance(snapshot, dict) or
                    type(snapshot.get("source_level_options_id")) is not int or
                    snapshot.get("source_level_options_id") != mission_id or
                    type(snapshot.get("source_level_map_index")) is not int or
                    snapshot.get("source_level_options_name") != name or
                    snapshot.get("source_level_map_index") != map_index or
                    type(actual_side) is not int or actual_side not in (1, 2) or
                    context.get("has_player") is not True):
                raise ValueError(
                    f"source campaign Level {mission_id} is not the original player-side "
                    f"mission {name!r} on map {map_index}"
                )
        if player_side is None:
            player_side = actual_side
        elif actual_side != player_side:
            raise ValueError("original campaign mission sources disagree about the player side")


def frozen_stock_freeplay(
    base: Path, stock: dict, collision_matrix: Path,
) -> tuple[dict, dict[Path, str]]:
    paths = {role: (base / path).resolve(strict=True) for role, path in stock.items()}
    paths["collision_matrix"] = collision_matrix
    frozen = {}
    captured = {}
    for role, path in paths.items():
        if not path.is_file():
            raise ValueError(f"original stock FreePlay {role} must be a source file")
        raw = path.read_bytes()
        captured[path] = hashlib.sha256(raw).hexdigest()
        frozen[role] = json.loads(raw.decode("utf-8-sig"))
    configuration = stock_configuration(frozen["configuration"])
    if any(key not in configuration for key in CARRIER_STOCK_KEYS):
        raise ValueError("original stock FreePlay configuration is missing Carrier deck capacity")
    if not isinstance(frozen["starting_settings"], dict):
        raise ValueError("original FreePlay starting settings must be a JSON object")
    starting = dict(frozen["starting_settings"])
    limit = frozen["configuration"].get("MaxSquadSize")
    if limit is not None:
        if "MaxSquadSize" in starting and starting["MaxSquadSize"] != limit:
            raise ValueError("original FreePlay sources disagree on MaxSquadSize")
        starting["MaxSquadSize"] = limit
    starting = stock_starting_settings(starting)
    native_assets = Path(__file__).resolve().parents[1] / "assets"
    types = {
        ship["name"]: ship["ship_type"]
        for ship in json.loads((native_assets / "ship-colliders.json").read_text(encoding="utf-8"))["ships"]
    }
    sides = {
        ship["ship_type"]: ship["side"]
        for ship in json.loads((native_assets / "unity-freeplay-hulls.json").read_text(encoding="utf-8"))["ships"]
    }
    for side, role in enumerate(("BeeStartingShips", "HumanStartingShips"), start=1):
        for entry in starting[role]:
            for name in entry:
                if name not in types or sides.get(types[name], side) != side:
                    raise ValueError(f"original FreePlay has an invalid {role} hull: {name}")
    return {
        "configuration": configuration,
        "collision_matrix": stock_collision_matrix(frozen["collision_matrix"]),
        "starting_settings": starting,
    }, captured


def write_stock_freeplay(root: Path, stock: dict) -> tuple[dict, dict]:
    references = {}
    digests = {}
    assets = root / "stock-freeplay"
    assets.mkdir()
    for role, data in stock.items():
        path = assets / f"{role.replace('_', '-')}.json"
        atomic_json(path, data)
        references[role] = path.relative_to(root).as_posix()
        digests[role] = file_sha256(path)
    return references, digests


def author_collection(source_manifest: Path, destination: Path,
                      original_campaign_options: Path | None = None,
                      original_challenge_options: Path | None = None,
                      source_manifest_label: str | None = None) -> dict:
    if source_manifest_label is not None and (
            not isinstance(source_manifest_label, str) or
            not source_manifest_label.strip() or
            len(source_manifest_label) > 256 or
            any(ord(character) < 32 for character in source_manifest_label)):
        raise ValueError("source manifest label must be a short printable description")
    source_manifest = source_manifest.resolve(strict=True)
    if original_campaign_options is not None:
        original_campaign_options = original_campaign_options.resolve(strict=True)
    if original_challenge_options is not None:
        original_challenge_options = original_challenge_options.resolve(strict=True)
        if original_campaign_options is None:
            raise ValueError(
                "original Challenge career requires its real campaign "
                "and source Uranus III completion gate in the same native library"
            )
    manifest_sha = file_sha256(source_manifest)
    configuration = load_manifest(source_manifest)
    if (original_campaign_options is not None and
            len(configuration["missions"]) != 12):
        raise ValueError(
            "atomic original campaign requires all twelve persisted source missions"
        )
    base = source_manifest.parent
    absolute = lambda name: (base / name).resolve(strict=True)
    campaign_save_directory = (
        absolute(configuration["campaign_save_directory"])
        if "campaign_save_directory" in configuration else None
    )
    campaign_save_temp = None
    campaign_save_sql_source = None
    if "campaign_save_sql_dump" in configuration:
        campaign_save_sql_source = absolute(configuration["campaign_save_sql_dump"])
        if not campaign_save_sql_source.is_file():
            raise ValueError("campaign SQL dump must be a regular local file")
        campaign_save_temp = tempfile.TemporaryDirectory(
            prefix="bees-native-campaign-save-",
        )
        campaign_save_directory = Path(campaign_save_temp.name) / "unity-save"
        extractor = Path(__file__).resolve().with_name("extract-unity-sql-save.py")
        subprocess.run(
            [sys.executable, str(extractor), str(campaign_save_sql_source),
             str(campaign_save_directory), "--user-id",
             str(configuration["campaign_save_user_id"])],
            check=True,
        )
    if original_campaign_options is not None and campaign_save_directory is None:
        raise ValueError(
            "complete original campaign authoring requires the extracted "
            "campaign fleet and saved-squad data from the Unity SQL dump"
        )
    campaign_scene_sources = [
        row.get("source_campaign_mission_id") for row in configuration["missions"]
        if "source_campaign_mission_id" in row
    ]
    if campaign_scene_sources:
        if (original_campaign_options is None or campaign_save_directory is None or
                campaign_scene_sources != list(range(12)) or
                len(configuration["missions"]) != 12):
            raise ValueError(
                "database-authored original campaigns need all twelve source mission IDs, "
                "the campaign save and original campaign options"
            )
    campaign_save_sources = []
    campaign_save_digests = {}
    if campaign_save_directory is not None:
        campaign_save_sources = [
            campaign_save_directory / "campaign_saved_squads_data.json",
            campaign_save_directory / "campaign_fleet_data.json",
            campaign_save_directory / "campaign_levels_data.json",
        ]
        for filename in ("user_progress.json", "starting-settings.json",
                         "configuration.json", "ship-stats.json"):
            optional_source = campaign_save_directory / filename
            if optional_source.exists():
                campaign_save_sources.append(optional_source)
        if original_campaign_options is not None:
            # A complete original campaign collection also authors the
            # source Challenge. Its defaults come from the same checked-in
            # Unity definitions and extracted SQL save; an options file is
            # only needed to override those defaults.
            challenge_fleet_source = campaign_save_directory / "challenge_fleet_data.json"
            if challenge_fleet_source.exists():
                campaign_save_sources.append(challenge_fleet_source)
        if campaign_save_sql_source is not None:
            campaign_save_sources.append(campaign_save_sql_source)
        export_manifest = campaign_save_directory / "bees-unity-export.json"
        if export_manifest.exists():
            campaign_save_sources.append(export_manifest)
        if any(path.is_symlink() or not path.is_file()
               for path in campaign_save_sources):
            raise ValueError("campaign save directory must contain regular source database files")
        campaign_save_digests = {
            path: file_sha256(path) for path in campaign_save_sources
        }
    capture_indexes: dict[Path, dict] = {}
    capture_index_digests: dict[Path, str] = {}
    campaign_scene_temp = (tempfile.TemporaryDirectory(
        prefix="bees-native-campaign-scenes-",
    ) if campaign_scene_sources else None)
    source_inputs = []
    campaign_scene_author = Path(__file__).resolve().with_name(
        "author_original_campaign_scene.py",
    )
    for index, mission in enumerate(configuration["missions"]):
        if "source" in mission:
            source = absolute(mission["source"])
            snapshot = json.loads(source.read_text(encoding="utf-8-sig"))
            if (not isinstance(snapshot, dict) or
                    (type(snapshot.get("schema_version")) is not int and
                     snapshot.get("native_game_schema") != 1)):
                raise ValueError("original mission source has no supported native scene schema")
            source_inputs.append(MissionSourceArtifacts(
                source, file_sha256(source),
                (snapshot.get("schema_version", snapshot.get("native_game_schema", 0))),
            ))
        elif "source_capture" in mission:
            source_inputs.append(source_capture_path(
                base, mission["source_capture"], capture_indexes,
                capture_index_digests,
            ))
        else:
            source = Path(campaign_scene_temp.name) / f"mission-{index:03d}.json"
            subprocess.run([
                sys.executable, str(campaign_scene_author), str(source),
                "--mission-id", str(mission["source_campaign_mission_id"]),
                "--save-directory", str(campaign_save_directory),
                "--seed", str(mission["seed"]),
            ], check=True)
            snapshot = json.loads(source.read_text(encoding="utf-8-sig"))
            if snapshot.get("native_game_schema") != 1:
                raise ValueError("source campaign author did not produce a native GameScene")
            source_inputs.append(MissionSourceArtifacts(
                source, file_sha256(source), 1,
            ))
    captured_matrix = next((row.physics_matrix for row in source_inputs
                            if row.physics_matrix is not None), None)
    if "physics_matrix" in configuration:
        collision_matrix = absolute(configuration["physics_matrix"])
    elif captured_matrix is not None:
        collision_matrix = captured_matrix
    elif all(
            json.loads(row.scene.read_text(encoding="utf-8-sig")).get(
                "native_game_schema"
            ) == 1
            for row in source_inputs):
        # Native game sources use the repository's original shared Unity
        # Physics2D layer matrix. Keep this source beside the native game
        # assets so a code/database-authored campaign does not need an
        # unrelated Unity capture bundle just to recover global Stage data.
        collision_matrix = (
            Path(__file__).resolve().parents[1] / "assets" /
            "unity-physics-matrix.json"
        ).resolve(strict=True)
    else:
        raise ValueError(
            "Original Unity physical captures require their source Physics2D matrix"
        )
    collision_matrix_sha = file_sha256(collision_matrix)
    stage_palette_sources = []
    source_campaign_palette = (original_campaign_options is not None)
    checked_in_stage_environment = (
        Path(__file__).resolve().parents[1] / "assets" /
        "unity-freeplay-environment.json"
    )
    for mission, source_input in zip(configuration["missions"], source_inputs):
        if source_campaign_palette:
            path = checked_in_stage_environment
        else:
            captured_palette = source_input.stage_palette
            path = absolute(mission["stage_palette"]) if "stage_palette" in mission else captured_palette
            if path is None:
                raise ValueError(
                    "Non-campaign mission source requires its authored Stage palette"
                )
        stage_palette_sources.append((path, file_sha256(path)))
    for index, (mission, source_input) in enumerate(
            zip(configuration["missions"], source_inputs), start=1):
        if source_input.physics_matrix_sha256 is None:
            continue
        if source_input.physics_matrix_sha256 != collision_matrix_sha:
            raise ValueError(
                f"original mission {index} Physics2D matrix differs from its selected capture bundle"
            )
        if (not source_campaign_palette and
                source_input.stage_palette_sha256 != stage_palette_sources[index - 1][1]):
            raise ValueError(
                f"original mission {index} Stage palette differs from its selected capture bundle"
            )
    stock_assets, stock_sources = frozen_stock_freeplay(
        base, configuration["stock_freeplay"], collision_matrix,
    ) if "stock_freeplay" in configuration else ({}, {})
    if stock_sources.get(collision_matrix, collision_matrix_sha) != collision_matrix_sha:
        raise ValueError("stock FreePlay and the original missions captured different collision matrices")
    destination = destination.resolve()
    if (not destination.parent.is_dir() or
            destination.exists() or destination.is_symlink()):
        raise FileExistsError("Original native campaign collection requires a fresh destination")
    authored = []
    with tempfile.TemporaryDirectory(
        prefix=f".{destination.name}.native-collection-",
        dir=destination.parent,
    ) as directory:
        stage = Path(directory) / "complete"
        stage.mkdir()
        frozen_source_root = Path(directory) / "verified-sources"
        frozen_source_root.mkdir()
        sources = []
        for index, source_input in enumerate(source_inputs, start=1):
            raw = source_input.scene.read_bytes()
            if hashlib.sha256(raw).hexdigest() != source_input.scene_sha256:
                raise ValueError(f"original mission {index} changed before it could be frozen")
            frozen = frozen_source_root / f"mission-{index:03d}.json"
            frozen.write_bytes(raw)
            sources.append(frozen)
        if original_campaign_options is not None:
            validate_original_campaign_sources(configuration, sources)
        stock_references, stock_digests = write_stock_freeplay(stage, stock_assets) if stock_assets else ({}, {})
        for index, mission in enumerate(configuration["missions"], start=1):
            script = mission.get("ai_tactics")
            if script is not None and script not in (
                "aggressive", "circle", "right-swipe", "left-swipe",
                "in-and-out", "mixed",
            ):
                raise ValueError(f"Original mission {index}: unknown native AI tactic")
            run_name = f"mission-{index:03d}"
            original = sources[index - 1]
            result = author(
                stage / run_name,
                original,
                collision_matrix,
                None if source_campaign_palette else stage_palette_sources[index - 1][0],
                absolute(mission["level_contract"])
                    if mission.get("level_contract") else None,
                mission["seed"],
                mission["max_rounds"],
                mission.get("broadphase_cell_size", 20),
                mission.get("physics_workers"),
                mission.get("navigation_workers"),
                absolute(mission["hivemind_config"])
                    if mission.get("hivemind_config") else None,
                script,
                deferred_hivemind=mission.get("deferred_hivemind", False),
                source_identity_path=source_inputs[index - 1].scene,
                campaign_save_directory=campaign_save_directory,
                campaign_mission_id=(index - 1 if original_campaign_options is not None
                                     else None),
            )
            if file_sha256(collision_matrix) != collision_matrix_sha:
                raise ValueError(
                    "original global Physics2D layer matrix changed while collecting missions"
                )
            authored.append({
                "mission_index": index,
                "run": f"{run_name}/run.json",
                "run_sha256": result["native_run_sha256"],
                "scene": f"{run_name}/source-level.json",
                "scene_sha256": result["native_scene_sha256"],
                "source_original_level": result["original_level"],
                "source_original_stage": result["original_stage"],
                "source_capture_bundle_sha256": source_inputs[index - 1].bundle_sha256,
                "unity_physical_schema_version": source_inputs[index - 1].physical_schema_version,
                "source_receipt": f"{run_name}/original-source-receipt.json",
                "source_receipt_sha256": file_sha256(
                    stage / run_name / "original-source-receipt.json"
                ),
            })
        if (file_sha256(source_manifest) != manifest_sha or
                file_sha256(collision_matrix) != collision_matrix_sha or
                any(file_sha256(path) != digest
                    for path, digest in stage_palette_sources)):
            raise ValueError(
                "original campaign source manifest or collision matrix changed during authoring"
            )
        # Publish these actual original battles into the EXISTING native
        # client library, rather than requiring a separate launcher. These
        # are individual physical mission captures, not a fabricated
        # replacement campaign ledger: the source campaign author
        # independently handles story progression and career persistence.
        # The game-library reader accepts at most 100 entries per file.
        library_files = []
        for first in range(0, len(authored), 100):
            segment = authored[first:first + 100]
            entries = []
            for row in segment:
                title = " ".join(
                    str(row["source_original_level"]).split()
                )
                if not title or any(ord(ch) < 32 for ch in title):
                    raise ValueError("Original Level name cannot be displayed in native library")
                entries.append({
                    "id": f"original-encounter-{row['mission_index']:03d}",
                    "title": title[:120],
                    "kind": "battle",
                    "config": row["run"],
                })
            filename = ("native-library.json" if first == 0
                        else f"native-library-{first // 100 + 1:03d}.json")
            atomic_json(stage / filename, {
                "library_schema": 1, "games": entries,
                **({"stock_freeplay": stock_references} if stock_references else {}),
            })
            library_files.append({
                "path": filename,
                "sha256": file_sha256(stage / filename),
                "game_count": len(entries),
                "first_mission_index": segment[0]["mission_index"],
            })
        suite = {
            "schema_version": 1,
            "kind": "native_original_campaign_source_collection",
            "source_manifest_sha256": manifest_sha,
            "source_manifest": source_manifest_label or str(source_manifest),
            **({"source_sql_sha256": configuration["source_sql_sha256"]}
               if "source_sql_sha256" in configuration else {}),
            "physics_matrix_sha256": collision_matrix_sha,
            "source_capture_indexes": [
                {"path": str(path), "sha256": digest}
                for path, digest in sorted(capture_index_digests.items())
            ],
            "missions": authored,
            "native_game_libraries": library_files,
            **({"stock_freeplay": {
                role: {"path": path, "sha256": stock_digests[role]}
                for role, path in stock_references.items()
            }} if stock_references else {}),
        }
        # A requested original Campaign is part of the SAME publish
        # transaction as its immutable source missions and standalone
        # encounters. The canonical campaign author writes its full
        # physical assets, career catalog, FleetShip grants and story
        # metadata into this staged collection before any final pathname
        # becomes visible. Failure leaves no partial install.
        atomic_json(stage / "collection-receipt.json", suite)
        if original_campaign_options is not None:
            published = publish_original_campaign(
                stage, original_campaign_options, stock_assets,
            )
            suite["native_game_libraries"][0]["sha256"] = (
                published["native_library_sha256"]
            )
            suite["native_game_libraries"][0]["game_count"] = published["native_library_games"]
            suite["original_campaign"] = published
            if original_campaign_options is not None:
                challenge = publish_original_challenge(
                    stage, original_challenge_options, campaign_save_directory,
                    stock_assets,
                )
                suite["native_game_libraries"][0]["sha256"] = (
                    challenge["native_library_sha256"]
                )
                suite["native_game_libraries"][0]["game_count"] = challenge["native_library_games"]
                suite["original_challenge"] = challenge
                # The Challenge installer updates the one native root
                # menu atomically. Its new receipt is the final collection
                # identity; retain that identity in the campaign link too.
                suite["original_campaign"]["collection_receipt_sha256"] = (
                    challenge["collection_receipt_sha256"]
                )
                suite["original_campaign"]["native_library_sha256"] = (
                    challenge["native_library_sha256"]
                )
                suite["original_campaign"]["native_library_games"] = (
                    challenge["native_library_games"]
                )
        if (file_sha256(source_manifest) != manifest_sha or
                file_sha256(collision_matrix) != collision_matrix_sha or
                any(file_sha256(path) != digest
                    for path, digest in stage_palette_sources) or
                any(file_sha256(path) != digest
                    for path, digest in capture_index_digests.items()) or
                any(file_sha256(path) != digest
                    for path, digest in campaign_save_digests.items()) or
                any(file_sha256(path) != digest for path, digest in stock_sources.items())):
            raise ValueError("original campaign or stock FreePlay source changed before publication")
        sync_directory(stage)
        if destination.exists() or destination.is_symlink():
            raise FileExistsError("Original campaign collection destination was claimed")
        os.rename(stage, destination)
        sync_directory(destination.parent)
        return suite


# Original human Campaign and Challenge are not just twelve separate
# skirmishes. This bridge calls the EXISTING native campaign publisher,
# which owns the real story, fleet ledger, checkpoint recovery and grants.
# An explicit source-authored options file supplies all additional class
# purchases, rewards, mode unlocks and route variants; no game progress is
# invented here.
CAMPAIGN_VALUE_FLAGS = frozenset({
    "--shop-types", "--grant-only-types", "--mission-requires",
    "--mission-advance", "--mission-grant-on", "--mission-bank-on",
    "--mission-unlock-any", "--mission-codex",
    "--mission-scientists-met", "--postcampaign-game",
    "--training-room-game", "--mission-variant",
    "--mission-defeat-variant", "--shop-unlock", "--max-squad-ships",
    "--victory-grant", "--victory-squad",
})
CAMPAIGN_BOOL_FLAGS = frozenset({"--persist-enemy-losses"})


def publish_original_campaign(collection: Path, options_file: Path, stock_assets: dict) -> dict:
    """Package real captured missions under the canonical native career."""
    collection = collection.resolve(strict=True)
    options_file = options_file.resolve(strict=True)
    if (collection / "original-campaign").exists():
        raise FileExistsError("original campaign is already published")
    receipt_path = collection / "collection-receipt.json"
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    original_options_sha = file_sha256(options_file)
    original = json.loads(options_file.read_text(encoding="utf-8"))
    if (not isinstance(original, dict) or
            set(original) != {"schema_version", "title", "arguments"} or
            original["schema_version"] != 1 or
            not isinstance(original["title"], str) or
            not 1 <= len(original["title"].strip()) <= 80 or
            not isinstance(original["arguments"], list) or
            len(original["arguments"]) > 120):
        raise ValueError("source campaign options must select a title and approved catalog options")
    arguments = original["arguments"]
    selected = []
    position = 0
    while position < len(arguments):
        flag = arguments[position]
        if type(flag) is not str:
            raise ValueError("original campaign option names must be strings")
        if flag in CAMPAIGN_BOOL_FLAGS:
            selected.append(flag)
            position += 1
        elif flag in CAMPAIGN_VALUE_FLAGS:
            if (position + 1 >= len(arguments) or
                    type(arguments[position + 1]) is not str or
                    not arguments[position + 1] or
                    arguments[position + 1].startswith("--")):
                raise ValueError(f"original campaign value is missing for {flag}")
            selected.extend((flag, arguments[position + 1]))
            position += 2
        else:
            raise ValueError(f"unsupported original campaign option: {flag}")
    missions = receipt.get("missions")
    if not isinstance(missions, list) or len(missions) != 12:
        raise ValueError("full original campaign requires all twelve source missions")
    definitions = load_original_campaign_catalog()
    mission_paths = []
    for index, row in enumerate(missions):
        path = (collection / row["run"]).resolve(strict=True)
        physical = (collection / row["scene"]).resolve(strict=True)
        if (not path.is_relative_to(collection) or
                not physical.is_relative_to(collection) or
                file_sha256(path) != row["run_sha256"] or
                file_sha256(physical) != row["scene_sha256"]):
            raise ValueError("original campaign Level changed since source collection")
        snapshot = json.loads(physical.read_text(encoding="utf-8"))
        definition = definitions[index]
        mission_id, name, map_index = (
            definition["id"], definition["name"], definition["map_index"]
        )
        expected_source_name = name
        if snapshot.get("native_game_schema") == 1:
            actual_side = snapshot.get("human_side")
            # SQL-authored scenes carry the save's persisted title, which can
            # legitimately differ from the catalog label. Their mission ID
            # and order were already checked against the catalog before the
            # scenes were authored; validate the physical map and sides here.
            valid_source = (
                snapshot.get("map_background") ==
                ("pluto", "neptune", "titania", "uranus")[map_index] and
                type(actual_side) is int and actual_side in (1, 2) and
                snapshot.get("bee_side") == 3 - actual_side
            )
            if index == 0:
                player_side = actual_side
            else:
                valid_source = valid_source and actual_side == player_side
        else:
            actual_side = (snapshot.get("targeting_context") or {}).get("user_side")
            valid_source = (
                snapshot.get("source_level_options_id") == mission_id and
                snapshot.get("source_level_options_name") == name and
                snapshot.get("source_level_map_index") == map_index and
                type(actual_side) is int and actual_side in (1, 2) and
                (index == 0 or actual_side == player_side) and
                (snapshot.get("targeting_context") or {}).get("has_player") is True
            )
            if index == 0:
                player_side = actual_side
        if not valid_source:
            raise ValueError(
                f"source campaign Level {index + 1} is not the original "
                f"persisted Human-side mission/map in source catalog order: "
                f"got name={snapshot.get('level_name')!r}, "
                f"map={snapshot.get('map_background')!r}, "
                f"player_side={actual_side!r}, bee_side={snapshot.get('bee_side')!r}; "
                f"expected name={expected_source_name!r}, "
                f"map={('pluto', 'neptune', 'titania', 'uranus')[map_index]!r}, "
                f"player_side={player_side!r}"
            )
        mission_paths.append(path)

    publisher = Path(__file__).resolve().with_name("author_campaign.py")
    published = collection / "original-campaign"
    command = [
        sys.executable, str(publisher), str(published),
        "--original-campaign", "--player-side", str(player_side),
        "--title", original["title"], "--mission",
        str(mission_paths[0]),
    ]
    for path in mission_paths[1:]:
        command.extend(("--mission", str(path)))
    command.extend(selected)
    # The existing author verifies the entire story/mission contract,
    # publishes self-contained source assets and refuses unfinished
    # native FleetShip lineage. Do not replace it with another campaign.
    subprocess.run(command, check=True)
    # Campaign source paths initially point into this collection's temporary
    # authoring directory. Keep the shipped receipt portable by referring to
    # the immutable source missions already published beside this campaign.
    campaign_receipt_path = published / "campaign-receipt.json"
    campaign_receipt = json.loads(campaign_receipt_path.read_text(encoding="utf-8"))
    authored_missions = campaign_receipt.get("missions")
    if not isinstance(authored_missions, list) or len(authored_missions) != 12:
        raise ValueError("original campaign receipt has an invalid mission source list")

    def rebase_sources(value, source_prefix):
        if isinstance(value, dict):
            if "source_run" in value:
                value["source_run"] = f"{source_prefix}/run.json"
            if "source_scene" in value:
                value["source_scene"] = f"{source_prefix}/source-level.json"
            for nested in value.values():
                rebase_sources(nested, source_prefix)
        elif isinstance(value, list):
            for nested in value:
                rebase_sources(nested, source_prefix)

    for index, mission in enumerate(authored_missions, start=1):
        source_prefix = f"../mission-{index:03d}"
        rebase_sources(mission, source_prefix)
    atomic_json(campaign_receipt_path, campaign_receipt)
    if file_sha256(options_file) != original_options_sha:
        raise ValueError("source campaign authoring options changed during publication")
    catalog_path = published / "campaign.json"
    library_path = published / "library.json"
    if not catalog_path.is_file() or not library_path.is_file():
        raise ValueError("original native campaign publisher did not commit its catalog")
    # The main native menu reads ONE library.json-style document. Mount
    # the already-packaged original career and its source-backed unlocked
    # modes into the same root collection as the real encounters.
    # Prefix only library-relative config paths: the game's actual
    # Run/scene assets and campaign persistence remain owned by the
    # canonical author_campaign.py package.
    menu_path = collection / "native-library.json"
    menu = json.loads(menu_path.read_text(encoding="utf-8"))
    campaign_menu = json.loads(library_path.read_text(encoding="utf-8"))
    if (menu.get("library_schema") != 1 or
            campaign_menu.get("library_schema") != 1 or
            not isinstance(menu.get("games"), list) or
            not isinstance(campaign_menu.get("games"), list) or
            not campaign_menu["games"]):
        raise ValueError("original campaign or encounter library is invalid")
    mounted = []
    for item in campaign_menu["games"]:
        if (not isinstance(item, dict) or
                not isinstance(item.get("id"), str) or not item["id"] or
                not isinstance(item.get("config"), str) or not item["config"]):
            raise ValueError("original authored campaign library has an invalid entry")
        reference = Path(item["config"])
        if (reference.is_absolute() or
                not all(part not in ("", ".", "..") for part in reference.parts)):
            raise ValueError("original campaign library config path must remain inside its package")
        mounted.append({
            **item,
            "config": (Path("original-campaign") / reference).as_posix(),
        })
    if stock_assets:
        campaign_menu["stock_freeplay"], _ = write_stock_freeplay(published, stock_assets)
        atomic_json(library_path, campaign_menu)
    all_games = [*mounted, *menu["games"]]
    if (len(all_games) > 100 or
            len({item.get("id") for item in all_games}) != len(all_games)):
        raise ValueError("native root game menu has duplicate IDs or exceeds 100 entries")
    atomic_json(menu_path, {**menu, "games": all_games})
    collection_receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    collections = collection_receipt.get("native_game_libraries")
    if (not isinstance(collections, list) or not collections or
            collections[0].get("path") != "native-library.json"):
        raise ValueError("original campaign collection lost its pinned root game library")
    collections[0]["sha256"] = file_sha256(menu_path)
    collections[0]["game_count"] = len(all_games)
    atomic_json(receipt_path, collection_receipt)
    result = {
        "schema_version": 1,
        "kind": "native_original_campaign_source_collection_published",
        "collection_receipt_sha256": file_sha256(receipt_path),
        "source_options_sha256": original_options_sha,
        "source_catalog_sha256": file_sha256(catalog_path),
        "campaign": "original-campaign/campaign.json",
        "campaign_sha256": file_sha256(catalog_path),
        "library": "original-campaign/library.json",
        "library_sha256": file_sha256(library_path),
        "native_library": "native-library.json",
        "native_library_sha256": file_sha256(menu_path),
        "native_library_games": len(all_games),
        "missions": len(mission_paths),
    }
    atomic_json(collection / "campaign-link-receipt.json", result)
    sync_directory(collection)
    return result


def _original_challenge_defaults(
    save_directory: Path, stock_assets: dict | None = None,
    *, need_fleet: bool = True, need_limit: bool = True,
) -> tuple[str | None, int | None]:
    """Read only missing Challenge defaults from checked-in Unity sources."""
    fleet = None
    if need_fleet:
        root = Path(__file__).resolve().parents[2]
        hulls = json.loads((root / "native/assets/unity-freeplay-hulls.json").read_text(encoding="utf-8"))
        human_types = {
            ship["ship_type"] for ship in hulls["ships"]
            if ship.get("side") == 2 and type(ship.get("ship_type")) is int
        }
        enum_values = set(_source_ship_type_values().values())
        if not human_types or not human_types.issubset(enum_values):
            raise ValueError("checked-in Unity human hull catalog is invalid")
        fleet_path = save_directory / "challenge_fleet_data.json"
        counts: dict[int, int] = {}
        if fleet_path.is_file():
            if fleet_path.is_symlink() or fleet_path.stat().st_size > 16 * 1024 * 1024:
                raise ValueError("Unity Challenge fleet export is not a bounded regular file")
            rows = json.loads(fleet_path.read_text(encoding="utf-8"))
            if not isinstance(rows, list) or len(rows) > 2048:
                raise ValueError("Unity Challenge fleet export is invalid")
            fleet_ids: set[int] = set()
            for row in rows:
                if (not isinstance(row, dict) or type(row.get("i")) is not int or
                        row["i"] in fleet_ids or type(row.get("t")) is not int or
                        type(row.get("d")) is not int or row["d"] not in (0, 1) or
                        row["t"] not in human_types):
                    raise ValueError("Unity Challenge fleet contains an invalid player ship")
                fleet_ids.add(row["i"])
                if row["d"] == 0:
                    counts[row["t"]] = counts.get(row["t"], 0) + 1
        else:
            settings_path = save_directory / "starting-settings.json"
            if not settings_path.is_file():
                raise ValueError("Unity SQL export is missing the Challenge fleet and starting settings")
            settings = json.loads(settings_path.read_text(encoding="utf-8-sig"))
            starting = settings.get("HumanChallengeStartingShips") if isinstance(settings, dict) else None
            if not isinstance(starting, list):
                raise ValueError("Unity starting settings have no Challenge player fleet")
            stat_types = _source_ship_stat_type_values()
            for entry in starting:
                if not isinstance(entry, dict):
                    raise ValueError("Unity Challenge starting fleet entry is invalid")
                for name, count in entry.items():
                    ship_type = stat_types.get(name)
                    if ship_type not in human_types or type(count) is not int or count < 0:
                        raise ValueError("Unity Challenge starting fleet contains an invalid hull")
                    counts[ship_type] = counts.get(ship_type, 0) + count
        if not counts or sum(counts.values()) > 2048:
            raise ValueError("Unity Challenge player fleet has no usable ships")
        fleet = ",".join(f"{ship_type}:{counts[ship_type]}" for ship_type in sorted(counts))

    squad_limit = None
    if need_limit:
        configuration_path = save_directory / "configuration.json"
        configuration = (
            json.loads(configuration_path.read_text(encoding="utf-8-sig"))
            if configuration_path.is_file() else {}
        )
        squad_limit = configuration.get("MaxSquadSize")
        if squad_limit is None and isinstance(stock_assets, dict):
            settings = stock_assets.get("starting_settings")
            if isinstance(settings, dict):
                squad_limit = settings.get("MaxSquadSize")
        if type(squad_limit) is not int or not 1 <= squad_limit <= 1024:
            raise ValueError("Unity Configuration.MaxSquadSize is invalid")
    return fleet, squad_limit


def _default_challenge_loadouts(fleet: str, levels: list[dict]) -> list[str]:
    """Choose source-owned ships within each original Challenge supply cap.

    The SQL Challenge fleet is the player's inventory, not a preselected
    battle squad. Unity lets the player compose a squad under each Level's
    SupplyCapacity; the release author therefore selects a deterministic
    initial loadout instead of deploying the entire inventory at once.
    """
    root = Path(__file__).resolve().parents[2]
    hulls = json.loads((root / "native/assets/unity-freeplay-hulls.json").read_text(encoding="utf-8"))
    costs = {
        row["ship_type"]: row.get("max_tsv")
        for row in hulls.get("ships", [])
        if row.get("side") == 2 and type(row.get("ship_type")) is int
    }
    available = {}
    for token in fleet.split(","):
        kind_text, count_text = token.split(":", 1)
        available[int(kind_text)] = int(count_text)
    if not available:
        raise ValueError("Unity Challenge player inventory has no source hulls")
    loadouts = []
    for level in levels:
        capacity = level.get("SupplyCapacity")
        if type(capacity) is not int or capacity < 1:
            raise ValueError("Unity Challenge Level has an invalid supply capacity")
        remaining = capacity
        selected = {}
        for kind, count in sorted(available.items()):
            cost = costs.get(kind)
            if type(cost) is not int or cost < 1:
                raise ValueError(f"Unity Challenge hull {kind} has no positive source TSV cost")
            amount = min(count, remaining // cost)
            if amount:
                selected[kind] = amount
                remaining -= amount * cost
        if not selected:
            raise ValueError(
                f"Unity Challenge inventory has no ship affordable at Level {level.get('Id')} capacity {capacity}"
            )
        loadouts.append(",".join(f"{kind}:{selected[kind]}" for kind in sorted(selected)))
    return loadouts


def publish_original_challenge(collection: Path, options_file: Path | None,
                               save_directory: Path | None = None,
                               stock_assets: dict | None = None) -> dict:
    """Use the existing native Challenge author, fleet ledger and menu gate.

    No alternate battle or career implementation is introduced. The
    source-authored campaign and all ten genuine Challenge levels are
    prepared together before the outer collection becomes visible. Challenge
    maps and hulls default to checked-in Unity data; campaign scenes may
    optionally override them with verified native sources.
    """
    collection = collection.resolve(strict=True)
    if options_file is None:
        # The original Challenge's ten maps, capacities and rules are
        # checked into Scripts/Data/challenge_levels.json. The player's
        # inventory and squad limit come from this same user's SQL save.
        # Keep this canonical value in the receipt so default-authored
        # careers have stable provenance just like explicit plans.
        plan = {"schema_version": 1}
        options_sha = hashlib.sha256(
            json.dumps(plan, sort_keys=True, separators=(",", ":")).encode("utf-8")
        ).hexdigest()
    else:
        options_file = options_file.resolve(strict=True)
        options_sha = file_sha256(options_file)
        plan = json.loads(options_file.read_text(encoding="utf-8"))
    required = {"schema_version"}
    if (not isinstance(plan, dict) or
            not required.issubset(plan) or
            set(plan) - required - {"fleets", "max_squad_size", "seed", "minutes", "map_missions",
                                   "archetype_missions", "asteroid_minimum_rate",
                                   "asteroid_maximum_rate"} or
            plan["schema_version"] != 1 or
            ("map_missions" in plan and
             not isinstance(plan["map_missions"], dict)) or
            ("fleets" in plan and (not isinstance(plan["fleets"], list) or
             len(plan["fleets"]) != 10 or
             any(not isinstance(fleet, str) or not fleet or
                 len(fleet) > 1024 for fleet in plan["fleets"]))) or
            ("max_squad_size" in plan and
             (type(plan["max_squad_size"]) is not int or
              not 1 <= plan["max_squad_size"] <= 1024)) or
            (("asteroid_minimum_rate" in plan) !=
             ("asteroid_maximum_rate" in plan)) or
            any(name in plan and (type(plan[name]) is not int or
                                  not 1 <= plan[name] <= 3600)
                for name in ("asteroid_minimum_rate", "asteroid_maximum_rate")) or
            ("asteroid_minimum_rate" in plan and
             plan["asteroid_minimum_rate"] > plan["asteroid_maximum_rate"]) or
            type(plan.get("seed", 12345)) is not int or
            not 0 <= plan.get("seed", 12345) < (1 << 32) or
            ("minutes" in plan and
             (type(plan["minutes"]) is not int or
              not 1 <= plan["minutes"] <= 1440))):
        raise ValueError("original Challenge plan is invalid")
    derived_fleet = derived_limit = None
    if "fleets" not in plan or "max_squad_size" not in plan:
        if save_directory is None:
            raise ValueError("Unity SQL export is required to derive Challenge defaults")
        derived_fleet, derived_limit = _original_challenge_defaults(
            save_directory, stock_assets,
            need_fleet="fleets" not in plan,
            need_limit="max_squad_size" not in plan,
        )
    levels_source = Path(__file__).resolve().parents[2] / (
        "Scripts/Data/challenge_levels.json"
    )
    levels = json.loads(levels_source.read_text(encoding="utf-8")).get("Levels", [])
    if (not isinstance(levels, list) or len(levels) != 10 or
            sorted(level["Id"] for level in levels) != list(range(10))):
        raise ValueError("original source Challenge catalog changed")
    fleets = plan.get("fleets")
    if fleets is None:
        fleets = _default_challenge_loadouts(derived_fleet, levels)
    max_squad_size = plan.get("max_squad_size", derived_limit)
    required_maps = {level["MapIndex"] for level in levels}
    map_missions = plan.get("map_missions", {})
    if map_missions and set(map_missions) != {str(index) for index in required_maps}:
        raise ValueError(
            "original Challenge map overrides must select every source planet"
        )
    receipt_path = collection / "collection-receipt.json"
    source_receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    missions = source_receipt["missions"]
    paths = {}
    for map_text, mission_index in map_missions.items():
        if (type(mission_index) is not int or
                not 1 <= mission_index <= len(missions)):
            raise ValueError("original Challenge selected an unknown source mission")
        source = missions[mission_index - 1]
        scene_path = collection / source["scene"]
        run_path = collection / source["run"]
        if (file_sha256(scene_path) != source["scene_sha256"] or
                file_sha256(run_path) != source["run_sha256"]):
            raise ValueError("original Challenge source mission changed before authoring")
        scene = json.loads(scene_path.read_text(encoding="utf-8"))
        if scene.get("source_level_map_index") != int(map_text):
            raise ValueError("original Challenge planet differs from the selected native source map")
        paths[int(map_text)] = (scene_path, run_path)
    archetypes = plan.get(
        "archetype_missions", list(range(1, len(missions) + 1)),
    )
    if (not isinstance(archetypes, list) or
            len(archetypes) > len(missions) or
            len(set(archetypes)) != len(archetypes) or
            any(type(index) is not int or
                not 1 <= index <= len(missions) for index in archetypes)):
        raise ValueError("invalid original Challenge ship archetype source selection")
    campaign_path = collection / "original-campaign" / "campaign.json"
    catalog = json.loads(campaign_path.read_text(encoding="utf-8"))
    if (not isinstance(catalog.get("campaign_id"), str) or
            len(catalog.get("battles", [])) != 12 or
            catalog["battles"][-1].get("mission", {}).get("id") != "mission-012"):
        raise ValueError("Challenge unlock requires the full original Uranus III campaign")
    gate = f"{catalog['campaign_id']}:mission-012"
    library_path = collection / "native-library.json"
    command = [
        sys.executable,
        str(Path(__file__).resolve().with_name("prepare-challenge.py")),
        str(collection / "original-challenge"),
        "--max-squad-size", str(max_squad_size),
        "--seed", str(plan.get("seed", 12345)),
        "--install-into-library", str(library_path),
        "--unlock-after", gate,
    ]
    deck_configuration = (
        save_directory / "configuration.json"
        if save_directory is not None else None
    )
    remove_deck_configuration = False
    if deck_configuration is None or not deck_configuration.is_file():
        stock_configuration_data = (
            stock_assets.get("configuration")
            if isinstance(stock_assets, dict) else None
        )
        if isinstance(stock_configuration_data, dict) and all(
                key in stock_configuration_data for key in CARRIER_STOCK_KEYS):
            deck_configuration = collection / ".challenge-carrier-configuration.json"
            atomic_json(deck_configuration, stock_configuration_data)
            remove_deck_configuration = True
        else:
            deck_configuration = None
    if deck_configuration is not None:
        command.extend(("--carrier-deck-configuration", str(deck_configuration)))
    elif any(re.search(r"(?:^|,)5:[1-9][0-9]*(?:,|$)", fleet) for fleet in fleets):
        raise ValueError(
            "Unity Challenge Carrier fleets require source Carrier deck configuration"
        )
    if "minutes" in plan:
        command.extend(("--minutes", str(plan["minutes"])))
    if "asteroid_minimum_rate" in plan:
        command.extend((
            "--stage-asteroid-minimum-rate", str(plan["asteroid_minimum_rate"]),
            "--stage-asteroid-maximum-rate", str(plan["asteroid_maximum_rate"]),
        ))
    for map_index in sorted(paths):
        scene_path, run_path = paths[map_index]
        command.extend(("--map-scene", f"{map_index}={scene_path}"))
        command.extend(("--map-run", f"{map_index}={run_path}"))
    for index, fleet in enumerate(fleets):
        command.extend(("--fleet", f"{index}={fleet}"))
    for index in archetypes:
        command.extend((
            "--archetype-scene",
            str(collection / missions[index - 1]["scene"]),
        ))
    try:
        subprocess.run(command, check=True)
    finally:
        if remove_deck_configuration:
            deck_configuration.unlink(missing_ok=True)
    if options_file is not None and file_sha256(options_file) != options_sha:
        raise ValueError("source Challenge fleet or map plan changed during publication")
    challenged = collection / "original-challenge"
    catalog_path = challenged / "challenge.catalog.json"
    if not catalog_path.is_file():
        raise ValueError("original ten-level Challenge was not published")
    installed = json.loads(library_path.read_text(encoding="utf-8"))
    if (installed.get("library_schema") != 1 or
            not isinstance(installed.get("games"), list) or
            len(installed["games"]) > 100 or
            sum(entry.get("id") == "original-human-challenge"
                for entry in installed["games"]) != 1):
        raise ValueError("original native Challenge is absent from the unified game menu")
    source_receipt["native_game_libraries"][0]["sha256"] = file_sha256(library_path)
    source_receipt["native_game_libraries"][0]["game_count"] = len(installed["games"])
    atomic_json(receipt_path, source_receipt)
    link_path = collection / "campaign-link-receipt.json"
    campaign_link = json.loads(link_path.read_text(encoding="utf-8"))
    campaign_link.update({
        "collection_receipt_sha256": file_sha256(receipt_path),
        "native_library_sha256": file_sha256(library_path),
        "native_library_games": len(installed["games"]),
    })
    atomic_json(link_path, campaign_link)
    result = {
        "schema_version": 1,
        "kind": "native_original_challenge_collection_published",
        "source_options_sha256": options_sha,
        "source_challenge_catalog_sha256": file_sha256(levels_source),
        "source_authoring_sha256": challenge_authoring_sha256(
            Path(__file__).resolve().parents[2],
        ),
        "challenge_catalog": "original-challenge/challenge.catalog.json",
        "challenge_catalog_sha256": file_sha256(catalog_path),
        "campaign_unlock": gate,
        "native_library_sha256": file_sha256(library_path),
        "native_library_games": len(installed["games"]),
        "collection_receipt_sha256": file_sha256(receipt_path),
    }
    atomic_json(collection / "challenge-link-receipt.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path,
                        help="source manifest; original campaign entries may author mission IDs directly from its SQL save")
    parser.add_argument("output_directory", type=Path)
    parser.add_argument("--original-campaign-options", type=Path,
                        help="source-approved original campaign options JSON; "
                             "publishes the twelve real missions using author_campaign.py")
    parser.add_argument("--original-challenge-options", type=Path,
                        help="original ten-level Challenge fleet/planet plan; "
                             "install the unlocked career in the same native game menu")
    parser.add_argument("--source-manifest-label",
                        help="stable printable provenance label for a generated manifest")
    args = parser.parse_args()
    result = author_collection(
        args.manifest, args.output_directory,
        original_campaign_options=args.original_campaign_options,
        original_challenge_options=args.original_challenge_options,
        source_manifest_label=args.source_manifest_label,
    )
    print(json.dumps(result, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
