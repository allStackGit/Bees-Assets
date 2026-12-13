"""Build, verify, and install immutable Bees training-runtime release payloads.

A training release must run the exact Python/configuration bytes that were pinned with the Unity
artifacts. This helper owns that payload format so PowerShell only orchestrates immutable files
instead of recreating runtime contents during every start.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from typing import Any, Mapping, Sequence
import zipfile


SCHEMA_VERSION = 1
MANIFEST_NAME = "bees-runtime-manifest.json"
VERSION_NAME = "bees-runtime-version.txt"
EXTRA_RUNTIME_FILES = (
    "bees_remote_requirements.txt",
    "bees_learner_requirements.txt",
    "requirements-continual.txt",
    "rl_1v1_config.yaml",
    "continual_learning_config.json",
)
REQUIRED_RUNTIME_FILES = (
    "bees_process_safety.py",
    "bees_training_worker_agent.py",
    "bees_continual_elastic_wan_service.py",
    "bees_managed_remote_worker.py",
    "bees_mlagents_learn.py",
    "bees_arena_rpc.py",
    "bees_arena_shared_actions.py",
    "bees_lightweight_unity_communicator.py",
    "bees_mlagents_ppo_compat.py",
    "bees_mlagents_structured_policy.py",
    "bees_native_observation_pack.py",
    "bees_circular_aim.py",
    "bees_mlagents_factorized_poca.py",
    "bees_runtime_capacity.py",
    "bees_wan_transport.py",
    "bees_capacity_search.py",
    "experiment_hub_bees_cuda_verify.py",
    "bees_inference_qualification.py",
    "bees_poca_device_exchange.py",
    "bees_poca_compact_observations.py",
    "bees_poca_fused_losses.py",
    "bees_remote_requirements.txt",
    "rl_1v1_config.yaml",
    "continual_learning_config.json",
)
# These entry points/configuration files are the original runtime contract.
# Additional modules are required by the release that introduced them, not
# retroactively by every future Hub verifier.
BASE_RUNTIME_FILES = (
    "bees_process_safety.py",
    "bees_training_worker_agent.py",
    "bees_continual_elastic_wan_service.py",
    "bees_managed_remote_worker.py",
    "bees_remote_requirements.txt",
    "rl_1v1_config.yaml",
    "continual_learning_config.json",
)
SAFE_ID = re.compile(r"^[A-Za-z0-9._-]+$")


def _sha256_bytes(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def _canonical_json(value: Any) -> bytes:
    return json.dumps(
        value,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=True,
    ).encode("utf-8")


def _runtime_source_files(training_root: Path) -> list[Path]:
    files = sorted(
        (
            path
            for path in training_root.glob("*.py")
            if path.is_file() and not path.name.endswith("_tests.py")
        ),
        key=lambda path: path.name,
    )
    for name in EXTRA_RUNTIME_FILES:
        path = training_root / name
        if path.is_file():
            files.append(path)
    files = sorted({path.name: path for path in files}.values(), key=lambda path: path.name)
    names = {path.name for path in files}
    missing = [name for name in REQUIRED_RUNTIME_FILES if name not in names]
    if missing:
        raise ValueError(
            "training runtime source is missing required files: " + ", ".join(missing)
        )
    return files


def _entries_from_files(files: Sequence[Path]) -> list[dict[str, Any]]:
    entries: list[dict[str, Any]] = []
    for path in files:
        payload = path.read_bytes()
        entries.append(
            {
                "path": path.name,
                "size": len(payload),
                "sha256": _sha256_bytes(payload),
            }
        )
    return entries


def _runtime_version(entries: Sequence[Mapping[str, Any]]) -> str:
    return _sha256_bytes(_canonical_json({"files": list(entries)}))


def _zip_info(name: str) -> zipfile.ZipInfo:
    info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
    info.compress_type = zipfile.ZIP_DEFLATED
    info.external_attr = 0o100644 << 16
    return info


def package_runtime(
    *,
    assets_root: Path,
    output: Path,
    build_id: str,
    source_commit: str,
    committed_source: bool = False,
) -> dict[str, Any]:
    if not SAFE_ID.fullmatch(build_id):
        raise ValueError(f"invalid build id: {build_id!r}")
    if not source_commit.strip():
        raise ValueError("source commit must be non-empty")

    training_root = assets_root.expanduser().resolve() / "Training"
    if not training_root.is_dir():
        raise ValueError(f"Training directory does not exist: {training_root}")

    payloads = {}
    if committed_source:
        # Read the Git objects themselves. Ignored files, checkout filters,
        # concurrent edits and deleted checkout files cannot alter the release.
        if not re.fullmatch(r"[0-9a-fA-F]{7,40}", source_commit):
            raise ValueError("Committed runtime source requires a Git commit hash")
        def git(*args: str) -> bytes:
            try:
                return subprocess.check_output(["git", "-C", str(training_root.parent), *args])
            except subprocess.CalledProcessError as exc:
                raise ValueError("Cannot read committed runtime source") from exc
        commit = git("rev-parse", "--verify", source_commit + "^{commit}").decode("ascii").strip()
        names = []
        for entry in git("ls-tree", "-z", commit + ":Training").split(b"\0"):
            if not entry:
                continue
            metadata, raw_name = entry.split(b"\t", 1)
            name = raw_name.decode("utf-8")
            if (name.endswith(".py") and not name.endswith("_tests.py")) or name in EXTRA_RUNTIME_FILES:
                if metadata.split()[0] not in (b"100644", b"100755"):
                    raise ValueError("Committed runtime file is not regular: " + name)
                names.append(name)
        missing = sorted(set(REQUIRED_RUNTIME_FILES) - set(names))
        if missing:
            raise ValueError("Committed runtime source is missing required files: " + ", ".join(missing))
        for name in sorted(names):
            payloads[name] = git("show", commit + ":Training/" + name)
    else:
        for path in _runtime_source_files(training_root):
            if path.is_symlink():
                raise ValueError("Training runtime source cannot be redirected: " + path.name)
            payloads[path.name] = path.read_bytes()
    for name, payload in payloads.items():
        if name.endswith(".py"):
            try:
                compile(payload, name, "exec")
            except SyntaxError as exc:
                raise ValueError("Invalid Python runtime source: " + str(exc)) from exc
    entries = [{"path": name, "size": len(payload), "sha256": _sha256_bytes(payload)}
               for name, payload in payloads.items()]
    runtime_version = _runtime_version(entries)
    manifest = {
        "schema_version": SCHEMA_VERSION,
        "build_id": build_id,
        "source_commit": source_commit.strip(),
        "runtime_version": runtime_version,
        "files": entries,
    }
    manifest_bytes = _canonical_json(manifest) + b"\n"
    version_bytes = (runtime_version + "\n").encode("ascii")

    output = output.expanduser().resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    fd, temp_name = tempfile.mkstemp(
        prefix=output.name + ".",
        suffix=".tmp",
        dir=str(output.parent),
    )
    os.close(fd)
    temporary = Path(temp_name)
    try:
        with zipfile.ZipFile(
            temporary,
            "w",
            compression=zipfile.ZIP_DEFLATED,
            compresslevel=9,
        ) as bundle:
            for name, payload in payloads.items():
                bundle.writestr(_zip_info(name), payload)
            bundle.writestr(_zip_info(VERSION_NAME), version_bytes)
            bundle.writestr(_zip_info(MANIFEST_NAME), manifest_bytes)
        os.replace(temporary, output)
    finally:
        try:
            temporary.unlink()
        except FileNotFoundError:
            pass

    return {
        "schema_version": SCHEMA_VERSION,
        "build_id": build_id,
        "source_commit": source_commit.strip(),
        "runtime_version": runtime_version,
        "archive": str(output),
        "archive_sha256": _sha256_file(output),
        "archive_size_bytes": output.stat().st_size,
    }


def _validate_member_name(name: str) -> None:
    if (
        not name
        or "\\" in name
        or "/" in name
        or ":" in name
        or name.startswith(("/", "\\"))
        or name.endswith(("/", "\\"))
    ):
        raise ValueError(f"runtime archive contains unsafe member path: {name!r}")
    parts = Path(name).parts
    if len(parts) != 1 or any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"runtime archive contains unsafe member path: {name!r}")


def _release_required_files(bundle: zipfile.ZipFile, declared_names: set[str]) -> set[str]:
    """Read the frozen packager's own requirements without executing its code."""
    required = set(BASE_RUNTIME_FILES)
    tool = "bees_release_runtime.py"
    if tool not in declared_names:
        # An archive without its source packager cannot establish an older
        # contract. Retain the current strict requirement in that case.
        return set(REQUIRED_RUNTIME_FILES)
    try:
        source = ast.parse(bundle.read(tool), filename=tool)
        declarations = [
            node.value for node in source.body
            if isinstance(node, ast.Assign)
            and any(isinstance(target, ast.Name) and target.id == "REQUIRED_RUNTIME_FILES"
                    for target in node.targets)
        ]
        if len(declarations) != 1:
            raise ValueError("expected one required-file declaration")
        names = ast.literal_eval(declarations[0])
        if (not isinstance(names, (tuple, list)) or not names
                or any(not isinstance(name, str) for name in names)):
            raise ValueError("invalid required-file declaration")
        for name in names:
            _validate_member_name(name)
        required.update(names)
    except (SyntaxError, TypeError, ValueError) as exc:
        raise ValueError("training runtime has an invalid frozen required-file contract") from exc
    return required


