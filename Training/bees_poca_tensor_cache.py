"""Native POCA tensor-cache construction and structured observation preparation."""

from bees_learner_stall_diagnostics import learner_stage
from bees_native_policy_contract import (
    BEES_OBSERVATION_SIZE, BEES_CONTINUOUS_ACTIONS, BEES_DISCRETE_BRANCHES,
)
from bees_poca_group_cache import _PocaRaggedGroupObs, _build_poca_group_obs_cache
from bees_poca_runtime_state import (
    _POCA_UPDATE_CACHE_STATE, _poca_available_ram_bytes, _poca_bounded_observation_tensor,
    _poca_cpu_tensor, _poca_rank_ram_headroom_bytes,
)

BEES_SELF_SHIP_TYPE_INDEX = 1
BEES_SELF_IS_MOBILE_INDEX = 16
BEES_CAPABILITY_SPECIAL_PHASE_INDEX = 29
BEES_BARGE_SHIP_TYPE_SCALAR = -1.0 / 23.0


def _is_bees_action_spec(action_spec) -> bool:
    if action_spec is None or action_spec.continuous_size != BEES_CONTINUOUS_ACTIONS:
        return False
    return tuple(int(size) for size in action_spec.discrete_branches) == BEES_DISCRETE_BRANCHES


def _bees_movement_activity(policy, batch, observations=None):
    """Return 1 where the ship can use the policy movement outputs."""

    import numpy as np
    from bees_native_poca_buffer import NativePocaBuffer
    if isinstance(batch, NativePocaBuffer):
        observation_fields = batch.observation_fields
    else:
        from mlagents.trainers.trajectory import ObsUtil
        observation_fields = lambda count: ObsUtil.from_buffer(batch, count)

    if not _is_bees_action_spec(policy.behavior_spec.action_spec):
        return None
    if len(policy.behavior_spec.observation_specs) != 1:
        return None

    if observations is None:
        observations = observation_fields(1)[0].to_ndarray()
    elif hasattr(observations, "detach"):
        observations = observations.detach().cpu().numpy()
    raw = np.asarray(observations, dtype=np.float32)
    if raw.ndim != 2 or raw.shape[1] != BEES_OBSERVATION_SIZE:
        return None

    mobile = raw[:, BEES_SELF_IS_MOBILE_INDEX] > 0.5
    # Barge charge phases 1-3 all lock ordinary movement orders. The charge phase
    # is already part of the frozen capability observation, so this requires no ABI change.
    is_barge = np.isclose(
        raw[:, BEES_SELF_SHIP_TYPE_INDEX],
        BEES_BARGE_SHIP_TYPE_SCALAR,
        rtol=0.0,
        atol=1.0e-5,
    )
    barge_charge_active = (
        is_barge
        & (raw[:, BEES_CAPABILITY_SPECIAL_PHASE_INDEX] > 1.0e-6)
    )
    return (mobile & ~barge_charge_active).astype(np.float32)


