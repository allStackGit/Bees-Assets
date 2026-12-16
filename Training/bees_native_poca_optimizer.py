"""Native MA-POCA optimizer state and checkpoint contract."""

import time

from bees_poca_runtime_state import (
    _POCA_TIMING_STATE, _poca_record_timing, poca_learner_optimization_options,
)


def native_poca_detached_numpy_fields(*fields):
    """Transfer estimates by device and dtype with bounded GPU scratch space."""
    import torch

    result = [{name: None for name in field} for field in fields]
    groups = {}
    for field_index, field in enumerate(fields):
        for name, value in field.items():
            value = value.detach()
            if value.device.type == "cpu":
                result[field_index][name] = value.numpy()
            else:
                groups.setdefault((value.device, value.dtype), []).append(
                    (field_index, name, value)
                )
    def transfer(entries):
        if len(entries) == 1:
            field_index, name, value = entries[0]
            result[field_index][name] = value.cpu().numpy()
            return
        packed = torch.cat([value.reshape(-1) for _, _, value in entries]).cpu().numpy()
        offset = 0
        for field_index, name, value in entries:
            count = value.numel()
            result[field_index][name] = packed[offset:offset + count].reshape(value.shape)
            offset += count

    # A single large result can transfer directly. Smaller results share a
    # transfer, without allocating an update-sized concatenation on the GPU.
    scratch_limit = 8 << 20
    for entries in groups.values():
        pending = []
        pending_bytes = 0
        for entry in entries:
            value = entry[2]
            size = value.numel() * value.element_size()
            if pending and pending_bytes + size > scratch_limit:
                transfer(pending)
                pending, pending_bytes = [], 0
            if size >= scratch_limit:
                transfer([entry])
            else:
                pending.append(entry)
                pending_bytes += size
        if pending:
            transfer(pending)
    return tuple(result)


class NativePocaAction:
    """Torch action view consumed by the shared actor and critic networks."""

    __slots__ = ("continuous_tensor", "discrete_list")

    def __init__(self, continuous_tensor, discrete_list):
        self.continuous_tensor = continuous_tensor
        self.discrete_list = discrete_list

    @property
    def discrete_tensor(self):
        import torch

        if self.discrete_list:
            return torch.stack(self.discrete_list, dim=-1)
        return torch.empty(0)

    def to_flat(self, discrete_branches):
        import torch

        continuous_size = self.continuous_tensor.shape[-1]
        discrete_size = sum(discrete_branches)
        flat = self.continuous_tensor.new_empty(
            (*self.continuous_tensor.shape[:-1], continuous_size + discrete_size)
        )
        flat[..., :continuous_size].copy_(self.continuous_tensor)
        offset = continuous_size
        for actions, branch_size in zip(self.discrete_list, discrete_branches):
            branch = flat[..., offset:offset + branch_size]
            branch.zero_()
            branch.scatter_(-1, actions.long().unsqueeze(-1), 1.0)
            offset += branch_size
        return flat


class NativePocaActionLogProbs:
    """Flatten behavior log-probability fields for PPO's clipped objective."""

    __slots__ = ("continuous_tensor", "discrete_list")

    def __init__(self, continuous_tensor, discrete_list):
        self.continuous_tensor = continuous_tensor
        self.discrete_list = discrete_list

    def flatten(self):
        from bees_native_policy_contract import flatten_native_log_prob_fields

        return flatten_native_log_prob_fields(
            self.continuous_tensor, self.discrete_list,
        )


def native_poca_action_from_buffer(buffer, *, device=None):
    """Convert one native focal action row set to the shared network contract."""
    import numpy as np
    import torch

    from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

    continuous = None
    discrete = None
    if FieldKey.CONTINUOUS_ACTION in buffer:
        continuous = torch.as_tensor(
            np.asanyarray(buffer[FieldKey.CONTINUOUS_ACTION]),
            dtype=torch.float32, device=device,
        )
    if FieldKey.DISCRETE_ACTION in buffer:
        discrete_tensor = torch.as_tensor(
            np.asanyarray(buffer[FieldKey.DISCRETE_ACTION]),
            dtype=torch.long, device=device,
        )
        discrete = [
            discrete_tensor[..., index]
            for index in range(discrete_tensor.shape[-1])
        ]
    return NativePocaAction(continuous, discrete)


def _native_poca_position_tensors(positions, *, dtype, device):
    """Transfer padded positions in bounded batches to avoid per-position copies."""
    import numpy as np
    import torch

    if device is None or torch.device(device).type == "cpu":
        return [torch.as_tensor(np.asanyarray(rows), dtype=dtype, device=device)
                for rows in positions]
    tensors = []
    pending = []
    pending_bytes = 0
    limit = 8 << 20

    def flush():
        nonlocal pending, pending_bytes
        if pending:
            packed = np.stack(pending, axis=0)
            tensors.extend(torch.as_tensor(packed, dtype=dtype, device=device).unbind(0))
            pending, pending_bytes = [], 0

    for rows in positions:
        array = np.asanyarray(rows)
        if pending and (array.shape != pending[0].shape or
                        array.dtype != pending[0].dtype or
                        pending_bytes + array.nbytes > limit):
            flush()
        if array.nbytes >= limit:
            tensors.append(torch.as_tensor(array, dtype=dtype, device=device))
        else:
            pending.append(array)
            pending_bytes += array.nbytes
    flush()
    return tensors


def native_poca_group_actions_from_buffer(buffer, *, device=None):
    """Convert ragged native group actions with framework-equivalent padding."""
    from itertools import zip_longest

    import numpy as np
    import torch

    from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

    continuous = []
    discrete = []
    if FieldKey.GROUP_CONTINUOUS_ACTION in buffer:
        continuous = _native_poca_position_tensors(
            buffer[FieldKey.GROUP_CONTINUOUS_ACTION].padded_to_batch(),
            dtype=torch.float32, device=device,
        )
    if FieldKey.GROUP_DISCRETE_ACTION in buffer:
        discrete = _native_poca_position_tensors(
            buffer[FieldKey.GROUP_DISCRETE_ACTION].padded_to_batch(dtype=np.int64),
            dtype=torch.long, device=device,
        )
    actions = []
    for cont, disc in zip_longest(continuous, discrete):
        if disc is not None:
            disc = [disc[..., index] for index in range(disc.shape[-1])]
        actions.append(NativePocaAction(cont, disc))
    return actions


def native_poca_log_probs_from_buffer(buffer, *, device=None):
    """Convert native behavior log-probability fields for PPO."""
    import numpy as np
    import torch

    from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

    continuous = None
    discrete = None
    if FieldKey.CONTINUOUS_LOG_PROBS in buffer:
        continuous = torch.as_tensor(
            np.asanyarray(buffer[FieldKey.CONTINUOUS_LOG_PROBS]),
            dtype=torch.float32, device=device,
        )
    if FieldKey.DISCRETE_LOG_PROBS in buffer:
        discrete_tensor = torch.as_tensor(
            np.asanyarray(buffer[FieldKey.DISCRETE_LOG_PROBS]),
            dtype=torch.float32, device=device,
        )
        if discrete_tensor.shape[1] > 0:
            discrete = [
                discrete_tensor[..., index]
                for index in range(discrete_tensor.shape[-1])
            ]
    return NativePocaActionLogProbs(continuous, discrete)


def native_poca_array(values, dtype=None):
    """Borrow packed numeric rows when possible, preserving dtype conversion."""
    import numpy as np

    numeric_view = getattr(values, "_numeric_array_view", None)
    array = numeric_view() if callable(numeric_view) else None
    return np.asanyarray(values if array is None else array, dtype=dtype)


def native_poca_tensor(values, *, device, dtype=None):
    """Materialize a native numeric field without the trainer tensor adapter."""
    import torch

    array = native_poca_array(values)
    if dtype is None:
        dtype = torch.float32
    # Staged PPO observations can already live in pinned host memory. Build a
    # zero-copy CPU view first, then let CUDA consume that storage
    # asynchronously. The NativePocaBuffer owns the backing array until the
    # minibatch update finishes, so the source remains alive for the transfer.
    if (device is not None and torch.device(device).type == "cuda" and
            getattr(array, "flags", None) is not None):
        try:
            host = torch.from_numpy(array)
        except (TypeError, ValueError):
            pass
        else:
            return host.to(
                device=device,
                dtype=dtype,
                non_blocking=host.is_pinned(),
            )
    return torch.as_tensor(array, dtype=dtype, device=device)


