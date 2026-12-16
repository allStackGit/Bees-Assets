#!/usr/bin/env python3
"""Compare recorded native and Unity training throughput without running either.

The Unity measurement and native identity are JSON records supplied by the
measurement operator. Both pin hardware_inventory_sha256 and
learning_contract_sha256. The inventory must describe all participating hosts,
CPU/GPU allocations and memory. The learning contract must describe the
model, optimizer, batch/epoch settings and workload. The native identity also
pins progress_sha256. See --help for the required record fields.
"""

import argparse
import hashlib
import json
import math
from pathlib import Path
import re


SCOPE = "collection_plus_optimizer_excluding_setup_and_holdout"
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
IDENTITIES = ("hardware_inventory_sha256", "learning_contract_sha256")
END_TO_END_SCOPE = "controller_process_launch_to_exit"


def read_record(path):
    def unique(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f"duplicate JSON key: {key}")
            result[key] = value
        return result

    with path.open("rb") as stream:
        raw = stream.read(64 * 1024 * 1024 + 1)
    if len(raw) > 64 * 1024 * 1024:
        raise ValueError("measurement record exceeds 64 MiB")
    record = json.loads(raw, object_pairs_hook=unique)
    if not isinstance(record, dict):
        raise ValueError("measurement record must be an object")
    return record, hashlib.sha256(raw).hexdigest()


def positive_integer(value, label):
    if type(value) is not int or value <= 0:
        raise ValueError(f"{label} must be a positive integer")
    return value


def positive_seconds(value):
    try:
        valid = type(value) in (int, float) and math.isfinite(value) and value > 0
    except OverflowError:
        valid = False
    if not valid:
        raise ValueError("measurement wall time must be positive and finite")
    return value


def digest(value, label):
    if not isinstance(value, str) or not SHA256.fullmatch(value):
        raise ValueError(f"{label} must be a SHA-256 digest")
    return value


def round_contract(rounds):
    if not isinstance(rounds, list) or not rounds:
        raise ValueError("measurement must contain completed rounds")
    contract = []
    for index, row in enumerate(rounds, 1):
        if (not isinstance(row, dict) or type(row.get("round")) is not int or
                row["round"] != index):
            raise ValueError("measurement rounds must be consecutive from one")
        contract.append({
            "round": index,
            "source_run_config_sha256": digest(
                row.get("source_run_config_sha256"), "source run config"),
            "world_steps": positive_integer(row.get("world_steps"), "world steps"),
            "optimizer_input_steps": positive_integer(
                row.get("optimizer_input_steps"), "optimizer input steps"),
        })
    return contract


def end_to_end_seconds(record, rounds):
    """Accept only a completed controller-process measurement for this workload."""
    if record is None:
        return None
    if (not isinstance(record, dict) or record.get("scope") != END_TO_END_SCOPE or
            type(record.get("exit_code")) is not int or record["exit_code"] != 0 or
            type(record.get("completed_rounds")) is not int or
            record["completed_rounds"] != rounds):
        raise ValueError("invalid end-to-end session measurement")
    return positive_seconds(record.get("wall_seconds"))


def sustained_round_comparison(native, unity, native_seconds, unity_seconds):
    """Compare every measured collection/optimizer round when both sides provide it."""
    if len(native) < 2 or not all("collection_plus_optimizer_wall_seconds" in row
               for rows in (native, unity) for row in rows):
        return None
    left = [positive_seconds(row["collection_plus_optimizer_wall_seconds"]) for row in native]
    right = [positive_seconds(row["collection_plus_optimizer_wall_seconds"]) for row in unity]
    if (not math.isclose(sum(left), native_seconds, rel_tol=1e-6, abs_tol=1e-6) or
            not math.isclose(sum(right), unity_seconds, rel_tol=1e-6, abs_tol=1e-6)):
        raise ValueError("per-round timings do not sum to the measured collection/optimizer time")
    rounds = [{"round": index, "speedup": baseline / current}
              for index, (current, baseline) in enumerate(zip(left, right), 1)]
    minimum = min(row["speedup"] for row in rounds)
    return {"scope": SCOPE, "minimum_round_speedup": minimum,
            "all_rounds_meet_5x": minimum >= 5, "rounds": rounds}


