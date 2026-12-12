#!/usr/bin/env python3
"""Run one Hub-owned Bees Unity WAN simulation actor, without an optimizer.

The installed adapter freezes the same Unity worker/Python runtime as the
learner and the private loopback tunnel to that learner. Jobs cannot supply
an executable, network address, port, or authentication key.
"""
from __future__ import annotations

import argparse
import ipaddress
import hashlib
import json
import os
import signal
import socket
import subprocess
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
import re
import sys
import traceback
import uuid


def capture_job_output():
    # The native owner supplies a private, immutable job.json path. Do
    # not trust an output path from the JSON before inspect_job validates it.
    if len(sys.argv) != 3 or sys.argv[1] != "--job":
        return
    job_file = Path(sys.argv[2])
    root = job_file.parent
    if (not job_file.is_absolute() or job_file.name != "job.json"
            or not re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}",root.name)
            or not job_file.is_file() or job_file.resolve() != job_file):
        return
    destination = root / "rollout-live.log"
    if destination.is_symlink():
        raise RuntimeError("Rollout log path is redirected.")
    fd = os.open(destination,os.O_WRONLY|os.O_CREAT|os.O_APPEND|
                 getattr(os,"O_NOFOLLOW",0),0o600)
    stream = os.fdopen(fd,"a",encoding="utf-8",errors="backslashreplace",buffering=1)
    if os.name != "nt":
        os.dup2(stream.fileno(),1)
        os.dup2(stream.fileno(),2)
    sys.stdout = sys.stderr = stream


if __name__ == "__main__":
    capture_job_output()

from experiment_hub_bees_native_train import require_file, verify_pinned_runtime
from bees_unity_port_reservation import reserve_base_port
from bees_runtime_capacity import MAX_NATIVE_REMOTE_ENVS
from bees_unity_worker_runtime import StagedUnityPlayer
from bees_hub_episode_metrics import EpisodeMetrics
from bees_process_safety import atomic_write_text

SHA = re.compile(r"^[0-9a-f]{64}$")
FIELDS = {
    "schema_version", "job_id", "learner_job_id", "lineage_root_id",
    "output_root", "game_binary", "game_sha256",
    "game_payload_sha256", "wan_release_sha256",
    "training_script", "training_sha256", "trainer_source",
    "trainer_sha256", "runtime_version", "evaluator_script",
    "evaluator_core", "opponent_script", "actor_script",
    "actor_sha256", "envs", "torch_threads", "device",
    "expected_gpu_pci", "expected_gpu_cuda_uuid",
    "auth_token_file", "auth_token_fingerprint", "broker_port", "slot",
}
SSH_FIELDS = {
    "learner_machine_id", "tailnet_ip", "ssh_user", "ssh_identity_file",
    "ssh_known_hosts_file", "ssh_port", "remote_broker_port", "ssh_executable",
}


def inspect_forward(job: dict) -> dict | None:
    plan = job.get("ssh_forward")
    if job["schema_version"] in (1, 3):
        return None
    if job["schema_version"] != 2 or not isinstance(plan, dict) or (
        set(plan) != SSH_FIELDS
    ):
        raise ValueError("Bees native managed WAN forwarding has an unexpected schema.")
    if not re.fullmatch(r"[a-z][a-z0-9_-]{0,47}", str(plan["learner_machine_id"])) or (
        not re.fullmatch(r"[a-z_][a-z0-9_-]{0,31}", str(plan["ssh_user"]))
    ):
        raise ValueError("Bees managed WAN forward needs pinned machine and SSH identities.")
    try:
        address = ipaddress.ip_address(plan["tailnet_ip"])
        if address not in ipaddress.ip_network("100.64.0.0/10") or (
            str(address) != plan["tailnet_ip"]
        ):
            raise ValueError("Not a canonical Tailnet IPv4.")
    except (ValueError, TypeError) as error:
        raise ValueError("Bees WAN SSH endpoint must be a canonical Tailnet IPv4.") from error
    for key in ("ssh_port", "remote_broker_port"):
        value = plan[key]
        if type(value) is not int or not 1 <= value <= 65535 or (
            key == "remote_broker_port" and value < 1024
        ):
            raise ValueError("Invalid pinned SSH or WAN broker port.")
    for key in ("ssh_executable", "ssh_identity_file", "ssh_known_hosts_file"):
        value = plan[key]
        if not isinstance(value, str):
            raise ValueError("Invalid private WAN SSH file path.")
        file = Path(value)
        if not file.is_absolute() or file.is_symlink() or (
            file.resolve() != file or not file.is_file()
        ):
            raise ValueError("WAN SSH requires a pinned real absolute file.")
        stat = file.stat()
        if key == "ssh_identity_file":
            if not 16 <= stat.st_size <= 32768 or (
                os.name != "nt" and (
                    stat.st_mode & 0o077 or stat.st_uid != os.getuid()
                )
            ):
                raise ValueError("WAN SSH identity must be an owner-private installed key.")
        elif key == "ssh_known_hosts_file":
            if not 40 <= stat.st_size <= 1048576:
                raise ValueError("WAN SSH pinned host keys are missing.")
        elif not os.access(file, os.X_OK):
            raise ValueError("Approved system OpenSSH executable is not usable.")
    return plan


