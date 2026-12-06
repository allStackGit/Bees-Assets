"""Private low-thread gRPC runtime for native Hub Unity communicators.

gRPC 1.51 changed both native EventEngine executors from a fixed reserve
of two to Clamp(gpr_cpu_num_cores(), 2, 32). The official 1.50.0 wheels
retain the fixed reserve and are compatible with ML-Agents 1.1.0.
Only the isolated, loopback-only Unity communicator imports this wheel.
The operator's configured Python environment is never modified.
"""
from __future__ import annotations

import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import platform
import shutil
import stat
import subprocess
import sys
import tempfile
import urllib.parse
import urllib.request
import zipfile


VERSION = "1.50.0"
RUNTIME_ENV = "BEES_UNITY_GRPC_RUNTIME"
WHEELS = {
    "linux": (
        "grpcio-1.50.0-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
        "9eea18a878cffc804506d39c6682d71f6b42ec1c151d21865a95fae743fda500",
    ),
    "win32": (
        "grpcio-1.50.0-cp310-cp310-win_amd64.whl",
        "05f7c248e440f538aaad13eee78ef35f0541e73498dd6f832fe284542ac4b298",
    ),
}
MAX_WHEEL_BYTES = 8 * 1024**2
MAX_UNPACKED_BYTES = 64 * 1024**2


def _wheel_identity():
    if (sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 10)
            or sys.maxsize <= 2**32
            or platform.machine().lower() not in ("amd64", "x86_64")
            or sys.platform not in WHEELS):
        raise RuntimeError("Low-thread Unity gRPC requires CPython 3.10 on x86-64 Linux or Windows.")
    return WHEELS[sys.platform]


def _download(filename, digest):
    # Select only the exact published wheel and verify the bytes against
    # the digest pinned in the Bees source. Never resolve an sdist.
    with urllib.request.urlopen(
            "https://pypi.org/pypi/grpcio/" + VERSION + "/json", timeout=20) as response:
        release = json.load(response)
    matches = [item for item in release["urls"] if item["filename"] == filename]
    if len(matches) != 1 or matches[0]["digests"]["sha256"] != digest:
        raise RuntimeError("Published Unity gRPC wheel differs from its pinned identity.")
    url = matches[0]["url"]
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or parsed.netloc != "files.pythonhosted.org":
        raise RuntimeError("Unexpected Unity gRPC wheel download host.")
    with urllib.request.urlopen(url, timeout=30) as response:
        payload = response.read(MAX_WHEEL_BYTES + 1)
    if len(payload) > MAX_WHEEL_BYTES or hashlib.sha256(payload).hexdigest() != digest:
        raise RuntimeError("Downloaded Unity gRPC wheel failed SHA-256 verification.")
    return payload


def _wheel_files(payload):
    # The verified wheels have ordinary site-packages layout. Do not
    # execute packaging hooks, .pth files, or arbitrary installation code.
    with zipfile.ZipFile(io.BytesIO(payload)) as archive:
        seen = set()
        total = 0
        for info in archive.infolist():
            if info.is_dir():
                continue
            name = info.filename
            path = PurePosixPath(name)
            mode = stat.S_IFMT(info.external_attr >> 16)
            if (path.is_absolute() or ".." in path.parts or not path.parts
                    or "\\" in name or ":" in name or name != path.as_posix()
                    or name in seen or mode not in (0, stat.S_IFREG)
                    or path.parts[0] not in ("grpc", "grpcio.libs",
                                             "grpcio-" + VERSION + ".dist-info")):
                raise RuntimeError("Unexpected file in pinned Unity gRPC wheel: " + name)
            seen.add(name)
            total += info.file_size
            if total > MAX_UNPACKED_BYTES:
                raise RuntimeError("Unity gRPC wheel exceeds its unpacked size limit.")
            yield path, archive.read(info)


