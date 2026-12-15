#!/usr/bin/env python3
"""Portable, verified native MA-POCA collector inputs for another machine.

Export an issued collector's complete source scenes and model artifacts in
one immutable tar. Import materializes a machine-local run configuration
without changing its physical source contract or the model manifest bytes.
The collector then uses the existing run_distributed_collector.py unchanged.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys
import tarfile
import tempfile
import time

from native_training_artifacts import (
    check_learner_manifest, file_sha256, native_source_contract_sha256, sync_directory,
    publish_new_file, DigestWriter,
)
from transfer_policy_bundle import checked_order
from native_distributed_collection import load_unique_json

CHUNK = 1024 * 1024
MAX_BYTES = 8 * 1024 ** 3 - 1024 * 1024  # leave room for tar headers/padding
MAX_FILES = 512
SHA = re.compile(r"[0-9a-f]{64}\Z")
RESERVED = {"inputs.json", "orders.json", "run.json", "manifest.json",
            "checkpoint.pt", "trainer.yaml"}


def model_artifact_name(digest):
    if not isinstance(digest, str) or SHA.fullmatch(digest) is None:
        raise ValueError("native model manifest has invalid weight digest")
    return f"models/{digest}.model"


def legacy_model_artifact_name(name):
    # Older archives carried exactly the original relative manifest path.
    # Those existing jobs remain importable without permitting traversal.
    if (not isinstance(name, str) or not name or
            chr(92) in name or ":" in name or len(name) > 255):
        raise ValueError("legacy model path is not portable")
    path = PurePosixPath(name)
    if (path.is_absolute() or path.as_posix() != name or
            len(path.parts) > 8 or any(x in (".", "..") for x in path.parts) or
            path.parts[0] in ("scene", "source", ".") or
            name in RESERVED and name != "checkpoint.pt"):
        raise ValueError("legacy model path is unsafe")
    return name



def resolve_source(root, value):
    if not isinstance(value, str) or not value:
        raise ValueError("collector run has an invalid physical source file")
    candidate = Path(value)
    return (candidate if candidate.is_absolute() else root / candidate).resolve(strict=True)


def source_files(run_path, trainer_path, checkpoint_path, manifest_path, orders):
    run_path = Path(run_path).resolve(strict=True)
    trainer_path = Path(trainer_path).resolve(strict=True)
    checkpoint_path = Path(checkpoint_path).resolve(strict=True)
    manifest_path = Path(manifest_path).resolve(strict=True)
    document = json.loads(run_path.read_text(encoding="utf-8"))
    manifest_bytes = manifest_path.read_bytes()
    models = json.loads(manifest_bytes.decode("utf-8"))
    if (not isinstance(models, dict) or
            models.get("format") != "bees-native-model-v1" or
            not isinstance(models.get("models"), list)):
        raise ValueError("invalid native model manifest")
    if orders.get("source_run_contract_version") == 2:
        contract = native_source_contract_sha256(run_path)
    elif "source_run_contract_sha256" in orders:
        contract = native_source_contract_sha256(run_path, include_allocation=True)
    else:
        contract = file_sha256(run_path)
    expected_contract = orders.get("source_run_contract_sha256",
                                   orders.get("source_run_config_sha256"))
    if contract != expected_contract:
        raise ValueError("native scene or run contract differs from issued collector order")
    checkpoint_digest = file_sha256(checkpoint_path)
    manifest_digest = hashlib.sha256(manifest_bytes).hexdigest()
    verified_files = {checkpoint_path: checkpoint_digest, manifest_path: manifest_digest}
    if (checkpoint_digest != orders["input_checkpoint_sha256"] or
            manifest_digest != orders["input_manifest_sha256"]):
        raise ValueError("native model artifact changed from issued order")
    check_learner_manifest(models, checkpoint_digest, orders["learner_slot"])
    source = {
        "orders.json": Path(orders["_orders_file"]),
        "run.json": run_path,
        "trainer.yaml": trainer_path,
        "checkpoint.pt": checkpoint_path,
        "manifest.json": manifest_path,
    }
    for index, level in enumerate(document.get("levels", [])):
        name = f"scene/{index:04d}.json"
        source[name] = resolve_source(run_path.parent, level["scene"])
    for name in ("collision_matrix", "stage_palette"):
        if document.get(name) is not None:
            source[f"source/{name}.json"] = resolve_source(run_path.parent, document[name])
    # The *original* manifest bytes remain pinned by the work order. Its
    # paths may refer to previous round directories or even a Windows drive.
    # Ship verified bytes under content addresses instead; the resident
    # policy worker resolves these on the collector without rewriting the
    # pinned manifest or its Rust ABI handshake.
    for model in models["models"]:
        if not isinstance(model, dict):
            raise ValueError("native model manifest contains an invalid slot")
        digest = model.get("sha256")
        name = model_artifact_name(digest)
        artifact = resolve_source(manifest_path.parent, model.get("path"))
        if artifact not in verified_files:
            verified_files[artifact] = file_sha256(artifact)
        if verified_files[artifact] != digest:
            raise ValueError("manifest model weights differ from pinned digest")
        if digest == orders["input_checkpoint_sha256"]:
            continue  # checkpoint.pt already travels once in the archive
        if name not in source:
            source[name] = artifact
    if not 1 <= len(source) <= MAX_FILES:
        raise ValueError("portable input bundle exceeds source-file limit")
    if len(source) != len(set(source)):
        raise ValueError("portable input file name collision")
    return source, contract, verified_files


def tar_info(name, size):
    info = tarfile.TarInfo(name)
    info.size = size
    info.mode = 0o600
    info.mtime = 0
    return info


class HashingReader:
    def __init__(self, file):
        self.file = file
        self.hash = hashlib.sha256()
        self.length = 0

    def read(self, size=-1):
        chunk = self.file.read(size)
        self.hash.update(chunk)
        self.length += len(chunk)
        return chunk


def export_inputs(orders_file, collector_id, run, trainer, checkpoint, manifest, destination):
    started = time.perf_counter()
    orders_path = Path(orders_file).resolve(strict=True)
    if collector_id == "@round":
        # All collectors in one issued round share source scenes and weights.
        # One immutable archive avoids N duplicate disk copies and SHA scans.
        document = load_unique_json(orders_path.read_text(encoding="utf-8"))
        if (document.get("kind") != "native_distributed_collection_orders" or
                type(document.get("schema_version")) is not int or
                document["schema_version"] != 1 or
                not isinstance(document.get("jobs"), list) or
                not 1 <= len(document["jobs"]) <= 256):
            raise ValueError("invalid issued native distributed collection round")
        collector_ids = [job["id"] for job in document["jobs"]]
        for identity in collector_ids:
            checked_order(orders_path, identity)
        job = None
        orders = document
    else:
        orders, job = checked_order(orders_path, collector_id)
        collector_ids = [collector_id]
    # The helper needs the exact original orders bytes in the tar, not a
    # second independently serialized work order.
    orders = dict(orders)
    orders["_orders_file"] = str(orders_path)
    sources, contract, verified_files = source_files(run, trainer, checkpoint, manifest, orders)
    if sources["orders.json"] != orders_path:
        raise ValueError("issued order bytes could not be pinned")
    files = {}
    total = 0
    for name, source in sorted(sources.items()):
        if source.is_symlink() or not source.is_file():
            raise ValueError("native portable source is not a regular file")
        size = source.stat().st_size
        if size <= 0 or size > MAX_BYTES or total + size > MAX_BYTES:
            raise ValueError("native collector inputs exceed transfer limits")
        total += size
        if source not in verified_files:
            verified_files[source] = file_sha256(source)
        files[name] = {"bytes": size, "sha256": verified_files[source]}
    metadata = {
        "kind": "native_collector_inputs", "schema_version": 1,
        "collector_id": collector_id,
        "collection_ids": {
            item["id"]: item["collection_id"] for item in orders["jobs"]
            if item["id"] in collector_ids
        },
        "source_contract_sha256": contract,
        "input_checkpoint_sha256": orders["input_checkpoint_sha256"],
        "input_manifest_sha256": orders["input_manifest_sha256"],
        "files": files,
    }
    header = json.dumps(metadata, sort_keys=True, separators=(",", ":")).encode("utf-8")
    target = Path(destination).absolute()
    parent = target.parent.resolve(strict=True)
    if target.exists() or target.is_symlink():
        raise FileExistsError(f"native collector input archive already exists: {target}")
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w+b", prefix=".native-inputs-",
                                         suffix=".partial", dir=parent, delete=False) as output:
            temporary = Path(output.name)
            archive_writer = DigestWriter(output)
            with tarfile.open(fileobj=archive_writer, mode="w|", format=tarfile.PAX_FORMAT) as archive:
                archive.addfile(tar_info("inputs.json", len(header)), io.BytesIO(header))
                for name, source in sorted(sources.items()):
                    expected = files[name]
                    with source.open("rb") as body:
                        stream = HashingReader(body)
                        archive.addfile(tar_info(name, expected["bytes"]), stream)
                        if stream.length != expected["bytes"] or stream.hash.hexdigest() != expected["sha256"]:
                            raise ValueError(f"source artifact changed while exporting: {name}")
            output.flush()
            os.fsync(output.fileno())
        publish_new_file(temporary, target)
        sync_directory(parent)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return {"kind": "native_collector_inputs_exported", "collector_id": collector_id,
            "archive": str(target), "files": len(files), "source_bytes": total,
            "archive_bytes": archive_writer.bytes_written,
            "archive_sha256": archive_writer.digest.hexdigest(),
            "wall_seconds": time.perf_counter() - started}


def _materialize_verified_model(source, alias, digest, root, files):
    """Alias a verified staged file, hashing only if a copy is necessary."""
    if alias.exists():
        name = alias.relative_to(root).as_posix()
        if files.get(name, {}).get("sha256") != digest:
            raise ValueError("portable model-store alias differs from pinned weights")
        return
    try:
        os.link(source, alias)
        return
    except OSError:
        pass
    copied = hashlib.sha256()
    with source.open("rb") as src, alias.open("xb") as dst:
        while block := src.read(CHUNK):
            dst.write(block)
            copied.update(block)
        dst.flush()
        os.fsync(dst.fileno())
    if copied.hexdigest() != digest:
        raise ValueError("portable model-store copy differs from pinned weights")


def import_inputs(archive_path, destination, policy_worker, interpreter=None,
                  collector_id=None, *, reuse_existing=False):
    started = time.perf_counter()
    archive_path = Path(archive_path).resolve(strict=True)
    target = Path(destination).absolute()
    parent = target.parent.resolve(strict=True)
    if target.is_symlink() or (target.exists() and
            (not reuse_existing or not target.is_dir())):
        raise FileExistsError(f"collector source destination must be an owned directory: {target}")
    existing = target.exists()
    policy_worker = Path(policy_worker).resolve(strict=True)
    if not policy_worker.is_file():
        raise ValueError("native collector needs an installed local policy worker")
    with tempfile.TemporaryDirectory(prefix=".native-input-import-", dir=parent) as staging:
        root = Path(staging) / "bundle"
        root.mkdir()
        with tarfile.open(archive_path, mode="r|") as tar:
            members = iter(tar)
            first = next(members, None)
            if first is None or first.name != "inputs.json" or not first.isfile() or first.size > 256 * 1024:
                raise ValueError("native collector input archive has no bounded manifest")
            header_stream = tar.extractfile(first)
            if header_stream is None:
                raise ValueError("native collector input manifest cannot be read")
            info = json.loads(header_stream.read())
            if (info.get("kind") != "native_collector_inputs" or
                    info.get("schema_version") != 1 or
                    not isinstance(info.get("files"), dict) or
                    not 1 <= len(info["files"]) <= MAX_FILES):
                raise ValueError("native collector input archive has an invalid manifest")
            files = info["files"]
            legacy_archive = "collection_ids" not in info
            remaining = set(files)
            total = 0
            for item in members:
                name = item.name
                if name not in remaining or not item.isfile():
                    raise ValueError(f"unexpected or duplicate native collector artifact: {name}")
                record = files[name]
                if (not isinstance(record, dict) or set(record) != {"bytes", "sha256"} or
                        type(record["bytes"]) is not int or record["bytes"] <= 0 or
                        not SHA.fullmatch(str(record["sha256"])) or
                        item.size != record["bytes"] or
                        total + item.size > MAX_BYTES):
                    raise ValueError("invalid native collector artifact identity or size")
                # Tar member names are never used until validated against
                # the schema's allowable paths and the fresh staging root.
                if name not in RESERVED:
                    allowed = (re.fullmatch(r"scene/[0-9]{4}\.json", name) is not None or
                        name in ("source/collision_matrix.json", "source/stage_palette.json") or
                        re.fullmatch(r"models/[0-9a-f]{64}\.model", name) is not None)
                    if not allowed and legacy_archive:
                        try:
                            allowed = legacy_model_artifact_name(name) == name
                        except ValueError:
                            allowed = False
                    if not allowed:
                        raise ValueError(f"unsafe native input artifact path: {name}")
                member_path = PurePosixPath(name)
                if (member_path.is_absolute() or len(member_path.parts) > 8 or
                        any(component in (".", "..") for component in member_path.parts)):
                    raise ValueError("native source archive path escaped its root")
                destination_file = root.joinpath(*member_path.parts)
                destination_file.parent.mkdir(parents=True, exist_ok=True)
                stream = tar.extractfile(item)
                if stream is None:
                    raise ValueError("missing native source archive bytes")
                digest = hashlib.sha256()
                with destination_file.open("xb") as output:
                    remaining_bytes = item.size
                    while remaining_bytes:
                        chunk = stream.read(min(CHUNK, remaining_bytes))
                        if not chunk:
                            raise ValueError("truncated native source archive")
                        output.write(chunk)
                        digest.update(chunk)
                        remaining_bytes -= len(chunk)
                    output.flush()
                    os.fsync(output.fileno())
                if digest.hexdigest() != record["sha256"]:
                    raise ValueError(f"native source artifact digest mismatch: {name}")
                remaining.remove(name)
                total += item.size
            if remaining:
                raise ValueError("native collector input archive is missing source artifacts")
        orders_file = root / "orders.json"
        selected = collector_id or info.get("collector_id")
        if selected == "@round" or not isinstance(selected, str):
            raise ValueError("shared collector input archive requires explicit collector identity")
        orders, job = checked_order(orders_file, selected)
        identities = info.get("collection_ids")
        if legacy_archive:
            if (info.get("collector_id") != selected or
                    info.get("collection_id") != job["collection_id"]):
                raise ValueError("legacy collector identity differs from its issued order")
        else:
            if (not isinstance(identities, dict) or
                    identities.get(selected) != job["collection_id"] or
                    (info.get("collector_id") != "@round" and
                     (info.get("collector_id") != selected or
                      len(identities) != 1))):
                raise ValueError("native collector identity differs from its issued order")
            if info.get("collector_id") == "@round" and (
                len(identities) != len(orders["jobs"]) or
                any(identities.get(entry["id"]) != entry["collection_id"]
                    for entry in orders["jobs"])
            ):
                raise ValueError("shared collector archive differs from issued round")
        # Every extracted file was hashed against its record while streaming
        # into the private staging directory. Bind those verified digests to
        # the issued order without rereading large weights for every slot.
        if (files.get("manifest.json", {}).get("sha256") != orders["input_manifest_sha256"] or
                files.get("checkpoint.pt", {}).get("sha256") != orders["input_checkpoint_sha256"]):
            raise ValueError("native collector model inputs differ from its issued order")
        models = json.loads((root / "manifest.json").read_text(encoding="utf-8"))
        if models.get("format") != "bees-native-model-v1" or not isinstance(models.get("models"), list):
            raise ValueError("collector model manifest is invalid")
        expected_files = set(RESERVED) - {"inputs.json"}
        checkpoint_sha = orders["input_checkpoint_sha256"]
        for model in models["models"]:
            if not isinstance(model, dict):
                raise ValueError("portable model has invalid slot")
            digest = model.get("sha256")
            name = (legacy_model_artifact_name(model.get("path"))
                    if legacy_archive else model_artifact_name(digest))
            if digest == checkpoint_sha:
                if legacy_archive and name != "checkpoint.pt":
                    expected_files.add(name)
                    if files.get(name, {}).get("sha256") != digest:
                        raise ValueError("legacy learner model artifact changed")
            else:
                expected_files.add(name)
                if files.get(name, {}).get("sha256") != digest:
                    raise ValueError("portable frozen model weights failed verification")
        run = json.loads((root / "run.json").read_text(encoding="utf-8"))
        for index in range(len(run.get("levels", []))):
            expected_files.add(f"scene/{index:04d}.json")
        for name in ("collision_matrix", "stage_palette"):
            if run.get(name) is not None:
                expected_files.add(f"source/{name}.json")
        if set(files) != expected_files:
            raise ValueError("collector input archive contains unissued source artifacts")
        # Materialize the learner checkpoint's content-addressed alias
        # without duplicating its bytes on normal local filesystems.
        models_dir = root / "models"
        models_dir.mkdir(exist_ok=True)
        if legacy_archive:
            verified_aliases = set()
            for model in models["models"]:
                digest = model["sha256"]
                if digest == checkpoint_sha or digest in verified_aliases:
                    continue
                alias = models_dir / (digest + ".model")
                _materialize_verified_model(
                    root / legacy_model_artifact_name(model["path"]), alias, digest, root, files,
                )
                verified_aliases.add(digest)
        checkpoint_alias = models_dir / (checkpoint_sha + ".model")
        _materialize_verified_model(
            root / "checkpoint.pt", checkpoint_alias, checkpoint_sha, root, files,
        )
        if len(run.get("levels", [])) != len([
                name for name in files if re.fullmatch(r"scene/[0-9]{4}\.json", name)]):
            raise ValueError("collector Level source count changed")
        for index, level in enumerate(run["levels"]):
            level["scene"] = f"scene/{index:04d}.json"
        for name in ("collision_matrix", "stage_palette"):
            if run.get(name) is not None:
                run[name] = f"source/{name}.json"
        run["python"] = interpreter or sys.executable
        run["policy_worker"] = str(policy_worker)
        run["model_manifest"] = "manifest.json"
        # Rewrite only machine paths. The imported scene and policy worker
        # must reconstruct the learner's EXACT portable physical contract.
        with (root / "run.json").open("w", encoding="utf-8") as output:
            json.dump(run, output, indent=2)
            output.write("\n")
        source_version = orders.get("source_run_contract_version")
        actual = (native_source_contract_sha256(root / "run.json",
                                               include_allocation=source_version != 2)
                  if "source_run_contract_sha256" in orders
                  else file_sha256(root / "run.json"))
        expected = orders.get("source_run_contract_sha256",
                              orders.get("source_run_config_sha256"))
        if actual != expected or info.get("source_contract_sha256") != expected:
            raise ValueError("local native collector scene or policy worker differs from issued task")
        # The extracted checkpoint and manifest were already hashed against
        # the issued order while streaming into this private staging root.
        check_learner_manifest(models, checkpoint_sha, orders["learner_slot"])
        if existing:
            # The old native rollout has hardcoded absolute model and scene
            # paths inside its immutable run.json. Reconstruct the approved
            # archive into a fresh private staging directory, then compare
            # EVERY source file byte-for-byte before retaining that old path.
            # A matching work-order digest by itself is not sufficient:
            # local installed Python/model paths may have changed.
            def pinned_files(directory):
                found = {}
                identities = {}
                for candidate in directory.rglob("*"):
                    metadata = candidate.lstat()
                    if stat.S_ISLNK(metadata.st_mode):
                        raise ValueError("native collector source cannot contain symlinks")
                    if stat.S_ISREG(metadata.st_mode):
                        identity = (metadata.st_dev, metadata.st_ino, metadata.st_size,
                                    metadata.st_mtime_ns, metadata.st_ctime_ns)
                        digest = identities.get(identity) if metadata.st_ino else None
                        if digest is None:
                            flags = (os.O_RDONLY | getattr(os, "O_BINARY", 0) |
                                     getattr(os, "O_NOFOLLOW", 0) |
                                     getattr(os, "O_NONBLOCK", 0))
                            with os.fdopen(os.open(candidate, flags), "rb") as stream:
                                opened = os.fstat(stream.fileno())
                                if (not stat.S_ISREG(opened.st_mode) or
                                        not os.path.samestat(metadata, opened)):
                                    raise ValueError("native collector source changed while opening")
                                hasher = hashlib.sha256()
                                while block := stream.read(CHUNK):
                                    hasher.update(block)
                                finished = os.fstat(stream.fileno())
                                if (opened.st_size, opened.st_mtime_ns, opened.st_ctime_ns) != (
                                        finished.st_size, finished.st_mtime_ns, finished.st_ctime_ns):
                                    raise ValueError("native collector source changed while reading")
                                digest = hasher.hexdigest()
                            if metadata.st_ino:
                                identities[identity] = digest
                        current = candidate.lstat()
                        if identity != (current.st_dev, current.st_ino, current.st_size,
                                        current.st_mtime_ns, current.st_ctime_ns):
                            raise ValueError("native collector source changed during recovery")
                        found[candidate.relative_to(directory).as_posix()] = digest
                    elif not stat.S_ISDIR(metadata.st_mode):
                        raise ValueError("native collector source contains unexpected filesystem entries")
                return found
            # Extraction already checked every archived file. The rewritten
            # run and content-addressed aliases are the only additions or
            # changes in the private staging directory.
            expected = {name: record["sha256"] for name, record in files.items()}
            expected["run.json"] = file_sha256(root / "run.json")
            expected[f"models/{checkpoint_sha}.model"] = checkpoint_sha
            if legacy_archive:
                for model in models["models"]:
                    digest = model["sha256"]
                    expected[f"models/{digest}.model"] = digest
            if pinned_files(target) != expected:
                raise ValueError("native collector's original imported inputs differ from the issued archive")
        else:
            root.rename(target)
            sync_directory(parent)
    return {
        "kind": "native_collector_inputs_imported", "collector_id": selected,
        "directory": str(target), "source_contract_sha256": actual,
        "files": len(files), "source_bytes": total,
        "reused": existing,
        "wall_seconds": time.perf_counter() - started,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    export = commands.add_parser("export")
    export.add_argument("--orders", required=True, type=Path)
    export.add_argument("--collector-id", required=True,
                        help="issued collector ID, or '@round' to share one archive per round")
    export.add_argument("--run-config", required=True, type=Path)
    export.add_argument("--trainer-config", required=True, type=Path)
    export.add_argument("--checkpoint", required=True, type=Path)
    export.add_argument("--model-manifest", required=True, type=Path)
    export.add_argument("--archive", required=True, type=Path)
    imp = commands.add_parser("import")
    imp.add_argument("--archive", required=True, type=Path)
    imp.add_argument("--destination", required=True, type=Path)
    imp.add_argument("--collector-id",
                     help="required for archives shared by all issued collectors")
    imp.add_argument("--policy-worker", type=Path, default=Path(__file__).with_name("policy_worker.py"))
    imp.add_argument("--python")
    args = parser.parse_args()
    if args.command == "export":
        result = export_inputs(args.orders, args.collector_id,
                               args.run_config, args.trainer_config, args.checkpoint,
                               args.model_manifest, args.archive)
    else:
        result = import_inputs(args.archive, args.destination,
                               args.policy_worker, args.python, args.collector_id)
    print(json.dumps(result, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
