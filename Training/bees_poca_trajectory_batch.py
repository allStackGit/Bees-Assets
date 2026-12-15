"""Shared batched trajectory evaluation and native learner bookkeeping."""

import time

from bees_native_policy_contract import BEES_OBSERVATION_SIZE
from bees_native_poca_buffer import (
    NativePocaBuffer,
    merge_native_poca_buffers as _merge_agent_buffers,
    build_native_poca_bootstrap_buffer as _build_poca_next_observation_buffer,
)
from bees_poca_runtime_state import (
    _POCA_GROUP_BATCH_STATE, _poca_bounded_observation_tensor, _poca_cpu_tensor,
    _poca_groupmate_valid_row_indices, poca_empty_host_tensor,
)
from bees_poca_tensor_cache import _poca_groupmate_counts, _structured_training_slot_limits
from bees_poca_profiling import _record_poca_trajectory_batch_timing
from bees_learner_stall_diagnostics import learner_stage


def _complete_poca_trajectory(
    trainer, trajectory, buffer, values, baselines, next_values, prepared_returns=None,
):
    complete = getattr(trainer, "complete_trajectory", None)
    if complete is None:
        # Legacy trainers retain their original bookkeeping.
        from bees_mlagents_ppo_compat import _complete_poca_trajectory as legacy_complete
        return legacy_complete(
            trainer, trajectory, buffer, values, baselines, next_values,
            prepared_returns=prepared_returns,
        )
    if prepared_returns is None:
        return complete(trajectory, buffer, values, baselines, next_values)
    return complete(
        trajectory, buffer, values, baselines, next_values,
        prepared_returns=prepared_returns,
    )


def _poca_packed_group_obs_tensors(field, counts, shape, device):
    """Transfer bounded groups of real observation rows in one device copy."""
    import numpy as np
    import torch

    # Bound temporary host and device storage independently of the number
    # of groupmates. A single position can use the ordinary path instead.
    max_bytes = 128 * 1024 * 1024
    row_bytes = int(np.prod(shape, dtype=np.int64)) * np.dtype(np.float32).itemsize
    if row_bytes <= 0:
        return None
    max_rows = max_bytes // row_bytes
    size = len(counts)
    positions = int(counts.max()) if size else 0
    if positions < 2 or max_rows < size * 2:
        return None
    result = []
    position = 0
    while position < positions:
        selected = []
        total = 0
        while position + len(selected) < positions:
            slot = position + len(selected)
            rows = np.flatnonzero(counts > slot).astype(np.int64, copy=False)
            if selected and total + len(rows) > max_rows:
                break
            selected.append(rows)
            total += len(rows)
        # Fill pinned storage directly for CUDA transfers. The transfer stays
        # on the critic's current stream, and PyTorch tracks the host allocation
        # until the asynchronous copy completes.
        host = None
        if torch.device(device).type == "cuda":
            host = poca_empty_host_tensor((total, *shape), torch.float32, pin_memory=True)
            packed = host.numpy()
        else:
            packed = np.empty((total, *shape), dtype=np.float32)
        offset = 0
        for slot, rows in enumerate(selected, position):
            end = offset + len(rows)
            values = [
                np.asarray(field[int(row)][slot], dtype=np.float32) for row in rows
            ]
            try:
                np.stack(values, axis=0, out=packed[offset:end])
            except TypeError:
                # NumPy versions without stack(out=...) still validate the
                # source shape before copying into the bounded allocation.
                packed[offset:end] = np.stack(values, axis=0)
            offset = end
        values = (host.to(device=device, non_blocking=host.is_pinned())
                  if host is not None else torch.as_tensor(packed, device=device))
        all_full = all(len(rows) == size for rows in selected)
        indices = (None if all_full else
                   torch.as_tensor(np.concatenate(selected), dtype=torch.long, device=device))
        offset = 0
        for rows in selected:
            end = offset + len(rows)
            part = values[offset:end]
            if len(rows) == size:
                # A view would keep the entire packed chunk alive when
                # other positions need separate padded allocations.
                result.append([part if all_full else part.clone()])
            else:
                padded = torch.full(
                    (size, *shape), float("nan"), dtype=values.dtype, device=device,
                )
                padded.index_copy_(0, indices[offset:end], part)
                result.append([padded])
            offset = end
        position += len(selected)
    return result


