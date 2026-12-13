"""Read the authoritative original mission index from Unity's source catalog."""

import json
import math
import re
from pathlib import Path


MISSION_DEFINITION = re.compile(
    r'new MissionDefinition\(\s*(\d+)\s*,\s*"([^"]+)"\s*,\s*(\d+)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)'
)


def load_original_campaign_levels(
    source_path: Path | None = None,
    canonical_map_indices: tuple[int, ...] | list[int] | None = None,
) -> tuple[dict, ...]:
    root = Path(__file__).resolve().parents[2]
    level_data_path = (source_path if source_path is not None else
                       root / "Scripts/Data/campaign_levels.json")
    try:
        level_data = json.loads(level_data_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError(f"cannot read original campaign level data: {level_data_path}") from error
    levels = level_data.get("Levels") if isinstance(level_data, dict) else None
    required_fields = {
        "Id", "Side", "Name", "MapIndex", "Obstacles", "ObstacleList",
        "AsteroidOption", "FogOfWar", "Mining", "HasPreLevelIntro",
        "HasSquadActionBox", "SupplyCapacity", "EnemyReinforcementsOption",
        "EnemyReinforcementDelay", "EnemyReinforcements", "EnemySquads",
        "EnemyExistingSquads", "EnemyReport", "UserStartingPosition",
        "AIStartingPosition",
    }
    if (not isinstance(levels, list) or len(levels) != 12 or
            (canonical_map_indices is not None and
             (len(canonical_map_indices) != 12 or any(
                 type(index) is not int or index not in range(4)
                 for index in canonical_map_indices
             ))) or
            any(not isinstance(level, dict) or not required_fields.issubset(level)
                for level in levels) or
            any(type(level[field]) is not bool for level in levels
                for field in ("HasPreLevelIntro", "HasSquadActionBox")) or
            [level["Id"] for level in levels] != list(range(12))):
        raise ValueError(
            "campaign_levels.json must contain all twelve ordered persisted campaign missions"
        )
    result = tuple(dict(level) for level in levels)
    if canonical_map_indices is not None:
        for level, map_index in zip(result, canonical_map_indices):
            # Older shared SQL rows can lag the source runtime campaign map.
            # CampaignMissionCatalog is the code-owned map authority.
            level["MapIndex"] = map_index
    return result


def load_original_campaign_catalog(
    levels_source_path: Path | None = None,
) -> tuple[dict, ...]:
    root = Path(__file__).resolve().parents[2]
    source = root / "Scripts/Levels/CampaignMissionCatalog.cs"
    rows = [
        {
            "id": int(mission_id), "name": name, "map_index": int(map_index),
            "setup_method": setup, "completion_method": completion,
            "terminal_method": terminal,
        }
        for mission_id, name, map_index, setup, completion, terminal
        in MISSION_DEFINITION.findall(source.read_text(encoding="utf-8"))
    ]
    if (len(rows) != 12 or
            [row["id"] for row in rows] != list(range(12)) or
            len({row["name"] for row in rows}) != 12 or
            any(not row["name"].strip() or row["map_index"] not in range(4)
                for row in rows)):
        raise ValueError(
            "Unity CampaignMissionCatalog must define twelve ordered, named missions on maps 0..3"
        )
    levels = (load_original_campaign_levels(
        levels_source_path, [row["map_index"] for row in rows],
    ) if levels_source_path is not None else load_original_campaign_levels())
    for index, (level, mission) in enumerate(zip(levels, rows)):
        if (type(level["Side"]) is not int or level["Side"] not in (1, 2) or
                not isinstance(level["Name"], str) or not level["Name"].strip() or
                type(level["MapIndex"]) is not int or
                level["MapIndex"] != mission["map_index"]):
            raise ValueError(
                f"campaign_levels.json mission {index} is incomplete or disagrees "
                "with CampaignMissionCatalog's canonical map"
            )
    return tuple(rows)


def _csharp_block(source: str, opening: int) -> str:
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening + 1:index]
    raise ValueError("Unity source block is not closed")


def _csharp_method_body(source: str, name: str) -> str:
    method = re.search(
        rf"\b(?:public|private|internal|protected)\s+void\s+{re.escape(name)}"
        r"\s*\([^)]*\)\s*\{", source,
    )
    if method is None:
        raise ValueError(f"Unity source method {name} is missing")
    opening = source.find("{", method.start(), method.end())
    return _csharp_block(source, opening)


def _unity_ship_type_ids(source: str) -> dict[str, int]:
    enum = re.search(r"\benum\s+ShipTypes\s*\{([^}]+)\}", source, re.S)
    if enum is None:
        raise ValueError("Unity ShipTypes enum is missing")
    ship_types = {}
    next_id = 0
    for line in enum.group(1).splitlines():
        item = line.split("//", 1)[0].strip().rstrip(",").strip()
        if not item:
            continue
        parsed = re.fullmatch(r"([A-Za-z_]\w*)\s*(?:=\s*(\d+))?", item)
        if parsed is None:
            raise ValueError("Unity ShipTypes enum contains an unsupported entry")
        name, explicit_id = parsed.groups()
        ship_id = int(explicit_id) if explicit_id is not None else next_id
        if name in ship_types or ship_id in ship_types.values():
            raise ValueError("Unity ShipTypes enum contains duplicate entries")
        ship_types[name] = ship_id
        next_id = ship_id + 1
    return ship_types


