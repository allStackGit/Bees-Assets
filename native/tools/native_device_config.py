"""Shared CPU and CUDA/ROCm device ordinals supported by native training."""

MAX_LOCAL_TRAINING_GPUS = 8
CUDA_DEVICE_CHOICES = tuple(
    f"cuda:{index}" for index in range(MAX_LOCAL_TRAINING_GPUS)
)
TORCH_DEVICE_CHOICES = ("cpu", *CUDA_DEVICE_CHOICES)
