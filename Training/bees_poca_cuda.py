"""Shared native POCA CUDA streams, graph capture and execution lifecycle."""

import time

from bees_native_policy_contract import _POLICY_DIMENSION_MASK_STATE
from bees_native_poca_optimizer import _poca_prepare_cuda_capturable_adam
from bees_poca_profiling import _poca_cuda_timing_begin, _poca_cuda_timing_end
from bees_poca_runtime_state import (
    _POCA_GROUP_BATCH_STATE, _POCA_TIMING_STATE, _poca_record_timing,
    poca_learner_optimization_options,
)


POCA_CUDA_GRAPH_FACTION_BUCKET_ROWS = 256
POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS = 32


def _poca_cuda_streams(count: int):
    """Reuse non-default CUDA streams for opt-in intra-minibatch parallelism."""

    import torch

    if count <= 0 or not torch.cuda.is_available():
        return ()
    pool = getattr(_POCA_TIMING_STATE, "stream_pool", None)
    if pool is None:
        pool = {}
        _POCA_TIMING_STATE.stream_pool = pool
    streams = pool.get(int(count))
    if streams is None:
        streams = tuple(torch.cuda.Stream() for _ in range(int(count)))
        pool[int(count)] = streams
    return streams


def _poca_remap_rows(rows, start: int, end: int):
    import numpy as np

    if rows is None:
        return None
    values = np.asarray(rows, dtype=np.int64)
    selected = values[(values >= start) & (values < end)]
    return selected - int(start)


def _poca_shard_faction_rows(rows, start: int, end: int):
    if rows is None:
        return None
    return {
        name: _poca_remap_rows(rows.get(name, ()), start, end)
        for name in ("bee", "human", "mixed")
    }


def _poca_prepare_parallel_max_agents(optimizer, groupmate_counts) -> None:
    """Advance POCA's running max-agent normalizer before parallel critic branches."""

    import numpy as np
    import torch

    body = getattr(getattr(optimizer, "critic", None), "network_body", None)
    current = getattr(body, "_current_max_agents", None)
    if current is None:
        return
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    batch_max = 1 + (int(counts.max()) if counts.size else 0)
    with torch.no_grad():
        candidate = current.new_tensor(batch_max)
        current.copy_(torch.maximum(current, candidate))


