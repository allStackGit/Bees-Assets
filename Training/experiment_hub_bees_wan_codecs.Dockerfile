# Upgrade an already qualified learner image without rebuilding ROCm/PyTorch.
ARG BEES_BASE_IMAGE
FROM ${BEES_BASE_IMAGE}
RUN /opt/bees-venv/bin/python -m pip install --no-cache-dir --no-deps --only-binary=:all: \
        zstandard==0.23.0 lz4==4.3.3 \
    && /opt/bees-venv/bin/python -m pip check \
    && /opt/bees-venv/bin/python -c 'import zstandard, lz4.frame; data=b"bees-wan-codec" * 4096; assert zstandard.ZstdDecompressor().decompress(zstandard.ZstdCompressor(level=1).compress(data)) == data; assert lz4.frame.decompress(lz4.frame.compress(data)) == data'
