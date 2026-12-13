#!/usr/bin/env python3
"""Synthesize an original campaign GameScene from Unity source and save data.

This is the source-authored scene path for original campaign missions. It
reuses the native battle author for physical hulls and map geometry, then
binds the mission's real persistent FleetShip and SavedSquad identities from
the campaign database. No Unity runtime capture is required.
"""

import argparse
import ast
import copy
import hashlib
from functools import lru_cache
import importlib.util
import json
import math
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
    _source_uranus_offensive_groups,
    campaign_database_roster,
    source_campaign_level_contract,
)
from native_campaign_catalog import (
    load_original_campaign_initial_shop_types,
    load_original_campaign_shop_unlocks,
    load_titania_minesweeper_exit_contract,
    load_original_campaign_catalog,
    load_pluto_bluer_pastures_contract,
    load_titania_beenoculars_target_health,
    load_titania_beenoculars_waves,
    load_mining_field_positions,
)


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


@lru_cache(maxsize=1)
def source_shooting_strategy_registry() -> dict[str, int]:
    protocol = (ROOT / "native/crates/bees-hivemind/src/protocol.rs").read_text(
        encoding="utf-8",
    )
    match = re.search(
        r"pub const SHOOTING_STRATEGIES:\s*\[&str;\s*40\]\s*=\s*\[(.*?)\];",
        protocol,
        re.DOTALL,
    )
    strategies = re.findall(r'"([^"\\]+)"', match.group(1)) if match else []
    if len(strategies) != 40 or len(set(strategies)) != 40:
        raise ValueError("native shooting strategy protocol registry must contain 40 unique names")
    return {strategy: index + 1 for index, strategy in enumerate(strategies)}


def source_shooting_strategy_id(name: str) -> int:
    strategies = source_shooting_strategy_registry()
    if name not in strategies:
        raise ValueError(f"Unity campaign saved squad has unknown shooting strategy {name!r}")
    return strategies[name]


def source_carrier_deck_configuration(configuration: dict) -> dict:
    """Read the saved Unity deck capacity and source Carrier formation."""
    values = {
        key: configuration.get(key)
        for key in ("CarrierSquadCount", "CarrierCarryDroneMax",
                    "CarrierCarryStrikerMax")
    }
    if any(type(value) is not int or value < 0 or value > 4
           for value in values.values()) or values["CarrierSquadCount"] < 1:
        raise ValueError("Unity campaign Carrier deck configuration is invalid")
    source = (ROOT / "Scripts/ConfigData.Gameplay.cs").read_text(
        encoding="utf-8-sig",
    )
    ship_offset = re.search(
        r"Vector2\s+ShipOffset\s*=\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)",
        source,
    )
    fox = re.search(r"const\s+float\s+FOX\s*=\s*([\d.]+)", source)
    foy = re.search(r"const\s+float\s+FOY\s*=\s*([\d.]+)", source)
    offsets = re.search(
        r"CarrierColumnFormationOffsets\s*=\s*\{(.*?)\};", source, re.S,
    )
    if (ship_offset is None or fox is None or foy is None or offsets is None or
            re.sub(r"\s+", "", offsets.group(1)) !=
            "ShipOffset*newVector2(-FOX,0),ShipOffset*newVector2(0,0),"
            "ShipOffset*newVector2(-FOX,-FOY),ShipOffset*newVector2(0,-FOY),"):
        raise ValueError("Unity Carrier child formation source has changed")
    sx, sy = float(ship_offset.group(1)), float(ship_offset.group(2))
    x, y = float(fox.group(1)), float(foy.group(1))
    return {
        **values,
        "offsets": [[-sx * x, 0.0], [0.0, 0.0],
                    [-sx * x, -sy * y], [0.0, -sy * y]],
    }


@lru_cache(maxsize=1)
def source_campaign_buildable_types() -> tuple[int, ...]:
    """All source campaign shop classes, including future story unlocks."""
    types = set(load_original_campaign_initial_shop_types())
    types.update(
        kind for awards in load_original_campaign_shop_unlocks().values()
        for kind, _ in awards
    )
    return tuple(sorted(types))


def source_carrier_archetype(hulls: dict, deck: dict, side: int) -> dict:
    """Build an inert complete source deck for the common battle author."""
    templates = {row["ship_type"]: row for row in hulls.get("ships", [])}
    if any(kind not in templates for kind in (5, 8, 19)):
        raise ValueError("native hull catalog lacks a complete Carrier family")
    root = copy.deepcopy(templates[5])
    root.update({"entity_id": 900000, "side": side, "position": [0.0, 0.0],
                 "health": root["max_health"], "persistent_fleet": False})
    children = []
    squads = [{
        "item_id": root["entity_id"], "side": side,
        "members": [root["entity_id"]], "user_controlled": False,
        "can_accept_input": False,
    }]
    next_id = 900001
    squad_id = 900001
    for kind, setting in ((8, "CarrierCarryDroneMax"),
                          (19, "CarrierCarryStrikerMax")):
        for _ in range(deck["CarrierSquadCount"]):
            members = []
            for offset in deck["offsets"][:deck[setting]]:
                ship = copy.deepcopy(templates[kind])
                ship.update({
                    "entity_id": next_id, "side": side,
                    "position": list(offset), "health": ship["max_health"],
                    "persistent_fleet": False, "is_carrier_ship": True,
                })
                if kind == 8:
                    ship["drone_carrier_id"] = root["entity_id"]
                else:
                    ship["special"]["carrier_id"] = root["entity_id"]
                children.append(ship)
                members.append(next_id)
                next_id += 1
            if members:
                squads.append({
                    "item_id": squad_id, "side": side, "members": members,
                    "user_controlled": False, "can_accept_input": False,
                    "is_carrier_squad": True,
                })
                squad_id += 1
    return {
        "native_game_schema": 1, "bee_side": 1, "human_side": 2,
        "ships": [], "squads": [], "fleet_templates": [root, *children],
        "fleet_template_squads": squads,
    }


def source_campaign_hulls(hulls: dict, save_directory: Path) -> dict:
    """Expose campaign hulls plus Unity's source-created HumanTarget."""
    output = copy.deepcopy(hulls)
    sources = list(output.get("ships", []))
    keys = {(row["side"], row["ship_type"]) for row in sources}
    if not any(row["ship_type"] == 23 for row in sources):
        stat_path = save_directory / "ship-stats.json"
        if stat_path.is_symlink() or not stat_path.is_file():
            raise ValueError("Unity campaign HumanTarget requires exported ShipStats")
        stats = json.loads(stat_path.read_text(encoding="utf-8-sig"))
        matches = [row for row in stats if isinstance(row, dict) and
                   row.get("ShipType") == "Human Target"]
        if (len(matches) != 1 or matches[0].get("Health") != 10_000_000 or
                matches[0].get("Speed") != 0 or matches[0].get("Sight") != 0 or
                matches[0].get("Tsv") != 5_000_000 or any(
                    matches[0].get(key) != [] for key in
                    ("Range", "Power", "RateOfFire", "RotationRates",
                     "ProjectileValue", "ProjectileTypes", "WeaponSoundTypes",
                     "WeaponTypes"))):
            raise ValueError("Unity campaign HumanTarget ShipStats contract changed")
        gameplay = (ROOT / "Scripts/ConfigData.Gameplay.cs").read_text(
            encoding="utf-8-sig",
        )
        size = re.search(
            r"\{\s*ShipTypes\.HumanTarget,\s*new Vector2Int\(\s*(\d+)\s*,\s*(\d+)\s*\)\s*\}",
            gameplay,
        )
        if size is None or tuple(map(int, size.groups())) != (256, 256):
            raise ValueError("Unity HumanTarget sprite size source changed")
        collider_path = ROOT / "native/assets/ship-colliders.json"
        colliders = json.loads(collider_path.read_text(encoding="utf-8"))
        collider = next((row for row in colliders.get("ships", [])
                         if row.get("ship_type") == 23), None)
        if (collider is None or collider.get("name") != "Human Target" or
                collider.get("shape") != {"kind": "circle", "offset": [0, 0],
                                           "radius": 25}):
            raise ValueError("native HumanTarget collision source is unavailable")
        letter = re.search(
            r"\{\s*(?:ConfigData\.)?ShipTypes\.HumanTarget,\s*'([A-Z])'\s*\}",
            (ROOT / "Scripts/Utilities.Identities.cs").read_text(encoding="utf-8-sig"),
        )
        if letter is None or letter.group(1) != "X":
            raise ValueError("Unity HumanTarget identity source changed")
        template = next((row for row in sources if row["ship_type"] == 2), None)
        if template is None:
            raise ValueError("native campaign hull catalog has no archetype template")
        target = copy.deepcopy(template)
        target.update({
            "entity_id": max((row["entity_id"] for row in sources), default=0) + 1000,
            "ship_type": 23, "side": 2, "base_speed": 0,
            "height": 32, "size_class": 1,
            "health": matches[0]["Health"], "max_health": matches[0]["Health"],
            "original_health": matches[0]["Health"], "max_tsv": matches[0]["Tsv"],
            "path_clearance": 0,
            "sight": {"source_sight": 0, "trigger_range": 0,
                      "effective_range": 0, "fog_radius": 0, "enabled": False},
            "max_weapon_range": 0, "target_max_range": 0,
            "is_bomber": False, "ship_type_letter": ord(letter.group(1)) - ord("A"),
            "front_offset": 16, "combat_window_seconds": 2,
            "firepower": 0, "turrets": [], "persistent_fleet": False,
        })
        for field in ("special", "special_weapon", "support_zone", "drone_carrier_id",
                      "is_carrier_ship", "policy"):
            target.pop(field, None)
        target["sight"]["enabled"] = False
        output["ships"].append(target)
        sources.append(target)
        keys.add((2, 23))
    next_entity_id = max((row["entity_id"] for row in sources), default=0) + 1000
    weapon_ids = [row.get("special_weapon", {}).get("weapon_id", 0)
                  for row in sources]
    next_weapon_id = max(weapon_ids, default=0) + 1000
    for source in sources:
        key = (3 - source["side"], source["ship_type"])
        if key in keys:
            continue
        clone = copy.deepcopy(source)
        clone["side"] = key[0]
        clone["persistent_fleet"] = source["side"] == 2 and source[
            "ship_type"
        ] not in (8, 19, 23)
        clone["entity_id"] = next_entity_id
        next_entity_id += 1
        if clone.get("special_weapon") is not None:
            clone["special_weapon"]["weapon_id"] = next_weapon_id
            next_weapon_id += 1
        output["ships"].append(clone)
        keys.add(key)
    return output


