"""Lossless block storage for immutable Bees observations.

CPU row offsets and block positions describe the same logical float32 ABI as
Unity. Only blocks whose complete bit pattern is positive zero are omitted.
NaNs, negative zero and nonzero features in absent slots are retained exactly.
The learner may gather packed rows on either device and reconstruct the
selected wide observations locally without transferring padded zeros.
"""
from __future__ import annotations

import numpy as np
from mlagents.torch_utils import torch

BLOCK = 32
CHUNK_ROWS = 1024


class CompactObservationPool:
    def __init__(self, width, offsets, positions, values):
        self.width = int(width)
        self.blocks = (self.width + BLOCK - 1) // BLOCK
        self.offsets = offsets
        self.positions = positions
        self.values = values

    @property
    def shape(self):
        return (len(self), self.width)

    @property
    def device(self):
        return self.values.device

    @property
    def dtype(self):
        return self.values.dtype

    @property
    def nbytes(self):
        return self.offsets.nbytes + self.positions.nbytes + self.values.numel() * self.values.element_size()

    @property
    def device_bytes(self):
        return self.values.numel() * self.values.element_size()

    def __len__(self):
        return len(self.offsets) - 1

    @classmethod
    def build(cls, sources, *, max_bytes):
        """Pack (CPU tensor, optional row IDs) sources without a wide union copy.

        Two bounded passes determine the exact allocation before retaining it.
        Return None when compression is not worthwhile or exceeds host budget.
        """
        sources = tuple(sources)
        if not sources:
            return None
        width = int(sources[0][0].shape[1])
        blocks = (width + BLOCK - 1) // BLOCK
        if blocks > np.iinfo(np.uint16).max or width <= 0:
            return None
        for tensor, _ in sources:
            if (tensor.device.type != "cpu" or tensor.dtype != torch.float32
                    or tensor.ndim != 2 or tensor.shape[1] != width):
                return None
        rows = sum(len(tensor) if ids is None else len(ids) for tensor, ids in sources)
        if rows == 0 or rows * 8 > max_bytes:
            return None

        def chunks():
            for tensor, ids in sources:
                array = tensor.detach().numpy()
                count = len(array) if ids is None else len(ids)
                for start in range(0, count, CHUNK_ROWS):
                    selected = (array[start:start + CHUNK_ROWS] if ids is None
                                else array[ids[start:start + CHUNK_ROWS]])
                    padded = np.zeros((len(selected), blocks * BLOCK), dtype=np.float32)
                    padded[:, :width] = selected
                    values = padded.reshape(-1, blocks, BLOCK)
                    present = np.any(values.view(np.uint32) != 0, axis=2)
                    yield values, present

        offsets = np.empty(rows + 1, dtype=np.int64)
        offsets[0] = 0
        row = 0
        for _, present in chunks():
            end = row + len(present)
            np.cumsum(present.sum(axis=1), dtype=np.int64, out=offsets[row + 1:end + 1])
            offsets[row + 1:end + 1] += offsets[row]
            row = end
        count = int(offsets[-1])
        size = offsets.nbytes + count * (BLOCK * 4 + 2)
        if size > max_bytes or size * 4 > rows * width * 4 * 3:
            return None
        values = np.empty((count, BLOCK), dtype=np.float32)
        positions = np.empty(count, dtype=np.uint16)
        cursor = 0
        for blocks_array, present in chunks():
            local_rows, local_positions = np.nonzero(present)
            end = cursor + len(local_positions)
            values[cursor:end] = blocks_array[local_rows, local_positions]
            positions[cursor:end] = local_positions
            cursor = end
        return cls(width, offsets, positions, torch.from_numpy(values))

    def to(self, device):
        if self.device == device:
            return self
        return type(self)(self.width, self.offsets, self.positions, self.values.to(device=device))

    def _selection(self, ids):
        ids = np.asarray(ids, dtype=np.int64)
        starts = self.offsets[ids]
        counts = self.offsets[ids + 1] - starts
        offsets = np.empty(len(ids) + 1, dtype=np.int64)
        offsets[0] = 0
        np.cumsum(counts, dtype=np.int64, out=offsets[1:])
        packed_ids = np.repeat(starts - offsets[:-1], counts)
        packed_ids += np.arange(int(offsets[-1]), dtype=np.int64)
        return counts, offsets, packed_ids

    def subset(self, ids, device=None, *, pin=False):
        counts, offsets, packed_ids = self._selection(ids)
        positions = self.positions[packed_ids]
        values = self.values.index_select(
            0, torch.as_tensor(packed_ids, dtype=torch.long, device=self.device)
        )
        if pin and values.device.type == "cpu" and not values.is_pinned():
            values = values.pin_memory()
        if device is not None:
            values = values.to(device=device, non_blocking=pin)
        return type(self)(self.width, offsets, positions, values)

    def select(self, ids, device, *, non_blocking=False):
        selected = self.subset(ids, pin=non_blocking and device.type == "cuda")
        return selected.materialize(device, non_blocking=non_blocking)

    def materialize(self, device, *, non_blocking=False):
        counts = np.diff(self.offsets)
        flat_positions = (np.repeat(np.arange(len(self), dtype=np.int64), counts)
                          * self.blocks + self.positions.astype(np.int64))
        values = self.values.to(device=device, non_blocking=non_blocking)
        target = torch.zeros((len(self) * self.blocks, BLOCK),
                             dtype=values.dtype, device=device)
        if len(flat_positions):
            index = torch.from_numpy(flat_positions)
            if non_blocking and device.type == "cuda":
                index = index.pin_memory()
            target.index_copy_(0, index.to(device=device, non_blocking=non_blocking), values)
        return target.reshape(len(self), self.blocks * BLOCK)[:, :self.width]