def native_poca_weighted_mean(
    tensor, masks, sample_weights=None, normalization_denominator=None,
):
    """Return the Bees PPO masked mean and its unreduced denominator."""
    import torch

    if (sample_weights is not None and masks is not None and
            sample_weights.shape[0] == masks.shape[0]):
        masks = masks.to(sample_weights.dtype) * sample_weights
    masks = masks.to(tensor.device)
    if tensor.ndim == 0:
        weighted = tensor * masks
        if normalization_denominator is None:
            denominator = (torch.ones_like(tensor) * masks).float().sum()
        else:
            denominator = normalization_denominator
    else:
        reverse_dims = tuple(range(tensor.ndim - 1, -1, -1))
        permuted = tensor.permute(*reverse_dims)
        weighted = permuted * masks
        if normalization_denominator is None:
            denominator = torch.broadcast_to(masks, weighted.shape)
            denominator = denominator.to(weighted.dtype).float().sum()
        else:
            denominator = normalization_denominator
    return weighted.sum() / torch.clamp(denominator, min=1.0), denominator.detach()


def native_poca_value_loss(
    values, old_values, returns, epsilon, loss_masks, sample_weights=None,
):
    """Apply ML-Agents-compatible clipped value loss to native POCA heads."""
    import torch

    losses = []
    denominator = None
    denominators_by_layout = {}
    active = loss_masks != 0
    if sample_weights is not None and sample_weights.shape[0] == active.shape[0]:
        active = active & (sample_weights.to(device=active.device) != 0)
    for name, head in values.items():
        layout = (tuple(head.shape), head.dtype, head.device)
        cached_denominator = denominators_by_layout.get(layout)
        mask = active.to(device=head.device)
        for _ in range(1, head.ndim):
            mask = mask.unsqueeze(-1)
        # Padded rows must be removed before squaring. A zero weight after
        # squaring cannot suppress an overflow or a NaN in those rows.
        head = torch.where(mask, head, 0.0)
        old_value = torch.where(mask, old_values[name], 0.0)
        target = torch.where(mask, returns[name], 0.0)
        clipped = old_value + torch.clamp(
            head - old_value, -epsilon, epsilon,
        )
        unclipped_error = (target - head) ** 2
        clipped_error = (target - clipped) ** 2
        loss, denominator = native_poca_weighted_mean(
            torch.max(unclipped_error, clipped_error),
            loss_masks,
            sample_weights,
            cached_denominator,
        )
        denominators_by_layout[layout] = denominator
        losses.append(loss)
    return torch.mean(torch.stack(losses)), denominator


def native_poca_policy_loss(
    advantages,
    log_probs,
    old_log_probs,
    loss_masks,
    epsilon,
    dimension_mask=None,
    sample_weights=None,
):
    """Apply Bees' clipped policy loss, including inactive action dimensions."""
    import math
    import torch

    dimension_masked = (dimension_mask is not None and
                        tuple(dimension_mask.shape) == tuple(log_probs.shape))
    active = loss_masks.to(device=log_probs.device, dtype=torch.bool)
    if sample_weights is not None and sample_weights.shape[0] == active.shape[0]:
        active = active & (sample_weights.to(device=log_probs.device) != 0)
    active = active.unsqueeze(-1)
    if dimension_masked:
        active = active & (dimension_mask.to(device=log_probs.device) != 0)
    # Mask before exp: an inactive log ratio can overflow or be undefined,
    # and multiplying its loss by zero afterward still produces NaN gradients.
    log_ratio = torch.where(active, log_probs - old_log_probs, 0.0)
    # Positive advantages already saturate at the upper PPO clip. Avoid
    # exponentiating that region, where overflow can poison the backward pass
    # even though the clipped objective itself is finite.
    saturated = (advantages.unsqueeze(-1) >= 0) & (log_ratio > math.log1p(epsilon))
    safe_log_ratio = torch.where(saturated, 0.0, log_ratio)
    ratio = torch.where(saturated, 1.0 + epsilon, torch.exp(safe_log_ratio))
    if dimension_masked:
        advantage = advantages.unsqueeze(-1)
        unclipped = ratio * advantage
        clipped = torch.clamp(ratio, 1.0 - epsilon, 1.0 + epsilon) * advantage
        valid_steps = active.to(unclipped.dtype)
        weights = valid_steps * dimension_mask.to(unclipped.dtype)
        if (sample_weights is not None and
                sample_weights.shape[0] == weights.shape[0]):
            weights = weights * sample_weights.to(unclipped.dtype).unsqueeze(-1)
        denominator = weights.sum()
        loss = -(torch.minimum(unclipped, clipped) * weights).sum() / torch.clamp(
            denominator, min=1.0,
        )
        return loss, denominator.detach()

    advantage = advantages.unsqueeze(-1)
    unclipped = ratio * advantage
    clipped = torch.clamp(ratio, 1.0 - epsilon, 1.0 + epsilon) * advantage
    loss, denominator = native_poca_weighted_mean(
        torch.minimum(unclipped, clipped), loss_masks, sample_weights,
    )
    return -loss, denominator


def native_poca_normalize_advantages(advantages, weights=None):
    """Standardize native POCA advantages under per-timestep sample weights."""
    import math

    import numpy as np

    advantages = np.asarray(advantages, dtype=np.float32)
    if advantages.size == 0:
        return advantages
    if weights is None:
        weights = np.ones(advantages.shape[0], dtype=np.float32)
    else:
        weights = np.asarray(weights, dtype=np.float32)
        if weights.shape != (advantages.shape[0],):
            raise ValueError("native POCA advantage weights do not match rows")

    weight_sum = float(weights.sum())
    if weight_sum <= 0.0:
        return np.zeros_like(advantages, dtype=np.float32)

    scratch = np.empty_like(advantages, dtype=np.float32)
    np.multiply(weights, advantages, out=scratch)
    mean = float(np.sum(scratch) / weight_sum)
    np.subtract(advantages, mean, out=advantages)
    # Preserve NumPy's left-to-right float32 products with one reusable scratch.
    np.multiply(weights, advantages, out=scratch)
    np.multiply(scratch, advantages, out=scratch)
    variance = float(np.sum(scratch) / weight_sum)
    advantages /= math.sqrt(max(0.0, variance)) + 1e-10
    return advantages


def native_poca_normalize_buffer_advantages(
    buffer, *, cached_advantages=None,
):
    """Match ML-Agents POCA's unweighted, sample-standardized advantages."""
    import math
    import numpy as np

    from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey as FieldKey

    if not isinstance(buffer, NativePocaBuffer):
        raise TypeError("native POCA normalization requires a NativePocaBuffer")
    advantage_field = buffer[FieldKey.ADVANTAGES]
    field_view = None
    if cached_advantages is None:
        numeric_view = getattr(advantage_field, "_numeric_array_view", None)
        field_view = numeric_view() if callable(numeric_view) else None
        if (field_view is not None and field_view.ndim == 1 and
                field_view.dtype == np.float32):
            advantages = field_view
        else:
            advantages = np.asarray(advantage_field, dtype=np.float32)
    else:
        advantages = np.asarray(cached_advantages, dtype=np.float32)
    if advantages.size == 0:
        return advantages
    count = int(advantages.shape[0])
    mean = float(np.mean(advantages, dtype=np.float32))
    np.subtract(advantages, mean, out=advantages)
    if count == 1:
        # torch.std() in ML-Agents uses the default unbiased correction and
        # therefore returns NaN for a single sample.
        advantages.fill(np.nan)
    else:
        scratch = np.empty_like(advantages)
        np.multiply(advantages, advantages, out=scratch)
        variance = float(np.sum(scratch, dtype=np.float32)) / (count - 1)
        advantages /= math.sqrt(max(0.0, variance)) + 1e-10
    normalized = advantages
    if cached_advantages is None:
        if field_view is not advantages or normalized is not field_view:
            advantage_field.set(normalized)
    elif normalized is not cached_advantages:
        cached_advantages[...] = normalized
    return normalized