def _poca_group_obs_tensors_from_buffer(
    policy,
    buffer,
    counts,
    device,
    *,
    factorized: bool = False,
):
    """Create group tensors for trajectory value evaluation.

    Factorized POCA transfers only real compact critic rows. Generic POCA keeps
    stock-equivalent NaN-padded full observations.
    """

    import numpy as np
    import torch
    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(buffer, NativePocaBuffer):
        get_group_field = lambda index: buffer[(
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )]
    else:
        from mlagents.trainers.trajectory import GroupObsUtil
        get_group_field = lambda index: buffer[GroupObsUtil.get_name_at(index)]

    counts = np.asarray(counts, dtype=np.int32)
    batch_size = int(counts.shape[0])
    max_groupmates = int(counts.max()) if counts.size else 0
    if max_groupmates <= 0:
        return []

    if (not factorized and len(policy.behavior_spec.observation_specs) == 1 and
            torch.device(device).type == "cuda"):
        packed = _poca_packed_group_obs_tensors(
            get_group_field(0), counts,
            tuple(policy.behavior_spec.observation_specs[0].shape), device,
        )
        if packed is not None:
            return packed

    separated = []
    for obs_index, spec in enumerate(policy.behavior_spec.observation_specs):
        field = get_group_field(obs_index)
        positions = []
        for position in range(max_groupmates):
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if valid_rows.size == 0:
                continue
            compact = np.stack(
                [
                    np.asarray(
                        field[int(row)][position],
                        dtype=np.float32,
                    )
                    for row in valid_rows
                ],
                axis=0,
            )
            if factorized:
                from bees_mlagents_factorized_poca import (
                    compact_group_observation_numpy,
                )

                compact = compact_group_observation_numpy(compact)
            compact_tensor = torch.as_tensor(
                np.ascontiguousarray(compact),
                dtype=torch.float32,
                device=device,
            )
            if factorized:
                positions.append(compact_tensor)
                continue
            if valid_rows.size == batch_size:
                # Every sample has this groupmate position, so the compact
                # row order already matches the dense POCA batch. Avoid a
                # same-sized NaN allocation and identity index_copy_.
                positions.append(compact_tensor)
                continue

            padded = torch.full(
                (batch_size, *tuple(spec.shape)),
                float("nan"),
                dtype=torch.float32,
                device=device,
            )
            padded.index_copy_(
                0,
                torch.as_tensor(
                    valid_rows,
                    dtype=torch.long,
                    device=device,
                ),
                compact_tensor,
            )
            positions.append(padded)
        separated.append(positions)

    return [
        [separated[obs_index][position] for obs_index in range(len(separated))]
        for position in range(max_groupmates)
    ]


