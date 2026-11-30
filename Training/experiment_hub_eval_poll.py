#!/usr/bin/env python3
"""Project-neutral scheduled evaluation coordination and durable cursors."""

from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
import http.client
import ipaddress
import json
import math
import os
import re
import shutil
import stat
from pathlib import Path
import sys
import tempfile
import uuid
from urllib.parse import urlencode

from experiment_hub_eval_io import SHA256, UUID, publish, read_bounded, suite_digest


@contextmanager
def exclusive(path: Path):
    # Kernel locks are released if the scheduled process exits unexpectedly.
    with path.open("a+b") as stream:
        if os.name == "nt":
            import msvcrt

            stream.seek(0)
            msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def run_serialized_evaluator(receipt_root: Path, task):
    """At most one independent evaluator consumes CPU on this host.

    Courier and TinyBrains share their private receipt root. This advisory
    kernel lock is common across suites, processes and Docker containers.
    A busy slot defers this timer tick, never fabricates an evaluation or
    interferes with an active trainer. Per-suite checkpoint locks remain.
    """
    acquired = False
    try:
        with exclusive(receipt_root / ".hub-evaluator-host.lock"):
            acquired = True
            task()
            return True
    except OSError as error:
        locked = isinstance(error, BlockingIOError) or (
            os.name == "nt" and getattr(error, "winerror", None) in (33, 36))
        if acquired or not locked:
            raise
        return False


def targets(port: int, machine: str, suite: str, project: str,
            host: str = "127.0.0.1") -> dict:
    query = urlencode({"project_id": project, "machine_id": machine, "suite_id": suite})
    if host != "127.0.0.1":
        try:
            address = ipaddress.IPv4Address(host)
        except ipaddress.AddressValueError as exc:
            raise ValueError("Remote evaluation requires a literal Tailscale IPv4 address.") from exc
        if address not in ipaddress.IPv4Network("100.64.0.0/10") or port != 7149:
            raise ValueError("Remote evaluation is restricted to a tailnet address on port 7149.")
    elif port not in (7148, 7149):
        raise ValueError("Local evaluation supports only Hub ports 7148 and 7149.")
    if port == 7148:
        endpoint = "/api/hub/evaluation/targets"
        headers = {}
    else:
        token = os.environ.get("EXPERIMENT_HUB_AGENT_TOKEN", "")
        if not re.fullmatch(r"[a-f0-9]{64}", token):
            raise ValueError("Restricted evaluator endpoint requires the enrolled machine token.")
        endpoint = "/api/hub/agent/evaluation/targets"
        headers = {"X-Hub-Agent-Token": token}
    connection = http.client.HTTPConnection(host, port, timeout=10)
    try:
        connection.request("GET", f"{endpoint}?{query}", headers=headers)
        with connection.getresponse() as response:
            data = response.read(524289)
            if response.status != 200 or len(data) > 524288:
                raise RuntimeError(f"Hub evaluation targets unavailable (HTTP {response.status})")
        jobs = json.loads(data)["targets"]
        return {job["dispatch_id"]: job for job in jobs}
    finally:
        connection.close()

def retain_dispatch_cursors(previous: dict, live: dict) -> dict:
    # Dispatch IDs are immutable across native restarts. Keep watermarks
    # when a worker is temporarily absent, but bound the scratch archive
    # by the Hub's maximum of 1,000 stored jobs.
    cursor = previous.copy()
    incoming = sum(dispatch not in cursor for dispatch in live)
    while len(cursor) + incoming > 1000:
        expired = next((key for key in cursor if key not in live), None)
        if expired is None:
            raise ValueError("Too many simultaneous evaluation dispatches.")
        del cursor[expired]
    return cursor


def save_cursor(path: Path, cursor: dict):
    # The fixed pending file is private to this machine/suite kernel lock.
    pending = path.with_suffix(".pending")
    with pending.open("w", encoding="utf-8") as stream:
        json.dump(cursor, stream)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(pending, path)


