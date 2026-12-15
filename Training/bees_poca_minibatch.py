"""Native POCA minibatch selection, tensor ownership and device transfer."""

import sys
import time

from bees_poca_group_cache import (
    _PocaPreparedGroupObs, _PocaPreparedGroupPosition,
    _poca_group_obs_uses_dedup, _select_poca_ragged_group_obs,
)
from bees_poca_runtime_state import _POCA_TIMING_STATE, _poca_record_timing

def _poca_tensor_cache_nbytes(value) -> int:
    """Count unique torch tensor storage represented by a nested cache structure."""

    import torch
    seen = set()

    def visit(item):
        if isinstance(item, torch.Tensor):
            identity = id(item)
            if identity in seen:
                return 0
            seen.add(identity)
            return int(item.numel()) * int(item.element_size())
        if isinstance(item, dict):
            return sum(visit(child) for child in item.values())
        if isinstance(item, (list, tuple)):
            return sum(visit(child) for child in item)
        return 0

    return int(visit(value))


def _poca_move_cache_tensors(value, device):
    """Move tensors once per identity, preserving shared cache entries."""

    import torch
    moved = {}

    def visit(item):
        if isinstance(item, torch.Tensor):
            identity = id(item)
            if identity not in moved:
                moved[identity] = item.to(device=device)
            return moved[identity]
        if isinstance(item, dict):
            return {key: visit(child) for key, child in item.items()}
        if isinstance(item, list):
            return [visit(child) for child in item]
        if isinstance(item, tuple):
            return tuple(visit(child) for child in item)
        return item

    try:
        return visit(value)
    finally:
        # The recursive visitor closes over itself. Do not let its cycle
        # retain device tensors until Python's next cyclic collection.
        moved.clear()


def _select_poca_update_tensor_cache(
    cache,
    indices,
    *,
    device_override=None,
    non_blocking: bool = False,
    pin_cpu_output: bool = False,
    pinned_staging=None,
    groupmate_obs_override=None,
    current_obs_override=None,
):
    """Gather one shuffled PPO minibatch from the materialized cache."""

    import numpy as np
    from bees_native_policy_contract import default_device
    import torch
    if cache.get("native_buffer", False):
        from bees_native_poca_optimizer import NativePocaAction as AgentAction
    else:
        from mlagents.trainers.torch_entities.agent_action import AgentAction

    indices = np.asarray(indices, dtype=np.int64)
    device = default_device() if device_override is None else device_override
    cache_storage = str(cache.get("storage", "cpu"))
    index_device = (
        device if cache_storage == "cuda"
        else torch.device("cpu")
    )
    index_tensor = torch.as_tensor(
        indices,
        dtype=torch.long,
        device=index_device,
    )
    device_indices = {index_tensor.device: index_tensor}

    def take(tensor):
        local_index = device_indices.get(tensor.device)
        if local_index is None:
            local_index = index_tensor.to(device=tensor.device)
            device_indices[tensor.device] = local_index
        pin_output = (
            tensor.device.type == "cpu"
            and (pin_cpu_output or (non_blocking and device.type == "cuda"))
        )
        if pin_output:
            # Gather directly into the pinned transfer buffer. The prior
            # index_select(...).pin_memory() path first copied the same
            # minibatch into pageable memory, then copied it again to pin it.
            shape = (len(indices), *tensor.shape[1:])
            selected = (
                pinned_staging.allocate(shape, tensor.dtype)
                if pinned_staging is not None else torch.empty(
                    shape, dtype=tensor.dtype, device="cpu", pin_memory=True,
                )
            )
            torch.index_select(tensor, 0, local_index, out=selected)
            if selected.device == device:
                return selected
            return selected.to(device=device, non_blocking=non_blocking)
        selected = tensor.index_select(0, local_index)
        if selected.device == device:
            return selected
        if (
            non_blocking
            and selected.device.type == "cpu"
            and device.type == "cuda"
            and not selected.is_pinned()
        ):
            selected = selected.pin_memory()
        return selected.to(device=device, non_blocking=non_blocking)

    selected_groupmate_counts = cache["groupmate_counts"][indices]
    max_groupmates = (
        int(selected_groupmate_counts.max())
        if selected_groupmate_counts.size
        else 0
    )
    selected_faction = cache["faction_values"][indices]
    bee_weight = np.clip(
        (selected_faction.astype(np.float32, copy=False) + 1.0) * 0.5,
        0.0,
        1.0,
    )
    faction_rows = {
        "bee": np.flatnonzero(bee_weight >= 1.0).astype(
            np.int64,
            copy=False,
        ),
        "human": np.flatnonzero(bee_weight <= 0.0).astype(
            np.int64,
            copy=False,
        ),
        "mixed": np.flatnonzero(
            (bee_weight > 0.0) & (bee_weight < 1.0)
        ).astype(np.int64, copy=False),
    }

    current_obs = (
        current_obs_override
        if current_obs_override is not None
        else [take(tensor) for tensor in cache["current_obs"]]
    )
    groupmate_obs = (
        groupmate_obs_override
        if groupmate_obs_override is not None
        else _select_poca_ragged_group_obs(
            cache["groupmate_obs"],
            indices,
            selected_groupmate_counts,
            device,
            non_blocking=non_blocking,
            pinned_staging=pinned_staging,
            factorized=bool(
                cache.get("factorized_group_obs", False)
            ),
        )
    )
    continuous_actions = take(cache["continuous_actions"])
    discrete_actions = take(cache["discrete_actions"])
    actions = AgentAction(
        continuous_actions,
        [
            discrete_actions[..., index]
            for index in range(discrete_actions.shape[-1])
        ],
    )

    group_actions = []
    group_count = min(
        max_groupmates,
        max(
            len(cache["group_continuous"]),
            len(cache["group_discrete"]),
        ),
    )
    for position in range(group_count):
        continuous = (
            take(cache["group_continuous"][position])
            if position < len(cache["group_continuous"])
            else None
        )
        discrete = (
            take(cache["group_discrete"][position])
            if position < len(cache["group_discrete"])
            else None
        )
        group_actions.append(
            AgentAction(
                continuous,
                None
                if discrete is None
                else [
                    discrete[..., index]
                    for index in range(discrete.shape[-1])
                ],
            )
        )

    return {
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "actions": actions,
        "groupmate_actions": group_actions,
        "action_masks": take(cache["action_masks"]),
        "loss_masks": take(cache["loss_masks"]),
        "advantages": take(cache["advantages"]),
        "old_log_probs": take(cache["old_log_probs"]),
        "returns": {
            name: take(tensor)
            for name, tensor in cache["returns"].items()
        },
        "old_values": {
            name: take(tensor)
            for name, tensor in cache["old_values"].items()
        },
        "old_baselines": {
            name: take(tensor)
            for name, tensor in cache["old_baselines"].items()
        },
        "movement_activity": (
            None
            if cache["movement_activity"] is None
            else take(cache["movement_activity"])
        ),
        "discrete_actions": discrete_actions,
        "groupmate_counts": selected_groupmate_counts,
        "faction_rows": faction_rows,
        "slot_limits": cache["slot_limits"],
    }


