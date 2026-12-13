#!/usr/bin/env python3
"""Author a playable native Run from genuine Unity Level + Stage exports.

Uses the native host's existing strict UnitySnapshot importer and the same
CombatWorld as multiplayer and reinforcement learning. No synthetic ship
templates, alternate physics, inferred layer masks or asteroid prefabs.
An original scripted mission may additionally supply its authored Level
event/command contract; absent mission events are never fabricated.
"""

import argparse
import ast
import copy
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import tempfile
from functools import lru_cache

from native_training_artifacts import atomic_json, file_sha256, sync_directory
from native_campaign_catalog import (
    load_original_campaign_catalog, load_original_campaign_levels,
    load_pluto_bluer_pastures_contract, load_titania_beenoculars_waves,
    load_titania_beenoculars_target_position,
    load_titania_beenoculars_enhancement_waves,
    load_titania_minesweeper_reinforcement_wave,
    load_titania_minesweeper_exit_contract,
    load_uranus_new_threat_reinforcement_wave,
    load_uranus_defensive_reinforcement_waves,
    load_mining_field_positions,
)


# Version 35 added the complete physical source identity/capability contract.
# Follow the Rust importer's declared maximum so the authoring gate cannot
# silently lag behind the schema it will hand to NativePhysicalScene.
FULL_PHYSICAL_SOURCE_SCHEMA_MIN = 35
SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN = 72
SOURCE_OWNED_CAMPAIGN_FIELDS = frozenset({
    "reinforcements", "scripted_queues", "extraction",
})
SOURCE_OWNED_CAMPAIGN_DIALOGUE_FIELDS = frozenset({
    "player_side", "scout_id", "honeybee_id", "gunship_id",
    "protected_ship_id", "bumblebee_id", "barges",
    "withdrawal_before_report", "gunship_briefing_after_entry",
    "gunship_contact_briefing",
})
CAMPAIGN_SAVE_FILE_LIMIT = 16 * 1024 * 1024
CAMPAIGN_SAVE_MANIFEST_LIMIT = 8192
CAMPAIGN_SAVE_RECORD_LIMIT = 32768
_native_snapshot_source = (
    Path(__file__).resolve().parents[1] /
    "crates/bees-host/src/unity_scene_snapshot.rs"
).read_text(encoding="utf-8")
_native_snapshot_version = re.search(
    r"const\s+SNAPSHOT_VERSION:\s*u32\s*=\s*(\d+)\s*;",
    _native_snapshot_source,
)
if _native_snapshot_version is None:
    raise RuntimeError("NativePhysicalScene snapshot version is unavailable")
FULL_PHYSICAL_SOURCE_SCHEMA_MAX = int(_native_snapshot_version.group(1))
if FULL_PHYSICAL_SOURCE_SCHEMA_MAX < FULL_PHYSICAL_SOURCE_SCHEMA_MIN:
    raise RuntimeError("NativePhysicalScene snapshot version predates full physical sources")


def has_supported_full_physical_schema(scene: dict) -> bool:
    version = scene.get("schema_version")
    return (type(version) is int and
            FULL_PHYSICAL_SOURCE_SCHEMA_MIN <= version <= FULL_PHYSICAL_SOURCE_SCHEMA_MAX)


def read(path: Path) -> dict:
    source = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(source, dict):
        raise ValueError(f"{path}: source JSON must be an object")
    return source


def is_int(value: object, minimum: int, maximum: int) -> bool:
    return type(value) is int and minimum <= value <= maximum


def _campaign_default_progress() -> dict:
    """Read Unity's untouched-profile JSON instead of duplicating its defaults."""
    source = (Path(__file__).resolve().parents[2] /
              "Scripts/Data/UserProgressData.cs").read_text(encoding="utf-8-sig")
    assignment = re.search(r"defaultJsonData\s*=\s*(.*?);", source, re.DOTALL)
    if assignment is None:
        raise ValueError("Unity default user progress is unavailable")
    literals = re.findall(r'"((?:\\.|[^"\\])*)"', assignment.group(1))
    if not literals:
        raise ValueError("Unity default user progress has no JSON literal")
    try:
        payload = "".join(json.loads(f'"{literal}"') for literal in literals)
        progress = json.loads(payload)
    except (json.JSONDecodeError, TypeError) as error:
        raise ValueError("Unity default user progress is malformed") from error
    if not isinstance(progress, dict):
        raise ValueError("Unity default user progress must be an object")
    return progress


def _campaign_default_fleet(
    starting_settings: dict, progress: dict, include_general_fleet: bool,
) -> list[dict]:
    """Recreate default FleetData allocation order from Unity settings and IDs."""
    if not isinstance(starting_settings, dict):
        raise ValueError("First-run campaign bootstrap requires starting settings")
    display_types = _source_ship_stat_type_values()
    fleet_id = progress.get("FleetId")
    if not is_int(fleet_id, 0, (1 << 31) - 1):
        raise ValueError("First-run campaign FleetId is invalid")

    def entries(key: str) -> list[tuple[int, int]]:
        values = starting_settings.get(key)
        if not isinstance(values, list):
            raise ValueError(f"Unity {key} are unavailable")
        parsed = []
        seen = set()
        for value in values:
            if (not isinstance(value, dict) or len(value) != 1):
                raise ValueError(f"Unity {key} contain an invalid ship count")
            name, count = next(iter(value.items()))
            if (name not in display_types or name in seen or
                    not is_int(count, 0, CAMPAIGN_SAVE_RECORD_LIMIT)):
                raise ValueError(f"Unity {key} contain an unsupported ship count")
            seen.add(name)
            parsed.append((display_types[name], count))
        return parsed

    rows = []
    # FleetData for FreePlay is initialized before Campaign and consumes the
    # same UserProgressData allocator, even though those rows are in another file.
    if include_general_fleet:
        for key in ("HumanStartingShips", "BeeStartingShips"):
            for _, count in entries(key):
                fleet_id += count
    for key in ("HumanCampaignStartingShips", "BeeCampaignStartingShips"):
        for ship_type, count in entries(key):
            for _ in range(count):
                fleet_id += 1
                rows.append({"i": fleet_id, "t": ship_type, "d": 0})
    progress["FleetId"] = fleet_id
    return rows


def _campaign_first_run_saved_squads(
    progress: dict, fleet_rows: list[dict], player_side: int,
) -> tuple[list[dict], int]:
    """Recreate Unity's first-run campaign SavedSquads from source and FleetData.

    Unity creates this roster in SetupFirstTimePlayingHumanCampaign, after the
    campaign fleet has been initialized but before Pluto I is loaded. A fresh
    SQL save therefore legitimately has an empty campaign_saved_squads_data.
    """
    if (progress.get("HasStartedHumanCampaign") is not False or
            progress.get("CurrentHumanCampaignLevel") != 0 or
            not is_int(progress.get("SavedSquadId"), -1, (1 << 31) - 1)):
        raise ValueError("First-run campaign bootstrap requires an untouched human campaign")
    root = Path(__file__).resolve().parents[2]
    setup_source = (root / "Scripts/ConfigData.Runtime.cs").read_text(
        encoding="utf-8-sig",
    )
    method_match = re.search(
        r"public\s+static\s+void\s+SetupFirstTimePlayingHumanCampaign\s*\(\)\s*\{",
        setup_source,
    )
    if method_match is None:
        raise ValueError("Unity first-run campaign setup method is unavailable")
    opening = setup_source.find("{", method_match.start(), method_match.end())
    depth = 0
    closing = None
    for index in range(opening, len(setup_source)):
        if setup_source[index] == "{":
            depth += 1
        elif setup_source[index] == "}":
            depth -= 1
            if depth == 0:
                closing = index
                break
    if closing is None:
        raise ValueError("Unity first-run campaign setup method is unterminated")
    method = setup_source[opening + 1:closing]

    # The source method's fleet builder loops each contain one immutable
    # BuildNewSquad call. Expand those bounded loops in source order so saved
    # squad IDs, side-specific names, and available FleetShip allocation match
    # Unity's startup sequence.
    loop_pattern = re.compile(r"for\s*\(\s*int\s+i\s*=\s*0\s*;\s*i\s*<\s*(\d+)\s*;\s*i\+\+\s*\)\s*\{")
    while True:
        match = loop_pattern.search(method)
        if match is None:
            break
        body_open = method.find("{", match.start(), match.end())
        body_depth = 0
        body_close = None
        for index in range(body_open, len(method)):
            if method[index] == "{":
                body_depth += 1
            elif method[index] == "}":
                body_depth -= 1
                if body_depth == 0:
                    body_close = index
                    break
        if body_close is None:
            raise ValueError("Unity first-run campaign squad loop is unterminated")
        body = method[body_open + 1:body_close]
        if body.count("BuildNewSquad(") != 1 or re.sub(
                r"CurrentShips\.BuildNewSquad\(.*?\);", "", body,
                flags=re.DOTALL).strip():
            raise ValueError("Unity first-run campaign squad loop changed shape")
        method = method[:match.start()] + body * int(match.group(1)) + method[body_close + 1:]

    call = re.compile(
        r"CurrentShips\.BuildNewSquad\(\s*\$\"Squad #\{UserProgressData\.("
        r"Human|Bee)CampaignSavedSquadNumber\+\+\}\"\s*,\s*"
        r"Configuration\.(Human|Bee)Side\s*,\s*ShipTypes\.(\w+)\s*,\s*(\d+)\s*\)"
    )
    calls = list(call.finditer(method))
    if (not calls or method.count("BuildNewSquad(") != len(calls) or
            [(row.group(2), row.group(3), int(row.group(4))) for row in calls[:3]] != [
                ("Human", "Scout", 1), ("Human", "Gunship", 1),
                ("Bee", "Honeybee", 1),
            ]):
        raise ValueError("Unity first-run campaign squad source is unsupported")

    gameplay = (root / "Scripts/ConfigData.Gameplay.cs").read_text(
        encoding="utf-8-sig",
    )
    ship_offset = re.search(
        r"Vector2\s+ShipOffset\s*=\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)",
        gameplay,
    )
    if ship_offset is None:
        raise ValueError("Unity saved-squad formation base is unavailable")
    base_offset = [float(ship_offset.group(1)), float(ship_offset.group(2))]
    fox = re.search(r"const\s+float\s+FOX\s*=\s*([\d.]+)", gameplay)
    foy = re.search(r"const\s+float\s+FOY\s*=\s*([\d.]+)", gameplay)
    if fox is None or foy is None:
        raise ValueError("Unity saved-squad formation constants are unavailable")
    constants = {"FOX": float(fox.group(1)), "FOY": float(foy.group(1))}

    def evaluate(expression: str) -> float:
        expression = re.sub(r"(?<=\d)f\b", "", expression.strip())
        node = ast.parse(expression, mode="eval").body
        def visit(current):
            if isinstance(current, ast.Constant) and type(current.value) in (int, float):
                return float(current.value)
            if isinstance(current, ast.Name) and current.id in constants:
                return constants[current.id]
            if isinstance(current, ast.UnaryOp) and isinstance(current.op, (ast.UAdd, ast.USub)):
                value = visit(current.operand)
                return value if isinstance(current.op, ast.UAdd) else -value
            if isinstance(current, ast.BinOp) and isinstance(current.op, (ast.Add, ast.Sub, ast.Mult, ast.Div)):
                left, right = visit(current.left), visit(current.right)
                if isinstance(current.op, ast.Add): return left + right
                if isinstance(current.op, ast.Sub): return left - right
                if isinstance(current.op, ast.Mult): return left * right
                if right != 0: return left / right
            raise ValueError("Unity saved-squad formation expression is unsupported")
        return visit(node)

    formations = {}
    for name in ("GeneratedSquadFormationOffsets4x4",
                 "GeneratedSquadFormationOffsets4x4Medium",
                 "GeneratedSquadFormationOffsets2x2",
                 "GeneratedSquadFormationOffsets2x2Large"):
        array = re.search(
            rf"{name}\s*=\s*\{{(.*?)\}};", gameplay, re.DOTALL,
        )
        if array is None:
            raise ValueError(f"Unity {name} source is unavailable")
        values = re.findall(
            r"ShipOffset\s*\*\s*new Vector2\(\s*([^,]+)\s*,\s*([^)]+)\s*\)",
            array.group(1),
        )
        if not values:
            raise ValueError(f"Unity {name} source has no authored offsets")
        formations[name] = [
            [base_offset[0] * evaluate(x) * 2,
             base_offset[1] * evaluate(y) * 1.5]
            for x, y in values
        ]
    large_match = re.search(r"LargeShips\s*=\s*new HashSet<ShipTypes>\s*\{([^}]+)\}", gameplay)
    medium_match = re.search(r"MediumShips\s*=\s*new HashSet<ShipTypes>\s*\{([^}]+)\}", gameplay)
    if large_match is None or medium_match is None:
        raise ValueError("Unity saved-squad size classes are unavailable")
    large_types = set(re.findall(r"ShipTypes\.(\w+)", large_match.group(1)))
    medium_types = set(re.findall(r"ShipTypes\.(\w+)", medium_match.group(1)))

    ship_types = _source_ship_type_values()
    hull_rows = read(Path(__file__).resolve().parents[1] / "assets" /
                      "unity-freeplay-hulls.json").get("ships")
    hulls_by_type = {row["ship_type"]: row for row in hull_rows if isinstance(row, dict)}
    used_fleet_ids = set()
    output, call_id = [], progress["SavedSquadId"] + 1
    human_number = progress.get("HumanCampaignSavedSquadNumber", 0)
    bee_number = progress.get("BeeCampaignSavedSquadNumber", 0)
    if (not is_int(human_number, 0, (1 << 31) - 1) or
            not is_int(bee_number, 0, (1 << 31) - 1) or
            player_side not in (1, 2) or
            not isinstance(fleet_rows, list)):
        raise ValueError("First-run campaign counters, side or FleetData are invalid")
    for match in calls:
        counter, side_name, type_name, requested_count = match.groups()
        requested_count = int(requested_count)
        if type_name not in ship_types:
            raise ValueError(f"Unity first-run campaign names unknown ship type {type_name}")
        ship_type = ship_types[type_name]
        if ship_type not in hulls_by_type:
            raise ValueError(f"Unity first-run campaign has no native hull {type_name}")
        side = player_side if side_name == "Human" else 3 - player_side
        number = human_number if counter == "Human" else bee_number
        if counter == "Human": human_number += 1
        else: bee_number += 1
        formation_name = "GeneratedSquadFormationOffsets4x4"
        if requested_count <= 4:
            formation_name = ("GeneratedSquadFormationOffsets2x2Large"
                              if type_name in large_types else
                              "GeneratedSquadFormationOffsets2x2")
        if type_name in medium_types:
            formation_name = "GeneratedSquadFormationOffsets4x4Medium"
        offsets = ([[0.0, 0.0]] if requested_count == 1 else
                   formations[formation_name][:requested_count])
        members = []
        for fleet_row in fleet_rows:
            if (fleet_row["t"] == ship_type and fleet_row["d"] == 0 and
                    fleet_row["i"] not in used_fleet_ids):
                used_fleet_ids.add(fleet_row["i"])
                members.append({
                    "FleetId": fleet_row["i"], "ShipType": type_name,
                    "Offset": {"x": offsets[len(members)][0],
                               "y": offsets[len(members)][1]},
                })
                if len(members) == requested_count:
                    break
        if members:
            output.append({
                "Id": call_id, "Side": side,
                "Name": f"Squad #{number}",
                "Color": {"r": 0, "g": 0, "b": 0, "a": 0},
                "StartingPosition": {"x": 0, "y": 0},
                "CeaseFire": False,
                "IsMatchingSpeed": False,
                "ChosenShootingStrategy": "First Seen",
                "Stats": {"BattlesFought": 0},
                "Ships": members,
            })
        call_id += 1
    # Unity allocates a SavedSquad ID before trying to consume its ships, and
    # advances the faction's campaign name counter for every source builder
    # call. Keep those durable frontiers in sync before subsequent mission
    # completion synthesis creates additional squads.
    progress["HumanCampaignSavedSquadNumber"] = human_number
    progress["BeeCampaignSavedSquadNumber"] = bee_number
    return output, call_id - 1


def _campaign_simulate_pluto1_completion(
    squads: list[dict], fleet: list[dict], progress: dict, human_side: int,
    first_run_squad_ids: tuple[int, int] | None = None,
) -> tuple[list[dict], list[dict]]:
    """Apply Pluto I's unconditional saved-fleet rewards to a first-run save.

    A clean SQL export has not run SetupFirstTimePlayingHumanCampaign yet.
    When authoring Pluto II from that same save, replay the checked-in first
    mission completion operations in memory so the normal roster resolver
    sees the actual Scout and Gunship compositions Unity creates.
    """
    root = Path(__file__).resolve().parents[2]
    source = (root / "Scripts/Levels/Level.Campaign.Endings.cs").read_text(
        encoding="utf-8-sig",
    )
    method_match = re.search(r"public\s+void\s+Pluto1Ending\s*\([^)]*\)\s*\{", source)
    if method_match is None:
        raise ValueError("Unity Pluto I completion method is unavailable")
    opening = source.find("{", method_match.start(), method_match.end())
    method = _csharp_block_text(source, opening)
    added = [(name, int(count)) for name, count in re.findall(
        r"CurrentShips\.AddShipsToFleet\(ConfigData\.ShipTypes\.(\w+),\s*(\d+)\)",
        method,
    )]
    built = [(name, int(count)) for name, count in re.findall(
        r"CurrentShips\.BuildNewSquad\([^;]*?Configuration\.HumanSide,\s*"
        r"ShipTypes\.(\w+),\s*(\d+)\)", method,
    )]
    if (added != [("Gunship", 3), ("Scout", 1)] or
            built != [("Gunship", 2), ("Scout", 1)] or
            "gunshipSquad.AddShipToSquad(new SquadShip(gunship.Id" not in method):
        raise ValueError("Unity Pluto I completion rewards changed")
    gameplay = (root / "Scripts/ConfigData.Gameplay.cs").read_text(
        encoding="utf-8-sig",
    )
    gunship_offsets = _source_gunship_pair_offsets(gameplay)

    type_values = _source_ship_type_values()
    if any(name not in type_values for name, _ in added):
        raise ValueError("Unity Pluto I completion names an unknown FleetShip type")
    fleet_ids = [row.get("i") for row in fleet if isinstance(row, dict)]
    if (not is_int(progress.get("FleetId"), 0, (1 << 63) - 100) or
            any(not is_int(value, -(1 << 63), (1 << 63) - 1) for value in fleet_ids) or
            len(fleet_ids) != len(set(fleet_ids)) or
            (fleet_ids and progress["FleetId"] < max(fleet_ids))):
        raise ValueError("Unity Pluto I completion FleetShip identity frontier is invalid")
    next_fleet_id = progress["FleetId"] + 1
    for name, count in added:
        for _ in range(count):
            fleet.append({
                "i": next_fleet_id, "t": type_values[name], "d": 0,
            })
            next_fleet_id += 1

    saved_id_start, saved_id_end = first_run_squad_ids or (
        progress.get("SavedSquadId"), progress.get("SavedSquadId"),
    )
    if (not is_int(saved_id_start, -1, (1 << 31) - 1000) or
            not is_int(saved_id_end, saved_id_start, (1 << 31) - 1)):
        raise ValueError("Unity first-run SavedSquad identity frontier is invalid")
    first_run_squads = [row for row in squads if is_int(
        row.get("Id"), saved_id_start + 1, saved_id_end,
    )]
    first_run_ids = [row.get("Id") for row in first_run_squads]
    if (any(not is_int(saved_id, saved_id_start + 1, saved_id_end)
            for saved_id in first_run_ids) or
            first_run_ids != sorted(set(first_run_ids))):
        raise ValueError("Unity first-run setup created invalid SavedSquad identities")
    human_squads = [row for row in first_run_squads if row.get("Side") == human_side]
    if (len(human_squads) != 2 or
            sorted(sorted(ship.get("ShipType") for ship in row.get("Ships", []))
                   for row in human_squads) != [["Gunship"], ["Scout"]]):
        raise ValueError("Unity first-run roster has an unsupported human opening fleet")
    progress["SavedSquadId"] = saved_id_end

    # Pluto I removes its opening Scout with EndKill(), which returns that
    # physical ship without recording a FleetShip loss. The ending then adds
    # the campaign rewards before expanding and creating SavedSquads.
    def available_ship(type_name: str, reserved: set[int] | None = None) -> dict:
        assigned = {
            member.get("FleetId") for squad in squads
            for member in squad.get("Ships", []) if isinstance(member, dict)
        }
        assigned.update(reserved or ())
        ship_type = type_values[type_name]
        return next((row for row in fleet if row["t"] == ship_type and
                     row["d"] == 0 and row["i"] not in assigned), None)

    opening_gunship = next(row for row in human_squads
                           if row["Ships"][0]["ShipType"] == "Gunship")
    gunship_replacement = available_ship("Gunship")
    if gunship_replacement is None:
        raise ValueError("Unity Pluto I completion cannot reinforce its opening Gunship")
    opening_gunship["Ships"].append({
        "FleetId": gunship_replacement["i"], "ShipType": "Gunship",
        "Offset": {"x": gunship_offsets[1][0] * 2,
                   "y": gunship_offsets[1][1] * 2},
    })
    opening_gunship["Ships"][0]["Offset"] = {
        "x": gunship_offsets[0][0] * 2,
        "y": gunship_offsets[0][1] * 2,
    }

    number = progress.get("HumanCampaignSavedSquadNumber")
    if not is_int(number, 0, (1 << 31) - 3):
        raise ValueError("Unity Pluto I saved-squad name counter is invalid")
    number += 2  # SetupFirstTimePlayingHumanCampaign builds Scout, then Gunship.
    next_saved_id = saved_id_end + 1
    for type_name, count in built:
        members = []
        reserved = set()
        for _ in range(count):
            ship = available_ship(type_name, reserved)
            if ship is None:
                raise ValueError(
                    f"Unity Pluto I completion lacks an available {type_name} FleetShip"
                )
            members.append({
                "FleetId": ship["i"], "ShipType": type_name,
                "Offset": ({"x": 0, "y": 0} if count == 1 else {
                    "x": gunship_offsets[len(members)][0] * 2,
                    "y": gunship_offsets[len(members)][1] * 1.5,
                }),
            })
            reserved.add(ship["i"])
        squads.append({
            "Id": next_saved_id, "Side": human_side,
            "Name": f"Squad #{number}",
            "Color": {"r": 0, "g": 0, "b": 0, "a": 0},
            "StartingPosition": {"x": 0, "y": 0},
            "CeaseFire": False, "IsMatchingSpeed": False,
            "ChosenShootingStrategy": "First Seen",
            "Stats": {"BattlesFought": 0}, "Ships": members,
        })
        next_saved_id += 1
        number += 1
    progress["FleetId"] = next_fleet_id - 1
    progress["SavedSquadId"] = next_saved_id - 1
    progress["HumanCampaignSavedSquadNumber"] = number
    return squads, fleet