def verify_runtime(
    archive: Path,
    *,
    expected_sha256: str = "",
    expected_version: str = "",
    expected_build_id: str = "",
) -> dict[str, Any]:
    archive = archive.expanduser().resolve()
    if not archive.is_file():
        raise ValueError(f"training runtime archive does not exist: {archive}")

    archive_sha256 = _sha256_file(archive)
    if expected_sha256 and archive_sha256 != expected_sha256.lower():
        raise ValueError(
            "training runtime archive SHA-256 mismatch: "
            f"expected {expected_sha256.lower()} got {archive_sha256}"
        )

    try:
        with zipfile.ZipFile(archive, "r") as bundle:
            infos = bundle.infolist()
            names = [info.filename for info in infos]
            if len(names) != len(set(names)):
                raise ValueError("training runtime archive contains duplicate members")
            for name in names:
                _validate_member_name(name)
            if MANIFEST_NAME not in names or VERSION_NAME not in names:
                raise ValueError("training runtime archive is missing its manifest/version marker")

            try:
                manifest = json.loads(bundle.read(MANIFEST_NAME).decode("utf-8"))
                marker_version = bundle.read(VERSION_NAME).decode("ascii").strip().lower()
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ValueError(f"training runtime metadata is invalid: {exc}") from exc

            if not isinstance(manifest, Mapping) or manifest.get("schema_version") != SCHEMA_VERSION:
                raise ValueError("training runtime manifest schema is unsupported")
            build_id = str(manifest.get("build_id", ""))
            source_commit = str(manifest.get("source_commit", ""))
            runtime_version = str(manifest.get("runtime_version", "")).lower()
            raw_entries = manifest.get("files")
            if not SAFE_ID.fullmatch(build_id) or not source_commit:
                raise ValueError("training runtime manifest identity is invalid")
            if not isinstance(raw_entries, list) or not raw_entries:
                raise ValueError("training runtime manifest has no files")

            entries: list[dict[str, Any]] = []
            declared_names: set[str] = set()
            for raw in raw_entries:
                if not isinstance(raw, Mapping):
                    raise ValueError("training runtime manifest file entry is invalid")
                name = str(raw.get("path", ""))
                _validate_member_name(name)
                if name in declared_names or name in (MANIFEST_NAME, VERSION_NAME):
                    raise ValueError("training runtime manifest contains duplicate/reserved file")
                declared_names.add(name)
                size = raw.get("size")
                sha256 = str(raw.get("sha256", "")).lower()
                if (
                    not isinstance(size, int)
                    or isinstance(size, bool)
                    or size < 0
                    or len(sha256) != 64
                    or any(ch not in "0123456789abcdef" for ch in sha256)
                ):
                    raise ValueError(f"training runtime manifest metadata is invalid for {name}")
                if name not in names:
                    raise ValueError(f"training runtime archive is missing declared file: {name}")
                payload = bundle.read(name)
                if len(payload) != size or _sha256_bytes(payload) != sha256:
                    raise ValueError(f"training runtime file failed integrity verification: {name}")
                entries.append({"path": name, "size": size, "sha256": sha256})

            actual_payload_names = set(names) - {MANIFEST_NAME, VERSION_NAME}
            if actual_payload_names != declared_names:
                extras = sorted(actual_payload_names - declared_names)
                missing = sorted(declared_names - actual_payload_names)
                raise ValueError(
                    "training runtime archive file set differs from manifest "
                    f"(extra={extras}, missing={missing})"
                )

            calculated_version = _runtime_version(entries)
            if runtime_version != calculated_version or marker_version != calculated_version:
                raise ValueError("training runtime version does not match manifest contents")
            if expected_version and calculated_version != expected_version.lower():
                raise ValueError(
                    "training runtime version mismatch: "
                    f"expected {expected_version.lower()} got {calculated_version}"
                )
            if expected_build_id and build_id != expected_build_id:
                raise ValueError(
                    f"training runtime build mismatch: expected {expected_build_id} got {build_id}"
                )

            for required in sorted(_release_required_files(bundle, declared_names)):
                if required not in declared_names:
                    raise ValueError(f"training runtime is missing required file: {required}")
    except zipfile.BadZipFile as exc:
        raise ValueError(f"training runtime archive is not a valid ZIP: {archive}") from exc

    return {
        "schema_version": SCHEMA_VERSION,
        "build_id": build_id,
        "source_commit": source_commit,
        "runtime_version": calculated_version,
        "archive": str(archive),
        "archive_sha256": archive_sha256,
        "archive_size_bytes": archive.stat().st_size,
    }


