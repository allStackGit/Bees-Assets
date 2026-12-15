"""Shared POCA runtime state and tensor helpers for native and legacy callers."""

import os
import sys
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass

from bees_learner_stall_diagnostics import learner_stage


@dataclass(frozen=True)
class PocaLearnerOptimizationOptions:
    """Opt-in learner execution experiments; all preserve the logical PPO minibatch."""

    sync_cleanup: bool = False
    stream_shards: int = 1
    minibatch_prefetch: bool = False
    critic_baseline_overlap: bool = False
    cuda_graphs: bool = False
    profile_once: bool = False
    detailed_diagnostics: bool = False

    @property
    def diagnostics_enabled(self) -> bool:
        return self.detailed_diagnostics or self.profile_once

    @property
    def effective_sync_cleanup(self) -> bool:
        return bool(
            self.sync_cleanup
            or self.stream_shards > 1
            or self.critic_baseline_overlap
            or self.cuda_graphs
        )


_POCA_OPTIMIZATIONS = PocaLearnerOptimizationOptions()


def configure_poca_learner_optimizations(
    *,
    sync_cleanup: bool = False,
    stream_shards: int = 1,
    minibatch_prefetch: bool = False,
    critic_baseline_overlap: bool = False,
    cuda_graphs: bool = False,
    profile_once: bool = False,
    detailed_diagnostics: bool = False,
) -> PocaLearnerOptimizationOptions:
    """Configure experimental execution optimizations before trainer construction."""

    global _POCA_OPTIMIZATIONS
    shards = int(stream_shards)
    if shards not in (1, 2, 4):
        raise ValueError("POCA stream_shards must be one of 1, 2, or 4.")
    _POCA_OPTIMIZATIONS = PocaLearnerOptimizationOptions(
        sync_cleanup=bool(sync_cleanup),
        stream_shards=shards,
        minibatch_prefetch=bool(minibatch_prefetch),
        critic_baseline_overlap=bool(critic_baseline_overlap),
        cuda_graphs=bool(cuda_graphs),
        profile_once=bool(profile_once),
        detailed_diagnostics=bool(detailed_diagnostics),
    )
    return _POCA_OPTIMIZATIONS


def poca_learner_optimization_options() -> PocaLearnerOptimizationOptions:
    return _POCA_OPTIMIZATIONS


POCA_ENCODER_CHUNK_ROWS = 2048
_POCA_TIMING_STATE = threading.local()
_POCA_GROUP_BATCH_STATE = threading.local()
_POCA_ASYNC_UPDATE_STATE = threading.local()


@contextmanager
def native_poca_update_buffer(buffer):
    """Bind the frozen rollout to this learner thread for one update."""
    previous = getattr(_POCA_ASYNC_UPDATE_STATE, "buffer", None)
    _POCA_ASYNC_UPDATE_STATE.buffer = buffer
    try:
        yield
    finally:
        _POCA_ASYNC_UPDATE_STATE.buffer = previous


def run_native_poca_async_update(trainer, frozen_buffer):
    """Run an update with the policy device and frozen rollout on this thread."""
    import torch
    from bees_native_policy_contract import default_device

    device = default_device()
    # The device context is thread-local. Setting the global default device
    # here can exit a context owned by the trainer thread on PyTorch 2.1.
    with native_poca_update_buffer(frozen_buffer):
        if getattr(device, "type", None) == "cuda":
            with torch.cuda.device(device), torch.device(device):
                return trainer._update_policy()
        with torch.device(device):
            return trainer._update_policy()


def _poca_record_timing(label, seconds):
    totals = getattr(_POCA_TIMING_STATE, "timing_totals", None)
    counts = getattr(_POCA_TIMING_STATE, "timing_counts", None)
    if totals is None or counts is None:
        return
    value = float(seconds)
    totals[label] = totals.get(label, 0.0) + value
    counts[label] = counts.get(label, 0) + 1
    samples = getattr(_POCA_TIMING_STATE, "timing_samples", None)
    if samples is not None:
        samples.setdefault(label, []).append(value)

