#!/usr/bin/env python3
"""Resident policy inference and behavior sampling for the native v26 game.

stdin and stdout are a VERSIONED BINARY PROTOCOL; stdout is not a log.
The manifest supplies TorchScript, ONNX or ML-Agents actor checkpoint weights.
The ML-Agents backend returns the source sampler's raw continuous samples
and selected action log probabilities alongside the environment actions.
Value estimates, trajectory ownership and the group critic belong to the learner.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import struct
import sys
from time import perf_counter_ns

if __name__ == "__main__":
    # A deployed policy worker must not add files to the verified release.
    sys.dont_write_bytecode = True

import numpy as np

from native_device_config import TORCH_DEVICE_CHOICES
from native_training_artifacts import file_sha256, open_regular_artifact
from native_gpu_allocation import (
    rocm_visible_gpu_pci, cuda_visible_gpu_pci, cuda_visible_gpu_uuid,
)

OBS_FLOATS = 7743
CONTINUOUS = 16
DISCRETE = 6
MASK_WIDTH = 15  # Five fire choices × 2, then five ship specials
ROW_META_BYTES = 16
MAX_SIGNATURE_BYTES = 8192
MAX_BATCH_ROWS = 65536
VERSION = 4
MAX_MANIFEST_PATH_BYTES = 4096
MAX_MANIFEST_BYTES = 1_048_576
MAX_SAMPLER_CHECKPOINT_BYTES = 1_048_576
HEADER = struct.Struct("<4sIQI")
READY = struct.Struct("<4sIIH")
# Mirrors the Rust per-row wire header: slot(4), team(1), fire(5),
# special(5), reserved(1). One NumPy view replaces per-agent Python
# unpacking, slicing and array construction in large inference batches.
ROW_META_DTYPE = np.dtype([
    ("slot", "<u4"),
    ("team", "u1"),
    ("fire", "u1", (5,)),
    ("special", "u1", (5,)),
    ("reserved", "u1"),
])
assert ROW_META_DTYPE.itemsize == ROW_META_BYTES


def read_exact(reader, count: int) -> bytearray | None:
    """Return None only for clean EOF before a header; never a short frame."""
    output = bytearray(count)
    view = memoryview(output)
    offset = 0
    while offset < count:
        received = reader.readinto(view[offset:])
        if not received:
            if offset == 0:
                return None
            raise EOFError("incomplete inference wire frame")
        offset += received
    return output


def checkpoint_sampler_state() -> bytes:
    """Capture the resident sampler at a between-batch host boundary."""
    import random
    python_state = random.getstate()
    numpy_state = np.random.get_state()
    torch = sys.modules.get("torch")
    state = {
        "schema_version": 1,
        "python": [
            python_state[0], list(python_state[1]), python_state[2]
        ],
        "numpy": [
            numpy_state[0], numpy_state[1].tolist(),
            numpy_state[2], numpy_state[3], numpy_state[4],
        ],
        "torch_cpu": torch.get_rng_state().tolist() if torch is not None else None,
        "torch_cuda": (
            [part.tolist() for part in torch.cuda.get_rng_state_all()]
            if torch is not None and torch.cuda.is_initialized() else []
        ),
    }
    data = json.dumps(state, separators=(",", ":"), allow_nan=False).encode("utf-8")
    if len(data) > MAX_SAMPLER_CHECKPOINT_BYTES:
        raise ValueError("native policy sampler checkpoint is too large")
    return data


def restore_sampler_state(data: bytes) -> None:
    """Restore exact Python, NumPy and PyTorch CPU/accelerator sampling state."""
    import random
    if not data or len(data) > MAX_SAMPLER_CHECKPOINT_BYTES:
        raise ValueError("invalid native policy sampler checkpoint size")
    state = json.loads(data)
    if not isinstance(state, dict) or set(state) != {
        "schema_version", "python", "numpy", "torch_cpu", "torch_cuda"
    } or state["schema_version"] != 1:
        raise ValueError("invalid native policy sampler checkpoint schema")
    python_state = state["python"]
    numpy_state = state["numpy"]
    if (not isinstance(python_state, list) or len(python_state) != 3 or
            not isinstance(numpy_state, list) or len(numpy_state) != 5):
        raise ValueError("invalid native policy sampler state")
    numpy_keys = np.asarray(numpy_state[1], dtype=np.uint32)
    if len(numpy_keys) != 624 or numpy_state[0] != "MT19937":
        raise ValueError("incompatible NumPy policy sampler")
    torch = sys.modules.get("torch")
    cpu = state["torch_cpu"]
    cuda = state["torch_cuda"]
    if not isinstance(cuda, list) or (torch is None) != (cpu is None):
        raise ValueError("incompatible PyTorch policy sampler")
    if torch is None and cuda:
        raise ValueError("checkpoint requires an unavailable PyTorch sampler")
    if cuda and (not torch.cuda.is_initialized() or
                 len(cuda) != torch.cuda.device_count()):
        raise ValueError("checkpoint requires different CUDA/ROCm devices")
    # All validation is complete before changing a resident RNG. An invalid
    # state still terminates the worker; Rust never reuses an uncertain stream.
    random.setstate((python_state[0], tuple(python_state[1]), python_state[2]))
    np.random.set_state((
        numpy_state[0], numpy_keys, numpy_state[2],
        numpy_state[3], numpy_state[4],
    ))
    if torch is not None:
        torch.set_rng_state(torch.tensor(cpu, dtype=torch.uint8))
        if cuda:
            torch.cuda.set_rng_state_all([
                torch.tensor(part, dtype=torch.uint8) for part in cuda
            ])


class DeviceInferenceInputs:
    """Reusable per-model accelerator inputs, not a second policy batch.

    The Rust Level continues to own world state, observations and action
    decisions. Each resident PyTorch actor borrows its current binary
    request, stages precisely those rows, completes its forward/readback,
    then may safely overwrite the same device tensors on the next call.
    CPU inference keeps the existing zero-copy NumPy-backed tensors.
    """

    def __init__(self, torch, device):
        self.torch = torch
        self.device = device
        self.capacity = 0
        self.observations = None
        self.allowed = None
        self._host_inputs = None
        self.allocations = 0
        self.staged_rows = 0
        self.reused_forwards = 0
        # Host-side submission cost, not GPU-copy completion or GPU
        # utilization. Sample at most once per 256 forwards so the
        # measurement itself does not burden small policy networks.
        self.staging_calls = 0
        self.staging_timing_samples = 0
        self.staging_sampled_host_nanoseconds = 0
        self.staging_max_host_nanoseconds = 0

    def prepare(self, observations, allowed):
        sampled_at = (perf_counter_ns() if self.device.type != "cpu" and
                      self.staging_calls % 256 == 0 else None)
        self.staging_calls += 1
        torch = self.torch
        source = torch.from_numpy(np.ascontiguousarray(observations))
        mask = torch.from_numpy(np.ascontiguousarray(allowed))
        if self.device.type == "cpu":
            return source, mask
        rows = source.shape[0]
        reused = self.capacity >= rows
        if not reused:
            # Geometric growth suppresses allocator churn as environments
            # and simultaneous policy agents are added to the live game.
            # Never reserve beyond the existing binary ABI's row limit.
            capacity = min(MAX_BATCH_ROWS, max(
                rows, 16, self.capacity * 2,
            ))
            # Predictions finish their host readback before the next call.
            # Drop the old device buffers before allocating their replacements
            # so growth does not require both capacities to fit in VRAM.
            self.observations = self.allowed = None
            self.capacity = 0
            retry_exact = False
            try:
                new_observations, new_allowed = self._allocate(capacity)
            except RuntimeError as error:
                if "out of memory" not in str(error).lower() or capacity == rows:
                    raise
                retry_exact = True
            if retry_exact:
                if self.device.type == "cuda":
                    torch.cuda.empty_cache()
                capacity = rows
                new_observations, new_allowed = self._allocate(capacity)
            self.observations, self.allowed = new_observations, new_allowed
            self.capacity = capacity
            self.allocations += 1
        else:
            self.reused_forwards += 1
        device_obs = self.observations[:rows]
        device_mask = self.allowed[:rows]
        # Queue both copies on the actor's normal device stream. Keep the
        # NumPy-backed tensors alive until the next call, after the previous
        # prediction has read its outputs back to the host.
        self._host_inputs = source, mask
        non_blocking = self.device.type == "cuda"
        device_obs.copy_(source, non_blocking=non_blocking)
        device_mask.copy_(mask, non_blocking=non_blocking)
        self.staged_rows += rows
        if sampled_at is not None:
            # .copy_ may enqueue device work asynchronously. This is the
            # real host submission interval, NOT device transfer latency;
            # never force a costly GPU synchronization for diagnostics.
            elapsed = perf_counter_ns() - sampled_at
            self.staging_timing_samples += 1
            self.staging_sampled_host_nanoseconds += elapsed
            self.staging_max_host_nanoseconds = max(
                self.staging_max_host_nanoseconds, elapsed
            )
        return device_obs, device_mask

    def _allocate(self, capacity):
        torch = self.torch
        return (
            torch.empty((capacity, OBS_FLOATS), device=self.device, dtype=torch.float32),
            torch.empty((capacity, MASK_WIDTH), device=self.device, dtype=torch.float32),
        )

    def release_host_inputs(self):
        """Release borrowed host storage after the prediction's CPU readback."""
        self._host_inputs = None


