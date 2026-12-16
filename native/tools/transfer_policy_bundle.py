#!/usr/bin/env python3
"""Transfer an immutable native rollout bundle between machines without shared storage.

The exported tar contains only an approved collection receipt and its captured
files. Imports verify the work order, every artifact digest, and all archive
paths before atomically publishing the existing collector inbox layout. This
is transport, not a second collector, training protocol or job scheduler.
"""

import argparse
from contextlib import contextmanager
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import tarfile
import time
from tempfile import TemporaryDirectory, NamedTemporaryFile

from native_distributed_collection import (
    verify_bundle, read_bundle_receipt, load_unique_json,
    MAX_BUNDLE_RECEIPT_BYTES,
)
from native_training_artifacts import (
    DigestWriter, file_sha256, sync_directory, publish_new_file, publish_new_directory,
    read_json_snapshot,
)


DIGEST = re.compile(r"[0-9a-f]{64}\Z")
BUNDLE_NAME = re.compile(r"[A-Za-z0-9_-]{1,96}\Z")
MAX_RECEIPT_BYTES = MAX_BUNDLE_RECEIPT_BYTES
MAX_ARCHIVE_BYTES = 8 * 1024 ** 3
CHUNK = 1024 * 1024
UPLOAD_RECEIPT = ".native-upload-receipt.json"


class BoundedArchiveWriter(DigestWriter):
    """Stop archive construction before writing past the transport cap."""

    def write(self, data):
        if len(data) > MAX_ARCHIVE_BYTES - self.bytes_written:
            raise ValueError("native rollout archive exceeds transfer size limit")
        return super().write(data)


@contextmanager
def stable_bundle_file(path):
    """Pin a regular bundle file for the entire streaming operation."""
    path = Path(path)
    original = path.lstat()
    if not stat.S_ISREG(original.st_mode):
        raise ValueError(f"bundle file is not a regular file: {path}")
    flags = (os.O_RDONLY | getattr(os, "O_BINARY", 0) |
             getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0))
    with os.fdopen(os.open(path, flags), "rb") as stream:
        opened = os.fstat(stream.fileno())
        if not stat.S_ISREG(opened.st_mode) or not os.path.samestat(original, opened):
            raise ValueError(f"bundle file changed before opening: {path}")
        yield stream, opened
        final = os.fstat(stream.fileno())
        current = path.lstat()
        if (not os.path.samestat(opened, current) or
                (opened.st_size, opened.st_mtime_ns, opened.st_ctime_ns) !=
                (final.st_size, final.st_mtime_ns, final.st_ctime_ns)):
            raise ValueError(f"bundle file changed while reading: {path}")


def checked_order(path, collector_id):
    orders = load_unique_json(Path(path).read_text(encoding="utf-8"))
    if (not isinstance(orders, dict) or
            orders.get("kind") != "native_distributed_collection_orders" or
            type(orders.get("schema_version")) is not int or
            orders["schema_version"] != 1 or
            not isinstance(orders.get("jobs"), list)):
        raise ValueError("expected issued native distributed collection orders")
    jobs = [job for job in orders["jobs"]
            if isinstance(job, dict) and job.get("id") == collector_id]
    if len(jobs) != 1:
        raise ValueError("collector is not uniquely present in the issued work order")
    job = jobs[0]
    name = job.get("bundle_directory")
    if not isinstance(name, str) or not BUNDLE_NAME.fullmatch(name):
        raise ValueError("collector bundle destination is not a safe directory name")
    return orders, job


