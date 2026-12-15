"""Native POCA minibatch selection, tensor ownership and device transfer."""

import math
import sys
import time

from bees_poca_group_cache import (
    _PocaPreparedGroupObs, _PocaPreparedGroupPosition,
    _PocaPackedGroupObs, _PocaPackedGroupPosition, _PocaRaggedGroupObs,
    _poca_group_obs_cache_nbytes,
    _poca_group_obs_uses_dedup, _select_poca_ragged_group_obs,
    _poca_build_observation_dedup_plan, _poca_expand_prepared_group_obs,
    _poca_group_obs_placeholders, _poca_select_group_prepare_source,
    _poca_shared_focal_canonical_rows, _poca_shared_focal_dedup_plan,
    _poca_transfer_prepared_group_obs_compact,
)
from bees_poca_tensor_cache import (
    _poca_current_obs_slot_limits, _poca_build_packed_entity_plan,
)
from bees_poca_runtime_state import (
    _POCA_TIMING_STATE, _poca_record_timing, poca_learner_optimization_options,
    _poca_available_ram_bytes, _poca_rank_ram_headroom_bytes, poca_empty_host_tensor,
    poca_pin_host_tensor,
)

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


def _poca_pack_small_minibatch_tensors(tensors, indices, device, staging, *, non_blocking):
    """Gather small CPU fields into one transfer per dtype.

    Returned tensors are views into the transferred allocation. The caller owns
    their lifetime on the consumer stream just like individually gathered rows.
    """
    import torch

    groups = {}
    seen = set()
    for tensor in tensors:
        if (tensor is None or tensor.device.type != "cpu" or tensor.ndim == 0 or
                tensor.numel() == 0 or tensor[0].numel() > 512 or id(tensor) in seen):
            continue
        seen.add(id(tensor))
        groups.setdefault(tensor.dtype, []).append(tensor)

    selected = {}
    for dtype, fields in groups.items():
        if len(fields) < 2:
            continue
        shapes = [(len(indices), *field.shape[1:]) for field in fields]
        sizes = [len(indices) * field[0].numel() for field in fields]
        total = sum(sizes)
        packed = (
            staging.allocate((total,), dtype) if staging is not None
            else poca_empty_host_tensor((total,), dtype, pin_memory=True)
        )
        offset = 0
        for field, shape, size in zip(fields, shapes, sizes):
            destination = packed[offset:offset + size].view(shape)
            torch.index_select(field, 0, indices, out=destination)
            offset += size
        transferred = packed.to(device=device, non_blocking=non_blocking)
        offset = 0
        for field, shape, size in zip(fields, shapes, sizes):
            selected[id(field)] = transferred[offset:offset + size].view(shape)
            offset += size
    return selected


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
    packed_small = {}

    def take(tensor):
        selected = packed_small.get(id(tensor))
        if selected is not None:
            return selected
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
                if pinned_staging is not None else poca_empty_host_tensor(
                    shape, tensor.dtype, pin_memory=True,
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
            selected = poca_pin_host_tensor(selected)
        return selected.to(device=device, non_blocking=non_blocking)

    selected_groupmate_counts = cache["groupmate_counts"][indices]
    max_groupmates = (
        int(selected_groupmate_counts.max())
        if selected_groupmate_counts.size
        else 0
    )
    if (cache.get("native_buffer", False) and
            device.type == "cuda" and index_tensor.device.type == "cpu"):
        if pinned_staging is None and not non_blocking:
            # Synchronous selections can reuse pinned allocations across all
            # minibatches in this update. Each copy has completed on return.
            pinned_staging = cache.get("_small_pinned_staging")
            if pinned_staging is None:
                pinned_staging = cache["_small_pinned_staging"] = _PocaPinnedStaging()
            pinned_staging.begin()
        group_count = min(
            max_groupmates,
            max(len(cache["group_continuous"]), len(cache["group_discrete"])),
        )
        small_fields = [
            cache["continuous_actions"], cache["discrete_actions"],
            cache["action_masks"], cache["loss_masks"], cache["advantages"],
            cache["old_log_probs"], cache["movement_activity"],
            *cache["returns"].values(), *cache["old_values"].values(),
            *cache["old_baselines"].values(),
            *cache["group_continuous"][:group_count],
            *cache["group_discrete"][:group_count],
        ]
        packed_small = _poca_pack_small_minibatch_tensors(
            small_fields, index_tensor, device, pinned_staging,
            non_blocking=non_blocking,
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
    """Transform each tensor once while preserving minibatch container shapes."""

    import torch
    from bees_native_poca_optimizer import NativePocaAction

    # Legacy actions can only exist after their module has been imported.
    legacy_actions = sys.modules.get("mlagents.trainers.torch_entities.agent_action")
    legacy_action_type = getattr(legacy_actions, "AgentAction", ())
    transformed = {}

    def visit(item):
        if isinstance(item, torch.Tensor):
            identity = id(item)
            if identity not in transformed:
                transformed[identity] = tensor_transform(item)
            return transformed[identity]
        if isinstance(item, _PocaPreparedGroupObs):
            fields = [
                tuple(
                    None if position is None else _PocaPreparedGroupPosition(
                        position.valid_rows, visit(position.values),
                    )
                    for position in field
                )
                for field in item.fields
            ]
            return _PocaPreparedGroupObs(fields, item.batch_size)
        if isinstance(item, NativePocaAction) or isinstance(item, legacy_action_type):
            continuous = (
                None if item.continuous_tensor is None else visit(item.continuous_tensor)
            )
            discrete = (
                None if item.discrete_list is None else [visit(v) for v in item.discrete_list]
            )
            return type(item)(continuous, discrete)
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
        # Break the recursive closure's cycle and release temporary tensor
        # references immediately, including on failed transfers.
        transformed.clear()
        visit = None


def _poca_pin_selected_minibatch(cached):
    import torch

    def pin(tensor):
        if tensor.device.type == "cpu" and not tensor.is_pinned():
            return poca_pin_host_tensor(tensor)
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
            buffer = poca_empty_host_tensor(shape, dtype, pin_memory=True)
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


POCA_GPU_CACHE_MIN_RESERVE_BYTES = 2 * 1024 * 1024 * 1024


POCA_GPU_CACHE_RESERVE_FRACTION = 0.30


def _poca_release_cached_update_buffer_fields(buffer, cache) -> int:
    """Release copied rows while preserving borrowed native numeric storage."""

    if cache is None:
        return 0

    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(buffer, NativePocaBuffer):
        group_observation_key = lambda index: (
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )
    else:
        from mlagents.trainers.trajectory import GroupObsUtil
        group_observation_key = GroupObsUtil.get_name_at

    group_observations = cache.get("groupmate_obs")
    if isinstance(group_observations, _PocaRaggedGroupObs):
        # The ragged cache borrows these AgentBufferFields directly.
        retained = {
            group_observation_key(index)
            for index in range(len(cache.get("current_obs", ())))
        }
    elif isinstance(group_observations, _PocaPackedGroupObs):
        retained = set()
    else:
        return 0
    retained.update(cache.get("reusable_source_fields", ()))
    canonical_key = getattr(buffer, "canonical_key", None)
    if callable(canonical_key):
        retained = {canonical_key(key) for key in retained}

    # The cache owns the original row count. Keep only ragged group rows and
    # contiguous numeric fields whose CPU tensors borrow their storage.
    experience_count = int(cache["size"])
    if any(
        key not in buffer or len(buffer[key]) != experience_count
        for key in retained
    ):
        return 0

    removable_keys = [key for key in buffer if key not in retained]
    for key in removable_keys:
        del buffer[key]
    return int(cache.get("source_fields_released_early", 0)) + len(removable_keys)


def _poca_cpu_group_prepare_requested(cache) -> bool:
    """Whether the configured CPU minibatch preparer will consume a group source."""

    if cache is None:
        return False
    return bool(
        cache.get("factorized_group_obs", False)
        or (
            poca_learner_optimization_options().effective_sync_cleanup
            and poca_learner_optimization_options().stream_shards == 1
            and not poca_learner_optimization_options().critic_baseline_overlap
            and not poca_learner_optimization_options().minibatch_prefetch
        )
    )


def _promote_poca_update_tensor_cache(cache):
    """Keep the complete PPO tensor cache on GPU when VRAM can safely hold it."""

    from bees_native_policy_contract import default_device
    import torch

    if cache is None:
        return cache, {
            "storage": "off",
            "bytes": 0,
            "copy_seconds": 0.0,
            "group_storage": "off",
            "group_bytes": 0,
            "group_copy_seconds": 0.0,
            "empty_cache_seconds": 0.0,
            "group_empty_cache_seconds": 0.0,
            "free_before": 0,
            "reserve": 0,
        }

    cache_bytes = _poca_tensor_cache_nbytes(cache)
    device = default_device()
    group_cache = cache.get("groupmate_obs")
    group_cache_bytes = _poca_group_obs_cache_nbytes(group_cache)
    result = {
        "storage": "cpu",
        "bytes": int(cache_bytes),
        "copy_seconds": 0.0,
        "group_storage": (
            "cpu" if isinstance(group_cache, _PocaPackedGroupObs) else "off"
        ),
        "group_bytes": int(group_cache_bytes),
        "group_copy_seconds": 0.0,
        "empty_cache_seconds": 0.0,
        "group_empty_cache_seconds": 0.0,
        "free_before": 0,
        "reserve": 0,
    }
    if getattr(device, "type", str(device)) != "cuda" or not torch.cuda.is_available():
        return cache, result

    # PyTorch 2.1.1 mem_get_info() requires an integer or an explicitly
    # indexed CUDA device; ML-Agents default_device() returns torch.device("cuda")
    # with no index. Resolve the current device once and use it consistently.
    device_index = device.index
    if device_index is None:
        device_index = torch.cuda.current_device()
    device_index = int(device_index)
    device = torch.device("cuda", device_index)

    free_bytes, total_bytes = torch.cuda.mem_get_info(device_index)
    reserve_bytes = max(
        POCA_GPU_CACHE_MIN_RESERVE_BYTES,
        int(total_bytes * POCA_GPU_CACHE_RESERVE_FRACTION),
    )
    # Avoid flushing the allocator on every update when the driver already
    # reports enough physical memory. If capacity is short, release unused
    # blocks and ask the driver again. WDDM virtual reservations must never be
    # counted as physical capacity.
    if (not isinstance(group_cache, _PocaRaggedGroupObs) and
            cache_bytes > max(0, int(free_bytes) - reserve_bytes) and
            torch.cuda.memory_reserved(device_index) > torch.cuda.memory_allocated(device_index)):
        cleanup_started = time.perf_counter()
        torch.cuda.empty_cache()
        result["empty_cache_seconds"] = time.perf_counter() - cleanup_started
        free_bytes, total_bytes = torch.cuda.mem_get_info(device_index)
        reserve_bytes = max(
            POCA_GPU_CACHE_MIN_RESERVE_BYTES,
            int(total_bytes * POCA_GPU_CACHE_RESERVE_FRACTION),
        )
    allocated_bytes = int(torch.cuda.memory_allocated(device_index))
    reserved_bytes = int(torch.cuda.memory_reserved(device_index))
    allocator_reusable_bytes = max(0, reserved_bytes - allocated_bytes)
    result["driver_free_before"] = int(free_bytes)
    result["allocator_reusable_before"] = int(allocator_reusable_bytes)
    result["free_before"] = int(free_bytes)
    result["reserve"] = int(reserve_bytes)

    # A ragged group cache means this update is already large enough that the
    # critic will materialize substantial temporary group tensors per minibatch.
    # Keep the fixed cache on CPU too so model/backprop working memory retains
    # the full physical-VRAM reserve instead of competing with ~550 MiB of
    # long-lived update tensors.
    if isinstance(group_cache, _PocaRaggedGroupObs):
        result["fixed_cache_reason"] = "ragged-group-reserve"
        return cache, result

    if cache_bytes > max(0, int(free_bytes) - int(reserve_bytes)):
        return cache, result

    started = time.perf_counter()
    try:
        promoted = _poca_move_cache_tensors(cache, device)
    except RuntimeError as exc:
        if "out of memory" not in str(exc).lower():
            raise
        promoted = None
    if promoted is None:
        # Release the failed traversal's traceback before asking CUDA to
        # reclaim cached blocks from partially promoted tensors.
        torch.cuda.empty_cache()
        print(
            "[Bees PPO timing] GPU tensor cache promotion skipped after CUDA OOM; "
            "falling back to CPU minibatch transfers.",
            flush=True,
        )
        return cache, result

    promoted["storage"] = "cuda"
    shared_focal_on_device = False
    if (
        isinstance(group_cache, _PocaPackedGroupObs)
        and len(cache.get("current_obs", ())) == 1
        and not _poca_cpu_group_prepare_requested(cache)
    ):
        # Reuse the promoted focal tensor for groups that already reference
        # it. Independent group pools remain on CPU.
        focal = cache["current_obs"][0]
        device_focal = promoted["current_obs"][0]
        fields = []
        for field in group_cache.fields:
            positions = []
            for position in field:
                if position is not None and position.values is focal:
                    positions.append(_PocaPackedGroupPosition(position.lookup, device_focal))
                    shared_focal_on_device = True
                else:
                    positions.append(position)
            fields.append(positions)
        if shared_focal_on_device:
            promoted["groupmate_obs"] = _PocaPackedGroupObs(
                fields, group_cache.nbytes, input_rows=group_cache.input_rows,
                unique_rows=group_cache.unique_rows,
            )
    if all(
        key in cache
        for key in ("current_obs", "groupmate_obs", "groupmate_counts")
    ) and _poca_cpu_group_prepare_requested(cache):
        # The CPU group preparer needs these rows when enabled. Otherwise drop
        # the full CPU focal-observation tensor after GPU promotion rather than
        # retaining an unused second copy of the PPO observations.
        promoted["_cpu_group_source"] = {
            "current_obs": cache["current_obs"],
            "groupmate_obs": cache["groupmate_obs"],
            "groupmate_counts": cache["groupmate_counts"],
            "factorized_group_obs": bool(
                cache.get("factorized_group_obs", False)
            ),
        }
    result["storage"] = "cuda"
    result["copy_seconds"] = time.perf_counter() - started

    # Independent group pools stay on CPU to preserve device headroom.
    result["group_storage"] = (
        ("shared-device-focal" if shared_focal_on_device else "cpu")
        if isinstance(promoted.get("groupmate_obs"), _PocaPackedGroupObs)
        else "off"
    )
    result["group_promotion_reason"] = (
        "shared-device-focal" if shared_focal_on_device else "cpu-resident"
    )
    return promoted, result


POCA_CPU_PREPARE_RESERVED_LOGICAL_CPUS = 2
POCA_CPU_PREPARE_MAX_IN_FLIGHT = 8


class _PocaCpuMinibatchPreparer:
    """Prepare CPU minibatches and stage one ordered device copy ahead."""

    def __init__(self, cache, batch_size=None):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event, Semaphore
        from bees_native_policy_contract import default_device
        import torch

        self.cache = cache
        self.device = default_device()
        self.timing_enabled = getattr(_POCA_TIMING_STATE, "cuda_events", None) is not None
        self.full_minibatch = bool(
            cache is not None
            and str(cache.get("storage", "cpu")) == "cpu"
        )
        self.group_source = (
            cache
            if self.full_minibatch
            else (
                cache.get("_cpu_group_source")
                if cache is not None
                else None
            )
        )
        # Respect the process affinity and any visible cgroup CPU quota.
        from bees_cpu_budget import process_cpu_capacity
        self.effective_cpus = process_cpu_capacity()
        self.torch_threads = max(1, int(torch.get_num_threads()))
        self.cpu_budget = min(self.effective_cpus, self.torch_threads)
        self.workers = max(
            1,
            self.cpu_budget - POCA_CPU_PREPARE_RESERVED_LOGICAL_CPUS,
        )
        self.enabled = bool(
            cache is not None
            and self.group_source is not None
            and _poca_cpu_group_prepare_requested(cache)
            and self.device.type == "cuda"
            and torch.cuda.is_available()
        )
        self.shared_focal_rows = (
            _poca_shared_focal_canonical_rows(self.group_source)
            if self.enabled else None
        )
        if self.enabled:
            # Selection, deduplication and pinning can temporarily coexist.
            # Estimate from full-width observations and reserve headroom for
            # the other learner ranks and the active optimizer minibatch.
            available = _poca_available_ram_bytes()
            depth_limit = 1
            if available is not None and batch_size is not None:
                row_bytes = sum(
                    math.prod(tensor.shape[1:]) * tensor.element_size()
                    for tensor in self.group_source["current_obs"]
                )
                counts = self.group_source["groupmate_counts"]
                max_groupmates = int(counts.max()) if len(counts) else 0
                estimated_bytes = max(
                    1, batch_size * row_bytes * (1 + max_groupmates) * 4,
                )
                headroom = _poca_rank_ram_headroom_bytes(available)
                depth_limit = max(1, headroom // (4 * estimated_bytes))
            self.workers = min(
                self.workers, POCA_CPU_PREPARE_MAX_IN_FLIGHT, depth_limit,
            )
        self.executor = (
            ThreadPoolExecutor(
                max_workers=self.workers,
                thread_name_prefix="bees-poca-cpu-prepare",
            )
            if self.enabled
            else None
        )
        # CPU preparation may run several batches ahead. Limit device copies
        # to one unconsumed batch and submit them in the learner's order.
        self.transfer_executor = (
            ThreadPoolExecutor(max_workers=1, thread_name_prefix="bees-poca-transfer")
            if self.enabled else None
        )
        self.transfer_slot = Semaphore(1)
        self.stopping = Event()
        self.depth = self.workers if self.enabled else 0
        self.transfer_stream = (
            torch.cuda.Stream(device=self.device) if self.enabled else None
        )
        if self.transfer_stream is not None:
            # The resident cache may have just been promoted on the learner
            # stream. All subsequent transfers only read that cache.
            self.transfer_stream.wait_stream(torch.cuda.current_stream(self.device))

    def submit(self, indices):
        if self.stopping.is_set():
            raise RuntimeError("native POCA minibatch preparer is closed")
        if not self.enabled:
            return None
        import numpy as np

        copied = np.asarray(indices, dtype=np.int64).copy()
        prepared = self.executor.submit(self._prepare, copied)
        return self.transfer_executor.submit(self._enqueue_transfer, prepared)

    def _prepare(self, indices):
        import torch

        # CUDA's current device is thread-local. Pinning on a worker must use
        # this learner rank's device rather than implicitly initializing GPU 0.
        with torch.cuda.device(self.device):
            return self._prepare_cpu(indices)

    def _prepare_cpu(self, indices):
        import torch

        started = time.perf_counter()
        observation_source = _poca_select_group_prepare_source(
            self.group_source,
            indices,
            pin_current=self.full_minibatch,
        )
        selection_seconds = time.perf_counter() - started
        dedup_started = time.perf_counter()
        resident_focal = bool(
            not self.full_minibatch
            and self.shared_focal_rows is not None
            and len(self.cache["current_obs"]) == 1
            and self.cache["current_obs"][0].device.type == "cuda"
            and self.cache["current_obs"][0].shape == self.group_source["current_obs"][0].shape
        )
        dedup_plan = (
            _poca_shared_focal_dedup_plan(
                self.group_source, self.shared_focal_rows, indices,
                include_focal_indices=resident_focal,
                pin_unique=True,
            )
            if self.shared_focal_rows is not None
            else _poca_build_observation_dedup_plan(observation_source, pin_unique=True)
        )
        dedup_seconds = time.perf_counter() - dedup_started
        packing_started = time.perf_counter()
        selected_slot_limits = (
            _poca_current_obs_slot_limits(
                observation_source["current_obs"]
            )
            if self.cache.get(
                "factorized_group_obs",
                False,
            )
            else None
        )
        effective_slot_limits = (
            selected_slot_limits
            if selected_slot_limits is not None
            else self.cache.get("slot_limits", {})
        )
        packed_entity_plan = _poca_build_packed_entity_plan(
            observation_source["current_obs"],
            effective_slot_limits,
        )
        if dedup_plan is not None:
            dedup_plan["packed_entity_plan"] = (
                _poca_build_packed_entity_plan(
                    dedup_plan["unique_obs"],
                    effective_slot_limits,
                )
            )
            if resident_focal:
                # The CPU rows were needed for the packing plan. The
                # consumer now gathers values from the resident cache.
                del dedup_plan["unique_obs"]
        if self.full_minibatch:
            selected = _select_poca_update_tensor_cache(
                self.cache,
                indices,
                device_override=torch.device("cpu"),
                non_blocking=False,
                pin_cpu_output=True,
                groupmate_obs_override=[],
                current_obs_override=observation_source["current_obs"],
            )
            selected["prepared_groupmate_obs"] = (
                observation_source["prepared_groupmate_obs"]
            )
            selected["observation_dedup"] = dedup_plan
            selected["packed_entity_plan"] = packed_entity_plan
            if selected_slot_limits is not None:
                selected["slot_limits"] = selected_slot_limits
        else:
            selected = {
                "prepared_groupmate_obs": (
                    observation_source["prepared_groupmate_obs"]
                ),
                "observation_dedup": dedup_plan,
                "packed_entity_plan": packed_entity_plan,
                "slot_limits": selected_slot_limits,
            }
        packing_seconds = time.perf_counter() - packing_started
        pin_started = time.perf_counter()
        selected = _poca_pin_selected_minibatch(selected)
        pin_seconds = time.perf_counter() - pin_started
        return selected, time.perf_counter() - started, (
            selection_seconds, dedup_seconds, packing_seconds, pin_seconds,
        )

    def _enqueue_transfer(self, prepared):
        import torch

        selected, preparation_seconds, stage_seconds = prepared.result()
        self.transfer_slot.acquire()
        if self.stopping.is_set():
            self.transfer_slot.release()
            return None
        plan = selected.get("observation_dedup") or {}
        dedup_counts = (int(plan.get("input_rows", 0)), int(plan.get("unique_rows", 0)))
        # Enqueue the transfer as soon as preparation finishes. The learner
        # can keep running its previous minibatch while this copy is in flight.
        transfer_started = time.perf_counter()
        try:
            with torch.cuda.stream(self.transfer_stream):
                start = torch.cuda.Event(enable_timing=True) if self.timing_enabled else None
                end = torch.cuda.Event(enable_timing=self.timing_enabled)
                if start is not None:
                    start.record()
                selected = self._transfer(selected)
                end.record()
        except BaseException:
            self.transfer_slot.release()
            raise
        return (
            selected, end, dedup_counts,
            ("cpu_prepare_transfer", start, end),
            time.perf_counter() - transfer_started,
            preparation_seconds,
            stage_seconds,
        )

    def consume(self, future):
        if future is None:
            return None
        wait_started = time.perf_counter()
        (selected, ready, dedup_counts, marker, transfer_seconds,
         prepare_seconds, stage_seconds) = future.result()
        self.transfer_slot.release()
        _POCA_TIMING_STATE.dedup_input_rows += dedup_counts[0]
        _POCA_TIMING_STATE.dedup_unique_rows += dedup_counts[1]
        events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
        if events is not None and marker[1] is not None:
            events.append(marker)
        _poca_record_timing("cpu_prepare_transfer_submit", transfer_seconds)
        _poca_record_timing(
            "cpu_prepare_wait",
            time.perf_counter() - wait_started,
        )
        _poca_record_timing("cpu_prepare_work", prepare_seconds)
        for name, seconds in zip(
            ("select", "dedup", "packing", "pin"), stage_seconds
        ):
            _poca_record_timing(f"cpu_prepare_{name}", seconds)

        import torch

        # Wait only for the transfer submitted by this minibatch's worker.
        consumer = torch.cuda.current_stream(self.device)
        consumer.wait_event(ready)

        def record_consumer(tensor):
            if tensor.device.type == "cuda":
                tensor.record_stream(consumer)
            return tensor

        from bees_poca_minibatch import _poca_transform_selected_minibatch
        return _poca_transform_selected_minibatch(selected, record_consumer)

    def _transfer(self, selected):
        plan = selected.get("observation_dedup")
        if plan is not None and "focal_indices" in plan:
            focal_indices = plan.pop("focal_indices").to(
                device=self.cache["current_obs"][0].device, non_blocking=True,
            )
            plan["unique_obs"] = [self.cache["current_obs"][0].index_select(0, focal_indices)]
        # Resolve the validity-only surface before moving tensors. A successful
        # dedup plan owns the critic's exact observation values; copying the
        # prepared full-width rows too only consumes transfer time and VRAM.
        prepared_group = selected.pop(
            "prepared_groupmate_obs",
            None,
        )
        placeholders = (
            _poca_group_obs_placeholders(
                prepared_group,
                self.device,
                selected.get("observation_dedup"),
            )
            if not self.cache.get("factorized_group_obs", False)
            else None
        )
        selected = _poca_move_selected_minibatch(
            selected,
            self.device,
        )
        if prepared_group is not None:
            if self.cache.get(
                "factorized_group_obs",
                False,
            ):
                selected["groupmate_obs"] = (
                    _poca_transfer_prepared_group_obs_compact(
                        prepared_group,
                        self.device,
                    )
                )
            else:
                selected["groupmate_obs"] = (
                    placeholders
                    if placeholders is not None
                    else _poca_expand_prepared_group_obs(
                        prepared_group,
                        self.device,
                    )
                )
        return selected

    def close(self):
        if self.stopping.is_set():
            return
        self.stopping.set()
        self.transfer_slot.release()
        try:
            if self.executor is not None:
                self.executor.shutdown(wait=True)
                self.executor = None
        finally:
            try:
                if self.transfer_executor is not None:
                    self.transfer_executor.shutdown(wait=True)
                    self.transfer_executor = None
                    # Finish queued copies before releasing their source cache.
                    self.transfer_stream.synchronize()
            finally:
                self.transfer_stream = None
                self.cache = None
                self.group_source = None
                self.shared_focal_rows = None