def reclaim_workspace(state: Path):
    """Reclaim only a workspace certified under this state's kernel lock."""
    parent = state.parent.resolve(strict=True)
    owner = (parent / state.name).with_suffix(".workspace.json")
    if not os.path.lexists(owner):
        return
    if owner.is_symlink() or not owner.is_file() or owner.resolve(strict=True) != owner:
        raise ValueError("Evaluation workspace ownership file is redirected or unavailable.")
    record = json.loads(read_bounded(owner, 1024))
    prefix = state.stem + ".work-"
    if (not isinstance(record, dict) or
        set(record) != {"schema_version", "state_file", "directory"} or
        type(record["schema_version"]) is not int or record["schema_version"] != 1 or
        record["state_file"] != state.name or
        not isinstance(record["directory"], str) or
        not record["directory"].startswith(prefix) or
        not re.fullmatch(r"[a-f0-9]{32}", record["directory"][len(prefix):])):
        raise ValueError("Invalid evaluation workspace ownership; inspect scratch storage.")
    directory = parent / record["directory"]
    if os.path.lexists(directory):
        if (directory.is_symlink() or not directory.is_dir() or
            directory.resolve(strict=True) != directory):
            raise ValueError("Evaluation workspace is redirected; no files removed.")
        # The absolute target is an exact, owned child of canonical scratch.
        # Keep the external owner file until deletion finishes, so even an
        # interrupted cleanup remains recoverable on the next locked poll.
        def remove_readonly(function, file, error):
            target = Path(file)
            if (os.name != "nt" or function is not os.unlink or
                not isinstance(error[1], PermissionError) or target.is_symlink() or
                not target.is_file() or target.resolve(strict=True) != target or
                not target.is_relative_to(directory)):
                raise error[1]
            # Match TemporaryDirectory's Windows readonly-file cleanup,
            # restricted to a regular file within this certified workspace.
            target.chmod(stat.S_IREAD | stat.S_IWRITE)
            function(file)
        shutil.rmtree(directory, onerror=remove_readonly)
    owner.unlink()


@contextmanager
def evaluation_workspace(state: Path):
    parent = state.parent.resolve(strict=True)
    owner = (parent / state.name).with_suffix(".workspace.json")
    directory = parent / (state.stem + ".work-" + uuid.uuid4().hex)
    directory.mkdir(mode=0o700)
    try:
        # Publish ownership before any evaluator/model/replay can use it.
        save_cursor(owner, {"schema_version": 1, "state_file": state.name,
                            "directory": directory.name})
    except BaseException:
        directory.rmdir()  # Still empty: evaluation has not begun.
        raise
    try:
        yield directory
    finally:
        if not os.path.lexists(owner):
            raise ValueError("Evaluation workspace ownership disappeared; inspect scratch storage.")
        reclaim_workspace(state)


def final_checkpoint(artifact_root, job, filename):
    identity = job["job_id"]
    if not UUID.fullmatch(identity) or not SHA256.fullmatch(job["final_checkpoint_sha256"]):
        raise ValueError("Invalid final checkpoint identity.")
    file = artifact_root / identity / filename
    if file.resolve(strict=True) != file or not file.is_file():
        raise ValueError("Final checkpoint is redirected or unavailable.")
    return 10**16, file  # Greater than any supported running checkpoint ordinal.


def evaluation_outcome(result, trials: int) -> tuple[int, dict, str | None]:
    """Normalize measurements and the observed evaluator runtime identity."""
    runtime_sha256 = None
    if type(result) is int:
        successes, metrics = result, {}
    elif isinstance(result, dict) and set(result) in (
            {"successes", "metrics"}, {"successes", "metrics", "runtime_sha256"}):
        successes, metrics = result["successes"], result["metrics"]
        runtime_sha256 = result.get("runtime_sha256")
        if runtime_sha256 is not None and (
                not isinstance(runtime_sha256, str) or
                not SHA256.fullmatch(runtime_sha256)):
            raise ValueError("Invalid observed evaluation runtime fingerprint.")
    else:
        raise ValueError("Evaluation must return successes, measurements and optional observed runtime.")
    if type(successes) is not int or not 0 <= successes <= trials:
        raise ValueError("Invalid independent evaluation success count.")
    if not isinstance(metrics, dict) or len(metrics) > 24:
        raise ValueError("Invalid independent evaluation measurements.")
    normalized = {}
    for key, sample in metrics.items():
        if (not isinstance(key, str) or
            not re.fullmatch(r"[a-z][a-z0-9_]{0,23}", key) or
            not isinstance(sample, dict) or set(sample) != {"value", "unit"} or
            sample["unit"] not in ("count", "ratio", "scalar", "seconds") or
            type(sample["value"]) not in (int, float) or
            not math.isfinite(sample["value"]) or
            abs(sample["value"]) > 1e12 or
            (sample["unit"] == "ratio" and not 0 <= sample["value"] <= 1) or
            (sample["unit"] == "count" and
             (type(sample["value"]) is not int or not 0 <= sample["value"] < 2**53))):
            raise ValueError("Invalid independent evaluation measurement.")
        normalized[key] = {"value": sample["value"], "unit": sample["unit"]}
    return successes, normalized, runtime_sha256


def receipt_provenance(job: dict, ordinal: int, suite: dict, coordinate=None,
                       runtime_sha256=None) -> dict:
    """Record the tested checkpoint's training coordinate when available."""
    # A project adapter can provide the measured update stored inside the
    # exact copied checkpoint. Prefer that to possibly stale trainer status.
    step = (coordinate if coordinate is not None else
            job.get("final_steps_completed")
            if "final_checkpoint_sha256" in job else ordinal)
    fields = {"evaluated_at": datetime.now(timezone.utc)
              .isoformat(timespec="milliseconds").replace("+00:00", "Z")}
    if type(step) is int and 0 <= step <= 2**53 - 1:
        fields["steps_completed"] = step
    if runtime_sha256 is not None:
        if not isinstance(runtime_sha256, str) or not SHA256.fullmatch(runtime_sha256):
            raise ValueError("Invalid observed evaluation runtime identity.")
        fields["runtime_sha256"] = runtime_sha256
        if suite.get("runtime_sha256") not in (None, runtime_sha256):
            fields["runtime_changed_from_suite"] = True
    elif isinstance(suite.get("runtime_sha256"), str):
        fields["runtime_sha256"] = suite["runtime_sha256"]
    return fields