def artifact_paths(receipt):
    """Only original capture/journal files may travel with this receipt."""
    captures = receipt.get("captures")
    if not isinstance(captures, list) or not captures or len(captures) > 256:
        raise ValueError("native bundle has an invalid capture list")
    files = {}
    # Register the receipt and acknowledgement as files too. A path must
    # remain distinct on case-insensitive filesystems and must not turn an
    # existing file into a directory during extraction.
    components = {name.upper(): (name, False) for name in
                  ("rollout-bundle.json", UPLOAD_RECEIPT)}
    for capture in captures:
        if not isinstance(capture, dict) or set(capture) != {"policy_capture", "notifications"}:
            raise ValueError("native bundle has incomplete capture/journal pairs")
        for record in capture.values():
            if not isinstance(record, dict):
                raise ValueError("invalid captured artifact")
            name, sha = record.get("path"), record.get("sha256")
            if not isinstance(name, str) or not isinstance(sha, str) or not DIGEST.fullmatch(sha):
                raise ValueError("captured artifact has an invalid name or digest")
            parts = name.split("/")
            if (len(name.encode("utf-8")) > 4096 or len(parts) > 64 or any(
                    not part or part in (".", "..") or part.endswith((" ", ".")) or
                    len(part.encode("utf-8")) > 255 or
                    len(part.encode("utf-16-le")) > 510 or
                    any(ord(char) < 32 or char in '<>:\\"|?*\\\\' for char in part) or
                    re.fullmatch(r"(?:CON|PRN|AUX|NUL|(?:COM|LPT)[1-9¹²³])",
                                 part.split(".", 1)[0].rstrip(" .").upper())
                    for part in parts)):
                raise ValueError("captured artifact path is unsafe or duplicated")
            for index in range(len(parts)):
                original = "/".join(parts[:index + 1])
                key = original.upper()
                directory = index < len(parts) - 1
                previous = components.get(key)
                if previous is not None and (previous != (original, True) or not directory):
                    raise ValueError("captured artifact paths collide on Windows")
                components[key] = (original, directory)
            files[name] = sha
    return files


def verify_bundle_files(receipt_path, *, expected_receipt_sha256=None):
    """Verify a published collector's captures at the consumer boundary.

    Work-order verification checks the receipt identity; this check pins the
    actual on-disk observations before recovery or learner dispatch. Archive
    import already hashes streamed files before atomic publication, so it
    deliberately calls only verify_bundle until extraction is complete.
    """
    receipt_path = Path(receipt_path)
    root = receipt_path.parent
    if (root.is_symlink() or not root.is_dir() or
            receipt_path.is_symlink() or not receipt_path.is_file()):
        raise ValueError("native collector has no owned published receipt")
    raw = read_bundle_receipt(receipt_path)
    # A collector may update a local inbox concurrently. Bind the capture
    # files to the exact receipt already checked against the issued order;
    # never accept a different manifest between these two validations.
    if (expected_receipt_sha256 is not None and
            hashlib.sha256(raw).hexdigest() != expected_receipt_sha256):
        raise ValueError("collector receipt changed after work-order validation")
    expected = artifact_paths(load_unique_json(raw))
    canonical = root.resolve(strict=True)
    for name, digest in expected.items():
        target = root
        for part in PurePosixPath(name).parts:
            target = target / part
            if target.is_symlink():
                raise ValueError(f"collector artifact uses a symlink: {name}")
        if (not target.is_file() or
                not target.resolve(strict=True).is_relative_to(canonical) or
                file_sha256(target) != digest):
            raise ValueError(f"collector artifact differs from its receipt: {name}")


class DigestReader:
    """Hash the same bytes tarfile writes, with no second artifact read."""
    def __init__(self, stream):
        self.stream = stream
        self.digest = hashlib.sha256()
        self.bytes_read = 0

    def read(self, length=-1):
        data = self.stream.read(length)
        self.digest.update(data)
        self.bytes_read += len(data)
        return data


def archive_info(name, size):
    info = tarfile.TarInfo(name)
    info.size = size
    info.mode = 0o600
    info.mtime = 0
    return info