def compare(progress, progress_sha, native_identity, unity):
    if (native_identity.get("kind") != "native_training_measurement_identity" or
            type(native_identity.get("schema_version")) is not int or
            native_identity["schema_version"] != 1 or
            digest(native_identity.get("progress_sha256"), "native progress") != progress_sha):
        raise ValueError("native identity does not bind this progress snapshot")
    if (unity.get("kind") != "unity_training_throughput_measurement" or
            type(unity.get("schema_version")) is not int or
            unity["schema_version"] != 1 or unity.get("scope") != SCOPE):
        raise ValueError("incompatible Unity measurement scope or schema")
    for key in IDENTITIES:
        if digest(native_identity.get(key), key) != digest(unity.get(key), key):
            raise ValueError(f"declared {key} differs")
    if (progress.get("kind") != "native_training_session_progress" or
            type(progress.get("schema_version")) is not int or
            progress["schema_version"] != 1):
        raise ValueError("not a native training progress snapshot")
    metrics = progress.get("useful_training_throughput", {})
    if (not isinstance(metrics, dict) or metrics.get("scope") not in (
            "local_rollout_plus_optimizer", "distributed_order_to_last_receipt_plus_optimizer") or
            metrics.get("complete_round_coverage") is not True or
            metrics.get("excludes_holdout_and_setup") is not True):
        raise ValueError("native collection and optimizer timing is incomplete")
    native_rounds = round_contract(progress.get("rounds"))
    round_count = len(native_rounds)
    if (type(progress.get("completed_rounds")) is not int or
            progress["completed_rounds"] != round_count or
            type(metrics.get("completed_rounds")) is not int or
            metrics["completed_rounds"] != round_count or
            type(metrics.get("measured_collection_rounds")) is not int or
            metrics["measured_collection_rounds"] != round_count or
            native_rounds != round_contract(unity.get("rounds"))):
        raise ValueError("completed workloads or measurement coverage differ")
    steps = positive_integer(metrics.get("successful_world_steps"), "native world steps")
    rows = positive_integer(metrics.get("successful_policy_rows"), "native policy rows")
    if (steps != sum(row["world_steps"] for row in native_rounds) or
            steps != positive_integer(unity.get("successful_world_steps"), "Unity world steps") or
            rows != positive_integer(unity.get("successful_policy_rows"), "Unity policy rows")):
        raise ValueError("useful world steps or policy rows differ")
    native_seconds = positive_seconds(metrics.get("measured_collection_plus_optimizer_wall_seconds"))
    unity_seconds = positive_seconds(unity.get("collection_plus_optimizer_wall_seconds"))
    speedup = unity_seconds / native_seconds
    native_total = end_to_end_seconds(native_identity.get("end_to_end"), len(native_rounds))
    unity_total = end_to_end_seconds(unity.get("end_to_end"), len(native_rounds))
    full_speedup = (unity_total / native_total
                    if native_total is not None and unity_total is not None else None)
    sustained = sustained_round_comparison(
        progress["rounds"], unity["rounds"], native_seconds, unity_seconds,
    )
    return {
        "kind": "training_throughput_comparison", "scope": SCOPE,
        "equivalence_basis": "matching_operator_declared_inventory_and_learning_contract",
        "completed_rounds": len(native_rounds), "world_steps": steps, "policy_rows": rows,
        "native_world_steps_per_second": steps / native_seconds,
        "unity_world_steps_per_second": steps / unity_seconds,
        "native_policy_rows_per_second": rows / native_seconds,
        "unity_policy_rows_per_second": rows / unity_seconds,
        "measured_speedup": speedup,
        "collection_optimizer_meets_5x": speedup >= 5,
        "end_to_end_scope": END_TO_END_SCOPE,
        "native_end_to_end_wall_seconds": native_total,
        "unity_end_to_end_wall_seconds": unity_total,
        "end_to_end_speedup": full_speedup,
        "meets_5x_on_declared_workload": (full_speedup >= 5 if full_speedup is not None else None),
        "sustained_collection_optimizer": sustained,
        "learning_effectiveness_verified": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=(
        "Native identity fields: kind=native_training_measurement_identity, schema_version=1, "
        "progress_sha256, hardware_inventory_sha256, learning_contract_sha256. "
        "Unity fields: kind=unity_training_throughput_measurement, schema_version=1, "
        f"scope={SCOPE}, both identity digests, rounds (round, source_run_config_sha256, "
        "world_steps, optimizer_input_steps), successful_world_steps, successful_policy_rows, "
        "collection_plus_optimizer_wall_seconds. Both records may include end_to_end with "
        f"scope={END_TO_END_SCOPE}, wall_seconds, exit_code=0, completed_rounds. "
        "Identities and measurement scope require independent verification."
    ))
    parser.add_argument("native_progress", type=Path)
    parser.add_argument("native_identity", type=Path)
    parser.add_argument("unity_measurement", type=Path)
    args = parser.parse_args()
    try:
        progress, progress_sha = read_record(args.native_progress)
        identity, _ = read_record(args.native_identity)
        unity, _ = read_record(args.unity_measurement)
        print(json.dumps(compare(progress, progress_sha, identity, unity), indent=2, sort_keys=True))
    except (OSError, ValueError, TypeError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
