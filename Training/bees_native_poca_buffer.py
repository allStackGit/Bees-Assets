"""Native trajectory fields and bounded update storage for Bees POCA."""

from collections import deque
from collections.abc import MutableMapping, Sequence


class NativePocaFieldKey:
    """Framework-independent labels for the native trajectory fields."""

    ACTION_MASK = "action_mask"
    CONTINUOUS_ACTION = "continuous_action"
    NEXT_CONT_ACTION = "next_continuous_action"
    CONTINUOUS_LOG_PROBS = "continuous_log_probs"
    DISCRETE_ACTION = "discrete_action"
    NEXT_DISC_ACTION = "next_discrete_action"
    DISCRETE_LOG_PROBS = "discrete_log_probs"
    DONE = "done"
    ENVIRONMENT_REWARDS = "environment_rewards"
    MASKS = "masks"
    MEMORY = "memory"
    CRITIC_MEMORY = "critic_memory"
    BASELINE_MEMORY = "poca_baseline_memory"
    PREV_ACTION = "prev_action"
    ADVANTAGES = "advantages"
    GROUP_DONES = "group_dones"
    GROUPMATE_REWARDS = "groupmate_rewards"
    GROUP_REWARD = "group_reward"
    GROUP_CONTINUOUS_ACTION = "group_continuous_action"
    GROUP_DISCRETE_ACTION = "group_discrete_action"
    GROUP_NEXT_CONT_ACTION = "group_next_continuous_action"
    GROUP_NEXT_DISC_ACTION = "group_next_discrete_action"


class NativePocaObservationPrefix:
    """Framework-independent observation field prefixes."""

    OBSERVATION = "obs"
    NEXT_OBSERVATION = "next_obs"
    GROUP_OBSERVATION = "group_obs"
    NEXT_GROUP_OBSERVATION = "next_group_obs"


class NativePocaRewardKeyPrefix:
    """Framework-independent reward and value field prefixes."""

    REWARDS = "rewards"
    # PPO value clipping compares rollout predictions against returns.
    VALUE_ESTIMATES = "value_estimates"
    RETURNS = "returns"
    ADVANTAGE = "advantage"
    BASELINES = "baselines"


_FRAMEWORK_TO_NATIVE_POCA_KEYS = {
    "groupmate_reward": NativePocaFieldKey.GROUPMATE_REWARDS,
    "group_discrete_aaction": NativePocaFieldKey.GROUP_DISCRETE_ACTION,
    "next_disc_action": NativePocaFieldKey.NEXT_DISC_ACTION,
    "group_next_cont_action": NativePocaFieldKey.GROUP_NEXT_CONT_ACTION,
    "group_next_disc_action": NativePocaFieldKey.GROUP_NEXT_DISC_ACTION,
}


def _validate_native_poca_sequence_length(sequence_length):
    if type(sequence_length) is not int or sequence_length <= 0:
        raise ValueError("native POCA sequence length must be a positive integer")
    return sequence_length


def _native_poca_sequence_indices(order, sequence_length):
    """Expand a sequence permutation into shared numeric row indices."""
    import numpy as np

    sequences = np.asarray(order, dtype=np.intp)
    if sequences.ndim != 1 or np.any(sequences < 0):
        raise ValueError("native PPO sequence indices must be nonnegative and one-dimensional")
    if sequence_length == 1:
        return sequences
    return (sequences[:, None] * sequence_length +
            np.arange(sequence_length, dtype=np.intp)).reshape(-1)


def native_poca_zero_reward_row(row):
    """Recognize a shared native cohort whose scalar rewards are all zero."""
    check = getattr(row, "is_zero_reward", None)
    return callable(check) and check()


def canonical_native_poca_key(key):
    """Normalize framework enum keys to the native buffer's stable labels."""
    if isinstance(key, tuple) and len(key) == 2:
        prefix = getattr(key[0], "value", key[0])
        if isinstance(prefix, str):
            return prefix, key[1]
        return key
    value = getattr(key, "value", key)
    if isinstance(value, str):
        return _FRAMEWORK_TO_NATIVE_POCA_KEYS.get(value, value)
    return key


def _padded_native_poca_rows(rows, pad_value, dtype):
    import numpy as np

    dtype = dtype or np.float32
    if rows and not isinstance(rows[0], Sequence):
        return np.asanyarray(rows, dtype=dtype)
    shape = next((entry[0].shape for entry in rows if entry), None)
    if shape is None:
        return []

    max_sequences = max(map(len, rows), default=0)
    batches = []
    for sequence in range(max_sequences):
        batch = np.full((len(rows), *shape), pad_value, dtype=dtype)
        for row, entry in enumerate(rows):
            if sequence < len(entry):
                batch[row] = entry[sequence]
        batches.append(batch)
    return batches


class NativePocaField(list):
    """The row and padding operations consumed by the native PPO path."""

    def __init__(self, values=()):
        super().__init__(values)
        self.padding_value = 0.0

    def __getitem__(self, index):
        value = super().__getitem__(index)
        return NativePocaField(value) if isinstance(index, slice) else value

    @property
    def contains_lists(self):
        return bool(self) and isinstance(self[0], Sequence)

    def append(self, value, padding_value=0.0):
        super().append(value)
        self.padding_value = padding_value

    def extend_extrinsic_rewards(
        self, individual_rewards, groupmate_rewards, group_rewards, strength,
    ):
        """Append fused Bees extrinsic rewards without temporary reward arrays."""
        import numpy as np

        count = len(individual_rewards)
        if groupmate_rewards is not None and len(groupmate_rewards) != count:
            raise ValueError("native POCA groupmate rewards do not match trajectory length")
        if group_rewards is not None and len(group_rewards) != count:
            raise ValueError("native POCA group rewards do not match trajectory length")

        total = 0.0
        for index in range(count):
            reward = np.float32(individual_rewards[index])
            if groupmate_rewards is not None:
                row = groupmate_rewards[index]
                reward = np.float32(
                    reward + np.float32(0 if native_poca_zero_reward_row(row) else sum(row))
                )
            if group_rewards is not None:
                reward = np.float32(reward + np.float32(group_rewards[index]))
            reward = np.float32(reward * strength)
            self.append(reward)
            total += float(reward)
        return total

    def set(self, values):
        self[:] = values

    def reset_field(self):
        self.clear()

    def copy_rows_to(self, destination):
        """Copy numeric rows into the learner's existing dense allocation."""
        import numpy as np

        if (not isinstance(destination, np.ndarray) or destination.ndim == 0 or
                destination.shape[0] != len(self)):
            raise ValueError("native POCA row destination has the wrong length")
        if not self:
            return
        try:
            # NumPy 1.23 supports stack(out=...) but has no casting
            # argument. Incompatible dtypes use the validated fallback.
            np.stack(self, axis=0, out=destination)
            return
        except (TypeError, ValueError):
            # Validate rows individually when stack cannot use the destination
            # or when the installed NumPy does not support its out argument.
            pass
        for index, row in enumerate(self):
            values = np.asarray(row, dtype=destination.dtype)
            if values.shape != destination.shape[1:]:
                raise ValueError(f"invalid native POCA row shape at {index}")
            destination[index] = values

    def to_ndarray(self):
        import numpy as np

        return np.array(self)

    def padded_to_batch(self, pad_value=0, dtype=None):
        return _padded_native_poca_rows(self, pad_value, dtype)

    def get_batch(self, batch_size=None, training_length=1, sequential=True):
        import numpy as np

        if training_length is None:
            training_length = 1
        training_length = _validate_native_poca_sequence_length(training_length)
        if sequential:
            leftover = len(self) % training_length
            available = len(self) // training_length + int(leftover != 0)
            if batch_size is None:
                batch_size = available
            if batch_size > available:
                raise ValueError("native PPO field batch exceeds its available rows")
            if batch_size * training_length > len(self):
                if self.contains_lists:
                    padding = []
                else:
                    padding = np.asarray(self[-1], dtype=np.float32) * self.padding_value
                return self[:] + [padding] * (training_length - leftover)
            return self[len(self) - batch_size * training_length:]

        if batch_size is None:
            batch_size = len(self) - training_length + 1
        if len(self) - training_length + 1 < batch_size:
            raise ValueError("native PPO overlapping field batch exceeds its rows")
        result = []
        for end in range(len(self) - batch_size + 1, len(self) + 1):
            result.extend(self[end - training_length:end])
        return result