def _campaign_simulate_pluto2_completion(
    squads: list[dict], fleet: list[dict], progress: dict, human_side: int,
) -> tuple[list[dict], list[dict]]:
    """Apply Pluto II's source-authored fleet and saved-squad rewards."""
    root = Path(__file__).resolve().parents[2]
    source = (root / "Scripts/Levels/Level.Campaign.Endings.cs").read_text(
        encoding="utf-8-sig",
    )
    match = re.search(r"public\s+void\s+Pluto2Ending\s*\([^)]*\)\s*\{", source)
    if match is None:
        raise ValueError("Unity Pluto II completion method is unavailable")
    method = _csharp_block_text(source, source.find("{", match.start(), match.end()))
    added = [(name, int(count)) for name, count in re.findall(
        r"CurrentShips\.AddShipsToFleet\(ConfigData\.ShipTypes\.(\w+),\s*(\d+)\)", method,
    )]
    built = [(name, int(count)) for name, count in re.findall(
        r"CurrentShips\.BuildNewSquad\([^;]*?Configuration\.HumanSide,\s*"
        r"ShipTypes\.(\w+),\s*(\d+)\)", method,
    )]
    if (added != [("Scout", 1), ("Frigate", 3), ("Dreadnought", 3)] or
            built != [("Dreadnought", 3), ("Frigate", 3), ("Scout", 1)]):
        raise ValueError("Unity Pluto II completion rewards changed")

    gameplay = (root / "Scripts/ConfigData.Gameplay.cs").read_text(encoding="utf-8-sig")
    base = re.search(r"Vector2\s+ShipOffset\s*=\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)", gameplay)
    fox = re.search(r"const\s+float\s+FOX\s*=\s*([\d.]+)", gameplay)
    foy = re.search(r"const\s+float\s+FOY\s*=\s*([\d.]+)", gameplay)
    medium = re.search(r"MediumShips\s*=\s*new HashSet<ShipTypes>\s*\{([^}]+)\}", gameplay)
    large = re.search(r"LargeShips\s*=\s*new HashSet<ShipTypes>\s*\{([^}]+)\}", gameplay)
    if not base or not fox or not foy or not medium or not large:
        raise ValueError("Unity saved-squad formation source is unavailable")
    medium_types = set(re.findall(r"ShipTypes\.(\w+)", medium.group(1)))
    large_types = set(re.findall(r"ShipTypes\.(\w+)", large.group(1)))
    formations = {}
    for name in ("GeneratedSquadFormationOffsets2x2", "GeneratedSquadFormationOffsets2x2Large",
                 "GeneratedSquadFormationOffsets4x4Medium"):
        match = re.search(rf"{name}\s*=\s*\{{(.*?)\}};", gameplay, re.DOTALL)
        if not match:
            raise ValueError(f"Unity {name} formation source is unavailable")
        expressions = re.findall(
            r"ShipOffset\s*\*\s*new Vector2\(\s*([^,]+),\s*([^)]+)\)", match.group(1),
        )
        values = {"FOX": float(fox.group(1)), "FOY": float(foy.group(1))}
        def component(expression):
            expression = re.sub(r"(?<=\d)f\b", "", expression.strip())
            node = ast.parse(expression, mode="eval").body
            def visit(item):
                if isinstance(item, ast.Constant) and type(item.value) in (int, float):
                    return float(item.value)
                if isinstance(item, ast.Name) and item.id in values:
                    return values[item.id]
                if isinstance(item, ast.UnaryOp) and isinstance(item.op, (ast.USub, ast.UAdd)):
                    result = visit(item.operand)
                    return -result if isinstance(item.op, ast.USub) else result
                if isinstance(item, ast.BinOp) and isinstance(item.op, (ast.Mult, ast.Div, ast.Add, ast.Sub)):
                    left, right = visit(item.left), visit(item.right)
                    if isinstance(item.op, ast.Mult): return left * right
                    if isinstance(item.op, ast.Div) and right: return left / right
                    if isinstance(item.op, ast.Add): return left + right
                    if isinstance(item.op, ast.Sub): return left - right
                raise ValueError("Unity formation expression is unsupported")
            return visit(node)
        formations[name] = [[float(base.group(1)) * component(x) * 2,
                             float(base.group(2)) * component(y) * 1.5]
                            for x, y in expressions]

    types = _source_ship_type_values()
    if any(name not in types for name, _ in added):
        raise ValueError("Unity Pluto II completion names an unknown ship type")
    ids = [row.get("i") for row in fleet if isinstance(row, dict)]
    frontier = progress.get("FleetId")
    if (not is_int(frontier, 0, (1 << 63) - 100) or
            any(not is_int(value, -(1 << 63), (1 << 63) - 1) for value in ids) or
            len(ids) != len(set(ids)) or (ids and frontier < max(ids))):
        raise ValueError("Unity Pluto II FleetShip identity frontier is invalid")
    next_fleet = frontier + 1
    for name, count in added:
        for _ in range(count):
            fleet.append({"i": next_fleet, "t": types[name], "d": 0})
            next_fleet += 1

    number = progress.get("HumanCampaignSavedSquadNumber")
    saved_id = progress.get("SavedSquadId")
    if not is_int(number, 0, (1 << 31) - 10) or not is_int(saved_id, 0, (1 << 31) - 10):
        raise ValueError("Unity Pluto II saved-squad counters are invalid")
    def available(ship_type, used):
        assigned = {member.get("FleetId") for row in squads for member in row.get("Ships", [])}
        assigned.update(used)
        return next((row for row in fleet if row["t"] == types[ship_type] and
                     row["d"] == 0 and row["i"] not in assigned), None)
    next_saved = saved_id + 1
    for ship_type, count in built:
        formation = (
            "GeneratedSquadFormationOffsets4x4Medium" if ship_type in medium_types else
            "GeneratedSquadFormationOffsets2x2Large" if ship_type in large_types else
            "GeneratedSquadFormationOffsets2x2"
        )
        offsets = formations[formation]
        used, members = set(), []
        for index in range(count):
            row = available(ship_type, used)
            if row is None:
                raise ValueError(f"Unity Pluto II completion lacks an available {ship_type} FleetShip")
            used.add(row["i"])
            offset = [0.0, 0.0] if count == 1 else offsets[index]
            members.append({"FleetId": row["i"], "ShipType": ship_type,
                            "Offset": {"x": offset[0], "y": offset[1]}})
        squads.append({"Id": next_saved, "Side": human_side, "Name": f"Squad #{number}",
                       "Color": {"r": 0, "g": 0, "b": 0, "a": 0},
                       "StartingPosition": {"x": 0, "y": 0}, "CeaseFire": False,
                       "IsMatchingSpeed": False, "ChosenShootingStrategy": "First Seen",
                       "Stats": {"BattlesFought": 0}, "Ships": members})
        next_saved += 1
        number += 1
    progress["FleetId"] = next_fleet - 1
    progress["SavedSquadId"] = next_saved - 1
    progress["HumanCampaignSavedSquadNumber"] = number
    return squads, fleet


def _campaign_simulate_pluto3_completion(
    fleet: list[dict], progress: dict,
) -> list[dict]:
    """Apply Pluto III's fixed FleetShip rewards before Pluto IV."""
    root = Path(__file__).resolve().parents[2]
    source = (root / "Scripts/Levels/Level.Campaign.Endings.cs").read_text(
        encoding="utf-8-sig",
    )
    match = re.search(r"public\s+void\s+Pluto3Ending\s*\([^)]*\)\s*\{", source)
    if match is None:
        raise ValueError("Unity Pluto III completion method is unavailable")
    method = _csharp_block_text(source, source.find("{", match.start(), match.end()))
    added = [(name, int(count)) for name, count in re.findall(
        r"CurrentShips\.AddShipsToFleet\(ConfigData\.ShipTypes\.(\w+),\s*(\d+)\)",
        method,
    )]
    if added != [("Frigate", 2), ("Dreadnought", 1)]:
        raise ValueError("Unity Pluto III completion rewards changed")
    types = _source_ship_type_values()
    frontier = progress.get("FleetId")
    fleet_ids = [row.get("i") for row in fleet if isinstance(row, dict)]
    if (not is_int(frontier, 0, (1 << 63) - 100) or
            any(not is_int(value, -(1 << 63), (1 << 63) - 1)
                for value in fleet_ids) or
            len(fleet_ids) != len(set(fleet_ids)) or
            (fleet_ids and frontier < max(fleet_ids))):
        raise ValueError("Unity Pluto III FleetShip identity frontier is invalid")
    next_id = frontier + 1
    for name, count in added:
        if name not in types:
            raise ValueError(f"Unity Pluto III completion names unknown ship type {name}")
        for _ in range(count):
            fleet.append({"i": next_id, "t": types[name], "d": 0})
            next_id += 1
    progress["FleetId"] = next_id - 1
    return fleet


def _source_gunship_pair_offsets(gameplay: str) -> list[list[float]]:
    """Resolve the two small-ship formation positions from Unity source."""
    ship_offset = re.search(
        r"Vector2\s+ShipOffset\s*=\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)",
        gameplay,
    )
    fox = re.search(r"const\s+float\s+FOX\s*=\s*([\d.]+)", gameplay)
    foy = re.search(r"const\s+float\s+FOY\s*=\s*([\d.]+)", gameplay)
    array = re.search(
        r"GeneratedSquadFormationOffsets2x2\s*=\s*\{(.*?)\};",
        gameplay, re.S,
    )
    small_ships = re.search(
        r"SmallShips\s*=\s*new HashSet<ShipTypes>\s*\{([^}]+)\}",
        gameplay,
    )
    if (ship_offset is None or fox is None or foy is None or array is None or
            small_ships is None or "ShipTypes.Gunship" not in small_ships.group(1)):
        raise ValueError("Unity two-Gunship formation source is unavailable")
    factors = re.findall(
        r"ShipOffset\s*\*\s*new Vector2\(\s*([^,]+),\s*([^)]+)\)",
        array.group(1),
    )
    if len(factors) < 2:
        raise ValueError("Unity two-Gunship formation source is incomplete")
    constants = {"FOX": float(fox.group(1)), "FOY": float(foy.group(1))}

    def evaluate(expression: str) -> float:
        node = ast.parse(re.sub(r"(?<=\d)f\b", "", expression.strip()), mode="eval").body
        def visit(value):
            if isinstance(value, ast.Constant) and type(value.value) in (int, float):
                return float(value.value)
            if isinstance(value, ast.Name) and value.id in constants:
                return constants[value.id]
            if isinstance(value, ast.UnaryOp) and isinstance(value.op, (ast.UAdd, ast.USub)):
                result = visit(value.operand)
                return result if isinstance(value.op, ast.UAdd) else -result
            if isinstance(value, ast.BinOp) and isinstance(value.op, (ast.Add, ast.Sub, ast.Mult, ast.Div)):
                left, right = visit(value.left), visit(value.right)
                if isinstance(value.op, ast.Add): return left + right
                if isinstance(value.op, ast.Sub): return left - right
                if isinstance(value.op, ast.Mult): return left * right
                if right != 0: return left / right
            raise ValueError("Unity two-Gunship formation expression is unsupported")
        return visit(node)

    base = [float(ship_offset.group(1)), float(ship_offset.group(2))]
    return [[base[0] * evaluate(x), base[1] * evaluate(y)] for x, y in factors[:2]]


def _csharp_block_text(source: str, opening: int) -> str:
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening + 1:index]
    raise ValueError("Unity source method is unterminated")


def vector(value: object, label: str) -> list[float]:
    """Read Unity's Vector2 object, preserving exact authored float values."""
    if (not isinstance(value, dict) or set(value) != {"x", "y"} or
            any(type(value[axis]) not in (int, float) or
                not math.isfinite(value[axis]) for axis in ("x", "y"))):
        raise ValueError(f"native source {label} must be a complete finite Unity Vector2")
    return [value["x"], value["y"]]


def _campaign_levels_for_scene(scene: dict) -> tuple[dict, ...]:
    levels = scene.get("campaign_level_options")
    if levels is None:
        return load_original_campaign_levels()
    if (not isinstance(levels, (list, tuple)) or len(levels) != 12 or
            any(not isinstance(level, dict) for level in levels)):
        raise ValueError("Campaign source has malformed database LevelOptions")
    return tuple(levels)


def campaign_database_roster(scene: dict, save_directory: Path) -> list[dict]:
    """Build the native saved-squad roster from the source campaign DB dump."""
    directory = save_directory.resolve(strict=True)
    if not directory.is_dir():
        raise ValueError("Campaign save source must be a directory")
    squad_path = directory / "campaign_saved_squads_data.json"
    fleet_path = directory / "campaign_fleet_data.json"
    campaign_levels_path = directory / "campaign_levels_data.json"
    starting_settings_path = directory / "starting-settings.json"
    configuration_path = directory / "configuration.json"
    ship_stats_path = directory / "ship-stats.json"
    manifest_path = directory / "bees-unity-export.json"
    progress_path = directory / "user_progress.json"
    paths = [squad_path, fleet_path, campaign_levels_path]
    if starting_settings_path.exists():
        paths.append(starting_settings_path)
    if configuration_path.exists():
        paths.append(configuration_path)
    if ship_stats_path.exists():
        paths.append(ship_stats_path)
    if progress_path.exists():
        paths.append(progress_path)
    if manifest_path.exists():
        paths.append(manifest_path)
    if any(path.is_symlink() or not path.is_file() for path in paths):
        raise ValueError("Campaign save source must contain regular database files")

    payloads = {}
    for path in paths:
        limit = (CAMPAIGN_SAVE_MANIFEST_LIMIT if path == manifest_path
                 else CAMPAIGN_SAVE_FILE_LIMIT)
        if path.stat().st_size > limit:
            raise ValueError(f"Campaign save source exceeds its size limit: {path.name}")
        payload = path.read_bytes()
        if len(payload) > limit:
            raise ValueError(f"Campaign save source exceeds its size limit: {path.name}")
        payloads[path] = payload
    squads = json.loads(payloads[squad_path].decode("utf-8-sig"))
    fleet = json.loads(payloads[fleet_path].decode("utf-8-sig"))
    if not isinstance(json.loads(
            payloads[campaign_levels_path].decode("utf-8-sig")), dict):
        raise ValueError("Campaign LevelOptions data must be a JSON object")
    progress = (json.loads(payloads[progress_path].decode("utf-8-sig"))
                if progress_path in payloads else None)
    has_saved_progress = progress is not None
    # Unity overlays every object save on UserProgressData's current defaults
    # before PlayCampaign checks HasStartedHumanCampaign. Older checked-in
    # saves legitimately omit that field and therefore still enter the exact
    # first-run setup path even when they contain unrelated old SavedSquads.
    if progress is not None and not isinstance(progress, dict):
        raise ValueError("Campaign progress data must be an object")
    progress = {
        **_campaign_default_progress(),
        **(progress if isinstance(progress, dict) else {}),
    }
    starting_settings = (json.loads(payloads[starting_settings_path].decode("utf-8-sig"))
                         if starting_settings_path in payloads else None)
    if starting_settings is not None and not isinstance(starting_settings, dict):
        raise ValueError("Campaign starting settings must be a JSON object")
    source_configuration = None
    if configuration_path in payloads:
        source_configuration = json.loads(
            payloads[configuration_path].decode("utf-8-sig"),
        )
        if not isinstance(source_configuration, dict):
            raise ValueError("Campaign source configuration must be a JSON object")
        human_side = source_configuration.get("HumanSide")
        bee_side = source_configuration.get("BeeSide")
        rotation = source_configuration.get("RotationMultiplier")
        if (type(human_side) is not int or human_side not in (1, 2) or
                type(bee_side) is not int or bee_side not in (1, 2) or
                human_side == bee_side or
                type(rotation) is not int or not 1 <= rotation <= (1 << 31) - 1):
            raise ValueError("Campaign global configuration has invalid faction or rotation settings")
    source_ship_stats = None
    if ship_stats_path in payloads:
        source_ship_stats = json.loads(payloads[ship_stats_path].decode("utf-8-sig"))
        if not isinstance(source_ship_stats, list):
            raise ValueError("Campaign source ship stats must be an array")
    if (not isinstance(squads, list) or not isinstance(fleet, list) or
            (progress is not None and not isinstance(progress, dict))):
        raise ValueError("Campaign saved squads, fleet or progress data is malformed")
    if source_configuration is not None:
        campaign_sides = {
            source_configuration["HumanSide"], source_configuration["BeeSide"],
        }
        if any(not isinstance(squad, dict) or
               type(squad.get("Side")) is not int or squad.get("Side") not in campaign_sides
               for squad in squads):
            raise ValueError("Campaign saved squad faction disagrees with global configuration")
    if len(squads) > CAMPAIGN_SAVE_RECORD_LIMIT or len(fleet) > CAMPAIGN_SAVE_RECORD_LIMIT:
        raise ValueError("Campaign save source exceeds the native roster record limit")
    if manifest_path.exists():
        manifest = json.loads(payloads[manifest_path].decode("utf-8-sig"))
        if (not isinstance(manifest, dict) or
                set(manifest) != {"schema_version", "kind", "files_sha256"} or
                manifest.get("schema_version") != 1 or
                manifest.get("kind") != "bees_unity_save_export" or
                not isinstance(manifest.get("files_sha256"), dict)):
            raise ValueError("Campaign save manifest is not a Unity save export")
        hashes = manifest["files_sha256"]
        for path in (squad_path, fleet_path, campaign_levels_path,
                     starting_settings_path, configuration_path,
                     ship_stats_path, progress_path):
            if path not in payloads:
                continue
            expected = hashes.get(path.name)
            if (not isinstance(expected, str) or
                    re.fullmatch(r"[0-9a-f]{64}", expected) is None or
                    hashlib.sha256(payloads[path]).hexdigest() != expected):
                raise ValueError(f"Campaign save export hash mismatch: {path.name}")

    # Shared campaign LevelOptions can lag the runtime catalog in old SQL
    # dumps. Consume the database settings while keeping mission-to-map
    # identity owned by CampaignMissionCatalog.cs.
    catalog = load_original_campaign_catalog(campaign_levels_path)
    scene["campaign_level_options"] = load_original_campaign_levels(
        campaign_levels_path, [row["map_index"] for row in catalog],
    )

    ship_types = _source_ship_type_values()
    source_ship_stat_types = _source_ship_stat_type_values()
    source_stats_by_type = {}
    if source_ship_stats is not None:
        for entry in source_ship_stats:
            source_ship_type = (source_ship_stat_types.get(entry.get("ShipType"))
                                if isinstance(entry, dict) else None)
            if (not isinstance(entry, dict) or
                    source_ship_type not in ship_types.values() or
                    not is_int(entry.get("Health"), 1, (1 << 31) - 1) or
                    not is_int(entry.get("Sight"), 0, (1 << 31) - 1) or
                    not is_int(entry.get("Tsv"), 0, (1 << 31) - 1) or
                    type(entry.get("Speed")) not in (int, float) or
                    not math.isfinite(entry["Speed"]) or entry["Speed"] < 0):
                raise ValueError("Campaign source ship stats contain an invalid hull row")
            ship_type = source_ship_type
            if ship_type in source_stats_by_type:
                raise ValueError("Campaign source ship stats repeat a ship type")
            source_stats_by_type[ship_type] = entry
    hull_rows = read(Path(__file__).resolve().parents[1] / "assets" /
                     "unity-freeplay-hulls.json").get("ships")
    if not isinstance(hull_rows, list):
        raise ValueError("Native campaign has no source hull catalog")
    # Unity instantiates the hull from FleetShip.Type; Squad.Side controls
    # ownership and does not change the source ship's hull/stat block.
    hulls_by_type = {}
    for hull in hull_rows:
        if not isinstance(hull, dict):
            continue
        ship_type = hull.get("ship_type")
        if ship_type in hulls_by_type:
            raise ValueError("Native campaign hull catalog has duplicate ship types")
        hulls_by_type[ship_type] = hull
    if source_ship_stats is not None:
        for ship_type, hull in hulls_by_type.items():
            stats = source_stats_by_type.get(ship_type)
            if stats is None:
                raise ValueError("Campaign global ship stats omit a native campaign hull")
            sight = hull.get("sight")
            values = (
                (hull.get("max_health"), stats["Health"]),
                (hull.get("max_tsv"), stats["Tsv"]),
                (hull.get("base_speed"), stats["Speed"]),
                (sight.get("source_sight") if isinstance(sight, dict) else None,
                 stats["Sight"]),
            )
            if any(
                    type(native_value) not in (int, float) or
                    not math.isfinite(native_value) or
                    abs(native_value - source_value) > 1e-6
                    for native_value, source_value in values):
                raise ValueError(
                    f"Native campaign hull {ship_type} disagrees with global Unity ship stats"
                )
    health_by_type = {
        ship_type: stats["Health"]
        for ship_type, stats in source_stats_by_type.items()
    }
    fleet_by_id = {}
    signed_min, signed_max = -(1 << 63), (1 << 63) - 1
    for ship in fleet:
        if (not isinstance(ship, dict) or
                not is_int(ship.get("i"), signed_min, signed_max) or
                ship["i"] in fleet_by_id or
                not is_int(ship.get("t"), 0, len(ship_types) - 1) or
                not is_int(ship.get("d"), 0, 1)):
            raise ValueError("Campaign fleet database has an invalid or duplicate FleetShip")
        fleet_by_id[ship["i"]] = ship

    targeting_context = scene.get("targeting_context")
    configured_human_side = (source_configuration.get("HumanSide")
                             if isinstance(source_configuration, dict) else None)
    targeting_side = (targeting_context.get("user_side")
                      if isinstance(targeting_context, dict) else None)
    mission_id = scene.get("source_level_options_id")
    first_run_campaign = (
        type(mission_id) is int and 0 <= mission_id <= 11 and
        isinstance(progress, dict) and
        progress.get("HasStartedHumanCampaign") is False and
        progress.get("CurrentHumanCampaignLevel") == 0 and
        (configured_human_side in (1, 2) or targeting_side in (1, 2)))
    if first_run_campaign:
        if not has_saved_progress:
            progress = _campaign_default_progress()
        if not fleet:
            fleet = _campaign_default_fleet(
                starting_settings, progress, not has_saved_progress,
            )
        elif not has_saved_progress:
            fleet_frontier = max(
                (row.get("i", 0) for row in fleet if isinstance(row, dict)),
                default=progress["FleetId"],
            )
            if is_int(fleet_frontier, progress["FleetId"], (1 << 63) - 1):
                progress["FleetId"] = fleet_frontier
        player_side = (configured_human_side if configured_human_side in (1, 2)
                       else targeting_side)
        if player_side not in (1, 2):
            raise ValueError("First-run campaign bootstrap has no configured HumanSide")
        # SetupFirstTimePlayingHumanCampaign appends its source squads to the
        # existing database array; preserve any unrelated legacy entries and
        # let the normal SavedSquad ID checks reject inconsistent counters.
        first_run_squad_id_start = progress.get("SavedSquadId")
        generated_squads, first_run_squad_id_end = _campaign_first_run_saved_squads(
            progress, fleet, player_side,
        )
        squads.extend(generated_squads)
        progress["SavedSquadId"] = first_run_squad_id_end
        if mission_id >= 1:
            squads, fleet = _campaign_simulate_pluto1_completion(
                squads, fleet, progress, player_side,
                (first_run_squad_id_start, first_run_squad_id_end),
            )
        if mission_id >= 2:
            squads, fleet = _campaign_simulate_pluto2_completion(
                squads, fleet, progress, player_side,
            )
        if mission_id >= 3:
            fleet = _campaign_simulate_pluto3_completion(fleet, progress)
    fleet_by_id = {ship["i"]: ship for ship in fleet}

    loaded_ids = {
        squad.get("saved_squad_id") for squad in scene.get("squads", [])
        if isinstance(squad, dict) and squad.get("member_ids") and
        is_int(squad.get("saved_squad_id"), 1, (1 << 63) - 1)
    }
    saved_squad_id_offset = 1 if scene.get("schema_version", 0) >= 73 else 0
    source_saved_squad_min = 0 if saved_squad_id_offset else 1
    source_saved_squad_max = (1 << 63) - 1 - saved_squad_id_offset
    roster = []
    saved_ids, member_ids = set(), set()
    for order, squad in enumerate(squads):
        if (not isinstance(squad, dict) or
                not is_int(squad.get("Id"), source_saved_squad_min,
                           source_saved_squad_max) or
                squad["Id"] + saved_squad_id_offset in saved_ids or
                not is_int(squad.get("Side"), 1, 2) or
                not isinstance(squad.get("Ships"), list) or
                len(squad["Ships"]) > 64):
            raise ValueError("Campaign saved-squad database has an invalid or duplicate squad")
        # Schema 73 maps Unity's first durable ID 0 to native ID 1. Preserve
        # older captures' original positive IDs under their original contract.
        native_saved_squad_id = squad["Id"] + saved_squad_id_offset
        saved_ids.add(native_saved_squad_id)
        stats = squad.get("Stats")
        battles = stats.get("BattlesFought") if isinstance(stats, dict) else None
        if not is_int(battles, 0, (1 << 31) - 1):
            raise ValueError("Campaign saved-squad database has invalid battle statistics")
        color = squad.get("Color")
        if (not isinstance(color, dict) or
                any(type(color.get(axis)) not in (int, float) or
                    not math.isfinite(color[axis]) or not 0 <= color[axis] <= 1
                    for axis in ("r", "g", "b", "a"))):
            raise ValueError("Campaign saved-squad database has an invalid color")
        strategy = squad.get("ChosenShootingStrategy")
        if (not isinstance(strategy, str) or not strategy or
                type(squad.get("CeaseFire")) is not bool or
                type(squad.get("IsMatchingSpeed")) is not bool):
            raise ValueError("Campaign saved-squad database has invalid squad settings")
        custom_color = any(color[axis] != 0 for axis in ("r", "g", "b", "a"))
        ships = []
        for member in squad["Ships"]:
            fleet_id = member.get("FleetId") if isinstance(member, dict) else None
            type_name = member.get("ShipType") if isinstance(member, dict) else None
            if (not is_int(fleet_id, signed_min, signed_max) or
                    fleet_id in member_ids or type_name not in ship_types):
                raise ValueError("Campaign saved squad contains an invalid ship reference")
            member_ids.add(fleet_id)
            ship_type = ship_types[type_name]
            fleet_ship = fleet_by_id.get(fleet_id)
            if fleet_ship is None:
                raise ValueError(
                    f"Campaign saved squad references missing FleetShip {fleet_id}"
                )
            if fleet_ship["t"] != ship_type:
                raise ValueError("Campaign saved squad ship type disagrees with its FleetShip")
            hull = hulls_by_type.get(ship_type)
            if not isinstance(hull, dict):
                raise ValueError("Campaign saved squad ship has no faction hull contract")
            if source_ship_stats is not None and ship_type not in health_by_type:
                raise ValueError("Campaign global ship stats omit a saved fleet ship type")
            max_health = health_by_type.get(ship_type, hull.get("max_health"))
            if not is_int(max_health, 1, (1 << 31) - 1):
                raise ValueError("Campaign saved squad ship has no faction hull contract")
            dead = fleet_ship["d"] == 1
            ships.append({
                "fleet_ship_id": fleet_id,
                "ship_type": ship_type,
                "is_dead": dead,
                "health": 0 if dead else max_health,
                "max_health": max_health,
                "offset": vector(member.get("Offset"), "saved squad ship offset"),
            })
        entry = {
            "saved_squad_id": native_saved_squad_id,
            "saved_squad_order": order,
            "side": squad["Side"],
            "battles_fought": battles,
            "name": squad.get("Name") if isinstance(squad.get("Name"), str) else None,
            "shooting_strategy": strategy,
            "cease_fire": squad["CeaseFire"],
            # SavedSquad.ToJson does not serialize runtime-only IsSetToChase.
            "should_chase": False,
            "is_matching_speed": squad["IsMatchingSpeed"],
            "has_custom_color": custom_color,
            "is_loaded_into_level": native_saved_squad_id in loaded_ids,
            "ships": ships,
        }
        if custom_color:
            entry["custom_color"] = color
        roster.append(entry)

    # The Pluto setup methods select persisted squads by source composition.
    # Derive transient loaded state from those methods and the SQL roster;
    # physical captures, when present, only cross-check the result.
    if scene.get("source_level_options_id") in (0, 1):
        targeting = scene.get("targeting_context")
        player_side = (source_configuration.get("HumanSide")
                       if isinstance(source_configuration, dict) else
                       targeting.get("user_side") if isinstance(targeting, dict) else None)
        if player_side in (1, 2):
            source_view = {**scene, "saved_squad_roster": roster}
            if scene.get("source_level_options_id") == 0:
                loaded = _source_pluto_anomaly_starting_squads(source_view, player_side)
            else:
                loaded = _source_pluto_reinforcements_starting_squads(
                    source_view, player_side,
                )
            loaded_ids = set(loaded)
            for row in roster:
                row["is_loaded_into_level"] = row["saved_squad_id"] in loaded_ids

    # The database is the authored roster source. A physical Unity capture
    # may be supplied for parity checking, but is never needed to construct
    # this persistent campaign data.
    captured_roster = scene.get("saved_squad_roster")
    if captured_roster is not None:
        if not isinstance(captured_roster, list):
            raise ValueError("Source Level saved-squad roster must be an array")
        captured_by_id = {row.get("saved_squad_id"): row for row in captured_roster
                          if isinstance(row, dict)}
        if len(captured_by_id) != len(captured_roster):
            raise ValueError("Source Level has malformed or duplicate saved-squad identities")
        extra_ids = set(captured_by_id) - saved_ids
        if extra_ids:
            # Uranus III creates three Barges and a new persistent SavedSquad
            # in its source setup method. It is absent from the pre-mission
            # SQL roster by design; validate that one code-authored addition
            # against the same durable ID frontiers before carrying it into
            # the native campaign roster.
            progress_counters = progress if isinstance(progress, dict) else {}
            source_barge_id = progress_counters.get("SavedSquadId")
            source_fleet_id = progress_counters.get("FleetId")
            squad_number = progress_counters.get("HumanCampaignSavedSquadNumber")
            player_side = (source_configuration.get("HumanSide")
                           if isinstance(source_configuration, dict) else
                           targeting_context.get("user_side")
                           if isinstance(targeting_context, dict) else None)
            source = (Path(__file__).resolve().parents[2] /
                      "Scripts/Levels/Level.Campaign.Uranus3.cs").read_text(
                          encoding="utf-8-sig")
            barge_add = re.findall(
                r"CurrentShips\.AddShipsToFleet\(ConfigData\.ShipTypes\.Barge,\s*(\d+)\)",
                source,
            )
            if (mission_id != 11 or len(extra_ids) != 1 or
                    barge_add != ["3"] or
                    re.search(r"BuildNewSquad\([^;]*?ShipTypes\.Barge,\s*3\s*\)",
                              source, re.S) is None or
                    not is_int(source_barge_id, 0, (1 << 63) - 3) or
                    not is_int(source_fleet_id, 0, (1 << 63) - 4) or
                    not is_int(squad_number, 0, (1 << 31) - 1) or
                    player_side not in (1, 2)):
                raise ValueError("Campaign DB and source Level contain different saved-squad identities")
            created_id = source_barge_id + 2
            created = captured_by_id[created_id] if created_id in extra_ids else None
            expected_fleet_ids = list(range(source_fleet_id + 1,
                                            source_fleet_id + 4))
            if (created is None or
                    created.get("order", created.get("saved_squad_order")) != len(roster) or
                    created.get("side") != player_side or
                    created.get("battles_fought") != 0 or
                    created.get("name") != f"Squad #{squad_number}" or
                    created.get("shooting_strategy_id") != 1 or
                    created.get("cease_fire") is not False or
                    created.get("should_chase") is not False or
                    created.get("is_matching_speed") is not False or
                    created.get("custom_color_rgb") is not None or
                    created.get("is_loaded_into_level") is not True or
                    not isinstance(created.get("ships"), list) or
                    len(created["ships"]) != 3 or
                    [ship.get("fleet_ship_id") for ship in created["ships"]] !=
                        expected_fleet_ids or
                    any(ship.get("ship_type") != ship_types.get("Barge") or
                        ship.get("is_dead") is not False or
                        ship.get("health") != hulls_by_type[0].get("max_health") or
                        ship.get("max_health") != hulls_by_type[0].get("max_health")
                        for ship in created["ships"])):
                raise ValueError("Uranus III source-created Barge squad disagrees with the campaign identity counters")
            roster.append({
                "saved_squad_id": created_id,
                "saved_squad_order": len(roster),
                "side": player_side,
                "battles_fought": 0,
                "name": f"Squad #{squad_number}",
                "shooting_strategy": "First Seen",
                "cease_fire": False,
                "should_chase": False,
                "is_matching_speed": False,
                "has_custom_color": False,
                "is_loaded_into_level": True,
                "ships": [{
                    "fleet_ship_id": ship["fleet_ship_id"],
                    "ship_type": ship_types["Barge"],
                    "is_dead": False,
                    "health": ship["health"],
                    "max_health": ship["max_health"],
                    "offset": ship["offset"],
                } for ship in created["ships"]],
            })
            saved_ids.add(created_id)
        if set(captured_by_id) != saved_ids:
            raise ValueError("Campaign DB and source Level contain different saved-squad identities")
        for row in roster:
            captured = captured_by_id[row["saved_squad_id"]]
            members = captured.get("ships")
            source_members = row["ships"]
            signature = lambda ships: sorted((
                ship.get("fleet_ship_id"), ship.get("ship_type"), ship.get("is_dead")
            ) for ship in ships if isinstance(ship, dict))
            if (captured.get("side") != row["side"] or
                    captured.get("saved_squad_order", captured.get("order")) !=
                    row["saved_squad_order"] or
                    captured.get("battles_fought") != row["battles_fought"] or
                    captured.get("is_loaded_into_level") != row["is_loaded_into_level"] or
                    not isinstance(members, list) or
                    signature(members) != signature(source_members)):
                raise ValueError("Campaign DB and source Level disagree on saved-squad state")
    if isinstance(progress, dict):
        scene["_source_campaign_progress"] = {
            key: progress.get(key) for key in (
                "FleetId", "SavedSquadId", "HumanCampaignSavedSquadNumber",
            )
        }
    return roster


