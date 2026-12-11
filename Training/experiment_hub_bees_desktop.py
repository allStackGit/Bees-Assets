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


def prepare_snapshot(root, work):
    jobs = []
    # Only consider local native Bees jobs, not other projects or nested
    # copies of job.json in exported diagnostics.
    for file in root.rglob("job.json"):
        if not UUID.fullmatch(file.parent.name) or file.is_symlink():
            continue
        try:
            job = json.loads(file.read_text())
            progress = file.parent / "progress.json"
            if (job.get("job_id") == file.parent.name and job.get("game_binary")
                    and job.get("training_script") and job.get("curriculum")
                    and progress.is_file()):
                jobs.append((progress.stat().st_mtime_ns, file, job))
        except (OSError, ValueError, AttributeError):
            continue
    if not jobs:
        raise RuntimeError("No local Bees curriculum training jobs found in " + str(root))
    _, file, job = max(jobs, key=lambda item: item[0])
    progress = json.loads((file.parent / "progress.json").read_text())
    stage = int(progress["metrics"]["curriculum_stage"]["value"])
    if not 1 <= stage <= len(job["curriculum"]["stages"]):
        raise RuntimeError("Latest job has no valid current curriculum stage.")
    scenario = job["curriculum"]["stages"][stage - 1]
    snapshots = []
    base = file.parent / "checkpoint-evaluations"
    for pattern in ("completed/*/snapshot.json", "queued/*/snapshot.json",
                    "pending/snapshot.json"):
        for identity_file in base.glob(pattern):
            try:
                identity = json.loads(identity_file.read_text())
                if (type(identity["step"]) is int and identity["step"] >= 0
                        and re.fullmatch(r"[a-f0-9]{64}", identity["model_sha256"])
                        and (identity_file.parent / "model.onnx").is_file()):
                    snapshots.append((identity["step"], identity_file, identity))
            except (OSError, ValueError, KeyError, TypeError):
                continue
    destination = work / "model.onnx"
    for step, identity_file, identity in sorted(snapshots, key=lambda item: item[0], reverse=True):
        try:
            shutil.copyfile(identity_file.parent / "model.onnx", destination)
            digest_state = hashlib.sha256()
            with destination.open("rb") as model:
                for block in iter(lambda: model.read(1 << 20), b""):
                    digest_state.update(block)
            digest = digest_state.hexdigest()
            if digest == identity["model_sha256"]:
                break
        except OSError:
            continue
    else:
        raise RuntimeError("No verified published ONNX checkpoint found for " + job["job_id"])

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
    print("Job:", job["job_id"], "\nTraining steps:", progress["steps_completed"],
          "\nModel checkpoint:", step, "\nCurriculum stage:", stage,
          "\nEnvironment:\n" + "\n".join(args), flush=True)
    return runtime, args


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


def observer(root):
    require_closed_editor()
    if not os.access(EDITOR, os.X_OK):
        raise RuntimeError("Unity Editor not found: " + str(EDITOR))
    port_available()
    with tempfile.TemporaryDirectory(prefix="bees-observe-") as directory:
        work = Path(directory)
        runtime, args = prepare_snapshot(root, work)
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
                "--root", str(work)])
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
                "--bees-rl-observe-stop-file=" + str(work / "stopped"), *args])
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


def drive(work):
    from bees_continual_evaluate import (
        OnnxPolicy, _import_mlagents, _validate_environment_behaviors,
    )
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel

    UnityEnvironment, ActionTuple, _ = _import_mlagents()
    engine = EngineConfigurationChannel()
    engine.set_configuration_parameters(time_scale=1.0, capture_frame_rate=0)
    policies = {team: OnnxPolicy(work / "model.onnx", provider="CPUExecutionProvider")
                for team in (0, 1)}
    print("Waiting for Unity Editor...", flush=True)
    (work / "ready").touch()
    env = UnityEnvironment(file_name=None, worker_id=0, no_graphics=False,
                           timeout_wait=600, side_channels=[engine])
    try:
        env.reset()
        teams = _validate_environment_behaviors(env.behavior_specs, "BeesRL1v1")
        for team, name in teams.items():
            policies[team].validate_behavior_spec(env.behavior_specs[name])
        print("Both teams are using the saved model. Stop Play mode to finish.", flush=True)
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
    command(node, "Training/bees_build_workers.js", "--platform", "linux",
            "--unity-editor", EDITOR, "--install-root", INSTALL_ROOT, "--activate", cwd=assets)
    print("Worker release selected. The Hub agent adopts it at a safe idle boundary.",
          "\nThe Hub's normal release publisher updates its own checkout and services;",
          "\nno training process or service was stopped by this operation.", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("operation", choices=("observe", "rebuild", "driver"))
    parser.add_argument("--root", type=Path)
    parser.add_argument("--branch")
    parser.add_argument("--node", default="node")
    args = parser.parse_args()
    if args.operation == "rebuild":
        if not args.branch:
            parser.error("rebuild requires the approved branch")
        rebuild(args.branch, args.node)
    elif args.root is None or not args.root.is_absolute():
        parser.error("observation requires an absolute root")
    elif args.operation == "observe":
        observer(args.root)
    else:
        drive(args.root)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        print("Desktop operation interrupted.", flush=True)
        raise SystemExit(130)
    except Exception as error:
        print(f"Desktop operation failed: {type(error).__name__}: {error}", flush=True)
        raise SystemExit(1)
