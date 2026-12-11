# Match the verified Halifax Bees Python/ML-Agents/ROCm environment.
FROM ubuntu:22.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3.10 python3.10-venv python3.10-dev gcc libc6-dev \
    ca-certificates libatomic1 libnuma1 libgomp1 \
    libglib2.0-0 libgl1 libvulkan1 libx11-6 libxext6 libxrandr2 libxcursor1 \
    libxi6 libxinerama1 libxrender1 libasound2 libnss3 libfontconfig1 libdbus-1-3 \
    libudev1 && rm -rf /var/lib/apt/lists/*
ARG BEES_TORCH_INDEX=https://download.pytorch.org/whl/rocm6.4
ARG BEES_TORCH_VERSION=2.8.0+rocm6.4
RUN python3.10 -m venv /opt/bees-venv \
    && /opt/bees-venv/bin/python -m pip install --no-cache-dir --upgrade pip 'setuptools<82' \
    && /opt/bees-venv/bin/python -m pip install --no-cache-dir \
        --index-url "$BEES_TORCH_INDEX" "torch==$BEES_TORCH_VERSION" \
    && /opt/bees-venv/bin/python -m pip install --no-cache-dir \
        'numpy==1.23.5' 'mlagents==1.1.0' 'mlagents-envs==1.1.0' \
        'onnxruntime==1.19.2' tensorboard psutil 'setuptools<82' 'zstandard==0.23.0' 'lz4==4.3.3' \
    && /opt/bees-venv/bin/python -m pip check \
    && /opt/bees-venv/bin/python -c 'import zstandard, lz4.frame, sys, torch, mlagents, mlagents_envs, yaml, tensorboard, onnxruntime; assert sys.version_info[:2]==(3,10) and torch.version.hip'
ENV PATH=/opt/bees-venv/bin:$PATH PYTHONDONTWRITEBYTECODE=1
ENTRYPOINT []