def native_poca_groupmate_counts(buffer, batch_size):
    """Count native POCA teammates from the unpadded group-observation rows."""
    import numpy as np

    from bees_native_poca_buffer import NativePocaObservationPrefix

    if batch_size <= 0:
        return None
    group_field = buffer[(NativePocaObservationPrefix.GROUP_OBSERVATION, 0)]
    if len(group_field) != batch_size:
        return None
    try:
        return np.fromiter(
            (len(group_entry) for group_entry in group_field),
            dtype=np.int32,
            count=batch_size,
        )
    except TypeError:
        return None


def native_poca_group_size_weights(
    groupmate_counts, batch_size, loss_masks=None,
):
    """Compute the native learner's inverse team-size weight per row."""
    import numpy as np

    if groupmate_counts is None:
        return None
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    if counts.ndim != 1 or counts.shape[0] != batch_size:
        return None
    weights = np.empty(batch_size, dtype=np.float32)
    np.copyto(weights, counts, casting="unsafe")
    np.add(weights, np.float32(1.0), out=weights)
    np.maximum(weights, np.float32(1.0), out=weights)
    np.reciprocal(weights, out=weights)
    if loss_masks is not None:
        numeric_view = getattr(loss_masks, "_numeric_array_view", None)
        masks = numeric_view() if callable(numeric_view) else None
        if masks is None:
            masks = np.asarray(loss_masks)
        if masks.ndim > 0 and masks.shape[0] == batch_size:
            if masks.dtype.kind == "b":
                np.multiply(weights, masks, out=weights)
            else:
                np.multiply(
                    weights, masks > 0.0, out=weights, casting="unsafe",
                )
    return weights


def native_poca_distributed_context():
    """Return the active distributed learner rank and world size."""
    import torch

    distributed = torch.distributed
    if distributed.is_available() and distributed.is_initialized():
        return distributed.get_rank(), distributed.get_world_size()
    return 0, 1


def _native_poca_trainable_parameters(poca_optimizer):
    """Reuse the fixed native optimizer topology between distributed minibatches."""
    optimizer = poca_optimizer.optimizer
    cached = getattr(poca_optimizer, "_bees_trainable_parameters", None)
    if not isinstance(poca_optimizer, NativePocaOptimizer):
        # Legacy callers may change parameter groups or move modules after
        # construction. Preserve their dynamic topology checks.
        parameters = tuple(
            parameter for group in optimizer.param_groups
            for parameter in group["params"] if parameter.requires_grad
        )
        signature = tuple((id(p), p.dtype, p.device) for p in parameters)
        if not parameters:
            raise RuntimeError("Native distributed learner has no trainable PPO parameters")
        if cached is None or cached[0] is not optimizer or cached[2] != signature:
            cached = optimizer, parameters, signature
            poca_optimizer._bees_trainable_parameters = cached
        return cached[1]
    if cached is None or cached[0] is not optimizer:
        parameters = tuple(
            parameter for group in optimizer.param_groups
            for parameter in group["params"] if parameter.requires_grad
        )
        if not parameters:
            raise RuntimeError("Native distributed learner has no trainable PPO parameters")
        cached = optimizer, parameters
        poca_optimizer._bees_trainable_parameters = cached
    return cached[1]


def native_poca_global_loss_scales(poca_optimizer, denominators):
    """Scale rank-local losses to the exact global masked denominators."""
    import time

    import torch

    sync_started = time.perf_counter()
    distributed = torch.distributed
    world_size = distributed.get_world_size()
    if any(value is None for value in denominators):
        raise RuntimeError(
            "Native distributed MA-POCA loss lacks masked normalization evidence"
        )
    parameters = _native_poca_trainable_parameters(poca_optimizer)
    device = parameters[0].device
    backend = distributed.get_backend()
    collective_device = torch.device("cpu") if backend == "gloo" else device
    # All loss denominators are produced on the optimizer device. Pack them
    # before a Gloo host transfer so four scalar copies do not each
    # synchronize the accelerator stream.
    if any(value.device != device for value in denominators):
        raise RuntimeError("native POCA loss denominators span optimizer devices")
    local = torch.stack([
        value.detach().to(dtype=torch.float32) for value in denominators
    ]).to(device=collective_device)
    global_denominators = local.clone()
    distributed.all_reduce(
        global_denominators,
        op=distributed.ReduceOp.SUM,
    )
    factors = (
        world_size * torch.clamp(local, min=1.0)
        / torch.clamp(global_denominators, min=1.0)
    )
    if collective_device != device:
        factors = factors.to(device)
    poca_optimizer._bees_distributed_masked_loss_syncs = (
        getattr(poca_optimizer, "_bees_distributed_masked_loss_syncs", 0) + 1
    )
    poca_optimizer._bees_distributed_masked_loss_submission_seconds = (
        getattr(
            poca_optimizer,
            "_bees_distributed_masked_loss_submission_seconds",
            0.0,
        ) + time.perf_counter() - sync_started
    )
    return factors.unbind()


def _write_native_poca_gradient_presence(presence, local_presence):
    """Write participation flags without a mutable asynchronous host source."""
    presence.fill_(1)
    start = None
    for index, used in enumerate((*local_presence, True)):
        if not used and start is None:
            start = index
        elif used and start is not None:
            presence[start:index].zero_()
            start = None


def _copy_native_poca_reduced_gradients(entries, reduced, active):
    """Restore packed gradients, batching copies into existing gradient storage."""
    import torch

    destinations = []
    sources = []
    offset = 0
    for used, parameter in zip(active, entries):
        count = parameter.numel()
        if used:
            value = reduced[offset:offset + count].view_as(parameter)
            if parameter.grad is None:
                # A globally used parameter can be locally unused.
                parameter.grad = value.clone()
            else:
                destinations.append(parameter.grad)
                sources.append(value)
        offset += count
    if destinations:
        torch._foreach_copy_(destinations, sources)


def native_poca_average_gradients(poca_optimizer):
    """Average rank-sharded actor/critic gradients with one packed reduction per dtype."""
    import time

    import torch

    distributed = torch.distributed
    if not distributed.is_available() or not distributed.is_initialized():
        return
    world_size = distributed.get_world_size()
    if world_size <= 1:
        return
    sync_started = time.perf_counter()
    parameters = _native_poca_trainable_parameters(poca_optimizer)
    device = parameters[0].device
    backend = distributed.get_backend()
    collective_device = torch.device("cpu") if backend == "gloo" else device
    cache = getattr(poca_optimizer, "_bees_gradient_packing", None)
    if cache is None or cache[0] != backend or cache[1] is not parameters:
        if device.type != "cuda" or any(parameter.device.type != "cuda" for parameter in parameters):
            raise RuntimeError("Native distributed MA-POCA needs CUDA/ROCm actor and critic parameters")
        if any(parameter.device != device for parameter in parameters):
            raise RuntimeError("Native distributed optimizer parameters span local devices")
        groups = {}
        for parameter in parameters:
            groups.setdefault(parameter.dtype, []).append(parameter)
        packing = []
        for entries in groups.values():
            gradient_size = sum(parameter.numel() for parameter in entries)
            packed = torch.empty(
                gradient_size + len(entries), device=device, dtype=entries[0].dtype,
            )
            # Reuse shaped views of the collective buffer for direct gradient
            # copies. No concatenation temporaries or separate zero buffer.
            views = []
            offset = 0
            for parameter in entries:
                count = parameter.numel()
                views.append(packed[offset:offset + count].view_as(parameter))
                offset += count
            reduced = (torch.empty_like(packed, device=collective_device)
                       if collective_device != device else packed)
            packing.append((entries, gradient_size, packed, views, reduced))
        cache = (backend, parameters, packing)
        poca_optimizer._bees_gradient_packing = cache
    for entries, gradient_size, packed, views, reduced in cache[2]:
        # Pack presence alongside gradients so each dtype needs only one
        # collective. Globally unused parameters must keep grad=None: Adam
        # treats that differently from a zero gradient.
        local_presence = [parameter.grad is not None for parameter in entries]
        all_local_gradients = all(local_presence)
        # Keep flags on the same device stream as the reduction. A reused
        # pinned host array could change before its copy completes.
        if all_local_gradients:
            packed[gradient_size:].fill_(1)
        else:
            _write_native_poca_gradient_presence(packed[gradient_size:], local_presence)
        destinations, gradients, missing = [], [], []
        for parameter, view in zip(entries, views):
            if parameter.grad is None:
                missing.append(view)
            else:
                destinations.append(view)
                gradients.append(parameter.grad.detach())
        if destinations:
            torch._foreach_copy_(destinations, gradients)
        if missing:
            torch._foreach_zero_(missing)
        if reduced is not packed:
            reduced.copy_(packed)
        distributed.all_reduce(reduced, op=distributed.ReduceOp.SUM)
        # Every locally present gradient is necessarily globally present.
        # Avoid synchronizing CUDA to read flags when no parameter is missing
        # locally. Other ranks may still need the reduced flags.
        active = (
            local_presence if all_local_gradients
            else reduced[gradient_size:].tolist()
        )
        reduced = reduced[:gradient_size]
        if collective_device != device:
            device_gradients = packed[:gradient_size]
            device_gradients.copy_(reduced)
            reduced = device_gradients
        reduced.mul_(1.0 / world_size)
        _copy_native_poca_reduced_gradients(entries, reduced, active)
    poca_optimizer._bees_distributed_grad_syncs = (
        getattr(poca_optimizer, "_bees_distributed_grad_syncs", 0) + 1
    )
    poca_optimizer._bees_distributed_sync_submission_seconds = (
        getattr(
            poca_optimizer,
            "_bees_distributed_sync_submission_seconds",
            0.0,
        ) + time.perf_counter() - sync_started
    )