def uranus_three_barge_squad(save_directory: Path, scene: dict) -> dict:
    """Materialize Uranus III's source-created persistent three-Barge squad."""
    source = (ROOT / "Scripts/Levels/Level.Campaign.Uranus3.cs").read_text(
        encoding="utf-8-sig",
    )
    add = re.findall(
        r"CurrentShips\.AddShipsToFleet\(ConfigData\.ShipTypes\.Barge,\s*(\d+)\)",
        source,
    )
    build = re.findall(
        r"CurrentShips\.BuildNewSquad\([^;]*?Configuration\.HumanSide,\s*"
        r"ShipTypes\.Barge,\s*(\d+)\s*\)", source, re.S,
    )
    if add != ["3"] or build != ["3"]:
        raise ValueError("Unity Uranus III source must add and group exactly three Barges")
    spawn = re.search(
        r"SpawnShipsAndSquads\(\s*new List<SavedSquad>\(\)\s*\{\s*barges\s*\}\s*,"
        r"\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)\s*,"
        r"\s*Vector2\.zero\s*,\s*true\s*\)", source,
    )
    if spawn is None or [float(spawn.group(1)), float(spawn.group(2))] != [300.0, 300.0]:
        raise ValueError("Unity Uranus III Barge spawn route changed")

    gameplay = (ROOT / "Scripts/ConfigData.Gameplay.cs").read_text(
        encoding="utf-8-sig",
    )
    ship_offset = re.search(
        r"Vector2\s+ShipOffset\s*=\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)",
        gameplay,
    )
    fox = re.search(r"const\s+float\s+FOX\s*=\s*([\d.]+)", gameplay)
    foy = re.search(r"const\s+float\s+FOY\s*=\s*([\d.]+)", gameplay)
    array = re.search(
        r"GeneratedSquadFormationOffsets2x2Large\s*=\s*\{(.*?)\};",
        gameplay, re.S,
    )
    if ship_offset is None or fox is None or foy is None or array is None:
        raise ValueError("Unity Uranus III Barge formation source is unavailable")
    constants = {"FOX": float(fox.group(1)), "FOY": float(foy.group(1))}

    def evaluate(expression: str) -> float:
        node = ast.parse(re.sub(r"(?<=\d)f\b", "", expression.strip()), mode="eval").body
        def visit(item):
            if isinstance(item, ast.Constant) and type(item.value) in (int, float):
                return float(item.value)
            if isinstance(item, ast.Name) and item.id in constants:
                return constants[item.id]
            if isinstance(item, ast.UnaryOp) and isinstance(item.op, (ast.UAdd, ast.USub)):
                value = visit(item.operand)
                return value if isinstance(item.op, ast.UAdd) else -value
            if isinstance(item, ast.BinOp) and isinstance(item.op, (ast.Add, ast.Sub, ast.Mult, ast.Div)):
                left, right = visit(item.left), visit(item.right)
                if isinstance(item.op, ast.Add): return left + right
                if isinstance(item.op, ast.Sub): return left - right
                if isinstance(item.op, ast.Mult): return left * right
                if right != 0: return left / right
            raise ValueError("Unity Uranus III Barge formation expression changed")
        return visit(node)

    formation = re.findall(
        r"ShipOffset\s*\*\s*new Vector2\(\s*([^,]+)\s*,\s*([^)]+)\s*\)",
        array.group(1),
    )
    if len(formation) < 3:
        raise ValueError("Unity Uranus III Barge squad needs three source offsets")
    offsets = [[float(ship_offset.group(1)) * evaluate(x) * 2.0,
                float(ship_offset.group(2)) * evaluate(y) * 1.5]
               for x, y in formation[:3]]

    progress = scene.get("_source_campaign_progress")
    if not isinstance(progress, dict):
        progress = json.loads(
            (save_directory / "user_progress.json").read_text(encoding="utf-8-sig"),
        )
    frontier = progress.get("FleetId") if isinstance(progress, dict) else None
    saved_frontier = progress.get("SavedSquadId") if isinstance(progress, dict) else None
    number = progress.get("HumanCampaignSavedSquadNumber") if isinstance(progress, dict) else None
    fleet_ids = [ship["fleet_ship_id"] for squad in scene["saved_squad_roster"]
                 for ship in squad["ships"]]
    saved_ids = [squad["saved_squad_id"] for squad in scene["saved_squad_roster"]]
    if (type(frontier) is not int or not 0 <= frontier <= (1 << 63) - 4 or
            frontier < max(fleet_ids, default=-1) or
            type(saved_frontier) is not int or
            not 0 <= saved_frontier <= (1 << 63) - 3 or
            saved_frontier + 1 < max(saved_ids, default=0) or
            type(number) is not int or not 0 <= number < (1 << 31) - 1):
        raise ValueError("Unity Uranus III campaign identity frontiers are invalid")
    saved_id = saved_frontier + 2  # Unity ID plus schema-73 native offset.
    if saved_id in saved_ids:
        raise ValueError("Unity Uranus III Barge SavedSquad ID is already in use")
    hulls = json.loads(
        (ROOT / "native/assets/unity-freeplay-hulls.json").read_text(encoding="utf-8"),
    )["ships"]
    barge = next((row for row in hulls if row.get("ship_type") == 0), None)
    if not isinstance(barge, dict) or type(barge.get("max_health")) is not int:
        raise ValueError("Native source Barge hull contract is unavailable")
    ships = [{
        "fleet_ship_id": frontier + index + 1,
        "ship_type": 0,
        "is_dead": False,
        "health": barge["max_health"],
        "max_health": barge["max_health"],
        "offset": offset,
    } for index, offset in enumerate(offsets)]
    squad = {
        "saved_squad_id": saved_id,
        "saved_squad_order": max((row["saved_squad_order"]
                                   for row in scene["saved_squad_roster"]),
                                  default=-1) + 1,
        "side": scene["human_side"],
        "battles_fought": 0,
        "name": f"Squad #{number}",
        "shooting_strategy": "First Seen",
        "cease_fire": False,
        "should_chase": False,
        "is_matching_speed": False,
        "has_custom_color": False,
        "is_loaded_into_level": False,
        "ships": ships,
    }
    scene["saved_squad_roster"].append(squad)
    scene["source_uranus_barge_saved_squad_id"] = saved_id
    return squad


