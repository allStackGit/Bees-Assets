#!/usr/bin/env python3
"""Evaluate one running TinyBrains dispatch on a separately scheduled CPU worker."""

import argparse
import hashlib
import http.client
import json
import os
import re
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

from experiment_hub_eval_io import read_bounded, SHA256, suite_digest
from experiment_hub_eval_poll import (
    final_checkpoint, poll_checkpoint, poll_batch, run_serialized_evaluator,
    targets, awaits_archive_ack, passed_receipt, completed_recently)
from experiment_hub_tinybrains_evaluate import SUITE_ID, UUID, evaluate_with_metrics, read_suite, suite_trials
from experiment_hub_tinybrains_runtime import configure_engine

CHECKPOINT = re.compile(r"update-([0-9]{6,8})\.pt")


def checkpoint_update(file):
    # The trusted persistent trainer reads this same checkpoint format
    # during restart. The evaluator only inspects its update number;
    # evaluation itself still uses a separate immutable private copy.
    import torch
    try:
        state = torch.load(file, map_location="cpu", weights_only=False)
    except Exception as error:
        # Training may be replacing the file at the scheduled poll instant.
        # Retry after the next checkpoint without changing the trainer.
        raise ValueError("TinyBrains checkpoint update is not readable yet.") from error
    update = state.get("update") if isinstance(state, dict) else None
    if type(update) is not int or not 1 <= update <= 2**53 - 1:
        raise ValueError("TinyBrains checkpoint has no valid PPO update identity.")
    return update


def latest_numbered_checkpoint(artifact_root, job):
    identity = job["job_id"]
    # A continuation writes new checkpoints in its own job directory.
    if not UUID.fullmatch(identity) or not UUID.fullmatch(job["artifact_lineage_root_id"]):
        raise ValueError("Invalid TinyBrains artifact lineage.")
    directory = artifact_root / identity
    if directory.resolve() != directory:
        raise ValueError("TinyBrains artifact directory is redirected.")
    if not directory.is_dir():
        return None
    # The installed persistent TinyBrains trainer owns self-play/latest.pt,
    # not job/latest.pt or job/update-N.pt. Its checkpoint includes an
    # absolute PPO update; normalize to the Hub job's relative update axis.
    active = directory / "self-play" / "latest.pt"
    if active.exists():
        start_file = directory / "hub-start-update.json"
        if (active.resolve(strict=True) != active or not active.is_file() or
            start_file.resolve(strict=True) != start_file or
            not start_file.is_file()):
            raise ValueError("TinyBrains persistent checkpoint identity is redirected.")
        start = json.loads(read_bounded(start_file, 4096))["update"]
        if type(start) is not int or not 1 <= start <= 2**53 - 1:
            raise ValueError("TinyBrains imported starting update is invalid.")
        update = checkpoint_update(active)
        if update < start:
            raise ValueError("TinyBrains checkpoint predates the verified starting update.")
        return update, active, update - start
    # The standard Windows/Linux adapter instead writes job/latest.pt and
    # records the job's update counter directly. Keep both layouts working.
    standard = directory / "latest.pt"
    if standard.exists():
        if standard.resolve(strict=True) != standard or not standard.is_file():
            raise ValueError("TinyBrains checkpoint is redirected or unavailable.")
        update = checkpoint_update(standard)
        return update, standard, update
    latest = None
    for file in directory.iterdir():
        match = CHECKPOINT.fullmatch(file.name)
        if match and (update := int(match[1])) > 0 and (latest is None or update > latest[0]):
            latest = update, file
    if latest and (latest[1].resolve(strict=True) != latest[1] or not latest[1].is_file()):
        raise ValueError("TinyBrains checkpoint is redirected or unavailable.")
    return latest