def owned_forward(job: dict, plan: dict, argv: list[str]) -> int:
    """Own both the OpenSSH forward and actor in one OS-enforced Hub job."""
    port = job["broker_port"]
    # A preexisting socket might be some other learner's broker. Refuse to
    # reuse it, even if it happens to accept the expected HMAC secret.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        # Previous rollout connections may leave TIME_WAIT sockets behind.
        # SSH still requires a genuinely exclusive listening forward.
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        probe.bind(("127.0.0.1", port))
    command = [
        plan["ssh_executable"],
        "-F", ("NUL" if os.name == "nt" else "/dev/null"), "-N", "-T",
        "-o", "BatchMode=yes",
        "-o", "IdentitiesOnly=yes",
        "-o", "StrictHostKeyChecking=yes",
        "-o", "ExitOnForwardFailure=yes",
        "-o", "ServerAliveInterval=15",
        "-o", "ServerAliveCountMax=3",
        "-o", "ConnectTimeout=10",
        "-o", "PasswordAuthentication=no",
        "-o", "KbdInteractiveAuthentication=no",
        "-o", "UserKnownHostsFile=" + plan["ssh_known_hosts_file"],
        "-i", plan["ssh_identity_file"],
        "-p", str(plan["ssh_port"]),
        "-L", "127.0.0.1:" + str(port) + ":127.0.0.1:" +
            str(plan["remote_broker_port"]),
        plan["ssh_user"] + "@" + plan["tailnet_ip"],
    ]
    directory = Path(job["output_root"])
    log = directory / "wan-forward-stderr.log"
    child = None
    with log.open("x", encoding="utf-8") as output:
        if os.name != "nt":
            os.chmod(log, 0o600)
        tunnel = subprocess.Popen(
            command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=output, cwd=str(directory),
        )
        try:
            deadline = time.monotonic() + 20.0
            while time.monotonic() < deadline:
                if tunnel.poll() is not None:
                    raise RuntimeError("WAN SSH forward exited before its local listener became ready.")
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.3):
                        break
                except OSError:
                    time.sleep(0.25)
            else:
                raise RuntimeError("WAN SSH forward did not establish its approved local listener.")
            # The adapter passed the exact immutable actor-script path.
            # Run it as a child so that a failed forward tears down the
            # simulation before a stale learner can trust its trajectories.
            child = subprocess.Popen(
                [sys.executable, "-B", job["actor_script"], *argv],
                cwd=str(Path(job["training_script"]).parent),
            )
            while child.poll() is None:
                if tunnel.poll() is not None:
                    child.terminate()
                    try:
                        child.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(timeout=10)
                    raise RuntimeError("WAN SSH forward terminated during an active Bees rollout.")
                time.sleep(1)
            return int(child.returncode or 0)
        finally:
            if child is not None and child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=10)
            if tunnel.poll() is None:
                tunnel.terminate()
                try:
                    tunnel.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    tunnel.kill()
                    tunnel.wait(timeout=5)



