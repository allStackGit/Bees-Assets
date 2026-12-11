#!/usr/bin/env python3
"""Bees storage maintenance. Dry run unless --apply.

Live checkpoint deduplication only touches numbered exports in receipt-sealed
jobs. Full scratch/release cleanup still requires an offline maintenance window.
Existing checkpoints are never deleted on the basis of filename or step.
"""
from __future__ import annotations

import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import tempfile
import time
import uuid

UUID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
NUMBERED = re.compile(r"BeesRL1v1-[0-9]+\.(?:pt|onnx)")
SHA = re.compile(r"[0-9a-f]{64}")
BUILD = re.compile(r"offline-unity-[A-Za-z0-9_-]+")
SCRATCH = re.compile(UUID.pattern + r"-[A-Za-z0-9_]+")
GIB = 1024 ** 3


def real_dir(p):
    return p.is_dir() and not p.is_symlink() and p.resolve() == p


def real_file(p):
    return p.is_file() and not p.is_symlink() and p.resolve() == p


def read_json(p, limit=4 * 1024 ** 2):
    if not real_file(p) or p.stat().st_size > limit:
        raise ValueError(f"Missing or redirected metadata: {p}")
    obj = json.loads(p.read_text(encoding="utf-8"))
    if not isinstance(obj, dict):
        raise ValueError(f"Invalid metadata: {p}")
    return obj


def stable(s):
    return (s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns,
            s.st_mode, s.st_uid, s.st_gid)


def metadata(s):
    # Hard links share inode metadata as well as bytes. Preserve permissions,
    # ownership and mtime (used by evaluation and progress readers).
    return (s.st_dev, s.st_size, s.st_mtime_ns,
            s.st_mode, s.st_uid, s.st_gid)


def hash_file(p, expected):
    if not real_file(p):
        raise ValueError(f"Redirected file: {p}")
    h = hashlib.sha256()
    with p.open("rb") as f:
        if stable(os.fstat(f.fileno())) != stable(expected):
            raise ValueError(f"File changed before hashing: {p}")
        for chunk in iter(lambda: f.read(4 * 1024 ** 2), b""):
            h.update(chunk)
        if stable(os.fstat(f.fileno())) != stable(expected):
            raise ValueError(f"File changed while hashing: {p}")
    if stable(p.stat()) != stable(expected):
        raise ValueError(f"File replaced while hashing: {p}")
    return h.hexdigest()


def sealed_jobs(root):
    for job in sorted(root.iterdir()):
        if not UUID.fullmatch(job.name) or not real_dir(job):
            continue
        try:
            spec = read_json(job / "job.json")
            receipt = read_json(job / "model.json", 4096)
            lineage = spec.get("lineage_root_id", job.name)
            if (not isinstance(lineage, str) or not UUID.fullmatch(lineage) or
                    spec.get("job_id") != job.name or
                    receipt.get("job_id") != job.name or
                    receipt.get("lineage_root_id", job.name) != lineage or
                    not SHA.fullmatch(str(receipt.get("sha256", ""))) or
                    not SHA.fullmatch(str(receipt.get("checkpoint_sha256", "")))):
                raise ValueError("Job/receipt identity mismatch")
            behavior = job / "results" / lineage / "BeesRL1v1"
            if not real_dir(behavior):
                raise ValueError("Missing or redirected behavior directory")
            # A receipt is created after the learner exits; the adapter uses
            # a new artifact owner for each continuation. Validate the actual
            # receipt before treating its numbered exports as frozen.
            step = receipt.get("steps_completed")
            model = behavior.parent / "BeesRL1v1.onnx"
            checkpoint = behavior / "checkpoint.pt"
            if (type(step) is not int or step < 0 or
                    receipt.get("model") != str(model) or
                    receipt.get("checkpoint") != str(checkpoint)):
                raise ValueError("Invalid final checkpoint receipt")
            for p, key in ((model, "sha256"), (checkpoint, "checkpoint_sha256")):
                if not real_file(p) or hash_file(p, p.stat()) != receipt[key]:
                    raise ValueError("Final checkpoint differs from receipt")
        except (ValueError, OSError) as exc:
            print(f"SKIP unsealed/invalid job {job.name}: {exc}")
            continue
        yield behavior, step