def _verify_installed(root: Path, manifest: Mapping[str, Any], runtime_version: str) -> None:
    if not root.is_dir():
        raise ValueError(f"installed runtime root is missing: {root}")
    marker = root / VERSION_NAME
    if marker.is_symlink() or not marker.is_file() or marker.read_text(encoding="ascii").strip().lower() != runtime_version:
        raise ValueError(f"installed runtime version marker is invalid: {root}")
    manifest_path = root / MANIFEST_NAME
    if (manifest_path.is_symlink() or not manifest_path.is_file()
            or json.loads(manifest_path.read_text(encoding="utf-8")) != manifest):
        raise ValueError(f"installed runtime manifest differs from approved archive: {root}")
    allowed = {str(raw["path"]) for raw in manifest["files"]} | {MANIFEST_NAME, VERSION_NAME}
    installed = {item.name for item in root.iterdir() if item.is_file() or item.is_symlink()}
    if installed != allowed:
        raise ValueError(
            f"installed runtime file set differs at {root}: "
            f"extra={sorted(installed-allowed)!r}, missing={sorted(allowed-installed)!r}"
        )
    for raw in manifest["files"]:
        path = root / str(raw["path"])
        if (
            path.is_symlink() or not path.is_file()
            or path.stat().st_size != int(raw["size"])
            or _sha256_file(path) != str(raw["sha256"]).lower()
        ):
            raise ValueError(f"installed runtime failed integrity verification: {path}")


