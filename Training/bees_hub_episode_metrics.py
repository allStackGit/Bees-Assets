"""Read each complete Unity episode once; publish only additive source counters.

Counters are cumulative within a reader epoch. The Hub owns interval
formation, cross-machine aggregation, and all statistical analysis.
"""
import json
import math
import secrets
from pathlib import Path


def number(value):
    return value if type(value) in (int, float) and 0 <= value <= 10**12 and math.isfinite(value) else None


def count(value):
    return value if type(value) is int and 0 <= value <= 10**12 else None


class EpisodeMetrics:
    def __init__(self, root: Path):
        self.root = root
        self.positions = {}
        self.total = 0
        self.epoch = secrets.randbits(39)
        self.totals = {}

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
        self.add("episodes", 1)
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
                if numerator is not None and denominator is not None:
                    add(name + "_sum", numerator, unit)
                    add(name + "_samples", denominator)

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
                for field in ("first_fire_distance", "first_hit_distance"):
                    value = number(aim.get(field))
                    if value is not None:
                        add(field + "_sum", value, "scalar")
                        add(field + "_samples", 1)

    def refresh(self):
        # Per-process/session filenames are immutable except for appends.
        # Do not reset the cursor and recount a truncated source file.
        for path in sorted(self.root.glob("BeesEpisode-*.jsonl")):
            if path.is_symlink() or not path.is_file():
                continue
            try:
                with path.open("rb") as handle:
                    offset = self.positions.get(path, 0)
                    handle.seek(0, 2)
                    if handle.tell() < offset:
                        continue
                    handle.seek(offset)
                    end = offset + 2 * 1024 * 1024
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
                        self.positions[path] = handle.tell()
            except OSError:
                continue
        # An empty but healthy source is distinguishable from no report.
        return {"bees_raw_epoch": {"value": self.epoch, "unit": "count"},
                "bees_raw_episodes": {"value": self.total, "unit": "count"},
                **{"bees_raw_" + key: value for key, value in self.totals.items()}}
