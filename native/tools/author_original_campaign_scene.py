#!/usr/bin/env python3
"""Synthesize an original campaign GameScene from Unity source and save data.

This is the source-authored scene path for original campaign missions. It
reuses the native battle author for physical hulls and map geometry, then
binds the mission's real persistent FleetShip and SavedSquad identities from
the campaign database. No Unity runtime capture is required.
"""

import argparse
import copy
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from native_training_artifacts import atomic_json, sync_directory
from author_original_unity_level import (
    _source_pluto_anomaly_starting_squads,
    _source_pluto_reinforcements_starting_squads,
    _source_saved_squad_selection,
    _source_ship_type_values,
    campaign_database_roster,
)
from native_campaign_catalog import load_original_campaign_catalog


ROOT = Path(__file__).resolve().parents[2]
TOOLS = Path(__file__).resolve().parent
MAPS = ROOT / "native/assets/unity-freeplay-maps.json"
SOURCE_RUN = ROOT / "native/examples/native-skirmish.run.json"


def load_script(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, TOOLS / filename)
    if spec is None or spec.loader is None:
        raise ValueError(f"native campaign scene author is missing {filename}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def source_shooting_strategy_id(name: str) -> int:
    protocol = (ROOT / "native/crates/bees-hivemind/src/protocol.rs").read_text(
        encoding="utf-8",
    )
    match = re.search(
        r"pub const SHOOTING_STRATEGIES:\s*\[&str;\s*40\]\s*=\s*\[(.*?)\];",
        protocol,
        re.DOTALL,
    )
    strategies = re.findall(r'"([^"\\]+)"', match.group(1)) if match else []
    if len(strategies) != 40 or name not in strategies:
        raise ValueError(f"Unity campaign saved squad has unknown shooting strategy {name!r}")
    return strategies.index(name) + 1


def apply_source_level_options(scene: dict, mission_id: int) -> None:
    options = scene["campaign_level_options"][mission_id]
    scene["activate_fog_of_war"] = options["FogOfWar"] == 1
    scene["activate_mining"] = options["Mining"] == 1
    scene["activate_collision_asteroids"] = options["AsteroidOption"] > 0


def author_human_campaign_fleet(output: Path, source_run: Path, seed: int,
                                mission: dict, source_context: dict,
                                selected: list[dict]) -> dict:
    """Materialize exact source SavedSquads through the common hull author."""
    types = _source_ship_type_values()
    counts_by_type: dict[int, int] = {}
    positions_by_type: dict[int, list[list[float]]] = {}
    for saved in selected:
        members = [member for member in saved["ships"] if member["is_dead"] is False]
        if not members or any(member["ship_type"] in (5, 8, 19)
                              for member in members):
            raise ValueError(
                "source campaign fleet authoring requires living squads without "
                "Carrier hulls"
            )
        for member in members:
            kind = member["ship_type"]
            if kind not in types.values():
                raise ValueError("source campaign saved squad has an unknown native ship class")
            counts_by_type[kind] = counts_by_type.get(kind, 0) + 1
            positions_by_type.setdefault(kind, []).append([
                source_context["starting_positions"][source_context["human_side"] - 1][axis]
                + member["offset"][axis] for axis in (0, 1)
            ])
    if not selected:
        raise ValueError("source campaign mission requires at least one selected Human squad")

    requested = [
        f"{kind}:{count}" for kind, count in counts_by_type.items()
    ]
    challenge = load_script(
        f"bees_campaign_map_author_{mission['id']}", "author-challenge.py",
    )
    battle = load_script(
        f"bees_campaign_battle_author_{mission['id']}", "author-battle.py",
    )
    with tempfile.TemporaryDirectory(prefix="bees-campaign-scene-") as temporary:
        temporary_path = Path(temporary)
        map_scene, hull_catalog, borders = challenge.source_challenge_scene(
            {"MapIndex": mission["map_index"]},
        )
        map_scene["starting_positions"] = copy.deepcopy(
            source_context["starting_positions"],
        )
        map_scene_path = temporary_path / "campaign-map.scene.json"
        hull_scene_path = temporary_path / "campaign-hulls.scene.json"
        map_scene_path.write_text(json.dumps(map_scene), encoding="utf-8")
        hull_scene_path.write_text(json.dumps(hull_catalog), encoding="utf-8")
        human_side = source_context["human_side"]
        arguments = [
            str(output), "--bees", ",".join(requested) if human_side == 1
            else f"{types['Honeybee']}:1",
            "--humans", ",".join(requested) if human_side == 2
            else f"{types['Gunship']}:1",
            "--control", "humans",
            "--host-side", str(source_context["human_side"]),
            "--title", mission["name"], "--map-background", map_scene["map_background"],
            "--source-scene", str(map_scene_path), "--source-run", str(source_run),
            "--seed", str(seed), "--minutes", "15", "--spacing", "24",
        ]
        args = battle.battle_parser().parse_args(arguments)
        args.bees = args.bees if human_side == 1 else []
        args.humans = args.humans if human_side == 2 else []
        args.allow_campaign_empty_side = True
        args.ship_identity_base = 1_000_000
        args.map_borders = borders
        args.archetype_scenes.append(hull_scene_path)
        args.authored_ship_positions = {
            source_context["human_side"]: positions_by_type,
        }
        scene, _, _ = battle.author(args)

    remaining_by_type = {
        kind: [ship for ship in sorted(scene["ships"], key=lambda row: row["entity_id"])
               if ship["side"] == source_context["human_side"] and
               ship["ship_type"] == kind]
        for kind in counts_by_type
    }
    authored = [squad for squad in scene["squads"]
                if squad["side"] == source_context["human_side"]]
    if sum(len(rows) for rows in remaining_by_type.values()) != len(scene["ships"]):
        raise ValueError("native campaign fleet author created an unexpected opposing ship")
    next_squad_id = max((squad["item_id"] for squad in authored), default=0) + 1
    output_squads = []
    for index, saved in enumerate(selected):
        members = [member for member in saved["ships"] if member["is_dead"] is False]
        ships = []
        for durable in members:
            kind = durable["ship_type"]
            if not remaining_by_type.get(kind):
                raise ValueError("native physical fleet differs from source SavedSquad membership")
            ships.append(remaining_by_type[kind].pop(0))
        if index < len(authored):
            squad = copy.deepcopy(authored[index])
        else:
            squad = copy.deepcopy(authored[0])
            squad["item_id"] = next_squad_id
            next_squad_id += 1
        squad["members"] = [ship["entity_id"] for ship in ships]
        squad["saved_squad_id"] = saved["saved_squad_id"]
        squad["name"] = saved.get("name")
        squad["shooting_strategy_id"] = source_shooting_strategy_id(
            saved["shooting_strategy"],
        )
        squad["user_controlled"] = True
        squad["can_accept_input"] = False
        squad["cease_fire"] = saved["cease_fire"]
        squad["should_chase"] = saved["should_chase"]
        if saved.get("has_custom_color"):
            color = saved["custom_color"]
            squad["custom_color_rgb"] = [
                max(0, min(255, round(color[axis] * 255)))
                for axis in ("r", "g", "b")
            ]
        squad["hotkey_number"] = index + 1
        squad["original_squad_count"] = len(selected)
        center = [sum(ship["position"][axis] for ship in ships) / len(ships)
                  for axis in (0, 1)]
        for ship, durable in zip(ships, members):
            ship["fleet_ship_id"] = durable["fleet_ship_id"]
            ship["persistent_fleet"] = True
            ship["user_controlled"] = True
            ship["formation_offset"] = [
                ship["position"][axis] - center[axis] for axis in (0, 1)
            ]
        output_squads.append(squad)

    if any(remaining_by_type.values()):
        raise ValueError("native author left unassigned campaign FleetShips")
    scene["squads"] = output_squads
    scene["level_name"] = mission["name"]
    scene["music_location"] = scene["map_background"]
    apply_source_level_options(source_context, mission["id"])
    output = output.resolve()
    if output.exists() or output.is_symlink() or not output.parent.is_dir():
        raise FileExistsError("campaign scene output must be a new path with an existing parent")
    with tempfile.TemporaryDirectory(prefix=f".{output.name}.stage-", dir=output.parent) as temp:
        staged = Path(temp) / "scene.json"
        atomic_json(staged, scene)
        os.rename(staged, output)
        sync_directory(output.parent)
    return scene


def source_save(save_directory: Path | None, sql_dump: Path | None,
                user_id: int | None, temporary: tempfile.TemporaryDirectory):
    if save_directory is not None:
        directory = save_directory.resolve(strict=True)
        if not directory.is_dir():
            raise ValueError("campaign save source must be a directory")
        return directory
    if sql_dump is None or user_id is None:
        raise ValueError("provide a campaign save directory or SQL dump and user ID")
    sql_dump = sql_dump.resolve(strict=True)
    if not sql_dump.is_file():
        raise ValueError("campaign SQL dump must be a regular file")
    directory = Path(temporary.name) / "unity-save"
    extractor = TOOLS / "extract-unity-sql-save.py"
    subprocess.run(
        [sys.executable, str(extractor), str(sql_dump), str(directory),
         "--user-id", str(user_id)],
        check=True,
    )
    return directory


def campaign_inputs(save_directory: Path, map_index: int, mission_id: int = 0,
                    selected_squad_ids: list[int] | None = None):
    configuration_path = save_directory / "configuration.json"
    configuration = json.loads(configuration_path.read_text(encoding="utf-8-sig"))
    human_side = configuration.get("HumanSide") if isinstance(configuration, dict) else None
    if human_side != 2:
        raise ValueError("the source campaign scene currently requires HumanSide 2")
    maps = json.loads(MAPS.read_text(encoding="utf-8"))
    if not isinstance(maps, list) or len(maps) != 4:
        raise ValueError("Unity MapData source must contain all four original maps")
    source_map = maps[map_index]
    scene = {
        "schema_version": 73,
        "source_level_options_id": mission_id,
        "source_level_map_index": map_index,
        "human_side": human_side,
        "bee_side": 3 - human_side,
        "targeting_context": {"has_player": True, "user_side": human_side},
        "starting_positions": [source_map["ai_home"], source_map["player_home"]],
        "ships": [],
        "squads": [],
    }
    roster = campaign_database_roster(scene, save_directory)
    scene["saved_squad_roster"] = roster
    level_options = scene["campaign_level_options"][mission_id]
    for field, side in (("UserStartingPosition", human_side),
                        ("AIStartingPosition", 3 - human_side)):
        point = level_options[field]
        if [point["x"], point["y"]] != [0, 0]:
            scene["starting_positions"][side - 1] = [point["x"], point["y"]]

    if mission_id == 0:
        starting = _source_pluto_anomaly_starting_squads(scene, human_side)
        if len(starting) != 2:
            raise ValueError("Unity Pluto I needs its source Scout and Honeybee squads in the save")
        gunships = _source_saved_squad_selection(
            scene, human_side, [("Gunship", 1, False, False)], set(starting),
        )
        if len(gunships) != 1:
            raise ValueError("Unity Pluto I needs its source Gunship reinforcement squad in the save")
        selected_ids = [*starting, *gunships]
    elif mission_id == 1:
        selected_ids = _source_pluto_reinforcements_starting_squads(
            scene, human_side,
        )
        if len(selected_ids) != 4:
            raise ValueError("Unity Pluto II needs its two Scout and two Gunship squads in the save")
    elif mission_id == 2:
        if selected_squad_ids is None:
            chosen = level_options.get("ChosenSquads")
            if isinstance(chosen, list):
                selected_squad_ids = [
                    row.get("Id") if isinstance(row, dict) else row
                    for row in chosen
                ]
        if (not isinstance(selected_squad_ids, list) or not selected_squad_ids or
                any(type(saved_id) is not int or saved_id < 0
                    for saved_id in selected_squad_ids) or
                len(set(selected_squad_ids)) != len(selected_squad_ids)):
            raise ValueError(
                "Unity Pluto III has no persisted squad selection; pass its selected "
                "campaign SavedSquad IDs"
            )
        # Schema 73 maps the source database's first SavedSquad ID 0 to
        # native ID 1. CLI and LevelOptions values remain Unity database IDs.
        selected_ids = [saved_id + 1 for saved_id in selected_squad_ids]
    else:
        raise ValueError("native campaign scene synthesis currently supports Pluto I–III")
    by_id = {row["saved_squad_id"]: row for row in roster}
    missing = [saved_id for saved_id in selected_ids if saved_id not in by_id]
    if missing:
        raise ValueError(
            f"source campaign selection references missing SavedSquad IDs: {missing}"
        )
    selected = [by_id[saved_id] for saved_id in selected_ids]
    if mission_id == 0:
        expected = ((18, human_side), (14, 3 - human_side), (13, human_side))
        for saved, (expected_type, expected_side) in zip(selected, expected):
            living = [member for member in saved["ships"] if member["is_dead"] is False]
            if (saved["side"] != expected_side or len(living) != 1 or
                    living[0]["ship_type"] != expected_type):
                raise ValueError(
                    "Unity Pluto I source roster changed: expected one Scout, "
                    "one Bee Honeybee, and one Human Gunship"
                )
    elif mission_id == 1:
        expected = (18, 18, 13, 13)
        for saved, expected_type in zip(selected, expected):
            living = [member for member in saved["ships"] if member["is_dead"] is False]
            if (saved["side"] != human_side or not 1 <= len(living) <= 2 or
                    any(member["ship_type"] != expected_type for member in living)):
                raise ValueError(
                    "Unity Pluto II source roster changed: expected two Scouts "
                    "and two Gunship squads with their source member counts"
                )
    else:
        for saved in selected:
            living = [member for member in saved["ships"] if member["is_dead"] is False]
            if saved["side"] != human_side or not living:
                raise ValueError(
                    "Unity Pluto III selected squads must be living Human "
                    "campaign squads"
                )
    return scene, source_map, selected


def author_pluto_anomaly(output: Path, save_directory: Path,
                         source_run: Path, seed: int):
    catalog = load_original_campaign_catalog()
    mission = catalog[0]
    scene_context, source_map, selected = campaign_inputs(
        save_directory, mission["map_index"],
    )
    types = _source_ship_type_values()
    if {name: types.get(name) for name in ("Scout", "Honeybee", "Gunship")} != {
            "Scout": 18, "Honeybee": 14, "Gunship": 13}:
        raise ValueError("Unity campaign ShipTypes changed its Pluto I actor identities")

    challenge = load_script("bees_campaign_map_author", "author-challenge.py")
    battle = load_script("bees_campaign_battle_author", "author-battle.py")
    with tempfile.TemporaryDirectory(prefix="bees-campaign-scene-") as temporary:
        temporary_path = Path(temporary)
        map_scene, hull_catalog, borders = challenge.source_challenge_scene(
            {"MapIndex": mission["map_index"]},
        )
        map_scene_path = temporary_path / "campaign-map.scene.json"
        hull_scene_path = temporary_path / "campaign-hulls.scene.json"
        map_scene_path.write_text(json.dumps(map_scene), encoding="utf-8")
        hull_scene_path.write_text(json.dumps(hull_catalog), encoding="utf-8")

        arguments = [
            str(output), "--bees", f"{types['Honeybee']}:1",
            "--humans", f"{types['Scout']}:1,{types['Gunship']}:1",
            "--control", "humans", "--host-side", "2",
            "--title", mission["name"], "--map-background", map_scene["map_background"],
            "--source-scene", str(map_scene_path), "--source-run", str(source_run),
            "--seed", str(seed), "--minutes", "15", "--spacing", "24",
        ]
        args = battle.battle_parser().parse_args(arguments)
        args.ship_identity_base = 1_000_000
        args.map_borders = borders
        args.archetype_scenes.append(hull_scene_path)
        args.authored_ship_positions = {
            1: {types["Honeybee"]: [scene_context["starting_positions"][0]]},
            2: {
                types["Scout"]: [scene_context["starting_positions"][1]],
                # Pluto I's source Gunship is authored into the scene before
                # the dialogue cue deploys it. The Level contract supplies
                # the real off-map spawn and entry positions.
                types["Gunship"]: [scene_context["starting_positions"][1]],
            },
        }
        scene, _, _ = battle.author(args)

    saved_by_side_type = {
        (saved["side"], saved["ships"][0]["ship_type"]): saved
        for saved in selected
    }
    for side, ship_type in (
            (3 - scene_context["human_side"], types["Honeybee"]),
            (scene_context["human_side"], types["Scout"]),
            (scene_context["human_side"], types["Gunship"])):
        saved = saved_by_side_type.get((side, ship_type))
        if saved is None:
            raise ValueError("source campaign saved-squad side/type identity is ambiguous")
        physical_squads = [squad for squad in scene["squads"]
                           if squad["side"] == side and
                           len(squad["members"]) == 1 and
                           next(ship for ship in scene["ships"]
                                if ship["entity_id"] == squad["members"][0])[
                                    "ship_type"] == ship_type]
        if len(physical_squads) != 1:
            raise ValueError("native scene author did not create a unique source actor squad")
        squad = physical_squads[0]
        member = next(ship for ship in scene["ships"]
                      if ship["entity_id"] == squad["members"][0])
        durable = next(row for row in saved["ships"] if row["is_dead"] is False)
        squad["saved_squad_id"] = saved["saved_squad_id"]
        squad["can_accept_input"] = ship_type == types["Scout"]
        squad["name"] = saved.get("name")
        squad["shooting_strategy_id"] = source_shooting_strategy_id(
            saved["shooting_strategy"],
        )
        squad["cease_fire"] = saved["cease_fire"]
        squad["should_chase"] = saved["should_chase"]
        member["fleet_ship_id"] = durable["fleet_ship_id"]
        member["persistent_fleet"] = True
        member["user_controlled"] = side == scene_context["human_side"]

    if (scene.get("native_game_schema") != 1 or
            scene.get("map_background") != ("pluto", "neptune", "titania", "uranus")[mission["map_index"]] or
            len(scene["ships"]) != 3 or len(scene["squads"]) != 3):
        raise ValueError("generated Pluto I source scene is incomplete")
    scene["level_name"] = mission["name"]
    scene["music_location"] = scene["map_background"]
    apply_source_level_options(scene_context, mission["id"])

    output = output.resolve()
    if output.exists() or output.is_symlink() or not output.parent.is_dir():
        raise FileExistsError("campaign scene output must be a new path with an existing parent")
    with tempfile.TemporaryDirectory(prefix=f".{output.name}.stage-", dir=output.parent) as temp:
        stage = Path(temp) / "scene.json"
        atomic_json(stage, scene)
        os.rename(stage, output)
        sync_directory(output.parent)
    return scene


def author_pluto_reinforcements(output: Path, save_directory: Path,
                               source_run: Path, seed: int):
    catalog = load_original_campaign_catalog()
    mission = catalog[1]
    scene_context, source_map, selected = campaign_inputs(
        save_directory, mission["map_index"], 1,
    )
    return author_human_campaign_fleet(
        output, source_run, seed, mission, scene_context, selected,
    )


def author_pluto_pushback(output: Path, save_directory: Path,
                          source_run: Path, seed: int,
                          selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[2]
    scene_context, source_map, selected = campaign_inputs(
        save_directory, mission["map_index"], 2, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, source_run, seed, mission, scene_context, selected,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new native_game_schema scene JSON")
    parser.add_argument("--mission-id", type=int, choices=(0, 1, 2), default=0,
                        help="original source campaign mission (0: Pluto I, 1: Pluto II, 2: Pluto III)")
    saves = parser.add_mutually_exclusive_group(required=True)
    saves.add_argument("--save-directory", type=Path)
    saves.add_argument("--sql-dump", type=Path)
    parser.add_argument("--user-id", type=int)
    parser.add_argument("--source-run", type=Path, default=SOURCE_RUN)
    parser.add_argument("--seed", type=int, default=12345)
    parser.add_argument("--selected-squad-id", type=int, action="append", default=None,
                        help="Pluto III Human campaign squad ID selected in the source squad maker; repeatable")
    args = parser.parse_args()
    if (args.sql_dump is not None and (args.user_id is None or args.user_id <= 0)) or (
            args.save_directory is not None and args.user_id is not None):
        parser.error("--sql-dump requires --user-id; --user-id cannot accompany --save-directory")
    if args.mission_id != 2 and args.selected_squad_id is not None:
        parser.error("--selected-squad-id applies only to Pluto III")
    try:
        with tempfile.TemporaryDirectory(prefix="bees-campaign-save-") as temporary:
            saves = source_save(args.save_directory, args.sql_dump, args.user_id, temporary)
            scene_author = {
                0: author_pluto_anomaly,
                1: author_pluto_reinforcements,
                2: lambda output, directory, run, seed: author_pluto_pushback(
                    output, directory, run, seed, args.selected_squad_id,
                ),
            }[args.mission_id]
            scene = scene_author(
                args.output, saves, args.source_run.resolve(strict=True), args.seed,
            )
        print(json.dumps({
            "output": str(args.output.resolve()),
            "source_mission_id": args.mission_id,
            "source_mission": load_original_campaign_catalog()[args.mission_id]["name"],
            "ship_count": len(scene["ships"]),
            "saved_squad_count": len(scene["squads"]),
            "native_game_schema": 1,
        }, indent=2))
    except (OSError, ValueError, json.JSONDecodeError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
