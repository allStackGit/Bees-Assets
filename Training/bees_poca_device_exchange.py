"""Coalesced, fresh secondary-device state and gradient exchange for one PPO step.

The caller serializes all uses of the replica and holds the destination GPU
lease through backward and gradient reduction. No optimizer state is replicated.
"""
from collections import defaultdict
from functools import lru_cache


@lru_cache(maxsize=None)
def _rocm_needs_host_staging(source_index, destination_index):
    import torch

    return bool(torch.version.hip and not torch.cuda.can_device_access_peer(
        source_index, destination_index
    ))


def _needs_host_staging(source, destination):
    import torch

    destination = torch.device(destination)
    if source.device.type != "cuda" or destination.type != "cuda":
        return False
    index = destination.index
    if index is None:
        index = torch.cuda.current_device()
    return (source.device.index != index and
            _rocm_needs_host_staging(source.device.index, index))


def _host_stage(source):
    import torch

    # No direct peer access: avoid the HIP device-to-device memcpy path.
    # Complete D2H on the producer's current stream before submitting H2D.
    # PyTorch's pinned host allocator retains the staging allocation until
    # an asynchronous H2D consumer finishes; it can then reuse the block.
    with torch.cuda.device(source.device):
        host = torch.empty_like(source, device="cpu", pin_memory=True)
        host.copy_(source, non_blocking=False)
    return host


def transfer_tensor(source, device, *, non_blocking=False, dtype=None):
    """Move a tensor, explicitly staging non-peer ROCm transfers via RAM."""
    if _needs_host_staging(source, device):
        source = _host_stage(source)
    return source.to(device=device, dtype=dtype, non_blocking=non_blocking)


def copy_tensor(destination, source, *, non_blocking=False):
    """Copy into stable destination storage without changing its identity."""
    if _needs_host_staging(source, destination.device):
        source = _host_stage(source)
    return destination.copy_(source, non_blocking=non_blocking)


def _stage_non_peer_batch(requests):
    """Submit all non-peer D2H copies before waiting on each producer.

    The pinned allocator owns asynchronous H2D lifetimes. Retain every
    host allocation until its D2H event completes, including failures.
    The ordinary one-packet route retains its existing single-copy path.
    """
    import torch

    staged = [source for source, _ in requests]
    pending = [(i, source) for i, (source, device) in enumerate(requests)
               if _needs_host_staging(source, device)]
    if len(pending) == 1:
        i, source = pending[0]
        staged[i] = _host_stage(source)
    elif pending:
        streams = {}
        try:
            for i, source in pending:
                stream = streams.get(source.device)
                if stream is None:
                    stream = streams[source.device] = torch.cuda.current_stream(source.device)
                with torch.cuda.stream(stream):
                    host = torch.empty_like(source, device="cpu", pin_memory=True)
                    staged[i] = host
                    host.copy_(source, non_blocking=True)
            events = [stream.record_event() for stream in streams.values()]
            for event in events:
                event.synchronize()
        except BaseException:
            for stream in streams.values():
                stream.synchronize()
            raise
    return staged


def transfer_immutable_tensors(requests):
    """Transfer detached packets, fencing each non-peer producer once."""
    requests = tuple(requests)
    if any(source.requires_grad for source, _ in requests):
        raise ValueError("Cannot stage a differentiable tensor as an immutable packet.")
    return [source.to(device=device, non_blocking=True)
            for source, (_, device) in zip(_stage_non_peer_batch(requests), requests)]


def transfer_readonly_tensors(values, device):
    """Coalesce immutable loss inputs by source and dtype before transfer.

    Views of the destination pack are read-only and retain its storage.
    Keep the non-peer host-staging contract; this removes repeated D2H
    fences without introducing peer copies or changing input values.
    """
    import torch

    device = torch.device(device)
    output = list(values)
    groups = defaultdict(list)
    for index, value in enumerate(values):
        if value.requires_grad:
            raise ValueError("Cannot coalesce a differentiable PPO target.")
        if value.device != device:
            groups[(value.device,value.dtype)].append((index,value))
    with torch.no_grad():
        packs = [entries[0][1] if len(entries)==1 else
                 torch.cat([value.reshape(-1) for _,value in entries])
                 for entries in groups.values()]
        received = transfer_immutable_tensors((pack, device) for pack in packs)
        for entries, packet in zip(groups.values(), received):
            if len(entries)==1:
                output[entries[0][0]] = packet
                continue
            offset = 0
            for index,value in entries:
                end = offset+value.numel()
                output[index] = packet[offset:end].view(value.shape)
                offset = end
    return output


