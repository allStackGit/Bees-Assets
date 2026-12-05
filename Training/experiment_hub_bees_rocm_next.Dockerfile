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
# Keep Unity's release-22 Python code and wire protocol. Repackage only
# dependency metadata for this experimental environment, retaining NumPy
# 1.23.5 (which has Python 3.11 wheels) and the normal dependency resolver.
# cattrs 22.2 introduced Python 3.11 support; grpcio 1.53.2 has
# CPython 3.11 Linux wheels and matches Unity's later dependency ceiling.
# Retain PettingZoo's original API and relax only its Python metadata too.
# TensorBoard 2.14.1 retains the protobuf 3.20 / gRPC 1.53 contract.
RUN set -e; mkdir -p /tmp/mlagents-wheels/original /tmp/mlagents-wheels/unpacked /tmp/mlagents-wheels/compatible \
    && python -m pip download --ignore-requires-python --no-deps --only-binary=:all: \
        --dest /tmp/mlagents-wheels/original 'mlagents==1.1.0' 'mlagents-envs==1.1.0' \
    && python -c 'import hashlib, json, pathlib, urllib.request; data=json.load(urllib.request.urlopen("https://pypi.org/pypi/PettingZoo/1.15.0/json", timeout=60)); source=next(f for f in data["urls"] if f["filename"]=="PettingZoo-1.15.0.tar.gz"); payload=urllib.request.urlopen(source["url"], timeout=60).read(); assert hashlib.sha256(payload).hexdigest()=="cded4074aa94bad9733d5c55c73ed27e50c6bfd525e07f0e6f7c4d0a379bb249"; pathlib.Path("/tmp/mlagents-wheels/PettingZoo-1.15.0.tar.gz").write_bytes(payload)' \
    && mkdir /tmp/mlagents-wheels/pettingzoo-source \
    && tar -xzf /tmp/mlagents-wheels/PettingZoo-1.15.0.tar.gz --strip-components=1 -C /tmp/mlagents-wheels/pettingzoo-source \
    && (cd /tmp/mlagents-wheels/pettingzoo-source && python setup.py bdist_wheel --dist-dir /tmp/mlagents-wheels/original) \
    && for whl in /tmp/mlagents-wheels/original/*.whl; do \
        python -m wheel unpack "$whl" -d /tmp/mlagents-wheels/unpacked; \
    done \
    && for package in /tmp/mlagents-wheels/unpacked/*; do \
        sed -i -E \
          -e 's/^Requires-Python:.*/Requires-Python: >=3.11,<3.12/' \
          -e 's/^Requires-Dist: torch([[:space:]<>=!~;(].*)?$/Requires-Dist: torch>=2.1.1/' \
          -e 's/^Requires-Dist: cattrs([[:space:]<>=!~;(].*)?$/Requires-Dist: cattrs>=22.2,<23/' \
          -e 's/^Requires-Dist: grpcio([[:space:]<>=!~;(].*)?$/Requires-Dist: grpcio>=1.11.0,<=1.53.2/' \
          "$package"/*.dist-info/METADATA; \
        grep -E '^Requires-(Python|Dist):' "$package"/*.dist-info/METADATA; \
        python -m wheel pack "$package" -d /tmp/mlagents-wheels/compatible; \
    done \
    && python -m pip install --no-cache-dir --only-binary=grpcio \
        /tmp/mlagents-wheels/compatible/*.whl 'numpy==1.23.5' 'grpcio==1.53.2' \
        'onnxruntime==1.19.2' 'tensorboard==2.14.1' 'protobuf==3.20.3' \
        'h5py==3.11.0' 'huggingface-hub==0.23.5' psutil 'setuptools<81' \
        "torch==$BEES_TORCH_VERSION" \
    && python -m pip check \
    && python -c 'import sys, torch, triton, mlagents, mlagents_envs, yaml, tensorboard, onnxruntime; from mlagents.trainers.poca.trainer import POCATrainer; from mlagents.trainers.settings import RunOptions; assert sys.version_info[:2]==(3,11) and torch.version.hip; print(sys.version, torch.__version__, torch.version.hip, triton.__version__)' \
    && rm -rf /tmp/mlagents-wheels
# Release 22 uses the TorchScript exporter (opset and dynamic_axes contract).
# Torch >=2.9 defaults to dynamo; preserve the original export semantics.
RUN python -c 'from pathlib import Path; from mlagents.trainers.torch_entities import model_serialization as m; p=Path(m.__file__); s=p.read_text(); old="                opset_version=SerializationSettings.onnx_opset,\n"; assert s.count(old)==1 and "dynamo=" not in s; patched=s.replace(old,old+"                dynamo=False,\n"); compile(patched,str(p),"exec"); p.write_text(patched)' \
    && python -c 'import io, torch, onnx, onnxruntime; from mlagents.trainers.torch_entities.model_serialization import SerializationSettings; model=torch.nn.Linear(4,2).eval(); x=torch.ones(1,4,device="cpu"); buffer=io.BytesIO(); torch.onnx.export(model,(x,),buffer,dynamo=False,opset_version=SerializationSettings.onnx_opset,input_names=["obs"],output_names=["actions"],dynamic_axes={"obs":{0:"batch"},"actions":{0:"batch"}}); data=buffer.getvalue(); onnx.checker.check_model(onnx.load_model_from_string(data)); session=onnxruntime.InferenceSession(data,providers=["CPUExecutionProvider"]); inputs=torch.ones(3,4); torch.testing.assert_close(torch.from_numpy(session.run(None,{"obs":inputs.numpy()})[0]),model(inputs).detach()); print("Legacy ONNX export and dynamic batch execution verified")'
ENTRYPOINT []
