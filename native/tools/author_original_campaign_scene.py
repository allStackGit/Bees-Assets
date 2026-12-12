#!/usr/bin/env python3
"""Synthesize an original campaign GameScene from Unity source and save data.

This is the source-authored scene path for original campaign missions. It
reuses the native battle author for physical hulls and map geometry, then
binds the mission's real persistent FleetShip and SavedSquad identities from
the campaign database. No Unity runtime capture is required.
"""

import argparse
import importlib.util
import json
import os
from pathlib import Path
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


def campaign_inputs(save_directory: Path, map_index: int, mission_id: int = 0):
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
    else:
        raise ValueError("native campaign scene synthesis currently supports Pluto I and Pluto II")
    by_id = {row["saved_squad_id"]: row for row in roster}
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
    else:
        expected = (18, 18, 13, 13)
        for saved, expected_type in zip(selected, expected):
            living = [member for member in saved["ships"] if member["is_dead"] is False]
            if (saved["side"] != human_side or not 1 <= len(living) <= 2 or
                    any(member["ship_type"] != expected_type for member in living)):
                raise ValueError(
                    "Unity Pluto II source roster changed: expected two Scouts "
                    "and two Gunship squads with their source member counts"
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
            1: {types["Honeybee"]: [source_map["ai_home"]]},
            2: {
                types["Scout"]: [source_map["player_home"]],
                # Pluto I's source Gunship is authored into the scene before
                # the dialogue cue deploys it. The Level contract supplies
                # the real off-map spawn and entry positions.
                types["Gunship"]: [source_map["player_home"]],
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
        member["fleet_ship_id"] = durable["fleet_ship_id"]
        member["persistent_fleet"] = True
        member["user_controlled"] = side == scene_context["human_side"]

    if (scene.get("native_game_schema") != 1 or
            scene.get("map_background") != ("pluto", "neptune", "titania", "uranus")[mission["map_index"]] or
            len(scene["ships"]) != 3 or len(scene["squads"]) != 3):
        raise ValueError("generated Pluto I source scene is incomplete")
    scene["level_name"] = mission["name"]
    scene["music_location"] = scene["map_background"]
    scene["activate_mining"] = False
    scene["activate_fog_of_war"] = False
    scene["activate_collision_asteroids"] = False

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
    types = _source_ship_type_values()
    if types.get("Scout") != 18 or types.get("Gunship") != 13:
        raise ValueError("Unity campaign ShipTypes changed its Pluto II opening fleet")

    human_groups = []
    positions_by_type = {}
    sizes_by_type = {}
    for saved in selected:
        members = [member for member in saved["ships"] if member["is_dead"] is False]
        kind = members[0]["ship_type"]
        human_groups.append((kind, saved, members))
        sizes_by_type.setdefault(kind, []).append(len(members))
        positions_by_type.setdefault(kind, []).extend([
            [source_map["player_home"][axis] + member["offset"][axis]
             for axis in (0, 1)]
            for member in members
        ])

    requested = []
    for kind in dict.fromkeys(kind for kind, _, _ in human_groups):
        requested.append(f"{kind}:{sum(sizes_by_type[kind])}")

    challenge = load_script("bees_campaign_map_author_2", "author-challenge.py")
    battle = load_script("bees_campaign_battle_author_2", "author-battle.py")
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
            "--humans", ",".join(requested), "--control", "humans",
            "--host-side", "2", "--title", mission["name"],
            "--map-background", map_scene["map_background"],
            "--source-scene", str(map_scene_path), "--source-run", str(source_run),
            "--seed", str(seed), "--minutes", "15", "--spacing", "24",
        ]
        for kind, sizes in sizes_by_type.items():
            arguments.extend([
                "--squad-sizes", f"2:{kind}:{','.join(map(str, sizes))}",
            ])
        args = battle.battle_parser().parse_args(arguments)
        # Pluto II starts with only the player's saved squads. The source
        # Level creates its Bee opponents later, after the tutorial.
        args.bees = []
        args.allow_campaign_empty_side = True
        args.ship_identity_base = 1_000_000
        args.map_borders = borders
        args.archetype_scenes.append(hull_scene_path)
        args.authored_ship_positions = {2: positions_by_type}
        scene, _, _ = battle.author(args)

    squads_by_type = {}
    for squad in sorted(scene["squads"], key=lambda row: row["item_id"]):
        members = [next(ship for ship in scene["ships"]
                        if ship["entity_id"] == entity_id)
                   for entity_id in squad["members"]]
        if not members or len({ship["ship_type"] for ship in members}) != 1:
            raise ValueError("native Pluto II scene author changed a source saved-squad composition")
        squads_by_type.setdefault(members[0]["ship_type"], []).append(squad)
    used_by_type = {kind: 0 for kind in squads_by_type}
    for kind, saved, members in human_groups:
        index = used_by_type[kind]
        physical = squads_by_type[kind][index]
        used_by_type[kind] += 1
        ships = [next(ship for ship in scene["ships"]
                      if ship["entity_id"] == entity_id)
                 for entity_id in physical["members"]]
        if len(ships) != len(members):
            raise ValueError("native Pluto II physical squad size differs from the saved squad")
        physical["saved_squad_id"] = saved["saved_squad_id"]
        physical["can_accept_input"] = False
        for ship, durable in zip(ships, members):
            ship["fleet_ship_id"] = durable["fleet_ship_id"]
            ship["persistent_fleet"] = True
            ship["user_controlled"] = True

    if (scene.get("native_game_schema") != 1 or
            scene.get("map_background") != "pluto" or
            len(scene["ships"]) != sum(len(members) for _, _, members in human_groups) or
            len(scene["squads"]) != 4):
        raise ValueError("generated Pluto II source scene is incomplete")
    scene["level_name"] = mission["name"]
    scene["music_location"] = scene["map_background"]
    scene["activate_mining"] = False
    scene["activate_fog_of_war"] = False
    scene["activate_collision_asteroids"] = False
    output = output.resolve()
    if output.exists() or output.is_symlink() or not output.parent.is_dir():
        raise FileExistsError("campaign scene output must be a new path with an existing parent")
    with tempfile.TemporaryDirectory(prefix=f".{output.name}.stage-", dir=output.parent) as temp:
        stage = Path(temp) / "scene.json"
        atomic_json(stage, scene)
        os.rename(stage, output)
        sync_directory(output.parent)
    return scene


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new native_game_schema scene JSON")
    parser.add_argument("--mission-id", type=int, choices=(0, 1), default=0,
                        help="original source campaign mission (0: Pluto I, 1: Pluto II)")
    saves = parser.add_mutually_exclusive_group(required=True)
    saves.add_argument("--save-directory", type=Path)
    saves.add_argument("--sql-dump", type=Path)
    parser.add_argument("--user-id", type=int)
    parser.add_argument("--source-run", type=Path, default=SOURCE_RUN)
    parser.add_argument("--seed", type=int, default=12345)
    args = parser.parse_args()
    if (args.sql_dump is not None and (args.user_id is None or args.user_id <= 0)) or (
            args.save_directory is not None and args.user_id is not None):
        parser.error("--sql-dump requires --user-id; --user-id cannot accompany --save-directory")
    try:
        with tempfile.TemporaryDirectory(prefix="bees-campaign-save-") as temporary:
            saves = source_save(args.save_directory, args.sql_dump, args.user_id, temporary)
            author = (author_pluto_anomaly if args.mission_id == 0
                      else author_pluto_reinforcements)
            scene = author(args.output, saves, args.source_run.resolve(strict=True), args.seed)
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
