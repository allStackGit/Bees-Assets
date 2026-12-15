"""Shared standard-library artifact and learner-lineage checks for native training.

Both the one-round worker and the long-running session controller use these
checks. In particular the controller does not import NumPy/PyTorch simply to
inspect checkpoints or recover a completed round.
"""

import hashlib
import json
import math
import os
import re
import sys
import uuid
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def session_lock(root):
    """Acquire the shared crash-released writer lock for a native directory."""
    with (Path(root) / ".session.lock").open("a+b") as stream:
        stream.seek(0)
        if not stream.read(1):
            stream.seek(0)
            stream.write(b"1")
            stream.flush()
        stream.seek(0)
        if os.name == "nt":
            import msvcrt
            msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            yield
        finally:
            stream.seek(0)
            if os.name == "nt":
                msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                fcntl.flock(stream.fileno(), fcntl.LOCK_UN)


def load_unique_json(data):
    """Parse native artifact JSON without ambiguous or non-finite values."""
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
        data, object_pairs_hook=object_from_pairs,
        parse_constant=reject_nonstandard_number, parse_float=parse_finite_float,
    )


@contextmanager
def open_regular_artifact(path: Path):
    """Open a regular artifact without blocking on a substituted pipe."""
    import stat

    # Explicit caller paths may be aliases. Resolve them once, then reject a
    # replacement of the resolved file between inspection and opening.
    path = Path(path).resolve(strict=True)
    original = path.lstat()
    if not stat.S_ISREG(original.st_mode):
        raise ValueError(f"native artifact must be a regular file: {path}")
    flags = (os.O_RDONLY | getattr(os, "O_BINARY", 0) |
             getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0))
    with os.fdopen(os.open(path, flags), "rb") as stream:
        opened = os.fstat(stream.fileno())
        if not stat.S_ISREG(opened.st_mode) or not os.path.samestat(original, opened):
            raise ValueError(f"native artifact changed before opening: {path}")
        yield stream


def read_bounded_snapshot(path: Path, max_bytes: int):
    """Read stable bytes from a bounded, regular file without following links."""
    import stat

    if type(max_bytes) is not int or max_bytes < 1:
        raise ValueError("file size limit must be positive")
    path = Path(path)
    original = path.lstat()
    if not stat.S_ISREG(original.st_mode):
        raise ValueError(f"document must be a regular file: {path}")
    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0)
    # Avoid blocking on a named pipe if the path changes before open.
    flags |= getattr(os, "O_NONBLOCK", 0)
    with os.fdopen(os.open(path, flags), "rb") as stream:
        metadata = os.fstat(stream.fileno())
        if (not stat.S_ISREG(metadata.st_mode) or not os.path.samestat(original, metadata) or
                not 0 < metadata.st_size <= max_bytes):
            raise ValueError(f"document is not a bounded regular file: {path}")
        # The opened file has already been checked against the limit. Read
        # only its observed size plus one byte to detect growth without
        # allocating the entire limit for every small configuration file.
        raw = stream.read(metadata.st_size + 1)
        final = os.fstat(stream.fileno())
        if (len(raw) != metadata.st_size or final.st_size != metadata.st_size or
                final.st_mtime_ns != metadata.st_mtime_ns or
                final.st_ctime_ns != metadata.st_ctime_ns):
            raise ValueError(f"document changed while reading: {path}")
    return raw