def collision_stage(matrix: dict, palette: dict, scene: dict) -> dict:
    rows = matrix.get("rows")
    if (matrix.get("schema_version") != 1 or
            not isinstance(rows, list) or len(rows) != 32 or
            any(not is_int(row, 0, (1 << 32) - 1) for row in rows)):
        raise ValueError("Unity physics layer matrix is not a complete 32-row source")
    for first, mask in enumerate(rows):
        for second in range(first + 1, 32):
            if bool(mask & (1 << second)) != bool(rows[second] & (1 << first)):
                raise ValueError("Unity collision layer matrix is asymmetric")
    source_prefabs = palette.get("prefab_numbers")
    if (palette.get("schema_version") != 1 or
            palette.get("stage_name") != scene.get("stage_name") or
            not isinstance(source_prefabs, list) or not source_prefabs or
            len(source_prefabs) > 1024 or
            any(not is_int(value, 1, 28) for value in source_prefabs) or
            not is_int(palette.get("asteroid_max_speed_exclusive"), 0, 100000)):
        raise ValueError("Stage asteroid palette does not match the original physical Level")
    stage = {
        "collision_matrix_rows": rows,
        "asteroid_prefab_numbers": source_prefabs,
    }
    shards = palette.get("shard_prefab_numbers")
    pieces = palette.get("piece_prefab_numbers")
    if (shards is None) != (pieces is None):
        raise ValueError("Stage asteroid palette has an incomplete fragment prefab pair")
    if shards is not None:
        if (not isinstance(shards, list) or not shards or len(shards) > 1024 or
                any(not is_int(value, 1, 28) for value in shards) or
                not isinstance(pieces, list) or not pieces or len(pieces) > 1024 or
                any(not is_int(value, 1, 18) for value in pieces)):
            raise ValueError("Stage asteroid fragment prefab lists are invalid")
        stage["shard_prefab_numbers"] = shards
        stage["piece_prefab_numbers"] = pieces
    return stage


def source_campaign_stage_palette(scene: dict, captured: dict | None = None) -> dict:
    """Use the captured Unity Stage palette, or its checked-in source import."""
    stage_name = scene.get("stage_name")
    if not isinstance(stage_name, str) or not stage_name:
        raise ValueError("Original campaign Level has no source Stage identity")
    if captured is not None:
        if (not isinstance(captured, dict) or
                captured.get("schema_version") != 1 or
                captured.get("stage_name") != stage_name):
            raise ValueError(
                "Captured Unity Stage asteroid palette does not match the original campaign Level"
            )
        # Older physical captures have only the collision-asteroid list.
        # Preserve Stage.Prefabs' exact ordered fragment lists whenever the
        # capture includes them; never silently accept only half the pair.
        shards = captured.get("shard_prefab_numbers")
        pieces = captured.get("piece_prefab_numbers")
        if (shards is None) != (pieces is None):
            raise ValueError("Captured Unity Stage has an incomplete fragment palette")
        if shards is not None:
            if (not isinstance(shards, list) or not shards or
                    any(not is_int(value, 1, 28) for value in shards) or
                    not isinstance(pieces, list) or not pieces or
                    any(not is_int(value, 1, 18) for value in pieces)):
                raise ValueError("Captured Unity Stage fragment palette is invalid")
        return captured

    environment_path = (Path(__file__).resolve().parents[1] / "assets" /
                        "unity-freeplay-environment.json")
    environment = read(environment_path)
    asteroids = environment.get("collision_asteroids")
    if not isinstance(asteroids, dict):
        raise ValueError("Native source Stage has no original collision-asteroid catalog")
    return {
        "schema_version": 1,
        "stage_name": stage_name,
        "prefab_numbers": asteroids.get("prefab_numbers"),
        "asteroid_max_speed_exclusive": asteroids.get("max_speed_exclusive"),
        "shard_prefab_numbers": asteroids.get("shard_prefab_numbers"),
        "piece_prefab_numbers": asteroids.get("piece_prefab_numbers"),
    }


def original_campaign_source_artifacts() -> tuple[Path, ...]:
    """Files that own original campaign authoring data and its native imports."""
    root = Path(__file__).resolve().parents[2]
    levels = root / "Scripts" / "Levels"
    sources = [
        root / "Scripts" / "Data" / "campaign_levels.json",
        root / "Scripts" / "Data" / "LevelData.cs",
        root / "Scripts" / "Data" / "LevelOptions.cs",
        root / "Scripts" / "ConfigData.Runtime.cs",
        root / "Scripts" / "ConfigData.Campaign.cs",
        root / "Scripts" / "ConfigData.Types.cs",
        root / "Scripts" / "ConfigData.Gameplay.cs",
        root / "Scripts" / "Utilities.Identities.cs",
        root / "Scripts" / "Ships.cs",
        levels / "CampaignMissionCatalog.cs",
        levels / "Level.Setup.cs",
        levels / "Level.RandomSquadSetup.cs",
        levels / "Level.Environment.cs",
        levels / "LevelConstructor.cs",
        levels / "CampaignScenarioDriver.cs",
        levels / "CampaignObjectiveRules.cs",
        levels / "Level.Campaign.Shared.cs",
        levels / "Level.Ending.cs",
        root / "Scripts" / "CampaignDialogueOverrides.cs",
        levels / "Titania1Minesweeper.cs",
        levels / "Titania2Beenoculars.cs",
        levels / "Titania2ReinforcementRouting.cs",
        levels / "Level.Titania2Enhancements.cs",
        levels / "TitaniaRouteState.cs",
        root / "Scripts" / "Data" / "AotJson.cs",
        root / "Scripts" / "Data" / "FleetData.cs",
        root / "Scripts" / "Data" / "FleetShip.cs",
        root / "Scripts" / "Data" / "SavedSquadsData.cs",
        root / "Scripts" / "Data" / "SavedSquad.cs",
        root / "Scripts" / "Data" / "SquadShip.cs",
        *sorted(levels.glob("Level.Campaign*.cs")),
        root / "native" / "assets" / "unity-freeplay-hulls.json",
        root / "native" / "assets" / "unity-freeplay-environment.json",
        root / "native" / "assets" / "unity-freeplay-maps.json",
        root / "native" / "assets" / "unity-freeplay-resource-layouts.json",
        root / "native" / "assets" / "unity-freeplay-mining.json",
        # Imported physical assets used when source campaign scenes are
        # converted into native map colliders and asteroid lifecycle data.
        root / "native" / "assets" / "asteroid-colliders.json",
        root / "native" / "assets" / "asteroid-fragments.json",
        root / "native" / "assets" / "box-obstacle-colliders.json",
        root / "native" / "assets" / "polygon-obstacle-colliders.json",
        root / "native" / "assets" / "projectile-colliders.json",
        root / "native" / "assets" / "unity-physics-matrix.json",
        # Campaign extraction and packaging are part of the authored result,
        # not merely invocation wrappers around this scene author.
        root / "native" / "tools" / "author_original_campaign_scene.py",
        root / "native" / "tools" / "author_original_campaign_from_sql.py",
        root / "native" / "tools" / "author_original_mission_collection.py",
        root / "native" / "tools" / "author_campaign.py",
        root / "native" / "tools" / "extract-unity-sql-save.py",
        root / "native" / "tools" / "author-titania2-waves.py",
        # Keep source import changes visible in receipts even before a
        # checked-in generated catalog is refreshed.
        root / "native" / "tools" / "import-unity-asteroid-colliders.mjs",
        root / "native" / "tools" / "import-unity-asteroid-fragments.mjs",
        root / "native" / "tools" / "import-unity-box-obstacle-colliders.mjs",
        root / "native" / "tools" / "import-unity-polygon-obstacle.mjs",
        root / "native" / "tools" / "import-unity-projectile-colliders.mjs",
        root / "native" / "tools" / "import-unity-freeplay-environment.mjs",
        # Fingerprint the direct parsers used by those source importers too;
        # changing their interpretation changes campaign terrain/layout data.
        root / "native" / "tools" / "unity-asteroid-colliders.mjs",
        root / "native" / "tools" / "unity-box-obstacle-colliders.mjs",
        root / "native" / "tools" / "unity-freeplay-maps.mjs",
        root / "native" / "tools" / "unity-freeplay-resource-layouts.mjs",
        root / "native" / "tools" / "native_campaign_catalog.py",
        Path(__file__).resolve(),
    ]
    unique = tuple(dict.fromkeys(path.resolve(strict=True) for path in sources))
    if any(not path.is_file() for path in unique):
        raise ValueError("Original campaign source contract contains a non-file artifact")
    return unique


def original_timer(source: dict) -> dict | None:
    timer = source.get("collision_asteroid_timer")
    if timer is None:
        return None
    if not source.get("activate_collision_asteroids") or not isinstance(timer, dict):
        raise ValueError("Source collision asteroid timer lacks physical Level ownership")
    minimum, maximum = timer.get("minimum_seconds"), timer.get("maximum_seconds")
    if (type(minimum) not in (int, float) or type(maximum) not in (int, float) or
            not math.isfinite(minimum) or not math.isfinite(maximum)):
        raise ValueError("Source collision asteroid timer is invalid")
    # The source may use a fractional training bootstrap timer; do not
    # round it into a different asteroid field or silently disable spawns.
    if not 0 < minimum <= maximum <= 3600:
        raise ValueError("Source asteroid timer must be in (0, 3600] seconds")
    # Ordinary Unity Stage timers are integer ranges. The RL bootstrap
    # instead captures its already-selected fixed float interval.
    if (not float(minimum).is_integer() or not float(maximum).is_integer()) and minimum != maximum:
        raise ValueError("Source fractional asteroid cadence must be a fixed interval")
    return {"minimum_seconds": minimum, "maximum_seconds": maximum}


def source_campaign_obstacle_layout(
    scene: dict, level: dict,
) -> tuple[dict, int, dict]:
    """Rebuild campaign static terrain from the checked-in Unity prefab import.

    The physical snapshot remains useful for live ships and dynamic objects,
    but original named terrain has a better source in the repository: the
    prefab-derived native resource catalog. Replace captured static bodies
    and Fire Tanks with that immutable layout before the native Level loads.
    """
    name = level["Obstacles"]
    if name == "No":
        source = {"walls": [], "fire_tanks": []}
    else:
        catalog_path = (Path(__file__).resolve().parents[1] / "assets" /
                        "unity-freeplay-resource-layouts.json")
        catalog = read(catalog_path)
        source = catalog.get(name)
        if not isinstance(source, dict):
            raise ValueError(
                f"Original campaign obstacle layout {name!r} has no source prefab import"
            )
    walls = source.get("walls")
    tanks = source.get("fire_tanks")
    if not isinstance(walls, list) or not isinstance(tanks, list):
        raise ValueError(f"Original campaign obstacle layout {name!r} is malformed")

    maps_path = (Path(__file__).resolve().parents[1] / "assets" /
                 "unity-freeplay-maps.json")
    maps = json.loads(maps_path.read_text(encoding="utf-8"))
    map_index = level["MapIndex"]
    if type(map_index) is not int or not 0 <= map_index < len(maps):
        raise ValueError("Original campaign map index has no native source map")
    source_map = maps[map_index]
    backdrop = ("pluto", "neptune", "titania", "uranus")[map_index]
    if source_map.get("backdrop") != backdrop or scene.get("map_background") != backdrop:
        raise ValueError("Original campaign scene map disagrees with its native source map")
    map_max = source_map.get("bounds_max")
    map_extents = source_map.get("half_extents")
    borders = source_map.get("borders")
    if (not isinstance(map_max, list) or len(map_max) != 2 or
            not isinstance(map_extents, list) or len(map_extents) != 2 or
            not isinstance(borders, list) or not borders):
        raise ValueError(f"Original campaign map {backdrop!r} has an incomplete native source")
    expected_min = [-map_max[0], -map_max[1]]
    expected_max = map_max
    actual_min = [scene["min"]["x"], scene["min"]["y"]]
    actual_max = [scene["max"]["x"], scene["max"]["y"]]
    if (any(abs(actual - expected) > 0.001 for actual, expected in
            zip(actual_min, expected_min)) or
            any(abs(actual - expected) > 0.001 for actual, expected in
            zip(actual_max, expected_max))):
        raise ValueError("Original campaign source bounds disagree with its native map catalog")

    layout = {
        "map_bounds": {
            "min": {"x": expected_min[0], "y": expected_min[1]},
            "max": {"x": expected_max[0], "y": expected_max[1]},
        },
        "remove_static_ids": [
            obstacle["entity_id"] for obstacle in scene.get("obstacles", [])
            if isinstance(obstacle, dict) and obstacle.get("kind") in
            ("box", "polygon", "circle") and obstacle.get("is_map_border") is not True
        ],
        "remove_map_border_ids": [
            obstacle["entity_id"] for obstacle in scene.get("obstacles", [])
            if isinstance(obstacle, dict) and obstacle.get("is_map_border") is True
        ],
        "remove_map_object_ids": [
            obj["entity_id"] for obj in scene.get("map_objects", [])
            if isinstance(obj, dict) and obj.get("kind") == "fire-tank"
        ],
        "add_static_boxes": [],
        "add_map_borders": [],
        "add_static_polygons": [],
        "add_fire_tanks": [],
    }
    next_id = scene["source_pool_item_count"]
    wall_ids = []
    for wall in walls:
        if not isinstance(wall, dict) or not isinstance(wall.get("shape"), dict):
            raise ValueError(f"Original campaign obstacle layout {name!r} has a malformed wall")
        wall_id = next_id
        next_id += 1
        wall_ids.append(wall_id)
        common = {
            "entity_id": wall_id,
            "position": wall["position"],
            "rotation_degrees": wall["rotation_degrees"],
            "kills_ships_on_contact": False,
            "authored_health": wall["health"],
        }
        shape = wall["shape"]
        if shape.get("kind") == "box":
            layout["add_static_boxes"].append({
                **common, "prefab_name": "_Obstacle Prefab",
                "local_corners": shape["corners"],
            })
        elif shape.get("kind") == "polygon":
            visual = None
            if wall.get("visual_prefab_guid") is not None:
                if (wall["visual_prefab_guid"] != "ae1039ce8a41d7444af952a5f2b8d702" or
                        len(wall.get("visual_children", [])) != 26):
                    raise ValueError(
                        f"Original campaign obstacle layout {name!r} has unsupported terrain artwork"
                    )
                visual = 1
            layout["add_static_polygons"].append({
                **common, "prefab_name": None,
                "local_vertices": shape["vertices"],
                "source_terrain_visual": visual,
            })
        else:
            raise ValueError(f"Original campaign obstacle layout {name!r} has an unsupported wall shape")
    for tank in tanks:
        wall_index = tank.get("wall") if isinstance(tank, dict) else None
        if type(wall_index) is not int or not 0 <= wall_index < len(wall_ids):
            raise ValueError(f"Original campaign obstacle layout {name!r} has an invalid Fire Tank link")
        layout["add_fire_tanks"].append({
            "entity_id": next_id,
            "position": tank["position"],
            "rotation_degrees": tank["rotation_degrees"],
            "layer": tank["layer"],
            "local_vertices": tank["local_vertices"],
            "max_health": tank["max_health"],
            "explosion_power": tank["explosion_power"],
            "linked_obstacle_id": wall_ids[wall_index],
        })
        next_id += 1
    for border in borders:
        layout["add_map_borders"].append({
            "entity_id": next_id,
            "prefab_name": border["prefab_name"],
            "position": border["position"],
            "rotation_degrees": border["rotation_degrees"],
            "local_corners": border["corners"],
            "kills_ships_on_contact": False,
        })
        next_id += 1
    layout = {field: values for field, values in layout.items() if values}
    return layout, next_id, source_map