def _evaluate_poca_trajectory_batch(
    trainer, merged, trajectories, current_observations_cpu, current_observations_device,
):
    """Evaluate feed-forward POCA value, baseline and bootstrap targets in batches."""

    import torch
    from bees_native_structure import (
        reset_training_slot_limits,
        set_training_slot_limits,
    )
    if trainer.policy.use_recurrent:
        raise RuntimeError(
            "Batched Bees POCA trajectory evaluation requires a feed-forward policy."
        )

    n_obs = len(trainer.policy.behavior_spec.observation_specs)
    next_buffer = _build_poca_next_observation_buffer(trajectories, n_obs)
    factorized_poca = bool(
        getattr(trainer.optimizer, "_bees_factorized_poca", False)
    )
    slot_limits = _structured_training_slot_limits(
        trainer.policy,
        merged,
        extra_observations=[
            trajectory.next_obs
            for trajectory in trajectories
        ],
        include_group_observations=not factorized_poca,
        current_observations_cpu=current_observations_cpu,
    )
    slot_token = set_training_slot_limits(slot_limits)
    try:
        with torch.no_grad():
            with learner_stage("trajectory.current_observations"):
                current_obs = [current_observations_device]
            current_counts = _poca_groupmate_counts(
                trainer.policy,
                merged,
                merged.num_experiences,
            )
            groupmate_obs = _poca_group_obs_tensors_from_buffer(
                trainer.policy,
                merged,
                current_counts,
                current_obs[0].device,
                factorized=factorized_poca,
            )
            from bees_native_poca_optimizer import (
                native_poca_group_actions_from_buffer,
            )

            groupmate_actions = native_poca_group_actions_from_buffer(merged)
            current_valid_rows = (
                _poca_groupmate_valid_row_indices(current_counts)
            )
            _POCA_GROUP_BATCH_STATE.valid_rows = current_valid_rows
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            all_obs = [current_obs] + groupmate_obs
            with learner_stage("trajectory.critic_current"):
                value_estimates, _ = trainer.optimizer.critic.critic_pass(
                    all_obs,
                    memories=None,
                    sequence_length=merged.num_experiences,
                )
            with learner_stage("trajectory.critic_baseline"):
                baseline_estimates, _ = trainer.optimizer.critic.baseline(
                    current_obs,
                    (groupmate_obs, groupmate_actions),
                    memories=None,
                    sequence_length=merged.num_experiences,
                )

            with learner_stage("trajectory.bootstrap_observations"):
                next_obs = []
                for field, spec in zip(
                    next_buffer.observation_fields(n_obs),
                    trainer.policy.behavior_spec.observation_specs,
                ):
                    bootstrap_cpu = _poca_bounded_observation_tensor(
                        field, spec.shape, pin_memory=current_obs[0].device.type == "cuda",
                    )
                    # Keep the transfer on the critic's current stream. The
                    # pinned allocator tracks the copy before recycling it.
                    next_obs.append(bootstrap_cpu.to(
                        device=current_obs[0].device,
                        non_blocking=bootstrap_cpu.is_pinned(),
                    ))
            next_counts = _poca_groupmate_counts(
                trainer.policy,
                next_buffer,
                next_buffer.num_experiences,
            )
            next_groupmate_obs = _poca_group_obs_tensors_from_buffer(
                trainer.policy,
                next_buffer,
                next_counts,
                next_obs[0].device,
                factorized=factorized_poca,
            )
            next_valid_rows = (
                _poca_groupmate_valid_row_indices(next_counts)
            )
            _POCA_GROUP_BATCH_STATE.valid_rows = next_valid_rows
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            with learner_stage("trajectory.critic_bootstrap"):
                next_value_estimates, _ = trainer.optimizer.critic.critic_pass(
                    [next_obs] + next_groupmate_obs,
                    memories=None,
                    sequence_length=next_buffer.num_experiences,
                )
    finally:
        reset_training_slot_limits(slot_token)
        _POCA_GROUP_BATCH_STATE.valid_rows = None
        _POCA_GROUP_BATCH_STATE.encoded_cache = None

    from bees_native_poca_optimizer import native_poca_detached_numpy_fields

    return native_poca_detached_numpy_fields(
        value_estimates, baseline_estimates, next_value_estimates,
    )


