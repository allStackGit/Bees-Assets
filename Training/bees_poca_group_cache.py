"""Native POCA group-observation cache and bounded exact-row sharing."""

from bees_native_policy_contract import BEES_OBSERVATION_SIZE
from bees_poca_runtime_state import (
    POCA_CACHE_MIN_RAM_RESERVE_BYTES, _poca_available_ram_bytes, _poca_cpu_tensor,
)

POCA_PACKED_GROUP_CACHE_MAX_BYTES = 8 * 1024 * 1024 * 1024
POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS = 512


class _PocaRaggedGroupObs:
    """Borrow the update buffer's ragged group observations without duplicating them."""

    __slots__ = ("fields",)

    def __init__(self, fields) -> None:
        self.fields = tuple(fields)


class _PocaPackedGroupPosition:
    """One groupmate position packed only for rows where that member exists."""

    __slots__ = ("lookup", "values")

    def __init__(self, lookup, values) -> None:
        self.lookup = lookup
        self.values = values


class _PocaPackedGroupObs:
    """Compact CPU cache for ragged group observations reused across PPO epochs."""

    __slots__ = ("fields", "nbytes", "input_rows", "unique_rows")

    def __init__(
        self,
        fields,
        nbytes: int,
        *,
        input_rows: int = 0,
        unique_rows: int = 0,
    ) -> None:
        self.fields = tuple(tuple(field) for field in fields)
        self.nbytes = int(nbytes)
        self.input_rows = int(input_rows)
        self.unique_rows = int(unique_rows)