def _poca_expand_dedup_encoding(
    unique_encoded,
    mapping,
    valid_rows,
    batch_size: int,
):
    """Fan unique encoded rows back to their exact POCA member positions."""

    import torch

    mapping = mapping.to(
        device=unique_encoded.device,
        dtype=torch.long,
    )
    part = unique_encoded.index_select(0, mapping)
    if valid_rows is None:
        if int(part.shape[0]) != int(batch_size):
            raise RuntimeError(
                "POCA dedup current-observation mapping has unexpected size."
            )
        return part

    if int(part.shape[0]) != int(len(valid_rows)):
        raise RuntimeError(
            "POCA dedup group-observation mapping has unexpected size."
        )
    if int(len(valid_rows)) == int(batch_size):
        return part
    index = torch.as_tensor(
        valid_rows,
        dtype=torch.long,
        device=unique_encoded.device,
    )
    return part.new_zeros(
        (int(batch_size), int(part.shape[1]))
    ).index_copy(
        0,
        index,
        part,
    )


POCA_OBSERVATION_COPY_CHUNK_ROWS = 256


def _poca_cpu_tensor(values, dtype):
    """Materialize one update-buffer field once on CPU for repeated PPO epochs."""

    import numpy as np
    import torch

    with learner_stage("ppo.tensor.numpy_contiguous"):
        array = np.ascontiguousarray(np.asarray(values))
    with learner_stage("ppo.tensor.torch_cpu"):
        return torch.as_tensor(
            array,
            dtype=dtype,
            device=torch.device("cpu"),
        )


def _poca_bounded_observation_tensor(field, observation_shape):
    """Copy fixed-shape ML-Agents observation rows directly to one CPU tensor."""

    import numpy as np
    import torch

    shape = tuple(int(dimension) for dimension in observation_shape)
    rows = len(field)
    numeric_view = getattr(field, "_numeric_array_view", None)
    if callable(numeric_view):
        source = numeric_view()
        if (source is not None and
                source.shape == (rows, *shape) and
                source.dtype == np.float32 and
                source.flags.c_contiguous):
            # A single dense native segment already has the tensor layout the
            # learner needs. The CPU tensor retains the NumPy owner after the
            # update buffer releases its reference.
            return _poca_cpu_tensor(source, torch.float32)

    with learner_stage("ppo.observations.allocate"):
        observations = np.empty((rows, *shape), dtype=np.float32)

    with learner_stage("ppo.observations.copy"):
        copy_rows = getattr(field, "copy_rows_to", None)
        if callable(copy_rows):
            started = time.perf_counter()
            copy_rows(observations)
            seconds = time.perf_counter() - started
            if seconds >= 1.0:
                print(
                    "[Bees PPO observation copy] "
                    f"rows=0:{rows}/{rows} seconds={seconds:.3f}",
                    flush=True,
                )
        else:
            for start in range(0, rows, POCA_OBSERVATION_COPY_CHUNK_ROWS):
                stop = min(rows, start + POCA_OBSERVATION_COPY_CHUNK_ROWS)
                started = time.perf_counter()
                for row_index in range(start, stop):
                    row = field[row_index]
                    # AgentBufferField entries are already ndarrays. In particular,
                    # avoid np.asarray() over the list of multiple array entries.
                    if isinstance(row, np.ndarray):
                        values = row
                    else:
                        values = np.asarray(row, dtype=np.float32)
                    if values.shape != shape:
                        raise ValueError(
                            f"invalid PPO observation shape at row {row_index}: "
                            f"expected {shape}, got {values.shape}"
                        )
                    observations[row_index] = values
                seconds = time.perf_counter() - started
                if seconds >= 1.0:
                    print(
                        "[Bees PPO observation copy] "
                        f"rows={start}:{stop}/{rows} seconds={seconds:.3f}",
                        flush=True,
                    )

    # The contiguous NumPy allocation is retained by the CPU tensor. No
    # additional full-buffer conversion/copy is needed here.
    return _poca_cpu_tensor(observations, torch.float32)


POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES = 2048
_NATIVE_DISTRIBUTED_SHUFFLE_SEED = None


def stage_native_poca_trajectories(trainer, queue_empty, prepare_buffer):
    """Materialize a bounded set of trajectories across producer queues fairly."""
    from collections import deque

    if getattr(trainer, "_bees_poca_staged_trajectories", None) is None:
        trainer._bees_poca_staged_trajectories = deque()
        trainer._bees_poca_staged_experiences = 0
    staged = trainer._bees_poca_staged_trajectories
    experiences = int(trainer._bees_poca_staged_experiences)
    limit = int(trainer.hyperparameters.buffer_size) + POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
    queues = trainer.trajectory_queues
    count = len(queues)
    if not count or experiences + len(staged) >= limit:
        return False

    # Snapshot availability so a producer cannot keep this pass running forever.
    remaining = [int(queue.qsize()) for queue in queues]
    cursor = int(getattr(trainer, "_bees_poca_staging_cursor", 0)) % count
    active = deque(
        index for offset in range(count)
        if remaining[index := (cursor + offset) % count] > 0
    )
    queried = False
    while active and experiences + len(staged) < limit:
        index = active.popleft()
        cursor = (index + 1) % count
        remaining[index] -= 1
        try:
            trajectory = queues[index].get_nowait()
        except queue_empty:
            continue
        if remaining[index] > 0:
            active.append(index)
        queried = True
        buffer = prepare_buffer(trajectory) if trajectory.step_count else None
        staged.append((trajectory, buffer))
        experiences += trajectory.step_count
    trainer._bees_poca_staging_cursor = cursor
    trainer._bees_poca_staged_experiences = experiences
    return queried


def configure_native_distributed_shuffle(seed: int) -> None:
    """Pin one independent global minibatch permutation for every GPU rank.

    Each rank trains different rows. Worker-local preprocessing may consume
    different random numbers during an epoch, so never trust their ambient
    NumPy state to stay aligned for the next global minibatch permutation.
    """
    global _NATIVE_DISTRIBUTED_SHUFFLE_SEED
    if type(seed) is not int or not 0 <= seed < (1 << 32):
        raise ValueError("native distributed MA-POCA shuffle seed must be uint32")
    _NATIVE_DISTRIBUTED_SHUFFLE_SEED = seed


def native_distributed_shuffle_seed():
    return _NATIVE_DISTRIBUTED_SHUFFLE_SEED


POCA_CACHE_MIN_RAM_RESERVE_BYTES = 6 * 1024 * 1024 * 1024


def _poca_cgroup_memory_remaining_bytes():
    """Return the current Linux memory-cgroup headroom when it is readable."""

    if not sys.platform.startswith("linux"):
        return None
    try:
        memberships = []
        with open("/proc/self/cgroup", encoding="ascii") as stream:
            for line in stream:
                hierarchy, controllers, path = line.rstrip("\n").split(":", 2)
                if hierarchy == "0" and not controllers:
                    memberships.append(("v2", path))
                elif "memory" in controllers.split(","):
                    memberships.append(("v1", path))
        if not memberships:
            return None

        headrooms = []
        for controller, membership in memberships:
            root = (
                "/sys/fs/cgroup" if controller == "v2"
                else "/sys/fs/cgroup/memory"
            )
            target = os.path.normpath(
                os.path.join(root, membership.lstrip("/")),
            )
            if os.path.commonpath((root, target)) != root:
                continue
            maximum_name = (
                "memory.max" if controller == "v2"
                else "memory.limit_in_bytes"
            )
            current_name = (
                "memory.current" if controller == "v2"
                else "memory.usage_in_bytes"
            )
            # A leaf can have an unlimited local setting while a parent
            # limits the entire subtree. Apply the tightest visible limit
            # for both cgroup layouts before selecting a full-update cache.
            directories = [target]
            parent = target
            while parent != root:
                parent = os.path.dirname(parent)
                directories.append(parent)
            remaining = None
            for directory in directories:
                try:
                    with open(
                        os.path.join(directory, maximum_name),
                        encoding="ascii",
                    ) as stream:
                        maximum = stream.read().strip()
                    if maximum == "max":
                        continue
                    with open(
                        os.path.join(directory, current_name),
                        encoding="ascii",
                    ) as stream:
                        current = int(stream.read().strip())
                except OSError:
                    continue
                headroom = max(0, int(maximum) - current)
                remaining = (
                    headroom if remaining is None
                    else min(remaining, headroom)
                )
            if remaining is not None:
                headrooms.append(remaining)
        return min(headrooms) if headrooms else None
    except (OSError, ValueError):
        return None

