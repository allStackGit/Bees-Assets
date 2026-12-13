#!/usr/bin/env python3
"""Import original Challenge level fleets into the shared native Bees game.

Offline source authoring only; all physics, weapons, AI and checkpoints use
the existing author-battle and single authoritative Rust CombatWorld.
Unknown source contracts fail before the output directory is created.
"""
import argparse
from collections import Counter, defaultdict, deque
import copy
import importlib.util
import json
import math
from pathlib import Path
import tempfile

ROOT = Path(__file__).resolve().parents[2]
LEVELS = ROOT / "Scripts/Data/challenge_levels.json"
ENVIRONMENT = ROOT / "native/assets/unity-freeplay-environment.json"
MAPS = ROOT / "native/assets/unity-freeplay-maps.json"
HULLS = ROOT / "native/assets/unity-freeplay-hulls.json"
SOURCE_CARRIER_SCENE = ROOT / "native/examples/native-queen.scene.json"
SOURCE_RUN = ROOT / "native/examples/native-skirmish.run.json"
NAMES = ("Barge", "Beacon", "Beehive", "Bumblebee", "CarpenterBee", "Carrier",
         "Cruiser", "Dreadnought", "Drone", "Factory", "FireBarge", "Flagship",
         "Frigate", "Gunship", "Honeybee", "Hornet", "Leafcutter", "Queen",
         "Scout", "Striker", "WarpGate", "Wasp", "YellowJacket", "HumanTarget")
KINDS = {name: idx for idx, name in enumerate(NAMES)}
KINDS.update({"Yellow Jacket": 22, "Carpenter Bee": 4, "Fire Barge": 10})

def xy(value, label):
    if not isinstance(value, dict) or set(value) != {"x", "y"}:
        raise ValueError(f"{label} must contain original x/y coordinates")
    out = [value["x"], value["y"]]
    if any(type(v) not in (int, float) or not math.isfinite(v) for v in out):
        raise ValueError(f"{label} coordinates must be finite")
    return out

def source_boolean(level, field):
    value = level.get(field)
    if type(value) is bool:
        return value
    if value == "True":
        return True
    if value == "False":
        return False
    raise ValueError(f"original Challenge {field} must be a saved Unity boolean")

def original_level(document, number):
    levels = document.get("Levels") if isinstance(document, dict) else None
    if not isinstance(levels, list) or len(levels) != 10 or sorted(
            x.get("Id", -1) for x in levels) != list(range(10)):
        raise ValueError("source must contain the original ten Challenge Levels")
    level = next(x for x in levels if x["Id"] == number)
    if level.get("Side") != 1 or level.get("EnemyExistingSquads") != [] or (
            level.get("EnemyReinforcementsOption") != 0):
        raise ValueError("unsupported original enemy reinforcement/reuse setting")
    if level.get("AsteroidOption") not in (0, 1, 2, 3):
        raise ValueError("unrecognized original Challenge collision-asteroid option")
    if type(level.get("MapIndex")) is not int or not 0 <= level["MapIndex"] <= 3:
        raise ValueError("original Challenge map requires Pluto, Neptune, Titania or Uranus")
    if level.get("Mining") != 0 or not isinstance(level.get("EnemySquads"), list):
        raise ValueError("unsupported Challenge resource/squad contract")
    if level.get("Obstacles") not in ("", "No"):
        raise ValueError("Challenge requires an unsupported named obstacle layout")
    if type(level.get("SupplyCapacity")) is not int or level["SupplyCapacity"] <= 0:
        raise ValueError("invalid original Challenge supply capacity")
    return level