class NativePocaPreallocatedField:
    """Fixed-capacity scalar/small-vector storage or row references for one PPO field."""

    SMALL_NUMERIC_ROW_ELEMENTS = 32
    SHUFFLE_SCRATCH_LIMIT_BYTES = 8 << 20

    __slots__ = ("_rows", "_capacity", "_length", "_borrowed", "padding_value")

    def __init__(self, capacity, padding_value=0.0):
        import numpy as np

        self._capacity = capacity
        self._rows = np.empty(capacity, dtype=object)
        self._length = 0
        self._borrowed = False
        self.padding_value = padding_value

    @staticmethod
    def _scalar_numeric_dtype(value):
        import numpy as np

        if not np.isscalar(value):
            return None
        dtype = np.asarray(value).dtype
        return dtype if dtype.kind in "biuf" else None

    @staticmethod
    def _small_numeric_row(value):
        import numpy as np

        if (not isinstance(value, np.ndarray) or value.ndim == 0 or
                not 0 < value.size <= NativePocaPreallocatedField.SMALL_NUMERIC_ROW_ELEMENTS or
                value.dtype.kind not in "biuf"):
            return None
        return value.shape, value.dtype

    def _promote_to_object(self):
        import numpy as np

        rows = np.empty(self._capacity, dtype=object)
        for index in range(self._length):
            rows[index] = self._rows[index]
        self._rows = rows
        self._borrowed = False

    def _prepare_numeric_dtype(self, incoming):
        import numpy as np

        if incoming == self._rows.dtype:
            return
        dtype = np.result_type(self._rows.dtype, incoming)
        if dtype != self._rows.dtype:
            rows = np.empty((self._capacity, *self._rows.shape[1:]), dtype=dtype)
            rows[:self._length] = self._rows[:self._length]
            self._rows = rows
            self._borrowed = False

    def _prepare_value_storage(self, value):
        import numpy as np

        row = self._small_numeric_row(value)
        if row is not None:
            shape, incoming = row
            if self._rows.dtype == object:
                if self._length:
                    return False
                self._rows = np.empty((self._capacity, *shape), dtype=incoming)
                return True
            if self._rows.ndim == 1 or self._rows.shape[1:] != shape:
                if self._length:
                    self._promote_to_object()
                    return False
                self._rows = np.empty((self._capacity, *shape), dtype=incoming)
                return True
            self._prepare_numeric_dtype(incoming)
            return True

        if isinstance(value, np.ndarray):
            if self._rows.dtype != object:
                self._promote_to_object()
            return False

        incoming = self._scalar_numeric_dtype(value)
        if incoming is None:
            if self._rows.dtype != object:
                self._promote_to_object()
            return False
        if self._rows.dtype == object:
            if self._length:
                return False
            self._rows = np.empty(self._capacity, dtype=incoming)
        elif self._rows.ndim > 1:
            if self._length:
                self._promote_to_object()
                return False
            self._rows = np.empty(self._capacity, dtype=incoming)
        else:
            self._prepare_numeric_dtype(incoming)
        return self._rows.dtype != object

    def __len__(self):
        return self._length

    def bind_empty_numeric_storage(self, rows):
        """Use a caller-owned scalar slice for this empty field's lifetime."""
        import numpy as np

        if (self._length or not isinstance(rows, np.ndarray) or rows.ndim != 1 or
                rows.dtype.kind not in "biuf" or not rows.flags.c_contiguous or
                not rows.flags.writeable or len(rows) != self._capacity):
            raise ValueError("native POCA borrowed storage must match the empty field")
        self._rows = rows
        self._borrowed = True

    def adopt_numeric_rows(self, rows):
        """Expose a completed batch slice until this field is reset."""
        self.bind_empty_numeric_storage(rows)
        self._length = len(rows)

    def __iter__(self):
        return iter(self._rows[:self._length])

    def __getitem__(self, index):
        if isinstance(index, slice):
            rows = (
                self._rows[position]
                for position in range(*index.indices(self._length))
            )
            return self._copy_field(rows)
        if index < 0:
            index += self._length
        if not 0 <= index < self._length:
            raise IndexError("native POCA preallocated field index out of range")
        return self._rows[index]

    def __array__(self, dtype=None, copy=None):
        import numpy as np

        if copy is False:
            raise ValueError("native POCA preallocated fields cannot expose a zero-copy array")
        rows = self._rows[:self._length]
        if self._rows.dtype != object:
            return np.asarray(rows, dtype=dtype).copy()
        return np.asarray(rows.tolist(), dtype=dtype)

    def _numeric_array_view(self):
        """Borrow contiguous numeric storage for an ownership-transferring consumer."""
        if self._rows.dtype.kind not in "biuf":
            return None
        return self._rows[:self._length]

    @property
    def contains_lists(self):
        return bool(self) and isinstance(self[0], Sequence)

    def append(self, value, padding_value=0.0):
        if self._length >= len(self._rows):
            raise OverflowError("native POCA preallocated field capacity exceeded")
        self._prepare_value_storage(value)
        self._rows[self._length] = value
        self._length += 1
        self.padding_value = padding_value

    def extend(self, values):
        import numpy as np

        count = len(values)
        end = self._length + count
        if end > len(self._rows):
            raise OverflowError("native POCA preallocated field capacity exceeded")

        def numeric_source_array():
            view = getattr(values, "_numeric_array_view", None)
            if callable(view):
                borrowed = view()
                if borrowed is not None:
                    return borrowed
            try:
                return np.asarray(values)
            except (TypeError, ValueError):
                return None

        if count:
            if self._length == 0:
                self.padding_value = getattr(
                    values, "padding_value", self.padding_value,
                )
            first_row = self._small_numeric_row(values[0])
            if first_row is not None:
                numeric_source = numeric_source_array()
                shape, _ = first_row
                if (numeric_source is not None and
                        numeric_source.shape == (count, *shape) and
                        numeric_source.dtype.kind in "biuf"):
                    numeric_storage = self._prepare_value_storage(values[0])
                    if numeric_storage:
                        self._prepare_numeric_dtype(numeric_source.dtype)
                    if numeric_storage and self._rows.dtype != object:
                        self._rows[self._length:end] = numeric_source
                        self._length = end
                        return
                if self._rows.dtype != object:
                    self._promote_to_object()
                self._rows[self._length:end] = np.fromiter(
                    iter(values), dtype=object, count=count,
                )
                self._length = end
                return
            first_dtype = self._scalar_numeric_dtype(values[0])
            if self._rows.dtype == object and self._length:
                source = np.fromiter(iter(values), dtype=object, count=count)
            elif first_dtype is None:
                if self._rows.dtype != object:
                    self._promote_to_object()
                source = np.fromiter(iter(values), dtype=object, count=count)
            else:
                numeric_source = numeric_source_array()
                if (numeric_source is not None and numeric_source.ndim == 1 and
                        numeric_source.dtype.kind in "biuf"):
                    # The initial object array is a placeholder. Promote it
                    # before dtype inference, which would otherwise retain
                    # object storage for every scalar trajectory extension.
                    if self._rows.dtype == object and not self._length:
                        self._rows = np.empty(self._capacity, dtype=numeric_source.dtype)
                    if self._rows.ndim > 1:
                        if self._length:
                            self._promote_to_object()
                        else:
                            self._rows = np.empty(
                                self._capacity, dtype=numeric_source.dtype,
                            )
                    self._prepare_numeric_dtype(numeric_source.dtype)
                    if self._rows.dtype == object:
                        source = np.fromiter(iter(values), dtype=object, count=count)
                    else:
                        source = numeric_source
                else:
                    if self._rows.dtype != object:
                        self._promote_to_object()
                    source = np.fromiter(iter(values), dtype=object, count=count)
            self._rows[self._length:end] = source
            self._length = end

    def fill_scalar(self, value, count):
        """Append repeated numeric scalar rows without a staging array."""
        import numpy as np

        if type(count) is not int or count < 0:
            raise ValueError("native POCA scalar fill count must be nonnegative")
        end = self._length + count
        if end > self._capacity:
            raise OverflowError("native POCA preallocated field capacity exceeded")
        if count == 0:
            return
        if (self._scalar_numeric_dtype(value) is None or
                not self._prepare_value_storage(value) or
                self._rows.ndim != 1 or self._rows.dtype.kind not in "biuf"):
            raise ValueError("native POCA scalar fill requires numeric scalar storage")
        self._rows[self._length:end] = value
        self._length = end

    def extend_extrinsic_rewards(
        self, individual_rewards, groupmate_rewards, group_rewards, strength,
    ):
        """Fuse Bees' reward streams directly into this bounded float field."""
        import numpy as np

        count = len(individual_rewards)
        end = self._length + count
        if end > self._capacity:
            raise OverflowError("native POCA preallocated field capacity exceeded")
        if groupmate_rewards is not None and len(groupmate_rewards) != count:
            raise ValueError("native POCA groupmate rewards do not match trajectory length")
        if group_rewards is not None and len(group_rewards) != count:
            raise ValueError("native POCA group rewards do not match trajectory length")

        if self._rows.dtype == object:
            if self._length:
                raise TypeError("cannot fuse numeric rewards into an object POCA field")
            self._rows = np.empty(self._capacity, dtype=np.float32)
        elif self._rows.ndim != 1:
            if self._length:
                raise TypeError("cannot fuse scalar rewards into a vector POCA field")
            self._rows = np.empty(self._capacity, dtype=np.float32)
        else:
            self._prepare_numeric_dtype(np.dtype(np.float32))

        def numeric_rows(values):
            view = getattr(values, "_numeric_array_view", None)
            if callable(view):
                borrowed = view()
                if borrowed is not None:
                    return borrowed
            return np.asarray(values, dtype=np.float32)

        individual = numeric_rows(individual_rewards)
        if individual.shape != (count,):
            raise ValueError("native POCA individual rewards must be scalar rows")
        output = self._rows[self._length:end]
        np.copyto(output, individual, casting="unsafe")
        if groupmate_rewards is not None:
            if all(native_poca_zero_reward_row(row) for row in groupmate_rewards):
                np.add(output, np.float32(0), out=output)
            else:
                for index, row in enumerate(groupmate_rewards):
                    reward = 0 if native_poca_zero_reward_row(row) else sum(row)
                    output[index] = np.float32(output[index] + np.float32(reward))
        if group_rewards is not None:
            group = numeric_rows(group_rewards)
            if group.shape != (count,):
                raise ValueError("native POCA group rewards must be scalar rows")
            np.add(output, group, out=output, casting="unsafe")
        np.multiply(output, strength, out=output, casting="unsafe")
        self._length = end
        return np.sum(output)

    def set(self, values):
        if len(values) > self._capacity:
            raise OverflowError("native POCA preallocated field capacity exceeded")
        self.clear()
        self.extend(values)

    def set_difference(self, left, right):
        """Write a scalar-row difference directly into this bounded field."""
        import numpy as np

        left_rows = np.asarray(left, dtype=np.float32)
        right_rows = np.asarray(right, dtype=np.float32)
        if left_rows.ndim != 1 or right_rows.shape != left_rows.shape:
            raise ValueError("native POCA advantage rows must be matching scalars")
        count = len(left_rows)
        if count > self._capacity:
            raise OverflowError("native POCA preallocated field capacity exceeded")

        self.clear()
        if self._rows.dtype == object or self._rows.ndim != 1:
            self._rows = np.empty(self._capacity, dtype=np.float32)
        else:
            self._prepare_numeric_dtype(np.dtype(np.float32))
        output = self._rows[:count]
        np.subtract(left_rows, right_rows, out=output, casting="unsafe")
        self._length = count
        return output

    def shuffle_sequences(self, order, sequence_length, *, row_indices=None):
        """Reorder sequence blocks, using bounded scratch for numeric fields."""
        sequence_length = _validate_native_poca_sequence_length(sequence_length)
        selected = len(order) * sequence_length
        if selected > self._length:
            raise ValueError("native PPO shuffle exceeds its available rows")

        if selected and self._rows.dtype.kind in "biuf" and (
                self._rows[:selected].nbytes <= self.SHUFFLE_SCRATCH_LIMIT_BYTES):
            import numpy as np

            if row_indices is None:
                row_indices = _native_poca_sequence_indices(order, sequence_length)
            # Keep the original allocation, including any borrowed storage.
            # take() completes before the destination is overwritten.
            self._rows[:selected] = np.take(self._rows, row_indices, axis=0)
            self._length = selected
            return

        # `order` is a permutation of whole sequences. Rotate each cycle
        # in place instead of copying every active row into a second
        # capacity-sized array on each PPO shuffle. Reuse one sequence-sized
        # scratch allocation across all nontrivial permutation cycles.
        visited = bytearray(len(order))
        scratch = None
        for start_sequence in range(len(order)):
            if visited[start_sequence]:
                continue
            start = start_sequence * sequence_length
            if int(order[start_sequence]) == start_sequence:
                visited[start_sequence] = 1
                continue
            if scratch is None:
                scratch = self._rows[start:start + sequence_length].copy()
            else:
                scratch[:] = self._rows[start:start + sequence_length]
            destination_sequence = start_sequence
            while True:
                source_sequence = int(order[destination_sequence])
                visited[destination_sequence] = 1
                destination = destination_sequence * sequence_length
                if source_sequence == start_sequence:
                    self._rows[destination:destination + sequence_length] = scratch
                    break
                source = source_sequence * sequence_length
                self._rows[destination:destination + sequence_length] = (
                    self._rows[source:source + sequence_length]
                )
                destination_sequence = source_sequence
        if selected < self._length:
            if self._rows.dtype == object:
                self._rows[selected:self._length] = None
        self._length = selected

    def clear(self):
        if self._borrowed:
            import numpy as np

            # A reset field may be reused independently of its former batch.
            self._rows = np.empty(self._capacity, dtype=object)
            self._borrowed = False
        if self._length and self._rows.dtype == object:
            self._rows[:self._length] = None
        self._length = 0

    def reset_field(self):
        self.clear()

    def to_ndarray(self):
        return self.__array__()

    def padded_to_batch(self, pad_value=0, dtype=None):
        return _padded_native_poca_rows(self, pad_value, dtype)

    def get_batch(self, batch_size=None, training_length=1, sequential=True):
        import numpy as np

        if training_length is None:
            training_length = 1
        training_length = _validate_native_poca_sequence_length(training_length)
        if sequential:
            leftover = self._length % training_length
            available = self._length // training_length + int(leftover != 0)
            if batch_size is None:
                batch_size = available
            if batch_size > available:
                raise ValueError(
                    "native PPO field batch exceeds its available rows"
                )
            selected = batch_size * training_length
            if selected > self._length:
                result = self._copy_field(self)
                if self.contains_lists:
                    padding = []
                else:
                    padding = (
                        np.asarray(self[-1], dtype=np.float32)
                        * self.padding_value
                    )
                return result + [padding] * (training_length - leftover)
            return self[self._length - selected:]

        if batch_size is None:
            batch_size = self._length - training_length + 1
        if self._length - training_length + 1 < batch_size:
            raise ValueError("native PPO overlapping field batch exceeds its rows")
        result = []
        for end in range(self._length - batch_size + 1, self._length + 1):
            result.extend(self[end - training_length:end])
        return result

    def _copy_field(self, values):
        field = NativePocaField(values)
        field.padding_value = self.padding_value
        return field


