#!/usr/bin/env python3
"""Build a Unity-free native game release in one command.

Runs the established Rust workspace and package-native-game.py pipelines.
The first binary has the original native graphical client; the second is
built WITHOUT that feature for display-independent, authoritative hosting.
Both are compiled from the same HEAD and native crates. All copied assets,
authored campaigns and optional policies are verified by the one packager.

Examples:
  python native/tools/build-native-release.py --output dist/bees-native
  python native/tools/build-native-release.py --output dist/bees-native \
      --include-training -- --include-policies

Use -- to pass advanced package-native-game.py options, such as
--campaign-library, --challenge-library and --policy-device.
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import zipfile

from native_binary_target import executable_target


ROOT = Path(__file__).resolve().parents[2]
WORKSPACE = ROOT / "native"
PACKAGER = WORKSPACE / "tools" / "package-native-game.py"
ORIGINAL_AUTHOR = WORKSPACE / "tools" / "author_original_mission_collection.py"
FRESH_CAMPAIGN_AUTHOR = WORKSPACE / "tools" / "author_original_campaign_from_sql.py"
CARGO = WORKSPACE / "Cargo.toml"
LOCK = WORKSPACE / "Cargo.lock"


def package_arguments(argv: list[str]) -> tuple[list[str], list[str]]:
    """Advanced packager flags cannot replace compiled identity or output."""
    if "--" not in argv:
        return argv, []
    index = argv.index("--")
    extra = argv[index + 1:]
    prohibited = (
        "--binary", "--output", "--verify",
        "--server-binary", "--rollout-binary",
        "--manifest-binary", "--include-training",
    )
    if any(item == option or item.startswith(option + "=")
           for item in extra for option in prohibited):
        raise ValueError(
            "the native release builder owns output and compiled artifacts; "
            "do not override them through package passthrough"
        )
    return argv[:index], extra


def release_target(triple: str | None) -> tuple[str | None, str]:
    """Resolve the executable suffix independently of the build host.

    The packager checks the compiled PE/ELF machine and architecture; this
    narrow validation prevents silently selecting a host executable when a
    cross-target Cargo artifact is missing.
    """
    if triple is None:
        if sys.platform not in ("win32", "linux"):
            raise ValueError(
                "host releases require Windows or Linux; pass --target to cross-build"
            )
        return None, ".exe" if sys.platform == "win32" else ""
    if not re.fullmatch(r"[A-Za-z0-9_]+(?:-[A-Za-z0-9_]+){2,4}", triple):
        raise ValueError("invalid Rust target triple")
    architecture = triple.split("-", 1)[0]
    if architecture not in ("x86_64", "aarch64"):
        raise ValueError("native releases support x86_64 and aarch64 targets")
    if triple in (
        f"{architecture}-pc-windows-gnu",
        f"{architecture}-pc-windows-msvc",
    ):
        return triple, ".exe"
    if triple in (
        f"{architecture}-unknown-linux-gnu",
        f"{architecture}-unknown-linux-musl",
    ):
        return triple, ""
    raise ValueError("native releases require a supported Windows or Linux Rust target")


def cargo_build(cargo: str, target: Path, triple: str | None, *flags: str) -> dict[str, Path]:
    command = [
        cargo, "build", "--release", "--locked", "--message-format=json-render-diagnostics",
        "-p", "bees-host", *flags,
    ]
    if triple is not None:
        command.extend(("--target", triple))
    environment = os.environ.copy()
    environment["CARGO_TARGET_DIR"] = str(target)
    print("Native build:", " ".join(command), flush=True)
    executables = {}
    conflicts = set()
    # Cargo owns artifact locations, including paths selected by Cargo config
    # and environment variables. Only accept executables from this build.
    with subprocess.Popen(command, cwd=WORKSPACE, env=environment,
                          stdout=subprocess.PIPE, text=True, encoding="utf-8") as process:
        for line in process.stdout:
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                print(line, end="", file=sys.stderr)
                continue
            if (not isinstance(message, dict) or message.get("reason") != "compiler-artifact" or
                    not message.get("executable")):
                continue
            artifact = message["target"]
            if not set(artifact["kind"]).intersection(("bin", "example")):
                continue
            name = artifact["name"]
            path = Path(message["executable"])
            if name in executables and executables[name] != path:
                conflicts.add(name)
            executables[name] = path
        if process.wait() != 0:
            raise subprocess.CalledProcessError(process.returncode, command)
    if conflicts:
        raise ValueError(f"Cargo reported conflicting executables: {sorted(conflicts)}")
    return executables


def expected_binary_target(triple: str | None) -> tuple[str, str]:
    if triple is not None:
        architecture = triple.split("-", 1)[0]
        system = "windows" if "-windows-" in triple else "linux"
    else:
        architecture = {"amd64": "x86_64", "arm64": "aarch64"}.get(
            platform.machine().lower(), platform.machine().lower(),
        )
        system = "windows" if sys.platform == "win32" else "linux"
    if architecture not in ("x86_64", "aarch64"):
        raise ValueError(f"unsupported native release architecture: {architecture}")
    return system, architecture


def copy_binary(executables: dict[str, Path], location: Path, name: str, suffix: str,
                expected_target: tuple[str, str]) -> Path:
    executable = executables.get(name)
    if (executable is None or executable.is_symlink() or not executable.is_file() or
            executable.name != name + suffix):
        raise ValueError(f"native build did not produce {name}")
    if executable_target(executable) != expected_target:
        raise ValueError(f"native {name} was built for a different OS or CPU than {expected_target}")
    location.mkdir(parents=True, exist_ok=True)
    published = location / (name + suffix)
    shutil.copy2(executable, published)
    if executable_target(published) != expected_target:
        raise ValueError(f"native {name} changed target while being copied")
    return published


def archive_release(directory: Path, archive: Path) -> None:
    """Publish a portable, deterministic ZIP only after packaging succeeds.

    This archive contains the exact already-verified release; the release
    manifest remains the source of truth for every asset's SHA-256 digest.
    """
    if archive.exists() or archive.is_symlink():
        raise ValueError(f"native release archive already exists: {archive}")
    descriptor, temporary = tempfile.mkstemp(
        prefix=".bees-native-archive-", suffix=".zip", dir=archive.parent,
    )
    os.close(descriptor)
    try:
        with zipfile.ZipFile(temporary, "w", compression=zipfile.ZIP_DEFLATED,
                             compresslevel=6, allowZip64=True) as output:
            for source in sorted(directory.rglob("*")):
                if source.is_symlink():
                    raise ValueError(f"native release has a symbolic link: {source}")
                if not source.is_file():
                    continue
                name = source.relative_to(directory).as_posix()
                info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
                info.compress_type = zipfile.ZIP_DEFLATED
                info.create_system = 3
                # Preserve POSIX launcher executable bits when extracted on
                # Linux; Windows ignores these bits and runs its .cmd files.
                root_executable = source.parent == directory and (
                    source.name in ("bees", "bees-server", "policy_rollout", "policy_manifest")
                    or source.suffix == ".sh"
                )
                # Windows does not retain POSIX execute bits when cross-building
                # Linux releases. Preserve the known native entry points in ZIPs.
                mode = 0o755 if root_executable or source.stat().st_mode & 0o111 else 0o644
                info.external_attr = (0o100000 | mode) << 16
                with source.open("rb") as payload, output.open(info, "w", force_zip64=True) as member:
                    shutil.copyfileobj(payload, member, 1024 * 1024)
        with open(temporary, "r+b") as completed_archive:
            completed_archive.flush()
            os.fsync(completed_archive.fileno())
        if os.name == "nt":
            # Windows rename is create-only: it fails if a concurrent build
            # has already published this archive name.
            os.rename(temporary, archive)
        else:
            # POSIX rename replaces an existing path. A same-directory hard
            # link atomically publishes the completed inode and fails if the
            # destination appeared after the initial check.
            os.link(temporary, archive)
            os.unlink(temporary)
            directory_fd = os.open(archive.parent, os.O_RDONLY)
            try:
                os.fsync(directory_fd)
            finally:
                os.close(directory_fd)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def original_release_arguments(parser, args, extra: list[str]) -> list[str]:
    source_sql = args.original_source_sql_dump is not None
    # A source-only SQL dump has no player profile to select. Treat that
    # common release-build input as a fresh campaign automatically; a
    # supplied ID continues to opt into authoring from that saved profile.
    fresh_campaign = args.original_source_fresh_campaign or (
        source_sql and args.original_source_user_id is None
    )
    if source_sql and args.original_source_manifest is not None:
        parser.error("choose --original-source-manifest or --original-source-sql-dump")
    if fresh_campaign and not source_sql:
        parser.error("--original-source-fresh-campaign requires --original-source-sql-dump")
    if fresh_campaign and args.original_source_user_id is not None:
        parser.error("--original-source-fresh-campaign cannot be combined with --original-source-user-id")
    if source_sql and not fresh_campaign and args.original_source_user_id is None:
        parser.error("--original-source-sql-dump requires --original-source-user-id or --original-source-fresh-campaign")
    if not source_sql and args.original_source_user_id is not None:
        parser.error("--original-source-sql-dump and --original-source-user-id must be used together")
    if args.original_source_manifest is None and not source_sql:
        if args.original_campaign_options is not None or args.original_challenge_options is not None:
            parser.error("original career options require a source manifest or SQL dump")
        return []
    if source_sql and not fresh_campaign and args.original_source_user_id <= 0:
        parser.error("--original-source-user-id must be positive")
    if fresh_campaign and (args.original_campaign_options is not None or
                           args.original_challenge_options is not None):
        parser.error("fresh campaign authoring uses checked-in Campaign and Challenge defaults")
    if not fresh_campaign and (
            args.original_source_fresh_title is not None or
            args.original_source_fresh_seed is not None):
        parser.error("fresh title and seed options require fresh SQL-source campaign authoring")
    if any(item.split("=", 1)[0] in ("--library", "--original-collection", "--campaign-library",
                                      "--challenge-library", "--challenge-unlock-after")
           for item in extra):
        parser.error("original source authoring already selects the release library and careers")
    options = []
    if args.original_campaign_options is not None:
        options.extend(("--original-campaign-options",
                        str(args.original_campaign_options.resolve(strict=True))))
    if args.original_challenge_options is not None:
        options.extend(("--original-challenge-options",
                        str(args.original_challenge_options.resolve(strict=True))))
    return options


def source_mission_ids() -> list[int]:
    """Read the ordered mission IDs from Unity's checked-in source catalog."""
    import importlib.util

    source = ROOT / "native/tools/native_campaign_catalog.py"
    spec = importlib.util.spec_from_file_location("bees_native_campaign_catalog", source)
    if spec is None or spec.loader is None:
        raise ValueError("cannot load the checked-in Unity campaign catalog")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return [row["id"] for row in module.load_original_campaign_catalog()]


