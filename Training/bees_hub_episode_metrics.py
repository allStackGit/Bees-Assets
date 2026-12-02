"""Incremental, job-local Unity episode measurements for native Hub jobs.

Only completed schema-1 training episodes are counted. Optional telemetry
categories may be absent; their missing denominators are not treated as zero.
"""
from collections import deque
import json
import math
from pathlib import Path


def number(value):
    return value if type(value) in (int, float) and 0 <= value <= 10**12 and math.isfinite(value) else None


def count(value):
    return value if type(value) is int and 0 <= value <= 10**12 else None


class EpisodeMetrics:
    def __init__(self, root: Path, window=500):
        self.root = root
        self.window = window
        self.episodes = deque(maxlen=window)
        self.positions = {}
        self.total = 0

    def refresh(self):
        # Separate file per Unity process/session, including rotated segments.
        # Never ingest evaluation logs or logs from a previous job.
        fresh = []
        total = 0
        paths = sorted(self.root.glob("BeesEpisode-*.jsonl"))
        self.positions = {path: offset for path, offset in self.positions.items() if path in paths}
        for path in paths:
            if path.is_symlink() or not path.is_file():
                continue
            try:
                with path.open("rb") as handle:
                    offset = self.positions.get(path, 0)
                    handle.seek(0, 2)
                    if handle.tell() < offset:
                        offset = 0
                    handle.seek(offset)
                    # A partially written line is retried next poll.
                    end = offset + 2 * 1024 * 1024
                    while handle.tell() < end:
                        before = handle.tell()
                        line = handle.readline(1024 * 1024 + 1)
                        if not line:
                            break
                        if not line.endswith(b"\n"):
                            if len(line) > 1024 * 1024:
                                # Discard an oversized record, not its next fragment.
                                while line and not line.endswith(b"\n"):
                                    line = handle.readline(1024 * 1024 + 1)
                            else:
                                handle.seek(before)
                                break
                        else:
                            try:
                                record = json.loads(line)
                                if (isinstance(record, dict) and record.get("schema") == 1
                                        and record.get("outcome") in ("bee", "human", "draw", "timeout")
                                        and number(record.get("duration_s")) is not None):
                                    fresh.append(record)
                                    total += 1
                                    if len(fresh) >= 2 * self.window:
                                        fresh.sort(key=lambda item: str(item.get("utc", "")))
                                        fresh = fresh[-self.window:]
                            except (ValueError, TypeError, UnicodeError):
                                pass
                    self.positions[path] = handle.tell()
            except OSError:
                continue
        self.total += total
        # Unity emits UTC timestamps. Merge concurrent workers by completion time.
        if fresh:
            ordered = sorted([*self.episodes, *fresh],
                             key=lambda record: str(record.get("utc", "")))
            self.episodes = deque(ordered[-self.window:], maxlen=self.window)
        return self.snapshot()

    def snapshot(self):
        rows = list(self.episodes)
        if not rows:
            return {}
        result = {}

        def emit(key, value, unit="scalar"):
            if number(value) is not None and value <= 10**12:
                result[key] = {"value": value, "unit": unit}

        def ratio(key, numerator, denominator, unit="ratio"):
            if denominator and (unit != "ratio" or numerator <= denominator):
                emit(key, numerator / denominator, unit)

        emit("training_completed_episodes", self.total, "count")
        emit("training_episode_window", len(rows), "count")
        for outcome in ("bee", "human", "draw", "timeout"):
            n = sum(row["outcome"] == outcome for row in rows)
            name = outcome + "_win" if outcome in ("bee", "human") else outcome
            emit(name + "_count", n, "count")
            ratio(name + "_rate", n, len(rows))
        emit("mean_episode_duration_seconds",
             sum(row["duration_s"] for row in rows) / len(rows), "seconds")

        for side in ("bee", "human"):
            def key(name):
                return side + "_" + name

            side_rows = [row[side] for row in rows if isinstance(row.get(side), dict)]
            combats = [row for row in side_rows if isinstance(row.get("combat"), dict)]
            aims = [row["aim"] for row in side_rows if isinstance(row.get("aim"), dict)]

            def paired(records, numerator, denominator, name, unit="ratio"):
                pairs = [(number(row.get(numerator)), count(row.get(denominator)))
                         for row in records]
                pairs = [(n, d) for n, d in pairs if n is not None and d is not None]
                if pairs:
                    ratio(key(name), sum(n for n, _ in pairs),
                          sum(d for _, d in pairs), unit)

            shot_rows = [row for row in combats if count(row["combat"].get("shots")) is not None]
            if shot_rows:
                shots = sum(row["combat"]["shots"] for row in shot_rows)
                emit(key("shots"), shots, "count")
                ratio(key("shots_per_episode"), shots, len(shot_rows), "scalar")
            hit_rows = []
            for row in shot_rows:
                combat = row["combat"]
                hits = count(row.get("projectiles_hit"))
                if hits is None:
                    parts = [count(combat.get(k)) for k in
                             ("turret_hits", "special_hits", "other_hits")]
                    if all(v is not None for v in parts):
                        hits = sum(parts)
                if hits is not None:
                    hit_rows.append((hits, combat["shots"]))
            if hit_rows:
                hits, shots = (sum(pair[i] for pair in hit_rows) for i in (0, 1))
                emit(key("hits"), hits, "count")
                emit(key("hit_sample_shots"), shots, "count")
                ratio(key("hits_per_shot"), hits, shots, "scalar")
                # Older splash-damage counts can exceed shots; preserve the
                # effectiveness ratio above without inventing a probability.
                ratio(key("hit_rate"), hits, shots)

            data = [row["combat"] for row in combats]
            for field, name in (("completed_projectile_shots", "completed_shots"),
                                ("missed_projectile_shots", "missed_shots"),
                                ("near_missed_projectile_shots_within_2", "near_misses")):
                values = [count(row.get(field)) for row in data]
                values = [v for v in values if v is not None]
                if values:
                    emit(key(name), sum(values), "count")
            paired(data, "missed_projectile_shots", "completed_projectile_shots", "miss_rate")
            paired(data, "near_missed_projectile_shots_within_2",
                   "completed_projectile_shots", "near_miss_rate")
            samples = [count(row.get("samples")) for row in aims]
            samples = [v for v in samples if v is not None]
            if samples:
                emit(key("aim_samples"), sum(samples), "count")
            paired(aims, "error_sum_deg", "samples", "mean_aim_error_deg", "scalar")
            paired(aims, "within_5deg", "samples", "aim_within_5_rate")
            paired(aims, "turret_aligned", "samples", "turret_alignment_rate")
            for field in ("first_fire_distance", "first_hit_distance"):
                values = [number(row.get(field)) for row in aims]
                values = [v for v in values if v is not None]
                if values:
                    emit(key("mean_" + field), sum(values) / len(values))
                    emit(key(field + "_samples"), len(values), "count")
            paired(aims, "shot_distance_sum", "shot_distance_samples",
                   "mean_shot_distance", "scalar")
            distances = [count(row.get("shot_distance_samples")) for row in aims]
            distances = [v for v in distances if v is not None]
            if distances:
                emit(key("shot_distance_samples"), sum(distances), "count")
        return result
