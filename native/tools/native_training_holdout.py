"""Shared fixed-seed native CombatWorld holdout authoring.

No neural framework is imported. Gameplay, PPO and evaluation execute in
their existing unified native runtimes; this module only freezes the exact
source Level and independent episode seed plans.
"""

import json
import os
from pathlib import Path

U64 = 1 << 64


def merge_seed_intervals(intervals):
    merged = []
    for start, end in sorted(intervals):
        if merged and start <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(end, merged[-1][1]))
        else:
            merged.append((start, end))
    return merged


def native_seed_intervals(run):
    """Return merged half-open intervals of the actual World episode seeds."""
    episodes = run.get("episodes_per_world", 1)
    if type(episodes) is not int or not 1 <= episodes < U64:
        raise ValueError("native seed plan requires a positive episode count")
    intervals = []
    for level in run["levels"]:
        if not isinstance(level, dict):
            raise ValueError("native seed plan requires valid Levels")
        seed, explicit = level.get("seed"), level.get("episode_seeds")
        if type(seed) is int and explicit is None:
            if not 0 <= seed < U64:
                raise ValueError("native seed must be an unsigned 64-bit integer")
            end = seed + episodes
            intervals.append((seed, min(end, U64)))
            if end > U64:
                intervals.append((0, end - U64))
        elif (seed is None and isinstance(explicit, list) and len(explicit) == episodes and
              all(type(value) is int and 0 <= value < U64 for value in explicit)):
            intervals.extend((value, value + 1) for value in explicit)
        else:
            raise ValueError("native Level requires a valid episode seed plan")
    return merge_seed_intervals(intervals)


def seed_intervals_overlap(left, right):
    """Compare two sorted, merged seed plans without enumerating episodes."""
    i = j = 0
    while i < len(left) and j < len(right):
        a, b = left[i], right[j]
        if a[0] < b[1] and b[0] < a[1]:
            return True
        if a[1] <= b[0]:
            i += 1
        else:
            j += 1
    return False


def verify_round_holdout_seeds(run, offset, windows, holdout_intervals):
    """Check the exact shifted and expanded seed plans used by collectors."""
    from train_policy_round import shifted_seeds, expand_rollout_worlds

    # Expansion only depends on these fields. Avoid copying full scene or
    # command data for every collector window.
    base = {
        "run_id": run["run_id"], "episodes_per_world": run.get("episodes_per_world", 1),
        "levels": [{key: level[key] for key in ("world_id", "level_id", "seed", "episode_seeds")
                    if key in level} for level in run["levels"]],
    }
    shifted_seeds(base, offset)
    for start, count in windows:
        plan = {**base, "levels": [dict(level) for level in base["levels"]]}
        if count is not None or start:
            expand_rollout_worlds(plan, count if count is not None else len(base["levels"]), start)
        if seed_intervals_overlap(native_seed_intervals(plan), holdout_intervals):
            raise ValueError("native training round reuses a fixed holdout episode seed")


def distinct_physical_scenarios(training_run: dict) -> list[dict]:
    """Find exact authored gameplay scenarios, disregarding only arena RNG/IDs.

    All command, mission, model, source-scene and physical contracts remain
    part of the key. Reused by the standalone bootstrap and the original
    multi-map collection author; both require the same coverage semantics.
    """
    sources = training_run.get("levels")
    if not isinstance(sources, list) or not sources:
        raise ValueError("native source requires at least one physical Level")
    distinct = {}
    for level in sources:
        if not isinstance(level, dict):
            raise ValueError("native source contains an invalid physical Level")
        identity = json.dumps({
            key: value for key, value in level.items()
            if key not in ("world_id", "level_id", "seed", "episode_seeds")
        }, sort_keys=True, separators=(",", ":"))
        distinct.setdefault(identity, level)
    return list(distinct.values())


def write_native_holdout(output: Path, training_run: dict,
                         worlds: int, seed: int, episodes: int) -> None:
    """Pin independent physical holdouts for every authored source Level.

    Same Stage, CombatWorld, original ship/mission scene, group identity and
    neural model as training. Only host World identities and explicitly
    independent fixed evaluation seeds differ. A partial subset of original
    maps is NOT silently presented as an exhaustive evaluation.
    """
    if not 1 <= worlds <= 1024 or not 1 <= episodes <= 10000 or not 0 <= seed < U64:
        raise ValueError("invalid native holdout worlds, episodes, or seed")
    run = json.loads(json.dumps(training_run))
    sources = run.get("levels")
    if not isinstance(sources, list) or not sources:
        raise ValueError("fixed holdout requires authored physical source Levels")
    scenarios = distinct_physical_scenarios(run)
    count = len(scenarios)
    if worlds < count or worlds % count != 0:
        raise ValueError(
            f"balanced native holdout needs at least {count} Worlds, "
            "divisible by the number of distinct source physical scenarios"
        )
    occupied = set()
    training_intervals = native_seed_intervals(run)
    for source in sources:
        if (not isinstance(source, dict) or
                type(source.get("world_id")) is not int or
                type(source.get("level_id")) is not int or
                not 0 < source["world_id"] < U64 or
                not 0 < source["level_id"] < (1 << 63) or
                not isinstance(source.get("scene"), str) or
                not source["scene"] or
                source["world_id"] in occupied):
            raise ValueError("source native holdout identities are incomplete or duplicated")
        occupied.add(source["world_id"])
    max_world = max(row["world_id"] for row in sources)
    max_level = max(row["level_id"] for row in sources)
    if (len({row["level_id"] for row in sources}) != len(sources) or
            max_world >= U64 - (worlds - count) or
            max_level >= (1 << 63) - (worlds - count)):
        raise ValueError("native holdout World/Level identity allocation is exhausted")
    source_budget = run.get("max_rounds")
    source_episodes = run.get("episodes_per_world")
    if (type(source_budget) is not int or type(source_episodes) is not int or
            source_budget < 1 or source_episodes < 1):
        raise ValueError("native source holdout has an invalid total episode budget")
    # Original multi-episode runs can have a legitimate, indivisible
    # total tick cap. Round UP the per-episode allowance so the fixed
    # holdout never truncates the physical completion window.
    per_episode_budget = (source_budget + source_episodes - 1) // source_episodes
    if per_episode_budget * episodes >= U64:
        raise ValueError("native fixed holdout exceeds the uint64 tick budget")
    run["run_id"] += "-fixed-holdout"
    run["max_rounds"] = per_episode_budget * episodes
    run["episodes_per_world"] = episodes
    run["levels"] = []
    for index in range(worlds):
        original = scenarios[index % count]
        level = dict(original)
        if index >= count:
            level["world_id"] = max_world + index - count + 1
            level["level_id"] = max_level + index - count + 1
        # Each source map gets exactly worlds/count independent fixed
        # initial seeds. The golden-ratio stride creates distinct 64-bit
        # physical RNG streams without changing the actual game PRNG.
        level_seed = (seed + index * 0x9E3779B97F4A7C15) % U64
        level["seed"] = level_seed
        level.pop("episode_seeds", None)
        run["levels"].append(level)
    holdout_intervals = native_seed_intervals(run)
    if (sum(end - start for start, end in holdout_intervals) != worlds * episodes or
            seed_intervals_overlap(training_intervals, holdout_intervals)):
        raise ValueError("fixed native evaluation RNG streams overlap training or each other")
    with (output / "holdout-run.json").open("x", encoding="utf-8", newline="\n") as file:
        json.dump(run, file, indent=2)
        file.write("\n")
        file.flush()
        os.fsync(file.fileno())