def read_json_snapshot(path: Path, max_bytes: int):
    """Read and parse the same bounded regular-file bytes used for identity."""
    raw = read_bounded_snapshot(path, max_bytes)
    value = load_unique_json(raw.decode("utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"expected JSON object: {path}")
    return raw, value


def read_pinned_json_snapshot(pin, max_bytes=256 << 20):
    """Read and parse the exact document approved by a source pin."""
    path = Path(pin["path"])
    raw = read_bounded_snapshot(path, max_bytes)
    if hashlib.sha256(raw).hexdigest() != pin["sha256"]:
        raise ValueError(f"native document changed after pinning: {path}")
    value = load_unique_json(raw.decode("utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"expected JSON object: {path}")
    return value


class DigestWriter:
    """Hash the exact bytes written to a sequential artifact stream."""

    def __init__(self, stream):
        self.stream = stream
        self.digest = hashlib.sha256()
        self.bytes_written = 0

    def write(self, data):
        written = self.stream.write(data)
        if written != len(data):
            raise OSError("incomplete native artifact write")
        self.digest.update(data)
        self.bytes_written += written
        return written

    def tell(self):
        return self.bytes_written

    def flush(self):
        self.stream.flush()


# Consistent measured collision work through local shards, signed remote
# collectors, and the Experiment Hub. Historical collectors lacking these
# counters retain unknown values; never present them as measured zeroes.
PHYSICS_COLLISION_COUNTERS = (
    "broadphase_candidates", "narrowphase_tests",
    "ship_grid_rebuilds", "obstacle_grid_rebuilds",
    "ship_grid_cells_indexed", "obstacle_grid_cells_indexed",
    "obstacle_contact_queries_merged",
)


def verified_physics_collision_work(work):
    if work is None:
        return None
    if (not isinstance(work, dict) or any(
        type(work.get(key)) is not int or work[key] < 0
        for key in PHYSICS_COLLISION_COUNTERS
    )):
        raise ValueError("native collector has invalid measured collision work")
    return {key: work[key] for key in PHYSICS_COLLISION_COUNTERS}


def combined_physics_collision_work(shards):
    if not shards or not all("physics_collision_work" in row for row in shards):
        return None
    measured = [verified_physics_collision_work(row["physics_collision_work"])
                for row in shards]
    if any(row is None for row in measured):
        return None
    return {
        key: sum(row[key] for row in measured)
        for key in PHYSICS_COLLISION_COUNTERS
    }


def _artifact_sha256(path: Path, *, normalize_line_endings=False) -> str:
    path = Path(path)
    digest = hashlib.sha256()
    with open_regular_artifact(path) as stream:
        before = os.fstat(stream.fileno())
        remaining = before.st_size
        pending_cr = False
        while remaining:
            block = stream.read(min(1024 * 1024, remaining))
            if not block:
                raise ValueError(f"native artifact changed while hashing: {path}")
            remaining -= len(block)
            if normalize_line_endings:
                if pending_cr:
                    block = b"\r" + block
                # Defer a trailing CR in case its LF starts the next block.
                pending_cr = block.endswith(b"\r")
                if pending_cr:
                    block = block[:-1]
                block = block.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
            digest.update(block)
        if pending_cr:
            digest.update(b"\n")
        after = os.fstat(stream.fileno())
        if (not os.path.samestat(before, path.stat()) or
                (before.st_size, before.st_mtime_ns, before.st_ctime_ns) !=
                (after.st_size, after.st_mtime_ns, after.st_ctime_ns)):
            raise ValueError(f"native artifact changed while hashing: {path}")
    return digest.hexdigest()


def file_sha256(path: Path) -> str:
    """Hash a stable regular artifact without following an expanding file."""
    return _artifact_sha256(path)


def native_file_digests(paths, *, normalize_source=False, normalize_python=False):
    """Hash independent files with bounded I/O concurrency."""
    from concurrent.futures import ThreadPoolExecutor

    paths = tuple(dict.fromkeys(paths))
    def digest(path):
        if ((normalize_source and path.suffix in (".rs", ".toml", ".lock", ".json")) or
                (normalize_python and path.suffix == ".py")):
            return normalized_python_source_sha256(path)
        return file_sha256(path)

    if len(paths) < 2:
        return {path: digest(path) for path in paths}
    with ThreadPoolExecutor(max_workers=min(4, len(paths)),
                            thread_name_prefix="bees-source-hash") as workers:
        return dict(zip(paths, workers.map(digest, paths)))


def publish_verified_snapshot(source: Path, destination: Path, expected: str) -> bool:
    """Publish independent verified bytes. Return whether a full copy was needed."""
    import tempfile

    pending = None
    copied = False
    try:
        with tempfile.NamedTemporaryFile(
            mode="w+b", prefix="." + destination.name + "-", suffix=".pending",
            dir=destination.parent, delete=False,
        ) as output:
            pending = Path(output.name)
            # A source can be replaced after a caller's path check. Open it
            # without following links or blocking on a substituted pipe.
            import stat
            metadata = source.lstat()
            if not stat.S_ISREG(metadata.st_mode):
                raise ValueError("native snapshot source must be a regular file")
            flags = (os.O_RDONLY | getattr(os, "O_BINARY", 0) |
                     getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0))
            with os.fdopen(os.open(source, flags), "rb") as original:
                opened = os.fstat(original.fileno())
                if not stat.S_ISREG(opened.st_mode) or not os.path.samestat(metadata, opened):
                    raise ValueError("native snapshot source changed before opening")
                cloned = False
                if sys.platform == "linux":
                    import fcntl
                    try:
                        # FICLONE shares extents with copy-on-write semantics.
                        fcntl.ioctl(output.fileno(), 0x40049409, original.fileno())
                        cloned = True
                    except OSError:
                        output.seek(0)
                        output.truncate()
                if cloned:
                    output.seek(0)
                    digest = hashlib.sha256()
                    for block in iter(lambda: output.read(1024 * 1024), b""):
                        digest.update(block)
                    actual = digest.hexdigest()
                else:
                    copied = True
                    writer = DigestWriter(output)
                    for block in iter(lambda: original.read(8 * 1024 * 1024), b""):
                        writer.write(block)
                    actual = writer.digest.hexdigest()
            if actual != expected:
                raise ValueError("native snapshot bytes changed during publication")
            output.flush()
            os.fsync(output.fileno())
        publish_new_file(pending, destination)
        sync_directory(destination.parent)
        return copied
    finally:
        if pending is not None:
            pending.unlink(missing_ok=True)





def read_pinned_rollout_list(filename, digest):
    """Read the exact same ordered collector pins in a round and its
    worker ranks. This file contains data only, never executable arguments.
    """
    source = Path(filename)
    if (not source.is_absolute() or source.is_symlink() or
            source.resolve(strict=True) != source or not isinstance(digest, str) or
            re.fullmatch(r"[a-f0-9]{64}", digest) is None):
        raise ValueError("invalid native collector pin list")
    raw = read_bounded_snapshot(source, 1024 * 1024)
    if hashlib.sha256(raw).hexdigest() != digest:
        raise ValueError("native collector pin list differs from its approved digest")
    entries = load_unique_json(raw.decode("utf-8"))
    if not isinstance(entries, list) or not 1 <= len(entries) <= 256:
        raise ValueError("native collector pin list must contain 1–256 receipts")
    seen = set()
    result = []
    for entry in entries:
        if (not isinstance(entry, dict) or set(entry) != {"path", "sha256"} or
                not isinstance(entry["path"], str) or
                not isinstance(entry["sha256"], str) or
                re.fullmatch(r"[a-f0-9]{64}", entry["sha256"]) is None):
            raise ValueError("invalid native collector receipt pin")
        receipt = Path(entry["path"])
        if (not receipt.is_absolute() or receipt.name != "rollout-bundle.json" or
                receipt.is_symlink() or receipt.resolve(strict=True) != receipt or
                not receipt.is_file() or receipt in seen):
            raise ValueError("native collector pin list contains a redirected or duplicate receipt")
        seen.add(receipt)
        result.append((str(receipt), entry["sha256"]))
    return result


def native_cargo_release_args(root: Path) -> list[str]:
    """Keep Cargo build products out of an immutable training installation."""
    marker = root / "manifest.json"
    try:
        release_bytes = marker.read_bytes()
    except FileNotFoundError:
        return []
    release = json.loads(release_bytes)
    if (not isinstance(release, dict) or
            release.get("format") != "bees-native-game-package" or
            release.get("training_runtime") is not True):
        return []
    # The manifest pins the installed workspace, lockfile, and Rust sources.
    # Different releases cannot reuse build output with preserved mtimes.
    args = ["--locked"]
    if os.environ.get("CARGO_TARGET_DIR"):
        return args
    if os.name == "nt":
        configured = os.environ.get("LOCALAPPDATA")
        default = Path.home() / "AppData" / "Local"
    else:
        configured = os.environ.get("XDG_CACHE_HOME")
        default = Path.home() / ".cache"
    base = Path(configured) if configured else default
    if not base.is_absolute():
        base = default
    digest = hashlib.sha256(release_bytes).hexdigest()
    return args + ["--target-dir", str(base / "bees-native" / "training-builds" / digest)]


def native_headless_environment():
    """Keep collector/evaluator subprocesses out of live multiplayer mode.

    Native-host decides whether to start an authenticated LAN World from
    these process environment variables. Their presence must not change
    a model-only training or evaluation run launched by a Hub agent or an
    interactive game host. GPU and model-store environment ownership stays
    with the caller.
    """
    env = os.environ.copy()
    # A native learner/holdout cannot host or join multiplayer. Strip
    # private token paths and TLS keys as well as inline credentials:
    # Windows child processes otherwise inherit them even with LISTEN
    # removed, despite needing only model-store and GPU allocation state.
    for key in (
        "BEES_NATIVE_REMOTE_LISTEN",
        "BEES_NATIVE_REMOTE_SIDE_TOKENS",
        "BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE",
        "BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS",
        "BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS_FILE",
        "BEES_NATIVE_REMOTE_TOKEN",
        "BEES_NATIVE_REMOTE_TLS_CERT_DER",
        "BEES_NATIVE_REMOTE_TLS_KEY_DER",
        "BEES_NATIVE_REMOTE_TLS_CA_DER",
    ):
        env.pop(key, None)
    return env



def native_manifest_model_dependencies(manifest, model_store=None):
    """Pin the actual model bytes the native policy worker loads.

    The worker checks each manifest SHA when opening weights; evaluate the
    same filenames before and after a holdout so a later in-place mutation
    cannot receive a valid evaluation receipt. A portable model store
    substitutes SHA-addressed files exactly as the worker does.
    """
    manifest = Path(manifest).resolve(strict=True)
    document = json.loads(manifest.read_text(encoding="utf-8"))
    models = document.get("models") if isinstance(document, dict) else None
    if (not isinstance(document, dict) or
            document.get("format") != "bees-native-model-v1" or
            not isinstance(models, list) or not 1 <= len(models) <= 256):
        raise ValueError("native evaluation requires a valid model manifest")
    store = None
    if model_store:
        store = Path(model_store)
        if not store.is_absolute() or not store.is_dir():
            raise ValueError("native portable model store must be an existing absolute directory")
    files = {}
    slots = set()
    for model in models:
        if not isinstance(model, dict):
            raise ValueError("native model manifest contains an invalid slot")
        slot, digest, location = (model.get("slot"), model.get("sha256"),
                                  model.get("path"))
        if (type(slot) is not int or not 0 <= slot < 1 << 32 or slot in slots or
                not isinstance(digest, str) or len(digest) != 64 or
                any(character not in "0123456789abcdef" for character in digest) or
                not isinstance(location, str) or not location):
            raise ValueError("native model manifest has invalid weight identity")
        slots.add(slot)
        file = ((store / (digest + ".model")) if store is not None
                else (manifest.parent / location)).resolve(strict=True)
        if not file.is_file():
            raise ValueError(f"native model weight is not a file: {file}")
        if files.get(file, digest) != digest:
            raise ValueError("one native model path has conflicting manifest digests")
        files[file] = digest
    dependencies = [{"path": str(file), "sha256": digest}
                    for file, digest in sorted(files.items())]
    check_native_model_dependencies(dependencies)
    return dependencies


def check_native_model_dependencies(dependencies):
    for item in dependencies:
        file = Path(item["path"])
        if file_sha256(file) != item["sha256"]:
            raise ValueError(f"native model weights changed during evaluation: {file}")


FROZEN_STAGE_FILES = {
    "collision_matrix": "stage-collision-matrix.json",
    "stage_palette": "stage-asteroid-palette.json",
}


def snapshot_native_stage_assets(run: dict, source: Path) -> dict:
    """Read the exact legacy assets and make their run links relocatable."""
    configured = {key: run.get(key) for key in FROZEN_STAGE_FILES}
    if all(value is None for value in configured.values()):
        return {}
    if run.get("native_stage") is not None or any(
        not isinstance(value, str) or not value for value in configured.values()
    ):
        raise ValueError("native Stage requires either inline settings or both exported assets")
    assets = {}
    for key, name in FROZEN_STAGE_FILES.items():
        original = (source.parent / configured[key]).resolve(strict=True)
        payload = original.read_bytes()
        assets[name] = (original, payload)
        run[key] = name
    return assets


def native_stage_snapshot_hashes(assets: dict) -> dict:
    """Reject source changes before committing the captured physical inputs."""
    hashes = {}
    for name, (original, payload) in assets.items():
        digest = hashlib.sha256(payload).hexdigest()
        if file_sha256(original) != digest:
            raise ValueError(f"native Stage asset changed while copying: {original}")
        hashes[name] = digest
    return hashes


def verify_frozen_stage_assets(root: Path, run: dict, hashes: dict) -> None:
    if not isinstance(hashes, dict) or hashes.keys() != set(FROZEN_STAGE_FILES.values()):
        raise ValueError("native Stage snapshot has an incomplete asset inventory")
    for key, name in FROZEN_STAGE_FILES.items():
        asset = root / name
        if (run.get("native_stage") is not None or run.get(key) != name or
                asset.is_symlink() or file_sha256(asset) != hashes[name]):
            raise ValueError(f"frozen native Stage asset or link changed: {name}")


def native_input_dependencies(*runs):
    """Pin the original physical scenes, Stage files and inference code.

    One dependency list is shared by native training sessions and direct
    holdout evaluations. It identifies immutable source bytes, not
    machine-local output paths, mutable checkpoint artifacts or policy
    weights (which the native manifest/worker already verify).
    """
    paths = set()
    source_snapshots = {}
    for source in runs:
        if source is None:
            continue
        source_path = Path(source["path"]).resolve(strict=True)
        base = source_path.parent
        raw = read_bounded_snapshot(source_path, 256 << 20)
        digest = hashlib.sha256(raw).hexdigest()
        if source.get("sha256", digest) != digest:
            raise ValueError(f"native source run changed after selection: {source_path}")
        if source_snapshots.setdefault(source_path, digest) != digest:
            raise ValueError(f"native source run changed during discovery: {source_path}")
        config = load_unique_json(raw)
        if not isinstance(config, dict) or not isinstance(config.get("levels"), list):
            raise ValueError("native source run must contain Levels")
        for level in config["levels"]:
            if not isinstance(level, dict) or not isinstance(level.get("scene"), str) or not level["scene"]:
                raise ValueError("native source Level has no scene path")
            paths.add((base / level["scene"]).resolve(strict=True))
        for key in ("policy_worker", "collision_matrix", "stage_palette"):
            value = config.get(key)
            if value is None:
                continue
            if not isinstance(value, str) or not value:
                raise ValueError(f"native source has an invalid {key} path")
            paths.add((base / value).resolve(strict=True))
    dependencies = [{"path": str(path), "sha256": digest}
                    for path, digest in native_file_digests(sorted(paths)).items()]
    for source_path, digest in native_file_digests(source_snapshots).items():
        if digest != source_snapshots[source_path]:
            raise ValueError(f"native source run changed during discovery: {source_path}")
    return dependencies


NATIVE_LEARNER_SOURCES = (
    "native/tools/train_policy_session.py",
    "native/tools/train_policy_round.py",
    "native/tools/train_policy_capture.py",
    "native/tools/native_learner_service.py",
    "native/tools/native_distributed_learner_service.py",
    "native/tools/policy_worker.py",
    "native/tools/native_poca_round.py",
    "native/tools/native_poca_trajectory.py",
    "native/tools/read_policy_capture.py",
    "native/tools/native_training_artifacts.py",
    "native/tools/native_training_holdout.py",
    "native/tools/native_training_outcomes.py",
    "native/tools/native_gpu_allocation.py",
    "native/tools/native_windows_rollout_job.py",
    "native/tools/native_device_config.py",
    "native/tools/native_mission_contract.py",
    "native/tools/native_bundle_receiver.py",
    "native/tools/native_continual_release.py",
    "native/tools/native_continual_session.py",
    "native/tools/native_curriculum.py",
    "native/tools/native_deployed_game.py",
    "native/tools/native_distributed_collection.py",
    "native/tools/native_game_registration.py",
    "native/tools/native_session_selection.py",
    "native/tools/package_policy_manifest.py",
    "native/tools/transfer_policy_bundle.py",
    "native/tools/transfer_policy_inputs.py",
    "native/tools/evaluate_native_champion.py",
    "native/tools/evaluate_policy.py",
    "Training/bees_cpu_budget.py",
    "Training/bees_cgroup.py",
    "Training/bees_native_actor.py",
    "Training/bees_native_critic.py",
    "Training/bees_native_policy_contract.py",
    "Training/bees_native_structure.py",
    "Training/bees_mlagents_structured_policy.py",
    "Training/bees_process_safety.py",
    "Training/bees_native_poca_buffer.py",
    "Training/bees_native_poca_optimizer.py",
    "Training/bees_native_poca_update.py",
    "Training/bees_poca_group_cache.py",
    "Training/bees_poca_trajectory_batch.py",
    "Training/bees_poca_minibatch.py",
    "Training/bees_poca_cuda.py",
    "Training/bees_poca_profiling.py",
    "Training/bees_poca_tensor_cache.py",
    "Training/bees_poca_runtime_state.py",
    "Training/bees_mlagents_ppo_compat.py",
    "Training/bees_mlagents_factorized_poca.py",
    "Training/bees_learner_stall_diagnostics.py",
    "Training/bees_log_categories.py",
    "Training/bees_continual_behavior_sanity.py",
    "Training/bees_continual_bootstrap.py",
    "Training/bees_continual_deployment.py",
    "Training/bees_continual_evaluate.py",
    "Training/bees_continual_historical.py",
    "Training/bees_continual_learning.py",
    "Training/bees_experiment_scripted.py",
)


def learner_runtime_sha256(*, root: Path | None = None) -> str:
    """Fingerprint the native learner and its shared training implementation."""
    if root is None:
        root = Path(__file__).resolve().parents[2]
    paths = [root / name for name in NATIVE_LEARNER_SOURCES]
    digests = native_file_digests(paths, normalize_python=True)
    entries = [(name, digests[path]) for name, path in zip(NATIVE_LEARNER_SOURCES, paths)]
    return hashlib.sha256(json.dumps(
        entries, separators=(",", ":"), ensure_ascii=True,
    ).encode("utf-8")).hexdigest()


def check_native_input_dependencies(recipe):
    if ("learner_runtime_sha256" in recipe and
            learner_runtime_sha256() != recipe["learner_runtime_sha256"]):
        raise ValueError("native learner implementation changed during the session")
    dependencies = recipe.get("source_dependencies", [])
    digests = native_file_digests(Path(item["path"]) for item in dependencies)
    for item in dependencies:
        if digests[Path(item["path"])] != item["sha256"]:
            raise ValueError(f"native source changed during run: {item['path']}")


def normalized_python_source_sha256(path: Path) -> str:
    """Fingerprint policy code independently of Git CRLF checkout policy.

    Windows and Linux may materialize the same Python source with different
    line endings. Normalize source line endings only: checkpoints, scenario
    JSON and captured binary data retain strict raw-byte identities.
    """
    return _artifact_sha256(path, normalize_line_endings=True)


def policy_runtime_sha256(*, root: Path | None = None) -> str:
    """Identify the packaged inference worker's complete Python source inventory."""
    if root is None:
        root = Path(__file__).resolve().parents[2]
    inventory_path = root / "native" / "tools" / "policy_runtime_sources.json"
    inventory = json.loads(inventory_path.read_text(encoding="utf-8"))
    sources = sorted(set(inventory["worker"] + inventory["mlagents"]))
    paths = [root / name for name in sources]
    digests = native_file_digests(paths, normalize_python=True)
    entries = [(name, digests[path]) for name, path in zip(sources, paths)]
    return hashlib.sha256(json.dumps(
        entries, separators=(",", ":"), ensure_ascii=True,
    ).encode("utf-8")).hexdigest()


def native_source_runtime_sha256(*, root: Path | None = None) -> str:
    """Identify the portable inputs to the native rollout executable.

    Executable hashes differ across operating systems. Pin the shared Rust
    sources, Cargo resolution and embedded assets instead; the executable
    hash remains separately pinned for each collector attempt.
    """
    if root is None:
        root = Path(__file__).resolve().parents[2]
    native = root / "native"
    paths = [native / "Cargo.toml", native / "Cargo.lock",
             native / "tools/policy_runtime_sources.json"]
    def source_files(directory):
        # Match the training distribution's exclusions. Never descend into
        # local run artifacts or Cargo output while identifying source.
        excluded = {"results", ".results", "Demonstrations", "Logs",
                    "TrainingHistory~", "target", ".git", "__pycache__"}
        if not directory.is_dir() or directory.is_symlink():
            raise ValueError(f"native runtime source directory is invalid: {directory}")
        for parent, directories, files in os.walk(directory):
            directories[:] = sorted(name for name in directories if name not in excluded)
            for name in directories:
                if (Path(parent) / name).is_symlink():
                    raise ValueError(f"native runtime source directory is redirected: {parent}/{name}")
            for name in sorted(files):
                if name not in excluded and not name.endswith((".meta", ".pyc")):
                    yield Path(parent) / name

    for crate in ("bees-sim", "bees-gameplay", "bees-hivemind",
                  "bees-private-permissions", "bees-clipboard", "bees-host"):
        directory = native / "crates" / crate
        paths.append(directory / "Cargo.toml")
        paths.extend(path for path in source_files(directory) if path.suffix == ".rs")
    paths.extend(source_files(native / "assets"))
    # These authored examples are included in the host executable.
    paths.extend(native / "examples" / name for name in (
        "native-two-player.run.json", "native-two-player.scene.json",
        "native-skirmish.scene.json", "native-queen.scene.json",
    ))
    paths = sorted(paths, key=lambda item: item.relative_to(root).as_posix())
    for path in paths:
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"native runtime source is not a regular file: {path}")
    digests = native_file_digests(paths, normalize_source=True)
    entries = [(path.relative_to(root).as_posix(), digests[path]) for path in paths]
    return hashlib.sha256(json.dumps(
        entries, separators=(",", ":"), ensure_ascii=True,
    ).encode("utf-8")).hexdigest()


def native_source_contract_sha256(
    path: Path, *, include_allocation: bool = False,
    source_document: dict | None = None,
) -> str:
    """Content identity for a native collector's *physical* training task.

    A learner on Linux and a collector on Windows cannot share literal
    `python`, `policy_worker`, scene or output paths. Hash the exact
    source configuration with only those machine-local locations replaced
    by the immutable content they select. Inference weights are independently
    bound by the manifest digest in the distributed collection work order.
    Reject missing files rather than trusting path spellings or empty hashes.
    """
    path = path.resolve(strict=True)
    source = (read_json_snapshot(path, 256 << 20)[1]
              if source_document is None else source_document)
    if not isinstance(source, dict) or not isinstance(source.get("levels"), list) or not source["levels"]:
        raise ValueError("native source contract requires explicit physical Levels")
    if (source.get("hivemind") is not None or source.get("model_updates") or
            source.get("recover_notifications") or
            source.get("recover_outcome_journals") or
            "rollout_bundles" in source):
        raise ValueError("distributed native source contract requires fresh model-only Levels")

    file_cache = {}
    json_identities = {}

    def json_identity(file):
        file = file.resolve(strict=True)
        if file not in json_identities:
            # Inspect and fingerprint the same parsed document. Reading the
            # scene again for its digest could bind a different revision from
            # the one whose frozen-policy status was checked.
            document = load_unique_json(read_bounded_snapshot(file, 256 << 20).decode("utf-8"))
            packed = json.dumps(
                document, sort_keys=True, separators=(",", ":"), allow_nan=False,
            )
            json_identities[file] = (
                hashlib.sha256(packed.encode("utf-8")).hexdigest(),
                isinstance(document, dict),
                isinstance(document, dict) and document.get("policy_gameplay") is True,
            )
        return json_identities[file]

    def sha_file(value, *, python_source=False, json_source=False):
        if not isinstance(value, str) or not value:
            raise ValueError("native source contract requires a real local source file")
        file = Path(value)
        if not file.is_absolute():
            file = path.parent / file
        file = file.resolve(strict=True)
        if file not in file_cache:
            file_cache[file] = {}
        kind = "python" if python_source else "json" if json_source else "bytes"
        if kind not in file_cache[file]:
            if python_source:
                digest = normalized_python_source_sha256(file)
            elif json_source:
                # Git CRLF checkouts, indentation and field order must not
                # prevent equivalent native Stage/scene JSON from sharing
                # one learning task. Hash the parsed source values exactly.
                digest = json_identity(file)[0]
            else:
                digest = file_sha256(file)
            file_cache[file][kind] = digest
        return file_cache[file][kind]

    # Output journals, interpreter installation, and model locations are
    # execution plumbing. No gameplay/simulation property is dropped.
    execution_only = {
        "python", "policy_worker", "model_manifest",
        "connection_checkpoint", "notifications", "rollout_summary",
        "policy_capture",
    }
    if not include_allocation:
        # The v2 identity excludes collector capacity. Each work order
        # separately pins World indexes, processes and physics workers.
        execution_only.update((
            "rollout_worlds", "rollout_world_start", "rollout_workers",
            "physics_workers",
        ))
    # Old in-flight orders used the v1 hash, which included those resource
    # fields. Allow checking that historical value without changing it.
    portable = {
        key: value for key, value in source.items()
        if key not in execution_only
    }
    portable["policy_worker_source_sha256"] = sha_file(
        source.get("policy_worker"), python_source=True,
    )
    for key in ("collision_matrix", "stage_palette"):
        if key in portable and portable[key] is not None:
            portable[key] = {"source_sha256": sha_file(portable[key], json_source=True)}
    portable["levels"] = []
    for level in source["levels"]:
        if not isinstance(level, dict) or not isinstance(level.get("scene"), str):
            raise ValueError("native source contract requires every Level scene")
        row = dict(level)
        # A source with policy_gameplay=true has no frozen MA-POCA reward
        # denominators, even though a real opponent model is present.
        # Distributed collectors must reject it before any work orders
        # can identify or dispatch apparently trainable experiences.
        scene_path = Path(level["scene"])
        if not scene_path.is_absolute():
            scene_path = path.parent / scene_path
        _, is_object, is_policy_gameplay = json_identity(scene_path)
        if not is_object or is_policy_gameplay:
            raise ValueError("distributed native training requires a frozen policy episode")
        row["scene"] = {"source_sha256": sha_file(level["scene"], json_source=True)}
        portable["levels"].append(row)
    payload = json.dumps(portable, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()


def check_learner(manifest: Path, checkpoint: Path, slot: int | None) -> str:
    record = json.loads(manifest.read_text(encoding="utf-8"))
    digest = file_sha256(checkpoint)
    check_learner_manifest(record, digest, slot)
    return digest


def check_learner_manifest(record: dict, digest: str, slot: int | None) -> None:
    """Validate the learner slot against a checkpoint identity."""
    if record.get("format") != "bees-native-model-v1" or not isinstance(record.get("models"), list):
        raise ValueError("native training requires a generated model manifest")
    models = record["models"]
    matching = {
        item["slot"] for item in models
        if item["backend"] == "mlagents" and item["sha256"] == digest
    }
    if slot is None:
        if not matching or matching != {item["slot"] for item in models}:
            raise ValueError("mixed-checkpoint training requires --learner-slot")
    elif slot not in matching:
        raise ValueError("learner slot must identify the supplied input checkpoint")


# Source scenes are parsed only at worker startup. These counters capture
# actual avoided episode reconstruction and are portable across Linux/
# Windows and between single-process, sharded and remote collectors.
SCENE_CACHE_COUNT_FIELDS = (
    "distinct_source_documents", "distinct_parsed_layouts",
    "worlds_initialized", "episodes_recycled", "source_parse_count",
    "recycle_source_parses_avoided",
)
SCENE_CACHE_TIME_FIELDS = (
    "source_parse_wall_seconds", "initial_template_clone_wall_seconds",
    "recycled_template_clone_wall_seconds",
)


def verified_source_scene_cache(value, worlds: int, episodes: int):
    """Retain measured template reuse without fabricating old-run data."""
    if value is None:
        return None
    if (not isinstance(value, dict) or
            any(type(value.get(key)) is not int or value[key] < 0
                for key in SCENE_CACHE_COUNT_FIELDS) or
            any(type(value.get(key)) not in (float, int) or
                not math.isfinite(value[key]) or value[key] < 0
                for key in SCENE_CACHE_TIME_FIELDS) or
            value["worlds_initialized"] != worlds or
            value["episodes_recycled"] != episodes - worlds or
            value["recycle_source_parses_avoided"] != value["episodes_recycled"] or
            not 1 <= value["distinct_source_documents"] <=
                value["distinct_parsed_layouts"] <= worlds or
            value["source_parse_count"] != value["distinct_parsed_layouts"]):
        raise ValueError("native source-scene cache counters contradict completed Worlds")
    return {key: value[key] for key in
            (*SCENE_CACHE_COUNT_FIELDS, *SCENE_CACHE_TIME_FIELDS)}


def combined_source_scene_cache(rows):
    """Aggregate per-process CPU work, never claim globally unique scenes."""
    if not rows or not all("source_scene_template_cache" in row for row in rows):
        return None
    return {
        "scope": "sum_of_process_local_source_work",
        **{key: sum(row["source_scene_template_cache"][key] for row in rows)
           for key in (*SCENE_CACHE_COUNT_FIELDS, *SCENE_CACHE_TIME_FIELDS)},
    }


class RolloutProcessSampler:
    """Low-frequency observation of concurrently executing native shards.

    Sample the Rust simulator and its resident Python inference descendants
    together, also retaining the simulator-only and child-only breakdown.
    Use process birth identities to avoid attributing a recycled PID.
    CPU deltas are lower bounds: short-lived children and the final partial
    sampling interval may be missed. RSS sums include shared pages.
    """
    def __init__(self, interval=1.0, simulator_via_cargo=False):
        import time
        self.simulator_via_cargo = simulator_via_cargo
        try:
            import psutil
        except ImportError:
            psutil = None
        self.psutil = psutil
        self.interval = interval
        self.next_sample = 0.0
        self.previous = {}
        self.last_sample = None
        self.scopes = {}
        self.time = time.monotonic

    def _observe(self, name, current, previous, elapsed):
        row = self.scopes.setdefault(name, {
            "sample_count": 0, "rss_sum_bytes": 0,
            "rss_peak_bytes": 0, "observed_cpu_seconds": 0.0,
            "cpu_observation_wall_seconds": 0.0,
        })
        if current:
            rss = sum(value[1] for value in current.values())
            row["sample_count"] += 1
            row["rss_sum_bytes"] += rss
            row["rss_peak_bytes"] = max(row["rss_peak_bytes"], rss)
        if elapsed > 0 and current and previous:
            matched = current.keys() & previous.keys()
            if matched:
                row["observed_cpu_seconds"] += sum(
                    max(0.0, current[key][0] - previous[key][0]) for key in matched
                )
                row["cpu_observation_wall_seconds"] += elapsed

    def sample(self, processes, settled):
        if self.psutil is None:
            return
        now = self.time()
        if now < self.next_sample:
            return
        self.next_sample = now + self.interval
        current = {}
        all_simulators = {}
        all_inference = {}
        all_processes = {}
        for index, process in enumerate(processes):
            if process is None or index in settled:
                continue
            try:
                root = self.psutil.Process(process.pid)
                children = root.children(recursive=True)
            except (self.psutil.Error, OSError):
                continue
            # cargo run may still be compiling, or may remain the parent
            # of the actual simulator. Never attribute cargo or rustc
            # CPU/RSS to the simulator or its inference worker.
            simulator_pids, inference_pids = set(), set()
            for candidate in ((root, *children) if self.simulator_via_cargo else (root,)):
                try:
                    if self.simulator_via_cargo and candidate.name().lower() not in (
                        "policy_rollout", "policy_rollout.exe",
                    ):
                        continue
                    simulator_pids.add(candidate.pid)
                    inference_pids.update(
                        child.pid for child in candidate.children(recursive=True)
                    )
                except (self.psutil.Error, OSError):
                    continue
            worker_processes = {}
            for candidate in (root, *children):
                try:
                    with candidate.oneshot():
                        identity = candidate.pid, candidate.create_time()
                        times = candidate.cpu_times()
                        rss = candidate.memory_info().rss
                    observation = (times.user + times.system, rss)
                    worker_processes[identity] = observation
                    if candidate.pid in simulator_pids:
                        all_simulators[identity] = observation
                    elif candidate.pid in inference_pids:
                        all_inference[identity] = observation
                except (self.psutil.Error, OSError):
                    continue
            if worker_processes:
                current[f"worker_{index}"] = worker_processes
                all_processes.update(worker_processes)
        current["simulator_processes"] = all_simulators
        current["inference_descendants"] = all_inference
        current["collector_process_tree"] = all_processes
        elapsed = now - self.last_sample if self.last_sample is not None else 0.0
        for name, values in current.items():
            self._observe(name, values, self.previous.get(name, {}), elapsed)
        self.previous = current
        self.last_sample = now

    def summary(self, resumed):
        if self.psutil is None or not self.scopes.get("collector_process_tree", {}).get("sample_count"):
            return None
        return {
            "scope": "observed_current_invocation_process_tree",
            "cpu_seconds_are_lower_bounds": True,
            "rss_includes_shared_pages": True,
            "resumed_collection": resumed,
            "sample_interval_seconds": self.interval,
            "scopes": {
                name: {
                    "sample_count": row["sample_count"],
                    "rss_sample_mean_bytes": row["rss_sum_bytes"] / row["sample_count"],
                    "rss_sample_peak_bytes": row["rss_peak_bytes"],
                    **({
                        "observed_cpu_seconds": row["observed_cpu_seconds"],
                        "cpu_observation_wall_seconds": row["cpu_observation_wall_seconds"],
                        "observed_cpu_core_equivalents_lower_bound":
                            row["observed_cpu_seconds"] / row["cpu_observation_wall_seconds"],
                    } if row["cpu_observation_wall_seconds"] > 0 else {}),
                }
                for name, row in self.scopes.items() if row["sample_count"]
            },
        }


def combined_rollout_lifecycle_metrics(rows):
    """Preserve source lifecycle counters across process and machine boundaries.

    Optional counters are emitted only when every contributor measured them.
    In particular old collectors cannot silently turn absent group-lifetime
    evidence into zero admissions or reused group agents.
    """
    result = {}
    for group, required, optional in (
        ("reinforcement_arrivals",
         ("waves", "squads", "ships", "policy_agents"), ("group_agents",)),
        ("reinforcement_wakeup_work",
         ("idle_ticks_skipped", "wakeup_scans"), ()),
        ("queen_minion_controllers",
         ("policy_minions_bound", "ungrouped_policy_minions_bound",
          "ordinary_minions_preserved"),
         ("retired_policy_routes_reclaimed", "recycled_group_agent_bindings")),
    ):
        if all(group in row for row in rows):
            values = [row[group] for row in rows]
            result[group] = {
                key: sum(value[key] for value in values)
                for key in required
            }
            for key in optional:
                if all(key in value for value in values):
                    result[group][key] = sum(value[key] for value in values)
    return result


def sync_directory(path: Path) -> None:
    if os.name == "posix":
        directory = os.open(path, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
        try:
            os.fsync(directory)
        finally:
            os.close(directory)


def _rename_new_linux(staged: Path, destination: Path) -> None:
    import ctypes
    import errno

    libc = ctypes.CDLL(None, use_errno=True)
    rename = getattr(libc, "renameat2", None)
    if rename is None:
        raise OSError(errno.ENOSYS, "renameat2 is unavailable")
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int,
                       ctypes.c_char_p, ctypes.c_uint)
    rename.restype = ctypes.c_int
    # AT_FDCWD and RENAME_NOREPLACE from Linux's renameat2 interface.
    if rename(-100, os.fsencode(staged), -100, os.fsencode(destination), 1) != 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), str(destination))


def publish_new_file(staged: Path, destination: Path) -> None:
    """Publish a completed same-directory file without replacing an existing one."""
    if os.name == "nt":
        os.rename(staged, destination)
        return
    if sys.platform == "linux":
        import errno
        try:
            _rename_new_linux(staged, destination)
            return
        except OSError as error:
            if error.errno not in (errno.ENOSYS, errno.EINVAL, errno.EOPNOTSUPP):
                raise
    # Filesystems without no-replace rename may still support hard links.
    os.link(staged, destination)


def publish_new_directory(staged: Path, destination: Path) -> None:
    """Publish a complete directory without replacing a concurrent publisher."""
    if os.name == "nt":
        os.rename(staged, destination)
    elif sys.platform == "linux":
        _rename_new_linux(staged, destination)
    else:
        raise OSError("create-only directory publication requires Windows or Linux")
    sync_directory(destination.parent)


def atomic_json(path: Path, value, *, create_only=False, private=False) -> None:
    """Publish a derived progress snapshot or a completed output receipt.

    The final path appears only after fully writing and syncing its content.
    Interrupted .pending files are never interpreted as accepted work.
    """
    pending = None
    try:
        candidate = path.with_name(f".{path.name}-{uuid.uuid4().hex}.pending")
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0)
        # Use the normal creation mode so shared receipts retain the
        # platform's umask-controlled permissions.
        descriptor = os.open(candidate, flags, 0o600 if private else 0o666)
        pending = candidate
        with os.fdopen(descriptor, "w", encoding="utf-8") as stream:
            json.dump(value, stream, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        if create_only:
            publish_new_file(pending, path)
        else:
            os.replace(pending, path)
        sync_directory(path.parent)
    finally:
        if pending is not None:
            pending.unlink(missing_ok=True)

if __name__ == "__main__":
    # Narrow operator/Hub probe: standard-library-only and no GPU/training
    # initialization. The same canonical function owns work orders and
    # collector receipts. Print only the validated physical-task SHA-256.
    import argparse
    parser = argparse.ArgumentParser(description="Native Bees source contract identity")
    parser.add_argument("source_contract", type=Path)
    parser.add_argument("--include-allocation", action="store_true",
                        help="read legacy v1 portable source identity")
    arguments = parser.parse_args()
    print(native_source_contract_sha256(
        arguments.source_contract, include_allocation=arguments.include_allocation,
    ), flush=True)