def uranus_three_hornet_fallback_positions() -> list[list[float]]:
    """Place Uranus III's source two-Hornet fallback when no Bee squads start."""
    source = (ROOT / "Scripts/Levels/Level.Campaign.Uranus3.cs").read_text(
        encoding="utf-8-sig",
    )
    if (re.findall(
            r"CurrentShips\.AddShipsToFleet\(ConfigData\.ShipTypes\.Hornet,\s*(\d+)\)",
            source) != ["2"] or
            re.search(r"BuildNewSquad\([^;]*?ShipTypes\.Hornet,\s*2\s*\)",
                      source, re.S) is None or
            re.search(
                r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.Hornet,"
                r"\s*2,\s*true,\s*true\).*?new Vector2\(250,\s*250\),\s*Vector2\.zero",
                source, re.S,
            ) is None):
        raise ValueError("Unity Uranus III source Hornet fallback changed")
    gameplay = (ROOT / "Scripts/ConfigData.Gameplay.cs").read_text(
        encoding="utf-8-sig",
    )
    if re.search(
            r"GeneratedSquadFormationOffsets2x2\s*=\s*\{\s*"
            r"ShipOffset\s*\*\s*new Vector2\(\s*-FOX\s*\*\s*\.5f?,\s*"
            r"\.5f?\s*\*\s*FOY\s*\)\s*,\s*"
            r"ShipOffset\s*\*\s*new Vector2\(\s*FOX\s*\*\s*\.5f?,\s*"
            r"\.5f?\s*\*\s*FOY\s*\)", gameplay,
    ) is None:
        raise ValueError("Unity Uranus III Hornet formation source changed")
    offset = re.search(
        r"Vector2\s+ShipOffset\s*=\s*new Vector2\(\s*([\d.]+)\s*,\s*([\d.]+)\s*\)",
        gameplay,
    )
    fox = re.search(r"const\s+float\s+FOX\s*=\s*([\d.]+)", gameplay)
    foy = re.search(r"const\s+float\s+FOY\s*=\s*([\d.]+)", gameplay)
    if offset is None or fox is None or foy is None:
        raise ValueError("Unity Uranus III Hornet formation constants are unavailable")
    spawn = [250.0, 250.0]
    x, y = float(offset.group(1)), float(offset.group(2))
    fox, foy = float(fox.group(1)), float(foy.group(1))
    return [[spawn[0] + sign * x * fox * 0.5 * 2.0,
             spawn[1] + y * foy * 0.5 * 1.5]
            for sign in (-1.0, 1.0)]


def apply_source_level_options(scene: dict, mission_id: int) -> None:
    options = scene["campaign_level_options"][mission_id]
    scene["activate_fog_of_war"] = options["FogOfWar"] == 1
    scene["activate_mining"] = options["Mining"] == 1
    scene["activate_collision_asteroids"] = options["AsteroidOption"] > 0


def attach_source_campaign_context(scene: dict, mission: dict,
                                  source_context: dict) -> None:
    options = source_context["campaign_level_options"][mission["id"]]
    loaded_ids = {
        squad.get("saved_squad_id") for squad in scene.get("squads", [])
        if squad.get("saved_squad_id") is not None
    }
    if mission["id"] in (0, 1):
        # Pluto I/II load only their source-selected opening squads. Reserved
        # reinforcement SavedSquads can already have physical templates in
        # this native source scene, so scene membership alone is not the
        # Unity loaded-state contract.
        roster = [dict(row) for row in source_context["saved_squad_roster"]]
    else:
        roster = [
            {**row, "is_loaded_into_level": row["saved_squad_id"] in loaded_ids}
            for row in source_context["saved_squad_roster"]
        ]
    native_roster = []
    for row in roster:
        custom_color = row.get("custom_color") if row.get("has_custom_color") else None
        native_roster.append({
            "saved_squad_id": row["saved_squad_id"],
            "order": row["saved_squad_order"],
            "side": row["side"],
            "battles_fought": row["battles_fought"],
            "name": row.get("name"),
            "shooting_strategy_id": source_shooting_strategy_id(
                row["shooting_strategy"],
            ),
            "cease_fire": row["cease_fire"],
            "should_chase": row["should_chase"],
            "is_matching_speed": row["is_matching_speed"],
            "custom_color_rgb": ([
                max(0, min(255, round(custom_color[axis] * 255)))
                for axis in ("r", "g", "b")
            ] if custom_color is not None else None),
            "is_loaded_into_level": row["is_loaded_into_level"],
            "ships": [{
                "fleet_ship_id": ship["fleet_ship_id"],
                "ship_type": ship["ship_type"],
                "is_dead": ship["is_dead"],
                "health": ship["health"],
                "max_health": ship["max_health"],
                "offset": ship["offset"],
            } for ship in row["ships"]],
        })
    scene.update({
        "human_side": source_context["human_side"],
        "bee_side": 3 - source_context["human_side"],
        "local_player_side": source_context["human_side"],
        "starting_positions": copy.deepcopy(
            source_context["starting_positions"],
        ),
        "saved_squad_roster": native_roster,
        "campaign_level_options": copy.deepcopy(
            source_context["campaign_level_options"],
        ),
    })
    apply_source_level_options(scene, mission["id"])
    source_view = dict(scene)
    source_view["saved_squad_roster"] = roster
    source_view["squads"] = [
        {
            **squad,
            "member_ids": squad.get("members", []),
            "saved_squad_is_loaded_into_level": bool(
                squad.get("saved_squad_id")
            ),
            "saved_squad_order": next((row["saved_squad_order"] for row in
                source_context["saved_squad_roster"]
                if row["saved_squad_id"] == squad.get("saved_squad_id")), index),
        }
        for index, squad in enumerate(scene.get("squads", []))
    ]
    source_view["squads"].sort(key=lambda row: (
        row.get("saved_squad_id") is None,
        row.get("saved_squad_order", 1 << 31),
    ))
    source_view.update({
        "schema_version": 73,
        "source_level_options_id": mission["id"],
        "source_level_map_index": mission["map_index"],
        "source_level_options_name": options["Name"],
        "source_level_supply_capacity": options["SupplyCapacity"],
        "source_level_supply_player_side": source_context["human_side"],
        "campaign_level_options": source_context["campaign_level_options"],
        "targeting_context": {
            "has_player": True,
            "user_side": source_context["human_side"],
        },
    })
    # Unity's per-level options are source-authoring input only. The native
    # scene stores their resolved gameplay fields above and rejects unknown
    # runtime keys, so keep this table on source_view and out of scene JSON.
    scene.pop("campaign_level_options", None)
    if "source_titania_one_won" in source_context:
        source_view["source_titania_one_won"] = source_context["source_titania_one_won"]
    source_contract = source_campaign_level_contract(source_view)
    native_mission = {}
    for field in ("survival", "campaign_dialogue"):
        if field in source_contract:
            native_mission[field] = source_contract[field]
    anomaly = source_contract.get("campaign_dialogue", {}).get("pluto_anomaly")
    if anomaly is not None:
        native_mission["target_ship"] = {
            "attacking_side": anomaly["player_side"],
            "target_ship_id": anomaly["honeybee_id"],
        }
    reinforcements = []
    for wave in source_contract.get("reinforcements", []):
        if "after_seconds" in wave:
            activation = {"AfterSeconds": wave["after_seconds"]}
        elif "on_campaign_cue" in wave:
            activation = {"OnCampaignCue": wave["on_campaign_cue"]}
        else:
            raise ValueError("source campaign wave has an unsupported activation")
        plan = {
            "activation": activation,
            "squad_item_ids": wave.get("squad_item_ids", []),
            "saved_squad_ids": wave.get("saved_squad_ids", []),
            "spawn": wave.get("spawn"),
            "entry": wave.get("entry"),
        }
        if "repeat_after_seconds" in wave:
            plan["repeat_after_seconds"] = wave["repeat_after_seconds"]
        reinforcements.append(plan)
    if reinforcements:
        native_mission["reinforcements"] = reinforcements

    scripted_queues = []
    for queue in source_contract.get("scripted_queues", []):
        source_activation = queue["activation"]
        if source_activation["kind"] == "on_campaign_cue":
            activation = {"OnCampaignCue": source_activation["cue"]}
        elif source_activation["kind"] == "after_seconds":
            activation = {"AfterSeconds": source_activation["seconds"]}
        elif source_activation["kind"] == "immediate":
            activation = "Immediate"
        else:
            raise ValueError("source campaign command queue has an unsupported activation")
        orders = []
        for order in queue["orders"]:
            kind = order["kind"]
            fields = {key: value for key, value in order.items() if key != "kind"}
            name = "".join(part.capitalize() for part in kind.split("_"))
            orders.append({name: fields})
        scripted_queues.append({
            "squad_item_id": queue["squad_item_id"],
            "repeat": queue["repeat"],
            "activation": activation,
            "orders": orders,
        })
    if scripted_queues:
        native_mission["scripted_queues"] = scripted_queues
    if native_mission:
        if mission["id"] == 5:
            native_mission["extraction"] = {
                "player_side": source_context["human_side"],
                "center": [-512.0, 0.0],
                "half_extents": [25.0, 128.0],
                "layer": 20,
                "retreat_on_exit": True,
                "requires_player_activation": False,
            }
        elif mission["id"] == 7:
            center, half_extents, activation_radius = \
                load_titania_minesweeper_exit_contract()
            native_mission["extraction"] = {
                "player_side": source_context["human_side"],
                "center": list(center),
                "half_extents": list(half_extents),
                "activation_radius": activation_radius,
                "layer": 20,
                "activation_from_center": True,
            }
        elif mission["id"] == 10:
            native_mission["extraction"] = {
                "player_side": source_context["human_side"],
                "center": [-512.0, 0.0],
                "half_extents": [25.0, 128.0],
                "activation_radius": 15.0,
                "layer": 20,
                "retreat_on_exit": True,
                "requires_player_activation": False,
            }
        scene["mission"] = native_mission


