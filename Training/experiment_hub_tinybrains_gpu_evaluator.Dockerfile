# A separate evaluator image; never mutate the qualified training image.
FROM tinybrains-rocm:halifax-node
RUN /opt/tinybrains-venv/bin/python -m pip install --no-cache-dir --no-deps onnx2torch==1.5.15 \
    && /opt/tinybrains-venv/bin/python -c 'import torch, torchvision, onnx2torch; assert torch.version.hip'
