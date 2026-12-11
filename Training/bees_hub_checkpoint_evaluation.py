"""Asynchronous, immutable Bees checkpoint evaluation under the owning Hub job.

The learner publishes completed ONNX exports, not an in-flight optimizer.
Each scheduled model is staged atomically in a durable FIFO. Evaluation owns
one pending snapshot at a time and never blocks the optimizer.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sys
import time
import uuid

ENV = "BEES_HUB_CHECKPOINT_EVALUATION"
SHA = re.compile(r"^[a-f0-9]{64}$")


def validate_schedule(schedule, profile, matches, case_count=None):
    required = {
        "every_n_checkpoints", "min_seconds", "include_baseline", "include_final",
        "cpu_threads", "stop_min_trials", "stop_min_success_rate",
    }
    if (not isinstance(schedule, dict) or
        not required <= set(schedule) <= required | {"stop_on_regression", "external"} or
        type(schedule.get("external", False)) is not bool or
        type(schedule.get("stop_on_regression", False)) is not bool or
        (schedule.get("stop_on_regression") and not schedule["include_final"])):

        raise ValueError("Invalid frozen Bees checkpoint evaluation schedule.")
    cases = case_count if profile == "design-v1" else {"scripted-maps-v1": 4, "scripted-coverage-v2": 48}.get(profile)
    if profile == "design-v1" and (type(cases) is not int or not 1 <= cases <= 8):
        raise ValueError("Invalid frozen Bees evaluation opponent count.")
    if cases is None or (
        type(schedule["every_n_checkpoints"]) is not int
        or not 1 <= schedule["every_n_checkpoints"] <= 1000000
        or type(schedule["min_seconds"]) is not int
        or not 0 <= schedule["min_seconds"] <= 604800
        or type(schedule["cpu_threads"]) is not int
        or not 1 <= schedule["cpu_threads"] <= 64
        or any(type(schedule[k]) is not bool for k in ("include_baseline", "include_final"))
    ):
        raise ValueError("Invalid Bees checkpoint evaluation cadence.")
    trials, rate = schedule["stop_min_trials"], schedule["stop_min_success_rate"]
    if trials is None and rate is None:
        return
    if (type(trials) is not int or not 1 <= trials <= cases * matches
        or type(rate) not in (int, float) or not 0 < rate <= 1
        or not schedule["include_final"]):
        raise ValueError("Invalid Bees independent evaluation threshold.")


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1048576), b""):
            value.update(block)
    return value.hexdigest()



def queued_snapshots(root):
    queue = root / "queued"
    return sorted(queue.iterdir()) if queue.is_dir() else []


def snapshot_identity(directory):
    file = directory / "snapshot.json"
    if (directory.is_symlink() or not directory.is_dir() or
        file.is_symlink() or not file.is_file() or file.stat().st_size > 4096):
        raise ValueError("Invalid queued Bees checkpoint identity.")
    identity = json.loads(file.read_text(encoding="utf-8"))
    sha, step = identity.get("model_sha256"), identity.get("step")
    if (identity.get("schema_version") != 1 or type(step) is not int or step < 0 or
        not isinstance(sha, str) or SHA.fullmatch(sha) is None):
        raise ValueError("Invalid queued Bees checkpoint identity.")
    return sha, step


def promote_next_snapshot(root):
    pending = root / "pending"
    if pending.exists():
        return
    for snapshot in queued_snapshots(root):
        sha, step = snapshot_identity(snapshot)
        if snapshot.name != f"{step:020d}-" + sha:
            raise ValueError("Queued Bees checkpoint name differs from its identity.")
        if (root / "completed" / sha).is_dir():
            shutil.rmtree(snapshot)
            continue
        snapshot.rename(pending)
        break


def record_evaluation_failure(directory, sha, step, reason):
    failure = {
        "schema_version": 1, "model_sha256": sha,
        "steps_completed": step,
        "attempted_at": datetime.now(timezone.utc).isoformat(
            timespec="milliseconds").replace("+00:00", "Z"),
        "reason": " ".join(str(reason).split())[:160] or "Evaluation failed",
    }
    temporary = directory / ("failure-" + uuid.uuid4().hex + ".tmp")
    with temporary.open("x", encoding="utf-8") as stream:
        json.dump(failure, stream, sort_keys=True)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    temporary.rename(directory / "failure.json")


def archive_pending(root, success, reason=""):
    pending = root / "pending"
    sha, step = snapshot_identity(pending)
    if success:
        destination = root / "completed" / sha
        if destination.exists():
            shutil.rmtree(pending)
        else:
            pending.rename(destination)
    else:
        record_evaluation_failure(pending, sha, step, reason)
        pending.rename(root / "failed" / (sha + "-" + uuid.uuid4().hex))


def queue_final(root, receipt):
    """Queue the verified final ONNX after PPO has stopped, without waiting."""
    sha, step = receipt["sha256"], receipt["steps_completed"]
    source = Path(receipt["model"])
    if (SHA.fullmatch(sha) is None or type(step) is not int or step < 0 or
        source.is_symlink() or not source.is_file() or digest(source) != sha):
        raise ValueError("Final Bees checkpoint cannot be queued.")
    identity = {"schema_version": 1, "step": step, "model_sha256": sha}
    temporary = root / (".final-" + uuid.uuid4().hex)
    temporary.mkdir(mode=0o700)
    try:
        # The receipt seals the job's final policy; no subsequent learner
        # writes to this owner. Preserve the same bytes without another write.
        try:
            os.link(source, temporary / "model.onnx")
        except OSError:
            shutil.copyfile(source, temporary / "model.onnx")
        if digest(temporary / "model.onnx") != sha:
            raise ValueError("Final Bees model changed during queueing.")
        (temporary / "snapshot.json").write_text(
            json.dumps(identity, sort_keys=True) + "\n", encoding="utf-8")
        marker = root / (".final-request-" + uuid.uuid4().hex)
        marker.write_text(json.dumps(identity, sort_keys=True) + "\n", encoding="utf-8")
        marker.rename(root / "final-request.json")
        destination = root / "queued" / (f"{step:020d}-" + sha)
        if not destination.exists():
            temporary.rename(destination)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)


def finalize_external_candidate(root, job):
    """Preserve the previous verified candidate export contract."""
    marker = root / "checkpoint-evaluations" / "final-request.json"
    if (not marker.is_file() or (root / "policy-candidate").is_dir() or
        (marker.parent / "candidate-export-error.json").exists()):
        return
    identity = json.loads(marker.read_text(encoding="utf-8"))
    receipt = json.loads((root / "model.json").read_text(encoding="utf-8"))
    sha = identity.get("model_sha256")
    if (not isinstance(sha, str) or SHA.fullmatch(sha) is None or
        receipt.get("sha256") != sha or receipt.get("steps_completed") != identity.get("step")):
        raise ValueError("External final evaluation identity changed.")
    completed = marker.parent / "completed" / sha
    if not (completed / "summary.json").is_file():
        return
    evaluation_root = root / "evaluations"
    if not evaluation_root.exists():
        temporary = root / (".final-evaluation-" + uuid.uuid4().hex)
        try:
            shutil.copytree(completed, temporary,
                            ignore=shutil.ignore_patterns("model.onnx", "snapshot.json"))
            temporary.rename(evaluation_root)
        finally:
            if temporary.exists():
                shutil.rmtree(temporary)
    from experiment_hub_bees_native_train import publish_policy_candidate
    try:
        publish_policy_candidate(root, job)
    except (OSError, RuntimeError, ValueError) as error:
        temporary = marker.parent / (".candidate-error-" + uuid.uuid4().hex)
        temporary.write_text(json.dumps({"reason": str(error)[:160]}) + "\n", encoding="utf-8")
        temporary.rename(marker.parent / "candidate-export-error.json")
        print("[Bees Hub evaluation] Candidate export failed: " + str(error), file=sys.stderr, flush=True)


def install_checkpoint_publisher():
    raw = os.environ.get(ENV)
    if not raw:
        return None
    config = json.loads(raw)
    from bees_curriculum_opponents import ENV as CURRICULUM_ENV, freeze_evaluation_context
    automatic = json.loads(os.environ[CURRICULUM_ENV]) if os.environ.get(CURRICULUM_ENV) else None
    root = Path(config["root"])
    schedule = config["schedule"]
    validate_schedule(schedule, config["profile"], config["matches"], config.get("case_count"))
    if not root.is_absolute() or root.resolve() != root or not root.is_dir():
        raise ValueError("Invalid private checkpoint evaluation root.")
    from mlagents.trainers.trainer.rl_trainer import RLTrainer
    original_checkpoint = RLTrainer._checkpoint
    from mlagents.trainers.poca.trainer import POCATrainer
    # Bees installs a concrete optimized POCA advance before this publisher.
    # Wrapping RLTrainer.advance misses the actual optimizer execution path.
    original_advance = POCATrainer.advance
    last_step = None
    saves = 0
    last_published = -float("inf")
    baseline = schedule["include_baseline"]

    def publish(trainer, step, exported=None, initial=False):
        nonlocal last_published
        if not initial and time.monotonic() - last_published < schedule["min_seconds"]:
            return
        temporary = root / (".snapshot-" + uuid.uuid4().hex)
        temporary.mkdir(mode=0o700)
        try:
            model = temporary / "model.onnx"
            if exported is None:
                # First trajectory boundary, before this run's first update.
                trainer.model_saver.export(str(temporary / "model"), trainer.brain_name)
            else:
                if exported.is_symlink() or not exported.is_file():
                    raise RuntimeError("Completed checkpoint lacks an ONNX export.")
                if os.environ.get("BEES_NATIVE_CHECKPOINT_STORAGE") == "1":
                    # The native saver publishes by atomic replacement, so
                    # same-step final saves cannot overwrite a queued inode.
                    try:
                        os.link(exported, model)
                    except OSError:
                        shutil.copyfile(exported, model)
                else:
                    shutil.copyfile(exported, model)
            if not model.is_file() or model.is_symlink() or model.stat().st_size < 1:
                raise RuntimeError("Empty Bees checkpoint export.")
            sha = digest(model)
            if not initial and (root / "completed" / sha).exists():
                return
            identity = {"schema_version": 1, "step": step, "model_sha256": sha}
            if automatic and automatic["limits"]["evaluation"]:
                identity["evaluation_context_sha256"] = freeze_evaluation_context(
                    Path(automatic["root"]), automatic["curriculum"], automatic["limits"], step, temporary)
            (temporary / "snapshot.json").write_text(
                json.dumps(identity, sort_keys=True) + "\n", encoding="utf-8")
            if initial:
                # Retain the starting model even if the benchmark fails or
                # the job is stopped. Never overwrite an existing baseline.
                baseline_dir = root / "baseline"
                if baseline_dir.exists():
                    raise RuntimeError("Starting checkpoint already exists.")
                baseline_temporary = root / (".baseline-" + uuid.uuid4().hex)
                try:
                    shutil.copytree(temporary, baseline_temporary)
                    baseline_temporary.rename(baseline_dir)
                finally:
                    if baseline_temporary.exists():
                        shutil.rmtree(baseline_temporary)
            # Queue keys preserve chronological order and immutable model identity.
            destination = root / "queued" / (f"{step:020d}-" + sha)
            if not destination.exists():
                temporary.rename(destination)
            last_published = time.monotonic()
            print(f"[Bees Hub evaluation] Published {sha[:12]} at step {step}.", flush=True)
        finally:
            if temporary.exists():
                shutil.rmtree(temporary)

    def maybe_publish(trainer, step, exported=None):
        try:
            publish(trainer, step, exported)
        except (OSError, RuntimeError, ValueError) as error:
            print("[Bees Hub evaluation] Snapshot unavailable: " + str(error),
                  file=sys.stderr, flush=True)

    def checkpoint(self):
        nonlocal last_step, saves
        result = original_checkpoint(self)
        step = int(result.steps)
        if step != last_step:
            last_step = step
            saves += 1
            if saves % schedule["every_n_checkpoints"] == 0:
                maybe_publish(self, step, Path(result.file_path))
        return result

    def advance(self):
        nonlocal baseline
        if baseline and self.policy is not None:
            # This wraps the concrete optimized POCA path, before trajectories
            # or optimizer updates. An initialized fresh run is exactly step 0.
            publish(self, int(self.get_step), initial=True)
            baseline = False
        return original_advance(self)

    RLTrainer._checkpoint = checkpoint
    POCATrainer.advance = advance

    def restore():
        RLTrainer._checkpoint = original_checkpoint
        POCATrainer.advance = original_advance

    return restore



def evaluate_case(task):
    """Each match group gets a private player, communicator port and RNG."""
    job, pending, sha, index, case, shard = task
    from experiment_hub_bees_native_train import (
        benchmark_recipe, collect_benchmark, benchmark_build_id, evaluation_opponent,
    )
    from bees_experiment_benchmark import evaluate
    from bees_unity_worker_runtime import StagedUnityPlayer
    from bees_unity_port_reservation import reserve_base_port
    root = pending.parent.parent
    os.environ.update({"BEES_HUB_EVAL_THREADS": "1", "OMP_NUM_THREADS": "1",
                       "MKL_NUM_THREADS": "1", "OPENBLAS_NUM_THREADS": "1"})
    port, lock = reserve_base_port(root, job["job_id"] + f"-evaluation-{index}-{shard}", 1)
    player = None
    try:
        player = StagedUnityPlayer(Path(job["game_binary"]), root)
        binary = player.start(job.get("game_payload_sha256"))
        label, _, _, opponent = case
        recipe = benchmark_recipe(pending, job, case, index, shard)
        report = evaluate(recipe, pending / "model.onnx", evaluation_opponent(job, opponent),
                          binary, benchmark_build_id(job), job["job_id"], pending,
                          candidate_sha256=sha, base_port=port, outcomes_only=True)
        return collect_benchmark(pending, report, job, label, opponent, sha, shard)
    finally:
        try:
            if player is not None:
                player.close()
        finally:
            lock.close()


def run_external(job_file, workers):
    """One independently leased Docker invocation owns one queued candidate."""
    from experiment_hub_bees_native_train import inspect_job, evaluation_cases, MATCH_SHARDS_PER_CASE
    job = inspect_job(job_file, evaluation_only=True)
    if not job.get("evaluation_schedule", {}).get("external", False):
        raise ValueError("This job did not authorize independent checkpoint evaluation.")
    groups = len(evaluation_cases(job)) * min(MATCH_SHARDS_PER_CASE, job["evaluation_matches"])
    if not 1 <= workers <= groups:
        raise ValueError("External evaluator worker count exceeds its frozen match group count.")
    root = job_file.parent / "checkpoint-evaluations"
    # An interrupted Docker invocation can leave a private pending snapshot.
    # The coordinator has already verified that its old container is absent.
    # Retire the attempt before a new checkpoint starts.
    if (root / "pending").is_dir():
        archive_pending(root, (root / "pending" / "summary.json").is_file(),
                        "Previous independent evaluator exited before writing a summary.")
    promote_next_snapshot(root)
    if not (root / "pending").is_dir():
        finalize_external_candidate(job_file.parent, job)
        return 0
    try:
        evaluate_pending(job_file, workers=workers)
    except Exception as error:
        archive_pending(root, False, error)
        print("[Bees Hub evaluation] Independent checkpoint failed: " + str(error),
              file=sys.stderr, flush=True)
        return 1
    archive_pending(root, True)
    finalize_external_candidate(job_file.parent, job)
    return 0


def evaluate_pending(job_file, workers=1):
    from experiment_hub_bees_native_train import (
        inspect_job, evaluation_cases, benchmark_recipe, collect_benchmark,
        benchmark_build_id, evaluation_opponent, MATCH_SHARDS_PER_CASE,
    )
    from bees_experiment_benchmark import evaluate
    from bees_unity_worker_runtime import StagedUnityPlayer
    from bees_unity_port_reservation import reserve_base_port

    job = inspect_job(job_file, evaluation_only=True)
    schedule = job.get("evaluation_schedule")
    if schedule is None:
        raise ValueError("Checkpoint evaluator is not authorized by this job.")
    root = job_file.parent
    pending = root / "checkpoint-evaluations" / "pending"
    identity, model = pending / "snapshot.json", pending / "model.onnx"
    if (pending.resolve() != pending or not pending.is_dir()
        or identity.is_symlink() or not identity.is_file() or identity.stat().st_size > 4096
        or model.is_symlink() or not model.is_file()):
        raise ValueError("Missing immutable checkpoint evaluation inputs.")
    snapshot = json.loads(identity.read_text(encoding="utf-8"))
    sha, step = snapshot.get("model_sha256"), snapshot.get("step")
    if (snapshot.get("schema_version") != 1 or not isinstance(sha, str)
        or SHA.fullmatch(sha) is None or digest(model) != sha
        or type(step) is not int or step < 0):
        raise ValueError("Invalid immutable checkpoint evaluation identity.")
    from bees_curriculum_opponents import effective_evaluation_job
    job = effective_evaluation_job(job, pending, step, sha)
    os.environ["BEES_HUB_EVAL_THREADS"] = str(schedule["cpu_threads"])
    lock = None
    player = None
    try:
        cases = evaluation_cases(job)
        observed = []
        started = time.monotonic()
        if schedule.get("external", False):
            import multiprocessing
            from concurrent.futures import ProcessPoolExecutor
            group_count = min(MATCH_SHARDS_PER_CASE, job["evaluation_matches"])
            tasks = [(job, pending, sha, index, case, shard)
                     for index, case in enumerate(cases)
                     for shard in range(group_count)]
            # Fixed groups and seeds are independent of the process count.
            # Preserve original per-case totals and every immutable proof.
            grouped = []
            with ProcessPoolExecutor(max_workers=min(workers, len(tasks)),
                                     mp_context=multiprocessing.get_context("spawn")) as pool:
                for index, item in enumerate(pool.map(evaluate_case, tasks)):
                    grouped.append(item)
                    if len(grouped) == group_count:
                        observed.append({
                            "case": item["case"], "opponent": item["opponent"],
                            "groups": grouped,
                            **{key: sum(group[key] for group in grouped)
                               for key in ("matches", "wins", "draws", "losses", "timeouts")},
                            **({"faction_outcomes": {
                                faction: {key: sum(group["faction_outcomes"][faction][key] for group in grouped)
                                          for key in ("matches", "wins", "draws", "losses", "timeouts")}
                                for faction in ("bee", "human")
                            }} if job.get("evaluation_definition", {}).get("faction_balanced") is True else {}),
                        })
                        grouped = []
                    print(f"[Bees Hub evaluation] Checkpoint {step}: {index+1}/{len(tasks)} match groups complete.",
                          flush=True)
        else:
            port, lock = reserve_base_port(root, job["job_id"] + "-evaluation", 1)
            player = StagedUnityPlayer(Path(job["game_binary"]), root)
            binary = player.start(job.get("game_payload_sha256"))
            for index, case in enumerate(cases):
                label, _, _, opponent = case
                recipe = benchmark_recipe(pending, job, case, index)
                report = evaluate(recipe, model, evaluation_opponent(job, opponent), binary,
                                  benchmark_build_id(job), job["job_id"], pending,
                                  candidate_sha256=sha, base_port=port, outcomes_only=True)
                observed.append(collect_benchmark(pending, report, job, label, opponent, sha))
                print(f"[Bees Hub evaluation] Checkpoint {step}: {index+1} cases complete.",
                      flush=True)
        if digest(model) != sha:
            raise RuntimeError("Checkpoint bytes changed during evaluation.")
        summary = {
            "schema_version": 1, "job_id": job["job_id"],
            "profile": job["evaluation_profile"], "model_sha256": sha,
            "steps_completed": step, "case_count": len(observed), "cases": observed,
            **{"total_" + key: sum(item[key] for item in observed)
               for key in ("matches", "wins", "draws", "losses", "timeouts")},
        }
        temporary = pending / "summary.tmp"
        with temporary.open("x", encoding="utf-8") as stream:
            json.dump(summary, stream, sort_keys=True, indent=2)
            stream.write("\n")
        temporary.rename(pending / "summary.json")
        print(f"[Bees Hub evaluation] Evaluated step {step} in {time.monotonic()-started:.2f}s.",
              flush=True)
        return 0
    finally:
        try:
            if player is not None:
                player.close()
        finally:
            if lock is not None:
                lock.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--job", required=True, type=Path)
    parser.add_argument("--external", action="store_true")
    parser.add_argument("--workers", type=int, default=1)
    arguments = parser.parse_args()
    try:
        sys.exit(run_external(arguments.job.absolute(), arguments.workers)
                 if arguments.external else evaluate_pending(arguments.job.absolute()))
    except (OSError, RuntimeError, ValueError) as exc:
        print("[Bees Hub evaluation] " + str(exc), file=sys.stderr, flush=True)
        sys.exit(2)
