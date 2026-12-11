# Isolated qualification image; the verified production image is unchanged.
# AMD publishes ROCm 10.2 / Torch 2.15 Linux wheels for Python >=3.11.
FROM python:3.11-bookworm
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    gcc libc6-dev ca-certificates libatomic1 libnuma1 libgomp1 \
    libglib2.0-0 libgl1 libvulkan1 libx11-6 libxrandr2 libxcursor1 \
    libxi6 libxinerama1 libxrender1 libasound2 libfontconfig1 libdbus-1-3 \
    libudev1 && rm -rf /var/lib/apt/lists/*
RUN python -m venv /opt/bees-venv
ENV PATH=/opt/bees-venv/bin:$PATH PYTHONDONTWRITEBYTECODE=1
ARG BEES_TORCH_INDEX=https://stable.repo.amd.com/rocm/whl-next/
ARG BEES_TORCH_VERSION=2.15.0+rocm10.2.0
RUN python -m pip install --no-cache-dir --upgrade pip 'setuptools<81' wheel \
    && python -m pip install --no-cache-dir --index-url "$BEES_TORCH_INDEX" \
        "torch[device-gfx1201]==$BEES_TORCH_VERSION"
# Keep Unity's release-22 wire protocol and trainer behavior. Repackage
# dependency metadata and regenerate legacy Python protobuf bindings, retaining NumPy
# 1.23.5 (which has Python 3.11 wheels) and the normal dependency resolver.
# cattrs 22.2 introduced Python 3.11 support; grpcio 1.53.2 has
# CPython 3.11 Linux wheels and matches Unity's later dependency ceiling.
# Retain PettingZoo's original API and relax only its Python metadata too.
# Use native upb protobuf on Python 3.11; legacy direct descriptor constructors
# require regeneration from the original serialized descriptors, not new schemas.
RUN set -e; mkdir -p /tmp/mlagents-wheels/original /tmp/mlagents-wheels/unpacked /tmp/mlagents-wheels/compatible \
    && python -m pip download --ignore-requires-python --no-deps --only-binary=:all: \
        --dest /tmp/mlagents-wheels/original 'mlagents==1.1.0' 'mlagents-envs==1.1.0' \
    && python -c 'import hashlib, json, pathlib, urllib.request; data=json.load(urllib.request.urlopen("https://pypi.org/pypi/PettingZoo/1.15.0/json", timeout=60)); source=next(f for f in data["urls"] if f["filename"]=="PettingZoo-1.15.0.tar.gz"); payload=urllib.request.urlopen(source["url"], timeout=60).read(); assert hashlib.sha256(payload).hexdigest()=="cded4074aa94bad9733d5c55c73ed27e50c6bfd525e07f0e6f7c4d0a379bb249"; pathlib.Path("/tmp/mlagents-wheels/PettingZoo-1.15.0.tar.gz").write_bytes(payload)' \
    && mkdir /tmp/mlagents-wheels/pettingzoo-source \
    && tar -xzf /tmp/mlagents-wheels/PettingZoo-1.15.0.tar.gz --strip-components=1 -C /tmp/mlagents-wheels/pettingzoo-source \
    && (cd /tmp/mlagents-wheels/pettingzoo-source && python setup.py bdist_wheel --dist-dir /tmp/mlagents-wheels/original) \
    && for whl in /tmp/mlagents-wheels/original/*.whl; do \
        python -m wheel unpack "$whl" -d /tmp/mlagents-wheels/unpacked; \
    done
# Release 22's generated Python files construct descriptors directly. The
# identical serialized FileDescriptorProto is already embedded in each file.
# Rebuild the bindings using the modern generated-code API without changing
# any field number, type, enum, service, dependency or Unity protocol.
RUN python - <<'PY'
import ast
from pathlib import Path

root = Path("/tmp/mlagents-wheels/unpacked")
files = sorted(root.glob("*/mlagents_envs/communicator_objects/*_pb2.py"))
assert files, "ML-Agents communicator bindings missing"
for path in files:
    source = path.read_text()
    tree = ast.parse(source)
    descriptor = next(
        node.value for node in tree.body
        if isinstance(node, ast.Assign)
        and any(isinstance(t, ast.Name) and t.id == "DESCRIPTOR" for t in node.targets)
    )
    # Published wheels may already contain pool-based generated bindings,
    # even when the source tag contains direct descriptor constructors.
    if not isinstance(descriptor, ast.Call):
        raise ValueError(f"{path}: unexpected DESCRIPTOR expression")
    method = getattr(descriptor.func, "attr", None)
    if method == "AddSerializedFile" and len(descriptor.args) == 1:
        value = descriptor.args[0]
        # Already modern generated code needs no rewriting.
        if "_builder.BuildTopDescriptorsAndMessages" in source:
            print("Keeping existing pool/builder binding:", path.name)
            continue
    elif method == "FileDescriptor":
        value = next((k.value for k in descriptor.keywords if k.arg == "serialized_pb"), None)
        if value is None:
            raise ValueError(f"{path}: missing serialized FileDescriptor bytes")
    else:
        raise ValueError(f"{path}: unsupported descriptor constructor {method!r}")
    if isinstance(value, ast.Call):
        assert isinstance(value.func, ast.Name) and value.func.id == "_b"
        assert len(value.args) == 1
        value = value.args[0]
    serialized = ast.literal_eval(value)
    if isinstance(serialized, str):
        serialized = serialized.encode("latin1")
    assert isinstance(serialized, bytes)
    dependencies = [
        ast.get_source_segment(source, node) for node in tree.body
        if isinstance(node, ast.ImportFrom) and node.module
        and (node.module.startswith("mlagents_envs.communicator_objects")
             or (node.module.startswith("google.protobuf")
                 and any(alias.name.endswith("_pb2") for alias in node.names)))
    ]
    generated = "\n".join([
        "# Regenerated from the original Unity release-22 serialized descriptor.",
        "from google.protobuf import descriptor_pool as _descriptor_pool",
        "from google.protobuf.internal import builder as _builder",
        *dependencies,
        "DESCRIPTOR = _descriptor_pool.Default().AddSerializedFile(" + repr(serialized) + ")",
        "_builder.BuildMessageAndEnumDescriptors(DESCRIPTOR, globals())",
        "_builder.BuildTopDescriptorsAndMessages(DESCRIPTOR, __name__, globals())",
        "",
    ])
    compile(generated, str(path), "exec")
    path.write_text(generated)
print("Processed", len(files), "Unity communicator protobuf modules")
PY
RUN set -e; for package in /tmp/mlagents-wheels/unpacked/*; do \
        sed -i -E \
          -e 's/^Requires-Python:.*/Requires-Python: >=3.11,<3.12/' \
          -e 's/^Requires-Dist: torch([[:space:]<>=!~;(].*)?$/Requires-Dist: torch>=2.1.1/' \
          -e 's/^Requires-Dist: cattrs([[:space:]<>=!~;(].*)?$/Requires-Dist: cattrs>=22.2,<23/' \
          -e 's/^Requires-Dist: grpcio([[:space:]<>=!~;(].*)?$/Requires-Dist: grpcio>=1.11.0,<=1.53.2/' \
          -e 's/^Requires-Dist: protobuf([[:space:]<>=!~;(].*)?$/Requires-Dist: protobuf>=4.25.8,<5/' \
          "$package"/*.dist-info/METADATA; \
        grep -E '^Requires-(Python|Dist):' "$package"/*.dist-info/METADATA; \
        python -m wheel pack "$package" -d /tmp/mlagents-wheels/compatible; \
    done \
    && python -m pip install --no-cache-dir --only-binary=grpcio,protobuf \
        /tmp/mlagents-wheels/compatible/*.whl 'numpy==1.23.5' 'grpcio==1.53.2' \
        'onnxruntime==1.19.2' 'tensorboard==2.14.1' 'protobuf==4.25.8' \
        'h5py==3.11.0' 'huggingface-hub==0.23.5' psutil 'setuptools<81' 'zstandard==0.23.0' 'lz4==4.3.3' \
        "torch==$BEES_TORCH_VERSION" \
    && python -m pip check \
    && python -c 'import importlib, pkgutil; from google.protobuf.internal import api_implementation; from mlagents_envs import communicator_objects as co; from mlagents_envs.communicator_objects.observation_pb2 import ObservationProto; assert api_implementation.Type()=="upb"; [importlib.import_module(co.__name__+"."+m.name) for m in pkgutil.iter_modules(co.__path__) if m.name.endswith("_pb2")]; obs=ObservationProto(shape=[4]); obs.float_data.data.extend([1.,2.,3.,4.]); assert ObservationProto.FromString(obs.SerializeToString())==obs; print("Native Unity protobuf backend verified:",api_implementation.Type())' \
    && python -c 'import zstandard, lz4.frame, sys, torch, triton, mlagents, mlagents_envs, yaml, tensorboard, onnxruntime; from mlagents.trainers.poca.trainer import POCATrainer; from mlagents.trainers.settings import RunOptions; assert sys.version_info[:2]==(3,11) and torch.version.hip; print(sys.version, torch.__version__, torch.version.hip, triton.__version__)' \
    && rm -rf /tmp/mlagents-wheels
# Release 22 uses the TorchScript exporter (opset and dynamic_axes contract).
# Torch >=2.9 defaults to dynamo; preserve the original export semantics.
RUN python -c 'from pathlib import Path; from mlagents.trainers.torch_entities import model_serialization as m; p=Path(m.__file__); s=p.read_text(); old="                opset_version=SerializationSettings.onnx_opset,\n"; assert s.count(old)==1 and "dynamo=" not in s; patched=s.replace(old,old+"                dynamo=False,\n"); compile(patched,str(p),"exec"); p.write_text(patched)' \
    && python -c 'import io, torch, onnx, onnxruntime; from mlagents.trainers.torch_entities.model_serialization import SerializationSettings; model=torch.nn.Linear(4,2).eval(); x=torch.ones(1,4,device="cpu"); buffer=io.BytesIO(); torch.onnx.export(model,(x,),buffer,dynamo=False,opset_version=SerializationSettings.onnx_opset,input_names=["obs"],output_names=["actions"],dynamic_axes={"obs":{0:"batch"},"actions":{0:"batch"}}); data=buffer.getvalue(); onnx.checker.check_model(onnx.load_model_from_string(data)); session=onnxruntime.InferenceSession(data,providers=["CPUExecutionProvider"]); inputs=torch.ones(3,4); torch.testing.assert_close(torch.from_numpy(session.run(None,{"obs":inputs.numpy()})[0]),model(inputs).detach()); print("Legacy ONNX export and dynamic batch execution verified")'
# grpcio 1.53.2 reserves up to 32 EventEngine threads per process based
# on sysconf(_SC_NPROCESSORS_CONF), not the communicator's workload.
# A Bees communicator serves exactly one synchronous Unity client. Keep
# the same C-core/wire ABI and dynamic expansion, but use two idle
# reserve threads in dedicated communicators only. Other gRPC users in
# the image keep the original behavior. Append this layer so the ROCm
# and ML-Agents build layers remain reusable.
RUN python - <<'PY'
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import urllib.request

version = "1.53.2"
digest = "0c9e42f2499c8603af1d88771dc97e2c6b0310c278337058fd7fd1ddb35ab853"
with tempfile.TemporaryDirectory(prefix="bees-grpc-") as temporary:
    root = Path(temporary)
    with urllib.request.urlopen("https://pypi.org/pypi/grpcio/" + version + "/json", timeout=60) as response:
        release = json.load(response)
    entry = next(item for item in release["urls"]
                 if item["filename"] == "grpcio-" + version + ".tar.gz")
    assert entry["digests"]["sha256"] == digest
    with urllib.request.urlopen(entry["url"], timeout=120) as response:
        payload = response.read()
    assert hashlib.sha256(payload).hexdigest() == digest
    archive = root / entry["filename"]
    archive.write_bytes(payload)
    subprocess.run(["tar", "-xzf", str(archive), "-C", str(root)], check=True)
    source = root / ("grpcio-" + version)
    header = source / "src/core/lib/event_engine/thread_pool.h"
    code = header.read_text()
    original = "      grpc_core::Clamp(gpr_cpu_num_cores(), 2u, 32u);"
    assert code.count(original) == 1 and code.count("#include <atomic>") == 1
    code = code.replace("#include <atomic>", "#include <atomic>\n#include <cstdlib>")
    code = code.replace(original, """      []() -> unsigned {
        const char* small = std::getenv("BEES_GRPC_SMALL_EVENT_ENGINE");
        if (small && small[0] == '1' && small[1] == 0) return 2u;
        return grpc_core::Clamp(gpr_cpu_num_cores(), 2u, 32u);
      }();""")
    header.write_text(code)
    env = dict(os.environ, GRPC_PYTHON_BUILD_EXT_COMPILER_JOBS="8",
               CFLAGS="-g0", CXXFLAGS="-g0")
    subprocess.run([sys.executable, "-m", "pip", "wheel", "--no-deps",
                    "--no-build-isolation", "--no-cache-dir", "--wheel-dir", str(root),
                    str(source)], env=env, check=True)
    wheel, = root.glob("grpcio-*.whl")
    subprocess.run([sys.executable, "-m", "pip", "install", "--no-deps",
                    "--force-reinstall", "--no-cache-dir", str(wheel)], check=True)
    subprocess.run([sys.executable, "-m", "pip", "check"], check=True)
    subprocess.run([sys.executable, "-c", "import grpc; assert grpc.__version__ == '1.53.2'"], check=True)
PY
# Optional learner diagnostics use a bounded native allocation-site sample.
# Keep this separate from the expensive ROCm/gRPC build layers.
RUN python -m pip install --no-cache-dir --only-binary=:all: memray==1.19.3 \
    && python -m pip check \
    && python -c 'import memray; assert hasattr(memray.FileFormat,"AGGREGATED_ALLOCATIONS") and hasattr(memray.FileReader,"get_leaked_allocation_records")'
ENTRYPOINT []