def deduplicate(root, apply, scratch):
    groups = defaultdict(list)
    for behavior, step in sealed_jobs(root):
        for p in behavior.iterdir():
            if (NUMBERED.fullmatch(p.name) and real_file(p) and
                    int(p.stem.removeprefix("BeesRL1v1-")) <= step):
                s = p.stat()
                groups[(p.name, metadata(s))].append((p, s))
    candidates = [items for items in groups.values()
                  if len({(s.st_dev, s.st_ino) for _, s in items}) > 1]
    candidates.sort(key=lambda items: sum(s.st_blocks for _, s in items),
                    reverse=True)
    print(f"Candidate numbered checkpoint groups: {len(candidates):,}", flush=True)
    savings = count = 0
    for i, items in enumerate(candidates, 1):
        # Existing links are already deduplicated. Hash each distinct inode
        # only once. Do not touch canonical checkpoint.pt or final ONNX.
        canonical = {}
        seen = {}
        for p, s in items:
            inode = (s.st_dev, s.st_ino)
            digest = seen.get(inode)
            if digest is None:
                digest = hash_file(p, s)
                seen[inode] = digest
            source = canonical.get(digest)
            if source is None:
                canonical[digest] = (p, s)
                continue
            original, old = source
            if inode == (old.st_dev, old.st_ino) or s.st_nlink != 1:
                continue
            if apply:
                if (not real_file(original) or not real_file(p) or
                        stable(original.stat()) != stable(old) or
                        stable(p.stat()) != stable(s) or p.stat().st_nlink != 1):
                    raise ValueError(f"Checkpoint changed before replacement: {p}")
                # Do not put transient names in a parent's result tree:
                # a simultaneous continuation may be walking that tree.
                temp = scratch / uuid.uuid4().hex
                try:
                    os.link(original, temp)
                    if (stable(temp.stat()) != stable(old) or
                            stable(p.stat()) != stable(s) or p.stat().st_nlink != 1):
                        raise ValueError(f"Checkpoint changed during replacement: {p}")
                    os.replace(temp, p)
                finally:
                    temp.unlink(missing_ok=True)
            savings += s.st_blocks * 512
            count += 1
        if i % 25 == 0:
            print(f"{i}/{len(candidates)} groups; {savings/GIB:.2f} GiB "
                  f"{'reclaimed' if apply else 'verified redundant'}; "
                  f"{shutil.disk_usage(root).free/GIB:.2f} GiB free", flush=True)
    print(f"{count:,} files; {savings/GIB:.2f} GiB "
          f"{'reclaimed' if apply else 'verified redundant'}", flush=True)


def old(p, cutoff):
    # A directory may have a recent write inside it without a recent own mtime.
    if p.stat().st_mtime >= cutoff:
        return False
    if p.is_dir():
        for directory, dirs, files in os.walk(p, followlinks=False):
            for name in dirs + files:
                q = Path(directory) / name
                if q.is_symlink() or q.stat().st_mtime >= cutoff:
                    return False
    return True


def remove(p, apply):
    print(("REMOVE " if apply else "WOULD REMOVE ") + str(p), flush=True)
    if apply:
        if p.is_dir():
            shutil.rmtree(p)
        else:
            p.unlink()


def jobs_metadata(roots):
    """Fail closed if a managed job's frozen references cannot be inspected."""
    records = []
    for root in roots:
        if not root.exists():
            continue
        if not real_dir(root):
            raise ValueError(f"Redirected artifact root: {root}")
        for job in root.iterdir():
            if UUID.fullmatch(job.name):
                records.append(read_json(job / "job.json"))
    return records