def inspect_job(filename: Path) -> dict:
    if not filename.is_absolute() or filename.is_symlink() or (
        not filename.is_file() or filename.stat().st_size > 32768
    ):
        raise ValueError("Bees remote job definition must be a small immutable file.")
    job = json.loads(filename.read_text(encoding="utf-8"))
    adaptive_fields = {"auto_envs", "cpu_quota", "ram_quota_mb"}
    adaptive = isinstance(job, dict) and job.get("auto_envs") is True
    expected = FIELDS | (adaptive_fields if adaptive else set())
    if isinstance(job, dict) and "actor_processes" in job:
        expected = expected | {"actor_processes"}
    if not isinstance(job, dict) or (
        job.get("schema_version") == 1 and set(job) != expected
    ) or (
        job.get("schema_version") == 2 and set(job) != expected | {"ssh_forward"}
    ) or (
        job.get("schema_version") == 3 and set(job) != expected | {"tailnet_host"}
    ) or job.get("schema_version") not in (1, 2, 3):
        raise ValueError("Unexpected Bees remote job schema.")
    inspect_forward(job)
    if job['schema_version'] == 3:
        host = ipaddress.ip_address(job['tailnet_host'])
        if str(host) != job['tailnet_host'] or host not in ipaddress.ip_network('100.64.0.0/10'):
            raise ValueError('Invalid direct tailnet broker address.')
    for field in ("job_id", "learner_job_id", "lineage_root_id"):
        item = job[field]
        if not isinstance(item, str) or str(uuid.UUID(item)) != item:
            raise ValueError("Invalid Bees remote " + field)
    if job["job_id"] == job["learner_job_id"]:
        raise ValueError("A Bees remote actor cannot own the learner job.")
    if Path(job["output_root"]) != filename.parent or (
        type(job["envs"]) is not int or not 1 <= job["envs"] <= MAX_NATIVE_REMOTE_ENVS or
        type(job.get("actor_processes", 1)) is not int or
        not 1 <= job.get("actor_processes", 1) <= min(8, job["envs"]) or
        not 1 <= job["torch_threads"] <= 64 or
        job["torch_threads"] > job["envs"] or
        type(job["slot"]) is not int or not 0 <= job["slot"] <= 63
    ):
        raise ValueError("Bees remote simulation budget or output root changed.")
    if adaptive and (type(job["cpu_quota"]) is not int or job["cpu_quota"] < job["envs"] or
                     type(job["ram_quota_mb"]) is not int or job["ram_quota_mb"] < 1):
        raise ValueError("Invalid frozen adaptive remote resource budget.")
    if job["device"] not in ("cpu", "cuda") or (
        type(job["broker_port"]) is not int or
        not 1024 <= job["broker_port"] <= 65535
    ):
        raise ValueError("Bees remote device or approved broker port is invalid.")
    if job["device"] == "cuda":
        if not isinstance(job["expected_gpu_pci"], str) or not re.fullmatch(
            r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]",
            job["expected_gpu_pci"],
        ):
            raise ValueError("Bees WAN CUDA/ROCm actor requires a physical GPU lease.")
        if os.name == "nt" or job["expected_gpu_cuda_uuid"] is not None:
            if not isinstance(job["expected_gpu_cuda_uuid"], str) or not re.fullmatch(
                r"GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}",
                job["expected_gpu_cuda_uuid"], re.IGNORECASE,
            ):
                raise ValueError("CUDA simulation needs the exact leased device UUID.")
    elif (job["expected_gpu_pci"] is not None or
          job["expected_gpu_cuda_uuid"] is not None):
        raise ValueError("Bees CPU-only actor cannot claim GPU resources.")
    for key in ("game_sha256", "game_payload_sha256", "wan_release_sha256",
                "trainer_sha256", "training_sha256",
                "actor_sha256", "auth_token_fingerprint", "runtime_version"):
        if not isinstance(job[key], str) or SHA.fullmatch(job[key]) is None:
            raise ValueError("Invalid Bees remote SHA-256: " + key)
    verify_pinned_runtime(job)
    from bees_unity_worker_identity import unity_worker_tree_sha256
    if unity_worker_tree_sha256(Path(job["game_binary"])) != job["game_payload_sha256"]:
        raise ValueError("Remote Unity simulation files differ from the learner's pinned build.")
    for source, digest, executable in (
        ("game_binary", "game_sha256", True),
        ("training_script", "training_sha256", False),
        ("trainer_source", "trainer_sha256", False),
        ("actor_script", "actor_sha256", False),
    ):
        require_file(Path(job[source]), job[digest], executable)
    if Path(job["actor_script"]).parent != Path(job["training_script"]).parent:
        raise ValueError("Bees WAN actor escaped its frozen Python installation.")
    token = Path(job["auth_token_file"])
    if not token.is_absolute() or token.is_symlink() or not token.is_file() or (
        (os.name != "nt" and token.stat().st_mode & 0o077) or
        not 64 <= token.stat().st_size <= 128
    ):
        raise ValueError("Bees remote auth token is not a trusted private file.")
    value = token.read_text(encoding="ascii").strip()
    if SHA.fullmatch(value) is None or hashlib.sha256(
        value.encode("ascii")
    ).hexdigest() != job["auth_token_fingerprint"]:
        raise ValueError("Bees remote broker token differs from agent enrollment.")
    return job


