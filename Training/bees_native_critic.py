"""Native group critic with the Bees checkpoint layout and packed forward path."""

import time

import torch
from torch import nn

from bees_native_structure import (
    BeesStructuredObservationEncoder, Initialization, LinearEncoder, linear_layer,
)
from bees_mlagents_ppo_compat import (
    POCA_ENCODER_CHUNK_ROWS, _POCA_GROUP_BATCH_STATE,
    _poca_expand_dedup_encoding, _poca_record_timing,
)


class NativeEntityEmbedding(nn.Module):
    def __init__(self, input_size, embedding_size):
        super().__init__()
        self.self_ent_encoder = LinearEncoder(
            input_size, 1, embedding_size, kernel_init=Initialization.Normal,
            kernel_gain=(0.125 / embedding_size) ** 0.5,
        )

    def forward(self, unused_self, entities):
        return self.self_ent_encoder(entities)


class NativeResidualAttention(nn.Module):
    def __init__(self, width, heads=4):
        super().__init__()
        if width % heads:
            raise ValueError("critic attention width must be divisible by its head count")
        self.heads = heads
        self.width = width
        gain = (0.125 / width) ** 0.5
        self.fc_q = linear_layer(width, width, kernel_init=Initialization.Normal, kernel_gain=gain)
        self.fc_k = linear_layer(width, width, kernel_init=Initialization.Normal, kernel_gain=gain)
        self.fc_v = linear_layer(width, width, kernel_init=Initialization.Normal, kernel_gain=gain)
        self.fc_out = linear_layer(width, width, kernel_init=Initialization.Normal, kernel_gain=gain)

    @staticmethod
    def normalize(values):
        mean = values.mean(dim=-1, keepdim=True)
        variance = ((values - mean) ** 2).mean(dim=-1, keepdim=True)
        return (values - mean) / torch.sqrt(variance + 1e-5)

    def forward(self, inputs, key_masks):
        mask = torch.cat(key_masks, dim=1)
        inputs = self.normalize(inputs)
        batch, count, _ = inputs.shape
        head_width = self.width // self.heads

        def split(values):
            return values.reshape(batch, count, self.heads, head_width).permute(0, 2, 1, 3)

        query = split(self.fc_q(inputs))
        key = split(self.fc_k(inputs))
        value = split(self.fc_v(inputs))
        # Preserve the original attention's key arithmetic for checkpoint parity.
        key = (key - 1) + 1
        scores = torch.matmul(query, key.transpose(-1, -2))
        key_mask = mask.reshape(batch, 1, 1, count)
        scores = (1 - key_mask) * scores / (self.width ** 0.5) + key_mask * -1e6
        attention = torch.softmax(scores, dim=3)
        output = torch.matmul(attention, value).permute(0, 2, 1, 3).reshape(batch, count, self.width)
        output = self.normalize(self.fc_out(output) + inputs)
        valid = 1 - mask
        return (output * valid.reshape(batch, count, 1)).sum(dim=1) / (
            valid.sum(dim=1, keepdim=True) + 1e-7
        )