def import_enemy(scene, run, level):
    original = level["EnemySquads"]
    bees = [s for s in scene["ships"] if s["side"] == 1]
    by_type = defaultdict(deque)
    for ship in bees:
        by_type[ship["ship_type"]].append(ship)
    old = [s for s in scene["squads"] if s["side"] == 1]
    other = [s for s in scene["squads"] if s["side"] != 1]
    old_ids = {s["item_id"] for s in old}
    initial_queues = run["levels"][0].get("scripted_queues", [])
    ai_by_type = {}
    ship_type = {ship["entity_id"]: ship["ship_type"] for ship in bees}
    for queue in initial_queues:
        squad = next((s for s in old if s["item_id"] == queue["squad_item_id"]), None)
        if squad:
            for member in squad["members"]:
                ai_by_type.setdefault(ship_type[member], queue)
    queues = [q for q in initial_queues if q["squad_item_id"] not in old_ids]
    if not old or not other:
        raise ValueError("Challenge needs both authored physical factions")
    first = min(old_ids)
    if first + len(original) >= min(s["item_id"] for s in other):
        raise ValueError("source enemy squads exceed the reserved native squad identity range")
    groups = []
    for ordinal, source in enumerate(original):
        if source.get("Side") != 1 or not source.get("Ships"):
            raise ValueError("source Challenge squad lacks Bee FleetShips")
        anchor = xy(source.get("StartingPosition"), "Challenge squad")
        members = []
        classes = []
        for source_ship in source["Ships"]:
            kind = KINDS.get(source_ship.get("ShipType"))
            if kind is None or not by_type[kind]:
                raise ValueError(f"missing authentic native ship archetype: {source_ship.get('ShipType')}")
            ship = by_type[kind].popleft()
            offset = xy(source_ship.get("Offset"), "Challenge ship offset")
            position = [anchor[j] + offset[j] for j in (0, 1)]
            if any(not scene["bounds"]["min"][j] <= position[j] <=
                   scene["bounds"]["max"][j] for j in (0, 1)):
                raise ValueError("source Challenge enemy ship lies outside the supplied original map")
            ship["position"] = position
            ship["formation_offset"] = offset
            members.append(ship["entity_id"])
            classes.append(kind)
        # Preserve the original server Game.shootingStratTypes IDs.
        # Challenge VIII's six-Bumblebee squad uses Most Powerful (7),
        # while the other original saved enemy squads use First Seen (1).
        # Reject unknown source values instead of defaulting silently.
        strategy = {"First Seen": 1, "Most Powerful": 7}.get(
            source.get("ChosenShootingStrategy"),
        )
        if strategy is None:
            raise ValueError("unknown original Challenge shooting-priority contract")
        matching = bool(source.get("IsMatchingSpeed", False))
        group = {"item_id": first + ordinal, "side": 1,
                 "members": members, "shooting_strategy_id": strategy,
                 "user_controlled": False, "can_accept_input": False,
                 "cease_fire": bool(source.get("CeaseFire", False))}
        if matching:
            group["matching_speed"] = min(
                ship["base_speed"] for ship in bees if ship["entity_id"] in members)
        groups.append(group)
        if classes[0] in ai_by_type:
            template = ai_by_type[classes[0]]
            queues.append({"squad_item_id": group["item_id"],
                           "repeat": template.get("repeat", False),
                           "orders": copy.deepcopy(template["orders"])})
    if any(by_type.values()):
        raise ValueError("generated Challenge fleet contains unassigned enemies")
    scene["squads"] = groups + other
    run["levels"][0]["scripted_queues"] = queues
    return len(groups), sum(len(s["members"]) for s in groups)

def original_obstacles(scene, level):
    obstacles = level.get("ObstacleList") or []
    if level["Obstacles"] == "No" and obstacles:
        raise ValueError("disabled original obstacle mode cannot have placements")
    if not obstacles:
        if level["Obstacles"] == "":
            # Unity's source random obstacle mode uses the native world's
            # Unity-compatible random stream and the same obstacle prefab
            # geometry. An empty list with an empty mode string means random
            # terrain; "No" means no terrain.
            scene["randomize_static_obstacles"] = True
        return 0
    layout = scene.setdefault("layout", {})
    if layout.get("add_static_boxes") or layout.get("add_static_polygons"):
        raise ValueError("original Challenge scene contains unrelated static obstacles")
    largest = max([s["entity_id"] for s in scene["ships"]] +
                  [s.get("special_weapon", {}).get("weapon_id", 0)
                   for s in scene["ships"]], default=0)
    placed = []
    for index, item in enumerate(obstacles):
        pos = xy(item.get("Position"), "Challenge obstacle")
        size = xy(item.get("Scale"), "Challenge obstacle size")
        if min(size) <= 0:
            raise ValueError("original Challenge obstacle has invalid scale")
        hx, hy = size[0] / 2, size[1] / 2
        placed.append({
            "entity_id": largest + index + 1,
            "prefab_name": "_Obstacle", "position": pos,
            "rotation_degrees": 0.0,
            "local_corners": [[-hx, -hy], [hx, -hy], [hx, hy], [-hx, hy]],
        })
    layout["add_static_boxes"] = placed
    return len(placed)

