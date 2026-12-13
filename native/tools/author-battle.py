#!/usr/bin/env python3
"""Author a playable, headless-capable Bees battle without Unity.

The native scene is composed from existing fully-authored ship archetypes.
Only positions, ownership, identities and squad orders are generated; the
canonical Rust CombatWorld remains the single physics/gameplay implementation.
Python is an authoring-time tool, not a dependency of the packaged game.
"""

import argparse
import copy
import json
import math
import re
from pathlib import Path

from carrier_family import carrier_parent_id, source_carrier_groups, squad_members

EXAMPLES = Path(__file__).resolve().parents[1] / "examples"
MAX_SQUAD_MEMBERS = 10
SHIP_ID_START = 10_000
SQUAD_ID_START = 20_000
WEAPON_ID_START = 100_000


def fleet(value: str) -> list[tuple[int, int]]:
    """Parse comma-separated native ship-type IDs with explicit counts."""
    counts: dict[int, int] = {}
    for token in value.split(","):
        match = re.fullmatch(r"\s*(\d+)\s*:\s*(\d+)\s*", token)
        if match is None:
            raise argparse.ArgumentTypeError(
                "fleets must be comma-separated TYPE:COUNT pairs (e.g. 21:4,18:1)"
            )
        ship_type, count = (int(number) for number in match.groups())
        if ship_type >= 24 or not 1 <= count <= 1024:
            raise argparse.ArgumentTypeError("ship types must be 0..23 and counts 1..1024")
        counts[ship_type] = counts.get(ship_type, 0) + count
        if sum(counts.values()) > 1024:
            raise argparse.ArgumentTypeError("a side may have at most 1024 ships")
    return list(counts.items())


def squad_sizes(value: str) -> tuple[int, int, tuple[int, ...]]:
    """Preserve source SavedSquad boundaries: SIDE:TYPE:SIZE[,SIZE...].

    This only partitions initially deployed ordinary ships of one type;
    deferred waves and Carrier-child ownership have their own authentic
    source lifetimes and cannot be silently repartitioned here.
    """
    if not re.fullmatch(r"[12]:[0-9]+:[0-9]+(?:,[0-9]+)*", value):
        raise argparse.ArgumentTypeError(
            "--squad-sizes requires SIDE:TYPE:SIZE[,SIZE...]"
        )
    side, kind, raw = value.split(":", 2)
    sizes = tuple(int(part) for part in raw.split(","))
    if (int(kind) >= 24 or int(kind) in (5, 8, 19) or
            len(sizes) > 1024 or
            any(not 1 <= size <= MAX_SQUAD_MEMBERS for size in sizes) or
            sum(sizes) > 1024):
        raise argparse.ArgumentTypeError(
            "source squad sizes require an ordinary ship type 0..23 and "
            "1..10 physical hulls per squad, at most 1024 total"
        )
    return int(side), int(kind), sizes


def reinforcement(value: str):
    """SECONDS:SIDE:TYPE:COUNT[:SPAWNX:SPAWNY:ENTRYX:ENTRYY].

    Optional physical route is the source AddReinforcementSquads spawn and
    MoveToPoint target, shared by local game, HiveMind and RL controllers.
    No invented path or instant transport is applied to the source ships.
    """
    parts = value.split(":")
    if len(parts) not in (4, 8):
        raise argparse.ArgumentTypeError(
            "reinforcement format is SECONDS:SIDE:TYPE:COUNT"
            "[:SPAWNX:SPAWNY:ENTRYX:ENTRYY]"
        )
    try:
        seconds = float(parts[0])
        side, kind, count = (int(part) for part in parts[1:4])
        route = [float(part) for part in parts[4:]] if len(parts) == 8 else None
    except ValueError as error:
        raise argparse.ArgumentTypeError("invalid timed reinforcement numbers") from error
    if (not math.isfinite(seconds) or seconds <= 0 or
            side not in (1, 2) or not 0 <= kind < 24 or
            not 1 <= count <= 1024 or
            route is not None and not all(math.isfinite(v) for v in route)):
        raise argparse.ArgumentTypeError(
            "reinforcement needs positive finite seconds, side 1/2, "
            "ship type 0..23, count 1..1024 and finite route coordinates"
        )
    return seconds, side, kind, count, route


def death_reinforcement(value: str) -> tuple[int, int, int, int, int]:
    """TRIGGER_SIDE:TRIGGER_TYPE:ARRIVING_SIDE:ARRIVING_TYPE:COUNT."""
    parts = value.split(":")
    if len(parts) != 5:
        raise argparse.ArgumentTypeError(
            "on-death wave format: TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE:COUNT"
        )
    try:
        trigger_side, trigger_kind, side, kind, count = map(int, parts)
    except ValueError as error:
        raise argparse.ArgumentTypeError("invalid on-death wave numbers") from error
    if (trigger_side not in (1, 2) or side not in (1, 2) or
            not 0 <= trigger_kind < 24 or not 0 <= kind < 24 or
            not 1 <= count <= 1024):
        raise argparse.ArgumentTypeError(
            "on-death wave needs sides 1/2, ship types 0..23 and count 1..1024"
        )
    return trigger_side, trigger_kind, side, kind, count


# Names are the source-authored NativeMissionCue serde values. The single
# native Level subscribes to those real events; Python never simulates cues.
CAMPAIGN_CUES = {
    "titania-minesweeper": frozenset((
        "fire_tank_spotted", "fire_tank_destroyed",
    )),
    "titania-beenoculars": frozenset((
        "upload_ten", "upload_twenty_four", "upload_fifty",
        "upload_seventy_five", "upload_ninety",
    )),
}


def cue_reinforcement(value: str) -> tuple[str, int, int, int]:
    """Native mission cue plus a previously authored deferred fleet group."""
    pieces = value.split(":")
    if len(pieces) != 4:
        raise argparse.ArgumentTypeError(
            "cue reinforcement requires CUE:SIDE:TYPE:COUNT"
        )
    cue = pieces[0]
    if cue not in set().union(*CAMPAIGN_CUES.values()):
        raise argparse.ArgumentTypeError("unknown native campaign cue")
    try:
        side, kind, count = map(int, pieces[1:])
    except ValueError as error:
        raise argparse.ArgumentTypeError("cue reinforcement needs integer side/type/count") from error
    if side not in (1, 2) or not 0 <= kind < 24 or not 1 <= count <= 1024:
        raise argparse.ArgumentTypeError("cue reinforcement needs side 1/2, type 0..23 and count 1..1024")
    return cue, side, kind, count


def cue_order(value: str) -> tuple[str, int, int]:
    """Activate all initially deployed, scripted squads of one source type."""
    pieces = value.split(":")
    if len(pieces) != 3 or pieces[0] not in set().union(*CAMPAIGN_CUES.values()):
        raise argparse.ArgumentTypeError(
            "cue command activation requires CUE:SIDE:TYPE"
        )
    try:
        side, kind = map(int, pieces[1:])
    except ValueError as error:
        raise argparse.ArgumentTypeError("cue command activation needs integer side/type") from error
    if side not in (1, 2) or not 0 <= kind < 24:
        raise argparse.ArgumentTypeError("cue command activation needs side 1/2 and type 0..23")
    return pieces[0], side, kind


def death_order(value: str) -> tuple[int, int, int, int]:
    """TRIGGER_SIDE:TRIGGER_TYPE:COMMAND_SIDE:COMMAND_TYPE."""
    parts = value.split(":")
    if len(parts) != 4:
        raise argparse.ArgumentTypeError(
            "ship-death command activation requires TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE"
        )
    try:
        source_side, source_type, side, kind = map(int, parts)
    except ValueError as error:
        raise argparse.ArgumentTypeError("ship-death command activation needs integer IDs") from error
    if (source_side not in (1, 2) or side not in (1, 2) or
            not 0 <= source_type < 24 or not 0 <= kind < 24):
        raise argparse.ArgumentTypeError("ship-death command activation needs sides 1/2 and types 0..23")
    return source_side, source_type, side, kind


# Physical mission events are emitted by the canonical CombatWorld,
# never by a parallel Python gameplay clock or inferred casualty counter.
PHYSICAL_EVENT_SOURCES = {
    "map_object_destroyed": ("map_objects", "on_map_object_destroyed"),
    "mining_asteroid_depleted": ("mining_asteroids", "on_mining_asteroid_depleted"),
}


def physical_event_wave(value: str) -> tuple[str, int, int, int, int]:
    """EVENT:SOURCE_ENTITY_ID:ARRIVING_SIDE:ARRIVING_TYPE:COUNT."""
    parts = value.split(":")
    if len(parts) != 5 or parts[0] not in PHYSICAL_EVENT_SOURCES:
        raise argparse.ArgumentTypeError(
            "physical-event wave needs "
            "map_object_destroyed|mining_asteroid_depleted:ENTITY_ID:SIDE:TYPE:COUNT"
        )
    try:
        source, side, kind, count = map(int, parts[1:])
    except ValueError as error:
        raise argparse.ArgumentTypeError("physical-event wave requires integer IDs") from error
    if source <= 0 or side not in (1, 2) or not 0 <= kind < 24 or not 1 <= count <= 1024:
        raise argparse.ArgumentTypeError("invalid native physical-event wave identity")
    return parts[0], source, side, kind, count


def physical_event_order(value: str) -> tuple[str, int, int, int]:
    """EVENT:SOURCE_ENTITY_ID:COMMAND_SIDE:COMMAND_TYPE."""
    parts = value.split(":")
    if len(parts) != 4 or parts[0] not in PHYSICAL_EVENT_SOURCES:
        raise argparse.ArgumentTypeError(
            "physical-event command needs EVENT:ENTITY_ID:SIDE:TYPE"
        )
    try:
        source, side, kind = map(int, parts[1:])
    except ValueError as error:
        raise argparse.ArgumentTypeError("physical-event command requires integer IDs") from error
    if source <= 0 or side not in (1, 2) or not 0 <= kind < 24:
        raise argparse.ArgumentTypeError("invalid native physical-event command source")
    return parts[0], source, side, kind


def physical_event_gate(scene: dict, event: str, source_id: int) -> dict:
    group, field = PHYSICAL_EVENT_SOURCES[event]
    matches = [item for item in scene.get(group, ())
               if item.get("entity_id") == source_id]
    if len(matches) != 1 or not isinstance(matches[0], dict):
        raise ValueError(
            f"{event} requires one real authored {group} source entity {source_id}"
        )
    object_state = matches[0]
    health = object_state.get("health", object_state.get("max_health"))
    if type(health) is not int or health <= 0:
        raise ValueError(f"{event} source {source_id} cannot be destroyed in this Level")
    return {field: source_id}


def deployed_source_ship(by_side, deferred_owner, source_side, source_type, event):
    """One real initial hull, never a deferred reinforcement or synthetic ID."""
    eligible = [
        ship["entity_id"] for ship in by_side[source_side]
        if ship["ship_type"] == source_type and
        ship["entity_id"] not in deferred_owner
    ]
    if not eligible:
        raise ValueError(
            f"{event} trigger side {source_side} type {source_type} "
            "has no initially deployed hull"
        )
    return eligible[0]


def ship_exit_wave(value: str) -> tuple[str, int, int, int, int, int]:
    """EXIT|WARP:SOURCE_SIDE:SOURCE_TYPE:ARRIVING_SIDE:TYPE:COUNT."""
    parts = value.split(":")
    if len(parts) != 6 or parts[0] not in ("extract", "warp"):
        raise argparse.ArgumentTypeError(
            "ship-exit reinforcement needs extract|warp:TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE:COUNT"
        )
    source_side, source_type, side, kind, count = death_reinforcement(":".join(parts[1:]))
    return parts[0], source_side, source_type, side, kind, count


def ship_exit_order(value: str) -> tuple[str, int, int, int, int]:
    """EXIT|WARP:SOURCE_SIDE:SOURCE_TYPE:COMMAND_SIDE:COMMAND_TYPE."""
    parts = value.split(":")
    if len(parts) != 5 or parts[0] not in ("extract", "warp"):
        raise argparse.ArgumentTypeError(
            "ship-exit command needs extract|warp:TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE"
        )
    source_side, source_type, side, kind = death_order(":".join(parts[1:]))
    return parts[0], source_side, source_type, side, kind


def deployed_exit_source(by_side, deferred_owner, exit_kind, trigger_side,
                         trigger_type, objective, objective_side):
    if exit_kind == "extract" and (
        objective not in ("extraction", "escort") or trigger_side != objective_side
    ):
        raise ValueError("ship extraction cue must name the actual objective's escaping faction")
    if exit_kind == "warp" and not any(
        ship["ship_type"] == 20 and ship["entity_id"] not in deferred_owner
        for ship in by_side[trigger_side]
    ):
        raise ValueError("ship WarpGate exit cue requires a deployed same-side source WarpGate")
    living = [
        ship for ship in by_side[trigger_side]
        if ship["ship_type"] == trigger_type and
        ship["entity_id"] not in deferred_owner and ship["base_speed"] > 0
    ]
    if not living:
        raise ValueError("ship-exit trigger needs an initially deployed mobile source ship")
    return living[0]["entity_id"]


def load_json(path: Path) -> dict:
    content = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(content, dict):
        raise ValueError(f"expected a JSON object: {path}")
    return content


def placements(bounds: dict, anchor: list[float], side: int,
               count: int, spacing: float) -> list[list[float]]:
    """Spread distinct initial hulls around the authored side's own home.

    Every grid cell is on that side of the map with a clear central buffer.
    Dense maps fail preflight instead of stacking colliders on spawn.
    """
    low, high = bounds["min"], bounds["max"]
    mid = (low[0] + high[0]) / 2
    margin = spacing * 0.6
    xs = []
    n = 0
    while low[0] + margin + n * spacing <= high[0] - margin:
        x = low[0] + margin + n * spacing
        if (side == 1 and x <= mid - spacing) or (
                side == 2 and x >= mid + spacing):
            xs.append(x)
        n += 1
    ys = []
    n = 0
    while low[1] + margin + n * spacing <= high[1] - margin:
        ys.append(low[1] + margin + n * spacing)
        n += 1
    candidates = [(x, y) for x in xs for y in ys]
    candidates.sort(key=lambda point: (
        (point[0] - anchor[0]) ** 2 + (point[1] - anchor[1]) ** 2,
        abs(point[1] - anchor[1]), point[0], point[1],
    ))
    if count > len(candidates):
        raise ValueError(
            f"fleet side {side} has {count} ships but this map fits at most "
            f"{len(candidates)} at spacing {spacing:g}; choose fewer ships "
            "or a larger authored native map"
        )
    return [[round(x, 4), round(y, 4)] for x, y in candidates[:count]]


def static_box(value: str) -> dict:
    """One authentic StaticObstacle prefab with a physical source transform.

    Units are world coordinates and multipliers of the imported prefab's
    collider dimensions. Final ship contacts and physics are always checked
    by the native scene installer, not a Python collision approximation.
    """
    parts = value.split(":")
    if len(parts) not in (5, 6) or not parts[0].strip():
        raise argparse.ArgumentTypeError(
            "static box requires PREFAB:X:Y:SCALE_X:SCALE_Y[:DEGREES]"
        )
    try:
        x, y, sx, sy = map(float, parts[1:5])
        rotation = float(parts[5]) if len(parts) == 6 else 0.0
    except ValueError as error:
        raise argparse.ArgumentTypeError("static box coordinates and scale must be numbers") from error
    if (not all(map(math.isfinite, (x, y, sx, sy, rotation))) or
            not 1e-4 <= abs(sx) <= 4096 or
            not 1e-4 <= abs(sy) <= 4096):
        raise argparse.ArgumentTypeError("static box coordinates must be finite and scale nonzero")
    return {
        "prefab_name": parts[0].strip(),
        "position": [x, y],
        "rotation_degrees": rotation,
        "local_scale": [sx, sy],
    }


def static_circle(value: str) -> dict:
    """Author an exact native circular static collider without Unity."""
    parts = value.split(":")
    if len(parts) not in (4, 7):
        raise argparse.ArgumentTypeError(
            "static circle requires X:Y:RADIUS:LAYER[:OFFSET_X:OFFSET_Y:DEGREES]"
        )
    try:
        x, y, radius = map(float, parts[:3])
        layer = int(parts[3])
        ox, oy, rotation = (map(float, parts[4:]) if len(parts) == 7 else (0.0, 0.0, 0.0))
    except ValueError as error:
        raise argparse.ArgumentTypeError("static circle values must be numeric") from error
    if (not all(map(math.isfinite, (x, y, radius, ox, oy, rotation))) or
            radius <= 0 or not 0 <= layer < 32):
        raise argparse.ArgumentTypeError("static circle needs finite geometry, positive radius and layer 0..31")
    return {"position": [x, y], "rotation_degrees": rotation,
            "layer": layer, "local_offset": [ox, oy], "radius": radius}


def lethal_static_circle(value: str) -> dict:
    return {**static_circle(value), "kills_ships_on_contact": True}