def load_original_campaign_codex_awards() -> dict[int, tuple[tuple[int, str], ...]]:
    """Read Codex discoveries from each original Unity mission ending."""
    endings, ship_types, methods_by_mission = _original_campaign_ending_sources()
    awards = {}
    for mission_id, method_names in methods_by_mission.items():
        rows = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for match in re.finditer(
                r"VisibleCodex(?:Bee|Human)ShipTypes\.Add\s*\(\s*"
                r"ConfigData\.ShipTypes\.([A-Za-z_]\w*)\s*\)", body,
            ):
                ship_name = match.group(1)
                if ship_name not in ship_types:
                    raise ValueError(f"unknown Unity Codex ship type {ship_name}")
                rows.append((ship_types[ship_name], _source_award_condition(body, match.start())))
        if rows:
            if len({kind for kind, _ in rows}) != len(rows):
                raise ValueError(f"mission {mission_id} ending repeats a Codex award")
            awards[mission_id] = tuple(rows)
    return awards


def load_original_campaign_freeplay_awards() -> dict[
    int, tuple[tuple[int, int, str], ...]
]:
    """Read faction FreePlay ship discoveries from Unity mission endings."""
    endings, ship_types, methods_by_mission = _original_campaign_ending_sources()
    awards = {}
    for mission_id, method_names in methods_by_mission.items():
        rows = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for match in re.finditer(
                r"Visible(Bee|Human)ShipTypes\.Add\s*\(\s*"
                r"ConfigData\.ShipTypes\.([A-Za-z_]\w*)\s*\)", body,
            ):
                faction, ship_name = match.groups()
                if ship_name not in ship_types:
                    raise ValueError(f"unknown Unity FreePlay ship type {ship_name}")
                side = 1 if faction == "Bee" else 2
                rows.append((side, ship_types[ship_name],
                             _source_award_condition(body, match.start())))
        if rows:
            if len({(side, kind) for side, kind, _ in rows}) != len(rows):
                raise ValueError(f"mission {mission_id} ending repeats a FreePlay award")
            awards[mission_id] = tuple(rows)
    return awards


def load_original_campaign_mode_unlocks() -> dict[int, tuple[str, ...]]:
    """Read permanent game-mode unlocks from original Unity endings."""
    endings, _, methods_by_mission = _original_campaign_ending_sources()
    source_names = {
        "IsHumanFreePlayUnlocked": "human_freeplay",
        "IsBeeFreePlayUnlocked": "bee_freeplay",
        "IsHumanChallengeUnlocked": "human_challenge",
        "IsFishTankUnlocked": "fish_tank",
    }
    unlocks = {}
    for mission_id, method_names in methods_by_mission.items():
        names = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for source_name in re.findall(
                r"ConfigData\.UserProgressData\.(Is[A-Za-z]+Unlocked)\s*=\s*true\s*;",
                body,
            ):
                if source_name not in source_names:
                    raise ValueError(f"unsupported Unity campaign mode unlock {source_name}")
                names.append(source_names[source_name])
        if names:
            if len(set(names)) != len(names):
                raise ValueError(f"mission {mission_id} ending repeats a mode unlock")
            unlocks[mission_id] = tuple(names)
    return unlocks


def load_original_campaign_advance_conditions() -> dict[int, str]:
    """Read whether each original ending advances on victory or any finish."""
    endings, _, _ = _original_campaign_ending_sources()
    advances = {}
    for mission in load_original_campaign_catalog():
        method_name = mission["completion_method"]
        body = _csharp_method_body(endings, method_name)
        calls = [
            _source_award_condition(body, match.start())
            for match in re.finditer(r"AdvanceToNextLevel\s*\(\s*\)\s*;", body)
        ]
        if not calls or len(set(calls)) != 1:
            raise ValueError(
                f"{method_name} has no single supported campaign advance condition"
            )
        advances[mission["id"]] = calls[0]
    return advances


def load_original_campaign_mineral_collection_missions() -> frozenset[int]:
    """Read endings that collect surviving ships' mined minerals for the player."""
    endings, _, methods_by_mission = _original_campaign_ending_sources()
    missions = set()
    for mission_id, method_names in methods_by_mission.items():
        if any(re.search(
                r"\bCollectMinedMineralsForPlayer\s*\(\s*\)\s*;",
                _csharp_method_body(endings, method_name))
               for method_name in method_names):
            missions.add(mission_id)
    return frozenset(missions)


def load_original_campaign_defeat_fleet_retirements() -> dict[int, tuple[int, ...]]:
    """Read source defeat endings that permanently retire owned fleet classes."""
    endings, ship_types, methods_by_mission = _original_campaign_ending_sources()
    retirements = {}
    chain = re.compile(
        r"CurrentShips\.GetFleetShips\(\)\s*\.Where\(\s*"
        r"(?P<ship>[A-Za-z_]\w*)\s*=>\s*(?P=ship)\.Type\s*==\s*"
        r"ConfigData\.ShipTypes\.(?P<type>[A-Za-z_]\w*)\s*\)\s*"
        r"\.ToList\(\)\s*\.ForEach\(\s*(?P=ship)\s*=>\s*"
        r"(?P=ship)\.IsDead\s*=\s*true\s*\)"
    )
    for mission_id, method_names in methods_by_mission.items():
        rows = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for match in chain.finditer(body):
                ship_name = match.group("type")
                if ship_name not in ship_types:
                    raise ValueError(f"unknown Unity retired fleet ship type {ship_name}")
                if _source_reward_condition(body, match.start()) != "defeat":
                    raise ValueError(
                        f"{method_name} retires {ship_name} outside a defeat ending"
                    )
                rows.append(ship_types[ship_name])
        if rows:
            if len(set(rows)) != len(rows):
                raise ValueError(f"mission {mission_id} repeats a fleet retirement class")
            retirements[mission_id] = tuple(rows)
    return retirements