def export_bundle_archive(receipt_path, job, orders, archive_path):
    started = time.perf_counter()
    receipt_path = Path(receipt_path).resolve(strict=True)
    bundle_root = receipt_path.parent
    archive_path = Path(archive_path).absolute()
    archive_parent = archive_path.parent.resolve(strict=True)
    if not archive_parent.is_dir() or archive_path.exists() or archive_path.is_symlink():
        raise FileExistsError(f"archive output must be a new file in an existing directory: {archive_path}")
    verify_bundle(receipt_path, job, orders)
    raw = read_bundle_receipt(receipt_path)
    files = artifact_paths(load_unique_json(raw))
    temporary = None
    transferred = 0
    try:
        with NamedTemporaryFile(mode="w+b", prefix=".native-bundle-", suffix=".partial",
                                dir=archive_parent, delete=False) as sink:
            temporary = Path(sink.name)
            archive_writer = BoundedArchiveWriter(sink)
            with tarfile.open(fileobj=archive_writer, mode="w|", format=tarfile.PAX_FORMAT) as archive:
                archive.addfile(archive_info("rollout-bundle.json", len(raw)), io.BytesIO(raw))
                for name, expected in sorted(files.items()):
                    source = bundle_root
                    for part in PurePosixPath(name).parts:
                        source = source / part
                        if source.is_symlink():
                            raise ValueError(
                                f"collector artifact uses a symlink: {name}"
                            )
                    # Never follow a collector artifact through a symlink or
                    # outside the approved bundle root, on any platform.
                    if (not source.is_file() or
                            not source.resolve(strict=True).is_relative_to(bundle_root)):
                        raise ValueError(f"collector artifact escaped its bundle: {name}")
                    with stable_bundle_file(source) as (stream, metadata):
                        size = metadata.st_size
                        reader = DigestReader(stream)
                        archive.addfile(archive_info(name, size), reader)
                        if reader.bytes_read != size or reader.digest.hexdigest() != expected:
                            raise ValueError(f"collector artifact changed before export: {name}")
                    transferred += size
            sink.flush()
            os.fsync(sink.fileno())
        publish_new_file(temporary, archive_path)
        sync_directory(archive_parent)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return {
        "archive": str(archive_path),
        "archive_sha256": archive_writer.digest.hexdigest(),
        "capture_files": len(files),
        "capture_bytes": transferred,
        "archive_bytes": archive_writer.bytes_written,
        "archive_export_wall_seconds": time.perf_counter() - started,
    }



def verified_existing_bundle_archive(receipt_path, job, orders, archive_path):
    """Reuse an immutable completed export without reallocating a collector.

    A durable export may have reached its final path immediately before the
    collector or its network connection died. Re-read the archived receipt
    and every captured artifact through the established work-order hashes;
    a matching filename or a tar checksum alone is not proof of lineage.
    This rare recovery path streams bytes with bounded memory.
    """
    archive = Path(archive_path).absolute()
    if archive.is_symlink() or not archive.is_file():
        raise ValueError("prior collector archive is not an owned regular file")
    source_receipt = Path(receipt_path).resolve(strict=True)
    verified = verify_bundle(source_receipt, job, orders)
    raw = read_bundle_receipt(source_receipt)
    expected = artifact_paths(load_unique_json(raw))
    seen = set()
    capture_bytes = 0
    with stable_bundle_file(archive) as (archive_stream, archive_metadata):
        if not 0 < archive_metadata.st_size <= MAX_ARCHIVE_BYTES:
            raise ValueError("existing native archive exceeds transfer size limit")
        with tarfile.open(fileobj=archive_stream, mode="r|") as stream:
            for index, member in enumerate(stream):
                if not member.isfile():
                    raise ValueError("existing native archive contains a non-file entry")
                reader = stream.extractfile(member)
                if reader is None:
                    raise ValueError("existing native archive has a missing file stream")
                if index == 0:
                    if (member.name != "rollout-bundle.json" or
                            member.size != len(raw) or
                            reader.read(MAX_RECEIPT_BYTES + 1) != raw):
                        raise ValueError("existing native archive has a different rollout receipt")
                    continue
                name = member.name
                if name not in expected or name in seen:
                    raise ValueError("existing native archive has an unexpected or duplicate artifact")
                digest = hashlib.sha256()
                length = 0
                while True:
                    block = reader.read(CHUNK)
                    if not block:
                        break
                    digest.update(block)
                    length += len(block)
                if length != member.size or digest.hexdigest() != expected[name]:
                    raise ValueError(f"existing native archive changed captured artifact: {name}")
                seen.add(name)
                capture_bytes += length
        archive_stream.seek(0)
        archive_digest = hashlib.sha256()
        remaining = archive_metadata.st_size
        while remaining:
            chunk = archive_stream.read(min(CHUNK, remaining))
            if not chunk:
                raise ValueError("existing native archive was truncated")
            archive_digest.update(chunk)
            remaining -= len(chunk)
    if seen != set(expected):
        raise ValueError("existing native archive is missing captured artifacts")
    return {
        "archive": str(archive),
        "archive_sha256": archive_digest.hexdigest(),
        "archive_bytes": archive_metadata.st_size,
        "capture_files": len(seen),
        "capture_bytes": capture_bytes,
        "recovered_archive": True,
        "bundle_sha256": verified["sha256"],
    }

