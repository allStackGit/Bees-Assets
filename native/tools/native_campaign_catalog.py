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