def apply_source_campaign_starting_positions(scene: dict) -> None:
    """Resolve persisted LevelOptions homes against the checked-in map data."""
    mission_id = scene.get("source_level_options_id")
    if type(mission_id) is not int or not 0 <= mission_id < 12:
        return
    levels = _campaign_levels_for_scene(scene)
    source_level = levels[mission_id]
    map_index = source_level["MapIndex"]
    maps_path = (Path(__file__).resolve().parents[1] / "assets" /
                 "unity-freeplay-maps.json")
    maps = json.loads(maps_path.read_text(encoding="utf-8"))
    if not 0 <= map_index < len(maps):
        raise ValueError("Original campaign starting positions have no source map")
    source_map = maps[map_index]
    context = scene.get("targeting_context")
    player_side = context.get("user_side") if isinstance(context, dict) else None
    if player_side not in (1, 2):
        raise ValueError("Original campaign starting positions lack the source player side")
    ai_side = 3 - player_side
    homes = [None, None]
    homes[player_side - 1] = source_map.get("player_home")
    homes[ai_side - 1] = source_map.get("ai_home")
    for option_name, side in (("UserStartingPosition", player_side),
                              ("AIStartingPosition", ai_side)):
        option = source_level[option_name]
        point = [option["x"], option["y"]]
        # Titania II's source setup stages the final living fleet around its
        # planet after deployment. Keep the map/LevelOptions home here; the
        # native staging pass applies the script-authored final placement.
        if point != [0, 0]:
            homes[side - 1] = point
    if (any(not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home) for home in homes)):
        raise ValueError("Original campaign source map has invalid faction homes")
    # native_campaign_source and every source-wave adapter use the native
    # Level contract's [x, y] pairs. Keep this representation stable when
    # refreshing homes from the checked-in campaign options.
    scene["starting_positions"] = [list(home) for home in homes]


def source_campaign_mining_layout(scene: dict) -> dict:
    """Rebuild fixed campaign ore fields from source methods and Stage prefabs."""
    mission_id = scene.get("source_level_options_id")
    if type(mission_id) is not int or not 0 <= mission_id < 12:
        return {}
    source_level = _campaign_levels_for_scene(scene)[mission_id]
    if source_level["Mining"] != 1:
        return {}
    source_methods = {
        4: ("Scripts/Levels/Level.Campaign.Neptune.cs", "Neptune1SeizeTheMeans", 5),
        5: ("Scripts/Levels/Level.Campaign.Neptune.cs", "Neptune2OfProduction", 5),
        10: ("Scripts/Levels/Level.Campaign.Uranus2.cs", "Uranus2OnTheDefensive", 6),
    }
    source = source_methods.get(mission_id)
    if source is None:
        raise ValueError(
            f"Original campaign mission {mission_id} has mining enabled without a source field contract"
        )
    source_file, setup_method, count = source
    positions = load_mining_field_positions(source_file, setup_method, count)
    obstacles = scene.get("obstacles")
    if not isinstance(obstacles, list):
        raise ValueError(f"Original campaign mission {mission_id} has no source obstacle collection")
    mining = sorted((obstacle for obstacle in obstacles
                     if isinstance(obstacle, dict) and obstacle.get("kind") == "mining"),
                    key=lambda obstacle: obstacle.get("entity_id", -1))
    if any(
            not is_int(obstacle.get("entity_id"), 1, (1 << 63) - 1)
            for obstacle in mining):
        raise ValueError(
            f"Original campaign mission {mission_id} has an invalid captured mining identity"
        )
    return {
        "remove_mining_asteroid_ids": [obstacle["entity_id"] for obstacle in mining],
        "mining_asteroid_spawn_count_range": [count, count],
        "mining_asteroid_positions": [[x, y] for x, y in positions],
    }


def required_source(scene: dict) -> tuple[dict, list[float], list[float]]:
    if (not has_supported_full_physical_schema(scene) or
            scene.get("native_game_schema") is not None or
            not isinstance(scene.get("stage_name"), str) or
            not scene["stage_name"] or
            not isinstance(scene.get("level_name"), str) or
            not scene["level_name"] or
            scene.get("has_policy_episode") is True or
            not isinstance(scene.get("ships"), list) or not scene["ships"] or
            not isinstance(scene.get("squads"), list) or not scene["squads"] or
            not is_int(scene.get("source_pool_item_count"), 0, (1 << 63) - 1000000) or
            type(scene.get("fixed_dt_seconds")) not in (int, float) or
            not math.isfinite(scene["fixed_dt_seconds"]) or
            not 0 < scene["fixed_dt_seconds"] < 1):
        raise ValueError(
            f"Expected a full physical Unity Level (schema "
            f"{FULL_PHYSICAL_SOURCE_SCHEMA_MIN}..{FULL_PHYSICAL_SOURCE_SCHEMA_MAX}), "
            "not an artificial game or training snapshot"
        )
    bounds_min = vector(scene.get("min"), "min")
    bounds_max = vector(scene.get("max"), "max")
    half_extents = vector(scene.get("half_map_extents"), "half_map_extents")
    if (any(a >= b for a, b in zip(bounds_min, bounds_max)) or
            any(half <= 0 for half in half_extents)):
        raise ValueError("Source Level map bounds or source half map extents are invalid")
    if not isinstance(scene.get("targeting_context"), dict):
        raise ValueError("Source Level lacks original player targeting authority")
    if any(ship.get("has_bound_policy") is True for ship in scene["ships"]):
        raise ValueError("Bound source policy agents require the existing native policy training author")
    if not all(isinstance(ship, dict) and is_int(ship.get("entity_id"), 1, (1 << 63) - 1)
               for ship in scene["ships"]):
        raise ValueError("Original physical Level has invalid ship identities")
    ids = {ship["entity_id"] for ship in scene["ships"]}
    if len(ids) != len(scene["ships"]):
        raise ValueError("Original physical Level has duplicate ship identities")
    owned = set()
    squad_ids = set()
    for squad in scene["squads"]:
        if (not isinstance(squad, dict) or
                not is_int(squad.get("item_id"), 1, (1 << 63) - 1) or
                squad["item_id"] in squad_ids or
                not isinstance(squad.get("member_ids"), list) or
                not squad["member_ids"]):
            raise ValueError("Source Level has malformed or duplicated squads")
        squad_ids.add(squad["item_id"])
        for member in squad["member_ids"]:
            if member not in ids or member in owned:
                raise ValueError("Source physical ship is missing or repeated across squads")
            owned.add(member)
    if owned != ids:
        raise ValueError("Source Level has unowned physical ships")
    # Unity Pool.ItemCount is incremented AFTER each allocated entity ID.
    # It is the NEXT unused Stage ID, not the most recently allocated one.
    # Validate across all physical categories and Squad lifetime IDs, not
    # just living ships; otherwise later beacon/carrier allocations can
    # collide with an imported MapObject or retired command identity.
    source_frontier = scene["source_pool_item_count"]
    source_ids = set()
    for category, objects in (
        ("ship", scene["ships"]),
        ("squad", scene["squads"]),
        ("obstacle", scene.get("obstacles", [])),
        ("map object", scene.get("map_objects", [])),
    ):
        if not isinstance(objects, list):
            raise ValueError(f"Source Level {category} collection must be an array")
        field = "item_id" if category == "squad" else "entity_id"
        for item in objects:
            if not isinstance(item, dict) or not is_int(
                item.get(field), 1, source_frontier - 1
            ):
                raise ValueError(f"Source Level {category} has an out-of-pool identity")
            value = item[field]
            if value in source_ids:
                raise ValueError(f"Source Level {category} collides with another physical identity")
            source_ids.add(value)
    return {"min": bounds_min, "max": bounds_max}, half_extents, scene["ships"]