def receipt_with_suite_definition(receipt: dict, suite: dict) -> dict:
    """Attach the exact frozen suite only when it fits the native receipt cap.

    Suite identity comes from the same pinned definition used for the
    evaluation, never a recomputed description or an untrusted report.
    This is inspection evidence, not additional Stop or ranking authority.
    """
    canonical = json.dumps(suite, sort_keys=True)
    if len(canonical.encode("utf-8")) > 4096:
        return receipt
    enriched = {**receipt, "suite_definition_canonical": canonical}
    # The publication format appends one newline; native readers cap the
    # complete receipt file at 4096 bytes, including that newline.
    if len(json.dumps(enriched, separators=(",", ":")).encode("utf-8")) > 4095:
        return receipt
    return enriched


def publish_failure(args, project: str, job: dict, suite: dict,
                    checkpoint_digest: str, update: int, error: Exception) -> None:
    """Publish a non-scoring, checkpoint-bound failed attempt.

    This sidecar is observational: it cannot satisfy a success gate or
    replace the verified success receipt. The Hub validates it again under
    the native lease and persists accepted evidence separately.
    """
    provenance = receipt_provenance(job, update, suite)
    reason = " ".join(str(error).split())[:160] or type(error).__name__
    failure = {
        "schema_version": 1, "evaluation_status": "failed",
        "project_id": project, "job_id": job["job_id"],
        "dispatch_id": job["dispatch_id"],
        "suite_id": suite["suite_id"], "suite_sha256": suite_digest(suite),
        "checkpoint_sha256": checkpoint_digest,
        "attempted_at": provenance.pop("evaluated_at"),
        "reason": reason,
        **provenance,
    }
    print(publish(args.receipt_root, failure, suffix=".failed.json"))


def passed_receipt(path: Path, dispatch: str, suite: dict, job: dict, expected_digest: str) -> bool:
    try:
        receipt = json.loads(read_bounded(path, 4096))
        successes = receipt["successes"]
        trials = receipt["trials"]
        return (
            receipt["schema_version"] == 1
            and receipt["dispatch_id"] == dispatch
            and receipt["suite_id"] == suite["suite_id"]
            and receipt.get("suite_sha256") == expected_digest
            and (not job.get("suite_sha256") or receipt.get("suite_sha256") == job["suite_sha256"])
            and SHA256.fullmatch(receipt.get("checkpoint_sha256", ""))
            and type(trials) is int
            and trials == suite["trials"]
            and type(successes) is int
            and 0 <= successes <= trials
            and trials >= job["min_trials"]
            and (receipt["checkpoint_sha256"] == job["final_checkpoint_sha256"]
                 if "final_checkpoint_sha256" in job else successes / trials >= job["min_success_rate"])
        )
    except (FileNotFoundError, KeyError, TypeError, ValueError):
        return False


def completed_recently(path: Path, dispatch: str, suite_id: str,
                       fingerprint: str, minutes: int) -> bool:
    """Throttle only a verified receipt from this dispatch and frozen suite.

    A time interval is a minimum spacing between completed evaluations,
    not a substitute for a new checkpoint or the update-based cadence.
    """
    if type(minutes) is not int or not 1 <= minutes <= 10080:
        raise ValueError("Invalid minimum time between independent evaluations.")
    try:
        value = json.loads(read_bounded(path, 4096))
    except FileNotFoundError:
        return False
    if (value.get("schema_version") != 1 or
        value.get("dispatch_id") != dispatch or
        value.get("suite_id") != suite_id or
        value.get("suite_sha256") != fingerprint):
        return False
    timestamp = value.get("evaluated_at")
    if not isinstance(timestamp, str):
        return False  # A legacy receipt cannot prove a completed clock interval.
    try:
        when = datetime.fromisoformat(timestamp.replace("Z", "+00:00"))
        if when.tzinfo is None:
            raise ValueError("Missing evaluator time zone.")
        seconds = (datetime.now(timezone.utc) - when).total_seconds()
    except ValueError as error:
        raise ValueError("Invalid evaluator receipt timestamp.") from error
    if seconds < -60:
        raise ValueError("Evaluation receipt is from the future; inspect evaluator clock.")
    return seconds < minutes * 60


