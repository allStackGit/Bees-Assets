"""Install an approved native champion package and expose it in the game gallery.

Deployment content may arrive through a mounted share or a verified file
transfer. Installation copies only that package, then atomically advances
the local pointer. Playing a deployed policy uses the existing native
RunConfig, challenge archive and resident inference worker.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import tempfile

from native_game_registration import register_playable
from native_session_selection import _playable_run, freeze_playable_physics, copy_playable_asset
from native_training_artifacts import (
    atomic_json, file_sha256, read_json_snapshot, sync_directory, publish_new_directory,
    publish_verified_snapshot, read_bounded_snapshot,
)
from package_policy_manifest import verify_package


def document_snapshot(path):
    """Read and parse the same bounded bytes used to identify a document."""
    return read_json_snapshot(path, 16 * 1024 * 1024)


def document(path):
    return document_snapshot(path)[1]


def verified_deployment_policy(package):
    verified = verify_package(package)
    manifest_path = package / "manifest.json"
    model = document(manifest_path)["models"]
    if (len(model) != 1 or model[0]["slot"] != 0 or
            model[0]["backend"] not in ("mlagents", "onnx")):
        raise ValueError("native champion deployment must contain exactly one policy")
    return {**verified, "manifest": str(manifest_path),
            "learner_checkpoint": str(package / model[0]["path"])}


def verify_deployment(package, pointer):
    deployment_id = pointer.get("deployment_id")
    if (pointer.get("schema_version") != 1 or not isinstance(deployment_id, str) or
            len(deployment_id) != 31 or not deployment_id.startswith("native-") or
            any(c not in "0123456789abcdef" for c in deployment_id[7:])):
        raise ValueError("invalid native deployment pointer")
    metadata_path = package / "deployment.json"
    if package.is_symlink():
        raise ValueError("native deployment package cannot be a symlink")
    metadata_bytes, record = document_snapshot(metadata_path)
    if hashlib.sha256(metadata_bytes).hexdigest() != pointer.get("deployment_sha256"):
        raise ValueError("native deployment pointer does not match its package")
    identity = record["identity"]
    digest = hashlib.sha256(json.dumps(
        identity, sort_keys=True, separators=(",", ":"), ensure_ascii=False,
    ).encode("utf-8")).hexdigest()
    verified = verified_deployment_policy(package / "policy")
    model_bytes, model = document_snapshot(Path(verified["manifest"]))
    if hashlib.sha256(model_bytes).hexdigest() != verified["manifest_sha256"]:
        raise ValueError("native deployment manifest changed during verification")
    checkpoint = Path(verified["learner_checkpoint"])
    # verify_package already hashed every referenced artifact. The manifest
    # snapshot above is bound to that verification by manifest_sha256.
    models = model["models"]
    if len(models) != 1 or checkpoint != package / "policy" / models[0]["path"]:
        raise ValueError("native deployment policy changed during verification")
    if (record["identity_sha256"] != digest or
            deployment_id != "native-" + digest[:24] or
            record["deployment_id"] != deployment_id or
            identity.get("schema_version") != 1 or
            identity["kind"] != "native_continual_deployment" or
            identity["model_id"] != pointer.get("model_id") or
            identity["policy_signature"] != model["policy_signature"] or
            identity["compatibility"]["policy_abi_version"] != model["abi_version"] or
            identity["model_size_bytes"] != checkpoint.stat().st_size or
            identity["promotion_evidence"]["type"] not in (
                "passing-evaluation", "generation-zero-bootstrap") or
            record["policy_manifest_sha256"] != verified["manifest_sha256"] or
            models[0]["sha256"] != identity["checkpoint_sha256"]):
        raise ValueError("native deployment package identity differs from its pointer")
    return record, verified


def validate_deployment_id(deployment_id):
    if (not isinstance(deployment_id, str) or
            not deployment_id.startswith("native-") or len(deployment_id) != 31 or
            any(c not in "0123456789abcdef" for c in deployment_id[7:])):
        raise ValueError("invalid native deployment package name")


def resolve_deployment(root, pointer=None):
    root = Path(root).resolve(strict=True)
    if pointer is None:
        pointer = document(root / "current-native-deployment.json")
    deployment_id = pointer.get("deployment_id")
    validate_deployment_id(deployment_id)
    return verify_deployment(root / "packages" / deployment_id, pointer)


def deployment_lock(root):
    # Use the same crash-released OS lock for every pointer writer. Import
    # lazily because the session controller also imports deployment helpers.
    from train_policy_session import session_lock
    return session_lock(root)


def activate_deployment(root, deployment_id):
    """Restore an installed immutable deployment after verifying its contents."""
    validate_deployment_id(deployment_id)
    root = Path(root).resolve(strict=True)
    package = root / "packages" / deployment_id
    raw, record = document_snapshot(package / "deployment.json")
    pointer = {
        "schema_version": 1, "deployment_id": deployment_id,
        "model_id": record["identity"]["model_id"],
        "deployment_sha256": hashlib.sha256(raw).hexdigest(),
    }
    verify_deployment(package, pointer)
    with deployment_lock(root):
        atomic_json(root / "current-native-deployment.json", pointer)
    return pointer


def install_deployment(source, target):
    """Copy immutable package bytes before changing the recipient's pointer."""
    source = source.resolve(strict=True)
    target = target.resolve()
    pointer_path = source / "current-native-deployment.json"
    pointer_bytes, pointer = document_snapshot(pointer_path)
    record, verified = resolve_deployment(source, pointer)
    packages = target / "packages"
    packages.mkdir(parents=True, exist_ok=True)
    package = packages / pointer["deployment_id"]
    published = False
    if not package.exists():
        staging = Path(tempfile.mkdtemp(prefix=".install-native-", dir=packages))
        try:
            model_root = Path(verified["manifest"]).parent
            policy = staging / "policy"
            policy.mkdir()
            (policy / "models").mkdir()
            files = [
                (model_root / "receipt.json", policy / "receipt.json", 65536, None),
                (model_root / "manifest.json", policy / "manifest.json", 1024 * 1024,
                 verified["manifest_sha256"]),
                (model_root.parent / "deployment.json", staging / "deployment.json",
                 16 * 1024 * 1024, pointer["deployment_sha256"]),
            ]
            for src, dst, limit, expected in files:
                # Copy the same bounded regular-file snapshot that is checked.
                # The staged package verification also binds the receipt to
                # the manifest before the directory can be published.
                raw = read_bounded_snapshot(src, limit)
                if expected is not None and hashlib.sha256(raw).hexdigest() != expected:
                    raise ValueError("native deployment metadata changed during installation")
                with dst.open("xb") as sink:
                    sink.write(raw)
                    sink.flush()
                    os.fsync(sink.fileno())
            # The verified champion has exactly one model. A copy-on-write
            # snapshot avoids rewriting large checkpoints where supported,
            # and the portable fallback hashes while copying.
            checkpoint = Path(verified["learner_checkpoint"])
            if checkpoint.is_symlink() or not checkpoint.is_file():
                raise ValueError("native deployment contains a non-regular model")
            publish_verified_snapshot(
                checkpoint, policy / "models" / checkpoint.name,
                record["identity"]["checkpoint_sha256"],
            )
            verify_deployment(staging, pointer)
            sync_directory(policy / "models")
            sync_directory(policy)
            sync_directory(staging)
            try:
                publish_new_directory(staging, package)
                published = True
            except FileExistsError:
                # Another installer won. The complete package is verified below.
                pass
        finally:
            if staging.exists():
                shutil.rmtree(staging)
    # A successful directory rename preserves the exact verified staged
    # files. A pre-existing or concurrently published package needs its own
    # verification before the pointer can reference it.
    if not published:
        verify_deployment(package, pointer)
    with deployment_lock(target):
        if document_snapshot(pointer_path)[0] != pointer_bytes:
            raise ValueError("source deployment changed during installation")
        atomic_json(target / "current-native-deployment.json", pointer)
    return pointer