def _poca_transform_selected_minibatch(value, tensor_transform):
    """Apply one tensor transform while preserving AgentAction/container shape."""

    import torch
    from bees_native_poca_optimizer import NativePocaAction

    if isinstance(value, torch.Tensor):
        return tensor_transform(value)
    if isinstance(value, _PocaPreparedGroupObs):
        fields = []
        for field in value.fields:
            positions = []
            for position in field:
                if position is None:
                    positions.append(None)
                else:
                    positions.append(
                        _PocaPreparedGroupPosition(
                            position.valid_rows,
                            tensor_transform(position.values),
                        )
                    )
            fields.append(tuple(positions))
        return _PocaPreparedGroupObs(fields, value.batch_size)
    # Legacy actions can only exist after their module has been imported.
    # Native minibatches must work with the standalone learner dependencies.
    legacy_actions = sys.modules.get("mlagents.trainers.torch_entities.agent_action")
    legacy_action_type = getattr(legacy_actions, "AgentAction", ())
    if isinstance(value, NativePocaAction) or isinstance(value, legacy_action_type):
        continuous = (
            None
            if value.continuous_tensor is None
            else tensor_transform(value.continuous_tensor)
        )
        discrete = (
            None
            if value.discrete_list is None
            else [tensor_transform(item) for item in value.discrete_list]
        )
        return type(value)(continuous, discrete)
    if isinstance(value, dict):
        return {
            key: _poca_transform_selected_minibatch(child, tensor_transform)
            for key, child in value.items()
        }
    if isinstance(value, list):
        return [
            _poca_transform_selected_minibatch(child, tensor_transform)
            for child in value
        ]
    if isinstance(value, tuple):
        return tuple(
            _poca_transform_selected_minibatch(child, tensor_transform)
            for child in value
        )
    return value