def load_original_campaign_score_victory_gates() -> dict[int, bool]:
    """Read whether Unity banks each ending's score only after victory."""
    endings, _, methods_by_mission = _original_campaign_ending_sources()
    gates = {}
    for mission_id, method_names in methods_by_mission.items():
        conditions = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            conditions.extend(
                _source_award_condition(body, match.start())
                for match in re.finditer(r"UserProgressData\.CampaignScore\s*\+=", body)
            )
        if conditions:
            gates[mission_id] = all(condition == "victory" for condition in conditions)
    return gates


def load_original_campaign_defeat_skip_targets() -> dict[int, int]:
    """Read original defeat endings that jump over persisted campaign levels."""
    endings, _, _ = _original_campaign_ending_sources()
    skips = {}
    for mission in load_original_campaign_catalog():
        method_name = mission["completion_method"]
        body = _csharp_method_body(endings, method_name)
        targets = [
            (int(match.group(1)), _source_reward_condition(body, match.start()))
            for match in re.finditer(r"SetCurrentLevel\s*\(\s*(\d+)\s*\)", body)
        ]
        if targets:
            if len(targets) != 1 or targets[0][1] != "defeat":
                raise ValueError(f"{method_name} has an unsupported campaign skip route")
            target = targets[0][0]
            if target <= mission["id"] + 1:
                raise ValueError(f"{method_name} does not skip a later campaign mission")
            skips[mission["id"]] = target
    return skips


def load_original_campaign_shop_unlocks() -> dict[
    int, tuple[tuple[int, str], ...]
]:
    """Read campaign buildable-ship unlocks and outcome gates from endings."""
    endings, ship_types, methods_by_mission = _original_campaign_ending_sources()
    unlocks = {}
    for mission_id, method_names in methods_by_mission.items():
        rows = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for match in re.finditer(
                r"UnlockedCampaignShips\.Add\s*\(\s*"
                r"ConfigData\.ShipTypes\.([A-Za-z_]\w*)\s*\)", body,
            ):
                ship_name = match.group(1)
                if ship_name not in ship_types:
                    raise ValueError(f"unknown Unity shop unlock ship type {ship_name}")
                rows.append((ship_types[ship_name],
                             _source_award_condition(body, match.start())))
        if rows:
            if len({kind for kind, _ in rows}) != len(rows):
                raise ValueError(f"{mission_id} ending repeats a campaign shop unlock")
            unlocks[mission_id] = tuple(rows)
    return unlocks


def load_original_campaign_initial_shop_types() -> tuple[int, ...]:
    """Read first-run purchasable classes from Unity's saved progress defaults."""
    root = Path(__file__).resolve().parents[2]
    progress_path = root / "Scripts/Data/UserProgressData.cs"
    types_path = root / "Scripts/ConfigData.Types.cs"
    try:
        source = progress_path.read_text(encoding="utf-8-sig")
        types_source = types_path.read_text(encoding="utf-8-sig")
    except OSError as error:
        raise ValueError("cannot read original campaign starting shop classes") from error
    assignment = re.search(r"defaultJsonData\s*=\s*(.*?);", source, re.DOTALL)
    literals = re.findall(r'"((?:\\.|[^"\\])*)"', assignment.group(1)) if assignment else []
    if not literals:
        raise ValueError("Unity default progress has no starting campaign shop classes")
    try:
        progress = json.loads("".join(json.loads(f'"{literal}"') for literal in literals))
    except (json.JSONDecodeError, TypeError) as error:
        raise ValueError("Unity default campaign progress is malformed") from error
    unlocked = progress.get("UnlockedCampaignShips") if isinstance(progress, dict) else None
    ship_types = _unity_ship_type_ids(types_source)
    if (not isinstance(unlocked, list) or not unlocked or
            any(not isinstance(name, str) or name not in ship_types for name in unlocked) or
            len(set(unlocked)) != len(unlocked)):
        raise ValueError("Unity default campaign shop classes are invalid")
    return tuple(sorted(ship_types[name] for name in unlocked))


def load_original_campaign_fleet_grant_conditions() -> dict[int, str]:
    """Read when original ending methods award additional FleetShips."""
    endings, _, methods_by_mission = _original_campaign_ending_sources()
    grants = {}
    for mission_id, method_names in methods_by_mission.items():
        conditions = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for match in re.finditer(
                r"AddShipsToFleet\s*\(\s*ConfigData\.ShipTypes\.[A-Za-z_]\w*\s*,\s*[^)]+\)",
                body,
            ):
                conditions.append(_source_reward_condition(body, match.start()))
        # Defeat-side mineral salvage is a different source contract. The
        # ordinary fleet grants are the victory or unconditional additions.
        award_conditions = set(conditions) - {"defeat"}
        if "finished" in award_conditions:
            grants[mission_id] = "finished"
        elif "victory" in award_conditions:
            grants[mission_id] = "victory"
    return grants


def load_original_campaign_fixed_fleet_awards() -> dict[
    int, tuple[tuple[int, int], ...]
]:
    """Read fixed ship counts from ending calls with literal award amounts."""
    endings, ship_types, methods_by_mission = _original_campaign_ending_sources()
    awards = {}
    for mission_id, method_names in methods_by_mission.items():
        rows = []
        for method_name in method_names:
            body = _csharp_method_body(endings, method_name)
            for match in re.finditer(
                r"AddShipsToFleet\s*\(\s*ConfigData\.ShipTypes\.([A-Za-z_]\w*)"
                r"\s*,\s*(\d+)\s*\)", body,
            ):
                ship_name, amount = match.groups()
                if ship_name not in ship_types:
                    raise ValueError(f"unknown Unity reward ship type {ship_name}")
                rows.append((ship_types[ship_name], int(amount)))
        types = [kind for kind, _ in rows]
        # Branching threshold rewards such as Pluto IV have several authored
        # amounts for the same class and are represented by their dedicated
        # evacuation contract instead of a fixed grant list.
        if rows and len(types) == len(set(types)):
            awards[mission_id] = tuple(rows)
    return awards