def mining_placement(value: str) -> tuple[int, float, float]:
    """Use an actual scene-authored mining asteroid as the physical source."""
    parts = value.split(":")
    if len(parts) != 3:
        raise argparse.ArgumentTypeError(
            "ore placement requires original_source_asteroid_id:X:Y"
        )
    try:
        original_id = int(parts[0])
        x, y = map(float, parts[1:])
    except ValueError as error:
        raise argparse.ArgumentTypeError("ore source identity and coordinates are invalid") from error
    if original_id <= 0 or not all(map(math.isfinite, (x, y))):
        raise argparse.ArgumentTypeError("ore source ID must be positive and position finite")
    return original_id, x, y


def lethal_static_box(value: str) -> dict:
    """Source RL StaticObstacle.KillsShipsOnContact in real CombatWorld."""
    return {**static_box(value), "kills_ships_on_contact": True}


def static_polygon(value: str) -> dict:
    """One source 208-vertex concave polygon at a scaled world transform."""
    source = static_box("Polygon Obstacle:" + value)
    source.pop("prefab_name")
    return source


def lethal_static_polygon(value: str) -> dict:
    """Use the source polygon body with KillsShipsOnContact enabled."""
    return {**static_polygon(value), "kills_ships_on_contact": True}


def resize_empty_arena(scene: dict, map_size: float) -> None:
    """Native equivalent of the Unity RL MapSize/MapBorder transformation.

    One source-sized arena becomes both the playable and neural-training
    physical scene. The four trigger colliders retain the actual Unity
    24-unit thickness and 48-unit overhang; no scale is inferred at runtime.
    """
    bounds = scene["bounds"]
    minimum, maximum = bounds["min"], bounds["max"]
    center_x = (minimum[0] + maximum[0]) * 0.5
    center_y = (minimum[1] + maximum[1]) * 0.5
    half = map_size * 0.5
    scene["bounds"] = {
        "min": [center_x - half, center_y - half],
        "max": [center_x + half, center_y + half],
    }
    # Game-only authoring retains its left/right faction arrangement.
    # This is the existing native game's map-local orientation, not a
    # second training-only variant of CombatWorld.
    scene["starting_positions"] = [
        [center_x - map_size * 0.25, center_y],
        [center_x + map_size * 0.25, center_y],
    ]
    border_center = half + 12.0
    half_long = (map_size + 48.0) * 0.5
    borders = [
        ("Top Border", (center_x, center_y + border_center), (half_long, 12.0)),
        ("Bottom Border Variant", (center_x, center_y - border_center), (half_long, 12.0)),
        ("Left Border Variant", (center_x - border_center, center_y), (12.0, half_long)),
        ("Right Border Variant", (center_x + border_center, center_y), (12.0, half_long)),
    ]
    existing = {
        item["entity_id"] for item in scene.get("ships", [])
    } | {
        item["entity_id"] for group in ("mining_asteroids", "map_objects")
        for item in scene.get(group, [])
    }
    if existing and max(existing) > (1 << 63) - 6:
        raise ValueError("native arena has no free runtime IDs for physical borders")
    next_id = max(existing, default=0) + 1
    scene["layout"] = {"add_map_borders": []}
    for index, (prefab, position, (half_x, half_y)) in enumerate(borders):
        # Exact BoxCollider corners in obstacle-local space. This uses
        # NativeSceneBuilder's existing live-box collider path, so all
        # contacts (projectiles, Barges, drifting asteroids and navigation)
        # go through the one authoritative CombatWorld.
        scene["layout"]["add_map_borders"].append({
            "entity_id": next_id + index,
            "prefab_name": prefab,
            "position": list(position),
            "rotation_degrees": 0.0,
            "local_corners": [
                [-half_x, -half_y], [half_x, -half_y],
                [half_x, half_y], [-half_x, half_y],
            ],
        })



def native_scripted_queue_repeats(orders: list[dict],
                                  level: dict) -> bool:
    """Keep objective completion one-shot; repeat persistent game tactics."""
    if not orders or orders[0]["kind"] == "hold":
        return False
    if orders[-1]["kind"] == "bombard_map_object":
        return False
    exit_zone = level.get("extraction")
    if (isinstance(exit_zone, dict) and len(orders) == 1 and
            orders[0]["kind"] == "move_to_point" and
            orders[0].get("destination") == exit_zone.get("center")):
        # One physical arrival at the exit ends an extraction/escort;
        # unlike patrol or pursuit, repeating this command is not useful.
        return False
    return True


def native_demolition_orders(scene: dict, members: list[dict],
                             target: dict, attacking_side: int) -> list[dict] | None:
    """Author the original MoveToPoint + physical MapObject point-fire orders."""
    armed = [ship for ship in members
             if ship.get("base_speed", 0) > 0 and ship.get("turrets")]
    if not armed:
        return None
    target_pos = target.get("position")
    if (not isinstance(target_pos, list) or len(target_pos) != 2 or
            any(type(v) not in (int, float) or not math.isfinite(v)
                for v in target_pos)):
        raise ValueError("native demolition needs the physical MapObject position")
    ranges = [
        mount["range_collider"]["radius"]
        for ship in armed for mount in ship["turrets"]
        if isinstance(mount.get("range_collider"), dict) and
        mount["range_collider"].get("enabled", True) and
        isinstance(mount["range_collider"].get("radius"), (int, float)) and
        math.isfinite(mount["range_collider"]["radius"]) and
        mount["range_collider"]["radius"] > 0
    ]
    if not ranges:
        return None
    origin = [sum(ship["position"][axis] for ship in armed) / len(armed)
              for axis in range(2)]
    direction = [origin[axis] - target_pos[axis] for axis in range(2)]
    length = math.hypot(*direction)
    if length < 0.001:
        direction, length = [1.0 if attacking_side == 1 else -1.0, 0.0], 1.0
    standoff = min(35.0, max(16.0, min(ranges) * 0.55))
    low, high = scene["bounds"]["min"], scene["bounds"]["max"]
    destination = [
        max(low[axis] + 6, min(high[axis] - 6,
            target_pos[axis] + direction[axis] / length * standoff))
        for axis in range(2)
    ]
    return [
        {"kind": "move_to_point", "destination": destination},
        {"kind": "bombard_map_object", "target_map_object_id": target["entity_id"]},
    ]


def native_scripted_squad_orders(scene: dict, members: list[dict],
                                 squad_index: int, ai_tactics: str,
                                 has_beehive: bool,
                                 level: dict | None = None) -> list[dict]:
    """Select existing native gameplay commands for an untrained AI squad.

    This is authoring only: actual target selection, movement, weapons,
    mining, healing, scouting and command lifetimes remain in the same
    Level/CombatWorld that the player and policy-controlled ships use.
    Used by both ordinary games and mixed-fleet policy games.
    """
    if not members:
        raise ValueError("scripted native squad requires physical ships")
    example = members[0]
    special = example.get("special") or {}
    if example["base_speed"] == 0:
        return [{"kind": "hold"}]
    mission = level or {}
    exit_zone = mission.get("extraction")
    escort = mission.get("escort")
    if (isinstance(escort, dict) and
            escort.get("escorting_side") == example["side"]):
        convoy = next(
            (squad for squad in scene["squads"]
             if squad["side"] == example["side"] and
             escort.get("escorted_ship_id") in squad["members"]),
            None,
        )
        if convoy is None:
            raise ValueError("native escort objective lacks a physical convoy squad")
        if any(ship["entity_id"] == escort["escorted_ship_id"]
               for ship in members):
            # The real extraction trigger decides delivery; author only
            # the source MoveToPoint command to the physical exit.
            if (not isinstance(exit_zone, dict) or
                    exit_zone.get("player_side") != example["side"] or
                    not isinstance(exit_zone.get("center"), list) or
                    len(exit_zone["center"]) != 2 or
                    any(type(v) not in (int, float) or not math.isfinite(v)
                        for v in exit_zone["center"])):
                raise ValueError("original escort command needs a physical exit for its faction")
            return [{"kind": "move_to_point",
                     "destination": copy.deepcopy(exit_zone["center"])}]
        mining = (example["ship_type"] in (4, 9) and
                  scene.get("activate_mining") and scene.get("mining_asteroids"))
        if (example["ship_type"] not in (0, 5, 10, 17, 18, 19, 22) and
                not mining and example.get("turrets")
                and example["base_speed"] > 0):
            # The same source Guard command as standalone AI convoy
            # missions: follow the real squad, use real turrets.
            return [{"kind": "guard",
                     "friendly_squad_item_id": convoy["item_id"]}]
    survival = mission.get("survival")
    if (isinstance(survival, dict) and
            survival.get("defending_side") == example["side"]):
        protected_squad = next(
            (squad for squad in scene["squads"]
             if squad["side"] == example["side"] and
             survival.get("protected_ship_id") in squad["members"]),
            None,
        )
        if protected_squad is None:
            raise ValueError("native survival has no real protected squad")
        if any(ship["entity_id"] == survival["protected_ship_id"]
               for ship in members):
            # The protected physical hull must not leave its defended zone.
            return [{"kind": "hold"}]
        # The original ordinary Guard follows the actual protected squad.
        # Specialist bombing, mining, scouting and Carrier/Queen lifecycles
        # remain under their own real gameplay commands.
        mining_specialist = (
            example["ship_type"] in (4, 9) and
            scene.get("activate_mining") and scene.get("mining_asteroids")
        )
        if (example["ship_type"] not in (0, 5, 10, 17, 18, 19, 22)
                and not mining_specialist and example.get("turrets")
                and example["base_speed"] > 0):
            return [{"kind": "guard",
                     "friendly_squad_item_id": protected_squad["item_id"]}]
    demolition = mission.get("demolition")
    if (isinstance(demolition, dict) and
            demolition.get("attacking_side") == example["side"]):
        target = next(
            (obj for obj in scene.get("map_objects", [])
             if obj["entity_id"] == demolition.get("target_map_object_id")),
            None,
        )
        if target is None:
            raise ValueError("native demolition target is not a physical MapObject")
        bombard = native_demolition_orders(scene, members, target, example["side"])
        if bombard:
            return bombard
    target_ship = mission.get("target_ship")
    if (isinstance(target_ship, dict) and
            target_ship.get("attacking_side") == example["side"] and
            any(ship.get("base_speed", 0) > 0 and ship.get("turrets")
                for ship in members)):
        target_squad = next(
            (squad for squad in scene["squads"]
             if squad["side"] != example["side"] and
             target_ship.get("target_ship_id") in squad["members"]),
            None,
        )
        if target_squad is None:
            raise ValueError("named-target mission lacks its physical opposing squad")
        return [{"kind": "target_enemy",
                 "enemy_squad_item_id": target_squad["item_id"]}]
    if (isinstance(exit_zone, dict) and
            exit_zone.get("player_side") == example["side"] and
            not any(mission.get(key) for key in
                    ("escort", "survival", "demolition", "target_ship"))):
        center = exit_zone.get("center")
        if (not isinstance(center, list) or len(center) != 2 or
                any(type(v) not in (int, float) or not math.isfinite(v)
                    for v in center)):
            raise ValueError("native extraction needs a physical exit destination")
        return [{"kind": "move_to_point", "destination": copy.deepcopy(center)}]
    if example["ship_type"] == 18 and special.get("kind") == "scout":
        sights = [ship["sight"]["source_sight"] for ship in members]
        if any(not isinstance(value, (int, float)) or
               not math.isfinite(value) or value < 0 for value in sights):
            raise ValueError("scouting AI requires authored finite member sight ranges")
        return [{"kind": "scouting", "max_sight": max(sights),
                 "human_side": scene["human_side"]}]
    if example["ship_type"] in (5, 17):
        # Carrier rearm and Queen spawn are already autonomous physical
        # lifecycles; a generic attack order would move the platform.
        return [{"kind": "hold"}]
    if (example["ship_type"] in (4, 9) and
            scene.get("activate_mining") and scene.get("mining_asteroids")):
        return [{"kind": "mining_nearest"}]
    if example.get("turrets") or example.get("special_weapon"):
        if example.get("special_weapon") and example["ship_type"] == 0:
            combat_order = "charge_nearest"
        elif example.get("special_weapon") and example["ship_type"] in (10, 19, 22):
            combat_order = "bombing_nearest"
        else:
            tactics = {
                "aggressive": "aggressive_nearest",
                "circle": "circle_nearest",
                "right-swipe": "right_swipe_nearest",
                "left-swipe": "left_swipe_nearest",
                "in-and-out": "in_and_out_nearest",
            }
            if ai_tactics == "mixed":
                combat_order = tuple(tactics.values())[squad_index % len(tactics)]
            else:
                combat_order = tactics[ai_tactics]
        orders = []
        if example["ship_type"] != 2 and has_beehive:
            orders.append({"kind": "heal_available"})
        orders.append({"kind": combat_order})
        return orders
    if (isinstance(exit_zone, dict) and
            exit_zone.get("player_side") == example["side"] and
            isinstance(exit_zone.get("center"), list) and
            len(exit_zone["center"]) == 2 and
            all(type(v) in (int, float) and math.isfinite(v)
                for v in exit_zone["center"])):
        # Noncombatants evacuate through the real source exit when one
        # exists, instead of blindly navigating toward the enemy home.
        return [{"kind": "move_to_point",
                 "destination": copy.deepcopy(exit_zone["center"])}]
    homes = scene.get("starting_positions")
    if (not isinstance(homes, list) or len(homes) != 2 or
            not isinstance(homes[2 - example["side"]], list)):
        raise ValueError("source mobile support requires an authored home or exit destination")
    return [{"kind": "move_to_point",
             "destination": copy.deepcopy(homes[2 - example["side"]])}]


