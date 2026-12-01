"""Canonical stock FreePlay inputs used by original collections and native packages."""

STOCK_FREEPLAY_ROLES = {
    "configuration": "stock_configuration",
    "collision_matrix": "stock_collision_matrix",
    "starting_settings": "stock_starting_settings",
}
REQUIRED_STOCK_FREEPLAY = {"configuration", "collision_matrix"}
CARRIER_STOCK_KEYS = (
    "CarrierSquadCount", "CarrierCarryDroneMax", "CarrierCarryStrikerMax",
)


def stock_freeplay_reference(data: dict) -> dict:
    if (not isinstance(data, dict) or not REQUIRED_STOCK_FREEPLAY <= data.keys() or
            not data.keys() <= STOCK_FREEPLAY_ROLES.keys()):
        raise ValueError("stock FreePlay needs a configuration and a collision matrix")
    return data


def stock_configuration(data: dict, *, packaged: bool = False) -> dict:
    if not isinstance(data, dict):
        raise ValueError("stock FreePlay configuration must be a JSON object")
    rotation = data.get("RotationMultiplier")
    if type(rotation) is not int or not 1 <= rotation <= 2**31 - 1:
        raise ValueError("invalid stock FreePlay RotationMultiplier")
    result = {"RotationMultiplier": rotation}
    if any(key in data for key in CARRIER_STOCK_KEYS):
        counts = [data.get(key) for key in CARRIER_STOCK_KEYS]
        if (any(type(value) is not int or value < 0 for value in counts) or
                counts[0] > 4096 or max(counts[1:]) > 4 or
                counts[0] * sum(counts[1:]) > 4096):
            raise ValueError("invalid stock FreePlay Carrier capacity")
        result.update(zip(CARRIER_STOCK_KEYS, counts))
    if packaged and data != result:
        raise ValueError("packaged stock FreePlay configuration contains unrelated settings")
    return result


def stock_collision_matrix(data: dict) -> dict:
    if (not isinstance(data, dict) or data.get("schema_version") != 1 or
            type(data.get("schema_version")) is not int):
        raise ValueError("invalid stock FreePlay collision matrix schema")
    rows = data.get("rows")
    if (not isinstance(rows, list) or len(rows) != 32 or
            any(type(row) is not int or not 0 <= row < 2**32 for row in rows) or
            any(((rows[a] >> b) & 1) != ((rows[b] >> a) & 1)
                for a in range(32) for b in range(a + 1, 32))):
        raise ValueError("stock FreePlay collision matrix must have 32 reciprocal rows")
    return {"schema_version": 1, "rows": rows}


def stock_starting_settings(data: dict) -> dict:
    if not isinstance(data, dict):
        raise ValueError("stock FreePlay starting settings must be a JSON object")
    supply = data.get("SupplyCapacity")
    if (not isinstance(supply, list) or len(supply) != 2 or
            any(type(value) is not int or not 1 <= value < 2**31 for value in supply)):
        raise ValueError("stock FreePlay needs a positive supply capacity per faction")
    result = {"SupplyCapacity": supply}
    if "MaxSquadSize" in data:
        limit = data["MaxSquadSize"]
        if type(limit) is not int or not 1 <= limit <= 1024:
            raise ValueError("stock FreePlay needs a valid Unity squad size limit")
        result["MaxSquadSize"] = limit
    for field in ("BeeStartingShips", "HumanStartingShips"):
        entries = data.get(field)
        if not isinstance(entries, list):
            raise ValueError(f"missing stock FreePlay roster {field}")
        roster = {}
        for entry in entries:
            if not isinstance(entry, dict) or not entry:
                raise ValueError(f"invalid stock FreePlay roster {field}")
            for name, count in entry.items():
                if (not name or name in roster or type(count) is not int or
                        not 0 <= count <= 4096):
                    raise ValueError(f"invalid stock FreePlay ship count for {name}")
                roster[name] = count
        if not 1 <= sum(roster.values()) <= 4096:
            raise ValueError(f"stock FreePlay roster {field} needs 1–4096 hulls")
        result[field] = [{name: count} for name, count in roster.items()]
    return result