def publish_map_breakdown(root, job, checkpoint_digest, suite, details):
    """Atomically retain observation-only per-board outcomes beside the receipt.

    A map report is never scoring, Stop, or checkpoint-promotion authority.
    Readers must compare every identity against the current accepted receipt,
    because monitoring can replace a dispatch's latest checkpoint.
    """
    dispatch = job.get("dispatch_id")
    if (not isinstance(dispatch, str) or not UUID.fullmatch(dispatch)
            or not SHA256.fullmatch(checkpoint_digest)
            or details["trials"] != suite_trials(suite)
            or not isinstance(details.get("maps"), list)
            or len(details["maps"]) != len(suite["maps"])):
        raise ValueError("Incomplete historical TinyBrains per-map identity.")
    report = {
        "schema_version": 1, "job_id": job["job_id"],
        "dispatch_id": dispatch, "suite_id": suite["suite_id"],
        "suite_sha256": suite_digest(suite),
        "checkpoint_sha256": checkpoint_digest,
        "trials": details["trials"], "successes": details["successes"],
        "maps": details["maps"],
        "opponents": details.get("opponents", []),
    }
    encoded = (json.dumps(report, separators=(",", ":"), allow_nan=False) + "\n").encode()
    if len(encoded) > 32768:
        raise ValueError("TinyBrains per-map/opponent report exceeds 32 KiB.")
    destination = root / f"{dispatch}.{suite['suite_id']}.maps.json"
    fd, pending = tempfile.mkstemp(prefix=".tinybrains-map-results-", dir=root)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(encoded)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(pending, destination)
    finally:
        Path(pending).unlink(missing_ok=True)