def _structured_training_slot_limits(
    policy,
    batch,
    extra_observations=(),
    *,
    include_group_observations: bool = True,
    current_observations_cpu=None,
):
    """Find occupied structured-slot prefixes needed by the active structured encoders."""

    import numpy as np
    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(batch, NativePocaBuffer):
        observation_fields = batch.observation_fields
        group_observation_key = lambda index: (
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )
    else:
        from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
        observation_fields = lambda count: ObsUtil.from_buffer(batch, count)
        group_observation_key = GroupObsUtil.get_name_at
    from bees_native_structure import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        BEES_OBSERVATION_SIZE,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        ENTITY_BASE_SIZE,
        ENTITY_WEAPON_COUNT,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
        OBSERVED_WEAPON_SIZE,
        PARENT_SIZE,
        PARENT_START,
    )

    if len(policy.behavior_spec.observation_specs) != 1:
        return None

    if current_observations_cpu is None:
        current_obs = observation_fields(1)
        current = np.asarray(current_obs[0].to_ndarray(), dtype=np.float32)
    else:
        if current_observations_cpu.device.type != "cpu":
            raise ValueError("Structured slot-limit source must be a CPU tensor.")
        current = current_observations_cpu.numpy()
    if (
        current.ndim != 2
        or current.shape[0] <= 0
        or current.shape[1] != BEES_OBSERVATION_SIZE
    ):
        return None

    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (MAP_OBJECT_START, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE),
        "collisions": (COLLISION_START, COLLISION_COUNT, COLLISION_SIZE),
    }
    presence_indices = {
        name: np.asarray(
            [start + slot * size for slot in range(count)],
            dtype=np.int64,
        )
        for name, (start, count, size) in families.items()
    }
    weapon_presence_indices = []
    entity_families = (
        (PARENT_START, 1, PARENT_SIZE),
        (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
    )
    for weapon_index in range(ENTITY_WEAPON_COUNT):
        indices = []
        for start, count, size in entity_families:
            indices.extend(
                start
                + slot * size
                + ENTITY_BASE_SIZE
                + weapon_index * OBSERVED_WEAPON_SIZE
                for slot in range(count)
            )
        weapon_presence_indices.append(np.asarray(indices, dtype=np.int64))

    highest = {name: 0 for name in families}
    entity_weapon_highest = 0

    def scan(values):
        nonlocal entity_weapon_highest
        candidate = np.asarray(values, dtype=np.float32)
        if candidate.ndim == 1:
            if candidate.shape[0] != BEES_OBSERVATION_SIZE:
                return
            candidate = candidate.reshape(1, -1)
        if candidate.ndim != 2 or candidate.shape[1] != BEES_OBSERVATION_SIZE:
            return

        for name, indices in presence_indices.items():
            presence = candidate[:, indices]
            occupied = np.any(
                np.isfinite(presence) & (presence > 0.0),
                axis=0,
            )
            occupied_indices = np.flatnonzero(occupied)
            if occupied_indices.size:
                highest[name] = max(
                    highest[name],
                    int(occupied_indices[-1]) + 1,
                )

        for weapon_index, indices in enumerate(weapon_presence_indices):
            presence = candidate[:, indices]
            if np.any(np.isfinite(presence) & (presence > 0.0)):
                entity_weapon_highest = max(
                    entity_weapon_highest,
                    weapon_index + 1,
                )

    scan(current)

    if include_group_observations:
        # Generic POCA feeds full groupmate observations through the structured
        # encoder, so its slot limits must include group rows. The factorized
        # critic never does; scanning those 7,743-wide rows would recreate the
        # dominant CPU data multiplication that this learner removes.
        group_field = batch[group_observation_key(0)]
        group_chunk = []
        for group_entry in group_field:
            group_chunk.extend(group_entry)
            while len(group_chunk) >= 128:
                scan(np.asarray(group_chunk[:128], dtype=np.float32))
                del group_chunk[:128]
        if group_chunk:
            scan(np.asarray(group_chunk, dtype=np.float32))

    def add_extra(value):
        if isinstance(value, (list, tuple)):
            for item in value:
                add_extra(item)
            return
        scan(value)

    add_extra(extra_observations)

    return {
        "allies": max(1, min(ALLY_COUNT, highest["allies"])),
        "enemies": max(1, min(ENEMY_COUNT, highest["enemies"])),
        "entity_weapons": max(
            1,
            min(ENTITY_WEAPON_COUNT, entity_weapon_highest),
        ),
        "mining": max(1, min(MINING_COUNT, highest["mining"])),
        "map_objects": max(
            1,
            min(MAP_OBJECT_COUNT, highest["map_objects"]),
        ),
        "collisions": max(
            1,
            min(COLLISION_COUNT, highest["collisions"]),
        ),
    }


def _poca_groupmate_counts(policy, batch, batch_size):
    """Return raw MA-POCA groupmate counts without padding any observations."""

    import numpy as np
    if len(policy.behavior_spec.observation_specs) != 1 or batch_size <= 0:
        return None

    from bees_native_poca_buffer import NativePocaBuffer
    if isinstance(batch, NativePocaBuffer):
        from bees_native_poca_optimizer import native_poca_groupmate_counts

        return native_poca_groupmate_counts(batch, batch_size)

    from mlagents.trainers.trajectory import GroupObsUtil
    group_field = batch[GroupObsUtil.get_name_at(0)]

    if len(group_field) != batch_size:
        return None

    try:
        counts = np.fromiter(
            (len(group_entry) for group_entry in group_field),
            dtype=np.int32,
            count=batch_size,
        )
    except TypeError:
        return None
    return counts


def _build_poca_update_tensor_cache(optimizer, buffer):
    """Tensorize PPO fields once and release source rows as soon as they are copied."""

    import numpy as np
    import torch
    from bees_native_poca_buffer import (
        NativePocaBuffer,
        NativePocaFieldKey as FieldKey,
        NativePocaObservationPrefix as ObservationPrefix,
        NativePocaRewardKeyPrefix as RewardPrefix,
    )
    from bees_native_poca_optimizer import NativePocaExtrinsicRewardProvider

    native_buffer = isinstance(buffer, NativePocaBuffer)
    if native_buffer:
        field_keys = {
            "continuous_log_probs": FieldKey.CONTINUOUS_LOG_PROBS,
            "discrete_log_probs": FieldKey.DISCRETE_LOG_PROBS,
            "continuous_action": FieldKey.CONTINUOUS_ACTION,
            "discrete_action": FieldKey.DISCRETE_ACTION,
            "action_mask": FieldKey.ACTION_MASK,
            "masks": FieldKey.MASKS,
            "advantages": FieldKey.ADVANTAGES,
            "group_continuous_action": FieldKey.GROUP_CONTINUOUS_ACTION,
            "group_discrete_action": FieldKey.GROUP_DISCRETE_ACTION,
        }
        extrinsic_provider_types = (NativePocaExtrinsicRewardProvider,)
        observation_fields = buffer.observation_fields
        observation_key = lambda index: (ObservationPrefix.OBSERVATION, index)
        next_observation_key = lambda index: (
            ObservationPrefix.NEXT_OBSERVATION, index,
        )
        group_observation_key = lambda index: (
            ObservationPrefix.GROUP_OBSERVATION, index,
        )
        next_group_observation_key = lambda index: (
            ObservationPrefix.NEXT_GROUP_OBSERVATION, index,
        )
        value_estimates_key = lambda name: (RewardPrefix.VALUE_ESTIMATES, name)
        returns_key = lambda name: (RewardPrefix.RETURNS, name)
        baselines_key = lambda name: (RewardPrefix.BASELINES, name)
    else:
        from bees_mlagents_ppo_compat import _legacy_poca_cache_contract

        (
            field_keys, extrinsic_provider_types, observation_fields,
            observation_key, next_observation_key, group_observation_key,
            next_group_observation_key, value_estimates_key, returns_key, baselines_key,
        ) = _legacy_poca_cache_contract(buffer)

    policy = optimizer.policy
    if (
        policy.sequence_length != 1
        or len(policy.behavior_spec.observation_specs) != 1
        or not _is_bees_action_spec(policy.behavior_spec.action_spec)
        or any(
            not isinstance(provider, extrinsic_provider_types)
            for provider in optimizer.reward_signals.values()
        )
    ):
        return None

    size = buffer.num_experiences
    if size <= 0:
        return None
    available_ram = _poca_available_ram_bytes()
    group_cache_budget = None
    if available_ram is not None:
        observation_bytes = size * sum(
            int(np.prod(spec.shape, dtype=np.int64))
            for spec in policy.behavior_spec.observation_specs
        ) * np.dtype(np.float32).itemsize
        if native_buffer:
            from bees_native_poca_buffer import NativePocaDenseField

            field = buffer[observation_key(0)]
            source = field._numeric_array_view() if isinstance(field, NativePocaDenseField) else None
            if (source is not None and source.dtype == np.float32 and
                    source.flags.c_contiguous and
                    source.shape == (size, *policy.behavior_spec.observation_specs[0].shape)):
                # The focal CPU tensor borrows this allocation.
                observation_bytes = 0
        ram_headroom = _poca_rank_ram_headroom_bytes(available_ram)
        cache_fits = observation_bytes < ram_headroom
        group_cache_budget = max(0, ram_headroom - observation_bytes)
    else:
        # The full-update focal tensor duplicates the source observations.
        # If neither the host nor its container reports headroom, retain the
        # bounded minibatch path instead of guessing that this copy fits.
        cache_fits = False
    if (torch.distributed.is_available() and
            torch.distributed.is_initialized()):
        # Every distributed rank must choose the same optimizer path. One
        # rank falling back while another enters the cached path would make
        # their gradient collectives diverge.
        backend = torch.distributed.get_backend()
        collective_device = (
            torch.device("cpu") if backend == "gloo" else
            torch.device("cuda", torch.cuda.current_device())
        )
        cache_fit_flag = torch.tensor(
            [int(cache_fits)], dtype=torch.int32, device=collective_device,
        )
        torch.distributed.all_reduce(
            cache_fit_flag, op=torch.distributed.ReduceOp.MIN,
        )
        cache_fits = bool(cache_fit_flag.item())
    if not cache_fits:
        # The fallback tensorizes only one minibatch at a time. Keep the
        # source rows intact instead of allocating a full update-sized focal
        # observation tensor that would consume the reserved RAM.
        _POCA_UPDATE_CACHE_STATE.cache_fallback_reason = (
            "memory_headroom_unavailable"
            if available_ram is None else
            "focal_observations_exceed_ram_headroom"
        )
        return None
    groupmate_counts = _poca_groupmate_counts(policy, buffer, size)
    if groupmate_counts is None:
        return None
    if not any(
        key in buffer
        for key in (
            field_keys["continuous_log_probs"],
            field_keys["discrete_log_probs"],
        )
    ):
        return None

    released_source_fields = 0
    reusable_source_fields = set()

    def release_source_field(key, *, retain_for_reuse=False):
        nonlocal released_source_fields
        if key in buffer:
            if retain_for_reuse:
                reusable_source_fields.add(key)
                return
            del buffer[key]
            released_source_fields += 1

    with learner_stage("ppo.cache.observations"):
        observation_specs = policy.behavior_spec.observation_specs
        current_obs = [
            _poca_bounded_observation_tensor(field, observation_specs[index].shape)
            for index, field in enumerate(
                observation_fields(len(observation_specs))
            )
        ]

    factorized_group_obs = bool(
        getattr(optimizer, "_bees_factorized_poca", False)
    )
    with learner_stage("ppo.cache.group_observations"):
        groupmate_obs = _build_poca_group_obs_cache(
            policy,
            buffer,
            groupmate_counts,
            factorized=factorized_group_obs,
            current_obs=current_obs,
            max_bytes=group_cache_budget,
        )

    movement_activity = _bees_movement_activity(
        policy,
        buffer,
        current_obs[0],
    )
    movement_tensor = (
        None
        if movement_activity is None
        else _poca_cpu_tensor(movement_activity, torch.float32)
    )
    slot_limits = _structured_training_slot_limits(
        policy,
        buffer,
        include_group_observations=not factorized_group_obs,
        current_observations_cpu=current_obs[0],
    )

    # The focal cache and (when packed) group cache now own the observations
    # needed for every PPO epoch. Drop source row lists before tensorizing the
    # remaining PPO fields to lower the cache construction peak.
    from bees_native_poca_buffer import NativePocaDenseField
    for index in range(len(policy.behavior_spec.observation_specs)):
        key = observation_key(index)
        field = buffer.get(key)
        source = field._numeric_array_view() if isinstance(field, NativePocaDenseField) else None
        borrowed = (source is not None and current_obs[index].device.type == "cpu" and
                    current_obs[index].data_ptr() == source.__array_interface__["data"][0])
        # Retain the allocation for the next round when the cache borrows it.
        release_source_field(key, retain_for_reuse=borrowed)
        release_source_field(next_observation_key(index))
    if not isinstance(groupmate_obs, _PocaRaggedGroupObs):
        for index in range(len(policy.behavior_spec.observation_specs)):
            release_source_field(group_observation_key(index))
            release_source_field(next_group_observation_key(index))

    def field_tensor(key, dtype):
        # Read the field directly: get_batch() makes a full shallow list copy
        # immediately before NumPy materializes the dense tensor array.
        field = buffer[key]
        numeric_view = getattr(field, "_numeric_array_view", None)
        array = numeric_view() if callable(numeric_view) else None
        if array is None:
            tensor = _poca_cpu_tensor(field, dtype)
        else:
            # Let Torch retain contiguous source storage instead of copying
            # it. Native preallocated fields stay in the update buffer until
            # its post-update reset so the next collection can reuse them.
            with learner_stage("ppo.tensor.torch_cpu_borrowed"):
                tensor = torch.as_tensor(
                    array,
                    dtype=dtype,
                    device=torch.device("cpu"),
                )
        borrows_source = bool(
            array is not None
            and tensor.device.type == "cpu"
            and tensor.data_ptr() == array.__array_interface__["data"][0]
            and getattr(buffer, "_capacity", None) is not None
        )
        release_source_field(key, retain_for_reuse=borrows_source)
        return tensor

    with learner_stage("ppo.cache.actions_and_masks"):
        continuous_actions = field_tensor(
            field_keys["continuous_action"],
            torch.float32,
        )
        discrete_actions = field_tensor(
            field_keys["discrete_action"],
            torch.long,
        )
        action_masks = field_tensor(field_keys["action_mask"], torch.float32)
        loss_masks = field_tensor(field_keys["masks"], torch.bool)
        advantages = field_tensor(field_keys["advantages"], torch.float32)

        old_log_prob_parts = []
        if field_keys["continuous_log_probs"] in buffer:
            old_log_prob_parts.append(
                field_tensor(field_keys["continuous_log_probs"], torch.float32)
            )
        if field_keys["discrete_log_probs"] in buffer:
            old_log_prob_parts.append(
                field_tensor(field_keys["discrete_log_probs"], torch.float32)
            )
        old_log_probs = (
            old_log_prob_parts[0]
            if len(old_log_prob_parts) == 1
            else torch.cat(old_log_prob_parts, dim=1)
        )

        group_continuous = []
        if field_keys["group_continuous_action"] in buffer:
            group_continuous = [
                _poca_cpu_tensor(arr, torch.float32)
                for arr in buffer[
                    field_keys["group_continuous_action"]
                ].padded_to_batch()
            ]
            release_source_field(field_keys["group_continuous_action"])
        group_discrete = []
        if field_keys["group_discrete_action"] in buffer:
            group_discrete = [
                _poca_cpu_tensor(arr, torch.long)
                for arr in buffer[
                    field_keys["group_discrete_action"]
                ].padded_to_batch(dtype=np.int64)
            ]
            release_source_field(field_keys["group_discrete_action"])

    with learner_stage("ppo.cache.returns_and_values"):
        returns = {}
        old_values = {}
        old_baselines = {}
        for name in optimizer.reward_signals:
            returns[name] = field_tensor(
                returns_key(name),
                torch.float32,
            )
            old_values[name] = field_tensor(
                value_estimates_key(name),
                torch.float32,
            )
            old_baselines[name] = field_tensor(
                baselines_key(name),
                torch.float32,
            )

    from bees_native_structure import FACTION_INDEX
    faction_values = (
        current_obs[0][:, FACTION_INDEX]
        .detach()
        .cpu()
        .numpy()
        .astype(np.float32, copy=True)
    )

    return {
        "size": size,
        "native_buffer": native_buffer,
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "factorized_group_obs": factorized_group_obs,
        "continuous_actions": continuous_actions,
        "discrete_actions": discrete_actions,
        "group_continuous": group_continuous,
        "group_discrete": group_discrete,
        "action_masks": action_masks,
        "loss_masks": loss_masks,
        "advantages": advantages,
        "old_log_probs": old_log_probs,
        "returns": returns,
        "old_values": old_values,
        "old_baselines": old_baselines,
        "movement_activity": movement_tensor,
        "groupmate_counts": np.asarray(
            groupmate_counts,
            dtype=np.int32,
        ),
        "faction_values": faction_values,
        "slot_limits": slot_limits,
        "source_fields_released_early": released_source_fields,
        "reusable_source_fields": tuple(reusable_source_fields),
        "storage": "cpu",
    }


def _poca_current_obs_slot_limits(current_obs):
    """Find exact occupied structured prefixes in selected focal observations."""

    import numpy as np
    from bees_native_structure import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        BEES_OBSERVATION_SIZE,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        ENTITY_BASE_SIZE,
        ENTITY_WEAPON_COUNT,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
        OBSERVED_WEAPON_SIZE,
        PARENT_SIZE,
        PARENT_START,
    )

    if len(current_obs) != 1:
        return None
    tensor = current_obs[0]
    if (
        tensor.device.type != "cpu"
        or tensor.ndim != 2
        or int(tensor.shape[1]) != BEES_OBSERVATION_SIZE
        or int(tensor.shape[0]) <= 0
    ):
        return None

    values = np.asarray(
        tensor.detach().numpy(),
        dtype=np.float32,
    )
    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (
            MAP_OBJECT_START,
            MAP_OBJECT_COUNT,
            MAP_OBJECT_SIZE,
        ),
        "collisions": (
            COLLISION_START,
            COLLISION_COUNT,
            COLLISION_SIZE,
        ),
    }
    limits = {}
    for name, (start, count, width) in families.items():
        presence = values[
            :,
            np.asarray(
                [
                    start + slot * width
                    for slot in range(count)
                ],
                dtype=np.int64,
            ),
        ]
        occupied = np.any(
            np.isfinite(presence) & (presence > 0.0),
            axis=0,
        )
        indices = np.flatnonzero(occupied)
        limits[name] = max(
            1,
            min(
                count,
                int(indices[-1]) + 1
                if indices.size
                else 1,
            ),
        )

    entity_weapon_highest = 0
    entity_families = (
        (PARENT_START, 1, PARENT_SIZE),
        (ALLY_START, limits["allies"], ALLY_SIZE),
        (ENEMY_START, limits["enemies"], ENEMY_SIZE),
    )
    for weapon_index in range(ENTITY_WEAPON_COUNT):
        indices = []
        for start, count, width in entity_families:
            indices.extend(
                start
                + slot * width
                + ENTITY_BASE_SIZE
                + weapon_index * OBSERVED_WEAPON_SIZE
                for slot in range(count)
            )
        if indices:
            presence = values[
                :,
                np.asarray(indices, dtype=np.int64),
            ]
            if np.any(
                np.isfinite(presence)
                & (presence > 0.0)
            ):
                entity_weapon_highest = weapon_index + 1
    limits["entity_weapons"] = max(
        1,
        min(
            ENTITY_WEAPON_COUNT,
            entity_weapon_highest,
        ),
    )
    return limits