def _build_poca_group_obs_cache(
    policy,
    buffer,
    groupmate_counts,
    *,
    factorized: bool = False,
    current_obs=None,
    max_bytes=None,
):
    """Pack real groupmate rows once, sharing bit-identical full observations.

    Stock MA-POCA repeats each ship's 7,743-float observation in multiple teammates'
    group lists.  Keep one float32 copy of every bit-identical observation for the
    complete PPO update and let each group position reference it by integer id.  This
    is storage deduplication only: minibatches reconstruct the exact original float32
    rows before the unchanged critic sees them.
    """

    import numpy as np
    import torch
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
    from bees_native_structure import (
        EPISODE_PROGRESS_INDEX,
        FACTION_INDEX,
    )

    compact_projector = None
    compact_width = None
    if factorized:
        from bees_mlagents_factorized_poca import (
            GROUP_COMPACT_WIDTH,
            compact_group_observation_numpy,
        )

        compact_projector = compact_group_observation_numpy
        compact_width = int(GROUP_COMPACT_WIDTH)

    counts = np.asarray(groupmate_counts, dtype=np.int32)
    size = int(counts.shape[0])
    max_groupmates = int(counts.max()) if counts.size else 0
    fields = tuple(
        buffer[group_observation_key(index)]
        for index in range(len(policy.behavior_spec.observation_specs))
    )
    if max_groupmates <= 0:
        return _PocaPackedGroupObs(
            tuple(() for _ in fields),
            0,
        )

    packed_limit = POCA_PACKED_GROUP_CACHE_MAX_BYTES
    if max_bytes is not None:
        packed_limit = min(packed_limit, max(0, int(max_bytes)))
    available_ram = _poca_available_ram_bytes()
    if available_ram is not None:
        ram_headroom = max(
            0,
            available_ram - POCA_CACHE_MIN_RAM_RESERVE_BYTES,
        )
        packed_limit = min(packed_limit, ram_headroom)
    else:
        # A fixed multi-gigabyte ceiling is not a useful safety bound when
        # the host/container limit itself is unknown. Keep the source rows
        # ragged and let the learner materialize only its active minibatch.
        packed_limit = 0

    # The active Bees contract has one fixed vector observation.  In the stock
    # critic path, exploit exact repetition across focal/group rows before
    # allocating the multi-GiB packed cache.  The fallback below preserves the
    # existing generic behavior for any other shape or for the retired factorized
    # critic path.
    can_share_full_rows = bool(
        not factorized
        and len(fields) == 1
        and isinstance(current_obs, (list, tuple))
        and len(current_obs) == 1
        and getattr(current_obs[0], "device", None) is not None
        and current_obs[0].device.type == "cpu"
        and current_obs[0].ndim == 2
        and int(current_obs[0].shape[0]) == size
        and int(current_obs[0].shape[1]) == BEES_OBSERVATION_SIZE
    )
    if can_share_full_rows:
        field = fields[0]
        focal = np.asarray(
            current_obs[0].detach().numpy(),
            dtype=np.float32,
        )
        # A few exact float bits form a cheap candidate key.  Equality is still
        # checked across all 7,743 float32 values, so key collisions cannot alter
        # critic inputs.
        key_indices = (
            0,
            1,
            2,
            3,
            EPISODE_PROGRESS_INDEX,
            FACTION_INDEX,
        )
        key_positions = np.asarray(key_indices, dtype=np.intp)
        actual_members = int(np.sum(counts, dtype=np.int64))
        # Each nonempty group position owns a dense row-to-compact lookup,
        # and unique_sources reserves one index per actual group row. Every
        # position through max_groupmates is nonempty by definition, so
        # reject when these fixed-size index arrays alone exceed the memory
        # budget before allocating the arrays or candidate maps.
        lookup_bytes = (
            size * max_groupmates * np.dtype(np.int32).itemsize
        )
        source_bytes = actual_members * np.dtype(np.int64).itemsize
        # The candidate maps retain Python dict entries, six-word byte keys,
        # and row ids while the final packed values are allocated. Reserve a
        # conservative pointer-size-scaled allowance for those transient
        # indexes instead of counting only their NumPy arrays. Include the
        # identity lookup for repeated captured arrays.
        dedup_index_bytes = (
            (size + actual_members) * 64 + actual_members * 8
        ) * np.dtype(np.intp).itemsize
        if lookup_bytes + source_bytes + dedup_index_bytes >= packed_limit:
            return _PocaRaggedGroupObs(fields)
        unique_sources = np.empty(actual_members, dtype=np.int64)
        unique_count = 0

        def candidate_key(bits):
            # Compact six uint32 values into one immutable dict key instead of
            # retaining a tuple and six Python integers per candidate row.
            return bits[key_positions].tobytes()

        def add_candidate(candidates, key, value):
            existing = candidates.get(key)
            if existing is None:
                candidates[key] = value
            elif isinstance(existing, int):
                candidates[key] = [existing, value]
            else:
                existing.append(value)

        focal_candidates = {}
        for row_index, row in enumerate(focal):
            bits = row.view(np.uint32)
            key = candidate_key(bits)
            add_candidate(focal_candidates, key, row_index)

        unique_candidates = {}
        focal_to_unique = {}
        group_identity = {}
        position_lookups = []
        input_rows = 0

        def source_row(source_code):
            if source_code < 0:
                return focal[-source_code - 1]
            first, second = divmod(int(source_code), max_groupmates)
            return np.asarray(
                field[first][second],
                dtype=np.float32,
            )

        def intern_focal_index(focal_index, key):
            nonlocal unique_count
            unique_index = focal_to_unique.get(focal_index)
            if unique_index is None:
                unique_sources[unique_count] = -int(focal_index) - 1
                unique_count += 1
                unique_index = unique_count - 1
                focal_to_unique[focal_index] = unique_index
                add_candidate(unique_candidates, key, unique_index)
            return unique_index

        def intern_group_row(row, source):
            nonlocal input_rows
            input_rows += 1
            # Captured group rows often reference the same immutable array.
            # Keep the array alive with the index so object IDs cannot be reused
            # during this cache build. Other inputs still use bitwise equality.
            cacheable = (
                isinstance(row, np.ndarray) and row.dtype == np.float32
                and row.ndim == 1 and row.flags.c_contiguous
            )
            if cacheable:
                previous = group_identity.get(id(row))
                if previous is not None and previous[0] is row:
                    return previous[1]
            unique_index = intern_distinct_group_row(row, source)
            if cacheable:
                group_identity[id(row)] = (row, unique_index)
            return unique_index

        def intern_distinct_group_row(row, source):
            nonlocal unique_count
            row = np.asarray(row, dtype=np.float32)
            if not row.flags.c_contiguous:
                row = np.ascontiguousarray(row)
            bits = row.view(np.uint32)
            key = candidate_key(bits)

            focal_matches = focal_candidates.get(key)
            if isinstance(focal_matches, int):
                focal_index = focal_matches
                candidate = focal[focal_index]
                if np.array_equal(
                    bits,
                    candidate.view(np.uint32),
                ):
                    return intern_focal_index(focal_index, key)
            elif focal_matches is not None:
                for focal_index in focal_matches:
                    candidate = focal[focal_index]
                    if np.array_equal(
                        bits,
                        candidate.view(np.uint32),
                    ):
                        return intern_focal_index(focal_index, key)

            unique_matches = unique_candidates.get(key)
            if isinstance(unique_matches, int):
                candidate = np.asarray(
                    source_row(unique_sources[unique_matches]),
                    dtype=np.float32,
                )
                if np.array_equal(bits, candidate.view(np.uint32)):
                    return unique_matches
            elif unique_matches is not None:
                for unique_index in unique_matches:
                    candidate = np.asarray(
                        source_row(unique_sources[unique_index]),
                        dtype=np.float32,
                    )
                    if np.array_equal(bits, candidate.view(np.uint32)):
                        return unique_index

            unique_index = unique_count
            unique_sources[unique_count] = (
                int(source[1]) * max_groupmates + int(source[2])
            )
            unique_count += 1
            add_candidate(unique_candidates, key, unique_index)
            return unique_index

        for position in range(max_groupmates):
            source_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if source_rows.size == 0:
                position_lookups.append(None)
                continue
            lookup = np.full(size, -1, dtype=np.int32)
            for source_index in source_rows:
                row = field[int(source_index)][position]
                lookup[int(source_index)] = intern_group_row(
                    row,
                    ("group", int(source_index), int(position)),
                )
            position_lookups.append(lookup)

        unique_rows = unique_count
        # When every group row already exists in the focal tensor, keep a
        # reference to that tensor and address its rows directly. No second
        # full-width observation pool is needed in this common case.
        shares_focal = bool(np.all(unique_sources[:unique_count] < 0))
        values_bytes = (
            (0 if shares_focal else unique_rows)
            * BEES_OBSERVATION_SIZE
            * np.dtype(np.float32).itemsize
        )
        lookup_bytes = sum(
            int(lookup.nbytes)
            for lookup in position_lookups
            if lookup is not None
        )
        if (
            values_bytes + lookup_bytes + source_bytes + dedup_index_bytes
            <= packed_limit
        ):
            if shares_focal:
                focal_indices = -unique_sources[:unique_count] - 1
                for lookup in position_lookups:
                    if lookup is not None:
                        valid = lookup >= 0
                        lookup[valid] = focal_indices[lookup[valid]]
                shared_values = current_obs[0]
            else:
                unique_values = np.empty(
                    (unique_rows, BEES_OBSERVATION_SIZE),
                    dtype=np.float32,
                )
                for unique_index in range(unique_count):
                    unique_values[unique_index] = source_row(
                        int(unique_sources[unique_index])
                    )
                shared_values = _poca_cpu_tensor(unique_values, torch.float32)
            positions = [
                (
                    None
                    if lookup is None
                    else _PocaPackedGroupPosition(
                        lookup,
                        shared_values,
                    )
                )
                for lookup in position_lookups
            ]
            return _PocaPackedGroupObs(
                (tuple(positions),),
                int(values_bytes + lookup_bytes),
                input_rows=input_rows,
                unique_rows=unique_rows,
            )

        # The exact unique pool itself would violate the same RAM reserve used by
        # the previous packed implementation.  Fall back rather than weakening
        # that safety boundary.
        return _PocaRaggedGroupObs(fields)

    estimated_bytes = 0
    actual_members = int(counts.astype(np.int64, copy=False).sum())
    for spec in policy.behavior_spec.observation_specs:
        elements = (
            compact_width
            if compact_width is not None
            else int(np.prod(spec.shape, dtype=np.int64))
        )
        estimated_bytes += (
            actual_members
            * elements
            * np.dtype(np.float32).itemsize
        )
    if estimated_bytes > packed_limit:
        return _PocaRaggedGroupObs(fields)

    packed_fields = []
    packed_bytes = 0
    for field in fields:
        positions = []
        for position in range(max_groupmates):
            source_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if source_rows.size == 0:
                positions.append(None)
                continue
            if compact_projector is None:
                compact = np.stack(
                    [
                        np.asarray(
                            field[int(row)][position],
                            dtype=np.float32,
                        )
                        for row in source_rows
                    ],
                    axis=0,
                )
            else:
                compact = np.empty(
                    (int(source_rows.size), int(compact_width)),
                    dtype=np.float32,
                )
                for chunk_start in range(
                    0,
                    int(source_rows.size),
                    POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS,
                ):
                    chunk_rows = source_rows[
                        chunk_start :
                        chunk_start + POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS
                    ]
                    full_chunk = np.stack(
                        [
                            np.asarray(
                                field[int(row)][position],
                                dtype=np.float32,
                            )
                            for row in chunk_rows
                        ],
                        axis=0,
                    )
                    compact[
                        chunk_start :
                        chunk_start + int(chunk_rows.size)
                    ] = compact_projector(full_chunk)
            values = _poca_cpu_tensor(compact, torch.float32)
            lookup = np.full(size, -1, dtype=np.int32)
            lookup[source_rows] = np.arange(
                source_rows.size,
                dtype=np.int32,
            )
            positions.append(_PocaPackedGroupPosition(lookup, values))
            packed_bytes += (
                int(values.numel()) * int(values.element_size())
                + int(lookup.nbytes)
            )
        packed_fields.append(tuple(positions))
    return _PocaPackedGroupObs(
        packed_fields,
        packed_bytes,
        input_rows=actual_members,
        unique_rows=actual_members,
    )