class NativePocaExtrinsicRewardProvider:
    """Evaluate Bees' extrinsic, teammate, and POCA group reward streams."""

    __slots__ = (
        "gamma", "strength", "add_groupmate_rewards", "ignore_done",
    )

    def __init__(self, settings):
        self.gamma = settings.gamma
        self.strength = settings.strength
        self.add_groupmate_rewards = True
        self.ignore_done = False

    @property
    def name(self):
        return "Extrinsic"

    def evaluate(self, mini_batch):
        import numpy as np

        from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

        rewards = np.array(
            mini_batch[FieldKey.ENVIRONMENT_REWARDS], dtype=np.float32,
        )
        if (self.add_groupmate_rewards and
                FieldKey.GROUPMATE_REWARDS in mini_batch):
            groupmate_rewards = np.array(
                [sum(row) for row in mini_batch[FieldKey.GROUPMATE_REWARDS]],
                dtype=np.float32,
            )
            rewards += groupmate_rewards
        if FieldKey.GROUP_REWARD in mini_batch:
            rewards += np.array(
                mini_batch[FieldKey.GROUP_REWARD], dtype=np.float32,
            )
        return rewards

    def evaluate_into(self, mini_batch, destination):
        from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

        groupmate_rewards = (
            mini_batch[FieldKey.GROUPMATE_REWARDS]
            if self.add_groupmate_rewards and
            FieldKey.GROUPMATE_REWARDS in mini_batch else None
        )
        group_rewards = (
            mini_batch[FieldKey.GROUP_REWARD]
            if FieldKey.GROUP_REWARD in mini_batch else None
        )
        return destination.extend_extrinsic_rewards(
            mini_batch[FieldKey.ENVIRONMENT_REWARDS],
            groupmate_rewards,
            group_rewards,
            self.strength,
        )

    def update(self, mini_batch):
        return {}

    def get_modules(self):
        return {}


def validate_native_poca_reward_signals(reward_signals):
    """Enforce the native learner's single supported reward-provider contract."""
    if not reward_signals:
        raise RuntimeError("native POCA trajectory has no reward signals")
    unsupported = [
        name for name, provider in reward_signals.items()
        if not isinstance(provider, NativePocaExtrinsicRewardProvider)
    ]
    if unsupported:
        raise RuntimeError(
            "native POCA cannot complete reward signals "
            + ", ".join(repr(name) for name in unsupported)
        )


def validate_native_poca_trajectory_estimates(
    reward_signals, trajectory_length,
    value_estimates, baseline_estimates, value_next,
):
    """Reject incomplete or non-finite critic output before mutating a trajectory."""
    import numpy as np

    expected = set(reward_signals)
    for label, estimates in (
        ("values", value_estimates),
        ("baselines", baseline_estimates),
        ("bootstrap values", value_next),
    ):
        if set(estimates) != expected:
            raise ValueError(
                f"native POCA {label} do not match configured reward signals"
            )
    for name in expected:
        if (len(value_estimates[name]) != trajectory_length or
                len(baseline_estimates[name]) != trajectory_length):
            raise ValueError(
                f"native POCA critic rows do not match trajectory length for {name!r}"
            )
        for label, estimates in (
            ("values", value_estimates[name]),
            ("baselines", baseline_estimates[name]),
        ):
            try:
                rows = native_poca_array(estimates, dtype=np.float32)
            except (TypeError, ValueError, OverflowError) as error:
                raise ValueError(
                    f"native POCA {label} are not numeric for {name!r}"
                ) from error
            if rows.shape != (trajectory_length,):
                raise ValueError(
                    f"native POCA {label} must contain scalar rows for {name!r}"
                )
            if not np.isfinite(rows).all():
                raise ValueError(
                    f"native POCA {label} contain non-finite values for {name!r}"
                )
        try:
            bootstrap = np.asarray(value_next[name], dtype=np.float32)
        except (TypeError, ValueError, OverflowError) as error:
            raise ValueError(
                f"native POCA bootstrap value is not numeric for {name!r}"
            ) from error
        if bootstrap.size != 1 or not np.isfinite(bootstrap).all():
            raise ValueError(
                f"native POCA bootstrap value must be one finite scalar for {name!r}"
            )


def validate_native_poca_trajectory_rewards(buffer, trajectory_length):
    """Reject malformed Bees reward rows before return and episode accounting."""
    import numpy as np

    from bees_native_poca_buffer import (
        NativePocaFieldKey as FieldKey, native_poca_zero_reward_row,
    )

    for field_key, label in (
        (FieldKey.ENVIRONMENT_REWARDS, "individual rewards"),
        (FieldKey.GROUP_REWARD, "group rewards"),
    ):
        if field_key not in buffer:
            raise ValueError(f"native POCA {label} are missing")
        try:
            field = buffer[field_key]
            rows = native_poca_array(field, dtype=np.float32)
        except (KeyError, TypeError, ValueError, OverflowError) as error:
            raise ValueError(
                f"native POCA {label} are missing or not numeric"
            ) from error
        if len(field) != trajectory_length or rows.shape != (trajectory_length,):
            raise ValueError(
                f"native POCA {label} do not match trajectory length"
            )
        if not np.isfinite(rows).all():
            raise ValueError(f"native POCA {label} contain non-finite values")

    if FieldKey.GROUPMATE_REWARDS not in buffer:
        raise ValueError("native POCA groupmate rewards are missing")
    groupmate_rewards = buffer[FieldKey.GROUPMATE_REWARDS]
    if len(groupmate_rewards) != trajectory_length:
        raise ValueError(
            "native POCA groupmate rewards do not match trajectory length"
        )
    for row in groupmate_rewards:
        if native_poca_zero_reward_row(row):
            continue
        shared_validation = getattr(row, "has_finite_scalar_rewards", None)
        if callable(shared_validation) and shared_validation():
            continue
        try:
            values = np.asarray(row, dtype=np.float32)
        except (TypeError, ValueError, OverflowError) as error:
            raise ValueError("native POCA groupmate rewards are not numeric") from error
        if values.ndim != 1 or not np.isfinite(values).all():
            raise ValueError(
                "native POCA groupmate rewards must be finite scalar rows"
            )


def native_poca_lambda_return(rewards, value_estimates, gamma, lambd, value_next):
    """Apply the preserved POCA lambda-return recurrence to one signal."""
    import numpy as np

    returns = np.empty_like(rewards)
    returns[-1] = rewards[-1] + gamma * value_next
    for index in reversed(range(rewards.size - 1)):
        returns[index] = (
            gamma * lambd * returns[index + 1]
            + rewards[index]
            + (1 - lambd) * gamma * value_estimates[index + 1]
        )
    return returns


def native_poca_lambda_return_inplace(
    rewards, value_estimates, gamma, lambd, value_next,
):
    """Replace a native contiguous value row with POCA returns in place."""
    next_value_estimate = value_estimates[-1]
    value_estimates[-1] = rewards[-1] + gamma * value_next
    for index in reversed(range(rewards.size - 1)):
        current_value_estimate = value_estimates[index]
        value_estimates[index] = (
            gamma * lambd * value_estimates[index + 1]
            + rewards[index]
            + (1 - lambd) * gamma * next_value_estimate
        )
        next_value_estimate = current_value_estimate
    return value_estimates


