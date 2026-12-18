#!/usr/bin/env python3
"""Halifax desktop-only observer and Unity worker rebuild (not a Hub job)."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import tempfile
import time
import uuid

HOME = Path.home()
PROJECT = HOME / "ai/projects/bees-unity"
EDITOR = HOME / "Unity/Hub/Editor/6000.6.11f1/Editor/Unity"
INSTALL_ROOT = HOME / "ai/bees-unity-workers"
IMAGE = os.environ.get("EXPERIMENT_HUB_BEES_DOCKER_IMAGE", "bees-rocm:halifax-next")
UUID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")


def command(*args, **kwargs):
    return subprocess.run([str(a) for a in args], check=True, **kwargs)


def require_closed_editor():
    lock = PROJECT / "Temp/UnityLockfile"
    if not lock.exists():
        return

    # The editor can leave this file behind after an abnormal exit.
    # Match the Linux operator build's conservative policy: only remove
    # it when no Unity Editor process is running, even for other projects.
    running = []
    for proc in Path("/proc").iterdir():
        if not proc.name.isdecimal():
            continue
        try:
            name = (proc / "comm").read_text().strip().lower()
        except (FileNotFoundError, ProcessLookupError):
            continue  # The process exited during enumeration.
        if name in ("unity", "unity.bin"):
            running.append(proc.name)

    if not lock.exists():
        return
    if running:
        raise RuntimeError("Close the Bees Unity Editor first (including any previous observer). "
                           "Unity Editor PID(s): " + ", ".join(running))
    lock.unlink(missing_ok=True)
    print("Removed stale Unity lock file: " + str(lock), flush=True)


def latest_job(root):
    candidates = []
    # Native jobs are immediate children of the local Bees artifact directory.
    # Rank progress timestamps before reading the large frozen job documents.
    for file in (root / "artifacts/bees_native").glob("*/job.json"):
        if not UUID.fullmatch(file.parent.name):
            continue
        try:
            progress = owned_regular(file.parent / "progress.json")
            candidates.append((progress.stat().st_mtime_ns, file))
        except (OSError, ValueError):
            continue
    for _, file in sorted(candidates, reverse=True):
        try:
            job = json.loads(owned_regular(file).read_text())
            if (job.get("job_id") == file.parent.name and job.get("game_binary")
                    and job.get("training_script") and
                    (job.get("curriculum") or job.get("opponent_snapshot_interval"))):
                return file.parent, job
        except (OSError, ValueError, AttributeError):
            continue
    raise RuntimeError("No local Bees automatic-opponent training jobs found in " + str(root))


def owned_regular(file):
    if (file.is_symlink() or not file.is_file() or file.resolve() != file or
            file.stat().st_uid != os.getuid()):
        raise ValueError("Unavailable local observation artifact: " + str(file))
    return file


def boundary_identity(job_root, job, stage):
    # The immutable archive is the same one consumed by both opponent pools.
    # Do not use their mutable pin/exclusion/limit controls for observation.
    from bees_curriculum_opponents import read_json, SHA
    if type(stage) is not int or not 1 <= stage <= len(job["curriculum"]["stages"]):
        raise ValueError("Invalid completed curriculum stage.")
    folder = job_root / "curriculum-opponents" / f"stage-{stage:03d}"
    row = read_json(owned_regular(folder / "identity.json"), 4096)
    if (set(row) != {"completed_stage", "step", "model_sha256"} or
            row["completed_stage"] != stage or type(row["step"]) is not int or
            row["step"] < job["curriculum"]["stages"][stage - 1]["start_step"] or
            not isinstance(row["model_sha256"], str) or not SHA.fullmatch(row["model_sha256"])):
        raise ValueError("Invalid curriculum checkpoint identity.")
    model = owned_regular(folder / "model.onnx")
    if model.stat().st_size < 1:
        raise ValueError("Empty curriculum checkpoint model.")
    return {**row, "job_id": job["job_id"]}, model


def periodic_identity(job_root, job, step):
    from bees_curriculum_opponents import read_json, SHA
    if type(step) is not int or not 0 < step < 1000000000000:
        raise ValueError("Invalid periodic checkpoint step.")
    folder = job_root / "curriculum-opponents" / f"step-{step}"
    row = read_json(owned_regular(folder / "identity.json"), 4096)
    if (set(row) != {"completed_stage", "step", "model_sha256"} or
            row["completed_stage"] is not None or row["step"] != step or
            not isinstance(row["model_sha256"], str) or not SHA.fullmatch(row["model_sha256"])):
        raise ValueError("Invalid periodic checkpoint identity.")
    model = owned_regular(folder / "model.onnx")
    if model.stat().st_size < 1:
        raise ValueError("Empty periodic checkpoint model.")
    return {**row, "job_id": job["job_id"]}, model


def observation_checkpoints(root):
    try:
        job_root, job = latest_job(root)
    except RuntimeError:
        return []
    rows = []
    for stage in range(1, len((job.get("curriculum") or {}).get("stages", [])) + 1):
        try:
            row, _ = boundary_identity(job_root, job, stage)
        except (OSError, ValueError, KeyError, TypeError):
            # A removed or incomplete entry is not a selectable checkpoint.
            continue
        rows.append(row)
    for folder in (job_root / "curriculum-opponents").glob("step-*"):
        try:
            row, _ = periodic_identity(job_root, job, int(folder.name[5:]))
        except (OSError, ValueError, KeyError, TypeError):
            continue
        rows.append(row)
    return sorted(rows, key=lambda row: row["step"])


def historical_snapshot(root, checkpoint):
    if (not isinstance(checkpoint, dict) or
            set(checkpoint) != {"job_id", "completed_stage", "step", "model_sha256"} or
            not isinstance(checkpoint["job_id"], str) or not UUID.fullmatch(checkpoint["job_id"])):
        raise ValueError("Select a valid archived curriculum checkpoint.")
    job_root = root / "artifacts/bees_native" / checkpoint["job_id"]
    job = json.loads(owned_regular(job_root / "job.json").read_text())
    if job.get("job_id") != checkpoint["job_id"]:
        raise ValueError("Historical observation job identity changed.")
    if checkpoint["completed_stage"] is None:
        row, model = periodic_identity(job_root, job, checkpoint["step"])
    else:
        if not job.get("curriculum"):
            raise ValueError("Historical observation curriculum unavailable.")
        row, model = boundary_identity(job_root, job, checkpoint["completed_stage"])
    if row != checkpoint:
        raise ValueError("Historical observation checkpoint identity changed. Refresh the list.")
    return job, row, model


def request_live_snapshot(job_root, job):
    channel = job_root / "observe"
    if not channel.is_dir() or channel.is_symlink():
        raise RuntimeError("This run has no live observation channel. Start or resume it with the updated learner; alternatively select a saved stage.")
    request_path = channel / "request.json"
    response_path = channel / "response.json"
    request_id = uuid.uuid4().hex
    deadline = time.monotonic() + 120
    # The learner removes a request after publishing its response. Never
    # overwrite an outstanding request, including one from a closed observer.
    while request_path.exists():
        if time.monotonic() >= deadline:
            raise RuntimeError("The learner has not serviced the previous observation request.")
        time.sleep(0.25)
    with tempfile.TemporaryDirectory(prefix=".request-", dir=channel) as scratch:
        staged = Path(scratch) / "request.json"
        staged.write_text(json.dumps({"request_id": request_id,
                                      "run_id": job["lineage_root_id"],
                                      "purpose": "observe"}), encoding="utf-8")
        os.link(staged, request_path)
    print("Requesting the current in-memory learner network...", flush=True)
    while time.monotonic() < deadline:
        try:
            response = json.loads(owned_regular(response_path).read_text(encoding="utf-8"))
        except (OSError, ValueError):
            time.sleep(0.25)
            continue
        if response.get("request_id") != request_id or request_path.exists():
            time.sleep(0.25)
            continue
        if response.get("status") != "succeeded":
            raise RuntimeError("Live observation export failed: " + str(response.get("error")))
        if (response.get("run_id") != job["lineage_root_id"] or
                type(response.get("step")) is not int or response["step"] < 0 or
                response.get("model_path") != str(channel / "model.onnx") or
                not re.fullmatch(r"[a-f0-9]{64}", str(response.get("model_sha256", "")))):
            raise RuntimeError("Invalid live observation model identity.")
        return response["step"], owned_regular(channel / "model.onnx"), response["model_sha256"]
    raise RuntimeError("The active learner did not respond to the observation request. No older network was substituted.")


def latest_snapshot(job_root, job):
    receipt_path = job_root / "model.json"
    if receipt_path.is_file():
        receipt = json.loads(owned_regular(receipt_path).read_text(encoding="utf-8"))
        expected = job_root / "results" / job["lineage_root_id"] / "BeesRL1v1.onnx"
        if (receipt.get("job_id") != job["job_id"] or
                receipt.get("model") != str(expected) or
                type(receipt.get("steps_completed")) is not int or receipt["steps_completed"] < 0 or
                not re.fullmatch(r"[a-f0-9]{64}", str(receipt.get("sha256", "")))):
            raise RuntimeError("Invalid final model receipt.")
        return receipt["steps_completed"], owned_regular(expected), receipt["sha256"]
    return request_live_snapshot(job_root, job)


def prepare_snapshot(root, work, checkpoint=None, model_only=False):
    destination = work / "model.onnx"
    if checkpoint is not None:
        job, identity, model = historical_snapshot(root, checkpoint)
        stage, step = identity["completed_stage"], identity["step"]
        digest = identity["model_sha256"]
    else:
        job_root, job = latest_job(root)
        step, model, digest = latest_snapshot(job_root, job)
        # Derive the environment from the exported model's own step, not a
        # separately sampled progress file that can advance during export.
        stage = None
    from bees_curriculum_opponents import opponent_plan
    stages = opponent_plan(job)["stages"]
    if stage is None:
        stage = max((index for index, row in enumerate(stages, 1)
                     if row["start_step"] <= step), default=0)
    if not 1 <= stage <= len(stages):
        raise RuntimeError("Selected job has no valid environment.")
    scenario = stages[stage - 1]
    shutil.copyfile(model, destination)
    with destination.open("rb") as stream:
        digest_state = hashlib.sha256()
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest_state.update(block)
    if digest_state.hexdigest() != digest:
        raise RuntimeError("Observation model failed SHA-256 verification.")

    source = ("Periodic checkpoint" if checkpoint is not None and checkpoint["completed_stage"] is None
              else f"Stage {stage} checkpoint" if checkpoint is not None
              else f"Latest snapshot (stage {stage})" if job.get("curriculum") else "Latest snapshot")
    label = f"{source} | {step:,} steps"
    if model_only:
        print("Network 2 checkpoint:", step, "job:", job["job_id"], flush=True)
        return label

    args = []
    skip = False
    for arg in scenario["environment_args"]:
        if skip:
            skip = False
            continue
        if arg == "--bees-rl-arenas-per-env":
            skip = True
            continue
        if arg.startswith("--bees-rl-arenas-per-env="):
            continue
        if arg in ("--bees-rl-observe-visible-obstacles", "--bees-rl-observe-realtime"):
            continue
        args.append(arg)
    args += ["--bees-rl-arenas-per-env=1", "--bees-rl-observe-visible-obstacles",
             "--bees-rl-observe-realtime"]
    runtime = Path(job["training_script"]).parent
    if not runtime.is_dir() or not (runtime / "bees_continual_evaluate.py").is_file():
        raise RuntimeError("The selected job's pinned Python runtime is unavailable on this host.")
    print("Job:", job["job_id"],
          "\nModel checkpoint:", step, "\nCurriculum stage:", stage,
          "\nEnvironment:\n" + "\n".join(args), flush=True)
    return runtime, args, label, stage


def docker_command():
    probe = subprocess.run(["docker", "info"], stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL)
    if probe.returncode == 0:
        return ["docker"]
    print("Docker needs elevated permissions. Authenticate in this terminal.", flush=True)
    command("sudo", "-v")
    command("sudo", "docker", "info", stdout=subprocess.DEVNULL)
    return ["sudo", "docker"]


def port_available():
    with socket.socket() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("127.0.0.1", 5004))


# Omitted opponent retains the original self-play behavior. Explicit null
# selects the latest network, independently of the first selection.
SAME_NETWORK = object()


def observer(root, checkpoint=None, opponent_checkpoint=SAME_NETWORK, action_mode="stochastic"):
    require_closed_editor()
    if not os.access(EDITOR, os.X_OK):
        raise RuntimeError("Unity Editor not found: " + str(EDITOR))
    port_available()
    with tempfile.TemporaryDirectory(prefix="bees-observe-") as directory:
        work = Path(directory)
        runtime, args, primary_label, stage = prepare_snapshot(root, work, checkpoint)
        if opponent_checkpoint is not SAME_NETWORK and opponent_checkpoint != checkpoint:
            opponent_work = work / "opponent"
            opponent_work.mkdir()
            opponent_label = prepare_snapshot(root, opponent_work, opponent_checkpoint, model_only=True)
        else:
            opponent_label = primary_label
            print("Network 2: same verified checkpoint as network 1.", flush=True)
        editor_env = {**os.environ,
                      "BEES_OBSERVE_NETWORK_1": primary_label,
                      "BEES_OBSERVE_NETWORK_2": opponent_label,
                      "BEES_OBSERVE_STAGE": str(stage),
                      "BEES_OBSERVE_ACTION_MODE": action_mode}
        docker = docker_command()
        name = "bees-observe-" + str(os.getpid())
        # Copy this driver into the private session before the Hub checkout
        # can advance. Import evaluator code from the exact training runtime.
        script = work / "observe.py"
        shutil.copyfile(Path(__file__).resolve(), script)
        driver = None
        editor = None
        try:
            driver = subprocess.Popen([*docker, "run", "--rm", "--name", name,
                "--network", "host", "--user", f"{os.getuid()}:{os.getgid()}",
                "-e", f"PYTHONPATH={runtime}", "-e", "OMP_NUM_THREADS=1",
                "-e", "OPENBLAS_NUM_THREADS=1",
                "-v", f"{runtime}:{runtime}:ro", "-v", f"{work}:{work}:rw",
                IMAGE, "/opt/bees-venv/bin/python", "-B", str(script), "driver",
                "--root", str(work), "--action-mode", action_mode])
            # The driver marks readiness after importing and loading both ONNX
            # sessions. Wait until the editor listener actually owns port 5004
            # without opening a connection to its ML-Agents gRPC server.
            deadline = time.monotonic() + 120
            while True:
                if driver.poll() is not None:
                    raise RuntimeError("Observer inference exited before Unity could connect.")
                if (work / "ready").is_file():
                    try:
                        port_available()
                    except OSError:
                        break
                if time.monotonic() >= deadline:
                    raise RuntimeError("Observer inference did not open the Unity Editor port.")
                time.sleep(0.25)
            require_closed_editor()
            # Halifax's AMD/KDE OpenGL editor backend previously capped
            # Game View resolution; Vulkan resolved the same display issue.
            editor = subprocess.Popen([str(EDITOR), "-force-vulkan", "-projectPath", str(PROJECT),
                "-executeMethod", "BeesRlObserveLauncher.Begin",
                "--bees-rl-observe-stop-file=" + str(work / "stopped"), *args],
                env=editor_env)
            while driver.poll() is None and editor.poll() is None:
                if (work / "stopped").exists():
                    print("Unity Play mode stopped.", flush=True)
                    break
                time.sleep(0.25)
            if driver.poll() not in (None, 0):
                raise RuntimeError("Observer inference exited with code " + str(driver.returncode))
        finally:
            if driver is not None and driver.poll() is None:
                subprocess.run([*docker, "rm", "-f", name], check=False,
                               stdout=subprocess.DEVNULL)
                try:
                    driver.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    driver.terminate()
            # As in the original observer, leave the Editor available after
            # stopping Play mode. Close it before rebuilding.
    print("Observation ended. No training experience was submitted.", flush=True)


def drive(work, action_mode="stochastic"):
    from bees_continual_evaluate import (
        OnnxPolicy, _import_mlagents, _validate_environment_behaviors,
    )
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel

    UnityEnvironment, ActionTuple, _ = _import_mlagents()
    engine = EngineConfigurationChannel()
    engine.set_configuration_parameters(time_scale=1.0, capture_frame_rate=0)
    primary = work / "model.onnx"
    opponent = work / "opponent" / "model.onnx"
    def observe_policy(path):
        # Reuse the pinned evaluation runtime's input preparation, recurrent
        # state and action validation. ML-Agents exports both action variants.
        policy = OnnxPolicy(path, provider="CPUExecutionProvider", cpu_threads=1)
        if action_mode == "stochastic":
            names = ["continuous_actions", "discrete_actions"]
            if not set(names).issubset(policy.output_names):
                raise RuntimeError(f"{path.name} lacks stochastic ONNX outputs; choose deterministic observation.")
            policy._requested_outputs[:2] = names
        return policy

    policies = {0: observe_policy(primary),
                1: observe_policy(opponent if opponent.is_file() else primary)}
    print("Action mode:", action_mode, flush=True)
    print("Waiting for Unity Editor...", flush=True)
    (work / "ready").touch()
    env = UnityEnvironment(file_name=None, worker_id=0, no_graphics=False,
                           timeout_wait=600, side_channels=[engine])
    try:
        env.reset()
        teams = _validate_environment_behaviors(env.behavior_specs, "BeesRL1v1")
        for team, name in teams.items():
            policies[team].validate_behavior_spec(env.behavior_specs[name])
        print("Network 1 controls team 0; network 2 controls team 1. "
              "Bee/Human sides alternate by episode. Stop Play mode to finish.", flush=True)
        while True:
            for team, name in teams.items():
                decisions, terminals = env.get_steps(name)
                policy = policies[team]
                policy.forget(terminals.agent_id)
                if len(decisions):
                    env.set_actions(name, policy.actions(
                        decisions, env.behavior_specs[name], ActionTuple))
            env.step()
    finally:
        env.close()


# Unity rewrites these tracked files during editor import and observation.
# Render settings may also contain intentional local edits: save their exact
# contents in a named stash rather than deleting them or ignoring source drift.
UNITY_REBUILD_LOCAL_FILES = frozenset((
    "ML-Agents/Timers/RL 1v1 Training_timers.json",
    "Settings/UniversalRP.asset",
    "UniversalRenderPipelineGlobalSettings.asset",
))


def rebuild_local_changes(assets):
    raw = command("git", "-C", assets, "status", "--porcelain=v1", "-z",
                  "--untracked-files=no", "--no-renames",
                  capture_output=True).stdout
    generated = []
    unexpected = []
    for entry in raw.split(b"\0"):
        if not entry:
            continue
        status = entry[:2]
        name = os.fsdecode(entry[3:])
        if status == b" M" and name in UNITY_REBUILD_LOCAL_FILES:
            generated.append(name)
        else:
            unexpected.append(os.fsdecode(entry))
    if unexpected:
        raise RuntimeError("Unity checkout contains tracked changes requiring review:\n"
                           + "\n".join(unexpected))
    return generated


def rebuild(branch, node):
    require_closed_editor()
    if not re.fullmatch(r"[A-Za-z0-9._/-]{1,128}", branch) or ".." in branch or branch.startswith("-"):
        raise RuntimeError("Invalid approved release branch.")
    assets = PROJECT / "Assets"
    if not (assets / ".git").exists():
        raise RuntimeError("Bees Unity Assets checkout not found: " + str(assets))
    remote = command("git", "-C", assets, "remote", "get-url", "origin",
                     capture_output=True, text=True).stdout.strip()
    if not re.fullmatch(r"(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)allStackGit/Bees-Assets(?:\.git)?/?", remote, re.I):
        raise RuntimeError("Unity checkout origin is not the approved Bees-Assets repository.")
    rebuild_local_changes(assets)
    command("git", "-C", assets, "fetch", "origin", branch)
    require_closed_editor()
    generated = rebuild_local_changes(assets)
    if generated:
        print("Saving local Unity-generated changes before rebuilding:\n"
              + "\n".join(generated), flush=True)
        command("git", "-C", assets, "stash", "push", "--message",
                "Bees rebuild: local Unity import/observation changes", "--", *generated)
        saved = command("git", "-C", assets, "rev-parse", "refs/stash",
                        capture_output=True, text=True).stdout.strip()
        print("Preserved local changes in Git stash " + saved
              + " (git stash list). Building the fetched source without reapplying them.",
              flush=True)
    if rebuild_local_changes(assets):
        raise RuntimeError("Unity changed tracked files again during preparation. Close the editor and retry.")
    command("git", "-C", assets, "switch", "--detach", "FETCH_HEAD")
    command(node, "Training/bees_build_workers.js", "--platform", "both",
            "--unity-editor", EDITOR, "--install-root", INSTALL_ROOT, "--activate", cwd=assets)
    print("Worker release selected. The Hub agent adopts it at a safe idle boundary.",
          "\nThe Hub's normal release publisher updates its own checkout and services;",
          "\nno training process or service was stopped by this operation.", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("operation", choices=("observe", "rebuild", "driver", "list-checkpoints"))
    parser.add_argument("--root", type=Path)
    parser.add_argument("--branch")
    parser.add_argument("--checkpoint", type=json.loads)
    parser.add_argument("--opponent-checkpoint", type=json.loads, default=SAME_NETWORK)
    parser.add_argument("--action-mode", choices=("stochastic", "deterministic"), default="stochastic")
    parser.add_argument("--node", default="node")
    args = parser.parse_args()
    if args.operation == "rebuild":
        if not args.branch:
            parser.error("rebuild requires the approved branch")
        rebuild(args.branch, args.node)
    elif args.root is None or not args.root.is_absolute():
        parser.error("observation requires an absolute root")
    elif args.operation == "observe":
        observer(args.root, args.checkpoint, args.opponent_checkpoint, args.action_mode)
    elif args.operation == "list-checkpoints":
        print(json.dumps({"checkpoints": observation_checkpoints(args.root)}))
    else:
        drive(args.root, args.action_mode)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        print("Desktop operation interrupted.", flush=True)
        raise SystemExit(130)
    except Exception as error:
        print(f"Desktop operation failed: {type(error).__name__}: {error}", flush=True)
        raise SystemExit(1)