def author(args) -> tuple[dict, dict, dict]:
    scene = load_json(args.source_scene)
    # Keep one immutable source resource archetype lookup before empty-map
    # removes the playable copies. These are real collider/health imports,
    # not generated resource shapes or training-only approximations.
    source_mining = {
        row["entity_id"]: copy.deepcopy(row)
        for row in scene.get("mining_asteroids", [])
    }
    if len(source_mining) != len(scene.get("mining_asteroids", [])):
        raise ValueError("original scene contains duplicate mining asteroid identities")
    source_map_objects = {
        row["entity_id"]: copy.deepcopy(row)
        for row in scene.get("map_objects", [])
    }
    if len(source_map_objects) != len(scene.get("map_objects", [])):
        raise ValueError("original scene contains duplicate MapObject identities")
    source_linked_statics = {
        row["entity_id"]: (key, copy.deepcopy(row))
        for key in ("add_static_boxes", "add_static_polygons", "add_static_circles")
        for row in scene.get("layout", {}).get(key, [])
    }
    run = load_json(args.source_run)
    if (scene.get("native_game_schema") != 1 or
            scene.get("policy_episode") is not None or
            any(ship.get("policy") is not None for ship in scene.get("ships", []))):
        raise ValueError("archetype source must be a game-only native_game_schema 1 scene")
    if (scene.get("bee_side") != 1 or scene.get("human_side") != 2 or
            scene.get("activate_hivemind") or
            not isinstance(scene.get("starting_positions"), list)):
        raise ValueError("authoring requires a native game scene with sides 1/2 and home positions")
    if ("native_stage" not in run or len(run.get("levels", [])) != 1 or
            run.get("model_manifest") or run.get("hivemind") or
            not isinstance(run.get("fragment_spawn"), dict)):
        raise ValueError("the run template must contain native game-only stage assets")
    if args.arena_size is not None:
        # Imported obstacles and resource positions cannot be rescaled from
        # a scalar map size. A deliberate empty layout can use the exact
        # source MapBorder geometry without guessing those positions.
        if not args.empty_map:
            raise ValueError("--arena-size requires --empty-map (no authored resources to relocate)")
        # Native NavigationGrid.Scale=4 and the one-million-cell safety
        # limit cap a square physical arena at 4000 world units.
        if (not math.isfinite(args.arena_size) or
                not 64 <= args.arena_size <= 4000 or
                args.arena_size % 4 != 0):
            raise ValueError("--arena-size must be a finite 4-unit step from 64 to 4000")
        original_bounds = scene.get("bounds")
        if (not isinstance(original_bounds, dict) or
                not isinstance(original_bounds.get("min"), list) or
                not isinstance(original_bounds.get("max"), list) or
                any(len(original_bounds[key]) != 2 for key in ("min", "max")) or
                any(not isinstance(v, (int, float)) or not math.isfinite(v)
                    for key in ("min", "max") for v in original_bounds[key]) or
                any(original_bounds["min"][i] >= original_bounds["max"][i]
                    for i in (0, 1))):
            raise ValueError("resized native arena requires finite original Level bounds")
    if args.empty_map:
        scene["mining_asteroids"] = []
        scene["map_objects"] = []
        scene["layout"] = {}
        scene["activate_mining"] = False
    if args.arena_size is not None:
        resize_empty_arena(scene, args.arena_size)
    if args.arena_size is not None:
        # Source RL's nonlethal border mode uses an exact whole-hull guard,
        # while its lethal contact mode deliberately disables confinement.
        # Game and learner consume the same authored rule and CombatWorld.
        scene["constrain_map_borders"] = not args.lethal_borders
    if args.lethal_borders:
        scene["lethal_map_borders"] = True
    # Stage collision layers and asteroid prefab lists are immutable authored
    # assets, but the skirmish run template uses a smaller arena than the
    # Queen fleet source. A new battle must derive BOTH native fragment
    # movement bounds and half-widths from the actual selected scene. This
    # keeps asteroid respawns inside the same map in playable and PPO runs.
    bounds = scene.get("bounds")
    try:
        low, high = bounds["min"], bounds["max"]
        extents = [(float(high[i]) - float(low[i])) / 2 for i in (0, 1)]
    except (KeyError, TypeError, ValueError, IndexError) as error:
        raise ValueError("source native map bounds must have finite min/max coordinates") from error
    if any(not math.isfinite(v) or v <= 0 for v in extents) or any(
            not math.isfinite(float(v)) for point in (low, high) for v in point):
        raise ValueError("source native map bounds must be finite and nonempty")
    run["fragment_spawn"]["map_bounds"] = copy.deepcopy(bounds)
    run["fragment_spawn"]["half_map_extents"] = extents
    if set(scene.get("layout", {})) - {
        "add_static_boxes", "add_static_polygons", "add_static_circles", "add_map_borders",
        "add_fire_tanks",
    }:
        raise ValueError("source layout contains squad-relative changes that cannot be safely cloned")
    if not math.isfinite(args.spacing) or args.spacing < 12:
        raise ValueError("spacing must be a finite world distance of at least 12")
    name = args.title.strip()
    if not 1 <= len(name) <= 80:
        raise ValueError("battle title must contain 1..80 non-whitespace characters")
    if ((not args.no_game_timeout and not 1 <= args.minutes <= 60) or
            not 0 <= args.seed < 1 << 64):
        raise ValueError("minutes must be 1..60 unless the source game timeout is unbounded, and seed must fit an unsigned 64-bit integer")
    slug = re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")
    if not slug:
        raise ValueError("battle title must contain a letter or digit")
    dt = scene["fixed_dt_seconds"]
    if not isinstance(dt, (float, int)) or not math.isfinite(dt) or dt <= 0:
        raise ValueError("invalid authored native fixed time step")
    # Unity's default Stage timeout is int.MaxValue seconds, accumulated
    # by a float timer that loses sub-minute precision after about 194 days.
    # Preserve it as an effectively open-ended native Level budget.
    rounds = ((1 << 64) - 1 if args.no_game_timeout else
              math.ceil(args.minutes * 60 / dt))
    if args.no_game_timeout and (args.trainable or
            scene.get("policy_episode") is not None or
            any(ship.get("policy") is not None for ship in scene.get("ships", []))):
        raise ValueError("Unity's long default Stage timeout is only valid for non-policy gameplay")
    if args.objective_side is not None and args.objective_side not in (1, 2):
        raise ValueError("objective owner must be side 1 or 2")
    if not 1 <= rounds < 1 << 64:
        raise ValueError("battle duration cannot be represented as native fixed ticks")

    # Blueprints always come from full, explicit native ship definitions.
    # Additional source scenes can extend the available classes without
    # injecting their terrain, command owners, or live physics into this map.
    # The primary scene remains authoritative for any shared class, so
    # authoring an unrelated class cannot silently alter existing combat.
    blueprints: dict[tuple[int, int], dict] = {}
    carrier_blueprints: dict[int, tuple[dict, list, int]] = {}

    def register_archetypes(source: dict) -> None:
        # Ordinary existing source FleetShips are preferred. A reserve
        # template is already a fully validated standalone physical hull;
        # when an author explicitly requests it in an initial fleet, it
        # becomes a newly allocated persistent FleetShip, not an invisible
        # or free temporary entity.
        for source_ship in source.get("ships", []):
            key = (source_ship["side"], source_ship["ship_type"])
            blueprints.setdefault(key, source_ship)
        for reserve in source.get("fleet_templates", []):
            key = (reserve["side"], reserve["ship_type"])
            if key not in blueprints:
                source_ship = copy.deepcopy(reserve)
                source_ship["persistent_fleet"] = carrier_parent_id(reserve) is None
                blueprints[key] = source_ship
        for inert, ships in ((False, source.get("ships", ())),
                             (True, source.get("fleet_templates", ()))):
            for parent in ships:
                if (parent["ship_type"] != 5 or
                        parent["side"] in carrier_blueprints or
                        not inert and not parent.get("persistent_fleet") or
                        parent["health"] != parent["max_health"] or
                        parent.get("mined_cargo", 0)):
                    continue
                groups = source_carrier_groups(source, parent, inert=inert)
                if groups is not None:
                    source_squads = source.get(
                        "fleet_template_squads" if inert else "squads", ()
                    )
                    owner = next((squad for squad in source_squads
                                  if parent["entity_id"] in squad_members(squad)), None)
                    if owner is not None:
                        carrier_blueprints[parent["side"]] = (
                            parent, groups, owner.get("shooting_strategy_id", 1),
                        )

    register_archetypes(scene)
    source_archetypes = getattr(args, "archetype_scenes", ())
    for path in source_archetypes:
        supplemental = load_json(path)
        if (supplemental.get("native_game_schema") != 1 or
                supplemental.get("bee_side") != 1 or
                supplemental.get("human_side") != 2 or
                supplemental.get("policy_episode") is not None or
                any(ship.get("policy") is not None
                    for ship in [*supplemental.get("ships", []),
                                 *supplemental.get("fleet_templates", [])])):
            raise ValueError(
                f"supplemental ship source must be a non-policy sides-1/2 "
                f"native game scene: {path}"
            )
        register_archetypes(supplemental)

    requested = {1: list(args.bees), 2: list(args.humans)}
    authored_positions = getattr(args, "authored_ship_positions", {})
    carrier_offsets: dict[int, dict[int, list[list[float]]]] = {}
    carrier_group_sizes: dict[int, dict[int, list[int]]] = {}
    carrier_shooting_strategies: dict[int, int] = {}
    for side, units in requested.items():
        carrier_count = next((count for kind, count in units if kind == 5), 0)
        if not carrier_count:
            continue
        family = carrier_blueprints.get(side)
        if family is None:
            raise ValueError(
                f"side {side} Carrier requires a complete source-authored Drone/Striker deck"
            )
        root, groups, shooting_strategy = family
        offsets: dict[int, list[list[float]]] = {}
        for _, children in groups:
            for child in children:
                kind = child["ship_type"]
                offsets.setdefault(kind, []).append([
                    child["position"][axis] - root["position"][axis]
                    for axis in range(2)
                ])
        carrier_offsets[side] = offsets
        carrier_group_sizes[side] = {
            kind: [len(children) for _, children in groups
                   if children and children[0]["ship_type"] == kind]
            for kind in (8, 19)
        }
        carrier_shooting_strategies[side] = shooting_strategy
        explicit = dict(units)
        for kind in (8, 19):
            capacity = len(offsets.get(kind, ())) * carrier_count
            count = explicit.get(kind, capacity)
            if count > capacity:
                raise ValueError(
                    f"side {side} requests {count} type-{kind} Carrier children, "
                    f"but its {carrier_count} authored decks hold {capacity}"
                )
            if kind not in explicit and capacity:
                units.append((kind, capacity))
        if sum(count for _, count in units) > 1024:
            raise ValueError(f"side {side} Carrier decks exceed the 1024-ship battle limit")

        # Original campaign exports author persistent FleetShips before the
        # LevelConstructor creates free Carrier children. Reconstruct those
        # child poses from the matching source deck when the export supplies
        # only the persistent fleet positions.
        if side in authored_positions:
            grouped = authored_positions[side]
            parents = grouped.get(5, [])
            if len(parents) != carrier_count:
                raise ValueError("authored Carrier positions do not match its requested fleet")
            for kind in (8, 19):
                count = dict(units).get(kind, 0)
                if count and kind not in grouped:
                    deck = offsets.get(kind, ())
                    grouped[kind] = [
                        [parents[index % carrier_count][axis] +
                         deck[index // carrier_count][axis] for axis in range(2)]
                        for index in range(count)
                    ]
    requested_counts = {
        (side, kind): count for side, units in requested.items()
        for kind, count in units
    }
    cue_waves = getattr(args, "cue_reinforcements", ())
    dialogue = getattr(args, "campaign_dialogue", None)
    cue_commands = getattr(args, "cue_commands", ())
    death_commands = getattr(args, "death_commands", ())
    damage_commands = getattr(args, "damage_commands", ())
    physical_waves = getattr(args, "physical_reinforcements", ())
    physical_commands = getattr(args, "physical_commands", ())
    exit_waves = getattr(args, "exit_reinforcements", ())
    exit_commands = getattr(args, "exit_commands", ())
    for event, source_id, *_ in [*physical_waves, *physical_commands]:
        physical_event_gate(scene, event, source_id)
    if (cue_waves or cue_commands) and dialogue is None:
        raise ValueError("campaign cue triggers need an authored dialogue")
    if (any(cue not in CAMPAIGN_CUES.get(dialogue, ())
            for cue, _, _, _ in cue_waves) or
            any(cue not in CAMPAIGN_CUES.get(dialogue, ())
                for cue, _, _ in cue_commands)):
        raise ValueError("script or reinforcement cue does not belong to the authored campaign dialogue")
    activation_targets = (
        [(side, kind) for _, side, kind in cue_commands] +
        [(side, kind) for _, _, side, kind in death_commands] +
        [(side, kind) for _, _, side, kind in damage_commands] +
        [(side, kind) for _, _, side, kind in physical_commands] +
        [(side, kind) for _, _, _, side, kind in exit_commands]
    )
    if len(set(activation_targets)) != len(activation_targets):
        raise ValueError("one scripted fleet type cannot have multiple conflicting start conditions")
    waves = [
        (when, side, kind, count, None, route)
        for when, side, kind, count, route in args.reinforcements
    ] + [
        (None, side, kind, count, ("death", trigger_side, trigger_kind), None)
        for trigger_side, trigger_kind, side, kind, count
        in args.death_reinforcements
    ] + [
        (None, side, kind, count, ("damage", trigger_side, trigger_kind), None)
        for trigger_side, trigger_kind, side, kind, count
        in args.damage_reinforcements
    ] + [
        (None, side, kind, count, ("cue", cue), None)
        for cue, side, kind, count in cue_waves
    ] + [
        (None, side, kind, count, ("physical", event, source_id), None)
        for event, source_id, side, kind, count in physical_waves
    ] + [
        (None, side, kind, count,
         ("exit", exit_kind, source_side, source_type), None)
        for exit_kind, source_side, source_type, side, kind, count in exit_waves
    ]
    deferred_counts: dict[tuple[int, int], int] = {}
    prior_time = 0.0
    for when, side, kind, count, trigger, route in waves:
        key = (side, kind)
        if when is not None:
            if when < prior_time or when >= args.minutes * 60:
                raise ValueError(
                    "reinforcements must have nondecreasing times strictly before battle end"
                )
            prior_time = when
        if kind in (8, 19):
            raise ValueError(
                "free Carrier children deploy with their parent; "
                "defer the owning Carrier instead"
            )
        deferred_counts[key] = deferred_counts.get(key, 0) + count
        if deferred_counts[key] > requested_counts.get(key, 0):
            raise ValueError(
                f"reinforcement ships for side {side} type {kind} exceed "
                "that faction's authored total"
            )
    squad_sizes_by_type = {}
    for side, kind, sizes in getattr(args, "squad_sizes", []):
        key = (side, kind)
        initial = requested_counts.get(key, 0) - deferred_counts.get(key, 0)
        if key in squad_sizes_by_type or not initial or sum(sizes) != initial:
            raise ValueError(
                f"--squad-sizes {side}:{kind} must specify exactly the "
                "initially deployed hulls of one unique authored type"
            )
        squad_sizes_by_type[key] = sizes
    initially_active_sides = [
        side for side in (1, 2)
        if sum(count - deferred_counts.get((side, kind), 0)
               for kind, count in requested[side] if kind not in (8, 19)) > 0
    ]
    if (not initially_active_sides or
            (len(initially_active_sides) != 2 and
             not getattr(args, "allow_campaign_empty_side", False))):
        raise ValueError(
            "both factions need an initially deployed squad; "
            "one-sided scenes are reserved for source-authored campaign stages"
        )
    if any(
        sum(count - deferred_counts.get((side, kind), 0)
            for kind, count in requested[side] if kind not in (8, 19)) == 0
        for side in (1, 2) if side not in initially_active_sides
    ) and not getattr(args, "allow_campaign_empty_side", False):
        raise ValueError(
            "both factions need an initially deployed squad; "
            "do not defer an entire faction into reinforcement waves"
        )
    # The original Challenge saves each enemy hull's exact world pose.
    # Authoring with generic grid placement first can reject real source
    # Queens, Beehives or 90-ship stages even though their actual authored
    # locations are valid. This internal caller-supplied placement contract
    # uses the SAME physical hull constructor and collision geometry.
    # No public flag can bypass the normal safe-placement UI/CLI checks.
    if authored_positions:
        if (not isinstance(authored_positions, dict) or
                any(type(side) is not int or side not in (1, 2)
                    for side in authored_positions)):
            raise ValueError("source positions require one or both canonical faction IDs")
        for side, grouped in authored_positions.items():
            expected = dict(requested[side])
            if not isinstance(grouped, dict) or set(grouped) != set(expected):
                raise ValueError("source positions must cover every exact authored ship class")
            for kind, count in expected.items():
                positions = grouped[kind]
                if not isinstance(positions, list) or len(positions) != count:
                    raise ValueError("authored source ship counts differ from fleet contract")
                for point in positions:
                    if (not isinstance(point, list) or len(point) != 2 or
                            any(type(v) not in (int, float) or
                                not math.isfinite(v) or
                                not scene["bounds"]["min"][axis] <= v <=
                                    scene["bounds"]["max"][axis]
                                for axis, v in enumerate(point))):
                        raise ValueError("source ship position is outside the authenticated map")
            if any(wave[1] == side for wave in waves):
                raise ValueError("deferred ships cannot use immediate source deployment positions")

    for side, units in requested.items():
        missing = [ship_type for ship_type, _ in units
                   if (side, ship_type) not in blueprints]
        if missing:
            available = sorted(kind for s, kind in blueprints if s == side)
            raise ValueError(
                f"no authoritative archetype on side {side} for {missing}; "
                f"available native ship types: {available}"
            )
        if side not in authored_positions and any(
                blueprints[(side, ship_type)]["height"] > args.spacing * 0.8
                for ship_type, _ in units):
            raise ValueError(
                f"side {side} includes a large authored hull that needs wider "
                "initial placement spacing or a larger native map"
            )
        if any(ship_type in (8, 19) for ship_type, _ in units) and (
                not any(ship_type == 5 for ship_type, _ in units)):
            raise ValueError(
                f"side {side} needs an authored Carrier (type 5) for Drone/Striker children"
            )

    controlled = {
        "bees": {1}, "humans": {2}, "both": {1, 2}, "none": set(),
    }[args.control]
    host = args.host_side
    hive_run = getattr(args, "hivemind_run", None)
    hive = None
    hive_opponent = getattr(args, "hivemind_opponent_id", None)
    # The original Fish Tank has NO local commander. Both factions use
    # different real server opponent identities in ONE HiveMind Game, not
    # competing local scripted-AI controllers or an external simulator.
    hive_second = getattr(args, "hivemind_second_opponent_id", None)
    hive_delay = getattr(args, "hivemind_initial_delay_seconds", None)
    if hive_run is not None:
        # Only import an existing source-command connection, never synthesize
        # credentials, an opponent identity or a second command service.
        hive = load_json(hive_run).get("hivemind")
        fields = {
            "endpoint", "user_id", "version", "auth_ticket_env",
            "allow_insecure_loopback", "reconnect_game_id",
            "issue_source_commands", "shutdown_flush_seconds",
        }
        if (not isinstance(hive, dict) or set(hive) - fields or
                not isinstance(hive.get("endpoint"), str) or
                not hive["endpoint"] or
                type(hive.get("user_id")) is not int or
                not 0 < hive["user_id"] < 1 << 64 or
                type(hive.get("version")) not in (int, float) or
                not math.isfinite(hive["version"]) or
                not 0 < hive["version"] <= 3.4e38 or
                (hive.get("auth_ticket_env") is not None and
                 (not isinstance(hive["auth_ticket_env"], str) or
                  re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]{0,127}",
                               hive["auth_ticket_env"]) is None)) or
                type(hive.get("allow_insecure_loopback", False)) is not bool or
                type(hive.get("shutdown_flush_seconds", 5)) is not int or
                not 0 <= hive.get("shutdown_flush_seconds", 5) <= 3600 or
                hive.get("issue_source_commands") is not True or
                hive.get("reconnect_game_id") is not None or
                type(hive_opponent) is not int or
                not 0 < hive_opponent < 1 << 64 or
                (hive_second is not None and
                 (type(hive_second) is not int or
                  not 0 < hive_second < 1 << 64 or
                  hive_second == hive_opponent)) or
                type(hive_delay) is not int or not 0 <= hive_delay <= 3600 or
                (len(controlled) != 1 if hive_second is None else
                 bool(controlled) or host is not None) or
                args.trainable or cue_commands or death_commands or damage_commands):
            raise ValueError(
                "live HiveMind authoring needs an existing fresh source-command "
                "run, either one human-controlled side and one server "
                "opponent, or --control none with two distinct positive "
                "server opponent IDs; original command delay must be "
                "0..3600 seconds, without scripted gates or policy training"
            )
        if (hive.get("auth_ticket_env") is None and
                hive.get("allow_insecure_loopback") is not True):
            raise ValueError(
                "HiveMind requires environment-held credentials or explicit "
                "insecure-loopback authorization in its existing run"
            )
    if host is None and controlled:
        host = 1 if 1 in controlled else 2
    if host is not None and host not in controlled:
        raise ValueError("--host-side must be a player-controlled side")

    scene["level_name"] = name
    scene["stage_name"] = name
    if args.map_background is not None:
        scene["map_background"] = args.map_background
    scene["activate_hivemind"] = False
    # Use the existing source Stage prefab palette, physical asteroid pool
    # and Level-owned fixed-step timer. Both playable and policy scenes
    # inherit these exact same collision and spawning rules.
    asteroid_interval = getattr(args, "collision_asteroid_interval", None)
    initial_asteroids = getattr(args, "initial_collision_asteroids", 0)
    if not 0 <= initial_asteroids <= 4096:
        raise ValueError("initial collision asteroid count must be 0..4096")
    if asteroid_interval is not None:
        minimum, maximum = asteroid_interval
        if not 1 <= minimum <= maximum <= 3600:
            raise ValueError("collision asteroid interval must be 1..3600 seconds, MIN <= MAX")
    if asteroid_interval is not None or initial_asteroids:
        palette = run["native_stage"].get("asteroid_prefab_numbers")
        if not isinstance(palette, list) or not palette:
            raise ValueError("collision asteroid spawning requires source Stage asteroid prefabs")
    scene["activate_collision_asteroids"] = bool(asteroid_interval or initial_asteroids)
    if asteroid_interval is not None:
        run["levels"][0]["collision_asteroid_timer"] = {
            "minimum_seconds": minimum,
            "maximum_seconds": maximum,
        }
    else:
        run["levels"][0].pop("collision_asteroid_timer", None)
    if initial_asteroids:
        run["levels"][0]["initial_full_asteroids"] = initial_asteroids
    else:
        run["levels"][0].pop("initial_full_asteroids", None)
    scene["activate_fog_of_war"] = args.fog
    if host is not None:
        scene["local_player_side"] = host
    else:
        scene.pop("local_player_side", None)
    max_reserved = max(
        [0] +
        [ship["entity_id"] for ship in scene["ships"]] +
        [resource["entity_id"] for key in ("mining_asteroids", "map_objects")
         for resource in scene.get(key, [])] +
        [box["entity_id"] for box in
         scene.get("layout", {}).get("add_static_boxes", [])] +
        [polygon["entity_id"] for polygon in
         scene.get("layout", {}).get("add_static_polygons", [])]
        + [circle["entity_id"] for circle in
           scene.get("layout", {}).get("add_static_circles", [])]
    )
    # IDs are partitioned by faction, not allocated sequentially across
    # opposing armies. Campaign missions can now vary either opponent
    # freely while retaining the player's durable FleetShip and SavedSquad
    # identities, including when the player commands side 2.
    # Each side is bounded to 1024 ships and at most 1024 weapons/squads.
    side_span = 2048
    # An authored multi-Level career can reserve one identical identity lane
    # across different source maps. Ordinary custom battles are unchanged.
    ship_base = max(getattr(args, "ship_identity_base", SHIP_ID_START),
                    max_reserved + 1)
    squad_base = max(SQUAD_ID_START, ship_base + 2 * side_span)
    weapon_base = max(WEAPON_ID_START, squad_base + 2 * side_span)
    # Multi-Level careers can supply stable physical IDs per class/ordinal.
    # Use them at creation so carrier/weapon/roster links refer to the SAME
    # identity from the outset, never an unsafe post-hoc scene rewrite.
    # Ordinary standalone games preserve their existing allocation.
    authored_ids = getattr(args, "authored_ship_ids", {})
    if not isinstance(authored_ids, dict) or any(side not in (1, 2)
            for side in authored_ids):
        raise ValueError("authored ship identities require side 1/2 mappings")
    for side, by_type_ids in authored_ids.items():
        if not isinstance(by_type_ids, dict):
            raise ValueError("authored ship identities must be grouped by class")
        lane_start = ship_base + (side - 1) * side_span
        lane_end = lane_start + side_span
        all_ids = []
        for kind, ids in by_type_ids.items():
            if type(kind) is not int or not 0 <= kind < 24 or not isinstance(ids, list):
                raise ValueError("invalid authored ship class identity list")
            if any(type(ship_id) is not int or
                   not lane_start <= ship_id < lane_end for ship_id in ids):
                raise ValueError("authored ship identity lies outside its source side lane")
            all_ids.extend(ids)
        if len(set(all_ids)) != len(all_ids):
            raise ValueError("duplicate authored physical ship identity")
        if any(kind not in (8, 19) and
               len(by_type_ids.get(kind, [])) < count
               for kind, count in requested[side]):
            raise ValueError("authored physical IDs do not cover the requested fleet")
    new_ships = []
    new_squads = []
    by_side: dict[int, list[dict]] = {1: [], 2: []}
    for side, units in requested.items():
        lane_start = ship_base + (side - 1) * side_span
        lane_end = lane_start + side_span
        reserved_ids = {
            ship_id
            for by_type_ids in (authored_ids.get(side) or {}).values()
            for ship_id in by_type_ids
        }
        assigned_ids = set()
        next_generated_id = lane_start

        def next_ship_identity():
            nonlocal next_generated_id
            while next_generated_id in reserved_ids or next_generated_id in assigned_ids:
                next_generated_id += 1
            if next_generated_id >= lane_end:
                raise ValueError(f"side {side} exhausted its native physical ID lane")
            identity = next_generated_id
            next_generated_id += 1
            assigned_ids.add(identity)
            return identity

        weapon_id = weapon_base + (side - 1) * side_span
        ordered_units = sorted(units, key=lambda unit: unit[0] in (8, 19))
        positions = ([point for kind, _ in ordered_units
                      for point in authored_positions[side][kind]]
                     if side in authored_positions else placements(
                         scene["bounds"], scene["starting_positions"][side - 1],
                         side, sum(count for _, count in units), args.spacing,
                     ))
        if side not in authored_positions and side in carrier_offsets:
            by_type_positions = {}
            cursor = 0
            for kind, count in ordered_units:
                by_type_positions[kind] = positions[cursor:cursor + count]
                cursor += count
            parents = by_type_positions.get(5, [])
            for kind in (8, 19):
                deck = carrier_offsets[side].get(kind, [])
                count = len(by_type_positions.get(kind, []))
                if count:
                    by_type_positions[kind] = [
                        [parents[index % len(parents)][axis] +
                         deck[index // len(parents)][axis] for axis in range(2)]
                        for index in range(count)
                    ]
            positions = [point for kind, _ in ordered_units
                          for point in by_type_positions[kind]]
        pos_index = 0
        # Allocate ordinary persistent hulls first. Free child counts
        # can change independently without renumbering the career fleet,
        # and each parent exists before its children's shared rank alias.
        for kind, count in sorted(units, key=lambda unit: unit[0] in (8, 19)):
            for ordinal in range(count):
                ship = copy.deepcopy(blueprints[(side, kind)])
                if side in authored_ids and kind not in (8, 19):
                    entity_id = authored_ids[side][kind][ordinal]
                    if entity_id in assigned_ids:
                        raise ValueError("duplicate authored physical ship identity")
                    assigned_ids.add(entity_id)
                else:
                    entity_id = next_ship_identity()
                ship["entity_id"] = entity_id
                ship["position"] = positions[pos_index]
                ship["user_controlled"] = side in controlled
                if ship.get("persistent_fleet"):
                    ship["fleet_ship_id"] = ship["entity_id"]
                else:
                    ship.pop("fleet_ship_id", None)
                if ship.get("special_weapon") is not None:
                    ship["special_weapon"]["weapon_id"] = weapon_id
                    weapon_id += 1
                by_side[side].append(ship)
                new_ships.append(ship)
                pos_index += 1

    # Free CarrierShip instances share the parent's durable FleetShip,
    # but are individually authored physical entities. Distribute each
    # type independently so equivalent carriers receive equivalent decks.
    carrier_of: dict[int, int] = {}
    for entries in by_side.values():
        carriers = [ship for ship in entries if ship["ship_type"] == 5]
        for kind in (8, 19):
            children = [ship for ship in entries if ship["ship_type"] == kind]
            for index, ship in enumerate(children):
                carrier = carriers[index % len(carriers)]
                parent_id = carrier["entity_id"]
                carrier_of[ship["entity_id"]] = parent_id
                ship["fleet_ship_id"] = carrier["fleet_ship_id"]
                ship["persistent_fleet"] = False
                ship["is_carrier_ship"] = True
                if kind == 19:
                    ship["special"]["carrier_id"] = parent_id
                else:
                    ship["drone_carrier_id"] = parent_id

    # The source scene owns every future reinforcement ship up front.
    # Partition those real hulls into disjoint deferred squads, so the
    # native Level can reserve them at construction and deploy them once.
    # The first (count - deferred) ships remain immediately playable.
    wave_members = [set() for _ in waves]
    by_kind = {
        (side, kind): [ship["entity_id"] for ship in entries
                       if ship["ship_type"] == kind]
        for side, entries in by_side.items()
        for kind, _ in requested[side]
    }
    wave_cursor = {
        key: len(ships) - deferred_counts.get(key, 0)
        for key, ships in by_kind.items()
    }
    for index, (_, side, kind, count, _, _) in enumerate(waves):
        key = (side, kind)
        start = wave_cursor[key]
        wave_members[index].update(by_kind[key][start:start + count])
        wave_cursor[key] += count
        if kind == 5:
            parents = wave_members[index]
            parents.update(child for child, parent in carrier_of.items()
                           if parent in parents)
    deferred_owner = {
        ship_id: index for index, members in enumerate(wave_members)
        for ship_id in members
    }
    by_side_squads: dict[int, list[dict]] = {1: [], 2: []}
    wave_squads: list[list[int]] = [[] for _ in waves]
    carrier_child_squads: dict[int, list[int]] = {}
    ship_by_id = {ship["entity_id"]: ship for ship in new_ships}
    for side, units in requested.items():
        squad_id = squad_base + (side - 1) * side_span

        def add_group(members: list[int], wave: int | None,
                      parent: int | None = None,
                      shooting_strategy_id: int = 1) -> int:
            nonlocal squad_id
            group = {
                "item_id": squad_id, "side": side,
                "members": members,
                "shooting_strategy_id": shooting_strategy_id,
                "user_controlled": side in controlled,
                "can_accept_input": side in controlled, "command_bans": [],
            }
            if parent is not None:
                group["is_carrier_squad"] = True
                carrier_child_squads.setdefault(parent, []).append(squad_id)
            # These explicitly authored native grid positions are the
            # actual formation, not identical copies of one prefab offset.
            # Store squad-relative offsets for the common Move command.
            center = [sum(ship_by_id[id]["position"][axis] for id in members)
                      / len(members) for axis in range(2)]
            for id in members:
                ship = ship_by_id[id]
                ship["formation_offset"] = [
                    ship["position"][axis] - center[axis] for axis in range(2)
                ]
            by_side_squads[side].append(group)
            new_squads.append(group)
            if wave is not None:
                wave_squads[wave].append(squad_id)
            squad_id += 1
            return group["item_id"]

        # Source LevelConstructor registers persistent squads first,
        # then each Carrier's own type-specific child squads.
        for kind, _ in units:
            if kind in (8, 19):
                continue
            matching = by_kind[(side, kind)]
            for wave in [None, *range(len(waves))]:
                members = [id for id in matching if deferred_owner.get(id) == wave]
                strategy = carrier_shooting_strategies.get(side, 1) if kind == 5 else 1
                if wave is None and (side, kind) in squad_sizes_by_type:
                    # Source SavedSquad composition is significant to
                    # formation movement, HiveMind and campaign rewards.
                    # Preserve the exact authored partition, not a generic
                    # ten-hull grouping or a synthetic training squad.
                    start = 0
                    for count in squad_sizes_by_type[(side, kind)]:
                        add_group(members[start:start + count], wave,
                                  shooting_strategy_id=strategy)
                        start += count
                else:
                    for start in range(0, len(members), MAX_SQUAD_MEMBERS):
                        add_group(members[start:start + MAX_SQUAD_MEMBERS], wave,
                                  shooting_strategy_id=strategy)
        for parent in by_kind.get((side, 5), []):
            wave = deferred_owner.get(parent)
            # Preserve Drone-then-Striker pair order across multiple
            # complement squads on one parent.
            per_type = {
                kind: [id for id in by_kind.get((side, kind), [])
                       if carrier_of[id] == parent]
                for kind in (8, 19)
            }
            for kind in (8, 19):
                sizes = carrier_group_sizes.get(side, {}).get(kind, ())
                offset = 0
                for size in sizes:
                    members = per_type[kind][offset:offset + size]
                    offset += size
                    if members:
                        add_group(
                            members, wave, parent,
                            carrier_shooting_strategies.get(side, 1),
                        )
                if offset != len(per_type[kind]):
                    raise ValueError(
                        f"side {side} Carrier child groups differ from their authored deck"
                    )
    deferred_squad_ids = {id for groups in wave_squads for id in groups}
    if hive is not None:
        # Each source squad retains one explicit opponent identity. Player
        # control and server AI ownership remain mutually exclusive. The
        # ordinary canonical HiveMind scheduler owns all AI orders; there
        # is no second scripted or Python-side command director.
        for squad in new_squads:
            squad["hivemind"] = {
                "opponent_id": (hive_second if hive_second is not None
                                and squad["side"] == 2 else hive_opponent),
                "hivemind_controlled": squad["side"] not in controlled,
                "immobile": all(
                    ship_by_id[id]["base_speed"] <= 0
                    for id in squad["members"]
                ),
            }
        scene["activate_hivemind"] = True
        scene["hivemind_initial_command_delay_seconds"] = hive_delay
        run["hivemind"] = copy.deepcopy(hive)
    for side in controlled:
        total = len(by_side_squads[side])
        for index, squad in enumerate(by_side_squads[side], 1):
            squad["hotkey_number"] = index
            squad["original_squad_count"] = total

    # Keep one source-owned command director: AI is driven by the same
    # native scripted order pipeline as the original shipped skirmish,
    # not a second Python/simulation implementation.
    queues = []
    for side in (1, 2):
        if side in controlled or hive is not None:
            continue
        for squad_index, squad in enumerate(by_side_squads[side]):
            members = [ship for ship in by_side[side]
                       if ship["entity_id"] in squad["members"]]
            orders = native_scripted_squad_orders(
                scene, members, squad_index,
                getattr(args, "ai_tactics", "aggressive"),
                any(kind == 2 for kind, _ in requested[side]),
                run["levels"][0],
            )
            plan = {
                "squad_item_id": squad["item_id"],
                "repeat": native_scripted_queue_repeats(
                    orders, run["levels"][0],
                ),
                "orders": orders,
            }
            if squad["item_id"] in deferred_squad_ids:
                plan["activation"] = {"kind": "on_deployment"}
            queues.append(plan)

    # Source Squad.RunCommandQueue already accepts a deferred campaign
    # event activation. Change only the start signal of its ONE existing
    # native squad order queue; targeting, movement, timing and repeat all
    # remain owned by the shared Level command director.
    scripted_by_id = {queue["squad_item_id"]: queue for queue in queues}
    activations = [
        (side, kind, {"kind": "on_campaign_cue", "cue": cue})
        for cue, side, kind in cue_commands
    ]
    for event, requests in (("destroyed", death_commands),
                            ("damaged", damage_commands)):
        for trigger_side, trigger_kind, side, kind in requests:
            activations.append((
                side, kind,
                {"kind": "on_ship_" + event,
                 "ship_id": deployed_source_ship(
                    by_side, deferred_owner, trigger_side, trigger_kind,
                    "ship-" + event)},
            ))
    activations.extend(
        (side, kind, {"kind": "on_" + event, "object_id": source_id}
            if event == "map_object_destroyed" else
            {"kind": "on_mining_asteroid_depleted", "asteroid_id": source_id})
        for event, source_id, side, kind in physical_commands
    )
    activations.extend(
        (side, kind, {
            "kind": ("on_ship_extracted" if exit_kind == "extract" else "on_ship_warped"),
            "ship_id": deployed_exit_source(
                by_side, deferred_owner, exit_kind, source_side, source_type,
                args.objective, args.objective_side or (host if host is not None else 1),
            ),
        })
        for exit_kind, source_side, source_type, side, kind in exit_commands
    )
    for side, kind, activation in activations:
        if side in controlled:
            raise ValueError("player squads cannot be controlled by scripted event activations")
        chosen = [
            squad for squad in by_side_squads[side]
            if squad["item_id"] not in deferred_squad_ids and
            any(ship["entity_id"] in squad["members"] and
                ship["ship_type"] == kind for ship in by_side[side])
        ]
        if not chosen:
            raise ValueError(
                f"event activation has no initially deployed scripted "
                f"side {side} ship type {kind} squad"
            )
        for squad in chosen:
            queue = scripted_by_id.get(squad["item_id"])
            if queue is None or "activation" in queue:
                raise ValueError("script activation conflicts with an existing squad activation")
            queue["activation"] = activation

    scene["ships"] = new_ships
    scene["squads"] = new_squads
    # Author additional *inactive* source classes with their complete
    # original collider, turret and specialist data. The native parser
    # verifies these normally, then keeps them outside the combat and
    # training Worlds until a campaign FleetShip is awarded or purchased.
    # These identities never enter a player squad or active policy pool.
    reserve_templates = []
    reserve_squads = []
    requested_templates = getattr(args, "fleet_templates", ())
    if len(set(requested_templates)) != len(requested_templates):
        raise ValueError("reserve FleetShip templates must be unique by side and class")
    next_reserve_id = weapon_base + 3 * side_span
    next_reserve_squad = max(squad["item_id"] for squad in new_squads) + 1
    center = [(scene["bounds"]["min"][axis] + scene["bounds"]["max"][axis]) / 2
              for axis in range(2)]

    def reserve_hull(template: dict, position: list[float],
                     parent: int | None = None) -> dict:
        nonlocal next_reserve_id
        ship = copy.deepcopy(template)
        ship["entity_id"] = next_reserve_id
        next_reserve_id += 2
        ship["persistent_fleet"] = False
        ship.pop("fleet_ship_id", None)
        ship["user_controlled"] = False
        ship["position"] = position
        if parent is None:
            ship["formation_offset"] = [0.0, 0.0]
        else:
            ship["is_carrier_ship"] = True
            if ship["ship_type"] == 8:
                ship["drone_carrier_id"] = parent
            else:
                ship["special"]["carrier_id"] = parent
        if ship.get("special_weapon") is not None:
            ship["special_weapon"]["weapon_id"] = ship["entity_id"] + 1
        reserve_templates.append(ship)
        return ship

    for side, kind in requested_templates:
        template = blueprints.get((side, kind))
        if template is None:
            raise ValueError(
                f"reserve FleetShip class {kind} for side {side} has no authentic "
                "native source archetype"
            )
        if kind == 5:
            family = carrier_blueprints.get(side)
            if family is None:
                raise ValueError("reserve Carrier needs a complete source-authored family")
            root, groups, _ = family
            parent = reserve_hull(root, center.copy())
            for source_squad, children in groups:
                squad = copy.deepcopy(source_squad)
                squad.update({
                    "item_id": next_reserve_squad, "members": [],
                    "user_controlled": False, "can_accept_input": False,
                    "locked_on": False, "is_carrier_squad": True,
                })
                next_reserve_squad += 1
                for field in ("saved_squad_id", "hotkey_number",
                              "original_squad_count", "hivemind"):
                    squad.pop(field, None)
                for child in children:
                    position = [center[axis] + child["position"][axis] -
                                root["position"][axis] for axis in range(2)]
                    ship = reserve_hull(child, position, parent["entity_id"])
                    squad["members"].append(ship["entity_id"])
                reserve_squads.append(squad)
        else:
            if (template.get("policy") is not None or
                    carrier_parent_id(template) is not None or kind in (8, 19)):
                raise ValueError(
                    "reserve FleetShip template needs a standalone, non-policy source hull"
                )
            reserve_hull(template, center.copy())
    scene["fleet_templates"] = reserve_templates
    if reserve_squads:
        scene["fleet_template_squads"] = reserve_squads
    else:
        scene.pop("fleet_template_squads", None)
    if args.mining_asteroids:
        used = [
            *[ship["entity_id"] for ship in new_ships],
            *[ship["entity_id"] for ship in reserve_templates],
            *[resource["entity_id"] for key in ("mining_asteroids", "map_objects")
              for resource in scene.get(key, [])],
            *[obj["entity_id"] for key in (
                "add_static_boxes", "add_static_polygons", "add_static_circles", "add_map_borders"
            ) for obj in scene.get("layout", {}).get(key, [])],
        ]
        next_ore_id = max(used, default=0) + 1
        if next_ore_id + len(args.mining_asteroids) >= (1 << 63):
            raise ValueError("no source-compatible entity IDs remain for mining asteroids")
        bounds = scene["bounds"]
        for index, (original_id, x, y) in enumerate(args.mining_asteroids):
            if original_id not in source_mining:
                raise ValueError(f"unknown original mining asteroid source ID {original_id}")
            if not all(bounds["min"][axis] <= coordinate <= bounds["max"][axis]
                       for axis, coordinate in enumerate((x, y))):
                raise ValueError("authored mining asteroid center must lie within the physical map")
            entity = copy.deepcopy(source_mining[original_id])
            entity["entity_id"] = next_ore_id + index
            entity["position"] = [x, y]
            # The same fixed authored durability and source collider are
            # consumed by CombatWorld, the renderer and MA-POCA discovery.
            scene.setdefault("mining_asteroids", []).append(entity)
        scene["activate_mining"] = True
    if args.map_objects:
        used = [
            *[ship["entity_id"] for ship in new_ships],
            *[ship["entity_id"] for ship in reserve_templates],
            *[resource["entity_id"] for key in ("mining_asteroids", "map_objects")
              for resource in scene.get(key, [])],
            *[obj["entity_id"] for key in (
                "add_static_boxes", "add_static_polygons", "add_static_circles", "add_map_borders"
            ) for obj in scene.get("layout", {}).get(key, [])],
        ]
        # Two IDs per source Fire Tank: its actual MapObject and the
        # linked physical static collider removed by its explosion.
        next_object_id = max(used, default=0) + 1
        if next_object_id + 2 * len(args.map_objects) >= (1 << 63):
            raise ValueError("no source-compatible entity IDs remain for MapObjects")
        bounds = scene["bounds"]
        layout = scene.setdefault("layout", {})
        for index, (original_id, x, y) in enumerate(args.map_objects):
            source = source_map_objects.get(original_id)
            if source is None or source.get("kind") != "fire_tank":
                raise ValueError(
                    f"MapObject {original_id} is not an authenticated source Fire Tank"
                )
            if not all(bounds["min"][axis] <= coordinate <= bounds["max"][axis]
                       for axis, coordinate in enumerate((x, y))):
                raise ValueError("authored MapObject center must lie within the physical map")
            original_link = source.get("linked_obstacle_id")
            source_static = source_linked_statics.get(original_link)
            if source_static is None or original_link == original_id:
                raise ValueError(
                    f"Fire Tank {original_id} needs its exact linked source static obstacle"
                )
            static_key, source_static = source_static
            obj_id = next_object_id + index * 2
            new_link_id = obj_id + 1
            object_delta = [
                x - source["position"][0],
                y - source["position"][1],
            ]
            tank = copy.deepcopy(source)
            tank["entity_id"] = obj_id
            tank["position"] = [x, y]
            tank["linked_obstacle_id"] = new_link_id
            obstacle = copy.deepcopy(source_static)
            obstacle["entity_id"] = new_link_id
            obstacle["position"] = [
                obstacle["position"][axis] + object_delta[axis]
                for axis in (0, 1)
            ]
            # Both physical bodies are installed by NativePhysicalScene.
            # The existing FireTankKilled event retires this exact linked
            # obstacle; no extra damage callback or second registry exists.
            scene.setdefault("map_objects", []).append(tank)
            layout.setdefault(static_key, []).append(obstacle)
    all_static_boxes = args.static_boxes + args.lethal_static_boxes
    all_static_polygons = args.static_polygons + args.lethal_static_polygons
    all_static_circles = args.static_circles + args.lethal_static_circles
    if all_static_boxes or all_static_polygons or all_static_circles or args.map_borders:
        assets = Path(__file__).resolve().parents[1] / "assets"
        prefab_rows = load_json(assets / "box-obstacle-colliders.json")["obstacles"]
        source_boxes = {asset["name"] for asset in prefab_rows
                        if asset["obstacle_type"] == 0}
        source_borders = {asset["name"] for asset in prefab_rows
                          if asset["obstacle_type"] == 1}
        for box in all_static_boxes:
            if box["prefab_name"] not in source_boxes:
                raise ValueError(
                    f"unknown source StaticObstacle prefab {box['prefab_name']!r}"
                )
        for border in args.map_borders:
            if border["prefab_name"] not in source_borders:
                raise ValueError(
                    f"unknown source MapBorder prefab {border['prefab_name']!r}"
                )
        # Source-authored entities, reserved Carrier families and previously
        # imported obstacles own their IDs. Assign custom obstacles only
        # after ALL ship allocations; the game and optional MA-POCA learner
        # receive identical physical objects and discovery health.
        allocated_ids = [
            *[ship["entity_id"] for ship in new_ships],
            *[ship["entity_id"] for ship in reserve_templates],
            *[resource["entity_id"] for key in ("mining_asteroids", "map_objects")
              for resource in scene.get(key, [])],
            *[obj["entity_id"] for key in (
                "add_static_boxes", "add_static_polygons", "add_static_circles", "add_map_borders"
            ) for obj in scene.get("layout", {}).get(key, [])],
        ]
        next_static_id = max(allocated_ids, default=0) + 1
        requested_count = (len(all_static_boxes) + len(all_static_polygons) +
                           len(all_static_circles) + len(args.map_borders))
        if next_static_id + requested_count >= (1 << 63):
            raise ValueError("no source-compatible entity IDs remain for static obstacles")
        layout = scene.setdefault("layout", {})
        boxes = layout.setdefault("add_static_boxes", [])
        polygons = layout.setdefault("add_static_polygons", [])
        circles = layout.setdefault("add_static_circles", [])
        for index, box in enumerate(all_static_boxes):
            boxes.append({**box, "entity_id": next_static_id + index})
        next_polygon_id = next_static_id + len(all_static_boxes)
        for index, polygon in enumerate(all_static_polygons):
            polygons.append({**polygon, "entity_id": next_polygon_id + index})
        next_circle_id = next_polygon_id + len(all_static_polygons)
        for index, circle in enumerate(all_static_circles):
            circles.append({**circle, "entity_id": next_circle_id + index})
        custom_borders = layout.setdefault("add_map_borders", [])
        next_border_id = next_circle_id + len(all_static_circles)
        for index, border in enumerate(args.map_borders):
            custom_borders.append({**border, "entity_id": next_border_id + index})
    if args.arena_size is not None:
        # Border IDs must be allocated AFTER all real battle ships and
        # reinforcements. The common native layout installer requires each
        # added collider to exceed the scene's original highest entity ID;
        # feeding provisional border IDs back into ship allocation would
        # invert that ownership order and make the Level unloadable.
        original_ids = [
            *[ship["entity_id"] for ship in new_ships],
            *[resource["entity_id"] for key in ("mining_asteroids", "map_objects")
              for resource in scene.get(key, [])],
            *[obj["entity_id"] for key in ("add_static_boxes", "add_static_polygons", "add_static_circles")
              for obj in scene.get("layout", {}).get(key, [])],
        ]
        next_id = max(original_ids, default=0) + 1
        for index, border in enumerate(scene["layout"]["add_map_borders"]):
            border["entity_id"] = next_id + index
    run["run_id"] = slug
    run["stage_name"] = name
    run["max_rounds"] = rounds
    # Runtime minions/child squads allocate only above all original
    # authored entity ranges; they never reuse a side's reserved identity.
    run["next_squad_item_id"] = weapon_base + 2 * side_span
    run["connection_checkpoint"] = "battle-connection.json"
    run["notifications"] = "battle-notifications.jsonl"
    run["levels"] = [{
        "scene": "battle.scene.json", "world_id": 1, "level_id": 1,
        "seed": args.seed, "scripted_queues": queues,
    }]
    if (not args.no_game_timeout and not args.trainable and
            scene.get("policy_episode") is None and not any(
            ship.get("policy") is not None for ship in scene.get("ships", []))):
        run["levels"][0]["game_timeout_seconds"] = args.minutes * 60
    if waves:
        # Unity AddReinforcementSquads deploys each independent SavedSquad
        # in its own constructor call, but all squads from one timer are
        # ONE arrival event. Native plan_reinforcement_wave preserves the
        # independent constructors and Carrier child families. Group
        # adjacent same-side/same-trigger entries into the original arrival
        # so roster, announcements and pending-wave metrics agree.
        deployments = []
        last_wave_side = None
        for index, (when, side, _, _, trigger, route) in enumerate(waves):
            if trigger is None:
                activation = {"after_seconds": when}
            elif trigger[0] == "cue":
                activation = {"on_campaign_cue": trigger[1]}
            elif trigger[0] == "physical":
                _, event, source_id = trigger
                activation = physical_event_gate(scene, event, source_id)
            elif trigger[0] == "exit":
                _, exit_kind, source_side, source_type = trigger
                ship_id = deployed_exit_source(
                    by_side, deferred_owner, exit_kind, source_side, source_type,
                    args.objective, args.objective_side or (host if host is not None else 1),
                )
                field = ("on_ship_extracted" if exit_kind == "extract"
                         else "on_ship_warped")
                activation = {field: ship_id}
            else:
                event, trigger_side, trigger_kind = trigger
                if event not in ("death", "damage"):
                    raise ValueError("unknown authored ship lifecycle trigger")
                source_id = deployed_source_ship(
                    by_side, deferred_owner, trigger_side, trigger_kind,
                    "ship-" + event,
                )
                activation = {
                    "on_ship_destroyed" if event == "death"
                    else "on_ship_damaged": source_id,
                }
            if route is not None:
                activation["spawn"] = route[:2]
                activation["entry"] = route[2:]
            squads_by_id = {squad["item_id"]: squad for squad in new_squads}
            arriving = []
            for squad_id in wave_squads[index]:
                squad = squads_by_id[squad_id]
                if squad.get("is_carrier_squad"):
                    continue  # emitted together with its persistent parent
                arriving.append(squad_id)
                arriving.extend(
                    child for parent in squad["members"]
                    for child in carrier_child_squads.get(parent, ())
                )
            if not arriving:
                continue
            if (deployments and last_wave_side == side and
                    all(deployments[-1].get(key) == activation.get(key)
                        for key in ("after_seconds", "on_campaign_cue",
                                    "on_ship_destroyed", "on_ship_damaged",
                                    "on_map_object_destroyed",
                                    "on_mining_asteroid_depleted",
                                    "on_ship_extracted", "on_ship_warped",
                                    "spawn", "entry"))):
                deployments[-1]["squad_item_ids"].extend(arriving)
            else:
                deployments.append({**activation, "squad_item_ids": arriving})
            last_wave_side = side
        run["levels"][0]["reinforcements"] = deployments
    # These are the native Level's real survival/extraction/demolition contracts,
    # consumed by the same CombatWorld/terminal as campaign and training.
    # Authoring never installs a second special-objective simulator.
    owner = args.objective_side or (host if host is not None else 1)
    level = run["levels"][0]
    # No human is required for an automated benchmark or a policy-authored
    # mission, but the objective faction must still have a real, initially
    # deployed command owner. The shared Level accepts exactly the same
    # immediate scripted squad that the gameplay command director drives.
    initial_squad_ids = {
        squad["item_id"] for squad in by_side_squads[owner]
        if squad["item_id"] not in deferred_squad_ids
    }
    scripted_controller = any(
        queue["squad_item_id"] in initial_squad_ids and
        queue.get("activation", {"kind": "immediate"}) == {"kind": "immediate"} and
        queue.get("orders")
        for queue in queues
    )
    if args.objective == "survival":
        if owner not in controlled and not scripted_controller:
            raise ValueError("survival needs an initially deployed player or scripted defending squad")
        # The protected hull must physically exist at tick zero; a hull
        # reserved for a later reinforcement wave cannot be defended before
        # it is deployed. Likewise the initially active defenders need a
        # genuine mobile ship to play or learn the objective.
        defender = [ship for ship in by_side[owner]
                    if ship["entity_id"] not in deferred_owner]
        if not any(ship["base_speed"] > 0 for ship in defender):
            raise ValueError("survival requires an initially deployed mobile defender")
        candidates = [ship for ship in defender if
                      args.protect_type is None or ship["ship_type"] == args.protect_type]
        if not candidates:
            raise ValueError("survival protected hull type is not in the defending fleet")
        # Prefer an authored stationary support/base when no hull type was
        # specified; otherwise protect the first exact ship of that type.
        target = (next((ship for ship in candidates
                        if ship["base_speed"] == 0), candidates[0])
                  if args.protect_type is None else candidates[0])
        # A policy episode has a ten-tick safety margin below the authored
        # run budget. Its genuine survival terminal must fit that margin.
        # Set the ordinary default to the full game duration, but make a
        # newly authored trainable mission's default exactly achievable.
        budget = args.minutes * 60 - (10 * dt if args.trainable else 0)
        seconds = (args.survive_seconds if args.survive_seconds is not None
                   else budget)
        if (not math.isfinite(seconds) or seconds <= 0 or
                math.ceil(seconds / dt) * dt > budget + 1e-6):
            raise ValueError("survival seconds must fit the native fixed-step policy/game budget")
        level["survival"] = {
            "defending_side": owner,
            "protected_ship_id": target["entity_id"],
            "seconds": seconds,
        }
        if owner not in controlled:
            # Use the same source Squad.Guard and Hold lifetimes as native
            # player commands. An automated defense must defend its actual
            # protected hull rather than pursue enemy squads out of range.
            # On-deployment reinforcement scripts keep their activation.
            protected_squad = next(
                squad["item_id"] for squad in by_side_squads[owner]
                if target["entity_id"] in squad["members"]
            )
            defending_squads = {
                squad["item_id"]: squad for squad in by_side_squads[owner]
            }
            for queue in queues:
                squad = defending_squads.get(queue["squad_item_id"])
                if squad is None:
                    continue
                if squad["item_id"] == protected_squad:
                    queue["orders"] = [{"kind": "hold"}]
                    queue["repeat"] = False
                elif queue["orders"][-1]["kind"] in (
                        "bombing_nearest", "charge_nearest",
                        "mining_nearest", "scouting", "hold"):
                    # Guard is an ordinary squad-following command. It
                    # cannot execute a Fire Barge/Barge Bomb or Scout
                    # Beacon lifecycle. Preserve the actual specialist
                    # command for mobile defenders and the original Hold
                    # platform for Carriers/Queens. Only conventional
                    # weapon squads should guard the physical objective.
                    continue
                elif any(ship["entity_id"] in squad["members"] and
                         ship.get("base_speed", 0) > 0
                         for ship in by_side[owner]):
                    queue["orders"] = [{
                        "kind": "guard",
                        "friendly_squad_item_id": protected_squad,
                    }]
                    queue["repeat"] = True
                else:
                    queue["orders"] = [{"kind": "hold"}]
                    queue["repeat"] = False
    elif args.objective in ("extraction", "escort"):
        if owner not in controlled and not scripted_controller:
            raise ValueError("extraction needs an initially deployed player or scripted extracting squad")
        if not any(ship["base_speed"] > 0 and
                   ship["entity_id"] not in deferred_owner
                   for ship in by_side[owner]):
            raise ValueError("extraction requires an initially deployed mobile player ship")
        center = (args.extraction_center
                  if args.extraction_center is not None
                  else scene["starting_positions"][2 - owner])
        lower, upper = scene["bounds"]["min"], scene["bounds"]["max"]
        half = args.extraction_half_extents
        if (not all(math.isfinite(v) for v in center) or
                not all(math.isfinite(v) and v > 0 for v in half) or
                not 0 <= args.extraction_layer < 32):
            raise ValueError("extraction needs finite center/positive half-extents and a valid collider layer")
        if args.retreat_on_exit:
            # Uranus II's real exit is centered at the left map boundary,
            # with its 50x256 BoxCollider extending into the playable
            # area. Do not move this source-authored zone inward.
            valid_center = all(
                center[i] + half[i] > lower[i] and
                center[i] - half[i] < upper[i]
                for i in range(2)
            )
        else:
            valid_center = all(
                lower[i] + half[i] < center[i] < upper[i] - half[i]
                for i in range(2)
            )
        if not valid_center:
            raise ValueError("extraction trigger must intersect its playable map bounds")
        if not math.isfinite(args.extraction_radius) or args.extraction_radius <= 0:
            raise ValueError("extraction activation radius must be finite and positive")
        level["extraction"] = {
            "player_side": owner, "center": center,
            "half_extents": half,
            "activation_radius": args.extraction_radius,
            "layer": args.extraction_layer,
            **({"retreat_on_exit": True} if args.retreat_on_exit else {}),
        }
        if args.objective == "escort":
            budget = args.minutes * 60 - (10 * dt if args.trainable else 0)
            seconds = args.escort_seconds if args.escort_seconds is not None else budget
            if (not math.isfinite(seconds) or seconds <= 0 or
                    math.ceil(seconds / dt) * dt > budget + 1e-6):
                raise ValueError("escort deadline must fit the native fixed-step game/policy budget")
            eligible = []
            by_id = {ship["entity_id"]: ship for ship in by_side[owner]}
            for index, squad in enumerate(by_side_squads[owner]):
                if squad["item_id"] in deferred_squad_ids:
                    continue
                for ship_id in squad["members"]:
                    ship = by_id[ship_id]
                    if (ship.get("base_speed", 0) <= 0 or
                            ship.get("drone_carrier_id") is not None or
                            (isinstance(ship.get("special"), dict) and
                             ship["special"].get("kind") == "striker") or
                            (args.escort_type is not None and
                             ship["ship_type"] != args.escort_type)):
                        continue
                    queue = scripted_by_id.get(squad["item_id"])
                    if owner not in controlled and (
                            queue is None or "activation" in queue):
                        continue
                    eligible.append((
                        ship["ship_type"] != 18,
                        ship["ship_type"] in (5, 17),
                        -ship["base_speed"], index, ship_id, squad["item_id"],
                    ))
            if not eligible:
                raise ValueError("escort requires an initially deployed mobile commandable target ship")
            eligible.sort()
            _, _, _, _, ship_id, squad_id = eligible[0]
            level["escort"] = {
                "escorting_side": owner,
                "escorted_ship_id": ship_id,
                "seconds": seconds,
            }
            if owner not in controlled:
                # The actual target's source squad navigates to the exit.
                # Other mobile conventional squads use real Guard/weapon
                # commands to protect it. No parallel convoy movement AI.
                convoy = scripted_by_id[squad_id]
                convoy["orders"] = [{"kind": "move_to_point", "destination": center}]
                convoy["repeat"] = False
                squad_by_id = {squad["item_id"]: squad for squad in by_side_squads[owner]}
                for queue in queues:
                    squad = squad_by_id.get(queue["squad_item_id"])
                    if (squad is None or squad["item_id"] == squad_id or
                            squad["item_id"] in deferred_squad_ids or
                            "activation" in queue or
                            queue["orders"][-1]["kind"] in (
                                "hold", "scouting", "mining_nearest",
                                "bombing_nearest", "charge_nearest")):
                        continue
                    if any(by_id[id].get("base_speed", 0) > 0 and
                           by_id[id].get("turrets") for id in squad["members"]):
                        queue["orders"] = [{
                            "kind": "guard", "friendly_squad_item_id": squad_id,
                        }]
                        queue["repeat"] = True
        elif owner not in controlled:
            # A headless AI extraction must actually attempt the authored
            # objective. Use the original native command director (not an
            # extra steering/AI implementation) to send one deployed mobile
            # squad toward the real trigger; other escorts keep their
            # source combat commands and reinforcement activation clocks.
            extraction_candidates = []
            by_ship_id = {
                ship["entity_id"]: ship for ship in by_side[owner]
            }
            for index, squad in enumerate(by_side_squads[owner]):
                if squad["item_id"] in deferred_squad_ids:
                    continue
                members = [by_ship_id[ship_id] for ship_id in squad["members"]]
                candidates = [
                    ship for ship in members
                    if ship.get("base_speed", 0) > 0 and
                    ship.get("drone_carrier_id") is None and
                    not (isinstance(ship.get("special"), dict) and
                         ship["special"].get("kind") == "striker")
                ]
                if not candidates:
                    continue
                # Scout hulls are authored reconnaissance ships that can
                # reach the actual extraction collider while their heavier
                # escorts keep attacking. Prefer other mobile ships over
                # Queens and Carriers, whose live minion/rearm roles make
                # them more useful to keep in the combat zone.
                fastest = max(ship["base_speed"] for ship in candidates)
                scout = any(ship["ship_type"] == 18 for ship in candidates)
                support_parent = all(ship["ship_type"] in (5, 17)
                                     for ship in candidates)
                extraction_candidates.append((
                    support_parent, not scout, -fastest, index, squad["item_id"]
                ))
            if not extraction_candidates:
                raise ValueError("scripted extraction has no initial mobile command owner")
            preferred = [item for item in extraction_candidates if not item[0]]
            if not preferred:
                preferred = extraction_candidates
            # Retain the physical authored source order for exact priority
            # ties, and send multiple independent squads when available.
            # Fast Scouts generally escape first; attackers stay as cover.
            preferred.sort()
            escape_count = max(1, (len(preferred) + 2) // 3)
            escaping = {item[-1] for item in preferred[:escape_count]}
            for queue in queues:
                if queue["squad_item_id"] not in escaping:
                    continue
                queue["orders"] = [{"kind": "move_to_point", "destination": center}]
                queue["repeat"] = False
    elif args.objective == "demolition":
        objects = [obj for obj in scene.get("map_objects", [])
                   if isinstance(obj, dict) and isinstance(obj.get("entity_id"), int)]
        if args.demolition_target is not None:
            eligible = [obj for obj in objects
                        if obj["entity_id"] == args.demolition_target]
        else:
            tanks = [obj for obj in objects if obj.get("kind") == "fire_tank"]
            eligible = tanks if len(tanks) == 1 else objects
        if len(eligible) != 1:
            raise ValueError(
                "demolition requires exactly one target MapObject; choose "
                "--demolition-target ID when the source contains multiple objects"
            )
        budget = args.minutes * 60 - (10 * dt if args.trainable else 0)
        seconds = (args.demolition_seconds if args.demolition_seconds is not None
                   else budget)
        if (not math.isfinite(seconds) or seconds <= 0 or
                math.ceil(seconds / dt) * dt > budget + 1e-6):
            raise ValueError("demolition deadline must fit the native fixed-step game/policy budget")
        level["demolition"] = {
            "attacking_side": owner,
            "target_map_object_id": eligible[0]["entity_id"],
            "seconds": seconds,
        }
        if owner not in controlled:
            # Autoplay uses the original two ordinary commands, MoveToPoint
            # then Hold, plus the SAME point-fire state as player turret aim.
            # No scripting engine drives projectile motion or applies damage.
            target_pos = eligible[0].get("position")
            if (not isinstance(target_pos, list) or len(target_pos) != 2 or
                    any(not isinstance(v, (int, float)) or not math.isfinite(v)
                        for v in target_pos)):
                raise ValueError("scripted demolition requires the source MapObject position")
            attacking_ships = {
                ship["entity_id"]: ship for ship in by_side[owner]
            }
            bombard_squads = 0
            for squad in by_side_squads[owner]:
                queue = scripted_by_id.get(squad["item_id"])
                if (queue is None or squad["item_id"] in deferred_squad_ids or
                        "activation" in queue):
                    continue
                members = [attacking_ships[ship_id] for ship_id in squad["members"]]
                armed_mobile = [ship for ship in members
                                if ship.get("base_speed", 0) > 0 and ship.get("turrets")]
                if not armed_mobile:
                    continue
                orders = native_demolition_orders(
                    scene, members, eligible[0], owner,
                )
                if orders is None:
                    continue
                queue["orders"] = orders
                queue["repeat"] = False
                bombard_squads += 1
            if not bombard_squads:
                raise ValueError(
                    "automated demolition requires an initially deployed, "
                    "mobile, turret-armed scripted squad"
                )
    elif args.objective == "target_ship":
        if owner not in controlled and hive is None and not scripted_controller:
            raise ValueError("named-ship hunt requires a live player, HiveMind, or scripted attacking controller")
        enemy_side = 3 - owner
        candidates = [
            ship for ship in by_side[enemy_side]
            if ship["entity_id"] not in deferred_owner and
            ship.get("health", 0) > 0 and
            (args.target_ship_type is None or
             ship["ship_type"] == args.target_ship_type)
        ]
        if not candidates:
            raise ValueError("named-ship hunt requires an initially deployed living enemy target")
        # Original SavedSquad physical identity is the only source for a
        # target. Prefer a commandable persistent hull over a free Carrier
        # child or temporary support platform when no class was requested.
        candidates.sort(key=lambda ship: (
            ship.get("drone_carrier_id") is not None,
            ship.get("base_speed", 0) <= 0,
            ship["entity_id"],
        ))
        target = candidates[0]
        level["target_ship"] = {
            "attacking_side": owner,
            "target_ship_id": target["entity_id"],
        }
        if owner not in controlled and hive is None:
            target_squad_id = next(
                squad["item_id"] for squad in by_side_squads[enemy_side]
                if target["entity_id"] in squad["members"]
            )
            attackers = {
                ship["entity_id"]: ship for ship in by_side[owner]
            }
            assigned = 0
            for squad in by_side_squads[owner]:
                queue = scripted_by_id.get(squad["item_id"])
                if queue is None or "activation" in queue or (
                    squad["item_id"] in deferred_squad_ids
                ):
                    continue
                members = [attackers[id] for id in squad["members"]]
                if not any(ship.get("base_speed", 0) > 0 and
                           ship.get("turrets") for ship in members):
                    continue
                # The existing authenticated TargetEnemy command resolves
                # the physical enemy squad on each activation; no cloned
                # weapons, separate AI or hidden target lifetime.
                queue["orders"] = [{
                    "kind": "target_enemy",
                    "enemy_squad_item_id": target_squad_id,
                }]
                queue["repeat"] = True
                assigned += 1
            if not assigned:
                raise ValueError("automated named-ship hunt needs an initially deployed armed attacking squad")
    if dialogue is not None:
        if owner not in controlled:
            raise ValueError("campaign dialogue requires the real locally controlled objective faction")
        if dialogue == "titania-minesweeper":
            if args.objective == "survival":
                raise ValueError("Minesweeper dialogue cannot accompany a survival objective")
            if not any(obj.get("kind") == "fire_tank"
                       for obj in scene.get("map_objects", [])):
                raise ValueError("Minesweeper needs at least one physical authored Fire Tank map object")
        elif dialogue == "titania-beenoculars":
            objective = level.get("survival")
            if not objective or objective["defending_side"] != owner:
                raise ValueError("Beenoculars needs a real player-owned survival objective")
            if not any(ship["entity_id"] == objective["protected_ship_id"] and
                       ship["ship_type"] == 23 and ship["side"] == owner
                       for ship in by_side[owner]):
                raise ValueError("Beenoculars must defend an authentic HumanTarget (ship type 23)")
        else:
            raise ValueError("unsupported native campaign dialogue")
        spec = {"player_side": owner}
        if dialogue == "titania-beenoculars":
            spec["under_heavy_fire"] = getattr(args, "under_heavy_fire", False)
        level["campaign_dialogue"] = {dialogue.replace("-", "_"): spec}
    library = {
        "library_schema": 1,
        "games": [{
            "id": slug[:40], "title": name,
            "kind": "battle", "config": "battle.run.json",
        }],
    }
    return scene, run, library


def original_ordinary_policy_reference(ship: dict, policies: dict,
                                       codex: dict) -> dict | None:
    """Bind existing class-neutral v26 controls to a real original combat ship.

    The model already observes real self-weapon slots, hull speed, sight and
    legal action masks from CombatWorld. An ordinary Wasp/Gunship reference
    supplies ONLY policy authority, never its physical hull, turret stats,
    collision shape, timing or a new control algorithm. Specials with distinct
    Bomb/minion/Carrier lifecycles retain their explicit model templates.
    """
    side, kind = ship.get("side"), ship.get("ship_type")
    ordinary = {
        1: {3, 14, 15, 16, 21},
        2: {6, 7, 11, 12, 13},
    }
    if kind not in ordinary.get(side, set()) or type(kind) is not int:
        return None
    entries = codex.get("ships", [])
    if not isinstance(entries, list) or not 0 <= kind < len(entries):
        return None
    original = entries[kind]
    if (original.get("ship_type") != kind or
            ship.get("health") != original.get("health") or
            ship.get("max_health") != original.get("health") or
            ship.get("original_health") != original.get("health") or
            ship.get("max_tsv") != original.get("tsv") or
            ship.get("base_speed") != original.get("speed") or
            (ship.get("sight") or {}).get("source_sight") != original.get("sight") or
            ship.get("special") is not None or
            ship.get("special_weapon") is not None or
            ship.get("drone_carrier_id") is not None or
            not isinstance(ship.get("turrets"), list) or
            len(ship["turrets"]) > 5):
        return None
    # Preserve the original class-neutral MA-POCA observation/action
    # vocabulary and team transform. The fallback never copies the
    # demonstration ship's speed, weapon, reward or statistical metadata.
    return policies.get((side, 21 if side == 1 else 13))


def original_source_special_policy_reference(ship: dict,
                                             codex: dict) -> dict | None:
    """Enroll authentic Barge/Yellow Jacket with its own captured weapon data.

    Only source-authored complete v26 observations can bind these distinct
    Charge/Bomb actions. Never synthesize special weapon timing or copy
    another class's recoil, movement or body state. Without the captured
    original weapon observation the gameplay command fallback remains.
    """
    kind = ship.get("ship_type")
    side = ship.get("side")
    if (side != 2 or kind not in (0, 22) or type(kind) is not int or
            not isinstance(ship.get("special"), dict) or
            not isinstance(ship.get("special_weapon"), dict)):
        return None
    original = next(
        (entry for entry in codex.get("ships", [])
         if entry.get("ship_type") == kind), None,
    )
    if not isinstance(original, dict) or any(
        ship.get(field) != original.get(codex_field)
        for field, codex_field in (
            ("health", "health"), ("max_health", "health"),
            ("original_health", "health"), ("max_tsv", "tsv"),
            ("base_speed", "speed"),
        )
    ) or (ship.get("sight") or {}).get("source_sight") != original.get("sight"):
        return None
    special, weapon = ship["special"], ship["special_weapon"]
    if (special.get("kind") != ("barge" if kind == 0 else "yellow_jacket")
            or special.get("power") != weapon.get("power")
            or ship.get("drone_carrier_id") is not None or ship.get("turrets")
            or not isinstance(weapon.get("observation"), dict)
            or type(weapon.get("slot")) is not int
            or not 0 <= weapon["slot"] < 5
            or not isinstance(weapon.get("charge_range" if kind == 0 else "proximity"), dict)):
        return None
    # This is an immutable class-authentic source contract already present
    # on the real physical ship, not an inferred neural weapon descriptor.
    return {"special_weapon": weapon}


def original_yellow_jacket_policy_reference(ship: dict, source: dict,
                                             codex: dict) -> dict | None:
    """Enroll authentic original Yellow Jackets using Queen minion Bomb data.

    A Queen already trains and deploys this EXACT physical Bomb and
    observation/action vocabulary via CombatWorld. Only borrow the Bomb
    observation, never a Queen's hull, minion capacity, timing, position,
    rewards or policy decision output. The original standalone Yellow
    Jacket's own physical special is authoritative.
    """
    if ship.get("side") != 2 or ship.get("ship_type") != 22:
        return None
    original = next(
        (entry for entry in codex.get("ships", [])
         if entry.get("ship_type") == 22), None,
    )
    if not isinstance(original, dict) or any(
        ship.get(field) != original.get(codex_field)
        for field, codex_field in (
            ("health", "health"), ("max_health", "health"),
            ("original_health", "health"), ("max_tsv", "tsv"),
            ("base_speed", "speed"),
        )
    ) or (ship.get("sight") or {}).get("source_sight") != original.get("sight"):
        return None
    special, weapon = ship.get("special"), ship.get("special_weapon")
    if (not isinstance(special, dict) or
            special.get("kind") != "yellow_jacket" or
            not isinstance(weapon, dict) or
            special.get("power") != weapon.get("power") or
            ship.get("drone_carrier_id") is not None or
            ship.get("turrets")):
        return None
    queen = next(
        (entry for entry in source.get("ships", [])
         if entry.get("side") == 2 and entry.get("ship_type") == 17
         and isinstance(entry.get("policy"), dict) and
         isinstance(entry.get("special"), dict) and
         entry["special"].get("kind") == "queen"),
        None,
    )
    if queen is None:
        return None
    minion = (queen["special"].get("spawn") or {}).get("minion") or {}
    bomb = minion.get("special_weapon")
    if (not isinstance(bomb, dict) or
            minion.get("ship_type_letter") != 22 or
            minion.get("observed_weapon_type") != 0 or
            not isinstance(bomb.get("observation"), dict)):
        return None
    # The shared author performs the same full Bomb physical-slot check
    # against this reference before copying its observation below.
    return {"special_weapon": bomb}


def author_policy_scene(scene: dict, run: dict, args) -> tuple[dict, dict]:
    """Use source-authored v26 policy identities with this same CombatWorld."""
    source = load_json(args.policy_archetypes)
    if source.get("native_game_schema") != 1:
        raise ValueError("policy archetypes require a native_game_schema 1 source")
    policies = {
        (ship["side"], ship["ship_type"]): ship
        for ship in source.get("ships", [])
        if isinstance(ship, dict) and isinstance(ship.get("policy"), dict)
    }
    # One pinned Codex v5 class contract serves every source-authored
    # game and future arena. Never infer physical authenticity by type ID.
    codex = load_json(
        Path(__file__).resolve().parents[1] / "assets" / "ship-codex.json"
    )
    if codex.get("schema_version") != 1 or codex.get("source_ship_stats_version") != 5:
        raise ValueError("ordinary native policy binding needs the original ship Codex v5")
    scene = copy.deepcopy(scene)
    run = copy.deepcopy(run)
    # Source command ownership must be captured BEFORE stripping player
    # input and HiveMind metadata for policy play. A missing learner is
    # not permission to issue orders for an otherwise autonomous unit.
    fallback_owners = {
        squad["item_id"] for squad in scene["squads"]
        if squad.get("user_controlled")
    }
    fallback_owners.update(getattr(args, "scripted_fallback_squad_ids", ()))
    active = {1: 0, 2: 0}
    # Deferred native reinforcements have no live policy controller before
    # physical deployment. A fleet converter may leave these ships under
    # their exact authored command queues; the ordinary manual authoring
    # path makes no such override.
    scripted_reinforcement_ships = set(
        getattr(args, "scripted_reinforcement_ship_ids", ())
    )
    # Both teams require a physical policy participant at tick zero.
    # Deferred participants use those real models only after deployment;
    # counting them as starting controllers would admit empty policy teams.
    deferred_reinforcement_ships = set(getattr(
        args, "deferred_reinforcement_ship_ids", scripted_reinforcement_ships,
    ))
    for ship in scene["ships"]:
        ship["user_controlled"] = False
        # Native episode starting TSV uses actual ShipVitals, not nominal
        # capacity. The generated baseline is exact only for intact,
        # empty-cargo archetypes; refuse other scenes instead of guessing.
        if (ship.get("health") != ship.get("max_health") or
                ship.get("mined_cargo", 0)):
            raise ValueError("custom native policy starting ships must be at full health with no cargo")
        source_ship = (None if ship["entity_id"] in scripted_reinforcement_ships
                       else (policies.get((ship["side"], ship["ship_type"])) or
                             original_ordinary_policy_reference(ship, policies, codex) or
                             original_source_special_policy_reference(ship, codex) or
                             original_yellow_jacket_policy_reference(ship, source, codex)))
        if source_ship is None:
            ship.pop("policy", None)
            continue
        if ship["ship_type"] == 17:
            # A Queen's YellowJacket is dynamically born by the original
            # physical gameplay. Its neural Bomb observation is source
            # metadata, not another physical special or a training simulator.
            # Never copy the archetype's wave timing, spawn geometry or
            # optional live-population cap into the player's battle.
            queen = ship.get("special") or {}
            reference_queen = source_ship.get("special") or {}
            if (queen.get("kind") != "queen" or
                    reference_queen.get("kind") != "queen"):
                raise ValueError("policy Queen needs a real source-matched Queen special")
            spawn = queen.get("spawn") or {}
            reference_spawn = reference_queen.get("spawn") or {}
            minion = spawn.get("minion") or {}
            reference_minion = reference_spawn.get("minion") or {}
            weapon = minion.get("special_weapon") or {}
            reference_weapon = reference_minion.get("special_weapon") or {}
            if (not all(isinstance(item, dict) for item in
                        (minion, reference_minion, weapon, reference_weapon)) or
                    not isinstance(reference_weapon.get("observation"), dict) or
                    type(reference_minion.get("observed_weapon_type")) is not int):
                raise ValueError("policy Queen needs verified child Bomb observation data")
            def physical_minion(source_minion):
                physical = copy.deepcopy(source_minion)
                # Group observation and capacity are not copied. Source
                # gameplay chooses the *real* capacity; a policy's example
                # limit must never silently change that physical battle.
                physical.pop("observed_weapon_type", None)
                physical.pop("max_living_ships_per_side", None)
                physical["special_weapon"].pop("observation", None)
                return physical
            if physical_minion(minion) != physical_minion(reference_minion):
                raise ValueError("policy Queen child Bomb and physical hull differ from reference")
            minion["observed_weapon_type"] = reference_minion["observed_weapon_type"]
            weapon["observation"] = copy.deepcopy(reference_weapon["observation"])
        if ship.get("special_weapon") is not None:
            reference = source_ship.get("special_weapon") or {}
            physical = ship["special_weapon"]
            observation = reference.get("observation")
            # A Bomb's observation has source-only weapon timing/value
            # fields. It is safe to borrow those from the policy archetype
            # only when the actual physical weapon, mount and trigger shapes
            # match; a matching hull class, power and slot alone do not prove
            # its authored range/aim parameters.
            physical_fields = ("slot", "power", "mount_offset",
                               "linecast_offset", "charge_range", "proximity")
            if (not isinstance(observation, dict) or
                    any(reference.get(key) != physical.get(key)
                        for key in physical_fields)):
                raise ValueError(
                    f"policy ship {ship['ship_type']} needs matching physical "
                    "Bomb weapon geometry and source-authored observation"
                )
            physical["observation"] = copy.deepcopy(observation)
        ship["policy"] = {
            "agent_id": 2_000_000 + ship["entity_id"],
            "team_id": 0 if ship["side"] == 1 else 1,
            "quarter_turns": 0 if ship["side"] == 1 else 1,
            "movement_disabled": False,
        }
        if ship["entity_id"] not in deferred_reinforcement_ships:
            active[ship["side"]] += 1
    if not all(active.values()):
        raise ValueError(
            "native MA-POCA needs an initially deployed source-backed policy "
            "ship on both sides; "
            f"available: {sorted(policies)}"
        )
    for squad in scene["squads"]:
        squad["user_controlled"] = False
        squad["can_accept_input"] = False
        squad.pop("hotkey_number", None)
        squad.pop("original_squad_count", None)
    scene.pop("local_player_side", None)
    fleet = {
        side: sum(ship["max_tsv"] for ship in scene["ships"]
                  if ship["side"] == side and ship.get("persistent_fleet"))
        for side in (1, 2)
    }
    if min(fleet.values()) <= 0:
        raise ValueError("policy requires both sides' positive persistent fleet TSV")
    mining = sum(max(1, obj["health"]) for obj in scene.get("mining_asteroids", []))
    objects = sum(max(1, obj["max_health"]) for obj in scene.get("map_objects", []))
    assets = Path(__file__).resolve().parents[1] / "assets"
    boxes = {
        obj["name"]: obj["authored_health"]
        for obj in load_json(assets / "box-obstacle-colliders.json")["obstacles"]
    }
    polygons = load_json(assets / "polygon-obstacle-colliders.json")["obstacles"]
    if len(polygons) != 1:
        raise ValueError("ambiguous authored native polygon obstacle value")
    layout = scene.get("layout", {})
    objects += sum(max(1, tank["max_health"]) for tank in layout.get("add_fire_tanks", []))
    statics = 0
    for placement in layout.get("add_static_boxes", []):
        name = placement["prefab_name"]
        if name not in boxes:
            raise ValueError(f"unknown static box archetype {name!r}")
        health = placement.get("authored_health")
        statics += max(1, boxes[name] if health is None else health)
    for placement in layout.get("add_static_polygons", []):
        health = placement.get("authored_health")
        statics += max(1, polygons[0]["authored_health"] if health is None else health)
    statics += sum(max(1, circle.get("authored_health", 1))
                   for circle in layout.get("add_static_circles", []))
    scene["policy_episode"] = {
        "episode_number": 1,
        "bee_starting_tsv": fleet[1],
        "human_starting_tsv": fleet[2],
        "timeout_seconds": round(args.minutes * 60 - 10 * scene["fixed_dt_seconds"], 4),
        "discovery_baselines": [
            [fleet[2], mining, statics, objects],
            [fleet[1], mining, statics, objects],
        ],
        "movement_disabled_by_team": [False, False],
    }
    # Script only ordinary non-policy squads, never compete with a learner.
    policy_members = {
        ship["entity_id"] for ship in scene["ships"] if "policy" in ship
    }
    policy_squads = {
        squad["item_id"] for squad in scene["squads"]
        if any(member in policy_members for member in squad["members"])
    }
    run["levels"][0]["scripted_queues"] = [
        order for order in run["levels"][0].get("scripted_queues", [])
        if order["squad_item_id"] not in policy_squads
    ]
    # A policy session must not leave the original player's untrained
    # ships immobilized merely because those classes have no matching v26
    # policy. Give every non-policy squad the same native command orders
    # as an ordinary AI skirmish; trained squads retain exclusive control.
    # A pre-existing authored queue (including deferred/event activation)
    # always wins over default behavior.
    ships_by_id = {ship["entity_id"]: ship for ship in scene["ships"]}
    already_scripted = {
        queue["squad_item_id"] for queue in run["levels"][0]["scripted_queues"]
        if queue.get("orders")
    }
    has_beehive = {
        side: any(ship["side"] == side and ship["ship_type"] == 2
                  for ship in scene["ships"])
        for side in (1, 2)
    }
    for squad_index, squad in enumerate(scene["squads"]):
        squad_id = squad["item_id"]
        if (squad_id in already_scripted or squad_id in policy_squads or
                squad_id not in fallback_owners):
            continue
        members = [ships_by_id[ship_id] for ship_id in squad["members"]]
        if not members or any("policy" in ship for ship in members):
            continue
        orders = native_scripted_squad_orders(
            scene, members, squad_index,
            getattr(args, "ai_tactics", "aggressive"),
            has_beehive[squad["side"]],
            run["levels"][0],
        )
        queue = {
            "squad_item_id": squad_id,
            "repeat": native_scripted_queue_repeats(
                orders, run["levels"][0],
            ),
            "orders": orders,
        }
        if any(ship["entity_id"] in deferred_reinforcement_ships
               for ship in members):
            if not all(ship["entity_id"] in deferred_reinforcement_ships
                       for ship in members):
                raise ValueError("scripted squad cannot mix deployed and deferred hulls")
            queue["activation"] = {"kind": "on_deployment"}
        run["levels"][0]["scripted_queues"].append(queue)

    # An initially deployed mobile, armed ship which the source scene
    # assigns to a human cannot lose its command owner merely because
    # no source-compatible policy archetype exists. Reject that hidden
    # training/gameplay divergence rather than training against a frozen
    # combatant. Carrier-family autonomous child actors are controlled
    # by their parent runtime, and passive support hulls need no orders.
    scripted_squads = {
        queue["squad_item_id"]
        for queue in run["levels"][0]["scripted_queues"]
        if queue.get("orders")
    }
    ships_by_id = {ship["entity_id"]: ship for ship in scene["ships"]}
    for squad in scene["squads"]:
        if squad["item_id"] in scripted_squads:
            continue
        for ship_id in squad["members"]:
            ship = ships_by_id[ship_id]
            if ship_id in scripted_reinforcement_ships or "policy" in ship:
                continue
            special = ship.get("special")
            automated_child = (
                ship.get("drone_carrier_id") is not None or
                isinstance(special, dict) and
                special.get("kind") == "striker" and
                special.get("carrier_id") is not None
            )
            if (ship.get("base_speed", 0) > 0 and
                    (ship.get("turrets") or ship.get("special_weapon")) and
                    not automated_child):
                raise ValueError(
                    f"native ship {ship_id} is an armed mobile combatant "
                    "without a source policy or a scripted squad command"
                )
    run["levels"][0]["scene"] = "battle.policy.scene.json"
    period_overrides = getattr(args, "decision_period_by_model_slot", ())
    if period_overrides:
        run["levels"][0]["decision_period_by_model_slot"] = {
            str(slot): period for slot, period in period_overrides
        }
    run["run_id"] += "-policy"
    return scene, run


def fleet_template(value: str) -> tuple[int, int]:
    """SOURCE_SIDE:SHIP_TYPE, uniquely identifying a complete native source."""
    if not re.fullmatch(r"[12]:\d+", value):
        raise argparse.ArgumentTypeError("--fleet-template requires SIDE:TYPE")
    side, kind = map(int, value.split(":"))
    if not 0 <= kind < 24:
        raise argparse.ArgumentTypeError("fleet template type must be in 0..23")
    return side, kind


def decision_period_override(value: str) -> tuple[int, int]:
    """Parse one trainable model-slot decision period override."""
    match = re.fullmatch(r"\s*(\d+)\s*:\s*(\d+)\s*", value)
    if match is None:
        raise argparse.ArgumentTypeError(
            "decision period override requires MODEL_SLOT:POSITIVE_PERIOD"
        )
    slot, period = map(int, match.groups())
    if slot > 0xFFFFFFFF or not 1 <= period <= 0xFFFFFFFF:
        raise argparse.ArgumentTypeError(
            "model slot must be uint32 and decision period must be positive uint32"
        )
    return slot, period


def battle_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_dir", type=Path,
                        help="new directory for a complete playable native battle")
    parser.add_argument("--bees", type=fleet, default=fleet("21:4,18:1"),
                        help="side 1 fleet, TYPE:COUNT comma-separated")
    parser.add_argument("--humans", type=fleet, default=fleet("13:4,10:1"),
                        help="side 2 fleet, TYPE:COUNT comma-separated")
    parser.add_argument("--control", choices=("bees", "humans", "both", "none"),
                        default="bees", help="which sides have player input authority")
    parser.add_argument("--host-side", type=int, choices=(1, 2),
                        help="local host window side when both sides are controlled")
    parser.add_argument("--squad-sizes", action="append", default=[],
                        type=squad_sizes, metavar="SIDE:TYPE:SIZE[,SIZE...]",
                        help="preserve original individually authored squad sizes for initially deployed non-Carrier ships")
    parser.add_argument("--fleet-template", action="append", type=fleet_template,
                        dest="fleet_templates", default=[], metavar="SIDE:TYPE",
                        help="full-health authored reserve class for later campaign rewards, not a battle combatant")
    parser.add_argument("--hivemind-run", type=Path,
                        help="existing authenticated native run whose fresh, real HiveMind connection is reused for server-owned AI squads")
    parser.add_argument("--hivemind-opponent-id", type=int,
                        help="original server opponent identity (required with --hivemind-run)")
    parser.add_argument("--hivemind-second-opponent-id", type=int,
                        help="distinct Human faction server opponent when --control none and both sides belong to one authentic HiveMind Game")
    parser.add_argument("--hivemind-initial-delay-seconds", type=int,
                        help="source-authored HiveMind initial command delay (required with --hivemind-run)")
    parser.add_argument("--ai-tactics",
                        choices=("aggressive", "circle", "right-swipe",
                                 "left-swipe", "in-and-out", "mixed"),
                        default="aggressive",
                        help="autonomous armed squads' native command strategy (default: aggressive); specialists retain their own actions")
    parser.add_argument("--title", default="Custom Native Battle")
    parser.add_argument("--map-background",
                        choices=("pluto", "neptune", "titania", "uranus"),
                        help="authored original Map.SpriteRenderer for the native game window, independent of soundtrack, physics and training")
    parser.add_argument("--seed", type=int, default=12345)
    parser.add_argument("--minutes", type=int, default=4)
    parser.add_argument("--no-game-timeout", action="store_true",
                        help="preserve Unity Stage.TimeoutTime's int.MaxValue-second default (non-policy gameplay only)")
    parser.add_argument("--objective", choices=(
                        "elimination", "survival", "extraction",
                        "escort", "demolition", "target_ship"),
                        default="elimination",
                        help="native elimination, defense, extraction, escort, physical demolition or named-ship hunt")
    parser.add_argument("--objective-side", type=int, choices=(1, 2),
                        help="objective faction; defaults to local player side")
    parser.add_argument("--protect-type", type=int,
                        help="survival only: authored ship type to defend (first instance)")
    parser.add_argument("--survive-seconds", type=float,
                        help="survival only: survival duration (default: battle duration)")
    parser.add_argument("--extraction-center", type=float, nargs=2,
                        help="extraction or escort: world X Y (default: enemy home)")
    parser.add_argument("--extraction-radius", type=float, default=15,
                        help="extraction or escort: activation distance before exit trigger appears")
    parser.add_argument("--extraction-half-extents", type=float, nargs=2,
                        default=[5.0, 5.0],
                        help="extraction or escort: trigger half-width and half-height; Uranus II uses 25 128")
    parser.add_argument("--extraction-layer", type=int, default=19,
                        help="extraction or escort: source collision layer; Uranus II's exit uses 20")
    parser.add_argument("--retreat-on-exit", action="store_true",
                        help="extraction only: withdraw surviving fleet ships without military victory, as in Uranus II")
    parser.add_argument("--escort-type", type=int,
                        help="escort only: mobile ship type to deliver (otherwise prefers Scout)")
    parser.add_argument("--escort-seconds", type=float,
                        help="escort only: delivery deadline (default: battle duration)")
    parser.add_argument("--target-ship-type", type=int,
                        help="target_ship only: physical enemy ship class (default: first deployed commandable hull)")
    parser.add_argument("--demolition-target", type=int,
                        help="demolition only: physical MapObject entity ID (required when ambiguous)")
    parser.add_argument("--demolition-seconds", type=float,
                        help="demolition only: deadline to destroy target (default: battle duration)")
    parser.add_argument("--spacing", type=float, default=24)
    parser.add_argument("--reinforcement", action="append", default=[],
                        type=reinforcement, dest="reinforcements",
                        help="defer source ships at SECONDS:SIDE:TYPE:COUNT[:SPAWNX:SPAWNY:ENTRYX:ENTRYY]; repeat in time order")
    parser.add_argument("--reinforcement-on-death", action="append", default=[],
                        type=death_reinforcement, dest="death_reinforcements",
                        help="deploy when an initially active ship dies: TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE:COUNT")
    parser.add_argument("--reinforcement-on-damage", action="append", default=[],
                        type=death_reinforcement, dest="damage_reinforcements",
                        help="deploy when a living authored ship takes effective damage: TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE:COUNT")
    parser.add_argument("--reinforcement-on-cue", action="append", default=[],
                        type=cue_reinforcement, dest="cue_reinforcements",
                        metavar="CUE:SIDE:TYPE:COUNT",
                        help="deploy when the authored Level emits an actual Titania mission cue")
    parser.add_argument("--reinforcement-on-physical-event",
                        action="append", default=[],
                        type=physical_event_wave, dest="physical_reinforcements",
                        metavar="EVENT:ENTITY_ID:SIDE:TYPE:COUNT",
                        help="deploy physical squads when a real MapObject is destroyed or an ore body depleted")
    parser.add_argument("--activate-on-physical-event",
                        action="append", default=[],
                        type=physical_event_order, dest="physical_commands",
                        metavar="EVENT:ENTITY_ID:SIDE:TYPE",
                        help="arm existing AI orders on a real authored object's destruction/depletion")
    parser.add_argument("--reinforcement-on-ship-exit",
                        action="append", default=[], type=ship_exit_wave,
                        dest="exit_reinforcements",
                        metavar="extract|warp:TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE:COUNT",
                        help="deploy only after a mobile source ship actually extracts or enters its WarpGate")
    parser.add_argument("--activate-on-ship-exit",
                        action="append", default=[], type=ship_exit_order,
                        dest="exit_commands",
                        metavar="extract|warp:TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE",
                        help="begin existing AI squad orders when a named source ship physically exits")
    parser.add_argument("--activate-on-cue", action="append", default=[],
                        type=cue_order, dest="cue_commands",
                        metavar="CUE:SIDE:TYPE",
                        help="start the existing scripted orders of deployed AI squads when a mission cue fires")
    parser.add_argument("--activate-on-death", action="append", default=[],
                        type=death_order, dest="death_commands",
                        metavar="TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE",
                        help="start initially deployed AI squad orders when an authored ship is destroyed")
    parser.add_argument("--activate-on-damage", action="append", default=[],
                        type=death_order, dest="damage_commands",
                        metavar="TRIGGER_SIDE:TRIGGER_TYPE:SIDE:TYPE",
                        help="start AI squad orders after real damage to an initially deployed ship")
    parser.add_argument("--campaign-dialogue",
                        choices=tuple(CAMPAIGN_CUES),
                        help="enable existing Titania mission dialogue and event cues")
    parser.add_argument("--under-heavy-fire", action="store_true",
                        help="Beenoculars briefing variant when the base is under heavy fire")
    parser.add_argument("--fog", action="store_true",
                        help="use the authoritative native player fog system")
    parser.add_argument("--collision-asteroid-interval", type=int, nargs=2,
                        metavar=("MIN_SECONDS", "MAX_SECONDS"),
                        help="enable real source collision asteroids using the shared Level timer; "
                             "spawn interval in original integer seconds, 1..3600")
    parser.add_argument("--initial-collision-asteroids", type=int, default=0,
                        help="start the same physical Level with 0..4096 real source "
                             "collision asteroids, before the first player/policy observation")
    parser.add_argument("--empty-map", action="store_true",
                        help="omit source mining resources, static boxes and map objects")
    parser.add_argument("--arena-size", type=float,
                        help="with --empty-map: square physical arena in 4-unit steps (64..4000), including source-sized trigger borders")
    parser.add_argument("--static-box", action="append", type=static_box,
                        dest="static_boxes", default=[],
                        metavar="PREFAB:X:Y:SCALE_X:SCALE_Y[:DEGREES]",
                        help="place an authentic scaled source StaticObstacle; repeatable, also available for trainable battles")
    parser.add_argument("--lethal-static-box", action="append", type=lethal_static_box,
                        dest="lethal_static_boxes", default=[],
                        metavar="PREFAB:X:Y:SCALE_X:SCALE_Y[:DEGREES]",
                        help="place an authenticated source static collider with Unity KillsShipsOnContact enabled")
    parser.add_argument("--static-polygon", action="append", type=static_polygon,
                        dest="static_polygons", default=[],
                        metavar="X:Y:SCALE_X:SCALE_Y[:DEGREES]",
                        help="place the verified concave Polygon Obstacle with nonuniform scaling; repeatable")
    parser.add_argument("--lethal-static-polygon", action="append", type=lethal_static_polygon,
                        dest="lethal_static_polygons", default=[],
                        metavar="X:Y:SCALE_X:SCALE_Y[:DEGREES]",
                        help="place an authentic lethal concave source StaticObstacle")
    parser.add_argument("--static-circle", action="append", type=static_circle,
                        dest="static_circles", default=[],
                        metavar="X:Y:RADIUS:LAYER[:OFFSET_X:OFFSET_Y:DEGREES]",
                        help="author an exact circular static collider without Unity; repeatable")
    parser.add_argument("--lethal-static-circle", action="append", type=lethal_static_circle,
                        dest="lethal_static_circles", default=[],
                        metavar="X:Y:RADIUS:LAYER[:OFFSET_X:OFFSET_Y:DEGREES]",
                        help="author a lethal circular static collider; repeatable")
    parser.add_argument("--map-border", action="append", type=static_box,
                        dest="map_borders", default=[],
                        metavar="PREFAB:X:Y:SCALE_X:SCALE_Y[:DEGREES]",
                        help="place a verified original MapBorder with explicit collider scaling")
    parser.add_argument("--mining-asteroid", action="append", type=mining_placement,
                        dest="mining_asteroids", default=[],
                        metavar="SOURCE_ID:X:Y",
                        help="clone the real physical collider, layer and durability of a named source mining asteroid at a new map location")
    parser.add_argument("--map-object", action="append", type=mining_placement,
                        dest="map_objects", default=[],
                        metavar="SOURCE_ID:X:Y",
                        help="clone a verified source Fire Tank and its linked physical static obstacle at a new position")
    parser.add_argument("--lethal-borders", action="store_true",
                        help="with --arena-size: make physical border contact immediately damage/kill ships in both gameplay and training")
    parser.add_argument("--trainable", action="store_true",
                        help="also author a matching native MA-POCA policy scene and run")
    parser.add_argument("--decision-period-by-model-slot", action="append",
                        type=decision_period_override, default=[],
                        metavar="SLOT:PERIOD",
                        help="trainable run only: override a verified model slot's fixed-step decision period; repeatable")
    parser.add_argument("--policy-reinforcements", action="store_true",
                        help="with --trainable, enroll supported authored reinforcement ships "
                             "into their actual policy teams only on physical deployment "
                             "(otherwise they retain scripted AI)")
    parser.add_argument("--policy-archetypes", type=Path,
                        default=EXAMPLES / "native-queen.policy.scene.json",
                        help="existing native policy ship, Queen minion and Bomb observation definitions")
    parser.add_argument("--source-scene", type=Path,
                        default=EXAMPLES / "native-queen.scene.json",
                        help="native game scene supplying exact per-side ship archetypes")
    parser.add_argument("--archetype-scene", type=Path, action="append",
                        dest="archetype_scenes", default=[],
                        help="additional complete native source scene for new ship types, without copying its gameplay or terrain")
    parser.add_argument("--source-run", type=Path,
                        default=EXAMPLES / "native-skirmish.run.json",
                        help="paired native run with the same map/physics asset matrix")
    return parser


def main() -> None:
    parser = battle_parser()
    args = parser.parse_args()
    if args.hivemind_run is None and (
            args.hivemind_opponent_id is not None or
            args.hivemind_second_opponent_id is not None or
            args.hivemind_initial_delay_seconds is not None):
        parser.error("HiveMind opponents and original command delay require --hivemind-run")
    if args.policy_reinforcements and not args.trainable:
        parser.error("--policy-reinforcements requires --trainable")
    if args.decision_period_by_model_slot and not args.trainable:
        parser.error("--decision-period-by-model-slot requires --trainable")
    slots = [slot for slot, _ in args.decision_period_by_model_slot]
    if len(slots) != len(set(slots)):
        parser.error("--decision-period-by-model-slot may specify each model slot once")
    if args.under_heavy_fire and args.campaign_dialogue != "titania-beenoculars":
        parser.error("--under-heavy-fire requires --campaign-dialogue titania-beenoculars")
    if args.lethal_borders and args.arena_size is None:
        parser.error("--lethal-borders requires --arena-size")
    if args.objective != "survival" and (
            args.protect_type is not None or args.survive_seconds is not None):
        parser.error("--protect-type and --survive-seconds require --objective survival")
    if args.objective not in ("extraction", "escort") and (
            args.extraction_center is not None or args.extraction_radius != 15 or
            args.extraction_half_extents != [5.0, 5.0] or
            args.extraction_layer != 19):
        parser.error("extraction settings require --objective extraction or escort")
    if args.retreat_on_exit and (args.objective != "extraction" or args.trainable):
        parser.error("--retreat-on-exit requires a non-training extraction battle")
    if args.objective != "escort" and (
            args.escort_type is not None or args.escort_seconds is not None):
        parser.error("--escort-type and --escort-seconds require --objective escort")
    if args.objective != "demolition" and (
            args.demolition_target is not None or args.demolition_seconds is not None):
        parser.error("--demolition-target and --demolition-seconds require --objective demolition")
    if args.target_ship_type is not None and (
            args.objective != "target_ship" or not 0 <= args.target_ship_type < 24):
        parser.error("--target-ship-type needs --objective target_ship and a source class 0..23")
    try:
        scene, run, library = author(args)
        policy = None
        if args.trainable:
            # Share the fleet converter's exact deferred-roster contract,
            # rather than enrolling a ship before its real reinforcement
            # squad and physical body exist in the native Level.
            from prepare_fleet_training import (
                deferred_reinforcement_ships, verify_same_battle,
            )
            reserved = deferred_reinforcement_ships(
                scene, run,
                require_scripted_fallback=not args.policy_reinforcements,
            )
            args.deferred_reinforcement_ship_ids = reserved
            args.scripted_reinforcement_ship_ids = (
                set() if args.policy_reinforcements else reserved
            )
            policy = author_policy_scene(scene, run, args)
            verify_same_battle(scene, run, policy[0], policy[1])
        output = args.output_dir.resolve()
        output.mkdir(parents=True, exist_ok=False)
        documents = [
            ("battle.scene.json", scene),
            ("battle.run.json", run),
            ("library.json", library),
        ]
        if policy is not None:
            documents.extend([
                ("battle.policy.scene.json", policy[0]),
                ("battle.policy.run.json", policy[1]),
            ])
        for name, document in documents:
            (output / name).write_text(
                json.dumps(document, indent=2, ensure_ascii=False) + "\n",
                encoding="utf-8",
            )
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(2, f"native battle authoring failed: {error}\n")
    print(json.dumps({
        "kind": "native_battle_authored",
        "title": scene["level_name"],
        "directory": str(output),
        "run": str(output / "battle.run.json"),
        "library": str(output / "library.json"),
        "ships": len(scene["ships"]),
        "squads": len(scene["squads"]),
        "player_sides": sorted({s["side"] for s in scene["squads"]
                                if s["user_controlled"]}),
        "fixed_rounds": run["max_rounds"],
        "objective": args.objective,
        "decision_period_by_model_slot": dict(sorted(
            getattr(args, "decision_period_by_model_slot", ())
        )),
        "ai_tactics": args.ai_tactics,
        "arena_size": args.arena_size,
        "physical_map_borders": 4 if args.arena_size is not None else 0,
        "lethal_map_borders": args.lethal_borders,
        "reinforcement_waves": len(run["levels"][0].get("reinforcements", [])),
        "campaign_dialogue": args.campaign_dialogue,
        "cue_reinforcements": len(args.cue_reinforcements),
        "cue_command_activations": len(args.cue_commands),
        "death_command_activations": len(args.death_commands),
        "damage_command_activations": len(args.damage_commands),
        "damage_reinforcements": len(args.damage_reinforcements),
        "physical_event_reinforcements": len(args.physical_reinforcements),
        "physical_event_command_activations": len(args.physical_commands),
        "ship_exit_reinforcements": len(args.exit_reinforcements),
        "ship_exit_command_activations": len(args.exit_commands),
        "reserve_fleet_templates": [
            {"side": ship["side"], "ship_type": ship["ship_type"]}
            for ship in scene.get("fleet_templates", [])
        ],
        "supplemental_archetype_scenes": [
            str(path.resolve()) for path in args.archetype_scenes
        ],
        "reinforcement_ships": (
            sum(wave[3] for wave in args.reinforcements) +
            sum(wave[4] for wave in args.death_reinforcements) +
            sum(wave[4] for wave in args.damage_reinforcements) +
            sum(wave[3] for wave in args.cue_reinforcements) +
            sum(wave[4] for wave in args.physical_reinforcements) +
            sum(wave[5] for wave in args.exit_reinforcements)
        ),
        "native_policy_run": (str(output / "battle.policy.run.json")
                              if args.trainable else None),
    }, sort_keys=True))


if __name__ == "__main__":
    main()