def builder_module():
    path = Path(__file__).with_name("author-battle.py")
    spec = importlib.util.spec_from_file_location("bees_author_battle", path)
    if spec is None or spec.loader is None:
        raise ValueError("canonical native battle author is missing")
    import sys
    sys.path.insert(0, str(path.parent))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod

def source_stage_asteroid_rates():
    """Read the imported Unity Stage cadence used by the source challenge levels."""
    environment = json.loads(ENVIRONMENT.read_text(encoding="utf-8"))
    collision = environment.get("collision_asteroids") if isinstance(environment, dict) else None
    minimum = collision.get("minimum_seconds") if isinstance(collision, dict) else None
    maximum = collision.get("maximum_seconds") if isinstance(collision, dict) else None
    if (type(minimum) is not int or type(maximum) is not int or
            not 1 <= minimum <= maximum <= 3600):
        raise ValueError("native source environment has invalid Unity Stage asteroid cadence")
    return minimum, maximum

def source_challenge_scene(level):
    """Build the physical map from checked-in Unity MapData and hull assets.

    The only scene template retained is the authenticated Carrier deck
    family. All ordinary ships come from the imported Unity FreePlay hull
    catalog, and every map bound, home and border comes from the original
    four-map source catalog.
    """
    maps = json.loads(MAPS.read_text(encoding="utf-8"))
    map_index = level["MapIndex"]
    if not isinstance(maps, list) or len(maps) != 4 or not 0 <= map_index < len(maps):
        raise ValueError("native source map catalog must define the four original planets")
    source_map = maps[map_index]
    expected_name = ("pluto", "neptune", "titania", "uranus")[map_index]
    bounds = source_map.get("bounds_max")
    homes = (source_map.get("player_home"), source_map.get("ai_home"))
    borders = source_map.get("borders")
    if (source_map.get("backdrop") != expected_name or
            not isinstance(bounds, list) or len(bounds) != 2 or
            any(type(value) not in (int, float) or not math.isfinite(value) or value <= 0
                for value in bounds) or
            any(not isinstance(point, list) or len(point) != 2 or
                any(type(value) not in (int, float) or not math.isfinite(value)
                    for value in point) for point in homes) or
            not isinstance(borders, list) or len(borders) != 4):
        raise ValueError(f"original {expected_name} map data is incomplete")

    scene = json.loads(SOURCE_CARRIER_SCENE.read_text(encoding="utf-8"))
    # The Queen example is only a convenient native scene envelope. Its
    # demonstration ships carry unrelated stats and would silently override
    # the checked-in Unity hull catalog as the Challenge battle's blueprints.
    # Challenge rosters and the complete Carrier hangar are supplied as
    # separate source archetypes below.
    scene["ships"] = []
    scene["squads"] = []
    scene["fleet_templates"] = []
    scene["fleet_template_squads"] = []
    scene["mining_asteroids"] = []
    scene["map_objects"] = []
    scene["map_background"] = expected_name
    scene["map_half_extents"] = source_map["half_extents"]
    scene["camera_zoom"] = source_map["camera_zoom"]
    scene["bounds"] = {"min": [-bounds[0], -bounds[1]], "max": bounds}
    # Unity MapData assigns player and AI homes by faction identity. A
    # Challenge is the Human player's career: Bees occupy side 1.
    scene["starting_positions"] = [homes[1], homes[0]]
    scene["constrain_map_borders"] = False
    scene["lethal_map_borders"] = False
    scene["layout"] = {}
    map_borders = []
    for border in borders:
        if (not isinstance(border, dict) or
                not isinstance(border.get("corners"), list) or
                len(border["corners"]) != 4):
            raise ValueError(f"original {expected_name} map has a malformed border")
        map_borders.append({
            "prefab_name": border["prefab_name"],
            "position": border["position"],
            "rotation_degrees": border["rotation_degrees"],
            "local_corners": border["corners"],
            "kills_ships_on_contact": False,
        })

    hull_source = json.loads(HULLS.read_text(encoding="utf-8"))
    hulls = hull_source.get("ships") if isinstance(hull_source, dict) else None
    if not isinstance(hulls, list) or not hulls:
        raise ValueError("Unity FreePlay hull catalog contains no source archetypes")
    if any(ship.get("side") not in (1, 2) or
           type(ship.get("ship_type")) is not int for ship in hulls):
        raise ValueError("Unity FreePlay hull catalog contains an invalid faction archetype")
    return (scene, {"native_game_schema": 1, "bee_side": 1,
                    "human_side": 2, "ships": hulls}, map_borders)

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_dir", type=Path)
    parser.add_argument("--level", type=int, required=True, choices=range(10))
    parser.add_argument("--human-fleet", required=True,
                        help="existing player FleetShips as TYPE:COUNT[,TYPE:COUNT]")
    parser.add_argument("--source-scene", type=Path,
                        help="optional native scene override; defaults to checked-in Unity map and hull data")
    parser.add_argument("--source-run", type=Path, default=SOURCE_RUN,
                        help="paired native Stage assets (default: checked-in source Stage bundle)")
    parser.add_argument("--archetype-scene", type=Path, action="append", default=[],
                        help="extra full non-policy source ship archetypes")
    parser.add_argument("--original-levels", type=Path, default=LEVELS)
    parser.add_argument("--player-identity-map", type=Path,
                        help="shared physical class/ordinal identities for a multi-stage Challenge career")
    parser.add_argument("--carrier-deck-configuration", type=Path,
                        help="Unity Configuration JSON used to author complete Carrier hangars")
    parser.add_argument("--seed", type=int, default=12345)
    parser.add_argument("--minutes", type=int,
                        help="optional finite override; original Unity Challenge has no practical Stage timeout")
    parser.add_argument("--stage-asteroid-minimum-rate", type=int,
                        help="override imported Unity Stage minimum (seconds)")
    parser.add_argument("--stage-asteroid-maximum-rate", type=int,
                        help="override imported Unity Stage maximum (seconds)")
    args = parser.parse_args()
    try:
        original = json.loads(args.original_levels.read_text(encoding="utf-8"))
        level = original_level(original, args.level)
        source_minimum, source_maximum = source_stage_asteroid_rates()
        asteroid_minimum = (source_minimum if args.stage_asteroid_minimum_rate is None
                            else args.stage_asteroid_minimum_rate)
        asteroid_maximum = (source_maximum if args.stage_asteroid_maximum_rate is None
                            else args.stage_asteroid_maximum_rate)
        author = builder_module()
        count = Counter(KINDS[ship["ShipType"]]
                        for squad in level["EnemySquads"] for ship in squad["Ships"])
        bees = ",".join(f"{kind}:{amount}" for kind, amount in sorted(count.items()))
        original_planet = ("pluto", "neptune", "titania", "uranus")[level["MapIndex"]]
        with tempfile.TemporaryDirectory(prefix="bees-challenge-source-") as temporary:
            temporary_path = Path(temporary)
            if args.source_scene is None:
                source_scene, hull_source, map_borders = source_challenge_scene(level)
                source_scene_path = temporary_path / "challenge-source.scene.json"
                hull_source_path = temporary_path / "challenge-hulls.scene.json"
                source_scene_path.write_text(json.dumps(source_scene), encoding="utf-8")
                hull_source_path.write_text(json.dumps(hull_source), encoding="utf-8")
            else:
                source_scene_path = args.source_scene.resolve()
                hull_source_path = None
                map_borders = []
            carrier_source_path = None
            if args.carrier_deck_configuration is not None:
                configuration_path = args.carrier_deck_configuration.resolve(strict=True)
                if not configuration_path.is_file() or configuration_path.is_symlink():
                    raise ValueError("Unity Carrier deck configuration must be a regular file")
                configuration = json.loads(configuration_path.read_text(encoding="utf-8-sig"))
                source_module_path = ROOT / "native/tools/author_original_campaign_scene.py"
                source_spec = importlib.util.spec_from_file_location(
                    "bees_original_campaign_source", source_module_path,
                )
                if source_spec is None or source_spec.loader is None:
                    raise ValueError("Unity Carrier source author is unavailable")
                source_module = importlib.util.module_from_spec(source_spec)
                source_spec.loader.exec_module(source_module)
                hulls = json.loads(HULLS.read_text(encoding="utf-8"))
                deck = source_module.source_carrier_deck_configuration(configuration)
                family = source_module.source_carrier_archetype(hulls, deck, 2)
                carrier_source_path = temporary_path / "challenge-carrier-family.scene.json"
                carrier_source_path.write_text(json.dumps(family), encoding="utf-8")
            options = [
                str(args.output_dir), "--bees", bees, "--humans", args.human_fleet,
                "--control", "humans", "--host-side", "2",
                "--title", f"Challenge {args.level + 1}: {level['Name']}",
                "--map-background", original_planet,
                "--source-scene", str(source_scene_path),
                "--source-run", str(args.source_run), "--seed", str(args.seed),
                "--no-game-timeout" if args.minutes is None else "--minutes",
                *([] if args.minutes is None else [str(args.minutes)]), "--spacing",
                "24",
            ]
            if level["FogOfWar"]:
                options.append("--fog")
            for path in args.archetype_scene:
                options.extend(["--archetype-scene", str(path)])
            battle_args = author.battle_parser().parse_args(options)
            battle_args.ship_identity_base = 1_000_000
            battle_args.map_borders = map_borders
            if hull_source_path is not None:
                battle_args.archetype_scenes.append(hull_source_path)
            if carrier_source_path is not None:
                battle_args.archetype_scenes.append(carrier_source_path)
            if args.player_identity_map is not None:
                identity = json.loads(args.player_identity_map.read_text(encoding="utf-8"))
                if (not isinstance(identity, dict) or
                        set(identity) != {"schema_version", "side", "types"} or
                        identity["schema_version"] != 1 or identity["side"] != 2 or
                        not isinstance(identity["types"], dict)):
                    raise ValueError("invalid shared Challenge player FleetShip identity map")
                by_type = {}
                for kind_text, ids in identity["types"].items():
                    if not isinstance(kind_text, str) or not kind_text.isdecimal():
                        raise ValueError("invalid player FleetShip class identity")
                    kind = int(kind_text)
                    if kind >= 24 or kind in by_type or not isinstance(ids, list):
                        raise ValueError("invalid player FleetShip identity mapping")
                    by_type[kind] = ids
                battle_args.authored_ship_ids = {2: by_type}
            # Preserve every saved Bee hull's source pose and squad identity.
            original_positions = defaultdict(list)
            for squad in level["EnemySquads"]:
                anchor = xy(squad.get("StartingPosition"), "Challenge source squad")
                for ship in squad["Ships"]:
                    kind = KINDS.get(ship.get("ShipType"))
                    if kind is None:
                        raise ValueError("unknown original Challenge physical ship type")
                    offset = xy(ship.get("Offset"), "Challenge source ship")
                    original_positions[kind].append([
                        anchor[axis] + offset[axis] for axis in range(2)
                    ])
            battle_args.authored_ship_positions = {1: dict(original_positions)}
            scene, run, library = author.author(battle_args)
        # This original Challenge stage selects its planet from MapIndex.
        # Map and soundtrack are separate native source properties, but
        # the original Stage chooses both from the same MapData here.
        if scene.get("map_background") != original_planet:
            raise ValueError("Challenge battle author dropped its source planetary map")
        scene["music_location"] = original_planet
        if (scene.get("mining_asteroids") or scene.get("map_objects") or
                scene.get("layout", {}).get("add_static_boxes") or
                scene.get("layout", {}).get("add_static_polygons")):
            raise ValueError("source Challenge map must contain original borders but no unrelated terrain or resources")
        scene["activate_mining"] = False
        selected_tsv = sum(ship["max_tsv"] for ship in scene["ships"] if
                           ship["side"] == 2 and ship.get("persistent_fleet"))
        if selected_tsv > level["SupplyCapacity"]:
            raise ValueError(f"player fleet costs {selected_tsv} TSV; source Challenge cap is {level['SupplyCapacity']}")
        squads, ships = import_enemy(scene, run, level)
        boxes = original_obstacles(scene, level)
        run["levels"][0]["supply_capacity"] = {
            "player_side": 2, "max_tsv": level["SupplyCapacity"]}
        run["levels"][0]["has_squad_action_box"] = source_boolean(
            level, "HasSquadActionBox")
        asteroid_option = level["AsteroidOption"]
        if asteroid_option:
            minimum = asteroid_minimum
            maximum = asteroid_maximum
            if (type(minimum) is not int or type(maximum) is not int or
                    not 1 <= minimum <= maximum <= 3600):
                raise ValueError(
                    "source Stage collision-asteroid cadence must be "
                    "1..3600 seconds with maximum at least minimum"
                )
            if asteroid_option == 2:
                minimum = max(1, minimum // 2)
                maximum = max(minimum, maximum // 2)
            elif asteroid_option == 3:
                minimum = 1
                maximum = max(minimum, maximum // 2)
            scene["activate_collision_asteroids"] = True
            run["levels"][0]["collision_asteroid_timer"] = {
                "minimum_seconds": minimum, "maximum_seconds": maximum,
            }
        run["levels"][0]["scene"] = "challenge.scene.json"
        # A failed/interrupted stage must resume the same physical fleet;
        # source Challenge progression is committed only on a terminal run.
        run["host_recovery_checkpoint"] = "native-host-checkpoint.json"
        library["games"][0]["config"] = "challenge.run.json"
        source_identity = {
            "schema_version": 1, "source_level_id": level["Id"],
            "source_name": level["Name"], "source_map_index": level["MapIndex"],
            "has_pre_level_intro": source_boolean(level, "HasPreLevelIntro"),
            "has_squad_action_box": source_boolean(level, "HasSquadActionBox"),
            "source_asteroid_option": level["AsteroidOption"],
            "source_asteroid_spawn_rates": (
                None if not asteroid_option else {
                    "minimum": asteroid_minimum,
                    "maximum": asteroid_maximum,
                }
            ),
            "original_squads": [{
                "source_id": squad["Id"], "source_name": squad["Name"],
                "native_item_id": scene["squads"][i]["item_id"],
                "original_fleet_ids": [ship["FleetId"] for ship in squad["Ships"]],
            } for i, squad in enumerate(level["EnemySquads"])],
        }
        output = args.output_dir.resolve()
        output.mkdir(parents=True, exist_ok=False)
        for name, document in (
            ("challenge.scene.json", scene),
            ("challenge.run.json", run), ("library.json", library),
            ("challenge-source.json", source_identity),
        ):
            (output / name).write_text(
                json.dumps(document, indent=2, ensure_ascii=False) + "\n",
                encoding="utf-8")
    except (OSError, ValueError, KeyError, TypeError, IndexError) as exc:
        parser.exit(2, f"original Challenge native authoring failed: {exc}\n")
    print(json.dumps({
        "kind": "native_original_challenge_authored", "level": args.level,
        "source_name": level["Name"], "source_map_index": level["MapIndex"],
        "source_supply_tsv": level["SupplyCapacity"],
        "enemy_squads": squads, "enemy_ships": ships,
        "obstacle_colliders": boxes,
        "collision_asteroid_timer": run["levels"][0].get("collision_asteroid_timer"),
        "run": str(output / "challenge.run.json"),
    }, sort_keys=True))

if __name__ == "__main__":
    main()