class TorchScriptPolicy:
    def __init__(self, model_file: Path, config: dict):
        # PyTorch is imported only when a TorchScript model is configured;
        # ONNX-only inference does not require the full training runtime.
        import torch

        self.torch = torch
        device = config.get("device", "cpu")
        if not isinstance(device, str) or not device:
            raise ValueError("invalid TorchScript device")
        self.device = torch.device(device)
        self.model = torch.jit.load(str(model_file), map_location=self.device)
        self.model.eval()
        self.input_staging = DeviceInferenceInputs(torch, self.device)

    def predict(self, observations: np.ndarray, allowed: np.ndarray):
        torch = self.torch
        source, mask = self.input_staging.prepare(observations, allowed)
        with torch.inference_mode():
            result = self.model(source, mask)
        if not isinstance(result, (list, tuple)) or len(result) != 2:
            raise ValueError("TorchScript policy must return two action tensors")
        cont, disc = result
        if not isinstance(cont, torch.Tensor) or not isinstance(disc, torch.Tensor):
            raise ValueError("TorchScript actions must be tensors")
        result = cont.detach().to("cpu").numpy(), disc.detach().to("cpu").numpy()
        if self.device.type == "cuda" and not any(
                tensor.device == self.device for tensor in (cont, disc)):
            # A scripted model may return CPU tensors without synchronizing
            # the device stream that consumed the staged inputs.
            torch.cuda.current_stream(self.device).synchronize()
        self.input_staging.release_host_inputs()
        return result


class OnnxPolicy:
    def __init__(self, model_file: Path, config: dict):
        try:
            import onnxruntime as ort
        except ImportError as error:
            raise ValueError("ONNX policy requires onnxruntime") from error
        inputs = config.get("inputs")
        outputs = config.get("outputs")
        if not isinstance(inputs, dict) or not isinstance(outputs, dict):
            raise ValueError("ONNX policy requires explicit named inputs/outputs")
        obs_input = inputs.get("observations")
        mask_input = inputs.get("allowed_mask")
        cont_output = outputs.get("continuous")
        disc_output = outputs.get("discrete")
        combined_output = outputs.get("combined")
        if (cont_output is None) != (disc_output is None):
            raise ValueError("ONNX requires both separate outputs or one combined output")
        if (cont_output is None) == (combined_output is None):
            raise ValueError("ONNX output layout must be unambiguous")
        names = [obs_input, mask_input, cont_output or combined_output]
        if disc_output is not None:
            names.append(disc_output)
        if any(not isinstance(name, str) or not name for name in names):
            raise ValueError("ONNX names cannot be empty")
        self.observation_input = obs_input
        self.mask_input = mask_input
        self.continuous_output = cont_output
        self.discrete_output = disc_output
        self.combined_output = combined_output
        providers = config.get("providers", ["CPUExecutionProvider"])
        if not isinstance(providers, list) or not providers or any(
            not isinstance(provider, str) for provider in providers
        ):
            raise ValueError("ONNX providers must be an ordered list")
        options = None
        intra_op_threads = config.get("intra_op_threads")
        if intra_op_threads is not None:
            if type(intra_op_threads) is not int or not 1 <= intra_op_threads <= 2147483647:
                raise ValueError("ONNX intra_op_threads must be a positive int32")
            options = ort.SessionOptions()
            options.intra_op_num_threads = intra_op_threads
        device_id = config.get("provider_device_id")
        gpu_providers = (
            "CUDAExecutionProvider", "ROCMExecutionProvider",
            "MIGraphXExecutionProvider",
        )
        if device_id is not None:
            if type(device_id) is not int or not 0 <= device_id <= 3:
                raise ValueError("native ONNX provider device index must be 0..3")
            providers_with_options = [
                (provider, {"device_id": str(device_id)})
                if provider in gpu_providers else provider
                for provider in providers
            ]
        else:
            providers_with_options = providers
        self.session = ort.InferenceSession(
            str(model_file), sess_options=options, providers=providers_with_options
        )
        # Fail rather than silently claiming an unavailable accelerator,
        # or reporting GPU N while ONNX Runtime actually selected GPU 0.
        if providers[0] not in self.session.get_providers():
            raise ValueError("requested primary ONNX provider is not available")
        if device_id is not None:
            actual_options = self.session.get_provider_options()
            for provider in providers:
                if provider in gpu_providers and provider in self.session.get_providers():
                    if actual_options.get(provider, {}).get("device_id") != str(device_id):
                        raise ValueError("native ONNX runtime did not bind requested GPU")
        actual_inputs = {item.name: item for item in self.session.get_inputs()}
        actual_outputs = {item.name for item in self.session.get_outputs()}
        if obs_input == mask_input or not {obs_input, mask_input}.issubset(actual_inputs):
            raise ValueError("ONNX missing configured observation/mask inputs")
        if any(name not in actual_outputs for name in names[2:]):
            raise ValueError("ONNX missing configured action outputs")
        # ML-Agents feedforward exports can retain a zero-width recurrent
        # input. It represents no memory and requires no per-agent state.
        # Reject real recurrence or any other unknown required input.
        self.empty_recurrent_input = False
        extra = set(actual_inputs) - {obs_input, mask_input}
        if extra == {"recurrent_in"}:
            memory = actual_inputs["recurrent_in"]
            if (memory.type != "tensor(float)" or len(memory.shape) != 3 or
                    memory.shape[1] != 1 or memory.shape[2] != 0):
                raise ValueError("native feedforward policy cannot load recurrent ONNX memory")
            self.empty_recurrent_input = True
        elif extra:
            raise ValueError("ONNX model requires additional unsupported inputs")
        for name, width in ((obs_input, OBS_FLOATS), (mask_input, MASK_WIDTH)):
            info = actual_inputs[name]
            if (info.type != "tensor(float)" or len(info.shape) != 2
                    or isinstance(info.shape[1], int) and info.shape[1] != width):
                raise ValueError(f"ONNX input {name!r} must accept float32 [batch, {width}]")

    def predict(self, observations: np.ndarray, allowed: np.ndarray):
        feeds = {
            self.observation_input: np.ascontiguousarray(observations),
            self.mask_input: np.ascontiguousarray(allowed),
        }
        if self.empty_recurrent_input:
            feeds["recurrent_in"] = np.empty((len(observations), 1, 0), dtype=np.float32)
        if self.combined_output is not None:
            outputs = self.session.run([self.combined_output], feeds)
            combined = np.asarray(outputs[0])
            if combined.ndim != 2 or combined.shape[1] != CONTINUOUS + DISCRETE:
                raise ValueError("ONNX combined actions must contain exactly 22 columns")
            cont = combined[:, :CONTINUOUS]
            disc = combined[:, CONTINUOUS:]
            if not np.all(np.isfinite(disc)) or not np.all(disc == np.floor(disc)):
                raise ValueError("ONNX combined discrete actions must be integral")
            return cont, disc.astype(np.int64)
        continuous, discrete = self.session.run(
            [self.continuous_output, self.discrete_output], feeds
        )
        discrete = np.asarray(discrete)
        if discrete.dtype.kind not in ("i", "u"):
            if (not np.all(np.isfinite(discrete)) or
                    not np.all(discrete == np.floor(discrete)) or
                    np.any(discrete < 0) or np.any(discrete > 255)):
                raise ValueError("ONNX discrete actions must be valid integers")
            discrete = discrete.astype(np.int64)
        return continuous, discrete