class NativePocaDenseField(NativePocaPreallocatedField):
    """Preallocated numeric rows for the focal observations of an update."""

    PINNED_LIMIT_BYTES = 256 << 20

    def __init__(self, capacity, padding_value=0.0, *, pin_memory=False):
        super().__init__(capacity, padding_value)
        self._pin_memory = pin_memory

    def _prepare_value_storage(self, value):
        import numpy as np

        if (self._pin_memory and not self._length and self._rows.dtype == object and
                isinstance(value, np.ndarray) and value.dtype == np.float32 and
                value.ndim > 0 and value.size and
                self._capacity * value.nbytes <= self.PINNED_LIMIT_BYTES):
            import torch

            try:
                # The ndarray retains the tensor as its base, so the pinned
                # allocation lives with the update field through every epoch.
                self._rows = torch.empty(
                    (self._capacity, *value.shape), dtype=torch.float32,
                    device="cpu", pin_memory=True,
                ).numpy()
                return True
            except (RuntimeError, MemoryError):
                # Pinning is optional when the host cannot lock more pages.
                pass
        self._pin_memory = False
        return super()._prepare_value_storage(value)

    @classmethod
    def _small_numeric_row(cls, value):
        import numpy as np

        if (not isinstance(value, np.ndarray) or value.ndim == 0 or
                not value.size or value.dtype.kind not in "biuf"):
            return None
        return value.shape, value.dtype

    def extend(self, values):
        import numpy as np

        count = len(values)
        end = self._length + count
        if end > self._capacity:
            raise OverflowError("native POCA dense field capacity exceeded")
        if not count:
            return
        first = values[0]
        if self._small_numeric_row(first) is None or not self._prepare_value_storage(first):
            raise ValueError("native POCA dense field requires numeric rows of one shape")
        destination = self._rows[self._length:end]
        view = getattr(values, "_numeric_array_view", None)
        source = values if isinstance(values, np.ndarray) else view() if callable(view) else None
        if source is not None:
            if source.shape != destination.shape:
                raise ValueError("native POCA dense field row shape changed")
            destination[:] = source
        elif callable(getattr(values, "copy_rows_to", None)):
            values.copy_rows_to(destination)
        elif isinstance(values, NativePocaPreallocatedField):
            try:
                np.stack(values._rows[:count], axis=0, out=destination)
            except (TypeError, ValueError):
                self._copy_dense_rows(values, destination)
        else:
            self._copy_dense_rows(values, destination)
        self._length = end

    @staticmethod
    def _copy_dense_rows(values, destination):
        import numpy as np

        for index, row in enumerate(values):
            row = np.asarray(row)
            if row.shape != destination.shape[1:]:
                raise ValueError("native POCA dense field row shape changed")
            destination[index] = row