def import_bundle_archive(archive_path, job, orders, inbox, *,
                          archive_sha256=None, archive_bytes=None, _verified_source=None):
    # The receiver supplies the checksum of bytes it already verified. Store
    # its acknowledgement inside the atomically published bundle so a lost
    # HTTP response cannot force another rollout or duplicate learner input.
    if (archive_sha256 is None) != (archive_bytes is None):
        raise ValueError("native upload identity requires both checksum and size")
    if archive_sha256 is not None and (not isinstance(archive_sha256, str) or
            not DIGEST.fullmatch(archive_sha256) or
            type(archive_bytes) is not int or archive_bytes <= 0):
        raise ValueError("invalid native upload identity")
    started = time.perf_counter()
    archive_path = Path(archive_path).resolve(strict=True)
    inbox = Path(inbox).resolve(strict=True)
    if not inbox.is_dir():
        raise ValueError("native collector inbox must exist")
    destination = inbox / job["bundle_directory"]
    if destination.exists() or destination.is_symlink():
        raise FileExistsError(f"native collector bundle already published: {destination}")
    with TemporaryDirectory(prefix=".native-bundle-import-", dir=inbox) as scratch:
        stage = Path(scratch) / "bundle"
        stage.mkdir()
        expected = None
        received = set()
        transferred = 0
        with stable_bundle_file(archive_path) as (archive_stream, archive_metadata):
            if not 0 < archive_metadata.st_size <= MAX_ARCHIVE_BYTES:
                raise ValueError("native rollout archive exceeds transfer size limit")
            if archive_sha256 is not None and archive_metadata.st_size != archive_bytes:
                raise ValueError("native rollout archive size changed before import")
            archive_reader = DigestReader(archive_stream) if archive_sha256 is not None else archive_stream
            with tarfile.open(fileobj=archive_reader, mode="r|") as archive:
                for item in archive:
                    if not item.isfile():
                        raise ValueError("transfer archive contains a non-file member")
                    if expected is None:
                        if item.name != "rollout-bundle.json" or not 0 < item.size <= MAX_RECEIPT_BYTES:
                            raise ValueError("transfer archive must start with a bounded rollout receipt")
                        source = archive.extractfile(item)
                        if source is None:
                            raise ValueError("missing archived rollout receipt")
                        raw = source.read(MAX_RECEIPT_BYTES + 1)
                        if len(raw) != item.size:
                            raise ValueError("truncated archived rollout receipt")
                        receipt = stage / "rollout-bundle.json"
                        with receipt.open("xb") as sink:
                            sink.write(raw)
                            sink.flush()
                            os.fsync(sink.fileno())
                        verified_receipt = verify_bundle(
                            receipt, job, orders, _verified_source=_verified_source,
                        )
                        expected = artifact_paths(load_unique_json(raw))
                        continue
                    name = item.name
                    if name not in expected or name in received:
                        raise ValueError(f"transfer archive contains unexpected or duplicate artifact: {name}")
                    if item.size > MAX_ARCHIVE_BYTES - transferred:
                        raise ValueError("native rollout archive exceeds expanded transfer size limit")
                    target = stage.joinpath(*PurePosixPath(name).parts)
                    target.parent.mkdir(parents=True, exist_ok=True)
                    source = archive.extractfile(item)
                    if source is None:
                        raise ValueError(f"missing archived artifact: {name}")
                    digest = hashlib.sha256()
                    total = 0
                    with target.open("xb") as sink:
                        while True:
                            block = source.read(CHUNK)
                            if not block:
                                break
                            sink.write(block)
                            digest.update(block)
                            total += len(block)
                        sink.flush()
                        os.fsync(sink.fileno())
                    if total != item.size or digest.hexdigest() != expected[name]:
                        raise ValueError(f"captured artifact digest mismatch: {name}")
                    if target.parent != stage:
                        sync_directory(target.parent)
                    received.add(name)
                    transferred += total
                if archive_sha256 is not None:
                    # The archive path was independently hashed by the HTTP
                    # receiver before import. Hash the same pinned handle as
                    # tar extraction so a replaced staging file cannot bind
                    # that acknowledgement to different captured data.
                    while archive_reader.read(CHUNK):
                        pass
                    if (archive_reader.bytes_read != archive_bytes or
                            archive_reader.digest.hexdigest() != archive_sha256):
                        raise ValueError("native rollout archive changed during import")
        if expected is None or received != set(expected):
            raise ValueError("transfer archive is missing required capture files")
        if archive_sha256 is not None:
            acknowledgement = {
                "kind": "native_bundle_upload_acknowledgement",
                "collector_id": job["id"],
                "archive_sha256": archive_sha256,
                "archive_bytes": archive_bytes,
            }
            with (stage / UPLOAD_RECEIPT).open("x", encoding="utf-8") as sink:
                json.dump(acknowledgement, sink, separators=(",", ":"), sort_keys=True)
                sink.flush()
                os.fsync(sink.fileno())
        sync_directory(stage)
        if destination.exists() or destination.is_symlink():
            raise FileExistsError(f"native collector bundle already published: {destination}")
        publish_new_directory(stage, destination)
    return {
        "bundle": str(destination / "rollout-bundle.json"),
        "collector_id": job["id"],
        "receipt_sha256": verified_receipt["sha256"],
        "capture_files": len(received),
        "capture_bytes": transferred,
        "archive_import_wall_seconds": time.perf_counter() - started,
    }