def native_poca_batched_lambda_returns(rewards, values, lengths, bootstrap, gamma, lambd):
    """Compute independent float32 return recurrences across trajectory rows."""
    import numpy as np

    lengths = np.asarray(lengths, dtype=np.int64)
    if lengths.ndim != 1 or not lengths.size or np.any(lengths <= 0):
        raise ValueError("native POCA return batches require nonempty trajectories")
    starts = np.cumsum(lengths, dtype=np.int64) - lengths
    ends = starts + lengths - 1
    if (rewards.dtype != np.float32 or values.dtype != np.float32 or
            bootstrap.dtype != np.float32 or rewards.shape != values.shape or
            rewards.shape != (int(lengths.sum()),) or bootstrap.shape != lengths.shape):
        raise ValueError("native POCA return batch has invalid scalar rows")
    returns = np.empty_like(values)
    # NumPy scalar and array multiplication can promote Python floats
    # differently. Match the scalar recurrence at the terminal boundary too.
    bootstrap_dtype = np.asarray(gamma * np.float32(1)).dtype
    returns[ends] = rewards[ends] + gamma * bootstrap.astype(bootstrap_dtype, copy=False)
    # NumPy versions differ in scalar promotion. Match the scalar recurrence's
    # intermediate types before assigning each result back to float32.
    carry = gamma * lambd
    prediction = (1 - lambd) * gamma
    carry_dtype = np.asarray(carry * np.float32(1)).dtype
    prediction_dtype = np.asarray(prediction * np.float32(1)).dtype
    if np.all(lengths == lengths[0]):
        # Most rollout chunks have the same horizon. A matrix view avoids
        # building and gathering row indices for every recurrence step.
        shape = (len(lengths), int(lengths[0]))
        output_rows = returns.reshape(shape)
        reward_rows = rewards.reshape(shape)
        value_rows = values.reshape(shape)
        # Reuse one scalar per trajectory across the backward recurrence.
        # Keep the intermediate dtypes and addition order of the scalar
        # recurrence, including NumPy's version-dependent scalar promotion.
        first = np.empty(shape[0], dtype=carry_dtype)
        last = np.empty(shape[0], dtype=prediction_dtype)
        result_dtype = np.result_type(carry_dtype, prediction_dtype)
        combined = first if result_dtype == first.dtype else np.empty(shape[0], dtype=result_dtype)
        for step in range(shape[1] - 2, -1, -1):
            np.multiply(output_rows[:, step + 1], carry, out=first, dtype=carry_dtype)
            np.add(first, reward_rows[:, step], out=first)
            np.multiply(value_rows[:, step + 1], prediction, out=last, dtype=prediction_dtype)
            np.add(first, last, out=combined)
            output_rows[:, step] = combined
        return returns
    # As the recurrence moves backwards, only trajectories longer than
    # step + 1 participate. Sort once instead of scanning the complete
    # length vector at every step, especially for mixed short and long runs.
    length_order = np.argsort(lengths, kind="stable")
    sorted_lengths = lengths[length_order]
    sorted_starts = starts[length_order]
    rows_storage = np.empty(len(lengths), dtype=np.int64)
    next_storage = np.empty_like(rows_storage)
    gathered = np.empty(len(lengths), dtype=np.float32)
    first_storage = np.empty(len(lengths), dtype=carry_dtype)
    last_storage = np.empty(len(lengths), dtype=prediction_dtype)
    result_dtype = np.result_type(carry_dtype, prediction_dtype)
    combined_storage = (first_storage if result_dtype == first_storage.dtype else
                        np.empty(len(lengths), dtype=result_dtype))
    for step in range(int(sorted_lengths[-1]) - 2, -1, -1):
        first_active = np.searchsorted(sorted_lengths, step + 2)
        count = len(lengths) - first_active
        rows, following = rows_storage[:count], next_storage[:count]
        scratch = gathered[:count]
        first, last = first_storage[:count], last_storage[:count]
        combined = combined_storage[:count]
        np.add(sorted_starts[first_active:], step, out=rows)
        np.add(rows, 1, out=following)
        # All indices are derived from validated trajectory boundaries.
        # Clip mode avoids np.take's buffered output in raise mode.
        np.take(returns, following, out=scratch, mode="clip")
        np.multiply(scratch, carry, out=first, dtype=carry_dtype)
        np.take(rewards, rows, out=scratch, mode="clip")
        np.add(first, scratch, out=first)
        np.take(values, following, out=scratch, mode="clip")
        np.multiply(scratch, prediction, out=last, dtype=prediction_dtype)
        np.add(first, last, out=combined)
        returns[rows] = combined
    return returns


def native_poca_prepare_return_batch(trainer, trajectories, buffers, values, baselines, next_values):
    """Prepare native rewards and batched returns before ordered bookkeeping."""
    import numpy as np
    from bees_native_poca_buffer import NativePocaRewardKeyPrefix as RewardPrefix

    if len(buffers) < 8 or any(buffer.num_experiences <= 0 for buffer in buffers):
        return None
    signals = trainer.reward_signals
    validate_native_poca_reward_signals(signals)
    lengths = [buffer.num_experiences for buffer in buffers]
    if len(trajectories) != len(buffers):
        raise ValueError("native POCA trajectory and buffer counts differ")
    if any(set(rows) != set(signals) for rows in (values, baselines, next_values)):
        raise ValueError("native POCA batched critic signals do not match")
    for name in signals:
        prediction = np.asarray(values[name])
        baseline = np.asarray(baselines[name])
        bootstrap = np.asarray(next_values[name])
        # Leave unusual representations to the per-trajectory path. Check all
        # signals before writing any reward fields.
        if (prediction.dtype != np.float32 or baseline.dtype != np.float32 or
                bootstrap.dtype != np.float32 or prediction.shape != (sum(lengths),) or
                baseline.shape != prediction.shape or bootstrap.shape != (len(buffers),)):
            return None
        if not all(np.isfinite(rows).all() for rows in (prediction, baseline, bootstrap)):
            raise ValueError(f"native POCA batched critic values are non-finite for {name!r}")
    for index, buffer in enumerate(buffers):
        validate_native_poca_trajectory_rewards(buffer, lengths[index])
    prepared = [{} for _ in buffers]
    combined_advantages = None
    for name, signal in signals.items():
        prediction = np.asarray(values[name])
        bootstrap = np.asarray(next_values[name])
        bootstrap = bootstrap.reshape(-1).copy()
        if not signal.ignore_done:
            for index, trajectory in enumerate(trajectories):
                if (trajectory.all_group_dones_reached and trajectory.done_reached and
                        not trajectory.interrupted):
                    bootstrap[index] = 0
        # Fuse directly into one contiguous batch allocation. Each trajectory
        # retains its own slice for ordered completion and update ingestion.
        rewards = np.empty(sum(lengths), dtype=np.float32)
        totals = []
        offset = 0
        for buffer, length in zip(buffers, lengths):
            field = buffer[(RewardPrefix.REWARDS, name)]
            field.bind_empty_numeric_storage(rewards[offset:offset + length])
            totals.append(signal.evaluate_into(buffer, field))
            offset += length
        if not np.isfinite(rewards).all() or not np.isfinite(totals).all():
            raise ValueError(f"native POCA fused rewards overflowed for {name!r}")
        returns = native_poca_batched_lambda_returns(
            rewards, prediction, lengths, bootstrap, signal.gamma, trainer.lambd,
        )
        if not np.isfinite(returns).all():
            raise ValueError(f"native POCA returns overflowed for {name!r}")
        advantages = returns - np.asarray(baselines[name])
        if not np.isfinite(advantages).all():
            raise ValueError(f"native POCA advantages overflowed for {name!r}")
        if combined_advantages is None:
            # A single signal already is the combined advantage. Both fields
            # borrow these rows until they are copied into update storage.
            combined_advantages = advantages if len(signals) == 1 else advantages.copy()
        else:
            np.add(combined_advantages, advantages, out=combined_advantages)
        offset = 0
        for index, length in enumerate(lengths):
            rows = slice(offset, offset + length)
            prepared[index][name] = totals[index], returns[rows], advantages[rows]
            offset += length
    if len(signals) > 1:
        np.divide(combined_advantages, np.float32(len(signals)), out=combined_advantages)
    if not np.isfinite(combined_advantages).all():
        raise ValueError("native POCA combined advantages overflowed")
    result = []
    offset = 0
    for signal_rows, length in zip(prepared, lengths):
        result.append((signal_rows, combined_advantages[offset:offset + length]))
        offset += length
    return result