POCA_DEDUP_MIN_SAVED_ROWS = 8


class _PocaPreparedGroupPosition:
    """Compact selected group rows plus their destination minibatch rows."""

    __slots__ = ("valid_rows", "_values", "source_values", "source_ids")

    def __init__(self, valid_rows, values, source_values=None, source_ids=None) -> None:
        self.valid_rows = valid_rows
        self._values = values
        # Retain the packed pool while its row identities are in use.
        self.source_values = source_values
        self.source_ids = source_ids

    @property
    def values(self):
        if self._values is None:
            import torch

            indices = torch.as_tensor(self.source_ids, dtype=torch.long)
            values = torch.empty(
                (len(indices), *self.source_values.shape[1:]),
                dtype=self.source_values.dtype,
                device="cpu",
                pin_memory=True,
            )
            torch.index_select(self.source_values, 0, indices, out=values)
            self._values = values
        return self._values


class _PocaPreparedGroupObs:
    """CPU-prepared compact group observations before GPU padding."""

    __slots__ = ("fields", "batch_size")

    def __init__(self, fields, batch_size: int) -> None:
        self.fields = tuple(tuple(field) for field in fields)
        self.batch_size = int(batch_size)


def _poca_group_obs_cache_nbytes(value) -> int:
    return int(value.nbytes) if isinstance(value, _PocaPackedGroupObs) else 0


