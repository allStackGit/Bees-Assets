"""Shared POCA runtime state and tensor helpers for native and legacy callers."""

import threading
import time

from bees_learner_stall_diagnostics import learner_stage

POCA_ENCODER_CHUNK_ROWS = 2048
_POCA_TIMING_STATE = threading.local()
_POCA_GROUP_BATCH_STATE = threading.local()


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