def maintenance(args):
    root = args.artifacts
    cutoff = time.time() - args.min_age_days * 86400
    # Only known scratch owners, not arbitrary nested directories or job data.
    scratch = root / "_unity_runtime"
    if real_dir(scratch):
        for p in sorted(scratch.iterdir()):
            if SCRATCH.fullmatch(p.name) and real_dir(p) and old(p, cutoff):
                remove(p, args.apply)
    installed = root / "_immutable_runtime" / "installed"
    if real_dir(installed):
        for p in installed.iterdir():
            if re.fullmatch(r"gpucore\.[0-9]+", p.name) and real_file(p) and old(p, cutoff):
                remove(p, args.apply)
    if args.hub_root:
        for p in args.hub_root.iterdir():
            if (re.fullmatch(r"job-export-[A-Za-z0-9]{6}", p.name) and
                    real_dir(p) and old(p, cutoff)):
                remove(p, args.apply)
    if not args.worker_root and not args.build_root:
        return
    if not args.worker_root or not args.build_root:
        raise ValueError("Release maintenance requires both worker and build roots")
    marker = read_json(args.worker_root / "current.json", 4096)
    selected = marker.get("release_sha256")
    if not SHA.fullmatch(str(selected)):
        raise ValueError("Missing active worker release")
    releases = args.worker_root / "releases"
    if not real_dir(releases):
        raise ValueError("Missing installed release store")
    records = jobs_metadata([root, root.parent / "bees_rollout"])
    # Preserve all pinned worker releases and build paths, including those of
    # finished/failed jobs: exact continuation verifies historical identities.
    references = set()
    for record in records:
        for field in ("game_binary", "training_script", "trainer_source",
                      "evaluator_script", "evaluator_core", "opponent_script"):
            value = record.get(field)
            if isinstance(value, str):
                references.add(value)
        value = record.get("wan_release_sha256")
        if isinstance(value, str):
            references.add(value)
    def referenced(p):
        return p.name in references or any(
            value == str(p) or value.startswith(str(p) + os.sep)
            for value in references)
    entries = [p for p in releases.iterdir() if SHA.fullmatch(p.name) and real_dir(p)]
    entries.sort(key=lambda p: p.stat().st_mtime, reverse=True)
    kept_builds = {marker.get("build_id")}
    release_plan = []
    for i, p in enumerate(entries):
        manifest_path = p / "worker-build-manifest.json"
        manifest = read_json(manifest_path, 32768)
        if hashlib.sha256(manifest_path.read_bytes()).hexdigest() != p.name:
            raise ValueError(f"Installed release manifest hash mismatch: {p}")
        build = manifest.get("build_id")
        if not isinstance(build, str) or not BUILD.fullmatch(build):
            raise ValueError(f"Invalid installed release build ID: {p}")
        if i < args.keep_releases or p.name == selected or referenced(p) or not old(p, cutoff):
            kept_builds.add(build)
        else:
            release_plan.append(p)
    if not any(p.name == selected for p in entries):
        raise ValueError("Active worker release missing from store")
    builds = [p for p in args.build_root.iterdir() if BUILD.fullmatch(p.name) and real_dir(p)]
    builds.sort(key=lambda p: p.stat().st_mtime, reverse=True)
    build_plan = []
    for i, p in enumerate(builds):
        if i < args.keep_releases or p.name in kept_builds or referenced(p) or not old(p, cutoff):
            continue
        manifest = read_json(p / "worker-build-manifest.json", 32768)
        if manifest.get("build_id") != p.name:
            raise ValueError(f"Build manifest identity mismatch: {p}")
        build_plan.append(p)
    for p in release_plan + build_plan:
        remove(p, args.apply)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--offline", action="store_true",
                        help="Confirm every writer/reader is stopped before mutation")
    parser.add_argument("--live", action="store_true",
                        help="Deduplicate only receipt-verified, sealed numbered checkpoints while training continues")
    parser.add_argument("--cleanup", action="store_true",
                        help="Also prune eligible temporary files and optional worker/build roots")
    parser.add_argument("--cleanup-only", action="store_true",
                        help="Skip checkpoint hashing; run only maintenance")
    parser.add_argument("--hub-root", type=Path)
    parser.add_argument("--worker-root", type=Path)
    parser.add_argument("--build-root", type=Path)
    parser.add_argument("--min-age-days", type=int, default=7)
    parser.add_argument("--keep-releases", type=int, default=3)
    args = parser.parse_args()
    if args.live and (args.offline or args.cleanup or args.cleanup_only or
                      args.hub_root or args.worker_root or args.build_root):
        parser.error("--live is limited to checkpoint deduplication")
    if args.apply and not (args.offline or args.live):
        parser.error("--apply requires --live for sealed checkpoints or --offline for full maintenance")
    if args.min_age_days < 1 or args.keep_releases < 2:
        parser.error("Keep at least two releases and one day of grace")
    for p in (args.artifacts, args.hub_root, args.worker_root, args.build_root):
        if p is not None and (not p.is_absolute() or not real_dir(p)):
            parser.error(f"Use an existing, absolute, unredirected root: {p}")
    if args.artifacts.name != "bees_native" or args.artifacts.parent.name != "artifacts":
        parser.error("Expected the managed artifacts/bees_native root")
    if not args.cleanup_only:
        if args.apply:
            if os.name != "posix" and args.live:
                parser.error("Live deduplication is supported on POSIX only")
            if os.name == "posix":
                import fcntl
                # Lock the directory inode itself; no persistent lock file or
                # transient names inside any job's artifact tree.
                fd = os.open(args.artifacts, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    with tempfile.TemporaryDirectory(prefix="_storage-link-",
                                                     dir=args.artifacts) as tmp:
                        deduplicate(args.artifacts, True, Path(tmp))
                finally:
                    os.close(fd)
            else:
                with tempfile.TemporaryDirectory(prefix="_storage-link-",
                                                 dir=args.artifacts) as tmp:
                    deduplicate(args.artifacts, True, Path(tmp))
        else:
            deduplicate(args.artifacts, False, None)
    if args.cleanup or args.cleanup_only:
        maintenance(args)


if __name__ == "__main__":
    main()