def completed_uploaded_bundle(inbox, job, orders):
    """Read a durable acknowledgement only for this round's verified bundle."""
    directory = Path(inbox).resolve(strict=True) / job["bundle_directory"]
    receipt = directory / "rollout-bundle.json"
    acknowledgement = directory / UPLOAD_RECEIPT
    if (directory.is_symlink() or not directory.is_dir() or
            receipt.is_symlink() or not receipt.is_file() or
            acknowledgement.is_symlink() or not acknowledgement.is_file()):
        raise LookupError("collector upload has no durable acknowledgement")
    _, identity = read_json_snapshot(acknowledgement, 4096)
    if (not isinstance(identity, dict) or
            set(identity) != {"kind", "collector_id", "archive_sha256", "archive_bytes"} or
            identity["kind"] != "native_bundle_upload_acknowledgement" or
            identity["collector_id"] != job["id"] or
            not isinstance(identity["archive_sha256"], str) or
            not DIGEST.fullmatch(identity["archive_sha256"]) or
            type(identity["archive_bytes"]) is not int or identity["archive_bytes"] <= 0):
        raise ValueError("collector upload acknowledgement is invalid")
    # The file identities alone cannot authorize another training input:
    # revalidate the published capture receipt against the currently issued
    # work order before acknowledging a retry after a receiver restart.
    verified = verify_bundle(receipt, job, orders)
    verify_bundle_files(receipt, expected_receipt_sha256=verified["sha256"])
    return {
        "kind": "native_bundle_received",
        "collector_id": job["id"],
        "archive_sha256": identity["archive_sha256"],
        "archive_bytes": identity["archive_bytes"],
        # Bind the authenticated archive to the learner's accepted result,
        # not just to its collection_id. A restarted collector must never
        # substitute another receipt for the samples already delivered.
        "bundle_sha256": verified["sha256"],
        "receipt": str(receipt),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("export", "import", "upload"):
        sub = commands.add_parser(command)
        sub.add_argument("--orders", type=Path, required=True)
        sub.add_argument("--collector-id", required=True)
        sub.add_argument("--archive", type=Path, required=True)
        if command == "export":
            sub.add_argument("--receipt", type=Path, required=True)
        elif command == "import":
            sub.add_argument("--inbox", type=Path, required=True)
        else:
            sub.add_argument("--url", required=True,
                             help="authenticated native learner bundle receiver")
    args = parser.parse_args()
    orders, job = checked_order(args.orders, args.collector_id)
    if args.command == "export":
        result = export_bundle_archive(args.receipt, job, orders, args.archive)
        kind = "native_rollout_archive_exported"
    elif args.command == "import":
        result = import_bundle_archive(args.archive, job, orders, args.inbox)
        kind = "native_rollout_archive_imported"
    else:
        # A Hub-managed collector can finish locally and independently
        # upload its immutable bundle without spawning another simulator.
        from native_bundle_receiver import upload_bundle_archive
        result = upload_bundle_archive(args.archive, job["id"], args.url)
        kind = "native_rollout_archive_uploaded"
    print(json.dumps({"kind": kind, **result}, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