def native_campaign_source(scene: dict, mission_id: int,
                           save_directory: Path | None) -> dict:
    """Adapt a source-authored native GameScene to campaign authoring data.

    Native GameScene is the deliverable consumed by the game. This view adds
    only source metadata needed by the campaign author; physical entities,
    layouts and IDs remain those already authored in the native scene.
    """
    if scene.get("native_game_schema") != 1:
        return scene
    if type(mission_id) is not int or not 0 <= mission_id < 12:
        raise ValueError("native campaign GameScene requires its catalog mission ID")
    catalog = load_original_campaign_catalog()
    options_path = (save_directory / "campaign_levels_data.json"
                    if save_directory is not None else None)
    levels = load_original_campaign_levels(
        options_path if options_path is not None and options_path.is_file() else None,
        [row["map_index"] for row in catalog],
    )
    source_level = levels[mission_id]
    maps_path = Path(__file__).resolve().parents[1] / "assets" / "unity-freeplay-maps.json"
    maps = json.loads(maps_path.read_text(encoding="utf-8-sig"))
    map_index = source_level["MapIndex"]
    if (not isinstance(maps, list) or len(maps) != 4 or
            any(not isinstance(row, dict) for row in maps) or
            type(map_index) is not int or not 0 <= map_index < len(maps)):
        raise ValueError("native campaign GameScene has no source map")
    source_map = maps[map_index]
    bounds = scene.get("bounds")
    if (not isinstance(bounds, dict) or not isinstance(bounds.get("min"), list) or
            not isinstance(bounds.get("max"), list) or
            bounds["min"] != [-v for v in source_map["bounds_max"]] or
            bounds["max"] != source_map["bounds_max"] or
            scene.get("map_background") != source_map["backdrop"]):
        raise ValueError("native campaign GameScene map differs from checked-in Unity MapData")
    human_side = scene.get("human_side")
    if save_directory is not None:
        config_path = save_directory / "configuration.json"
        if config_path.is_file():
            configuration = read(config_path)
            human_side = configuration.get("HumanSide")
    if type(human_side) is not int or human_side not in (1, 2):
        raise ValueError("native campaign GameScene has no source HumanSide")

    result = copy.deepcopy(scene)
    result.pop("native_game_schema", None)
    result["schema_version"] = FULL_PHYSICAL_SOURCE_SCHEMA_MAX
    result["human_side"] = human_side
    result["bee_side"] = 3 - human_side
    result["level_name"] = source_level["Name"]
    result["source_level_options_id"] = mission_id
    result["source_level_options_name"] = source_level["Name"]
    result["source_level_map_index"] = map_index
    result["source_level_supply_capacity"] = source_level["SupplyCapacity"]
    result["source_level_supply_player_side"] = human_side
    result["min"] = {"x": bounds["min"][0], "y": bounds["min"][1]}
    result["max"] = {"x": bounds["max"][0], "y": bounds["max"][1]}
    half_extents = source_map["half_extents"]
    if (not isinstance(half_extents, list) or len(half_extents) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value) or value <= 0
                for value in half_extents)):
        raise ValueError("native campaign source map has invalid half extents")
    result["half_map_extents"] = {"x": half_extents[0], "y": half_extents[1]}
    result["fixed_dt_seconds"] = result.get("fixed_dt_seconds", 0.02)
    result["targeting_context"] = {"has_player": True, "user_side": human_side}
    result["campaign_level_options"] = list(levels)
    result["starting_positions"] = [
        source_map["player_home"] if side == human_side else source_map["ai_home"]
        for side in (1, 2)
    ]
    for field, option in (("UserStartingPosition", human_side),
                          ("AIStartingPosition", 3 - human_side)):
        point = source_level[field]
        if [point["x"], point["y"]] != [0, 0]:
            result["starting_positions"][option - 1] = [point["x"], point["y"]]

    ships = result.get("ships")
    squads = result.get("squads")
    if not isinstance(ships, list) or not isinstance(squads, list):
        raise ValueError("native campaign GameScene lacks physical ships or squads")
    for ship in ships:
        sight = ship.get("sight")
        if not isinstance(sight, dict):
            raise ValueError("native campaign GameScene ship lacks source sight data")
        ship["source_sight"] = sight.get("source_sight", 0)
        ship["has_bound_policy"] = ship.get("policy") is not None
    for squad in squads:
        squad["member_ids"] = list(squad.get("members", []))
        # Native campaign source scenes carry persistent SavedSquad IDs but
        # omit this Unity snapshot bit. In the authored scene, every such
        # squad is already physically loaded; unpersisted story squads are
        # not candidates in Unity's next GetSquadByComposition search.
        squad["saved_squad_is_loaded_into_level"] = (
            squad.get("saved_squad_id") is not None
        )

    borders = {row.get("prefab_name") for row in source_map.get("borders", [])}
    obstacles = []
    layout = result.get("layout", {})
    for key, kind in (("add_static_boxes", "box"),
                      ("add_static_polygons", "polygon"),
                      ("add_static_circles", "circle")):
        for item in layout.get(key, []):
            obstacles.append({
                "entity_id": item["entity_id"], "kind": kind,
                "is_map_border": item.get("prefab_name") in borders,
            })
    for item in result.get("mining_asteroids", []):
        obstacles.append({"entity_id": item["entity_id"], "kind": "mining"})
    result["obstacles"] = obstacles
    ids = [row["entity_id"] for row in ships]
    ids += [row["item_id"] for row in squads]
    ids += [row["entity_id"] for row in obstacles]
    ids += [row["entity_id"] for row in result.get("map_objects", [])]
    ids += [row["entity_id"] for row in result.get("fleet_templates", [])]
    ids += [row["item_id"] for row in result.get("fleet_template_squads", [])]
    result["source_pool_item_count"] = max(ids, default=0) + 1
    result["activate_fog_of_war"] = source_level["FogOfWar"] == 1
    result["activate_mining"] = source_level["Mining"] == 1
    result["activate_collision_asteroids"] = source_level["AsteroidOption"] > 0
    if source_level["AsteroidOption"] > 0:
        environment = read(Path(__file__).resolve().parents[1] / "assets" /
                           "unity-freeplay-environment.json")["collision_asteroids"]
        minimum, maximum = environment["minimum_seconds"], environment["maximum_seconds"]
        if source_level["AsteroidOption"] == 2:
            minimum, maximum = max(1, minimum // 2), max(1, maximum // 2)
        result["collision_asteroid_timer"] = {
            "minimum_seconds": minimum, "maximum_seconds": max(minimum, maximum),
        }
    return result


def canonical_original_ai(source: dict, bounds: dict,
                          level: dict, tactics: str,
                          deferred_hivemind: bool,
                          excluded_squads: frozenset[int] = frozenset()) -> list[dict]:
    """Use the existing native game command author; never emulate Ship AI."""
    script_path = Path(__file__).resolve().with_name("author-battle.py")
    spec = importlib.util.spec_from_file_location("bees_native_battle_author", script_path)
    if spec is None or spec.loader is None:
        raise ValueError("Missing canonical original game AI command author")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    physical = source["ships"]
    normalized = {
        "bounds": bounds,
        "ships": [{
            **ship,
            "position": vector(ship["position"], "ship position"),
            "sight": {"source_sight": ship["source_sight"]},
        } for ship in physical],
        "squads": [{
            "item_id": squad["item_id"],
            "side": squad["side"],
            "members": squad["member_ids"],
        } for squad in source["squads"]],
        "starting_positions": [
            vector(value, "starting position")
            for value in source["starting_positions"]
        ],
        "activate_mining": source.get("activate_mining") is True,
        "mining_asteroids": [
            obstacle for obstacle in source.get("obstacles", [])
            if obstacle.get("kind") == "mining"
        ],
        "map_objects": [{
            **obj,
            "position": vector(obj["position"], "map object position"),
        } for obj in source.get("map_objects", [])],
        "human_side": source["human_side"],
    }
    scripted = {queue["squad_item_id"] for queue in level.get("scripted_queues", [])}
    has_beehive = {
        side: any(ship["side"] == side and ship["ship_type"] == 2
                  for ship in physical)
        for side in (1, 2)
    }
    added = []
    for index, squad in enumerate(source["squads"]):
        if (squad["item_id"] in excluded_squads or
                squad.get("user_controlled") is True or
                squad["item_id"] in scripted or
                (squad.get("is_hivemind_controlled") is True and
                 (source.get("activate_hivemind") is True or deferred_hivemind))):
            continue
        members = [ship for ship in normalized["ships"]
                   if ship["entity_id"] in squad["member_ids"]]
        if not members:
            raise ValueError("Original source Squad has no physical members")
        orders = module.native_scripted_squad_orders(
            normalized, members, index, tactics,
            has_beehive[squad["side"]], level,
        )
        added.append({
            "squad_item_id": squad["item_id"],
            "orders": orders,
            "repeat": module.native_scripted_queue_repeats(orders, level),
        })
    return added


def native_game_run(
    scene: dict, matrix: dict, palette: dict | None, contract: dict, seed: int,
    max_rounds: int, cell: float, workers: int | None,
    navigation_workers: int | None, hivemind: dict | None,
    ai_tactics: str | None, deferred_hivemind: bool,
    campaign_mission_id: int | None = None,
) -> dict:
    bounds, half_extents, ships = required_source(scene)
    source_mission = scene.get("source_level_options_id")
    is_original_campaign_mission = (
        type(source_mission) is int and 0 <= source_mission < 12
    )
    if is_original_campaign_mission:
        palette = source_campaign_stage_palette(scene, palette)
    stage = collision_stage(matrix, palette, scene)
    if (not is_int(seed, 0, (1 << 64) - 1) or
            not is_int(max_rounds, 1, (1 << 63) - 1) or
            type(cell) not in (int, float) or
            not math.isfinite(cell) or not 0 < cell <= 10000):
        raise ValueError("Native game requires explicit valid seed, round budget and broadphase size")
    if (workers is not None and not is_int(workers, 1, 128)) or (
            navigation_workers is not None and not is_int(navigation_workers, 1, 128)):
        raise ValueError("Native CPU physics/navigation worker count must be 1..128")
    if not isinstance(contract, dict):
        raise ValueError("Native authored mission Level contract must be an object")
    contract = dict(contract)
    source_mining_layout = {}
    if is_original_campaign_mission:
        apply_source_campaign_starting_positions(scene)
        source_mining_layout = source_campaign_mining_layout(scene)
    if (is_original_campaign_mission or
            "campaign_dialogue" not in contract or
            (source_mission == 3 and ("survival" not in contract or
                                      not contract.get("reinforcements"))) or
            (source_mission == 8 and "survival" not in contract) or
            (source_mission == 0 and not contract.get("scripted_queues"))):
        derived_campaign = source_campaign_level_contract(scene, contract)
        source_dialogue = derived_campaign.pop("campaign_dialogue", {})
        if source_dialogue:
            dialogue = contract.setdefault("campaign_dialogue", {})
            if not isinstance(dialogue, dict):
                raise ValueError("Native campaign dialogue contract must be an object")
            unexpected_kinds = set(dialogue) - set(source_dialogue)
            if unexpected_kinds:
                raise ValueError(
                    "Original campaign mission dialogue kind disagrees with its source mission"
                )
            for mission_kind, source_fields in source_dialogue.items():
                fields = dialogue.setdefault(mission_kind, {})
                if not isinstance(fields, dict):
                    raise ValueError(
                        f"Native {mission_kind} dialogue contract must be an object"
                    )
                # Actor identities, player ownership and fixed mission
                # sequencing come from the source scene/method. Save-dependent
                # flags remain refinable from the persistent campaign ledger.
                for name, value in source_fields.items():
                    if (name in SOURCE_OWNED_CAMPAIGN_DIALOGUE_FIELDS and
                            name in fields and
                            fields[name] != value):
                        raise ValueError(
                            f"Native {mission_kind} {name} disagrees with its source"
                        )
                    fields.setdefault(name, value)
        for field, value in derived_campaign.items():
            if field in SOURCE_OWNED_CAMPAIGN_FIELDS:
                if field in contract and contract[field] != value:
                    raise ValueError(
                        f"Original campaign {field} disagrees with its Unity source"
                    )
                contract[field] = value
            elif field == "survival" and isinstance(value, dict):
                survival = contract.setdefault(field, {})
                if not isinstance(survival, dict):
                    raise ValueError("Original campaign survival contract must be an object")
                for name, source_value in value.items():
                    if name in survival and survival[name] != source_value:
                        raise ValueError(
                            f"Original campaign survival {name} disagrees with its Unity source"
                        )
                    survival[name] = source_value
            else:
                contract.setdefault(field, value)
    forbidden = {"scene", "world_id", "level_id", "seed", "episode_seeds",
                 "model_slots", "policy_episode", "source"}
    if forbidden & set(contract):
        raise ValueError("Authored Level contract cannot override immutable physical scenario identities")
    script = contract.get("scripted_queues", [])
    if not isinstance(script, list):
        raise ValueError("Native scripted source commands must be an array")
    squad_ids = {squad["item_id"] for squad in scene["squads"]}
    scripted = set()
    for row in script:
        if (not isinstance(row, dict) or
                row.get("squad_item_id") not in squad_ids or
                row["squad_item_id"] in scripted or
                not isinstance(row.get("orders"), list) or not row["orders"]):
            raise ValueError("Authored source AI queue has an unknown, repeated or empty squad owner")
        scripted.add(row["squad_item_id"])
    mission_id = scene.get("source_level_options_id")
    deferred_original_missions = {1: 0, 2: 0, 3: 0, 4: 1, 9: 3, 10: 3, 11: 3}
    if (is_original_campaign_mission and
            mission_id in deferred_original_missions and
            scene.get("activate_hivemind") is False):
        deferred_hivemind = True
    campaign_hivemind_profile = (
        is_original_campaign_mission and hivemind is None and
        (scene.get("activate_hivemind") is True or deferred_hivemind)
    )
    if campaign_hivemind_profile and hivemind is None:
        # Authored campaign packages remain portable. The player's saved
        # HiveMind profile is bound by the campaign host at launch; network
        # identity and credentials do not belong in source Level content.
        if (deferred_hivemind and scene.get("activate_hivemind") is not False) or (
                not deferred_hivemind and scene.get("activate_hivemind") is not True):
            raise ValueError("Original campaign HiveMind activation does not match its source prelude")
    elif deferred_hivemind:
        # These source campaign episodes deliberately delay the
        # first HiveMind command until their original narrative/event
        # release. The catalog's ID/map are source-authored, not inferred
        # from the Level name or a synthetic mission template.
        if (scene.get("activate_hivemind") is not False or
                mission_id not in deferred_original_missions or
                scene.get("source_level_map_index") !=
                    deferred_original_missions[mission_id]):
            raise ValueError("Deferred HiveMind requires the exact original source prelude")
        if hivemind is not None and (
                not isinstance(hivemind, dict) or
                hivemind.get("issue_source_commands") is not True):
            raise ValueError("Deferred HiveMind requires an authentic source-command profile")
        viewer = (scene.get("targeting_context") or {}).get("user_side")
        if viewer not in (1, 2) or not any(
                s.get("side") == viewer and s.get("user_controlled") is True
                for s in scene["squads"]):
            raise ValueError("Deferred HiveMind lacks the original player squad owner")
        if hivemind is not None and not any(
                s.get("side") == 3 - viewer and
                s.get("is_hivemind_controlled") is True and
                isinstance(s.get("opponent_id_decimal"), str) and
                s["opponent_id_decimal"].isdigit() and
                int(s["opponent_id_decimal"]) > 0
                for s in scene["squads"]):
            raise ValueError("Deferred HiveMind lacks authentic source server squad owners")
    elif not campaign_hivemind_profile and bool(scene.get("activate_hivemind")) != (hivemind is not None):
        raise ValueError("Original HiveMind activation must match a supplied authentic network connection")
    if hivemind is not None and not isinstance(hivemind, dict):
        raise ValueError("Native HiveMind source must be an existing native host configuration")
    by_ship = {ship["entity_id"]: ship for ship in ships}
    for squad in scene["squads"]:
        if squad.get("user_controlled") is True or squad["item_id"] in scripted:
            continue
        if campaign_hivemind_profile and hivemind is None:
            continue
        if (hivemind is not None and squad.get("is_hivemind_controlled") is True):
            continue
        # Explicit AI authoring below assigns these original source squads
        # the same real native gameplay director used by ordinary skirmishes.
        # Without that opt-in an unowned armed mobile hull is an error.
        if ai_tactics is not None:
            continue
        # The original remote command owner is not serialized into a live
        # Unity physical scene: an imported Level cannot leave untrained,
        # mobile enemy ships idle and call it a gameplay replacement.
        if any(
            by_ship[mid].get("base_speed", 0) > 0 and
            (by_ship[mid].get("turrets") or by_ship[mid].get("special_weapon"))
            and by_ship[mid].get("parent_carrier_id", 0) == 0
            for mid in squad["member_ids"]
        ):
            raise ValueError(
                f"Original mobile squad {squad['item_id']} needs a real "
                "authored scripted queue or native HiveMind command owner"
            )
    timer = original_timer(scene)
    if (scene.get("activate_collision_asteroids") is True and timer is None
            and not any(ob.get("kind") == "collision_asteroid" for ob in scene.get("obstacles", []))):
        raise ValueError("Original enabled collision asteroids lack both a physical source timer and asteroid bodies")
    level = {
        "scene": "source-level.json",
        "world_id": 1, "level_id": 1, "seed": seed,
        **contract,
        **({"collision_asteroid_timer": timer} if timer is not None else {}),
    }
    if is_original_campaign_mission:
        # The campaign database supplies persisted mission setup options.
        # The physical export supplies live actors and resolved map geometry;
        # it must not become a second owner of fog, mining, asteroid,
        # action-box, or supply settings.
        source_level = _campaign_levels_for_scene(scene)[source_mission]
        level.update({
            "activate_fog_of_war": source_level["FogOfWar"] == 1,
            "activate_mining": source_level["Mining"] == 1,
            "activate_collision_asteroids": source_level["AsteroidOption"] > 0,
            "has_squad_action_box": source_level["HasSquadActionBox"],
        })
        supply = source_level["SupplyCapacity"]
        source_side = (scene.get("targeting_context") or {}).get("user_side")
    else:
        supply = scene.get("source_level_supply_capacity", -1)
        source_side = scene.get("source_level_supply_player_side", 0)
    if type(supply) is not int or type(source_side) is not int:
        raise ValueError("Original LevelOptions supply authority is malformed")
    if supply > 0:
        if source_side not in (1, 2) or not (
            scene.get("targeting_context") or {}
        ).get("has_player") is True:
            raise ValueError("Original source supply cap lacks player authority")
        captured = {"player_side": source_side, "max_tsv": supply}
        if level.get("supply_capacity", captured) != captured:
            raise ValueError("Authored supply cap differs from original LevelOptions")
        level["supply_capacity"] = captured
    next_squad_item_id = scene["source_pool_item_count"]
    native_map = None
    if is_original_campaign_mission:
        source_layout, next_squad_item_id, native_map = source_campaign_obstacle_layout(
            scene, source_level,
        )
        source_layout.update(source_mining_layout)
        if source_layout:
            level["native_layout"] = source_layout
    if ai_tactics is not None:
        generated = canonical_original_ai(
            scene, bounds, level, ai_tactics, deferred_hivemind,
        )
        if generated:
            level["scripted_queues"] = list(script) + generated
    fragment_bounds = bounds
    fragment_half_extents = half_extents
    if native_map is not None:
        map_max = native_map["bounds_max"]
        fragment_bounds = {
            "min": [-map_max[0], -map_max[1]],
            "max": map_max,
        }
        fragment_half_extents = native_map["half_extents"]
    return {
        "run_id": "native-unity-source",
        "stage_name": scene["stage_name"],
        "native_stage": stage,
        "fragment_spawn": {
            "map_bounds": fragment_bounds,
            "half_map_extents": fragment_half_extents,
            "asteroid_max_speed_exclusive": palette["asteroid_max_speed_exclusive"],
            "training_health_ratio": None,
        },
        "connection_checkpoint": "connection-checkpoint.json",
        "notifications": "events.jsonl",
        # Pool.ItemCount++ returned the previous value at allocation.
        # The captured counter is already the first unused ID.
        "next_squad_item_id": next_squad_item_id,
        "broadphase_cell_size": cell,
        "decision_period": 1,
        "max_rounds": max_rounds,
        "episodes_per_world": 1,
        "rounds_per_window": 16,
        "delivery_every": 16,
        "timing_sample_period": 500,
        **({"source_campaign_mission_id": campaign_mission_id}
           if campaign_mission_id is not None else {}),
        **({"campaign_hivemind_profile": True}
           if is_original_campaign_mission and hivemind is None and
           (scene.get("activate_hivemind") is True or deferred_hivemind)
           else {}),
        **({"physics_workers": workers} if workers is not None else {}),
        **({"navigation_workers": navigation_workers} if navigation_workers is not None else {}),
        **({"hivemind": hivemind} if hivemind is not None else {}),
        "levels": [level],
    }


def _source_pluto_anomaly_reinforcements(
    scene: dict, actors: dict,
) -> tuple[list[dict], list[dict]]:
    """Translate Pluto I's two AddReinforcementSquads calls by saved fleet identity."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Pluto.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Pluto1Anomaly()")
    end = source.find("public void Pluto2Reinforcements()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Pluto I source method boundaries are unavailable")
    method = source[start:end]
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    blocks = []
    cursor = 0
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        if opening < 0:
            raise ValueError("Unity Pluto I reinforcement list is malformed")
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            if method[offset] == "{":
                depth += 1
            elif method[offset] == "}":
                depth -= 1
                if depth == 0:
                    closing = offset
                    break
        if closing is None:
            raise ValueError("Unity Pluto I reinforcement list is unterminated")
        block = method[opening + 1:closing]
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                block,
            )]
        tail = method[closing:method.find(";", closing) + 1]
        blocks.append((specs, tail))
        cursor = closing + 1
    if len(blocks) != 2 or any(not specs for specs, _ in blocks):
        raise ValueError("Unity Pluto I reinforcement composition source changed")

    def point(value):
        if isinstance(value, dict):
            value = [value.get("x"), value.get("y")]
        if (not isinstance(value, list) or len(value) != 2 or
                any(type(component) not in (int, float) or
                    not math.isfinite(component) for component in value)):
            raise ValueError("Original Pluto I needs both source starting positions")
        return value

    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Pluto I needs the source starting positions")
    player_home = point(homes[actors["player_side"] - 1])
    bee_home = point(homes[2 - actors["player_side"]])

    def source_position(expression: str) -> list[float]:
        if expression == "Vector2.zero":
            return [0.0, 0.0]
        homes_by_side = {
            "UserSide": player_home,
            "AISide": bee_home,
        }
        for side, home in homes_by_side.items():
            origin = f"StartingPositions[ConfigData.Configuration.{side} - 1]"
            if expression == origin:
                return list(home)
            offset = re.fullmatch(
                re.escape(origin) +
                r"\s*([+-])\s*new Vector2\(\s*(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*"
                r"(-?[0-9]+(?:\.[0-9]+)?)\s*\)", expression,
            )
            if offset:
                direction = 1 if offset.group(1) == "+" else -1
                return [home[0] + direction * float(offset.group(2)),
                        home[1] + direction * float(offset.group(3))]
        raise ValueError("Unity Pluto I reinforcement route is unsupported")

    source_routes = []
    for _, tail in blocks:
        call_end = tail.rfind(");")
        if call_end < 0:
            raise ValueError("Unity Pluto I reinforcement route is incomplete")
        arguments = _source_two_route_arguments(tail[1:call_end])
        source_routes.append(tuple(source_position(argument) for argument in arguments))

    gunships = [squad for squad in scene.get("squads", [])
        if squad.get("side") == actors["player_side"] and
        squad.get("member_ids") == [actors["Gunship"]] and
        squad.get("user_controlled") is True]
    if len(gunships) != 1 or not is_int(gunships[0].get("item_id"), 1, (1 << 63) - 1):
        raise ValueError("Original Pluto I needs the captured Gunship reinforcement squad")

    ships = {ship.get("entity_id"): ship for ship in scene.get("ships", [])
        if is_int(ship.get("entity_id"), 1, (1 << 63) - 1)}
    initial_bee_squads = {squad.get("saved_squad_id") for squad in scene.get("squads", [])
        if squad.get("side") == 3 - actors["player_side"] and
        actors["Honeybee"] in squad.get("member_ids", []) and
        is_int(squad.get("saved_squad_id"), 1, (1 << 63) - 1)}
    if len(initial_bee_squads) != 1:
        raise ValueError("Original Pluto I needs one owning squad for its initial Honeybee")
    selected = _source_saved_squad_selection(
        scene, 3 - actors["player_side"], blocks[1][0], initial_bee_squads,
    )
    bee_owners = [squad for squad in scene.get("squads", [])
        if squad.get("side") == 3 - actors["player_side"] and
        actors["Honeybee"] in squad.get("member_ids", [])]
    scout_owners = [squad for squad in scene.get("squads", [])
        if squad.get("side") == actors["player_side"] and
        squad.get("member_ids") == [actors["Scout"]]]
    if (len(bee_owners) != 1 or len(scout_owners) != 1 or
            not is_int(bee_owners[0].get("item_id"), 1, (1 << 63) - 1) or
            not is_int(scout_owners[0].get("item_id"), 1, (1 << 63) - 1)):
        raise ValueError("Original Pluto I source actors lack unique owning squads")
    waves = [
        {
            "on_campaign_cue": "pluto_scout_report_complete",
            "squad_item_ids": [gunships[0]["item_id"]],
            "spawn": source_routes[0][0],
            "entry": source_routes[0][1],
        },
        {
            "on_campaign_cue": "pluto_gunship_briefing_complete",
            "saved_squad_ids": selected,
            "spawn": source_routes[1][0],
            "entry": source_routes[1][1],
        },
    ]
    queues = [
        {
            "squad_item_id": scout_owners[0]["item_id"],
            "repeat": False,
            "activation": {"kind": "on_campaign_cue", "cue": "pluto_honeybee_spotted"},
            "orders": [{"kind": "move_to_point", "destination": [0, 0]}],
        },
        {
            "squad_item_id": gunships[0]["item_id"],
            "repeat": False,
            "activation": {"kind": "on_campaign_cue", "cue": "pluto_gunship_arrived"},
            "orders": [{
                "kind": "aggressive",
                "enemy_squad_item_id": bee_owners[0]["item_id"],
            }],
        },
    ]
    return waves, queues


@lru_cache(maxsize=1)
def _source_ship_type_values() -> dict[str, int]:
    """Read the serialized ship type values from Unity's authoritative enum."""
    source_file = Path(__file__).resolve().parents[2] / "Scripts/ConfigData.Types.cs"
    source = source_file.read_text(encoding="utf-8")
    match = re.search(r"public\s+enum\s+ShipTypes\s*\{([^}]*)\}", source, re.S)
    if match is None:
        raise ValueError("Unity ConfigData.ShipTypes enum is unavailable")
    body = re.sub(r"//[^\n]*|/\*.*?\*/", "", match.group(1), flags=re.S)
    names = [name.strip() for name in body.split(",") if name.strip()]
    if (not names or len(set(names)) != len(names) or
            any(re.fullmatch(r"[A-Za-z_]\w*", name) is None for name in names)):
        raise ValueError("Unity ConfigData.ShipTypes enum is not a sequential name list")
    return {name: value for value, name in enumerate(names)}


@lru_cache(maxsize=1)
def _source_ship_stat_type_values() -> dict[str, int]:
    """Read Unity's display-name to ShipTypes mapping used by ShipStats."""
    root = Path(__file__).resolve().parents[2]
    source_file = root / "Scripts/Utilities.Identities.cs"
    source = source_file.read_text(encoding="utf-8-sig")
    mapping = re.search(
        r"ConvertShipNameToShipType\s*=.*?new Dictionary<string,\s*"
        r"ConfigData\.ShipTypes>\s*\{(.*?)\n\s*\}\);",
        source, re.S,
    )
    if mapping is None:
        raise ValueError("Unity ship-stat display-name mapping is unavailable")
    enum_values = _source_ship_type_values()
    result = {}
    for display_name, enum_name in re.findall(
            r'\{"([^"\\]+)",\s*ConfigData\.ShipTypes\.([A-Za-z_]\w*)\}',
            mapping.group(1)):
        if enum_name not in enum_values or display_name in result:
            raise ValueError("Unity ship-stat display-name mapping is invalid")
        result[display_name] = enum_values[enum_name]
    if not result:
        raise ValueError("Unity ship-stat display-name mapping is empty")
    return result


def _source_saved_squad_selection(
    scene: dict, side: int, specs: list[tuple[str, int, bool, bool]],
    excluded_saved_squad_ids: set[int] | None = None,
) -> list[int]:
    """Mirror GetSquadByComposition's global first-match search.

    Unity searches CurrentShips.GetSavedSquads() without checking Side. The
    selected SavedSquad retains its own side when LevelConstructor spawns it.
    """
    if (scene.get("schema_version", 0) >= 69 and
            any(type(squad.get("saved_squad_is_loaded_into_level")) is not bool
                for squad in scene.get("squads", []))):
        raise ValueError("Unity source schema 69+ must export SavedSquad loaded state")
    roster = scene.get("saved_squad_roster")
    if scene.get("schema_version", 0) >= 70 and not isinstance(roster, list):
        raise ValueError("Unity source schema 70 must export the complete SavedSquad roster")
    candidates = []
    excluded = excluded_saved_squad_ids or set()
    if isinstance(roster, list):
        for squad in roster:
            # The normalized campaign SQL projection uses `order` and
            # `is_loaded_into_level`; captured physical scenes use the
            # source-column spellings below. Both are the same Unity values.
            order = squad.get("saved_squad_order", squad.get("order"))
            loaded = squad.get(
                "is_loaded_into_level",
                squad.get("saved_squad_is_loaded_into_level"),
            )
            saved_id = squad.get("saved_squad_id")
            alive = [ship for ship in squad.get("ships", [])
                     if isinstance(ship, dict) and ship.get("is_dead") is False]
            types = {ship.get("ship_type") for ship in alive}
            if (loaded is not False or
                    saved_id in excluded or
                    not is_int(saved_id, 1, (1 << 63) - 1) or
                    not is_int(order, 0, (1 << 31) - 1) or
                    not alive or len(types) != 1):
                continue
            candidates.append((order, saved_id, next(iter(types)), len(alive)))
    else:
        ships = {ship.get("entity_id"): ship for ship in scene.get("ships", [])
            if is_int(ship.get("entity_id"), 1, (1 << 63) - 1)}
        for squad in scene.get("squads", []):
            order = squad.get("saved_squad_order")
            saved_id = squad.get("saved_squad_id")
            members = [ships.get(ship_id) for ship_id in squad.get("member_ids", [])]
            alive = [ship for ship in members if ship is not None and ship.get("health", 0) > 0]
            types = {ship.get("ship_type") for ship in alive}
            if (squad.get("saved_squad_is_loaded_into_level") is True or
                    saved_id in excluded or
                    not is_int(saved_id, 1, (1 << 63) - 1) or
                    not is_int(order, 0, (1 << 31) - 1) or
                    not alive or len(types) != 1):
                continue
            candidates.append((order, saved_id, next(iter(types)), len(alive)))
    candidates.sort(key=lambda row: row[0])
    if len({row[0] for row in candidates}) != len(candidates):
        raise ValueError("Original campaign saved squad order is ambiguous")
    ship_types = _source_ship_type_values()
    selected = []
    selected_ids = set()
    for name, requested, can_fewer, can_more in specs:
        if name not in ship_types:
            raise ValueError(f"Unity source campaign names unknown ship type {name!r}")
        ship_type = ship_types[name]
        matches = [row for row in candidates
            if row[1] not in selected_ids and row[2] == ship_type]
        chosen = next((row for row in matches if row[3] == requested), None)
        if chosen is None and can_fewer:
            chosen = next((row for row in matches if row[3] <= requested), None)
        if chosen is None and can_more:
            chosen = next((row for row in matches if row[3] >= requested), None)
        if chosen is None:
            continue
        selected.append(chosen[1])
        selected_ids.add(chosen[1])
    return selected


def _source_uranus_offensive_groups(scene: dict) -> list[dict]:
    """Resolve Uranus I's three startup Bee deployments from Unity + save data."""
    source_file = Path(__file__).resolve().parents[2] / \
        "Scripts/Levels/Level.Campaign.Uranus1.cs"
    source = source_file.read_text(encoding="utf-8-sig")
    start = source.find("public void Uranus1OnTheOffensive()")
    end = source.find("public void SelectedCarrierTrigger()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Uranus I setup method boundaries are unavailable")
    method = source[start:end]
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    calls = []
    cursor = 0
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Uranus I source squad list is malformed")
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                method[opening + 1:closing],
            )]
        suffix = method[closing + 1:closing + 180]
        point = re.search(
            r"new Vector2\(\s*(-?\d+(?:\.\d+)?)\s*,\s*"
            r"(-?\d+(?:\.\d+)?)\s*\)", suffix,
        )
        if not specs:
            raise ValueError("Unity Uranus I source deployment route is unavailable")
        spawn = ([float(point.group(1)), float(point.group(2))]
                 if point is not None else
                 [0.0, 0.0] if "Vector2.zero" in suffix else None)
        if spawn is None:
            raise ValueError("Unity Uranus I source deployment route is unavailable")
        calls.append({"specs": specs,
                      "spawn": spawn,
                      "entry": [0.0, 0.0]})
        cursor = closing + 1
    expected = [
        [("Wasp", 2, True, True), ("Hornet", 4, True, True)],
        [("Wasp", 2, True, True), ("Leafcutter", 1, False, True),
         ("Leafcutter", 1, False, True)],
        [("Bumblebee", 1, False, False), ("YellowJacket", 4, True, True)],
    ]
    if [call["specs"] for call in calls] != expected or len(calls) != 3:
        raise ValueError("Unity Uranus I source deployment compositions changed")
    player_side = scene.get("targeting_context", {}).get("user_side")
    if player_side not in (1, 2):
        raise ValueError("Original Uranus I has no source player side")
    used: set[int] = set()
    for call in calls:
        selected = _source_saved_squad_selection(
            scene, 3 - player_side, call["specs"], used,
        )
        if len(selected) != len(call["specs"]):
            raise ValueError(
                "Original Uranus I save roster lacks a source-selected Bee squad"
            )
        used.update(selected)
        call["saved_squad_ids"] = selected
    return calls


def _source_saved_squad_veterans(
    scene: dict, side: int, excluded: set[int] | None = None,
) -> list[int]:
    """Return source-order battle-tested reserves from the full save roster."""
    excluded = excluded or set()
    roster = scene.get("saved_squad_roster")
    if isinstance(roster, list):
        return [squad["saved_squad_id"] for squad in sorted(
            roster, key=lambda row: row.get("saved_squad_order", -1),
        ) if squad.get("side") == side and
            squad.get("saved_squad_id") not in excluded and
            squad.get("is_loaded_into_level") is False and
            is_int(squad.get("saved_squad_id"), 1, (1 << 63) - 1) and
            is_int(squad.get("battles_fought"), 1, (1 << 31) - 1) and
            any(isinstance(ship, dict) and ship.get("is_dead") is False
                for ship in squad.get("ships", []))]
    return [squad["saved_squad_id"] for squad in sorted(
        scene.get("squads", []), key=lambda row: row.get("saved_squad_order", -1),
    ) if squad.get("side") == side and
        squad.get("saved_squad_id") not in excluded and
        squad.get("saved_squad_is_loaded_into_level") is not True and
        is_int(squad.get("saved_squad_id"), 1, (1 << 63) - 1) and
        is_int(squad.get("saved_squad_battles_fought"), 1, (1 << 31) - 1) and
        squad.get("member_ids")]