def qualify_remote_inference(job):
    """Select optional inference-only kernels once for the leased worker.

    Keep CUDA/ROCm and graph replay usable even if an optional compiler is
    absent, unsupported, slow, or fails numerical qualification. The
    disposable subprocess contains compiler/driver failures.
    """
    import importlib.util
    requested = os.environ.get("BEES_PACKED_ATTENTION_TRITON", "1")
    os.environ.update({
        "BEES_PACKED_ATTENTION_TRITON": "0",
        "BEES_LEARNER_BF16": "0",
        "BEES_LEARNER_FUSED_LOSSES": "0",
        "BEES_LEARNER_SDPA": "0",
        "BEES_LEARNER_CUDA_GRAPHS": "0",
    })
    if job["device"] != "cuda" or requested == "0":
        return
    if importlib.util.find_spec("triton") is None:
        print("[Bees remote inference] Optional Triton compiler unavailable; retaining packed FP32 CUDA/ROCm inference and graph replay.", flush=True)
        return
    env = {**os.environ, "BEES_PACKED_ATTENTION_TRITON": "1",
           "OMP_NUM_THREADS": "1", "MKL_NUM_THREADS": "1", "OPENBLAS_NUM_THREADS": "1"}
    try:
        result = subprocess.run([sys.executable, "-B", str(Path(__file__).with_name("bees_inference_qualification.py")),
            "--remote-kernel-probe", job["trainer_source"]], env=env,
            capture_output=True, text=True, timeout=300, check=True)
        evidence = json.loads(result.stdout.strip().splitlines()[-1])
        if (not isinstance(evidence, dict) or evidence.get("remote_fp32_qualification") != "passed"
                or not evidence.get("kernel_dispatches")
                or not 0 < evidence["fused_seconds"] <= evidence["baseline_seconds"]*0.95):
            raise RuntimeError("Optional FP32 kernels did not demonstrate parity and a measurable inference advantage.")
        os.environ["BEES_PACKED_ATTENTION_TRITON"] = "1"
        print("[Bees remote inference] Qualified optional FP32 kernels: " +
              json.dumps(evidence, sort_keys=True), flush=True)
    except (OSError, subprocess.SubprocessError, ValueError, RuntimeError, KeyError,
            IndexError, TypeError) as exc:
        detail = getattr(exc, "stderr", None) or str(exc)
        print("[Bees remote inference] Optional FP32 kernel qualification declined; "
              "retaining packed FP32 inference and graph replay: " + str(detail)[-1200:], flush=True)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--job", required=True)
    args = parser.parse_args(argv)
    job = inspect_job(Path(args.job).absolute())
    if job["device"] == "cuda":
        # A launcher can supervise several CPU collectors and one GPU
        # owner for the entire lease. Do not retain a CUDA/HIP context in
        # that launcher just to prove the inherited physical device.
        if os.name == "nt":
            selected = os.environ.get("CUDA_VISIBLE_DEVICES", "").strip()
            if selected.lower() != job["expected_gpu_cuda_uuid"].lower():
                raise RuntimeError("Windows Bees CUDA selector differs from the reserved GPU UUID.")
            command = ["-c", "import torch; "
                       "assert torch.version.cuda and not torch.version.hip; "
                       "assert torch.cuda.is_available() and torch.cuda.device_count()==1"]
        elif job["expected_gpu_cuda_uuid"] is not None:
            command = [str(Path(__file__).with_name("experiment_hub_bees_cuda_verify.py")),
                       job["expected_gpu_pci"], job["expected_gpu_cuda_uuid"]]
        else:
            command = [str(Path(__file__).with_name("experiment_hub_tinybrains_rocm_verify.py")),
                       job["expected_gpu_pci"]]
        subprocess.run([sys.executable,"-B",*command],check=True,timeout=120,
                       **({"stdout":sys.stdout,"stderr":sys.stderr}
                          if os.name == "nt" and sys.stdout is not None else {}))

    build, trainer, runtime = (
        job["wan_release_sha256"], job["trainer_sha256"], job["runtime_version"]
    )
    os.environ.update({
        "BEES_TRAINING_BUILD_ID": build,
        "BEES_TRAINING_RUN_ID": job["lineage_root_id"],
        "BEES_TRAINING_COMPATIBILITY_KEY": hashlib.sha256(
            ("bees-native-wan-v1:" + build + ":" + trainer + ":" + runtime)
            .encode("ascii")
        ).hexdigest(),
        "BEES_TRAINING_ENVIRONMENT_ID": build,
        "BEES_HUB_REMOTE_LEASE": "1",
    })
    # Lock one machine-local communicator port block for the actor lifetime.
    root = Path(job["output_root"])
    # Install the small platform-specific wheel in the machine's private
    # artifact cache, never in the configured CPU/CUDA Python environment.
    # Spawned Unity communicators alone load it; WAN actors and the learner
    # retain their existing gRPC installation.
    from bees_unity_grpc_runtime import prepare as prepare_unity_grpc, RUNTIME_ENV
    grpc_site = prepare_unity_grpc(root.parent / "_unity_grpc")
    os.environ[RUNTIME_ENV] = str(grpc_site)
    print("[Bees WAN] Verified private Unity gRPC 1.50.0 runtime.", flush=True)
    # Share one host-native packer between all actors/communicators in this
    # job, without extending the immutable release or its Python environment.
    # Never honor an inherited library path from a previous job.
    os.environ.pop("BEES_NATIVE_PACK_LIBRARY", None)
    from bees_native_observation_pack import compile_native_library, available
    try:
        library = compile_native_library(root / "_native_pack")
        if library is None:
            raise RuntimeError("No supported C compiler.")
        os.environ["BEES_NATIVE_PACK_LIBRARY"] = str(library)
        if not available():
            raise RuntimeError("Native library did not load with the required ABI.")
    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
        os.environ["BEES_NATIVE_PACK_LIBRARY"] = "0"
        print("[Bees WAN] Native packing unavailable; using NumPy: " + str(exc)[:300], flush=True)
    qualify_remote_inference(job)
    adaptive = job.get("auto_envs") is True
    # The Hub's environment count remains a physical Unity player count.
    # Automatic reservations choose a conservative initial population;
    # measured historical player counts are not divided a second time.
    # Explicit fixed populations retain their existing one-arena contract.
    density = 1
    if adaptive and job["ram_quota_mb"] >= 4096:
        density = min(8, max(1, job["cpu_quota"] // 2))
    initial_envs = job["envs"]
    os.environ["BEES_LOCAL_ARENAS_PER_PROCESS"] = str(density)
    print(f"[Bees WAN arenas] initial_players={initial_envs} "
          f"arenas_per_player={density} arenas={initial_envs*density}", flush=True)
    env_capacity = MAX_NATIVE_REMOTE_ENVS if adaptive else job["envs"]
    base_port, port_lock = reserve_base_port(root, job["job_id"], env_capacity)
    if adaptive:
        target = root / "actor-env-target"
        with target.open("x", encoding="ascii") as stream:
            stream.write(str(initial_envs) + "\n")
        process_target = root / "actor-process-target"
        with process_target.open("x", encoding="ascii") as stream:
            stream.write(str(job.get("actor_processes", 1)) + "\n")
        os.environ.update({
            "BEES_REMOTE_PROCESS_TARGET_FILE": str(process_target),
            "BEES_TRAINING_WORKER_ENVS_FILE": str(target),
            "BEES_REMOTE_ADAPT_RAM_MB": str(job["ram_quota_mb"]),
            "BEES_ACTOR_CPU_BUDGET": str(job["cpu_quota"]),
            "BEES_REMOTE_ADAPT_ROOT_PID": str(os.getpid()),
            "BEES_REMOTE_ADAPT_GPU_PCI": job["expected_gpu_pci"] or "",
            "BEES_REMOTE_ADAPT_GPU_UUID": job["expected_gpu_cuda_uuid"] or "",
        })
    # Adaptive Torch sizing occurs in the actor. Avoid preallocating a
    # full fixed BLAS team before its effective CPU lease is discovered.
    threads = "1" if adaptive else str(job["torch_threads"])
    os.environ.update({"OMP_NUM_THREADS": threads, "MKL_NUM_THREADS": threads,
                       "OPENBLAS_NUM_THREADS": threads, "BEES_HUB_EVAL_THREADS": threads})
    player = None
    telemetry_stop = threading.Event()
    telemetry_thread = None
    episode_root = root / "rollout-logs"
    episode_root.mkdir(mode=0o700, exist_ok=True)
    episode_metrics = EpisodeMetrics(episode_root)
    throughput_file = root / "actor-throughput.json"
    os.environ["BEES_TRAINING_THROUGHPUT_FILE"] = str(throughput_file)

    def report_episodes():
        # Retain a complete calibration measurement across a terminal
        # resize/stop. Never combine individual fields from different windows.
        measured_supply = None
        # Observational only: a telemetry error must not stop simulation.
        while True:
            try:
                metrics = episode_metrics.refresh(drain=telemetry_stop.is_set())
                # Export the actor's real broker counters, not a derived
                # episode-to-step conversion. Keep gameplay evidence distinct.
                if (throughput_file.is_file() and not throughput_file.is_symlink()
                    and throughput_file.stat().st_size <= 262144
                    and time.time()-throughput_file.stat().st_mtime <= 30):
                    report = json.loads(throughput_file.read_text(encoding="utf-8"))
                    sample = report.get("measured_supply_profile")
                    if (isinstance(sample, dict)
                            and (type(sample.get("processes")) is int and
                                 1 <= sample["processes"] <= min(8, job["cpu_quota"])
                                 if adaptive else sample.get("processes") == job.get("actor_processes", 1))
                            and (measured_supply is None or
                                 sample.get("consumed_steps_per_second", 0) >
                                 measured_supply["consumed_steps_per_second"])):
                        fields = ("processes", "environments", "seconds", "accepted_steps_per_second",
                                  "consumed_steps_per_second", "peak_memory_bytes")
                        if all(type(sample.get(field)) in (int, float)
                               and 0 < sample[field] <= 10**12 for field in fields):
                            measured_supply = dict(sample)
                    for source, metric, unit in (
                        ("learner_consumed_steps_total","actor_consumed_steps","count"),
                        ("learner_consumed_steps_per_sec","actor_consumed_steps_per_second","rate"),
                        ("accepted_steps_total","actor_accepted_steps","count"),
                        ("accepted_steps_per_sec","actor_accepted_steps_per_second","rate"),
                        ("actor_count","actor_process_count","count"),
                        ("actor_count_trial_active","actor_process_trial_active","count"),
                        ("env_count","actor_active_environments","count"),
                        ("arenas_per_process","actor_arenas_per_process","count"),
                        ("active_arenas","actor_active_arenas","count"),
                        ("adaptive_target","actor_target_environments","count"),
                        ("adaptive_memory_bytes","actor_adaptive_memory_bytes","count"),
                        ("effective_actor_cpus","actor_effective_cpu_capacity","count"),
                        ("inference_threads","actor_inference_threads","count"),
                        ("active_upload_workers","actor_active_upload_workers","count"),
                        ("inference_gather_microseconds","actor_inference_gather_microseconds","count"),
                        ("prefetched_policy_activations_total","actor_prefetched_policy_activations","count"),
                        ("raw_upload_requests_total","actor_raw_upload_requests","count"),
                        ("compressed_upload_requests_total","actor_compressed_upload_requests","count"),
                        ("upload_serialized_bytes_total","actor_upload_serialized_bytes","count"),
                        ("upload_wire_bytes_total","actor_upload_wire_bytes","count"),
                        ("upload_admission_checks_total","actor_upload_admission_checks","count"),
                        ("upload_admission_deferrals_total","actor_upload_admission_deferrals","count"),
                        ("network_numeric_upload_requests_total","actor_network_numeric_upload_requests","count"),
                        ("network_pickle_upload_requests_total","actor_network_pickle_upload_requests","count"),
                        ("network_sent_bytes_total","actor_network_sent_bytes","count"),
                        ("network_received_bytes_total","actor_network_received_bytes","count"),
                        *(("upload_codec_"+codec+"_"+field+"_total",
                           "actor_upload_codec_"+codec+"_"+field,"count")
                          for codec in ("raw","zlib","lz4","zstd1","zstd5") for field in ("requests","wire_bytes")),
                        ("adaptive_local_accepted_steps_per_sec","actor_local_discovery_steps_per_second","rate"),
                    ):
                        value=report.get(source)
                        if (type(value) in (int,float) and 0<=value<=10**12
                            and (unit!="count" or type(value) is int)):
                            metrics[metric]={"value":value,"unit":unit}
                if measured_supply is not None:
                    for field, unit in (
                        ("processes", "count"), ("environments", "count"),
                        ("seconds", "seconds"), ("accepted_steps_per_second", "rate"),
                        ("consumed_steps_per_second", "rate"), ("peak_memory_bytes", "bytes"),
                    ):
                        metrics["actor_capacity_sample_" + field] = {
                            "value": measured_supply[field], "unit": unit,
                        }
                    metrics["actor_capacity_sample_arenas_per_process"] = {"value": density, "unit": "count"}
                if metrics:
                    report = {
                        "schema_version": 1, "source": "hub-metrics-v1",
                        "experiment_id": job["job_id"], "segment_id": "simulation",
                        "source_modified_at": datetime.now(timezone.utc).isoformat(
                            timespec="milliseconds").replace("+00:00", "Z"),
                        # Actor episode count is not the learner's environment step count.
                        "steps_completed": episode_metrics.total, "metrics": metrics,
                    }
                    atomic_write_text(root / "progress.json",
                                      json.dumps(report, allow_nan=False), encoding="utf-8")
            except (OSError, ValueError, RuntimeError) as error:
                print("[Bees actor telemetry] " + str(error), file=sys.stderr, flush=True)
            if telemetry_stop.is_set():
                return
            telemetry_stop.wait(5)

    try:
        player = StagedUnityPlayer(Path(job["game_binary"]), root)
        live_binary = player.start(job["game_payload_sha256"])
        # The learner's RunOptions travel with the broker; actor logs must
        # use this machine's private Hub artifact directory.
        os.environ["BEES_TRAINING_LOG_DIR"] = str(episode_root)
        os.environ["BEES_HUB_WAN_LEARNER_JOB_ID"] = job["learner_job_id"]
        telemetry_thread = threading.Thread(target=report_episodes, daemon=True)
        telemetry_thread.start()
        actor_argv = [
            "--actor-key", "hub-" + job["learner_job_id"] + "-" + str(job["slot"]),
            "--envs", str(initial_envs),
            "--env-capacity", str(env_capacity),
            "--actors", str(job.get("actor_processes", 1)),
            "--broker-host", job.get("tailnet_host", "127.0.0.1"),
            "--broker-port", str(job["broker_port"]),
            "--env", str(live_binary),
            "--auth-token-file", job["auth_token_file"],
            "--local-base-port", str(base_port),
            "--torch-device", job["device"],
        ]
        # Adaptive jobs carry the full CPU lease; fixed jobs carry only
        # their environment count, already bounded by the adapter's CPU
        # lease validation. Both can use the same bounded upload lanes.
        upload_budget = job["cpu_quota"] if adaptive else initial_envs
        actor_argv.extend(["--upload-workers", str(min(4, upload_budget))])
        if not adaptive:
            actor_argv.extend(["--torch-threads",str(job["torch_threads"])])
        if job['schema_version'] == 3:
            from bees_elastic_wan_actor_worker import main as run_actor
            return run_actor(actor_argv)
        managed = inspect_forward(job)
        if managed is not None:
            return owned_forward(job, managed, actor_argv)
        # An operator-provisioned forward must already exist at Start.
        # Without this gate a missing Windows/manual tunnel leaves an actor
        # appearing to run while never producing a single trajectory.
        try:
            with socket.create_connection(
                ("127.0.0.1", job["broker_port"]), timeout=2
            ):
                pass
        except OSError as exc:
            raise RuntimeError(
                "The approved private WAN forward is not listening on "
                f"127.0.0.1:{job['broker_port']}; establish it before Hub Start."
            ) from exc
        from bees_elastic_wan_actor_worker import main as run_actor
        return run_actor(actor_argv)
    finally:
        telemetry_stop.set()
        if telemetry_thread is not None:
            telemetry_thread.join(timeout=6)
        try:
            if player is not None:
                player.close()
        finally:
            port_lock.close()


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, RuntimeError, TypeError, KeyError):
        traceback.print_exc()
        raise SystemExit(2)