def _verify(directory, filename, digest):
    wheel = directory / filename
    site = directory / "site"
    if (directory.is_symlink() or wheel.is_symlink() or site.is_symlink()
            or not wheel.is_file() or not site.is_dir()
            or wheel.stat().st_size > MAX_WHEEL_BYTES):
        raise RuntimeError("Unity gRPC cache is missing or redirected: " + str(directory))
    payload = wheel.read_bytes()
    if hashlib.sha256(payload).hexdigest() != digest:
        raise RuntimeError("Cached Unity gRPC wheel failed SHA-256 verification.")
    expected = set()
    for relative, data in _wheel_files(payload):
        target = site.joinpath(*relative.parts)
        if (target.resolve() != target or not target.is_file()
                or target.stat().st_size != len(data) or target.read_bytes() != data):
            raise RuntimeError("Cached Unity gRPC file differs from the pinned wheel: " + str(target))
        expected.add(relative.as_posix())
    observed = set()
    for target in site.rglob("*"):
        if target.is_symlink() or target.resolve() != target:
            raise RuntimeError("Redirected file in Unity gRPC cache: " + str(target))
        if target.is_file():
            observed.add(target.relative_to(site).as_posix())
    if observed != expected:
        raise RuntimeError("Unexpected files in the Unity gRPC cache.")
    return site


def activate(site):
    """Called in a clean spawned communicator, before importing ML-Agents."""
    directory = Path(site)
    _, digest = _wheel_identity()
    if (not directory.is_absolute() or directory.resolve() != directory
            or directory.name != "site" or directory.parent.name != digest
            or not directory.is_dir()):
        raise RuntimeError("Invalid pinned Unity gRPC runtime path.")
    # Multiprocessing descendants inherit -B from the Hub runner, but
    # also enforce it here so the verified wheel tree stays immutable.
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(directory))
    import grpc
    from grpc._cython import cygrpc
    if (grpc.__version__ != VERSION
            or not Path(grpc.__file__).resolve().is_relative_to(directory)
            or not Path(cygrpc.__file__).resolve().is_relative_to(directory)):
        raise RuntimeError("Unity communicator loaded the wrong native gRPC runtime.")
    return grpc


def _probe(site):
    # Check the native extension and a real loopback unary exchange before
    # accepting an actor. This is dependency setup, not a training benchmark.
    code = """
import sys
from concurrent.futures import ThreadPoolExecutor
from bees_unity_grpc_runtime import activate
grpc = activate(sys.argv[1])
with ThreadPoolExecutor(max_workers=1) as executor:
    server = grpc.server(executor)
    server.add_generic_rpc_handlers((grpc.method_handlers_generic_handler(
        'bees.Probe', {'Echo': grpc.unary_unary_rpc_method_handler(lambda value, context: value)}
    ),))
    port = server.add_insecure_port('127.0.0.1:0')
    server.start()
    try:
        with grpc.insecure_channel('127.0.0.1:' + str(port)) as channel:
            assert channel.unary_unary('/bees.Probe/Echo')(b'bees', timeout=5) == b'bees'
    finally:
        server.stop(0).wait(5)
"""
    subprocess.run([sys.executable, "-B", "-c", code, str(site)],
                   cwd=str(Path(__file__).resolve().parent), check=True, timeout=20)


def prepare(cache_root):
    """Install once per machine and verify before launching any Unity player."""
    filename, digest = _wheel_identity()
    root = Path(cache_root).absolute()
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.resolve() != root or (os.name != "nt" and root.stat().st_mode & 0o077):
        raise RuntimeError("Unity gRPC cache must be private and non-redirected.")
    destination = root / digest
    if not destination.exists():
        stage = Path(tempfile.mkdtemp(prefix=".grpc-", dir=root))
        try:
            payload = _download(filename, digest)
            (stage / filename).write_bytes(payload)
            site = stage / "site"
            site.mkdir()
            for relative, data in _wheel_files(payload):
                target = site.joinpath(*relative.parts)
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(data)
            # Concurrent jobs may stage the same pinned package. Never
            # overwrite the installation already owned by a running actor.
            try:
                stage.rename(destination)
            except OSError:
                if not destination.is_dir():
                    raise
        finally:
            if stage.exists():
                shutil.rmtree(stage)
    site = _verify(destination, filename, digest)
    _probe(site)
    return site