def _move_poca_packed_group_obs(value, device):
    """Move packed group observation values while retaining CPU lookup metadata."""

    if not isinstance(value, _PocaPackedGroupObs):
        return value
    fields = []
    moved_values = {}
    for field in value.fields:
        positions = []
        for position in field:
            if position is None:
                positions.append(None)
                continue
            identity = id(position.values)
            moved = moved_values.get(identity)
            if moved is None:
                moved = position.values.to(device=device)
                moved_values[identity] = moved
            positions.append(
                _PocaPackedGroupPosition(
                    position.lookup,
                    moved,
                )
            )
        fields.append(tuple(positions))
    return _PocaPackedGroupObs(
        fields,
        value.nbytes,
        input_rows=value.input_rows,
        unique_rows=value.unique_rows,
    )


def _select_poca_ragged_group_obs(
    source,
    indices,
    groupmate_counts,
    device,
    *,
    non_blocking: bool = False,
    factorized: bool = False,
    pinned_staging=None,
):
    """Pack only the selected minibatch's real groupmate rows.

    ML-Agents normally pads every groupmate position across the complete PPO buffer.
    For Bees' large vector observation that can consume tens of GiB. Keep the original
    ragged rows in AgentBuffer and construct the temporary padded representation only
    for the current minibatch. Missing groupmates remain NaN so stock POCA masking
    semantics are unchanged.
    """

    import numpy as np
    import torch

    if not isinstance(
        source,
        (_PocaRaggedGroupObs, _PocaPackedGroupObs),
    ):
        return []
    indices = np.asarray(indices, dtype=np.int64)
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    max_groupmates = int(counts.max()) if counts.size else 0
    if max_groupmates <= 0:
        return []

    separated = []
    for field in source.fields:
        positions = []
        for position in range(max_groupmates):
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if valid_rows.size == 0:
                continue
            if isinstance(source, _PocaPackedGroupObs):
                packed_position = field[position]
                if packed_position is None:
                    continue
                compact_ids = packed_position.lookup[indices]
                selected_ids = compact_ids[valid_rows].astype(
                    np.int64,
                    copy=False,
                )
                packed_device = packed_position.values.device
                selected_indices = torch.as_tensor(
                    selected_ids, dtype=torch.long, device=packed_device,
                )
                if (pinned_staging is not None and non_blocking and
                        packed_device.type == "cpu" and device.type == "cuda"):
                    compact_tensor = pinned_staging.allocate(
                        (len(selected_indices), *packed_position.values.shape[1:]),
                        packed_position.values.dtype,
                    )
                    torch.index_select(packed_position.values, 0, selected_indices,
                                       out=compact_tensor)
                else:
                    compact_tensor = packed_position.values.index_select(0, selected_indices)
                if compact_tensor.device != device:
                    if (
                        non_blocking
                        and compact_tensor.device.type == "cpu"
                        and device.type == "cuda"
                        and not compact_tensor.is_pinned()
                    ):
                        compact_tensor = compact_tensor.pin_memory()
                    compact_tensor = compact_tensor.to(
                        device=device,
                        non_blocking=non_blocking,
                    )
            else:
                rows = [np.asarray(field[int(indices[row])][position], dtype=np.float32)
                        for row in valid_rows]
                if (pinned_staging is not None and non_blocking and
                        device.type == "cuda" and not factorized):
                    shape = rows[0].shape
                    compact_tensor = pinned_staging.allocate(
                        (len(rows), *shape), torch.float32,
                    )
                    destination = compact_tensor.numpy()
                    for row_index, row in enumerate(rows):
                        if row.shape != shape:
                            raise ValueError("native POCA group observation shapes differ")
                        destination[row_index] = row
                    compact = None
                else:
                    compact = np.stack(rows, axis=0)
                if factorized:
                    from bees_mlagents_factorized_poca import (
                        compact_group_observation_numpy,
                    )

                    compact = compact_group_observation_numpy(
                        compact
                    )
                if compact is not None:
                    compact_tensor = _poca_cpu_tensor(compact, torch.float32)
                if (
                    non_blocking
                    and device.type == "cuda"
                    and not compact_tensor.is_pinned()
                ):
                    compact_tensor = compact_tensor.pin_memory()
                compact_tensor = compact_tensor.to(
                    device=device,
                    non_blocking=non_blocking,
                )
            if valid_rows.size == len(indices):
                positions.append(compact_tensor)
                continue
            padded = torch.full(
                (len(indices), *compact_tensor.shape[1:]),
                float("nan"),
                dtype=compact_tensor.dtype,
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


def _poca_prepare_compact_group_obs(
    source,
    indices,
    groupmate_counts,
    *,
    factorized: bool = False,
    defer_packed_values: bool = False,
):
    """Select only real group rows on CPU; leave minibatch padding for CUDA."""

    import numpy as np
    import torch

    if not isinstance(
        source,
        (_PocaRaggedGroupObs, _PocaPackedGroupObs),
    ):
        return _PocaPreparedGroupObs((), len(indices))

    indices = np.asarray(indices, dtype=np.int64)
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    max_groupmates = int(counts.max()) if counts.size else 0
    # The same minibatch rows are valid for every observation field.
    # Compute each position's selection once and share it with the fields.
    valid_rows_by_position = tuple(
        np.flatnonzero(counts > position).astype(np.int64, copy=False)
        for position in range(max_groupmates)
    )
    source_rows_by_position = tuple(indices[rows] for rows in valid_rows_by_position)
    prepared_fields = []

    for field in source.fields:
        positions = []
        for position in range(max_groupmates):
            valid_rows = valid_rows_by_position[position]
            source_values = None
            selected_ids = None
            if valid_rows.size == 0:
                positions.append(None)
                continue

            if isinstance(source, _PocaPackedGroupObs):
                packed_position = field[position]
                if packed_position is None:
                    positions.append(None)
                    continue
                selected_ids = packed_position.lookup[
                    source_rows_by_position[position]
                ].astype(
                    np.int64,
                    copy=False,
                )
                source_values = packed_position.values
                if source_values.device.type != "cpu":
                    raise RuntimeError(
                        "POCA CPU group preparation received a non-CPU packed cache."
                    )
                if defer_packed_values:
                    if selected_ids.size and (
                        selected_ids.min() < 0 or selected_ids.max() >= source_values.shape[0]
                    ):
                        raise RuntimeError("POCA packed group lookup is out of range.")
                    values = None
                else:
                    selected_indices = torch.as_tensor(selected_ids, dtype=torch.long)
                    values = torch.empty(
                        (len(selected_ids), *source_values.shape[1:]),
                        dtype=source_values.dtype,
                        device=torch.device("cpu"),
                        pin_memory=True,
                    )
                    torch.index_select(
                        source_values, 0, selected_indices, out=values,
                    )
            else:
                compact = np.stack(
                    [
                        np.asarray(
                            field[int(indices[row])][position],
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

                    compact = compact_group_observation_numpy(
                        compact
                    )
                values = _poca_cpu_tensor(
                    compact,
                    torch.float32,
                )

            positions.append(
                _PocaPreparedGroupPosition(
                    valid_rows,
                    values,
                    source_values,
                    selected_ids,
                )
            )
        prepared_fields.append(tuple(positions))

    return _PocaPreparedGroupObs(
        prepared_fields,
        len(indices),
    )


def _poca_transfer_prepared_group_obs_compact(
    prepared,
    device,
):
    """Transfer only real prepared group rows for the factorized critic."""

    if not isinstance(prepared, _PocaPreparedGroupObs):
        return []
    if not prepared.fields:
        return []

    max_positions = max(
        (len(field) for field in prepared.fields),
        default=0,
    )
    members = []
    for position in range(max_positions):
        member = []
        for field in prepared.fields:
            prepared_position = (
                field[position]
                if position < len(field)
                else None
            )
            if prepared_position is None:
                raise RuntimeError(
                    "POCA prepared group fields disagree on groupmate positions."
                )
            values = prepared_position.values
            if values.device != device:
                values = values.to(
                    device=device,
                    non_blocking=True,
                )
            member.append(values)
        members.append(member)
    return members


def _poca_expand_prepared_group_obs(prepared, device):
    """Pad compact prepared rows on the target device in POCA's expected shape."""

    import torch

    if not isinstance(prepared, _PocaPreparedGroupObs):
        return []
    if not prepared.fields:
        return []

    separated = []
    device_rows = {}
    max_positions = max((len(field) for field in prepared.fields), default=0)
    for field in prepared.fields:
        positions = []
        for position in range(max_positions):
            prepared_position = (
                field[position]
                if position < len(field)
                else None
            )
            if prepared_position is None:
                positions.append(None)
                continue
            values = prepared_position.values
            if values.device != device:
                values = values.to(device=device, non_blocking=True)
            if len(prepared_position.valid_rows) == prepared.batch_size:
                positions.append(values)
                continue
            padded = torch.full(
                (prepared.batch_size, *tuple(values.shape[1:])),
                float("nan"),
                dtype=values.dtype,
                device=device,
            )
            row_key = id(prepared_position.valid_rows)
            rows = device_rows.get(row_key)
            if rows is None:
                rows = torch.as_tensor(
                    prepared_position.valid_rows, dtype=torch.long, device=device,
                )
                device_rows[row_key] = rows
            padded.index_copy_(
                0,
                rows,
                values,
            )
            positions.append(padded)
        separated.append(tuple(positions))

    members = []
    for position in range(max_positions):
        member = []
        for field in separated:
            value = field[position]
            if value is None:
                raise RuntimeError(
                    "POCA prepared group fields disagree on groupmate positions."
                )
            member.append(value)
        members.append(member)
    return members


def _poca_group_obs_uses_dedup(prepared, dedup_plan):
    """Check whether exact mappings make the prepared full-width values redundant."""

    if (
        not isinstance(prepared, _PocaPreparedGroupObs)
        or len(prepared.fields) != 1
        or not isinstance(dedup_plan, dict)
    ):
        return False
    positions = prepared.fields[0]
    mappings = dedup_plan.get("group_inverse")
    if (
        not isinstance(mappings, (list, tuple))
        or len(mappings) != len(positions)
        or any(position is None for position in positions)
    ):
        return False
    return all(
        int(mapping.numel()) == len(position.valid_rows)
        for position, mapping in zip(positions, mappings)
    )


def _poca_group_obs_placeholders(prepared, device, dedup_plan):
    """Create only POCA's NaN-validity surface when exact dedup mappings own values."""

    import torch

    if not _poca_group_obs_uses_dedup(prepared, dedup_plan):
        return None
    positions = prepared.fields[0]
    members = []
    for position in positions:
        if len(position.valid_rows) == prepared.batch_size:
            placeholder = torch.zeros(
                (prepared.batch_size, 1),
                dtype=torch.float32,
                device=device,
            )
        else:
            placeholder = torch.full(
                (prepared.batch_size, 1),
                float("nan"),
                dtype=torch.float32,
                device=device,
            )
            rows = torch.as_tensor(
                position.valid_rows,
                dtype=torch.long,
                device=device,
            )
            placeholder.index_fill_(0, rows, 0.0)
        members.append([placeholder])
    return members


def _poca_select_group_prepare_source(source, indices, *, pin_current=False):
    """Select CPU observations used by group padding and row deduplication."""

    import numpy as np
    import torch

    indices = np.asarray(indices, dtype=np.int64)
    index_tensor = torch.as_tensor(indices, dtype=torch.long)
    counts = np.asarray(
        source["groupmate_counts"][indices],
        dtype=np.int32,
    )
    def select_current(tensor):
        if pin_current and tensor.device.type == "cpu":
            # The CPU preparer subsequently transfers these same focal rows
            # to CUDA. Gather into pinned memory once, retaining its NumPy
            # view for deduplication and packing without another full copy.
            result = torch.empty(
                (len(indices), *tensor.shape[1:]), dtype=tensor.dtype,
                device="cpu", pin_memory=True,
            )
            torch.index_select(tensor, 0, index_tensor, out=result)
            return result
        return tensor.index_select(0, index_tensor)

    current_obs = [select_current(tensor) for tensor in source["current_obs"]]
    return {
        "current_obs": current_obs,
        "prepared_groupmate_obs": _poca_prepare_compact_group_obs(
            source["groupmate_obs"],
            indices,
            counts,
            factorized=bool(
                source.get("factorized_group_obs", False)
            ),
            defer_packed_values=not source.get("factorized_group_obs", False),
        ),
        "groupmate_counts": counts,
    }


def _poca_build_observation_dedup_plan(cached, *, pin_unique=False):
    """Find bit-identical current/group observations off the CUDA critical path.

    Episode ship identity + progress + faction form a cheap candidate key. Full
    float32 bit equality is still required before two rows share an encoding, so
    hash/key collisions cannot change the network's numerical semantics.
    """

    import hashlib
    import numpy as np
    import torch
    from bees_native_structure import (
        EPISODE_PROGRESS_INDEX,
        FACTION_INDEX,
    )

    if (
        cached is None
        or cached.get("factorized_group_obs", False)
        or len(cached.get("current_obs", ())) != 1
    ):
        return None
    current = cached["current_obs"][0]
    if current.device.type != "cpu" or current.ndim != 2:
        return None
    if int(current.shape[1]) != BEES_OBSERVATION_SIZE:
        return None

    counts = np.asarray(cached.get("groupmate_counts", ()), dtype=np.int32)
    if counts.shape[0] != int(current.shape[0]):
        return None
    # With no groupmates there is no cross-agent encoding to reuse. The
    # previous path still compared every 7,743-value focal observation and
    # built a dedup map that almost always failed its minimum-savings check.
    # The ordinary actor/critic path works on the original rows unchanged.
    if not np.any(counts):
        return None

    current_rows = np.asarray(current.detach().numpy(), dtype=np.float32)
    unique_rows = []
    unique_bits = []
    candidates = {}

    def intern(row):
        row = np.asarray(row, dtype=np.float32)
        bits = row.view(np.uint32)
        key = (
            int(bits[0]),
            int(bits[EPISODE_PROGRESS_INDEX]),
            int(bits[FACTION_INDEX]),
        )
        matches = candidates.setdefault(key, [])
        if isinstance(matches, list) and len(matches) >= 8:
            # Dense header buckets can otherwise compare every full row
            # against every earlier row. Hash candidates only when needed;
            # byte equality still decides whether rows are shared.
            hashed = {}
            for candidate in matches:
                digest = hashlib.blake2b(
                    np.ascontiguousarray(unique_bits[candidate]), digest_size=16,
                ).digest()
                hashed.setdefault(digest, []).append(candidate)
            candidates[key] = matches = hashed
        if isinstance(matches, dict):
            digest = hashlib.blake2b(np.ascontiguousarray(bits), digest_size=16).digest()
            matches = matches.setdefault(digest, [])
        for unique_index in matches:
            if np.array_equal(bits, unique_bits[unique_index]):
                return unique_index
        unique_index = len(unique_rows)
        unique_rows.append(row)
        unique_bits.append(bits)
        matches.append(unique_index)
        return unique_index

    current_inverse = np.empty((current_rows.shape[0],), dtype=np.int64)
    for row_index, row in enumerate(current_rows):
        current_inverse[row_index] = intern(row)

    group_inverse = []
    input_rows = int(current_rows.shape[0])
    packed_row_ids = {}
    prepared_group = cached.get("prepared_groupmate_obs")
    if isinstance(prepared_group, _PocaPreparedGroupObs):
        if len(prepared_group.fields) != 1:
            return None
        for prepared_position in prepared_group.fields[0]:
            if prepared_position is None:
                group_inverse.append(
                    torch.empty((0,), dtype=torch.long)
                )
                continue
            source_values = prepared_position.source_values
            source_ids = prepared_position.source_ids
            if source_values is not None and source_ids is not None:
                if (
                    source_values.device.type != "cpu"
                    or source_values.ndim != 2
                    or int(source_values.shape[1]) != BEES_OBSERVATION_SIZE
                ):
                    return None
                # Packed pool IDs were assigned only after exact float-bit
                # equality. Read the pool directly without gathering a full
                # observation for every occurrence in the minibatch.
                pool = packed_row_ids.get(id(source_values))
                if pool is None:
                    pool = (np.asarray(source_values.detach().numpy(), dtype=np.float32), {})
                    packed_row_ids[id(source_values)] = pool
                pool_rows, pool_ids = pool
                compact_inverse = np.empty(len(source_ids), dtype=np.int64)
                for compact_index, source_id in enumerate(source_ids):
                    source_id = int(source_id)
                    unique_index = pool_ids.get(source_id)
                    if unique_index is None:
                        unique_index = intern(pool_rows[source_id])
                        pool_ids[source_id] = unique_index
                    compact_inverse[compact_index] = unique_index
                member_count = len(source_ids)
            else:
                values = prepared_position.values
                if (
                    values.device.type != "cpu"
                    or values.ndim != 2
                    or int(values.shape[1]) != BEES_OBSERVATION_SIZE
                ):
                    return None
                member_rows = np.asarray(values.detach().numpy(), dtype=np.float32)
                compact_inverse = np.empty(member_rows.shape[0], dtype=np.int64)
                for compact_index, row in enumerate(member_rows):
                    compact_inverse[compact_index] = intern(row)
                member_count = member_rows.shape[0]
            input_rows += int(member_count)
            group_inverse.append(torch.from_numpy(compact_inverse))
    else:
        for position, member in enumerate(cached.get("groupmate_obs", ())):
            if (
                len(member) != 1
                or member[0].device.type != "cpu"
                or member[0].ndim != 2
                or int(member[0].shape[1]) != BEES_OBSERVATION_SIZE
            ):
                return None
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            compact_inverse = np.empty((valid_rows.size,), dtype=np.int64)
            if valid_rows.size:
                member_rows = np.asarray(
                    member[0].detach().numpy(),
                    dtype=np.float32,
                )
                for compact_index, row_index in enumerate(valid_rows):
                    compact_inverse[compact_index] = intern(
                        member_rows[int(row_index)]
                    )
            input_rows += int(valid_rows.size)
            group_inverse.append(torch.from_numpy(compact_inverse))

    unique_count = len(unique_rows)
    saved_rows = input_rows - unique_count
    if saved_rows < POCA_DEDUP_MIN_SAVED_ROWS:
        return None

    if pin_unique:
        unique = torch.empty(
            (unique_count, *current_rows.shape[1:]), dtype=torch.float32,
            device="cpu", pin_memory=True,
        )
        destination = unique.numpy()
        for index, row in enumerate(unique_rows):
            destination[index] = row
    else:
        unique = torch.from_numpy(np.stack(unique_rows, axis=0))
    return {
        "unique_obs": [unique],
        "current_inverse": torch.from_numpy(current_inverse),
        "group_inverse": group_inverse,
        "input_rows": int(input_rows),
        "unique_rows": int(unique_count),
        "saved_rows": int(saved_rows),
    }


def _poca_shared_focal_canonical_rows(cache):
    """Index exact focal-row duplicates once for a shared packed group cache."""
    import hashlib
    import numpy as np
    from bees_native_structure import EPISODE_PROGRESS_INDEX, FACTION_INDEX

    focal = cache.get("current_obs", ())
    groups = cache.get("groupmate_obs")
    if (cache.get("factorized_group_obs", False) or
            len(focal) != 1 or focal[0].device.type != "cpu" or
            str(focal[0].dtype) != "torch.float32" or not focal[0].is_contiguous() or
            focal[0].ndim != 2 or focal[0].shape[1] != BEES_OBSERVATION_SIZE or
            not isinstance(groups, _PocaPackedGroupObs) or len(groups.fields) != 1):
        return None
    if not any(position is not None for position in groups.fields[0]):
        return None
    if any(position is not None and position.values is not focal[0]
           for position in groups.fields[0]):
        return None
    rows = focal[0].detach().numpy().view(np.uint32)
    canonical = np.empty(len(rows), dtype=np.int64)
    candidates = {}
    for index, row in enumerate(rows):
        key = (int(row[0]), int(row[EPISODE_PROGRESS_INDEX]), int(row[FACTION_INDEX]))
        matches = candidates.setdefault(key, [])
        if isinstance(matches, list) and len(matches) >= 8:
            # Crowded headers can otherwise make a full-update scan
            # quadratic. Hash full rows only for these buckets.
            hashed = {}
            for candidate in matches:
                digest = hashlib.blake2b(rows[candidate], digest_size=16).digest()
                hashed.setdefault(digest, []).append(candidate)
            candidates[key] = matches = hashed
        if isinstance(matches, dict):
            digest = hashlib.blake2b(row, digest_size=16).digest()
            bucket = matches.setdefault(digest, [])
        else:
            bucket = matches
        for candidate in bucket:
            if np.array_equal(row, rows[candidate]):
                canonical[index] = candidate
                break
        else:
            canonical[index] = index
            bucket.append(index)
    return canonical


def _poca_shared_focal_dedup_plan(
    cache, canonical, indices, *, include_focal_indices=False, pin_unique=False,
):
    """Build the same minibatch encoding map using preverified shared rows."""
    import numpy as np
    import torch

    indices = np.asarray(indices, dtype=np.int64)
    counts = cache["groupmate_counts"][indices]
    if not counts.size or not np.any(counts):
        return None
    unique_rows = []
    local_ids = {}

    def intern(global_row):
        representative = int(canonical[global_row])
        local = local_ids.get(representative)
        if local is None:
            local = len(unique_rows)
            local_ids[representative] = local
            unique_rows.append(representative)
        return local

    current_inverse = np.fromiter(
        (intern(int(row)) for row in indices), dtype=np.int64, count=len(indices),
    )
    group_inverse = []
    input_rows = len(indices)
    for position_index in range(int(counts.max())):
        position = cache["groupmate_obs"].fields[0][position_index]
        valid = np.flatnonzero(counts > position_index)
        if position is None:
            raise ValueError("shared POCA group cache is missing a populated position")
        group_rows = position.lookup[indices[valid]]
        if np.any(group_rows < 0) or np.any(group_rows >= len(canonical)):
            raise ValueError("shared POCA group cache has an invalid focal row")
        inverse = np.fromiter(
            (intern(int(row)) for row in group_rows), dtype=np.int64, count=len(valid),
        )
        group_inverse.append(torch.from_numpy(inverse))
        input_rows += len(valid)
    saved_rows = input_rows - len(unique_rows)
    if saved_rows < POCA_DEDUP_MIN_SAVED_ROWS:
        return None
    plan = {
        "current_inverse": torch.from_numpy(current_inverse),
        "group_inverse": group_inverse,
        "input_rows": int(input_rows),
        "unique_rows": len(unique_rows),
        "saved_rows": int(saved_rows),
    }
    unique_indices = torch.tensor(unique_rows, dtype=torch.long)
    focal = cache["current_obs"][0]
    if pin_unique and not include_focal_indices and focal.device.type == "cpu":
        unique = torch.empty(
            (len(unique_indices), *focal.shape[1:]), dtype=focal.dtype,
            device="cpu", pin_memory=True,
        )
        torch.index_select(focal, 0, unique_indices, out=unique)
    else:
        unique = focal.index_select(0, unique_indices)
    plan["unique_obs"] = [unique]
    if include_focal_indices:
        plan["focal_indices"] = unique_indices
    return plan