def load_pluto_evacuation_reward_tiers() -> tuple[dict, ...]:
    """Read Pluto IV's quest-point thresholds and FleetShip rewards."""
    root = Path(__file__).resolve().parents[2]
    try:
        source = (root / "Scripts/Levels/Level.Campaign.Endings.cs").read_text(
            encoding="utf-8")
        types_source = (root / "Scripts/ConfigData.Types.cs").read_text(
            encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Pluto IV source evacuation rewards") from error
    method = _csharp_method_body(source, "Pluto4Ending")
    switch = re.search(r"switch\s*\(\s*_questPoints\s*\)\s*\{", method)
    if switch is None:
        raise ValueError("Pluto IV source reward switch is missing")
    switch_body = _csharp_block(method, method.find("{", switch.start(), switch.end()))
    cases = list(re.finditer(r"\bcase\s*(\d+|>\s*\d+)\s*:|\bdefault\s*:",
                             switch_body))
    if not cases or cases[-1].group(0).strip() != "default:":
        raise ValueError("Pluto IV source reward switch needs a final default tier")
    ship_types = _unity_ship_type_ids(types_source)
    descending = []
    prior_minimum = 61
    for index, case in enumerate(cases):
        end = cases[index + 1].start() if index + 1 < len(cases) else len(switch_body)
        body = switch_body[case.end():end]
        label = case.group(1)
        if label is None:
            minimum, maximum = 0, prior_minimum - 1
        elif label.startswith(">"):
            minimum = int(label[1:].strip()) + 1
            maximum = prior_minimum - 1
        else:
            minimum = maximum = int(label)
        awards = []
        for ship_name, amount in re.findall(
            r"AddShipsToFleet\s*\(\s*ConfigData\.ShipTypes\.([A-Za-z_]\w*)"
            r"\s*,\s*(\d+)\s*\)", body,
        ):
            if ship_name not in ship_types:
                raise ValueError(f"unknown Pluto IV reward ship type {ship_name}")
            awards.append({"ship_type": ship_types[ship_name], "count": int(amount)})
        if (minimum > maximum or not awards or
                len({row["ship_type"] for row in awards}) != len(awards)):
            raise ValueError("Pluto IV source contains an invalid evacuation reward tier")
        descending.append({
            "minimum_evacuated": minimum,
            "maximum_evacuated": maximum,
            "ships": awards,
        })
        prior_minimum = minimum
    ascending = sorted(descending, key=lambda row: row["minimum_evacuated"])
    if (ascending[0]["minimum_evacuated"] != 0 or
            ascending[-1]["maximum_evacuated"] != 60 or
            any(left["maximum_evacuated"] + 1 != right["minimum_evacuated"]
                for left, right in zip(ascending, ascending[1:]))):
        raise ValueError("Pluto IV source evacuation tiers must cover exactly 0..60")
    return tuple(descending)


def _source_reward_condition(body: str, award_position: int) -> str:
    condition = "finished"
    for block in re.finditer(r"\bif\s*\(([^)]*)\)\s*\{", body):
        opening = body.find("{", block.start(), block.end())
        closing = opening + len(_csharp_block(body, opening)) + 1
        if opening < award_position < closing:
            if re.search(r"WinningSide\s*==\s*ConfigData\.Configuration\.UserSide",
                         block.group(1)):
                condition = "victory"
            elif re.search(r"WinningSide\s*==\s*ConfigData\.Configuration\.AISide",
                           block.group(1)):
                condition = "defeat"
        after_if = closing + 1
        else_open = re.match(r"\s*else\s*\{", body[after_if:])
        if else_open:
            else_start = after_if + else_open.end() - 1
            else_end = else_start + len(_csharp_block(body, else_start)) + 1
            if else_start < award_position < else_end:
                if re.search(
                    r"WinningSide\s*==\s*ConfigData\.Configuration\.UserSide",
                    block.group(1),
                ):
                    condition = "defeat"
                elif re.search(
                    r"WinningSide\s*==\s*ConfigData\.Configuration\.AISide",
                    block.group(1),
                ):
                    condition = "victory"
    return condition


def _source_award_condition(body: str, award_position: int) -> str:
    condition = "finished"
    for block in re.finditer(r"\bif\s*\(([^)]*)\)\s*\{", body):
        opening = body.find("{", block.start(), block.end())
        closing = opening + len(_csharp_block(body, opening)) + 1
        if (opening < award_position < closing and
                re.search(r"WinningSide\s*==\s*ConfigData\.Configuration\.UserSide",
                          block.group(1))):
            condition = "victory"
    return condition


def _original_campaign_ending_sources():
    """Read original ending source and identify per-mission reward callbacks."""
    root = Path(__file__).resolve().parents[2]
    levels_path = root / "Scripts/Levels"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        endings = "\n".join(path.read_text(encoding="utf-8")
                             for path in levels_path.glob("*.cs"))
        types = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read original campaign Codex source") from error
    ship_types = _unity_ship_type_ids(types)
    objective_rules = (root / "Scripts/Levels/CampaignObjectiveRules.cs").read_text(
        encoding="utf-8")
    ending_overrides = {
        int(mission_id): method_name for mission_id, method_name in re.findall(
            r"missionId\s*==\s*(\d+)[^{}]*\{[^{}]*?EndDialogueAction\s*=\s*"
            r"level\.([A-Za-z_]\w*)", objective_rules, re.S,
        )
    }
    methods_by_mission = {}
    for mission in load_original_campaign_catalog():
        completion = mission["completion_method"]
        override = ending_overrides.get(mission["id"])
        method_names = [completion]
        if override:
            override_body = _csharp_method_body(endings, override)
            # Some ending delegates fully replace the catalog ending; others
            # call it and layer a conditional reward around the common path.
            method_names = ([completion, override] if re.search(
                rf"\b{re.escape(completion)}\s*\(", override_body
            ) else [override])
        methods_by_mission[mission["id"]] = method_names
    return endings, ship_types, methods_by_mission


def _read_source_positions(method_body: str, name: str):
    positions = re.search(
        rf"Vector2\[\]\s+{re.escape(name)}\s*=\s*\{{\s*"
        r"CurrentLevelOptions\.AIStartingPosition\s*-\s*new\s+Vector2\s*\(\s*"
        r"(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)\s*,\s*"
        r"CurrentLevelOptions\.AIStartingPosition",
        method_body,
    )
    if positions is None:
        return None
    return (-float(positions.group(1)), -float(positions.group(2)))


def load_mining_field_positions(source_relative_path: str, method_name: str,
                                expected_count: int) -> tuple[tuple[float, float], ...]:
    """Read authored mining field positions from one Unity mission method."""
    root = Path(__file__).resolve().parents[2]
    source_path = root / source_relative_path
    try:
        source = source_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError(f"cannot read {method_name} source mining field data") from error
    method = _csharp_method_body(source, method_name)
    positions = {}
    for index, x, y in re.findall(
        r"miningAsteroids\s*\[\s*(\d+)\s*\]\s*\.transform\.localPosition\s*=\s*"
        r"new\s+Vector2\s*\(\s*(-?\d+(?:\.\d+)?)\s*,\s*"
        r"(-?\d+(?:\.\d+)?)\s*\)\s*;", method,
    ):
        index = int(index)
        if index in positions:
            raise ValueError(f"{method_name} repeats a mining field position")
        positions[index] = (float(x), float(y))
    if sorted(positions) != list(range(expected_count)):
        raise ValueError(
            f"{method_name} must position all {expected_count} mining fields"
        )
    return tuple(positions[index] for index in range(expected_count))


def load_titania_minesweeper_reinforcement_wave() -> tuple[
    float, tuple[int, ...], tuple[float, float], tuple[float, float]
]:
    """Read Titania I's source timer, fleet types and physical arrival route."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Titania1Minesweeper.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Titania Minesweeper reinforcement data") from error
    method = _csharp_method_body(setup, "Titania1MinesweeperCampaign")
    timers = list(re.finditer(
        r"new\s+ScaledTimer\s*\(\s*(\d+(?:\.\d+)?)f\s*,\s*\(\)\s*=>\s*\{",
        method,
    ))
    if len(timers) != 1:
        raise ValueError("Titania Minesweeper must define one reinforcement timer")
    timer = timers[0]
    timer_body = _csharp_block(method, method.find("{", timer.start(), timer.end()))
    wave = re.search(
        r"AddReinforcementSquads\s*\(\s*"
        r"new\s+List<SavedSquad>\s*\(\s*\)\s*\{"
        r"(.*?)\}\s*,\s*new\s+Vector2\s*\(\s*(-?\d+(?:\.\d+)?)\s*,\s*"
        r"(-?\d+(?:\.\d+)?)\s*\)\s*,\s*new\s+Vector2\s*\(\s*"
        r"(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)\s*\)",
        timer_body, re.S,
    )
    if wave is None:
        raise ValueError("Titania Minesweeper source wave is incomplete")
    names = re.findall(
        r"GetSquadByComposition\s*\(\s*this\s*,\s*"
        r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+",
        wave.group(1),
    )
    ship_types = _unity_ship_type_ids(type_source)
    if len(names) != 3 or any(name not in ship_types for name in names):
        raise ValueError("Titania Minesweeper source wave composition is incomplete")
    return (
        float(timer.group(1)), tuple(ship_types[name] for name in names),
        (float(wave.group(2)), float(wave.group(3))),
        (float(wave.group(4)), float(wave.group(5))),
    )


def load_titania_minesweeper_exit_contract() -> tuple[
    tuple[float, float], tuple[float, float], float
]:
    """Read Titania I's center, physical exit size and activation radius."""
    root = Path(__file__).resolve().parents[2]
    source_path = root / "Scripts/Levels/Titania1Minesweeper.cs"
    try:
        source = source_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Titania Minesweeper exit data") from error
    method = _csharp_method_body(source, "Titania1MinesweeperCampaign")
    center = re.search(
        r"Vector2\s+centerOfTitania\s*=\s*new\s+Vector2\s*\(\s*"
        r"(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)", method,
    )
    radius = re.search(
        r"IsShipOnSideNearPoint\s*\(\s*ConfigData\.Configuration\.UserSide\s*,\s*"
        r"centerOfTitania\s*,\s*(\d+(?:\.\d+)?)f\s*\)", method,
    )
    scale = re.search(
        r"exitBox\.transform\.localScale\s*=\s*new\s+Vector2\s*\(\s*"
        r"(\d+(?:\.\d+)?)f\s*,\s*(\d+(?:\.\d+)?)f\s*\)", method,
    )
    if (center is None or radius is None or scale is None or
            not re.search(r"exitBox\.transform\.localPosition\s*=\s*centerOfTitania\s*;", method)):
        raise ValueError("Titania Minesweeper source exit contract is incomplete")
    return (
        (float(center.group(1)), float(center.group(2))),
        (float(scale.group(1)) / 2, float(scale.group(2)) / 2),
        float(radius.group(1)),
    )


def load_pluto_reinforcement_wave() -> tuple[
    tuple[tuple[int, int], ...], tuple[float, float]
]:
    """Read Pluto II's on-cue squad types, source sizes and spawn position."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Level.Campaign.Pluto.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Pluto II reinforcement data") from error
    method = _csharp_method_body(setup, "Pluto2Reinforcements")
    ship_types = _unity_ship_type_ids(type_source)
    matches = []
    calls = re.finditer(
        r"SpawnShipsAndSquads\s*\(\s*new\s+List<SavedSquad>\s*\(\s*\)\s*\{"
        r"([^}]*)\}\s*,(.*?);", method, re.S,
    )
    for call in calls:
        squad_calls = re.findall(
            r"GetSquadByComposition\s*\(\s*this\s*,\s*"
            r"ConfigData\.ShipTypes\.(\w+)\s*,\s*(\d+)\s*([^)]*)\)",
            call.group(1),
        )
        if (len(squad_calls) != 3 or
                any(name not in ship_types for name, _, _ in squad_calls)):
            continue
        route = re.search(
            r"new\s+Vector2\s*\(\s*(-?\d+(?:\.\d+)?)\s*,\s*"
            r"(-?\d+(?:\.\d+)?)\s*\)", call.group(2),
        )
        if route is not None:
            matches.append((squad_calls, route))
    if len(matches) != 1:
        raise ValueError("Pluto II source reinforcement composition is incomplete")
    squad_calls, route = matches[0]
    formations = []
    for name, count, options in squad_calls:
        # GetSquadByComposition's optional first flag permits fewer ships;
        # these calls do not permit a larger squad than their authored count.
        if options.strip() not in ("", ", true"):
            raise ValueError("Pluto II source squad size rules are unsupported")
        formations.append((ship_types[name], int(count)))
    return tuple(formations), (float(route.group(1)), float(route.group(2)))


def load_pluto_pushback_wave() -> tuple[int, ...]:
    """Read Pluto III's five source-authored reinforcement squad classes."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Level.Campaign.Pluto.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Pluto III reinforcement data") from error
    method = _csharp_method_body(setup, "Pluto3Pushback")
    wave = re.search(
        r"AddReinforcementSquads\s*\(\s*new\s+List<SavedSquad>\s*\(\s*\)\s*\{"
        r"(.*?)\}", method, re.S,
    )
    if wave is None:
        raise ValueError("Pluto III source reinforcement wave is missing")
    names = re.findall(
        r"GetSquadByComposition\s*\(\s*this\s*,\s*"
        r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+",
        wave.group(1),
    )
    ship_types = _unity_ship_type_ids(type_source)
    if len(names) != 5 or any(name not in ship_types for name in names):
        raise ValueError("Pluto III source reinforcement composition is incomplete")
    return tuple(ship_types[name] for name in names)


def load_pluto_bluer_pastures_contract() -> tuple[
    float, tuple[float, float], int, int, int
]:
    """Read Pluto IV's evacuation clock and its authored HumanTarget."""
    root = Path(__file__).resolve().parents[2]
    source_path = root / "Scripts/Levels/Level.Campaign.Pluto4.cs"
    try:
        source = source_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Pluto IV evacuation source data") from error
    method = _csharp_method_body(source, "Pluto4BluerPasturesCampaign")
    duration = re.search(
        r"endTime\s*=\s*Time\.time\s*\+\s*(\d+(?:\.\d+)?)f\s*;", method,
    )
    target = re.search(
        r"CreateHumanTarget\s*\(\s*new\s+Vector2\s*\(\s*"
        r"(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)\s*\)", method,
    )
    loss_limit = re.search(r"personnelLost\s*>=\s*(\d+)", method)
    evacuation_interval = re.search(
        r"Mathf\.RoundToInt\s*\(\s*timeLeft\s*\)\s*%\s*(\d+)\s*==\s*0",
        method,
    )
    damage_step = re.search(
        r"\(\s*humanTarget\.MaxHealth\s*-\s*humanTarget\.Health\s*\)\s*/\s*(\d+)",
        method,
    )
    if None in (duration, target, loss_limit, evacuation_interval, damage_step):
        raise ValueError("Pluto IV source evacuation contract is incomplete")
    return (
        float(duration.group(1)),
        (float(target.group(1)), float(target.group(2))),
        int(loss_limit.group(1)), int(evacuation_interval.group(1)),
        int(loss_limit.group(1)) * int(damage_step.group(1)),
    )


def load_neptune_production_wave_types() -> tuple[int, ...]:
    """Read every Bee class used by Neptune II's source timer waves."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Level.Campaign.Neptune.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Neptune II reinforcement data") from error
    start = setup.find("private void StartNeptune2Waves()")
    end = setup.find("private void CancelNeptune2Waves", start)
    if start < 0 or end < 0:
        raise ValueError("Unity Neptune II source wave methods are unavailable")
    method = setup[start:end]
    names = set(re.findall(
        r"GetSquadByComposition\(this,\s*ConfigData\.ShipTypes\.(\w+)",
        method,
    ))
    ship_types = _unity_ship_type_ids(type_source)
    if not names or any(name not in ship_types for name in names):
        raise ValueError("Unity Neptune II source wave classes are incomplete")
    return tuple(sorted(ship_types[name] for name in names))


def load_neptune_pressing_forward_wave() -> tuple[int, ...]:
    """Read Neptune III's source-ordered deployed Bee squad classes."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Neptune3PressingForward.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Neptune III reinforcement data") from error
    method = _csharp_method_body(setup, "Neptune3PressingForwardCampaign")
    wave = re.search(
        r"AddReinforcementSquads\s*\(\s*new\s+List<SavedSquad>\s*\(\s*\)\s*\{"
        r"(.*?)\}", method, re.S,
    )
    if wave is None:
        raise ValueError("Neptune III source reinforcement wave is missing")
    names = re.findall(
        r"GetSquadByComposition\s*\(\s*this\s*,\s*"
        r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+",
        wave.group(1),
    )
    ship_types = _unity_ship_type_ids(type_source)
    if len(names) != 6 or any(name not in ship_types for name in names):
        raise ValueError("Neptune III source reinforcement composition is incomplete")
    return tuple(ship_types[name] for name in names)


def load_titania_beenoculars_waves() -> tuple[
    tuple[int, ...], dict[int, tuple[int, ...]], tuple[float, float]
]:
    """Read Titania II's opening fleets, timed waves and route durations."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Titania2Beenoculars.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Titania Beenoculars reinforcement data") from error
    method = _csharp_method_body(setup, "Titania2BeenocularsCampaign")
    ship_types = _unity_ship_type_ids(type_source)
    first_timer = re.search(r"ScaledTimer\s+wave1\s*=", method)
    if first_timer is None:
        raise ValueError("Titania Beenoculars source opening fleets are missing")
    opening_names = re.findall(
        r"GetSquadByComposition\s*\(\s*this\s*,\s*"
        r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+",
        method[:first_timer.start()],
    )
    if len(opening_names) != 4 or any(name not in ship_types for name in opening_names):
        raise ValueError("Titania Beenoculars source opening fleet composition is incomplete")
    duration_values = {}
    for name, value in re.findall(
        r"const\s+float\s+(victorySurvivalDuration|defeatSurvivalDuration)\s*=\s*"
        r"(\d+(?:\.\d+)?)f\s*;", method,
    ):
        if name in duration_values:
            raise ValueError("Titania Beenoculars source repeats a survival duration")
        duration_values[name] = float(value)
    if set(duration_values) != {"victorySurvivalDuration", "defeatSurvivalDuration"}:
        raise ValueError("Titania Beenoculars source survival durations are incomplete")
    timers = re.finditer(
        r"ScaledTimer\s+wave\d+\s*=\s*new\s+ScaledTimer\s*\(\s*"
        r"(\d+(?:\.\d+)?)f\s*,\s*\(\)\s*=>\s*\{", method,
    )
    waves = {}
    for timer in timers:
        due = int(float(timer.group(1)))
        if due in waves or float(due) != float(timer.group(1)):
            raise ValueError("Titania Beenoculars source timer is ambiguous")
        body = _csharp_block(method, method.find("{", timer.start(), timer.end()))
        names = re.findall(
            r"GetSquadByComposition\s*\(\s*this\s*,\s*"
            r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+",
            body,
        )
        if not names or any(name not in ship_types for name in names):
            raise ValueError("Titania Beenoculars source timer composition is incomplete")
        waves[due] = tuple(ship_types[name] for name in names)
    if len(waves) != 5:
        raise ValueError("Titania Beenoculars source must define five timer waves")
    durations = (duration_values["victorySurvivalDuration"],
                 duration_values["defeatSurvivalDuration"])
    return tuple(ship_types[name] for name in opening_names), waves, durations


def load_titania_beenoculars_target_position() -> tuple[float, float]:
    """Read Titania II's HumanTarget position from its Unity mission source."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Titania2Beenoculars.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Titania Beenoculars target position") from error
    center = re.search(
        r"private\s+static\s+readonly\s+Vector2\s+Titania2Center\s*=\s*"
        r"new\s+Vector2\s*\(\s*([-+]?\d+(?:\.\d+)?)f?\s*,\s*"
        r"([-+]?\d+(?:\.\d+)?)f?\s*\)\s*;",
        setup,
    )
    if center is None:
        raise ValueError("Titania Beenoculars source target position is unsupported")
    position = (float(center.group(1)), float(center.group(2)))
    if any(not math.isfinite(value) for value in position):
        raise ValueError("Titania Beenoculars source target position is nonfinite")
    return position


def load_titania_beenoculars_target_health() -> int:
    """Read the mission-specific HumanTarget health from its Unity enhancement."""
    root = Path(__file__).resolve().parents[2]
    enhancement_path = root / "Scripts/Levels/Level.Titania2Enhancements.cs"
    try:
        source = enhancement_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Titania Beenoculars target health") from error
    method = _csharp_method_body(source, "StartTitania2Enhancements")
    values = {
        field: int(value)
        for field, value in re.findall(
            r"titania\.(MaxHealth|Health|OriginalHealth)\s*=\s*(\d+)\s*;",
            method,
        )
    }
    if (set(values) != {"MaxHealth", "Health", "OriginalHealth"} or
            len(values) != 3 or len(set(values.values())) != 1 or
            next(iter(values.values())) <= 0):
        raise ValueError("Titania Beenoculars source target health is incomplete")
    return values["MaxHealth"]


def load_titania_beenoculars_enhancement_waves() -> tuple[dict, ...]:
    """Read Titania II's additional source-authored reinforcement callbacks."""
    root = Path(__file__).resolve().parents[2]
    enhancement_path = root / "Scripts/Levels/Level.Titania2Enhancements.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        enhancement_source = enhancement_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Titania Beenoculars enhancement waves") from error
    method = _csharp_method_body(enhancement_source, "StartTitania2Enhancements")
    ship_types = _unity_ship_type_ids(type_source)
    calls = list(re.finditer(
        r"ScheduleTitania2ExtraWave\s*\(\s*"
        r"(\d+(?:\.\d+)?)f\s*,\s*"
        r"([-+]?\d+(?:\.\d+)?)f\s*,\s*"
        r"([-+]?\d+(?:\.\d+)?)f\s*,\s*(.*?)\)\s*;",
        method, re.S,
    ))
    expected_delays = (15, 20, 25, 30, 75, 135, 225, 315, 390, 405)
    if tuple(float(call.group(1)) for call in calls) != tuple(expected_delays):
        raise ValueError("Titania Beenoculars enhancement timers changed")
    result = []
    composition_pattern = re.compile(
        r"\(\s*ConfigData\.ShipTypes\.(\w+)\s*,\s*(\d+)\s*\)"
    )
    for call in calls:
        compositions = list(composition_pattern.finditer(call.group(4)))
        residue = composition_pattern.sub("", call.group(4)).strip().strip(",").strip()
        squads = tuple((match.group(1), int(match.group(2)))
                       for match in compositions)
        if (not squads or residue or any(name not in ship_types or count <= 0
                                         for name, count in squads)):
            raise ValueError("Titania Beenoculars enhancement composition changed")
        values = tuple(float(call.group(index)) for index in range(1, 4))
        if any(not math.isfinite(value) for value in values):
            raise ValueError("Titania Beenoculars enhancement route is nonfinite")
        result.append({
            "after_seconds": values[0],
            "normalized_x": values[1],
            "normalized_y": values[2],
            "squads": squads,
            "ship_types": tuple(ship_types[name] for name, _ in squads),
        })
    return tuple(result)


