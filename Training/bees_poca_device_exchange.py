"""Coalesced, fresh secondary-device state and gradient exchange for one PPO step.

The caller serializes all uses of the replica and holds the destination GPU
lease through backward and gradient reduction. No optimizer state is replicated.
"""
from collections import defaultdict


class DeviceExchange:
    def __init__(self):
        self.storage = {}

    def clear(self):
        self.storage.clear()

    def state(self, module, device):
        """Return functional-call state and original/replica gradient pairs.

        Copy every parameter from the authoritative model on every invocation.
        Reuse destination storage, not old weights. Keep individual leaf tensors
        so an unused parameter has no gradient instead of a zero gradient.
        """
        import torch

        groups = defaultdict(list)
        parameters = list(module.named_parameters())
        buffers = list(module.named_buffers())
        training = torch.is_grad_enabled()
        for name, value in parameters:
            groups[(value.device, value.dtype)].append((name, value, True))
        for name, value in buffers:
            groups[(value.device, value.dtype)].append((name, value, False))
        state = {}
        pairs = []
        for (source, dtype), entries in groups.items():
            length = sum(value.numel() for _, value, _ in entries)
            key = (source, dtype, device)
            target = self.storage.get(key)
            with torch.no_grad():
                if target is None or target.numel() < length:
                    target = torch.empty(length, device=device, dtype=dtype)
                    self.storage[key] = target
                packed = torch.cat([value.detach().reshape(-1)
                                    for _, value, _ in entries])
                target[:length].copy_(packed, non_blocking=True)
            offset = 0
            for name, value, parameter in entries:
                end = offset + value.numel()
                replica = target[offset:end].view(value.shape).detach()
                offset = end
                if training and parameter and value.requires_grad:
                    replica.requires_grad_(True)
                    pairs.append((value, replica))
                state[name] = replica
        return state, pairs

    @staticmethod
    def reduce(pairs):
        """Return only participating gradients to their authoritative leaves."""
        import torch

        groups = defaultdict(list)
        for original, replica in pairs:
            if replica.grad is not None:
                groups[(original.device, original.dtype, replica.device)].append(
                    (original, replica.grad))
        with torch.no_grad():
            for (destination, _, _), entries in groups.items():
                packed = torch.cat([grad.detach().reshape(-1)
                                    for _, grad in entries]).to(destination, non_blocking=True)
                offset = 0
                for original, grad in entries:
                    end = offset + grad.numel()
                    part = packed[offset:end].view(original.shape)
                    offset = end
                    if original.grad is None:
                        if part.stride() != original.stride():
                            part = torch.empty_like(original).copy_(part)
                        original.grad = part
                    else:
                        original.grad.add_(part)


def secondary_row_count(groupmate_counts, share):
    """Choose a contiguous suffix by estimated encoding work, not row count.

    Each focal row and each actual group observation needs encoding. Keep
    shuffled order and retain at least one row on each device. The controller
    measures the resulting policy's complete optimizer throughput.
    """
    import numpy as np

    counts = np.asarray(groupmate_counts, dtype=np.int64)
    if counts.ndim != 1 or counts.size < 2 or not 0 < share < 100:
        return 0
    work = 1 + np.maximum(counts, 0)
    cumulative = np.cumsum(work[::-1], dtype=np.int64)[:-1]
    target = float(work.sum()) * share / 100.0
    return int(np.argmin(np.abs(cumulative-target))) + 1


class WorkBalance:
    """Bounded empirical rate estimate for the current optimizer workload.

    The outer controller measures complete training throughput and sets the
    maximum eligible secondary share. Within that limit, choose enough work
    to finish the two forward branches at approximately the same time.
    """
    def __init__(self):
        self.primary_rate = None
        self.secondary_rate = None

    def observe(self, primary_work, secondary_work, primary_seconds, secondary_seconds):
        import math

        rates = (primary_work/primary_seconds if primary_seconds>0 else 0,
                 secondary_work/secondary_seconds if secondary_seconds>0 else 0)
        if not all(math.isfinite(value) and value>0 for value in rates):
            return
        for name, rate in zip(("primary_rate","secondary_rate"),rates):
            previous = getattr(self,name)
            setattr(self,name,rate if previous is None else 0.8*previous+0.2*rate)

    def share(self, limit):
        if self.primary_rate is None or self.secondary_rate is None:
            return limit
        return min(limit,100*self.secondary_rate/(self.primary_rate+self.secondary_rate))