def awaits_archive_ack(path: Path, job: dict, suite_id: str,
                       fingerprint: str) -> bool:
    """Do not overwrite the single published receipt before Hub archival.

    A verified native agent may inspect a published receipt after a delayed
    heartbeat or after the Hub restarts. The coordinator returns only the
    last *durably archived* receipt, never the bounded candidate cache.
    No training or native job lifecycle is blocked by this evaluation-only
    throttle.
    """
    try:
        receipt = json.loads(read_bounded(path, 4096))
    except FileNotFoundError:
        return False
    if (not isinstance(receipt, dict) or
        receipt.get("schema_version") != 1 or
        receipt.get("dispatch_id") != job["dispatch_id"] or
        receipt.get("suite_id") != suite_id or
        receipt.get("suite_sha256") != fingerprint or
        not isinstance(receipt.get("checkpoint_sha256"), str) or
        not SHA256.fullmatch(receipt["checkpoint_sha256"])):
        raise ValueError("Published evaluator receipt has unexpected identity; retain for inspection.")
    # On a verified terminal job, native Inspect is allowed to accept
    # only the final model fingerprint. A pending intermediate receipt can
    # no longer enter the archive and must not block the required final
    # evaluation. Training and checkpoint ownership remain unchanged.
    final = job.get("final_checkpoint_sha256")
    if final is not None and final != receipt["checkpoint_sha256"] and not job.get("drain_checkpoint_backlog"):
        return False
    archived = job.get("archived_evaluation")
    # Compare complete, normalized measurement evidence. A matching model
    # digest alone cannot acknowledge a contradictory measured result.
    fields = ("schema_version", "dispatch_id", "suite_id", "suite_sha256",
              "checkpoint_sha256", "runtime_sha256", "steps_completed",
              "evaluated_at", "trials", "successes", "metrics")
    return not isinstance(archived, dict) or any(
        receipt.get(field) != archived.get(field) for field in fields)


def archive_matches_checkpoint(job: dict, checkpoint: str,
                               suite_digest_value: str) -> bool:
    """A durable Hub observation can de-duplicate work after scratch loss."""
    receipt = job.get("archived_evaluation")
    return (isinstance(receipt, dict) and
            receipt.get("checkpoint_sha256") == checkpoint and
            receipt.get("suite_sha256") == suite_digest_value and
            type(receipt.get("trials")) is int and
            receipt["trials"] >= job["min_trials"] and
            type(receipt.get("successes")) is int and
            0 <= receipt["successes"] <= receipt["trials"])


def flush_receipt(args, suite: dict, pending: dict, expected_digest: str) -> None:
    receipt = pending["receipt"]
    dispatch = receipt["dispatch_id"]
    job = pending["target"]
    if (
        not isinstance(dispatch, str) or not UUID.fullmatch(dispatch)
        or receipt.get("schema_version") != 1
        or receipt["suite_id"] != suite["suite_id"]
        or job["dispatch_id"] != dispatch or not UUID.fullmatch(job["job_id"])
        or type(receipt.get("trials")) is not int or receipt["trials"] != suite["trials"]
        or type(receipt.get("successes")) is not int
        or not 0 <= receipt["successes"] <= receipt["trials"]
        or not isinstance(receipt.get("checkpoint_sha256"), str)
        or not SHA256.fullmatch(receipt["checkpoint_sha256"])
        or (job.get("final_checkpoint_sha256") and
            receipt["checkpoint_sha256"] != job["final_checkpoint_sha256"])
        or receipt.get("suite_sha256") != expected_digest
        or (job.get("suite_sha256") and receipt.get("suite_sha256") != job["suite_sha256"])
    ):
        raise ValueError("invalid pending evaluation receipt identity")
    # The dispatch was eligible before evaluation began. A result is inert
    # without the matching currently running native dispatch, which the
    # worker and Hub verify independently. Do not discard completed work
    # because a heartbeat expires during a long independent evaluation.
    destination = args.receipt_root / f"{dispatch}.{suite['suite_id']}.json"
    # Monitoring results are checkpoint-indexed observations, not terminal
    # threshold passes. A newer checkpoint must replace the current receipt.
    # Stop-gated evaluations keep the existing pass-until-final behavior.
    if job.get("monitor_only"):
        try:
            existing = json.loads(read_bounded(destination, 4096))
        except (FileNotFoundError, ValueError, json.JSONDecodeError):
            existing = None
        if existing != receipt:
            print(publish(args.receipt_root, receipt))
    elif not passed_receipt(destination, dispatch, suite, job, expected_digest):
        print(publish(args.receipt_root, receipt))