def publish_queue_snapshot(args, suites, checkpoint_candidates):
    """Read-only view of the same saved checkpoints the poller can consume.

    The cursor and receipts remain authoritative. A snapshot is not a
    reservation and can become stale as training saves more checkpoints.
    Never hash or load every retained checkpoint merely to render the UI.
    """
    ids = sorted(suite["suite_id"] for suite in suites)
    definitions = {suite["suite_id"]: suite_digest(suite) for suite in suites}
    trials = {suite["suite_id"]: suite_trials(suite) for suite in suites}
    if len(ids) == 1:
        identity = definitions[ids[0]]
        state = args.scratch / f"tinybrains-evaluation-{args.machine}.{ids[0]}.json"
    else:
        identity = hashlib.sha256(json.dumps(definitions, sort_keys=True).encode()).hexdigest()
        state = args.scratch / f"tinybrains-evaluation-{args.machine}.batch-{identity[:20]}.json"
    try:
        prior = json.loads(read_bounded(state, 131072))
        if prior["suite_sha256"] != identity:
            raise ValueError("Evaluation cursor definition differs from the approved suite.")
    except FileNotFoundError:
        prior = {"dispatches": {}}
    live = {sid: targets(args.port, args.machine, sid, "tinybrains",
                         args.hub_host) for sid in ids}
    order = list(dict.fromkeys([*prior["dispatches"], *live[ids[0]]]))
    rows = []
    for dispatch in order:
        if any(dispatch not in live[sid] for sid in ids):
            continue
        jobs = [live[sid][dispatch] for sid in ids]
        if (not UUID.fullmatch(dispatch) or any(
                set(job.get("required_suite_ids", [sid])) != set(ids)
                or job["job_id"] != jobs[0]["job_id"]
                or job.get("suite_sha256", definitions[sid]) != definitions[sid]
                for sid, job in zip(ids, jobs))):
            continue
        job = jobs[0]
        row = {"job_id": job["job_id"], "dispatch_id": dispatch,
               "pending_count": None, "checkpoints": [], "state": "waiting"}
        rows.append(row)
        try:
            cadence = job.get("every_n_checkpoints", 1)
            if type(cadence) is not int or not 1 <= cadence <= 1000000:
                raise ValueError("Invalid checkpoint evaluation cadence.")
            if any(item.get("every_n_checkpoints", 1) != cadence for item in jobs):
                raise ValueError("Inconsistent same-checkpoint evaluation cadence.")
            if any(trials[sid] < live[sid][dispatch]["min_trials"] for sid in ids):
                raise ValueError("Suite has fewer games than the frozen policy requires.")
            previous = prior["dispatches"].get(dispatch, 0)
            if type(previous) is not int or previous < 0:
                raise ValueError("Invalid evaluator cursor.")
            awaiting = any(awaits_archive_ack(
                args.receipt_root / f"{dispatch}.{sid}.json", item, sid, definitions[sid])
                for sid, item in zip(ids, jobs))
            pending = prior.get("pending_receipt") or prior.get("pending_receipts") or []
            if isinstance(pending, dict):
                pending = [pending]
            publishing = any(item.get("receipt", {}).get("dispatch_id") == dispatch
                             for item in pending)
            complete = all(passed_receipt(
                args.receipt_root / f"{dispatch}.{suite['suite_id']}.json", dispatch,
                {**suite, "trials": trials[suite["suite_id"]]},
                live[suite["suite_id"]][dispatch], definitions[suite["suite_id"]])
                for suite in suites)
            if complete and (not job.get("monitor_only") or
                             "final_checkpoint_sha256" in job):
                candidates = []
            else:
                candidates = checkpoint_candidates(job, previous, cadence)
            planned = []
            cursor = previous
            for update, file, *coordinate in candidates:
                final = update == 10**16 and "final_checkpoint_sha256" in job
                step = (coordinate[0] if coordinate else
                        job.get("final_steps_completed") if final else update)
                if not final:
                    if update <= cursor or (cursor > 0 and update - cursor < cadence):
                        continue
                    if (cursor == 0 and not any(item.get("archived_evaluation") for item in jobs)
                            and job.get("include_baseline", True) is False):
                        cursor = update
                        continue
                cursor = update
                planned.append({"steps_completed": step, "final": final,
                                "checkpoint": file.name,
                                "absolute_update": None if final else update})
            row["pending_count"] = len(planned)
            row["checkpoints"] = planned[:64]
            if awaiting or publishing:
                row["state"] = "awaiting_archive" if awaiting else "publishing_receipt"
            elif planned:
                interval = job.get("min_minutes_between_evaluations")
                throttled = (not planned[0]["final"] and interval is not None and
                    any(completed_recently(args.receipt_root / f"{dispatch}.{sid}.json",
                                           dispatch, sid, definitions[sid], interval)
                        for sid in ids))
                row["state"] = "cadence_wait" if throttled else "queued"
            else:
                row["state"] = "waiting_checkpoint"
        except (OSError, ValueError, TypeError, KeyError) as error:
            row["state"] = "unavailable"
            row["reason"] = str(error)[:180]
    report = {"schema_version": 1, "scheduler_suites": ids,
              "observed_at": datetime.now(timezone.utc).isoformat(timespec="milliseconds"),
              "total_jobs": len(rows), "jobs": rows[:128]}
    destination = args.scratch / f"queue-{args.machine}.{'+'.join(ids)}.json"
    fd, pending = tempfile.mkstemp(prefix=".evaluation-queue-", dir=args.scratch)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            json.dump(report, stream, separators=(",", ":"), allow_nan=False)
        os.replace(pending, destination)
    finally:
        Path(pending).unlink(missing_ok=True)