def native_poca_complete_trajectory(
    trainer, trajectory, buffer, value_estimates, baseline_estimates, value_next,
    prepared_returns=None,
):
    """Complete one native POCA trajectory and append it to native update storage."""
    import numpy as np

    from bees_native_poca_buffer import (
        NativePocaBuffer,
        NativePocaPreallocatedField,
        NativePocaFieldKey as FieldKey,
        NativePocaRewardKeyPrefix as RewardPrefix,
    )

    if not isinstance(buffer, NativePocaBuffer):
        raise TypeError("native POCA completion requires a NativePocaBuffer")
    # The batch preparation path validates these same reward rows before
    # evaluating them. Avoid scanning groupmate rows a second time.
    if prepared_returns is None:
        validate_native_poca_trajectory_rewards(buffer, buffer.num_experiences)
    agent_id = trajectory.agent_id
    reward_signals = getattr(trainer, "reward_signals", None)
    if reward_signals is None:
        reward_signals = trainer.optimizer.reward_signals
    validate_native_poca_reward_signals(reward_signals)
    # Native Bees settings support one extrinsic signal. In that path, the
    # combined PPO column is also the only per-signal advantage the learner uses.
    single_reward_signal = len(reward_signals) == 1
    # Prepared batches have already checked the complete critic arrays and
    # bootstrap rows. The caller slices those arrays in trajectory order.
    if prepared_returns is None:
        validate_native_poca_trajectory_estimates(
            reward_signals,
            buffer.num_experiences,
            value_estimates,
            baseline_estimates,
            value_next,
        )
    lambd = getattr(trainer, "lambd", None)
    if lambd is None:
        lambd = trainer.hyperparameters.lambd

    stats_reporter = getattr(trainer, "_stats_reporter", None)
    for name, values in value_estimates.items():
        buffer[(RewardPrefix.VALUE_ESTIMATES, name)].extend(values)
        buffer[(RewardPrefix.BASELINES, name)].extend(baseline_estimates[name])
        if stats_reporter is not None:
            signal_name = reward_signals[name].name.capitalize()
            stats_reporter.add_stat(
                f"Policy/{signal_name} Baseline Estimate",
                np.mean(baseline_estimates[name]),
            )
            stats_reporter.add_stat(
                f"Policy/{signal_name} Value Estimate",
                np.mean(values),
            )

    global_advantages = None
    global_advantages_field = buffer[FieldKey.ADVANTAGES]
    global_advantages_in_field = False
    advantage_count = 0
    computed_reward_totals = {}
    prepared_signals, prepared_advantages = (
        prepared_returns if prepared_returns is not None else (None, None)
    )

    def float32_field_view(field):
        view = getattr(field, "_numeric_array_view", None)
        if callable(view):
            values = view()
            if (values is not None and values.ndim == 1 and
                    values.dtype == np.float32):
                return values
        return None

    for name, reward_signal in reward_signals.items():
        rewards = buffer[(RewardPrefix.REWARDS, name)]
        reward_total = (reward_signal.evaluate_into(buffer, rewards)
                        if prepared_signals is None else prepared_signals[name][0])

        if prepared_signals is None:
            local_rewards = float32_field_view(rewards)
            if local_rewards is None:
                local_rewards = np.asarray(rewards, dtype=np.float32)
            if (not np.isfinite(local_rewards).all() or
                    not np.isfinite(reward_total)):
                raise ValueError(
                    f"native POCA fused rewards overflowed for {name!r}"
                )
        baseline_field = buffer[(RewardPrefix.BASELINES, name)]
        baseline = float32_field_view(baseline_field)
        if baseline is None:
            baseline = np.asarray(baseline_field, dtype=np.float32)
        values_field = buffer[(RewardPrefix.VALUE_ESTIMATES, name)]
        returns_field = buffer[(RewardPrefix.RETURNS, name)]
        if values_field is returns_field:
            raise RuntimeError(
                "native POCA rollout values and computed returns "
                "must be distinct fields"
            )
        values_view = float32_field_view(values_field)
        if prepared_signals is not None:
            returns = prepared_signals[name][1]
            if returns.shape != (buffer.num_experiences,):
                raise ValueError(f"native POCA prepared returns are invalid for {name!r}")
            if isinstance(returns_field, NativePocaPreallocatedField):
                returns_field.adopt_numeric_rows(returns)
            else:
                returns_field.set(returns)
        elif values_view is None:
            # Materializing the list-backed rollout field already gives
            # returns an independent writable array; reuse that allocation.
            returns = np.asarray(values_field, dtype=np.float32)
            returns = native_poca_lambda_return_inplace(
                local_rewards,
                returns,
                reward_signal.gamma,
                lambd,
                value_next[name],
            )
            if not np.isfinite(returns).all():
                raise ValueError(
                    f"native POCA returns overflowed for {name!r}"
                )
            returns_field.set(returns)
        else:
            # Borrowed native storage holds the clipped-loss predictions,
            # so copy those rows into the distinct returns field first.
            returns_field.extend(values_view)
            returns_view = float32_field_view(returns_field)
            if returns_view is None:
                returns = np.asarray(returns_field, dtype=np.float32)
            else:
                returns = returns_view
            returns = native_poca_lambda_return_inplace(
                local_rewards,
                returns,
                reward_signal.gamma,
                lambd,
                value_next[name],
            )
            if not np.isfinite(returns).all():
                raise ValueError(
                    f"native POCA returns overflowed for {name!r}"
                )
            if returns_view is None:
                returns_field.set(returns)
        advantage_field = (
            None if single_reward_signal else
            buffer[(RewardPrefix.ADVANTAGE, name)]
        )
        if prepared_signals is not None:
            advantage = prepared_signals[name][2]
            if not single_reward_signal:
                if isinstance(advantage_field, NativePocaPreallocatedField):
                    advantage_field.adopt_numeric_rows(advantage)
                else:
                    advantage_field.set(advantage)
        else:
            difference_field = (
                global_advantages_field if single_reward_signal else
                advantage_field
            )
            set_difference = getattr(difference_field, "set_difference", None)
            if callable(set_difference):
                advantage = set_difference(returns, baseline)
            else:
                advantage = returns - baseline
                difference_field.set(advantage)
            if not np.isfinite(advantage).all():
                raise ValueError(
                    f"native POCA advantages overflowed for {name!r}"
                )
        computed_reward_totals[name] = reward_total
        if prepared_signals is not None:
            continue
        if global_advantages is None:
            if single_reward_signal and difference_field is global_advantages_field:
                global_advantages = advantage
                global_advantages_in_field = callable(set_difference)
            else:
                global_advantages_field.set(advantage)
                global_advantages = float32_field_view(global_advantages_field)
                global_advantages_in_field = global_advantages is not None
                if global_advantages is None:
                    global_advantages = np.array(
                        advantage, dtype=np.float32, copy=True,
                    )
        else:
            np.add(
                global_advantages,
                advantage,
                out=global_advantages,
                casting="unsafe",
            )
        advantage_count += 1
    if prepared_signals is not None:
        if isinstance(global_advantages_field, NativePocaPreallocatedField):
            global_advantages_field.adopt_numeric_rows(prepared_advantages)
        else:
            global_advantages_field.set(prepared_advantages)
    else:
        np.divide(
            global_advantages,
            np.float32(advantage_count),
            out=global_advantages,
        )
        if not np.isfinite(global_advantages).all():
            raise ValueError("native POCA combined advantages overflowed")
        if not global_advantages_in_field:
            global_advantages_field.set(global_advantages)

    trainer.collected_rewards["environment"][agent_id] += np.sum(
        native_poca_array(buffer[FieldKey.ENVIRONMENT_REWARDS]), dtype=np.float64,
    )
    trainer.collected_group_rewards[agent_id] += np.sum(
        native_poca_array(buffer[FieldKey.GROUP_REWARD]), dtype=np.float64,
    )
    for name, reward_total in computed_reward_totals.items():
        trainer.collected_rewards[name][agent_id] += reward_total

    append_native_buffer = getattr(trainer, "append_trajectory_buffer", None)
    if append_native_buffer is None:
        trainer._append_to_update_buffer(buffer)
    else:
        append_native_buffer(buffer)
        # Feed-forward NativePocaBuffer fields are copied into preallocated
        # update storage. Recurrent updates retain sequence views into these
        # source fields, so clearing them here would invalidate the segments.
        if getattr(trainer, "sequence_length", None) is None:
            buffer.reset_agent()

    if trajectory.done_reached:
        complete_episode = getattr(trainer, "complete_episode", None)
        if complete_episode is None:
            trainer._update_end_episode_stats(agent_id, trainer.optimizer)
        else:
            complete_episode(agent_id)
        if trajectory.all_group_dones_reached:
            group_returns = getattr(
                trainer, "group_returns_since_policy_update", None,
            )
            if group_returns is not None:
                group_returns.append(
                    trainer.collected_group_rewards.get(agent_id, 0.0)
                )
        if not trajectory.all_group_dones_reached:
            trainer.collected_group_rewards.pop(agent_id)

    if trajectory.all_group_dones_reached and trajectory.done_reached:
        reporter = getattr(trainer, "stats_reporter", None)
        if reporter is not None:
            from mlagents_envs.side_channel.stats_side_channel import (
                StatsAggregationMethod,
            )

            reporter.add_stat(
                "Environment/Group Cumulative Reward",
                trainer.collected_group_rewards.get(agent_id, 0),
                aggregation=StatsAggregationMethod.HISTOGRAM,
            )
        trainer.collected_group_rewards.pop(agent_id)