def poll_checkpoint(args, project, suite, receipt_suite, find_checkpoint,
                    evaluate_checkpoint, verify_checkpoint=None,
                    select_checkpoint=None):
    suite_id = suite["suite_id"]
    state = args.scratch / f"{project}-evaluation-{args.machine}.{suite_id}.json"
    digest = suite_digest(suite)

    with exclusive(state.with_suffix(".lock")):
        reclaim_workspace(state)
        try:
            prior = json.loads(read_bounded(state, 131072))
            if prior["suite_sha256"] != digest:
                raise ValueError("Suite definition changed; use a new suite ID.")
        except FileNotFoundError:
            prior = {"suite_sha256": digest, "dispatches": {}}
        if (pending := prior.get("pending_receipt")) is not None:
            flush_receipt(args, receipt_suite, pending, digest)
            save_cursor(state, {"suite_sha256": digest, "dispatches": prior["dispatches"]})
            return
        live = targets(args.port, args.machine, suite_id, project, getattr(args, 'hub_host', '127.0.0.1'))
        cursor = retain_dispatch_cursors(prior["dispatches"], live)
        saved = {"suite_sha256": digest, "dispatches": cursor}
        # Persist a rotation order across calls; a newer checkpoint on one
        # busy job should not crowd out another eligible dispatch.
        for dispatch in live:
            cursor.setdefault(dispatch, 0)
        for dispatch in list(cursor):
            if dispatch not in live:
                continue
            job = live[dispatch]
            try:
                # A one-suite worker cannot satisfy a checkpoint-coherent
                # multi-suite gate. Such jobs need one coordinated batch.
                if set(job.get("required_suite_ids", [suite_id])) != {suite_id}:
                    print(f"{project} evaluation target {dispatch} needs one "
                          "coordinated --suite batch for all required suites.",
                          file=sys.stderr)
                    continue
                if not UUID.fullmatch(dispatch) or receipt_suite["trials"] < job["min_trials"]:
                    continue
                if job.get("suite_sha256", digest) != digest:
                    print(f"{project} evaluation target {dispatch} requires a different suite definition.", file=sys.stderr)
                    continue
                receipt = args.receipt_root / f"{dispatch}.{suite_id}.json"
                if awaits_archive_ack(receipt, job, suite_id, digest):
                    print(f"{project} evaluator {dispatch} awaiting Hub archive for "
                          f"{suite_id}; preserving previous checkpoint receipt.",
                          file=sys.stderr)
                    continue
                # A monitoring-only result does not finish a suite: keep
                # observing newer checkpoints. An exact final result is reusable.
                if passed_receipt(receipt, dispatch, receipt_suite, job, digest) and (
                    not job.get("monitor_only") or "final_checkpoint_sha256" in job
                ):
                    continue
                cadence = job.get("every_n_checkpoints", 1)
                if (("final_checkpoint_sha256" not in job or job.get("drain_checkpoint_backlog")) and
                    (type(cadence) is not int or not 1 <= cadence <= 1000000)):
                    raise ValueError("Invalid checkpoint evaluation cadence.")
                checkpoint = (select_checkpoint(job, cursor[dispatch], cadence)
                              if select_checkpoint is not None else find_checkpoint(job))
                if not checkpoint:
                    continue
                update, file = checkpoint[:2]
                is_final = "final_checkpoint_sha256" in job and update == 10**16
                coordinate = (checkpoint[2] if len(checkpoint) > 2 else
                              job.get("final_steps_completed") if is_final else update)
                if not is_final:
                    previous = cursor[dispatch]
                    if update <= previous or (previous > 0 and
                                              update - previous < cadence):
                        continue
                    # Establish a durable cursor without evaluating the first
                    # available checkpoint when the baseline is disabled.
                    if (previous == 0 and not job.get("archived_evaluation")
                        and job.get("include_baseline", True) is False):
                        cursor[dispatch] = update
                        continue
                    interval = job.get("min_minutes_between_evaluations")
                    if interval is not None and completed_recently(
                        receipt, dispatch, suite_id, digest, interval):
                        continue
            except (OSError, ValueError, TypeError, KeyError) as exc:
                print(f"{project} evaluation target {dispatch} skipped: {exc}", file=sys.stderr)
                continue
            # Do not consume a checkpoint before its evaluation has
            # produced a durable pending receipt. An interrupted evaluator
            # must be able to retry the same immutable checkpoint.
            verified_checkpoint = None
            try:
                with evaluation_workspace(state) as work:
                    # Training may prune or replace its checkpoint after
                    # selection. Evaluate the exact private bytes we hash.
                    frozen = work / ("immutable-source" + file.suffix)
                    shutil.copyfile(file, frozen)
                    with frozen.open("rb") as stream:
                        checkpoint_digest = hashlib.file_digest(stream, "sha256").hexdigest()
                    if is_final and job["final_checkpoint_sha256"] != checkpoint_digest:
                        raise ValueError("Final checkpoint no longer matches the Hub fingerprint.")
                    if verify_checkpoint is not None:
                        verify_checkpoint(frozen, checkpoint)
                    # A copied model without matching update identity is
                    # not a failed match at the previous training coordinate.
                    verified_checkpoint = checkpoint_digest
                    # A new checkpoint filename is not proof of new policy
                    # bytes. Avoid repeated expensive deterministic matches
                    # against the same immutable model in monitoring mode.
                    if job.get("monitor_only") and (
                        archive_matches_checkpoint(job, checkpoint_digest, digest) or
                        (passed_receipt(receipt, dispatch, receipt_suite, job, digest) and
                         json.loads(read_bounded(receipt, 4096)).get(
                             "checkpoint_sha256") == checkpoint_digest)
                    ):
                        cursor.pop(dispatch)
                        cursor[dispatch] = update
                        save_cursor(state, saved)
                        return
                    result = evaluate_checkpoint(job, frozen, checkpoint_digest, work)
                successes, measurements, runtime_sha256 = evaluation_outcome(result, receipt_suite["trials"])
            except (OSError, RuntimeError, ValueError, TypeError, KeyError) as exc:
                if verified_checkpoint is not None:
                    try:
                        publish_failure(args, project, job, suite,
                                        verified_checkpoint, coordinate, exc)
                    except (OSError, RuntimeError, ValueError, TypeError, KeyError) as archive_error:
                        print(f"{project} failed-attempt observation unavailable: {archive_error}",
                              file=sys.stderr)
                # Keep this checkpoint eligible, but rotate a failing dispatch
                # behind other workers so it cannot starve their evaluations.
                cursor[dispatch] = cursor.pop(dispatch)
                save_cursor(state, saved)
                raise
            cursor.pop(dispatch)
            cursor[dispatch] = update
            receipt_target = dict(job)
            if not is_final:
                receipt_target.pop("final_checkpoint_sha256", None)
            pending = {"target": receipt_target, "receipt": receipt_with_suite_definition({
                "schema_version": 1, "suite_id": suite_id, "suite_sha256": digest, "dispatch_id": dispatch,
                "checkpoint_sha256": checkpoint_digest, "trials": receipt_suite["trials"], "successes": successes,
                **({"metrics": measurements} if measurements else {}),
                **receipt_provenance(job, update, suite, coordinate, runtime_sha256),
            }, suite)}
            save_cursor(state, {**saved, "pending_receipt": pending})
            flush_receipt(args, receipt_suite, pending, digest)
            save_cursor(state, saved)
            return
        if saved != prior:
            save_cursor(state, saved)