def poll(args, suites):
    last_queue_poll = None

    def refresh_queue():
        nonlocal last_queue_poll
        now = time.monotonic()
        if last_queue_poll is not None and now - last_queue_poll < 60:
            return
        last_queue_poll = now
        try:
            publish_queue_snapshot(args, suites, checkpoint_candidates)
        except (OSError, RuntimeError, ValueError, TypeError, KeyError, http.client.HTTPException) as error:
            print(f"TinyBrains evaluation queue snapshot unavailable: {error}", file=sys.stderr)

    def verify_frozen(file, checkpoint):
        # Terminal snapshots already have a final-model SHA-256 pin.
        # Running snapshots also need to prove that their update coordinate
        # still matches the independently copied model bytes.
        if checkpoint[0] != 10**16 and checkpoint_update(file) != checkpoint[0]:
            raise ValueError("TinyBrains checkpoint advanced during private copy; retry a stable snapshot.")

    def evaluated(job, file, digest, work, suite):
        # Derive the actual coordinate from the private immutable model,
        # not the mutable latest.pt or current training progress.
        relative_update = None
        try:
            absolute_update = checkpoint_update(file)
            start_file = args.artifact_root / job["job_id"] / "hub-start-update.json"
            if start_file.is_file() and start_file.resolve(strict=True) == start_file:
                start = json.loads(read_bounded(start_file, 4096))["update"]
                if type(start) is int and 0 <= start <= absolute_update:
                    relative_update = absolute_update - start
            elif not start_file.exists():
                relative_update = absolute_update
        except (OSError, ValueError, TypeError, KeyError):
            pass
        # Observation-only marker, never an evaluation receipt or queue
        # cursor. Its lifetime is scoped to actual checkpoint evaluation.
        marker = args.scratch / f"active-{args.machine}.{suite['suite_id']}.json"
        def evaluate_in(folder, gpu_pci):
            status = {"job_id": job["job_id"], "dispatch_id": job["dispatch_id"],
                      "suite_id": suite["suite_id"], "checkpoint_sha256": digest,
                      "scheduler_suites": sorted(item["suite_id"] for item in suites),
                      "steps_completed": relative_update,
                      "backend": "GPU strength" if gpu_pci else "CPU referee",
                      "started_at": datetime.now(timezone.utc).isoformat(timespec="milliseconds"),
                      "total": suite_trials(suite), "completed": 0}
            def progress(completed):
                status["completed"] = completed
                # Atomic replacement; an unreadable diagnostic must not
                # interfere with the official evaluation outcome.
                try:
                    fd, pending = tempfile.mkstemp(prefix=".active-evaluation-", dir=args.scratch)
                    try:
                        with os.fdopen(fd, "w", encoding="utf-8") as stream:
                            json.dump(status, stream)
                        os.replace(pending, marker)
                    finally:
                        Path(pending).unlink(missing_ok=True)
                except OSError:
                    pass
                # A long evaluation can outlive many new training saves.
                # Refresh the inventory on the existing game completion path
                # at most once a minute, with no second scheduler or cursor.
                refresh_queue()
            progress(0)
            try:
                return evaluate_with_metrics(
                    file, digest, suite, folder, current_runtime=True,
                    gpu_pci=gpu_pci, on_progress=progress,
                    on_breakdown=lambda details: publish_map_breakdown(
                        args.receipt_root, job, digest, suite, details))
            finally:
                try:
                    marker.unlink(missing_ok=True)
                except OSError:
                    pass

        if args.gpu_pci and job.get("gpu_strength_allowed") is True:
            try:
                with tempfile.TemporaryDirectory(prefix="gpu-", dir=work) as gpu_work:
                    return evaluate_in(Path(gpu_work), args.gpu_pci)
            except (RuntimeError, ValueError, TypeError, KeyError, OSError, ImportError, SystemExit) as error:
                print(f"TinyBrains GPU strength evaluation rejected; using CPU referee: {error}",
                      file=sys.stderr)
                import torch
                torch.cuda.empty_cache()
        return evaluate_in(work, None)

    def find_checkpoint(job):
        if "final_checkpoint_sha256" in job:
            source = args.artifact_root / job["job_id"] / "self-play" / "latest.pt"
            filename = "self-play/latest.pt" if source.exists() else "latest.pt"
            final = final_checkpoint(args.artifact_root, job, filename)
            observed = latest_numbered_checkpoint(args.artifact_root, job)
            if observed and len(observed) == 3 and observed[1] == final[1]:
                return final[0], final[1], observed[2]
            # Older trusted adapters may have a numbered-only layout.
            # The coordinator's final_steps_completed remains available.
            return final
        return latest_numbered_checkpoint(args.artifact_root, job)
    def checkpoint_candidates(job, previous, cadence):
        # Training can write retained update-N.pt checkpoints faster than
        # independent matches complete. Consume the oldest saved checkpoint
        # satisfying this run's update cadence before following latest.pt.
        # The shared poller still checks the durable receipt/archive cursor,
        # and the copied snapshot is verified against its recorded update.
        terminal = "final_checkpoint_sha256" in job
        if terminal and not job.get("drain_checkpoint_backlog"):
            return [find_checkpoint(job)]
        newest = latest_numbered_checkpoint(args.artifact_root, job)
        if newest is None:
            return [find_checkpoint(job)] if terminal and job.get("include_final", True) else []
        directory = newest[1].parent
        start = newest[0] - newest[2] if len(newest) == 3 else 0
        archived = job.get("archived_evaluation") or {}
        archived_step = archived.get("steps_completed")
        if type(archived_step) is int and 0 <= archived_step <= newest[0] - start:
            previous = max(previous, start + archived_step)
        minimum = previous + cadence if previous else max(1, start)
        retained = []
        for file in directory.iterdir():
            match = CHECKPOINT.fullmatch(file.name)
            if not match:
                continue
            update = int(match[1])
            if (update < minimum or update > newest[0] or
                terminal and update == newest[0]):
                continue
            # Reject redirected snapshots; only the trainer-owned regular
            # checkpoint is copied into private evaluator scratch.
            if file.resolve(strict=True) != file or not file.is_file():
                raise ValueError("TinyBrains retained checkpoint is redirected or unavailable.")
            if start is not None and update < start:
                continue
            retained.append((update, file, update - start))
        retained.sort(key=lambda item: (item[0], item[1].name))
        if terminal:
            if job.get("include_final", True):
                retained.append(find_checkpoint(job))
        elif not retained or retained[-1][0] < newest[0]:
            retained.append(newest)
        return retained

    def select_checkpoint(job, previous, cadence):
        candidates = checkpoint_candidates(job, previous, cadence)
        return candidates[0] if candidates else None

    # Diagnostic failure must not prevent official work or change its cursor.
    refresh_queue()

    pairs = [(suite, {**suite, "trials":
                      suite_trials(suite)}) for suite in suites]
    if len(pairs) == 1:
        poll_checkpoint(args, "tinybrains", *pairs[0], find_checkpoint,
                        lambda job, file, digest, work:
                            evaluated(job, file, digest, work, suites[0]),
                        verify_checkpoint=verify_frozen,
                        select_checkpoint=select_checkpoint)
    else:
        poll_batch(args, "tinybrains", pairs, find_checkpoint, evaluated,
                   verify_checkpoint=verify_frozen,
                   select_checkpoint=select_checkpoint)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--machine", required=True)
    parser.add_argument("--port", type=int, default=7148)
    parser.add_argument("--hub-host", default="127.0.0.1")
    parser.add_argument("--engine-path", type=Path)
    parser.add_argument("--gpu-pci", help="Explicitly reserved and isolated ROCm PCI device.")
    parser.add_argument("--suite", required=True, type=Path, action="append",
                        help="Repeat 2–8 times for one same-checkpoint evaluation batch.")
    for option in ("artifact-root", "scratch", "receipt-root"):
        parser.add_argument("--" + option, required=True, type=Path)
    args = parser.parse_args()
    try:
        configure_engine(args.engine_path)
        if not SUITE_ID.fullmatch(args.machine) or not 1 <= args.port <= 65535:
            raise ValueError("Invalid machine ID or Hub port.")
        args.artifact_root = args.artifact_root.resolve(strict=True)
        if not args.artifact_root.is_dir():
            raise ValueError("Expected the worker's artifact directory.")
        for key in ("scratch", "receipt_root"):
            directory = getattr(args, key).resolve(strict=True)
            if not directory.is_dir() or directory.is_relative_to(args.artifact_root):
                raise ValueError("Evaluator directories must be outside training artifacts.")
            setattr(args, key, directory)
        suites=[read_suite(source) for source in args.suite]
        if not run_serialized_evaluator(args.receipt_root,lambda:poll(args,suites)):
            print("TinyBrains evaluation deferred: another independent evaluator is active.",
                  file=sys.stderr)
        return 0
    except (OSError, RuntimeError, ValueError, TypeError, KeyError, http.client.HTTPException) as exc:
        print(f"Scheduled TinyBrains evaluation failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
