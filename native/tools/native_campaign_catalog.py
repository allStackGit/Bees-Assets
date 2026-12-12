"""Read the authoritative original mission index from Unity's source catalog."""

import json
import re
from pathlib import Path


MISSION_DEFINITION = re.compile(
    r'new MissionDefinition\(\s*(\d+)\s*,\s*"([^"]+)"\s*,\s*(\d+)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)'
)


def load_original_campaign_levels() -> tuple[dict, ...]:
    root = Path(__file__).resolve().parents[2]
    level_data_path = root / "Scripts/Data/campaign_levels.json"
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
            any(not isinstance(level, dict) or not required_fields.issubset(level)
                for level in levels) or
            any(type(level[field]) is not bool for level in levels
                for field in ("HasPreLevelIntro", "HasSquadActionBox")) or
            [level["Id"] for level in levels] != list(range(12))):
        raise ValueError(
            "campaign_levels.json must contain all twelve ordered persisted campaign missions"
        )
    return tuple(levels)


def load_original_campaign_catalog() -> tuple[dict, ...]:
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
    levels = load_original_campaign_levels()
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

    method = re.search(
        r"\bpublic\s+void\s+Uranus3ANewThreat\s*\(\s*\)\s*\{", setup,
    )
    if method is None:
        raise ValueError("Uranus III setup method is missing")

    def block(source: str, opening: int) -> str:
        depth = 0
        for index in range(opening, len(source)):
            if source[index] == "{":
                depth += 1
            elif source[index] == "}":
                depth -= 1
                if depth == 0:
                    return source[opening + 1:index]
        raise ValueError("Uranus III source block is not closed")

    method_open = setup.find("{", method.start(), method.end())
    method_body = block(setup, method_open)
    positions = re.search(
        r"Vector2\[\]\s+spawnPositions\s*=\s*\{\s*"
        r"CurrentLevelOptions\.AIStartingPosition\s*-\s*new\s+Vector2\s*\(\s*"
        r"(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)\s*,\s*"
        r"CurrentLevelOptions\.AIStartingPosition",
        method_body,
    )
    if positions is None:
        raise ValueError("Uranus III source spawn positions are incomplete")
    spawn_offset = (-float(positions.group(1)), -float(positions.group(2)))
    timer = re.search(
        r"new\s+ScaledTimer\s*\(\s*(\d+(?:\.\d+)?)f\s*,\s*\(\)\s*=>\s*\{",
        method_body,
    )
    if timer is None:
        raise ValueError("Uranus III reinforcement timer is missing")
    timer_open = method_body.find("{", timer.start(), timer.end())
    timer_body = block(method_body, timer_open)

    enum = re.search(r"\benum\s+ShipTypes\s*\{([^}]+)\}", type_source, re.S)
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

    names = re.findall(
        r"GetSquadByComposition\s*\(\s*this\s*,\s*"
        r"ConfigData\.ShipTypes\.(\w+)\s*,\s*\d+\s*,",
        timer_body,
    )
    if not names or any(name not in ship_types for name in names):
        raise ValueError("Uranus III reinforcement composition is incomplete")
    return float(timer.group(1)), tuple(ship_types[name] for name in names), spawn_offset