def author_human_campaign_fleet(output: Path, save_directory: Path,
                                source_run: Path, seed: int,
                                mission: dict, source_context: dict,
                                selected: list[dict]) -> dict:
    """Materialize exact source SavedSquads through the common hull author."""
    types = _source_ship_type_values()
    configuration = json.loads(
        (save_directory / "configuration.json").read_text(encoding="utf-8-sig"),
    )
    carrier_deck = source_carrier_deck_configuration(configuration)
    source_context["carrier_deck_configuration"] = carrier_deck
    buildable_types = source_campaign_buildable_types()
    counts_by_type: dict[int, int] = {}
    positions_by_type: dict[int, list[list[float]]] = {}
    source_enemy_groups = source_context.get("source_uranus_offensive_groups", [])
    enemy_counts_by_type: dict[int, int] = {}
    enemy_positions_by_type: dict[int, list[list[float]]] = {}
    source_roster = {row["saved_squad_id"]: row
                     for row in source_context.get("saved_squad_roster", [])}
    titania2_center = None
    titania2_occupied: list[tuple[list[float], float]] = []
    titania2_walls: list[dict] = []
    if mission["id"] == 8:
        source = (ROOT / "Scripts/Levels/Titania2Beenoculars.cs").read_text(
            encoding="utf-8",
        )
        center_match = re.search(
            r"Titania2Center\s*=\s*new Vector2\(\s*(-?\d+(?:\.\d+)?)f?\s*,\s*"
            r"(-?\d+(?:\.\d+)?)f?\s*\)", source,
        )
        if center_match is None:
            raise ValueError("Unity Titania II source center is unavailable")
        titania2_center = [float(center_match.group(1)), float(center_match.group(2))]
        titania_map = json.loads(MAPS.read_text(encoding="utf-8"))[mission["map_index"]]
        gameplay = (ROOT / "Scripts/ConfigData.Gameplay.cs").read_text(
            encoding="utf-8-sig",
        )
        sizes_block = re.search(
            r"ShipSizes\s*=\s*new Dictionary<ShipTypes, Vector2Int>\s*\{(.*?)\};",
            gameplay, re.DOTALL,
        )
        if sizes_block is None:
            raise ValueError("Unity source ShipSizes table is unavailable")
        titania2_ship_sizes = {
            types[name]: (int(width) / 8.0, int(height) / 8.0)
            for name, width, height in re.findall(
                r"\{\s*ShipTypes\.(\w+)\s*,\s*new Vector2Int\(\s*(\d+)\s*,\s*(\d+)\s*\)\s*\}",
                sizes_block.group(1),
            ) if name in types
        }
        if not titania2_ship_sizes:
            raise ValueError("Unity source ShipSizes table has no campaign hulls")
        titania2_walls = json.loads(
            (ROOT / "native/assets/unity-freeplay-resource-layouts.json").read_text(
                encoding="utf-8",
            ),
        )["Bee-noculars"]["walls"]
        half_extent = min(titania_map["bounds_max"])

    def titania2_squad_center(saved: dict, members: list[dict]) -> list[float] | None:
        if titania2_center is None:
            return None
        if any(member["ship_type"] not in titania2_ship_sizes for member in members):
            raise ValueError("Titania II source squad contains an unknown native hull")
        # Match Squad.GetWidth/GetHeight using the saved formation offsets
        # and Unity's actual source ShipSizes table (pixels / 8 units).
        left = min(member["offset"][0] - titania2_ship_sizes[member["ship_type"]][0] * 0.5
                   for member in members)
        right = max(member["offset"][0] + titania2_ship_sizes[member["ship_type"]][0] * 0.5
                    for member in members)
        bottom = min(member["offset"][1] - titania2_ship_sizes[member["ship_type"]][1] * 0.5
                     for member in members)
        top = max(member["offset"][1] + titania2_ship_sizes[member["ship_type"]][1] * 0.5
                  for member in members)
        radius = max(right - left, top - bottom) * 0.5 + 8.0
        for ring in range(1, 13):
            for x in range(-ring, ring + 1):
                for y in range(-ring, ring + 1):
                    if max(abs(x), abs(y)) != ring:
                        continue
                    candidate = [titania2_center[0] + x * 24.0,
                                 titania2_center[1] + y * 24.0]
                    if any(abs(candidate[axis]) + radius > half_extent
                           for axis in (0, 1)):
                        continue
                    dx = candidate[0] - titania2_center[0]
                    dy = candidate[1] - titania2_center[1]
                    if math.hypot(dx, dy) < 22.0 + radius:
                        continue
                    blocked = False
                    for wall in titania2_walls:
                        wall_x, wall_y = wall["position"]
                        corners = wall["shape"]["corners"]
                        nearest_x = min(max(candidate[0], wall_x + min(
                            point[0] for point in corners)), wall_x + max(
                            point[0] for point in corners))
                        nearest_y = min(max(candidate[1], wall_y + min(
                            point[1] for point in corners)), wall_y + max(
                            point[1] for point in corners))
                        if math.hypot(candidate[0] - nearest_x,
                                      candidate[1] - nearest_y) < radius:
                            blocked = True
                            break
                    if blocked:
                        continue
                    if any(math.hypot(candidate[0] - occupied[0][0],
                                      candidate[1] - occupied[0][1]) <
                           radius + occupied[1]
                           for occupied in titania2_occupied):
                        continue
                    titania2_occupied.append((candidate, radius))
                    return candidate
        raise ValueError(
            f"Unity Titania II could not stage SavedSquad {saved['saved_squad_id']} "
            "within the authored map"
        )

    for group in source_enemy_groups:
        for saved_id in group["saved_squad_ids"]:
            saved = source_roster.get(saved_id)
            if saved is None or saved["side"] != 3 - source_context["human_side"]:
                raise ValueError("Uranus I source Bee group is absent from its saved roster")
            living = [member for member in saved["ships"]
                      if member["is_dead"] is False]
            if not living or len({member["ship_type"] for member in living}) != 1:
                raise ValueError("Uranus I source Bee groups must be living homogeneous squads")
            for member in living:
                kind = member["ship_type"]
                enemy_counts_by_type[kind] = enemy_counts_by_type.get(kind, 0) + 1
                enemy_positions_by_type.setdefault(kind, []).append([
                    group["spawn"][axis] + member["offset"][axis]
                    for axis in (0, 1)
                ])
    if mission["id"] == 11 and not source_enemy_groups:
        hornet = types.get("Hornet")
        if hornet is None:
            raise ValueError("Native Uranus III source has no Hornet hull")
        enemy_counts_by_type[hornet] = 2
        enemy_positions_by_type[hornet] = uranus_three_hornet_fallback_positions()
    for saved in selected:
        members = [member for member in saved["ships"] if member["is_dead"] is False]
        if not members or any(member["ship_type"] in (8, 19)
                              for member in members):
            raise ValueError(
                "source campaign Carrier children cannot be saved as standalone "
                "FleetShips"
            )
        squad_center = titania2_squad_center(saved, members)
        for member in members:
            kind = member["ship_type"]
            if kind not in types.values():
                raise ValueError("source campaign saved squad has an unknown native ship class")
            counts_by_type[kind] = counts_by_type.get(kind, 0) + 1
            starting_position = squad_center if squad_center is not None else (
                [300.0, 300.0] if saved.get("saved_squad_id") ==
                source_context.get("source_uranus_barge_saved_squad_id") else
                source_context["starting_positions"][source_context["human_side"] - 1]
            )
            positions_by_type.setdefault(kind, []).append([
                starting_position[axis] + member["offset"][axis]
                for axis in (0, 1)
            ])
    if not selected:
        raise ValueError("source campaign mission requires at least one selected Human squad")

    objective_ship_type = None
    if mission["id"] in (3, 8):
        objective_ship_type = types.get("HumanTarget")
        if objective_ship_type is None:
            raise ValueError("native ship catalog has no original HumanTarget class")
        if mission["id"] == 3:
            _, target_position, _, _, _ = load_pluto_bluer_pastures_contract()
        else:
            source = (ROOT / "Scripts/Levels/Titania2Beenoculars.cs").read_text(
                encoding="utf-8",
            )
            center = re.search(
                r"Titania2Center\s*=\s*new Vector2\(\s*(-?\d+(?:\.\d+)?)f?\s*,\s*"
                r"(-?\d+(?:\.\d+)?)f?\s*\)", source,
            )
            if center is None:
                raise ValueError("Unity Titania II source center is unavailable")
            target_position = [float(center.group(1)), float(center.group(2))]
        counts_by_type[objective_ship_type] = 1
        positions_by_type[objective_ship_type] = [list(target_position)]

    requested = [
        f"{kind}:{count}" for kind, count in counts_by_type.items()
    ]
    enemy_requested = [
        f"{kind}:{count}" for kind, count in enemy_counts_by_type.items()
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
        hull_catalog = source_campaign_hulls(hull_catalog, save_directory)
        map_scene["starting_positions"] = copy.deepcopy(
            source_context["starting_positions"],
        )
        source_obstacle_name = source_context["campaign_level_options"][
            mission["id"]
        ]["Obstacles"]
        if mission["id"] == 7:
            resources = json.loads(
                (ROOT / "native/assets/unity-freeplay-resource-layouts.json").read_text(
                    encoding="utf-8",
                ),
            )["Minesweeper"]
            layout = map_scene.setdefault("layout", {})
            obstacle_base, tank_base = 10_000_000, 20_000_000
            layout["add_static_polygons"] = [
                {
                    "entity_id": obstacle_base + index,
                    "position": wall["position"],
                    "rotation_degrees": wall["rotation_degrees"],
                    "local_vertices": wall["shape"]["corners"],
                    "authored_health": wall["health"],
                }
                for index, wall in enumerate(resources["walls"])
            ]
            layout["add_fire_tanks"] = [
                {
                    "entity_id": tank_base + index,
                    "position": tank["position"],
                    "rotation_degrees": tank["rotation_degrees"],
                    "layer": tank["layer"],
                    "local_vertices": tank["local_vertices"],
                    "max_health": tank["max_health"],
                    "explosion_power": tank["explosion_power"],
                    "linked_obstacle_id": obstacle_base + tank["wall"],
                }
                for index, tank in enumerate(resources["fire_tanks"])
            ]
        elif source_obstacle_name != "No":
            resource_layouts = json.loads(
                (ROOT / "native/assets/unity-freeplay-resource-layouts.json").read_text(
                    encoding="utf-8",
                ),
            )
            resources = resource_layouts.get(source_obstacle_name)
            if not isinstance(resources, dict):
                raise ValueError(
                    f"Unity campaign obstacle layout {source_obstacle_name!r} "
                    "has no native prefab import"
                )
            walls = resources.get("walls")
            tanks = resources.get("fire_tanks")
            if not isinstance(walls, list) or not isinstance(tanks, list):
                raise ValueError(
                    f"Unity campaign obstacle layout {source_obstacle_name!r} is malformed"
                )
            obstacle_base = 10_000_000
            map_scene.setdefault("layout", {})["add_static_boxes"] = [
                {
                    "entity_id": obstacle_base + index,
                    "position": wall["position"],
                    "rotation_degrees": wall["rotation_degrees"],
                    "prefab_name": "_Obstacle Prefab",
                    "local_corners": wall["shape"]["corners"],
                    "authored_health": wall["health"],
                }
                for index, wall in enumerate(walls)
            ]
            map_scene["layout"]["add_fire_tanks"] = [
                {
                    "entity_id": 20_000_000 + index,
                    "position": tank["position"],
                    "rotation_degrees": tank["rotation_degrees"],
                    "layer": tank["layer"],
                    "local_vertices": tank["local_vertices"],
                    "max_health": tank["max_health"],
                    "explosion_power": tank["explosion_power"],
                    "linked_obstacle_id": obstacle_base + tank["wall"],
                }
                for index, tank in enumerate(tanks)
            ]
        mining_positions = []
        if mission["id"] in (4, 5, 10):
            asteroid_template = json.loads(
                (ROOT / "native/examples/native-skirmish.scene.json").read_text(
                    encoding="utf-8",
                ),
            )["mining_asteroids"][0]
            map_scene["mining_asteroids"] = [copy.deepcopy(asteroid_template)]
            source_positions = (
                load_mining_field_positions(
                    "Scripts/Levels/Level.Campaign.Uranus2.cs",
                    "Uranus2OnTheDefensive", 6,
                ) if mission["id"] == 10 else (
                    (80, 300), (-320, -245), (-270, 390), (-20, -175),
                    (155, -120),
                )
            )
            mining_positions = [
                (asteroid_template["entity_id"], x, y)
                for x, y in source_positions
            ]
        map_scene_path = temporary_path / "campaign-map.scene.json"
        hull_scene_path = temporary_path / "campaign-hulls.scene.json"
        map_scene_path.write_text(json.dumps(map_scene), encoding="utf-8")
        hull_scene_path.write_text(json.dumps(hull_catalog), encoding="utf-8")
        human_side = source_context["human_side"]
        bee_request = (",".join(requested) if human_side == 1 else
                       ",".join(enemy_requested) if source_enemy_groups else
                       ",".join(enemy_requested) if mission["id"] == 11 else
                       f"{types['Honeybee']}:1")
        human_request = (",".join(requested) if human_side == 2 else
                         ",".join(enemy_requested) if
                         (source_enemy_groups or mission["id"] == 11) else
                         f"{types['Gunship']}:1")
        arguments = [
            str(output), "--bees", bee_request,
            "--humans", human_request,
            "--control", "bees" if human_side == 1 else "humans",
            "--host-side", str(source_context["human_side"]),
            "--title", mission["name"], "--map-background", map_scene["map_background"],
            "--source-scene", str(map_scene_path), "--source-run", str(source_run),
            "--seed", str(seed), "--minutes", "15", "--spacing", "24",
        ]
        if objective_ship_type is not None:
            if mission["id"] == 3:
                evacuation_duration, _, _, _, _ = load_pluto_bluer_pastures_contract()
            else:
                victory_duration, defeat_duration = load_titania_beenoculars_waves()[2]
                evacuation_duration = (victory_duration if
                    source_context.get("source_titania_one_won") is True
                    else defeat_duration)
            arguments.extend([
                "--objective", "survival", "--objective-side", str(human_side),
                "--protect-type", str(objective_ship_type), "--survive-seconds",
                str(evacuation_duration),
            ])
        elif mission["id"] == 10:
            arguments.extend([
                "--objective", "extraction", "--objective-side", str(human_side),
                "--extraction-center", "-512", "0",
                "--extraction-half-extents", "25", "128",
                "--extraction-layer", "20", "--retreat-on-exit",
            ])
        args = battle.battle_parser().parse_args(arguments)
        args.bees = args.bees if (human_side == 1 or source_enemy_groups or
                                  mission["id"] == 11) else []
        args.humans = args.humans if (human_side == 2 or source_enemy_groups or
                                      mission["id"] == 11) else []
        args.allow_campaign_empty_side = True
        args.ship_identity_base = 1_000_000
        args.map_borders = borders
        args.archetype_scenes.append(hull_scene_path)
        carrier_scene_path = temporary_path / "campaign-carrier-family.scene.json"
        carrier_scene_path.write_text(json.dumps(source_carrier_archetype(
            hull_catalog, carrier_deck, human_side,
        )), encoding="utf-8")
        args.archetype_scenes.append(carrier_scene_path)
        args.fleet_templates.extend(
            (human_side, kind) for kind in sorted(buildable_types)
        )
        args.authored_ship_positions = {
            source_context["human_side"]: positions_by_type,
        }
        if source_enemy_groups or mission["id"] == 11:
            args.authored_ship_positions[3 - human_side] = enemy_positions_by_type
        if mining_positions:
            args.mining_asteroids = mining_positions
        scene, _, _ = battle.author(args)

    if mission["id"] in (4, 5, 10):
        scene["mining_asteroids"] = [row for row in scene.get("mining_asteroids", [])
                                     if row["entity_id"] != 30]
        expected_positions = (
            [list(point) for point in load_mining_field_positions(
                "Scripts/Levels/Level.Campaign.Uranus2.cs",
                "Uranus2OnTheDefensive", 6,
            )] if mission["id"] == 10 else
            [[80, 300], [-320, -245], [-270, 390], [-20, -175], [155, -120]]
        )
        actual_positions = sorted(tuple(row["position"]) for row in scene["mining_asteroids"])
        if actual_positions != sorted(tuple(point) for point in expected_positions):
            raise ValueError("native campaign author did not preserve source mining sites")
    if mission["id"] in (5, 6, 7, 8):
        # The source missions run the Bee HiveMind for their reinforcement
        # fleets; native campaign scenes must activate that same controller.
        scene["activate_hivemind"] = True
    elif mission["id"] == 4:
        # Neptune I starts behind its dialogue gate. The source activates
        # HiveMind only after the briefing releases player control.
        scene["activate_hivemind"] = False
    elif mission["id"] in (9, 10, 11):
        # Uranus missions start the HiveMind only after their Carrier gate.
        scene["activate_hivemind"] = False

    remaining_by_type = {
        kind: [ship for ship in sorted(scene["ships"], key=lambda row: row["entity_id"])
               if ship["side"] == source_context["human_side"] and
               ship["ship_type"] == kind]
        for kind in counts_by_type
    }
    carrier_children = [
        ship for ship in scene["ships"]
        if ship["side"] == source_context["human_side"] and
        battle.carrier_parent_id(ship) is not None
    ]
    authored = [squad for squad in scene["squads"]
                if squad["side"] == source_context["human_side"] and
                not squad.get("is_carrier_squad")]
    if sum(len(rows) for rows in remaining_by_type.values()) + sum(
            1 for ship in scene["ships"]
            if ship["side"] == 3 - source_context["human_side"]
    ) + len(carrier_children) != len(scene["ships"]):
        raise ValueError("native campaign fleet author created an unexpected opposing ship")
    objective_ship = None
    objective_squad = None
    if objective_ship_type is not None:
        objective_rows = remaining_by_type[objective_ship_type]
        if len(objective_rows) != 1:
            raise ValueError("native Pluto IV author did not create one HumanTarget")
        objective_ship = objective_rows.pop()
        target_squads = [squad for squad in authored
                         if objective_ship["entity_id"] in squad["members"]]
        if len(target_squads) != 1:
            raise ValueError("native Pluto IV HumanTarget must have one objective squad")
        objective_squad = copy.deepcopy(target_squads[0])
        objective_squad["name"] = 'Human Target "Ship"'
        objective_squad["members"] = [objective_ship["entity_id"]]
        objective_squad.pop("saved_squad_id", None)
        objective_squad["user_controlled"] = False
        objective_squad["can_accept_input"] = False
        authored = [squad for squad in authored
                    if objective_ship["entity_id"] not in squad["members"]]
    next_squad_id = max((squad["item_id"] for squad in scene["squads"]),
                        default=0) + 1
    output_squads = []
    carrier_owner_by_id = {}
    carrier_fleet_id_by_parent = {}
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
        squad["can_accept_input"] = mission["id"] >= 2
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
            if ship["ship_type"] == 5:
                carrier_fleet_id_by_parent[ship["entity_id"]] = durable[
                    "fleet_ship_id"
                ]
            ship["formation_offset"] = [
                ship["position"][axis] - center[axis] for axis in (0, 1)
            ]
        output_squads.append(squad)
        for ship in ships:
            if ship["ship_type"] == 5:
                carrier_owner_by_id[ship["entity_id"]] = saved

    if any(remaining_by_type.values()):
        raise ValueError("native author left unassigned campaign FleetShips")
    for ship in carrier_children:
        parent_id = battle.carrier_parent_id(ship)
        fleet_id = carrier_fleet_id_by_parent.get(parent_id)
        if fleet_id is None:
            raise ValueError("native Carrier child has no durable parent FleetShip")
        ship["fleet_ship_id"] = fleet_id
        ship["persistent_fleet"] = False
    for squad in scene["squads"]:
        if squad["side"] != source_context["human_side"] or not squad.get(
                "is_carrier_squad"):
            continue
        members = [ship for ship in carrier_children
                   if ship["entity_id"] in squad["members"]]
        parents = {battle.carrier_parent_id(ship) for ship in members}
        if len(parents) != 1 or None in parents:
            raise ValueError("native Carrier child squad has an invalid parent")
        saved = carrier_owner_by_id.get(next(iter(parents)))
        if saved is None:
            raise ValueError("native Carrier child squad has no saved Carrier owner")
        squad["shooting_strategy_id"] = source_shooting_strategy_id(
            saved["shooting_strategy"],
        )
        squad["user_controlled"] = True
        squad["can_accept_input"] = True
        squad["cease_fire"] = saved["cease_fire"]
        squad["should_chase"] = saved["should_chase"]
        squad.pop("saved_squad_id", None)
        output_squads.append(squad)
    if objective_ship is not None:
        objective_ship["persistent_fleet"] = False
        objective_ship.pop("fleet_ship_id", None)
        objective_ship["user_controlled"] = False
        if mission["id"] == 8:
            target_health = load_titania_beenoculars_target_health()
            objective_ship["health"] = target_health
            objective_ship["max_health"] = target_health
            objective_ship["original_health"] = target_health
        output_squads.append(objective_squad)
    if source_enemy_groups:
        enemy_side = 3 - source_context["human_side"]
        enemy_by_type = {
            kind: [ship for ship in sorted(scene["ships"],
                                            key=lambda row: row["entity_id"])
                   if ship["side"] == enemy_side and ship["ship_type"] == kind]
            for kind in enemy_counts_by_type
        }
        enemy_templates = [squad for squad in scene["squads"]
                           if squad["side"] == enemy_side]
        if not enemy_templates:
            raise ValueError("native Uranus I author created no Bee squad template")
        next_squad_id = max(next_squad_id,
                            max((squad["item_id"] for squad in scene["squads"]),
                                default=0) + 1)
        template = enemy_templates[0]
        for group in source_enemy_groups:
            for saved_id in group["saved_squad_ids"]:
                saved = source_roster[saved_id]
                members = [member for member in saved["ships"]
                           if member["is_dead"] is False]
                ships = []
                for durable in members:
                    kind = durable["ship_type"]
                    if not enemy_by_type.get(kind):
                        raise ValueError("native Uranus I Bee fleet differs from its source squads")
                    ships.append(enemy_by_type[kind].pop(0))
                squad = copy.deepcopy(template)
                squad.update({
                    "item_id": next_squad_id,
                    "members": [ship["entity_id"] for ship in ships],
                    "saved_squad_id": saved_id,
                    "name": saved.get("name"),
                    "shooting_strategy_id": source_shooting_strategy_id(
                        saved["shooting_strategy"],
                    ),
                    "user_controlled": False,
                    "can_accept_input": False,
                    "cease_fire": saved["cease_fire"],
                    "should_chase": saved["should_chase"],
                })
                next_squad_id += 1
                if saved.get("has_custom_color"):
                    color = saved["custom_color"]
                    squad["custom_color_rgb"] = [
                        max(0, min(255, round(color[axis] * 255)))
                        for axis in ("r", "g", "b")
                    ]
                for ship, durable in zip(ships, members):
                    ship["persistent_fleet"] = False
                    ship.pop("fleet_ship_id", None)
                    ship["user_controlled"] = False
                    ship["formation_offset"] = list(durable["offset"])
                output_squads.append(squad)
        if any(enemy_by_type.values()):
            raise ValueError("native Uranus I author left unassigned source Bee ships")
    elif mission["id"] == 11:
        # Level.Uranus3ANewThreat creates and deploys two Hornets when no Bee
        # squads are initially present. Preserve that real fallback fleet.
        for template in scene["squads"]:
            if template["side"] != 3 - source_context["human_side"]:
                continue
            squad = copy.deepcopy(template)
            squad.update({
                "item_id": next_squad_id,
                "user_controlled": False,
                "can_accept_input": False,
            })
            next_squad_id += 1
            squad.pop("saved_squad_id", None)
            for ship_id in squad["members"]:
                ship = next(ship for ship in scene["ships"]
                            if ship["entity_id"] == ship_id)
                ship["persistent_fleet"] = False
                ship.pop("fleet_ship_id", None)
                ship["user_controlled"] = False
            output_squads.append(squad)
    scene["squads"] = output_squads
    scene["level_name"] = mission["name"]
    scene["music_location"] = scene["map_background"]
    apply_source_level_options(source_context, mission["id"])
    attach_source_campaign_context(scene, mission, source_context)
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
                user_id: int | None, temporary: str | Path):
    if save_directory is not None:
        directory = save_directory.resolve(strict=True)
        if not directory.is_dir():
            raise ValueError("campaign save source must be a directory")
        return directory
    if sql_dump is None:
        raise ValueError("provide a campaign save directory or SQL dump")
    sql_dump = sql_dump.resolve(strict=True)
    if not sql_dump.is_file():
        raise ValueError("campaign SQL dump must be a regular file")
    directory = Path(temporary) / "unity-save"
    extractor = TOOLS / "extract-unity-sql-save.py"
    command = [sys.executable, str(extractor), str(sql_dump), str(directory)]
    if user_id is not None:
        command.extend(("--user-id", str(user_id)))
    subprocess.run(command, check=True)
    return directory


