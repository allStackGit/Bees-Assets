"""Supervise independent elastic WAN actors under one managed remote-worker lease.

The managed environment count is a machine total. Actor slots, Unity worker ports,
policy inference, upload queues, and child-health files are independent.
"""
from __future__ import annotations

import hashlib
import json
import os
import secrets
import subprocess
import signal
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Mapping

from bees_process_safety import (
    atomic_write_text, configure_child_health, popen_owned,
    read_managed_health, write_managed_health,
)
import bees_elastic_wan_actor_session as session_module
import bees_wan_actor_worker as worker
from bees_capacity_search import (MIN_GAIN, EARLY_LOSS, trial_retry_delay,
                                  sustainable_minibatch_rate, fresh_experience_delta)
from bees_runtime_capacity import MAX_REMOTE_ACTOR_PROCESSES


def partition_environments(total: int, actors: int, capacity: int = 64) -> list[int]:
    from bees_runtime_capacity import MAX_NATIVE_REMOTE_ENVS
    if not 1 <= actors <= MAX_REMOTE_ACTOR_PROCESSES or not actors <= total <= capacity <= MAX_NATIVE_REMOTE_ENVS:
        raise ValueError("multi-actor population must fit its reserved machine capacity")
    per, remainder = divmod(total, actors)
    return [per + (index < remainder) for index in range(actors)]


def _read_json(path: Path) -> dict[str, Any]:
    try:
        if not 0 <= time.time() - path.stat().st_mtime <= 10:
            return {}
        value = json.loads(path.read_text(encoding="utf-8"))
        return value if isinstance(value, dict) else {}
    except (OSError, UnicodeError, ValueError):
        return {}


def _sum_metrics(values: list[Mapping[str, Any]], actor_count: int) -> dict[str, Any]:
    """Merge per-actor local counters; don't sum broker-wide counters."""
    ints = (
        "accepted_steps_total", "accepted_trajectories_total", "staged_steps_total",
        "learner_consumed_steps_total", "upload_queue_depth", "upload_pending_batches",
        "upload_inflight_requests", "upload_workers", "accepted_upload_requests_total",
        "coalesced_upload_batches_total", "network_sent_bytes_total",
        "network_received_bytes_total", "active_upload_workers","effective_actor_cpus",
        "inference_threads","prefetched_policy_activations_total",
        "raw_upload_requests_total","compressed_upload_requests_total",
        "upload_serialized_bytes_total","upload_wire_bytes_total",
        "upload_admission_checks_total","upload_admission_deferrals_total",
        "network_numeric_upload_requests_total","network_pickle_upload_requests_total",
        *("upload_codec_"+codec+"_"+field+"_total"
          for codec in ("raw","zlib","lz4","zstd1","zstd5") for field in ("requests","wire_bytes")),
    )
    floats = (
        "accepted_steps_per_sec", "staged_steps_per_sec",
        "learner_consumed_steps_per_sec", "network_mib_per_s",
    )
    result: dict[str, Any] = {
        "pid": os.getpid(),
        "env_count": sum(int(value["env_count"]) for value in values),
        "arenas_per_process": int(os.environ.get("BEES_LOCAL_ARENAS_PER_PROCESS", "1")),
        "active_arenas": sum(int(value["env_count"]) for value in values) * int(os.environ.get("BEES_LOCAL_ARENAS_PER_PROCESS", "1")),
        "actor_count": actor_count,
        "worker_diagnostics_enabled": all(
            value.get("worker_diagnostics_enabled", True) for value in values
        ),
    }
    # Every sibling can observe the same broker-side machine counters. Use
    # one complete calibration record, never sum these machine-wide samples.
    samples = [value.get("measured_supply_profile") for value in values]
    samples = [sample for sample in samples if isinstance(sample, dict)
               and sample.get("processes") == actor_count]
    if samples:
        result["measured_supply_profile"] = max(
            samples, key=lambda sample: sample.get("consumed_steps_per_second", 0))
    transport_samples = [value.get("upload_capacity_sample") for value in values]
    transport_samples = [sample for sample in transport_samples if isinstance(sample,dict)
                         and 0<=time.monotonic()-sample.get("sampled_monotonic",0)<60]
    if transport_samples:
        # All siblings share this estimate; never sum their cached copies.
        result["upload_capacity_sample"] = max(
            transport_samples,key=lambda sample:sample["sampled_monotonic"])
    if all(type(value.get("adaptive_target")) is int for value in values):
        result["adaptive_target"] = sum(value["adaptive_target"] for value in values)
    if all(type(value.get("adaptive_memory_bytes")) is int for value in values):
        # Each child samples the same job-wide memory owner; never sum it.
        result["adaptive_memory_bytes"] = max(value["adaptive_memory_bytes"] for value in values)
    # Preserve the small individual controller records; the job-wide RAM
    # measurement above is deliberately not summed across actor processes.
    capacity_fields = (
        "actor_id", "env_count", "local_env_count", "active_arenas",
        "active_upload_workers", "upload_pending_batches", "inference_threads",
        "accepted_steps_per_sec", "resize_in_progress", "adaptive_target",
        "adaptive_local_discovery", "adaptive_local_axis", "adaptive_local_reason",
        "adaptive_global_axis", "adaptive_trial_active", "adaptive_trial_best",
        "adaptive_trial_reason", "adaptive_retry_seconds",
        "adaptive_memory_bytes", "adaptive_memory_limit_bytes",
        "adaptive_available_memory_bytes", "adaptive_vram_fraction",
        "adaptive_resource_sample_age_seconds",
    )
    result["capacity_profiles"] = [
        {key: value[key] for key in capacity_fields if key in value}
        for value in values
    ]
    for field in ints:
        if all(isinstance(value.get(field), int) for value in values):
            result[field] = sum(int(value[field]) for value in values)
    for field in floats:
        if all(isinstance(value.get(field), (int, float)) for value in values):
            result[field] = sum(float(value[field]) for value in values)
    for field in ("learner_step_total", "policy_cycle", "optimizer_busy_seconds_total"):
        available = [value[field] for value in values if field in value]
        if available:
            result[field] = max(available)
    for field, value in values[0].items():
        if field.startswith("broker_"):
            result[field] = value
    profiles = [value.get("rollout_profile") for value in values]
    if all(isinstance(profile, dict) and profile.get("window_seconds", 0) > 0
           for profile in profiles):
        combined: dict[str, Any] = {
            "window_seconds": sum(float(p["window_seconds"]) for p in profiles) / len(profiles)
        }
        for name in profiles[0]:
            if name == "window_seconds":
                continue
            nums = [p.get(name) for p in profiles]
            if not all(isinstance(x, (float, int)) for x in nums):
                continue
            if name.endswith("_max_ms") or name in (
                "inference_batch_max_agents", "upload_compressed_bytes_max",
                "host_cpu_percent", "host_cpu_iowait_percent", "host_cpu_steal_percent",
                "host_load_1m",
            ):
                combined[name] = max(nums)
            elif name == "inference_batch_mean_agents":
                continue
            else:
                combined[name] = sum(nums)
        count = combined.get("inference_batches_count", 0)
        if count:
            combined["inference_batch_mean_agents"] = (
                combined["inference_agents_total"] / count
            )
        result["rollout_profile"] = combined
    return result