class NativePocaFieldView:
    """Read-only row window used while an optimizer consumes a minibatch."""

    __slots__ = ("_field", "_start", "_stop", "_indices", "_selection_cache")

    def __init__(self, field, start=0, stop=None, indices=None, selection_cache=None):
        self._field = field
        self._indices = indices
        self._selection_cache = selection_cache
        if indices is None:
            self._start, self._stop, _ = slice(
                start, len(field) if stop is None else stop,
            ).indices(len(field))
        else:
            self._start, self._stop = 0, len(indices)

    def reset_indexed(self, field, indices, selection_cache=None):
        """Rebind a reusable minibatch view after its previous update finishes."""
        self._field = field
        self._indices = indices
        self._selection_cache = selection_cache
        self._start, self._stop = 0, len(indices)

    def __len__(self):
        return max(0, self._stop - self._start)

    def __iter__(self):
        if self._indices is not None:
            return (self._field[int(index)] for index in self._indices)
        return (self._field[index] for index in range(self._start, self._stop))

    def __getitem__(self, index):
        if isinstance(index, slice):
            return NativePocaField(
                self[position] for position in range(*index.indices(len(self)))
            )
        length = len(self)
        if index < 0:
            index += length
        if not 0 <= index < length:
            raise IndexError("native POCA field view index out of range")
        source_index = (
            int(self._indices[index]) if self._indices is not None
            else self._start + index
        )
        return self._field[source_index]

    def copy_rows_to(self, destination):
        """Copy a minibatch window directly into its owning dense buffer."""
        import numpy as np

        if (not isinstance(destination, np.ndarray) or destination.ndim == 0 or
                destination.shape[0] != len(self)):
            raise ValueError("native POCA row destination has the wrong length")
        if not len(self):
            return
        field = self._field
        view = getattr(field, "_numeric_array_view", None)
        rows = field if isinstance(field, np.ndarray) else view() if callable(view) else None
        if rows is not None and rows.dtype.kind in "biuf":
            if rows.shape[1:] != destination.shape[1:]:
                raise ValueError("native POCA dense field row shape changed")
            if self._indices is None:
                destination[:] = rows[self._start:self._stop]
            elif rows.dtype == destination.dtype:
                # All views in this minibatch share the same indices. Check
                # and normalize them once per source length before using
                # clip mode, which avoids NumPy's buffered output copy.
                key = ("validated_indices", len(rows))
                indices = (self._selection_cache.get(key)
                           if self._selection_cache is not None else None)
                if indices is None:
                    indices = np.asarray(self._indices)
                    if indices.ndim != 1 or indices.dtype.kind not in "iu":
                        np.take(rows, self._indices, axis=0, out=destination)
                        return
                    minimum, maximum = int(indices.min()), int(indices.max())
                    if minimum < -len(rows) or maximum >= len(rows):
                        raise IndexError("native POCA field view index out of range")
                    indices = indices.astype(np.intp, copy=False)
                    if minimum < 0:
                        indices = np.where(indices < 0, indices + len(rows), indices)
                    if self._selection_cache is not None:
                        self._selection_cache[key] = indices
                np.take(rows, indices, axis=0, out=destination, mode="clip")
            else:
                destination[:] = rows[self._indices]
            return
        if isinstance(field, NativePocaSegmentedField):
            schema = field._numeric_segment_schema()
            if schema is not None:
                if schema[0] != destination.shape[1:]:
                    raise ValueError("native POCA dense field row shape changed")
                if self._indices is not None:
                    field._take_numeric_rows(
                        self._indices, destination.dtype, self._selection_cache,
                        destination=destination,
                    )
                    return
                field._copy_numeric_range_to(destination, 0, self._start, len(self))
                return
        NativePocaDenseField._copy_dense_rows(self, destination)

    def __array__(self, dtype=None, copy=None):
        import numpy as np

        source = self._field if isinstance(self._field, np.ndarray) else None
        numeric_view = getattr(self._field, "_numeric_array_view", None)
        if callable(numeric_view):
            source = numeric_view()
        if source is not None and source.dtype.kind in "biuf":
            if self._indices is None:
                rows = source[self._start:self._stop]
                zero_copy = True
            else:
                rows = source[self._indices]
                zero_copy = False
            if copy is False and not zero_copy:
                raise ValueError("native POCA indexed views cannot expose a zero-copy array")
            if copy is False and dtype is not None and np.dtype(dtype) != source.dtype:
                raise ValueError("native POCA view dtype conversion requires a copy")
            result = np.asarray(rows, dtype=dtype)
            if copy is True and result is rows:
                return result.copy()
            return result

        if self._indices is None:
            copy_range = getattr(self._field, "_numeric_range_array", None)
            if callable(copy_range):
                rows = copy_range(self._start, self._stop, dtype)
                if rows is not None:
                    if copy is False:
                        raise ValueError("native POCA segmented views require a copy")
                    return rows
        else:
            take_rows = getattr(self._field, "_take_numeric_rows", None)
            if callable(take_rows):
                rows = take_rows(self._indices, dtype, self._selection_cache)
                if rows is not None:
                    if copy is False:
                        raise ValueError("native POCA indexed views require a copy")
                    return rows

        if copy is False:
            raise ValueError("native POCA field views cannot expose a zero-copy array")
        if not len(self):
            return np.asarray([], dtype=dtype)

        first = self[0]
        first_array = np.asarray(first)
        if first_array.dtype.kind not in "biuf":
            return np.asarray(list(self), dtype=dtype)
        result_dtype = first_array.dtype if dtype is None else np.dtype(dtype)
        if result_dtype.kind not in "biuf":
            return np.asarray(list(self), dtype=dtype)
        row_shape = first_array.shape
        result = np.empty((len(self), *row_shape), dtype=result_dtype)
        try:
            for row_index in range(len(self)):
                result[row_index] = self[row_index]
        except (TypeError, ValueError):
            return np.asarray(list(self), dtype=dtype)
        return result

    @property
    def padding_value(self):
        return self._field.padding_value

    @property
    def contains_lists(self):
        return bool(self) and isinstance(self[0], Sequence)

    def to_ndarray(self):
        import numpy as np

        return np.array(self)

    def padded_to_batch(self, pad_value=0, dtype=None):
        return _padded_native_poca_rows(self, pad_value, dtype)

    def get_batch(self, batch_size=None, training_length=1, sequential=True):
        return NativePocaField(self).get_batch(
            batch_size=batch_size,
            training_length=training_length,
            sequential=sequential,
        )