class DeviceExchange:
    def __init__(self):
        self.storage = {}
        self.source_packs = {}
        self.layouts = {}
        self.views = {}
        self.revisions = {}
        self.revision = 0
        self.transferred_bytes = 0
        self.skipped_bytes = 0
        self.gradient_transfer_bytes = 0

    def invalidate(self):
        """A mutation outside tracked Adam steps invalidates all cached layouts."""
        self.layouts.clear()
        self.revisions.clear()
        self.revision = 0

    def clear(self):
        self.views.clear()
        self.storage.clear()
        self.source_packs.clear()
        self.invalidate()

    def mark_updated(self, parameter_groups):
        # Adam updates exactly the participating leaves. A None gradient
        # means neither its weight nor its optimizer state advances.
        self.revision += 1
        self.revisions.update((id(value), self.revision) for group in parameter_groups
                              for value in group["params"] if value.grad is not None)

    def state(self, module, device, *, defer_names=(), source_ready=None):
        """Return functional-call state and original/replica gradient pairs.

        Copy changed trainable parameters from the authoritative model.
        Refresh all buffers and nontrainable state, including normalization.
        Keep stable individual leaf tensors while the physical layout is
        unchanged. Reset their gradients before each new forward: an unused
        parameter must have no gradient, not a zero gradient. The caller
        must complete backward/reduction before reusing the storage.
        Invalidation handles non-Adam mutations without changing addresses.
        Deferred names must be nontrainable and explicitly refreshed by the
        caller before forward; they are never read by the asynchronous pack.
        If supplied, source_ready runs after all authoritative parameter
        reads have been submitted, before any blocking host-staged copies.
        The owner may then order its forward after the source stream event.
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
        copies = []
        next_layouts = {}
        for (source, dtype), entries in groups.items():
            length = sum(value.numel() for _, value, _ in entries)
            # Value-only and actor/critic calls alternate between PPO
            # updates. Give each stable shard its own flat backing instead
            # of overwriting the training graph's parameter views.
            key = (id(module), source, dtype, device)
            target = self.storage.get(key)
            # Include identities and versions: an Adam revision is shared
            # by every cached replica; versions additionally detect ordinary
            # in-place changes. Retain no references to obsolete parameters.
            layout = tuple((name,id(value),tuple(value.shape),parameter,
                            value.requires_grad)
                           for name,value,parameter in entries)
            versions = tuple(None if torch.is_inference(value) else
                             (value._version, self.revisions.get(id(value), 0))
                             for _,value,_ in entries)
            # A partially prepared snapshot must never remain marked
            # current if allocation or packing fails before the transfer.
            previous = self.layouts.pop(key,None)
            with torch.no_grad():
                if target is None or target.numel() < length:
                    # Value/bootstrap calls may run inside inference_mode.
                    # Persistent replica storage must remain a normal tensor
                    # so a subsequent PPO forward can use autograd.
                    with torch.inference_mode(False):
                        target = torch.empty(length,device=device,dtype=dtype)
                    self.storage[key] = target
                    self.views.pop(key, None)
                    previous = None
                same_layout = previous is not None and previous[0]==layout
                changed = []
                changed_indices = []
                offset = 0
                for i,(name,value,parameter) in enumerate(entries):
                    end = offset+value.numel()
                    if name in defer_names:
                        if parameter and value.requires_grad:
                            raise RuntimeError("Cannot defer a trainable replica parameter.")
                        offset = end
                        continue
                    if (not same_layout or not parameter or not value.requires_grad
                            or versions[i] is None
                            or previous[1][i]!=versions[i]):
                        changed.append((offset,end,value))
                        changed_indices.append(i)
                    offset = end
                copied = sum(end-start for start,end,_ in changed)
                if changed:
                    # Reuse the source-device staging allocation rather than
                    # allocate a new flat model on every optimizer step.
                    # Peer copies order source reuse; staged copies finish D2H first.
                    pack = self.source_packs.get(key)
                    if pack is None or pack.numel() < length:
                        with torch.inference_mode(False):
                            pack = torch.empty(length, device=source, dtype=dtype)
                        self.source_packs[key] = pack
                    packed = pack[:copied]
                    torch.cat([value.detach().reshape(-1)
                               for _,_,value in changed], out=packed)
                    # Usually all trainable weights change together. A
                    # deferred normalization scalar or a frozen parameter
                    # creates only one or two gaps in the packed layout.
                    # Transfer those contiguous runs directly into the
                    # replica, avoiding a full-sized temporary on GPU 1.
                    runs = []
                    for start,end,_ in changed:
                        if runs and runs[-1][1]==start:
                            runs[-1]=(runs[-1][0],end)
                        else:
                            runs.append((start,end))
                    copies.append((target,packed,runs))
                item_size = target.element_size()
                self.transferred_bytes += copied*item_size
                deferred = sum(value.numel() for name,value,_ in entries if name in defer_names)
                self.skipped_bytes += (length-copied-deferred)*item_size
                next_layouts[key] = (layout,versions)
            cached = self.views.get(key)
            if cached is None or cached[0] != layout:
                views = []
                offset = 0
                with torch.inference_mode(False), torch.no_grad():
                    for _, value, parameter in entries:
                        end = offset + value.numel()
                        # Disjoint slices of one flat allocation must not share
                        # an autograd version counter. A detached view still
                        # shares it: projecting either Gaussian log_sigma in
                        # place would invalidate unrelated saved linear weights.
                        # set_ attaches the storage to an independent tensor
                        # without allocating or copying its data.
                        replica = torch.empty(0, device=device, dtype=dtype).set_(
                            target.untyped_storage(), offset, value.shape
                        )
                        offset = end
                        if parameter and value.requires_grad:
                            replica.requires_grad_(True)
                        views.append(replica)
                cached = self.views[key] = (layout, tuple(views))
            # The bulk copies above write through the flat tensor, not
            # through the independent leaves. Explicitly mark exactly the
            # refreshed tensors as mutated, before any new forward begins.
            # This preserves autograd's protection against real mutations
            # while keeping the coalesced peer-transfer layout.
            if changed_indices:
                torch.autograd.graph.increment_version(
                    [cached[1][i] for i in changed_indices]
                )
            for (name, value, parameter), replica in zip(entries, cached[1]):
                if parameter and value.requires_grad:
                    replica.grad = None
                    if training:
                        pairs.append((value, replica))
                state[name] = replica
        # Every source pack now owns its snapshot. No later code reads
        # authoritative model storage. The primary can enqueue its forward
        # after the source-pack event while non-peer DMA is still in flight.
        try:
            if source_ready is not None:
                source_ready()
            with torch.no_grad():
                staged = _stage_non_peer_batch([(packed, device) for _, packed, _ in copies])
                for (target,packed,runs), source in zip(copies, staged):
                    cursor = 0
                    if len(runs)==1 or (len(runs)==2 and source is packed):
                        for start,end in runs:
                            target[start:end].copy_(
                                source[cursor:cursor+end-start],non_blocking=True)
                            cursor += end-start
                    else:
                        # Fragmented updates use one transfer followed by
                        # a local scatter, not one D2H fence per run.
                        received = source.to(device=device,non_blocking=True)
                        destinations,sources = [],[]
                        for start,end in runs:
                            destinations.append(target[start:end])
                            sources.append(received[cursor:cursor+end-start])
                            cursor += end-start
                        torch._foreach_copy_(destinations,sources)
        except BaseException:
            # Never report partially transferred replica state as current.
            self.invalidate()
            raise
        self.layouts.update(next_layouts)
        return state, pairs

    def pack_gradients(self,pairs,*,losses=None,loss_destination=None,
                       captured_gradients=None):
        """Coalesce participating gradients and an optional same-type loss tail.

        Append detached statistics directly to the gradient pack so the
        non-peer route does not fence the secondary a second time.
        Graph derivatives are read directly, never installed as mutable
        leaf gradients; the caller packs them before the next replay.
        """
        import torch

        groups = defaultdict(list)
        captured = (None if captured_gradients is None else
                    {id(parameter):grad for parameter,grad in captured_gradients})
        for original, replica in pairs:
            grad = replica.grad if captured is None else captured[id(replica)]
            if grad is not None:
                groups[(original.device, original.dtype, replica.device)].append(
                    (original, grad))
        packed_groups = []
        loss_group = None
        with torch.no_grad():
            for (destination,dtype,source),entries in groups.items():
                parts = [grad.detach().reshape(-1) for _,grad in entries]
                if (losses is not None and loss_group is None
                        and destination==loss_destination and losses.device==source
                        and losses.dtype==dtype and all(part.dtype==dtype for part in parts)):
                    loss_group = len(packed_groups)
                    parts.append(losses.detach().reshape(-1))
                packed = torch.cat(parts)
                packed_groups.append((destination,packed,tuple(
                    (original,grad.numel()) for original,grad in entries)))
            # The packed tensors now own the contributions. A captured
            # graph retains its own gradients separately for later replay.
            for _, replica in pairs:
                replica.grad = None
        return packed_groups if losses is None else (packed_groups,loss_group)

    def reduce(self, pairs, *, packed_groups=None):
        """Return only participating gradients to their authoritative leaves."""
        import torch

        if packed_groups is None:
            packed_groups = self.pack_gradients(pairs)
        with torch.no_grad():
            received = transfer_immutable_tensors(
                (source, destination) for destination, source, _ in packed_groups)
            for (_, _, entries), packed in zip(packed_groups, received):
                self.gradient_transfer_bytes += packed.numel()*packed.element_size()
                offset = 0
                accumulated, contributions = [], []
                for original, length in entries:
                    end = offset + length
                    part = packed[offset:end].view(original.shape)
                    offset = end
                    if original.grad is None:
                        if part.stride() != original.stride():
                            part = torch.empty_like(original).copy_(part)
                        original.grad = part
                    else:
                        accumulated.append(original.grad)
                        contributions.append(part)
                # Accumulate a dtype/device bucket in a multi-tensor operation
                # rather than dispatching one addition per parameter.
                if accumulated:
                    torch._foreach_add_(accumulated, contributions)


def secondary_row_count(groupmate_counts, share, *, work=None, alignment=1):
    """Choose a contiguous suffix by estimated encoding work, not row count.

    Each focal row and each actual group observation needs encoding. Keep
    shuffled order and retain at least one row on each device. The controller
    measures the resulting policy's complete optimizer throughput.
    """
    import numpy as np

    counts = np.asarray(groupmate_counts, dtype=np.int64)
    if counts.ndim != 1 or counts.size < 2 or not 0 < share < 100:
        return 0
    if work is None:
        work = 1 + np.maximum(counts, 0)
    else:
        work = np.asarray(work, dtype=np.float64)
        if work.shape != counts.shape or not np.all(np.isfinite(work) & (work > 0)):
            raise ValueError("Invalid estimated POCA row work.")
    cumulative = np.cumsum(work[::-1], dtype=np.float64)[:-1]
    total = float(work.sum())
    target = total * share / 100.0
    error = np.abs(cumulative-target)
    best = int(np.argmin(error)) + 1
    # Stable shard row counts improve graph reuse. Round toward the
    # closest aligned suffix only when the extra imbalance is negligible:
    # at most 1% of total work and 5% of the smaller shard's target.
    # Never borrow more work than the original unaligned choice.
    alignment = max(1, int(alignment))
    aligned = best // alignment * alignment
    if aligned and aligned != best:
        tolerance = min(0.01*total, 0.05*min(target, total-target))
        if error[aligned-1] <= error[best-1] + tolerance:
            return aligned
    return best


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