def _source_pluto_anomaly_starting_squads(scene: dict, player_side: int) -> list[int]:
    """Resolve Pluto I's initial composition calls against the checked-in save.

    Level.Pluto1Anomaly selects two real SavedSquads before any trigger can
    run. A physical capture records the resulting live actors, while the
    Unity setup method and campaign database remain authoritative for which
    saved identities must own them.
    """
    root = Path(__file__).resolve().parents[2]
    source = (root / "Scripts/Levels/Level.Campaign.Pluto.cs").read_text(
        encoding="utf-8-sig",
    )
    start = source.find("public void Pluto1Anomaly()")
    end = source.find("public void Pluto2Reinforcements()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Pluto I setup method boundaries are unavailable")
    method = source[start:end]
    trigger = method.find("new Trigger(")
    if trigger >= 0:
        method = method[:trigger]
    pattern = re.compile(
        r"GetSquadByComposition\(\s*this\s*,\s*"
        r"(?:ConfigData\.)?ShipTypes\.(\w+)\s*,\s*(\d+)"
        r"(?:\s*,\s*(true|false))?"
        r"(?:\s*,\s*(true|false))?\s*\)",
    )
    specs = [
        (name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in pattern.findall(method)
    ]
    if specs != [("Scout", 1, False, False), ("Honeybee", 1, False, False)]:
        raise ValueError("Unity Pluto I initial saved-squad compositions changed")

    # Resolve the startup calls against the pre-level roster. The captured
    # Level marks these squads loaded after setup, so clear only that runtime
    # bit in the temporary resolver view; all persistent DB ordering and
    # membership remain untouched.
    roster = scene.get("saved_squad_roster")
    if not isinstance(roster, list):
        return []
    source_view = dict(scene)
    source_view["saved_squad_roster"] = [
        {**squad, "is_loaded_into_level": False}
        for squad in roster if isinstance(squad, dict)
    ]
    selected = _source_saved_squad_selection(source_view, player_side, specs)
    if len(selected) != len(specs):
        raise ValueError(
            "Unity Pluto I has no complete Scout/Honeybee composition in the campaign save"
        )
    if not scene.get("ships") and not scene.get("squads"):
        return selected
    live = [squad for squad in scene.get("squads", [])
            if isinstance(squad, dict) and squad.get("saved_squad_id", 0) > 0]
    live_by_saved_id = {squad.get("saved_squad_id"): squad for squad in live}
    if (len(live_by_saved_id) != len(live) or
            any(saved_id not in live_by_saved_id for saved_id in selected)):
        raise ValueError(
            "Unity Pluto I live squads disagree with source composition selection "
            "from campaign_fleet_data and campaign_saved_squads_data"
        )
    roster_by_id = {squad["saved_squad_id"]: squad for squad in source_view["saved_squad_roster"]}
    ships_by_id = {ship["entity_id"]: ship for ship in scene.get("ships", [])
                   if isinstance(ship, dict)}
    for saved_id in selected:
        saved = roster_by_id[saved_id]
        deployed = live_by_saved_id[saved_id]
        expected_members = sorted(
            (ship["fleet_ship_id"], ship["ship_type"])
            for ship in saved["ships"] if ship["is_dead"] is False
        )
        actual_members = sorted(
            (ships_by_id[ship_id].get("fleet_ship_id"),
             ships_by_id[ship_id].get("ship_type"))
            for ship_id in deployed["member_ids"]
            if ship_id in ships_by_id
        )
        if actual_members != expected_members:
            raise ValueError(
                f"Unity Pluto I deployed members disagree with saved squad {saved_id}"
            )
    return selected


def _source_pluto_reinforcements_starting_squads(
    scene: dict, player_side: int,
) -> list[int]:
    """Check Pluto II's initial deployment against its setup code and save DB."""
    root = Path(__file__).resolve().parents[2]
    source = (root / "Scripts/Levels/Level.Campaign.Pluto.cs").read_text(
        encoding="utf-8-sig",
    )
    start = source.find("public void Pluto2Reinforcements()")
    end = source.find("public void Pluto3Pushback()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Pluto II setup method boundaries are unavailable")
    method = source[start:end]
    spawn = method.find("LevelConstructor.SpawnShipsAndSquads(")
    if spawn < 0:
        raise ValueError("Unity Pluto II has no initial saved-squad deployment")
    list_start = method.find("new List<SavedSquad>()", spawn)
    opening = method.find("{", list_start)
    if list_start < 0 or opening < 0:
        raise ValueError("Unity Pluto II initial squad list is malformed")
    depth = 0
    closing = None
    for offset in range(opening, len(method)):
        if method[offset] == "{":
            depth += 1
        elif method[offset] == "}":
            depth -= 1
            if depth == 0:
                closing = offset
                break
    if closing is None:
        raise ValueError("Unity Pluto II initial squad list is unterminated")
    specs = [
        (name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            method[opening + 1:closing],
        )
    ]
    expected = [
        ("Scout", 1, False, False), ("Scout", 1, False, False),
        ("Gunship", 2, True, False), ("Gunship", 2, True, False),
    ]
    if specs != expected:
        raise ValueError("Unity Pluto II initial squad compositions changed")

    roster = scene.get("saved_squad_roster")
    if not isinstance(roster, list):
        return []
    source_view = dict(scene)
    source_view["saved_squad_roster"] = [
        {**squad, "is_loaded_into_level": False}
        for squad in roster if isinstance(squad, dict)
    ]
    selected = _source_saved_squad_selection(source_view, player_side, specs)
    if len(selected) != len(specs):
        raise ValueError("Unity Pluto II has no complete initial composition in the campaign save")
    if not scene.get("ships") and not scene.get("squads"):
        return selected
    deployed = sorted(
        (squad for squad in scene.get("squads", [])
         if isinstance(squad, dict) and squad.get("saved_squad_id", 0) > 0),
        key=lambda squad: squad.get("item_id", -1),
    )
    if [squad.get("saved_squad_id") for squad in deployed[:len(specs)]] != selected:
        raise ValueError(
            "Unity Pluto II deployed squads disagree with setup-code selection "
            "from campaign_fleet_data and campaign_saved_squads_data"
        )
    return selected


def _source_pluto_reinforcements_wave(scene: dict, player_side: int) -> list[dict]:
    """Translate Pluto II's post-tutorial Bee wave from its source call."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Pluto.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Pluto2Reinforcements()")
    end = source.find("public void Pluto3Pushback()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Pluto II source method boundaries are unavailable")
    method = source[start:end]
    marker = "LevelConstructor.SpawnShipsAndSquads(new List<SavedSquad>()"
    blocks = []
    cursor = 0
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        if opening < 0:
            raise ValueError("Unity Pluto II source squad list is malformed")
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Pluto II source squad list is malformed")
        block = method[opening + 1:closing]
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                block,
            )]
        call_end = method.find(");", closing)
        if call_end < 0:
            raise ValueError("Unity Pluto II spawn call is incomplete")
        arguments = _source_call_arguments(method[closing + 1:call_end])
        blocks.append((specs, arguments))
        cursor = closing + 1
    if len(blocks) != 2 or any(not specs for specs, _ in blocks):
        raise ValueError("Unity Pluto II source squad composition changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Pluto II needs the source Bee starting position")
    home = homes[2 - player_side]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Pluto II needs a finite source Bee starting position")
    route = blocks[1][1]
    if len(route) != 3 or route[2] != "true":
        raise ValueError("Unity Pluto II reinforcement call has an unsupported spawn mode")
    spawn_match = re.fullmatch(
        r"new Vector2\(\s*(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*"
        r"(-?[0-9]+(?:\.[0-9]+)?)\s*\)", route[0],
    )
    entry_match = re.fullmatch(
        r"StartingPositions\[ConfigData\.Configuration\.AISide\s*-\s*1\]",
        route[1],
    )
    if spawn_match is None or entry_match is None:
        raise ValueError("Unity Pluto II reinforcement route is unsupported")
    selected = _source_saved_squad_selection(scene, 3 - player_side, blocks[1][0])
    return [{
        "on_campaign_cue": "pluto_reinforcements_combat_ready",
        "saved_squad_ids": selected,
        "spawn": [float(spawn_match.group(1)), float(spawn_match.group(2))],
        "entry": home,
    }]


def _source_pluto_pushback_wave(scene: dict, player_side: int) -> list[dict]:
    """Translate Pluto III's dialogue released Bee squads from Unity source."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Pluto.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Pluto3Pushback()")
    end = source.find("public void Pluto4BluerPastures()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Pluto III source method boundaries are unavailable")
    method = source[start:end]
    block_match = re.search(
        r"AddReinforcementSquads\(new List<SavedSquad>\(\)\s*\{(.*?)\}\s*,\s*"
        r"CurrentLevelOptions\.AIStartingPosition\s*-\s*new Vector2\((-?\d+),\s*(-?\d+)\),\s*"
        r"CurrentLevelOptions\.AIStartingPosition\)", method, re.S,
    )
    if not block_match:
        raise ValueError("Unity Pluto III source reinforcement call changed")
    specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            block_match.group(1),
        )]
    # In C# this call supplies two bools after every count; retain Unity's
    # actual GetSquadByComposition selection policy in the native author.
    approach = (int(block_match.group(2)), int(block_match.group(3)))
    if (not specs or
            "Stage.CutsceneManager.HitDialogueBreak" not in method):
        raise ValueError("Unity Pluto III reinforcement composition or trigger changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Pluto III needs the source Bee starting position")
    home = homes[2 - player_side]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Pluto III needs a finite source Bee starting position")
    spawn = [home[0] - approach[0], home[1] - approach[1]]
    selected = _source_saved_squad_selection(scene, 3 - player_side, specs)
    return [{"on_campaign_cue": "pluto_pushback_combat_ready",
             "saved_squad_ids": selected, "spawn": spawn, "entry": home}]


def _source_call_arguments(tail: str) -> tuple[str, ...]:
    """Split Unity method arguments without splitting nested expressions."""
    if not tail.lstrip().startswith(","):
        raise ValueError("Unity reinforcement call has no authored route arguments")
    arguments = []
    start = tail.index(",") + 1
    parens = brackets = 0
    for index in range(start, len(tail)):
        character = tail[index]
        if character == "(":
            parens += 1
        elif character == ")":
            parens -= 1
        elif character == "[":
            brackets += 1
        elif character == "]":
            brackets -= 1
        elif character == "," and parens == 0 and brackets == 0:
            arguments.append(tail[start:index].strip())
            start = index + 1
        if parens < 0 or brackets < 0:
            raise ValueError("Unity reinforcement route expression is unbalanced")
    arguments.append(tail[start:].strip())
    if parens != 0 or brackets != 0 or any(not row for row in arguments):
        raise ValueError("Unity method call has malformed source arguments")
    return tuple(arguments)


def _source_two_route_arguments(tail: str) -> tuple[str, str]:
    """Read the two source positions passed to a reinforcement call."""
    arguments = _source_call_arguments(tail)
    if len(arguments) != 2:
        raise ValueError("Unity reinforcement call needs exactly two source route arguments")
    return arguments[0], arguments[1]


def _source_pluto_evacuation_waves(scene: dict, player_side: int) -> list[dict]:
    """Translate Pluto IV's four source timers and SavedSquad selections."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Pluto.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Pluto4BluerPastures()")
    end = source.find("\n        }\n    }", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Pluto IV source method boundaries are unavailable")
    method = source[start:end]
    calls = []
    cursor = 0
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Pluto IV source squad list is malformed")
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                method[opening + 1:closing],
            )]
        call_end = method.find(");", closing)
        if call_end < 0:
            raise ValueError("Unity Pluto IV reinforcement call is incomplete")
        routes = _source_two_route_arguments(method[closing + 1:call_end])
        calls.append((specs, routes))
        cursor = closing + 1
    first_specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            method[method.find("firstSquads.AddRange("):method.find("AddReinforcementSquads(firstSquads,")],
        )]
    timer_values = [
        (int(name), float(value)) for name, value in re.findall(
            r"ScaledTimer\s+wave([234])\s*=\s*new\s+ScaledTimer\s*\(\s*"
            r"([0-9]+(?:\.[0-9]+)?)f\s*,",
            method,
        )
    ]
    if (not first_specs or any(not specs for specs, _ in calls) or len(calls) != 3 or
            [name for name, _ in timer_values] != [2, 3, 4] or
            any(delay <= 0 for _, delay in timer_values) or
            [delay for _, delay in timer_values] != sorted(
                delay for _, delay in timer_values
            ) or
            method.find("AddReinforcementSquads(firstSquads,") < 0):
        raise ValueError("Unity Pluto IV source wave composition or schedule changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Pluto IV needs the source Bee starting position")
    home = homes[2 - player_side]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Pluto IV needs a finite source Bee starting position")
    enemy_side = 3 - player_side
    def resolve_route(expression: str) -> list[float]:
        home_expression = "StartingPositions[ConfigData.Configuration.AISide - 1]"
        if expression == home_expression:
            return list(home)
        offset_match = re.fullmatch(
            re.escape(home_expression) +
            r"\s*\+\s*new Vector2\(\s*(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*"
            r"(-?[0-9]+(?:\.[0-9]+)?)\s*\)", expression,
        )
        if offset_match:
            return [home[0] + float(offset_match.group(1)),
                    home[1] + float(offset_match.group(2))]
        vector_match = re.fullmatch(
            r"new Vector2\(\s*(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*"
            r"(-?[0-9]+(?:\.[0-9]+)?)\s*\)", expression,
        )
        if vector_match:
            return [float(vector_match.group(1)), float(vector_match.group(2))]
        raise ValueError("Unity Pluto IV reinforcement route is unsupported")

    veterans = _source_saved_squad_veterans(scene, enemy_side)
    first_composition = _source_saved_squad_selection(
        scene, enemy_side, first_specs, set(veterans),
    )
    first_call = method.find("AddReinforcementSquads(firstSquads,")
    first_call_end = method.find(");", first_call)
    if first_call_end < 0:
        raise ValueError("Unity Pluto IV first reinforcement call is incomplete")
    first_routes = _source_two_route_arguments(
        method[first_call + len("AddReinforcementSquads(firstSquads"):first_call_end]
    )
    waves = [{"after_seconds": 0.1,
              "saved_squad_ids": veterans + first_composition,
              "spawn": resolve_route(first_routes[0]),
              "entry": resolve_route(first_routes[1])}]
    for index, ((_, delay), (specs, routes)) in enumerate(
            zip(timer_values, calls), start=1):
        selected = _source_saved_squad_selection(scene, enemy_side, specs)
        waves.append({"after_seconds": delay, "saved_squad_ids": selected,
                      "spawn": resolve_route(routes[0]),
                      "entry": resolve_route(routes[1])})
    return waves


def _source_neptune_seize_waves(scene: dict, player_side: int) -> list[dict]:
    """Translate Neptune I's five setup-time SavedSquad deployment calls."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Neptune.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Neptune1SeizeTheMeans()")
    end = source.find("public void Neptune2OfProduction()", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Neptune I source method boundaries are unavailable")
    method = source[start:end]
    positions = {
        int(index): [float(x), float(y)] for index, x, y in re.findall(
            r"miningAsteroids\[(\d+)\]\.transform\.localPosition\s*=\s*"
            r"new Vector2\(\s*(-?\d+(?:\.\d+)?)\s*,\s*"
            r"(-?\d+(?:\.\d+)?)\s*\)", method,
        )
    }
    if positions != {
        0: [80.0, 300.0], 1: [-320.0, -245.0],
        2: [-270.0, 390.0], 3: [-20.0, -175.0],
        4: [155.0, -120.0],
    }:
        raise ValueError("Unity Neptune I mining asteroid locations changed")

    specs_by_group = []
    cursor = 0
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Neptune I source squad list is malformed")
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                method[opening + 1:closing],
            )]
        call_end = method.find(");", closing)
        if not specs or call_end < 0:
            raise ValueError("Unity Neptune I source reinforcement call is incomplete")
        routes = _source_two_route_arguments(method[closing + 1:call_end])
        route = re.fullmatch(
            r"miningAsteroids\[(\d+)\]\.transform\.localPosition", routes[0],
        )
        if (route is None or routes[1] != "Vector2.zero" or
                int(route.group(1)) not in positions):
            raise ValueError("Unity Neptune I source reinforcement route changed")
        specs_by_group.append((specs, positions[int(route.group(1))]))
        cursor = closing + 1
    if len(specs_by_group) != 5:
        raise ValueError("Unity Neptune I must define five physical Bee deployment groups")

    selected, waves = set(), []
    for specs, spawn in specs_by_group:
        ids = _source_saved_squad_selection(
            scene, 3 - player_side, specs, selected,
        )
        if len(ids) != len(specs):
            raise ValueError("Unity Neptune I saved roster cannot satisfy a source enemy group")
        selected.update(ids)
        waves.append({
            "after_seconds": 0.1,
            "saved_squad_ids": ids,
            "spawn": spawn,
            "entry": [0.0, 0.0],
        })
    return waves


def _source_neptune_pressing_forward_wave(scene: dict, player_side: int) -> list[dict]:
    """Translate Neptune III's setup-time blockade deployment."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Neptune3PressingForward.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Neptune3PressingForwardCampaign()")
    end = source.find("public void", start + 1)
    if start < 0:
        raise ValueError("Unity Neptune III source mission method is unavailable")
    method = source[start:end if end >= 0 else len(source)]
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    position = method.find(marker)
    opening = method.find("{", position + len(marker)) if position >= 0 else -1
    if opening < 0:
        raise ValueError("Unity Neptune III source reinforcement list is unavailable")
    depth = 0
    closing = None
    for offset in range(opening, len(method)):
        depth += (method[offset] == "{") - (method[offset] == "}")
        if depth == 0:
            closing = offset
            break
    if closing is None:
        raise ValueError("Unity Neptune III source reinforcement list is malformed")
    specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            method[opening + 1:closing],
        )]
    call_end = method.find(");", closing)
    if not specs or call_end < 0:
        raise ValueError("Unity Neptune III source reinforcement call is incomplete")
    routes = _source_two_route_arguments(method[closing + 1:call_end])
    if routes != (
        "CurrentLevelOptions.AIStartingPosition - new Vector2(-100, 0)",
        "CurrentLevelOptions.AIStartingPosition",
    ):
        raise ValueError("Unity Neptune III reinforcement route changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Neptune III needs both source starting positions")
    home = homes[2 - player_side]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Neptune III needs a finite Bee starting position")
    selected = _source_saved_squad_selection(scene, 3 - player_side, specs, set())
    if len(selected) != len(specs):
        raise ValueError("Unity Neptune III saved roster cannot satisfy its source blockade")
    return [{
        "after_seconds": 0.1,
        "saved_squad_ids": selected,
        "spawn": [home[0] + 100.0, home[1]],
        "entry": home,
    }]


def _source_titania_beenoculars_waves(scene: dict, player_side: int) -> list[dict]:
    """Translate Titania II's opening and all source-timed Bee waves."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Titania2Beenoculars.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Titania2BeenocularsCampaign()")
    end = source.find("private void StageTitania2HumanFleetAtCenter", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Titania II source mission boundaries are unavailable")
    method = source[start:end]
    bounds = scene.get("bounds")
    minimum = bounds.get("min") if isinstance(bounds, dict) else None
    maximum = bounds.get("max") if isinstance(bounds, dict) else None
    if (not isinstance(minimum, list) or not isinstance(maximum, list) or
            len(minimum) != 2 or len(maximum) != 2):
        raise ValueError("Original Titania II needs finite authored map bounds")
    bounds_values = [*minimum, *maximum]
    if any(type(value) not in (int, float) or not math.isfinite(value)
           for value in bounds_values):
        raise ValueError("Original Titania II has invalid authored map bounds")

    timers = [(match.start(), float(match.group(2))) for match in re.finditer(
        r"ScaledTimer\s+wave(\d+)\s*=\s*new\s+ScaledTimer\(\s*"
        r"([0-9]+(?:\.[0-9]+)?)f", method,
    )]
    if [delay for _, delay in timers] != [60.0, 120.0, 210.0, 300.0, 375.0]:
        raise ValueError("Unity Titania II source wave timers changed")
    source_opening, source_timed, _ = load_titania_beenoculars_waves()
    source_types = _source_ship_type_values()
    selected_ids, waves = set(), []
    cursor, marker = 0, "AddTitania2BeeWave(new List<SavedSquad>()"
    parsed_opening = []
    parsed_timed: dict[int, list[int]] = {}

    def append_wave(due: float, specs: list[tuple[str, int, bool, bool]],
                    normalized: tuple[float, float]) -> None:
        horizontal_entry = abs(normalized[0]) >= abs(normalized[1])
        for squad_index, spec in enumerate(specs):
            lane_offset = (squad_index - (len(specs) - 1) * 0.5) * 0.16
            x = normalized[0] if horizontal_entry else normalized[0] + lane_offset
            y = normalized[1] + lane_offset if horizontal_entry else normalized[1]
            horizontal = abs(x) >= abs(y)
            if not horizontal and y > 0:
                requested_height = max(0.35, min(0.85, abs(x)))
                requested_side = -1.0 if x < 0 else 1.0
                x = requested_side
                y = requested_height
                horizontal = True
            positive_edge = horizontal and x >= 0
            tangent_min = (minimum[1] + 24) if horizontal else (minimum[0] + 24)
            tangent_max = (maximum[1] - 24) if horizontal else (maximum[0] - 24)
            normalized_tangent = y if horizontal else x
            tangent = tangent_min + (tangent_max - tangent_min) * (
                max(-1.0, min(1.0, normalized_tangent)) + 1.0
            ) * 0.5
            if horizontal:
                spawn = [maximum[0] + 80 if positive_edge else minimum[0] - 80, tangent]
                entry = [maximum[0] - 28 if positive_edge else minimum[0] + 28, tangent]
            else:
                spawn = [tangent, minimum[1] - 80]
                entry = [tangent, minimum[1] + 28]
            ids = _source_saved_squad_selection(
                scene, 3 - player_side, [spec], selected_ids,
            )
            selected_ids.update(ids)
            types = [source_types[spec[0]]]
            parsed = parsed_opening if due == 0.1 else parsed_timed.setdefault(int(due), [])
            parsed.extend(types)
            waves.append({
                "after_seconds": due,
                "saved_squad_ids": ids,
                "spawn": spawn,
                "entry": entry,
            })

    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Titania II source squad list is malformed")
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                method[opening + 1:closing],
            )]
        call_end = method.find(");", closing)
        if not specs or call_end < 0:
            raise ValueError("Unity Titania II source reinforcement call is incomplete")
        route = _source_call_arguments(method[closing + 1:call_end])
        if len(route) != 2:
            raise ValueError("Unity Titania II source lane is incomplete")
        try:
            normalized = tuple(float(value.removesuffix("f")) for value in route)
        except ValueError as error:
            raise ValueError("Unity Titania II source lane is not numeric") from error
        due = next((delay for timer_position, delay in reversed(timers)
                    if timer_position < position), 0.1)
        append_wave(due, specs, normalized)
        cursor = closing + 1
    if len(parsed_opening) != len(source_opening) or set(parsed_timed) != set(source_timed):
        raise ValueError("Unity Titania II source opening or timed waves changed")
    for due, expected in source_timed.items():
        if parsed_timed.get(due) != list(expected):
            raise ValueError("Unity Titania II source timed wave composition changed")

    for extra in load_titania_beenoculars_enhancement_waves():
        specs = [(name, count, True, True)
                 for name, count in extra["squads"]]
        append_wave(
            extra["after_seconds"], specs,
            (extra["normalized_x"], extra["normalized_y"]),
        )
    if not waves:
        raise ValueError("Unity Titania II source has no physical reinforcement squads")
    return waves


