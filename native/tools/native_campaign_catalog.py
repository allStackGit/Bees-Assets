"""Read the authoritative original mission index from Unity's source catalog."""

import re
from pathlib import Path


MISSION_DEFINITION = re.compile(
    r'new MissionDefinition\(\s*(\d+)\s*,\s*"([^"]+)"\s*,\s*(\d+)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)\s*,\s*'
    r'nameof\(Level\.([A-Za-z0-9_]+)\)'
)


def load_original_campaign_catalog() -> tuple[dict, ...]:
    source = (Path(__file__).resolve().parents[2] /
              "Scripts/Levels/CampaignMissionCatalog.cs")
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
    return tuple(rows)