def publish_playable_version(version, manifest, playable, assets):
    """Commit all immutable game inputs before advancing the gallery pointer."""
    if not version.exists():
        with tempfile.TemporaryDirectory(prefix=".champion-game-", dir=version.parent) as temp:
            staging = Path(temp) / "game"
            staging.mkdir()
            for name, (source, digest) in assets.items():
                copy_playable_asset(source, staging / name, digest)
            atomic_json(staging / "manifest.json", manifest)
            atomic_json(staging / "run.json", playable)
            sync_directory(staging)
            try:
                publish_new_directory(staging, version)
            except FileExistsError:
                # Verify the concurrently published version below.
                pass
    if (version.is_symlink() or document(version / "manifest.json") != manifest or
            document(version / "run.json") != playable or any(
                (version / name).is_symlink() or file_sha256(version / name) != digest
                for name, (_, digest) in assets.items())):
        raise ValueError("previous champion gameplay publication changed")


def bind_game(deployment_root, run_path, output, save_root=None, game_id=None):
    """Bind every authored policy route to one approved current champion.

    This can drive a model-only match, or the gallery's existing human vs
    policy challenge. Both use the same original physical Levels. The
    immutable per-deployment run survives later pointer changes.
    """
    deployment_root = Path(deployment_root).resolve(strict=True)
    pointer_path = deployment_root / "current-native-deployment.json"
    pointer_bytes, pointer = document_snapshot(pointer_path)
    record, policy = resolve_deployment(deployment_root, pointer)
    identity = record["identity"]
    run_path = run_path.resolve(strict=True)
    source_digest = file_sha256(run_path)
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    checkpoint = Path(policy["learner_checkpoint"])
    manifest_bytes, native_manifest = document_snapshot(Path(policy["manifest"]))
    if hashlib.sha256(manifest_bytes).hexdigest() != policy["manifest_sha256"]:
        raise ValueError("champion policy manifest changed during gameplay publication")
    selected = native_manifest["models"][0]
    if len(native_manifest["models"]) != 1 or selected["slot"] != 0:
        raise ValueError("champion deployment must contain one policy")
    playable = _playable_run(run_path, {
        "checkpoint_sha256": identity["checkpoint_sha256"],
        "manifest": "manifest.json",
    })
    assets = freeze_playable_physics(playable)
    routes = set()
    for level in playable["levels"]:
        slots = level.get("model_slots")
        if not isinstance(slots, dict) or not slots:
            raise ValueError("champion gameplay Level lacks authored model routes")
        routes.update(slots.values())
    if any(type(slot) is not int or not 0 <= slot < 1 << 32 for slot in routes):
        raise ValueError("champion gameplay has invalid model route")
    native_manifest["models"] = [
        {**selected, "slot": slot, "path": str(checkpoint)} for slot in sorted(routes)
    ]
    playable["host_recovery_checkpoint"] = None
    # Bind the publication to every resolved gameplay and policy input.
    # Identical source JSON can resolve differently after a deployment or
    # worker installation moves, even when its physical assets are unchanged.
    publication_identity = hashlib.sha256(json.dumps(
        [source_digest, playable, native_manifest], sort_keys=True,
        separators=(",", ":"), allow_nan=False,
    ).encode("utf-8")).hexdigest()
    version = output / f"{record['deployment_id']}-{publication_identity[:24]}"
    manifest_path = version / "manifest.json"
    playable["model_manifest"] = str(manifest_path)
    config_path = version / "run.json"
    publish_playable_version(version, native_manifest, playable, assets)
    if file_sha256(run_path) != source_digest:
        raise ValueError("champion gameplay source changed during publication")
    receipt = {
        "schema_version": 1, "kind": "native_continual_champion_playable",
        "selection": "approved_registry_champion",
        "deployment_id": record["deployment_id"],
        "model_id": identity["model_id"], "training_step": identity["training_step"],
        "learner_slot": min(routes), "checkpoint": str(checkpoint),
        "checkpoint_sha256": identity["checkpoint_sha256"],
        "manifest": str(manifest_path), "manifest_sha256": file_sha256(manifest_path),
        "source_run_config": str(run_path), "source_run_config_sha256": source_digest,
        "playable_run": str(config_path), "playable_run_sha256": file_sha256(config_path),
        "physical_assets_sha256": {name: digest for name, (_, digest) in assets.items()},
    }
    # One stable gallery registration follows the current deployment.
    # A running/archived battle retains the earlier immutable run/manifest.
    receipt_path = output / "current-champion-playable.json"
    with deployment_lock(deployment_root):
        if document_snapshot(pointer_path)[0] != pointer_bytes:
            raise ValueError("native deployment changed during gameplay publication")
        atomic_json(receipt_path, receipt)
        if save_root is not None:
            register_playable(save_root, game_id, "Continual Bees champion", receipt_path)
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    install = commands.add_parser("install")
    install.add_argument("source", type=Path)
    install.add_argument("target", type=Path)
    activate = commands.add_parser("activate", help="restore an installed deployment")
    activate.add_argument("deployment_root", type=Path)
    activate.add_argument("deployment_id")
    bind = commands.add_parser("bind")
    bind.add_argument("deployment_root", type=Path)
    bind.add_argument("run_config", type=Path)
    bind.add_argument("output", type=Path)
    bind.add_argument("--library-save-root", type=Path)
    bind.add_argument("--library-game-id", default="continual-champion")
    args = parser.parse_args()
    if args.command == "install":
        result = install_deployment(args.source, args.target)
    elif args.command == "activate":
        result = activate_deployment(args.deployment_root, args.deployment_id)
    else:
        result = bind_game(args.deployment_root, args.run_config, args.output,
                           args.library_save_root, args.library_game_id)
    print(json.dumps(result, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
