"""Immutable curriculum boundary models and independently managed opponent pools.

Only the learner publishes model entries. A local administrator can atomically
replace control.json; removal never deletes a model or a historical receipt.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import uuid

ENV = "BEES_HUB_CURRICULUM_OPPONENTS"
SHA = re.compile(r"^[a-f0-9]{64}$")
POOL_KEYS = ("training", "evaluation")
MAX_POOL = 64


def enabled(job):
    return any(job.get("curriculum_" + name + "_opponents", 0) for name in POOL_KEYS)


def limits(job):
    result = {name: job.get("curriculum_" + name + "_opponents", 0) for name in POOL_KEYS}
    if any(type(value) is not int or not 0 <= value <= MAX_POOL for value in result.values()):
        raise ValueError("Curriculum opponent limits must be whole numbers from 0 to 64.")
    return result


def snapshot_schedule(job):
    interval = job.get("opponent_snapshot_interval", 0)
    boundary = job.get("opponent_snapshot_on_stage_change", 1)
    if (type(interval) is not int or not 0 <= interval <= 100000000000
            or (interval and interval < 1000)
            or type(boundary) is not int or boundary not in (0, 1)):
        raise ValueError("Invalid opponent snapshot schedule.")
    if enabled(job) and not (interval or (boundary and job.get("curriculum"))):
        raise ValueError("Automatic opponents require a step interval or curriculum boundary snapshots.")
    return interval, bool(boundary)


def opponent_plan(job):
    # Metadata only: a fixed environment is not a training curriculum.
    return job.get("curriculum") or {"stages": [{
        "index": 1, "start_step": 0, "end_step": job["max_steps"],
        "environment_args": job.get("environment_args", []),
    }]}


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1048576), b""):
            result.update(block)
    return result.hexdigest()


def regular(path, max_bytes=None):
    if (path.is_symlink() or not path.is_file() or path.resolve() != path or
            (max_bytes is not None and path.stat().st_size > max_bytes)):
        raise ValueError("Invalid curriculum opponent file: " + str(path))
    return path


def read_json(path, max_bytes=65536):
    return json.loads(regular(path, max_bytes).read_text(encoding="utf-8"))


def atomic_json(path, value):
    temporary = path.with_name("." + path.name + "-" + uuid.uuid4().hex)
    try:
        with temporary.open("x", encoding="utf-8") as stream:
            json.dump(value, stream, sort_keys=True, separators=(",", ":"))
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def entries(root, verify=False):
    if root.is_symlink() or not root.is_dir() or root.resolve() != root:
        raise ValueError("Invalid curriculum opponent archive.")
    rows = []
    for directory in sorted(root.glob("stage-*")):
        if (not re.fullmatch(r"stage-[0-9]{3}", directory.name) or
                directory.is_symlink() or not directory.is_dir()):
            raise ValueError("Invalid curriculum opponent stage directory.")
        row = read_json(directory / "identity.json", 4096)
        stage = int(directory.name[6:])
        if (set(row) != {"completed_stage", "step", "model_sha256"} or
                row["completed_stage"] != stage or not 0 <= stage <= MAX_POOL or
                type(row["step"]) is not int or row["step"] < 0 or
                not isinstance(row["model_sha256"], str) or not SHA.fullmatch(row["model_sha256"])):
            raise ValueError("Invalid immutable curriculum opponent identity.")
        model = regular(directory / "model.onnx")
        if verify and digest(model) != row["model_sha256"]:
            raise ValueError("Curriculum opponent model digest changed.")
        rows.append({**row, "path": str(model)})
    if any(b["step"] < a["step"] for a, b in zip(rows, rows[1:])):
        raise ValueError("Curriculum opponent chronology changed.")
    for directory in sorted(root.glob("step-*")):
        if (not re.fullmatch(r"step-[0-9]{1,12}", directory.name) or
                directory.is_symlink() or not directory.is_dir()):
            raise ValueError("Invalid periodic opponent directory.")
        row = read_json(directory / "identity.json", 4096)
        if (set(row) != {"completed_stage", "step", "model_sha256"} or
                row["completed_stage"] is not None or type(row["step"]) is not int or
                not 0 < row["step"] < 1000000000000 or
                directory.name != f"step-{row['step']}" or
                not isinstance(row["model_sha256"], str) or not SHA.fullmatch(row["model_sha256"])):
            raise ValueError("Invalid periodic opponent identity.")
        model = regular(directory / "model.onnx")
        if verify and digest(model) != row["model_sha256"]:
            raise ValueError("Periodic opponent model digest changed.")
        rows.append({**row, "path": str(model)})
    return sorted(rows, key=opponent_order)


def saved_evaluation_entries(root, verify=False):
    """Explicitly retained ordinary checkpoints; never training opponents."""
    archive = root.parent / "saved-evaluation-opponents"
    if not archive.exists():
        return []
    if archive.is_symlink() or not archive.is_dir() or archive.resolve() != archive:
        raise ValueError("Invalid saved evaluation opponent archive.")
    rows = []
    for directory in sorted(archive.iterdir()):
        if directory.name.startswith("."):
            continue
        if not SHA.fullmatch(directory.name) or directory.is_symlink() or not directory.is_dir():
            raise ValueError("Invalid saved evaluation opponent directory.")
        row = read_json(directory / "snapshot.json", 4096)
        if (set(row) != {"schema_version", "step", "model_sha256"} or
                row["schema_version"] != 1 or row["model_sha256"] != directory.name or
                type(row["step"]) is not int or row["step"] < 0):
            raise ValueError("Invalid saved evaluation opponent identity.")
        model = regular(directory / "model.onnx")
        if model.stat().st_size < 1 or (verify and digest(model) != directory.name):
            raise ValueError("Saved evaluation opponent model changed.")
        rows.append({"completed_stage": None, "step": row["step"],
                     "model_sha256": directory.name, "path": str(model)})
    return rows


def opponent_order(row):
    stage = row["completed_stage"]
    return (row["step"], -1 if stage is None else stage, row["model_sha256"])


def validate_control(value, expected_limits):
    if not isinstance(value, dict) or set(value) != {"schema_version", *POOL_KEYS} or value["schema_version"] != 1:
        raise ValueError("Invalid curriculum opponent control.")
    for name in POOL_KEYS:
        row = value[name]
        if (not isinstance(row, dict) or set(row) != {"limit", "pinned", "excluded"} or
                type(row["limit"]) is not int or not 0 <= row["limit"] <= MAX_POOL or
                bool(row["limit"]) != bool(expected_limits[name])):
            raise ValueError("Invalid curriculum opponent pool limit.")
        for key in ("pinned", "excluded"):
            values = row[key]
            if (not isinstance(values, list) or len(values) > MAX_POOL or
                    any(not isinstance(sha, str) or not SHA.fullmatch(sha) for sha in values) or
                    len(set(values)) != len(values)):
                raise ValueError("Invalid curriculum opponent selection.")
        if len(row["pinned"]) > row["limit"] or set(row["pinned"]) & set(row["excluded"]):
            raise ValueError("Pinned opponents must fit the limit and cannot be excluded.")
    return value


def selected(rows, control):
    if not control["limit"]:
        return []
    # A skipped stage or identical export may have the same SHA. Treat it as
    # one opponent, keeping its latest boundary identity.
    unique = {row["model_sha256"]: row for row in sorted(rows, key=opponent_order)
              if row["model_sha256"] not in control["excluded"]}
    eligible = sorted(unique.values(), key=opponent_order)
    pinned = set(control["pinned"])
    retained = [row for row in eligible if row["model_sha256"] in pinned]
    unpinned = [row for row in eligible if row["model_sha256"] not in pinned]
    remaining = control["limit"] - len(retained)
    if remaining > 0:
        retained.extend(unpinned[-remaining:])
    return sorted(retained, key=opponent_order)


def initialize(root, job, initial_step):
    """Copy only immutable, verified boundary models from the parent job."""
    desired = limits(job)
    archive = root / "curriculum-opponents"
    archive.mkdir(mode=0o700)
    control = {"schema_version": 1, **{
        name: {"limit": desired[name], "pinned": [], "excluded": []} for name in POOL_KEYS}}
    parent_id = job.get("continuation_of_job_id")
    if parent_id:
        parent = root.parent / parent_id
        previous = parent / "curriculum-opponents"
        if previous.exists():
            parent_job = read_json(parent / "job.json", 4 * 1024 * 1024)
            old_limits = limits(parent_job)
            previous_control = validate_control(read_json(previous / "control.json"), old_limits)
            for row in entries(previous, verify=True):
                if row["step"] > initial_step:
                    continue
                directory = Path(row["path"]).parent
                destination = archive / directory.name
                shutil.copytree(directory, destination)
                if digest(destination / "model.onnx") != row["model_sha256"]:
                    raise ValueError("Curriculum opponent changed during continuation.")
            for name in POOL_KEYS:
                if desired[name] and old_limits[name]:
                    old = previous_control[name]
                    limit = old["limit"] if old_limits[name] == desired[name] else desired[name]
                    control[name] = {**old, "limit": limit}
        known_training = {row["model_sha256"] for row in entries(archive)}
        for key in ("pinned", "excluded"):
            control["training"][key] = [
                sha for sha in control["training"][key] if sha in known_training]
        if desired["evaluation"]:
            saved = [row for row in saved_evaluation_entries(previous, verify=True)
                     if row["step"] <= initial_step]
            if saved:
                destination = root / "saved-evaluation-opponents"
                destination.mkdir(mode=0o700)
                for row in saved:
                    target = destination / row["model_sha256"]
                    shutil.copytree(Path(row["path"]).parent, target)
                    if digest(target / "model.onnx") != row["model_sha256"]:
                        raise ValueError("Saved evaluation opponent changed during continuation.")
            known = {row["model_sha256"] for row in entries(archive) + saved}
            for key in ("pinned", "excluded"):
                control["evaluation"][key] = [
                    sha for sha in control["evaluation"][key] if sha in known]
    validate_control(control, desired)
    atomic_json(archive / "control.json", control)
    from bees_wan_transport import curriculum_stage_at
    atomic_json(archive / "active-stage.json", {
        "stage": curriculum_stage_at(opponent_plan(job), initial_step), "step": initial_step,
    })
    return archive


class CurriculumOpponentPool:
    def __init__(self, config):
        self.root = Path(config["root"])
        self.plan = config["curriculum"]
        self.limits = config["limits"]
        self.initial_step = config["initial_step"]
        self.interval = config.get("opponent_snapshot_interval", 0)
        self.boundary = bool(config.get("opponent_snapshot_on_stage_change", 1))
        self.last_bucket = self.initial_step // self.interval if self.interval else 0
        from bees_wan_transport import curriculum_stage_at
        self.stage = curriculum_stage_at(self.plan, self.initial_step)
        self.rows = entries(self.root, verify=True)
        self.control = validate_control(read_json(self.root / "control.json"), self.limits)
        self.pending_stage = None

    def refresh(self):
        self.control = validate_control(read_json(self.root / "control.json"), self.limits)

    def active(self, name):
        return selected(self.rows, self.control[name])

    def _capture(self, trainer, stage, step):
        directory = self.root / (f"step-{step}" if stage is None else f"stage-{stage:03d}")
        if directory.exists():
            return
        if getattr(trainer, "_bees_poca_update_future", None) is not None:
            raise RuntimeError("Curriculum opponent export cannot race an active optimizer.")
        temporary = self.root / (".stage-" + uuid.uuid4().hex)
        temporary.mkdir(mode=0o700)
        try:
            trainer.model_saver.export(str(temporary / "model"), trainer.brain_name)
            model = regular(temporary / "model.onnx")
            if model.stat().st_size < 1:
                raise RuntimeError("Empty curriculum opponent export.")
            sha = digest(model)
            row = {"completed_stage": stage, "step": step, "model_sha256": sha}
            atomic_json(temporary / "identity.json", row)
            temporary.rename(directory)
            self.rows.append({**row, "path": str(directory / "model.onnx")})
            self.rows.sort(key=opponent_order)
            print(f"[Bees opponents] Frozen {'periodic' if stage is None else f'stage {stage}'} opponent {sha[:12]} at step {step}.", flush=True)
        finally:
            if temporary.exists():
                shutil.rmtree(temporary)

    def capture_initial(self, trainer):
        if not self.rows:
            self._capture(trainer, 0, int(trainer.get_step))
        # A parent may stop on the boundary after its final optimizer drain.
        # Use that exact resumed policy for the missing boundary, not a future
        # policy or a fabricated checkpoint from a skipped stage.
        if (self.boundary and self.stage > 1 and
                self.initial_step == self.plan["stages"][self.stage - 1]["start_step"]
                and not any(row["completed_stage"] == self.stage - 1 or
                            row["step"] == self.initial_step for row in self.rows)):
            self._capture(trainer, self.stage - 1, int(trainer.get_step))
        if (self.interval and self.initial_step and self.initial_step % self.interval == 0
                and not any(row["step"] == self.initial_step for row in self.rows)):
            self._capture(trainer, None, int(trainer.get_step))

    def completed_update(self, trainer):
        from bees_wan_transport import curriculum_stage_at
        step = int(trainer.get_step)
        stage = curriculum_stage_at(self.plan, step)
        changed = stage > self.stage
        bucket = step // self.interval if self.interval else 0
        periodic = bucket > self.last_bucket
        # A single completed optimizer update can satisfy both schedules.
        # Never fabricate an intermediate model for a skipped threshold.
        if changed and self.boundary:
            self._capture(trainer, self.stage, step)
        elif periodic and not any(row["step"] == step for row in self.rows):
            self._capture(trainer, None, step)
        if periodic:
            self.last_bucket = bucket
        if changed or periodic:
            self.stage = stage
            atomic_json(self.root / "active-stage.json", {"stage": stage, "step": step})
        if changed:
            self.pending_stage = (stage, step)
        return changed


def evaluation_enabled(job):
    return bool(job.get("curriculum_evaluation_opponents", 0))


def freeze_evaluation_context(root, plan, expected_limits, step, directory):
    """Snapshot the actual pool and stage at queue time, never evaluation time."""
    current = read_json(root / "active-stage.json", 4096)
    stage = current["stage"]
    if (type(stage) is not int or not 1 <= stage <= len(plan["stages"]) or
            type(current["step"]) is not int or not 0 <= current["step"] <= step):
        raise ValueError("Invalid active curriculum stage for evaluation.")
    controls = validate_control(read_json(root / "control.json"), expected_limits)
    available = [row for row in entries(root) if
                 (row["completed_stage"] is None or row["completed_stage"] < stage)
                 and row["step"] <= step]
    available.extend(row for row in saved_evaluation_entries(root) if row["step"] <= step)
    opponents = selected(available, controls["evaluation"])
    if not opponents:
        raise ValueError("Automatic evaluation pool has no retained opponents.")
    context = {
        "schema_version": 1, "stage": stage,
        "environment_args": [arg for arg in plan["stages"][stage - 1]["environment_args"]
                             if not arg.lower().startswith("--rl-scenario-seed")],
        "opponents": [{key: row[key] for key in ("completed_stage", "step", "model_sha256")}
                      for row in opponents],
    }
    file = directory / "evaluation-context.json"
    atomic_json(file, context)
    return digest(file)


def effective_evaluation_job(job, directory, step, model_sha):
    if not evaluation_enabled(job):
        return job
    identity = read_json(directory / "snapshot.json", 4096)
    file = regular(directory / "evaluation-context.json", 65536)
    if (identity.get("schema_version") != 1 or identity.get("step") != step or
            identity.get("model_sha256") != model_sha or
            identity.get("evaluation_context_sha256") != digest(file)):
        raise ValueError("Immutable curriculum evaluation context changed.")
    context = read_json(file)
    stage = context.get("stage")
    plan = opponent_plan(job)
    if (context.get("schema_version") != 1 or type(stage) is not int or
            not 1 <= stage <= len(plan["stages"]) or plan["stages"][stage - 1]["start_step"] > step or
            context.get("environment_args") != [arg for arg in plan["stages"][stage - 1]["environment_args"]
                                               if not arg.lower().startswith("--rl-scenario-seed")]):
        raise ValueError("Curriculum evaluation stage differs from its frozen environment.")
    rows = context.get("opponents")
    if not isinstance(rows, list) or not 1 <= len(rows) <= MAX_POOL:
        raise ValueError("Invalid immutable curriculum evaluation pool.")
    archive = Path(job["output_root"]) / "curriculum-opponents"
    known = {(row["completed_stage"], row["step"], row["model_sha256"]): row
             for row in entries(archive) + saved_evaluation_entries(archive)}
    seen = set()
    for row in rows:
        if (not isinstance(row, dict) or set(row) != {"completed_stage", "step", "model_sha256"} or
                (row["completed_stage"] is not None and
                 (type(row["completed_stage"]) is not int or not 0 <= row["completed_stage"] < stage)) or
                type(row["step"]) is not int or not 0 <= row["step"] <= step or
                not isinstance(row["model_sha256"], str) or not SHA.fullmatch(row["model_sha256"]) or
                row["model_sha256"] in seen):
            raise ValueError("Invalid curriculum evaluation opponent identity.")
        stored = known.get((row["completed_stage"], row["step"], row["model_sha256"]))
        if stored is None:
            raise ValueError("Curriculum evaluation opponent is not an archived model.")
        if digest(Path(stored["path"])) != row["model_sha256"]:
            raise ValueError("Curriculum evaluation opponent bytes changed.")
        seen.add(row["model_sha256"])
    return {**job, "evaluation_definition": {
        "environment_args": context["environment_args"], "opponents": rows, "faction_balanced": True,
    }, "curriculum_evaluation_context": context}


def evaluation_snapshot_identity(job, directory, step, model_sha):
    identity = {"schema_version": 1, "step": step, "model_sha256": model_sha}
    if evaluation_enabled(job):
        identity["evaluation_context_sha256"] = freeze_evaluation_context(
            Path(job["output_root"]) / "curriculum-opponents", opponent_plan(job),
            limits(job), step, directory)
    atomic_json(directory / "snapshot.json", identity)
    return identity