def current_campaign_mission(save_directory: Path) -> int:
    """Resolve Unity's current campaign mission from the imported profile."""
    profiles = {}
    for filename in ("configuration.json", "user_progress.json"):
        path = save_directory / filename
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"Unity campaign profile is missing {filename}")
        try:
            value = json.loads(path.read_text(encoding="utf-8-sig"))
        except json.JSONDecodeError as error:
            raise ValueError(f"Unity campaign profile has malformed {filename}") from error
        if not isinstance(value, dict):
            raise ValueError(f"Unity campaign profile {filename} must be an object")
        profiles[filename] = value
    configuration = profiles["configuration.json"]
    progress = profiles["user_progress.json"]
    human_side = configuration.get("HumanSide")
    bee_side = configuration.get("BeeSide")
    if (type(human_side) is not int or human_side not in (1, 2) or
            type(bee_side) is not int or bee_side not in (1, 2) or
            human_side == bee_side):
        raise ValueError("Unity campaign profile has invalid player or HumanSide")
    user_side = configuration.get("UserSide")
    if user_side == "HumanSide":
        user_side = human_side
    elif user_side == "BeeSide":
        user_side = bee_side
    elif type(user_side) is not int or user_side not in (human_side, bee_side):
        raise ValueError("Unity campaign profile has invalid UserSide")
    progress_key = ("CurrentHumanCampaignLevel" if user_side == human_side
                    else "CurrentBeeCampaignLevel")
    mission_id = progress.get(progress_key)
    if type(mission_id) is not int or not 0 <= mission_id < 12:
        raise ValueError(
            f"Unity campaign profile has no playable current mission in {progress_key}"
        )
    return mission_id