class NativePocaNetworkBody(nn.Module):
    def __init__(self, observation_specs, network_settings, action_spec):
        super().__init__()
        if network_settings.memory is not None:
            raise ValueError("native POCA critic requires feed-forward settings")
        self.normalize = network_settings.normalize
        self.use_lstm = False
        self.h_size = network_settings.hidden_units
        self.m_size = 0
        self.action_spec = action_spec
        self.observation_encoder = BeesStructuredObservationEncoder(
            observation_specs, self.h_size, network_settings.vis_encode_type, self.normalize,
        )
        if not self.observation_encoder._bees:
            raise ValueError("native POCA critic requires the Bees observation ABI")
        self.processors = self.observation_encoder.processors
        encoded_size = self.observation_encoder.total_enc_size
        self.obs_encoder = NativeEntityEmbedding(encoded_size, self.h_size)
        self.obs_action_encoder = NativeEntityEmbedding(
            encoded_size + sum(action_spec.discrete_branches) + action_spec.continuous_size,
            self.h_size,
        )
        self.self_attn = NativeResidualAttention(self.h_size)
        self.linear_encoder = LinearEncoder(
            self.h_size, network_settings.num_layers, self.h_size,
            kernel_gain=(0.125 / self.h_size) ** 0.5,
        )
        self.register_parameter("_current_max_agents", nn.Parameter(torch.as_tensor(1), requires_grad=False))

    @property
    def memory_size(self):
        return 0

    def update_normalization(self, buffer):
        self.observation_encoder.update_normalization(buffer)

    def _get_masks_from_nans(self, observations):
        first = torch.stack([values[0].flatten(start_dim=1)[:, 0] for values in observations], dim=1)
        return first.isnan().float()

    def _dense_forward(self, obs_only, obs, actions, memories=None, sequence_length=1):
        masks, encoded = [], []

        def clean(members):
            mask = self._get_masks_from_nans(members)
            return mask, [
                [value.masked_fill(mask[:, index].bool().reshape(-1, *([1] * (value.ndim - 1))), 0)
                 for value in member]
                for index, member in enumerate(members)
            ]

        if obs:
            mask, members = clean(obs)
            joined = [
                torch.cat((self.observation_encoder(member), action.to_flat(self.action_spec.discrete_branches)), dim=1)
                for member, action in zip(members, actions)
            ]
            masks.append(mask)
            encoded.append(self.obs_action_encoder(None, torch.stack(joined, dim=1)))
        if obs_only:
            mask, members = clean(obs_only)
            masks.append(mask)
            encoded.append(self.obs_encoder(
                None, torch.stack([self.observation_encoder(member) for member in members], dim=1),
            ))
        state = self.self_attn(torch.cat(encoded, dim=1), masks)
        count = (1 - torch.cat(masks, dim=1)).sum(dim=1, keepdim=True)
        if not getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False):
            with torch.no_grad():
                self._current_max_agents.copy_(torch.maximum(self._current_max_agents, count.max().to(self._current_max_agents)))
        count = count * 2.0 / self._current_max_agents - 1
        return torch.cat((self.linear_encoder(state), count), dim=1), memories

    def forward(self, obs_only, obs, actions, memories=None, sequence_length=1):
        return native_multi_agent_forward(
            self, obs_only, obs, actions, memories, sequence_length,
            fallback=NativePocaNetworkBody._dense_forward,
        )


class NativeValueHeads(nn.Module):
    def __init__(self, stream_names, input_size):
        super().__init__()
        self.value_heads = nn.ModuleDict({
            name: linear_layer(input_size, 1) for name in stream_names
        })

    def forward(self, encoding):
        return {name: head(encoding).squeeze(-1) for name, head in self.value_heads.items()}


class NativePocaValueNetwork(nn.Module):
    def __init__(self, stream_names, observation_specs, network_settings, action_spec):
        super().__init__()
        self.network_body = NativePocaNetworkBody(observation_specs, network_settings, action_spec)
        self.value_heads = NativeValueHeads(stream_names, network_settings.hidden_units + 1)

    @property
    def memory_size(self):
        return self.network_body.memory_size

    def update_normalization(self, buffer):
        self.network_body.update_normalization(buffer)

    def baseline(self, obs_without_actions, obs_with_actions, memories=None, sequence_length=1):
        observations, actions = obs_with_actions
        encoding, memories = self.network_body(
            obs_only=[obs_without_actions], obs=observations, actions=actions,
            memories=memories, sequence_length=sequence_length,
        )
        return self.value_heads(encoding), memories

    def critic_pass(self, obs, memories=None, sequence_length=1):
        encoding, memories = self.network_body(
            obs_only=obs, obs=[], actions=[], memories=memories, sequence_length=sequence_length,
        )
        return self.value_heads(encoding), memories

    def forward(self, encoding, memories=None, sequence_length=1):
        return self.value_heads(encoding), memories