def source_neptune_production_waves(scene: dict, player_side: int) -> list[dict]:
    """Translate Neptune II's timed physical SavedSquad arrivals."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Neptune.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("private void StartNeptune2Waves()")
    end = source.find("private List<SavedSquad> BuildNeptune2LateWave", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Neptune II source wave methods are unavailable")
    method = source[start:end]
    calls = []
    cursor = 0
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Neptune II source squad list is malformed")
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                method[opening + 1:closing],
            )]
        calls.append(specs)
        cursor = closing + 1
    build_method = source[end:source.find("private void CancelNeptune2Waves", end)]
    base_late_match = re.search(
        r"List<SavedSquad>\s+squads\s*=\s*new\s+List<SavedSquad>\s*\(\s*\)\s*\{([^{}]*)\}",
        build_method, re.S,
    )
    growth_match = re.search(
        r"for\s*\(\s*int\s+i\s*=\s*0\s*;\s*i\s*<\s*waveCount\s*-\s*(\d+)\s*;\s*i\+\+\s*\)\s*\{([^{}]*)\}",
        build_method, re.S,
    )
    def source_compositions(block: str) -> list[tuple[str, int, bool, bool]]:
        return [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                block,
            )]
    base_late_specs = source_compositions(base_late_match.group(1)) if base_late_match else []
    late_wave_growth = source_compositions(growth_match.group(2)) if growth_match else []
    growth_threshold = int(growth_match.group(1)) if growth_match else 0
    wave4_specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            method[method.find("reinforcementSquads.AddRange(new List<SavedSquad>()"):
                   method.find("AddReinforcementSquads(reinforcementSquads,")],
        )]
    opening_delays = []
    for wave_number in range(1, 5):
        matches = re.findall(
            rf"ScaledTimer\s+wave{wave_number}\s*=\s*new\s+ScaledTimer\s*\(\s*"
            r"([0-9]+(?:\.[0-9]+)?)f\s*,",
            method,
        )
        if len(matches) != 1:
            raise ValueError("Unity Neptune II source must define each opening wave timer once")
        opening_delays.append(float(matches[0]))
    repeat_delays = re.findall(r"wave5\.Reuse\s*\(\s*([0-9]+(?:\.[0-9]+)?)f\s*,", method)
    initial_wave_counts = re.findall(r"int\s+waveCount\s*=\s*(\d+)\s*;", method)
    increment_counts = re.findall(r"waveCount\s*\+\+\s*;", method)
    if (len(repeat_delays) != 1 or
            len(initial_wave_counts) != 1 or len(increment_counts) != 1 or
            any(delay <= 0 for delay in opening_delays) or
            opening_delays != sorted(set(opening_delays)) or
            float(repeat_delays[0]) <= 0):
        raise ValueError("Unity Neptune II source wave schedule is invalid")
    repeat_delay = float(repeat_delays[0])
    initial_wave_count = int(initial_wave_counts[0])
    source_start_offsets = re.findall(
        r"CurrentLevelOptions\.AIStartingPosition\s*-\s*new\s+Vector2\s*\(\s*"
        r"(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*(-?[0-9]+(?:\.[0-9]+)?)\s*\)",
        method,
    )
    if (len(calls) != 3 or any(not specs for specs in calls) or
            not wave4_specs or not base_late_specs or not late_wave_growth or
            growth_threshold <= 0 or len(source_start_offsets) != 5 or
            len(set(source_start_offsets)) != 1 or
            len(re.findall(r",\s*CurrentLevelOptions\.AIStartingPosition\s*\)", method)) != 5):
        raise ValueError("Unity Neptune II source wave compositions or schedule changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Neptune II needs the source Bee starting position")
    home = homes[2 - player_side]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Neptune II needs a finite source Bee starting position")
    selected_ids: set[int] = set()
    waves = []
    enemy_side = 3 - player_side
    source_offset = tuple(float(value) for value in source_start_offsets[0])
    spawn = [home[0] - source_offset[0], home[1] - source_offset[1]]
    for delay, specs in zip(opening_delays[:3], calls):
        selected = _source_saved_squad_selection(
            scene, enemy_side, specs, selected_ids,
        )
        selected_ids.update(selected)
        waves.append({"after_seconds": delay, "saved_squad_ids": selected,
                      "spawn": spawn, "entry": home})
    veterans = _source_saved_squad_veterans(scene, enemy_side, selected_ids)
    selected = _source_saved_squad_selection(
        scene, enemy_side, wave4_specs, selected_ids | set(veterans),
    )
    waves.append({"after_seconds": opening_delays[3],
                  "saved_squad_ids": veterans + selected,
                  "spawn": spawn, "entry": home})
    selected_ids.update(veterans)
    selected_ids.update(selected)
    wave_number = initial_wave_count + 1
    while True:
        after_seconds = opening_delays[3] + (
            wave_number - initial_wave_count
        ) * repeat_delay
        specs = base_late_specs + late_wave_growth * max(
            0, wave_number - growth_threshold,
        )
        selected = _source_saved_squad_selection(
            scene, enemy_side, specs, selected_ids,
        )
        if not selected:
            waves.append({
                "after_seconds": after_seconds,
                "saved_squad_ids": [],
                "repeat_after_seconds": repeat_delay,
                "spawn": spawn, "entry": home,
            })
            break
        selected_ids.update(selected)
        waves.append({
            "after_seconds": after_seconds,
            "saved_squad_ids": selected,
            "spawn": spawn, "entry": home,
        })
        wave_number += 1
    return waves


def _source_uranus_defensive_waves(scene: dict, player_side: int) -> list[dict]:
    """Translate Uranus II's six timers into nine source-routed fleets."""
    authored_waves, upper_spawn_offset, lower_spawn, lower_entry, \
        saved_squad_prefix_due = load_uranus_defensive_reinforcement_waves()
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Uranus2.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("private void StartUranus2Waves(")
    end = source.find("private void QueueUranus2FinalDialogue", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Uranus II source wave method boundaries are unavailable")
    method = source[start:end]
    calls = []
    cursor = 0
    marker = "AddReinforcementSquads(new List<SavedSquad>()"
    while (position := method.find(marker, cursor)) >= 0:
        opening = method.find("{", position + len(marker))
        depth = 0
        closing = None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Uranus II source squad list is malformed")
        calls.append((position, [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                method[opening + 1:closing],
            )]))
        cursor = closing + 1
    upper5_start = method.find("reinforcementSquads.AddRange(new List<SavedSquad>()")
    upper5_end = method.find("AddReinforcementSquads(reinforcementSquads, upperPositions[0]", upper5_start)
    upper5_specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            method[upper5_start:upper5_end],
        )]
    lower5_start = method.find("reinforcementSquads = new List<SavedSquad>()")
    lower5_specs = []
    if lower5_start >= 0:
        lower5_open = method.find("{", lower5_start)
        depth, lower5_close = 0, None
        for offset in range(lower5_open, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                lower5_close = offset
                break
        if lower5_close is not None:
            lower5_specs = [(name, int(count), fewer == "true", more == "true")
                for name, count, fewer, more in re.findall(
                    r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                    r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                    method[lower5_open + 1:lower5_close],
                )]
    source_type_values = _source_ship_type_values()
    authored_specs = [specs for _, specs in sorted(
        [*calls, (upper5_start, upper5_specs), (lower5_start, lower5_specs)],
        key=lambda row: row[0],
    )]
    source_formations = [
        list(formation)
        for due in sorted(authored_waves)
        for formation in authored_waves[due]
    ]
    authored_formations = [
        [source_type_values[name] for name, _, _, _ in specs
         if name in source_type_values]
        for specs in authored_specs
    ]
    timers = []
    for wave_number in range(1, 7):
        matches = re.findall(
            rf"ScaledTimer\s+wave{wave_number}\s*=\s*new\s+ScaledTimer\s*\(\s*"
            r"([0-9]+(?:\.[0-9]+)?)f\s*,",
            method,
        )
        if len(matches) != 1:
            raise ValueError("Unity Uranus II source must define each wave timer once")
        timers.append(float(matches[0]))
    if (upper5_start < 0 or lower5_start < 0 or len(calls) != 7 or
            len(authored_specs) != 9 or
            any(not specs or any(name not in source_type_values or count < 1
                                 for name, count, _, _ in specs)
                for specs in authored_specs) or
            authored_formations != source_formations or
            any(delay <= 0 for delay in timers) or
            timers != sorted(set(timers)) or
            timers != sorted(authored_waves)):
        raise ValueError("Unity Uranus II source wave compositions or schedule changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Uranus II needs its source Bee starting position")
    home = homes[2 - player_side]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Uranus II needs a finite source Bee starting position")
    used: set[int] = set()
    waves = []
    upper_spawn = [home[0] + upper_spawn_offset[0],
                   home[1] + upper_spawn_offset[1]]
    routes = [
        (timers[0], [(0, home, upper_spawn)]),
        (timers[1], [(1, home, upper_spawn)]),
        (timers[2], [(2, home, upper_spawn)]),
        (timers[3], [(3, home, upper_spawn),
                     (4, lower_entry, lower_spawn)]),
        (timers[4], [(5, home, upper_spawn),
                     (6, lower_entry, lower_spawn)]),
        (timers[5], [(7, home, upper_spawn),
                     (8, lower_entry, lower_spawn)]),
    ]
    enemy_side = 3 - player_side
    for delay, deployments in routes:
        for index, entry, spawn in deployments:
            veterans = []
            if delay == saved_squad_prefix_due and index == 5:
                veterans = _source_saved_squad_veterans(scene, enemy_side, used)
            selected = _source_saved_squad_selection(
                scene, enemy_side, authored_specs[index], used | set(veterans),
            )
            used.update(veterans)
            used.update(selected)
            waves.append({"after_seconds": delay,
                          "saved_squad_ids": veterans + selected,
                          "spawn": spawn, "entry": entry})
    return waves


def _source_uranus_new_threat_wave(scene: dict, player_side: int) -> list[dict]:
    """Translate Uranus III's delayed reinforcement from its source callback."""
    source_due, source_types, spawn_offset = \
        load_uranus_new_threat_reinforcement_wave()
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Level.Campaign.Uranus3.cs")
    source = source_file.read_text(encoding="utf-8")
    timers = list(re.finditer(
        r"ScaledTimer\s+reinforcements\s*=\s*new\s+ScaledTimer\s*\(\s*"
        r"([0-9]+(?:\.[0-9]+)?)f\s*,\s*\(\)\s*=>\s*\{",
        source,
    ))
    if len(timers) != 1 or float(timers[0].group(1)) != source_due:
        raise ValueError("Unity Uranus III reinforcement timer disagrees with its source contract")
    timer_start = timers[0].start()
    add = source.find("AddReinforcementSquads(new List<SavedSquad>()", timer_start)
    if add < 0:
        raise ValueError("Unity Uranus III delayed reinforcement call is unavailable")
    opening = source.find("{", add + len("AddReinforcementSquads(new List<SavedSquad>()"))
    depth = 0
    closing = None
    for offset in range(opening, len(source)):
        depth += (source[offset] == "{") - (source[offset] == "}")
        if depth == 0:
            closing = offset
            break
    if closing is None:
        raise ValueError("Unity Uranus III delayed squad list is malformed")
    specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            source[opening + 1:closing],
        )]
    call_end = source.find(");", closing)
    callback_end = source.find("});", closing)
    callback = source[timer_start:callback_end] if callback_end >= 0 else ""
    route = re.search(
        r"\}\s*,\s*spawnPositions\[0\]\s*,\s*spawnPositions\[1\]\s*\)",
        source[closing:call_end + 2] if call_end >= 0 else "",
    )
    type_values = _source_ship_type_values()
    if (not specs or any(name not in type_values or count < 1
                         for name, count, _, _ in specs) or
            tuple(type_values[name] for name, _, _, _ in specs) != source_types or
            not route or callback_end < 0 or
            "AddReinforcementsToHivemindCommandQueue();" not in callback or
            "Uranus_ANewThreat.GetRange(7, 2)" not in callback):
        raise ValueError("Unity Uranus III delayed wave composition, route, or follow-up changed")
    homes = scene.get("starting_positions")
    if not isinstance(homes, list) or len(homes) != 2:
        raise ValueError("Original Uranus III needs source starting positions")
    home = homes[(3 - player_side) - 1]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in home)):
        raise ValueError("Original Uranus III needs a finite source Bee starting position")
    selected = _source_saved_squad_selection(scene, 3 - player_side, specs)
    return [{"after_seconds": source_due, "saved_squad_ids": selected,
             "spawn": [home[0] + spawn_offset[0], home[1] + spawn_offset[1]],
             "entry": home}]