def write_playable_run(output: Path, source_run: Path, scene_path: Path,
                       scene: dict, mission_id: int, seed: int) -> None:
    """Pair an authored source scene with the native CLI's single-run config."""
    if type(seed) is not int or seed < 0:
        raise ValueError("native campaign run seed must be a nonnegative integer")
    bounds = scene.get("bounds")
    if (not isinstance(bounds, dict) or
            not isinstance(bounds.get("min"), list) or
            not isinstance(bounds.get("max"), list) or
            len(bounds["min"]) != 2 or len(bounds["max"]) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value)
                for value in (*bounds["min"], *bounds["max"])) or
            any(bounds["min"][axis] >= bounds["max"][axis]
                for axis in (0, 1))):
        raise ValueError("native campaign scene has invalid map bounds")
    stage_name = scene.get("stage_name")
    if not isinstance(stage_name, str) or not stage_name.strip():
        raise ValueError("native campaign scene has no source Stage name")
    try:
        run = json.loads(source_run.read_text(encoding="utf-8-sig"))
    except json.JSONDecodeError as error:
        raise ValueError("native campaign run template is malformed") from error
    if not isinstance(run, dict):
        raise ValueError("native campaign run template must be an object")
    scene_digest = hashlib.sha256(json.dumps(
        scene, sort_keys=True, separators=(",", ":"),
    ).encode("utf-8")).hexdigest()[:12]
    run_id = f"unity-campaign-{mission_id}-{seed}-{scene_digest}"
    run["run_id"] = run_id
    run["source_campaign_mission_id"] = mission_id
    # Later original campaign missions hand source HiveMind squads to the
    # authenticated campaign profile. Pluto I's opening physical encounter
    # is fully authored in its scene and does not use that controller.
    if mission_id > 0:
        run["campaign_hivemind_profile"] = True
    run["stage_name"] = stage_name
    run["native_stage"] = {}
    run["fragment_spawn"] = {
        "map_bounds": {"min": bounds["min"], "max": bounds["max"]},
        "half_map_extents": [
            (bounds["max"][axis] - bounds["min"][axis]) / 2
            for axis in (0, 1)
        ],
        "training_health_ratio": None,
    }
    run["connection_checkpoint"] = f"{run_id}.connection.json"
    run["notifications"] = f"{run_id}.events.jsonl"
    run["next_squad_item_id"] = max(
        run.get("next_squad_item_id", 1),
        max((row.get("item_id", 0) for row in scene.get("squads", [])
             if isinstance(row, dict) and type(row.get("item_id")) is int),
            default=0) + 1,
    )
    # Unity Stage.TimeoutTime defaults to int.MaxValue seconds but accumulates
    # in a float timer, whose precision stalls long before it can expire.
    # Keep the native session open-ended, matching that source behavior.
    fixed_dt = scene.get("fixed_dt_seconds")
    if (type(fixed_dt) not in (int, float) or
            not math.isfinite(fixed_dt) or fixed_dt <= 0):
        raise ValueError("source campaign scene has an invalid fixed-step duration")
    run["max_rounds"] = (1 << 64) - 1
    run["episodes_per_world"] = 1
    run["levels"] = [{
        "scene": os.path.relpath(scene_path.resolve(), output.parent.resolve())
            .replace(os.sep, "/"),
        "world_id": 1,
        "level_id": mission_id + 1,
        "seed": seed,
    }]

    output = output.resolve()
    if output.exists() or output.is_symlink() or not output.parent.is_dir():
        raise FileExistsError("native campaign run output must be a new path with an existing parent")
    with tempfile.TemporaryDirectory(prefix=f".{output.name}.stage-", dir=output.parent) as temp:
        staged = Path(temp) / "run.json"
        atomic_json(staged, run)
        os.rename(staged, output)
        sync_directory(output.parent)


