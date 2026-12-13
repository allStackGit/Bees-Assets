#!/usr/bin/env python3
"""One Hub-owned Bees Unity PPO job, isolated from the legacy Bees coordinator.

The enrolled machine's trusted adapter freezes every executable, game artifact,
training config and output path. Nothing in a Hub request supplies a command.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import math
import os
import secrets
import tempfile
import shutil
from pathlib import Path
import signal
import subprocess
import sys
import threading
import time
import uuid

import yaml
from tensorboard.backend.event_processing.event_file_loader import EventFileLoader
from bees_unity_port_reservation import reserve_base_port
from bees_runtime_capacity import (MAX_NATIVE_REMOTE_ENVS, WAN_STATUS_MAX_BYTES,
                                   cgroup_memory_sample, experience_memory_reserve)
from bees_capacity_search import fresh_experience_delta
from bees_unity_worker_runtime import StagedUnityPlayer, clone_or_copy
from bees_hub_episode_metrics import EpisodeMetrics

MAX_NATIVE_JOB_BYTES = 4 * 1024 * 1024
HUB_NATIVE_JOB_PROTOCOL = 3
EXTERNAL_CHECKPOINT_EVALUATION = True
LOCAL_COLLECTOR_PIPELINE = True
WAN_EXTERNAL_EVALUATION = True
GAME_IDENTITY_VERSION = 2
ACTION_GROUP_ENTROPY = True
HISTORICAL_CHECKPOINT_POOL = True
CURRICULUM_EXPERIENCE_SAMPLING = True
ENTROPY_GROUPS = ("movement", "aiming", "firing", "special_abilities", "communication")
# Native GPU jobs select the accelerated implementation at process launch.
# Explicit environment overrides are retained for reference qualifications
# and for isolating an unsupported kernel/backend on a particular machine.
NATIVE_GPU_KERNEL_FLAGS = (
    "BEES_LEARNER_BF16", "BEES_PACKED_ATTENTION_TRITON",
    "BEES_LEARNER_FUSED_LOSSES", "BEES_LEARNER_SDPA",
    "BEES_LEARNER_CUDA_GRAPHS",
)

def native_gpu_kernel_environment(device, inherited):
    # Eager PPO permits the existing GPU minibatch lookahead. Full learner
    # graphs are opt-in: variable packed minibatches have not reused them
    # in sustained training, and capture excludes concurrent GPU staging.
    # This flag does not control the independent rollout inference cache.
    # Use scoped BF16 learner projections on supported GPUs. The
    # structured policy keeps FP32 master parameters and loss interfaces.
    defaults = {"BEES_LEARNER_BF16": "1",
                "BEES_PACKED_ATTENTION_TRITON": "1",
                "BEES_LEARNER_FUSED_LOSSES": "1",
                "BEES_LEARNER_SDPA": "0",
                "BEES_LEARNER_CUDA_GRAPHS": "0"}
    flags = {key: inherited.get(key, defaults[key])
             if device == "cuda" else "0" for key in NATIVE_GPU_KERNEL_FLAGS}
    if any(value not in ("0","1") for value in flags.values()):
        raise ValueError("Native GPU execution flags must be 0 or 1.")
    return flags

MAX_EVENT_FILES = 64
MAX_METRIC_BYTES = 256 * 1024
MAX_EVENT_ROWS_PER_POLL = 4096
TAGS = {
    "Environment/Cumulative Reward": ("mean_reward", "scalar"),
    "Environment/Episode Length": ("mean_episode_steps", "scalar"),
    "Losses/Policy Loss": ("policy_loss", "scalar"),
    "Losses/Value Loss": ("value_loss", "scalar"),
    "Losses/Baseline Loss": ("baseline_loss", "scalar"),
    "Policy/Entropy": ("policy_entropy", "scalar"),
    **{"Policy/Entropy/" + group: ("policy_entropy_" + group, "scalar") for group in ENTROPY_GROUPS},
    "Self-Play/ELO": ("self_play_elo", "scalar"),
    "Self-play/ELO": ("self_play_elo", "scalar"),
    "Environment/Group Cumulative Reward": ("mean_group_reward", "scalar"),
    "Policy/Extrinsic Value Estimate": ("extrinsic_value_estimate", "scalar"),
    "Policy/Extrinsic Baseline Estimate": ("extrinsic_baseline_estimate", "scalar"),
    "Self-Play/Win Rate": ("self_play_win_rate", "ratio"),
}

def sha256_file(filename: Path) -> str:
    digest = hashlib.sha256()
    with filename.open("rb") as reader:
        for chunk in iter(lambda: reader.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()

def require_file(filename: Path, expected: str, executable: bool = False) -> Path:
    if not filename.is_absolute() or filename.is_symlink() or not filename.is_file():
        raise ValueError("Missing or redirected trusted training input: " + str(filename))
    if sha256_file(filename) != expected:
        raise ValueError("Trusted Bees training input changed: " + str(filename))
    if executable and not os.access(filename, os.X_OK):
        raise ValueError("Unity worker entrypoint is not executable: " + str(filename))
    return filename

def verify_pinned_runtime(job: dict, *, historical_only: bool = False) -> None:
    source_root=Path(job["training_script"]).parent
    if not source_root.is_absolute() or source_root.is_symlink():
        raise ValueError("Bees runtime installation must be an absolute real directory.")
    version_file=source_root/"bees-runtime-version.txt"
    manifest_file=source_root/"bees-runtime-manifest.json"
    if version_file.is_symlink() or manifest_file.is_symlink() or not (
        version_file.is_file() and manifest_file.is_file()
    ):
        raise ValueError("Immutable Bees Python runtime metadata is missing or redirected.")
    version=job["runtime_version"]
    if not isinstance(version,str) or len(version)!=64 or any(
        digit not in "0123456789abcdef" for digit in version
    ):
        raise ValueError("Invalid pinned Bees Python runtime version.")
    if version_file.read_text(encoding="ascii").strip()!=version:
        raise ValueError("Pinned Bees Python runtime version marker changed.")
    manifest=json.loads(manifest_file.read_text(encoding="utf-8"))
    if manifest.get("schema_version")!=1 or manifest.get("runtime_version")!=version:
        raise ValueError("Pinned Bees Python runtime manifest differs.")
    entries=manifest.get("files")
    if not isinstance(entries,list) or not 1<=len(entries)<=2000:
        raise ValueError("Pinned Bees runtime file inventory is invalid.")
    canonical=json.dumps(
        {"files":entries},sort_keys=True,separators=(",",":"),ensure_ascii=True
    ).encode("utf-8")
    if hashlib.sha256(canonical).hexdigest()!=version:
        raise ValueError("Pinned Bees runtime file inventory hash differs.")
    names=set()
    for entry in entries:
        if not isinstance(entry,dict) or set(entry)!={"path","size","sha256"}:
            raise ValueError("Pinned runtime file record has unexpected fields.")
        name=entry["path"]
        if not isinstance(name,str) or name!=Path(name).name or (
            name in names or not name or "/" in name or chr(92) in name
        ):
            raise ValueError("Unsafe or duplicated Bees Python runtime member.")
        names.add(name)
        file=source_root/name
        expected=entry["sha256"]
        size=entry["size"]
        if type(size) is not int or size<0 or size>128*1024*1024 or (
            not isinstance(expected,str) or len(expected)!=64 or
            any(digit not in "0123456789abcdef" for digit in expected)
        ):
            raise ValueError("Invalid Bees runtime source manifest metadata.")
        if file.is_symlink() or not file.is_file() or (
            file.stat().st_size!=size or sha256_file(file)!=expected
        ):
            raise ValueError("Pinned Bees runtime file differs from captured bytes: "+name)
    allowed=names|{"bees-runtime-version.txt","bees-runtime-manifest.json"}
    installed={item.name for item in source_root.iterdir() if item.is_file()}
    # Historical runtimes supply verified ABI metadata only. They are
    # never imported or executed during an upgrade. A crash dump from the
    # old player must not prevent recovery when every manifest member is
    # still intact. Executable runtime installs retain exact inventory checks.
    if installed!=allowed and (not historical_only or not allowed.issubset(installed)):
        raise ValueError(
            "Pinned Bees runtime directory contains unapproved file additions or omissions: "
            f"extra={sorted(installed-allowed)!r}, missing={sorted(allowed-installed)!r}"
        )
    for key in ("training_script","trainer_source","evaluator_script",
                "evaluator_core","opponent_script"):
        candidate=Path(job[key])
        if candidate.parent!=source_root or candidate.name not in names:
            raise ValueError("Training or evaluation source escaped the pinned runtime.")

METRIC_LOGGING_FLAG = "--bees-metric-logging-mask="
SHIP_TYPE_METRIC_BIT = 256
_LEGACY_METRIC_LOG_FLAGS = frozenset("--rl-log-" + name for name in (
    "episodes", "combat", "aim", "aim-directions", "visibility", "environment", "rewards", "policy"
))


def _curriculum_without_metric_logging(plan):
    if plan is None:
        return None
    return dict(plan, stages=[dict(stage, environment_args=[
        arg for arg in stage["environment_args"]
        if arg.split("=", 1)[0].lower() not in _LEGACY_METRIC_LOG_FLAGS
    ]) for stage in plan["stages"]])


def _curriculum_extends(previous, current, checkpoint_step):
    if type(checkpoint_step) is not int or checkpoint_step < 0:
        return False
    if previous is None or current is None:
        return previous is None and current is None
    old = _curriculum_without_metric_logging(previous)
    new = _curriculum_without_metric_logging(current)
    stages = old["stages"]
    if not stages or new["total_steps"] <= checkpoint_step:
        return False

    def comparable(stage):
        return {key: sorted(value) if key == "environment_args" else value
                for key, value in stage.items() if key != "name"}

    # Match the Hub's checkpoint-prefix rule, including final-stage
    # extensions after a checkpoint overshoots the old training budget.
    for i, stage in enumerate(stages):
        if stage["start_step"] >= checkpoint_step:
            break
        if i >= len(new["stages"]):
            return False
        candidate = new["stages"][i]
        active = stage["end_step"] > checkpoint_step
        final = i == len(stages) - 1
        if active or final:
            minimum = checkpoint_step if active else stage["end_step"]
            if candidate["end_step"] < minimum or (
                final and candidate["end_step"] < checkpoint_step
            ):
                return False
            candidate = dict(candidate, steps=stage["steps"], end_step=stage["end_step"])
        if comparable(stage) != comparable(candidate):
            return False
    return True


def inspect_job(filename: Path, *, evaluation_only=False) -> dict:
    if (not filename.is_absolute() or filename.is_symlink() or not filename.is_file()
            or filename.stat().st_size > MAX_NATIVE_JOB_BYTES):
        raise ValueError("Job definition must be a regular private file no larger than 4 MiB.")
    job = json.loads(filename.read_text(encoding="utf-8"))
    keys = {
        "schema_version","job_id","game_binary","game_sha256",
        "training_script","training_sha256","trainer_source",
        "trainer_sha256","output_root","num_envs","max_steps",
        "device","seed","hyperparameters","expected_gpu_pci","environment_args",
        "runtime_version",
        "evaluation_profile","evaluation_matches","batch_inference","evaluator_script","evaluator_sha256",
        "evaluator_core","evaluator_core_sha256","opponent_script","opponent_script_sha256",
    }
    ancestry_keys = {
        "lineage_root_id", "continuation_of_job_id",
        "expected_parent_model_sha256", "expected_parent_checkpoint_sha256",
    }
    wan_keys = {"wan_actors", "wan_broker_port", "wan_key_file",
                "wan_key_fingerprint", "wan_release_sha256"}
    optional_keys = {"checkpoint_interval", "evaluation_schedule", "evaluation_seed", "evaluation_definition", "evaluation_opponent_environments", "evaluation_outcomes_only", "historical_opponents", "curriculum", "curriculum_training_opponents", "curriculum_evaluation_opponents",
                     "game_payload_sha256", "game_identity_version", "local_collectors",
                     "inference_device", "max_policy_lag", "cpu_quota", "auto_envs", "wan_actor_slots", "wan_actor_capacity", "metric_logging_mask", "wan_tailnet_host"}
    actual_keys = set(job) - optional_keys if isinstance(job, dict) else set()
    if not isinstance(job, dict) or (
        job.get("schema_version") == 1 and actual_keys != keys
    ) or (
        job.get("schema_version") == 2 and actual_keys != keys | ancestry_keys
    ) or (
        job.get("schema_version") == 3 and
        actual_keys != keys | ancestry_keys | wan_keys
    ) or job.get("schema_version") not in (1, 2, 3):
        raise ValueError("Unexpected Bees native job schema.")
    if not isinstance(job["job_id"], str):
        raise ValueError("Invalid Hub job identity.")
    uuid.UUID(job["job_id"])
    if job["schema_version"] == 1:
        job.update({
            "lineage_root_id": job["job_id"],
            "continuation_of_job_id": None,
            "expected_parent_model_sha256": None,
            "expected_parent_checkpoint_sha256": None,
        })
    lineage, parent = job["lineage_root_id"], job["continuation_of_job_id"]
    if not isinstance(lineage, str):
        raise ValueError("Invalid Bees Hub lineage identity.")
    uuid.UUID(lineage)
    if parent is not None:
        if not isinstance(parent,str):
            raise ValueError("Invalid Bees checkpoint predecessor.")
        uuid.UUID(parent)
        if parent == job["job_id"] or lineage == job["job_id"] or (
            any(not isinstance(job[field],str) or len(job[field]) != 64 or
                any(c not in "0123456789abcdef" for c in job[field])
                for field in ("expected_parent_model_sha256","expected_parent_checkpoint_sha256"))
        ):
            raise ValueError("Invalid Bees continuation parent or pinned hashes.")
    elif lineage != job["job_id"] or (
        job["expected_parent_model_sha256"] is not None or
        job["expected_parent_checkpoint_sha256"] is not None
    ):
        raise ValueError("Independent Bees jobs must start their own checkpoint lineage.")
    if filename.parent != Path(job["output_root"]):
        raise ValueError("Job directory does not match its frozen output root.")
    local_collectors = job.get("local_collectors", 0)
    inference_device = job.get("inference_device", "learner")
    policy_lag = job.get("max_policy_lag", 0)
    cpu_quota = job.get("cpu_quota")
    wan_actors = job.get("wan_actors", 0)
    wan_slots = job.get("wan_actor_slots", wan_actors)
    wan_capacity = job.get("wan_actor_capacity", wan_slots)
    if (type(wan_actors) is not int or type(wan_slots) is not int or type(wan_capacity) is not int
            or not 0 <= wan_actors <= wan_slots <= wan_capacity <= 64
            or (not wan_actors and wan_capacity)
            or (("wan_actor_slots" in job or "wan_actor_capacity" in job)
                and job["schema_version"] != 3)):
        raise ValueError("Invalid frozen WAN actor process layout.")
    if type(job.get("auto_envs", False)) is not bool or (job.get("auto_envs") and not local_collectors):
        raise ValueError("Adaptive environment scaling requires isolated local collectors.")
    if (type(local_collectors) is not int or not 0 <= local_collectors <= 8
        or local_collectors + wan_slots > 72
        or inference_device not in ("learner", "cpu", "separate")
        or (inference_device == "separate" and (not local_collectors or job["device"] != "cuda"))
        or type(policy_lag) is not int or not 0 <= policy_lag <= 32
        or ("cpu_quota" in job and (type(cpu_quota) is not int or cpu_quota < 1))
        or (local_collectors and (cpu_quota is None or local_collectors > cpu_quota))
        or (not local_collectors and inference_device == "cpu" and not job["batch_inference"])):
        raise ValueError("Invalid frozen Bees collector pipeline.")
    if (type(job["num_envs"]) is not int or
        not max(1, local_collectors) <= job["num_envs"] <= 64 * max(1, local_collectors)
        or not 1 <= job["max_steps"] <= 100000000000 or (
        not isinstance(job["seed"], int) or job["seed"] < 0 or job["seed"] > 2147483647
    )):
        raise ValueError("Invalid Bees training budget.")
    if job["device"] not in ("cpu","cuda"):
        raise ValueError("Unknown Bees learner device.")
    if "game_identity_version" in job and job["game_identity_version"] != 2:
        raise ValueError("Unsupported Bees Unity content identity version.")
    if (job["schema_version"] == 3 or job.get("game_identity_version") == GAME_IDENTITY_VERSION
        or "game_payload_sha256" in job):
        from bees_unity_worker_identity import unity_worker_tree_sha256
        if not isinstance(job.get("game_payload_sha256"), str) or (
            len(job["game_payload_sha256"]) != 64 or
            any(ch not in "0123456789abcdef" for ch in job["game_payload_sha256"])
        ) or unity_worker_tree_sha256(Path(job["game_binary"])) != job["game_payload_sha256"]:
            raise ValueError("Complete Bees Unity player content differs from its frozen job.")
    if "wan_tailnet_host" in job:
        import ipaddress
        host = ipaddress.ip_address(job["wan_tailnet_host"])
        if job["schema_version"] != 3 or str(host) != job["wan_tailnet_host"] or host not in ipaddress.ip_network("100.64.0.0/10"):
            raise ValueError("Bees remote broker requires a pinned tailnet IPv4 address.")
    if job["schema_version"] == 3:
        if not isinstance(job["wan_release_sha256"], str) or (
            len(job["wan_release_sha256"]) != 64 or
            any(c not in "0123456789abcdef" for c in job["wan_release_sha256"])
        ):
            raise ValueError("Bees WAN build-release identity is not pinned.")
        if type(job["wan_actors"]) is not int or not 1 <= job["wan_actors"] <= 64 or (
            type(job["wan_broker_port"]) is not int or
            not 1024 <= job["wan_broker_port"] <= 65535
        ):
            raise ValueError("Bees WAN learner requires 1–64 actors and a private broker port.")
        import re
        if not isinstance(job["wan_key_fingerprint"], str) or not re.fullmatch(r"[a-f0-9]{64}", job["wan_key_fingerprint"]):
            raise ValueError("Invalid frozen Bees WAN broker fingerprint.")
        if not evaluation_only:
            key_file = Path(job["wan_key_file"])
            if not key_file.is_absolute() or key_file.is_symlink() or not key_file.is_file() or (
                key_file.stat().st_mode & 0o077 or
                not 64 <= key_file.stat().st_size <= 128
            ):
                raise ValueError("Bees WAN learner requires an installed private token file.")
            key = key_file.read_text(encoding="ascii").strip()
            if not re.fullmatch(r"[a-f0-9]{64}", key) or (
                hashlib.sha256(key.encode("ascii")).hexdigest() != job["wan_key_fingerprint"]
            ):
                raise ValueError("Bees WAN broker key differs from enrollment.")

    if "metric_logging_mask" in job:
        mask = job["metric_logging_mask"]
        if type(mask) is not int or not 0 <= mask <= 255 + SHIP_TYPE_METRIC_BIT or (mask and not mask & 128):
            raise ValueError("Invalid frozen Bees metric logging mask.")
    args = job["environment_args"]
    if not isinstance(args,list) or len(args) > 32 or any(
        not isinstance(arg,str) or len(arg)>256 or not arg.startswith("--rl-")
        or any(char in arg for char in "\r\n\x00") for arg in args
    ):
        raise ValueError("Invalid frozen Unity environment arguments.")
    if "curriculum" in job:
        from bees_wan_transport import validate_curriculum, encode_curriculum_argument
        if not job.get("local_collectors"):
            raise ValueError("Bees curriculum requires isolated collectors.")
        validate_curriculum(job["curriculum"], job["max_steps"])
        encode_curriculum_argument(job["curriculum"], job["seed"], 0)
    for source, digest, executable in (
        ("game_binary","game_sha256",True),
        ("training_script","training_sha256",False),
        ("trainer_source","trainer_sha256",False),
        ("evaluator_script","evaluator_sha256",False),
        ("evaluator_core","evaluator_core_sha256",False),
        ("opponent_script","opponent_script_sha256",False),
    ):
        value = job[digest]
        if not isinstance(value,str) or len(value)!=64 or any(c not in "0123456789abcdef" for c in value):
            raise ValueError("Invalid frozen input hash.")
        require_file(Path(job[source]),value,executable)
    if type(job["batch_inference"]) is not bool:
        raise ValueError("Cross-worker inference batching must be a boolean.")
    if job["evaluation_profile"] not in ("off","scripted-maps-v1","scripted-coverage-v2","design-v1") or (
        type(job["evaluation_matches"]) is not int or
        not 1 <= job["evaluation_matches"] <= 100 or
        type(job.get("evaluation_seed", job["seed"])) is not int or
        not 0 <= job.get("evaluation_seed", job["seed"]) <= 2147483647
    ):
        raise ValueError("Unsupported frozen post-training evaluation profile.")
    if type(job.get("evaluation_outcomes_only", False)) is not bool:
        raise ValueError("Invalid Bees evaluation outcome reporting preference.")
    from bees_curriculum_opponents import evaluation_enabled, limits as validate_opponent_limits
    auto_evaluation = validate_opponent_limits(job)["evaluation"]
    if auto_evaluation and (not job.get("curriculum") or not job.get("local_collectors") or
            job["evaluation_profile"] != "design-v1" or not job.get("evaluation_schedule") or
            job["evaluation_schedule"].get("external") or job["evaluation_schedule"].get("stop_on_regression") or
            job["evaluation_schedule"].get("stop_min_trials") is not None):
        raise ValueError("Automatic curriculum evaluation requires isolated scheduled monitoring without a fixed-suite stop.")
    if job["evaluation_profile"] == "design-v1":
        definition = job.get("evaluation_definition")
        if (not isinstance(definition, dict) or
            set(definition) not in ({"environment_args", "opponents"},
                                    {"environment_args", "opponents", "faction_balanced"}) or
            ("faction_balanced" in definition and definition["faction_balanced"] is not True)):
            raise ValueError("Invalid frozen Bees evaluation definition.")
        if (not isinstance(definition["environment_args"], list) or
            not all(isinstance(arg, str) and arg.startswith("--rl-") for arg in definition["environment_args"]) or
            not isinstance(definition["opponents"], list) or
            (auto_evaluation and (definition["opponents"] or definition["environment_args"] or
                                  definition.get("faction_balanced") is not True)) or
            (not auto_evaluation and not 1 <= len(definition["opponents"]) <= 8)):
            raise ValueError("Invalid frozen Bees evaluation environment or opponents.")
        for opponent in definition["opponents"]:
            if isinstance(opponent, str) and opponent in ("stationary", "strafe", "pursuit"):
                continue
            if not isinstance(opponent, dict) or set(opponent) != {"job_id", "machine_id", "model_sha256"}:
                raise ValueError("Invalid frozen Bees checkpoint opponent.")
            sha = opponent["model_sha256"]
            if not isinstance(sha, str) or len(sha) != 64 or any(c not in "0123456789abcdef" for c in sha):
                raise ValueError("Invalid frozen opponent digest.")
            require_file(Path(job["output_root"]) / "evaluation-opponents" / (sha + ".onnx"), sha)
    elif "evaluation_definition" in job:
        raise ValueError("Unexpected Bees evaluation definition.")
    environments = job.get("evaluation_opponent_environments")
    if environments is not None:
        expected = {o["model_sha256"] for o in job.get("evaluation_definition", {}).get("opponents", [])
                    if isinstance(o, dict)}
        if (not isinstance(environments, dict) or set(environments) != expected or
                not all(isinstance(args, list) and len(args) <= 32 and
                        all(isinstance(arg, str) and arg.startswith("--rl-") and
                            not arg.lower().startswith("--rl-scenario-seed") for arg in args)
                        for args in environments.values())):
            raise ValueError("Invalid frozen opponent evaluation environments.")
    auto_training = job.get("curriculum_training_opponents", 0)
    if (type(auto_training) is not int or not 0 <= auto_training <= 64 or
            auto_training and (not job.get("curriculum") or not job.get("local_collectors") or
                               job.get("historical_opponents"))):
        raise ValueError("Automatic training opponents require a curriculum, isolated collectors and no manual pool.")
    historical = job.get("historical_opponents", [])
    if not isinstance(historical, list) or len(historical) > 64:
        raise ValueError("Invalid frozen historical checkpoint pool.")
    if historical and not job.get("local_collectors"):
        raise ValueError("Frozen historical opponents require isolated collectors.")
    seen = set()
    machines = set()
    for opponent in historical:
        if not isinstance(opponent, dict) or set(opponent) != {"job_id", "machine_id", "model_sha256"}:
            raise ValueError("Invalid frozen historical checkpoint reference.")
        uuid.UUID(opponent["job_id"])
        sha = opponent["model_sha256"]
        if not isinstance(sha, str) or len(sha) != 64 or any(c not in "0123456789abcdef" for c in sha) or sha in seen:
            raise ValueError("Invalid or duplicate frozen historical checkpoint digest.")
        seen.add(sha)
        machines.add(opponent["machine_id"])
        require_file(Path(job["output_root"]) / "historical-opponents" / (sha + ".onnx"), sha)
    if len(machines) > 1:
        raise ValueError("Frozen historical checkpoints must belong to one learner machine.")
    interval = job.get("checkpoint_interval")
    if interval is not None and (
        type(interval) is not int or not 1000 <= interval <= 100000000000
    ):
        raise ValueError("Invalid Bees checkpoint interval.")
    if job.get("evaluation_schedule") is not None:
        from bees_hub_checkpoint_evaluation import validate_schedule
        validate_schedule(job["evaluation_schedule"], job["evaluation_profile"],
                          evaluation_match_count(job), 1 if auto_evaluation else len(evaluation_cases(job)))
    verify_pinned_runtime(job)
    pci = job["expected_gpu_pci"]
    if job["device"] == "cuda":
        import re
        ids = pci if isinstance(pci, list) else [pci]
        if (len(ids) != (2 if inference_device == "separate" else 1)
            or any(not isinstance(p, str) or not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]",p) for p in ids)
            or len(set(ids)) != len(ids)):
            raise ValueError("Invalid frozen ROCm GPU PCI set.")
    elif pci is not None:
        raise ValueError("CPU-only job cannot request a GPU.")
    return job

LOCAL_TO_WAN_CONTINUATION = True
WAN_TO_LOCAL_CONTINUATION = True


def stage_parent_checkpoint(root: Path, job: dict) -> bool:
    """Resume from a private copy of the parent ML-Agents optimizer state.

    Each Hub job gets a distinct private artifact owner; the ML-Agents run ID
    remains the initial lineage ID so its checkpoint is a real optimizer
    continuation rather than a weights-only initialization.
    """
    parent_id = job["continuation_of_job_id"]
    if parent_id is None:
        return False
    lineage = job["lineage_root_id"]
    parent = root.parent / parent_id
    parent_job_file = parent / "job.json"
    receipt_file = parent / "model.json"
    if parent.is_symlink() or not parent.is_dir() or (
        parent_job_file.is_symlink() or not parent_job_file.is_file()
        or receipt_file.is_symlink() or not receipt_file.is_file()
        or parent_job_file.stat().st_size > MAX_NATIVE_JOB_BYTES
        or receipt_file.stat().st_size > 4096
    ):
        raise ValueError("Parent Bees Hub job or checkpoint receipt is missing or redirected.")
    previous = json.loads(parent_job_file.read_text(encoding="utf-8"))
    receipt = json.loads(receipt_file.read_text(encoding="utf-8"))
    if not isinstance(previous, dict) or not isinstance(receipt, dict) or (
        previous.get("job_id") != parent_id
        or previous.get("lineage_root_id", parent_id) != lineage
        or receipt.get("job_id") != parent_id
        or receipt.get("lineage_root_id", parent_id) != lineage
        or receipt.get("sha256") != job["expected_parent_model_sha256"]
        or receipt.get("checkpoint_sha256") !=
            job["expected_parent_checkpoint_sha256"]
    ):
        raise ValueError("Parent Bees checkpoint identity or model receipt has changed.")
    for field in ("trainer_sha256", "seed"):
        if previous.get(field) != job[field]:
            raise ValueError("Parent Bees trainer or seed differs at continuation: " + field)
    # Local collectors use the same elastic learner with a private broker.
    # Keep the WAN key pinned when remote collectors remain; otherwise
    # require local collectors so the learner implementation stays unchanged.
    if previous.get("schema_version") == 3:
        if job["schema_version"] == 3:
            if previous.get("wan_key_fingerprint") != job.get("wan_key_fingerprint"):
                raise ValueError("Bees WAN continuation requires the same trusted broker.")
        elif not job.get("local_collectors", 0) > 0:
            raise ValueError("WAN-to-local continuation requires local collectors.")
    if any(previous.get(field) != job.get(field) for field in (
        "game_sha256", "game_payload_sha256", "runtime_version", "wan_release_sha256"
    )):
        # Both runtime identities are pinned independently. The current job
        # was verified by load_job; verify the parent's immutable package
        # before comparing its semantic policy ABI.
        previous_root = Path(previous["training_script"]).parent
        current_root = Path(job["training_script"]).parent
        if (previous_root.parent != current_root.parent or
                previous_root.resolve() != previous_root):
            raise ValueError("Parent Bees runtime escaped the installed runtime store.")
        verify_pinned_runtime(previous, historical_only=True)
        require_file(Path(previous["trainer_source"]), previous["trainer_sha256"])
        def policy_abi(runtime_root):
            config = json.loads((runtime_root / "continual_learning_config.json").read_text(encoding="utf-8"))
            keys = ("policy_abi_version", "observation_schema_version", "action_schema_version")
            signature = config.get("policy_signature")
            if (config.get("behavior_name") != "BeesRL1v1" or
                any(type(config.get(key)) is not int or config[key] < 1 for key in keys) or
                not isinstance(signature, str) or
                not signature.startswith(f"bees-rl-v{config['policy_abi_version']}|")):
                raise ValueError("Missing frozen Bees policy ABI.")
            return (config["behavior_name"], *(config[key] for key in keys), signature)
        if policy_abi(previous_root) != policy_abi(current_root):
            raise ValueError("Bees checkpoint upgrade requires an identical frozen policy ABI.")
    checkpoint_step = receipt.get("steps_completed")
    if type(checkpoint_step) is not int or not 0 <= checkpoint_step < job["max_steps"]:
        raise ValueError("Continuation maximum steps must exceed its verified parent checkpoint.")
    if not _curriculum_extends(previous.get("curriculum"), job.get("curriculum"), checkpoint_step):
        raise ValueError(
            f"Bees checkpoint continuation cannot rewrite curriculum stages already experienced "
            f"at step {checkpoint_step}. Future stages may be changed."
        )
    # Keep all optimizer overrides identical except entropy coefficients.
    # The resumed learner reads those from the new job, not the checkpoint.
    entropy_keys = {"beta", *("beta_" + group for group in ENTROPY_GROUPS)}
    previous_hyperparameters = previous.get("hyperparameters", {})
    current_hyperparameters = job["hyperparameters"]
    if not isinstance(previous_hyperparameters, dict) or not isinstance(current_hyperparameters, dict) or (
        {key: value for key, value in previous_hyperparameters.items() if key not in entropy_keys}
        != {key: value for key, value in current_hyperparameters.items() if key not in entropy_keys}
    ):
        raise ValueError("Parent Bees PPO hyperparameters changed across exact checkpoint continuation (only entropy changes are allowed).")
    source = parent / "results" / lineage
    target = root / "results" / lineage
    if source.is_symlink() or not source.is_dir() or (
        source.resolve() != source or target.exists() or target.is_symlink()
    ):
        raise ValueError("Bees continuation result tree is missing, redirected or already staged.")
    for field, digest in (
        ("model", "expected_parent_model_sha256"),
        ("checkpoint", "expected_parent_checkpoint_sha256"),
    ):
        name = receipt.get(field)
        if not isinstance(name, str):
            raise ValueError("Invalid parent Bees receipt path.")
        item = Path(name)
        if not item.is_absolute() or not item.is_relative_to(source):
            raise ValueError("Parent Bees receipt escapes its frozen results tree.")
        require_file(item, job[digest])
        if item.resolve() != item:
            raise ValueError("Parent Bees checkpoint has a redirected path component.")
    # ML-Agents resumes from checkpoint.pt, not its historical numbered
    # exports. Keep the parent boundary pair for final-model/recovery checks;
    # older exports remain owned by the jobs that produced them. Never link
    # mutable files into a new training job.
    behavior = source / "BeesRL1v1"
    boundary = f"BeesRL1v1-{checkpoint_step}"
    for extension in (".pt", ".onnx"):
        item = behavior / (boundary + extension)
        if item.is_symlink() or not item.is_file() or item.resolve() != item:
            raise ValueError("Parent Bees checkpoint boundary pair is missing or redirected.")
    if sha256_file(behavior / (boundary + ".onnx")) != job["expected_parent_model_sha256"]:
        raise ValueError("Parent Bees boundary export differs from its frozen model.")

    def skip_file(directory, name):
        if name.startswith("events.out.tfevents."):
            return True
        if Path(directory) != behavior:
            return False
        candidate = Path(name)
        stem = name.removesuffix(".pair.json") if name.endswith(".pair.json") else candidate.stem
        return ((candidate.suffix in (".pt", ".onnx") or name.endswith(".pair.json"))
                and stem.startswith("BeesRL1v1-")
                and stem.removeprefix("BeesRL1v1-").isdecimal()
                and stem != boundary)

    total, count = 0, 0
    for directory, dirs, files in os.walk(source, followlinks=False):
        for name in [*dirs, *files]:
            candidate = Path(directory) / name
            if candidate.is_symlink() or not (
                candidate.is_dir() if name in dirs else candidate.is_file()
            ):
                raise ValueError("Parent Bees checkpoint contains a symlink or special file.")
            if name in files and not skip_file(directory, name):
                total += candidate.stat().st_size
                count += 1
                if count > 100000 or total > 128 * 1024 ** 3:
                    raise ValueError("Parent Bees training state exceeds bounded copy capacity.")
    temporary = root / ("resume-state-" + uuid.uuid4().hex)
    began = time.monotonic()
    try:
        # Reflink into independent copy-on-write inodes on supporting Linux
        # filesystems. Never hard-link an optimizer checkpoint: the resumed
        # trainer must not mutate its parent's frozen state.
        # Event logs are observations, not checkpoint state. Avoid copying
        # large old TensorBoard files or re-reporting the parent's metrics.
        shutil.copytree(
            source, temporary, copy_function=clone_or_copy,
            ignore=lambda directory, names: {
                name for name in names if skip_file(directory, name)
            },
        )
        for field, digest in (
            ("model", "expected_parent_model_sha256"),
            ("checkpoint", "expected_parent_checkpoint_sha256"),
        ):
            item = temporary / Path(receipt[field]).relative_to(source)
            require_file(item, job[digest])
        # ML-Agents persists absolute checkpoint filenames in this status
        # file. The new job must never prune a historical parent's exports.
        # ELO, curriculum and metadata remain unchanged.
        status = temporary / "run_logs" / "training_status.json"
        if status.is_file():
            state = json.loads(status.read_text(encoding="utf-8"))
            for value in state.values():
                if isinstance(value, dict):
                    value.pop("checkpoints", None)
                    value.pop("final_checkpoint", None)
            status.write_text(json.dumps(state, indent=4), encoding="utf-8")
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=False)
        os.replace(temporary, target)
        print("[Bees native Hub] Verified checkpoint continuation staging in "+
              f"{time.monotonic()-began:.2f}s; "+
              f"{count} state files copied; historical exports remain in their owning jobs.", flush=True)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)
    return True


def freeze_trainer(job: dict, root: Path) -> Path:
    content = yaml.safe_load(Path(job["trainer_source"]).read_text(encoding="utf-8"))
    if not isinstance(content,dict) or set(content.get("behaviors",{}))!={"BeesRL1v1"}:
        raise ValueError("Unrecognized Bees training configuration.")
    behavior = content["behaviors"]["BeesRL1v1"]
    if behavior.get("trainer_type")!="poca":
        raise ValueError("Only the existing Bees MA-POCA learner is supported.")
    content["torch_settings"]["device"]=job["device"]
    behavior["max_steps"]=job["max_steps"]
    if job.get("local_collectors", 0):
        behavior["threaded"] = True
    if "checkpoint_interval" in job:
        behavior["checkpoint_interval"]=job["checkpoint_interval"]
    frozen=job["hyperparameters"]
    paths = {
        "batch_size": ("hyperparameters", "batch_size"),
        "buffer_size": ("hyperparameters", "buffer_size"),
        "learning_rate": ("hyperparameters", "learning_rate"),
        "beta": ("hyperparameters", "beta"),
        "epsilon": ("hyperparameters", "epsilon"),
        "lambd": ("hyperparameters", "lambd"),
        "num_epoch": ("hyperparameters", "num_epoch"),
        "gamma": ("reward_signals", "extrinsic", "gamma"),
        "time_horizon": ("time_horizon",),
        "self_play_save_steps": ("self_play", "save_steps"),
        "self_play_team_change": ("self_play", "team_change"),
        "self_play_swap_steps": ("self_play", "swap_steps"),
        "self_play_window": ("self_play", "window"),
        "self_play_latest_ratio": ("self_play", "play_against_latest_model_ratio"),
        "self_play_initial_elo": ("self_play", "initial_elo"),
        "summary_freq": ("summary_freq",),
        "keep_checkpoints": ("keep_checkpoints",),
    }
    group_keys = {"beta_" + group for group in ENTROPY_GROUPS}
    if not isinstance(frozen,dict) or any(key not in paths and key not in group_keys for key in frozen):
        raise ValueError("Unrecognized Bees trainer override.")
    for key,value in frozen.items():
        if isinstance(value,bool) or not isinstance(value,(float,int)) or not math.isfinite(value):
            raise ValueError("Invalid Bees trainer setting.")
        if key in group_keys:
            if not 0 <= value <= 0.5:
                raise ValueError("Invalid Bees action-group entropy coefficient: " + key)
            continue
        target = behavior
        segments = paths[key]
        for segment in segments[:-1]:
            target = target[segment]
        if segments[-1] not in target:
            raise ValueError("Pinned trainer setting is missing: " + key)
        target[segments[-1]] = value
    hp=behavior["hyperparameters"]
    if hp["batch_size"] < 1 or hp["buffer_size"] < hp["batch_size"] or (
        hp["buffer_size"] % hp["batch_size"]
    ):
        raise ValueError("Frozen PPO buffer must be a positive multiple of minibatch size.")
    target=root/"trainer.yaml"
    with target.open("x",encoding="utf-8") as handle:
        yaml.safe_dump(content,handle,sort_keys=False)
    return target

def action_group_entropy_json(job, fallback_beta):
    """Resolve the same absolute action-group coefficients in every learner."""
    overrides = job["hyperparameters"]
    if not any("beta_" + group in overrides for group in ENTROPY_GROUPS):
        return None
    return json.dumps({group: overrides.get("beta_" + group, fallback_beta)
                       for group in ENTROPY_GROUPS}, sort_keys=True)


def measured_metric(value, unit):
    if not math.isfinite(value) or abs(value)>1e12:
        return None
    if unit=="ratio" and not 0<=value<=1:
        return None
    if unit=="count" and (value<0 or not value.is_integer()):
        return None
    return {"value":int(value) if unit=="count" else float(value),"unit":unit}

def scalar_value(record):
    if record.HasField("simple_value"):
        return float(record.simple_value)
    if record.HasField("tensor"):
        from tensorboard.util.tensor_util import make_ndarray
        values=make_ndarray(record.tensor)
        if values.size==1:
            return float(values.reshape(-1)[0])
    return None

class EventProgress:
    def __init__(self, root: Path, job_id: str, lineage_root_id: str,
                 initial_step: int = 0):
        self.root,self.job_id=root,job_id
        self.lineage_root_id=lineage_root_id
        self.loaders={}
        self.episode_metrics=EpisodeMetrics(root / "training-episodes")
        self.steps=initial_step
        self.initial_step=initial_step
        self.values={}
        self.tag_steps={}
        self.first=time.monotonic()
        self.last_step=initial_step
        self.last_at=self.first
        self.live_sample_at=None
        self.live_step=initial_step
        self.live_rate=None
        self.training_finished_at=None
        self.evaluation_started_at=None

    def _live_sample(self, name):
        filename=self.root/(name+".json")
        if not filename.exists():
            return None
        if filename.is_symlink() or not filename.is_file() or filename.stat().st_size>(16384 if name.startswith("policy-lag-") or name in ("ppo-live","inference-live","overflow-inference-live") else 4096):
            raise ValueError("Invalid local Bees learner telemetry file.")
        data=json.loads(filename.read_text(encoding="utf-8"))
        if (not isinstance(data,dict) or data.get("schema_version")!=1 or
            data.get("job_id")!=self.job_id):
            raise ValueError("Bees learner telemetry identity changed.")
        timestamp=data.get("sampled_monotonic")
        if (type(timestamp) not in (int,float) or not math.isfinite(timestamp) or
            not self.first-1 <= timestamp <= time.monotonic()+1):
            raise ValueError("Invalid Bees learner telemetry clock.")
        return data

    def poll(self):
        training=self.root/"results"/self.lineage_root_id
        files=sorted(training.rglob("events.out.tfevents.*"))[:MAX_EVENT_FILES] if training.is_dir() else []
        rows=0
        for filename in files:
            loader=self.loaders.get(filename)
            if loader is None:
                loader=EventFileLoader(str(filename))
                self.loaders[filename]=loader
            for event in loader.Load():
                rows+=1
                if rows>MAX_EVENT_ROWS_PER_POLL:
                    break
                step=int(event.step)
                if step<self.initial_step:
                    continue
                self.steps=max(step,self.steps)
                for value in event.summary.value:
                    mapped=TAGS.get(value.tag)
                    if not mapped or step<self.tag_steps.get(mapped[0],self.initial_step):
                        continue
                    parsed=scalar_value(value)
                    if parsed is None:
                        continue
                    measurement=measured_metric(parsed,mapped[1])
                    if measurement is not None:
                        self.values[mapped[0]]=measurement
                        self.tag_steps[mapped[0]]=step
            if rows>MAX_EVENT_ROWS_PER_POLL:
                break
        current=time.monotonic()
        elapsed=max(0,(self.training_finished_at or current)-self.first)
        live=self._live_sample("learner-live")
        if live is not None:
            step=live.get("step")
            sampled=live["sampled_monotonic"]
            if type(step) is not int or not self.initial_step<=step<=1000000000000:
                # A resumed learner can briefly initialize at zero before
                # restoring its optimizer; that is not new training progress.
                if type(step) is int and 0<=step<self.initial_step:
                    live=None
                else:
                    raise ValueError("Invalid Bees live learner step.")
            elif self.live_sample_at is None or sampled>self.live_sample_at:
                baseline_at=self.live_sample_at or self.first
                if step>=self.live_step and sampled>baseline_at:
                    self.live_rate=(step-self.live_step)/(sampled-baseline_at)
                    self.live_step=step
                    self.live_sample_at=sampled
                self.steps=max(step,self.steps)
        speed=None
        if self.training_finished_at is None:
            if self.live_sample_at is not None:
                # Do not carry the last burst rate through a long PPO update.
                speed=self.live_rate if current-self.live_sample_at<=10 else 0.0
            elif self.steps>self.last_step and current>self.last_at:
                speed=(self.steps-self.last_step)/(current-self.last_at)
                self.last_step=self.steps
                self.last_at=current
        metrics=dict(self.values)
        metrics.update(self.episode_metrics.refresh(drain=self.training_finished_at is not None))
        if self.live_sample_at is not None:
            metrics["learner_progress_age_seconds"]={
                "value":max(0,current-self.live_sample_at),"unit":"seconds"}
        noise=self._live_sample("gradient-noise-live")
        if noise is not None:
            for source in ("gradient_noise_sample_update", "gradient_noise_probe_rows",
                           "gradient_noise_probe_draws", "gradient_noise_minibatch_rows",
                           "actor_gradient_signal_resolved", "critic_gradient_signal_resolved"):
                value=noise.get(source)
                if type(value) is int:
                    measurement=measured_metric(float(value),"count")
                    if measurement is not None:
                        metrics[source]=measurement
            for role in ("actor","critic"):
                for suffix in ("gradient_probe_variance","gradient_signal_squared",
                               "gradient_noise_scale","gradient_noise_to_signal"):
                    source=role+"_"+suffix
                    value=noise.get(source)
                    if type(value) in (int,float):
                        measurement=measured_metric(float(value),"scalar")
                        if measurement is not None:
                            metrics[source]=measurement
            metrics["gradient_noise_sample_age_seconds"]={
                "value":max(0,current-noise["sampled_monotonic"]),"unit":"seconds"}
        for filename in ("policy-lag-broker-live","policy-lag-counts-live","policy-lag-probe-live"):
            sample=self._live_sample(filename)
            if sample is None:
                continue
            for key,value in sample.items():
                if not key.startswith("policy_lag_") or type(value) not in (int,float):
                    continue
                unit=("ratio" if key.endswith(("clip_fraction","aim_circular_variance","aim_change_probability")) else
                      "scalar" if key.endswith(("sampled_kl","gradient_cosine")) else "count")
                measurement=measured_metric(float(value),unit)
                if measurement is not None:
                    metrics[key]=measurement
        ppo=self._live_sample("ppo-live")
        if ppo is not None:
            # Completed optimizer updates are authoritative even before the
            # next ML-Agents summary flush (including on terminal failure).
            for tag, value in ppo.get("learning_stats", {}).items():
                mapped = TAGS.get(tag)
                if mapped is not None and type(value) in (int, float):
                    measurement = measured_metric(float(value), mapped[1])
                    if measurement is not None:
                        metrics[mapped[0]] = measurement
            for source,name,unit in (
                ("updates","ppo_updates_this_job","count"),
                ("total_seconds","ppo_total_seconds","seconds"),
                ("total_minibatches","ppo_total_minibatches","count"),
                ("update_seconds","ppo_update_seconds","seconds"),
                ("materialize_seconds","ppo_materialize_seconds","seconds"),
                ("minibatches","ppo_minibatches","count"),
                ("experiences","ppo_update_experiences","count"),
            ):
                value=ppo.get(source)
                if type(value) not in (int,float) or value<0:
                    raise ValueError("Invalid Bees optimizer telemetry: "+source)
                measurement=measured_metric(float(value),unit)
                if measurement is None:
                    raise ValueError("Invalid Bees optimizer telemetry: "+source)
                metrics[name]=measurement
            for source in ("cpu_preparation_seconds","gpu_wait_seconds","gpu_phase_seconds",
                           "total_cpu_preparation_seconds","total_gpu_wait_seconds","total_gpu_phase_seconds",
                           "device_cache_copy_seconds","group_cache_copy_seconds",
                           "secondary_plan_prefetch_wait_seconds"):
                value=ppo.get(source)
                if type(value) in (int,float) and math.isfinite(value) and 0<=value<=1e12:
                    metrics["ppo_"+source]={"value":value,"unit":"seconds"}
            for source in ("fixed_cache_bytes","gpu_fixed_cache_bytes","group_cache_bytes",
                           "gpu_group_cache_bytes","peak_workspace_bytes","gpu_cache_reserve_bytes",
                           "secondary_admission_budget_bytes","secondary_inference_growth_reserve_bytes",
                           "secondary_optimizer_state_transfer_bytes","secondary_optimizer_state_skipped_bytes",
                           "secondary_optimizer_gradient_transfer_bytes","secondary_plan_prefetch_staged_bytes",
                           "total_secondary_optimizer_state_transfer_bytes","total_secondary_optimizer_state_skipped_bytes",
                           "total_secondary_optimizer_gradient_transfer_bytes"):
                value=ppo.get(source)
                if type(value) is int and 0<=value<=2**50:
                    metrics["ppo_"+source]={"value":value,"unit":"count"}
            for source in ("secondary_share","secondary_minibatches","secondary_attempts","secondary_rows",
                           "secondary_resident_rows","secondary_resident_bytes",
                           "secondary_plan_prefetch_hits","secondary_plan_prefetch_misses",
                           "secondary_busy","secondary_memory_rejections","secondary_forward_oom",
                           "total_secondary_minibatches","total_secondary_attempts","total_secondary_rows",
                           "total_secondary_busy","total_secondary_memory_rejections","total_secondary_forward_oom",
                           "total_secondary_value_batches","total_secondary_value_rows",
                           "secondary_shrunk_minibatches","total_secondary_shrunk_minibatches"):
                value=ppo.get(source)
                if type(value) is int and 0<=value<=1e12:
                    metrics["ppo_"+source]={"value":value,"unit":"count"}
            for source in ("optimizer_rows","first_epoch_rows","total_buffer_experiences",
                           "total_optimizer_rows","total_first_epoch_rows",
                           "graph_full_captures","graph_full_replays",
                           "graph_adam_captures","graph_adam_replays",
                           "graph_layout_skips","graph_memory_skips",
                           "dual_graph_captures","dual_graph_replays",
                           "total_graph_full_captures","total_graph_full_replays",
                           "total_graph_adam_captures","total_graph_adam_replays",
                           "total_graph_layout_skips","total_graph_memory_skips",
                           "total_dual_graph_captures","total_dual_graph_replays"):
                value=ppo.get(source)
                if type(value) is int and 0<=value<=1e12:
                    metrics["ppo_"+source]={"value":value,"unit":"count"}
            if ppo["update_seconds"]>0:
                metrics["ppo_minibatches_per_second"]={
                    "value":ppo["minibatches"]/ppo["update_seconds"],"unit":"rate"}
                for source in ("first_epoch_rows","optimizer_rows"):
                    value=ppo.get(source)
                    if type(value) is int and value>=0:
                        metrics["ppo_"+source+"_per_update_second"]={
                            "value":value/ppo["update_seconds"],"unit":"rate"}
            if elapsed>0:
                metrics["ppo_busy_fraction"]={
                    "value":min(1.0,ppo["total_seconds"]/elapsed),"unit":"ratio"}
                for source in ("total_first_epoch_rows","total_optimizer_rows","total_buffer_experiences"):
                    value=ppo.get(source)
                    if type(value) is int and value>=0:
                        metrics["ppo_"+source.removeprefix("total_")+"_per_wall_second"]={
                            "value":value/elapsed,"unit":"rate"}
        status=self.root/"wan-status.json"
        registered_actor_ids=None
        if status.exists() or status.is_symlink():
            if status.is_symlink() or not status.is_file() or status.stat().st_size>WAN_STATUS_MAX_BYTES:
                raise ValueError("Native WAN broker progress file is not a bounded regular file.")
            snapshot=json.loads(status.read_text(encoding="utf-8"))
            if not isinstance(snapshot,dict):
                raise ValueError("Native WAN telemetry must be a bounded mapping.")
            published=snapshot.get("reported_at_unix_ms")
            age=time.time()*1000-published if type(published) is int else float("inf")
            if snapshot.get("schema_version")==1 and (
                snapshot.get("job_id")==self.job_id and 0<=age<=90000
            ):
                registered=snapshot.get("registered_env_counts")
                if isinstance(registered,dict):
                    registered_actor_ids=set(registered)
                for source,name,unit in (
                    ("active_actors","wan_active_actors","count"),
                    ("active_environments","wan_active_environments","count"),
                    ("remote_steps_per_second","wan_remote_steps_per_second","rate"),
                    ("trainer_steps_per_second","wan_trainer_steps_per_second","rate"),
                    ("trajectory_queue_batches","wan_trajectory_queue_batches","count"),
                    ("backpressure_last_minute","wan_backpressure_last_minute","count"),
                ):
                    value=snapshot.get(source)
                    if type(value) not in (int,float) or (
                        unit=="count" and (type(value) is not int or value<0)
                    ):
                        raise ValueError("Invalid native WAN broker metric: "+source)
                    measured=measured_metric(float(value),unit)
                    if measured is None or measured["value"]<0:
                        raise ValueError("Invalid WAN broker measurement: "+source)
                    metrics[name]=measured
                for source in ("policy_epoch","policy_cycle","topology_epoch",
                               "accepted_learning_and_other_steps_total","accepted_stale_steps_total",
                               "consumed_stale_steps_total","discarded_stale_steps_total",
                               "ppo_delivered_steps_total","pending_remote_experiences",
                               "poca_staged_experiences","poca_preparing_experiences",
                               "poca_value_input_ready","poca_update_buffer_experiences",
                               "pending_remote_experience_limit","broker_backpressure_total",
                               "upload_decoder_capacity","upload_decoder_waits_total",
                               "duplicate_uploads_total",
                               "upload_rejected_queue_full_total","upload_rejected_pending_full_total",
                               "upload_rejected_body_budget_total","upload_buffered_body_bytes",
                               "upload_buffered_body_limit_bytes"):
                    value=snapshot.get(source)
                    if type(value) is int and 0<=value<=1e12:
                        metrics["wan_"+source]={"value":value,"unit":"count"}
                for source,unit in (
                    ("experience_pool_enabled","count"),
                    ("experience_pool_queued_bytes","bytes"),("experience_pool_capacity_bytes","bytes"),
                    ("experience_pool_headroom_bytes","bytes"),("experience_pool_reserve_bytes","bytes"),
                    ("experience_pool_queued_steps","count"),("experience_pool_handoff_steps","count"),
                    ("experience_pool_handoff_target_steps","count"),("experience_pool_local_frames","count"),
                    ("experience_pool_local_frame_capacity","count"),("experience_pool_memory_pressure","count"),
                    ("upload_rejected_pool_full_total","count"),
                ):
                    value=snapshot.get(source)
                    if type(value) is int and 0<=value<=1e12:
                        metrics["wan_"+source]={"value":value,"unit":unit}
                for source in ("curriculum_stage", "curriculum_current_steps", "curriculum_replay_steps",
                               "curriculum_previous_stage_steps"):
                    value=snapshot.get(source)
                    if type(value) is int and 0<=value<=1e12:
                        metrics[source]={"value":value,"unit":"count"}
                for source in ("curriculum_replay_target_fraction", "curriculum_replay_probability",
                               "curriculum_actual_replay_fraction"):
                    value=snapshot.get(source)
                    if type(value) in (int,float) and 0<=value<=1:
                        metrics[source]={"value":value,"unit":"ratio"}
        # Export original source measurements; each collector's window
        # remains distinct, so the Hub need not infer bottlenecks from GPU busy.
        for filename,prefix in (("inference-live","shared_inference"),
                                ("overflow-inference-live","overflow_inference")):
            inference=self._live_sample(filename)
            if inference is not None:
                metrics[prefix+"_sample_age_seconds"]={
                    "value":max(0,current-inference["sampled_monotonic"]),"unit":"seconds"}
                for source,unit in (
                    ("batches","count"),("requests","count"),("agents","count"),
                    ("forward_seconds","seconds"),("policy_loads","count"),
                    ("active_policy_versions","count"),("clients","count"),("refusals","count"),
                    ("snapshot_fetches","count"),("snapshot_reuses","count"),
                    ("model_reuses","count"),("snapshot_fetch_seconds","seconds"),
                    ("spare_models","count"),("graph_captures","count"),
                    ("graph_replays","count"),("graph_eager","count"),
                    ("graph_failures","count"),("graph_entries","count"),
                    ("graph_snapshot_reuses","count"),("graph_evictions","count"),
                    ("graph_policy_discards","count"),("graph_pressure_trims","count"),
                    ("graph_admission_closed","count"),
                    ("graph_curriculum_stage","count"),("graph_curriculum_renewals","count"),
                    ("graph_curriculum_discards","count"),("graph_curriculum_renewal_seconds","seconds"),
                    ("graph_submission_samples","count"),
                    ("graph_h2d_cpu_seconds_sampled","seconds"),
                    ("graph_replay_cpu_seconds_sampled","seconds"),
                    ("graph_d2h_cpu_seconds_sampled","seconds"),
                    ("graph_event_record_cpu_seconds_sampled","seconds"),
                    ("graph_budget_bytes","bytes"),("graph_min_free_bytes","bytes"),
                    ("graph_entry_limit","count"),("graph_candidate_entries","count"),
                    ("graph_memory_skips","count"),("graph_admission_skips","count"),("graph_capture_seconds","seconds"),
                    ("graph_capture_busy_skips","count"),
                    ("graph_replay_gpu_seconds_sampled","seconds"),
                    ("graph_replay_samples","count"),("queue_depth","count"),
                    ("gpu_allocator_allocated_bytes","count"),
                    ("gpu_allocator_reserved_bytes","count"),
                    ("gpu_allocator_peak_bytes","count"),
                    ("request_decode_cpu_seconds","seconds"),("request_wire_bytes","bytes"),
                    ("request_shared_bytes","bytes"),("request_shared_messages","count"),
                    ("request_messages","count"),("reply_encode_cpu_seconds","seconds"),
                    ("request_queue_wait_wall_seconds","seconds"),("async_request_samples","count"),
                    ("async_reply_ready_wall_seconds","seconds"),("async_reply_samples","count"),
                    ("async_replies_over_100ms","count"),("async_replies_over_1s","count"),
                    ("control_dispatch_wall_seconds","seconds"),("control_dispatch_calls","count"),
                    ("policy_fence_wait_wall_seconds","seconds"),("policy_fence_wait_count","count"),
                    ("reply_send_wall_seconds","seconds"),("reply_queue_wait_wall_seconds","seconds"),
                    ("reply_wire_bytes","bytes"),("reply_messages","count"),
                    ("reply_wire_frames","count"),("merge_cpu_seconds","seconds"),
                    ("compact_requests","count"),("compact_agents","count"),
                    ("compact_observation_bytes","bytes"),("compact_observation_dense_bytes","bytes"),
                    ("host_plan_cpu_seconds","seconds"),("prepare_forward_cpu_seconds","seconds"),
                    ("native_plan_batches","count"),("native_plan_agents","count"),
                    ("native_plan_fallback_batches","count"),
                    ("device_completion_wall_seconds","seconds"),("device_completion_count","count"),
                    ("dispatch_capacity_wait_wall_seconds","seconds"),("dispatch_capacity_wait_count","count"),
                    ("batch_assembly_wall_seconds","seconds"),("batch_assembly_count","count"),
                    ("work_coalesced_requests","count"),("work_coalesced_agents","count"),
                    ("preparation_start_wait_wall_seconds","seconds"),("preparation_start_wait_count","count"),
                    ("device_submission_queue_wall_seconds","seconds"),("device_submission_queue_count","count"),
                    ("device_lease_wait_wall_seconds","seconds"),("device_lease_wait_count","count"),
                    ("device_launch_wall_seconds","seconds"),("device_launch_count","count"),
                    ("device_lease_release_wall_seconds","seconds"),("device_lease_release_count","count"),
                    ("completion_queue_wait_wall_seconds","seconds"),("completion_queue_wait_count","count"),
                    ("output_wait_wall_seconds","seconds"),
                    ("output_wait_cpu_seconds","seconds"),("reply_split_cpu_seconds","seconds"),
                    ("direct_action_dma_rows","count"),("direct_action_dma_bytes","bytes"),
                    ("staged_shared_action_rows","count"),
                    ("mapped_observation_rows","count"),("mapped_observation_bytes","bytes"),
                    ("direct_mapped_plan_batches","count"),("direct_mapped_plan_agents","count"),
                    ("direct_sparse_observation_rows","count"),("direct_mapped_source_bytes","bytes"),
                ):
                    value=inference.get(source)
                    if type(value) in (int,float) and 0<=value<=1e12 and (unit!="count" or type(value) is int):
                        metrics[prefix+"_"+source]={"value":value,"unit":unit}
                for numerator,denominator,name,unit in (
                    ("agents","requests","mean_agents_per_request","scalar"),
                    ("agents","batches","mean_agents_per_batch","scalar"),
                    ("forward_seconds","batches","mean_batch_service_seconds","seconds"),
                    ("agents","forward_seconds","agents_per_service_second","rate"),
                    ("graph_replay_gpu_seconds_sampled","graph_replay_samples",
                     "mean_graph_replay_gpu_seconds","seconds"),
                    ("graph_h2d_cpu_seconds_sampled","graph_submission_samples",
                     "mean_graph_h2d_cpu_seconds","seconds"),
                    ("graph_replay_cpu_seconds_sampled","graph_submission_samples",
                     "mean_graph_replay_cpu_seconds","seconds"),
                    ("graph_d2h_cpu_seconds_sampled","graph_submission_samples",
                     "mean_graph_d2h_cpu_seconds","seconds"),
                    ("graph_event_record_cpu_seconds_sampled","graph_submission_samples",
                     "mean_graph_event_record_cpu_seconds","seconds"),
                    ("reply_send_wall_seconds","reply_messages","mean_reply_send_seconds","seconds"),
                    ("reply_queue_wait_wall_seconds","reply_messages","mean_reply_queue_wait_seconds","seconds"),
                    ("request_queue_wait_wall_seconds","async_request_samples","mean_request_queue_wait_seconds","seconds"),
                    ("device_completion_wall_seconds","device_completion_count","mean_device_completion_seconds","seconds"),
                    ("dispatch_capacity_wait_wall_seconds","dispatch_capacity_wait_count","mean_dispatch_capacity_wait_seconds","seconds"),
                    ("batch_assembly_wall_seconds","batch_assembly_count","mean_batch_assembly_seconds","seconds"),
                    ("preparation_start_wait_wall_seconds","preparation_start_wait_count","mean_preparation_start_wait_seconds","seconds"),
                    ("device_submission_queue_wall_seconds","device_submission_queue_count","mean_device_submission_queue_seconds","seconds"),
                    ("device_lease_wait_wall_seconds","device_lease_wait_count","mean_device_lease_wait_seconds","seconds"),
                    ("device_launch_wall_seconds","device_launch_count","mean_device_launch_seconds","seconds"),
                    ("device_lease_release_wall_seconds","device_lease_release_count","mean_device_lease_release_seconds","seconds"),
                    ("completion_queue_wait_wall_seconds","completion_queue_wait_count","mean_completion_queue_wait_seconds","seconds"),
                    ("async_reply_ready_wall_seconds","async_reply_samples","mean_async_reply_ready_seconds","seconds"),
                    ("async_replies_over_100ms","async_reply_samples","async_reply_over_100ms_fraction","ratio"),
                    ("async_replies_over_1s","async_reply_samples","async_reply_over_1s_fraction","ratio"),
                    ("control_dispatch_wall_seconds","control_dispatch_calls","mean_control_dispatch_seconds","seconds"),
                    ("policy_fence_wait_wall_seconds","policy_fence_wait_count","mean_policy_fence_wait_seconds","seconds"),
                    ("reply_messages","reply_wire_frames","mean_replies_per_wire_frame","scalar"),
                ):
                    n,d=inference.get(numerator),inference.get(denominator)
                    if (type(n) in (int,float) and type(d) in (int,float)
                            and math.isfinite(n) and math.isfinite(d) and n>=0 and d>0):
                        value=measured_metric(n/d,unit)
                        if value is not None:
                            metrics[prefix+"_"+name]=value
                compact_bytes=inference.get("compact_observation_bytes")
                dense_bytes=inference.get("compact_observation_dense_bytes")
                if (type(compact_bytes) is int and type(dense_bytes) is int
                        and 0<=compact_bytes<=dense_bytes and dense_bytes>0):
                    metrics[prefix+"_compact_observation_saved_fraction"]={
                        "value":1-compact_bytes/dense_bytes,"unit":"ratio"}
                replay,capture,eager=(inference.get(key) for key in
                    ("graph_replays","graph_captures","graph_eager"))
                if (all(type(x) is int and x>=0 for x in (replay,capture,eager))
                        and replay+capture+eager>0):
                    metrics[prefix+"_graph_replay_fraction"]={
                        "value":replay/(replay+capture+eager),"unit":"ratio"}
        process_file=self.root/"memory-live.json"
        try:
            if process_file.is_file() and not process_file.is_symlink() and process_file.stat().st_size<=32768:
                data=json.loads(process_file.read_text())
                if (data.get("schema_version")==1 and data.get("job_id")==self.job_id
                        and 0<=current-data["sampled_monotonic"]<=90):
                    attributed=0.0
                    for role,row in data["roles"].items():
                        if role not in ("supervisor","learner","inference","collector","unity_player",
                                        "supervisor_child","learner_child","inference_child","collector_child"):
                            continue
                        for source,unit in (
                            ("processes","count"),("threads","count"),("thread_sample_processes","count"),
                            ("cpu_sample_processes","count"),("switch_sample_processes","count"),
                            ("cpu_cores","scalar"),("user_cores","scalar"),("system_cores","scalar"),
                            ("voluntary_switches_per_second","rate"),("involuntary_switches_per_second","rate"),
                            ("rss_bytes","bytes"),("pss_bytes","bytes"),("pss_processes","count"),
                        ):
                            value=row.get(source)
                            if type(value) in (float,int) and math.isfinite(value) and 0<=value<=1e12:
                                metrics["process_"+role+"_"+source]={"value":value,"unit":unit}
                        attributed+=row.get("cpu_cores",0.0)
                    if data.get("sample_seconds"):
                        metrics["process_attributed_cpu_cores"]={"value":attributed,"unit":"scalar"}
                        metrics["process_sample_seconds"]={"value":data["sample_seconds"],"unit":"seconds"}
                    for name,row in data.get("stage_profiles",{}).items():
                        value=row["per_second"]
                        coverage=row["processes"]
                        if (type(value) in (int,float) and math.isfinite(value) and 0<=value<=1e12
                                and type(coverage) is int and coverage>0):
                            # Unity legacy *_seconds values are elapsed
                            # wall time; *_main_thread_cpu_seconds values
                            # advance only while the main thread executes.
                            # Nested wall timings are not CPU attribution.
                            metrics["runtime_"+name+"_per_second"]={"value":value,"unit":"rate"}
                            metrics["runtime_"+name+"_processes"]={"value":coverage,"unit":"count"}
        except (OSError,ValueError,TypeError,KeyError,AttributeError):
            pass
        route=self.root/"inference-route"
        if route.is_file():
            try:
                count=int(route.read_text(encoding="ascii"))
                if 0<=count<=8:
                    metrics["overflow_inference_collectors"]={"value":count,"unit":"count"}
            except (OSError,ValueError):
                pass
        episode_counts={}
        local_arena_counts={}
        for index in range(8):
            filename=self.root/f"collector-{index}-throughput.json"
            try:
                if (filename.is_symlink() or not filename.is_file() or
                        filename.stat().st_size>262144 or time.time()-filename.stat().st_mtime>30):
                    continue
                collector=json.loads(filename.read_text(encoding="utf-8"))
                episodes=collector.get("completed_agent_episodes_total")
                steps=collector.get("completed_episode_steps_total")
                actor_id=collector.get("actor_id")
                if (type(episodes) is int and 0<=episodes<=10**12
                        and type(steps) is int and 0<=steps<=10**12
                        and type(actor_id) in (str,int)):
                    episode_counts[str(actor_id)]=(episodes,steps)
                arenas=collector.get("active_arenas")
                if type(arenas) is int and 0<arenas<=1024:
                    local_arena_counts[index]=arenas
                profile=collector.get("rollout_profile",{})
                if not isinstance(profile,dict):
                    continue
                for source,unit in (
                    ("env_count","count"),("local_env_count","count"),("completed_unity_steps_total","count"),
                    ("arenas_per_process","count"),("active_arenas","count"),
                    ("accepted_steps_total","count"),
                    ("learner_consumed_steps_total","count"),("upload_pending_batches","count"),
                    ("upload_inflight_requests","count"),
                    ("raw_upload_requests_total","count"),("compressed_upload_requests_total","count"),
                    ("upload_serialized_bytes_total","count"),("upload_wire_bytes_total","count"),
                    ("local_shared_upload_requests_total","count"),("local_shared_upload_bytes_total","bytes"),
                    ("local_scatter_upload_requests_total","count"),("local_mailbox_upload_requests_total","count"),
                    ("local_numeric_upload_requests_total","count"),
                    ("local_segmented_group_upload_requests_total","count"),
                    ("local_slab_upload_requests_total","count"),
                    ("collector_storage_pool_slots","count"),("collector_storage_pool_reuses_total","count"),
                    ("collector_storage_spills_total","count"),("collector_storage_quarantined_slots","count"),
                    ("collector_observation_retained_rows_total","count"),
                    ("collector_observation_segmented_rows_total","count"),
                    ("collector_observation_consolidated_rows_total","count"),
                    ("collector_observation_segmented_bytes_total","bytes"),
                    ("upload_deferred_batches","count"),("upload_deferred_batches_total","count"),
                    ("upload_blocked_workers","count"),
                ):
                    value=collector.get(source)
                    if type(value) is int and 0<=value<=1e12:
                        metrics[f"collector_{index}_{source}"]={"value":value,"unit":unit}
                for source,unit in (
                    ("experience_pool_headroom_bytes","bytes"),("experience_pool_reserve_bytes","bytes"),
                    ("experience_pool_blocked_workers","count"),("experience_pool_blocked_worker_seconds_total","seconds"),
                ):
                    value=collector.get(source)
                    if type(value) in (int,float) and math.isfinite(value) and 0<=value<=1e12:
                        metrics[f"collector_{index}_{source}"]={"value":value,"unit":unit}
                blocked_seconds=collector.get("upload_blocked_worker_seconds_total")
                if type(blocked_seconds) in (int,float) and 0<=blocked_seconds<=1e12:
                    metrics[f"collector_{index}_upload_blocked_worker_seconds_total"]={
                        "value":blocked_seconds,"unit":"seconds"}
                for source,unit in (
                    ("window_seconds","seconds"),("inference_batches_count","count"),
                    ("inference_agents_total","count"),("inference_batch_max_agents","count"),
                    ("policy_inference_seconds","seconds"),("policy_forward_seconds","seconds"),
                    ("policy_inference_prepare_seconds","seconds"),
                    ("policy_inference_async_latency_seconds","seconds"),
                    ("policy_inference_async_latency_count","count"),
                    ("action_prepare_dispatch_worker_seconds","seconds"),
                    ("action_prepare_dispatch_worker_count","count"),
                    ("upload_only_collector_wait_seconds","seconds"),
                    ("sampled_upload_blocked_ready_worker_wait_seconds","seconds"),
                    ("sampled_inference_pending_worker_wait_seconds","seconds"),
                    ("unity_wait_first_seconds","seconds"),("trajectory_processing_seconds","seconds"),
                    ("upload_queue_wait_seconds","seconds"),("upload_http_seconds","seconds"),
                    ("actor_threads","count"),
                ):
                    value=profile.get(source)
                    if type(value) in (int,float) and 0<=value<=1e12 and (unit!="count" or type(value) is int):
                        metrics[f"collector_{index}_profile_{source}"]={"value":value,"unit":unit}
                duration=profile.get("policy_inference_async_latency_seconds")
                count=profile.get("policy_inference_async_latency_count")
                if (type(duration) in (int,float) and math.isfinite(duration)
                        and duration>=0 and type(count) is int and count>0):
                    metrics[f"collector_{index}_profile_mean_inference_wave_seconds"]={
                        "value":duration/count,"unit":"seconds"}
            except (OSError,ValueError,TypeError,AttributeError):
                continue
        # Only publish a job-wide episode mean when every registered actor
        # is represented. A local subset must not masquerade as remote data.
        if local_arena_counts:
            metrics["local_reported_active_arenas"]={"value":sum(local_arena_counts.values()),"unit":"count"}
        if registered_actor_ids and set(episode_counts)==registered_actor_ids:
            episodes=sum(row[0] for row in episode_counts.values())
            steps=sum(row[1] for row in episode_counts.values())
            if episodes:
                metrics["mean_episode_steps"]={"value":steps/episodes,"unit":"scalar"}
        metrics["elapsed_training_seconds"]={"value":elapsed,"unit":"seconds"}
        metrics["training_steps"]={"value":self.steps,"unit":"count"}
        metrics["training_steps_this_job"]={"value":max(0,self.steps-self.initial_step),"unit":"count"}
        if self.evaluation_started_at is not None:
            metrics["evaluation_elapsed_seconds"]={
                "value":max(0,current-self.evaluation_started_at),"unit":"seconds",
            }
        if speed is not None and math.isfinite(speed) and 0<=speed<=1e12:
            metrics["environment_steps_per_second"]={"value":speed,"unit":"rate"}
        report={
            "schema_version":1,"source":"hub-metrics-v1",
            "experiment_id":self.job_id,"segment_id":"training",
            "source_modified_at":datetime.now(timezone.utc)
                .isoformat(timespec="milliseconds").replace("+00:00","Z"),
            "steps_completed":self.steps,"metrics":metrics,
        }
        raw=json.dumps(report,separators=(",",":"),allow_nan=False)
        if len(raw.encode('utf-8'))+1>MAX_METRIC_BYTES:
            raise ValueError("Bees progress report exceeded the metric limit.")
        temp=self.root/("progress."+uuid.uuid4().hex+".tmp")
        try:
            temp.write_text(raw+"\n",encoding="utf-8")
            os.replace(temp,self.root/"progress.json")
        finally:
            temp.unlink(missing_ok=True)

def record_model(root: Path, job: dict):
    job_id = job["job_id"]
    run_root = root / "results" / job["lineage_root_id"]
    # The final canonical export is copied by ML-Agents from the saved
    # versioned checkpoint. A recent diagnostic ONNX may not match it.
    behavior_root = run_root / "BeesRL1v1"
    checkpoint = behavior_root / "checkpoint.pt"
    model = run_root / "BeesRL1v1.onnx"
    if model.is_symlink() or checkpoint.is_symlink() or (
            not model.is_file() or not checkpoint.is_file()
            or model.stat().st_size < 1 or checkpoint.stat().st_size < 1):
        raise RuntimeError("Bees completed model or optimizer checkpoint is missing or redirected.")
    checkpoint_sha = sha256_file(checkpoint)
    model_sha = sha256_file(model)
    exports = []
    for candidate in behavior_root.glob("BeesRL1v1-*.pt"):
        suffix = candidate.stem.removeprefix("BeesRL1v1-")
        if suffix.isdecimal() and candidate.is_file() and not candidate.is_symlink():
            exports.append((int(suffix), candidate))
    if not exports:
        raise RuntimeError("No versioned Bees checkpoint accompanies the final model.")
    saved_step, latest = max(exports, key=lambda item: item[0])
    paired = latest.with_suffix(".onnx")
    if paired.is_symlink() or not paired.is_file() or sha256_file(paired) != model_sha:
        raise RuntimeError("Final Bees ONNX does not match the latest saved checkpoint.")
    # The native saver writes one optimizer archive and links or copies
    # that exact file to checkpoint.pt. Do not seal mismatched generations.
    if not os.path.samefile(checkpoint, latest) and sha256_file(latest) != checkpoint_sha:
        raise RuntimeError("Final Bees optimizer does not match the latest saved checkpoint.")
    proof = latest.with_suffix(".pair.json")
    if proof.exists():
        if proof.is_symlink() or not proof.is_file() or proof.stat().st_size > 4096:
            raise RuntimeError("Invalid final Bees checkpoint pair record.")
        identity = json.loads(proof.read_text(encoding="utf-8"))
        if identity != {"schema_version": 1, "step": saved_step,
                        "checkpoint_sha256": checkpoint_sha, "model_sha256": model_sha}:
            raise RuntimeError("Final Bees checkpoint pair differs from its committed identity.")
    if job["continuation_of_job_id"] is not None:
        parent_receipt = json.loads((root.parent / job["continuation_of_job_id"] /
                                    "model.json").read_text(encoding="utf-8"))
        if (checkpoint_sha == job["expected_parent_checkpoint_sha256"] or
                type(parent_receipt.get("steps_completed")) is not int or
                saved_step <= parent_receipt["steps_completed"]):
            raise RuntimeError(
                "Resumed Bees optimizer checkpoint did not advance beyond its parent."
            )
    receipt = {
        "schema_version": 1 if job["schema_version"] == 1 else 2,
        "job_id": job_id,
        **({"lineage_root_id": job["lineage_root_id"],
            "continuation_of_job_id": job["continuation_of_job_id"]}
           if job["schema_version"] >= 2 else {}),
        "model": str(model), "sha256": model_sha,
        "checkpoint": str(checkpoint), "checkpoint_sha256": checkpoint_sha,
        "steps_completed": saved_step,
        "completed_at": datetime.now(timezone.utc).isoformat(),
    }
    # Publish a complete receipt or none at all. Recovery must never mistake
    # an interrupted JSON write for an immutable sealed checkpoint.
    temporary = root / (".model-" + uuid.uuid4().hex + ".tmp")
    try:
        with temporary.open("x", encoding="utf-8") as handle:
            json.dump(receipt, handle, sort_keys=True)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.link(temporary, root / "model.json")
    finally:
        temporary.unlink(missing_ok=True)
    return receipt



def publish_policy_candidate(root: Path, job: dict) -> Path:
    """Export a portable, immutable ONNX candidate without promoting it.

    A native Hub training run owns its checkpoint and its candidate artifact.
    Importing this package into a live Unity deployment remains a separate,
    explicitly approved compatibility and release operation.
    """
    receipt_path = root / "model.json"
    if receipt_path.is_symlink() or not receipt_path.is_file() or (
        receipt_path.stat().st_size > 4096
    ):
        raise ValueError("Cannot publish Bees candidate without its verified model receipt.")
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    if not isinstance(receipt, dict) or (
        receipt.get("job_id") != job["job_id"] or
        receipt.get("lineage_root_id", receipt.get("job_id")) != job["lineage_root_id"]
    ):
        raise ValueError("Bees candidate model receipt does not belong to this job.")
    digest = receipt.get("sha256")
    checkpoint_digest = receipt.get("checkpoint_sha256")
    if any(not isinstance(value, str) or len(value) != 64 or
           any(char not in "0123456789abcdef" for char in value)
           for value in (digest, checkpoint_digest)):
        raise ValueError("Bees model or optimizer receipt has an invalid digest.")
    source = Path(str(receipt.get("model", "")))
    results = root / "results" / job["lineage_root_id"]
    if not source.is_absolute() or not source.is_relative_to(results) or (
        source.resolve() != source
    ):
        raise ValueError("Bees candidate source escapes the immutable job results.")
    require_file(source, digest)

    evaluation = None
    evaluation_source = root / "evaluations" / "summary.json"
    requires_final = job["evaluation_profile"] != "off" and (
        job.get("evaluation_schedule") is None or job["evaluation_schedule"]["include_final"]
    )
    if requires_final:
        if evaluation_source.is_symlink() or not evaluation_source.is_file() or (
            evaluation_source.stat().st_size > 524288
        ):
            raise ValueError("Evaluated Bees candidate requires its completed evaluation receipt.")
        summary = json.loads(evaluation_source.read_text(encoding="utf-8"))
        from bees_curriculum_opponents import effective_evaluation_job
        evaluated_step = summary.get("steps_completed") if isinstance(summary, dict) else None
        if type(evaluated_step) is not int or not 0 <= evaluated_step <= receipt["steps_completed"]:
            raise ValueError("Evaluation step is outside the candidate checkpoint history.")
        evaluated_job = effective_evaluation_job(job, evaluation_source.parent, evaluated_step, digest)
        if not isinstance(summary, dict) or (
            summary.get("schema_version") != 1 or
            summary.get("job_id") != job["job_id"] or
            summary.get("profile") != job["evaluation_profile"] or
            summary.get("model_sha256") != digest or
            summary.get("case_count") != len(evaluation_cases(evaluated_job))
        ):
            raise ValueError("Bees candidate evaluation is not for this model and suite.")
        evaluation = {
            "file": "evaluation-summary.json",
            "sha256": sha256_file(evaluation_source),
            "profile": job["evaluation_profile"],
            "case_count": summary["case_count"],
        }
    elif evaluation_source.exists() or evaluation_source.is_symlink():
        raise ValueError("Unevaluated Bees candidate unexpectedly contains evaluation results.")

    destination = root / "policy-candidate"
    if destination.exists() or destination.is_symlink():
        raise ValueError("Bees candidate export already exists; refusing to replace it.")
    temporary = root / ("policy-candidate-" + uuid.uuid4().hex + ".tmp")
    temporary.mkdir(mode=0o700)
    try:
        candidate_model = temporary / "model.onnx"
        with source.open("rb") as reader, candidate_model.open("xb") as writer:
            os.chmod(candidate_model, 0o600)
            shutil.copyfileobj(reader, writer, 1 << 20)
            writer.flush()
            os.fsync(writer.fileno())
        if sha256_file(candidate_model) != digest:
            raise ValueError("Bees candidate model bytes changed while exporting.")
        if evaluation is not None:
            candidate_evaluation = temporary / evaluation["file"]
            with evaluation_source.open("rb") as reader, candidate_evaluation.open("xb") as writer:
                os.chmod(candidate_evaluation, 0o600)
                shutil.copyfileobj(reader, writer, 1 << 20)
                writer.flush()
                os.fsync(writer.fileno())
            if sha256_file(candidate_evaluation) != evaluation["sha256"]:
                raise ValueError("Bees candidate evaluation changed while exporting.")
        from bees_native_policy_candidate import policy_contract
        compatibility, signature = policy_contract(json.loads(
            Path(job["trainer_source"]).with_name("continual_learning_config.json")
            .read_text(encoding="utf-8")))
        effective_trainer = temporary / "trainer.yaml"
        shutil.copyfile(root / "trainer.yaml", effective_trainer)
        os.chmod(effective_trainer, 0o600)
        manifest = {
            "schema_version": 2,
            "training_step": receipt["steps_completed"],
            "policy_compatibility": compatibility,
            "policy_signature": signature,
            "training_config_file": "trainer.yaml",
            "training_config_sha256": sha256_file(effective_trainer),
            "kind": "bees-unity-onnx-candidate",
            "deployment_status": "not-promoted",
            "job_id": job["job_id"],
            "lineage_root_id": job["lineage_root_id"],
            "continuation_of_job_id": job["continuation_of_job_id"],
            "model_file": "model.onnx",
            "model_sha256": digest,
            "model_size_bytes": candidate_model.stat().st_size,
            "optimizer_checkpoint_sha256": checkpoint_digest,
            "unity_worker_sha256": job["game_sha256"],
            **({"unity_worker_payload_sha256": job["game_payload_sha256"]}
               if "game_payload_sha256" in job else {}),
            **({"wan_release_sha256": job["wan_release_sha256"]}
               if job["schema_version"] == 3 else {}),
            "trainer_sha256": job["trainer_sha256"],
            "runtime_version": job["runtime_version"],
            "seed": job["seed"],
            "hyperparameters": job["hyperparameters"],
            "environment_args": job["environment_args"],
            "evaluation": evaluation,
        }
        with (temporary / "manifest.json").open("x", encoding="utf-8") as writer:
            os.chmod(temporary / "manifest.json", 0o600)
            json.dump(manifest, writer, sort_keys=True, indent=2)
            writer.write("\n")
            writer.flush()
            os.fsync(writer.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)
    return destination


# Versioned, independently scored scenarios. The benchmark runner owns
# match/timeout accounting; these are observations, not training rewards or
# an authorization to promote a policy. This is deliberately not described
# as exhaustive map or ship coverage.
SCRIPTED_CASES = (
    ("small_1v1_pursuit", 1, 32, "pursuit"),
    ("medium_2v2_strafe", 2, 64, "strafe"),
    ("large_4v4_pursuit", 4, 96, "pursuit"),
    ("wide_6v6_strafe", 6, 128, "strafe"),
)

# Explicit cross-product of all supported sizes in this versioned evaluation
# suite. Numerical map sizes form a continuum; these four sizes are strata,
# not a claim to exhaust every possible map or randomized spawn seed.
COVERAGE_V2_COUNTS = (1, 2, 3, 4, 5, 6)
COVERAGE_V2_MAP_SIZES = (32, 64, 128, 256)
COVERAGE_V2_OPPONENTS = ("pursuit", "strafe")
COVERAGE_V2_CASES = tuple(
    (f"p{players}_map{size}_{opponent}", players, size, opponent)
    for players in COVERAGE_V2_COUNTS
    for size in COVERAGE_V2_MAP_SIZES
    for opponent in COVERAGE_V2_OPPONENTS
)

def evaluation_cases(job: dict) -> tuple:
    profile = job["evaluation_profile"]
    if profile == "design-v1":
        return tuple((f"design_{i+1}", None, None, opponent if isinstance(opponent, str)
                      else "frozen:" + opponent["model_sha256"])
                     for i, opponent in enumerate(job["evaluation_definition"]["opponents"]))
    if profile == "scripted-maps-v1":
        return SCRIPTED_CASES
    if profile == "scripted-coverage-v2":
        return COVERAGE_V2_CASES
    raise ValueError("Unsupported Bees scripted evaluation profile.")


# Match groups are fixed by the suite, not by the number of leased CPUs.
# This preserves the evaluated scenario streams when the scheduler changes
# the number of concurrent processes between checkpoints.
MATCH_SHARDS_PER_CASE = 16


def evaluation_match_count(job: dict) -> int:
    return job["evaluation_matches"] * (2 if job.get("evaluation_definition", {}).get("faction_balanced") is True else 1)


def benchmark_partition(job: dict, index: int, shard=None):
    matches = job["evaluation_matches"]
    multiplier = evaluation_match_count(job) // matches
    if job.get("curriculum_evaluation_context"):
        index = job["curriculum_evaluation_context"]["opponents"][index]["completed_stage"]
    seed = (job.get("evaluation_seed", job["seed"]) + 131071 + index * 65537) % (2**31)
    if shard is None:
        return matches * multiplier, seed
    count = min(MATCH_SHARDS_PER_CASE, matches)
    if type(shard) is not int or not 0 <= shard < count:
        raise ValueError("Invalid benchmark match group.")
    return multiplier * (matches // count + int(shard < matches % count)), (seed + shard * 104729) % (2**31)


def evaluation_environment(job: dict, opponent: str) -> list:
    if opponent.startswith("frozen:"):
        args = job.get("evaluation_opponent_environments", {}).get(opponent[7:])
        if args is not None:
            return args
    return job["evaluation_definition"]["environment_args"]


def benchmark_recipe(root: Path, job: dict, case: tuple, index: int, shard=None) -> Path:
    label,players,map_size,_ = case
    matches, seed = benchmark_partition(job, index, shard)
    recipe = {
        "schema_version":1,"id":"bees-native-"+label.replace("_","-"),
        "revision":1,"behavior_name":"BeesRL1v1",
        "matches":matches,
        "seed":seed,
        "max_environment_steps_per_match":200000,
        "env_args":[
            "--rl-matchup-mode=sampled",
            f"--rl-ships-per-side={players}",
            f"--rl-map-size={map_size}",
            ("--rl-bee-ship-types=Wasp,Hornet" if players==2 and map_size>=64
             else "--rl-bee-ship-types=Wasp"),
            ("--rl-human-ship-types=Gunship,Frigate" if players==2 and map_size>=64
             else "--rl-human-ship-types=Gunship"),
            "--rl-episode-timeout=60",
            "--rl-health-ratio=0.5",
        ],
    }
    if job["evaluation_profile"] == "design-v1":
        recipe["env_args"] = evaluation_environment(job, case[3])
        if job["evaluation_definition"].get("faction_balanced") is True:
            recipe["faction_balanced"] = True
    file = root / ("recipe-"+label+("" if shard is None else f"-group-{shard}")+".json")
    with file.open("x",encoding="utf-8") as handle:
        json.dump(recipe,handle,sort_keys=True)
        handle.write("\n")
    return file

def benchmark_build_id(job: dict) -> str:
    # Older receipts used only the executable hash. New jobs identify the
    # complete, verified staged player, including Unity data and assemblies.
    return (job["game_payload_sha256"] if job.get("game_identity_version") == GAME_IDENTITY_VERSION
            else job["game_sha256"])


def evaluation_opponent(job: dict, opponent: str) -> str:
    if opponent.startswith("frozen:"):
        sha = opponent[7:]
        if job.get("curriculum_evaluation_context"):
            row = next(row for row in job["curriculum_evaluation_context"]["opponents"]
                       if row["model_sha256"] == sha)
            return str(require_file(Path(job["output_root"]) / "curriculum-opponents" /
                                    f"stage-{row['completed_stage']:03d}" / "model.onnx", sha))
        return str(require_file(Path(job["output_root"]) / "evaluation-opponents" / (sha + ".onnx"), sha))
    return "scripted:" + opponent


def collect_benchmark(evaluation_root: Path, report_file: Path, job: dict,
                      label: str, opponent: str, model_sha256: str, shard=None) -> dict:
    if report_file.is_symlink() or not report_file.is_file() or (
        report_file.parent != evaluation_root or
        report_file.resolve() != report_file or report_file.stat().st_size > 4194304
    ):
        raise RuntimeError("Benchmark output path is missing or redirected.")
    report=json.loads(report_file.read_text(encoding="utf-8"))
    source=report.get("benchmark",{})
    summary=report.get("metrics",{})
    index=next((i for i, case in enumerate(evaluation_cases(job))
                if case[0]==label and case[3]==opponent), None)
    expected_matches, expected_seed = benchmark_partition(job, index, shard) if index is not None else (None, None)
    if(index is None or report.get("schema_version")!=1 or
       report.get("candidate_sha256")!=model_sha256 or
       report.get("environment_executable_sha256")!=job["game_sha256"] or
       (job.get("game_identity_version") == GAME_IDENTITY_VERSION and
        report.get("build_id") != benchmark_build_id(job)) or
       report.get("opponent_path")!=evaluation_opponent(job, opponent) or
       report.get("evaluation_code_sha256")!=job["evaluator_core_sha256"] or
       (report.get("opponent_sha256") != opponent[7:] if opponent.startswith("frozen:") else
        report.get("opponent_script_sha256")!=job["opponent_script_sha256"]) or
       (job["evaluation_profile"] == "design-v1" and
        source.get("env_args") != evaluation_environment(job, opponent)) or
       source.get("id")!="bees-native-"+label.replace("_","-") or
       source.get("seed")!=expected_seed or source.get("matches")!=expected_matches or
       summary.get("matches")!=expected_matches):
        raise RuntimeError("Independent benchmark result does not match its frozen scenario.")
    results = {}
    for name in ("matches","wins","losses","draws","timeouts"):
        value=summary.get(name)
        if(type(value) is not int or value<0 or value>expected_matches):
            raise RuntimeError("Invalid benchmark match count: "+name)
        results[name]=value
    if(results["wins"]+results["losses"]+results["draws"]!=results["matches"] or
       results["timeouts"]>results["draws"]):
        raise RuntimeError("Benchmark outcome accounting is inconsistent.")
    balanced = job.get("evaluation_definition", {}).get("faction_balanced") is True
    if balanced:
        factions = report.get("faction_outcomes")
        if (source.get("faction_balanced") is not True or not isinstance(factions, dict)
                or set(factions) != {"bee", "human"}):
            raise RuntimeError("Missing balanced faction evaluation evidence.")
        for item in factions.values():
            if (not isinstance(item, dict) or set(item) != set(results)
                    or item["matches"] != expected_matches // 2
                    or any(type(v) is not int or not 0 <= v <= item["matches"] for v in item.values())
                    or item["wins"] + item["losses"] + item["draws"] != item["matches"]
                    or item["timeouts"] > item["draws"]):
                raise RuntimeError("Invalid faction-specific benchmark outcomes.")
        if any(sum(item[key] for item in factions.values()) != results[key] for key in results):
            raise RuntimeError("Faction-specific outcomes differ from benchmark totals.")
    return {
        "case":label,"opponent":opponent,
        "report_file":report_file.name,"report_sha256":sha256_file(report_file),
        **results,
        **({"faction_outcomes": factions} if balanced else {}),
    }

def leased_vram_ratio(pcis):
    # Read physical-device counters rather than opening a HIP context in
    # the supervisor. Each PCI ID has already been verified against the lease.
    ratios = []
    for pci in pcis:
        device = Path("/sys/bus/pci/devices") / pci
        try:
            total = int((device / "mem_info_vram_total").read_text())
            used = int((device / "mem_info_vram_used").read_text())
        except (OSError, ValueError):
            return None
        if total <= 0 or not 0 <= used <= total:
            return None
        ratios.append(used / total)
    return max(ratios, default=0.0)



def _append_console(path, data):
    """Bound each job-local console log without suppressing live Docker output."""
    try:
        with path.open("ab") as handle:
            if handle.tell()+len(data)>16*1024**2:
                handle.seek(0)
                handle.truncate()
            handle.write(data)
    except OSError:
        pass


def _launch_logged(path, command, **kwargs):
    process=subprocess.Popen(command,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,**kwargs)

    def drain():
        with process.stdout as stream:
            while True:
                data=stream.readline(65536)
                if not data:
                    break
                _append_console(path,data)
                try:
                    sys.stdout.buffer.write(data)
                    sys.stdout.buffer.flush()
                except (AttributeError,OSError):
                    pass
    threading.Thread(target=drain,name="bees-console-"+path.stem,daemon=True).start()
    return process

# Compiler outputs are a disposable performance cache, never checkpoint
# state. Keep one compatible cache per artifact root, not one per job.
_TRITON_CACHE_LIMIT = 512 * 1024**2

def _triton_cache_bytes(directory):
    return sum((Path(base)/name).lstat().st_size
               for base, _, files in os.walk(directory) for name in files)


class _TritonCacheLease:
    def __init__(self, directory, fd):
        self.name = str(directory)
        self.fd = fd

    def cleanup(self):
        try:
            directory = Path(self.name)
            if _triton_cache_bytes(directory) > _TRITON_CACHE_LIMIT:
                shutil.rmtree(directory)
        except OSError as exc:
            print("[Bees GPU cache] Optional cache cleanup unavailable: "+str(exc), flush=True)
        finally:
            os.close(self.fd)


def _native_triton_cache(parent, job, flags):
    # Exclusive nonblocking ownership makes pruning safe. A second job or
    # an unavailable cache always receives the original disposable directory.
    fd = None
    try:
        import fcntl
        import stat
        import importlib.metadata
        versions = {}
        for package in ("torch", "triton", "pytorch-triton-rocm", "pytorch-triton"):
            try:
                versions[package] = importlib.metadata.version(package)
            except importlib.metadata.PackageNotFoundError:
                pass
        if "torch" not in versions or len(versions)<2:
            raise ValueError("Compiler identity unavailable.")
        key = hashlib.sha256(json.dumps([
            job["runtime_version"], sys.version, versions, flags,
        ], sort_keys=True).encode("utf-8")).hexdigest()
        shared = parent/".bees-triton-cache"
        shared.mkdir(mode=0o700, exist_ok=True)
        def private_directory(directory):
            info = directory.lstat()
            return (stat.S_ISDIR(info.st_mode) and info.st_uid==os.getuid()
                    and not info.st_mode & 0o077)
        if not private_directory(shared):
            raise ValueError("Compiler cache directory is not private.")
        fd = os.open(shared/"lease", os.O_RDWR|os.O_CREAT|os.O_NOFOLLOW, 0o600)
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid()
                or info.st_mode & 0o077 or info.st_nlink!=1):
            raise ValueError("Compiler cache lease is not private.")
        fcntl.flock(fd,fcntl.LOCK_EX|fcntl.LOCK_NB)
        directory = shared/key
        for entry in shared.iterdir():
            if entry.name=="lease":
                continue
            if (len(entry.name)!=64 or any(ch not in "0123456789abcdef" for ch in entry.name)
                    or not private_directory(entry)):
                raise ValueError("Unrecognized compiler cache entry.")
            if entry!=directory or _triton_cache_bytes(entry)>_TRITON_CACHE_LIMIT:
                shutil.rmtree(entry)
        directory.mkdir(mode=0o700,exist_ok=True)
        lease = _TritonCacheLease(directory,fd)
        fd = None
        return lease
    except (ImportError,OSError,ValueError,KeyError):
        return tempfile.TemporaryDirectory(prefix=".bees-triton-cache-",dir=parent)
    finally:
        if fd is not None:
            os.close(fd)


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--job",required=True)
    args=parser.parse_args()
    root=Path(args.job).absolute().parent
    job=inspect_job(Path(args.job).absolute())

    def log(*args, **kwargs):
        print(*args, **kwargs)
        sep=kwargs.get("sep"," ")
        end=kwargs.get("end","\n")
        _append_console(root/"supervisor-live.log",
                        (sep.join(map(str,args))+end).encode("utf-8",errors="replace"))

    if job["schema_version"] == 3:
        from bees_wan_transport import available_trajectory_codecs
        codecs = available_trajectory_codecs()
        if not {"zstd1", "lz4"}.issubset(codecs):
            message = (f"Managed WAN learner interpreter {sys.executable} lacks Zstandard or LZ4 "
                       f"(available: {','.join(codecs)}). Provision zstandard==0.23.0 and "
                       "lz4==4.3.3 in the actual approved learner runtime; for an existing "
                       "ROCm image use Training/experiment_hub_bees_wan_codecs.Dockerfile.")
            log("[Bees WAN preflight] " + message, flush=True)
            raise RuntimeError(message)
        log("[Bees WAN preflight] codecs="+",".join(codecs)+" interpreter="+sys.executable,
            flush=True)

    kernel_environment = native_gpu_kernel_environment(job["device"],os.environ)
    # Docker's HOME and scratch tmpfs are not executable. Triton loads its
    # compiled HIP helpers from TRITON_CACHE_DIR, so keep that cache on the
    # existing executable artifact bind (also used by staged Unity players).
    # A private sibling of the job directory keeps compiled objects out of
    # job exports and shares them across the probe, learner and inference.
    triton_cache = None
    if any(kernel_environment[key] == "1" for key in
           ("BEES_PACKED_ATTENTION_TRITON", "BEES_LEARNER_FUSED_LOSSES")):
        triton_cache = _native_triton_cache(root.parent, job, kernel_environment)
        kernel_environment["TRITON_CACHE_DIR"] = triton_cache.name
        log("[Bees GPU cache] "+("Reusable compiler cache" if isinstance(triton_cache,_TritonCacheLease)
                                else "Disposable compiler cache"),flush=True)
    # Native observation packing also loads a compiled shared object.
    # Use the same executable artifact filesystem as Triton, with a
    # separate private directory shared by the local worker processes.
    native_pack_build = (tempfile.TemporaryDirectory(
        prefix=".bees-native-pack-",dir=root.parent)
        if sys.platform.startswith("linux") else None)
    learner_gpu_env = {}
    collector_gpu_env = {}
    dual_learner_env = {}
    leased_pcis = []
    if job["device"]=="cuda":
        expected = job["expected_gpu_pci"]
        ids = expected if isinstance(expected, list) else [expected]
        leased_pcis = ids
        verifier = Path(job["training_script"]).with_name("experiment_hub_tinybrains_rocm_verify.py")
        def probe_gpu(pcis, selector=None, *, kernels=False):
            # Use a short-lived interpreter: the supervisor must not keep a
            # third HIP allocator alive on the two training devices.
            env = os.environ.copy()
            if selector:
                env.pop("CUDA_VISIBLE_DEVICES", None)
                env.update(selector)
            if kernels:
                env.update(kernel_environment)
            output = subprocess.check_output(
                [sys.executable, "-B", str(verifier),
                 *(["--bees-kernels"] if kernels else []), *pcis],
                env=env, text=True, timeout=300 if kernels else 90)
            result = json.loads(output.strip().splitlines()[-1])
            observed = result.get("runtime_pci_ordinals", [])
            if result.get("pci_addresses") != pcis or len(observed) != len(pcis) or set(observed) != set(pcis):
                raise RuntimeError("Bees process GPU visibility does not match its lease.")
            return observed
        observed = probe_gpu(ids, kernels="1" in kernel_environment.values())
        if len(ids) == 2:
            # The HIP enumeration can differ from Hub lease order. Select
            # exactly the observed ordinal for each separate child process.
            learner_gpu_env = {"HIP_VISIBLE_DEVICES": str(observed.index(ids[0]))}
            collector_gpu_env = {"HIP_VISIBLE_DEVICES": str(observed.index(ids[1]))}
            probe_gpu([ids[0]], learner_gpu_env)
            probe_gpu([ids[1]], collector_gpu_env)
            dual_learner_env = {"HIP_VISIBLE_DEVICES": ",".join(str(observed.index(pci)) for pci in ids)}
            if probe_gpu(ids, dual_learner_env) != ids:
                raise RuntimeError("Two-device learner GPU order does not match its lease.")
            log(f"[Bees GPU allocation] primary PPO={ids[0]}, primary inference={ids[1]}; both eligible for PPO",flush=True)
    resume=stage_parent_checkpoint(root,job)
    initial_step=0
    if resume:
        receipt=json.loads((root.parent/job["continuation_of_job_id"]/"model.json").read_text(encoding="utf-8"))
        initial_step=receipt.get("steps_completed")
        if type(initial_step) is not int or initial_step<0 or initial_step>=job["max_steps"]:
            raise ValueError("Continuation maximum steps must exceed its verified parent checkpoint.")
    trainer=freeze_trainer(job,root)
    from bees_curriculum_opponents import ENV as CURRICULUM_OPPONENT_ENV, enabled as auto_opponents_enabled, initialize as initialize_opponents, limits as opponent_limits
    curriculum_opponents = initialize_opponents(root, job, initial_step) if auto_opponents_enabled(job) else None
    collectors = job.get("local_collectors", 0)
    native_wan = job["schema_version"] == 3
    actor_pipeline = collectors > 0
    broker_enabled = native_wan or actor_pipeline
    port,port_lock=reserve_base_port(root,job["job_id"],1 if actor_pipeline else job["num_envs"])
    broker_port = job["wan_broker_port"] if native_wan else port + 2
    auth_owner = None
    key_file = job.get("wan_key_file")
    if actor_pipeline and not native_wan:
        # No enrolled WAN credentials are needed for a private local broker.
        # Keep its token outside the exported job artifact directory.
        auth_owner = tempfile.TemporaryDirectory(prefix=".bees-local-auth-", dir=root.parent)
        key_path = Path(auth_owner.name) / "token"
        with key_path.open("x", encoding="ascii") as handle:
            os.chmod(key_path, 0o600)
            handle.write(secrets.token_hex(32) + "\n")
        key_file = str(key_path)
    startup_actor_slots = job.get("wan_actor_slots", job.get("wan_actors", 0)) + collectors
    actor_slots = job.get("wan_actor_capacity", startup_actor_slots - collectors) + collectors
    training_script = (Path(job["training_script"]).with_name(
        "bees_elastic_wan_mlagents_learn.py"
    ) if broker_enabled else Path(job["training_script"]))
    if broker_enabled and not training_script.is_file():
        raise ValueError("Frozen Bees runtime lacks the elastic WAN learner.")
    environment_args = list(job["environment_args"])
    if "metric_logging_mask" in job:
        # This non-scenario flag travels with the learner RunOptions to all
        # collectors and survives Unity's curriculum-stage option rebuild.
        environment_args.append(METRIC_LOGGING_FLAG + str(job["metric_logging_mask"]))
    if "curriculum" in job:
        from bees_wan_transport import encode_curriculum_argument
        environment_args.append(encode_curriculum_argument(job["curriculum"], job["seed"], initial_step))
    if actor_pipeline:
        from bees_wan_transport import HYBRID_SELF_PLAY_FLAG
        with trainer.open(encoding="utf-8") as handle:
            behavior = yaml.safe_load(handle)["behaviors"]["BeesRL1v1"]
            self_play = behavior.get("self_play")
        if "curriculum" in job and (self_play is None or behavior["hyperparameters"].get("lambd")!=1
                or set(behavior["reward_signals"])!={"extrinsic"}
                or behavior["reward_signals"]["extrinsic"].get("gamma")!=1):
            raise ValueError("Curriculum experience allocation requires hybrid self-play and full-team returns (gamma=lambda=1).")
        if self_play is not None:
            if HYBRID_SELF_PLAY_FLAG in environment_args:
                raise ValueError("Hybrid self-play role configuration is owned by the native learner.")
            ratio = float(self_play["play_against_latest_model_ratio"])
            if not math.isfinite(ratio) or not 0 <= ratio <= 1:
                raise ValueError("Invalid self-play latest-opponent probability.")
            if ratio == 1 and job.get("curriculum_training_opponents"):
                raise ValueError("Automatic historical opponents require historical controller roles (base latest ratio below 1).")
            if ratio == 1 and any(stage.get("self_play", {}).get("latest_ratio", 1) < 1
                                  for stage in job.get("curriculum", {}).get("stages", [])):
                raise ValueError("Reserve historical controller roles for the curriculum with a base latest-opponent probability below 1.")
            environment_args.extend([HYBRID_SELF_PLAY_FLAG, str(ratio)])
    command=[
        sys.executable,"-B",str(training_script),str(trainer),
        "--env="+job["game_binary"],
        "--run-id="+job["lineage_root_id"],
        "--results-dir="+str(root/"results"),
        "--num-envs="+str(1 if actor_pipeline else job["num_envs"]),
        "--base-port="+str(port),
        "--seed="+str(job["seed"]),
        "--no-graphics","--resume" if resume else "--force",
        *(["--bees-batch-inference"] if job["batch_inference"] else []),
        # Heavy operator/heap profiling perturbs real optimizer throughput.
        # Sample fresh lineages by default, not every routine continuation.
        # Detailed lightweight PPO diagnostics remain enabled independently.
        *(["--bees-ppo-profile"] if job["device"]=="cuda" and
            os.environ.get("BEES_HUB_PPO_PROFILE", "0" if resume else "1")=="1" else []),
        *(["--bees-wan-actors",str(actor_slots),
            "--bees-wan-min-actors",str(collectors),
            "--bees-wan-broker-port",str(broker_port),
            "--bees-wan-auth-token-file",key_file] if broker_enabled else []),
        *(["--bees-wan-worker-stride",str(MAX_NATIVE_REMOTE_ENVS)] if native_wan else []),
        *(["--bees-zero-local","--bees-threaded",
            "--bees-max-policy-lag",str(job.get("max_policy_lag",0) or 2147483647)] if actor_pipeline else []),
        *(["--bees-cpu-inference"] if not actor_pipeline and
            job.get("inference_device")=="cpu" else []),
        *(["--env-args",*environment_args] if environment_args else []),
    ]
    child_env = os.environ.copy()
    if job["device"] == "cuda":
        # ROCm 10.2+ can inherit forced early profiler registration from
        # an initialized parent and silently lose every device event.
        # See pytorch/pytorch#182373. Keep the SDK's normal client
        # discovery; do this before the new interpreter imports Torch.
        child_env.pop("ROCPROFILER_REGISTER_LIBRARY", None)
        child_env.setdefault("ROCPROFILER_SET_ROCPROFILER_REGISTER_LIBRARY", "0")
    child_env["BEES_NATIVE_CHECKPOINT_STORAGE"] = "1"
    child_env.pop('BEES_WAN_TAILNET_BIND', None)
    if native_wan and job.get('wan_tailnet_host'):
        child_env['BEES_WAN_TAILNET_BIND'] = job['wan_tailnet_host']
    child_env.pop(CURRICULUM_OPPONENT_ENV, None)
    if curriculum_opponents is not None:
        child_env[CURRICULUM_OPPONENT_ENV] = json.dumps({
            "root": str(curriculum_opponents), "curriculum": job["curriculum"],
            "limits": opponent_limits(job), "initial_step": initial_step,
        })
    # A random abstract Unix address is private to this Linux job's
    # process namespace; authenticated local collectors pass sealed FDs.
    child_env.pop("BEES_LOCAL_UPLOAD_SOCKET",None)
    if actor_pipeline and sys.platform.startswith("linux") and hasattr(os,"memfd_create"):
        child_env["BEES_LOCAL_UPLOAD_SOCKET"] = "bees-upload-"+secrets.token_hex(24)
    profile_root=root/"runtime-stage-profiles"
    profile_root.mkdir(mode=0o700,exist_ok=True)
    child_env["BEES_RL_PROFILE_DIR"]=str(profile_root)
    child_env.update(kernel_environment)
    # Timing is instrumentation, not a kernel capability. Do not trigger
    # the kernel qualification path merely because diagnostics are enabled.
    child_env["BEES_LEARNER_PPO_DIAGNOSTICS"] = (
        os.environ.get("BEES_LEARNER_PPO_DIAGNOSTICS","1")
        if job["device"]=="cuda" else "0")
    if native_pack_build is not None:
        child_env["BEES_NATIVE_PACK_BUILD_DIR"]=native_pack_build.name
    log("[Bees native GPU execution] "+json.dumps(kernel_environment,sort_keys=True),flush=True)
    child_env.pop("BEES_ACTION_GROUP_ENTROPY", None)
    child_env.pop("BEES_HUB_HISTORICAL_MODELS", None)
    if job.get("historical_opponents"):
        child_env["BEES_HUB_HISTORICAL_MODELS"] = json.dumps([
            [str(root / "historical-opponents" / (o["model_sha256"] + ".onnx")), o["model_sha256"]]
            for o in job["historical_opponents"]
        ])
    with trainer.open(encoding="utf-8") as handle:
        fallback_beta = yaml.safe_load(handle)["behaviors"]["BeesRL1v1"]["hyperparameters"]["beta"]
    group_entropy = action_group_entropy_json(job, fallback_beta)
    if group_entropy is not None:
        child_env["BEES_ACTION_GROUP_ENTROPY"] = group_entropy
        log("[Bees native Hub] Action-group entropy coefficients: " +
              group_entropy, flush=True)
    if actor_pipeline:
        # Idle native numerical pools should block, not compete with Unity,
        # inference dispatch and trajectory preparation for the same CPU lease.
        child_env.setdefault("OMP_WAIT_POLICY", "PASSIVE")
        child_env.setdefault("KMP_BLOCKTIME", "0")
        child_env.setdefault("GOMP_SPINCOUNT", "0")
        # Leave the bulk of the leased CPU population available for Unity
        # and trajectory processing, rather than a host-sized BLAS pool.
        learner_threads=max(1,min(4,job["cpu_quota"]//4)) if job["device"]=="cuda" else max(1,job["cpu_quota"]//2)
        child_env.update({"OMP_NUM_THREADS":str(learner_threads),
                          "MKL_NUM_THREADS":str(learner_threads),
                          # NumPy work is already parallelized by the
                          # stage/ingress pools. Avoid nested BLAS teams in
                          # the GPU learner; retain CPU learner settings.
                          "OPENBLAS_NUM_THREADS":str(1 if job["device"]=="cuda" else learner_threads)})
        flag_index=command.index("--env-args") if "--env-args" in command else len(command)
        command[flag_index:flag_index]=["--bees-torch-threads",str(learner_threads)]
    if learner_gpu_env:
        child_env.pop('CUDA_VISIBLE_DEVICES', None)
        child_env.update(learner_gpu_env)
    # Start with dedicated devices. Adaptive two-device jobs may qualify
    # borrowing in either direction against sustainable learner throughput.
    dual_enabled = bool(dual_learner_env and actor_pipeline)
    overflow_enabled = (dual_enabled and bool(job.get("auto_envs"))
                        and job.get("inference_device")=="separate"
                        and sys.platform.startswith("linux"))
    gpu_lock = root/"learner-gpu"
    secondary_gpu_lock = root/"inference-gpu"
    secondary_share_path = root/"secondary-learner-share"
    for key in ("BEES_LEARNER_GPU_LOCK","BEES_SECONDARY_LEARNER_GPU_LOCK",
                "BEES_SECONDARY_LEARNER_SHARE","BEES_PRIMARY_INFERENCE_GPU_LOCK"):
        child_env.pop(key,None)
    if dual_enabled:
        secondary_share_path.write_text("0\n",encoding="ascii")
        if overflow_enabled:
            child_env.update(dual_learner_env)
            child_env["BEES_LEARNER_GPU_LOCK"]=str(gpu_lock)
            child_env["BEES_SECONDARY_LEARNER_GPU_LOCK"]=str(secondary_gpu_lock)
            child_env["BEES_SECONDARY_LEARNER_SHARE"]=str(secondary_share_path)
            log("[Bees GPU allocation] dedicated start; qualify PPO or inference borrowing",flush=True)
        else:
            log("[Bees GPU allocation] dedicated inference and PPO devices; no borrowing",flush=True)
    capacity_lock = root/"capacity-trial.lock"
    if native_wan:
        child_env["BEES_CAPACITY_TRIAL_LOCK"]=str(capacity_lock)
    from bees_hub_live_metrics import ROOT_ENV, JOB_ENV
    episode_root = root / "training-episodes"
    episode_root.mkdir(mode=0o700, exist_ok=True)
    child_env.update({ROOT_ENV: str(root), JOB_ENV: job["job_id"],
                      "BEES_TRAINING_LOG_DIR": str(episode_root)})
    if broker_enabled:
        build, trainer_hash, runtime = (
            job.get("wan_release_sha256", job.get("game_payload_sha256", job["game_sha256"])),
            job["trainer_sha256"], job["runtime_version"]
        )
        child_env.update({
            "BEES_HUB_WAN_STATUS_PATH": str(root/"wan-status.json"),
            "BEES_HUB_WAN_JOB_ID": job["job_id"],
            "BEES_TRAINING_BUILD_ID": build,
            "BEES_TRAINING_RUN_ID": job["lineage_root_id"],
            "BEES_TRAINING_COMPATIBILITY_KEY": hashlib.sha256(
                ("bees-native-wan-v1:" + build + ":" + trainer_hash +
                 ":" + runtime).encode("ascii")
            ).hexdigest(),
            "BEES_TRAINING_ENVIRONMENT_ID": build,
        })
    # A locally scheduled external evaluator has its own Hub reservation.
    # Older/nonlocal adapters can still execute their frozen inline schedules.
    from bees_hub_checkpoint_evaluation import (
        queued_snapshots, promote_next_snapshot, record_evaluation_failure, queue_final,
    )
    schedule = job.get("evaluation_schedule")
    external_evaluation = bool(schedule and schedule.get("external", False))
    checkpoint_root = root / "checkpoint-evaluations"
    if schedule is not None:
        from bees_hub_checkpoint_evaluation import ENV
        checkpoint_root.mkdir(mode=0o700)
        (checkpoint_root / "completed").mkdir(mode=0o700)
        (checkpoint_root / "failed").mkdir(mode=0o700)
        (checkpoint_root / "queued").mkdir(mode=0o700)
        child_env[ENV] = json.dumps({
            "root": str(checkpoint_root), "schedule": schedule,
            "profile": job["evaluation_profile"], "matches": evaluation_match_count(job),
            "case_count": 1 if job.get("curriculum_evaluation_opponents") else len(evaluation_cases(job)),
        })
    evaluation_child = None
    pending = checkpoint_root / "pending"

    def archive_checkpoint_failure(reason):
        identity = json.loads((pending / "snapshot.json").read_text(encoding="utf-8"))
        sha, step = identity["model_sha256"], identity["step"]
        if (identity.get("schema_version") != 1 or not isinstance(sha, str)
            or len(sha) != 64 or any(ch not in "0123456789abcdef" for ch in sha)
            or type(step) is not int or step < 0):
            raise RuntimeError("Invalid checkpoint evaluation output identity.")
        record_evaluation_failure(pending, sha, step, reason)
        pending.rename(checkpoint_root / "failed" / (sha + "-" + uuid.uuid4().hex))
        log("[Bees Hub evaluation] Checkpoint evaluation failed; PPO continues: "
              + " ".join(str(reason).split())[:160], file=sys.stderr, flush=True)

    def evaluator_failure_reason(reason, diagnostic):
        # Read a bounded tail from this exact attempt, never the trainer's
        # interleaved stdout or a previous evaluation.
        try:
            with diagnostic.open("rb") as stream:
                stream.seek(max(0, os.fstat(stream.fileno()).st_size - 8192))
                lines = stream.read(8192).decode("utf-8", errors="replace").splitlines()
            prefix = "[Bees Hub evaluation] "
            detail = next((line[len(prefix):] for line in reversed(lines)
                           if line.startswith(prefix) and line[len(prefix):].strip()), "")
            if not detail:
                detail = next((line.strip() for line in reversed(lines)
                               if line.strip()), "")
            if detail:
                reason += ": " + detail
        except OSError:
            pass
        return reason

    def poll_evaluation(allow_start=True):
        nonlocal evaluation_child
        if schedule is None or external_evaluation:
            return
        if evaluation_child is not None:
            result = evaluation_child.poll()
            if result is None:
                return
            evaluation_child = None
            identity = json.loads((pending / "snapshot.json").read_text(encoding="utf-8"))
            sha = identity["model_sha256"]
            if len(sha) != 64 or any(ch not in "0123456789abcdef" for ch in sha):
                raise RuntimeError("Invalid checkpoint evaluation output identity.")
            if result == 0 and (pending / "summary.json").is_file():
                destination = checkpoint_root / "completed" / sha
                if destination.exists():
                    shutil.rmtree(pending)
                else:
                    pending.rename(destination)
            else:
                reason = ("Checkpoint evaluator exited with status " + str(result)
                          if result else "Checkpoint evaluator produced no summary")
                archive_checkpoint_failure(evaluator_failure_reason(
                    reason, pending / "evaluator-stderr.txt"))
        if allow_start:
            promote_next_snapshot(checkpoint_root)
        if allow_start and pending.is_dir():
            environment = os.environ.copy()
            threads = str(schedule["cpu_threads"])
            environment.update({
                "BEES_HUB_EVAL_THREADS": threads, "OMP_NUM_THREADS": threads,
                "OPENBLAS_NUM_THREADS": threads, "MKL_NUM_THREADS": threads,
            })
            try:
                with (pending / "evaluator-stderr.txt").open("xb") as diagnostics:
                    evaluation_child = subprocess.Popen([
                        sys.executable, "-B",
                        str(Path(job["training_script"]).with_name("bees_hub_checkpoint_evaluation.py")),
                        "--job", str(root / "job.json"),
                    ], cwd=str(pending),
                        env=environment, stderr=diagnostics, start_new_session=True)
            except OSError as error:
                # An independently owned evaluator failing to spawn is not
                # a learner failure. Retire the immutable snapshot exactly
                # once so the next checkpoint remains eligible.
                archive_checkpoint_failure("Checkpoint evaluator launch failed: " + str(error))
    def close_evaluation():
        nonlocal evaluation_child
        poll_evaluation(False)
        if evaluation_child is not None:
            if evaluation_child.poll() is None:
                evaluation_child.send_signal(signal.SIGINT)
                try:
                    evaluation_child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    os.killpg(evaluation_child.pid, signal.SIGKILL)
                    evaluation_child.wait(timeout=10)
            poll_evaluation(False)

    child=None
    inference_owners=[]
    inference_directory=None
    overflow_route=None
    capacity_handle=None
    capacity_shared=False
    from bees_capacity_search import (best_population, qualified_population,
        next_population_probe, next_supply_probe, population_step, trial_retry_delay, EARLY_LOSS, MIN_GAIN)
    # Trial IDs encode (secondary optimizer share, overflow collector count).
    # Keep the old count-based state machine and use a single atomic route
    # decision for the pair. IDs are internal, not environment counts.
    gpu_shares=(0,25,50,75) if overflow_enabled else (0,)
    gpu_route_width=collectors+1
    def decode_gpu_route(index):
        share_index, overflow_count=divmod(index,gpu_route_width)
        return gpu_shares[share_index],overflow_count
    # Measure the contention-free route before borrowing either device.
    initial_gpu_route = 0
    gpu_trial={"count":initial_gpu_route,"best_count":initial_gpu_route,"best_rate":None,"best_cost":None,
               "sample":None,"deadline":0.0,"settled":True,"retry_at":0.0,"trial_started":None,
               "rates":{},"reason":None,"population":None,"objective":"optimizer"}
    local_workers=[]
    adaptive_targets=[]
    local_arenas_per_process=1
    density_trial={"attempted":False,"phase":None,"selected":None,"rates":{},"reason":None,
                   "retry_at":0.0,"context":None}
    adaptive_state={"baseline":None,"best_rate":None,"best_count":None,
                    "settled":False,"deadline":0.0,"last_resize":0.0,
                    "peak_ratio":0.0,"peak_vram":0.0,
                    "vram_warning":False,"retry_at":0.0,
                    "direction":1,"planned_targets":None,
                    "transition_started":None,"transition_seconds":0.0,
                    "measured_route":initial_gpu_route,"trial_started":None,
                    "rates":{},"reason":None,"external_topology":None,
                    "curriculum_stage":None,
                    "next_direction":1,"probe_started":None,"restore_count":None,
                    "telemetry_lost_at":None,"telemetry_retry_at":0.0,
                    "bootstrap_done":False,"supply_qualified":False,"bootstrap_sample":None,
                    "bootstrap_rates":{},"bootstrap_finished":False,
                    "bootstrap_rate_windows":{}}
    stopped=False
    target_stop_sha=None
    ignore_stop_marker=False
    stop_file=root/"stop.request"

    def release_capacity_trial():
        nonlocal capacity_handle,capacity_shared
        if capacity_handle is not None:
            capacity_handle.close()
            capacity_handle=None
        capacity_shared=False

    def acquire_capacity_trial(*, shared=False):
        nonlocal capacity_handle,capacity_shared
        if not native_wan:
            return True
        if capacity_handle is not None:
            if capacity_shared==shared:
                return True
            release_capacity_trial()
        import fcntl
        handle=capacity_lock.open("a+b")
        try:
            mode=fcntl.LOCK_SH if shared else fcntl.LOCK_EX
            fcntl.flock(handle,mode|fcntl.LOCK_NB)
        except BlockingIOError:
            handle.close()
            return False
        except BaseException:
            handle.close()
            raise
        capacity_handle=handle
        capacity_shared=shared
        return True

    def close_local_inference():
        nonlocal inference_directory
        for owner in inference_owners:
            if owner.poll() is None:
                owner.terminate()
                try:
                    owner.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    owner.kill()
                    owner.wait(timeout=10)
        inference_owners.clear()
        if inference_directory is not None:
            inference_directory.cleanup()
            inference_directory=None

    def close_local_workers():
        # Stop all collectors together before releasing any private player
        # or communicator reservation. The learner remains the sole owner
        # of checkpoints and optimizer state.
        for process, _, _ in local_workers:
            if process is not None and process.poll() is None:
                process.send_signal(signal.SIGINT)
        for process, staged, reservation in local_workers:
            try:
                if process is not None and process.poll() is None:
                    try:
                        process.wait(timeout=20)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=10)
            finally:
                try:
                    staged.close()
                finally:
                    reservation.close()
        local_workers.clear()

    def continuation_population(density=None):
        # The parent measurement is a startup hint, never a qualification
        # for the new topology. Re-measure optimizer throughput in this run.
        if not resume or not job.get("auto_envs"):
            return None
        try:
            parent_id = job["continuation_of_job_id"]
            parent = root.parent / parent_id
            receipt = parent / "capacity-live.json"
            if receipt.is_symlink() or not receipt.is_file() or receipt.stat().st_size > 65536:
                return None
            saved = json.loads(receipt.read_text(encoding="utf-8"))
            previous = json.loads((parent / "job.json").read_text(encoding="utf-8"))
            if saved.get("schema_version") != 1 or saved.get("job_id") != parent_id:
                return None
            if any(previous.get(key) != job.get(key) for key in (
                    "cpu_quota", "local_collectors", "device", "inference_device",
                    "trainer_sha256", "num_envs")):
                return None
            # Lease ordering can change even with the same physical devices.
            # Only seed population, never carry GPU-route qualification.
            if sorted(previous.get("expected_gpu_pci") or []) != sorted(job.get("expected_gpu_pci") or []):
                return None
            stages = (job.get("curriculum") or {}).get("stages", [])
            stage = next((row["index"] for row in stages
                          if row["start_step"] <= initial_step < row["end_step"]), None)
            if saved.get("curriculum_stage") != stage:
                return None
            env = saved["environment"]
            target = env.get("target")
            saved_density=env.get("arenas_per_process")
            if (type(saved_density) is not int or not 1<=saved_density<=16
                    or (density is not None and saved_density!=density)
                    or type(target) is not int or not collectors <= target <= 64*collectors):
                return None
            # A stopped trial is not a failed measurement. Retain a measured
            # population no larger than the last requested allocation, even
            # when the run ended before optimizer search converged.
            density_evidence=saved.get("arena_density",{})
            if density is None and (not isinstance(density_evidence,dict)
                    or density_evidence.get("phase") is not None
                    or density_evidence.get("selected")!=saved_density
                    or str(saved_density) not in density_evidence.get("rates",{})):
                return None
            candidates = {}
            for name in ("rates", "bootstrap_supply_rates"):
                for key, rate in env.get(name, {}).items():
                    if (isinstance(key, str) and key.isascii() and key.isdecimal()
                            and len(key)<=4 and collectors <= int(key) <= target
                            and type(rate) in (int,float) and math.isfinite(rate) and rate>0):
                        candidates[int(key)] = rate
                if candidates:
                    break
            if not candidates:
                return None
            count = max(candidates, key=lambda n: (candidates[n], -n))
            old_memory = env["memory"]
            cg = Path("/sys/fs/cgroup")
            relative = next(line.split(":", 2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines()
                            if line.startswith("0::"))
            candidate = cg / relative.lstrip("/")
            if (candidate / "memory.current").is_file():
                cg = candidate
            memory = cgroup_memory_sample(cg)
            limit = memory["limit_bytes"]
            if (type(limit) is not int or limit <= 0
                    or not 0 < old_memory["working_set_bytes"] <= 0.75*limit
                    or not 0 < old_memory["limit_bytes"] <= limit):
                return None
            return (saved_density,count) if density is None else count
        except (OSError, ValueError, KeyError, TypeError, StopIteration, RuntimeError, AttributeError):
            # Missing diagnostics must never prevent a checkpoint continuation.
            return None

    def launch_local_workers(*, density_override=None, population_override=None):
        if not actor_pipeline:
            return
        actor_script=training_script.with_name("bees_elastic_wan_actor_worker.py")
        if not actor_script.is_file():
            raise ValueError("Frozen Bees runtime lacks the isolated actor.")
        cpu_budget=job["cpu_quota"]
        nonlocal inference_directory, overflow_route, local_arenas_per_process
        actor_device=job["device"] if job.get("inference_device") in ("learner","separate") else "cpu"
        shared_gpu = actor_device == "cuda" and (collectors > 1 or dual_enabled)
        threads=1 if actor_device=="cuda" else min(64,max(1,cpu_budget//(2*collectors)))
        if shared_gpu and inference_directory is None:
            # Only this process receives the local inference GPU. The actor
            # processes keep CPU-only templates and independent Unity managers.
            inference_directory=tempfile.TemporaryDirectory(prefix="bees-infer-",dir="/tmp")
            directory=Path(inference_directory.name)/"primary"
            secondary=Path(inference_directory.name)/"overflow"

            def launch_owner(directory, selector, metric_file, borrow=False):
                directory.mkdir(mode=0o700)
                with (directory/"key").open("xb") as secret:
                    os.chmod(secret.name,0o600)
                    secret.write(secrets.token_bytes(32))
                owner_env=child_env.copy()
                for key in ("BEES_LEARNER_GPU_LOCK","BEES_SECONDARY_LEARNER_GPU_LOCK",
                            "BEES_SECONDARY_LEARNER_SHARE","BEES_PRIMARY_INFERENCE_GPU_LOCK"):
                    owner_env.pop(key,None)
                owner_env.update(selector)
                owner_env.update({"OMP_NUM_THREADS":"1","MKL_NUM_THREADS":"1",
                                  "OPENBLAS_NUM_THREADS":"1","BEES_HUB_EVAL_THREADS":"1",
                                  "BEES_LOCAL_INFERENCE_METRICS_PATH":str(root/metric_file)})
                if borrow:
                    owner_env["BEES_INFERENCE_GPU_LOCK"]=str(gpu_lock)
                    owner_env["BEES_INFERENCE_GPU_MEMORY_FRACTION"]="0.10"
                elif overflow_enabled:
                    owner_env["BEES_PRIMARY_INFERENCE_GPU_LOCK"]=str(secondary_gpu_lock)
                owner=_launch_logged(root/(metric_file.removesuffix(".json")+".log"),[sys.executable,"-B",
                    str(training_script.with_name("bees_wan_actor_worker.py")),
                    "--local-inference-owner",str(directory)],env=owner_env,
                    cwd=str(directory),start_new_session=True)
                inference_owners.append(owner)
                deadline=time.monotonic()+90
                while not (directory/"inference.sock").exists():
                    if owner.poll() is not None or time.monotonic()>=deadline:
                        raise RuntimeError("Shared Bees GPU inference owner failed to start.")
                    if stopped or observe_stop_marker():
                        return False
                    time.sleep(0.1)
                return True
            if not launch_owner(directory,collector_gpu_env,"inference-live.json"):
                return
            if overflow_enabled:
                overflow_route=root/"inference-route"
                overflow_route.write_text(str(decode_gpu_route(initial_gpu_route)[1])+"\n",encoding="ascii")
                if not launch_owner(secondary,learner_gpu_env,"overflow-inference-live.json",borrow=True):
                    return
            actor_device="cpu"
        elif shared_gpu:
            # Density trials replace only the collectors/players. Keep
            # the inference owners and their exact selected GPU route.
            directory=Path(inference_directory.name)/"primary"
            secondary=Path(inference_directory.name)/"overflow"
            actor_device="cpu"
        # Treat the configured starting environment count as independent
        # arenas. Adaptive trials resize communicator/player processes; each
        # process owns several independent Unity Levels and their agent groups.
        # Preserve exact fixed arena populations and avoid changing remote
        # actor/eval recipes. An explicit trusted override can qualify other group sizes.
        requested=os.environ.get("BEES_LOCAL_ARENAS_PER_PROCESS") if density_override is None else density_override
        if requested is None:
            # Amortize each Unity player, communicator, GC pool and IPC
            # exchange across independent arenas. On larger shared-GPU
            # leases the player supports sixteen; the adaptive population
            # search still measures delivered experience and RAM headroom.
            # Fixed jobs group arenas only when the requested population
            # already exceeds available simulation CPU parallelism.
            local_arenas_per_process=1
            if shared_gpu and job.get("auto_envs"):
                initial_density=max(1,job["num_envs"]//collectors)
                local_arenas_per_process=min(8,initial_density)
                if initial_density>=4 and cpu_budget>=4*collectors:
                    local_arenas_per_process=8
                    if cpu_budget>=max(32,8*collectors):
                        local_arenas_per_process=16
            elif shared_gpu and os.environ.get("BEES_TAGGED_ARENA_TRANSPORT", "1") == "1":
                # Fixed jobs specify the number of independent arenas,
                # not the number of OS processes. Preserve that exact
                # population and at least one player per allocated CPU
                # where possible. Use the largest supported divisor that
                # satisfies both constraints.
                arenas = job["num_envs"]
                minimum_players = min(arenas, max(collectors, cpu_budget))
                local_arenas_per_process = next(
                    density for density in range(16, 0, -1)
                    if arenas % density == 0 and arenas // density >= minimum_players)
        else:
            local_arenas_per_process=int(requested)
        inherited=(continuation_population() if requested is None and job.get("auto_envs") and shared_gpu else None)
        if inherited is not None:
            local_arenas_per_process,population_override=inherited
            log(f"[Bees arena density] seed continuation with qualified {local_arenas_per_process} arenas/player",flush=True)
        if not 1<=local_arenas_per_process<=16:
            raise ValueError("Local Unity arena group must be between 1 and 16.")
        if job.get("auto_envs"):
            initial_processes=max(collectors,math.ceil(job["num_envs"]/local_arenas_per_process))
            retained = (population_override if population_override is not None else
                        continuation_population(local_arenas_per_process))
            if retained is not None:
                initial_processes = retained
                log(f"[Bees adaptive collectors] seed continuation at {retained} previously measured players; requalify local supply on current topology.", flush=True)
        else:
            initial_processes,remainder=divmod(job["num_envs"],local_arenas_per_process)
            if remainder:
                raise ValueError("Fixed environment count must be divisible by arenas per player.")
            if initial_processes<collectors:
                raise ValueError("Fixed arena population requires at least one player per collector.")
        per,remainder=divmod(initial_processes,collectors)
        log(f"[Bees native arenas] processes={initial_processes} arenas_per_process={local_arenas_per_process} "
            f"arenas={initial_processes*local_arenas_per_process}",flush=True)
        for index in range(collectors):
            envs=per+int(index<remainder)
            actor_port,reservation=reserve_base_port(root,job["job_id"]+f"-local-{index}",64 if job.get("auto_envs") else envs)
            staged=StagedUnityPlayer(Path(job["game_binary"]),root)
            local_workers.append((None,staged,reservation))
            binary=staged.start(job.get("game_payload_sha256"))
            if stopped or observe_stop_marker():
                return
            actor_env=child_env.copy()
            if actor_device == "cpu":
                # CPU-only collector templates do not execute learner
                # kernels and must not import the GPU kernel compiler.
                actor_env.update(native_gpu_kernel_environment("cpu",actor_env))
                actor_env.update({"HIP_VISIBLE_DEVICES":"","CUDA_VISIBLE_DEVICES":"",
                                  "ROCR_VISIBLE_DEVICES":""})
            elif collector_gpu_env:
                actor_env.update(collector_gpu_env)
            if shared_gpu:
                actor_env["BEES_LOCAL_INFERENCE_DIRECTORY"]=str(directory)
                if overflow_enabled:
                    actor_env.update({"BEES_LOCAL_INFERENCE_OVERFLOW":str(secondary),
                        "BEES_LOCAL_INFERENCE_ROUTE":str(overflow_route),
                        "BEES_LOCAL_INFERENCE_PRIORITY_LOCK":str(gpu_lock),
                        "BEES_LOCAL_INFERENCE_COLLECTOR_INDEX":str(index),
                        "BEES_LOCAL_INFERENCE_COLLECTOR_COUNT":str(collectors)})
            for key in (ROOT_ENV,JOB_ENV,CURRICULUM_OPPONENT_ENV,"BEES_HUB_CHECKPOINT_EVALUATION","BEES_LEARNER_GPU_LOCK",
                        "BEES_SECONDARY_LEARNER_GPU_LOCK","BEES_SECONDARY_LEARNER_SHARE",
                        "BEES_HUB_WAN_STATUS_PATH","BEES_HUB_WAN_JOB_ID"):
                actor_env.pop(key,None)
            actor_root=episode_root/f"collector-{index}"
            actor_root.mkdir(mode=0o700,exist_ok=True)
            actor_env.update({
                "BEES_TRAINING_LOG_DIR":str(actor_root),
                "BEES_TRAINING_STOP_FILE":str(stop_file),
                "BEES_TRAINING_THROUGHPUT_FILE":str(root/f"collector-{index}-throughput.json"),
                "BEES_LOCAL_TRAJECTORY_UPLOAD":"1",
                "BEES_HUB_WAN_LEARNER_JOB_ID":job["job_id"],
                "BEES_LOCAL_ARENAS_PER_PROCESS":str(local_arenas_per_process),
                "OMP_NUM_THREADS":str(threads),"MKL_NUM_THREADS":str(threads),
                "OPENBLAS_NUM_THREADS":str(threads),
                "BEES_HUB_EVAL_THREADS":str(threads),
            })
            if job.get("auto_envs"):
                target=root/f"collector-{index}-env-target"
                target.write_text(str(envs)+"\n",encoding="ascii")
                actor_env["BEES_TRAINING_WORKER_ENVS_FILE"]=str(target)
                adaptive_targets.append(target)
            actor_command=[sys.executable,"-B",str(actor_script),
                "--actor-key",job["job_id"]+f"-local-{index}",
                "--envs",str(envs),"--broker-host","127.0.0.1",
                "--broker-port",str(broker_port),"--auth-token-file",key_file,
                "--env",str(binary),"--local-base-port",str(actor_port),
                "--torch-device",actor_device,"--torch-threads",str(threads)]
            # Unity inherits the collector cwd. Native crash dumps must
            # never be written beside the pinned, content-addressed sources.
            process=_launch_logged(root/f"collector-{index}-live.log",actor_command,cwd=str(actor_root),
                                     env=actor_env,start_new_session=True)
            local_workers[-1]=(process,staged,reservation)
            log(f"[Bees Hub collector] {index+1}/{collectors} envs={envs} inference={'shared-gpu' if shared_gpu else actor_device} threads={threads}",flush=True)

    def set_gpu_route(index,reason):
        previous=gpu_trial["count"]
        if index==previous:
            return
        share,overflow_count=decode_gpu_route(index)
        old_share,old_overflow=decode_gpu_route(previous)
        # Clear the old borrowing request before enabling the opposite
        # direction. Do not rewrite unchanged controls or restart the round.
        controls=((secondary_share_path,share,old_share),
                  (overflow_route,overflow_count,old_overflow))
        for path,value,old in sorted(controls,key=lambda item: bool(item[1])):
            if value==old:
                continue
            temp=path.with_suffix(".tmp")
            temp.write_text(str(value)+"\n",encoding="ascii")
            os.replace(temp,path)
        now=time.monotonic()
        gpu_trial.update(count=index,sample=None,deadline=now+30)
        log(f"[Bees GPU placement] secondary_ppo_percent={share} overflow_request_slots={overflow_count}/{collectors}: {reason}",flush=True)

    def adapt_environments(safety_only=False, *, supply_open=None, status=None):
        # Probe stable populations against learner-consumed experience.
        # CPU utilization is diagnostic, not a reason by itself to stop
        # scaling. The actor runtime owns every individual resize.
        if not adaptive_targets or len(adaptive_targets)!=collectors:
            return
        state=adaptive_state
        now=time.monotonic()
        try:
            cg=Path("/sys/fs/cgroup")
            relative=next(line.split(":",2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::"))
            candidate=cg/relative.lstrip("/")
            if (candidate/"cpu.stat").is_file():
                cg=candidate
            memory=cgroup_memory_sample(cg)
            memory_limit=memory["limit_bytes"]
            if memory_limit is None or memory_limit<=0:
                raise ValueError("No finite job memory limit.")
            memory_ratio=memory["working_set_bytes"]/memory_limit
            state["memory"]=memory
            usage=int(dict(line.split() for line in (cg/"cpu.stat").read_text().splitlines())["usage_usec"])
            targets=[int(path.read_text()) for path in adaptive_targets]
            samples=[]
            for index in range(collectors):
                report=root/f"collector-{index}-throughput.json"
                if time.time()-report.stat().st_mtime>30:
                    raise ValueError("stale collector telemetry")
                samples.append(json.loads(report.read_text()))
            ppo=progress._live_sample("ppo-live")
        except (OSError,ValueError,KeyError,StopIteration,ZeroDivisionError,RuntimeError):
            if state["telemetry_lost_at"] is None:
                state["telemetry_lost_at"]=now
            if now-state["telemetry_lost_at"]>=120:
                # Missing evidence cannot hold a distributed trial indefinitely.
                # Do not issue further resize commands until telemetry returns.
                state.update(baseline=None,settled=False,supply_qualified=False,
                             bootstrap_sample=None,telemetry_retry_at=now+60,
                             reason="resource/collector telemetry unavailable")
                release_capacity_trial()
            return
        if state["telemetry_lost_at"] is not None:
            restore=state["best_count"] if state["probe_started"] is not None else state["restore_count"]
            state.update(telemetry_lost_at=None,telemetry_retry_at=0.0,
                         restore_count=restore,probe_started=None,
                         baseline=None,settled=False,supply_qualified=False,best_rate=None,best_count=None,
                         rates={},direction=1,trial_started=None,deadline=now+30,reason=None,
                         bootstrap_sample=None,bootstrap_rates={},bootstrap_rate_windows={},bootstrap_finished=False)
        count=sum(targets)
        pool_enabled = all(sample.get("broker_experience_pool_enabled")==1 for sample in samples)
        reserve = experience_memory_reserve(memory_limit, learner=pool_enabled)
        ram_budget = memory_limit-reserve
        ram_room = max(0, ram_budget-memory["working_set_bytes"])
        queued_bytes = min((sample.get("broker_experience_pool_queued_bytes",0)
                            for sample in samples), default=0) if pool_enabled else 0
        # Compact experience belongs to the reservoir, not to the marginal
        # cost of an additional Unity player. Never subtract it from the
        # actual free-memory check used to authorize a new allocation.
        working_ratio = max(0, memory["working_set_bytes"]-queued_bytes)/memory_limit
        vram_ratio=leased_vram_ratio(leased_pcis)
        if vram_ratio is None:
            if not state["vram_warning"]:
                log("[Bees adaptive collectors] GPU memory telemetry unavailable; "
                      "automatic environment expansion paused.",file=sys.stderr,flush=True)
                state["vram_warning"]=True
        elif state["vram_warning"]:
            state["vram_warning"]=False
            log("[Bees adaptive collectors] GPU memory telemetry restored.",flush=True)
        stable=all(sample.get("env_count")==target and sample.get("local_env_count")==target
                   and sample.get("resize_in_progress") is False for sample,target in zip(samples,targets))
        # Use actual collector/player footprints, not learner memory divided
        # by the population. Keep a conservative fallback until a fresh,
        # sufficiently complete process sample is available.
        estimated_cost=max(1,working_ratio*memory_limit/max(1,count))
        if stable:
            try:
                report=json.loads((root/"memory-live.json").read_text())
                roles=report["roles"]
                players=roles["unity_player"]
                actor_roles=[roles["collector"],players]
                if "collector_child" in roles:
                    actor_roles.append(roles["collector_child"])
                if (report["job_id"]==job["job_id"]
                        and 0<=now-report["sampled_monotonic"]<=45
                        and report["sampled_monotonic"]>=state["last_resize"]
                        and players["processes"]>=count
                        and roles["collector"]["processes"]==collectors
                        and all(row["pss_processes"]==row["processes"] and row["pss_bytes"]>0
                                for row in actor_roles)):
                    # Include all collector overhead and a launch allowance;
                    # the separate cgroup check still protects actual RAM.
                    estimated_cost=max(1,1.25*sum(row["pss_bytes"] for row in actor_roles)/count)
            except (OSError,ValueError,KeyError,TypeError):
                pass
        state["estimated_player_bytes"]=int(estimated_cost)

        def memory_retry_ready():
            wanted=state.get("memory_retry_count")
            return (state["reason"]=="RAM headroom deferred expansion"
                    and wanted is not None and wanted>count and stable
                    and vram_ratio is not None and vram_ratio<0.90
                    and estimated_cost<=ram_room)

        def advance_transition(emergency=False):
            planned=state["planned_targets"]
            if planned is None:
                return
            if stable and pool_enabled and not emergency and any(
                    wanted>current for current,wanted in zip(targets,planned)):
                # The pool can consume free memory while another collector is
                # resizing. Cancel the unissued portion rather than holding
                # a topology trial open at a permanently full reservoir.
                growth = sum(max(0,wanted-current) for current,wanted in zip(targets,planned))
                if growth*estimated_cost > ram_room:
                    # A cancelled expansion has not qualified its requested
                    # population. Retain only a measured incumbent, and retry
                    # when the reservoir drains enough to admit the growth.
                    wanted=sum(planned)
                    incumbent=state["rates"].get(count)
                    state.update(settled=True,retry_at=now+1800,probe_started=None,
                        best_count=count if incumbent is not None else None,
                        best_rate=incumbent,reason="RAM headroom deferred expansion",
                        memory_retry_count=wanted)
                    log(f"[Bees adaptive collectors] defer {count}->{wanted} environments: "
                        f"available RAM {ram_room/1024**3:.2f} GiB, "
                        f"estimated growth {growth*estimated_cost/1024**3:.2f} GiB",flush=True)
                    planned = targets[:]
                    state["planned_targets"] = planned
            if targets==planned and stable:
                started=state["transition_started"]
                duration=max(0.0,now-started) if started is not None else 0.0
                state.update(planned_targets=None,transition_started=None,
                    transition_seconds=state["transition_seconds"]+duration,
                    deadline=now+(15 if not state["bootstrap_done"] else 30),
                    baseline=None,peak_ratio=0.0,peak_vram=0.0,
                    bootstrap_sample=None)
                log(f"[Bees adaptive collectors] topology ready: {sum(planned)} environments; "
                      f"transition_seconds={duration:.2f}",flush=True)
                return
            if not stable and not emergency:
                return
            # Launch independent collector transitions together when
            # measured headroom is substantial. Near limits keep the
            # serialized admission path and all emergency protections.
            growth = sum(max(0,wanted-current) for current,wanted in zip(targets,planned))
            # Shrinking removes players without allocating new ones. For
            # small growth, bound the projected working set conservatively
            # using current total RAM per player, including fixed overhead.
            # Keep large or memory-heavy trials on the original serial path.
            projected = memory_ratio*(1+2*growth/max(1,sum(targets)))
            parallel = (collectors if growth==0 else
                        min(collectors,4) if vram_ratio is not None and vram_ratio<0.70
                        and (memory_ratio<0.50 or (growth<=collectors*2 and projected<0.78)) else
                        2 if vram_ratio is not None and vram_ratio<0.80
                        and (memory_ratio<0.60 or (growth<=collectors*2 and projected<0.80))
                        else 1)
            changed=0
            for index,path in enumerate(adaptive_targets):
                if targets[index]==planned[index]:
                    continue
                tmp=path.with_suffix(".tmp")
                tmp.write_text(str(planned[index])+"\n",encoding="ascii")
                os.replace(tmp,path)
                state["last_resize"]=now
                changed+=1
                if not emergency and changed>=parallel:
                    break

        def set_count(total,reason,emergency=False):
            total=max(collectors,min(64*collectors,total))
            per,extra=divmod(total,collectors)
            planned=[per+int(index<extra) for index in range(collectors)]
            if planned==targets and stable:
                state.update(planned_targets=None,transition_started=None)
                return
            state.update(planned_targets=planned,transition_started=now,
                         baseline=None,peak_ratio=0.0,peak_vram=0.0,trial_started=None,
                         bootstrap_sample=None)
            state.pop("bootstrap_backlog_at",None)
            log(f"[Bees adaptive collectors] {count}->{total} environments: {reason}",flush=True)
            advance_transition(emergency=emergency)
        # Do not wait for a measurement window while nearing the hard RAM
        # limit. Reconcile the actual actor counts before further expansion.
        # A full reservoir is not a reason to leave the learner without
        # working RAM. Under genuine pressure, contract the Unity population
        # even while the queued experience remains available to the learner.
        if (ram_room <= 0 and count>collectors
                and now-state["last_resize"]>=15):
            set_count(max(collectors,count*3//4),"memory headroom",emergency=True)
            state.update(restore_count=None,probe_started=None,best_rate=None,best_count=None,settled=False,
                         direction=1,rates={},reason="RAM headroom",
                         bootstrap_sample=None,bootstrap_rates={},bootstrap_rate_windows={},bootstrap_finished=False,
                         bootstrap_done=False,supply_qualified=False)
            return
        # Roll back a GPU-memory-heavy trial before waiting for its full
        # throughput window. Do not repeatedly shrink a known baseline:
        # resident model/allocator memory may not depend on environment count.
        if vram_ratio is not None and vram_ratio>=0.95 and now-state["last_resize"]>=15:
            best = state["best_count"]
            if not state["bootstrap_done"] and state["bootstrap_rates"]:
                provisional = {n:rate for n,rate in state["bootstrap_rates"].items() if n<count}
                if provisional:
                    state.update(bootstrap_finished=True,bootstrap_sample=None)
                    set_count(best_population(provisional),"bootstrap leased GPU memory headroom")
                    return
            if best is not None and best<count:
                state.update(settled=True,retry_at=now+1800,probe_started=None,reason="GPU memory headroom")
                set_count(best,"leased GPU memory headroom")
                return
        if safety_only:
            # Wake the existing population trial scheduler, without resizing
            # outside its shared lock or interrupting a GPU placement trial.
            if state["settled"] and now>=state["deadline"] and memory_retry_ready():
                state["retry_at"]=now
            return
        rejected=[index for index,(sample,target) in enumerate(zip(samples,targets))
                  if sample.get("env_resize_failed_target")==target]
        if rejected:
            # Reconcile to registered capacity, not a failed requested count.
            # Do not get stuck waiting for a target that an actor rejected.
            registered=[int(sample["env_count"]) for sample in samples]
            for index in rejected:
                path=adaptive_targets[index]
                tmp=path.with_suffix(".tmp")
                tmp.write_text(str(registered[index])+"\n",encoding="ascii")
                os.replace(tmp,path)
            state.update(planned_targets=None,transition_started=None,
                         baseline=None,settled=True,supply_qualified=False,retry_at=now+1800,
                         probe_started=None,restore_count=None,best_rate=None,best_count=None,
                         rates={},reason="resize rejected")
            return
        if state["restore_count"] is not None:
            incumbent=state["restore_count"]
            state.update(restore_count=None,planned_targets=None,transition_started=None)
            if incumbent<count or (incumbent>count and
                    (incumbent-count)*estimated_cost<=ram_room and
                    vram_ratio is not None and vram_ratio<0.90):
                set_count(incumbent,"restore incumbent after context change")
                return
        probe_started=state["probe_started"]
        if probe_started is not None and now-probe_started>240 and state["best_count"] is not None:
            delay=trial_retry_delay(1.,0.,now-probe_started)
            state.update(settled=True,retry_at=now+delay,probe_started=None,
                         planned_targets=None,transition_started=None,
                         next_direction=-state["direction"],reason="population trial timed out")
            gpu_trial["retry_at"]=max(gpu_trial["retry_at"],now+delay)
            set_count(state["best_count"],"restore incumbent after inconclusive trial")
            return
        if state["planned_targets"] is not None:
            advance_transition()
            return
        if not stable:
            state.update(baseline=None,bootstrap_sample=None,peak_ratio=0.0,peak_vram=0.0)
            return
        if now<state["deadline"]:
            return
        if state["settled"]:
            if now<state["retry_at"]:
                return
            if state["reason"]=="RAM headroom deferred expansion":
                wanted=state.get("memory_retry_count")
                if memory_retry_ready() or wanted is None or wanted<=count:
                    state.pop("memory_retry_count",None)
                    # A deferred admission may be hours old. Measure the
                    # live incumbent again before authorizing a new trial.
                    state.update(settled=False,best_rate=None,best_count=None,
                        rates={},baseline=None,trial_started=None,probe_started=None,
                        direction=1,reason=None,deadline=now+30,
                        peak_ratio=0.0,peak_vram=0.0)
                else:
                    # Wait for actual headroom rather than repeatedly
                    # rediscovering inferior smaller populations.
                    state["retry_at"]=now+1800
                return
            # Start a fresh paired comparison against the retained population.
            # Old rates are not evidence for a new policy/workload.
            state.update(settled=False,baseline=None,peak_ratio=0.0,peak_vram=0.0,
                         trial_started=None,deadline=now+30,best_rate=None,best_count=None,direction=state["next_direction"],
                         rates={},reason=None,probe_started=None)
        if vram_ratio is None:
            # A missing sensor must not retain the shared local/remote trial
            # lock indefinitely. Retain the measured safe topology if known.
            state.update(baseline=None,peak_ratio=0.0,peak_vram=0.0,
                         settled=True,retry_at=now+1800,trial_started=None,probe_started=None,
                         reason="GPU memory telemetry unavailable")
            if state["best_count"] is not None and state["best_count"]<count:
                set_count(state["best_count"],"GPU memory telemetry unavailable")
            return
        if now<state["deadline"]:
            return
        state["peak_ratio"]=max(state["peak_ratio"],working_ratio)
        state["peak_vram"]=max(state["peak_vram"],vram_ratio)
        # Supply discovery is a short, memory-bounded screen. A completed
        # PPO update alone does not indicate adequate experience supply:
        # at a tiny population it can take minutes to gather the next one.
        # Switch to completed optimizer throughput only after supply
        # screening finishes or broker pressure persists across a window.
        if capacity_shared and not pool_enabled:
            # Never measure global learner consumption under a shared lease.
            state.update(bootstrap_sample=None,bootstrap_rates={},bootstrap_rate_windows={},
                         bootstrap_finished=False)
            state.pop("bootstrap_backlog_at",None)
            release_capacity_trial()
            return
        if not state["bootstrap_done"]:
            if state["trial_started"] is None:
                state["trial_started"]=now
            # A collector that never produces a complete window must not
            # monopolize the shared trial lease indefinitely.
            timed_out=now-state["trial_started"]>=900
            delivered=[sample.get("accepted_steps_total" if pool_enabled else
                                  "broker_ppo_delivered_steps_total") for sample in samples]
            if any(type(x) is not int or x<0 for x in delivered):
                state["bootstrap_sample"]=None
                state.pop("bootstrap_backlog_at",None)
                return
            if pool_enabled:
                # A full decoded handoff window plus at least a PPO-scale
                # reservoir is evidence of supply exceeding consumption,
                # long before memory pressure appears. These are broker-wide
                # counters mirrored by every collector; do not sum them.
                pending = [sample.get("broker_pending_remote_experiences") for sample in samples]
                targets_steps = [sample.get("broker_experience_pool_handoff_target_steps")
                                 for sample in samples]
                backlog = (all(type(n) is int and n>=0 for n in pending)
                           and all(type(n) is int and n>0 for n in targets_steps)
                           and min(pending)>=4*max(targets_steps))
                pressure = (backlog or supply_open is False or ram_room <= 0 or any(
                    sample.get("broker_experience_pool_memory_pressure")==1
                    or sample.get("broker_experience_pool_supply_paused")==1 for sample in samples))
            else:
                pending=[sample.get("broker_pending_remote_experiences") for sample in samples]
                limits=[sample.get("broker_pending_remote_experience_limit") for sample in samples]
                if (any(type(x) is not int or x<0 for x in pending) or
                        any(type(x) is not int or x<=0 for x in limits)):
                    state["bootstrap_sample"]=None
                    return
                pressure=any(n>=limit/4 for n,limit in zip(pending,limits))
            if pressure:
                since=state.setdefault("bootstrap_backlog_at",now)
            else:
                state.pop("bootstrap_backlog_at",None)
                since=now
            if (timed_out or (pressure and now-since>=25) or
                    (ppo is not None and ppo["updates"]>0 and state["bootstrap_finished"])):
                rates = state["bootstrap_rates"]
                # In an uncongested WAN pool, measured local supply is a
                # useful objective in its own right. Do not require a global
                # population comparison merely to qualify a local maximum.
                local_qualified=((capacity_shared or not native_wan) and pool_enabled and not pressure and not timed_out
                                 and state["bootstrap_finished"] and bool(rates))
                state.update(bootstrap_done=True,bootstrap_sample=None,
                             bootstrap_finished=True,baseline=None,trial_started=None,deadline=now+30,
                             peak_ratio=0.0,peak_vram=0.0,
                             supply_qualified=local_qualified,
                             measured_route=gpu_trial["count"])
                state.pop("bootstrap_backlog_at",None)
                # Preserve an unchanged, previously qualified GPU route.
                # A new population or a pressure-limited screen invalidates it.
                previous_gpu_population=gpu_trial["population"]
                gpu_trial.update(best_count=gpu_trial["count"],settled=True)
                if not local_qualified:
                    gpu_trial["population"]=None
                # Do not carry an inferior, oversized supply trial into
                # optimizer search merely because a backlog ended the screen.
                if rates:
                    best = qualified_population(rates)
                    if best<count:
                        set_count(best,"retain measured supply baseline before optimizer search")
                    if local_qualified:
                        state.update(settled=True,best_count=best,best_rate=None,
                                     retry_at=now+300,reason="measured local supply optimum")
                        # Placement still needs an end-to-end comparison at
                        # this population; do not carry a stale route score.
                        if previous_gpu_population!=best or not gpu_trial["rates"]:
                            gpu_trial.update(retry_at=now,best_rate=None,best_cost=None,
                                             rates={},sample=None,population=None)
                log("[Bees adaptive collectors] supply screen complete; "+
                    ("retain independent supply optimum." if local_qualified else
                     "switch to optimizer throughput objective."),flush=True)
                return
            if state["bootstrap_finished"] or pressure:
                state["bootstrap_sample"]=None
                if pressure and count not in state["bootstrap_rates"]:
                    state["bootstrap_rate_windows"].pop(count,None)
                return
            # Count only broker-acknowledged rows, and check each collector
            # independently so a restarted counter cannot hide in the sum.
            current=(now,tuple(delivered) if pool_enabled else (max(delivered),))
            previous=state["bootstrap_sample"]
            if previous is None or any(a<b for a,b in zip(current[1],previous[1])):
                state["bootstrap_sample"]=current
                return
            elapsed=now-previous[0]
            if elapsed<25:
                return
            rate=sum(a-b for a,b in zip(current[1],previous[1]))/elapsed
            state["bootstrap_sample"]=current
            if rate<=0:
                return
            rates=state["bootstrap_rates"]
            # Two independent delivery windows per population reduce the
            # effect of episodic trajectory bursts and policy publications.
            windows=state["bootstrap_rate_windows"]
            samples_at_count=windows.setdefault(count,[])
            samples_at_count.append(rate)
            if len(samples_at_count)<2:
                return
            rates[count]=sum(samples_at_count[-2:])/2
            rate=rates[count]
            peak=state["peak_ratio"]
            peak_vram=state["peak_vram"]
            room=int(max(0,min(ram_room,ram_budget-peak*memory_limit))/estimated_cost)
            upper=min(64*collectors,count+room)
            log(f"[Bees adaptive bootstrap] envs={count} experience_supply_rows_per_second={rate:.2f} "
                  f"peak_ram={peak:.1%} peak_vram={peak_vram:.1%}",flush=True)
            # Bootstrap is only a supply screen, not the final optimizer
            # search. Once a two-window measurement stops improving
            # over a previously measured smaller population, do not spend
            # another full trial escalating into the same contention.
            # The optimizer objective subsequently explores around the
            # retained population and can still grow if training improves.
            best=qualified_population(rates)
            if peak_vram>=0.90:
                upper=count
            target=next_supply_probe(rates,count,collectors,upper,
                                     step_floor=population_step(best))
            if target is not None:
                set_count(target,"bootstrap experience production")
            else:
                state.update(bootstrap_finished=True,bootstrap_sample=None)
                if best!=count:
                    set_count(best,"retain provisional best experience supply")
            return
        state["supply_qualified"]=False
        if state["trial_started"] is None:
            state["trial_started"]=now
        if now-state["trial_started"]>900:
            state.update(settled=True,retry_at=now+1800,trial_started=None,baseline=None,
                         reason="insufficient completed optimizer evidence")
            if state["best_count"] is not None:
                set_count(state["best_count"],"insufficient completed PPO evidence")
            else:
                log("[Bees adaptive collectors] no measurable PPO baseline; defer population search.",flush=True)
            return
        # A trainer step can be staged or discarded without ever reaching an
        # optimizer. Compare completed minibatches at the unchanged recipe
        # (fixed minibatch size and epochs), between PPO completion timestamps.
        # Exclude the first completion after a topology change from the delta.
        if ppo is None or ppo["sampled_monotonic"]<=state["deadline"]:
            return
        sample=(ppo["sampled_monotonic"],ppo["updates"],
                ppo["total_minibatches"],ppo["total_seconds"],
                ppo["total_buffer_experiences"])
        # Completed PPO work may be fed by a reservoir built at the
        # previous population. Measure fresh accepted learning rows too;
        # a small population must not win by consuming its predecessor's
        # backlog. Use the broker-wide counter once, including remote actors.
        try:
            accepted=(status["accepted_learning_and_other_steps_total"],
                      status.get("ppo_delivered_steps_total"))
            stamp=status["reported_at_unix_ms"]
            if (status.get("job_id")!=job["job_id"]
                    or type(accepted[0]) is not int or accepted[0]<0
                    or (accepted[1] is not None and (type(accepted[1]) is not int or accepted[1]<0))
                    or not 0<=time.time()*1000-stamp<=30000):
                return
        except (OSError,ValueError,KeyError,TypeError):
            return
        inference_sample=None
        try:
            report=root/"inference-live.json"
            if report.is_file() and not report.is_symlink() and report.stat().st_size<=16384:
                inference=json.loads(report.read_text())
                if (inference.get("job_id")==job["job_id"]
                        and 0<=now-inference["sampled_monotonic"]<=30):
                    inference_sample=tuple(float(inference[key]) for key in (
                        "request_queue_wait_wall_seconds","async_request_samples",
                        "async_reply_ready_wall_seconds","async_reply_samples"))
                    if any(not math.isfinite(v) or v<0 for v in inference_sample):
                        inference_sample=None
        except (OSError,ValueError,TypeError,KeyError):
            inference_sample=None
        if state["baseline"] is None:
            state["baseline"]=(sample,now,usage,accepted,stamp,inference_sample)
            state["trial_started"]=now
            return
        previous,wall_start,cpu,previous_accepted,previous_stamp,previous_inference=state["baseline"]
        elapsed=sample[0]-previous[0]
        # Require several complete PPO cycles. A single long episode
        # burst, graph warmup or policy publication is not a population
        # benchmark, particularly in the later multi-ship curriculum.
        candidate=bool(state["rates"]) and count not in state["rates"]
        updates=sample[1]-previous[1]
        if elapsed<(45 if candidate else 120) or updates<(2 if candidate else 5):
            return
        supply_elapsed=(stamp-previous_stamp)/1000
        rows=sample[4]-previous[4]
        supplied=fresh_experience_delta(accepted,previous_accepted)
        if supply_elapsed<=0 or supplied is None or rows<=0:
            state["baseline"]=None
            return
        completed_rate=(sample[2]-previous[2])/elapsed
        supply_rate=supplied/supply_elapsed
        from bees_capacity_search import sustainable_minibatch_rate
        rate=sustainable_minibatch_rate(sample[2]-previous[2],elapsed,rows,
                                        supplied,supply_elapsed)
        if rate is None:
            state["baseline"]=None
            return
        if candidate:
            incumbent=state["rates"][qualified_population(state["rates"])]
            early=(supply_elapsed>=45 and rate<incumbent*(1-EARLY_LOSS))
            if not early and (elapsed<120 or updates<4):
                return
        utilization=(usage-cpu)/(max(now-wall_start,1e-9)*1e6*job["cpu_quota"])
        update_rate=(sample[1]-previous[1])/elapsed
        optimizer_busy=max(0.0,(sample[3]-previous[3])/elapsed)
        peak=state["peak_ratio"]
        peak_vram=state["peak_vram"]
        state.update(baseline=None,peak_ratio=0.0,peak_vram=0.0)
        if rate<0 or (rate==0 and not candidate) or utilization<0 or update_rate<0:
            return
        # Bound growth by both current headroom and this trial's observed
        # non-reservoir peak. Historical learner peaks are not player costs.
        headroom=max(0,min(ram_room,ram_budget-peak*memory_limit))
        room=int(headroom/estimated_cost)
        log(f"[Bees adaptive sample] envs={count} completed_minibatches_per_second={completed_rate:.2f} "
              f"sustainable_minibatches_per_second={rate:.2f} fresh_experience_sps={supply_rate:.2f} "
              f"updates_per_hour={update_rate*3600:.2f} cpu={utilization:.1%} "
              f"optimizer_busy={optimizer_busy:.1%} peak_ram={peak:.1%} "
              f"peak_vram={peak_vram:.1%}",flush=True)
        rates=state["rates"]
        latency=None
        if inference_sample is not None and previous_inference is not None:
            delta=[a-b for a,b in zip(inference_sample,previous_inference)]
            if min(delta)>=0 and delta[1]>0 and delta[3]>0:
                latency=delta[2]/delta[3]
                log(f"[Bees adaptive inference] envs={count} "
                    f"queue_wait_ms={1000*delta[0]/delta[1]:.2f} "
                    f"request_reply_ms={1000*latency:.2f}",flush=True)
        if peak_vram>=0.95 and rates:
            state.update(settled=True,retry_at=now+1800,probe_started=None,reason="GPU memory headroom")
            set_count(state["best_count"],"leased GPU memory headroom")
            return
        reference=state["best_rate"]
        rates[count]=rate
        best_count=qualified_population(rates)
        state.update(best_rate=rates[best_count],best_count=best_count,trial_started=None)
        if candidate:
            # Reuse a measured winner only while this exclusive round still
            # owns the same curriculum, topology and GPU route. Yield after
            # a bounded number of gains so remote coordinates get a turn.
            if best_count==count and peak_vram<0.90:
                following,direction=next_population_probe(
                    rates,count,collectors,min(64*collectors,count+room),
                    state["direction"],step_floor=population_step(count))
                if following is not None and direction==state["direction"]:
                    state["probe_started"]=now
                    set_count(following,"climb qualified neighboring population")
                    return
            duration=max(elapsed,now-(state["probe_started"] or now))
            delay=trial_retry_delay(reference,rate,elapsed,
                                    overhead=max(60,duration-elapsed+30))
            # A measured winner already pays for its transition. Let it
            # climb again after the normal settling interval, without
            # charging the unrelated GPU-placement exploration surcharge.
            extra=300 if overflow_route is not None and best_count!=count else 0
            state.update(settled=True,retry_at=now+delay+extra,
                         probe_started=None,
                         next_direction=state["direction"] if best_count==count else -state["direction"],
                         reason="measured neighboring populations exhausted")
            # A failed population probe says nothing about an unmeasured
            # GPU placement. Do not postpone the first route comparison.
            if (gpu_trial["population"]!=best_count
                    and best_count!=next(iter(rates)) and gpu_trial["settled"]):
                # A new population changes inference demand. Its prior GPU
                # optimum is stale even if the final neighbor was rejected.
                gpu_trial["retry_at"]=now
            elif gpu_trial["rates"] and best_count!=count:
                gpu_trial["retry_at"]=max(gpu_trial["retry_at"],now+delay)
            log(f"[Bees adaptive collectors] paired trial {rate/reference:.1%} of incumbent; "
                f"retain {best_count} players, next probe in {delay/60:.1f} minutes.",flush=True)
            set_count(best_count,"retain qualified incumbent")
            return
        # No CPU-busy or optimizer-busy proxy decides optimality. Only
        # completed optimizer work and measured memory headroom do.
        upper=min(64*collectors,count+room)
        if peak_vram>=0.90:
            upper=count
        # No affordable growth and an empty, unpaused experience pool:
        # this incumbent is supply constrained, not a surplus population
        # on a throughput plateau. Avoid a destructive downward probe.
        supply_constrained=(pool_enabled and count==best_count and room==0
            and count<64*collectors and peak_vram<0.90
            and status.get("experience_pool_queued_steps")==0
            and status.get("experience_pool_supply_paused")==0
            and status.get("experience_pool_memory_pressure")==0
            and type(status.get("pending_remote_experiences")) is int
            and type(status.get("experience_pool_handoff_target_steps")) is int
            and 0<=status["pending_remote_experiences"]<status["experience_pool_handoff_target_steps"]
            and supply_rate<=1.03*rows/elapsed)
        if supply_constrained:
            state.update(settled=True,retry_at=now+1800,
                         reason="RAM headroom deferred expansion",
                         memory_retry_count=count+1)
            log(f"[Bees adaptive collectors] retain {count} environments: "
                "experience supply constrained, no RAM for expansion.",flush=True)
            return
        target,direction=next_population_probe(
            rates,count,collectors,upper,state["direction"],
            step_floor=population_step(count))
        state["direction"]=direction
        if target is None:
            # Sustainable throughput already caps completed PPO work by
            # fresh experience supply. Retain its measured maximum, not
            # a smaller population that sacrifices up to five percent.
            # best_population prefers fewer environments on exact ties.
            prior=max((n for n in rates if n<best_count),default=None)
            memory_limited=(pool_enabled and best_count==max(rates)
                and best_count<64*collectors and count+room<=best_count
                and peak_vram<0.90
                and (prior is None or rates[best_count]>=(1+MIN_GAIN)*rates[prior]))
            state.update(settled=True,retry_at=now+1800,
                         reason=("RAM headroom deferred expansion" if memory_limited
                                 else "measured neighboring populations exhausted"))
            if memory_limited:
                state["memory_retry_count"]=best_count+1
            set_count(best_count,"retain highest measured sustainable throughput")
        else:
            state["probe_started"]=now
            set_count(target,"measure one neighboring population")

    def gpu_route_memory():
        primary=leased_vram_ratio([leased_pcis[0]])
        secondary=leased_vram_ratio([leased_pcis[1]])
        return primary,secondary

    def gpu_route_memory_safe(index, ratios):
        primary,secondary=ratios
        if not 0<=index<len(gpu_shares)*gpu_route_width:
            return False
        share,overflow_slots=decode_gpu_route(index)
        # Do not borrow in both directions. Compare independent changes
        # and require telemetry on the device that will be borrowed.
        return (not (share and overflow_slots)
                and (not overflow_slots or primary is not None and primary<0.85)
                and (not share or secondary is not None and secondary<0.95))

    def adapt_gpu_placement(topology, status):
        # Coordinate with the population search: never attribute a simultaneous
        # Unity resize to a change in GPU placement.
        if overflow_route is None:
            return
        state=gpu_trial
        now=time.monotonic()
        ratios=gpu_route_memory()
        ratio=max((value for value in ratios if value is not None),default=0.0)
        if not gpu_route_memory_safe(state["count"],ratios):
            if state["count"]:
                set_gpu_route(0,"borrowed GPU headroom unavailable")
            state.update(best_count=0,best_rate=None,best_cost=None,
                         settled=True,retry_at=now+1800,rates={},reason="borrowed GPU headroom",
                         population=adaptive_state["best_count"])
            adaptive_state.update(bootstrap_sample=None)
            return
        if not adaptive_state["settled"] or adaptive_state["planned_targets"] is not None:
            state["sample"]=None
            return
        population=adaptive_state["best_count"]
        if population is None:
            # No population baseline means GPU-route comparisons are not
            # meaningful yet; leave dedicated inference in place.
            state.update(settled=True,retry_at=now+1800,reason="no measured population")
            return
        if state["settled"]:
            if now<state["retry_at"]:
                return
            state.pop("pressure_since",None)
            objective=("local_supply" if topology is not None and topology[3]
                       and decode_gpu_route(state["count"])[0]==0 else "optimizer")
            state.update(settled=False,sample=None,trial_started=now,probe_started=None,objective=objective,
                         deadline=now+30,population=population,best_count=state["count"],best_rate=None,best_cost=None,
                         rates={},reason=None,pending_routes=[],probe_delay=0)
        if state["population"] is None:
            state["population"]=population
        if state["trial_started"] is None:
            state["trial_started"]=now
        probe_started=state.get("probe_started")
        if (now-state["trial_started"]>900 or
                probe_started is not None and now-probe_started>240):
            delay=(trial_retry_delay(1.,0.,now-probe_started)
                   if probe_started is not None else 1800)
            set_gpu_route(state["best_count"],"insufficient completed PPO evidence for GPU placement")
            state.update(settled=True,retry_at=now+delay,trial_started=None,
                         probe_started=None,reason="insufficient completed optimizer evidence")
            adaptive_state["retry_at"]=max(adaptive_state["retry_at"],now+delay)
            return
        if state["objective"]=="local_supply" and (topology is None or not topology[3]):
            state["sample"]=None
            if topology is not None and now-state.setdefault("pressure_since",now)>=25:
                set_gpu_route(state["best_count"],"sustained central supply pressure during inference placement")
                state.update(settled=True,rates={},best_rate=None,best_cost=None,
                             objective="optimizer",retry_at=now+30,probe_started=None)
            return
        state.pop("pressure_since",None)
        if now<state["deadline"]:
            return
        supply_only=state["objective"]=="local_supply"
        ppo=progress._live_sample("ppo-live")
        if ppo is None or ppo["sampled_monotonic"]<=state["deadline"]:
            return
        requested_share,overflow_count=decode_gpu_route(state["count"])
        # The learner snapshots placement at the update boundary. Do not
        # measure a previous route that was still finishing an update.
        if ppo.get("secondary_share",0)!=requested_share:
            return
        # Use the same sustainable-work objective as population search.
        # PPO can otherwise make an inferior inference placement look fast
        # by draining experience accumulated under the preceding route.
        try:
            accepted=(status["accepted_learning_and_other_steps_total"],
                      status.get("ppo_delivered_steps_total"))
            stamp=status["reported_at_unix_ms"]
            if (status.get("job_id")!=job["job_id"]
                    or type(accepted[0]) is not int or accepted[0]<0
                    or (accepted[1] is not None and (type(accepted[1]) is not int or accepted[1]<0))
                    or not 0<=time.time()*1000-stamp<=30000):
                return
            overflow_agents=overflow_refusals=0
            if overflow_count:
                overflow=progress._live_sample("overflow-inference-live")
                if (overflow is None
                        or overflow["sampled_monotonic"]<=state["deadline"]
                        or not 0<=now-overflow["sampled_monotonic"]<=30):
                    return
                overflow_agents=overflow["agents"]
                overflow_refusals=overflow["refusals"]
                if any(type(v) is not int or v<0 for v in
                       (overflow_agents,overflow_refusals)):
                    return
        except (OSError,ValueError,KeyError,TypeError):
            return
        local=None
        if supply_only:
            local=density_sample(topology,status)
            if local is None:
                state["sample"]=None
                return
        sample=(ppo["sampled_monotonic"],ppo["updates"],
                ppo["total_minibatches"],ppo["total_seconds"],
                ppo.get("total_secondary_minibatches",0),
                ppo.get("total_secondary_attempts",0),
                ppo.get("total_secondary_rows",0),
                ppo["total_buffer_experiences"],accepted,stamp,
                overflow_agents,overflow_refusals,local)
        if state["sample"] is None:
            state["sample"]=sample
            return
        previous=state["sample"]
        elapsed=sample[0]-previous[0]
        # Match the population search's minimum evidence window, excluding
        # the first PPO completion after placement changed.
        candidate=(state["best_rate"] is not None and state["best_rate"]>0
                   and state["count"] not in state["rates"])
        updates=sample[1]-previous[1]
        if not supply_only and (elapsed<(45 if candidate else 120) or updates<(2 if candidate else 5)):
            return
        minibatches=sample[2]-previous[2]
        busy=sample[3]-previous[3]
        rows=sample[7]-previous[7]
        supply_elapsed=(sample[9]-previous[9])/1000
        supplied=fresh_experience_delta(sample[8],previous[8])
        overflow_rows=sample[10]-previous[10]
        refusals=sample[11]-previous[11]
        if min(overflow_rows,refusals)<0:
            state["sample"]=sample
            return
        if supply_only:
            old=previous[12]
            elapsed=(local[0]-old[0])/1000
            deltas=[(a-c,b-d) for (a,b),(c,d) in zip(local[1],old[1])]
            if elapsed<0 or any(min(pair)<0 for pair in deltas):
                state["sample"]=sample
                return
            if elapsed<120:
                return
            rate=min(sum(a for a,b in deltas),sum(b for a,b in deltas))/elapsed
            supply_rate=rate
            completed_rate=minibatches/max(sample[0]-previous[0],1e-9)
            cost=busy/minibatches if minibatches>0 else 0.0
        else:
            if (minibatches<=0 or busy<=0 or rows<=0 or supply_elapsed<=0 or supplied is None):
                state["sample"]=sample
                return
            completed_rate=minibatches/elapsed
            supply_rate=supplied/supply_elapsed
            rate=min(completed_rate,supply_rate*minibatches/rows)
            if candidate:
                reference=state["best_rate"]
                if not (supply_elapsed>=45 and rate<reference*(1-EARLY_LOSS)) and (elapsed<120 or updates<4):
                    return
            cost=busy/minibatches
        state["sample"]=None
        dual_batches=sample[4]-previous[4]
        attempts=sample[5]-previous[5]
        dual_rows=sample[6]-previous[6]
        log(f"[Bees GPU placement] secondary_ppo_percent={requested_share} "
              f"overflow_request_slots={overflow_count}/{collectors} completed_minibatches_per_second={completed_rate:.2f} "
              f"objective={state['objective']} objective_rate={rate:.2f} fresh_experience_sps={supply_rate:.2f} "
              f"ppo_seconds_per_minibatch={cost:.6f} leased_vram={ratio:.1%} "
              f"secondary_minibatches={dual_batches}/{minibatches} "
              f"overflow_agents={overflow_rows} overflow_refusals={refusals}",flush=True)
        # A nonzero request that never executed any secondary work is not
        # evidence of a working two-device arrangement.
        state["rates"][state["count"]]={"rate":rate,"cost":cost,
            "secondary_share":requested_share,"overflow_request_slots":overflow_count,"overflow_request_slots_total":collectors,
            "secondary_minibatches":dual_batches,"secondary_attempts":attempts,
            "secondary_rows":dual_rows,"overflow_agents":overflow_rows,
            "overflow_refusals":refusals,"fresh_experience_sps":supply_rate,
            "objective":state["objective"]}
        eligible=[n for n,row in state["rates"].items()
                  if gpu_route_memory_safe(n,ratios)
                  and (not row["secondary_share"] or row["secondary_minibatches"]>0)
                  and (not row["overflow_request_slots"] or row.get("overflow_agents",0)>0)
                  and row["rate"]>0]
        if not eligible:
            # A requested route can perform no useful borrowed work or
            # exhaust fresh experience. Never retain it as the fallback
            # merely because the dedicated baseline was also inconclusive.
            if state["count"]!=0:
                set_gpu_route(0,"establish executable dedicated baseline")
            if 0 in state["rates"]:
                state.update(best_count=0,best_rate=None,best_cost=None,
                             settled=True,retry_at=now+1800,
                             reason="no feasible measured GPU placement")
            return
        incumbent=state["best_count"]
        if incumbent not in eligible:
            incumbent=eligible[0]
        if candidate:
            reference=state["rates"][incumbent]["rate"]
            # Borrowing has extra synchronization, transfer and ownership
            # costs. Prefer independent devices within the same one-percent
            # qualification band, rather than retaining a marginal borrow.
            threshold=1-MIN_GAIN if state["count"]==0 else 1+MIN_GAIN
            best_count=(state["count"] if state["count"] in eligible
                        and rate>=reference*threshold else incumbent)
            delay=trial_retry_delay(reference,rate,elapsed,
                overhead=max(60,now-(state.get("probe_started") or now)-elapsed+30))
            state["probe_delay"]=max(state["probe_delay"],delay)
        else:
            best_count=incumbent
            state["probe_delay"]=0
        # Follow improving neighbors. Only compare inference placements
        # under the local-supply objective; measure PPO shares separately
        # when the learner is supply-saturated.
        share,slots=decode_gpu_route(best_count)
        from bees_runtime_capacity import broker_supply_is_uncongested
        initial_neighbors=((1,) if supply_only else
                           (1,gpu_route_width) if broker_supply_is_uncongested(status)
                           else (gpu_route_width,1))
        neighbors=(initial_neighbors if best_count==0 else
                   (best_count+gpu_route_width,best_count-gpu_route_width)
                   if share else (best_count+1,best_count-1))
        # Always compare with dedicated ownership when requalifying a
        # borrowed incumbent. A worse intermediate share must not hide it.
        if best_count and 0 not in state["rates"]:
            if 0 in state["pending_routes"]:
                state["pending_routes"].remove(0)
            state["pending_routes"].insert(0,0)
        for n in neighbors:
            if (n not in state["rates"] and n not in state["pending_routes"]
                    and gpu_route_memory_safe(n,ratios)
                    and (not supply_only or decode_gpu_route(n)[0]==0)):
                state["pending_routes"].append(n)
        best=state["rates"][best_count]
        state.update(best_count=best_count,best_rate=best["rate"],best_cost=best["cost"])
        while state["pending_routes"]:
            following=state["pending_routes"].pop(0)
            if following not in state["rates"] and gpu_route_memory_safe(following,ratios):
                state["probe_started"]=now
                set_gpu_route(following,"measure one neighboring GPU placement")
                return
        delay=state["probe_delay"] or 300
        if state["count"]!=best_count:
            set_gpu_route(best_count,"retain qualified GPU placement")
        state.update(settled=True,retry_at=now+delay+300,probe_started=None,
                     reason="measured neighboring GPU routes exhausted")
        # Keep the other coordinate at the incumbent while this trial repays
        # its estimated opportunity cost.
        adaptive_state["retry_at"]=max(adaptive_state["retry_at"],now+delay)

    def capacity_snapshot():
        # One bounded, fresh broker observation per scheduling pass.
        # Atomic publication can otherwise mix a new stage/topology with
        # counters from a different status record in the same comparison.
        try:
            path=root/"wan-status.json"
            if path.is_symlink() or not path.is_file() or path.stat().st_size>WAN_STATUS_MAX_BYTES:
                return None
            snapshot=json.loads(path.read_text())
            if (not isinstance(snapshot,dict) or snapshot.get("job_id")!=job["job_id"]
                    or snapshot.get("schema_version")!=1
                    or type(snapshot.get("reported_at_unix_ms")) is not int
                    or not 0<=time.time()*1000-snapshot["reported_at_unix_ms"]<=30000):
                return None
            return snapshot
        except (OSError,ValueError,TypeError):
            return None

    def external_topology(snapshot):
        # A local-only job still uses the broker and may change curriculum
        # stages. Do not compare optimizer samples across those boundaries.
        if snapshot is None:
            return None
        try:
            stage=snapshot.get("curriculum_stage")
            if job.get("curriculum") and (type(stage) is not int or stage<1):
                return None
            from bees_runtime_capacity import broker_supply_is_uncongested
            pool_enabled=snapshot.get("experience_pool_enabled")==1
            if not native_wan:
                return stage,(),pool_enabled,broker_supply_is_uncongested(snapshot)
            registered=snapshot["registered_env_counts"]
            local_ids=set()
            for index in range(collectors):
                report=root/f"collector-{index}-throughput.json"
                if time.time()-report.stat().st_mtime>30:
                    return None
                sample=json.loads(report.read_text())
                local_ids.add(str(sample["actor_id"]))
                pool_enabled=pool_enabled and sample.get("broker_experience_pool_enabled")==1
            if len(local_ids)!=collectors or not local_ids.issubset(registered):
                return None
            profiles=snapshot.get("registered_execution_profiles",{})
            revisions=snapshot.get("registered_execution_revisions",{})
            remote_ids=registered.keys()-local_ids
            if (not isinstance(profiles,dict) or not isinstance(revisions,dict)
                    or any(not profiles.get(key) or type(revisions.get(key)) is not int
                           for key in remote_ids)):
                return None
            supply_open=pool_enabled and broker_supply_is_uncongested(snapshot)
            return stage,tuple(sorted((key,registered[key],tuple(profiles[key]),revisions[key])
                                      for key in remote_ids)),pool_enabled,supply_open
        except (OSError,ValueError,KeyError,TypeError):
            return None

    def density_memory_safe(extra_players=0):
        # Read actual current memory, including the learner reservoir.
        # Admission uses the existing conservative per-player PSS estimate.
        try:
            cg=Path("/sys/fs/cgroup")
            relative=next(line.split(":",2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines()
                          if line.startswith("0::"))
            candidate=cg/relative.lstrip("/")
            if (candidate/"memory.current").is_file():
                cg=candidate
            memory=cgroup_memory_sample(cg)
            limit=memory["limit_bytes"]
            estimate=adaptive_state.get("estimated_player_bytes")
            vram=leased_vram_ratio(leased_pcis)
            return (type(limit) is int and limit>0 and type(estimate) is int and estimate>0
                    and vram is not None and vram<0.90
                    and memory["working_set_bytes"]+extra_players*estimate
                        < limit-experience_memory_reserve(limit,learner=True))
        except (OSError,ValueError,KeyError,TypeError,StopIteration,RuntimeError):
            return False

    def density_sample(topology, status, *, require_open=True):
        if topology is None or status is None or not topology[2] or (require_open and not topology[3]):
            return None
        try:
            stamp=status["reported_at_unix_ms"]
            if (status.get("job_id")!=job["job_id"] or
                    type(stamp) is not int or not 0<=time.time()*1000-stamp<=30000
                    or status.get("curriculum_stage")!=topology[0]):
                return None
            from bees_runtime_capacity import broker_supply_is_uncongested
            if require_open and not broker_supply_is_uncongested(status):
                return None
            accepted=status["accepted_steps_by_group"]
            delivered=status["ppo_delivered_steps_by_group"]
            groups=status["registered_supply_groups"]
            registered=status["registered_env_counts"]
            counters=[]
            for index,target in enumerate(adaptive_targets):
                expected=int(target.read_text())
                report=root/f"collector-{index}-throughput.json"
                if time.time()-report.stat().st_mtime>30:
                    return None
                sample=json.loads(report.read_text())
                actor=str(sample["actor_id"])
                group=job["job_id"]+f"-local-{index}"
                if (sample.get("arenas_per_process")!=local_arenas_per_process
                        or sample.get("env_count")!=expected
                        or sample.get("local_env_count")!=expected
                        or sample.get("resize_in_progress") is not False
                        or registered.get(actor)!=expected or groups.get(actor)!=group):
                    return None
                pair=(accepted.get(group,0),delivered.get(group,0))
                if any(type(value) is not int or value<0 for value in pair):
                    return None
                counters.append(pair)
            return stamp,tuple(counters)
        except (OSError,ValueError,KeyError,TypeError,AttributeError):
            return None

    def restart_density(density,count):
        log(f"[Bees arena density] replace collectors: {count} players x {density} arenas",flush=True)
        close_local_workers()
        adaptive_targets.clear()
        for index in range(collectors):
            # Previous process counters must not qualify a new layout.
            (root/f"collector-{index}-throughput.json").unlink(missing_ok=True)
        if stopped or observe_stop_marker():
            return
        launch_local_workers(density_override=density,population_override=count)

    def finish_density(reason, keep=False):
        trial=density_trial
        if not keep and trial["phase"]=="candidate":
            restart_density(trial["incumbent_density"],trial["incumbent_count"])
            # Keep the exclusive comparison lease through registration and
            # settling of the restored layout. Other machines must not
            # qualify coupled throughput during our rollback.
            trial.update(phase="restore",started=time.monotonic(),
                         ready_since=None,sample=None,reason=reason)
            return
        trial.update(phase=None,selected=local_arenas_per_process,reason=reason,sample=None,
                     retry_at=time.monotonic()+60)
        if trial["candidate_density"] in trial["rates"]:
            trial["measured"].add(trial["candidate_density"])
        else:
            trial["retry_at"]=time.monotonic()+300
        if trial["incumbent_density"] in trial["rates"]:
            trial["measured"].add(trial["incumbent_density"])
        if trial["changed"]:
            # A restarted collector has new process-local counters. Reuse
            # neither old population windows nor GPU placement evidence.
            now=time.monotonic()
            adaptive_state.update(bootstrap_done=False,supply_qualified=False,
                settled=False,best_count=None,best_rate=None,rates={},baseline=None,
                bootstrap_sample=None,bootstrap_rates={},bootstrap_rate_windows={},
                bootstrap_finished=False,trial_started=None,probe_started=None,
                restore_count=None,planned_targets=None,transition_started=None,
                deadline=now+30,retry_at=now,reason=reason,
                peak_ratio=0.0,peak_vram=0.0,last_resize=now)
            adaptive_state.pop("bootstrap_backlog_at",None)
            gpu_trial.update(settled=True,best_count=gpu_trial["count"],
                rates={},sample=None,population=None,best_rate=None,best_cost=None,
                retry_at=now+30,reason="requalify after arena density trial")
        release_capacity_trial()
        log("[Bees arena density] "+reason,flush=True)

    def adapt_density(topology, status):
        """Climb measured equal-arena layouts while local production limits training."""
        trial=density_trial
        now=time.monotonic()
        if trial["phase"] is None:
            if (topology is None or not topology[3]
                    or now<trial["retry_at"]
                    or inference_directory is None
                    or os.environ.get("BEES_LOCAL_ARENAS_PER_PROCESS") is not None
                    or not adaptive_state["settled"] or adaptive_state["planned_targets"] is not None
                    or now<max(adaptive_state["deadline"],gpu_trial["deadline"])
                    or not gpu_trial["settled"]
                    or adaptive_state["curriculum_stage"]!=topology[0]
                    or adaptive_state["external_topology"]!=topology[1]):
                return False
            incumbent=adaptive_state["best_count"]
            if type(incumbent) is not int or incumbent<collectors:
                return False
            density=local_arenas_per_process
            arenas=incumbent*density
            # A new workload/population/route needs new evidence. Do not
            # repeat a previously rejected layout at the same operating point.
            context=(topology[0],arenas,gpu_trial["count"])
            if trial.get("layout_context")!=context:
                trial.update(layout_context=context,measured=set(),rates={})
            if sum(int(path.read_text()) for path in adaptive_targets)!=incumbent:
                return False
            options=[]
            for candidate in (max(1,density//2),min(16,density*2)):
                if (candidate==density or candidate in trial["measured"]
                        or arenas%candidate):
                    continue
                count=arenas//candidate
                if (collectors<=count<=min(64*collectors,job["cpu_quota"])
                        and density_memory_safe(max(0,count-incumbent))):
                    options.append((candidate,count))
            if not options:
                return False
            candidate,count=options[0]
            if not acquire_capacity_trial():
                return False
            trial.update(attempted=True,phase="baseline",context=topology[:2],
                started=now,sample=None,ready_since=None,pressure_since=None,incumbent_density=density,
                incumbent_count=incumbent,candidate_density=candidate,
                candidate_count=count,changed=False,reason="measuring equal-arena incumbent")
            log(f"[Bees arena density] qualify {incumbent}x{density} versus {count}x{candidate}",flush=True)
        if stopped or observe_stop_marker():
            release_capacity_trial()
            return True
        if trial["phase"]=="restore":
            if density_sample(topology,status,require_open=False) is None:
                trial["ready_since"]=None
            elif trial["ready_since"] is None:
                trial["ready_since"]=now
            elif now-trial["ready_since"]>=30:
                finish_density(trial["reason"],keep=True)
                return True
            # Missing registration telemetry must not monopolize the
            # learner-wide lease. Normal population safety/reconciliation
            # resumes if restoration cannot be observed within this bound.
            if now-trial["started"]>300:
                finish_density(trial["reason"]+"; restoration telemetry unavailable",keep=True)
            return True
        if ((topology is not None and topology[:2]!=trial["context"])
                or now-trial["started"]>300 or not density_memory_safe()):
            finish_density("density comparison interrupted; retain incumbent")
            return True
        if topology is not None and not topology[3]:
            if trial["pressure_since"] is None:
                trial["pressure_since"]=now
            elif now-trial["pressure_since"]>=25:
                finish_density("central supply pressure; retain incumbent")
                return True
        else:
            trial["pressure_since"]=None
        sample=density_sample(topology,status)
        if sample is None:
            trial.update(sample=None,ready_since=None)
            return True
        # Do not count old-layout queued experience or startup/warmup
        # immediately after the replacement registers.
        if trial["ready_since"] is None:
            trial["ready_since"]=now
        if now-trial["ready_since"]<30:
            return True
        previous=trial["sample"]
        if previous is None:
            trial["sample"]=sample
            return True
        elapsed=(sample[0]-previous[0])/1000
        deltas=[(a-c,b-d) for (a,b),(c,d) in zip(sample[1],previous[1])]
        if elapsed<0 or any(min(pair)<0 for pair in deltas):
            trial["sample"]=sample
            return True
        if elapsed<90:
            return True
        rate=min(sum(pair[0] for pair in deltas),sum(pair[1] for pair in deltas))/elapsed
        if rate<=0:
            finish_density("no useful PPO ingress during density comparison")
            return True
        trial["rates"][local_arenas_per_process]=rate
        if trial["phase"]=="baseline":
            if not density_memory_safe(max(0,trial["candidate_count"]-trial["incumbent_count"])):
                finish_density("insufficient memory for alternate arena density")
                return True
            trial.update(phase="candidate",changed=True,sample=None,ready_since=None,
                         pressure_since=None,reason="measuring alternate arena density")
            try:
                restart_density(trial["candidate_density"],trial["candidate_count"])
            except (OSError,ValueError,RuntimeError,subprocess.SubprocessError) as exc:
                # The alternate layout is optional. Reclaim any partially
                # launched candidate and return to the known configuration.
                finish_density("alternate density launch failed: "+str(exc))
                return True
            trial["started"]=time.monotonic()
            return True
        baseline=trial["rates"][trial["incumbent_density"]]
        keep=rate>=baseline*(1+MIN_GAIN)
        finish_density(f"density {local_arenas_per_process} measured {rate:.2f} vs {baseline:.2f} PPO ingress SPS; "
                       +("retain candidate" if keep else "restore incumbent"),keep=keep)
        return True

    def tune_capacity():
        if not adaptive_targets:
            return
        now=time.monotonic()
        status=capacity_snapshot()
        topology=external_topology(status)
        if adapt_density(topology,status):
            return
        if topology is None:
            # Do not compare rates from unknown remote topology. Safety
            # pressure is handled independently of optimization evidence.
            adapt_environments(safety_only=True)
            # Discard the interrupted measurement window, not qualified
            # evidence. The next known topology is still compared against
            # the last known identity before any trials resume.
            adaptive_state.update(baseline=None,bootstrap_sample=None)
            adaptive_state.pop("bootstrap_backlog_at",None)
            gpu_trial.update(sample=None)
            release_capacity_trial()
            return
        stage,remote_topology,pool_enabled,supply_open=topology
        # Local bootstrap measures only local accepted rows, with the existing
        # broker-pressure and memory gates. Remote supply probes can coexist
        # with it; they must not reset its local population windows. The
        # coupled optimizer/GPU trials still require an identical topology.
        independent_supply=(native_wan and not adaptive_state["bootstrap_done"]
                            and pool_enabled)
        if (independent_supply
                and adaptive_state["external_topology"] is not None
                and adaptive_state["curriculum_stage"]==stage):
            adaptive_state["external_topology"]=remote_topology
        if (adaptive_state["external_topology"]!=remote_topology
                or adaptive_state["curriculum_stage"]!=stage):
            # Keep the incumbent allocation, but never compare measurements
            # across curriculum or remote topology changes.
            known=adaptive_state["external_topology"] is not None
            restore=(adaptive_state["best_count"] if adaptive_state["probe_started"] is not None
                     else adaptive_state["restore_count"])
            same_stage=adaptive_state["curriculum_stage"]==stage
            keep_supply=(same_stage and supply_open and adaptive_state["supply_qualified"]
                         and adaptive_state["settled"] and adaptive_state["planned_targets"] is None
                         and (adaptive_state["measured_route"]==gpu_trial["best_count"]
                              or (gpu_trial["objective"]=="local_supply" and not gpu_trial["settled"])))
            if keep_supply:
                # Remote-only changes invalidate coupled GPU evidence, not
                # the local supply optimum at the same workload and route.
                adaptive_state.update(external_topology=remote_topology,baseline=None)
            else:
                if (known and not same_stage) or supply_open:
                    adaptive_state["bootstrap_done"]=False
                adaptive_state.update(external_topology=remote_topology,curriculum_stage=stage,
                    restore_count=restore,probe_started=None,
                    settled=False,supply_qualified=False,
                    best_rate=None,best_count=None,rates={},baseline=None,
                    direction=1,trial_started=None,deadline=now+30,
                    measured_route=gpu_trial["count"],reason=None,
                    bootstrap_sample=None,bootstrap_rates={},bootstrap_rate_windows={},bootstrap_finished=False)
                adaptive_state.pop("bootstrap_backlog_at",None)
            preserve_gpu=(keep_supply and gpu_trial["objective"]=="local_supply"
                          and gpu_trial["population"]==adaptive_state["best_count"])
            if not preserve_gpu:
                if (overflow_route is not None and not gpu_trial["settled"]
                        and gpu_trial["best_count"]!=gpu_trial["count"]
                        and gpu_route_memory_safe(gpu_trial["best_count"],gpu_route_memory())):
                    set_gpu_route(gpu_trial["best_count"],"restore GPU incumbent after context change")
                    adaptive_state["measured_route"]=gpu_trial["count"]
                gpu_trial.update(settled=True,best_count=gpu_trial["count"],probe_started=None,
                    best_rate=None,best_cost=None,rates={},sample=None,
                    retry_at=now+60 if known else 0.0,
                    population=None,reason=None)
        # Safety remains independent of which optimization phase currently
        # owns the trial. A RAM contraction invalidates a GPU comparison.
        if adaptive_state["settled"] and adaptive_state["planned_targets"] is None:
            adapt_environments(safety_only=True)
            if adaptive_state["planned_targets"] is not None or not adaptive_state["settled"]:
                if (overflow_route is not None and not gpu_trial["settled"]
                        and gpu_trial["best_count"]!=gpu_trial["count"]
                        and gpu_route_memory_safe(gpu_trial["best_count"],gpu_route_memory())):
                    set_gpu_route(gpu_trial["best_count"],"restore GPU incumbent after safety contraction")
                gpu_trial.update(settled=True,best_count=gpu_trial["count"],
                    best_rate=None,best_cost=None,rates={},sample=None,probe_started=None,
                    retry_at=max(gpu_trial["retry_at"],now+1800),population=None,
                    reason="population safety contraction")
        # Check learner VRAM even during the environment phase.
        if overflow_route is not None and gpu_trial["count"]:
            if not gpu_route_memory_safe(gpu_trial["count"],gpu_route_memory()):
                adapt_gpu_placement(topology,status)
        # A qualified supply-only population is not an optimizer optimum.
        # Do not wait for its periodic retry when sustained congestion appears.
        if (adaptive_state["supply_qualified"] and pool_enabled and not supply_open
                and gpu_trial["settled"] and adaptive_state["planned_targets"] is None):
            since=adaptive_state.setdefault("qualified_pressure_at",now)
            if now-since>=25:
                adaptive_state.update(supply_qualified=False,settled=False,bootstrap_done=True,
                    baseline=None,best_rate=None,rates={},trial_started=None,probe_started=None,
                    deadline=max(adaptive_state["deadline"],now+30),reason="central supply pressure")
                if gpu_trial["objective"]=="local_supply":
                    gpu_trial.update(objective="optimizer",rates={},sample=None,best_rate=None,
                                     best_cost=None,population=None,retry_at=now)
                adaptive_state.pop("qualified_pressure_at",None)
        else:
            adaptive_state.pop("qualified_pressure_at",None)
        # A changed GPU route changes local service capacity. Requalify the
        # population under the new route, using the appropriate trial lease.
        if (gpu_trial["settled"] and gpu_trial["count"]==gpu_trial["best_count"]
                and adaptive_state["measured_route"]!=gpu_trial["best_count"]):
            if now<gpu_trial["deadline"]:
                return
            adaptive_state.update(settled=False,supply_qualified=False,best_rate=None,best_count=None,
                probe_started=None,baseline=None,direction=1,trial_started=None,deadline=now+30,
                rates={},reason=None,measured_route=gpu_trial["best_count"],
                bootstrap_done=not supply_open,bootstrap_sample=None,bootstrap_rates={},
                bootstrap_rate_windows={},bootstrap_finished=False)
            adaptive_state.pop("bootstrap_backlog_at",None)
        # Requalify local production periodically while the learner has
        # headroom, without waiting for every remote actor to stop tuning.
        # A coupled GPU trial retains exclusive ownership until it finishes.
        if (supply_open and adaptive_state["settled"] and gpu_trial["settled"]
                and adaptive_state["planned_targets"] is None
                and now>=adaptive_state["retry_at"]
                and now>=max(adaptive_state["deadline"],gpu_trial["deadline"])
                and adaptive_state["measured_route"]==gpu_trial["best_count"]):
            adaptive_state.update(bootstrap_done=False,supply_qualified=False,settled=False,
                best_count=None,best_rate=None,rates={},baseline=None,trial_started=None,
                bootstrap_sample=None,bootstrap_rates={},bootstrap_rate_windows={},
                bootstrap_finished=False,deadline=now+15,reason="requalify local supply")
            adaptive_state.pop("bootstrap_backlog_at",None)
        # Keep the trial lock through rollback and the final settling period.
        # The remote broker may not measure a competing topology in that time.
        env_transition=adaptive_state["planned_targets"] is not None
        gpu_active=overflow_route is not None and adaptive_state["settled"] and not gpu_trial["settled"]
        due_env=env_transition or not adaptive_state["settled"] or now>=adaptive_state["retry_at"]
        due_gpu=overflow_route is not None and (
            not gpu_trial["settled"] or now>=gpu_trial["retry_at"])
        if (not due_env and not due_gpu
                and adaptive_state["measured_route"]==gpu_trial["best_count"]):
            if now>=max(adaptive_state["deadline"],gpu_trial["deadline"]):
                release_capacity_trial()
            return
        if now<adaptive_state["telemetry_retry_at"]:
            # Try to recover the sensors without claiming the shared lock.
            adapt_environments(safety_only=True)
            return
        # Only the experience-pool supply screen measures local rows
        # independently. Legacy broker and coupled trials remain exclusive.
        shared_supply=(native_wan and pool_enabled and
                       ((not adaptive_state["bootstrap_done"] and due_env and not gpu_active) or
                        (capacity_shared and (adaptive_state["planned_targets"] is not None
                                              or now<adaptive_state["deadline"]))))
        if not acquire_capacity_trial(shared=shared_supply):
            # A remote search must not suppress local emergency contraction.
            adapt_environments(safety_only=True)
            return
        if not gpu_active and due_env:
            adapt_environments(supply_open=supply_open if pool_enabled else None,status=status)
        if capacity_shared:
            if ((adaptive_state["bootstrap_done"] or adaptive_state["settled"])
                    and adaptive_state["planned_targets"] is None
                    and now>=adaptive_state["deadline"]):
                release_capacity_trial()
            return
        if (adaptive_state["settled"] and adaptive_state["planned_targets"] is None
                and now>=adaptive_state["deadline"]):
            adapt_gpu_placement(topology,status)
        if (adaptive_state["settled"] and adaptive_state["planned_targets"] is None
                and (overflow_route is None or gpu_trial["settled"])
                and adaptive_state["measured_route"]==gpu_trial["best_count"]
                and now>=max(adaptive_state["deadline"],gpu_trial["deadline"])):
            release_capacity_trial()

    next_memory_sample=0.0
    process_cpu_previous={}
    process_profile_previous={}
    process_sample_at=None

    def publish_memory_state():
        nonlocal next_memory_sample,process_cpu_previous,process_profile_previous,process_sample_at
        now=time.monotonic()
        if now<next_memory_sample:
            return
        next_memory_sample=now+30
        try:
            import psutil
            cg=Path("/sys/fs/cgroup")
            relative=next(line.split(":",2)[2] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::"))
            candidate=cg/relative.lstrip("/")
            if (candidate/"memory.current").is_file():
                cg=candidate
            memory=cgroup_memory_sample(cg)
            roles={}
            seen=set()
            current_cpu={}
            current_profiles={}
            stage_profiles={}
            sample_elapsed=(now-process_sample_at if process_sample_at is not None else None)
            player_name=Path(job["game_binary"]).name
            roots=[(os.getpid(),"supervisor")]
            if child is not None:
                roots.append((child.pid,"learner"))
            roots.extend((owner.pid,"inference") for owner in inference_owners)
            roots.extend((proc.pid,"collector") for proc,_,_ in local_workers if proc is not None)

            def sample_process(proc, role):
                if proc.pid in seen:
                    return
                seen.add(proc.pid)
                row=roles.setdefault(role,{"processes":0,"rss_bytes":0,
                    "pss_bytes":0,"pss_processes":0,"threads":0,
                    "anon_pss_bytes":0,"shmem_pss_bytes":0,"file_pss_bytes":0,
                    "pss_breakdown_processes":0,
                    "thread_sample_processes":0,"cpu_sample_processes":0,
                    "cpu_delta_seconds":0.0,"user_delta_seconds":0.0,
                    "system_delta_seconds":0.0,"voluntary_switch_delta":0,
                    "involuntary_switch_delta":0,"switch_sample_processes":0})
                row["processes"]+=1
                try:
                    with proc.oneshot():
                        identity=(proc.pid,proc.create_time())
                        times=proc.cpu_times()
                        threads=proc.num_threads()
                    row["threads"]+=threads
                    row["thread_sample_processes"]+=1
                    # Linux process-level status reports the main thread's
                    # switches only. Sum task counters to cover Unity jobs,
                    # communicator threads and native inference thread pools.
                    # Track each TID separately so a departing thread cannot
                    # cancel the increments of the surviving threads.
                    switches={}
                    if sys.platform.startswith("linux"):
                        for entry in Path(f"/proc/{proc.pid}/task").iterdir():
                            try:
                                status=entry.joinpath("status").read_text()
                                values=dict(line.split(":",1) for line in status.splitlines()
                                            if ":" in line)
                                thread_name=values.get("Name","unknown").strip()[:64]
                                groups=row.setdefault("thread_groups",{})
                                group=groups.setdefault(thread_name,{"threads":0,
                                    "voluntary_switch_delta":0,"involuntary_switch_delta":0})
                                group["threads"]+=1
                                switches[int(entry.name)]=(
                                    int(values["voluntary_ctxt_switches"]),
                                    int(values["nonvoluntary_ctxt_switches"]),thread_name)
                            except (OSError,KeyError,ValueError):
                                continue
                    else:
                        ctx=proc.num_ctx_switches()
                        switches[proc.pid]=(ctx.voluntary,ctx.involuntary,None)
                    current_cpu[identity]=(times.user,times.system,switches)
                    previous=process_cpu_previous.get(identity)
                    if sample_elapsed and previous is not None:
                        user=times.user-previous[0]
                        system=times.system-previous[1]
                        if user>=0 and system>=0:
                            row["cpu_sample_processes"]+=1
                            row["user_delta_seconds"]+=user
                            row["system_delta_seconds"]+=system
                            row["cpu_delta_seconds"]+=user+system
                        if switches and previous[2]:
                            row["switch_sample_processes"]+=1
                            for tid,(vol,inv,thread_name) in switches.items():
                                old=previous[2].get(tid)
                                if old is not None:
                                    voluntary=max(0,vol-old[0])
                                    involuntary=max(0,inv-old[1])
                                    row["voluntary_switch_delta"]+=voluntary
                                    row["involuntary_switch_delta"]+=involuntary
                                    if thread_name is not None and old[2]==thread_name:
                                        group=row["thread_groups"][thread_name]
                                        group["voluntary_switch_delta"]+=voluntary
                                        group["involuntary_switch_delta"]+=involuntary
                except (psutil.Error,OSError,ValueError):
                    pass
                # Match a profile only to an owned, live process. Report
                # increments over each process's actual publication interval,
                # excluding stale data and counter resets after PID reuse.
                prefix=("unity" if role=="unity_player" else
                        "communicator" if role=="collector_child" else None)
                if prefix is not None:
                    try:
                        filename=profile_root/f"{prefix}-{proc.pid}.json"
                        if (filename.is_symlink() or not filename.is_file()
                                or filename.stat().st_size>8192):
                            raise ValueError("unavailable profile")
                        profile=json.loads(filename.read_text())
                        stamp=profile["unix_seconds"]
                        if (profile["pid"]!=proc.pid or type(stamp) not in (int,float)
                                or not proc.create_time()<=stamp<=time.time()+1
                                or time.time()-stamp>60):
                            raise ValueError("stale process profile")
                        identity=(proc.pid,proc.create_time())
                        values=profile["values"]
                        if not isinstance(values,dict) or len(values)>64:
                            raise ValueError("invalid process profile")
                        previous=process_profile_previous.get(identity)
                        current_profiles[identity]=(stamp,values)
                        if previous is not None and stamp>previous[0]:
                            elapsed=stamp-previous[0]
                            for name,value in values.items():
                                prior=previous[1].get(name)
                                if (name not in (
                                    "observations_seconds","observations_calls","action_mask_seconds","action_mask_calls",
                                    "actions_seconds","actions_calls","agent_fixed_update_seconds","agent_fixed_update_calls",
                                    "level_update_seconds","level_update_calls","episode_update_seconds","episode_update_calls",
                                    "ship_fixed_update_seconds","ship_fixed_update_calls",
                                    "turret_fixed_update_seconds","turret_fixed_update_calls",
                                    "projectile_fixed_update_seconds","projectile_fixed_update_calls",
                                    "projectile_near_miss_seconds","projectile_near_miss_calls",
                                    "arena_confinement_seconds","arena_confinement_calls",
                                    "physics_step_seconds","physics_step_calls","fixed_scripts_seconds","fixed_scripts_calls",
                                    "update_scripts_seconds","update_scripts_calls","late_scripts_seconds","late_scripts_calls",
                                    "physics_step_main_thread_cpu_seconds","fixed_scripts_main_thread_cpu_seconds",
                                    "update_scripts_main_thread_cpu_seconds","late_scripts_main_thread_cpu_seconds",
                                    "owned_scheduler_seconds","owned_scheduler_calls","owned_scheduler_main_thread_cpu_seconds",
                                    "owned_physics_seconds","owned_physics_calls","owned_physics_main_thread_cpu_seconds",
                                    "owned_fixed_scripts_seconds","owned_fixed_scripts_calls","owned_fixed_scripts_main_thread_cpu_seconds",
                                    "residual_update_scripts_seconds","residual_update_scripts_calls","residual_update_scripts_main_thread_cpu_seconds",
                                    "arena_wait_seconds","arena_wait_with_queued_seconds","arena_wait_sent_only_seconds",
                                    "arena_wait_queued_arena_seconds","arena_wait_sent_arena_seconds",
                                    "arena_wait_calls","arena_wait_with_queued_calls",
                                    "arena_ready_to_send_seconds","arena_sent_to_apply_seconds",
                                    "arena_sent_boundaries","arena_applied_boundaries",
                                    "step_wall_seconds","step_cpu_seconds","step_calls",
                                    "get_steps_wall_seconds","get_steps_cpu_seconds","get_steps_calls",
                                    "arena_wait_wall_seconds","arena_wait_cpu_seconds","arena_wait_calls",
                                    "arena_decode_wall_seconds","arena_decode_cpu_seconds","arena_decode_calls",
                                    "arena_action_encode_wall_seconds","arena_action_encode_cpu_seconds","arena_action_encode_calls",
                                    "arena_ipc_send_wall_seconds","arena_ipc_send_cpu_seconds","arena_ipc_send_calls")
                                    or type(value) not in (int,float) or type(prior) not in (int,float)
                                    or not math.isfinite(value) or not math.isfinite(prior) or value<prior):
                                    continue
                                metric=stage_profiles.setdefault(prefix+"_"+name,{"per_second":0.0,"processes":0})
                                metric["per_second"]+=(value-prior)/elapsed
                                metric["processes"]+=1
                        elif previous is not None:
                            current_profiles[identity]=previous
                    except (OSError,ValueError,TypeError,KeyError,psutil.Error):
                        pass
                try:
                    # Linux already provides a single rollup for proportional
                    # memory. Report its categories without a second smaps scan.
                    fields={}
                    for line in Path(f"/proc/{proc.pid}/smaps_rollup").read_text().splitlines():
                        key,_,value=line.partition(":")
                        if key in ("Rss","Pss","Pss_Anon","Pss_Shmem","Pss_File"):
                            fields[key]=int(value.split()[0])*1024
                    rss,pss=fields["Rss"],fields["Pss"]
                    row["rss_bytes"]+=rss
                    row["pss_bytes"]+=pss
                    row["pss_processes"]+=1
                    if all(key in fields for key in ("Pss_Anon","Pss_Shmem","Pss_File")):
                        row["anon_pss_bytes"]+=fields["Pss_Anon"]
                        row["shmem_pss_bytes"]+=fields["Pss_Shmem"]
                        row["file_pss_bytes"]+=fields["Pss_File"]
                        row["pss_breakdown_processes"]+=1
                except (OSError,ValueError,KeyError,IndexError):
                    try:
                        info=proc.memory_full_info()
                        row["rss_bytes"]+=int(info.rss)
                        pss=getattr(info,"pss",None)
                        if pss is not None:
                            row["pss_bytes"]+=int(pss)
                            row["pss_processes"]+=1
                    except (psutil.Error,OSError):
                        pass

            # Sample owned roots first; then group descendants by executable
            # identity without recording command lines or credentials.
            for pid,role in roots:
                try:
                    sample_process(psutil.Process(pid),role)
                except psutil.Error:
                    pass
            for pid,role in reversed(roots):
                try:
                    descendants=psutil.Process(pid).children(recursive=True)
                except psutil.Error:
                    continue
                for proc in descendants:
                    if proc.pid in seen:
                        continue
                    try:
                        is_player=Path(proc.exe()).name==player_name
                    except (psutil.Error,OSError):
                        is_player=False
                    sample_process(proc,"unity_player" if is_player else role+"_child")
            if sample_elapsed and sample_elapsed>0:
                for row in roles.values():
                    if row["cpu_sample_processes"]:
                        for name in ("cpu","user","system"):
                            row[name+"_cores"]=row[name+"_delta_seconds"]/sample_elapsed
                    if row["switch_sample_processes"]:
                        for name in ("voluntary","involuntary"):
                            row[name+"_switches_per_second"]=row[name+"_switch_delta"]/sample_elapsed
            process_cpu_previous=current_cpu
            process_profile_previous=current_profiles
            process_sample_at=now
            record={"schema_version":1,"job_id":job["job_id"],
                    "sampled_monotonic":now,"sample_seconds":sample_elapsed,
                    "cgroup":memory,"roles":roles,"stage_profiles":stage_profiles}
            temporary=root/"memory-live.tmp"
            temporary.write_text(json.dumps(record,separators=(",",":"),allow_nan=False)+"\n")
            os.replace(temporary,root/"memory-live.json")
        except (ImportError,OSError,ValueError,StopIteration):
            pass

    def publish_capacity_state():
        if not adaptive_targets:
            return
        # Diagnostic only: qualification reads the exact rates and whether
        # the retained configuration was measured at the current placement.
        try:
            now=time.monotonic()
            targets=[int(path.read_text()) for path in adaptive_targets]
            environment={"settled":adaptive_state["settled"],
                "transitioning":adaptive_state["planned_targets"] is not None,
                "target":sum(targets),"best":adaptive_state["best_count"],
                "arenas_per_process":local_arenas_per_process,
                "target_arenas":sum(targets)*local_arenas_per_process,
                "best_arenas":(None if adaptive_state["best_count"] is None else
                               adaptive_state["best_count"]*local_arenas_per_process),
                "rates":adaptive_state["rates"],"reason":adaptive_state["reason"],
                "bootstrap_supply_rates":adaptive_state["bootstrap_rates"],
                "local_supply_qualified":adaptive_state["supply_qualified"],
                "bootstrap_gpu_supply_rates":{},
                "bootstrap_complete":adaptive_state["bootstrap_done"],
                "measured_route":adaptive_state["measured_route"],
                "transition_seconds":adaptive_state["transition_seconds"],
                "estimated_player_bytes":adaptive_state.get("estimated_player_bytes"),
                "memory":adaptive_state.get("memory")}
            share,overflow_count=decode_gpu_route(gpu_trial["count"])
            gpu={"enabled":overflow_route is not None,
                 "settled":gpu_trial["settled"],"route":gpu_trial["count"],
                 "secondary_share":share,"overflow_request_slots":overflow_count,"overflow_request_slots_total":collectors,
                 "best":gpu_trial["best_count"],"population":gpu_trial["population"],
                 "rates":gpu_trial["rates"],"reason":gpu_trial["reason"],
                 "objective":gpu_trial["objective"]}
            settled=bool(density_trial["phase"] is None and environment["settled"] and not environment["transitioning"] and
                environment["target"]==environment["best"] and now>=adaptive_state["deadline"] and
                (not gpu["enabled"] or (gpu["settled"] and gpu["route"]==gpu["best"] and
                    gpu["route"]==environment["measured_route"] and
                    gpu["population"]==environment["best"] and now>=gpu_trial["deadline"])))
            complete=bool(settled and environment["reason"]=="measured neighboring populations exhausted"
                and (not gpu["enabled"] or gpu["reason"]=="measured neighboring GPU routes exhausted"))
            record={"schema_version":1,"job_id":job["job_id"],"sampled_monotonic":now,
                    "settled":settled,"search_complete":complete,
                    "environment":environment,"gpu":gpu,
                    "arena_density":{key:density_trial[key] for key in ("attempted","phase","selected","rates","reason")},
                    "external_topology":adaptive_state["external_topology"],
                    "curriculum_stage":adaptive_state["curriculum_stage"]}
            temporary=root/"capacity-live.tmp"
            temporary.write_text(json.dumps(record,separators=(",",":"),allow_nan=False)+"\n")
            os.replace(temporary,root/"capacity-live.json")
        except (OSError,ValueError,TypeError):
            pass

    def evaluation_stop_identity():
        if schedule is None:
            return None
        proof_file = root / "evaluation-stop.json"
        if not proof_file.exists():
            return None
        if (proof_file.is_symlink() or not proof_file.is_file() or
            proof_file.stat().st_size > 4096):
            raise ValueError("Invalid Bees evaluation Stop provenance.")
        proof = json.loads(proof_file.read_text(encoding="utf-8"))
        sha = proof.get("checkpoint_sha256")
        kind = proof.get("kind", "success")
        if kind not in ("success", "regression"):
            raise ValueError("Unknown Bees evaluation Stop kind.")
        if kind == "regression":
            if not schedule.get("stop_on_regression") or not schedule["include_final"]:
                raise ValueError("Regression Stop is not enabled for this Bees job.")
        elif schedule["stop_min_trials"] is None:
            raise ValueError("Success Stop is not enabled for this Bees job.")
        if (proof.get("schema_version") != 1 or not isinstance(sha, str) or
            len(sha) != 64 or any(ch not in "0123456789abcdef" for ch in sha)):
            raise ValueError("Invalid Bees evaluation Stop checkpoint identity.")
        file = checkpoint_root / "completed" / sha / "summary.json"
        if (file.is_symlink() or not file.is_file() or file.stat().st_size > 524288
            or file.resolve() != file):
            raise ValueError("Bees evaluation Stop proof is missing its local benchmark.")
        summary = json.loads(file.read_text(encoding="utf-8"))
        trials, wins = summary.get("total_matches"), summary.get("total_wins")
        if (summary.get("job_id") != job["job_id"] or
            summary.get("profile") != job["evaluation_profile"] or
            summary.get("model_sha256") != sha or
            type(trials) is not int or trials <= 0 or
            type(wins) is not int or not 0 <= wins <= trials):
            raise ValueError("Bees evaluation Stop proof is not a valid local benchmark.")
        if kind == "success" and (
            trials < schedule["stop_min_trials"] or
            wins / trials < schedule["stop_min_success_rate"]
        ):
            raise ValueError("Bees evaluation Stop proof does not meet the frozen threshold.")
        return sha
    def stop(_signum,_frame,*,source=None):
        nonlocal stopped
        if stopped: return
        stopped=True
        # Report the initiating event before interrupting any child. The
        # learner can spend substantial time exporting or closing its broker.
        reason = source if source is not None else signal.Signals(_signum).name
        log("[Bees native Hub] Cooperative Stop requested: "+reason,
            file=sys.stderr,flush=True)
        if child and child.poll() is None:
            child.send_signal(signal.SIGINT)
    def observe_stop_marker():
        nonlocal target_stop_sha, ignore_stop_marker
        if ignore_stop_marker:
            return False
        if not stop_file.exists() and not stop_file.is_symlink():
            return False
        if stop_file.is_symlink() or not stop_file.is_file() or (
            stop_file.stat().st_size != 0
        ):
            raise RuntimeError("Bees cooperative Stop marker is not an empty regular file.")
        if not stopped:
            try:
                target_stop_sha = evaluation_stop_identity()
            except (OSError, ValueError, RuntimeError) as error:
                log("[Bees Hub evaluation] Stop proof unavailable: " + str(error),
                      file=sys.stderr, flush=True)
                target_stop_sha = None
            if target_stop_sha and progress.training_finished_at is not None:
                # PPO already finished while the authenticated threshold
                # Stop was in transit. Complete only its final evaluation.
                ignore_stop_marker = True
                return False
            stop(signal.SIGINT,None,source="stop.request marker")
        return True
    signal.signal(signal.SIGINT,stop)
    signal.signal(signal.SIGTERM,stop)
    progress=EventProgress(root,job["job_id"],job["lineage_root_id"],initial_step)
    player=None
    try:
        player=StagedUnityPlayer(Path(job["game_binary"]),root)
        live_binary=player.start(
            job.get("game_payload_sha256")
        )
        # A Stop can arrive while a large Unity player is being staged.
        # Never launch a new learner after its owner has withdrawn Start.
        if stopped or observe_stop_marker():
            return 130
        command[4]="--env="+str(live_binary)
        progress.first=progress.last_at=time.monotonic()
        if native_wan and job.get("auto_envs"):
            if not acquire_capacity_trial():
                raise RuntimeError("Bees initial local capacity trial lock is already owned.")
        # The authoritative learner repeatedly allocates large, variable
        # NumPy/Torch host buffers on a small number of CPU preparation
        # lanes. glibc's CPU-count default can create hundreds of arenas;
        # its dynamic mmap threshold also moves large transient arrays
        # into those heaps. Limit heap fragmentation and let allocations
        # above 2 MiB return their pages directly when freed. Scope this
        # to the learner, not the inference owners or Unity collectors.
        learner_env = child_env.copy()
        if sys.platform.startswith("linux"):
            learner_env.setdefault("MALLOC_ARENA_MAX","8")
            learner_env.setdefault("MALLOC_MMAP_THRESHOLD_","2097152")
        child=subprocess.Popen(command,cwd=str(Path(job["training_script"]).parent.parent),
                               env=learner_env,start_new_session=True)
        if not stopped:
            launch_local_workers()
        # Also close the narrow signal race between the prelaunch check and
        # assignment of the newly spawned child process.
        if stopped and child.poll() is None:
            child.send_signal(signal.SIGINT)
        telemetry_error = False
        while child.poll() is None:
            if not stopped:
                observe_stop_marker()
                if not stopped:
                    for index, owner in enumerate(inference_owners):
                        status = owner.poll()
                        if status is not None:
                            role = "primary" if index == 0 else "overflow"
                            # Emit the causal exit before cooperative learner
                            # checkpoint/export cleanup can flood the log.
                            message = (f"Shared Bees GPU inference owner {role} "
                                       f"(pid={owner.pid}, returncode={status}) exited before the learner.")
                            log("[Bees native Hub] " + message, file=sys.stderr, flush=True)
                            raise RuntimeError(message)
                    for process, _, _ in local_workers:
                        if process is not None and process.poll() is not None:
                            if density_trial["phase"]=="candidate":
                                finish_density("alternate density collector exited: "+str(process.returncode))
                                break
                            raise RuntimeError("Isolated Bees collector exited before the learner: "+str(process.returncode))
            poll_evaluation(not stopped)
            try:
                progress.poll()
            except (OSError,ValueError,RuntimeError) as error:
                if not telemetry_error:
                    log("[Bees native Hub] Progress telemetry unavailable: "+str(error),
                          file=sys.stderr,flush=True)
                    telemetry_error = True
            else:
                telemetry_error = False
                if not stopped:
                    tune_capacity()
                    publish_capacity_state()
                    publish_memory_state()
            time.sleep(5)
        # Record the learner's actual exit before its dependants are closed.
        log(f"[Bees native Hub] Learner exited: pid={child.pid} "
            f"returncode={child.returncode} stop_requested={stopped} "
            f"last_reported_step={progress.steps}",file=sys.stderr,flush=True)
        progress.training_finished_at=time.monotonic()
        close_local_workers()
        close_local_inference()
        try:
            progress.poll()
        except (OSError,ValueError,RuntimeError):
            pass
        # A normal completion drains all scheduled measurements in order.
        # No checkpoint disappears simply because an earlier evaluation is slow.
        if not stopped and child.returncode == 0 and schedule is not None and not external_evaluation:
            while (pending.is_dir() or queued_snapshots(checkpoint_root)) and not stopped:
                observe_stop_marker()
                poll_evaluation(not stopped)
                if (pending.is_dir() or queued_snapshots(checkpoint_root)) and not stopped:
                    time.sleep(0.25)
        close_evaluation()
        result=child.returncode
        if stopped:
            # The existing interrupt-safe ML-Agents launcher may have written
            # a final optimizer checkpoint. Record it only when both actual
            # immutable model and optimizer files exist; a missing or unchanged
            # checkpoint cannot authorize a continuation.
            if result not in (0,130):
                log("[Bees native Hub] Learner failed during cooperative Stop (exit "+
                      str(result)+"); checkpoint cannot be certified.",
                      file=sys.stderr,flush=True)
                return 1
            try:
                final_receipt=record_model(root,job)
                progress.steps=max(progress.steps,final_receipt["steps_completed"])
                try:
                    progress.poll()
                except (OSError,ValueError,RuntimeError):
                    pass
                log("[Bees native Hub] Graceful Stop retained a verified resumable checkpoint.",
                      flush=True)
            except (OSError,ValueError,RuntimeError) as error:
                log("[Bees native Hub] Stop has no verified resumable checkpoint: "+str(error),
                      file=sys.stderr,flush=True)
                return 1
            # Manual Stops remain prompt. An authorized evaluation Stop
            # separately benchmarks the exact final saved model, including
            # regression Stops that are not successful training sequences.
            if not target_stop_sha:
                return 0
            ignore_stop_marker = True
            stopped = False
            log("[Bees Hub evaluation] Evaluation Stop; verifying final saved checkpoint.",
                  flush=True)
        else:
            if result!=0:
                return result or 1
            final_receipt=record_model(root,job)
            progress.steps=max(progress.steps,final_receipt["steps_completed"])
            try:
                progress.poll()
            except (OSError,ValueError,RuntimeError):
                pass
        if external_evaluation and schedule["include_final"]:
            queue_final(checkpoint_root, final_receipt)
            log("[Bees Hub evaluation] Final checkpoint queued for independent evaluation.", flush=True)
            return 0
        if job["evaluation_profile"] in ("scripted-maps-v1","scripted-coverage-v2","design-v1") and (
            schedule is None or schedule["include_final"]
        ):
            evaluation_root=root/"evaluations"
            model=json.loads((root/"model.json").read_text(encoding="utf-8"))
            try:
                cached = checkpoint_root / "completed" / model["sha256"]
                if cached.is_dir() and (cached / "summary.json").is_file():
                    # Identical model bytes reuse the identical benchmark; never
                    # introduce a contradictory second receipt for the same suite.
                    shutil.copytree(cached, evaluation_root,
                                    ignore=shutil.ignore_patterns("model.onnx") if job.get("curriculum_evaluation_opponents")
                                    else shutil.ignore_patterns("model.onnx", "snapshot.json"))
                    log("[Bees Hub evaluation] Reusing exact final checkpoint evaluation.",
                          flush=True)
                else:
                    evaluation_root.mkdir(mode=0o700)
                    from bees_curriculum_opponents import evaluation_snapshot_identity, effective_evaluation_job
                    if job.get("curriculum_evaluation_opponents"):
                        evaluation_snapshot_identity(job, evaluation_root, model["steps_completed"], model["sha256"])
                    evaluated_job = effective_evaluation_job(job, evaluation_root, model["steps_completed"], model["sha256"])
                    observed=[]
                    cases=evaluation_cases(evaluated_job)
                    progress.evaluation_started_at=time.monotonic()
                    progress.values["evaluation_cases_total"]={
                        "value":len(cases),"unit":"count",
                    }
                    progress.values["evaluation_cases_completed"]={
                        "value":0,"unit":"count",
                    }
                    progress.values["evaluation_matches_completed"]={
                        "value":0,"unit":"count",
                    }
                    progress.poll()
                    for index,case in enumerate(cases):
                        if not stopped:
                            observe_stop_marker()
                        if stopped: return 0
                        label,_,_,opponent=case
                        recipe=benchmark_recipe(evaluation_root,evaluated_job,case,index)
                        for source,digest in (
                            ("evaluator_script","evaluator_sha256"),
                            ("evaluator_core","evaluator_core_sha256"),
                            ("opponent_script","opponent_script_sha256"),
                        ):
                            require_file(Path(job[source]),job[digest])
                        output=evaluation_root/("stdout-"+label+".txt")
                        command=[
                            sys.executable,"-B",job["evaluator_script"],
                            "--benchmark",str(recipe),
                            "--candidate",model["model"],
                            "--candidate-sha256",model["sha256"],
                            "--opponent",evaluation_opponent(evaluated_job,opponent),
                            "--env",str(live_binary),
                            "--build-id",benchmark_build_id(job),
                            "--run-id",job["job_id"],
                            "--output-root",str(evaluation_root),
                            "--base-port",str(port),"--outcomes-only",
                        ]
                        diagnostic=evaluation_root/("stderr-"+label+".txt")
                        with output.open("xb") as stream, diagnostic.open("xb") as errors:
                            child=subprocess.Popen(command,
                                cwd=str(evaluation_root),
                                stdout=stream,stderr=errors,start_new_session=True,
                                env={**os.environ, "BEES_HUB_EVAL_THREADS":
                                     str(schedule["cpu_threads"] if schedule else 2)})
                            while child.poll() is None:
                                if not stopped:
                                    observe_stop_marker()
                                time.sleep(0.25)
                        if stopped: return 0
                        if child.returncode!=0:
                            raise RuntimeError(evaluator_failure_reason(
                                "Independent Bees evaluation failed for "+label+
                                " (exit "+str(child.returncode)+")", diagnostic))
                        if output.stat().st_size>16384:
                            raise RuntimeError("Benchmark output path exceeded the expected size.")
                        lines=output.read_text(encoding="utf-8").strip().splitlines()
                        if not lines:
                            raise RuntimeError("Benchmark evaluator returned no result.")
                        reported=Path(lines[-1])
                        if reported.parent!=evaluation_root or not reported.name.endswith(".json"):
                            raise RuntimeError("Benchmark evaluator returned an unexpected output path.")
                        observed.append(collect_benchmark(
                            evaluation_root, reported, evaluated_job, label, opponent, model["sha256"]
                        ))
                        progress.values["evaluation_cases_completed"]={
                            "value":len(observed),"unit":"count",
                        }
                        progress.values["evaluation_matches_completed"]={
                            "value":sum(item["matches"] for item in observed),"unit":"count",
                        }
                        # A case is only counted after its frozen benchmark receipt
                        # and outcome accounting have been verified.
                        progress.poll()
                    summary={
                        "schema_version":1,"job_id":job["job_id"],
                        "profile":job["evaluation_profile"],"model_sha256":model["sha256"],
                        "case_count":len(observed),"cases":observed,
                        "steps_completed":model["steps_completed"],
                        "total_matches":sum(item["matches"] for item in observed),
                        "total_wins":sum(item["wins"] for item in observed),
                        "total_draws":sum(item["draws"] for item in observed),
                        "total_losses":sum(item["losses"] for item in observed),
                        "total_timeouts":sum(item["timeouts"] for item in observed),
                    }
                    with (evaluation_root/"summary.json").open("x",encoding="utf-8") as stream:
                        json.dump(summary,stream,sort_keys=True,indent=2)
                        stream.write("\n")
            except (OSError, ValueError, RuntimeError) as error:
                # Training and its verified checkpoint are already complete.
                # Do not publish an unevaluated policy as a valid candidate.
                if schedule is None:
                    raise
                evaluation_root.mkdir(mode=0o700, exist_ok=True)
                record_evaluation_failure(evaluation_root, model["sha256"],
                                          model["steps_completed"], error)
                log("[Bees Hub evaluation] Final benchmark unavailable: " + str(error),
                      file=sys.stderr, flush=True)
                return 0
        publish_policy_candidate(root,job)
        return 0
    except BaseException as error:
        # The outer error handler runs after cleanup, which can interrupt
        # healthy children and obscure the original supervisor failure.
        log(f"[Bees native Hub] Supervisor exception before cleanup: "
            f"{type(error).__name__}: {error}",file=sys.stderr,flush=True)
        raise
    finally:
        if child and child.poll() is None:
            log(f"[Bees native Hub] Cleanup interrupting child pid={child.pid} "
                f"stop_requested={stopped}",file=sys.stderr,flush=True)
            # Unity's environment manager must finish before the disposable
            # player directory can be removed. Terminate/kill if an
            # unresponsive learner ignores its normal checkpoint interrupt.
            child.send_signal(signal.SIGINT)
            try:
                child.wait(timeout=60)
            except subprocess.TimeoutExpired:
                child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=10)
        try:
            try:
                close_local_workers()
            finally:
                close_local_inference()
        finally:
            release_capacity_trial()
            try:
                close_evaluation()
            finally:
                try:
                    if player is not None:
                        player.close()
                finally:
                    port_lock.close()
                    if auth_owner is not None:
                        auth_owner.cleanup()
                    if triton_cache is not None:
                        triton_cache.cleanup()
                    if native_pack_build is not None:
                        native_pack_build.cleanup()

if __name__=="__main__":
    try:
        sys.exit(main())
    except (OSError,ValueError,RuntimeError) as error:
        print("[Bees native Hub] "+str(error),file=sys.stderr,flush=True)
        sys.exit(2)