def _poca_available_ram_bytes():
    """Use the tightest host, cgroup, or Hub Job Object memory headroom."""

    available = None
    try:
        import psutil

        available = int(psutil.virtual_memory().available)
    except (ImportError, AttributeError, OSError):
        pass
    cgroup_headroom = _poca_cgroup_memory_remaining_bytes()
    if cgroup_headroom is not None:
        available = (
            cgroup_headroom if available is None
            else min(available, cgroup_headroom)
        )
    job_object_name = os.environ.get("EXPERIMENT_HUB_JOB_OBJECT_NAME")
    if not job_object_name:
        job_id = os.environ.get("EXPERIMENT_HUB_JOB_ID")
        if job_id:
            job_object_name = (
                "Local\\experiment-hub-" + job_id.replace("-", "")
            )
    if job_object_name:
        try:
            import ctypes
            from ctypes import wintypes

            class MemoryUsage(ctypes.Structure):
                _fields_ = [("JobMemory", ctypes.c_ulonglong),
                            ("PeakJobMemoryUsed", ctypes.c_ulonglong)]

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel32.OpenJobObjectW.argtypes = (
                wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR,
            )
            kernel32.OpenJobObjectW.restype = wintypes.HANDLE
            kernel32.QueryInformationJobObject.argtypes = (
                wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p,
                wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
            )
            kernel32.QueryInformationJobObject.restype = wintypes.BOOL
            kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
            kernel32.CloseHandle.restype = wintypes.BOOL
            handle = kernel32.OpenJobObjectW(
                0x0004, False, job_object_name,
            )
            if not handle:
                return 0
            try:
                usage = MemoryUsage()
                if not kernel32.QueryInformationJobObject(
                    handle, 28, ctypes.byref(usage),
                    ctypes.sizeof(usage), None,
                ):
                    return 0
                limit = int(os.environ["EXPERIMENT_HUB_JOB_MEMORY_LIMIT_BYTES"])
                job_headroom = max(0, limit - int(usage.JobMemory))
            finally:
                kernel32.CloseHandle(handle)
            available = (
                job_headroom if available is None
                else min(available, job_headroom)
            )
        except (ImportError, AttributeError, OSError, ValueError, KeyError):
            # A managed child must choose the safe minibatch path if its
            # aggregate Job Object budget cannot be read.
            return 0
    return available


def _poca_groupmate_valid_row_indices(groupmate_counts):
    """Return valid minibatch rows for each raw MA-POCA groupmate position."""

    import numpy as np

    if groupmate_counts is None:
        return None
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    if counts.ndim != 1:
        return None
    max_groupmates = int(counts.max()) if counts.size else 0
    return [
        np.flatnonzero(counts > position).astype(np.int64, copy=False)
        for position in range(max_groupmates)
    ]


def _poca_communication_activity(groupmate_counts):
    """Return 1 where at least one live MA-POCA groupmate can receive communication."""

    import numpy as np

    if groupmate_counts is None:
        return None
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    if counts.ndim != 1:
        return None
    return (counts > 0).astype(np.float32, copy=False)