def _unpack_native_action_outputs(packed, continuous_width, discrete_width, sampled_width):
    continuous_end = continuous_width
    discrete_end = continuous_end + discrete_width
    continuous = packed[:, :continuous_end]
    discrete = packed[:, continuous_end:discrete_end].astype(np.int64)
    if sampled_width is None:
        return continuous, discrete, None, None
    sampled_end = discrete_end + sampled_width
    return continuous, discrete, packed[:, discrete_end:sampled_end], packed[:, sampled_end:]


def _pack_native_action_outputs(torch, applied, sampled, log_probs):
    continuous, discrete = applied.continuous, applied.discrete
    fields = [continuous, discrete.to(dtype=continuous.dtype)]
    if sampled is not None:
        fields.extend((sampled, log_probs))
    return torch.cat(fields, dim=1)


class _QueuedNativeReadback:
    """Own a pinned destination until its device-stream copy completes."""

    def __init__(self, torch, applied, sampled, log_probs, storage):
        continuous, discrete = applied.continuous, applied.discrete
        self.widths = (continuous.shape[1], discrete.shape[1],
                       None if sampled is None else sampled.shape[1])
        self.packed = _pack_native_action_outputs(torch, applied, sampled, log_probs)
        self.storage = storage
        self.host = self.ready = None
        # Bound locked memory per in-flight route. If the host cannot pin
        # memory, the caller retains the ordinary synchronous readback path.
        if self.packed.numel() * self.packed.element_size() > 64 << 20:
            return
        rows, width = self.packed.shape
        if (storage is None or storage.dtype != self.packed.dtype or
                storage.shape[1] != width or storage.shape[0] < rows):
            # Keep one bounded pinned destination per resident model. The
            # previous queued result is consumed before the next forward.
            row_bytes = width * self.packed.element_size()
            limit = (64 << 20) // max(1, row_bytes)
            capacity = min(limit, max(rows, 16, 2 * (storage.shape[0] if storage is not None else 0)))
            try:
                self.storage = torch.empty((capacity, width), dtype=self.packed.dtype,
                                           device="cpu", pin_memory=True)
            except (RuntimeError, MemoryError):
                return
        self.host = self.storage[:rows]
        with torch.cuda.device(continuous.device):
            self.host.copy_(self.packed, non_blocking=True)
            self.ready = torch.cuda.Event()
            self.ready.record(torch.cuda.current_stream(continuous.device))

    def finish(self):
        self.ready.synchronize()
        return _unpack_native_action_outputs(self.host.numpy(), *self.widths)


def native_action_outputs_to_numpy(torch, applied, sampled=None, log_probs=None):
    """Download a GPU batch in one transfer, retaining the wire field types."""
    continuous, discrete = applied.continuous, applied.discrete
    if continuous.device.type == "cuda":
        packed = _pack_native_action_outputs(torch, applied, sampled, log_probs).detach().cpu().numpy()
        return _unpack_native_action_outputs(
            packed, continuous.shape[1], discrete.shape[1],
            None if sampled is None else sampled.shape[1],
        )

    def array(tensor):
        return tensor.detach().cpu().numpy()

    return (array(continuous), array(discrete),
            None if sampled is None else array(sampled),
            None if log_probs is None else array(log_probs))


class MlagentsPolicy:
    """Use the same v26 actor and action sampler as the MA-POCA trainer."""

    def __init__(self, model_file: Path, config: dict):
        import torch
        training_path = str(Path(__file__).resolve().parents[2] / "Training")
        if training_path not in sys.path:
            sys.path.insert(0, training_path)
        from bees_native_actor import NativeBeesActor
        from bees_native_policy_contract import (
            NativeBeesBehaviorSpec, NativeBeesNetworkSettings, native_checkpoint_deterministic,
        )

        spec = NativeBeesBehaviorSpec()
        self.torch = torch
        self.device = torch.device(config.get("device", "cpu"))
        checkpoint = torch.load(model_file, map_location="cpu", weights_only=True)
        self.actor = NativeBeesActor(
            observation_specs=spec.observation_specs,
            network_settings=NativeBeesNetworkSettings(
                deterministic=native_checkpoint_deterministic(checkpoint),
            ),
            action_spec=spec.action_spec,
        ).to(self.device)
        self.actor.load_state_dict(checkpoint["Policy"], strict=True)
        self.actor.eval()
        self.input_staging = DeviceInferenceInputs(torch, self.device)
        self._readback_storage = None

    def predict(self, observations, allowed, capture_behavior=True,
                behavior_output=None, behavior_indices=slice(None)):
        pending = self.enqueue(observations, allowed, capture_behavior)
        return self.finish(pending, capture_behavior, behavior_output, behavior_indices)

    def enqueue(self, observations, allowed, capture_behavior, *, queue_readback=False):
        """Queue one forward while retaining its host inputs until readback."""
        torch = self.torch
        observations, allowed = self.input_staging.prepare(observations, allowed)
        host_inputs = self.input_staging._host_inputs
        with torch.inference_mode():
            if not capture_behavior:
                applied = self.actor.get_applied_action([observations], masks=allowed)
                sampled = probabilities = None
            else:
                action, stats, _ = self.actor.get_action_and_stats([observations], masks=allowed)
                applied, sampled = stats["env_action"], action.continuous_tensor
                probabilities = stats["log_probs"].flatten()
            readback = None
            if queue_readback and applied.continuous.device.type == "cuda":
                candidate = _QueuedNativeReadback(
                    torch, applied, sampled, probabilities, self._readback_storage,
                )
                if candidate.ready is not None:
                    self._readback_storage = candidate.storage
                    readback = candidate
            return applied, sampled, probabilities, host_inputs, observations.shape[0], readback

    def finish(self, pending, capture_behavior, behavior_output=None,
               behavior_indices=slice(None)):
        torch = self.torch
        applied, sampled, probabilities, host_inputs, rows, readback = pending
        with torch.inference_mode():
            outputs = (readback.finish() if readback is not None else
                       native_action_outputs_to_numpy(torch, applied, sampled, probabilities))
            continuous, discrete, sampled_continuous, log_probs = outputs
        self.input_staging.release_host_inputs()
        if not capture_behavior:
            return continuous, discrete
        if behavior_output is not None:
            sampled_continuous = np.asarray(sampled_continuous, dtype="<f4")
            if (sampled_continuous.shape != (rows, CONTINUOUS) or
                    log_probs.shape != (rows, CONTINUOUS + DISCRETE) or
                    not np.isfinite(sampled_continuous).all() or
                    not np.isfinite(log_probs).all()):
                raise ValueError("invalid sampled action or behavior log probabilities")
            behavior_output[behavior_indices, :CONTINUOUS] = sampled_continuous
            behavior_output[behavior_indices, CONTINUOUS:] = log_probs
            return continuous, discrete
        return continuous, discrete, np.concatenate(
            (sampled_continuous, log_probs), axis=1
        )