def run_group(args: Any) -> int:
    """Own all actor children as one managed process, with one aggregate health signal."""
    try:
        allocations = partition_environments(args.envs, args.actors, args.env_capacity)
        capacities = partition_environments(args.env_capacity, args.actors, args.env_capacity)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr, flush=True)
        return 2
    if args.actor_id is not None:
        print("error: --actor-id cannot be combined with multiple actors", file=sys.stderr)
        return 2
    if args.local_base_port + args.env_capacity - 1 > 65535:
        print("error: independent actors require nonoverlapping Unity port ranges", file=sys.stderr)
        return 2

    stop = threading.Event()
    def request_stop(_signal: int, _frame: Any) -> None:
        stop.set()
    previous_int = signal.signal(signal.SIGINT, request_stop)
    previous_term = signal.signal(signal.SIGTERM, request_stop)
    managed_stop = os.environ.get("BEES_TRAINING_STOP_FILE", "").strip()
    total_target_value = os.environ.get(session_module.WORKER_ENVS_TARGET_ENV, "").strip()
    parent_metrics_value = os.environ.get(worker.THROUGHPUT_METRICS_ENV, "").strip()
    parent_metrics = Path(parent_metrics_value).expanduser().resolve() if parent_metrics_value else None
    process_target_value = os.environ.get("BEES_REMOTE_PROCESS_TARGET_FILE", "").strip()
    process_target = Path(process_target_value) if process_target_value else None
    dynamic = process_target is not None
    log_value = os.environ.get("BEES_TRAINING_LOG_DIR","").strip()
    log_root = Path(log_value).resolve() if log_value else None

    def launch_logged(command, label, **kwargs):
        if log_root is None or os.environ.get("BEES_HUB_REMOTE_LEASE") != "1":
            return popen_owned(command,**kwargs)
        # Keep process-specific streams in the permanent job artifacts,
        # not the temporary per-process coordination directory.
        with (log_root / (label+".log")).open("ab") as stream:
            return popen_owned(command,stdout=stream,stderr=subprocess.STDOUT,**kwargs)

    children: list[dict[str, Any]] = []
    inference_owner = None
    state_directory = None
    phase_started = time.time()
    previous_state = ""
    current_target = args.envs
    last_report = 0.0
    # Avoid N PyTorch CPU thread pools each assuming they own every host core.
    from bees_runtime_capacity import cpu_and_memory
    available_cpus,_=cpu_and_memory()
    inherited=os.environ.get("BEES_ACTOR_CPU_BUDGET")
    if inherited is not None:
        available_cpus=min(available_cpus,max(1,int(inherited)))
    maximum_actors = max(args.actors, min(MAX_REMOTE_ACTOR_PROCESSES, available_cpus, args.env_capacity))
    revision = 0
    transition = None
    probe = None
    # CPU and GPU workers can both be limited by their Python owners.
    # The readiness, calibration and measured settling gates provide the
    # warmup; do not delay the first GPU process trial by half an hour.
    probe_after = time.monotonic()+120
    probe_direction = 1
    port_reservations = {}
    port_by_index = {0: args.local_base_port}
    counter_totals = {}
    counter_fields = (
        "accepted_steps_total", "accepted_trajectories_total", "staged_steps_total",
        "accepted_upload_requests_total",
        "coalesced_upload_batches_total", "network_sent_bytes_total", "network_received_bytes_total",
        "prefetched_policy_activations_total", "raw_upload_requests_total",
        "compressed_upload_requests_total", "upload_serialized_bytes_total", "upload_wire_bytes_total",
        "upload_admission_checks_total", "upload_admission_deferrals_total",
        "network_numeric_upload_requests_total", "network_pickle_upload_requests_total",
        *("upload_codec_"+codec+"_"+field+"_total"
          for codec in ("raw","zlib","lz4","zstd1","zstd5") for field in ("requests","wire_bytes")),
    )

    def observe_counters(child, value):
        previous = child["counters"]
        for field in counter_fields:
            number = value.get(field)
            if type(number) is int and number >= 0:
                before = previous.get(field, 0)
                counter_totals[field] = counter_totals.get(field, 0) + (number-before if number>=before else number)
                previous[field] = number

    def cpu_budget(index, count):
        return max(1, available_cpus//count + (index<available_cpus%count))

    def allocation(index, count, paused, profiles=None):
        return {"revision": revision, "group_size": count, "paused": paused,
                "env_limit": partition_environments(args.env_capacity, count, args.env_capacity)[index],
                "cpus": cpu_budget(index, count),
                "process_probe": ("supply" if probe["supply"] else True)
                    if probe is not None and paused and index == 0 else False,
                "profile": None if profiles is None else profiles[index]}

    def publish_layout(count, paused, profiles=None):
        nonlocal revision
        revision += 1
        for child in children:
            value = allocation(child["index"], count, paused, profiles)
            atomic_write_text(child["allocation_file"], json.dumps(value)+"\n", encoding="ascii")
            child["allocation"] = value

    def live_profiles(values):
        profiles = []
        for v in values:
            try:
                gather = worker.READY_GATHER_MICROSECONDS.index(v["inference_gather_microseconds"])
                p = [v["env_count"], v["inference_threads"], v["active_upload_workers"], gather]
            except (KeyError, ValueError):
                return None
            if any(type(n) is not int for n in p) or min(p[:3]) < 1:
                return None
            profiles.append(p)
        return profiles

    def candidate_profiles(baseline, count):
        total = max(count, sum(p[0] for p in baseline))
        envs = partition_environments(total, count, args.env_capacity)
        threads = sum(p[1] for p in baseline)
        lanes = sum(p[2] for p in baseline)
        gather = min(p[3] for p in baseline)
        return [[envs[i],
                 1 if args.torch_device.lower() == "cuda" else min(cpu_budget(i,count),
                     args.torch_threads if args.torch_threads is not None else max(1, threads//count+(i<threads%count))),
                 min(args.upload_workers, cpu_budget(i,count), max(1, lanes//count+(i<lanes%count))),
                 gather] for i in range(count)]

    def current_measurement(values):
        if not values:
            return None
        sample = values[0].get("process_measurement")
        if (not isinstance(sample, dict) or
                not isinstance(sample.get("observed"), (float,int)) or
                not 0 <= time.monotonic()-sample["observed"] <= 25 or
                sample.get("allocation_revision") != values[0].get("allocation_revision")):
            return None
        expected = live_profiles(values)
        if expected is None:
            return None
        observed = {key: [envs, profile[0], profile[1], profile[2]]
                    for key, envs, _, profile in sample.get("members", [])}
        # The learner must have acknowledged every child's actual execution
        # profile; an asynchronous local metrics file alone is not sufficient.
        for value, (envs, threads, lanes, gather) in zip(values, expected):
            if observed.get(str(value.get("actor_id"))) != [
                    envs, threads, lanes, worker.READY_GATHER_MICROSECONDS[gather]]:
                return None
        return sample

    def probe_has_lock(value):
        granted_at = value.get("process_probe_granted_at")
        # A new allocation invalidates the measurement, not the separately
        # renewed exclusive lease. The broker lease lasts 45 seconds.
        return (value.get("process_probe_granted") is True
                and isinstance(granted_at, (int,float))
                and 0 <= time.monotonic()-granted_at <= 25)

    def probe_window(p, sample, count):
        """Measure independent machine supply or coupled optimizer work on the broker clock."""
        supply=p["supply"]
        if supply and isinstance(sample,dict) and not sample.get("supply_open"):
            return False
        if (not isinstance(sample, dict) or not sample.get("supply_granted" if supply else "exclusive") or not sample.get("stable")
                or len(sample.get("members", [])) != count
                or sample.get("ram", 1) >= 0.85 or sample.get("vram", 1) >= 0.95
                or type(sample.get("clock")) is not int or sample["clock"]<=0
                or any(type(sample.get(k)) is not int or sample[k]<0 for k in ("accepted","consumed"))
                or (supply and (type(sample.get("ppo_delivered")) is not int or sample["ppo_delivered"]<0))
                or (not supply and (sample.get("other") is None or any(type(sample.get(k)) is not int or sample[k]<=0
                       for k in ("completed","updates","minibatches","experiences"))
                    or type(sample.get("accepted_global")) is not int or sample["accepted_global"]<0))):
            p.pop("window", None)
            return None
        context = [sample["session"], sample["control"], sample.get("stage")]
        if not supply:
            context.append(sample["other"])
        if p.get("context") is not None and p["context"] != context:
            return False
        signature = [context, sample["members"]]
        if not supply:
            signature.append(sample["topology"])
        old = p.get("window")
        if (old is None or old["signature"] != signature
                or sample["clock"] < old["last_clock"]
                or sample["clock"]-old["last_clock"] > 35*10**9):
            p["window"] = {"signature": signature, "settled_clock": sample["clock"],
                           "sample": None, "last_clock": sample["clock"]}
            return None
        old["last_clock"] = sample["clock"]
        first = old["sample"]
        if first is None:
            # Discard optimizer completions that predate the stable layout,
            # including an update already in flight when the profile settled.
            if (sample["clock"]-old["settled_clock"]>=30*10**9 if supply
                    else sample["completed"]>old["settled_clock"]):
                old["sample"] = sample
            return None
        baseline=p.get("baseline")
        supply_elapsed=(sample["clock"]-first["clock"])/1e9
        if supply:
            elapsed=supply_elapsed
            if elapsed<120:
                return None
            accepted=sample["accepted"]-first["accepted"]
            delivered=sample["ppo_delivered"]-first["ppo_delivered"]
            if accepted<0 or delivered<0 or (not baseline and min(accepted,delivered)==0):
                p.pop("window",None)
                return None
            # Neither a drained earlier backlog nor newly queued but
            # undelivered experience can qualify the candidate on its own.
            rate=min(accepted,delivered)/elapsed
        else:
            elapsed=(sample["completed"]-first["completed"])/1e9
            if elapsed<(45 if baseline else 120) or sample["updates"]-first["updates"]<2:
                return None
            supplied=fresh_experience_delta(
                (sample["accepted_global"],sample.get("delivered_global")),
                (first["accepted_global"],first.get("delivered_global")))
            rate=sustainable_minibatch_rate(sample["minibatches"]-first["minibatches"],elapsed,
                sample["experiences"]-first["experiences"],supplied,supply_elapsed)
            if (rate is None or (rate==0 and baseline is None) or sample["consumed"]<first["consumed"]
                    or sample["minibatches"]<=first["minibatches"]):
                p.pop("window",None)
                return None
            if baseline and elapsed<120 and rate>=(1-EARLY_LOSS)*baseline["rate"]:
                return None
        p["context"] = context
        p.pop("window", None)
        return {"rate": rate,
                "consumed": (sample["consumed"]-first["consumed"])/supply_elapsed,
                "seconds": elapsed}

    def begin_restore(reason):
        if probe["phase"] == "restore":
            return
        print(f"[Bees WAN process search] restoring {probe['original']} actors: {reason}", flush=True)
        probe.update(phase="restore", deadline=time.monotonic()+900)
        probe.pop("window", None)
        atomic_write_text(process_target, f"{probe['original']}\n", encoding="ascii")

    def finish_probe(count):
        nonlocal probe, probe_after, probe_direction
        baseline=probe.get("baseline")
        candidate=probe.get("candidate_rate")
        if baseline is not None:
            elapsed=max(0,time.monotonic()-probe.get("candidate_started",time.monotonic()))
            measured=candidate["seconds"] if candidate is not None else elapsed
            delay=(trial_retry_delay(baseline["rate"],candidate["rate"],measured,
                                     overhead=max(60,elapsed-measured))
                   if candidate is not None else 300)
            sign=1 if probe["candidate"]>probe["original"] else -1
            probe_direction=sign if count==probe["candidate"] else -sign
        else:
            delay=60
        probe = None
        probe_after = time.monotonic()+delay
        publish_layout(count, False)
        atomic_write_text(process_target, f"{count}\n", encoding="ascii")

    def is_running(h):
        return (isinstance(h, dict) and h.get("state") == "ready"
                and h.get("details", {}).get("phase") == "running"
                and isinstance(h.get("details", {}).get("progress_unix_seconds"), (int, float)))

    def allocation_applied(child, value):
        a = child["allocation"]
        return (value.get("allocation_revision") == a["revision"]
                and value.get("resize_in_progress") is False
                and type(value.get("env_count")) is int and 1 <= value["env_count"] <= a["env_limit"]
                and type(value.get("local_env_count")) is int and 1 <= value["local_env_count"] <= a["env_limit"]
                and type(value.get("inference_threads")) is int and value["inference_threads"] <= a["cpus"]
                and type(value.get("active_upload_workers")) is int and value["active_upload_workers"] <= a["cpus"]
                and type(value.get("upload_inflight_requests")) is int
                and value["upload_inflight_requests"] <= value["active_upload_workers"])

    def request_retirement(child):
        atomic_write_text(child["stop_file"], "stop\n", encoding="ascii")
        child["retire_deadline"] = time.monotonic()+35

    def retirement_complete(child):
        process = child["process"]
        if process.poll() is not None:
            observe_counters(child, _read_json(child["metrics_file"]))
            return True
        if time.monotonic() >= child["retire_deadline"]:
            if child.get("terminate_sent"):
                process.kill()
            else:
                process.terminate()
                child["terminate_sent"] = True
            child["retire_deadline"] = time.monotonic()+5
        return False
    try:
        state_directory = tempfile.TemporaryDirectory(prefix="bees-wan-actors-")
        state_root = Path(state_directory.name)
        policy_cache = state_root / "policies"
        policy_cache.mkdir(mode=0o700)
        upload_tuning = state_root / "upload-tuning"
        upload_tuning.mkdir(mode=0o700)
        # One visible accelerator has one model/inference owner, not one
        # CUDA context and policy copy per independent Unity actor.
        # The inference endpoint is machine-local regardless of where
        # the authenticated learner broker lives. All siblings use the
        # exact same leased device and immutable policy identities.
        shared_gpu = args.torch_device.lower() == "cuda"
        inference_directory = None
        if shared_gpu:
            inference_directory = state_root / "inference"
            inference_directory.mkdir(mode=0o700)
            with (inference_directory / "key").open("xb") as handle:
                if os.name != "nt":
                    os.chmod(handle.name, 0o600)
                handle.write(secrets.token_bytes(32))
            owner_metrics = (parent_metrics.parent / "remote-inference.json"
                             if parent_metrics is not None else inference_directory / "metrics.json")
            owner_env = os.environ.copy()
            owner_env.update({
                "OMP_NUM_THREADS": "1", "MKL_NUM_THREADS": "1",
                "OPENBLAS_NUM_THREADS": "1", "BEES_HUB_EVAL_THREADS": "1",
                "BEES_REMOTE_GROUP_INFERENCE": "1",
                "BEES_REMOTE_INFERENCE_BROKER_HOST": args.broker_host,
                "BEES_REMOTE_INFERENCE_BROKER_PORT": str(args.broker_port),
                "BEES_REMOTE_INFERENCE_BROKER_KEY_FILE": str(Path(args.auth_token_file).expanduser().resolve()),
                "BEES_LOCAL_INFERENCE_METRICS_PATH": str(owner_metrics),
                "BEES_HUB_WAN_JOB_ID": os.environ.get("BEES_HUB_WAN_JOB_ID", str(args.actor_key)),
            })
            inference_owner = launch_logged([
                sys.executable, "-u", str(Path(worker.__file__).resolve()),
                "--local-inference-owner", str(inference_directory),
            ], "inference-owner", env=owner_env, start_new_session=(os.name != "nt"))
            deadline = time.monotonic() + 90
            while not (inference_directory / "ready").is_file():
                if inference_owner.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("Shared remote GPU inference owner failed to start.")
                if stop.wait(0.1) or (managed_stop and Path(managed_stop).is_file()):
                    return 0

        def launch(index, count, envs, paused=False):
            if dynamic:
                if index not in port_by_index:
                    from bees_unity_port_reservation import reserve_base_port
                    port, reservation = reserve_base_port(process_target.parent, f"{args.actor_key}:{index}", args.env_capacity)
                    port_by_index[index] = port
                    port_reservations[index] = reservation
                base_port = port_by_index[index]
                physical_capacity = args.env_capacity
            else:
                base_port = args.local_base_port + sum(capacities[:index])
                physical_capacity = capacities[index]
            child_root = Path(tempfile.mkdtemp(prefix=f"actor-{index}-", dir=state_root))
            actor_key = (args.actor_key if index == 0 else hashlib.sha256(
                f"{args.actor_key}:actor:{index}".encode("utf-8")
            ).hexdigest()[:32])
            child_env = os.environ.copy()
            child_env["BEES_REMOTE_UPLOAD_TUNING"] = str(upload_tuning)
            if not shared_gpu:
                child_env["BEES_REMOTE_POLICY_CACHE"] = str(policy_cache)
            child_cpus = cpu_budget(index, count)
            child_env["BEES_ACTOR_CPU_BUDGET"] = str(child_cpus)
            if child_env.get("BEES_REMOTE_ADAPT_RAM_MB"):
                # Siblings share the same lease and cannot independently
                # perform local supply searches against changing contention.
                child_env["BEES_REMOTE_GROUP_ADAPT"] = "1"
                child_env["BEES_REMOTE_SUPPLY_GROUP"] = str(args.actor_key)
                child_env["BEES_REMOTE_GROUP_SIZE"] = str(count)
            if shared_gpu:
                child_env.update({
                    worker.LOCAL_INFERENCE_ENV: str(inference_directory),
                    "CUDA_VISIBLE_DEVICES": "", "HIP_VISIBLE_DEVICES": "",
                    "ROCR_VISIBLE_DEVICES": "", "OMP_NUM_THREADS": "1",
                    "BEES_PACKED_ATTENTION_TRITON": "0",
                    "BEES_REMOTE_SHARED_INFERENCE_METRICS": str(owner_metrics),
                    "MKL_NUM_THREADS": "1", "OPENBLAS_NUM_THREADS": "1",
                })
            elif args.torch_device.lower() == "cpu":
                threads=min(child_cpus,args.torch_threads) if args.torch_threads is not None else child_cpus
                child_env["OMP_NUM_THREADS"] = str(threads)
                child_env["MKL_NUM_THREADS"] = str(threads)
                # Torch sizes its own intra-op pool. NumPy operations and
                # independent actors should not start additional BLAS teams.
                child_env["OPENBLAS_NUM_THREADS"] = "1"
                child_env.setdefault("OMP_WAIT_POLICY", "PASSIVE")
                child_env.setdefault("KMP_BLOCKTIME", "0")
                child_env.setdefault("GOMP_SPINCOUNT", "0")
            health_file = child_root / "health.json"
            health_token = configure_child_health(child_env, health_file)
            metrics_file = child_root / "throughput.json"
            child_env[worker.THROUGHPUT_METRICS_ENV] = str(metrics_file)
            target_file = child_root / "env-target.txt"
            atomic_write_text(target_file, f"{envs}\n", encoding="ascii")
            allocation_file = child_root / "allocation.json"
            value = allocation(index, count, paused) if dynamic else None
            if dynamic:
                atomic_write_text(allocation_file, json.dumps(value)+"\n", encoding="ascii")
                child_env[session_module.MANAGED_ALLOCATION_ENV] = str(allocation_file)
            child_env[session_module.WORKER_ENVS_TARGET_ENV] = str(target_file)
            # Private per-child stop files permit independent graceful
            # retirement on Windows as well as POSIX. The supervisor owns
            # parent stop propagation and escalation.
            stop_file = child_root / "stop.txt"
            child_env["BEES_TRAINING_STOP_FILE"] = str(stop_file)
            command = [
                sys.executable, "-u", str(Path(__file__).resolve().with_name(
                    "bees_elastic_wan_actor_worker.py")),
                "--actor-key", actor_key, "--actors", "1",
                "--envs", str(envs), "--env-capacity", str(physical_capacity),
                "--local-base-port", str(base_port),
                "--broker-host", args.broker_host,
                "--broker-port", str(args.broker_port),
                "--env", str(args.env),
                "--auth-token-file", str(args.auth_token_file),
                "--torch-device", "cpu" if shared_gpu else args.torch_device,
                "--upload-queue", str(args.upload_queue),
                "--upload-workers", str(min(args.upload_workers, available_cpus if dynamic else child_cpus)),
                "--reconnect-seconds", str(args.reconnect_seconds),
            ]
            if shared_gpu:
                command.extend(["--torch-threads", "1"])
            elif args.torch_threads is not None:
                command.extend(["--torch-threads", str(min(child_cpus,args.torch_threads))])
            if args.graphics:
                command.append("--graphics")
            process = launch_logged(
                command, f"actor-{index}", env=child_env, start_new_session=(os.name != "nt")
            )
            children.append({
                "process": process, "health_file": health_file,
                "health_token": health_token, "metrics_file": metrics_file,
                "stop_file": stop_file, "target_file": target_file,
                "allocation_file": allocation_file, "allocation": value,
                "index": index, "initial_envs": envs, "counters": {},
            })
            print(
                f"[Bees WAN multi] actor={index + 1}/{count} "
                f"envs={envs} base_port={base_port} "
                f"key={actor_key[:8]} "
                f"cpu_threads={child_env.get('OMP_NUM_THREADS', 'default')}", flush=True,
            )

        for index, envs in enumerate(allocations):
            launch(index, args.actors, envs)

        while not stop.wait(1.0):
            if managed_stop and Path(managed_stop).is_file():
                break
            if inference_owner is not None and inference_owner.poll() is not None:
                raise RuntimeError("Shared remote GPU inference owner exited.")
            health = [read_managed_health(child["health_file"], child["health_token"]) for child in children]
            values = [_read_json(child["metrics_file"]) for child in children]
            for child, value in zip(children, values):
                observe_counters(child, value)
            for index, child in enumerate(children):
                exit_code = child["process"].poll()
                expected_exit = (transition is not None and index == len(children)-1
                                 and transition["phase"] in ("starting", "retiring", "rollback"))
                if exit_code is not None and not expected_exit:
                    raise RuntimeError(f"independent actor {index+1} exited with code {exit_code}")

            if dynamic:
                count = len(children)
                now = time.monotonic()
                ready = all(is_running(h) for h in health) and all(
                        allocation_applied(c, v) for c, v in zip(children, values))
                sample = current_measurement(values)
                if transition is None and probe is None and ready and now >= probe_after and maximum_actors > 1:
                    baseline = live_profiles(values)
                    if (baseline is not None and isinstance(sample, dict)
                            and ((sample.get("idle") and sample.get("other") is not None)
                                 or (sample.get("supply_open") and not sample.get("coupled_active")))
                            and all(v.get("adaptive_local_discovery") is False and not v.get("adaptive_trial_active") for v in values)
                            and len(sample.get("members", [])) == count):
                        slots=sample.get("free_actor_slots")
                        # Never start a process-count increase that cannot
                        # claim a learner slot. The broker still arbitrates
                        # simultaneous claims made by different machines.
                        candidates=[n for n in (count+probe_direction,count-probe_direction)
                                    if 1<=n<=maximum_actors
                                    and (n<count or (type(slots) is int and slots>=n-count))]
                        if not candidates:
                            probe_after=now+60
                            continue
                        candidate=candidates[0]
                        probe = {"phase":"baseline", "original":count, "candidate":candidate,
                                 "supply":bool(sample.get("supply_open")),
                                 "baseline_profiles":baseline, "candidate_profiles":candidate_profiles(baseline,candidate),
                                 "deadline":now+900}
                        publish_layout(count, True, baseline)
                        print(f"[Bees WAN process search] compare {count}->{candidate} actors", flush=True)
                        ready = False
                if transition is None and probe is not None:
                    phase = probe["phase"]
                    if phase == "baseline" and ready:
                        rate = (probe_window(probe, sample, count)
                                if live_profiles(values)==probe["baseline_profiles"] else None)
                        if isinstance(rate, dict):
                            probe.update(phase="candidate", baseline=rate, deadline=now+900,
                                         candidate_started=now, profile_applied=False)
                            atomic_write_text(process_target, f"{probe['candidate']}\n", encoding="ascii")
                        elif now >= probe["deadline"] or rate is False:
                            finish_probe(count)
                    elif phase == "baseline" and now >= probe["deadline"]:
                        finish_probe(count)
                    elif phase == "candidate":
                        if now >= probe["deadline"] or (count == probe["candidate"] and ready
                                and probe.get("profile_applied") and not probe_has_lock(values[0])):
                            begin_restore("measurement or exclusive trial unavailable")
                        elif count == probe["candidate"] and ready:
                            if not probe["profile_applied"]:
                                publish_layout(count, True, probe["candidate_profiles"])
                                probe["profile_applied"] = True
                                ready = False
                            elif live_profiles(values) == probe["candidate_profiles"]:
                                rate = probe_window(probe, sample, count)
                                if rate is False:
                                    begin_restore("another machine or control epoch changed")
                                elif isinstance(rate, dict):
                                    base = probe["baseline"]["rate"]
                                    probe["candidate_rate"]=rate
                                    improved = rate["rate"] >= base*(1+MIN_GAIN)
                                    unit="sustainable machine PPO ingress steps/sec" if probe["supply"] else "sustainable minibatches/sec"
                                    print(f"[Bees WAN process search] {probe['original']}={base:.3f} "
                                          f"{count}={rate['rate']:.3f} {unit}; "
                                          f"machine consumption={rate['consumed']:.1f}/sec", flush=True)
                                    if improved:
                                        finish_probe(count)
                                    else:
                                        begin_restore("no measured throughput improvement")
                    elif phase == "restore":
                        if now >= probe["deadline"]:
                            print("[Bees WAN process search] rollback could not fully restore the measured profile; retaining safe live layout", flush=True)
                            finish_probe(count)
                        elif count == probe["original"] and ready:
                            if not probe.get("restore_profile_applied"):
                                publish_layout(count, True, probe["baseline_profiles"])
                                probe["restore_profile_applied"] = True
                                ready = False
                            elif live_profiles(values) == probe["baseline_profiles"]:
                                finish_probe(count)
                if transition is None and ready:
                    try:
                        requested = int(process_target.read_text(encoding="ascii").strip())
                    except (OSError, ValueError):
                        requested = count
                    authorized = probe is None or probe["phase"] == "restore" or (values and probe_has_lock(values[0]))
                    if authorized and count < requested <= maximum_actors:
                        # First reduce incumbent logical budgets. Their ports,
                        # live policy and remaining Unity environments stay owned.
                        profiles = None
                        if probe is not None:
                            # Free simulation capacity before allocating a new
                            # interpreter/player. Retained actors only shrink in
                            # this phase; balanced growth happens after admission.
                            live = live_profiles(values)
                            balanced = candidate_profiles(probe["baseline_profiles"], count+1)
                            if live is not None:
                                profiles = [[min(old[0], new[0]), new[1], new[2], new[3]]
                                            for old, new in zip(live, balanced)]
                                profiles.append(balanced[-1])
                        publish_layout(count+1, True, profiles)
                        transition = {"phase": "shrinking-budgets", "original": count,
                                      "deadline": now+180}
                    elif authorized and 1 <= requested < count:
                        publish_layout(count, True)
                        request_retirement(children[-1])
                        transition = {"phase": "retiring", "original": count}

                if transition is not None:
                    phase = transition["phase"]
                    original = transition["original"]
                    if phase == "shrinking-budgets":
                        authorized = probe is None or probe["phase"] == "restore" or probe_has_lock(values[0])
                        if not authorized:
                            transition["deadline"] = now
                        settled = authorized and all(allocation_applied(c, v) for c, v in zip(children, values))
                        if settled and probe is not None:
                            live = live_profiles(values)
                            settled = live is not None and all(
                                c["allocation"]["profile"] is None or p == c["allocation"]["profile"]
                                for c,p in zip(children,live))
                        if settled:
                            memory = [v.get("adaptive_memory_bytes") for v in values]
                            limit = int(os.environ["BEES_REMOTE_ADAPT_RAM_MB"])*1048576
                            # Admit a one-environment process only with measured
                            # whole-lease headroom for its interpreter and player.
                            if all(type(m) is int and m > 0 for m in memory):
                                used = max(memory)
                                envs = sum(v["env_count"] for v in values)
                                reserve = max(512*1048576, 2*used//max(1,envs))
                                if used+reserve <= 0.75*limit:
                                    try:
                                        launch(original, original+1, 1, paused=True)
                                    except (OSError, RuntimeError) as exc:
                                        print(f"[Bees WAN multi] expansion unavailable: {exc}", flush=True)
                                        transition["deadline"] = now
                                    else:
                                        transition.update(phase="starting", deadline=now+240)
                            if transition["phase"] == "shrinking-budgets" and now >= transition["deadline"]:
                                if probe is not None and probe["phase"] != "restore":
                                    begin_restore("actor admission unavailable")
                                elif probe is not None:
                                    finish_probe(original)
                                else:
                                    atomic_write_text(process_target, f"{original}\n", encoding="ascii")
                                publish_layout(original, probe is not None)
                                transition = None
                        elif now >= transition["deadline"]:
                            if probe is not None and probe["phase"] != "restore":
                                begin_restore("incumbent allocation did not settle")
                            elif probe is not None:
                                finish_probe(original)
                            else:
                                atomic_write_text(process_target, f"{original}\n", encoding="ascii")
                            publish_layout(original, probe is not None)
                            transition = None
                    elif phase == "starting":
                        candidate = children[-1]
                        # A broker claim, Unity startup and one actual simulation
                        # step must complete before treating the new actor as live.
                        if (len(health)==len(children) and is_running(health[-1]) and allocation_applied(candidate, values[-1])
                                and (probe is None or probe["phase"] == "restore" or probe_has_lock(values[0]))):
                            publish_layout(len(children), probe is not None)
                            transition = None
                        elif candidate["process"].poll() is not None or now >= transition["deadline"] or (
                                probe is not None and probe["phase"] != "restore" and not probe_has_lock(values[0])):
                            request_retirement(candidate)
                            transition["phase"] = "rollback"
                    elif phase in ("retiring", "rollback") and retirement_complete(children[-1]):
                        children.pop()
                        publish_layout(len(children), probe is not None)
                        if phase == "rollback":
                            if probe is not None and probe["phase"] != "restore":
                                begin_restore("candidate actor failed to start")
                            elif probe is not None:
                                finish_probe(len(children))
                            else:
                                atomic_write_text(process_target, f"{len(children)}\n", encoding="ascii")
                        transition = None
                # Re-read after membership changes; never include a starting
                # or retiring process in the retained collectors' health.
                retained = children[:-1] if transition and transition["phase"] in (
                    "starting", "retiring", "rollback") else children
                health = [read_managed_health(c["health_file"], c["health_token"]) for c in retained]
                values = [_read_json(c["metrics_file"]) for c in retained]
            else:
                retained = children

            if total_target_value and transition is None and probe is None:
                try:
                    raw = Path(total_target_value).read_text(encoding="ascii").strip()
                    desired = int(raw)
                except (OSError, ValueError):
                    desired = current_target
                if desired != current_target:
                    if not len(children) <= desired <= args.env_capacity:
                        print(
                            f"[Bees WAN multi] invalid total env target {desired}; "
                            f"must be between {len(children)} and {args.env_capacity}; preserving {current_target}.",
                            file=sys.stderr, flush=True,
                        )
                    else:
                        next_allocations = partition_environments(desired, len(children), args.env_capacity)
                        for child, envs in zip(children, next_allocations):
                            atomic_write_text(child["target_file"], f"{envs}\n", encoding="ascii")
                        print(
                            f"[Bees WAN multi] live env target {current_target}->{desired} "
                            f"per_actor={next_allocations}", flush=True,
                        )
                        current_target = desired

            all_running = all(is_running(h) for h in health)
            all_ready = all(isinstance(h, dict) and h.get("state") == "ready"
                            for h in health)
            state = "ready" if all_ready else "starting"
            phase = ("running" if all_running else
                     "waiting-for-actors" if all_ready else "starting-actors")
            if state != previous_state:
                phase_started = time.time()
                previous_state = state
            details: dict[str, Any] = {
                "component": "elastic-wan-actor", "phase": phase,
                "phase_started_unix_seconds": phase_started,
                "env_count": sum(int(h.get("details", {}).get("env_count", c["initial_envs"]))
                                 if isinstance(h, dict) else c["initial_envs"]
                                 for h, c in zip(health, retained)),
                "actor_count": len(retained),
            }
            if all_running:
                details["progress_unix_seconds"] = min(
                    float(h["details"]["progress_unix_seconds"]) for h in health
                )
            write_managed_health(state, details=details)

            if values and all(type(v.get("env_count")) is int and
                   1 <= v["env_count"] <= (args.env_capacity if dynamic else capacities[i])
                   for i, v in enumerate(values)):
                aggregated = _sum_metrics(values, len(retained))
                if dynamic:
                    aggregated.update(counter_totals)
                    # The broker owns machine-wide consumption, including old
                    # trajectories completing after their actor has retired.
                    group_values = [v for v in values if isinstance(v.get("group_consumption_sample"), dict)]
                    aggregated.pop("learner_consumed_steps_total", None)
                    aggregated.pop("learner_consumed_steps_per_sec", None)
                    if group_values:
                        latest = max(group_values, key=lambda v: v["group_consumption_sample"]["clock"])
                        aggregated["learner_consumed_steps_total"] = latest["group_consumption_sample"]["steps"]
                        if "group_consumed_steps_per_sec" in latest:
                            aggregated["learner_consumed_steps_per_sec"] = latest["group_consumed_steps_per_sec"]
                    if probe is not None:
                        aggregated["actor_count_trial_active"] = 1
                    else:
                        aggregated["actor_count_trial_active"] = 0
                    if transition is not None or probe is not None or not all(allocation_applied(c,v) for c,v in zip(retained,values)):
                        aggregated.pop("measured_supply_profile", None)
                if parent_metrics is not None:
                    try:
                        atomic_write_text(
                            parent_metrics, json.dumps(aggregated, sort_keys=True) + "\n",
                            encoding="utf-8",
                        )
                    except OSError:
                        pass
                now = time.monotonic()
                if now - last_report >= 30:
                    last_report = now
                    rates = [round(float(v.get("accepted_steps_per_sec", 0)), 1)
                             for v in values]
                    print(
                        f"[Bees WAN multi] actors={len(retained)} "
                        f"registered_envs={aggregated['env_count']} "
                        f"accepted_steps_per_sec={sum(rates):.1f} "
                        f"per_actor={rates} "
                        f"upload_queue={aggregated.get('upload_queue_depth', 0)}",
                        flush=True,
                    )
        return 0
    except Exception as exc:
        write_managed_health("error", error=f"{type(exc).__name__}: {exc}",
                             details={"component": "elastic-wan-actor", "actor_count": args.actors})
        print(f"[Bees WAN multi] {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)
        return 1
    finally:
        stop.set()
        for child in children:
            if child["process"].poll() is None:
                try:
                    atomic_write_text(child["stop_file"], "stop\n", encoding="ascii")
                except OSError:
                    child["process"].terminate()
        deadline = time.monotonic() + 35.0
        for child in children:
            process = child["process"]
            if process.poll() is None:
                try:
                    process.wait(timeout=max(0.1, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    process.terminate()
                    try:
                        process.wait(timeout=5.0)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
        try:
            if inference_owner is not None and inference_owner.poll() is None:
                inference_owner.terminate()
                try:
                    inference_owner.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    inference_owner.kill()
                    inference_owner.wait(timeout=10)
        finally:
            for reservation in port_reservations.values():
                reservation.close()
            if state_directory is not None:
                state_directory.cleanup()
            signal.signal(signal.SIGINT, previous_int)
            signal.signal(signal.SIGTERM, previous_term)