def campaign_inputs(save_directory: Path, map_index: int, mission_id: int = 0,
                    selected_squad_ids: list[int] | None = None):
    configuration_path = save_directory / "configuration.json"
    configuration = json.loads(configuration_path.read_text(encoding="utf-8-sig"))
    human_side = configuration.get("HumanSide") if isinstance(configuration, dict) else None
    if type(human_side) is not int or human_side not in (1, 2):
        raise ValueError("the source campaign configuration has no valid HumanSide")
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
        "starting_positions": [
            source_map["player_home"] if side == human_side else source_map["ai_home"]
            for side in (1, 2)
        ],
        "ships": [],
        "squads": [],
    }
    roster = campaign_database_roster(scene, save_directory)
    scene["saved_squad_roster"] = roster
    if mission_id == 8:
        progress = json.loads(
            (save_directory / "user_progress.json").read_text(encoding="utf-8-sig"),
        )
        prior_result = progress.get("TitaniaOneWon") if isinstance(progress, dict) else None
        if prior_result is not None and type(prior_result) is not bool:
            raise ValueError("Unity Titania I campaign result must be a boolean")
        scene["source_titania_one_won"] = prior_result is True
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
    elif mission_id in (2, 3, 4, 5, 6, 7, 8, 9, 10, 11):
        if selected_squad_ids is None:
            chosen = level_options.get("ChosenSquads")
            if isinstance(chosen, list):
                selected_squad_ids = [
                    row.get("Id") if isinstance(row, dict) else row
                    for row in chosen
                ]
            if not selected_squad_ids:
                # New campaign levels have no persisted ChosenSquads until
                # the player enters the squad maker. Preserve the whole
                # living Human campaign roster in the source scene so the
                # native campaign deployment picker can make that choice.
                selected_ids = [
                    row["saved_squad_id"] for row in roster
                    if row.get("side") == human_side and
                    any(member.get("is_dead") is False
                        for member in row.get("ships", []))
                ]
            else:
                if (any(type(saved_id) is not int or saved_id < 0
                        for saved_id in selected_squad_ids) or
                        len(set(selected_squad_ids)) != len(selected_squad_ids)):
                    raise ValueError("Unity campaign saved-squad selection is invalid")
                selected_ids = [saved_id + 1 for saved_id in selected_squad_ids]
        else:
            if (not isinstance(selected_squad_ids, list) or not selected_squad_ids or
                    any(type(saved_id) is not int or saved_id < 0
                        for saved_id in selected_squad_ids) or
                    len(set(selected_squad_ids)) != len(selected_squad_ids)):
                raise ValueError(
                    f"Unity campaign mission {mission_id} has no valid squad selection"
                )
            # Schema 73 maps the source database's first SavedSquad ID 0 to
            # native ID 1. CLI and LevelOptions values remain Unity database IDs.
            selected_ids = [saved_id + 1 for saved_id in selected_squad_ids]
    else:
        raise ValueError("native campaign scene synthesis currently supports Pluto I–IV, Neptune I–III, Titania I–II and Uranus I–III")
    by_id = {row["saved_squad_id"]: row for row in roster}
    missing = [saved_id for saved_id in selected_ids if saved_id not in by_id]
    if missing:
        raise ValueError(
            f"source campaign selection references missing SavedSquad IDs: {missing}"
        )
    selected = [by_id[saved_id] for saved_id in selected_ids]
    if any(member["ship_type"] == 5 and member["is_dead"] is False
           for saved in selected for member in saved["ships"]):
        scene["carrier_deck_configuration"] = source_carrier_deck_configuration(
            configuration,
        )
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
    elif mission_id == 9:
        for saved in selected:
            living = [member for member in saved["ships"]
                      if member["is_dead"] is False]
            if saved["side"] != human_side or not living:
                raise ValueError(
                    "Unity Uranus I selected squads must be living Human campaign squads"
                )
        groups = _source_uranus_offensive_groups(scene)
        selected_enemy = {saved_id for group in groups
                          for saved_id in group["saved_squad_ids"]}
        loaded_enemy = {saved_id for saved_id in selected_ids
                        if by_id[saved_id]["side"] != human_side}
        if loaded_enemy & selected_enemy:
            raise ValueError("Uranus I source waves cannot reuse a selected loaded Bee squad")
        scene["source_uranus_offensive_groups"] = groups
    elif mission_id == 11:
        for saved in selected:
            living = [member for member in saved["ships"]
                      if member["is_dead"] is False]
            if saved["side"] != human_side or not living:
                raise ValueError(
                    "Unity Uranus III selected squads must be living Human campaign squads"
                )
        barge_squad = uranus_three_barge_squad(save_directory, scene)
        selected.append(barge_squad)
    else:
        for saved in selected:
            living = [member for member in saved["ships"] if member["is_dead"] is False]
            if saved["side"] != human_side or not living:
                raise ValueError(
                    f"Unity campaign mission {mission_id} selected squads must "
                    "be living Human campaign squads"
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
        hull_catalog = source_campaign_hulls(hull_catalog, save_directory)
        map_scene["starting_positions"] = copy.deepcopy(
            scene_context["starting_positions"],
        )
        map_scene_path = temporary_path / "campaign-map.scene.json"
        hull_scene_path = temporary_path / "campaign-hulls.scene.json"
        map_scene_path.write_text(json.dumps(map_scene), encoding="utf-8")
        hull_scene_path.write_text(json.dumps(hull_catalog), encoding="utf-8")

        arguments = [
            str(output),
            "--bees", (f"{types['Scout']}:1,{types['Gunship']}:1"
                       if scene_context["human_side"] == 1 else
                       f"{types['Honeybee']}:1"),
            "--humans", (f"{types['Honeybee']}:1"
                         if scene_context["human_side"] == 1 else
                         f"{types['Scout']}:1,{types['Gunship']}:1"),
            "--control", "bees" if scene_context["human_side"] == 1 else "humans",
            "--host-side", str(scene_context["human_side"]),
            "--title", mission["name"], "--map-background", map_scene["map_background"],
            "--source-scene", str(map_scene_path), "--source-run", str(source_run),
            "--seed", str(seed), "--minutes", "15", "--spacing", "24",
        ]
        args = battle.battle_parser().parse_args(arguments)
        args.ship_identity_base = 1_000_000
        args.map_borders = borders
        args.archetype_scenes.append(hull_scene_path)
        args.authored_ship_positions = {
            3 - scene_context["human_side"]: {
                types["Honeybee"]: [scene_context["starting_positions"][
                    2 - scene_context["human_side"]]],
            },
            scene_context["human_side"]: {
                types["Scout"]: [scene_context["starting_positions"][
                    scene_context["human_side"] - 1]],
                # Pluto I's source Gunship is authored into the scene before
                # the dialogue cue deploys it. The Level contract supplies
                # the real off-map spawn and entry positions.
                types["Gunship"]: [scene_context["starting_positions"][
                    scene_context["human_side"] - 1]],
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
    attach_source_campaign_context(scene, mission, scene_context)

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
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_uranus_offensive(output: Path, save_directory: Path,
                            source_run: Path, seed: int,
                            selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[9]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 9, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_uranus_defensive(output: Path, save_directory: Path,
                            source_run: Path, seed: int,
                            selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[10]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 10, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_uranus_new_threat(output: Path, save_directory: Path,
                             source_run: Path, seed: int,
                             selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[11]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 11, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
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
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_pluto_evacuation(output: Path, save_directory: Path,
                            source_run: Path, seed: int,
                            selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[3]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 3, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_neptune_seize_means(output: Path, save_directory: Path,
                               source_run: Path, seed: int,
                               selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[4]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 4, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_neptune_of_production(output: Path, save_directory: Path,
                                 source_run: Path, seed: int,
                                 selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[5]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 5, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_neptune_pressing_forward(output: Path, save_directory: Path,
                                    source_run: Path, seed: int,
                                    selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[6]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 6, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_titania_beenoculars(output: Path, save_directory: Path,
                               source_run: Path, seed: int,
                               selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[8]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 8, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def author_titania_minesweeper(output: Path, save_directory: Path,
                                source_run: Path, seed: int,
                                selected_squad_ids: list[int] | None):
    catalog = load_original_campaign_catalog()
    mission = catalog[7]
    scene_context, _, selected = campaign_inputs(
        save_directory, mission["map_index"], 7, selected_squad_ids,
    )
    return author_human_campaign_fleet(
        output, save_directory, source_run, seed, mission, scene_context, selected,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new native_game_schema scene JSON")
    parser.add_argument("--mission-id", type=int, choices=(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11),
                        help="original source campaign mission (defaults to the player's current campaign mission)")
    saves = parser.add_mutually_exclusive_group(required=True)
    saves.add_argument("--save-directory", type=Path)
    saves.add_argument("--sql-dump", type=Path)
    parser.add_argument("--user-id", type=int,
                        help="select one account when the SQL dump has multiple complete saves")
    parser.add_argument("--source-run", type=Path, default=SOURCE_RUN)
    parser.add_argument("--run-output", type=Path,
                        help="also write a native run.json that launches the authored scene")
    parser.add_argument("--seed", type=int, default=12345)
    parser.add_argument("--selected-squad-id", type=int, action="append", default=None,
                        help="Human campaign squad ID selected in the source squad maker; repeatable for missions with a persisted selection")
    args = parser.parse_args()
    if (args.sql_dump is not None and args.user_id is not None and args.user_id <= 0) or (
            args.save_directory is not None and args.user_id is not None):
        parser.error("--user-id must be positive and can only accompany --sql-dump")
    if args.mission_id not in (2, 3, 4, 5, 6, 7, 8, 9, 10, 11) and args.selected_squad_id is not None:
        parser.error("--selected-squad-id applies only to missions with a persisted selection")
    if args.run_output is not None:
        scene_output = args.output.resolve()
        run_output = args.run_output.resolve()
        if scene_output == run_output:
            parser.error("--run-output must differ from the scene output")
        if (run_output.exists() or run_output.is_symlink() or
                not run_output.parent.is_dir()):
            parser.error("--run-output must be a new path with an existing parent")
    try:
        with tempfile.TemporaryDirectory(prefix="bees-campaign-save-") as temporary:
            saves = source_save(args.save_directory, args.sql_dump, args.user_id, temporary)
            mission_id = (args.mission_id if args.mission_id is not None
                          else current_campaign_mission(saves))
            if mission_id not in (2, 3, 4, 5, 6, 7, 8, 9, 10, 11) and args.selected_squad_id is not None:
                parser.error("--selected-squad-id applies only to missions with a persisted selection")
            scene_author = {
                0: author_pluto_anomaly,
                1: author_pluto_reinforcements,
                2: lambda output, directory, run, seed: author_pluto_pushback(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                3: lambda output, directory, run, seed: author_pluto_evacuation(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                4: lambda output, directory, run, seed: author_neptune_seize_means(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                5: lambda output, directory, run, seed: author_neptune_of_production(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                6: lambda output, directory, run, seed: author_neptune_pressing_forward(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                8: lambda output, directory, run, seed: author_titania_beenoculars(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                7: lambda output, directory, run, seed: author_titania_minesweeper(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                9: lambda output, directory, run, seed: author_uranus_offensive(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                10: lambda output, directory, run, seed: author_uranus_defensive(
                    output, directory, run, seed, args.selected_squad_id,
                ),
                11: lambda output, directory, run, seed: author_uranus_new_threat(
                    output, directory, run, seed, args.selected_squad_id,
                ),
            }[mission_id]
            scene = scene_author(
                args.output, saves, args.source_run.resolve(strict=True), args.seed,
            )
            if args.run_output is not None:
                write_playable_run(
                    args.run_output, args.source_run.resolve(strict=True),
                    args.output.resolve(strict=True), scene, mission_id, args.seed,
                )
        print(json.dumps({
            "output": str(args.output.resolve()),
            "run_output": (str(args.run_output.resolve())
                           if args.run_output is not None else None),
            "source_mission_id": mission_id,
            "source_mission": load_original_campaign_catalog()[mission_id]["name"],
            "ship_count": len(scene["ships"]),
            "saved_squad_count": len(scene["squads"]),
            "native_game_schema": 1,
        }, indent=2))
    except (OSError, ValueError, json.JSONDecodeError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