class NativePocaDecayedValue:
    """Constant or linear POCA schedule owned by the native learner."""

    __slots__ = ("schedule", "initial_value", "min_value", "max_step")

    def __init__(self, schedule, initial_value, min_value, max_step):
        self.schedule = getattr(schedule, "value", schedule)
        self.initial_value = initial_value
        self.min_value = min_value
        self.max_step = max_step

    def get_value(self, global_step):
        if self.schedule == "constant":
            return self.initial_value
        if self.schedule == "linear":
            step = min(global_step, self.max_step)
            return (
                (self.initial_value - self.min_value)
                * (1 - float(step) / self.max_step)
                + self.min_value
            )
        raise ValueError(f"unsupported native POCA schedule: {self.schedule}")


def native_checkpoint_tensor_blocks(value, max_elements):
    """Yield bounded contiguous blocks in logical row-major order."""
    if max_elements < 1:
        raise ValueError("checkpoint block size must be positive")
    if not value.numel():
        return
    if value.is_contiguous():
        flat = value.view(-1)
        for start in range(0, flat.numel(), max_elements):
            yield flat[start:start + max_elements]
    elif value.numel() <= max_elements:
        yield value.contiguous().view(-1)
    else:
        row_elements = value.numel() // value.shape[0]
        if row_elements > max_elements:
            for index in range(value.shape[0]):
                yield from native_checkpoint_tensor_blocks(value[index], max_elements)
        else:
            rows = max(1, max_elements // row_elements)
            for start in range(0, value.shape[0], rows):
                yield value[start:start + rows].contiguous().view(-1)


def native_checkpoint_is_finite(state, torch):
    """Check bounded tensor blocks with one host synchronization per device."""
    import math

    checks = {}

    def visit(value):
        if isinstance(value, torch.Tensor):
            if value.is_floating_point() or value.is_complex():
                value = value.detach()
                limit = max(1, (8 * 1024 * 1024) // value.element_size())
                for block in native_checkpoint_tensor_blocks(value, limit):
                    finite = torch.isfinite(block).all()
                    previous = checks.get(value.device)
                    checks[value.device] = (
                        finite if previous is None else torch.logical_and(previous, finite)
                    )
        elif isinstance(value, dict):
            for item in value.values():
                if not visit(item):
                    return False
        elif isinstance(value, (list, tuple)):
            for item in value:
                if not visit(item):
                    return False
        elif isinstance(value, float) and not math.isfinite(value):
            return False
        return True

    if not visit(state):
        return False
    return all(bool(flag.item()) for flag in checks.values())


class NativePocaOptimizer:
    """Own the native critic, Adam state, schedules and PPO update."""

    def __init__(self, policy, settings):
        import torch
        from bees_native_critic import NativePocaValueNetwork

        if settings.behavioral_cloning is not None:
            raise ValueError("native POCA does not support behavioral cloning")
        hyperparameters = settings.hyperparameters
        self.policy = policy
        self.hyperparameters = hyperparameters
        self.bc_module = None
        self.reward_signals = {}
        for signal, signal_settings in settings.reward_signals.items():
            signal_name = getattr(signal, "value", signal)
            if signal_name != "extrinsic":
                raise ValueError(
                    f"native Bees POCA does not support reward signal {signal_name!r}"
                )
            provider = NativePocaExtrinsicRewardProvider(signal_settings)
            self.reward_signals[signal_name] = provider
        self.stream_names = list(self.reward_signals)
        self._critic = NativePocaValueNetwork(
            self.stream_names,
            policy.behavior_spec.observation_specs,
            network_settings=settings.network_settings,
            action_spec=policy.behavior_spec.action_spec,
        )
        actor_device = next(policy.actor.parameters()).device
        self._critic.to(actor_device)
        parameters = list(policy.actor.parameters()) + list(self._critic.parameters())
        self.optimizer = torch.optim.Adam(
            parameters, lr=hyperparameters.learning_rate,
        )
        self.decay_learning_rate = NativePocaDecayedValue(
            hyperparameters.learning_rate_schedule,
            hyperparameters.learning_rate,
            1e-10,
            settings.max_steps,
        )
        self.decay_epsilon = NativePocaDecayedValue(
            hyperparameters.epsilon_schedule,
            hyperparameters.epsilon,
            0.1,
            settings.max_steps,
        )
        self.decay_beta = NativePocaDecayedValue(
            hyperparameters.beta_schedule,
            hyperparameters.beta,
            1e-5,
            settings.max_steps,
        )
        self.stats_name_to_update_name = {
            "Losses/Value Loss": "value_loss",
            "Losses/Policy Loss": "policy_loss",
        }

    def get_modules(self):
        modules = {
            "Optimizer:adam": self.optimizer,
            "Optimizer:critic": self._critic,
        }
        for provider in self.reward_signals.values():
            modules.update(provider.get_modules())
        return modules

    def validate_loaded_state(self):
        """Reject malformed Adam state before a restored learner can update."""
        import math
        import torch

        # Loading can replace parameter groups. Rebuild distributed packing
        # and its parameter topology after the restored state is validated.
        self.optimizer._bees_fused_cuda_ready = False
        self._bees_trainable_parameters = None
        self._bees_gradient_packing = None
        checks = {}

        def check(device, condition):
            previous = checks.get(device)
            checks[device] = condition if previous is None else torch.logical_and(previous, condition)

        for group in self.optimizer.param_groups:
            # Loading Adam state also replaces parameter-group settings.
            # Reject values that would invalidate the native minimization
            # update before the first minibatch can consume them.
            betas = group.get("betas")
            if (not isinstance(betas, (tuple, list)) or len(betas) != 2 or
                    any(type(beta) not in (int, float) or
                        not math.isfinite(beta) or not 0 <= beta < 1
                        for beta in betas)):
                raise ValueError("native POCA checkpoint has invalid Adam betas")
            for name in ("lr", "eps", "weight_decay"):
                value = group.get(name)
                if torch.is_tensor(value):
                    if value.numel() != 1 or value.is_complex() or value.dtype == torch.bool:
                        raise ValueError(f"native POCA checkpoint has invalid Adam {name}")
                    value = value.detach().reshape(())
                    check(value.device, torch.isfinite(value) & (value >= 0))
                elif (type(value) not in (int, float) or
                      not math.isfinite(value) or value < 0):
                    raise ValueError(f"native POCA checkpoint has invalid Adam {name}")
            if group.get("maximize", False) or group.get("differentiable", False):
                raise ValueError("native POCA checkpoint uses unsupported Adam update mode")
            for parameter in group["params"]:
                state = self.optimizer.state.get(parameter)
                # Adam initializes state lazily for parameters without gradients.
                if not state:
                    continue
                required = ["step", "exp_avg", "exp_avg_sq"]
                if group.get("amsgrad", False):
                    required.append("max_exp_avg_sq")
                if any(name not in state for name in required):
                    raise ValueError("native POCA checkpoint has incomplete Adam state")
                step = state["step"]
                if torch.is_tensor(step):
                    if (step.numel() != 1 or step.is_complex() or step.dtype == torch.bool):
                        raise ValueError("native POCA checkpoint has an invalid Adam step")
                    step = step.detach().reshape(())
                    valid = step >= 0
                    if step.is_floating_point():
                        valid = valid & torch.isfinite(step) & (step == torch.floor(step))
                    check(step.device, valid)
                elif (type(step) not in (int, float) or step < 0 or
                      (isinstance(step, float) and
                       (not math.isfinite(step) or not step.is_integer()))):
                    raise ValueError("native POCA checkpoint has an invalid Adam step")
                for name in required[1:]:
                    moment = state[name]
                    if (not torch.is_tensor(moment) or
                            moment.shape != parameter.shape or
                            moment.device != parameter.device or
                            moment.dtype != parameter.dtype):
                        raise ValueError(
                            f"native POCA checkpoint has an invalid Adam {name}"
                        )
                    limit = max(1, (8 * 1024 * 1024) // moment.element_size())
                    for block in native_checkpoint_tensor_blocks(moment.detach(), limit):
                        valid = torch.isfinite(block).all()
                        if name in ("exp_avg_sq", "max_exp_avg_sq"):
                            valid = valid & (block >= 0).all()
                        check(moment.device, valid)
        if not all(bool(flag.item()) for flag in checks.values()):
            raise ValueError("native POCA checkpoint has invalid Adam values")

    def update_reward_signals(self, batch):
        update_stats = {}
        for provider in self.reward_signals.values():
            update_stats.update(provider.update(batch))
        return update_stats

    @property
    def critic(self):
        return self._critic

    def update(self, batch, num_sequences, *, collect_stats=True):
        from bees_native_poca_update import masked_poca_update

        return masked_poca_update(self, batch, num_sequences, collect_stats=collect_stats)


def _poca_prepare_cuda_capturable_adam(optimizer) -> bool:
    """Keep CUDA Adam step state on-device without resetting optimizer history."""

    import torch

    if not isinstance(optimizer, torch.optim.Adam) or not optimizer.param_groups:
        return False

    parameters = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
    ]
    # Frozen ML-Agents export metadata can live on CPU in the same group as
    # the model weights. Adam ignores parameters without gradients, so only
    # parameters that could be stepped constrain CUDA graph eligibility.
    graph_parameters = [
        parameter for parameter in parameters
        if parameter.requires_grad or parameter.grad is not None
    ]
    if not graph_parameters:
        return False
    if not torch.cuda.is_available() or any(
        parameter.device.type != "cuda" for parameter in graph_parameters
    ):
        # A CUDA checkpoint can retain capturable=True in Adam's param groups.
        # CPU Adam cannot use that mode; keep its moments and step counters intact.
        for group in optimizer.param_groups:
            group["capturable"] = False
            for parameter in group["params"]:
                state = optimizer.state.get(parameter)
                if state and torch.is_tensor(state.get("step")):
                    step = state["step"]
                    if step.device != parameter.device:
                        state["step"] = step.to(device=parameter.device)
        optimizer.defaults["capturable"] = False
        optimizer._bees_capturable_adam_prepared = False
        return False

    # PyTorch 2.1.1's foreach Adam reads each CUDA step tensor back to the host
    # twice per parameter when capturable=False. Keeping the step state on CUDA
    # removes those per-parameter synchronization points while leaving Adam's
    # moments, step counts, and parameter-group hyperparameters unchanged.
    for group in optimizer.param_groups:
        group["capturable"] = True
    optimizer.defaults["capturable"] = True

    if getattr(optimizer, "_bees_capturable_adam_prepared", False):
        return True

    for parameter in graph_parameters:
        parameter_state = optimizer.state.get(parameter)
        if not parameter_state:
            continue
        step = parameter_state.get("step")
        if step is None:
            continue
        if torch.is_tensor(step):
            if step.device != parameter.device:
                parameter_state["step"] = step.to(device=parameter.device)
        else:
            parameter_state["step"] = torch.tensor(
                float(step),
                dtype=torch.float,
                device=parameter.device,
            )

    optimizer._bees_capturable_adam_prepared = True
    return True


def _poca_optimizer_step(optimizer, *, graph_eligible: bool = False) -> None:
    """Execute Adam eagerly or replay a captured CUDA optimizer step."""

    opts = poca_learner_optimization_options()
    import torch

    parameters = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
    ]
    trainable = [parameter for parameter in parameters if parameter.requires_grad]
    if (
        not trainable
        or not torch.cuda.is_available()
        or any(parameter.device.type != "cuda" for parameter in trainable)
        or any(
            not parameter.requires_grad and parameter.grad is not None
            for parameter in parameters
        )
    ):
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        return

    if getattr(optimizer, "_bees_full_cuda_graph_managed", False):
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        return
    if not opts.cuda_graphs:
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        return

    import torch

    if not torch.cuda.is_available():
        optimizer.step()
        return

    state = getattr(optimizer, "_bees_cuda_graph_state", None)
    if state is None:
        state = {
            "prepared": False,
            "graph": None,
            "signature": None,
            "learning_rates": None,
            "captures": 0,
            "replays": 0,
            "warmups": 0,
            "grad_buffers": None,
        }
        optimizer._bees_cuda_graph_state = state

    def active_parameters():
        return [
            parameter
            for parameter in parameters
            if parameter.requires_grad and parameter.grad is not None
        ]

    def eager_step_and_invalidate() -> None:
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        state["graph"] = None
        state["signature"] = None
        state["learning_rates"] = None
        state["grad_buffers"] = None

    def migrate_step_state() -> None:
        _poca_prepare_cuda_capturable_adam(optimizer)

    parameters = active_parameters()
    if not graph_eligible or not parameters:
        eager_step_and_invalidate()
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return

    needs_state = any(not optimizer.state.get(parameter) for parameter in parameters)
    if not state["prepared"] or needs_state:
        # Let eager Adam initialize moments only for parameters that were
        # active in this minibatch; leave unused parameters without state.
        eager_step_and_invalidate()
        migrate_step_state()
        state["prepared"] = True
        state["warmups"] += 1
        _POCA_TIMING_STATE.graph_warmups = int(
            getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
        ) + 1
        return

    migrate_step_state()
    signature = tuple(
        (
            id(parameter),
            int(parameter.data_ptr()),
            tuple(parameter.shape),
            str(parameter.dtype),
        )
        for parameter in parameters
    )
    learning_rates = tuple(
        float(group["lr"])
        for group in optimizer.param_groups
    )

    if (
        state["graph"] is not None
        and state["signature"] == signature
        and state["learning_rates"] == learning_rates
    ):
        replay_started = time.perf_counter()
        # New autograd gradients are copied to graph-owned buffers only for
        # the active subset; every other parameter retains grad=None.
        with torch.no_grad():
            for parameter, buffer in zip(parameters, state["grad_buffers"]):
                buffer.copy_(parameter.grad)
                parameter.grad = buffer
        state["graph"].replay()
        state["replays"] += 1
        _POCA_TIMING_STATE.graph_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_replays", 0)
        ) + 1
        _POCA_TIMING_STATE.graph_adam_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_adam_replays", 0)
        ) + 1
        _poca_record_timing(
            "cuda_graph_replay_submit",
            time.perf_counter() - replay_started,
        )
        return

    # Capture one real step with stable gradient inputs. Eager backward
    # uses fresh gradients each minibatch, preserving missing-gradient semantics.
    # If capture fails, propagate the error rather than double-stepping.
    capture_started = time.perf_counter()
    grad_buffers = [torch.empty_like(parameter.grad) for parameter in parameters]
    with torch.no_grad():
        for parameter, buffer in zip(parameters, grad_buffers):
            buffer.copy_(parameter.grad)
            parameter.grad = buffer
    torch.cuda.synchronize()
    graph = torch.cuda.CUDAGraph()
    with torch.cuda.graph(graph):
        optimizer.step()
    state["graph"] = graph
    state["signature"] = signature
    state["learning_rates"] = learning_rates
    state["grad_buffers"] = grad_buffers
    state["captures"] += 1
    _POCA_TIMING_STATE.graph_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_captures", 0)
    ) + 1
    _POCA_TIMING_STATE.graph_adam_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_adam_captures", 0)
    ) + 1
    _poca_record_timing(
        "cuda_graph_capture",
        time.perf_counter() - capture_started,
    )