def _compact_large_numeric_segment(field):
    """Pack large numeric rows so appended segments own stable storage."""
    import numpy as np

    if isinstance(field, (np.ndarray, NativePocaSegmentedField)) or not len(field):
        return None
    first = field[0]
    if _large_numeric_row(first) is None:
        return None
    try:
        rows = np.asarray(field)
    except (TypeError, ValueError):
        return None
    if (rows.shape != (len(field), *first.shape) or
            rows.dtype.kind not in "biuf"):
        return None
    return np.ascontiguousarray(rows)


def _large_numeric_row(value):
    import numpy as np

    if (not isinstance(value, np.ndarray) or value.ndim == 0 or
            value.size <= NativePocaPreallocatedField.SMALL_NUMERIC_ROW_ELEMENTS or
            value.dtype.kind not in "biuf"):
        return None
    return value.shape, value.dtype


class NativePocaSegmentedField:
    """Append-only field segments with optional dense large-row compaction."""

    __slots__ = (
        "_fields", "_ends", "_length", "padding_value", "_capacity",
        "_compact_large_numeric_rows", "_numeric_schema_cache",
    )

    def __init__(
        self, fields=(), padding_value=0.0, *, capacity=None,
        compact_large_numeric_rows=False,
    ):
        if capacity is not None and (type(capacity) is not int or capacity <= 0):
            raise ValueError("native POCA segmented field capacity must be positive")
        self._fields = []
        self._ends = []
        self._length = 0
        self.padding_value = padding_value
        self._capacity = capacity
        self._compact_large_numeric_rows = compact_large_numeric_rows
        self._numeric_schema_cache = None
        for field in fields:
            self.add_segment(field)

    def add_segment(self, field):
        if isinstance(field, NativePocaSegmentedField):
            if (self._capacity is not None and
                    len(field) > self._capacity - self._length):
                raise OverflowError("native POCA segmented field capacity exceeded")
            for segment in field._fields:
                self.add_segment(segment)
            return
        length = len(field)
        if length:
            if (self._capacity is not None and
                    length > self._capacity - self._length):
                raise OverflowError("native POCA segmented field capacity exceeded")
            if self._compact_large_numeric_rows:
                compacted = _compact_large_numeric_segment(field)
                if compacted is not None:
                    field = compacted
            self._fields.append(field)
            self._length += length
            self._ends.append(self._length)
            self._numeric_schema_cache = None

    def reserve_capacity(self, capacity):
        if type(capacity) is not int or capacity < self._length:
            raise ValueError("native POCA capacity cannot be smaller than stored rows")
        if self._capacity is None or capacity > self._capacity:
            self._capacity = capacity

    def __len__(self):
        return self._length

    def __iter__(self):
        for field in self._fields:
            yield from field

    def copy_rows_to(self, destination):
        """Copy rows into a dense array, bulk-copying already packed segments."""
        import numpy as np

        if (not isinstance(destination, np.ndarray) or destination.ndim == 0 or
                destination.shape[0] != self._length):
            raise ValueError("native POCA row destination has the wrong length")
        if self._fields and all(
            isinstance(field, NativePocaPreallocatedField) and
            field._rows.dtype == object and field._rows.ndim == 1
            for field in self._fields
        ):
            # Trajectory observations are usually borrowed capture rows in
            # many small fields. Join only their references, then perform
            # one stack directly into the update allocation. This avoids a
            # separate NumPy stack and shape setup for every trajectory.
            references = [field._rows[:len(field)] for field in self._fields]
            joined = references[0] if len(references) == 1 else np.concatenate(references)
            try:
                np.stack(joined, axis=0, out=destination)
            except (TypeError, ValueError):
                # Preserve shape diagnostics and older NumPy support below.
                pass
            else:
                return
        row_index = 0
        row_shape = destination.shape[1:]
        for field in self._fields:
            end = row_index + len(field)
            numeric_view = getattr(field, "_numeric_array_view", None)
            rows = (
                field if isinstance(field, np.ndarray) else
                numeric_view() if callable(numeric_view) else None
            )
            if rows is not None and rows.shape == (len(field), *row_shape):
                destination[row_index:end] = rows
                row_index = end
                continue
            if isinstance(field, NativePocaField):
                field.copy_rows_to(destination[row_index:end])
                row_index = end
                continue
            if (isinstance(field, NativePocaPreallocatedField) and
                    field._rows.dtype == object):
                try:
                    np.stack(
                        field._rows[:len(field)],
                        axis=0,
                        out=destination[row_index:end],
                    )
                except (TypeError, ValueError):
                    # Older NumPy builds lack stack(out=...). Keep the
                    # validated row-copy path as the portable fallback.
                    pass
                else:
                    row_index = end
                    continue
            for row in field:
                values = row if isinstance(row, np.ndarray) else np.asarray(
                    row, dtype=destination.dtype,
                )
                if values.shape != row_shape:
                    raise ValueError(
                        f"invalid native POCA row shape at {row_index}: "
                        f"expected {row_shape}, got {values.shape}"
                    )
                destination[row_index] = values
                row_index += 1

    def __getitem__(self, index):
        import bisect

        if isinstance(index, slice):
            return NativePocaField(
                self[position] for position in range(*index.indices(self._length))
            )
        if index < 0:
            index += self._length
        if not 0 <= index < self._length:
            raise IndexError("native POCA segmented field index out of range")
        field_index = bisect.bisect_right(self._ends, index)
        field_start = self._ends[field_index - 1] if field_index else 0
        return self._fields[field_index][index - field_start]

    def _numeric_array_view(self):
        """Borrow the packed rows when this field has one dense numeric segment."""
        import numpy as np

        if len(self._fields) != 1 or not isinstance(self._fields[0], np.ndarray):
            return None
        rows = self._fields[0]
        if rows.ndim == 0 or rows.dtype.kind not in "biuf":
            return None
        return rows[:self._length]

    def _numeric_segment_schema(self):
        import numpy as np

        if self._numeric_schema_cache is False:
            return None
        if self._numeric_schema_cache is not None:
            return self._numeric_schema_cache
        row_shape = None
        dtypes = []
        for field in self._fields:
            if not isinstance(field, np.ndarray) or field.ndim == 0 or \
                    field.dtype.kind not in "biuf":
                self._numeric_schema_cache = False
                return None
            if row_shape is None:
                row_shape = field.shape[1:]
            elif field.shape[1:] != row_shape:
                self._numeric_schema_cache = False
                return None
            dtypes.append(field.dtype)
        if row_shape is None:
            self._numeric_schema_cache = False
            return None
        self._numeric_schema_cache = (row_shape, np.result_type(*dtypes))
        return self._numeric_schema_cache

    def _numeric_range_array(self, start, stop, dtype=None):
        import numpy as np

        schema = self._numeric_segment_schema()
        if schema is None:
            return None
        row_shape, source_dtype = schema
        result_dtype = source_dtype if dtype is None else np.dtype(dtype)
        if result_dtype.kind not in "biuf":
            return None
        rows = np.empty((stop - start, *row_shape), dtype=result_dtype)
        self._copy_numeric_range_to(rows, 0, start, stop - start)
        return rows

    def _take_numeric_rows(self, indices, dtype=None, selection_cache=None, *, destination=None):
        import numpy as np

        schema = self._numeric_segment_schema()
        if schema is None:
            return None
        row_shape, source_dtype = schema
        result_dtype = source_dtype if dtype is None else np.dtype(dtype)
        if result_dtype.kind not in "biuf":
            return None
        # All views in a minibatch share this cache. Fields with identical
        # segment boundaries can reuse the same row routing plan.
        cache_key = tuple(self._ends) if selection_cache is not None else None
        plan = selection_cache.get(cache_key) if selection_cache is not None else None
        if plan is not None:
            source_indices, groups = plan
        else:
            source_indices = np.asarray(indices, dtype=np.intp)
            groups = None
        if source_indices.ndim != 1:
            raise ValueError("native POCA row indices must be one-dimensional")
        if destination is not None and destination.shape != (len(source_indices), *row_shape):
            raise ValueError("native POCA row destination has the wrong shape")
        if plan is None:
            if np.any(source_indices < 0):
                source_indices = np.where(source_indices < 0,
                    source_indices + self._length, source_indices)
            if np.any(source_indices < 0) or np.any(source_indices >= self._length):
                raise IndexError("native POCA segmented field index out of range")
            # Packed fields also share the minibatch indices. Retain the
            # validated array even when no segment-routing plan is needed,
            # so each observation field does not rescan the same indices.
            if selection_cache is not None:
                selection_cache[cache_key] = source_indices, None
        # Shuffling packs numeric fields into one array. Most subsequent
        # minibatches can index it directly without sorting indices or
        # building a segment-routing plan for every field.
        if len(self._fields) == 1:
            if destination is not None:
                if self._fields[0].dtype == destination.dtype:
                    # Indices were normalized and bounds-checked above.
                    # NumPy buffers `out` in its default "raise" mode.
                    np.take(self._fields[0], source_indices, axis=0,
                            out=destination, mode="clip")
                else:
                    destination[:] = self._fields[0][source_indices]
                return destination
            return np.asarray(self._fields[0][source_indices], dtype=result_dtype)
        rows = destination if destination is not None else np.empty(
            (len(source_indices), *row_shape), dtype=result_dtype,
        )
        if not len(source_indices):
            return rows

        if groups is None:
            segment_ends = np.asarray(self._ends, dtype=np.intp)
            segment_indices = np.searchsorted(segment_ends, source_indices, side="right")
            order = np.argsort(segment_indices, kind="stable")
            ordered_segments = segment_indices[order]
            boundaries = np.flatnonzero(np.diff(ordered_segments)) + 1
            groups = []
            start = 0
            for stop in (*boundaries, len(order)):
                segment = int(ordered_segments[start])
                positions = order[start:stop]
                segment_start = int(segment_ends[segment - 1]) if segment else 0
                groups.append((segment, positions, source_indices[positions] - segment_start))
                start = stop
            if selection_cache is not None:
                selection_cache[cache_key] = source_indices, groups
        for segment, positions, local_indices in groups:
            rows[positions] = self._fields[segment][local_indices]
        return rows

    def __array__(self, dtype=None, copy=None):
        import numpy as np

        if copy is False:
            raise ValueError("native POCA segmented fields cannot expose a zero-copy array")
        if not self._fields:
            return np.asarray([], dtype=dtype)

        # Buffer keys have one fixed row schema across trajectories. Infer
        # dtype from one row per segment, then materialize one trajectory at
        # a time. Converting list(self) first held one Python reference per
        # experience alongside the final dense array.
        if dtype is None:
            dtype = np.result_type(*(
                np.asarray(field[0]).dtype for field in self._fields
            ))
        row_shape = np.asarray(self._fields[0][0], dtype=dtype).shape
        result = np.empty((self._length, *row_shape), dtype=dtype)
        offset = 0
        for field in self._fields:
            end = offset + len(field)
            expected = (len(field), *row_shape)
            numeric_view = getattr(field, "_numeric_array_view", None)
            rows = (
                field if isinstance(field, np.ndarray) else
                numeric_view() if callable(numeric_view) else None
            )
            if rows is not None and rows.shape == expected:
                result[offset:end] = rows
                offset = end
                continue
            segment = np.asarray(field, dtype=dtype)
            if segment.shape != expected:
                # Keep NumPy's established error behavior for malformed or
                # ragged fields; this path is outside the native fixed ABI.
                return np.asarray(list(self), dtype=dtype)
            result[offset:end] = segment
            offset = end
        return result

    @property
    def contains_lists(self):
        return bool(self) and isinstance(self[0], Sequence)

    def append(self, value, padding_value=0.0):
        if self._capacity is not None and self._length >= self._capacity:
            raise OverflowError("native POCA segmented field capacity exceeded")
        if self._fields and isinstance(self._fields[-1], NativePocaField):
            self._fields[-1].append(value, padding_value=padding_value)
            self._length += 1
            self._ends[-1] = self._length
            self._numeric_schema_cache = None
        else:
            self.add_segment(NativePocaField((value,)))
        self.padding_value = padding_value

    def extend(self, values):
        if isinstance(values, (NativePocaField, NativePocaFieldView,
                               NativePocaSegmentedField)):
            self.add_segment(values)
        else:
            self.add_segment(NativePocaField(values))

    def set(self, values):
        field = NativePocaField(values)
        if self._capacity is not None and len(field) > self._capacity:
            raise OverflowError("native POCA segmented field capacity exceeded")
        if self._compact_large_numeric_rows:
            compacted = _compact_large_numeric_segment(field)
            if compacted is not None:
                field = compacted
        self._fields = [field] if field else []
        self._length = len(field)
        self._ends = [self._length] if field else []
        self._numeric_schema_cache = None

    def shuffle_numeric_sequences(self, order, sequence_length, *, row_indices=None,
                                  selection_cache=None):
        """Pack shuffled large numeric rows without materializing row references."""
        import numpy as np

        sequence_length = _validate_native_poca_sequence_length(sequence_length)
        selected = len(order) * sequence_length
        if selected > self._length:
            raise ValueError("native PPO shuffle exceeds its available rows")
        if not selected:
            self.clear()
            return True

        schema = self._numeric_segment_schema()
        if schema is None or not schema[0]:
            return False
        row_shape, dtype = schema
        if row_indices is None:
            row_indices = _native_poca_sequence_indices(order, sequence_length)
        rows = np.empty((selected, *row_shape), dtype=dtype)
        self._take_numeric_rows(row_indices, selection_cache=selection_cache, destination=rows)
        self._fields = [rows]
        self._length = selected
        self._ends = [selected]
        self._numeric_schema_cache = (row_shape, rows.dtype)
        return True

    def _copy_numeric_range_to(self, destination, destination_start, source_start, count):
        import bisect

        segment_index = bisect.bisect_right(self._ends, source_start)
        while count:
            segment_start = self._ends[segment_index - 1] if segment_index else 0
            field = self._fields[segment_index]
            local_start = source_start - segment_start
            copied = min(count, len(field) - local_start)
            destination[destination_start:destination_start + copied] = (
                field[local_start:local_start + copied]
            )
            source_start += copied
            destination_start += copied
            count -= copied
            segment_index += 1

    def clear(self):
        self._fields.clear()
        self._ends.clear()
        self._length = 0
        self._numeric_schema_cache = False

    def reset_field(self):
        self.clear()

    def to_ndarray(self):
        import numpy as np

        return np.array(self)

    def padded_to_batch(self, pad_value=0, dtype=None):
        return _padded_native_poca_rows(self, pad_value, dtype)

    def get_batch(self, batch_size=None, training_length=1, sequential=True):
        import numpy as np

        if training_length is None:
            training_length = 1
        training_length = _validate_native_poca_sequence_length(training_length)
        result = NativePocaField()
        result.padding_value = self.padding_value
        if sequential:
            leftover = len(self) % training_length
            available = len(self) // training_length + int(leftover != 0)
            if batch_size is None:
                batch_size = available
            if batch_size > available:
                raise ValueError("native PPO field batch exceeds its available rows")
            selected = batch_size * training_length
            if selected > len(self):
                result.extend(self)
                if self.contains_lists:
                    padding = []
                else:
                    padding = np.asarray(self[-1], dtype=np.float32) * self.padding_value
                result.extend([padding] * (training_length - leftover))
                return result
            result.extend(self[len(self) - selected:])
            return result

        if batch_size is None:
            batch_size = len(self) - training_length + 1
        if len(self) - training_length + 1 < batch_size:
            raise ValueError("native PPO overlapping field batch exceeds its rows")
        for end in range(len(self) - batch_size + 1, len(self) + 1):
            result.extend(self[end - training_length:end])
        return result