def load_uranus_new_threat_reinforcement_wave() -> tuple[
    float, tuple[int, ...], tuple[float, float]
]:
    """Read Uranus III's authored wave timing, roster and spawn offset."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Level.Campaign.Uranus3.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Uranus III source reinforcement data") from error

    method_body = _csharp_method_body(setup, "Uranus3ANewThreat")
    spawn_offset = _read_source_positions(method_body, "spawnPositions")
    if spawn_offset is None:
        raise ValueError("Uranus III source spawn positions are incomplete")
    timer = re.search(
        r"new\s+ScaledTimer\s*\(\s*(\d+(?:\.\d+)?)f\s*,\s*\(\)\s*=>\s*\{",
        method_body,
    )
    if timer is None:
        raise ValueError("Uranus III reinforcement timer is missing")
    timer_open = method_body.find("{", timer.start(), timer.end())
    timer_body = _csharp_block(method_body, timer_open)
    ship_types = _unity_ship_type_ids(type_source)

    names = re.findall(
        r"GetSquadByComposition\s*\(\s*this\s*,\s*"
        r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+\s*,",
        timer_body,
    )
    if not names or any(name not in ship_types for name in names):
        raise ValueError("Uranus III reinforcement composition is incomplete")
    return float(timer.group(1)), tuple(ship_types[name] for name in names), spawn_offset


def load_uranus_defensive_reinforcement_waves() -> tuple[
    dict[float, tuple[tuple[int, ...], ...]],
    tuple[float, float], tuple[float, float], tuple[float, float], float,
]:
    """Read Uranus II's timer waves, authored squad classes and both routes."""
    root = Path(__file__).resolve().parents[2]
    setup_path = root / "Scripts/Levels/Level.Campaign.Uranus2.cs"
    type_path = root / "Scripts/ConfigData.Types.cs"
    try:
        setup = setup_path.read_text(encoding="utf-8")
        type_source = type_path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError("cannot read Uranus II source reinforcement data") from error

    setup_body = _csharp_method_body(setup, "Uranus2OnTheDefensive")
    method_body = _csharp_method_body(setup, "StartUranus2Waves")
    upper_spawn_offset = _read_source_positions(setup_body, "upperPositions")
    lower_positions = re.search(
        r"Vector2\[\]\s+lowerPositions\s*=\s*\{\s*"
        r"new\s+Vector2\s*\(\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)\s*,\s*"
        r"new\s+Vector2\s*\(\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)",
        setup_body,
    )
    if upper_spawn_offset is None or lower_positions is None:
        raise ValueError("Uranus II source reinforcement routes are incomplete")
    lower_spawn, lower_entry = (
        (float(lower_positions.group(1)), float(lower_positions.group(2))),
        (float(lower_positions.group(3)), float(lower_positions.group(4)),),
    )
    ship_types = _unity_ship_type_ids(type_source)
    timers = re.finditer(
        r"ScaledTimer\s+wave\d+\s*=\s*new\s+ScaledTimer\s*\(\s*"
        r"(\d+(?:\.\d+)?)f\s*,\s*\(\)\s*=>\s*\{",
        method_body,
    )
    waves = {}
    saved_squad_prefix_due = None
    for timer in timers:
        opening = method_body.find("{", timer.start(), timer.end())
        timer_body = _csharp_block(method_body, opening)
        formations = []
        for authored_list in re.finditer(
            r"new\s+List<SavedSquad>\s*\(\s*\)\s*\{([^{}]*)\}",
            timer_body, re.S,
        ):
            names = re.findall(
                r"GetSquadByComposition\s*\(\s*this\s*,\s*"
                r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+\s*,",
                authored_list.group(1),
            )
            if not names or any(name not in ship_types for name in names):
                raise ValueError("Uranus II source reinforcement composition is incomplete")
            formations.append(tuple(ship_types[name] for name in names))
        due = float(timer.group(1))
        if due in waves or not formations:
            raise ValueError("Uranus II source reinforcement timer is ambiguous")
        waves[due] = tuple(formations)
        if "GetSavedSquads()" in timer_body:
            if saved_squad_prefix_due is not None or len(formations) != 2:
                raise ValueError("Uranus II source saved-squad reinforcement is ambiguous")
            saved_squad_prefix_due = due
    if len(waves) != 6:
        raise ValueError("Uranus II source must define six reinforcement timers")
    if saved_squad_prefix_due is None:
        raise ValueError("Uranus II source saved-squad reinforcement is missing")
    return waves, upper_spawn_offset, lower_spawn, lower_entry, saved_squad_prefix_due