def _poca_build_packed_entity_plan(current_obs, slot_limits):
    """Build exact occupied-slot indices on CPU for structured training."""

    import numpy as np
    import torch
    from bees_native_structure import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        BEES_OBSERVATION_SIZE,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        FACTION_INDEX,
        ENTITY_BASE_SIZE,
        PARENT_SIZE,
        PARENT_START,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
    )

    if len(current_obs) != 1:
        return None
    tensor = current_obs[0]
    if (
        tensor.device.type != "cpu"
        or tensor.ndim != 2
        or int(tensor.shape[1]) != BEES_OBSERVATION_SIZE
    ):
        return None

    values = np.asarray(tensor.detach().numpy(), dtype=np.float32)
    batch_size = int(values.shape[0])
    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (
            MAP_OBJECT_START,
            MAP_OBJECT_COUNT,
            MAP_OBJECT_SIZE,
        ),
        "collisions": (
            COLLISION_START,
            COLLISION_COUNT,
            COLLISION_SIZE,
        ),
    }
    faction = values[:, FACTION_INDEX]
    bee_weight = np.clip(
        (faction + 1.0) * 0.5,
        0.0,
        1.0,
    )
    scope_rows = {
        "full": np.arange(batch_size, dtype=np.int64),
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

    plan = {scope: {} for scope in scope_rows}
    for name, (start, full_count, width) in families.items():
        slot_count = max(
            1,
            min(
                int(full_count),
                int(slot_limits.get(name, full_count)),
            ),
        )
        family = values[
            :,
            start : start + full_count * width,
        ].reshape(batch_size, full_count, width)
        for scope, rows in scope_rows.items():
            scoped_family = family[
                rows,
                :slot_count,
                :,
            ]
            presence = scoped_family[:, :, 0].reshape(-1)
            active = np.flatnonzero(
                np.isfinite(presence)
                & (presence > 0.0)
            ).astype(np.int64, copy=False)
            plan[scope][name] = {
                "batch_size": int(rows.size),
                "slot_count": slot_count,
                "active": torch.from_numpy(active.copy()),
            }
    # Weapon sets contain observer-independent raw semantic features. Intern their
    # exact float32 bits in the same parent/ally/enemy order used by the encoder.
    for scope, rows in scope_rows.items():
        parent = values[rows, PARENT_START : PARENT_START + PARENT_SIZE]
        parent_active = np.flatnonzero(parent[:, 0] > 0.0)
        plan[scope]["parent"] = {
            "batch_size": int(rows.size),
            "slot_count": 1,
            "active": torch.from_numpy(
                parent_active.astype(np.int64, copy=False)
            ),
        }
        parts = [parent[parent_active, ENTITY_BASE_SIZE:]]
        for name in ("allies", "enemies"):
            start, full_count, width = families[name]
            entry = plan[scope][name]
            family = values[rows, start : start + full_count * width].reshape(
                int(rows.size), full_count, width
            )[:, :entry["slot_count"], :].reshape(-1, width)
            parts.append(
                family[entry["active"].numpy(), ENTITY_BASE_SIZE:ENEMY_SIZE]
            )
        weapon_sets = np.ascontiguousarray(np.concatenate(parts, axis=0))
        input_rows = int(weapon_sets.shape[0])
        if input_rows == 0:
            continue
        keys = weapon_sets.view(
            np.dtype((np.void, weapon_sets.shape[1] * 4))
        ).reshape(-1)
        _, first, inverse = np.unique(
            keys, return_index=True, return_inverse=True
        )
        if int(first.size) * 2 <= input_rows:
            plan[scope]["entity_weapon_sets"] = {
                "input_rows": input_rows,
                "unique": torch.from_numpy(
                    first.astype(np.int64, copy=False)
                ),
                "inverse": torch.from_numpy(
                    inverse.astype(np.int64, copy=False)
                ),
                "active": torch.from_numpy(
                    np.flatnonzero(
                        weapon_sets[first].reshape(
                            int(first.size), -1, 5
                        )[:, :, 0].reshape(-1) > 0.0
                    ).astype(np.int64, copy=False)
                ),
            }
    return plan


def _poca_inverse_group_size_weight_array(
    policy,
    batch,
    batch_size,
    groupmate_counts=None,
    loss_masks=None,
):
    """Return exact 1/N active-group weights as a NumPy vector."""

    import numpy as np
    from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey
    if isinstance(batch, NativePocaBuffer):
        from bees_native_poca_optimizer import native_poca_group_size_weights

        counts = (
            _poca_groupmate_counts(policy, batch, batch_size)
            if groupmate_counts is None else groupmate_counts
        )
        masks = (
            batch[NativePocaFieldKey.MASKS]
            if loss_masks is None else loss_masks
        )
        return native_poca_group_size_weights(counts, batch_size, masks)

    from mlagents.trainers.buffer import BufferKey
    loss_mask_key = BufferKey.MASKS

    counts = (
        _poca_groupmate_counts(policy, batch, batch_size)
        if groupmate_counts is None
        else np.asarray(groupmate_counts, dtype=np.int32)
    )
    if counts is None or counts.ndim != 1 or counts.shape[0] != batch_size:
        return None

    weights = 1.0 / np.maximum(counts.astype(np.float32) + 1.0, 1.0)
    loss_masks = np.asarray(
        batch[loss_mask_key] if loss_masks is None else loss_masks,
        dtype=np.float32,
    )
    if loss_masks.shape[0] == batch_size:
        weights *= (loss_masks > 0.0).astype(np.float32)
    return weights


def _poca_inverse_group_size_weights(
    policy,
    batch,
    reference,
    groupmate_counts=None,
):
    """Weight each sample so every active team-timestep contributes roughly unit weight."""

    weights = _poca_inverse_group_size_weight_array(
        policy,
        batch,
        int(reference.shape[0]),
        groupmate_counts=groupmate_counts,
    )
    return None if weights is None else reference.new_tensor(weights)
