"""Distributed native rollout work orders and verified collection handoff.

The Experiment Hub or an operator launches the existing native collectors on
allocated machines. This module owns *only* immutable work-order identity and
the completed-bundle barrier; it does not replace the Hub, the simulation,
the MA-POCA learner or process/resource scheduling.
"""

import hashlib
import json
import math
from pathlib import Path
import re
import time

from native_training_artifacts import (
    atomic_json, file_sha256, native_source_contract_sha256,
    verified_source_scene_cache, combined_source_scene_cache,
    combined_rollout_lifecycle_metrics,
    combined_physics_collision_work,
    policy_runtime_sha256, native_source_runtime_sha256,
)
from native_gpu_allocation import GPU_MASK_ENVIRONMENTS
from native_mission_contract import (
    level_has_goal, verified_policy_observations, combined_policy_observations,
)


COLLECTOR_ID = re.compile(r"[A-Za-z0-9_-]{1,48}\Z")
HUB_JOB_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\Z")
HUB_MACHINE_ID = re.compile(r"[a-z][a-z0-9_-]{0,47}\Z")


def load_unique_json(data):
    """Reject ambiguous objects before validating distributed work identity."""
    def object_from_pairs(pairs):
        value = {}
        for key, item in pairs:
            if key in value:
                raise ValueError(f"duplicate JSON field: {key}")
            value[key] = item
        return value

    def reject_nonstandard_number(value):
        raise ValueError(f"nonstandard JSON numeric constant: {value}")

    def parse_finite_float(value):
        parsed = float(value)
        if not math.isfinite(parsed):
            raise ValueError(f"non-finite JSON number: {value}")
        return parsed

    return json.loads(
        data,
        object_pairs_hook=object_from_pairs,
        parse_constant=reject_nonstandard_number,
        parse_float=parse_finite_float,
    )


# Shared by distributed plans, source configs, local collectors, archive
# imports, and learner collection barriers. Capture artifacts are streamed
# separately and have independent limits.
MAX_DISTRIBUTED_JSON_BYTES = 16 * 1024 * 1024
MAX_BUNDLE_RECEIPT_BYTES = 2 * 1024 * 1024


def read_unique_json_document(path):
    """Return the exact bounded bytes and parsed value of a JSON document."""
    path = Path(path)
    with path.open("rb") as stream:
        raw = stream.read(MAX_DISTRIBUTED_JSON_BYTES + 1)
    if not raw or len(raw) > MAX_DISTRIBUTED_JSON_BYTES:
        raise ValueError(f"distributed JSON document is empty or oversized: {path}")
    return raw, load_unique_json(raw.decode("utf-8"))


def read_unique_json(path):
    """Bound a distributed JSON document before decoding or parsing it."""
    return read_unique_json_document(path)[1]


def read_plan(path):
    return _validate_collector_plan(
        read_unique_json(path)
    )