def _process_prepared_poca_trajectory_batch(trainer, trajectories, buffers):
    """Finish a CPU-materialized trajectory batch once the learner model is available."""

    import numpy as np
    from bees_native_poca_buffer import NativePocaBuffer
    batch_started = time.perf_counter()
    prepare_started = batch_started
    with learner_stage("trajectory.merge_and_normalize"):
        merged = _merge_agent_buffers(buffers)
        merged_experiences = merged.num_experiences
        with learner_stage("trajectory.observations.copy"):
            # Both structured actor and stock POCA critic normalize the same
            # observations. Reuse one bounded CPU copy instead of repeatedly
            # materializing this ~2,048 x 7,743 field with to_ndarray().
            if isinstance(merged, NativePocaBuffer):
                observation_field = merged.observation_fields(1)[0]
            else:
                from mlagents.trainers.trajectory import ObsUtil

                observation_field = ObsUtil.from_buffer(merged, 1)[0]
            stage_observations = getattr(trainer, "stage_observations", None)
            staged = None
            if isinstance(merged, NativePocaBuffer):
                if stage_observations is not None:
                    staged = stage_observations(trajectories, buffers)
                else:
                    update_buffer = getattr(trainer, "update_buffer", None)
                    if (isinstance(update_buffer, NativePocaBuffer) and
                        trainer.should_still_train and not trainer.policy.use_recurrent and
                        trainer.get_step + merged_experiences <= trainer.get_max_steps):
                        staged = update_buffer.stage_observations(buffers)
            if staged is None:
                current_observations_cpu = _poca_bounded_observation_tensor(
                    observation_field,
                    (BEES_OBSERVATION_SIZE,),
                )
            else:
                import torch

                if staged.shape != (merged_experiences, BEES_OBSERVATION_SIZE):
                    raise ValueError("native POCA staged observation shape changed")
                current_observations_cpu = _poca_cpu_tensor(staged, torch.float32)
        # Normalization and value inference consume the same observations.
        # The staged field belongs to the update buffer and remains alive
        # until the round is consumed. Its pinned rows can be copied on the
        # current device stream without blocking the learner's host thread.
        with learner_stage("trajectory.current_observations"):
            from bees_native_policy_contract import default_device

            current_observations_device = current_observations_cpu.to(
                device=default_device(),
                non_blocking=(staged is not None and current_observations_cpu.is_pinned()),
            )
        if trainer.is_training:
            actor_vector = (
                trainer.policy.actor.network_body
                .observation_encoder.vector_input
            )
            critic_vector = (
                trainer.optimizer.critic.network_body
                .observation_encoder.vector_input
            )
            for vector, stage in (
                (actor_vector, "trajectory.normalization.actor"),
                (critic_vector, "trajectory.normalization.critic"),
            ):
                with learner_stage(stage):
                    normalizer = vector.normalizer
                    values = current_observations_cpu
                    if normalizer is not None:
                        if (current_observations_device.device == normalizer.running_mean.device and
                                current_observations_device.dtype == normalizer.running_mean.dtype):
                            values = current_observations_device
                        values = values.to(
                            device=normalizer.running_mean.device,
                            dtype=normalizer.running_mean.dtype,
                        )
                    vector.update_normalization(values)
    prepare_seconds = time.perf_counter() - prepare_started

    evaluate_started = time.perf_counter()
    with learner_stage("trajectory.value_evaluation"):
        values, baselines, next_values = _evaluate_poca_trajectory_batch(
            trainer,
            merged,
            trajectories,
            current_observations_cpu,
            current_observations_device,
        )
    evaluate_seconds = time.perf_counter() - evaluate_started
    # Release the critic's temporary references before completing trajectories.
    del merged, current_observations_cpu, current_observations_device

    complete_started = time.perf_counter()
    with learner_stage("trajectory.complete_bookkeeping"):
        prepare_returns = getattr(trainer, "prepare_return_batch", None)
        prepared = (prepare_returns(trajectories, buffers, values, baselines, next_values)
                    if prepare_returns is not None else None)
        offset = 0
        for trajectory_index, (trajectory, buffer) in enumerate(
            zip(trajectories, buffers)
        ):
            # Keep native policy-step accounting in trajectory order. Value
            # inference is intentionally batched before this bookkeeping; no
            # policy weights are changed by that inference.
            trainer.record_trajectory(trajectory)
            length = buffer.num_experiences
            end = offset + length

            trajectory_values = {
                name: np.asarray(value[offset:end])
                for name, value in values.items()
            }
            trajectory_baselines = {
                name: np.asarray(value[offset:end])
                for name, value in baselines.items()
            }
            trajectory_next = {}
            if prepared is None:
                terminal = (
                    trajectory.all_group_dones_reached
                    and trajectory.done_reached
                    and not trajectory.interrupted
                )
                for name, value in next_values.items():
                    next_slice = np.asarray(
                        value[trajectory_index : trajectory_index + 1]
                    ).copy()
                    if (
                        terminal
                        and not trainer.optimizer.reward_signals[name].ignore_done
                    ):
                        next_slice[-1] = 0.0
                    trajectory_next[name] = next_slice

            _complete_poca_trajectory(
                trainer,
                trajectory,
                buffer,
                trajectory_values,
                trajectory_baselines,
                trajectory_next,
                prepared_returns=None if prepared is None else prepared[trajectory_index],
            )
            # The completed AgentBuffer now owns the rollout fields needed
            # by PPO. Release step wrappers, teammate status objects and
            # bootstrap observation rows before completing the next row.
            trajectory.release_step_storage()
            trajectory.next_obs = None
            trajectory.next_group_obs.clear()
            offset = end


    complete_seconds = time.perf_counter() - complete_started
    _record_poca_trajectory_batch_timing(
        trajectories=len(trajectories),
        experiences=merged_experiences,
        prepare_seconds=prepare_seconds,
        evaluate_seconds=evaluate_seconds,
        complete_seconds=complete_seconds,
        total_seconds=time.perf_counter() - batch_started,
    )

