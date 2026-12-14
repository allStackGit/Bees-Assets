"""Small list-backed buffers for the native Bees POCA learner."""

from collections.abc import MutableMapping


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
        return bool(self) and isinstance(self[0], list)

    def append(self, value, padding_value=0.0):
        super().append(value)
        self.padding_value = padding_value

    def set(self, values):
        self[:] = values

    def reset_field(self):
        self.clear()

    def to_ndarray(self):
        import numpy as np

        return np.array(self)

    def padded_to_batch(self, pad_value=0, dtype=None):
        import itertools
        import numpy as np

        dtype = dtype or np.float32
        if self and not isinstance(self[0], list):
            return np.asanyarray(self, dtype=dtype)

        shape = next((entry[0].shape for entry in self if entry), None)
        if shape is None:
            return []
        rows = itertools.zip_longest(
            *self,
            fillvalue=np.full(shape, pad_value),
        )
        return [np.asanyarray(row, dtype=dtype) for row in rows]

    def get_batch(self, batch_size=None, training_length=1, sequential=True):
        import numpy as np

        if training_length is None:
            training_length = 1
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


class NativePocaFieldView:
    """Read-only row window used while an optimizer consumes a minibatch."""

    __slots__ = ("_field", "_start", "_stop", "_indices")

    def __init__(self, field, start=0, stop=None, indices=None):
        self._field = field
        self._indices = indices
        if indices is None:
            self._start, self._stop, _ = slice(
                start, len(field) if stop is None else stop,
            ).indices(len(field))
        else:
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

    @property
    def padding_value(self):
        return self._field.padding_value

    @property
    def contains_lists(self):
        return bool(self) and isinstance(self[0], list)

    def to_ndarray(self):
        import numpy as np

        return np.array(self)

    def padded_to_batch(self, pad_value=0, dtype=None):
        import itertools
        import numpy as np

        dtype = dtype or np.float32
        if self and not isinstance(self[0], list):
            return np.asanyarray(self, dtype=dtype)
        shape = next((entry[0].shape for entry in self if entry), None)
        if shape is None:
            return []
        rows = itertools.zip_longest(
            *self,
            fillvalue=np.full(shape, pad_value),
        )
        return [np.asanyarray(row, dtype=dtype) for row in rows]

    def get_batch(self, batch_size=None, training_length=1, sequential=True):
        return NativePocaField(self).get_batch(
            batch_size=batch_size,
            training_length=training_length,
            sequential=sequential,
        )


class NativePocaBuffer(MutableMapping):
    """Typed-key mapping with only the buffer behavior used by native POCA."""

    def __init__(self):
        self._fields = {}
        self.last_brain_info = None
        self.last_take_action_outputs = None

    def __getitem__(self, key):
        field = self._fields.get(key)
        if field is None:
            field = NativePocaField()
            self._fields[key] = field
        return field

    def __setitem__(self, key, value):
        self._fields[key] = value

    def __delitem__(self, key):
        del self._fields[key]

    def __iter__(self):
        return iter(self._fields)

    def __len__(self):
        return len(self._fields)

    def __contains__(self, key):
        return key in self._fields

    @property
    def num_experiences(self):
        return len(next(iter(self._fields.values()))) if self._fields else 0

    def check_length(self, keys):
        if len(keys) < 2:
            return True
        lengths = [len(self._fields[key]) for key in keys if key in self._fields]
        return len(lengths) == len(keys) and len(set(lengths)) == 1

    def reset_agent(self):
        for field in self._fields.values():
            field.reset_field()
        self.last_brain_info = None
        self.last_take_action_outputs = None

    def shuffle(self, sequence_length, key_list=None):
        import numpy as np

        keys = list(self._fields) if key_list is None else key_list
        if not self.check_length(keys):
            raise ValueError("native PPO cannot shuffle fields with unequal lengths")
        if not keys:
            return
        order = np.arange(len(self[keys[0]]) // sequence_length)
        np.random.shuffle(order)
        for key in keys:
            field = self[key]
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
        for key, field in self._fields.items():
            batch[key] = NativePocaFieldView(field, indices=indices)
        return batch

    def resequence_and_append(
        self, target_buffer, key_list=None, batch_size=None, training_length=None,
    ):
        keys = list(self._fields) if key_list is None else key_list
        if not self.check_length(keys):
            raise ValueError("native PPO trajectory fields have unequal lengths")
        for key in keys:
            target_buffer[key].extend(
                self[key].get_batch(
                    batch_size=batch_size,
                    training_length=training_length,
                )
            )