def poll_batch(args, project, suites, find_checkpoint, evaluate_checkpoint,
               verify_checkpoint=None, select_checkpoint=None):
    """Evaluate every required suite on one immutable checkpoint snapshot.

    suites: sequence of (frozen suite, receipt suite with trial count).
    A separate scheduler should invoke this worker for each all-of gate
    instead of invoking multiple independent single-suite pollers.
    """
    if not 2 <= len(suites) <= 8:
        raise ValueError("A batch needs 2–8 independent evaluation suites.")
    by_id = {suite["suite_id"]: (suite, receipt) for suite, receipt in suites}
    if len(by_id) != len(suites):
        raise ValueError("Batch suites must have distinct IDs.")
    ordered = sorted(by_id.items())
    definitions = {sid: suite_digest(suite) for sid, (suite, _) in ordered}
    identity = hashlib.sha256(json.dumps(
        definitions, sort_keys=True).encode()).hexdigest()
    state = args.scratch / f"{project}-evaluation-{args.machine}.batch-{identity[:20]}.json"

    def flush_batch(pending):
        if not isinstance(pending, list) or len(pending) != len(ordered):
            raise ValueError("Invalid pending evaluation batch.")
        common_checkpoint = None
        common_dispatch = None
        receipts = []
        for (sid, (suite, receipt_suite)), item in zip(ordered, pending):
            target, receipt = item["target"], item["receipt"]
            if (receipt["suite_id"] != sid or
                receipt.get("suite_sha256") != definitions[sid] or
                receipt["schema_version"] != 1 or
                type(receipt.get("trials")) is not int or
                receipt["trials"] != receipt_suite["trials"] or
                type(receipt.get("successes")) is not int or
                not 0 <= receipt["successes"] <= receipt["trials"] or
                not UUID.fullmatch(receipt["dispatch_id"]) or
                not UUID.fullmatch(target["job_id"]) or
                target["dispatch_id"] != receipt["dispatch_id"] or
                (target.get("suite_sha256") and
                 target["suite_sha256"] != definitions[sid]) or
                (not isinstance(receipt.get("checkpoint_sha256"), str) or
                 not SHA256.fullmatch(receipt["checkpoint_sha256"])) or
                (target.get("final_checkpoint_sha256") and
                 receipt["checkpoint_sha256"] != target["final_checkpoint_sha256"])):
                raise ValueError("Invalid pending batch identity.")
            if common_checkpoint is not None and (
                receipt["checkpoint_sha256"] != common_checkpoint or
                receipt["dispatch_id"] != common_dispatch
            ):
                raise ValueError("A batch must belong to one checkpoint and dispatch.")
            common_checkpoint = receipt["checkpoint_sha256"]
            common_dispatch = receipt["dispatch_id"]
            receipts.append(receipt)
        for receipt in receipts:
            destination = args.receipt_root / (
                f'{receipt["dispatch_id"]}.{receipt["suite_id"]}.json')
            try:
                existing = json.loads(read_bounded(destination, 4096))
            except (FileNotFoundError, ValueError, json.JSONDecodeError):
                existing = None
            if existing != receipt:
                print(publish(args.receipt_root, receipt))

    with exclusive(state.with_suffix(".lock")):
        reclaim_workspace(state)
        try:
            prior = json.loads(read_bounded(state, 131072))
            if prior["suite_sha256"] != identity:
                raise ValueError("Batch suite definitions changed; use new suite IDs.")
        except FileNotFoundError:
            prior = {"suite_sha256": identity, "dispatches": {}}
        if (pending := prior.get("pending_receipts")) is not None:
            flush_batch(pending)
            save_cursor(state, {"suite_sha256": identity,
                                "dispatches": prior["dispatches"]})
            return

        target_sets = {sid: targets(args.port, args.machine, sid, project, getattr(args, 'hub_host', '127.0.0.1'))
                       for sid, _ in ordered}
        expected_ids = set(by_id)
        common = set.intersection(*(set(items) for items in target_sets.values()))
        live = {}
        for dispatch in target_sets[ordered[0][0]]:
            if dispatch not in common:
                continue
            per_suite = [target_sets[sid][dispatch] for sid, _ in ordered]
            if (any(set(job.get("required_suite_ids", [])) != expected_ids
                    for job in per_suite) or
                len({job["job_id"] for job in per_suite}) != 1 or
                len({job["artifact_lineage_root_id"] for job in per_suite}) != 1):
                print(f"{project} batch target {dispatch} needs one frozen "
                      "suite set and lineage. Different monitoring frequencies "
                      "require independent --suite pollers, not a batch.",
                      file=sys.stderr)
                continue
            live[dispatch] = per_suite

        cursor = retain_dispatch_cursors(prior["dispatches"], live)
        for dispatch in live:
            cursor.setdefault(dispatch, 0)
        saved = {"suite_sha256": identity, "dispatches": cursor}
        for dispatch in list(cursor):
            if dispatch not in live:
                continue
            jobs = live[dispatch]
            try:
                if not UUID.fullmatch(dispatch):
                    continue
                if any(receipt_suite["trials"] < job["min_trials"]
                       for (_, (_, receipt_suite)), job in zip(ordered, jobs)):
                    continue
                if any(job.get("suite_sha256", definitions[sid]) != definitions[sid]
                       for (sid, _), job in zip(ordered, jobs)):
                    print(f"{project} batch target {dispatch} has a changed "
                          "benchmark suite definition; restore the pinned "
                          "suite or use a new experiment.", file=sys.stderr)
                    continue
                if any(awaits_archive_ack(
                    args.receipt_root / f"{dispatch}.{sid}.json",
                    target_sets[sid][dispatch], sid, definitions[sid]
                ) for sid, _ in ordered):
                    print(f"{project} evaluator batch {dispatch} awaiting Hub "
                          "archive acknowledgement; preserving existing receipts.",
                          file=sys.stderr)
                    continue
                seen = []
                for sid, (_, receipt_suite) in ordered:
                    job = target_sets[sid][dispatch]
                    destination = args.receipt_root / f"{dispatch}.{sid}.json"
                    observation_job = dict(job)
                    if job.get("drain_checkpoint_backlog"):
                        observation_job.pop("final_checkpoint_sha256", None)
                    if not passed_receipt(
                        destination, dispatch, receipt_suite, observation_job, definitions[sid]):
                        break
                    seen.append(json.loads(read_bounded(destination, 4096))[
                        "checkpoint_sha256"])
                else:
                    if len(set(seen)) == 1 and (
                        not jobs[0].get("monitor_only") or
                        "final_checkpoint_sha256" in jobs[0] and
                        seen[0] == jobs[0]["final_checkpoint_sha256"]
                    ):
                        continue
                cadence = jobs[0].get("every_n_checkpoints", 1)
                if (("final_checkpoint_sha256" not in jobs[0] or jobs[0].get("drain_checkpoint_backlog")) and
                    (type(cadence) is not int or not 1 <= cadence <= 1000000 or
                     any(job.get("every_n_checkpoints", 1) != cadence for job in jobs))):
                    raise ValueError("Invalid or inconsistent checkpoint evaluation cadence.")
                checkpoint = (select_checkpoint(jobs[0], cursor[dispatch], cadence)
                              if select_checkpoint is not None else find_checkpoint(jobs[0]))
                if not checkpoint:
                    continue
                update, file = checkpoint[:2]
                is_final = "final_checkpoint_sha256" in jobs[0] and update == 10**16
                coordinate = (checkpoint[2] if len(checkpoint) > 2 else
                              jobs[0].get("final_steps_completed") if is_final else update)
                if not is_final:
                    previous = cursor[dispatch]
                    if update <= previous or (previous > 0 and
                                              update - previous < cadence):
                        continue
                    if (previous == 0 and not any(job.get("archived_evaluation") for job in jobs)
                            and jobs[0].get("include_baseline", True) is False):
                        cursor[dispatch] = update
                        continue
                    interval = jobs[0].get("min_minutes_between_evaluations")
                    if interval is not None:
                        if any(job.get("min_minutes_between_evaluations") != interval
                               for job in jobs):
                            raise ValueError("Inconsistent multi-suite time interval.")
                        # Do not delay completion of a partially published
                        # cohort: time spacing applies only after all suites
                        # finished the same previous checkpoint.
                        if len(seen) == len(ordered) and len(set(seen)) == 1:
                            # Enforce spacing since the last completed
                            # suite, not the first suite in a long batch.
                            if any(completed_recently(
                                args.receipt_root / f"{dispatch}.{sid}.json",
                                dispatch, sid, definitions[sid], interval)
                                for sid, _ in ordered):
                                continue
                if not file.is_file():
                    continue
            except (OSError, ValueError, TypeError, KeyError) as exc:
                print(f"{project} batch target {dispatch} skipped: {exc}",
                      file=sys.stderr)
                continue

            # One durable snapshot is shared by every suite. The trainer
            # may prune its source at any moment; copy and verify it first.
            verified_checkpoint = None
            attempted_suite = None
            try:
                with evaluation_workspace(state) as temp:
                    # Evaluators may create checkpoint.pt or policy.zip
                    # inside their work directory; avoid using either name.
                    frozen = Path(temp) / ("immutable-source" + file.suffix)
                    shutil.copyfile(file, frozen)
                    with frozen.open("rb") as stream:
                        checkpoint_digest = hashlib.file_digest(stream, "sha256").hexdigest()
                    if is_final and any(job.get("final_checkpoint_sha256") != checkpoint_digest
                                        for job in jobs):
                        raise ValueError("Final checkpoint no longer matches the Hub fingerprint.")
                    if verify_checkpoint is not None:
                        verify_checkpoint(frozen, checkpoint)
                    # A copied model without matching update identity is
                    # not a failed match at the previous training coordinate.
                    verified_checkpoint = checkpoint_digest
                    if jobs[0].get("monitor_only") and all(
                        archive_matches_checkpoint(
                            job, checkpoint_digest, definitions[sid]
                        ) or (
                            passed_receipt(
                                args.receipt_root / f"{dispatch}.{sid}.json",
                                dispatch, receipt_suite, job, definitions[sid]
                            ) and json.loads(read_bounded(
                                args.receipt_root / f"{dispatch}.{sid}.json", 4096)
                            ).get("checkpoint_sha256") == checkpoint_digest
                        )
                        for (sid, (_, receipt_suite)), job in zip(ordered, jobs)
                    ):
                        cursor.pop(dispatch)
                        cursor[dispatch] = update
                        save_cursor(state, saved)
                        return
                    pending = []
                    for (sid, (suite, receipt_suite)), job in zip(ordered, jobs):
                        attempted_suite = (job, suite)
                        # Dispose of large models and replays after each
                        # suite; only the shared immutable input survives.
                        with tempfile.TemporaryDirectory(
                            prefix=f"{sid}-", dir=temp
                        ) as work:
                            result = evaluate_checkpoint(
                                job, frozen, checkpoint_digest, Path(work), suite)
                        successes, measurements, runtime_sha256 = evaluation_outcome(result, receipt_suite["trials"])
                        receipt_target = dict(job)
                        if not is_final:
                            receipt_target.pop("final_checkpoint_sha256", None)
                        pending.append({"target": receipt_target, "receipt": receipt_with_suite_definition({
                            "schema_version": 1, "suite_id": sid,
                            "suite_sha256": definitions[sid],
                            "dispatch_id": dispatch,
                            "checkpoint_sha256": checkpoint_digest,
                            "trials": receipt_suite["trials"],
                            "successes": successes,
                            **({"metrics": measurements} if measurements else {}),
                            **receipt_provenance(job, update, suite, coordinate, runtime_sha256),
                        }, suite)})
            except (OSError, RuntimeError, ValueError, TypeError, KeyError) as exc:
                if verified_checkpoint is not None and attempted_suite is not None:
                    failed_job, failed_suite = attempted_suite
                    try:
                        publish_failure(args, project, failed_job, failed_suite,
                                        verified_checkpoint, coordinate, exc)
                    except (OSError, RuntimeError, ValueError, TypeError, KeyError) as archive_error:
                        print(f"{project} failed-attempt observation unavailable: {archive_error}",
                              file=sys.stderr)
                # A bad snapshot cannot consume the cursor or starve other
                # eligible dispatches on subsequent scheduled invocations.
                cursor[dispatch] = cursor.pop(dispatch)
                save_cursor(state, saved)
                raise

            cursor.pop(dispatch)
            cursor[dispatch] = update
            save_cursor(state, {**saved, "pending_receipts": pending})
            flush_batch(pending)
            save_cursor(state, saved)
            return
        if saved != prior:
            save_cursor(state, saved)