def native_multi_agent_forward(
    self,
    obs_only,
    obs,
    actions,
    memories=None,
    sequence_length=1,
    *, fallback,
):
    """Batch Bees group-member encoding and reuse it across POCA value/baseline."""

    valid_rows = getattr(_POCA_GROUP_BATCH_STATE, "valid_rows", None)
    cache = getattr(_POCA_GROUP_BATCH_STATE, "encoded_cache", None)
    dedup_plan = getattr(_POCA_GROUP_BATCH_STATE, "dedup_plan", None)
    graph_plan = getattr(_POCA_GROUP_BATCH_STATE, "graph_plan", None)
    if (
        (valid_rows is None and graph_plan is None)
        or cache is None
        or not getattr(self.observation_encoder, "_bees", False)
        or len(getattr(self.observation_encoder, "processors", ())) != 1
    ):
        return fallback(
            self,
            obs_only,
            obs,
            actions,
            memories=memories,
            sequence_length=sequence_length,
        )


    groupmate_count = (
        int(graph_plan["group_count"])
        if graph_plan is not None
        else len(valid_rows)
    )
    if len(obs) > groupmate_count or max(0, len(obs_only) - 1) > groupmate_count:
        return fallback(
            self,
            obs_only,
            obs,
            actions,
            memories=memories,
            sequence_length=sequence_length,
        )
    if obs and len(actions) != len(obs):
        return fallback(
            self,
            obs_only,
            obs,
            actions,
            memories=memories,
            sequence_length=sequence_length,
        )

    reference_members = obs_only if obs_only else obs
    if not reference_members or len(reference_members[0]) != 1:
        return fallback(
            self,
            obs_only,
            obs,
            actions,
            memories=memories,
            sequence_length=sequence_length,
        )
    batch_size = int(reference_members[0][0].shape[0])
    encoded_size = int(self.observation_encoder.total_enc_size)

    def dedup_unique_encoding():
        if dedup_plan is None:
            return None
        unique_obs = dedup_plan.get("unique_obs")
        if (
            not isinstance(unique_obs, list)
            or len(unique_obs) != 1
            or unique_obs[0].device != reference_members[0][0].device
        ):
            return None
        cache_key = ("dedup-unique", id(self))
        encoded = cache.get(cache_key)
        if encoded is None:
            packed_plan = dedup_plan.get("packed_entity_plan")
            if packed_plan is None:
                encoded = self.observation_encoder(unique_obs)
            else:
                from bees_native_structure import (
                    reset_training_packed_entity_plan,
                    reset_training_packed_entity_scope,
                    set_training_packed_entity_plan,
                    set_training_packed_entity_scope,
                )

                plan_token = set_training_packed_entity_plan(
                    packed_plan
                )
                scope_token = set_training_packed_entity_scope(
                    "full"
                )
                try:
                    encoded = self.observation_encoder(unique_obs)
                finally:
                    reset_training_packed_entity_scope(
                        scope_token
                    )
                    reset_training_packed_entity_plan(
                        plan_token
                    )
            cache[cache_key] = encoded
        return encoded

    def encode_members(
        members,
        member_valid_rows,
        dedup_mappings=None,
    ):
        if graph_plan is not None:
            has_current = bool(
                member_valid_rows
                and member_valid_rows[0] is None
            )
            current_members = members[:1] if has_current else []
            group_members = members[1:] if has_current else members
            outputs = []

            if current_members:
                source = current_members[0][0]
                cache_key = id(source)
                encoded = cache.get(cache_key)
                if encoded is None:
                    encoded = self.observation_encoder([source])
                    cache[cache_key] = encoded
                outputs.append(encoded)

            if group_members:
                entries = graph_plan["positions"][: len(group_members)]
                cached_group = [
                    cache.get(id(member[0]))
                    for member in group_members
                ]
                if all(value is not None for value in cached_group):
                    outputs.extend(cached_group)
                    return outputs

                selected = []
                for member, entry in zip(group_members, entries):
                    source = member[0]
                    selected.append(
                        source.index_select(0, entry["indices"])
                    )
                merged = (
                    selected[0]
                    if len(selected) == 1
                    else torch.cat(selected, dim=0)
                )
                merged_encoded = self.observation_encoder([merged])

                offset = 0
                encoded_group = []
                for member, entry in zip(group_members, entries):
                    bucket = int(entry["bucket"])
                    part = merged_encoded[offset : offset + bucket]
                    offset += bucket
                    part = part * entry["mask"]
                    encoded = part.new_zeros(
                        (batch_size, encoded_size)
                    ).index_add(
                        0,
                        entry["indices"],
                        part,
                    )
                    cache[id(member[0])] = encoded
                    encoded_group.append(encoded)
                outputs.extend(encoded_group)
            return outputs

        outputs = [None] * len(members)
        pending = []
        unique_encoded = (
            dedup_unique_encoding()
            if dedup_mappings is not None
            else None
        )

        for position, (member, valid) in enumerate(zip(members, member_valid_rows)):
            if len(member) != 1 or int(member[0].shape[0]) != batch_size:
                raise RuntimeError(
                    "Bees POCA optimized group encoder received an unexpected observation shape."
                )
            source = member[0]
            cache_key = id(source)
            cached = cache.get(cache_key)
            if cached is not None:
                outputs[position] = cached
                continue

            mapping = (
                dedup_mappings[position]
                if (
                    unique_encoded is not None
                    and position < len(dedup_mappings)
                )
                else None
            )
            if mapping is not None:
                count = batch_size if valid is None else int(len(valid))
                expected = count
                if (
                    mapping.device == source.device
                    and int(mapping.numel()) == expected
                ):
                    encoded = _poca_expand_dedup_encoding(
                        unique_encoded,
                        mapping,
                        valid,
                        batch_size,
                    )
                    if int(encoded.shape[1]) != encoded_size:
                        raise RuntimeError(
                            "POCA dedup encoded width changed unexpectedly."
                        )
                    cache[cache_key] = encoded
                    outputs[position] = encoded
                    continue

            count = batch_size if valid is None else int(len(valid))
            if count == 0:
                encoded = source.new_zeros((batch_size, encoded_size))
                cache[cache_key] = encoded
                outputs[position] = encoded
                continue
            pending.append((position, member, valid, count, cache_key))

        offset = 0
        while offset < len(pending):
            chunk = []
            chunk_rows = 0
            while offset < len(pending):
                record = pending[offset]
                if chunk and chunk_rows + record[3] > POCA_ENCODER_CHUNK_ROWS:
                    break
                chunk.append(record)
                chunk_rows += record[3]
                offset += 1

            selected = []
            prepared = []
            for position, member, valid, count, cache_key in chunk:
                source = member[0]
                if valid is None:
                    selected_source = source
                    index = None
                else:
                    index = torch.as_tensor(
                        valid,
                        dtype=torch.long,
                        device=source.device,
                    )
                    selected_source = source.index_select(0, index)
                selected.append(selected_source)
                prepared.append(
                    (position, valid, count, cache_key, index, source)
                )

            merged = selected[0] if len(selected) == 1 else torch.cat(selected, dim=0)
            merged_encoded = self.observation_encoder([merged])

            encoded_offset = 0
            for position, valid, count, cache_key, index, source in prepared:
                part = merged_encoded[encoded_offset : encoded_offset + count]
                encoded_offset += count
                if valid is None:
                    encoded = part
                else:
                    encoded = part.new_zeros((batch_size, encoded_size)).index_copy(
                        0,
                        index,
                        part,
                    )
                cache[cache_key] = encoded
                outputs[position] = encoded

        return outputs

    self_attn_masks = []
    self_attn_inputs = []

    if graph_plan is not None:
        dedup_plan = None
    group_dedup_mappings = (
        dedup_plan.get("group_inverse", ())
        if dedup_plan is not None
        else None
    )
    current_dedup_mapping = (
        dedup_plan.get("current_inverse")
        if dedup_plan is not None
        else None
    )

    if obs:
        obs_attn_mask = self._get_masks_from_nans(obs)
        encoded_obs = encode_members(
            obs,
            valid_rows[: len(obs)],
            (
                group_dedup_mappings[: len(obs)]
                if group_dedup_mappings is not None
                else None
            ),
        )
        # Groupmate action flattening is a major small-kernel hotspot in
        # ML-Agents 1.1.0: AgentAction.to_flat() one-hots every branch for
        # every group position independently. Stack the group dimension first
        # so each discrete branch needs one one-hot kernel, not one per agent.
        encoded_tensor = torch.stack(encoded_obs, dim=1)
        continuous_actions = torch.stack(
            [action.continuous_tensor for action in actions],
            dim=1,
        )
        discrete_one_hot = []
        for branch_index, branch_size in enumerate(
            self.action_spec.discrete_branches
        ):
            branch_actions = torch.stack(
                [
                    action.discrete_list[branch_index]
                    for action in actions
                ],
                dim=1,
            ).reshape(batch_size, len(actions))
            discrete_one_hot.append(
                torch.nn.functional.one_hot(
                    branch_actions.long(),
                    int(branch_size),
                ).to(dtype=continuous_actions.dtype)
            )
        flat_actions = torch.cat(
            [
                continuous_actions,
                torch.cat(discrete_one_hot, dim=2),
            ],
            dim=2,
        )
        f_inp = torch.cat(
            [encoded_tensor, flat_actions],
            dim=2,
        )
        self_attn_masks.append(obs_attn_mask)
        self_attn_inputs.append(self.obs_action_encoder(None, f_inp))

    if obs_only:
        obs_only_attn_mask = self._get_masks_from_nans(obs_only)
        obs_only_valid_rows = [None]
        if len(obs_only) > 1:
            obs_only_valid_rows.extend(valid_rows[: len(obs_only) - 1])
        obs_only_dedup_mappings = None
        if (
            current_dedup_mapping is not None
            and group_dedup_mappings is not None
        ):
            obs_only_dedup_mappings = [
                current_dedup_mapping,
                *group_dedup_mappings[: max(0, len(obs_only) - 1)],
            ]
        encoded_obs_only = encode_members(
            obs_only,
            obs_only_valid_rows,
            obs_only_dedup_mappings,
        )
        g_inp = torch.stack(encoded_obs_only, dim=1)
        self_attn_masks.append(obs_only_attn_mask)
        self_attn_inputs.append(self.obs_encoder(None, g_inp))

    if not self_attn_inputs:
        return fallback(
            self,
            obs_only,
            obs,
            actions,
            memories=memories,
            sequence_length=sequence_length,
        )

    encoded_entity = torch.cat(self_attn_inputs, dim=1)
    combined_mask = torch.cat(self_attn_masks, dim=1)

    # The vendor ResidualSelfAttention computes Q/K/V for every padded group slot,
    # even though padded keys are forced to -1e6 and padded queries are discarded
    # by the final masked average.  Pack real agents to the front and run the same
    # attention module in small width buckets.  The same learned layers, masks and
    # averaging are used; only zero-gradient padded work is skipped.
    encoded_state = None
    sparse_poca_shape = bool(
        valid_rows is not None
        and (
            (
                not obs
                and len(obs_only) == len(valid_rows) + 1
            )
            or (
                len(obs) == len(valid_rows)
                and len(obs_only) == 1
            )
        )
    )
    if (
        graph_plan is None
        and sparse_poca_shape
        and batch_size >= 64
    ):
        import numpy as np

        row_counts = np.ones((batch_size,), dtype=np.int32)
        for rows in valid_rows:
            row_counts[np.asarray(rows, dtype=np.int64)] += 1

        dense_width = int(encoded_entity.shape[1])
        bucket_rows = {}
        packed_slots = 0
        for row_index, count in enumerate(row_counts):
            count = max(1, min(int(count), dense_width))
            width = min(
                dense_width,
                max(4, ((count + 3) // 4) * 4),
            )
            bucket_rows.setdefault(width, []).append(row_index)
            packed_slots += width

        dense_slots = batch_size * dense_width
        if packed_slots * 4 <= dense_slots * 3:
            sparse_started = time.perf_counter()
            sparse_output = encoded_entity.new_zeros(
                (batch_size, int(encoded_entity.shape[2]))
            )
            valid_mask = combined_mask < 0.5
            for width, cpu_rows in sorted(bucket_rows.items()):
                rows = torch.as_tensor(
                    cpu_rows,
                    dtype=torch.long,
                    device=encoded_entity.device,
                )
                bucket_entities = encoded_entity.index_select(0, rows)
                bucket_valid = valid_mask.index_select(0, rows)
                bucket_counts = torch.as_tensor(
                    row_counts[np.asarray(cpu_rows, dtype=np.int64)],
                    dtype=torch.long,
                    device=encoded_entity.device,
                )
                ranks = torch.cumsum(
                    bucket_valid.to(dtype=torch.long),
                    dim=1,
                ) - 1
                active = torch.nonzero(
                    bucket_valid,
                    as_tuple=False,
                )
                active_ranks = ranks[
                    active[:, 0],
                    active[:, 1],
                ]
                selected = bucket_entities[
                    active[:, 0],
                    active[:, 1],
                ]
                packed = bucket_entities.new_zeros(
                    (
                        len(cpu_rows),
                        int(width),
                        int(bucket_entities.shape[2]),
                    )
                ).index_put(
                    (active[:, 0], active_ranks),
                    selected,
                )
                packed_mask = (
                    torch.arange(
                        int(width),
                        device=encoded_entity.device,
                    ).unsqueeze(0)
                    >= bucket_counts.unsqueeze(1)
                ).to(dtype=combined_mask.dtype)
                bucket_output = self.self_attn(
                    packed,
                    [packed_mask],
                )
                sparse_output = sparse_output.index_copy(
                    0,
                    rows,
                    bucket_output,
                )
            encoded_state = sparse_output
            _poca_record_timing(
                "critic_sparse_attention",
                time.perf_counter() - sparse_started,
            )

    if encoded_state is None:
        encoded_state = self.self_attn(
            encoded_entity,
            self_attn_masks,
        )

    flipped_masks = 1 - combined_mask
    num_agents = torch.sum(flipped_masks, dim=1, keepdim=True)
    freeze_max_agents = bool(
        getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False)
    )
    if not freeze_max_agents:
        # Keep POCA's running maximum on-device in every mode. Tensor.item()
        # forces a host/device rendezvous for both the value and baseline
        # forwards on each PPO minibatch.
        with torch.no_grad():
            candidate = torch.max(num_agents).to(
                dtype=self._current_max_agents.dtype,
                device=self._current_max_agents.device,
            )
            self._current_max_agents.copy_(
                torch.maximum(self._current_max_agents, candidate)
            )

    num_agents = num_agents * 2.0 / self._current_max_agents - 1
    encoding = self.linear_encoder(encoded_state)
    if self.use_lstm:
        encoding = encoding.reshape([-1, sequence_length, self.h_size])
        encoding, memories = self.lstm(encoding, memories)
        encoding = encoding.reshape([-1, self.m_size // 2])
    encoding = torch.cat([encoding, num_agents], dim=1)
    return encoding, memories