def _poca_pin_selected_minibatch(cached):
    import torch

    def pin(tensor):
        if tensor.device.type == "cpu" and not tensor.is_pinned():
            return tensor.pin_memory()
        return tensor

    if isinstance(cached, dict) and _poca_group_obs_uses_dedup(
        cached.get("prepared_groupmate_obs"),
        cached.get("observation_dedup"),
    ):
        # The unique observations own the values. Leave prepared rows deferred
        # or unpinned when only their validity information is needed.
        selected = {
            key: value
            for key, value in cached.items()
            if key != "prepared_groupmate_obs"
        }
        selected = _poca_transform_selected_minibatch(selected, pin)
        selected["prepared_groupmate_obs"] = cached["prepared_groupmate_obs"]
        return selected
    return _poca_transform_selected_minibatch(cached, pin)


def _poca_move_selected_minibatch(cached, device):
    def move(tensor):
        if tensor.device == device:
            return tensor
        return tensor.to(device=device, non_blocking=True)

    return _poca_transform_selected_minibatch(cached, move)


class _PocaPinnedStaging:
    """Reuse pinned gather storage after its previous device copy finishes."""

    def __init__(self):
        self.buffers = []
        self.position = 0
        self.copied = None

    def begin(self):
        if self.copied is not None:
            self.copied.synchronize()
        self.position = 0

    def allocate(self, shape, dtype):
        import torch

        index = self.position
        self.position += 1
        if index == len(self.buffers):
            self.buffers.append(None)
        buffer = self.buffers[index]
        if buffer is None or buffer.shape != shape or buffer.dtype != dtype:
            buffer = torch.empty(shape, dtype=dtype, device="cpu", pin_memory=True)
            self.buffers[index] = buffer
        return buffer


class _PocaMinibatchPrefetcher:
    """Prepare the next cached minibatch on a worker thread and CUDA copy stream."""

    def __init__(self, cache, *, requested=False):
        from concurrent.futures import ThreadPoolExecutor
        from bees_native_policy_contract import default_device
        import torch

        self.cache = cache
        self.device = default_device()
        self.timing_enabled = (
            getattr(_POCA_TIMING_STATE, "cuda_events", None) is not None
        )
        self.enabled = bool(
            requested
            and self.device.type == "cuda"
            and torch.cuda.is_available()
        )
        self.executor = ThreadPoolExecutor(
            max_workers=1,
            thread_name_prefix="bees-poca-prefetch",
        ) if self.enabled else None
        self.stream = torch.cuda.Stream(device=self.device) if self.enabled else None
        self.staging = [_PocaPinnedStaging() for _ in range(2)] if self.enabled else []
        self.next_slot = 0
        if self.stream is not None:
            # Cache promotion may still be queued on the learner stream.
            self.stream.wait_stream(torch.cuda.current_stream(self.device))

    def submit(self, indices):
        if not self.enabled:
            return None
        import numpy as np

        copied = np.asarray(indices, dtype=np.int64).copy()
        slot = self.staging[self.next_slot]
        self.next_slot = (self.next_slot + 1) % len(self.staging)
        return self.executor.submit(self._prepare, copied, slot)

    def _prepare(self, indices, slot):
        import torch

        with torch.cuda.stream(self.stream):
            slot.begin()
            start = torch.cuda.Event(enable_timing=True) if self.timing_enabled else None
            end = torch.cuda.Event(enable_timing=self.timing_enabled)
            if start is not None:
                start.record()
            try:
                selected = _select_poca_update_tensor_cache(
                    self.cache,
                    indices,
                    device_override=self.device,
                    non_blocking=True,
                    pinned_staging=slot,
                )
            finally:
                # Even a failed gather may have queued earlier copies.
                end.record()
                slot.copied = end
        # PyTorch's pinned-memory allocator tracks asynchronous copies. The
        # consumer stream waits on this event before using the selected tensors.
        return selected, ("prefetch", start, end)

    def consume(self, future):
        if future is None:
            return None
        import torch

        wait_started = time.perf_counter()
        selected, marker = future.result()
        _poca_record_timing(
            "prefetch_cpu_wait",
            time.perf_counter() - wait_started,
        )
        events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
        if events is not None and marker[1] is not None:
            events.append(marker)
        stream = torch.cuda.current_stream(self.device)
        stream.wait_event(marker[2])

        def record_consumer(tensor):
            if tensor.device.type == "cuda":
                # The allocator owns these tensors on the copy stream.
                # Keep their storage live until learner-stream work finishes.
                tensor.record_stream(stream)
            return tensor

        return _poca_transform_selected_minibatch(selected, record_consumer)

    def close(self):
        if self.executor is not None:
            self.executor.shutdown(wait=True)
            self.executor = None
        for slot in self.staging:
            slot.begin()
        self.staging.clear()