def derive_hub_resource_plan(hub_plan, total_worlds):
    """One fixed, portable source allocation from user-chosen Hub resources.

    Prefer a single native rollout process per machine: it batches neural
    inference once while persistent arena physics work fans out over the
    leased CPU cores. Large CPU leases may require several processes because
    each process supports at most 128 physical workers. A bounded,
    deterministic proportional split assigns World windows by CPU capacity;
    the existing measured between-round balancer corrects for heterogeneous
    hardware after sustained real SPS measurements.
    """
    if not isinstance(hub_plan, dict):
        raise ValueError("Hub resource plan must be a JSON object")
    entries = hub_plan.get("collectors")
    if (hub_plan.get("kind") != "native_hub_round_dispatch" or
            type(hub_plan.get("schema_version")) is not int or
            hub_plan["schema_version"] != 1 or
            hub_plan.get("schedule_start") is not True or
            hub_plan.get("confirm_unattended_start") is not True or
            not isinstance(entries, list) or not 1 <= len(entries) <= 16 or
            type(total_worlds) is not int or
            not len(entries) <= total_worlds <= len(entries) * 1024):
        raise ValueError("Hub resource plan requires 1..16 machines and 1..1024 worlds per machine")
    seen = set()
    machines = set()
    cpus = []
    gpu_minima = []
    gpu_counts = []
    for entry in entries:
        if (not isinstance(entry, dict) or
                not isinstance(entry.get("id"), str) or
                not COLLECTOR_ID.fullmatch(entry["id"]) or
                entry["id"] in seen or
                not isinstance(entry.get("machine_id"), str) or
                not HUB_MACHINE_ID.fullmatch(entry["machine_id"]) or
                entry["machine_id"] in machines or
                not isinstance(entry.get("resources"), dict)):
            raise ValueError("Hub source plan needs distinct issued collector and machine IDs")
        seen.add(entry["id"])
        machines.add(entry["machine_id"])
        cpu = entry["resources"].get("cpus")
        if type(cpu) is not int or not 1 <= cpu <= 32768:
            raise ValueError("Hub CPU resources must be positive finite quotas")
        cpus.append(cpu)
        resources = entry["resources"]
        devices = resources.get("gpus", [])
        if not isinstance(devices, list):
            raise ValueError("native GPU reservation list must be an array")
        gpu_count = resources.get("gpu_count", len(devices))
        if (type(gpu_count) is not int or gpu_count not in (0, 1, 2) or
                (devices and len(devices) != gpu_count) or
                (gpu_count and resources.get("gpu_mode", "exclusive") != "exclusive") or
                cpu < max(1, gpu_count)):
            raise ValueError("native Hub collector requires CPU-only or one/two exclusive GPUs with enough CPU actors")
        gpu_counts.append(gpu_count)
        gpu_minima.append(max(1, gpu_count))
    if any(gpu_counts) and hub_plan.get("confirm_gpu_start") is not True:
        raise ValueError("native Hub GPU collection requires explicit operator confirmation")
    if sum(gpu_minima) > total_worlds:
        raise ValueError("selected native GPU resources require at least one simulated World per GPU")

    # Allocate a minimum one arena per machine, then a fair capped share
    # proportional to fixed CPU budgets. No per-machine benchmark settings
    # or CPU-architecture guesses enter training/model lineage.
    counts = gpu_minima[:]
    for _ in range(total_worlds - sum(gpu_minima)):
        eligible = [i for i, count in enumerate(counts) if count < 1024]
        if not eligible:
            raise ValueError("Hub source plan exhausted available native World slots")
        selected = max(eligible, key=lambda i: (
            cpus[i] / (counts[i] + 1), -i,
        ))
        counts[selected] += 1

    current = 0
    collectors = []
    for entry, cpus_reserved, worlds, gpu_floor in zip(
            entries, cpus, counts, gpu_minima):
        processes = min(worlds, max(gpu_floor, (cpus_reserved + 127) // 128))
        physics = min(128, max(1, cpus_reserved // processes),
                      max(1, worlds // processes))
        collectors.append({
            "id": entry["id"],
            "world_start": current,
            "world_count": worlds,
            "rollout_workers": processes,
            "physics_workers": physics,
            # Preserve the EXACT Hub GPU count in the immutable collector
            # order. Physical device identities remain owned by the Hub's
            # machine-local exclusive lease; never export PCI IDs as ordinals.
            "hub_gpu_count": entry["resources"].get(
                "gpu_count", len(entry["resources"].get("gpus", [])),
            ),
        })
        current += worlds
    return _validate_collector_plan({"collectors": collectors})


def _issued_allocations(path, baseline):
    """Recover the immutable allocations of an issued round, including on resume."""
    orders = read_unique_json(path)
    if (orders.get("kind") != "native_distributed_collection_orders" or
            type(orders.get("schema_version")) is not int or
            orders["schema_version"] != 1 or
            not isinstance(orders.get("jobs"), list)):
        raise ValueError(f"invalid issued native collection order: {path}")
    keys = ("id", "world_start", "world_count", "rollout_workers", "physics_workers",
            "rollout_gpus", "rollout_gpu_mask", "hub_gpu_count")
    previous = {"collectors": [
        {key: job[key] for key in keys if key in job} for job in orders["jobs"]
    ]}
    read_plan_document = _validate_collector_plan(previous)
    original = {item["id"]: item for item in baseline["collectors"]}
    if (len(read_plan_document["collectors"]) != len(original) or
            any(item["id"] not in original or
                item["rollout_workers"] != original[item["id"]]["rollout_workers"] or
                item.get("physics_workers") != original[item["id"]].get("physics_workers") or
                item.get("rollout_gpus") != original[item["id"]].get("rollout_gpus") or
                item.get("rollout_gpu_mask") != original[item["id"]].get("rollout_gpu_mask") or
                item.get("hub_gpu_count") != original[item["id"]].get("hub_gpu_count")
                for item in read_plan_document["collectors"])):
        raise ValueError(f"issued collector resources differ from pinned plan: {path}")
    initial = sorted(baseline["collectors"], key=lambda row: row["world_start"])
    actual = sorted(read_plan_document["collectors"], key=lambda row: row["world_start"])
    if (actual[0]["world_start"] != initial[0]["world_start"] or
            sum(row["world_count"] for row in actual) !=
            sum(row["world_count"] for row in initial) or
            any(left["world_start"] + left["world_count"] != right["world_start"]
                for left, right in zip(actual, actual[1:]))):
        raise ValueError(f"issued collector world domain differs from pinned plan: {path}")
    return read_plan_document


def _validate_collector_plan(plan):
    if not isinstance(plan, dict) or set(plan) != {"collectors"}:
        raise ValueError("distributed plan must contain only collectors")
    collectors = plan["collectors"]
    if not isinstance(collectors, list) or not collectors or len(collectors) > 256:
        raise ValueError("distributed plan must list 1..256 collector allocations")
    seen = set()
    ranges = []
    for item in collectors:
        required = {"id", "world_start", "world_count", "rollout_workers"}
        if (not isinstance(item, dict) or
                not required.issubset(item) or
                set(item) - required - {
                    "physics_workers", "rollout_gpus", "rollout_gpu_mask",
                    "hub_gpu_count",
                }):
            raise ValueError("collector needs id, world_start, world_count, rollout_workers and optional physics_workers")
        name, start, count, workers = (item[key] for key in (
            "id", "world_start", "world_count", "rollout_workers",
        ))
        if (not isinstance(name, str) or not COLLECTOR_ID.fullmatch(name) or
                name in seen or type(start) is not int or
                type(count) is not int or type(workers) is not int or
                start < 0 or start + count > (1 << 63) or
                not 1 <= count <= 1024 or not 1 <= workers <= min(count, 256) or
                ("physics_workers" in item and
                 (type(item["physics_workers"]) is not int or
                  not 1 <= item["physics_workers"] <= 128))):
            raise ValueError(f"invalid or duplicate collector allocation: {name!r}")
        if "hub_gpu_count" in item:
            leased = item["hub_gpu_count"]
            if (type(leased) is not int or leased not in (0, 1, 2) or
                    leased > workers or leased > count or
                    "rollout_gpus" in item or "rollout_gpu_mask" in item):
                raise ValueError(
                    f"Hub GPU lease count conflicts with native collector allocation: {name!r}"
                )
        if "rollout_gpus" in item:
            gpus = item["rollout_gpus"]
            if (not isinstance(gpus, list) or not 1 <= len(gpus) <= workers or
                    any(type(gpu) is not int or not 0 <= gpu <= 255 for gpu in gpus) or
                    len(set(gpus)) != len(gpus) or
                    item.get("rollout_gpu_mask", "CUDA_VISIBLE_DEVICES")
                    not in GPU_MASK_ENVIRONMENTS):
                raise ValueError(f"invalid collector GPU allocation: {name!r}")
        elif "rollout_gpu_mask" in item:
            raise ValueError("collector GPU visibility selector requires rollout_gpus")
        seen.add(name)
        ranges.append((start, start + count, name))
    for left, right in zip(sorted(ranges), sorted(ranges)[1:]):
        if left[1] > right[0]:
            raise ValueError(f"collector world-index ranges overlap: {left[2]} and {right[2]}")
    return plan


def balanced_round_plan(root, baseline, completed, round_number):
    """Choose only the next unissued collector window from verified round receipts.

    Machine/process/physics resources remain exactly as allocated. Across a
    contiguous world interval, transfer at most 10% of either participant's
    worlds between rounds, once per four rounds, after three sustained
    measurements. An interrupted round reuses its *issued* order verbatim.
    This is straggler reduction, not process/concurrency autotuning.
    """
    _validate_collector_plan(baseline)
    ordered = sorted(baseline["collectors"], key=lambda item: item["world_start"])
    if any(left["world_start"] + left["world_count"] != right["world_start"]
           for left, right in zip(ordered, ordered[1:])):
        raise ValueError("automatic collector balancing requires contiguous world windows")
    issued = root / f"collection-round-{round_number:05d}.json"
    if issued.exists():
        return _issued_allocations(issued, baseline), {"reason": "issued_order_reused"}

    current = baseline
    if completed:
        last = root / f"collection-round-{len(completed):05d}.json"
        if not last.is_file():
            raise ValueError(f"completed distributed round has no pinned order: {last}")
        current = _issued_allocations(last, baseline)
    if len(ordered) < 2 or round_number < 4 or round_number % 4 != 0:
        return current, {"reason": "stable_allocation"}

    # Only three *completed*, independently measured rounds can move work.
    # Recent structural changes to process counts or the runtime invalidate
    # comparability; small/short startup-bound samples do not drive changes.
    if len(completed) < 3:
        return current, {"reason": "insufficient_history"}
    ids = {item["id"] for item in current["collectors"]}
    by_id = {item["id"]: item for item in current["collectors"]}
    rates = {name: [] for name in ids}
    runners = {name: set() for name in ids}
    for _, record in completed[-3:]:
        metrics = record.get("rollout_metrics")
        samples = metrics.get("collectors") if isinstance(metrics, dict) else None
        if not isinstance(samples, list) or len(samples) != len(ids) or (
                {row.get("id") for row in samples if isinstance(row, dict)} != ids):
            return current, {"reason": "incomplete_collector_measurements"}
        for row in samples:
            job = by_id[row["id"]]
            partition = row.get("partition")
            worlds = partition.get("world_count") if isinstance(partition, dict) else None
            seconds = row.get("wall_seconds")
            steps = row.get("world_steps")
            if (worlds != job["world_count"] or
                    row.get("rollout_processes") != job["rollout_workers"] or
                    row.get("physics_workers_per_process") != job.get("physics_workers", 1) or
                    type(seconds) not in (float, int) or not math.isfinite(seconds) or
                    seconds < 30.0 or type(steps) is not int or steps < 2000 or
                    not isinstance(row.get("native_runner_sha256"), str)):
                return current, {"reason": "unrepresentative_collector_measurements"}
            runners[row["id"]].add(row["native_runner_sha256"])
            rates[row["id"]].append(worlds / seconds)
    # Windows, Linux and distinct CPU architectures legitimately build
    # different native executables. Require implementation stability within
    # each collector, not byte-identical executables across machines.
    if any(len(hashes) != 1 for hashes in runners.values()) or any(
        max(samples) > min(samples) * 1.15 for samples in rates.values()
    ):
        return current, {"reason": "unstable_collector_measurements"}

    # Median worlds/second is the observed time to complete real arenas,
    # not CPU clock rate or the misleading sum of parallel worker wall times.
    medians = {name: sorted(samples)[1] for name, samples in rates.items()}
    # Consider every feasible donor/recipient pair. The quickest
    # collector may already be at capacity, and tied stragglers may
    # require moving work from more than one machine in the same round.
    counts = {name: by_id[name]["world_count"] for name in ids}
    remaining_out = {name: min(counts[name] - by_id[name]["rollout_workers"],
                               max(1, counts[name] // 10)) for name in ids}
    remaining_in = {name: min(1024 - counts[name],
                              max(1, counts[name] // 10)) for name in ids}
    def objective(allocation):
        return tuple(sorted((allocation[name] / medians[name] for name in ids),
                            reverse=True))

    old_makespan = objective(counts)[0]
    transfers = 0
    ordered_ids = sorted(ids)
    while True:
        current_score = objective(counts)
        best = None
        best_score = current_score
        # For a fixed donor, the best recipient has the lowest completion
        # time after receiving one world. If those times tie, prefer the
        # recipient with the higher current time, then the original ID order.
        # This removes the pairwise search without changing the sorted
        # makespan objective or its deterministic tie breaking.
        recipients = sorted(
            (name for name in ordered_ids if remaining_in[name] > 0),
            key=lambda name: (
                (counts[name] + 1) / medians[name],
                -counts[name] / medians[name],
                name,
            ),
        )
        for donor in ordered_ids:
            if remaining_out[donor] <= 0:
                continue
            recipient = next((name for name in recipients if name != donor), None)
            if recipient is None:
                continue
            candidate = counts.copy()
            candidate[donor] -= 1
            candidate[recipient] += 1
            score = objective(candidate)
            if score < best_score:
                best = donor, recipient
                best_score = score
        if best is None:
            break
        donor, recipient = best
        counts[donor] -= 1
        counts[recipient] += 1
        remaining_out[donor] -= 1
        remaining_in[recipient] -= 1
        transfers += 1

    best_makespan = objective(counts)[0]
    if not transfers or best_makespan > old_makespan * 0.98:
        return current, {"reason": "insufficient_predicted_improvement"}

    # Preserve the full, deterministic global world-index set, even when
    # its original base is nonzero. Only the collector partitions change.
    start = ordered[0]["world_start"]
    intervals = {}
    for item in sorted(current["collectors"], key=lambda row: row["world_start"]):
        intervals[item["id"]] = start
        start += counts[item["id"]]
    plan = {"collectors": [
        {**item, "world_start": intervals[item["id"]],
         "world_count": counts[item["id"]]}
        for item in current["collectors"]
    ]}
    _validate_collector_plan(plan)
    return plan, {
        "reason": "measured_straggler_reduction",
        "worlds_transferred": transfers,
        "world_count_changes": {name: counts[name] - by_id[name]["world_count"]
                                for name in sorted(ids)},
        "predicted_longest_seconds_before": old_makespan,
        "predicted_longest_seconds_after": best_makespan,
        "collector_worlds_per_second": medians,
    }


def make_orders(root, round_number, seed_offset, plan, run, checkpoint, manifest, learner_slot):
    if type(round_number) is not int or round_number <= 0:
        raise ValueError("distributed round number must be positive")
    source_run_bytes, source = read_unique_json_document(run["path"])
    source_run_sha256 = hashlib.sha256(source_run_bytes).hexdigest()
    if source_run_sha256 != run["sha256"]:
        raise ValueError("distributed source run changed after discovery")
    source_run_id = source.get("run_id")
    if not isinstance(source_run_id, str) or not source_run_id.strip():
        raise ValueError("distributed collectors require a source run ID")
    identity = {
        "source_run_id": source_run_id,
        "source_run_sha256": source_run_sha256,
        "checkpoint_sha256": file_sha256(checkpoint),
        "manifest_sha256": file_sha256(manifest),
        "learner_slot": learner_slot,
        "seed_offset": seed_offset,
        "round": round_number,
        "session": str(root),
        "collectors": plan["collectors"],
    }
    digest = hashlib.sha256(json.dumps(
        identity, sort_keys=True, separators=(",", ":"),
    ).encode("utf-8")).hexdigest()
    orders = {
        "schema_version": 1,
        "kind": "native_distributed_collection_orders",
        "source_run_id": source_run_id,
        "source_run_config": run["path"],
        "source_run_config_sha256": source_run_sha256,
        "source_run_contract_sha256": native_source_contract_sha256(
            Path(run["path"]), source_document=source,
        ),
        "source_run_contract_version": 2,
        "policy_runtime_sha256": policy_runtime_sha256(),
        "native_source_runtime_sha256": native_source_runtime_sha256(),
        "checkpoint": str(checkpoint),
        "input_checkpoint_sha256": identity["checkpoint_sha256"],
        "model_manifest": str(manifest),
        "input_manifest_sha256": identity["manifest_sha256"],
        "learner_slot": learner_slot,
        "seed_offset": seed_offset,
        "round": round_number,
        "jobs": [],
    }
    for item in plan["collectors"]:
        job_id = hashlib.sha256((digest + ":" + item["id"]).encode("utf-8")).hexdigest()
        # A Hub bees_native_collect adapter publishes a completed bundle
        # under its immutable Hub job UUID. Reuse that directory when the
        # collector ID is the Hub job, rather than adding a second inbox
        # naming/transport protocol. Standalone collectors retain the
        # session-local work-order name.
        basename = (item["id"] if HUB_JOB_ID.fullmatch(item["id"])
                    else f"native-r{round_number:05d}-{item['id']}-{job_id[:12]}")
        orders["jobs"].append({
            **item,
            "collection_id": job_id,
            "bundle_directory": basename,
            # Agent maps input paths to its own machine; the SHA-256
            # identities above remain unchanged across operating systems.
            "collector_options": [
                "--collect-only", "--collection-id", job_id,
                "--seed-offset", str(seed_offset),
                "--rollout-world-start", str(item["world_start"]),
                "--rollout-worlds", str(item["world_count"]),
                "--rollout-workers", str(item["rollout_workers"]),
                *([] if "physics_workers" not in item else [
                    "--physics-workers", str(item["physics_workers"]),
                ]),
                *([] if "rollout_gpus" not in item else [
                    "--rollout-gpus", ",".join(str(gpu) for gpu in item["rollout_gpus"]),
                    "--rollout-gpu-mask", item.get("rollout_gpu_mask", "CUDA_VISIBLE_DEVICES"),
                ]),
            ],
        })
    path = root / f"collection-round-{round_number:05d}.json"
    if path.exists():
        previous = read_unique_json(path)
        # Previously issued orders keep their original identity on resume.
        if "policy_runtime_sha256" not in previous:
            orders.pop("policy_runtime_sha256")
        if "native_source_runtime_sha256" not in previous:
            orders.pop("native_source_runtime_sha256")
        if "source_run_contract_sha256" not in previous:
            # Pre-portable work orders retain exact-byte source identity.
            legacy = {k: v for k, v in orders.items()
                      if k not in ("source_run_contract_sha256",
                                   "source_run_contract_version")}
            if previous != legacy:
                raise ValueError(f"distributed round work order changed: {path}")
            return previous, path
        if "source_run_contract_version" not in previous:
            # Previously issued portable v1 orders included allocation
            # defaults in their physical digest. Retain that exact contract
            # and accept old/new collector receipts for its original hash.
            legacy = {k: v for k, v in orders.items()
                      if k != "source_run_contract_version"}
            legacy["source_run_contract_sha256"] = native_source_contract_sha256(
                Path(run["path"]), include_allocation=True,
            )
            if previous != legacy:
                raise ValueError(f"distributed round work order changed: {path}")
            return previous, path
        if previous != orders:
            raise ValueError(f"distributed round work order changed: {path}")
    else:
        atomic_json(path, orders)
    return orders, path


def expected_gpu_allocation(job):
    """Physical placement is part of an immutable collector order, not a
    runtime-selected or inferred allocation. Missing means no override.
    """
    gpus = job.get("rollout_gpus")
    if gpus is None:
        return None
    return {
        "visibility_environment": job.get("rollout_gpu_mask", "CUDA_VISIBLE_DEVICES"),
        "physical_gpu_ids": gpus,
        "worker_gpu_ids": [gpus[index % len(gpus)]
                           for index in range(job["rollout_workers"])],
    }


def read_bundle_receipt(path):
    """Read the same bounded receipt bytes for local, archive and Hub consumers."""
    path = Path(path)
    if path.parent.is_symlink() or path.is_symlink() or not path.is_file():
        raise ValueError(f"distributed collector receipt is not an owned file: {path}")
    with path.open("rb") as stream:
        raw = stream.read(MAX_BUNDLE_RECEIPT_BYTES + 1)
    if not raw or len(raw) > MAX_BUNDLE_RECEIPT_BYTES:
        raise ValueError(f"distributed collector receipt is empty or oversized: {path}")
    return raw


def same_json_value(actual, expected):
    """Compare receipt values without Python's bool-as-int equivalence."""
    if type(actual) is not type(expected):
        return False
    if isinstance(expected, dict):
        return actual.keys() == expected.keys() and all(
            same_json_value(actual[key], value)
            for key, value in expected.items()
        )
    if isinstance(expected, list):
        return len(actual) == len(expected) and all(
            same_json_value(left, right)
            for left, right in zip(actual, expected)
        )
    return actual == expected


def verify_bundle(path, job, orders):
    # A partially delivered receipt can be arbitrarily large; limit memory
    # before JSON parsing or admitting any optimizer work item.
    raw = read_bundle_receipt(path)
    receipt = load_unique_json(raw)
    partition = receipt.get("partition")
    # A Hub-authorized one/two-GPU lease must produce its exact count of
    # verified GPU forwards. CPU-only issued work cannot silently claim
    # accelerator execution. Existing standalone orders retain their
    # original explicit-ordinal GPU identity.
    if "hub_gpu_count" in job:
        leased = job["hub_gpu_count"]
        actual = receipt.get("leased_gpu_inference") is True
        if actual != (leased > 0) or (
                actual and receipt.get("leased_gpu_count", 1) != leased):
            raise ValueError(f"native collector did not use its pinned Hub GPU lease: {path}")
    if "source_run_contract_sha256" not in orders:
        source_matches = receipt.get("run_config_sha256") == orders["source_run_config_sha256"]
    elif orders.get("source_run_contract_version") == 2:
        source_matches = receipt.get("source_run_contract_sha256") == orders["source_run_contract_sha256"]
    else:
        # v1 collectors wrote the digest in the original field; updated
        # collectors also publish it explicitly alongside the v2 value.
        source_matches = receipt.get(
            "source_run_contract_sha256_v1",
            receipt.get("source_run_contract_sha256"),
        ) == orders["source_run_contract_sha256"]
    expected = (
        same_json_value(receipt.get("schema_version"), 1) and
        receipt.get("kind") == "native_rollout_bundle" and
        receipt.get("collection_id") == job["collection_id"] and
        receipt.get("input_manifest_sha256") == orders["input_manifest_sha256"] and
        receipt.get("input_checkpoint_sha256") == orders["input_checkpoint_sha256"] and
        source_matches and
        same_json_value(receipt.get("seed_offset"), orders["seed_offset"]) and
        same_json_value(receipt.get("learner_slot"), orders["learner_slot"]) and
        same_json_value(receipt.get("rollout_worlds"), job["world_count"]) and
        same_json_value(receipt.get("rollout_processes"), job["rollout_workers"]) and
        same_json_value(receipt.get("gpu_allocation"), expected_gpu_allocation(job)) and
        # Resource constraints belong to the signed work order. Verify
        # explicit allocations rather than trusting collector assertions.
        ("physics_workers" not in job or
         same_json_value(
             receipt.get("physics_workers_per_process"), job["physics_workers"],
         )) and
        isinstance(partition, dict) and
        partition.get("source_run_id") == orders["source_run_id"] and
        same_json_value(partition.get("world_start"), job["world_start"]) and
        same_json_value(partition.get("world_count"), job["world_count"]) and
        isinstance(receipt.get("captures"), list) and receipt["captures"]
    )
    if not expected:
        raise ValueError(f"distributed collector returned a mismatched or stale bundle: {path}")
    if ("policy_runtime_sha256" in orders and
            receipt.get("policy_runtime_sha256") != orders["policy_runtime_sha256"]):
        raise ValueError(f"collector used a different policy runtime: {path}")
    if ("native_source_runtime_sha256" in orders and
            receipt.get("native_source_runtime_sha256") != orders["native_source_runtime_sha256"]):
        raise ValueError(f"collector used a different native runtime source: {path}")
    for key in ("native_runner_sha256", "policy_worker_sha256"):
        digest = receipt.get(key)
        if not isinstance(digest, str) or len(digest) != 64 or any(
            char not in "0123456789abcdef" for char in digest
        ):
            raise ValueError(f"collector did not pin its runtime implementation: {path}")
    metrics = receipt.get("rollout_metrics")
    if not isinstance(metrics, dict) or any(
        type(metrics.get(key)) is not int or metrics[key] <= 0
        for key in ("successful_world_steps", "successful_policy_rows", "worlds", "episodes")
    ) or metrics["worlds"] != job["world_count"] or (
        type(metrics.get("wall_seconds")) not in (int, float) or
        not math.isfinite(metrics["wall_seconds"]) or metrics["wall_seconds"] <= 0
    ):
        raise ValueError(f"distributed collector returned invalid work measurements: {path}")
    observation_work = metrics.get("policy_observations")
    # Mission goals have been encoded by the physical host since native
    # objective support. Reject an old collector that would silently
    # train against a blind policy despite a valid capture file.
    source_run = Path(orders["source_run_config"])
    source_run_bytes, source = read_unique_json_document(source_run)
    if hashlib.sha256(source_run_bytes).hexdigest() != orders["source_run_config_sha256"]:
        raise ValueError("distributed source run changed after work-order issuance")
    contract_version = orders.get("source_run_contract_version")
    if "source_run_contract_sha256" in orders:
        if contract_version not in (None, 2):
            raise ValueError("distributed work order has an unsupported source contract version")
        current_contract = native_source_contract_sha256(
            source_run,
            include_allocation=contract_version is None,
            source_document=source,
        )
        if current_contract != orders["source_run_contract_sha256"]:
            raise ValueError("distributed source gameplay contract differs from its work order")
    start = job["world_start"]
    count = job["world_count"]
    authored = source.get("levels")
    if not isinstance(authored, list) or not authored:
        raise ValueError("distributed source has no authentic authored Level templates")
    # Match train_policy_round.expand_rollout_worlds: replicas cycle the
    # source template list by GLOBAL world index. A 64-world collector can
    # legitimately be allocated from just one authored Level; slicing the
    # template list would reject such perfectly valid high-throughput jobs.
    has_mission = any(
        level_has_goal(authored[index % len(authored)])
        for index in range(start, start + count)
    )
    verified_policy_observations(observation_work, require_goal=has_mission)
    # The selected replica's original scene/goal identity is stable even
    # when its runtime world and seed are derived for this machine.
    if "source_scene_template_cache" in metrics:
        metrics["source_scene_template_cache"] = verified_source_scene_cache(

            metrics["source_scene_template_cache"],
            metrics["worlds"], metrics["episodes"],
        )
    per_process = receipt.get("physics_workers_per_process", 1)
    if type(per_process) is not int or not 1 <= per_process <= 128:
        raise ValueError(f"distributed collector has invalid physics allocation: {path}")
    if "leased_gpu_inference" in receipt and receipt["leased_gpu_inference"] is not True:
        raise ValueError(f"invalid leased-GPU collector receipt marker: {path}")
    count = receipt.get("leased_gpu_count", 1) if receipt.get("leased_gpu_inference") else None
    if receipt.get("leased_gpu_inference"):
        # Previous single-device receipts predate the explicit count field.
        # Dual leases require actual physical GPU identity and completed work.
        if (type(count) is not int or count not in (1, 2) or
                count > receipt["rollout_processes"]):
            raise ValueError(f"GPU collector declared an impossible leased-device count: {path}")
    elif count is not None:
        raise ValueError(f"collector supplied a GPU device count without a verified lease: {path}")
    if receipt.get("gpu_allocation") is not None or receipt.get("leased_gpu_inference"):
        proof = metrics.get("gpu_inference")
        if count == 2:
            if not isinstance(proof, dict):
                raise ValueError(f"dual-GPU collection has no physical execution proof: {path}")
            identities = proof.get("gpu_device_identities")
            pci_addresses = proof.get("gpu_pci_addresses")
            # Old, already completed ROCm receipts recorded real PCI
            # addresses before common physical CUDA/HIP identities existed.
            # Accept those exact PCI proofs, never requested GPU ordinals.
            if identities is None and isinstance(pci_addresses, list):
                identities = [f"hip_pci:{pci}" for pci in pci_addresses
                              if isinstance(pci, str)]
            pci_pattern = r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]"
            uuid_pattern = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
            def valid_identity(value):
                if not isinstance(value, str):
                    return False
                if value.startswith(("hip_pci:", "cuda_pci:")):
                    return re.fullmatch(pci_pattern, value.split(":", 1)[1]) is not None
                if value.startswith("cuda_uuid:"):
                    return re.fullmatch(uuid_pattern, value.split(":", 1)[1]) is not None
                return False
            if (not isinstance(identities, list) or len(identities) != 2 or
                    sorted(identities) != identities or
                    len(set(identities)) != 2 or
                    not all(valid_identity(item) for item in identities)):
                raise ValueError(
                    f"GPU collector did not prove two distinct physical devices: {path}"
                )
        if (not isinstance(proof, dict) or
                type(proof.get("verified_workers")) is not int or
                proof["verified_workers"] != receipt["rollout_processes"] or
                type(proof.get("model_forwards")) is not int or
                proof["model_forwards"] < proof["verified_workers"] or
                type(proof.get("agent_rows")) is not int or
                proof["agent_rows"] < proof["model_forwards"] or
                proof["agent_rows"] > metrics["successful_policy_rows"]):
            raise ValueError(f"GPU collector has no verified model forward evidence: {path}")
    if count == 2:
        device_rows = proof.get("per_device")
        if not isinstance(device_rows, list) or len(device_rows) != 2:
            raise ValueError(f"dual-GPU collector has no complete physical work attribution: {path}")
        device_ids = [
            row.get("gpu_device_identity",
                    "hip_pci:" + row["gpu_pci_address"]
                    if isinstance(row, dict) and
                        isinstance(row.get("gpu_pci_address"), str) else None)
            if isinstance(row, dict) else None
            for row in device_rows
        ]
        if device_ids != identities:
            raise ValueError(
                f"dual-GPU collector work does not match its physically attested devices: {path}"
            )
        pci_rows = sorted(row["gpu_pci_address"] for row in device_rows
                          if "gpu_pci_address" in row)
        if (proof.get("gpu_pci_addresses") is not None and
                proof["gpu_pci_addresses"] != pci_rows):
            raise ValueError(f"dual-GPU collector PCI work attribution differs from proof: {path}")
        for row in device_rows:
            if any(type(row.get(key)) is not int or row[key] <= 0
                   for key in ("rollout_processes", "model_forwards",
                               "gpu_agent_rows", "successful_world_steps",
                               "successful_policy_rows")):
                raise ValueError(f"invalid per-GPU native collection work counters: {path}")
        if (sum(item["rollout_processes"] for item in device_rows) != receipt["rollout_processes"] or
                sum(item["model_forwards"] for item in device_rows) != proof["model_forwards"] or
                sum(item["gpu_agent_rows"] for item in device_rows) != proof["agent_rows"] or
                sum(item["successful_world_steps"] for item in device_rows) != metrics["successful_world_steps"] or
                sum(item["successful_policy_rows"] for item in device_rows) != metrics["successful_policy_rows"]):
            raise ValueError(f"dual-GPU collector physical work attribution does not reconcile: {path}")
    # Optional GPU staging observations originate from the resident policy
    # worker. Reject impossible quantities before they can become a signed
    # optimizer input or be aggregated into an Experiment Hub chart.
    if isinstance(metrics.get("gpu_inference"), dict):
        evidence = metrics["gpu_inference"]
        staging = evidence.get("accelerator_input_staging")
        if staging is not None:
            fields = ("device_buffer_growths", "device_input_reused_forwards",
                      "device_rows_staged")
            if (not isinstance(staging, dict) or
                    type(staging.get("workers_observed")) is not int or
                    not 1 <= staging["workers_observed"] <= evidence["verified_workers"] or
                    any(type(staging.get(key)) is not int or staging[key] < 0
                        for key in fields) or
                    staging["device_buffer_growths"] +
                        staging["device_input_reused_forwards"] >
                        evidence["model_forwards"] or
                    staging["device_rows_staged"] > evidence["agent_rows"]):
                raise ValueError(f"native collector reported impossible GPU staging work: {path}")
        devices = evidence.get("per_device", [])
        for device in devices:
            device_staging = device.get("accelerator_input_staging")
            if device_staging is None:
                continue
            if (not isinstance(device_staging, dict) or
                    type(device_staging.get("workers_observed")) is not int or
                    not 1 <= device_staging["workers_observed"] <= device["rollout_processes"] or
                    any(type(device_staging.get(key)) is not int or
                        device_staging[key] < 0 for key in (
                            "device_buffer_growths", "device_input_reused_forwards",
                            "device_rows_staged")) or
                    device_staging["device_buffer_growths"] +
                        device_staging["device_input_reused_forwards"] >
                        device["model_forwards"] or
                    device_staging["device_rows_staged"] > device["gpu_agent_rows"]):
                raise ValueError(f"native collector has invalid per-device GPU staging: {path}")
    process_tree = metrics.get("windows_rollout_process_tree")
    if process_tree is not None:
        if (not isinstance(process_tree, dict) or
                process_tree.get("scope") != "completed_jobs_this_invocation" or
                type(process_tree.get("observed_jobs")) is not int or
                not 1 <= process_tree["observed_jobs"] <= receipt["rollout_processes"] or
                any(type(process_tree.get(key)) is not int or
                    process_tree[key] < 0 for key in (
                        "owned_processes_total",
                        "owned_processes_active_after_host_exit",
                    )) or
                process_tree["owned_processes_total"] < process_tree["observed_jobs"] or
                process_tree["owned_processes_active_after_host_exit"] >
                    process_tree["owned_processes_total"] or
                type(process_tree.get("owned_process_cpu_seconds")) not in (float, int) or
                not math.isfinite(process_tree["owned_process_cpu_seconds"]) or
                process_tree["owned_process_cpu_seconds"] < 0):
            raise ValueError(f"collector supplied invalid Windows process-tree evidence: {path}")
    requested = metrics.get("requested_physics_worker_slots")
    capacity = receipt["rollout_processes"] * per_process
    # Historical bundles did not record model-step CPU limits. Their
    # absent field denotes the old single-worker default, not a claimed
    # measurement. Explicit allocations always require an exact matching
    # simulator receipt.
    if requested is not None or "physics_workers" in job:
        if type(requested) is not int or requested != capacity:
            raise ValueError(f"distributed collector physics allocation and measured receipt disagree: {path}")
    return {
        "path": str(path.resolve()),
        "sha256": hashlib.sha256(raw).hexdigest(),
        "collector_id": job["id"],
        "partition": partition,
        "rollout_processes": receipt["rollout_processes"],
        "physics_workers_per_process": receipt.get("physics_workers_per_process", 1),
        "native_runner_sha256": receipt["native_runner_sha256"],
        "policy_worker_sha256": receipt["policy_worker_sha256"],
        "metrics": metrics,
    }


def wait_for_collections(inbox, orders, timeout_seconds, progress=None,
                         archive_inbox=None, check_unfinished=None, delivery_event=None,
                         verified_delivery_digest=None):
    """Verify delivered bundles concurrently and return them in issued order."""
    from concurrent.futures import ThreadPoolExecutor
    from collections import deque
    from threading import Event
    from transfer_policy_bundle import verify_bundle_files, import_bundle_archive

    if not inbox.is_dir():
        raise ValueError(f"collector inbox must be an existing directory: {inbox}")
    if archive_inbox is not None and not archive_inbox.is_dir():
        raise ValueError(f"collector archive inbox must already exist: {archive_inbox}")

    jobs = orders["jobs"]
    ids = set()
    directories = set()
    for job in jobs:
        job_id, name = job["id"], job["bundle_directory"]
        if (not isinstance(job_id, str) or not COLLECTOR_ID.fullmatch(job_id) or
                not isinstance(name, str) or
                re.fullmatch(r"[A-Za-z0-9_-]{1,96}", name) is None):
            raise ValueError("invalid collector identity in issued order")
        if job_id in ids or name in directories:
            raise ValueError("duplicate collector identity in issued orders")
        ids.add(job_id)
        directories.add(name)
    if not jobs:
        return []

    def verify_delivery(job):
        name = job["bundle_directory"]
        receipt = inbox / name / "rollout-bundle.json"
        imported = None
        if not receipt.is_file():
            if archive_inbox is None:
                raise FileNotFoundError(f"collector delivery disappeared: {receipt}")
            archive = archive_inbox / (name + ".tar")
            imported = import_bundle_archive(archive, job, orders, inbox)
        verified = verify_bundle(receipt, job, orders)
        if imported is not None:
            # Import hashes every artifact while writing it. Bind that work
            # to the published receipt without rereading the entire capture.
            # The learner verifies the files again at its consumption boundary.
            if imported["receipt_sha256"] != verified["sha256"]:
                raise ValueError("collector receipt changed during archive publication")
        else:
            digest = (
                verified_delivery_digest(orders, job["id"])
                if verified_delivery_digest is not None else None
            )
            if digest is None:
                verify_bundle_files(receipt, expected_receipt_sha256=verified["sha256"])
            elif digest != verified["sha256"]:
                raise ValueError("collector receipt changed after verified upload")
            # The live receiver hashed every artifact while writing it.
            # The learner verifies the files again at its consumption boundary.
        return verified, imported, receipt

    started = time.monotonic()
    results = {}
    pending = {}
    undiscovered = {job["id"]: job for job in jobs}
    ready = deque()
    next_hub_check = 0.0
    wake = delivery_event if delivery_event is not None else Event()
    workers = min(4, len(jobs))
    # Keep both active verification and queued work bounded. Large captures
    # are hashed as streams by verify_bundle_files; no bundle is loaded here.
    with ThreadPoolExecutor(max_workers=workers, thread_name_prefix="bees-bundle-verify") as pool:
        while len(results) < len(jobs):
            # Clear before inspecting receipts and futures. A completion
            # after this point wakes the wait, and an earlier one is visible
            # in the scan below. Shared directories still need periodic
            # checks because external publishers cannot signal this event.
            wake.clear()
            # Remember deliveries even when all verification slots are busy.
            # Only undiscovered jobs need filesystem checks on subsequent wakes.
            for job_id, job in tuple(undiscovered.items()):
                name = job["bundle_directory"]
                receipt_exists = (inbox / name / "rollout-bundle.json").is_file()
                archive_exists = (
                    archive_inbox is not None and (archive_inbox / (name + ".tar")).is_file()
                )
                if receipt_exists or archive_exists:
                    ready.append(job)
                    del undiscovered[job_id]
            while ready and len(pending) < workers:
                job = ready.popleft()
                job_id = job["id"]
                future = pool.submit(verify_delivery, job)
                pending[future] = job_id
                future.add_done_callback(lambda _future: wake.set())

            # Only missing deliveries belong to the Hub barrier. Verification
            # can continue after the delivery deadline without reclassifying
            # a received collector as unfinished.
            missing = tuple(undiscovered)
            if missing and check_unfinished is not None and time.monotonic() >= next_hub_check:
                check_unfinished(tuple(missing))
                next_hub_check = time.monotonic() + 1.0
            if missing and timeout_seconds > 0 and time.monotonic() - started >= timeout_seconds:
                raise TimeoutError(f"distributed native collectors have not delivered: {missing}")

            done = [future for future in pending if future.done()]
            if not done:
                wake.wait(timeout=1.0)
                continue
            for future in done:
                job_id = pending.pop(future)
                verified, imported, receipt = future.result()
                results[job_id] = verified
                if progress is not None:
                    if imported is not None:
                        progress("native_distributed_collector_archive_imported", {
                            "collector_id": job_id, **imported,
                        })
                    progress("native_distributed_collector_received", {
                        "collector_id": job_id, "receipt": str(receipt),
                        "world_steps": verified["metrics"]["successful_world_steps"],
                    })

    return [results[job["id"]] for job in jobs]


def aggregate_collection_metrics(bundles):
    """Sum useful work and occupied collector wall time, never invent SPS.

    Collectors on different machines overlap in time. Sum of occupied wall
    seconds is a capacity-weighted denominator, *not* end-to-end elapsed
    time or the fleet's concurrently achieved SPS.
    """
    if not bundles:
        raise ValueError("at least one completed collection is required")
    worker_digests = {bundle["policy_worker_sha256"] for bundle in bundles}
    if len(worker_digests) != 1:
        raise ValueError("mixed native policy inference implementations in one optimizer round")
    rows = [bundle["metrics"] for bundle in bundles]
    steps = sum(row["successful_world_steps"] for row in rows)
    policies = sum(row["successful_policy_rows"] for row in rows)
    seconds = sum(row["wall_seconds"] for row in rows)
    collector_rates = [
        row["successful_world_steps"] / row["wall_seconds"]
        for row in rows
    ]
    sampled = [
        row["sampled_model_timing"] for row in rows
        if isinstance(row.get("sampled_model_timing"), dict)
    ]
    result = {
        "successful_world_steps": steps,
        "successful_policy_rows": policies,
        "worlds": sum(row["worlds"] for row in rows),
        "episodes": sum(row["episodes"] for row in rows),
        "wall_seconds": seconds,
        "wall_seconds_scope": "sum_of_independent_collector_wall_seconds",
        "world_steps_per_wall_second": steps / seconds,
        "policy_rows_per_wall_second": policies / seconds,
        "collector_count": len(rows),
        "total_rollout_processes": sum(
            bundle["rollout_processes"] for bundle in bundles
        ),
        # Upper bound requested by the distributed plan, not an observed
        # number of busy cores or an estimate of process utilization.
        "requested_physics_worker_slots": sum(
            bundle["rollout_processes"] * bundle["physics_workers_per_process"]
            for bundle in bundles
        ),
        "collectors_with_physics_worker_measurements":
            sum("parallel_physics_rounds" in row for row in rows),
        "collectors_with_resource_observations":
            sum(isinstance(row.get("resource_observations"), dict) for row in rows),
        "collectors_with_windows_process_tree_observations":
            sum(isinstance(row.get("windows_rollout_process_tree"), dict) for row in rows),
        "collector_world_steps_per_wall_second_min": min(collector_rates),
        "collector_world_steps_per_wall_second_max": max(collector_rates),
        "policy_worker_sha256": next(iter(worker_digests)),
        "collectors": [
            {
                "id": bundle["collector_id"],
                "partition": bundle["partition"],
                "native_runner_sha256": bundle["native_runner_sha256"],
                "rollout_processes": bundle["rollout_processes"],
                "physics_workers_per_process": bundle["physics_workers_per_process"],
                **({key: row[key] for key in (
                    "parallel_physics_rounds",
                    "parallel_physics_direct_rounds",
                    "parallel_physics_queued_rounds",
                    "parallel_stage_id_serialized_rounds",
                    "parallel_stage_id_serialized_arenas",
                    "peak_parallel_physics_workers",
                    "parallel_worker_cpu_wall_seconds_sum",
                ) if key in row} if "parallel_physics_rounds" in row else {}),
                "worker_shards": row.get("worker_shards", []),
                "resource_observations": row.get("resource_observations"),
                "windows_rollout_process_tree": row.get("windows_rollout_process_tree"),
                "sampled_model_timing": row.get("sampled_model_timing"),
                "gpu_inference": row.get("gpu_inference"),
                "reinforcement_arrivals": row.get("reinforcement_arrivals"),
                "reinforcement_wakeup_work": row.get("reinforcement_wakeup_work"),
                "queen_minion_controllers": row.get("queen_minion_controllers"),
                "map_border_ships": row.get("map_border_ships"),
                "ship_slot_work": row.get("ship_slot_work"),
                "physics_collision_work": row.get("physics_collision_work"),
                "source_scene_template_cache": row.get("source_scene_template_cache"),
                "policy_observations": row.get("policy_observations"),
                "world_steps": row["successful_world_steps"],
                "policy_rows": row["successful_policy_rows"],
                "wall_seconds": row["wall_seconds"],
                "world_steps_per_wall_second": (
                    row["successful_world_steps"] / row["wall_seconds"]
                ),
            } for bundle, row in zip(bundles, rows)
        ],
    }
    observed_trees = [row["windows_rollout_process_tree"] for row in rows
                      if isinstance(row.get("windows_rollout_process_tree"), dict)]
    if observed_trees:
        # Job CPU time includes resident inference children; do not turn
        # these partial, independently measured attempts into a claimed
        # all-machine utilization or aggregated physical elapsed time.
        result["windows_rollout_process_tree"] = {
            "scope": "sum_of_observed_collector_process_tree_attempts",
            "observed_collectors": len(observed_trees),
            "observed_jobs": sum(row["observed_jobs"] for row in observed_trees),
            "owned_processes_total": sum(
                row["owned_processes_total"] for row in observed_trees
            ),
            "owned_processes_active_after_host_exit": sum(
                row["owned_processes_active_after_host_exit"]
                for row in observed_trees
            ),
            "owned_process_cpu_seconds": sum(
                row["owned_process_cpu_seconds"] for row in observed_trees
            ),
        }
    if all("policy_observations" in row for row in rows):
        result["policy_observations"] = combined_policy_observations(
            [row["policy_observations"] for row in rows]
        )
    scene_cache = combined_source_scene_cache(rows)
    if scene_cache is not None:
        result["source_scene_template_cache"] = scene_cache
    result.update(combined_rollout_lifecycle_metrics(rows))
    # A distributed learner may mix old and new native collectors. Keep
    # physical border evidence only when every signed input has it, and
    # preserve per-collector totals for meaningful fault localization.
    border_keys = ("entries", "movement_stops", "override_skips",
                   "lethal_hits", "lethal_kills",
                   "confinement_position_corrections",
                   "confinement_velocity_clamps",
                   "confinement_unfittable_hulls",
                   "confinement_missing_profiles", "completed_episodes")
    if all("map_border_ships" in row for row in rows):
        result["map_border_ships"] = {
            key: sum(row["map_border_ships"][key] for row in rows)
            for key in border_keys
        }
    slot_keys = ("integrated_bodies", "inactive_ship_slots_skipped",
                 "inactive_ship_grid_slots_skipped")
    if all("ship_slot_work" in row for row in rows):
        result["ship_slot_work"] = {
            key: sum(row["ship_slot_work"][key] for row in rows)
            for key in slot_keys
        }
        obstacle_keys = ("inactive_obstacle_slots_skipped",
                         "inactive_obstacle_grid_slots_skipped")
        if all(all(key in row["ship_slot_work"] for key in obstacle_keys)
               for row in rows):
            result["ship_slot_work"].update({
                key: sum(row["ship_slot_work"][key] for row in rows)
                for key in obstacle_keys
            })
        # A mixed fleet of old and new native binary revisions must
        # preserve missing measurements as unavailable, not measured zero.
        navigation_keys = ("navigation_lookups_skipped",
                           "steering_lookups_skipped",
                           "unarmed_weapon_holders_skipped",
                           "capability_cooldown_owners_advanced",
                           "capability_cooldown_owners_skipped")
        if all(all(key in row["ship_slot_work"] for key in navigation_keys)
               for row in rows):
            result["ship_slot_work"].update({
                key: sum(row["ship_slot_work"][key] for row in rows)
                for key in navigation_keys
            })
        projectile_key = "inactive_projectile_slots_skipped"
        if all(projectile_key in row["ship_slot_work"] for row in rows):
            result["ship_slot_work"][projectile_key] = sum(
                row["ship_slot_work"][projectile_key] for row in rows)
    collision_work = combined_physics_collision_work(rows)
    if collision_work is not None:
        result["physics_collision_work"] = collision_work
    # A partial set of timed actors cannot be presented as timing for
    # the full distributed round. Preserve individual evidence above.
    result["collectors_with_sampled_model_timing"] = len(sampled)
    if len(sampled) == len(rows):
        result["sampled_model_timing"] = {
            key: sum(sample[key] for sample in sampled)
            for key in ("calls", "rows", "wall_seconds")
        }
    # GPU proof is independently generated by the native collector's
    # resident model workers. Mixed CPU/GPU fleets aggregate GPU work only
    # across collectors that actually used a verified device; never treat
    # CPU-only collection as an accelerator stall or zero GPU utilization.
    accelerator_rows = [
        row["gpu_inference"] for row in rows
        if isinstance(row.get("gpu_inference"), dict)
    ]
    result["collectors_with_gpu_inference"] = len(accelerator_rows)
    if accelerator_rows:
        result["gpu_inference"] = {
            "collector_count": len(accelerator_rows),
            "verified_workers": sum(proof["verified_workers"]
                                    for proof in accelerator_rows),
            "model_forwards": sum(proof["model_forwards"]
                                  for proof in accelerator_rows),
            "agent_rows": sum(proof["agent_rows"]
                              for proof in accelerator_rows),
            **({"workers_with_final_counters": sum(
                proof["workers_with_final_counters"] for proof in accelerator_rows
            )} if all("workers_with_final_counters" in proof for proof in accelerator_rows) else {}),
            **({"resumed_collection": any(
                proof["resumed_collection"] for proof in accelerator_rows
            )} if all(type(proof.get("resumed_collection")) is bool for proof in accelerator_rows) else {}),
        }
        staging = [
            proof["accelerator_input_staging"] for proof in accelerator_rows
            if isinstance(proof.get("accelerator_input_staging"), dict)
        ]
        if staging:
            # Coverage is explicit: mixed historical and current collectors
            # must not pretend they all reported their device allocations.
            result["gpu_inference"]["accelerator_input_staging"] = {
                "collectors_observed": len(staging),
                **{key: sum(observed[key] for observed in staging)
                   for key in ("workers_observed", "device_buffer_growths",
                               "device_input_reused_forwards", "device_rows_staged")},
            }
        forwards = result["gpu_inference"]["model_forwards"]
        if forwards:
            result["gpu_inference"]["agent_rows_per_model_forward"] = (
                result["gpu_inference"]["agent_rows"] / forwards
            )
    # Do not silently convert a historical unmeasured collector into
    # zero observed parallel work. Metrics describe the entire distributed
    # update only when every collector contributed the same evidence.
    if all("parallel_physics_rounds" in row for row in rows):
        result.update({
            "parallel_physics_rounds":
                sum(row["parallel_physics_rounds"] for row in rows),
            "parallel_stage_id_serialized_rounds":
                sum(row["parallel_stage_id_serialized_rounds"] for row in rows),
            "parallel_stage_id_serialized_arenas":
                sum(row["parallel_stage_id_serialized_arenas"] for row in rows),
            "parallel_worker_cpu_wall_seconds_sum":
                sum(row["parallel_worker_cpu_wall_seconds_sum"] for row in rows),
        })
    dispatch_keys = ("parallel_physics_direct_rounds", "parallel_physics_queued_rounds")
    if all(all(key in row for key in dispatch_keys) for row in rows):
        result.update({key: sum(row[key] for row in rows) for key in dispatch_keys})
    return result