def read_reused(reader, storage: bytearray, count: int, *, limit: int, spare: int):
    """Reuse receive storage, bounding spare capacity during gradual growth."""
    if not 0 <= count <= limit:
        raise ValueError("invalid inference frame size")
    if len(storage) < count:
        growth = min(len(storage) // 2, spare)
        storage = bytearray(max(count, min(limit, len(storage) + growth)))
    view = memoryview(storage)[:count]
    offset = 0
    while offset < count:
        received = reader.readinto(view[offset:])
        if not received:
            raise EOFError("incomplete inference frame payload")
        offset += received
    return storage, view


class ObservationFrameStorage:
    """Receive observation frames directly into reusable host storage.

    Accelerator workers can DMA from pinned storage without first staging a
    pageable Python allocation. Large frames and unavailable pinning use the
    ordinary bounded receive buffer.
    """

    PINNED_LIMIT = 256 << 20

    def __init__(self, pin):
        self.pin = pin
        self.pinned = None
        self.storage = bytearray()
        self.capacity = 0
        self.pin_failures = 0

    def set_pinning(self, pin):
        """Adjust staging after a model change at a frame boundary."""
        self.pin = bool(pin)
        if not self.pin:
            self.pinned = None
            self.capacity = len(self.storage)

    def read(self, reader, count, *, limit):
        if not 0 <= count <= limit:
            raise ValueError("invalid inference frame size")
        if self.pin and count > self.PINNED_LIMIT:
            # Drop pinned storage for this oversized frame. Later small
            # frames can use pinning again.
            self.pinned = None
        if self.pin and count <= self.PINNED_LIMIT:
            import torch

            if self.pinned is None or self.pinned.numel() < count:
                old_capacity = 0 if self.pinned is None else self.pinned.numel()
                capacity = max(count, min(limit, self.PINNED_LIMIT,
                    old_capacity + min(old_capacity // 2, 64 << 20)))
                # The previous inference has completed its host readback.
                self.pinned = None
                try:
                    self.pinned = torch.empty(
                        capacity, dtype=torch.uint8, device="cpu", pin_memory=True,
                    )
                except RuntimeError:
                    # Pinning is an optimization. Continue with pageable
                    # storage if the OS or accelerator allocator refuses it.
                    self.pin = False
                    self.pin_failures += 1
            if self.pinned is not None:
                # A preceding oversized frame may have grown the pageable
                # buffer. Do not retain both allocations after switching back.
                self.storage = bytearray()
                self.capacity = self.pinned.numel()
                view = memoryview(self.pinned.numpy()).cast("B")
                _, payload = read_reused(reader, view, count, limit=limit, spare=0)
                return payload
        self.storage, payload = read_reused(
            reader, self.storage, count, limit=limit, spare=64 << 20,
        )
        self.capacity = len(self.storage)
        return payload


def validate_finite_observations(observations, scratch):
    """Validate every row using a bounded, reusable boolean workspace."""
    chunk_rows = min(len(observations), 256)
    if not chunk_rows:
        return scratch
    if scratch.shape[0] < chunk_rows:
        scratch = np.empty((chunk_rows, OBS_FLOATS), dtype=np.bool_)
    for start in range(0, len(observations), chunk_rows):
        block = observations[start:start + chunk_rows]
        finite = scratch[:len(block)]
        np.isfinite(block, out=finite)
        if not finite.all():
            raise ValueError("nonfinite policy observation")
    return scratch


def stream_sha256(artifact) -> str:
    digest = hashlib.sha256()
    for chunk in iter(lambda: artifact.read(1024 * 1024), b""):
        digest.update(chunk)
    return digest.hexdigest()


def checked_manifest(path: Path, expected_digest: bytes | None = None,
                     resident_models: dict | None = None):
    with open_regular_artifact(path) as stream:
        manifest_bytes = stream.read(MAX_MANIFEST_BYTES + 1)
    if len(manifest_bytes) > MAX_MANIFEST_BYTES:
        raise ValueError("native policy manifest exceeds the 1 MiB limit")
    manifest_digest = hashlib.sha256(manifest_bytes).digest()
    if expected_digest is not None and manifest_digest != expected_digest:
        raise ValueError("model-update manifest changed before loading")
    manifest = json.loads(manifest_bytes.decode("utf-8"))
    if not isinstance(manifest, dict) or manifest.get("format") != "bees-native-model-v1":
        raise ValueError("manifest must declare bees-native-model-v1")
    if type(manifest.get("abi_version")) is not int or manifest["abi_version"] != 26:
        raise ValueError("native model must use Bees policy ABI v26")
    signature = manifest.get("policy_signature")
    if not isinstance(signature, str):
        raise ValueError("full frozen v26 policy_signature is mandatory")
    signature_bytes = signature.encode("utf-8")
    if not 0 < len(signature_bytes) <= MAX_SIGNATURE_BYTES:
        raise ValueError("invalid model signature length")
    configurations = manifest.get("models")
    if not isinstance(configurations, list) or not configurations:
        raise ValueError("manifest must contain loaded model slots")
    policies = {}
    # Several independently routed teams can share one immutable checkpoint.
    # Cache by all backend settings and verified bytes, not the slot number
    # or artifact path, so distinct devices/providers never share a model.
    loaded_models = {}
    # The optional portable model store maps pinned content hashes to local
    # files without changing the original manifest or Rust ABI handshake.
    model_store = os.environ.get("BEES_NATIVE_MODEL_STORE")
    if model_store:
        model_store = Path(model_store)
        if not model_store.is_absolute() or not model_store.is_dir():
            raise ValueError("portable native model store must be an existing absolute directory")
    for config in configurations:
        if not isinstance(config, dict):
            raise ValueError("invalid model slot configuration")
        slot = config.get("slot")
        model_path = config.get("path")
        backend = config.get("backend")
        if type(slot) is not int or not 0 <= slot < (1 << 32):
            raise ValueError("model slot must be a uint32")
        if slot in policies:
            raise ValueError(f"duplicate model slot: {slot}")
        if not isinstance(model_path, str) or not model_path:
            raise ValueError("model path is required")
        expected_sha256 = config.get("sha256")
        if not isinstance(expected_sha256, str) or (
            len(expected_sha256) != 64
        ) or any(char not in "0123456789abcdef" for char in expected_sha256):
            raise ValueError("model requires a canonical lowercase SHA-256 digest")
        if model_store is not None:
            model_file = model_store / (expected_sha256 + ".model")
        else:
            # Rust passes an absolute verbatim path on Windows. Normalize the
            # slot path before opening so relative parent components work there.
            model_file = path.parent / model_path
            if os.name == "nt":
                drive, tail = os.path.splitdrive(model_file)
                if drive.startswith("\\\\?\\"):
                    model_file = Path(drive + os.path.normpath(tail))
        if file_sha256(model_file) != expected_sha256:
            raise ValueError(f"model artifact content changed: slot {slot}")
        if backend not in ("torchscript", "onnx", "mlagents"):
            raise ValueError(f"unsupported native model backend: {backend}")
        # The immutable artifact and ABI are independent of the physical
        # inference device. A supervised native collector may isolate its
        # whole process to one GPU, then route PyTorch and MA-POCA actors
        # to that process's sole visible cuda:0 device (also on ROCm).
        # Include the effective device in the resident-model cache identity.
        runtime_device = os.environ.get("BEES_NATIVE_INFERENCE_DEVICE_OVERRIDE")
        if runtime_device is not None:
            if runtime_device not in TORCH_DEVICE_CHOICES:
                raise ValueError("unsupported native inference device override")
            if backend in ("torchscript", "mlagents"):
                config = {**config, "device": runtime_device}
            elif backend == "onnx":
                if runtime_device == "cpu":
                    # Preserve immutable artifact, ABI and model identity;
                    # explicitly force the portable CPU execution provider.
                    config = {**config, "providers": ["CPUExecutionProvider"]}
                elif any(provider in (
                        "CUDAExecutionProvider", "ROCMExecutionProvider",
                        "MIGraphXExecutionProvider",
                    ) for provider in config.get("providers", [])):
                    # ONNX provider choice is manifest-owned. Only its
                    # runtime GPU ordinal changes; never choose a new backend.
                    config = {**config, "provider_device_id": int(runtime_device.split(":")[1])}
        settings = {
            key: value for key, value in config.items()
            if key not in ("slot", "path", "sha256")
        }
        identity = (expected_sha256, json.dumps(settings, sort_keys=True))
        model = loaded_models.get(identity)
        if model is None and resident_models is not None:
            # An episode-boundary model update can change only the learner
            # while retaining several verified frozen opponents. Their
            # actor/ONNX sessions are still loaded, so neither allocate a
            # second GPU copy nor reset unchanged state on a reload.
            model = resident_models.get(identity)
        if model is None:
            if backend == "torchscript":
                model = TorchScriptPolicy(model_file, config)
            elif backend == "onnx":
                model = OnnxPolicy(model_file, config)
            else:
                model = MlagentsPolicy(model_file, config)
        loaded_models[identity] = model
        # The caller reconstructs its live cache only AFTER every candidate
        # slot, signature and manifest update has been accepted. A rejected
        # candidate can never displace the active cache.
        model._verified_identity = identity
        model._gpu_execution = (
            model.device.type == "cuda"
            if isinstance(model, (TorchScriptPolicy, MlagentsPolicy))
            else model.session.get_providers()[0] in (
                "CUDAExecutionProvider", "ROCMExecutionProvider",
                "MIGraphXExecutionProvider",
            )
        )
        # Libraries reopen model paths during deserialization. Detect an
        # artifact replaced between the first verified read and actual
        # model load, rather than attributing different weights to the
        # manifest's immutable expected digest.
        if file_sha256(model_file) != expected_sha256:
            raise ValueError(f"model artifact changed during load: slot {slot}")
        policies[slot] = model
    # Mixed manifests are supported: ML-Agents slots supply sampled behavior
    # statistics, while ONNX/TorchScript opponent slots supply only actions.
    # collect_predictions emits a behavior frame only when this particular
    # inference batch contains a sampled policy, zero-filling nonlearner rows.
    return signature_bytes, policies, manifest_digest


def decode_row_metadata(meta: bytearray | memoryview, rows: int, output_buffers=None):
    fields = np.frombuffer(meta, dtype=ROW_META_DTYPE, count=rows)
    fire_bytes = fields["fire"]
    special_bytes = fields["special"]
    # NumPy reduction dispatch outweighs Python indexing for 1v1 and
    # other tiny batches. Keep the tiny path fast without trading away
    # vectorized validation for hundreds or thousands of agents.
    if rows <= 3:
        if any(meta[index * ROW_META_BYTES + 15] for index in range(rows)):
            raise ValueError("nonzero reserved metadata")
        if any(value > 1 for index in range(rows) for value in
               meta[index * ROW_META_BYTES + 5:index * ROW_META_BYTES + 15]):
            raise ValueError("invalid boolean action mask")
        if any(meta[index * ROW_META_BYTES + 10] == 0 for index in range(rows)):
            raise ValueError("NoSpecial must remain enabled")
    else:
        if np.any(fields["reserved"]):
            raise ValueError("nonzero reserved metadata")
        if np.any(fire_bytes > 1) or np.any(special_bytes > 1):
            raise ValueError("invalid boolean action mask")
        if np.any(special_bytes[:, 0] == 0):
            raise ValueError("NoSpecial must remain enabled")

    # Contiguous, batch-wide copies are cheaper than allocating two arrays
    # per agent; the slot IDs remain a borrowed view of this input frame.
    slots = fields["slot"]
    # Each wire flag has already been validated as 0 or 1. A bool view
    # preserves the existing mask contract without copying two tiny arrays
    # on every inference frame; the input wire storage lives through predict.
    fire = fire_bytes.view(np.bool_)
    special = special_bytes.view(np.bool_)
    allow = (
        np.ones((rows, MASK_WIDTH), dtype=np.float32)
        if output_buffers is None else output_buffers.mask(rows)
    )
    allow[:, 1:10:2] = fire
    allow[:, 10:15] = special
    return slots, fire, special, allow

def share_device_input_staging(policy_map, previous_models=()):
    """One accelerator input staging allocation per effective physical device.

    Distinct resident models are evaluated sequentially in collect_predictions
    and read back their actions before the next model runs. Sharing only
    their *input* buffers reduces VRAM and cross-model allocator traffic
    without sharing weights, policy RNG or sampler outputs. Retain existing
    buffers across validated manifest updates as well.
    """
    buffers = {}
    for model in previous_models:
        if isinstance(model, (TorchScriptPolicy, MlagentsPolicy)) and (
                model.device.type != "cpu"):
            buffers.setdefault(model.device, model.input_staging)
    for model in dict.fromkeys(policy_map.values()):
        if isinstance(model, (TorchScriptPolicy, MlagentsPolicy)) and (
                model.device.type != "cpu"):
            existing = buffers.setdefault(model.device, model.input_staging)
            model.input_staging = existing


class _InferenceInputGather:
    """Reusable host rows for one in-flight model route."""

    def __init__(self):
        self.observations = None
        self.allowed = None
        self.pinned = False

    def gather(self, observations, allowed, indices, *, pin_limit=0):
        rows = len(indices)
        obs, mask = self.observations, self.allowed
        compatible = (
            obs is not None and obs.shape[1:] == observations.shape[1:] and
            obs.dtype == observations.dtype and mask.shape[1:] == allowed.shape[1:] and
            mask.dtype == allowed.dtype
        )
        pin_current = (compatible and self.pinned and
                       obs.nbytes + mask.nbytes <= pin_limit)
        if not compatible or obs.shape[0] < rows or (self.pinned and not pin_current):
            capacity = rows
            if compatible:
                row_bytes = max(1, observations[0:1].nbytes + allowed[0:1].nbytes)
                growth = min(max(1, obs.shape[0] // 2), max(1, (64 << 20) // row_bytes))
                capacity = max(rows, min(MAX_BATCH_ROWS, len(observations), obs.shape[0] + growth))
            self.observations = self.allowed = None
            self.pinned = False
            obs_shape = (capacity, *observations.shape[1:])
            mask_shape = (capacity, *allowed.shape[1:])
            required = capacity * (observations[:1].nbytes + allowed[:1].nbytes)
            if pin_limit and required <= pin_limit:
                import torch

                try:
                    # The NumPy views keep the pinned allocations alive until
                    # every queued prediction has finished its readback.
                    pinned_obs = torch.empty(
                        obs_shape, device="cpu", pin_memory=True,
                        dtype=torch.from_numpy(np.empty(0, dtype=observations.dtype)).dtype,
                    )
                    pinned_mask = torch.empty(
                        mask_shape, device="cpu", pin_memory=True,
                        dtype=torch.from_numpy(np.empty(0, dtype=allowed.dtype)).dtype,
                    )
                    obs, mask = pinned_obs.numpy(), pinned_mask.numpy()
                    self.pinned = True
                except (RuntimeError, MemoryError):
                    # Locked memory is optional on hosts with a low limit.
                    pass
            if not self.pinned:
                obs = np.empty(obs_shape, dtype=observations.dtype)
                mask = np.empty(mask_shape, dtype=allowed.dtype)
            self.observations, self.allowed = obs, mask
        # The route indices come from flatnonzero on the current batch.
        np.take(observations, indices, axis=0, out=obs[:rows], mode="clip")
        np.take(allowed, indices, axis=0, out=mask[:rows], mode="clip")
        return obs[:rows], mask[:rows]


class InferenceOutputBuffers:
    """Retain action and mask arrays across batches, not model-owned state.

    The binary protocol writes each completed frame before reading the next
    request. A per-worker buffer can therefore be reused without retaining
    episode data or changing action ownership.
    """

    def __init__(self):
        self.capacity = 0
        self.continuous = np.empty((0, CONTINUOUS), dtype="<f4")
        self.discrete = np.empty((0, DISCRETE), dtype=np.uint8)
        self.allowed = np.empty((0, MASK_WIDTH), dtype="<f4")
        self.row_indices = np.empty(0, dtype=np.intp)
        self.input_gather = _InferenceInputGather()
        self.routed_gathers = {}
        self.routed_pin_limit = 0
        self.behavior = None
        self.action_growths = 0
        self.behavior_allocations = 0

    def actions(self, rows):
        if rows > self.capacity:
            # Geometric growth avoids reallocating on every slightly larger
            # arena batch while remaining within the protocol's hard limit.
            self.capacity = min(MAX_BATCH_ROWS, max(rows, max(16, self.capacity * 2)))
            self.continuous = np.empty((self.capacity, CONTINUOUS), dtype="<f4")
            self.discrete = np.empty((self.capacity, DISCRETE), dtype=np.uint8)
            self.allowed = np.empty((self.capacity, MASK_WIDTH), dtype="<f4")
            # Special-mask validation uses this same [0..rows) index every
            # batch. Retain it alongside action buffers instead of creating
            # a new np.arange at every synchronous policy decision.
            self.row_indices = np.arange(self.capacity, dtype=np.intp)
            if self.behavior is not None:
                self.behavior = np.empty(
                    (self.capacity, CONTINUOUS * 2 + DISCRETE), dtype="<f4"
                )
                self.behavior_allocations += 1
            self.action_growths += 1
        return self.continuous[:rows], self.discrete[:rows]

    def indices(self, rows):
        if rows > self.capacity:
            self.actions(rows)
        return self.row_indices[:rows]

    def mask(self, rows):
        if rows > self.capacity:
            self.actions(rows)
        mask = self.allowed[:rows]
        # Every new frame must restore the unrestricted decisions, including
        # when rows shrink. Masked fire/special columns are overwritten below.
        mask.fill(1.0)
        return mask

    def behavior_rows(self, rows, zero_nonlearner):
        if self.behavior is None:
            self.behavior = np.empty(
                (self.capacity, CONTINUOUS * 2 + DISCRETE), dtype="<f4"
            )
            self.behavior_allocations += 1
        current = self.behavior[:rows]
        if zero_nonlearner:
            current.fill(0)
        return current

    def prepare_routes(self, identities):
        # A queued route owns its workspace through readback. Drop workspaces
        # for models that have left the batch or been unloaded.
        active = set(identities)
        self.routed_pin_limit = ObservationFrameStorage.PINNED_LIMIT // max(1, len(active))
        for identity in tuple(self.routed_gathers):
            gather = self.routed_gathers[identity]
            if (identity not in active or
                    (gather.pinned and gather.observations.nbytes + gather.allowed.nbytes >
                     self.routed_pin_limit)):
                del self.routed_gathers[identity]

    def gather_inputs(self, observations, allowed, indices, *, route=None):
        """Reuse host storage until this route's prediction has completed."""
        gather = self.input_gather
        if route is not None:
            gather = self.routed_gathers.get(route)
            if gather is None:
                gather = self.routed_gathers[route] = _InferenceInputGather()
        return gather.gather(observations, allowed, indices,
                             pin_limit=self.routed_pin_limit if route is not None else 0)


def _partition_policy_routes(slots, groups):
    """Partition large model sets once, preserving source order per model."""
    slot_to_group = {
        slot: group_index
        for group_index, (_, model_slots) in enumerate(groups.values())
        for slot in model_slots
    }
    unique, inverse = np.unique(slots, return_inverse=True)
    group_for_slot = np.fromiter(
        (slot_to_group[int(slot)] for slot in unique), dtype=np.intp, count=len(unique),
    )
    group_for_row = group_for_slot[inverse]
    order = np.argsort(group_for_row, kind="stable")
    counts = np.bincount(group_for_row, minlength=len(groups))
    result = {}
    start = 0
    for identity, count in zip(groups, counts):
        end = start + int(count)
        result[identity] = order[start:end]
        start = end
    return result


def collect_predictions(
    policy_map, slots, observations, fire, special, allowed, measurements=None,
    output_buffers=None, capture_behavior=True, forward_timings=None,
):
    rows = len(slots)
    if output_buffers is None:
        continuous = np.empty((rows, CONTINUOUS), dtype="<f4")
        discrete = np.empty((rows, DISCRETE), dtype=np.uint8)
    else:
        continuous, discrete = output_buffers.actions(rows)
    behavior = None

    # One inference pass per distinct resident model, not per routing slot.
    # An initial two-team PPO bootstrap deliberately has separate slot IDs
    # pointing at identical weights: this makes both teams one GPU/CPU batch.
    # Distinct checkpoints and different device/provider settings keep their
    # independent execution and actor sampling streams.
    single_slot = bool(np.all(slots == slots[0]))
    unique_slots = (slots[:1] if single_slot else np.unique(slots))
    groups = {}
    for slot in unique_slots:
        slot_id = int(slot)
        if slot_id not in policy_map:
            raise ValueError(f"no genuine model loaded for slot {slot_id}")
        model = policy_map[slot_id]
        identity = id(model)
        if identity not in groups:
            groups[identity] = (model, [])
        groups[identity][1].append(slot_id)
    # Large opponent pools can contain many distinct resident models. Avoid
    # rescanning every row for every model, including during queued dispatch.
    route_indices = _partition_policy_routes(slots, groups) if len(groups) > 4 else {}
    fully_sampled = capture_behavior and all(
        isinstance(model, MlagentsPolicy) for model, _ in groups.values()
    )
    if capture_behavior and any(
            isinstance(model, MlagentsPolicy) for model, _ in groups.values()):
        if output_buffers is None:
            behavior = np.empty(
                (rows, CONTINUOUS * 2 + DISCRETE), dtype="<f4",
            )
            if not fully_sampled:
                behavior.fill(0)
        else:
            behavior = output_buffers.behavior_rows(
                rows, zero_nonlearner=not fully_sampled,
            )
    if measurements is not None:
        measurements["batches"] += 1
        measurements["agent_rows"] += rows
        measurements["slot_forwards_without_sharing"] += len(unique_slots)
        measurements["actual_model_forwards"] += len(groups)
        if not capture_behavior:
            measurements["action_only_batches"] += 1
            measurements["action_only_rows"] += rows
            if any(isinstance(model, MlagentsPolicy)
                   for model, _ in groups.values()):
                measurements["behavior_bytes_avoided"] += (
                    rows * (CONTINUOUS * 2 + DISCRETE) * 4
                )

    # On distinct accelerators, submit every native forward before waiting
    # for any readback. Each request retains its own host input storage.
    # Detailed evaluation timings keep the synchronous path.
    deferred = {}
    queue_routes = (
        forward_timings is None and len(groups) > 1 and
        all(isinstance(model, MlagentsPolicy) and model.device.type == "cuda"
            for model, _ in groups.values()) and
        len({model.device for model, _ in groups.values()}) > 1
    )
    if output_buffers is not None:
        output_buffers.prepare_routes(groups if queue_routes else ())
    if queue_routes:
        for identity, (model, model_slots) in groups.items():
            indices = route_indices.get(identity)
            if indices is None:
                matching = (slots == model_slots[0] if len(model_slots) == 1
                            else np.isin(slots, model_slots))
                indices = np.flatnonzero(matching)
            first, last = int(indices[0]), int(indices[-1])
            if last - first + 1 == len(indices):
                indices = slice(first, last + 1)
                sub_obs, sub_mask = observations[indices], allowed[indices]
                count = last - first + 1
            else:
                # The shared gather workspace cannot be overwritten while
                # an earlier device still reads it. Each queued route owns
                # its gathered rows until its readback completes.
                if output_buffers is None:
                    sub_obs, sub_mask = observations[indices], allowed[indices]
                else:
                    sub_obs, sub_mask = output_buffers.gather_inputs(
                        observations, allowed, indices, route=identity,
                    )
                count = len(indices)
            deferred[identity] = (
                indices, count, model.enqueue(sub_obs, sub_mask, capture_behavior, queue_readback=True),
            )
            del sub_obs, sub_mask

    for identity, (model, model_slots) in groups.items():
        queued = deferred.pop(identity, None)
        if queued is not None:
            indices, count, pending = queued
        elif len(groups) == 1:
            # All rows use the same loaded checkpoint. Keep their actual
            # source order and borrow the entire contiguous observation
            # matrix rather than constructing per-slot gathered copies.
            indices = slice(None)
            count = rows
            sub_obs, sub_mask = observations, allowed
        else:
            indices = route_indices.get(identity)
            if indices is None:
                matching = (slots == model_slots[0] if len(model_slots) == 1
                            else np.isin(slots, model_slots))
                indices = np.flatnonzero(matching)
            count = len(indices)
            # Contiguous model rows borrow their existing memory even when
            # they arrive through several distinct routing slots.
            first, last = int(indices[0]), int(indices[-1])
            if last - first + 1 == count:
                indices = slice(first, last + 1)
                sub_obs, sub_mask = observations[indices], allowed[indices]
            elif output_buffers is not None:
                sub_obs, sub_mask = output_buffers.gather_inputs(observations, allowed, indices)
            else:
                sub_obs, sub_mask = observations[indices], allowed[indices]
        # Only fixed evaluation requests full latency coverage. Ordinary
        # gameplay and training do not time every individual model call.
        started = perf_counter_ns() if forward_timings is not None else None
        if queued is not None:
            prediction = model.finish(
                pending, capture_behavior,
                behavior_output=behavior if capture_behavior else None,
                behavior_indices=indices,
            )
            del pending
        elif isinstance(model, MlagentsPolicy):
            prediction = model.predict(
                sub_obs,
                sub_mask,
                capture_behavior,
                behavior_output=behavior if capture_behavior else None,
                behavior_indices=indices,
            )
        else:
            prediction = model.predict(sub_obs, sub_mask)
        if started is not None:
            elapsed = perf_counter_ns() - started
            # The backend returns CPU action arrays. Timing includes model
            # execution, sampling and readback, not merely GPU submission.
            # Shared checkpoint routes each observe the same call, never
            # sum these per-slot counts to infer total backend work.
            for slot in model_slots:
                timing = forward_timings.setdefault(str(slot), {
                    "calls": 0, "total_nanoseconds": 0, "max_nanoseconds": 0,
                })
                timing["calls"] += 1
                timing["total_nanoseconds"] += elapsed
                timing["max_nanoseconds"] = max(timing["max_nanoseconds"], elapsed)
        if measurements is not None and model._gpu_execution:
            # Count completed genuine forwards, not allocated devices or
            # loaded-but-never-used policy slots. Shared-model batches count
            # exactly once, regardless of how many slots routed to them.
            measurements["gpu_forward_calls"] += 1
            measurements["gpu_forward_rows"] += count
        if not isinstance(prediction, (tuple, list)) or len(prediction) not in (2, 3):
            raise ValueError("policy backend must return two actions and optional behavior statistics")
        sampled = capture_behavior and isinstance(model, MlagentsPolicy)
        direct_behavior = sampled and len(prediction) == 2
        if (len(prediction) == 3) != (sampled and not direct_behavior):
            raise ValueError("captured ML-Agents slots require genuine behavior statistics; action-only slots must not return them")
        if direct_behavior and behavior is None:
            raise ValueError("captured ML-Agents actions have no behavior output buffer")
        out_cont, out_disc = prediction[:2]
        if sampled and not direct_behavior:
            stats = prediction[2]
            if stats.shape != (count, CONTINUOUS * 2 + DISCRETE) or not np.isfinite(stats).all():
                raise ValueError("invalid sampled action or behavior log probabilities")
            if behavior is None:
                # The protocol emits one all-row frame. Non-sampled
                # TorchScript/ONNX opponents must retain zeroed statistics.
                if output_buffers is None:
                    shape = (rows, CONTINUOUS * 2 + DISCRETE)
                    behavior = (
                        np.empty(shape, dtype="<f4") if fully_sampled
                        else np.zeros(shape, dtype="<f4")
                    )
                else:
                    behavior = output_buffers.behavior_rows(
                        rows, zero_nonlearner=not fully_sampled
                    )
            behavior[indices] = stats
        expected_cont = (count, CONTINUOUS)
        expected_disc = (count, DISCRETE)
        if out_cont.shape != expected_cont or out_disc.shape != expected_disc:
            raise ValueError("incompatible native policy output shape")
        if not np.all(np.isfinite(out_cont)):
            raise ValueError("nonfinite continuous actions")
        if out_disc.dtype.kind not in ("i", "u"):
            raise ValueError("discrete branches must be integer tensors")
        if np.any(out_disc < 0) or np.any(out_disc > 255):
            raise ValueError("discrete output cannot be represented as u8")
        continuous[indices] = np.asarray(out_cont, dtype="<f4")
        discrete[indices] = np.asarray(out_disc, dtype=np.uint8)
        # The backend has completed readback. Do not retain the previous
        # gathered views while the next model grows the shared workspace.
        if queued is None:
            del sub_obs, sub_mask
    if np.any(discrete[:, :5] > 1) or np.any(discrete[:, 5] > 4):
        raise ValueError("out-of-range discrete branch")
    if rows <= 3:
        # Avoid reduction dispatch and temporary matrices in tiny 1v1
        # decisions. Larger native battles validate all fire slots in one
        # vectorized pass rather than five Python-to-NumPy calls.
        for slot in range(5):
            if np.any((discrete[:, slot] == 1) & ~fire[:, slot]):
                raise ValueError("model selected masked weapon firing")
    elif np.any((discrete[:, :5] == 1) & ~fire):
        raise ValueError("model selected masked weapon firing")
    if rows <= 3:
        # The 1v1/2v2 path does not need an indexed temporary or a NumPy
        # reduction merely to check two or three special-action masks.
        if any(not special[index, int(discrete[index, 5])]
               for index in range(rows)):
            raise ValueError("model selected unavailable special action")
    else:
        row_indices = (output_buffers.indices(rows) if output_buffers is not None
                       else np.arange(rows))
        if np.any(~special[row_indices, discrete[:, 5]]):
            raise ValueError("model selected unavailable special action")
    return continuous, discrete, behavior

def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--manifest", required=True, type=Path)
    args = parser.parse_args()
    signature, policy_map, manifest_digest = checked_manifest(args.manifest)
    share_device_input_staging(policy_map)
    resident_models = {
        model._verified_identity: model for model in policy_map.values()
    }
    measurements = {
        "batches": 0, "agent_rows": 0,
        "slot_forwards_without_sharing": 0, "actual_model_forwards": 0,
        "model_updates": 0,
        "gpu_forward_calls": 0, "gpu_forward_rows": 0,
        "action_only_batches": 0, "action_only_rows": 0,
        "behavior_bytes_avoided": 0,
        "direct_buffer_output_frames": 0,
        "direct_buffer_output_bytes": 0,
        "input_buffer_growths": 0,
        "input_buffer_capacity_bytes": 0,
    }
    output_buffers = InferenceOutputBuffers()
    forward_timings = {} if os.environ.get("BEES_NATIVE_EVALUATION_SEED") is not None else None
    gpu_pci_address = None
    gpu_pci_backend = None
    gpu_cuda_uuid = None

    def report_model_residency(*, final=False):
        nonlocal gpu_pci_address, gpu_pci_backend, gpu_cuda_uuid
        if measurements["gpu_forward_calls"] and (
                gpu_pci_address is None and gpu_cuda_uuid is None):
            # Only completed model work may establish device identity.
            # Both HIP and CUDA map the worker's remapped cuda:0 to a real
            # physical PCI device; UUID is a CUDA fallback when unavailable.
            gpu_pci_address = rocm_visible_gpu_pci()
            if gpu_pci_address is not None:
                gpu_pci_backend = "hip"
            else:
                gpu_pci_address = cuda_visible_gpu_pci()
                if gpu_pci_address is not None:
                    gpu_pci_backend = "cuda"
                else:
                    gpu_cuda_uuid = cuda_visible_gpu_uuid()
        # JSON on stderr is deliberately outside the binary model protocol.
        # At fixed low frequency it reports actual model calls, avoided
        # passes and retained weights without timing the Python hot loop.
        print(json.dumps({
            "kind": "native_policy_inference_efficiency",
            "final": final,
            "manifest_sha256": manifest_digest.hex(),
            **({"forward_latency_by_slot": forward_timings}
               if final and forward_timings is not None else {}),
            **measurements,
            **({"gpu_pci_address": gpu_pci_address} if gpu_pci_address else {}),
            **({"gpu_pci_backend": gpu_pci_backend} if gpu_pci_backend else {}),
            **({"gpu_cuda_uuid": gpu_cuda_uuid} if gpu_cuda_uuid else {}),
            "model_forwards_saved":
                measurements["slot_forwards_without_sharing"] -
                measurements["actual_model_forwards"],
            "model_slots": len(policy_map),
            "distinct_loaded_models": len(resident_models),
            # These are directly counted resident-actor device staging
            # operations, not inferred GPU utilization or aggregate SPS.
            # Shared slots point to ONE resident model and count once.
            "accelerator_input_staging_by_device": [
                {
                    "model_slots": [str(slot) for slot, loaded in policy_map.items()
                                    if isinstance(loaded, (TorchScriptPolicy, MlagentsPolicy))
                                    and loaded.input_staging is staging],
                    "device": str(staging.device),
                    "capacity_rows": staging.capacity,
                    "logical_capacity_bytes":
                        staging.capacity * (OBS_FLOATS + MASK_WIDTH) * 4,
                    "device_buffer_growths": staging.allocations,
                    "device_input_reused_forwards": staging.reused_forwards,
                    "device_rows_staged": staging.staged_rows,
                    "host_staging_timing_sample_period_calls": 256,
                    "host_staging_timing_samples": staging.staging_timing_samples,
                    "sampled_host_staging_submit_nanoseconds":
                        staging.staging_sampled_host_nanoseconds,
                    "max_sampled_host_staging_submit_nanoseconds":
                        staging.staging_max_host_nanoseconds,
                }
                for staging in dict.fromkeys(
                    model.input_staging for model in resident_models.values()
                    if isinstance(model, (TorchScriptPolicy, MlagentsPolicy))
                    and model.device.type != "cpu"
                )
            ],
            # Actual loaded actor device / ONNX providers, distinct from
            # the operator's requested GPU visibility allocation.
            "model_execution": {
                str(slot): (
                    {"device": str(model.device)}
                    if isinstance(model, (TorchScriptPolicy, MlagentsPolicy))
                    else {"providers": model.session.get_providers(),
                          "provider_options": model.session.get_provider_options()}
                )
                for slot, model in policy_map.items()
            },
            "action_buffer_capacity_rows": output_buffers.capacity,
            "action_buffer_growths": output_buffers.action_growths,
            "behavior_buffer_allocations": output_buffers.behavior_allocations,
        }, sort_keys=True), file=sys.stderr, flush=True)

    report_model_residency()
    reported_first_gpu_forward = False
    # A holdout benchmark can pin the action-sampling RNG without changing
    # ordinary gameplay/training or the versioned inference wire protocol.
    # Seed after loading model weights: constructor initialization may
    # consume random numbers even though its parameters are overwritten.
    policy_seed = os.environ.get("BEES_NATIVE_EVALUATION_SEED")
    if policy_seed is not None:
        if (not policy_seed.isascii() or not policy_seed.isdecimal() or
                len(policy_seed) > 19):
            raise ValueError("evaluation sampling seed must be an unsigned int63")
        value = int(policy_seed)
        if value >= (1 << 63):
            raise ValueError("evaluation sampling seed exceeds int63")
        import random
        random.seed(value)
        np.random.seed(value % (1 << 32))
        if any(isinstance(model, (TorchScriptPolicy, MlagentsPolicy))
               for model in policy_map.values()):
            import torch
            torch.manual_seed(value)
    reader = sys.stdin.buffer
    writer = sys.stdout.buffer
    writer.write(READY.pack(b"BHOK", VERSION, 26, len(signature)))
    writer.write(signature)
    writer.write(manifest_digest)
    writer.flush()
    observation_storage = ObservationFrameStorage(any(
        isinstance(model, MlagentsPolicy) and model.device.type == "cuda"
        for model in policy_map.values()
    ))
    metadata_storage = bytearray()
    finite_scratch = np.empty((0, OBS_FLOATS), dtype=np.bool_)
    while True:
        data = read_exact(reader, HEADER.size)
        if data is None:
            break
        magic, version, request_id, rows = HEADER.unpack(data)
        if version != VERSION:
            raise ValueError("invalid policy worker protocol version")
        if magic == b"BMOD":
            # A model-update control frame is processed strictly between
            # inference batches. New models are loaded and SHA-verified
            # before replacing the active slot map; a rejected update
            # leaves every previously loaded model available.
            if not 32 < rows <= MAX_MANIFEST_PATH_BYTES + 32:
                raise ValueError("invalid model-update manifest payload size")
            payload = read_exact(reader, rows)
            if payload is None:
                raise EOFError("incomplete model-update manifest payload")
            expected_digest = bytes(payload[:32])
            new_map = None
            try:
                manifest_path = Path(bytes(payload[32:]).decode("utf-8"))
                if not manifest_path.is_absolute():
                    raise ValueError("model-update manifest must be absolute")
                new_signature, new_map, new_digest = checked_manifest(
                    manifest_path, expected_digest, resident_models
                )
                if new_signature != signature:
                    raise ValueError("model-update policy ABI signature mismatch")
                if new_map.keys() != policy_map.keys():
                    raise ValueError("model-update changes active policy slots")
                # Reuse the prior device allocations only AFTER the new
                # manifest and every candidate weight has been verified.
                share_device_input_staging(new_map, policy_map.values())
            except Exception as error:
                # Backend libraries raise different Exception subclasses.
                # A failed candidate must not replace or poison the active
                # policy, nor leave a successfully loaded candidate resident.
                new_map = None
                print(f"Native policy reload rejected: {error}",
                      file=sys.stderr, flush=True)
                writer.write(HEADER.pack(b"MNOK", VERSION, request_id, 0))
                writer.flush()
                continue
            old_map = policy_map
            policy_map = new_map
            observation_storage.set_pinning(any(
                isinstance(model, MlagentsPolicy) and model.device.type == "cuda"
                for model in policy_map.values()
            ))
            # Replace, never accumulate: obsolete opponents and old learner
            # weights must be released after a successful model transition.
            resident_models = {
                model._verified_identity: model for model in policy_map.values()
            }
            manifest_digest = new_digest
            measurements["model_updates"] += 1
            new_map = None
            del old_map
            report_model_residency()
            writer.write(HEADER.pack(b"MACK", VERSION, request_id, len(policy_map)))
            writer.write(manifest_digest)
            writer.flush()
            continue
        if magic == b"BRNG":
            if rows != 0:
                raise ValueError("invalid policy sampler checkpoint request")
            snapshot = checkpoint_sampler_state()
            writer.write(HEADER.pack(b"BRNS", VERSION, request_id, len(snapshot)))
            writer.write(snapshot)
            writer.flush()
            continue
        if magic == b"BWNG":
            if not 0 < rows <= MAX_SAMPLER_CHECKPOINT_BYTES:
                raise ValueError("invalid policy sampler restore size")
            snapshot = read_exact(reader, rows)
            if snapshot is None:
                raise EOFError("missing policy sampler restore payload")
            restore_sampler_state(snapshot)
            writer.write(HEADER.pack(b"BRNA", VERSION, request_id, 0))
            writer.flush()
            continue
        if magic not in (b"BINF", b"BPLY"):
            raise ValueError("invalid inference request header")
        capture_behavior = magic == b"BINF"
        if not 0 < rows <= MAX_BATCH_ROWS:
            raise ValueError("invalid model batch size")
        prior_capacity = len(metadata_storage) + observation_storage.capacity
        metadata_storage, meta = read_reused(
            reader, metadata_storage, rows * ROW_META_BYTES,
            limit=MAX_BATCH_ROWS * ROW_META_BYTES, spare=1 << 20,
        )
        payload = observation_storage.read(
            reader, rows * OBS_FLOATS * 4, limit=MAX_BATCH_ROWS * OBS_FLOATS * 4,
        )
        measurements["pinned_observation_capacity_bytes"] = (
            0 if observation_storage.pinned is None else observation_storage.pinned.numel()
        )
        measurements["observation_pinning_failures"] = observation_storage.pin_failures
        capacity = len(metadata_storage) + observation_storage.capacity
        if capacity > prior_capacity:
            measurements["input_buffer_growths"] += 1
            measurements["input_buffer_capacity_bytes"] = capacity
        slots, fire, special, allowed = decode_row_metadata(
            meta, rows, output_buffers
        )
        observation = np.frombuffer(payload, dtype="<f4").reshape(
            (rows, OBS_FLOATS)
        )
        finite_scratch = validate_finite_observations(observation, finite_scratch)
        continuous, discrete, behavior = collect_predictions(
            policy_map, slots, observation, fire, special, allowed, measurements,
            output_buffers, capture_behavior, forward_timings,
        )
        if ((measurements["gpu_forward_rows"] > 0 and not reported_first_gpu_forward)
                or measurements["batches"] % 2048 == 0):
            # Rust owns child teardown and may terminate this resident
            # process before EOF. Emit evidence at the first successful
            # accelerator action even for very short native episodes.
            report_model_residency()
            if measurements["gpu_forward_rows"] > 0:
                reported_first_gpu_forward = True
        writer.write(HEADER.pack(b"BTRN" if behavior is not None else b"BOUT", VERSION, request_id, rows))
        # The reusable action/behavior arrays are C-contiguous, little
        # endian and remain immutable until this frame is flushed. Write
        # their buffer protocol views directly; NumPy .tobytes() made an
        # additional full-sized allocation for every forward, including
        # the much larger MA-POCA behavior capture.
        writer.write(memoryview(continuous).cast("B"))
        writer.write(memoryview(discrete).cast("B"))
        if behavior is not None:
            writer.write(memoryview(behavior).cast("B"))
        writer.flush()
        # Count successfully flushed protocol payload bytes, rather
        # than assuming every forward saves a fixed-size CPU copy.
        measurements["direct_buffer_output_frames"] += 1
        measurements["direct_buffer_output_bytes"] += (
            continuous.nbytes + discrete.nbytes +
            (behavior.nbytes if behavior is not None else 0)
        )
        # Release NumPy/memoryview references before expanding the next
        # batch's storage; smaller/equal batches reuse the same allocation.
        del observation, payload, meta, slots, fire, special, allowed
    report_model_residency(final=True)


if __name__ == "__main__":
    try:
        main()
    except (OSError, EOFError, ValueError, RuntimeError) as error:
        print(f"Native policy worker failed: {error}", file=sys.stderr, flush=True)
        sys.exit(1)