def _source_titania_minesweeper_wave(
    scene: dict, player_side: int,
    selected_saved_squad_ids: set[int] | None = None,
) -> list[dict]:
    """Translate Titania I's timed patrol reinforcement from Unity source."""
    source_due, source_types, source_spawn, source_entry = \
        load_titania_minesweeper_reinforcement_wave()
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Titania1Minesweeper.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Titania1MinesweeperCampaign()")
    end = source.find("private bool IsShipOnSideNearPoint", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Titania I source method boundaries are unavailable")
    method = source[start:end]
    match = re.search(
        r"ScaledTimer\s+reinforcements\s*=\s*new\s+ScaledTimer\s*\(\s*"
        r"([0-9]+(?:\.[0-9]+)?)f\s*,\s*\(\)\s*=>\s*\{\s*"
        r"AddReinforcementSquads\(new List<SavedSquad>\(\)\s*\{(.*?)\}\s*,\s*"
        r"new Vector2\(\s*(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*"
        r"(-?[0-9]+(?:\.[0-9]+)?)\s*\),\s*new Vector2\(\s*"
        r"(-?[0-9]+(?:\.[0-9]+)?)\s*,\s*(-?[0-9]+(?:\.[0-9]+)?)\s*\)\s*\)",
        method, re.S,
    )
    if not match:
        raise ValueError("Unity Titania I reinforcement timer or route changed")
    source_values = _source_ship_type_values()
    specs = [(name, int(count), fewer == "true", more == "true")
        for name, count, fewer, more in re.findall(
            r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
            r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
            match.group(2),
        )]
    spawn = (float(match.group(3)), float(match.group(4)))
    entry = (float(match.group(5)), float(match.group(6)))
    if (float(match.group(1)) != source_due or
            spawn != source_spawn or entry != source_entry or
            not specs or any(name not in source_values or count < 1
                             for name, count, _, _ in specs) or
            tuple(source_values[name] for name, _, _, _ in specs) != source_types):
        raise ValueError("Unity Titania I source reinforcement composition changed")
    selected = _source_saved_squad_selection(
        scene, 3 - player_side, specs, selected_saved_squad_ids,
    )
    if len(selected) != len(specs):
        raise ValueError("Unity Titania I saved roster cannot satisfy its 90-second wave")
    if selected_saved_squad_ids is not None:
        selected_saved_squad_ids.update(selected)
    return [{"after_seconds": source_due, "saved_squad_ids": selected,
             "spawn": list(source_spawn), "entry": list(source_entry)}]


def _source_titania_minesweeper_initial_waves(
    scene: dict, player_side: int,
) -> tuple[list[dict], set[int]]:
    """Translate Titania I's five source patrol loops into real squads."""
    source_file = (Path(__file__).resolve().parents[2] /
                   "Scripts/Levels/Titania1Minesweeper.cs")
    source = source_file.read_text(encoding="utf-8")
    start = source.find("public void Titania1MinesweeperCampaign()")
    end = source.find("private bool IsShipOnSideNearPoint", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Titania I source patrol method boundaries are unavailable")
    method = source[start:end]
    waves, selected_ids = [], set()
    loop_counts = []
    for match in re.finditer(
            r"for\s*\(\s*int\s+i\s*=\s*0\s*;\s*i\s*<\s*(\d+)\s*;\s*i\+\+\s*\)",
            method):
        opening = method.find("{", match.end())
        depth, closing = 0, None
        for offset in range(opening, len(method)):
            depth += (method[offset] == "{") - (method[offset] == "}")
            if depth == 0:
                closing = offset
                break
        if closing is None:
            raise ValueError("Unity Titania I source patrol loop is malformed")
        body = method[opening + 1:closing]
        marker = "AddReinforcementSquads(new List<SavedSquad>()"
        call = body.find(marker)
        if call < 0:
            continue
        list_open = body.find("{", call + len(marker))
        list_depth, list_close = 0, None
        for offset in range(list_open, len(body)):
            list_depth += (body[offset] == "{") - (body[offset] == "}")
            if list_depth == 0:
                list_close = offset
                break
        if list_close is None:
            raise ValueError("Unity Titania I patrol squad list is malformed")
        specs = [(name, int(count), fewer == "true", more == "true")
            for name, count, fewer, more in re.findall(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+),"
                r"\s*(\d+)(?:,\s*(true|false))?(?:,\s*(true|false))?\)",
                body[list_open + 1:list_close],
            )]
        call_end = body.find(");", list_close)
        if len(specs) != 1 or call_end < 0:
            raise ValueError("Unity Titania I patrol source must deploy one homogeneous squad")
        routes = _source_two_route_arguments(body[list_close + 1:call_end])
        points = [re.fullmatch(
            r"new\s+Vector2\(\s*(-?\d+(?:\.\d+)?)\s*,\s*"
            r"(-?\d+(?:\.\d+)?)\s*\)", route,
        ) for route in routes]
        if any(point is None for point in points):
            raise ValueError("Unity Titania I patrol route changed")
        spawn, entry = [[float(point.group(axis)) for axis in (1, 2)]
                        for point in points]
        count = int(match.group(1))
        loop_counts.append(count)
        for _ in range(count):
            ids = _source_saved_squad_selection(
                scene, 3 - player_side, specs, selected_ids,
            )
            if len(ids) != 1:
                raise ValueError("Unity Titania I saved roster cannot satisfy a patrol squad")
            selected_ids.update(ids)
            waves.append({
                "after_seconds": 0.1,
                "saved_squad_ids": ids,
                "spawn": spawn,
                "entry": entry,
            })
    if loop_counts != [4, 3, 4, 4, 2] or len(waves) != 17:
        raise ValueError("Unity Titania I source patrol deployments changed")
    return waves, selected_ids


def _validate_source_campaign_options(
    scene: dict, level: dict, mission_id: int, player_side: int,
) -> None:
    """Keep captured campaign runtime flags tied to persisted LevelOptions."""
    schema_version = scene.get("schema_version", 0)
    option_ranges = {
        "Mining": (0, 1), "FogOfWar": (0, 1), "AsteroidOption": (0, 1, 2),
    }
    for name, allowed in option_ranges.items():
        if type(level[name]) is not int or level[name] not in allowed:
            raise ValueError(
                f"Original campaign mission {mission_id} has unsupported {name} option"
            )
    checks = (
        ("activate_mining", level["Mining"] == 1),
        ("activate_fog_of_war", level["FogOfWar"] == 1),
        ("activate_collision_asteroids", level["AsteroidOption"] > 0),
    )
    for field, expected in checks:
        actual = scene.get(field)
        if (schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN and
                type(actual) is not bool) or (
                actual is not None and actual != expected
        ):
            raise ValueError(
                f"Original campaign mission {mission_id} {field} disagrees "
                "with campaign_levels.json"
            )

    # Zero is Level.Setup's sentinel for the selected Map prefab default.
    positions = scene.get("starting_positions")
    if not isinstance(positions, list) or len(positions) != 2:
        if schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN:
            raise ValueError(
                f"Original campaign mission {mission_id} has no source starting positions"
            )
        return
    for option_name, side in (("UserStartingPosition", player_side),
                              ("AIStartingPosition", 3 - player_side)):
        # Titania II changes its user deployment after setup in source code.
        if mission_id == 8 and option_name == "UserStartingPosition":
            continue
        option = level[option_name]
        if (not isinstance(option, dict) or
                type(option.get("x")) not in (int, float) or
                type(option.get("y")) not in (int, float)):
            raise ValueError(
                f"Original campaign mission {mission_id} has invalid {option_name}"
            )
        expected = [option["x"], option["y"]]
        if expected == [0, 0]:
            continue
        actual = positions[side - 1]
        if isinstance(actual, dict):
            actual = [actual.get("x"), actual.get("y")]
        if (not isinstance(actual, list) or len(actual) != 2 or
                any(type(value) not in (int, float) or not math.isfinite(value)
                    for value in actual) or
                any(abs(value - target) > 0.001
                    for value, target in zip(actual, expected))):
            raise ValueError(
                f"Original campaign mission {mission_id} {option_name} "
                "disagrees with campaign_levels.json"
            )


def source_campaign_level_contract(scene: dict, level_contract: dict | None = None) -> dict:
    """Derive campaign fields fully identified by source Level data.

    Runtime-generated actor IDs, campaign-progress state, script queues,
    and reinforcement plans remain in the explicit Level contract unless
    the immutable source method and captured entities determine them.
    """
    mission_id = scene.get("source_level_options_id")
    if mission_id is None:
        return {}
    if type(mission_id) is not int:
        raise ValueError("Original campaign LevelOptions ID must be an integer")
    catalog = load_original_campaign_catalog()
    levels = _campaign_levels_for_scene(scene)
    if not 0 <= mission_id < len(levels):
        return {}
    source_level = levels[mission_id]
    expected_map = source_level["MapIndex"]
    if catalog[mission_id]["map_index"] != expected_map:
        raise ValueError(
            f"Original campaign mission {mission_id} map disagrees with CampaignMissionCatalog"
        )
    schema_version = scene.get("schema_version", 0)
    expected_background = ("pluto", "neptune", "titania", "uranus")[expected_map]
    background = scene.get("map_background")
    if ((schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN and
         background is None) or
            (background is not None and background != expected_background)):
        raise ValueError(
            f"Original campaign mission {mission_id} map prefab disagrees "
            "with campaign_levels.json"
        )
    source_name = scene.get("source_level_options_name")
    if ((schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN and source_name is None) or
            (source_name is not None and source_name != source_level["Name"])):
        raise ValueError(
            f"Original campaign mission {mission_id} name disagrees with campaign_levels.json"
        )
    source_capacity = scene.get("source_level_supply_capacity")
    invalid_capacity = source_capacity is not None and (
        type(source_capacity) is not int or
        ((schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN or source_capacity >= 0) and
         source_capacity != source_level["SupplyCapacity"])
    )
    if (schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN and
            source_capacity is None) or invalid_capacity:
        raise ValueError(
            f"Original campaign mission {mission_id} supply capacity disagrees with campaign_levels.json"
        )
    targeting = scene.get("targeting_context")
    source_map = scene.get("source_level_map_index")
    player_side = targeting.get("user_side") if isinstance(targeting, dict) else None
    supply_player_side = scene.get("source_level_supply_player_side")
    if (type(source_map) is not int or source_map != expected_map or
            not isinstance(targeting, dict) or
            targeting.get("has_player") is not True or
            type(player_side) is not int or player_side not in (1, 2) or
            (schema_version >= SOURCE_CAMPAIGN_OPTIONS_SCHEMA_MIN and
             supply_player_side is None) or
            (supply_player_side is not None and
             (type(supply_player_side) is not int or
              supply_player_side != player_side))):
        raise ValueError(
            f"Original campaign mission {mission_id} lacks its source-authored map/player identity"
        )
    _validate_source_campaign_options(scene, source_level, mission_id, player_side)
    if mission_id == 0:
        _source_pluto_anomaly_starting_squads(scene, player_side)
    dialogue = {"player_side": player_side}
    if mission_id == 0:
        # Pluto I creates the Gunship after its opening report. The capture
        # retains the source actor and squad identities; bind the native cue
        # state to those actors instead of requiring a duplicate ID contract.
        expected = (
            ("Scout", player_side, 18),
            ("Honeybee", 3 - player_side, 14),
            ("Gunship", player_side, 13),
        )
        actors = {}
        actors["player_side"] = player_side
        for name, side, ship_type in expected:
            matches = [ship for ship in scene.get("ships", [])
                if ship.get("side") == side and ship.get("ship_type") == ship_type]
            if (len(matches) != 1 or
                    not is_int(matches[0].get("entity_id"), 1, (1 << 63) - 1)):
                raise ValueError(
                    f"Original Pluto I requires its uniquely captured {name} actor"
                )
            actors[name] = matches[0]["entity_id"]
        dialogue.update({
            "scout_id": actors["Scout"],
            "honeybee_id": actors["Honeybee"],
            "gunship_id": actors["Gunship"],
            "withdrawal_before_report": True,
            "gunship_briefing_after_entry": True,
            "gunship_contact_briefing": True,
        })
        derived_waves, derived_queues = _source_pluto_anomaly_reinforcements(
            scene, actors,
        )
        dialogue["reinforcements"] = derived_waves
        dialogue["scripted_queues"] = derived_queues
        kind = "pluto_anomaly"
    elif mission_id == 1:
        _source_pluto_reinforcements_starting_squads(scene, player_side)
        # Pluto II constructs two one-ship Scout squads first and names the
        # first one Squad #1; its tutorial and command gate are bound to
        # that real ship. Keep source squad allocation order via item_id.
        scouts = []
        for squad in scene.get("squads", []):
            if squad.get("side") != player_side:
                continue
            members = [ship for ship in scene["ships"]
                       if ship.get("entity_id") in squad.get("member_ids", [])]
            if any(ship.get("ship_type") == 18 for ship in members):
                if (len(members) != 1 or members[0].get("ship_type") != 18 or
                        not is_int(squad.get("item_id"), 1, (1 << 63) - 1)):
                    raise ValueError("Original Pluto II Scout squads must contain one captured Scout each")
                scouts.append((squad["item_id"], members[0]["entity_id"]))
        if len(scouts) != 2:
            raise ValueError("Original Pluto II requires its two authored player Scout squads")
        scout_ids = sorted(scouts)
        dialogue["scout_id"] = scout_ids[0][1]
        dialogue["reinforcements"] = _source_pluto_reinforcements_wave(
            scene, player_side,
        )
        kind = "pluto_reinforcements"
    elif mission_id == 2:
        dialogue["reinforcements"] = _source_pluto_pushback_wave(scene, player_side)
        officer_bits = {18: 1, 12: 2, 13: 4, 7: 8}
        dialogue["speaker_mask"] = 0
        for ship in scene.get("ships", []):
            if ship.get("side") == player_side:
                dialogue["speaker_mask"] |= officer_bits.get(ship.get("ship_type"), 0)
        kind = "pluto_pushback"
    elif mission_id == 9:
        # The Uranus I source script keeps one named Bumblebee in its third
        # reinforcement group and binds encounter cues to that physical hull.
        bumblebees = [ship["entity_id"] for ship in scene["ships"]
            if ship.get("side") == 3 - player_side and ship.get("ship_type") == 3]
        if (len(bumblebees) != 1 or
                not is_int(bumblebees[0], 1, (1 << 63) - 1)):
            raise ValueError("Original Uranus I requires its uniquely authored enemy Bumblebee")
        dialogue["bumblebee_id"] = bumblebees[0]
        dialogue["has_factory"] = any(
            ship.get("side") == player_side and ship.get("ship_type") == 9
            for ship in scene["ships"]
        )
        kind = "uranus_offensive"
    elif mission_id == 11:
        # Uranus III adds exactly three real player Barges at mission start.
        # Their IDs anchor the campaign's loss, charge, and survival cues;
        # the native campaign ledger supplies current Cruiser ownership.
        barges = sorted(ship["entity_id"] for ship in scene["ships"]
            if ship.get("side") == player_side and ship.get("ship_type") == 0)
        barge_squads = [squad for squad in scene["squads"]
            if squad.get("side") == player_side and
            set(squad.get("member_ids", [])) == set(barges)]
        if (len(barges) != 3 or
                any(not is_int(ship_id, 1, (1 << 63) - 1) for ship_id in barges) or
                len(barge_squads) != 1):
            raise ValueError("Original Uranus III requires its three Barges in the authored player squad")
        dialogue["barges"] = barges
        dialogue["has_cruiser"] = any(
            ship.get("side") == player_side and ship.get("ship_type") == 6
            for ship in scene["ships"]
        )
        dialogue["reinforcements"] = _source_uranus_new_threat_wave(
            scene, player_side,
        )
        dialogue["scripted_queues"] = [{
            "squad_item_id": barge_squads[0]["item_id"],
            "repeat": False,
            "activation": {"kind": "immediate"},
            "orders": [{"kind": "move_to_point", "destination": [0.0, 0.0]}],
        }]
        kind = "uranus_new_threat"
    elif mission_id == 3:
        protected = [ship.get("entity_id") for ship in scene.get("ships", [])
            if ship.get("side") == player_side and ship.get("ship_type") == 23]
        if len(protected) != 1 or not is_int(protected[0], 1, (1 << 63) - 1):
            raise ValueError("Original Pluto IV needs one authored player HumanTarget")
        dialogue["protected_ship_id"] = protected[0]
        source_duration, target_position, _, _, failure_damage = \
            load_pluto_bluer_pastures_contract()
        target = next(ship for ship in scene["ships"]
                      if ship.get("entity_id") == protected[0])
        position = target.get("position")
        if isinstance(position, dict):
            position = [position.get("x"), position.get("y")]
        if (not isinstance(position, list) or len(position) != 2 or
                any(type(value) not in (int, float) or not math.isfinite(value)
                    for value in position) or
                any(abs(value - expected) > 0.001
                    for value, expected in zip(position, target_position))):
            raise ValueError(
                "Original Pluto IV HumanTarget position disagrees with its Unity mission source"
            )
        objective = (level_contract or {}).get("survival")
        if objective is not None:
            seconds = objective.get("seconds") if isinstance(objective, dict) else None
            if (not isinstance(objective, dict) or
                    objective.get("defending_side") != player_side or
                    type(seconds) not in (int, float) or
                    not math.isfinite(seconds) or
                    abs(seconds - source_duration) > 0.01 or
                    objective.get("protected_ship_id") != protected[0]):
                raise ValueError(
                    "Original Pluto IV survival objective disagrees with its Unity duration or HumanTarget"
                )
        source_failure_damage = failure_damage
        officer_bits = {18: 1, 12: 2, 13: 4, 7: 8}
        dialogue["speaker_mask"] = 0
        for ship in scene.get("ships", []):
            if ship.get("side") == player_side:
                dialogue["speaker_mask"] |= officer_bits.get(ship.get("ship_type"), 0)
        dialogue["reinforcements"] = _source_pluto_evacuation_waves(
            scene, player_side,
        )
        kind = "pluto_evacuation"
    elif mission_id == 6:
        # The source ending checks persistent CurrentShips ownership. This
        # captured deployed-fleet value seeds standalone runs; campaign
        # launches replace it from the authoritative fleet ledger.
        dialogue["has_factory"] = any(
            ship.get("side") == player_side and ship.get("ship_type") == 9
            for ship in scene["ships"]
        )
        dialogue["reinforcements"] = _source_neptune_pressing_forward_wave(
            scene, player_side,
        )
        kind = "neptune_pressing_forward"
    elif mission_id == 4:
        dialogue["reinforcements"] = _source_neptune_seize_waves(
            scene, player_side,
        )
        kind = "neptune_seize_means"
    elif mission_id == 5:
        # Neptune II opens a player-activated retreat zone after its real
        # briefing; automatic_withdrawal therefore remains the source default.
        dialogue["reinforcements"] = source_neptune_production_waves(
            scene, player_side,
        )
        kind = "neptune_production"
    elif mission_id == 7:
        initial_waves, selected_ids = _source_titania_minesweeper_initial_waves(
            scene, player_side,
        )
        dialogue["reinforcements"] = [
            *initial_waves,
            *_source_titania_minesweeper_wave(scene, player_side, selected_ids),
        ]
        kind = "titania_minesweeper"
    elif mission_id == 8:
        objective = (level_contract or {}).get("survival")
        victory_duration, defeat_duration = load_titania_beenoculars_waves()[2]
        targets = [ship for ship in scene.get("ships", [])
            if ship.get("side") == player_side and ship.get("ship_type") == 23]
        if len(targets) != 1 or not is_int(
                targets[0].get("entity_id"), 1, (1 << 63) - 1):
            raise ValueError(
                "Original Titania II needs its uniquely captured player HumanTarget"
            )
        source_target_position = load_titania_beenoculars_target_position()
        target_position = targets[0].get("position")
        if isinstance(target_position, dict):
            target_position = [target_position.get("x"), target_position.get("y")]
        if (not isinstance(target_position, list) or len(target_position) != 2 or
                any(type(value) not in (int, float) or not math.isfinite(value)
                    for value in target_position) or
                any(abs(value - expected) > 0.001
                    for value, expected in zip(target_position, source_target_position))):
            raise ValueError(
                "Original Titania II HumanTarget position disagrees with its Unity mission source"
            )
        if objective is None:
            # The Unity mission method supplies its target position and both
            # route clocks; the captured physical scene supplies its identity.
            objective = {
                "defending_side": player_side,
                "protected_ship_id": targets[0]["entity_id"],
                "seconds": (victory_duration if
                    scene.get("source_titania_one_won") is True else defeat_duration),
            }
        if not isinstance(objective, dict):
            raise ValueError("Original Titania II survival objective must be an object")
        duration = objective.get("seconds")
        protected_id = objective.get("protected_ship_id")
        target = [ship for ship in scene["ships"]
            if ship.get("entity_id") == protected_id]
        if (objective.get("defending_side") != player_side or
                type(duration) not in (int, float) or
                not math.isfinite(duration) or
                duration not in (victory_duration, defeat_duration) or
                not is_int(protected_id, 1, (1 << 63) - 1) or
                len(target) != 1 or target[0].get("side") != player_side or
                target[0].get("ship_type") != 23):
            raise ValueError(
                "Original Titania II requires its source 330/480-second HumanTarget objective"
            )
        dialogue["under_heavy_fire"] = duration == defeat_duration
        dialogue["reinforcements"] = _source_titania_beenoculars_waves(
            scene, player_side,
        )
        kind = "titania_beenoculars"
    elif mission_id == 10:
        # Source Uranus II reads HasMetAlejandraAndEmilia from campaign
        # persistence at launch. The campaign author replaces this default
        # with its completed-mission ledger; standalone runs begin unacquainted.
        dialogue.update({
            "has_cruiser": False,
            "met_scientists": False,
            "automatic_withdrawal": True,
        })
        dialogue["reinforcements"] = _source_uranus_defensive_waves(
            scene, player_side,
        )
        kind = "uranus_defensive"
    else:
        kind = "titania_minesweeper"
    reinforcements = dialogue.pop("reinforcements", None)
    scripted_queues = dialogue.pop("scripted_queues", None)
    derived = {"campaign_dialogue": {kind: dialogue}}
    if reinforcements is not None:
        derived["reinforcements"] = reinforcements
    if scripted_queues is not None:
        derived["scripted_queues"] = scripted_queues
    if mission_id == 8 and not (level_contract or {}).get("survival"):
        derived["survival"] = objective
    if mission_id == 3 and not (level_contract or {}).get("survival"):
        source_duration, _, _, _, failure_damage = load_pluto_bluer_pastures_contract()
        derived["survival"] = {
            "defending_side": player_side,
            "protected_ship_id": dialogue["protected_ship_id"],
            "seconds": source_duration,
            "failure_damage": failure_damage,
            "end_when_defenders_eliminated": False,
        }
    if mission_id == 3 and (level_contract or {}).get("survival"):
        derived["survival"] = dict((level_contract or {})["survival"])
        derived["survival"]["failure_damage"] = source_failure_damage
        derived["survival"]["end_when_defenders_eliminated"] = False
    if mission_id == 5:
        # Neptune II creates the actual exit after its briefing. The Unity
        # Exit Zone prefab owns layer 20; the script owns its position and
        # scale and ends the campaign battle when the last mobile player
        # ship enters. The native dialogue opens gameplay before players can
        # act, so the authored physical trigger is ready at that boundary.
        derived["extraction"] = {
            "player_side": player_side,
            "center": [-512.0, 0.0],
            "half_extents": [25.0, 128.0],
            "activation_radius": 80.0,
            "layer": 20,
            "retreat_on_exit": True,
            "requires_player_activation": False,
        }
    if mission_id == 7:
        # The source creates Titania's center exit after the proximity cue.
        # Preserve its real prefab layer, footprint and activation radius.
        center, half_extents, activation_radius = \
            load_titania_minesweeper_exit_contract()
        derived["extraction"] = {
            "player_side": player_side,
            "center": list(center),
            "half_extents": list(half_extents),
            "activation_radius": activation_radius,
            "layer": 20,
            "activation_from_center": True,
        }
    if mission_id == 10:
        # Uranus II creates this retreat Zone after the source briefing.
        # Its prefab supplies layer 20; the checked-in mission method sets
        # the exact footprint and sends any entering player ship to safety.
        derived["extraction"] = {
            "player_side": player_side,
            "center": [-512.0, 0.0],
            "half_extents": [25.0, 128.0],
            "layer": 20,
            "retreat_on_exit": True,
            "requires_player_activation": False,
        }
    return derived


def author(output: Path, source_path: Path, matrix_path: Path,
           palette_path: Path | None, contract_path: Path | None, seed: int,
           max_rounds: int, cell: float, physics_workers: int | None,
           navigation_workers: int | None, hive_path: Path | None,
           ai_tactics: str | None, deferred_hivemind: bool = False,
           source_identity_path: Path | None = None,
           campaign_save_directory: Path | None = None,
           campaign_mission_id: int | None = None) -> dict:
    source_path, matrix_path = (
        path.resolve(strict=True) for path in (source_path, matrix_path)
    )
    palette_path = palette_path.resolve(strict=True) if palette_path else None
    source_identity_path = (source_identity_path.resolve(strict=True)
                            if source_identity_path else source_path)
    contract_path = contract_path.resolve(strict=True) if contract_path else None
    hive_path = hive_path.resolve(strict=True) if hive_path else None
    originals = [source_path, matrix_path]
    identities = [source_identity_path, matrix_path]
    runtime_scene = read(source_path)
    is_native_campaign_source = runtime_scene.get("native_game_schema") == 1
    if is_native_campaign_source and campaign_mission_id is None:
        raise ValueError("native campaign GameScene requires its source mission ID")
    scene = (native_campaign_source(runtime_scene, campaign_mission_id,
                                   campaign_save_directory)
             if is_native_campaign_source else runtime_scene)
    if is_native_campaign_source:
        runtime_scene["level_name"] = scene["level_name"]
        runtime_scene["human_side"] = scene["human_side"]
        runtime_scene["bee_side"] = scene["bee_side"]
        runtime_scene["fixed_dt_seconds"] = scene["fixed_dt_seconds"]
        runtime_scene["starting_positions"] = scene["starting_positions"]
        runtime_scene["music_location"] = scene.get("map_background")
        for flag in ("activate_fog_of_war", "activate_mining",
                     "activate_collision_asteroids"):
            runtime_scene[flag] = scene[flag]
    if campaign_save_directory is not None:
        campaign_save_directory = campaign_save_directory.resolve(strict=True)
        if not has_supported_full_physical_schema(scene) or scene["schema_version"] < 70:
            raise ValueError("Campaign DB roster import requires Unity source schema 70 or newer")
        campaign_save_files = [
            campaign_save_directory / "campaign_saved_squads_data.json",
            campaign_save_directory / "campaign_fleet_data.json",
            campaign_save_directory / "campaign_levels_data.json",
        ]
        progress_file = campaign_save_directory / "user_progress.json"
        if progress_file.exists():
            campaign_save_files.append(progress_file)
        starting_settings_file = campaign_save_directory / "starting-settings.json"
        for optional_source in (
                starting_settings_file,
                campaign_save_directory / "configuration.json",
                campaign_save_directory / "ship-stats.json"):
            if optional_source.exists():
                campaign_save_files.append(optional_source)
        manifest = campaign_save_directory / "bees-unity-export.json"
        if manifest.exists():
            campaign_save_files.append(manifest)
        if any(path.is_symlink() or not path.is_file() for path in campaign_save_files):
            raise ValueError("Campaign save source is missing a regular database export file")
        scene["saved_squad_roster"] = campaign_database_roster(
            scene, campaign_save_directory,
        )
        originals.extend(campaign_save_files)
        identities.extend(campaign_save_files)
    source_mission = scene.get("source_level_options_id")
    if palette_path:
        originals.append(palette_path)
        identities.append(palette_path)
    if type(source_mission) is int and 0 <= source_mission < 12:
        for source_artifact in original_campaign_source_artifacts():
            if source_artifact not in identities:
                originals.append(source_artifact)
                identities.append(source_artifact)
    if contract_path: originals.append(contract_path)
    if contract_path: identities.append(contract_path)
    if hive_path: originals.append(hive_path)
    if hive_path: identities.append(hive_path)
    # Keep host-specific absolute paths out of both the authored run identity
    # and the checked-in receipt. The artifact order is source-defined above;
    # repository files use their repository-relative names, while an exported
    # Unity save uses its stable field name rather than its temporary folder.
    repository_root = Path(__file__).resolve().parents[2]
    originals_sha = {}
    identity_paths = {}
    for index, (path, identity) in enumerate(zip(originals, identities)):
        resolved_identity = Path(identity).resolve()
        if index == 0:
            mission_label = (f"mission-{source_mission:02}" if
                             type(source_mission) is int else
                             f"{scene.get('stage_name', 'stage')}-"
                             f"{scene.get('level_name', 'level')}")
            label = f"unity-level/{mission_label}.json"
        elif resolved_identity == matrix_path.resolve():
            label = (matrix_path.resolve().relative_to(repository_root).as_posix()
                     if matrix_path.resolve().is_relative_to(repository_root)
                     else f"external-source/{index:03}-{path.name}")
        elif campaign_save_directory is not None and path.parent == campaign_save_directory:
            label = f"unity-save/{path.name}"
        elif resolved_identity.is_relative_to(repository_root):
            label = resolved_identity.relative_to(repository_root).as_posix()
        else:
            label = f"external-source/{index:03}-{path.name}"
        if label in originals_sha:
            raise ValueError(f"Native mission source identity is duplicated: {label}")
        originals_sha[label] = file_sha256(path)
        identity_paths[label] = path
    matrix = read(matrix_path)
    palette = read(palette_path) if palette_path else None
    mission = read(contract_path) if contract_path else {}
    hive = read(hive_path) if hive_path else None
    run = native_game_run(
        scene, matrix, palette, mission, seed, max_rounds, cell,
        physics_workers, navigation_workers, hive, ai_tactics,
        deferred_hivemind, campaign_mission_id,
    )
    identity = hashlib.sha256(json.dumps(
        [originals_sha, seed, max_rounds, cell, physics_workers,
         navigation_workers, ai_tactics, deferred_hivemind,
         campaign_mission_id], sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")).hexdigest()
    run["run_id"] = "native-unity-" + identity[:20]
    output = output.resolve()
    if not output.parent.is_dir() or output.exists() or output.is_symlink():
        raise FileExistsError("Native original mission output must be a new directory")
    with tempfile.TemporaryDirectory(prefix=f".{output.name}.original-", dir=output.parent) as temp:
        stage = Path(temp) / "completed"
        stage.mkdir()
        atomic_json(stage / "source-level.json",
                    runtime_scene if is_native_campaign_source else scene)
        atomic_json(stage / "run.json", run)
        for label, path in identity_paths.items():
            if file_sha256(path) != originals_sha[label]:
                raise ValueError("Native source Level, Stage or mission contract changed during authoring")
        receipt = {
            "schema_version": 1,
            "kind": "native_original_physical_mission_authored",
            "run_id": run["run_id"],
            "source_sha256": originals_sha,
            "unity_physical_schema_version": scene["schema_version"],
            "original_stage": scene["stage_name"],
            "original_level": scene["level_name"],
            "fixed_dt_seconds": scene["fixed_dt_seconds"],
            "source_pool_item_count": scene["source_pool_item_count"],
            "source_collision_asteroid_timer": run["levels"][0].get("collision_asteroid_timer"),
            "native_source_ai_tactics": ai_tactics,
            "native_deferred_hivemind": deferred_hivemind,
            "native_scripted_squads": [
                row["squad_item_id"] for row in run["levels"][0].get("scripted_queues", [])
            ],
            "native_run_sha256": file_sha256(stage / "run.json"),
            "native_scene_sha256": file_sha256(stage / "source-level.json"),
            "source_scene_kind": ("native_game_scene" if is_native_campaign_source
                                  else "unity_physical_scene"),
        }
        atomic_json(stage / "original-source-receipt.json", receipt)
        sync_directory(stage)
        if output.exists() or output.is_symlink():
            raise FileExistsError("Native original mission directory was claimed during authoring")
        os.rename(stage, output)
        sync_directory(output.parent)
        return receipt


def indexed_artifact(directory: Path, filename: object, digest: object,
                     label: str) -> Path:
    if (not isinstance(filename, str) or not filename or
            filename in (".", "..") or "/" in filename or "\\" in filename or
            not filename.endswith(".json") or
            not isinstance(digest, str) or len(digest) != 64 or
            any(character not in "0123456789abcdef" for character in digest)):
        raise ValueError(f"Unity physical capture index contains an invalid {label} reference")
    path = directory / filename
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"Unity {label} is not a regular file: {path}")
    actual = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            actual.update(chunk)
    if actual.hexdigest() != digest:
        raise ValueError(f"Unity {label} hash mismatch: {path}")
    return path


def capture_from_index(index_path: Path, mission_id: int,
                      expected_sha256: str | None = None,
                      expected_bundle_sha256: str | None = None) -> tuple[Path, Path, Path]:
    """Resolve a scene and its exact source physics assets from one index row."""
    index_path = index_path.resolve(strict=True)
    index = read(index_path)
    if (index.get("schema_version") != 1 or
            index.get("kind") != "bees_native_physical_capture_index" or
            not isinstance(index.get("captures"), list)):
        raise ValueError("Unity physical capture index has an unsupported schema")
    candidates = [capture for capture in index["captures"]
                  if isinstance(capture, dict) and
                  type(capture.get("source_level_options_id")) is int and
                  capture.get("source_level_options_id") == mission_id]
    if expected_sha256 is not None:
        if (len(expected_sha256) != 64 or
                any(character not in "0123456789abcdef" for character in expected_sha256)):
            raise ValueError("capture SHA-256 must be 64 lowercase hexadecimal characters")
        candidates = [capture for capture in candidates
                      if capture.get("sha256") == expected_sha256]
    if expected_bundle_sha256 is not None:
        if (len(expected_bundle_sha256) != 64 or
                any(character not in "0123456789abcdef"
                    for character in expected_bundle_sha256)):
            raise ValueError("capture bundle SHA-256 must be 64 lowercase hexadecimal characters")
        candidates = [capture for capture in candidates
                      if capture.get("bundle_sha256") == expected_bundle_sha256]
    if len(candidates) != 1:
        detail = "no matching capture" if not candidates else (
            "multiple bundles; select --capture-bundle-sha256")
        raise ValueError(f"Unity mission {mission_id}: {detail} in {index_path}")
    capture = candidates[0]
    scene = indexed_artifact(index_path.parent, capture.get("file"),
                             capture.get("sha256"), "physical scene")
    matrix = indexed_artifact(index_path.parent, capture.get("physics_matrix_file"),
                              capture.get("physics_matrix_sha256"), "Physics2D matrix")
    palette = indexed_artifact(index_path.parent, capture.get("stage_palette_file"),
                               capture.get("stage_palette_sha256"), "Stage asteroid palette")
    expected_bundle = hashlib.sha256((
        "bees-native-physical-bundle-v1\n" + capture["sha256"] + "\n" +
        capture["physics_matrix_sha256"] + "\n" +
        capture["stage_palette_sha256"] + "\n"
    ).encode("utf-8")).hexdigest()
    if capture.get("bundle_sha256") != expected_bundle:
        raise ValueError(f"Unity physical capture bundle hash mismatch in {index_path}")
    if read(scene).get("source_level_options_id") != mission_id:
        raise ValueError(f"Unity physical scene does not belong to mission {mission_id}: {scene}")
    if read(palette).get("stage_name") != read(scene).get("stage_name"):
        raise ValueError(f"Unity Stage palette does not match physical scene: {scene}")
    return scene, matrix, palette


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_directory", type=Path)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--unity-scene", type=Path,
                        help="complete NativePhysicalSceneExporter source snapshot")
    source.add_argument("--capture-index", type=Path,
                        help="resolve a content-addressed capture from the Unity exporter index")
    parser.add_argument("--capture-mission-id", type=int,
                        help="source CampaignMissionCatalog ID to select from --capture-index")
    parser.add_argument("--capture-sha256",
                        help="select a scene hash when the index has multiple captures for a mission")
    parser.add_argument("--capture-bundle-sha256",
                        help="select the exact scene, physics matrix, and Stage palette variant")
    parser.add_argument("--campaign-mission-id", type=int,
                        help="CampaignMissionCatalog ID for a native_game_schema source scene")
    parser.add_argument("--physics-matrix", type=Path,
                        help="authoritative Unity Physics2D matrix export")
    parser.add_argument("--stage-palette", type=Path,
                        help="exact ordered Stage asteroid prefab export; original campaign missions derive it from the checked-in source catalog")
    parser.add_argument("--level-contract", type=Path,
                        help="original authored native Level mission/events/command contract")
    parser.add_argument("--campaign-save-directory", type=Path,
                        help="Unity save export folder used to author persistent campaign reserves")
    parser.add_argument("--hivemind-config", type=Path,
                        help="native HiveMind host connection for original server-owned AI squads")
    parser.add_argument("--seed", type=int, required=True,
                        help="the selected physical episode's reproducible simulation seed")
    parser.add_argument("--max-rounds", type=int, required=True,
                        help="physical episode time budget, in fixed source ticks")
    parser.add_argument("--broadphase-cell-size", type=float, default=20,
                        help="non-gameplay native contact search allocation (default 20)")
    parser.add_argument("--physics-workers", type=int)
    parser.add_argument("--navigation-workers", type=int)
    parser.add_argument("--source-ai-tactics",
                        choices=("aggressive", "circle", "right-swipe", "left-swipe",
                                 "in-and-out", "mixed"),
                        help="explicitly enable the game's canonical scripted AI "
                             "on original non-player, non-HiveMind squads with no authored queue")
    parser.add_argument("--deferred-hivemind", action="store_true",
                        help="preserve original Neptune/Uranus campaign prelude until "
                             "mission narrative releases its authenticated server commands")
    args = parser.parse_args()
    if args.capture_index is not None:
        if args.capture_mission_id is None:
            parser.error("--capture-index requires --capture-mission-id")
        if args.capture_sha256 is not None and args.capture_bundle_sha256 is not None:
            parser.error("choose either --capture-sha256 or --capture-bundle-sha256")
        if not 0 <= args.capture_mission_id < 12:
            parser.error("--capture-mission-id must identify one of the 12 original campaign missions")
        if args.physics_matrix is not None or args.stage_palette is not None:
            parser.error("--capture-index supplies its own verified physics matrix and asteroid palette")
        unity_scene, physics_matrix, stage_palette = capture_from_index(
            args.capture_index, args.capture_mission_id, args.capture_sha256,
            args.capture_bundle_sha256,
        )
    else:
        if (args.capture_mission_id is not None or args.capture_sha256 is not None or
                args.capture_bundle_sha256 is not None):
            parser.error("capture selection options require --capture-index")
        if args.physics_matrix is None:
            parser.error("--unity-scene requires --physics-matrix")
        unity_scene = args.unity_scene
        scene_source = read(unity_scene)
        source_mission = scene_source.get("source_level_options_id")
        if source_mission is None and scene_source.get("native_game_schema") == 1:
            source_mission = args.campaign_mission_id
        has_source_campaign_palette = (
            type(source_mission) is int and 0 <= source_mission < 12
        )
        if args.stage_palette is None and not has_source_campaign_palette:
            parser.error(
                "--unity-scene requires --stage-palette unless it identifies "
                "one of the 12 source campaign missions"
            )
        physics_matrix, stage_palette = args.physics_matrix, args.stage_palette
    print(json.dumps(author(
        args.output_directory, unity_scene, physics_matrix,
        stage_palette, args.level_contract, args.seed, args.max_rounds,
        args.broadphase_cell_size, args.physics_workers,
        args.navigation_workers, args.hivemind_config, args.source_ai_tactics,
        deferred_hivemind=args.deferred_hivemind,
        campaign_save_directory=args.campaign_save_directory,
        campaign_mission_id=args.campaign_mission_id,
    ), sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