def _poca_parallel_forward(
    optimizer,
    current_obs,
    actions,
    act_masks,
    groupmate_obs,
    groupmate_actions,
    memories,
    value_memories,
    baseline_memories,
    cached,
):
    """Run one logical minibatch on independent CUDA streams without extra Adam steps."""

    # The factorized critic deliberately keeps value/baseline focal and group
    # features in one per-minibatch cache. Its compact group tensors also contain
    # only real rows, so they are not sliceable by dense minibatch ranges. The
    # legacy stream-shard/critic-overlap experiment therefore cannot preserve
    # factorized critic semantics. Fall back to the normal sequential forward
    # rather than racing the shared cache or slicing compact rows incorrectly.
    if getattr(optimizer, "_bees_factorized_poca", False):
        return None

    opts = poca_learner_optimization_options()
    if opts.stream_shards <= 1 and not opts.critic_baseline_overlap:
        return None

    import torch
    from bees_native_actor import NativeBeesActor, NativeBeesLogProbs
    if isinstance(optimizer.policy.actor, NativeBeesActor):
        ActionLogProbs = NativeBeesLogProbs
    else:
        from mlagents.trainers.torch_entities.action_log_probs import ActionLogProbs
    from bees_native_structure import (
        reset_training_faction_rows,
        set_training_faction_rows,
    )

    if (
        cached is None
        or not torch.cuda.is_available()
        or current_obs[0].device.type != "cuda"
        or memories
        or value_memories
        or baseline_memories
    ):
        return None

    batch_size = int(current_obs[0].shape[0])
    shard_count = min(int(opts.stream_shards), batch_size)
    if shard_count <= 0:
        return None

    ranges = []
    for shard in range(shard_count):
        start = (batch_size * shard) // shard_count
        end = (batch_size * (shard + 1)) // shard_count
        if end > start:
            ranges.append((start, end))
    if not ranges:
        return None

    overlap = bool(opts.critic_baseline_overlap)
    streams_per_shard = 3 if overlap else 1
    streams = _poca_cuda_streams(len(ranges) * streams_per_shard)
    if len(streams) != len(ranges) * streams_per_shard:
        return None

    full_valid_rows = getattr(_POCA_GROUP_BATCH_STATE, "valid_rows", None)
    full_encoded_cache = getattr(_POCA_GROUP_BATCH_STATE, "encoded_cache", None)
    full_dimension_mask = getattr(_POLICY_DIMENSION_MASK_STATE, "mask", None)
    full_freeze = bool(
        getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False)
    )
    faction_rows = cached.get("faction_rows")
    groupmate_counts = cached.get("groupmate_counts", ())
    _poca_prepare_parallel_max_agents(optimizer, groupmate_counts)

    default_stream = torch.cuda.current_stream()
    span_marker = _poca_cuda_timing_begin("parallel_forward")
    submit_started = time.perf_counter()

    actor_outputs = []
    value_outputs = []
    baseline_outputs = []

    def shard_obs(values, start, end):
        return [tensor[start:end] for tensor in values]

    def shard_group_obs(values, start, end):
        return [
            [tensor[start:end] for tensor in member]
            for member in values
        ]

    def shard_group_actions(values, start, end):
        return [value.slice(start, end) for value in values]

    def install_shard_context(start, end, encoded_cache, *, actor=False):
        if full_valid_rows is None:
            _POCA_GROUP_BATCH_STATE.valid_rows = None
        else:
            _POCA_GROUP_BATCH_STATE.valid_rows = [
                _poca_remap_rows(rows, start, end)
                for rows in full_valid_rows
            ]
        _POCA_GROUP_BATCH_STATE.encoded_cache = encoded_cache
        _POCA_GROUP_BATCH_STATE.freeze_max_agents = True
        if actor and full_dimension_mask is not None:
            _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask[start:end]
        return set_training_faction_rows(
            _poca_shard_faction_rows(faction_rows, start, end)
        )

    try:
        for shard_index, (start, end) in enumerate(ranges):
            obs = shard_obs(current_obs, start, end)
            group_obs = shard_group_obs(groupmate_obs, start, end)
            shard_actions = actions.slice(start, end)
            shard_masks = act_masks[start:end]
            shard_group_act = shard_group_actions(
                groupmate_actions,
                start,
                end,
            )

            if overlap:
                actor_stream = streams[shard_index * 3]
                critic_stream = streams[shard_index * 3 + 1]
                baseline_stream = streams[shard_index * 3 + 2]

                with torch.cuda.stream(actor_stream):
                    actor_stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        {},
                        actor=True,
                    )
                    try:
                        actor_marker = _poca_cuda_timing_begin(
                            "actor_get_stats"
                        )
                        actor_output = optimizer.policy.actor.get_stats(
                            obs,
                            shard_actions,
                            masks=shard_masks,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(actor_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                        _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask
                    actor_outputs.append(actor_output)

                with torch.cuda.stream(critic_stream):
                    critic_stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        {},
                    )
                    try:
                        critic_marker = _poca_cuda_timing_begin("critic_pass")
                        values, _ = optimizer.critic.critic_pass(
                            [obs] + group_obs,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(critic_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                    value_outputs.append(values)

                with torch.cuda.stream(baseline_stream):
                    baseline_stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        {},
                    )
                    try:
                        baseline_marker = _poca_cuda_timing_begin("baseline")
                        baselines, _ = optimizer.critic.baseline(
                            obs,
                            (group_obs, shard_group_act),
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(baseline_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                    baseline_outputs.append(baselines)
            else:
                stream = streams[shard_index]
                encoded_cache = {}
                with torch.cuda.stream(stream):
                    stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        encoded_cache,
                        actor=True,
                    )
                    try:
                        actor_marker = _poca_cuda_timing_begin(
                            "actor_get_stats"
                        )
                        actor_output = optimizer.policy.actor.get_stats(
                            obs,
                            shard_actions,
                            masks=shard_masks,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(actor_marker)
                        _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask

                        critic_marker = _poca_cuda_timing_begin("critic_pass")
                        values, _ = optimizer.critic.critic_pass(
                            [obs] + group_obs,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(critic_marker)

                        baseline_marker = _poca_cuda_timing_begin("baseline")
                        baselines, _ = optimizer.critic.baseline(
                            obs,
                            (group_obs, shard_group_act),
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(baseline_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                    actor_outputs.append(actor_output)
                    value_outputs.append(values)
                    baseline_outputs.append(baselines)

        _poca_record_timing(
            "parallel_forward_submit",
            time.perf_counter() - submit_started,
        )
        join_started = time.perf_counter()
        for stream in streams:
            default_stream.wait_stream(stream)
        _poca_cuda_timing_end(span_marker)
        _poca_record_timing(
            "parallel_forward_join",
            time.perf_counter() - join_started,
        )
        _POCA_TIMING_STATE.parallel_streams = streams

        def cat_optional(values):
            non_null = [value for value in values if value is not None]
            return torch.cat(non_null, dim=0) if non_null else None

        log_probs = ActionLogProbs(
            cat_optional(
                [output["log_probs"].continuous_tensor for output in actor_outputs]
            ),
            (
                [
                    torch.cat(parts, dim=0)
                    for parts in zip(
                        *[
                            output["log_probs"].discrete_list
                            for output in actor_outputs
                        ]
                    )
                ]
                if actor_outputs
                and actor_outputs[0]["log_probs"].discrete_list is not None
                else None
            ),
            (
                [
                    torch.cat(parts, dim=0)
                    for parts in zip(
                        *[
                            output["log_probs"].all_discrete_list
                            for output in actor_outputs
                        ]
                    )
                ]
                if actor_outputs
                and actor_outputs[0]["log_probs"].all_discrete_list is not None
                else None
            ),
        )
        entropy = torch.cat(
            [output["entropy"] for output in actor_outputs],
            dim=0,
        )
        values = {
            name: torch.cat(
                [output[name] for output in value_outputs],
                dim=0,
            )
            for name in value_outputs[0]
        }
        baselines = {
            name: torch.cat(
                [output[name] for output in baseline_outputs],
                dim=0,
            )
            for name in baseline_outputs[0]
        }
        return log_probs, entropy, values, baselines
    finally:
        _POCA_GROUP_BATCH_STATE.valid_rows = full_valid_rows
        _POCA_GROUP_BATCH_STATE.encoded_cache = full_encoded_cache
        _POCA_GROUP_BATCH_STATE.freeze_max_agents = full_freeze
        _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask


def _poca_cuda_graph_minibatch_eligible(cached) -> bool:
    """Require all conditionally executed faction actor parameters to participate."""

    if not poca_learner_optimization_options().cuda_graphs or cached is None:
        return False
    rows = cached.get("faction_rows")
    if not isinstance(rows, dict):
        return False
    bee = len(rows.get("bee", ()))
    human = len(rows.get("human", ()))
    mixed = len(rows.get("mixed", ()))
    return bool((bee or mixed) and (human or mixed))


def _poca_cuda_graph_bucket(value: int, quantum: int, maximum: int) -> int:
    value = max(0, int(value))
    if value == 0:
        return 0
    return min(
        int(maximum),
        ((value + int(quantum) - 1) // int(quantum)) * int(quantum),
    )


def _poca_build_faction_cuda_graph_plan(cached, reference):
    import numpy as np
    import torch

    rows = cached.get("faction_rows") if cached is not None else None
    if not isinstance(rows, dict):
        return None, None
    batch_size = int(reference.shape[0])
    plan = {"batch_size": batch_size}
    signature = []
    for name in ("bee", "human", "mixed"):
        values = np.asarray(rows.get(name, ()), dtype=np.int64)
        count = int(values.size)
        if count <= 0:
            plan[name] = None
            signature.append(0)
            continue
        bucket = _poca_cuda_graph_bucket(
            count,
            POCA_CUDA_GRAPH_FACTION_BUCKET_ROWS,
            batch_size,
        )
        padded = np.full(bucket, batch_size, dtype=np.int64)
        padded[:count] = values
        mask = np.zeros((bucket, 1), dtype=np.float32)
        mask[:count, 0] = 1.0
        plan[name] = {
            "indices": torch.as_tensor(
                padded,
                dtype=torch.long,
                device=reference.device,
            ),
            "mask": reference.new_tensor(mask),
            "bucket": bucket,
        }
        signature.append(bucket)
    return plan, tuple(signature)


def _poca_build_group_cuda_graph_plan(groupmate_counts, group_count, reference):
    import numpy as np
    import torch

    counts = np.asarray(groupmate_counts, dtype=np.int32)
    batch_size = int(reference.shape[0])
    if counts.ndim != 1 or int(counts.shape[0]) != batch_size:
        return None, None
    if int(group_count) <= 0:
        return {"group_count": 0, "positions": ()}, ()

    positions = []
    signature = []
    for position in range(int(group_count)):
        rows = np.flatnonzero(counts > position).astype(
            np.int64,
            copy=False,
        )
        count = int(rows.size)
        if count <= 0:
            return None, None
        bucket = _poca_cuda_graph_bucket(
            count,
            POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS,
            batch_size,
        )
        padded = np.zeros(bucket, dtype=np.int64)
        padded[:count] = rows
        mask = np.zeros((bucket, 1), dtype=np.float32)
        mask[:count, 0] = 1.0
        positions.append(
            {
                "indices": torch.as_tensor(
                    padded,
                    dtype=torch.long,
                    device=reference.device,
                ),
                "mask": reference.new_tensor(mask),
                "bucket": bucket,
            }
        )
        signature.append(bucket)
    return {
        "group_count": int(group_count),
        "positions": tuple(positions),
    }, tuple(signature)


def _poca_copy_cuda_graph_plan(target, source) -> None:
    if target is None or source is None:
        return
    for name in ("bee", "human", "mixed"):
        target_entry = target.get(name)
        source_entry = source.get(name)
        if target_entry is None or source_entry is None:
            continue
        target_entry["indices"].copy_(source_entry["indices"])
        target_entry["mask"].copy_(source_entry["mask"])


def _poca_copy_group_cuda_graph_plan(target, source) -> None:
    if target is None or source is None:
        return
    for target_entry, source_entry in zip(
        target["positions"],
        source["positions"],
    ):
        target_entry["indices"].copy_(source_entry["indices"])
        target_entry["mask"].copy_(source_entry["mask"])


def _poca_copy_agent_action(target, source) -> None:
    if target.continuous_tensor is not None:
        target.continuous_tensor.copy_(source.continuous_tensor)
    for target_branch, source_branch in zip(
        target.discrete_list,
        source.discrete_list,
    ):
        target_branch.copy_(source_branch)


def _poca_full_cuda_graph_signature(
    cached,
    current_obs,
    groupmate_obs,
    actions,
    faction_signature,
    group_signature,
    decay_lr,
    decay_eps,
    decay_bet,
    optimizer,
):
    slot_limits = cached.get("slot_limits", {}) if cached is not None else {}
    return (
        tuple(
            (tuple(tensor.shape), str(tensor.dtype))
            for tensor in current_obs
        ),
        int(len(groupmate_obs)),
        tuple(
            tuple(tensor.shape)
            for member in groupmate_obs
            for tensor in member
        ),
        tuple(actions.continuous_tensor.shape),
        tuple(
            tuple(branch.shape)
            for branch in actions.discrete_list
        ),
        tuple(faction_signature),
        tuple(group_signature),
        tuple(
            (str(name), int(value))
            for name, value in sorted(slot_limits.items())
        ),
        tuple(float(group["lr"]) for group in optimizer.param_groups),
        float(decay_lr),
        float(decay_eps),
        float(decay_bet),
    )


def _poca_copy_full_cuda_graph_inputs(static, live) -> None:
    import torch

    with torch.no_grad():
        for target, source in zip(
            static["current_obs"],
            live["current_obs"],
        ):
            target.copy_(source)
        for target_member, source_member in zip(
            static["groupmate_obs"],
            live["groupmate_obs"],
        ):
            for target, source in zip(target_member, source_member):
                target.copy_(source)
        _poca_copy_agent_action(static["actions"], live["actions"])
        for target, source in zip(
            static["groupmate_actions"],
            live["groupmate_actions"],
        ):
            _poca_copy_agent_action(target, source)
        static["act_masks"].copy_(live["act_masks"])
        static["old_log_probs"].copy_(live["old_log_probs"])
        static["loss_masks"].copy_(live["loss_masks"])
        static["advantages"].copy_(live["advantages"])
        for name in static["returns"]:
            static["returns"][name].copy_(live["returns"][name])
            static["old_values"][name].copy_(live["old_values"][name])
            static["old_baselines"][name].copy_(
                live["old_baselines"][name]
            )
        static["dimension_mask"].copy_(live["dimension_mask"])
        static["sample_weights"].copy_(live["sample_weights"])
        _poca_copy_cuda_graph_plan(
            static["faction_plan"],
            live["faction_plan"],
        )
        _poca_copy_group_cuda_graph_plan(
            static["group_plan"],
            live["group_plan"],
        )


def _poca_release_full_cuda_graph(optimizer) -> None:
    if optimizer is None:
        return
    optimizer._bees_full_cuda_graph_state = None
    optimizer._bees_full_cuda_graph_managed = False


def _poca_full_cuda_graph_update(
    poca_optimizer,
    *,
    cached,
    current_obs,
    groupmate_obs,
    actions,
    groupmate_actions,
    act_masks,
    returns,
    old_values,
    old_baseline_values,
    old_log_probs,
    loss_masks,
    advantages,
    decay_lr,
    decay_eps,
    decay_bet,
):
    opts = poca_learner_optimization_options()
    optimizer = poca_optimizer.optimizer
    if not opts.cuda_graphs:
        return None
    existing_state = getattr(
        optimizer,
        "_bees_full_cuda_graph_state",
        None,
    )
    if getattr(optimizer, "_bees_full_cuda_graph_disabled", False):
        optimizer._bees_full_cuda_graph_managed = False
        return None
    optimizer._bees_full_cuda_graph_managed = False

    import torch
    from bees_native_structure import (
        reset_training_faction_graph_plan,
        set_training_faction_graph_plan,
    )

    if (
        cached is None
        or not torch.cuda.is_available()
        or opts.stream_shards != 1
        or opts.critic_baseline_overlap
        or not current_obs
        or current_obs[0].device.type != "cuda"
        or not _poca_cuda_graph_minibatch_eligible(cached)
    ):
        if (
            existing_state is not None
            and existing_state.get("graph") is not None
        ):
            _poca_release_full_cuda_graph(optimizer)
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return None

    dimension_mask = getattr(
        _POLICY_DIMENSION_MASK_STATE,
        "mask",
        None,
    )
    sample_weights = getattr(
        _POLICY_DIMENSION_MASK_STATE,
        "sample_weights",
        None,
    )
    if (
        dimension_mask is None
        or sample_weights is None
        or dimension_mask.device.type != "cuda"
        or sample_weights.device.type != "cuda"
    ):
        if (
            existing_state is not None
            and existing_state.get("graph") is not None
        ):
            _poca_release_full_cuda_graph(optimizer)
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return None

    faction_plan, faction_signature = (
        _poca_build_faction_cuda_graph_plan(
            cached,
            current_obs[0],
        )
    )
    group_plan, group_signature = (
        _poca_build_group_cuda_graph_plan(
            cached.get("groupmate_counts"),
            len(groupmate_obs),
            current_obs[0],
        )
    )
    if (
        faction_plan is None
        or faction_signature is None
        or group_plan is None
        or group_signature is None
    ):
        if (
            existing_state is not None
            and existing_state.get("graph") is not None
        ):
            _poca_release_full_cuda_graph(optimizer)
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return None

    signature = _poca_full_cuda_graph_signature(
        cached,
        current_obs,
        groupmate_obs,
        actions,
        faction_signature,
        group_signature,
        decay_lr,
        decay_eps,
        decay_bet,
        optimizer,
    )
    state = getattr(
        optimizer,
        "_bees_full_cuda_graph_state",
        None,
    )
    if state is None:
        state = {
            "graph": None,
            "signature": None,
            "static": None,
            "outputs": None,
            "grads": None,
            "capture_stream": torch.cuda.Stream(),
            "capture_warmed": False,
            "candidate_signature": None,
            "candidate_hits": 0,
        }
        optimizer._bees_full_cuda_graph_state = state

    trainable = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
        if parameter.requires_grad
    ]
    # Adam has no optimizer state for unused POCA modules (for example,
    # groupmate-only paths when every episode is 1v1). Require state only
    # for parameters that actually participated in the preceding backward.
    active = [
        parameter for parameter in trainable
        if parameter.grad is not None
    ]
    if not active or any(
        not optimizer.state.get(parameter) for parameter in active
    ):
        _POCA_TIMING_STATE.graph_warmups = int(
            getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
        ) + 1
        return None

    live = {
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "actions": actions,
        "groupmate_actions": groupmate_actions,
        "act_masks": act_masks,
        "returns": returns,
        "old_values": old_values,
        "old_baselines": old_baseline_values,
        "old_log_probs": old_log_probs,
        "loss_masks": loss_masks,
        "advantages": advantages,
        "dimension_mask": dimension_mask,
        "sample_weights": sample_weights,
        "faction_plan": faction_plan,
        "group_plan": group_plan,
    }

    if state["graph"] is not None:
        if state["signature"] != signature:
            # An obsolete graph pins VRAM even when nothing can replay it.
            # Stop trying full-graph capture for this PPO update.
            _poca_release_full_cuda_graph(optimizer)
            optimizer._bees_full_cuda_graph_disabled = True
            _POCA_TIMING_STATE.graph_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_skips", 0)
            ) + 1
            _POCA_TIMING_STATE.graph_layout_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_layout_skips", 0)
            ) + 1
            return None
        optimizer._bees_full_cuda_graph_managed = True
        copy_started = time.perf_counter()
        _poca_copy_full_cuda_graph_inputs(state["static"], live)
        _poca_record_timing(
            "cuda_graph_input_copy",
            time.perf_counter() - copy_started,
        )
        replay_started = time.perf_counter()
        state["graph"].replay()
        _POCA_TIMING_STATE.graph_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_replays", 0)
        ) + 1
        _POCA_TIMING_STATE.graph_full_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_full_replays", 0)
        ) + 1
        _poca_record_timing(
            "cuda_graph_replay_submit",
            time.perf_counter() - replay_started,
        )
        policy_loss, value_loss, baseline_loss = state["outputs"]
        return {
            "Losses/Policy Loss": torch.abs(policy_loss).detach().clone(),
            "Losses/Value Loss": value_loss.detach().clone(),
            "Losses/Baseline Loss": baseline_loss.detach().clone(),
            "Policy/Learning Rate": decay_lr,
            "Policy/Epsilon": decay_eps,
            "Policy/Beta": decay_bet,
        }

    # Avoid pinning a large graph allocation when the current workload already
    # leaves too little physical VRAM headroom. Release only unused allocator
    # blocks first, then ask the CUDA driver for true physical free VRAM. On
    # Windows/WDDM, reserved virtual memory must not be added to driver-free
    # memory because it can exceed physical VRAM. Active tensors remain intact.
    # This is memory-based rather than ship-count based; any 1-64 workload
    # remains valid and falls back to eager PPO.
    device_index = current_obs[0].device.index
    if device_index is None:
        device_index = torch.cuda.current_device()
    device_index = int(device_index)
    # A repeated empty_cache() on each of 48 minibatches can force WDDM
    # allocator churn precisely when graph capture is already memory-limited.
    # Probe a fresh driver-free budget once per PPO update, then reuse it.
    if not getattr(optimizer, "_bees_graph_cache_trimmed", False):
        torch.cuda.empty_cache()
        optimizer._bees_graph_cache_trimmed = True
    free_bytes, _total_bytes = torch.cuda.mem_get_info(device_index)
    if int(free_bytes) < 768 * 1024 * 1024:
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        _POCA_TIMING_STATE.graph_memory_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_memory_skips", 0)
        ) + 1
        return None

    # Once a full graph has sufficient physical headroom, keep all its warmup
    # and capture steps on the same optimizer ownership path. Do not create
    # a separate Adam-only graph whose private pool would compete for VRAM.
    optimizer._bees_full_cuda_graph_managed = True

    # A full graph has to remain useful long enough to repay its capture
    # cost and pinned private pool. Observe the same bucketed layout twice
    # before warming it; eager steps continue meanwhile.
    if state["candidate_signature"] != signature:
        state["candidate_signature"] = signature
        state["candidate_hits"] = 1
        state["capture_warmed"] = False
        return None
    state["candidate_hits"] += 1

    # Do not synthesize zero gradients for inactive parameters. Doing so
    # would change Adam's momentum, step counters, and checkpoint lineage.
    _poca_prepare_cuda_capturable_adam(optimizer)

    static = live
    previous_group_plan = getattr(
        _POCA_GROUP_BATCH_STATE,
        "graph_plan",
        None,
    )
    previous_cache = getattr(
        _POCA_GROUP_BATCH_STATE,
        "encoded_cache",
        None,
    )
    previous_dedup = getattr(
        _POCA_GROUP_BATCH_STATE,
        "dedup_plan",
        None,
    )
    previous_dimension_mask = dimension_mask
    previous_sample_weights = sample_weights

    def graph_body(*, optimizer_step: bool):
        optimizer.zero_grad(set_to_none=False)
        # The padded faction indices are local to the actor's minibatch.
        # Never apply them to MA-POCA critic/baseline encodings, which may
        # invoke the same shared encoder with different row counts.
        faction_token = set_training_faction_graph_plan(
            static["faction_plan"]
        )
        try:
            run_out = poca_optimizer.policy.actor.get_stats(
                static["current_obs"],
                static["actions"],
                masks=static["act_masks"],
                memories=[],
                sequence_length=poca_optimizer.policy.sequence_length,
            )
        finally:
            reset_training_faction_graph_plan(faction_token)
        log_probs = run_out["log_probs"].flatten()
        entropy = run_out["entropy"]
        values, _ = poca_optimizer.critic.critic_pass(
            [static["current_obs"]] + static["groupmate_obs"],
            memories=[],
            sequence_length=poca_optimizer.policy.sequence_length,
        )
        baselines, _ = poca_optimizer.critic.baseline(
            static["current_obs"],
            (
                static["groupmate_obs"],
                static["groupmate_actions"],
            ),
            memories=[],
            sequence_length=poca_optimizer.policy.sequence_length,
        )
        from bees_native_actor import NativeBeesActor
        if isinstance(poca_optimizer.policy.actor, NativeBeesActor):
            from bees_native_poca_optimizer import (
                native_poca_policy_loss, native_poca_value_loss, native_poca_weighted_mean,
            )

            baseline_loss, _ = native_poca_value_loss(
                baselines, static["old_baselines"], static["returns"], decay_eps,
                static["loss_masks"], static["sample_weights"],
            )
            value_loss, _ = native_poca_value_loss(
                values, static["old_values"], static["returns"], decay_eps,
                static["loss_masks"], static["sample_weights"],
            )
            policy_loss, _ = native_poca_policy_loss(
                static["advantages"], log_probs, static["old_log_probs"],
                static["loss_masks"], decay_eps, static["dimension_mask"],
                static["sample_weights"],
            )
            entropy_mean, _ = native_poca_weighted_mean(
                entropy, static["loss_masks"], static["sample_weights"],
            )
        else:
            from mlagents.trainers.torch_entities.utils import ModelUtils

            baseline_loss = ModelUtils.trust_region_value_loss(
                baselines, static["old_baselines"], static["returns"], decay_eps,
                static["loss_masks"],
            )
            value_loss = ModelUtils.trust_region_value_loss(
                values, static["old_values"], static["returns"], decay_eps,
                static["loss_masks"],
            )
            policy_loss = ModelUtils.trust_region_policy_loss(
                static["advantages"], log_probs, static["old_log_probs"],
                static["loss_masks"], decay_eps,
            )
            entropy_mean = ModelUtils.masked_mean(entropy, static["loss_masks"])
        loss = policy_loss + 0.5 * (value_loss + 0.5 * baseline_loss) - decay_bet * entropy_mean
        loss.backward()
        if optimizer_step:
            optimizer.step()
        return policy_loss, value_loss, baseline_loss

    capture_started = time.perf_counter()
    try:
        _POCA_GROUP_BATCH_STATE.graph_plan = static["group_plan"]
        _POCA_GROUP_BATCH_STATE.encoded_cache = {}
        _POCA_GROUP_BATCH_STATE.dedup_plan = None
        _POLICY_DIMENSION_MASK_STATE.mask = static["dimension_mask"]
        _POLICY_DIMENSION_MASK_STATE.sample_weights = static[
            "sample_weights"
        ]

        capture_stream = state["capture_stream"]
        if not state["capture_warmed"]:
            # PyTorch warms graph workloads on the same side stream before
            # capture so cuBLAS/cuDNN/workspace initialization happens outside
            # cudaStreamBeginCapture. Do the exact graph-safe forward/backward
            # path once, but deliberately do not step Adam; the enclosing eager
            # PPO path will apply this minibatch's one real optimizer step.
            torch.cuda.synchronize()
            with torch.cuda.stream(capture_stream):
                graph_body(optimizer_step=False)
            capture_stream.synchronize()
            optimizer.zero_grad(set_to_none=False)
            state["capture_warmed"] = True
            _POCA_TIMING_STATE.graph_warmups = int(
                getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
            ) + 1
            return None

        torch.cuda.synchronize()
        graph = torch.cuda.CUDAGraph()
        with torch.cuda.graph(
            graph,
            stream=capture_stream,
            capture_error_mode="thread_local",
        ):
            policy_loss, value_loss, baseline_loss = graph_body(
                optimizer_step=True
            )
    finally:
        _POCA_GROUP_BATCH_STATE.graph_plan = previous_group_plan
        _POCA_GROUP_BATCH_STATE.encoded_cache = previous_cache
        _POCA_GROUP_BATCH_STATE.dedup_plan = previous_dedup
        _POLICY_DIMENSION_MASK_STATE.mask = previous_dimension_mask
        _POLICY_DIMENSION_MASK_STATE.sample_weights = previous_sample_weights

    state["graph"] = graph
    state["signature"] = signature
    state["static"] = static
    state["outputs"] = (
        policy_loss,
        value_loss,
        baseline_loss,
    )
    state["grads"] = tuple(
        parameter.grad
        for parameter in trainable
    )
    _POCA_TIMING_STATE.graph_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_captures", 0)
    ) + 1
    _POCA_TIMING_STATE.graph_full_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_full_captures", 0)
    ) + 1
    _poca_record_timing(
        "cuda_graph_capture",
        time.perf_counter() - capture_started,
    )
    return {
        "Losses/Policy Loss": torch.abs(policy_loss).detach().clone(),
        "Losses/Value Loss": value_loss.detach().clone(),
        "Losses/Baseline Loss": baseline_loss.detach().clone(),
        "Policy/Learning Rate": decay_lr,
        "Policy/Epsilon": decay_eps,
        "Policy/Beta": decay_bet,
    }
