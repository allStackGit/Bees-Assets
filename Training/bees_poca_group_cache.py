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