class NativePocaBuffer(MutableMapping):
    """Native-key mapping with optional fixed-capacity update fields."""

    canonical_key = staticmethod(canonical_native_poca_key)

    def __init__(self, capacity=None, *, preallocate_small_fields=True):
        if capacity is not None and (type(capacity) is not int or capacity <= 0):
            raise ValueError("native POCA buffer capacity must be a positive integer")
        self._capacity = capacity
        self._preallocate_small_fields = bool(preallocate_small_fields)
        self._fields = {}
        self._staged_observation_segments = deque()
        self.last_brain_info = None
        self.last_take_action_outputs = None

    def __getitem__(self, key):
        key = canonical_native_poca_key(key)
        field = self._fields.get(key)
        if field is None:
            if self._capacity is None:
                field = NativePocaField()
            elif self._preallocate_small_fields:
                field = NativePocaPreallocatedField(self._capacity)
            else:
                field = NativePocaSegmentedField(
                    capacity=self._capacity,
                    compact_large_numeric_rows=True,
                )
            self._fields[key] = field
        return field

    def __setitem__(self, key, value):
        key = canonical_native_poca_key(key)
        if self._capacity is None:
            self._fields[key] = value
            return
        if len(value) > self._capacity:
            raise OverflowError("native POCA update buffer capacity exceeded")
        padding_value = getattr(value, "padding_value", 0.0)
        if not self._preallocate_small_fields:
            bounded = NativePocaSegmentedField(
                padding_value=padding_value,
                capacity=self._capacity,
                compact_large_numeric_rows=True,
            )
            bounded.add_segment(value)
            self._fields[key] = bounded
            return
        if len(value) and _large_numeric_row(value[0]) is not None:
            bounded = NativePocaSegmentedField(
                padding_value=padding_value,
                capacity=self._capacity,
                compact_large_numeric_rows=True,
            )
            bounded.add_segment(value)
        else:
            bounded = NativePocaPreallocatedField(
                self._capacity, padding_value=padding_value,
            )
            bounded.extend(value)
        self._fields[key] = bounded

    def __delitem__(self, key):
        del self._fields[canonical_native_poca_key(key)]

    def __iter__(self):
        return iter(self._fields)

    def __len__(self):
        return len(self._fields)

    def __contains__(self, key):
        return canonical_native_poca_key(key) in self._fields

    def observation_fields(self, count, *, next_observations=False):
        """Return native current or bootstrap observation fields in ABI order."""
        prefix = (
            NativePocaObservationPrefix.NEXT_OBSERVATION
            if next_observations else NativePocaObservationPrefix.OBSERVATION
        )
        return [self[(prefix, index)] for index in range(count)]

    def discard_bootstrap_observations(self):
        """Release trajectory-only observations after bootstrap targets are computed."""
        prefixes = (
            NativePocaObservationPrefix.NEXT_OBSERVATION,
            NativePocaObservationPrefix.NEXT_GROUP_OBSERVATION,
        )
        for key in tuple(self._fields):
            if isinstance(key, tuple) and len(key) == 2 and key[0] in prefixes:
                del self._fields[key]

    def group_observation_batches(self, count, *, next_observations=False):
        """Pad ragged group rows and transpose them to ML-Agents POCA shape."""
        import numpy as np

        prefix = (
            NativePocaObservationPrefix.NEXT_GROUP_OBSERVATION
            if next_observations else NativePocaObservationPrefix.GROUP_OBSERVATION
        )
        separated = [
            self[(prefix, index)].padded_to_batch(pad_value=np.nan)
            for index in range(count)
        ]
        return [list(rows) for rows in zip(*separated)]

    @property
    def num_experiences(self):
        return len(next(iter(self._fields.values()))) if self._fields else 0

    def check_length(self, keys):
        if len(keys) < 2:
            return True
        normalized = [canonical_native_poca_key(key) for key in keys]
        lengths = [len(self._fields[key]) for key in normalized
                   if key in self._fields]
        return len(lengths) == len(normalized) and len(set(lengths)) == 1

    def reset_agent(self):
        if self._staged_observation_segments:
            raise RuntimeError("native POCA buffer has uncommitted observation rows")
        for field in self._fields.values():
            field.reset_field()
        self.last_brain_info = None
        self.last_take_action_outputs = None

    def shuffle(self, sequence_length, key_list=None):
        import numpy as np

        sequence_length = _validate_native_poca_sequence_length(sequence_length)
        keys = list(self._fields) if key_list is None else list(key_list)
        if not self.check_length(keys):
            raise ValueError("native PPO cannot shuffle fields with unequal lengths")
        if not keys:
            return
        order = np.arange(len(self[keys[0]]) // sequence_length)
        np.random.shuffle(order)
        row_indices = None
        selection_cache = {}
        for key in keys:
            field = self[key]
            if isinstance(field, NativePocaPreallocatedField):
                if (field._rows.dtype.kind in "biuf" and len(order) and
                        field._rows[:len(order) * sequence_length].nbytes <=
                        field.SHUFFLE_SCRATCH_LIMIT_BYTES):
                    if row_indices is None:
                        row_indices = _native_poca_sequence_indices(order, sequence_length)
                field.shuffle_sequences(order, sequence_length, row_indices=row_indices)
                continue
            if isinstance(field, NativePocaSegmentedField):
                schema = field._numeric_segment_schema()
                if schema is not None and schema[0]:
                    if row_indices is None:
                        row_indices = _native_poca_sequence_indices(order, sequence_length)
                    # Full-buffer routing plans can be large. Reuse common
                    # segment boundaries while bounding retained plans.
                    if len(selection_cache) >= 2 and tuple(field._ends) not in selection_cache:
                        selection_cache.clear()
                    if field.shuffle_numeric_sequences(
                        order, sequence_length, row_indices=row_indices,
                        selection_cache=selection_cache,
                    ):
                        continue
            values = []
            for index in order:
                start = int(index) * sequence_length
                values.extend(field[start:start + sequence_length])
            field.set(values)

    def make_mini_batch(self, start, end):
        batch = NativePocaBuffer()
        for key, field in self._fields.items():
            batch[key] = NativePocaFieldView(field, start, end)
        return batch

    def make_indexed_mini_batch(self, indices):
        batch = NativePocaBuffer()
        selection_cache = {}
        for key, field in self._fields.items():
            batch[key] = NativePocaFieldView(
                field, indices=indices, selection_cache=selection_cache,
            )
        return batch

    def fill_indexed_mini_batch(self, batch, indices):
        """Reuse row-view objects when repeatedly selecting this same buffer."""
        if not isinstance(batch, NativePocaBuffer):
            raise TypeError("native PPO indexed minibatch must be a NativePocaBuffer")
        selection_cache = {}
        if batch._fields.keys() != self._fields.keys():
            batch._fields.clear()
            for key, field in self._fields.items():
                batch._fields[key] = NativePocaFieldView(
                    field,
                    indices=indices, selection_cache=selection_cache,
                )
        else:
            for key, field in self._fields.items():
                view = batch._fields[key]
                if not isinstance(view, NativePocaFieldView):
                    batch._fields[key] = NativePocaFieldView(
                        field,
                        indices=indices, selection_cache=selection_cache,
                    )
                else:
                    view.reset_indexed(field, indices, selection_cache)
        return batch

    def resequence_and_append(
        self, target_buffer, key_list=None, batch_size=None, training_length=None,
    ):
        keys = list(self._fields) if key_list is None else key_list
        if not self.check_length(keys):
            raise ValueError("native PPO trajectory fields have unequal lengths")
        if isinstance(target_buffer, NativePocaBuffer):
            target_buffer.append_resequenced_buffer(
                self, keys, batch_size=batch_size,
                training_length=training_length,
            )
            return
        for key in keys:
            target_buffer[key].extend(
                self[key].get_batch(
                    batch_size=batch_size,
                    training_length=training_length,
                )
            )

    def append_buffer(self, source_buffer, key_list=None):
        """Retain completed trajectory fields as segments in this update buffer."""
        keys = list(source_buffer) if key_list is None else list(key_list)
        if not source_buffer.check_length(keys):
            raise ValueError("native PPO trajectory fields have unequal lengths")
        if keys:
            self._check_capacity(source_buffer.num_experiences)
        for key in keys:
            if (key == (NativePocaObservationPrefix.OBSERVATION, 0) and
                    self._staged_observation_segments):
                self._commit_staged_observations(source_buffer[key])
                continue
            self._append_field_segment(key, source_buffer[key])

    def _commit_staged_observations(self, field):
        source, count = self._staged_observation_segments[0]
        if source is not field or len(field) != count:
            raise ValueError("native POCA staged observations are out of order")
        key = (NativePocaObservationPrefix.OBSERVATION, 0)
        self._fields[key]._length += count
        self._staged_observation_segments.popleft()

    def stage_observations(self, buffers, *, pin_memory=False):
        """Copy a batch straight into unused update storage for critic inference.

        Rows become visible only as each source buffer is appended in order.
        Return None when this buffer cannot own a contiguous float32 field.
        """
        import numpy as np

        if self._capacity is None or not self._preallocate_small_fields:
            return None
        if self._staged_observation_segments:
            raise RuntimeError("native POCA observations are already staged")
        key = (NativePocaObservationPrefix.OBSERVATION, 0)
        sources = [buffer[key] for buffer in buffers]
        if not sources or any(not len(source) for source in sources):
            return None
        first = sources[0][0]
        if not isinstance(first, np.ndarray) or first.dtype != np.float32 or first.ndim != 1:
            return None
        count = sum(map(len, sources))
        self._check_capacity(count)
        target = self._fields.get(key)
        if target is None:
            target = NativePocaDenseField(self._capacity, pin_memory=pin_memory)
            self._fields[key] = target
        if not isinstance(target, NativePocaDenseField):
            return None
        if not target._prepare_value_storage(first) or target._rows.dtype != np.float32:
            raise ValueError("native POCA observation storage changed type")
        start = len(target)
        destination = target._rows[start:start + count]
        NativePocaSegmentedField(sources).copy_rows_to(destination)
        self._staged_observation_segments.extend((source, len(source)) for source in sources)
        return destination

    def append_resequenced_buffer(
        self, source_buffer, key_list=None, batch_size=None, training_length=None,
    ):
        """Append ML-Agents' sequential batch window without copying row refs."""
        import numpy as np

        keys = list(source_buffer) if key_list is None else list(key_list)
        if not source_buffer.check_length(keys):
            raise ValueError("native PPO trajectory fields have unequal lengths")
        sequence = 1 if training_length is None else training_length
        sequence = _validate_native_poca_sequence_length(sequence)
        if keys:
            field = source_buffer[keys[0]]
            length = len(field)
            leftover = length % sequence
            available = length // sequence + int(leftover != 0)
            count = available if batch_size is None else batch_size
            if count > available:
                field.get_batch(batch_size=count, training_length=sequence)
            self._check_capacity(count * sequence)
        for key in keys:
            field = source_buffer[key]
            length = len(field)
            leftover = length % sequence
            available = length // sequence + int(leftover != 0)
            count = available if batch_size is None else batch_size
            if count > available:
                # Preserve the installed ML-Agents buffer's validation error.
                field.get_batch(batch_size=count, training_length=sequence)
            selected = count * sequence
            if (key == (NativePocaObservationPrefix.OBSERVATION, 0) and
                    self._staged_observation_segments):
                if sequence != 1 or selected != length:
                    raise ValueError("staged POCA observations require a full sequence")
                self._commit_staged_observations(field)
                continue
            if selected <= 0:
                continue
            if selected > length:
                # AgentBufferField.get_batch returns every source row followed
                # by padding for its partial first sequence.
                self._append_field_segment(
                    key, NativePocaFieldView(field, 0, length),
                )
                if field.contains_lists:
                    padding = []
                else:
                    padding = (
                        np.asarray(field[-1], dtype=np.float32)
                        * field.padding_value
                    )
                pad_count = sequence - leftover
                self._append_field_segment(
                    key, NativePocaField([padding] * pad_count),
                )
            else:
                self._append_field_segment(
                    key, NativePocaFieldView(field, length - selected, length),
                )

    def _check_capacity(self, incoming_experiences):
        if (self._capacity is not None and
                incoming_experiences > self._capacity - self.num_experiences):
            raise OverflowError("native POCA update buffer capacity exceeded")

    def reserve_capacity(self, capacity):
        """Grow a bounded segmented update buffer to fit a queued recurrent batch."""
        if type(capacity) is not int or capacity <= 0:
            raise ValueError("native POCA buffer capacity must be positive")
        if self._capacity is None or capacity <= self._capacity:
            return
        if self._preallocate_small_fields:
            raise RuntimeError("only segmented native POCA fields can grow their capacity")
        for key, field in tuple(self._fields.items()):
            if isinstance(field, NativePocaSegmentedField):
                field.reserve_capacity(capacity)
            else:
                segmented = NativePocaSegmentedField(
                    padding_value=getattr(field, "padding_value", 0.0),
                    capacity=capacity,
                    compact_large_numeric_rows=True,
                )
                segmented.add_segment(field)
                self._fields[key] = segmented
        self._capacity = capacity

    def _append_field_segment(self, key, source):
        if not len(source):
            return
        if (self._capacity is not None and self._preallocate_small_fields and
                key == (NativePocaObservationPrefix.OBSERVATION, 0) and
                _large_numeric_row(source[0]) is not None):
            target = self._fields.get(key)
            if target is None:
                target = NativePocaDenseField(
                    self._capacity, padding_value=getattr(source, "padding_value", 0.0),
                )
                self._fields[key] = target
            if isinstance(target, NativePocaDenseField):
                target.extend(source)
                return
        if (key not in self._fields and self._capacity is not None and
                _large_numeric_row(source[0]) is not None):
            target = NativePocaSegmentedField(
                padding_value=getattr(source, "padding_value", 0.0),
                capacity=self._capacity,
                compact_large_numeric_rows=True,
            )
            self._fields[key] = target
            target.add_segment(source)
            return
        target = self[key]
        padding_value = getattr(target, "padding_value", 0.0)
        if isinstance(target, NativePocaPreallocatedField):
            first_row = source[0]
            if (not len(target) and _large_numeric_row(first_row) is not None):
                target = NativePocaSegmentedField(
                    padding_value=getattr(source, "padding_value", padding_value),
                    capacity=self._capacity,
                    compact_large_numeric_rows=True,
                )
                self._fields[key] = target
                target.add_segment(source)
                return
            if not len(target):
                target.padding_value = getattr(source, "padding_value", padding_value)
            target.extend(source)
        elif isinstance(target, NativePocaSegmentedField):
            target.add_segment(source)
        else:
            self._fields[key] = NativePocaSegmentedField(
                (target, source), padding_value=padding_value,
                capacity=self._capacity,
                compact_large_numeric_rows=True,
            )


def merge_native_poca_buffers(buffers):
    """Expose one read-only batch view over per-trajectory buffer fields."""

    merged = NativePocaBuffer()
    keys = dict.fromkeys(key for buffer in buffers for key in buffer)
    for key in keys:
        # The critic reads this view while the source trajectories remain
        # alive. Borrow every field so unused next observations are never
        # packed, and focal observations are copied only into the final tensor.
        merged[key] = NativePocaSegmentedField(
            buffer[key] for buffer in buffers if key in buffer
        )
    return merged


def build_native_poca_bootstrap_buffer(trajectories, n_obs):
    """Represent bootstrap rows with the native learner's buffer."""

    if n_obs != 1:
        raise ValueError(
            "native POCA trajectories require one flattened observation field"
        )

    buffer = NativePocaBuffer()
    for trajectory in trajectories:
        buffer[(NativePocaObservationPrefix.OBSERVATION, 0)].append(
            trajectory.next_obs
        )
        buffer[(NativePocaObservationPrefix.GROUP_OBSERVATION, 0)].append(
            # Bootstrap evaluation completes before the trajectory releases
            # this view. Keep shared native rows alive without copying each
            # teammate list for every focal agent.
            trajectory.next_group_obs
        )
    return buffer