def install_runtime(
    archive: Path,
    *,
    destination_root: Path,
    expected_sha256: str = "",
    expected_version: str = "",
    expected_build_id: str = "",
) -> dict[str, Any]:
    metadata = verify_runtime(
        archive,
        expected_sha256=expected_sha256,
        expected_version=expected_version,
        expected_build_id=expected_build_id,
    )
    archive = archive.expanduser().resolve()
    destination_root = destination_root.expanduser().resolve()
    destination_root.mkdir(parents=True, exist_ok=True)
    destination = destination_root / (
        f"{metadata['build_id']}-{metadata['runtime_version'][:16]}"
    )

    with zipfile.ZipFile(archive, "r") as bundle:
        manifest = json.loads(bundle.read(MANIFEST_NAME).decode("utf-8"))
        if destination.exists():
            _verify_installed(destination, manifest, metadata["runtime_version"])
        else:
            temporary = Path(
                tempfile.mkdtemp(
                    prefix=destination.name + ".",
                    suffix=".tmp",
                    dir=str(destination_root),
                )
            )
            try:
                for info in bundle.infolist():
                    _validate_member_name(info.filename)
                    target = temporary / info.filename
                    target.write_bytes(bundle.read(info.filename))
                _verify_installed(temporary, manifest, metadata["runtime_version"])
                try:
                    os.replace(temporary, destination)
                except OSError:
                    if not destination.exists():
                        raise
                    _verify_installed(destination, manifest, metadata["runtime_version"])
            finally:
                if temporary.exists():
                    shutil.rmtree(temporary, ignore_errors=True)

    result = dict(metadata)
    result["installed_root"] = str(destination)
    return result


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)

    package = sub.add_parser("package")
    package.add_argument("--assets-root", required=True)
    package.add_argument("--output", required=True)
    package.add_argument("--build-id", required=True)
    package.add_argument("--source-commit", required=True)
    package.add_argument("--committed-source", action="store_true")

    verify = sub.add_parser("verify")
    verify.add_argument("--archive", required=True)
    verify.add_argument("--expected-sha256", default="")
    verify.add_argument("--expected-version", default="")
    verify.add_argument("--expected-build-id", default="")

    install = sub.add_parser("install")
    install.add_argument("--archive", required=True)
    install.add_argument("--destination-root", required=True)
    install.add_argument("--expected-sha256", default="")
    install.add_argument("--expected-version", default="")
    install.add_argument("--expected-build-id", default="")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        if args.command == "package":
            result = package_runtime(
                assets_root=Path(args.assets_root),
                output=Path(args.output),
                build_id=args.build_id,
                source_commit=args.source_commit,
                committed_source=args.committed_source,
            )
        elif args.command == "verify":
            result = verify_runtime(
                Path(args.archive),
                expected_sha256=args.expected_sha256,
                expected_version=args.expected_version,
                expected_build_id=args.expected_build_id,
            )
        else:
            result = install_runtime(
                Path(args.archive),
                destination_root=Path(args.destination_root),
                expected_sha256=args.expected_sha256,
                expected_version=args.expected_version,
                expected_build_id=args.expected_build_id,
            )
    except (OSError, ValueError, zipfile.BadZipFile) as exc:
        print(f"training runtime error: {exc}", file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
