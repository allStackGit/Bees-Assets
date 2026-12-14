"""Read each complete Unity episode once; publish only additive source counters.

Counters are cumulative within a reader epoch. The Hub owns interval
formation, cross-machine aggregation, and all statistical analysis.
"""
import json
import math
import os
import secrets
from pathlib import Path


def number(value):
    return value if type(value) in (int, float) and 0 <= value <= 10**12 and math.isfinite(value) else None


def count(value):
    return value if type(value) is int and 0 <= value <= 10**12 else None


SHIP_TYPES = frozenset(["barge","beacon","beehive","bumblebee","carpenterbee","carrier","cruiser","dreadnought","drone","factory","firebarge","flagship","frigate","gunship","honeybee","hornet","leafcutter","queen","scout","striker","warpgate","wasp","yellowjacket","humantarget"])
DEATH_CAUSES = ("enemy", "friendly_fire", "static_obstacle_wall", "collision_asteroid", "self", "other")
SHIP_FIELDS = ["ships","survivors","lifetime_sum","shots","hits","completed_shots","near_misses","damage_dealt","damage_received","aim_samples","aim_error_sum"]


class EpisodeMetrics:
    def __init__(self, root: Path):
        self.root = root
        self.positions = {}
        self.total = 0
        self.epoch = secrets.randbits(39)
        self.totals = {}
        self.state_file = root / "episode-counters-state.json"
        self.dirty = False
        # The job's private source journal survives reader restarts. Keep the
        # cursor and additive totals in one atomic commit, before reporting.
        # A damaged journal must not trigger a silent rescan of old episodes.
        self.loaded = False
        self._cache_advised = {}

    def load(self):
        if self.loaded:
            return
        if self.state_file.exists() or self.state_file.is_symlink():
            if self.state_file.is_symlink() or self.state_file.stat().st_size > 8 * 1024 * 1024:
                raise ValueError("Unsafe episode counter journal")
            state = json.loads(self.state_file.read_text(encoding="utf-8"))
            if not isinstance(state, dict) or state.get("version") != 1 or count(state.get("epoch")) is None or count(state.get("total")) is None:
                raise ValueError("Invalid episode counter journal")
            positions = state.get("positions")
            totals = state.get("totals")
            if not isinstance(positions, dict) or not isinstance(totals, dict):
                raise ValueError("Invalid episode counter journal")
            if any(Path(name).is_absolute() or ".." in Path(name).parts or
                   not Path(name).name.startswith("BeesEpisode-")
                   or not name.endswith(".jsonl") or count(offset) is None
                   for name, offset in positions.items()):
                raise ValueError("Invalid episode counter cursor")
            if any(not isinstance(value, dict) or value.get("unit") not in ("count", "scalar", "seconds")
                   or number(value.get("value")) is None
                   or (value["unit"] == "count" and count(value["value"]) is None)
                   for value in totals.values()):
                raise ValueError("Invalid episode counter totals")
            self.epoch = state["epoch"]
            self.total = state["total"]
            self.positions = positions
            self.totals = totals
        else:
            self.dirty = True
        self.loaded = True

    def persist(self):
        if not self.dirty:
            return
        self.root.mkdir(parents=True, exist_ok=True)
        pending = self.state_file.with_suffix(".tmp")
        with pending.open("w", encoding="utf-8") as handle:
            json.dump({"version": 1, "epoch": self.epoch, "total": self.total,
                       "positions": self.positions, "totals": self.totals}, handle, allow_nan=False)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(pending, self.state_file)
        self.dirty = False

    def add(self, key, value, unit="count"):
        if value is None:
            return
        old = self.totals.get(key, {"value": 0, "unit": unit})
        self.totals[key] = {"value": old["value"] + value, "unit": unit}

    def consume(self, record):
        if not isinstance(record, dict) or record.get("schema") != 1:
            return
        outcome = record.get("outcome")
        duration = number(record.get("duration_s"))
        if outcome not in ("bee", "human", "draw", "timeout") or duration is None:
            return
        self.total += 1
        self.add("duration_sum", duration, "seconds")
        for kind in ("bee", "human", "draw", "timeout"):
            self.add(kind + ("_wins" if kind in ("bee", "human") else "_count"), int(outcome == kind))

        for side in ("bee", "human"):
            data = record.get(side)
            if not isinstance(data, dict):
                continue
            def add(name, value, unit="count"):
                self.add(side + "_" + name, value, unit)

            def pair(values, field, samples, name, unit="count"):
                numerator = (count if unit == "count" else number)(values.get(field))
                denominator = count(values.get(samples))
                if (numerator is not None and denominator is not None and
                        (denominator > 0 or numerator == 0) and
                        (unit != "count" or numerator <= denominator)):
                    add(name + "_sum", numerator, unit)
                    add(name + "_samples", denominator)

            ship_types = data.get("ship_types")
            if isinstance(ship_types, dict):
                add("ship_type_episodes", 1)
                for ship_type, row in ship_types.items():
                    key = ship_type.lower()
                    if key not in SHIP_TYPES or not isinstance(row, dict):
                        continue
                    values = {field: (number if field in ("lifetime_sum", "aim_error_sum") else count)(row.get(field))
                              for field in SHIP_FIELDS}
                    if any(value is None for value in values.values()) or values["survivors"] > values["ships"] or values["near_misses"] > values["completed_shots"]:
                        continue
                    prefix = "ship_" + key + "_"
                    for field, value in values.items():
                        add(prefix + field, value, "seconds" if field == "lifetime_sum" else "scalar" if field == "aim_error_sum" else "count")
                    if values["ships"]:
                        add(prefix + "matches", 1)
                        add(prefix + "wins", int(outcome == side))

            death_causes = data.get("death_causes")
            if isinstance(death_causes, dict):
                deaths = {cause: count(death_causes.get(cause)) for cause in DEATH_CAUSES}
                if all(value is not None for value in deaths.values()):
                    for cause, value in deaths.items():
                        add(cause + "_deaths", value)
                    add("total_deaths", sum(deaths.values()))

            combat = data.get("combat")
            if isinstance(combat, dict):
                shots = count(combat.get("shots"))
                if shots is not None:
                    add("shots", shots)
                    add("shot_episodes", 1)
                    # Only unique damaging root projectiles support a true
                    # hit fraction. Do not substitute damage-event counts.
                    hits = count(data.get("projectiles_hit"))
                    if hits is not None and hits <= shots:
                        add("hits", hits)
                        add("hit_shots", shots)
                pair(combat, "missed_projectile_shots", "completed_projectile_shots", "miss")
                pair(combat, "near_missed_projectile_shots_within_2",
                     "completed_projectile_shots", "near_miss")

            aim = data.get("aim")
            if isinstance(aim, dict):
                pair(aim, "error_sum_deg", "samples", "aim_error", "scalar")
                pair(aim, "within_5deg", "samples", "aim_within_5")
                pair(aim, "turret_aligned", "turret_alignment_samples", "alignment")
                pair(aim, "shot_distance_sum", "shot_distance_samples", "shot_distance", "scalar")
                pair(aim, "intercept_error_sum_deg", "intercept_angle_samples", "intercept_error", "scalar")
                pair(aim, "intercept_within_5deg", "intercept_angle_samples", "intercept_within_5")
                pair(aim, "no_reachable_center_intercept", "intercept_range_samples", "no_reachable_intercept")
                decisions = aim.get("policy_decisions")
                if isinstance(decisions, dict):
                    pair(decisions, "fresh_aim_samples", "requested_samples", "known_enemy_aim_change")
                    pair(decisions, "held_aim_samples", "requested_samples", "held_aim")
                    pair(decisions, "with_known_enemy", "policy_decisions", "known_enemy")
                    pair(decisions, "requested_error_sum_deg", "requested_samples", "requested_aim_error", "scalar")
                    for threshold in (5, 15, 30):
                        pair(decisions, f"requested_within_{threshold}deg", "requested_samples",
                             f"requested_aim_within_{threshold}")
                    pair(decisions, "nearest_known_enemy_within_range",
                         "nearest_known_enemy_range_samples", "nearest_known_enemy_within_range")
                for field in ("first_fire_distance", "first_hit_distance"):
                    value = number(aim.get(field))
                    if value is not None:
                        add(field + "_sum", value, "scalar")
                        add(field + "_samples", 1)

    def refresh(self, drain=False):
        self.load()
        # Per-process/session filenames are immutable except for appends.
        # Do not reset the cursor and recount a truncated source file.
        paths = sorted(self.root.rglob("BeesEpisode-*.jsonl"))
        # A successor in the same writer session proves that a segment
        # has closed. Retired players' final segments also remain readable.
        latest = {}
        for path in paths:
            prefix, _, segment = path.stem.rpartition("-")
            if segment.isdecimal():
                key = (path.parent, prefix)
                latest[key] = max(latest.get(key, -1), int(segment))
        for path in paths:
            if path.is_symlink() or not path.is_file() or path.resolve() != path.absolute():
                continue
            try:
                source = path.relative_to(self.root).as_posix()
                offset = self.positions.get(source, 0)
                size = path.stat().st_size
                if size < offset:
                    continue
                prefix, _, segment = path.stem.rpartition("-")
                closed = segment.isdecimal() and int(segment) < latest.get((path.parent, prefix), -1)
                # Avoid reopening fully consumed historical segments. On
                # Linux give clean, closed log pages back to the kernel;
                # retain the source bytes and the existing durable cursor.
                advise = (closed and hasattr(os, "posix_fadvise")
                          and hasattr(os, "POSIX_FADV_DONTNEED")
                          and self._cache_advised.get(source) != size)
                if size == offset and not advise:
                    continue
                with path.open("rb") as handle:
                    handle.seek(offset)
                    end = float("inf") if drain else offset + 2 * 1024 * 1024
                    while handle.tell() < end:
                        before = handle.tell()
                        line = handle.readline(1024 * 1024 + 1)
                        if not line:
                            break
                        if not line.endswith(b"\n"):
                            if len(line) > 1024 * 1024:
                                while line and not line.endswith(b"\n"):
                                    line = handle.readline(1024 * 1024 + 1)
                            else:
                                handle.seek(before)
                                break
                        else:
                            try:
                                self.consume(json.loads(line))
                            except (ValueError, TypeError, UnicodeError):
                                pass
                        self.positions[source] = handle.tell()
                        self.dirty = True
                    if advise and self.positions.get(source, 0) >= size:
                        # DONTNEED is advisory and does not discard dirty
                        # data or alter the file. A closed segment cannot
                        # receive additional writes from its writer.
                        try:
                            os.posix_fadvise(handle.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
                        except OSError:
                            pass
                        else:
                            self._cache_advised[source] = size
            except OSError:
                continue
        self.persist()
        # No completed record means no evidence, not a measured zero (logging
        # could be disabled). Require real records from every source.
        if not self.total:
            return {}
        return {"bees_raw_epoch": {"value": self.epoch, "unit": "count"},
                "bees_raw_episodes": {"value": self.total, "unit": "count"},
                **{"bees_raw_" + key: value for key, value in self.totals.items()}}