def write_sql_campaign_manifest(destination: Path, sql_dump: Path, user_id: int) -> None:
    """Build the authorer's full campaign manifest from source and a selected save."""
    mission_ids = source_mission_ids()
    if len(mission_ids) != 12:
        raise ValueError("Unity source campaign catalog must contain all twelve missions")
    manifest = {
        "schema_version": 1,
        "campaign_save_sql_dump": str(sql_dump),
        "campaign_save_user_id": user_id,
        "missions": [
            {
                "seed": 1985 + mission_id,
                # The native game runner accepts signed 64-bit round budgets.
                # Keep this effectively unbounded for original Unity stages,
                # while staying inside that execution contract.
                "max_rounds": (1 << 63) - 1,
                "source_campaign_mission_id": mission_id,
            }
            for mission_id in mission_ids
        ],
    }
    destination.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True,
                        help="new immutable native game distribution; never overwritten")
    parser.add_argument("--cargo", default="cargo",
                        help="Cargo executable in PATH, or an explicit executable path")
    parser.add_argument("--target", metavar="RUST_TRIPLE",
                        help="compile a Windows/Linux x86_64 or aarch64 release for this Rust target; requires an installed toolchain and cross-linker")
    parser.add_argument("--target-dir", type=Path,
                        help="persistent Cargo cache location, shared across client/server builds")
    parser.add_argument("--original-source-manifest", type=Path,
                        help="author the original campaign from local Unity source data before packaging")
    parser.add_argument("--original-source-sql-dump", type=Path,
                        help="author original careers from checked-in Unity sources and a SQL dump; without a user ID, starts a fresh new-player career")
    parser.add_argument("--original-source-user-id", type=int,
                        help="stored_user_data userId to use with --original-source-sql-dump")
    parser.add_argument("--original-source-fresh-campaign", action="store_true",
                        help="explicitly select a new-player Campaign, Challenge and FreePlay library from checked-in Unity sources and SQL data")
    parser.add_argument("--original-source-fresh-title",
                        help="campaign title for a fresh SQL-source career (default: Original Bees Campaign)")
    parser.add_argument("--original-source-fresh-seed", type=int,
                        help="base deterministic mission seed for a fresh SQL-source career (default: 1985)")
    parser.add_argument("--original-campaign-options", type=Path,
                        help="optional campaign title and source-approved authoring options (SQL mode defaults to the original campaign title)")
    parser.add_argument("--original-challenge-options", type=Path,
                        help="override the source-derived original Challenge plan (SQL mode includes it by default)")
    parser.add_argument("--include-training", action="store_true",
                        help="also compile and include the canonical native rollout and model ABI")
    parser.add_argument("--archive", action="store_true",
                        help="also publish a transferable ZIP alongside the verified directory")
    parser.add_argument("--without-server", action="store_true",
                        help="build a graphical-only release without dedicated multiplayer")
    try:
        builder_args, extra = package_arguments(
            sys.argv[1:] if argv is None else argv
        )
    except ValueError as error:
        parser.error(str(error))
    args = parser.parse_args(builder_args)
    try:
        triple, suffix = release_target(args.target)
        expected_target = expected_binary_target(triple)
        original_args = original_release_arguments(parser, args, extra)
        original_manifest = (args.original_source_manifest.resolve(strict=True)
                             if args.original_source_manifest is not None else None)
        original_sql = (args.original_source_sql_dump.resolve(strict=True)
                        if args.original_source_sql_dump is not None else None)
        if original_sql is not None and not original_sql.is_file():
            parser.error("--original-source-sql-dump must be a regular file")
        fresh_campaign = original_sql is not None and (
            args.original_source_fresh_campaign or
            args.original_source_user_id is None)
        if fresh_campaign:
            fresh_seed = (1985 if args.original_source_fresh_seed is None
                          else args.original_source_fresh_seed)
            fresh_title = ("Original Bees Campaign"
                           if args.original_source_fresh_title is None
                           else args.original_source_fresh_title.strip())
            fresh_slug = re.sub(r"[^a-z0-9]+", "-", fresh_title.lower()).strip("-")
            if not 0 <= fresh_seed <= (1 << 64) - 12:
                parser.error("--original-source-fresh-seed must leave room for all twelve mission seeds")
            if not 1 <= len(fresh_title) <= 80 or not fresh_slug:
                parser.error("--original-source-fresh-title must have 1..80 characters and an alphanumeric ID")
    except (ValueError, OSError) as error:
        parser.error(str(error))
    if not CARGO.is_file() or not LOCK.is_file() or not PACKAGER.is_file():
        parser.error("the canonical native workspace, lockfile or packager is missing")
    if args.output.exists() or args.output.is_symlink():
        parser.error("native release destination already exists")
    output = args.output.resolve()
    if output.exists() or output.is_symlink():
        parser.error("native release destination already exists")
    archive = output.with_name(output.name + ".zip")
    if args.archive and (archive.exists() or archive.is_symlink()):
        parser.error("native release archive destination already exists")
    output.parent.mkdir(parents=True, exist_ok=True)
    target = (
        args.target_dir or Path(os.environ.get("CARGO_TARGET_DIR", WORKSPACE / "target"))
    ).resolve()
    if target == output or output in target.parents or (
        args.archive and (target == archive or archive in target.parents)
    ):
        parser.error("Cargo target cache must be outside release output paths")
    target.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(
        prefix=".bees-native-built-", dir=output.parent,
    ) as staging_name:
        stage = Path(staging_name)
        collection = None
        if original_sql is not None and fresh_campaign:
            collection = stage / "original"
            subprocess.run([
                sys.executable, str(FRESH_CAMPAIGN_AUTHOR),
                "--sql-dump", str(original_sql), "--fresh-campaign",
                "--complete-game", "--title", fresh_title,
                "--seed", str(fresh_seed),
                "--output", str(collection),
            ], cwd=ROOT, check=True)
        elif original_sql is not None:
            original_manifest = stage / "original-source-manifest.json"
            write_sql_campaign_manifest(
                original_manifest, original_sql, args.original_source_user_id,
            )
        if original_manifest is not None:
            if original_sql is not None:
                original_args.extend((
                    "--source-manifest-label",
                    "Unity source campaign catalog with selected SQL save profile",
                ))
            if args.original_campaign_options is None:
                campaign_options = stage / "original-campaign-options.json"
                campaign_options.write_text(json.dumps({
                    "schema_version": 1,
                    "title": "Original Bees Campaign",
                    "arguments": [],
                }, indent=2) + "\n", encoding="utf-8")
                original_args.extend(("--original-campaign-options",
                                      str(campaign_options.resolve(strict=True))))
            if original_sql is not None and args.original_challenge_options is None:
                challenge_options = stage / "original-challenge-options.json"
                challenge_options.write_text(json.dumps({
                    "schema_version": 1,
                    "seed": 12345,
                }, indent=2) + "\n", encoding="utf-8")
                original_args.extend(("--original-challenge-options",
                                      str(challenge_options.resolve(strict=True))))
        if original_manifest is not None:
            collection = stage / "original"
            subprocess.run([
                sys.executable, str(ORIGINAL_AUTHOR), str(original_manifest),
                str(collection), *original_args,
            ], cwd=ROOT, check=True)
        artifacts = cargo_build(args.cargo, target, triple, "--bin", "bees", "--features", "client")
        graphical = copy_binary(artifacts, stage / "game", "bees", suffix, expected_target)

        # Cargo feature unification may reuse a target artifact filename.
        # Copy the graphical binary BEFORE the separate no-client rebuild,
        # retaining incremental compiler caches in one target directory.
        headless = None
        if not args.without_server:
            artifacts = cargo_build(args.cargo, target, triple, "--bin", "bees", "--no-default-features")
            headless = copy_binary(artifacts, stage / "server", "bees", suffix, expected_target)

        manifest = rollout = None
        if args.include_training:
            artifacts = cargo_build(
                args.cargo, target, triple, "--no-default-features",
                "--example", "policy_rollout", "--example", "policy_manifest",
            )
            rollout = copy_binary(artifacts, stage / "training", "policy_rollout", suffix, expected_target)
            manifest = copy_binary(artifacts, stage / "training", "policy_manifest", suffix, expected_target)

        package = [
            sys.executable, str(PACKAGER),
            "--binary", str(graphical),
            "--output", str(output),
        ]
        if headless is not None:
            package.extend(("--server-binary", str(headless)))
        if args.include_training:
            package.extend((
                "--include-training",
                "--rollout-binary", str(rollout),
                "--manifest-binary", str(manifest),
            ))
        if collection is not None:
            package.extend(("--original-collection", str(collection)))
        package.extend(extra)
        print("Native package:", " ".join(package), flush=True)
        subprocess.run(package, cwd=ROOT, check=True)

    if args.archive:
        archive_release(output, archive)
        print(f"Native release archive published: {archive}", flush=True)

    # The packager independently verifies the complete asset/model inventory
    # before publishing. Do not claim runtime qualification or launch a game.
    print(f"Native release published: {output}", flush=True)


if __name__ == "__main__":
    main()
