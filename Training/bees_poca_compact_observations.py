"""Lossless block storage for immutable Bees observations.

CPU row offsets and block positions describe the same logical float32 ABI as
Unity. Only blocks whose complete bit pattern is positive zero are omitted.
NaNs, negative zero and nonzero features in absent slots are retained exactly.
The learner may gather packed rows on either device and reconstruct the
selected wide observations locally without transferring padded zeros.
"""
from __future__ import annotations

import os
import weakref
import numpy as np
from mlagents.torch_utils import torch
from bees_poca_device_exchange import transfer_tensor, copy_tensor

BLOCK = 32
CHUNK_ROWS = 1024

# Use the same opt-in backend as the structured encoder. The reference
# Torch gather remains available for CPU, unsupported layouts and eager
# qualification without a kernel compiler.
_PACKED_FEATURE_TRITON = os.environ.get("BEES_PACKED_ATTENTION_TRITON") == "1"
if _PACKED_FEATURE_TRITON:
    import triton
    import triton.language as tl

    @triton.jit
    def _scatter_compact_row_lookup(row_ids, offsets, positions, lookup,
                                    blocks: tl.constexpr, tile: tl.constexpr,
                                    identity: tl.constexpr):
        # Each row owns a disjoint lookup slice. The caller initializes
        # missing blocks to the positive-zero sentinel before this launch.
        row = tl.program_id(0)
        source = row if identity else tl.load(row_ids + row)
        lo = tl.load(offsets + source)
        hi = tl.load(offsets + source + 1)
        block = lo + tl.arange(0, tile)
        valid = block < hi
        position = tl.load(positions + block, mask=valid, other=0).to(tl.int32)
        tl.store(lookup + row * blocks + position, block.to(tl.int32), mask=valid)

    @triton.jit(do_not_specialize=["rows"])
    def _gather_compact_features(lookup, values, indices, columns, output,
                                 rows, width: tl.constexpr, blocks: tl.constexpr,
                                 start: tl.constexpr, slots: tl.constexpr,
                                 fixed: tl.constexpr, tile: tl.constexpr):
        offset = tl.program_id(0) * tile + tl.arange(0, tile)
        row = offset // width
        col = offset % width
        valid = offset < rows * width
        if fixed:
            source_row = row
            source_col = tl.load(columns + col)
        else:
            active = tl.load(indices + row, mask=valid, other=0)
            source_row = active // slots
            source_col = start + (active % slots) * width + col
        block = tl.load(lookup + source_row * blocks + source_col // 32,
                        mask=valid, other=0)
        value = tl.load(values + block * 32 + source_col % 32, mask=valid, other=0)
        tl.store(output + offset, value, mask=valid)

    @triton.jit
    def _gather_compact_feature_union(lookup, values, layout, output,
                                     blocks: tl.constexpr, tile: tl.constexpr,
                                     resident_lookup: tl.constexpr):
        # Nine variable-sized feature families share one launch. Write
        # fixed, self-weapon and faction rows directly to their final
        # contiguous layouts rather than splitting a wide temporary.
        pid = tl.program_id(0)
        family_ids = tl.arange(0, 16)
        ends = tl.load(layout + family_ids)
        family = tl.sum((pid >= ends).to(tl.int32), axis=0)
        begin = tl.load(layout + family - 1, mask=family > 0, other=0)
        width = tl.load(layout + 16 + family)
        count = tl.load(layout + 32 + family)
        start = tl.load(layout + 48 + family)
        slots = tl.load(layout + 64 + family)
        index_start = tl.load(layout + 80 + family)
        output_start = tl.load(layout + 96 + family)
        offset = (pid - begin) * tile + tl.arange(0, tile)
        row, col = offset // width, offset % width
        valid = offset < count * width
        if family < 3:
            source_row = row
            source_col = tl.load(layout + index_start + col)
        else:
            active = tl.load(layout + index_start + row, mask=valid, other=0)
            source_row = active // slots
            source_col = start + (active % slots) * width + col
        if resident_lookup:
            # The immutable full-pool lookup is addressed through the
            # shuffled minibatch row IDs in the same metadata transfer.
            row_start = tl.load(layout + 111)
            source_row = tl.load(layout + row_start + source_row, mask=valid, other=0)
        block = tl.load(lookup + source_row * blocks + source_col // 32,
                        mask=valid, other=0)
        value = tl.load(values + block * 32 + source_col % 32, mask=valid, other=0)
        tl.store(output + output_start + offset, value, mask=valid)


class CompactPreparationWorkspace:
    """Worker-local reusable host lookup; never exposed to retained chunks."""
    def __init__(self):
        self.storage = np.empty(0,dtype=np.int32)

    def lookup(self,rows,blocks):
        size = rows*blocks
        # Keep a small fixed cache per worker; exceptional cohorts allocate
        # temporary storage rather than permanently growing all workers.
        if size>1024*1024:
            return np.empty((rows,blocks),dtype=np.int32)
        if len(self.storage)<size:
            self.storage = np.empty(min(1024*1024,max(size,2*len(self.storage),16384)),
                                    dtype=np.int32)
        return self.storage[:size].reshape(rows,blocks)


def _resident_buffer(storage, name, shape, dtype, device):
    """Reuse only an exclusive completed allocation, exposing its exact live prefix."""
    if storage is None:
        return torch.empty(shape, dtype=dtype, device=device)
    tensor = storage.get(name)
    if (tensor is None or tensor.device != device or tensor.dtype != dtype
            or tensor.shape[1:] != tuple(shape[1:]) or len(tensor) < shape[0]
            or len(tensor) > max(shape[0], shape[0]*5//4)):
        tensor = storage[name] = torch.empty(shape, dtype=dtype, device=device)
    elif device.type=="cuda":
        # Reused backing may have been allocated on another stream. The
        # completed-update barrier protects writes from old readers;
        # record the new producer as well for exceptional/OOM retirement.
        tensor.record_stream(torch.cuda.current_stream(device))
    return tensor[:shape[0]]


class CompactObservationPool:
    def __init__(self, width, offsets, positions, values):
        self.width = int(width)
        self.blocks = (self.width + BLOCK - 1) // BLOCK
        self.offsets = offsets
        self.positions = positions
        self.values = values
        self.weapon_index = None
        self.feature_counts = None
        self._device_offsets = None
        self._device_positions = None
        self._row_owner_ref = None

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

    def _device_index_eligible(self):
        return (_PACKED_FEATURE_TRITON and self.blocks <= 32767
                and self.values.numel() < 2**31)

    @property
    def device_bytes(self):
        # Include prospective GPU index residency in promotion/shard
        # admission rather than allocating it outside the VRAM budget.
        metadata = self.offsets.nbytes + self.positions.nbytes if self._device_index_eligible() else 0
        return self.values.numel() * self.values.element_size() + metadata

    def __len__(self):
        return len(self.offsets) - 1

    @classmethod
    def build(cls, sources, *, max_bytes, block_presence=None):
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

        full_blocks, tail = divmod(width, BLOCK)
        if block_presence is not None and (block_presence.shape != (rows, blocks)
                                          or block_presence.dtype != np.bool_):
            raise ValueError("Invalid precomputed compact block occupancy.")
        # Cache a bit per block, not a second wide observation copy. The
        # second pass reads only selected nonzero blocks and never rescans
        # the complete ABI or pads every dense observation.
        mask_bytes = (blocks + 7) // 8
        # The collector may already supply an exact immutable block mask.
        # Borrow it for both passes rather than packing it into a second
        # bitmap and immediately unpacking it during the value copy.
        temporary_bytes = rows * mask_bytes if block_presence is None else 0
        if temporary_bytes + (rows + 1) * 8 > max_bytes:
            return None
        occupancy = (np.empty((rows, mask_bytes), dtype=np.uint8)
                     if block_presence is None else None)

        def chunks():
            for tensor, ids in sources:
                array = tensor.detach().numpy()
                count = len(array) if ids is None else len(ids)
                for start in range(0, count, CHUNK_ROWS):
                    selected = (array[start:start + CHUNK_ROWS] if ids is None
                                else array[ids[start:start + CHUNK_ROWS]])
                    yield selected

        offsets = np.empty(rows + 1, dtype=np.int64)
        offsets[0] = 0
        row = 0
        for selected in chunks():
            end = row + len(selected)
            if block_presence is not None:
                # The caller has already verified the exact nonzero-bit
                # bitmap while unpacking canonical collector rows.
                present = block_presence[row:end]
            else:
                present = np.empty((len(selected), blocks), dtype=np.bool_)
                if full_blocks:
                    bits = selected[:, :full_blocks * BLOCK].view(np.uint32)
                    present[:, :full_blocks] = np.bitwise_or.reduce(
                        bits.reshape(len(selected), full_blocks, BLOCK), axis=2
                    ) != 0
                if tail:
                    present[:, -1] = np.bitwise_or.reduce(
                        selected[:, full_blocks * BLOCK:].view(np.uint32), axis=1
                    ) != 0
            if occupancy is not None:
                occupancy[row:end] = np.packbits(present, axis=1, bitorder="little")
            np.cumsum(present.sum(axis=1), dtype=np.int64, out=offsets[row + 1:end + 1])
            offsets[row + 1:end + 1] += offsets[row]
            row = end
        count = int(offsets[-1])
        size = offsets.nbytes + count * (BLOCK * 4 + 2) + BLOCK * 4
        if size + temporary_bytes > max_bytes or size * 4 > rows * width * 4 * 3:
            return None
        # Reserve one immutable zero block for missing-block gathers.
        values = np.empty((count + 1, BLOCK), dtype=np.float32)
        values[-1].fill(0.0)
        positions = np.empty(count, dtype=np.uint16)
        cursor = row = 0
        for selected in chunks():
            end_row = row + len(selected)
            present = (block_presence[row:end_row] if occupancy is None else
                       np.unpackbits(occupancy[row:end_row], axis=1,
                                     count=blocks, bitorder="little"))
            local_rows, local_positions = np.nonzero(present)
            end = cursor + len(local_positions)
            if not tail:
                block_values = selected.reshape(len(selected), full_blocks, BLOCK)
                values[cursor:end] = block_values[local_rows, local_positions]
            else:
                complete = local_positions < full_blocks
                destination = values[cursor:end]
                if complete.all():
                    # Common sparse case: the final ABI block is absent.
                    # Avoid a boolean gather and scatter of every full block.
                    block_values = selected[:, :full_blocks * BLOCK].reshape(
                        len(selected), full_blocks, BLOCK)
                    destination[:] = block_values[local_rows, local_positions]
                else:
                    if complete.any():
                        block_values = selected[:, :full_blocks * BLOCK].reshape(
                            len(selected), full_blocks, BLOCK)
                        destination[complete] = block_values[local_rows[complete], local_positions[complete]]
                    if (~complete).any():
                        destination[~complete, :tail] = selected[local_rows[~complete], full_blocks * BLOCK:]
                        destination[~complete, tail:] = 0.0
            positions[cursor:end] = local_positions
            cursor = end
            row = end_row
        return cls(width, offsets, positions, torch.from_numpy(values))

    @classmethod
    def from_rows(cls, rows, width, *, max_bytes, table=None, require_savings=True,
                  segment_ends=None,return_backing=False):
        """Pack rows or typed wire IDs in bounded native runs.

        Optional segment ends retain independently addressable trajectory
        pools in one allocation, with a separate zero sentinel per segment.
        The staging worker may borrow that allocation to gather cohort
        metadata without making another copy of the compact blocks.
        """
        if return_backing and segment_ends is None:
            raise ValueError("Shared backing requires typed observation segments.")
        if segment_ends is not None:
            segment_ends = np.asarray(segment_ends,dtype=np.int64)
            if (table is None or not len(segment_ends) or segment_ends[-1]!=len(rows)
                    or segment_ends[0]<=0 or np.any(np.diff(segment_ends)<=0)):
                raise ValueError("Invalid typed observation segment boundaries.")
        from bees_wan_transport import CollectorObservation

        blocks = (width+BLOCK-1)//BLOCK
        if len(rows) == 0 or blocks>np.iinfo(np.uint16).max:
            return None
        if table is not None and table.width != width:
            raise ValueError("Typed observation width differs from the training ABI.")
        if table is not None and getattr(table,"_bees_segmented_table",False):
            if segment_ends is None:
                return table.pool(rows,max_bytes,require_savings)
            # Unusual vendor recovery callers require independent,
            # contiguous segments. Preserve that contract explicitly.
            pool = table.pool(rows,max_bytes,require_savings)
            if pool is None:
                return None
            # A single shared allocation with one sentinel per segment
            # is only required by the contiguous segment ABI.
            ends = [0,*segment_ends.tolist()]
            if return_backing:
                counts = np.diff(pool.offsets)
                backing = np.empty((int(counts.sum())+len(segment_ends),BLOCK),dtype=np.float32)
                result = []
                cursor = 0
                for start,stop in zip(ends,ends[1:]):
                    selected = pool.subset(np.arange(start,stop,dtype=np.int64))
                    length = len(selected.positions)+1
                    view = backing[cursor:cursor+length]
                    view[:] = selected.values.numpy()
                    result.append(cls(width,selected.offsets,selected.positions,torch.from_numpy(view)))
                    cursor += length
                return result,backing
            return [pool.subset(np.arange(start,stop,dtype=np.int64))
                    for start,stop in zip(ends,ends[1:])]
        if table is not None and getattr(table,"_bees_block_table",False):
            # The collector wrote the learner block ABI. A complete upload
            # borrows its private mapping directly; other selections gather
            # only their blocks without expanding or repacking observations.
            ids = np.asarray(rows,dtype=np.int64)
            counts = table.offsets[ids+1]-table.offsets[ids]
            sentinels = 1 if segment_ends is None else len(segment_ends)
            size = (len(ids)+1)*8+int(counts.sum())*(BLOCK*4+2)+sentinels*BLOCK*4
            if size>max_bytes or (require_savings and size*4>len(ids)*width*4*3):
                return None
            if (segment_ends is None and len(ids)==table.row_count
                    and np.array_equal(ids,np.arange(table.row_count,dtype=np.int64))):
                values = table.values if table.values.flags.writeable else table.values.copy()
                return cls(width,table.offsets,table.positions,torch.from_numpy(values))
            offsets = np.empty(len(ids)+1,dtype=np.int64)
            offsets[0] = 0
            np.cumsum(counts,out=offsets[1:])
            storage = np.empty((int(offsets[-1])+sentinels,BLOCK),dtype=np.float32)
            positions = np.empty(int(offsets[-1]),dtype=np.uint16)
            segments = [len(ids)] if segment_ends is None else segment_ends.tolist()
            result = []
            first = 0
            for segment,last in enumerate(segments):
                lo,hi = int(offsets[first]),int(offsets[last])
                view = storage[lo+segment:hi+segment+1]
                view[-1].fill(0)
                for start in range(first,last,CHUNK_ROWS):
                    stop = min(start+CHUNK_ROWS,last)
                    a,b = int(offsets[start]),int(offsets[stop])
                    packed = np.repeat(table.offsets[ids[start:stop]]-
                                       offsets[start:stop]+a,counts[start:stop])
                    packed += np.arange(b-a,dtype=np.int64)
                    positions[a:b] = table.positions[packed]
                    np.take(table.values,packed,axis=0,out=view[a-lo:b-lo])
                result.append(cls(width,offsets[first:last+1]-lo,
                                  positions[lo:hi],torch.from_numpy(view)))
                first = last
            if segment_ends is None:
                return result[0]
            return (result,storage) if return_backing else result
        if table is not None:
            # The wire table is already validated by admission. Native
            # conversion writes directly into final packed blocks and
            # releases the GIL; retain NumPy for unsupported platforms.
            from bees_native_observation_pack import pack_scalar_blocks
            handled, packed = pack_scalar_blocks(
                table,rows,max_bytes=max_bytes,require_savings=require_savings,
                segment_ends=segment_ends)
            if handled:
                if packed is None:
                    return None
                offsets,positions,values = packed
                backing = torch.from_numpy(values)
                if segment_ends is None:
                    return cls(width,offsets,positions,backing)
                result = []
                first = 0
                for segment,last in enumerate(segment_ends.tolist()):
                    lo,hi = int(offsets[first]),int(offsets[last])
                    result.append(cls(width,offsets[first:last+1]-lo,
                                      positions[lo:hi],backing[lo+segment:hi+segment+1]))
                    first = last
                return (result,values) if return_backing else result
        bitmap_bytes = (width+7)//8
        block_bytes = BLOCK//8
        full,tail = divmod(width,BLOCK)
        # A homogeneous run amortizes NumPy dispatch while retaining the
        # exact focal/group row order. Existing compact rows never expand.
        def runs():
            if table is not None:
                for start in range(0,len(rows),128):
                    stop = min(start+128,len(rows))
                    yield start,stop,rows[start:stop]
                return
            start = 0
            while start<len(rows):
                kind = type(rows[start])
                stop = start+1
                while stop<min(start+128,len(rows)) and type(rows[stop]) is kind:
                    stop += 1
                yield start,stop,rows[start:stop]
                start = stop

        def contiguous_indices(chunk):
            lo = int(chunk[0])
            return lo if (int(chunk[-1])-lo+1 == len(chunk)
                          and np.all(chunk[1:] == chunk[:-1]+1)) else None

        def scalar_bitmap(chunk):
            if table is None:
                return np.frombuffer(b"".join(row.occupancy for row in chunk),
                                     dtype=np.uint8).reshape(len(chunk),bitmap_bytes)
            lo = contiguous_indices(chunk)
            return table.occupancy[lo:lo+len(chunk)] if lo is not None else table.occupancy[chunk]

        def scalar_values(chunk):
            if table is None:
                return np.frombuffer(b"".join(row.values for row in chunk),dtype=np.uint32)
            lo = contiguous_indices(chunk)
            if lo is not None:
                return table.values[int(table.offsets[lo]):int(table.offsets[lo+len(chunk)])].view(np.uint32)
            # Only noncontiguous rows need a bounded gather. Join exact
            # byte slices rather than building a dense/scattered float array.
            starts = table.offsets[chunk]//4
            lengths = table.offsets[chunk+1]//4-starts
            ends = np.cumsum(lengths,dtype=np.int64)
            indices = np.repeat(starts-(ends-lengths),lengths)
            indices += np.arange(int(ends[-1]),dtype=np.int64)
            return table.values.view(np.uint32)[indices]

        def dense_blocks(chunk):
            dense = np.stack(chunk).view(np.uint32)
            present = np.empty((len(chunk),blocks),dtype=np.bool_)
            if full:
                present[:,:full] = np.bitwise_or.reduce(
                    dense[:,:full*BLOCK].reshape(len(chunk),full,BLOCK),axis=2)!=0
            if tail:
                present[:,-1] = np.bitwise_or.reduce(dense[:,full*BLOCK:],axis=1)!=0
            return dense,present

        offsets = np.empty(len(rows)+1,dtype=np.int64)
        offsets[0] = 0
        reserved = 0
        for start,stop,chunk in runs():
            first = chunk[0]
            if table is not None or isinstance(first,CollectorObservation):
                bitmap = scalar_bitmap(chunk)
                complete,extra = divmod(bitmap_bytes,block_bytes)
                counts = np.count_nonzero(np.bitwise_or.reduce(
                    bitmap[:,:complete*block_bytes].reshape(len(chunk),complete,block_bytes),
                    axis=2),axis=1) if complete else np.zeros(len(chunk),dtype=np.int64)
                if extra:
                    counts += np.bitwise_or.reduce(bitmap[:,complete*block_bytes:],axis=1)!=0
            elif isinstance(first,CompactObservationRow):
                counts = np.fromiter((int(row.pool.offsets[row.index+1]-row.pool.offsets[row.index])
                                      for row in chunk),dtype=np.int64,count=len(chunk))
            else:
                _,present = dense_blocks(chunk)
                counts = present.sum(axis=1,dtype=np.int64)
            np.cumsum(counts,out=offsets[start+1:stop+1])
            offsets[start+1:stop+1] += reserved
            reserved = int(offsets[stop])
        sentinels = 1 if segment_ends is None else len(segment_ends)
        size = offsets.nbytes+reserved*(BLOCK*4+2)+sentinels*BLOCK*4
        if size>max_bytes or (require_savings and size*4>len(rows)*width*4*3):
            return None
        positions = np.empty(reserved,dtype=np.uint16)
        values = (np.empty((reserved+1,BLOCK),dtype=np.float32) if segment_ends is None
                  else np.zeros((reserved+sentinels,BLOCK),dtype=np.float32))
        count = 0
        for start,stop,chunk in runs():
            first = chunk[0]
            if table is not None or isinstance(first,CollectorObservation):
                bitmap = scalar_bitmap(chunk)
                # Pad to the block stride logically. A scalar's flat index
                # then directly identifies both its block and in-block
                # offset, avoiding two wide row/column integer temporaries.
                scalars = np.flatnonzero(np.unpackbits(
                    bitmap,axis=1,count=blocks*BLOCK,bitorder="little"))
                bits = scalar_values(chunk)
                if len(bits)!=len(scalars):
                    raise ValueError("Collector bitmap does not match its scalar values.")
                nonzero = bits!=0
                if not nonzero.all():
                    scalars,bits = scalars[nonzero],bits[nonzero]
                block_ids = scalars//BLOCK
                boundary = np.empty(len(block_ids),dtype=np.bool_)
                if len(boundary):
                    boundary[0] = True
                    boundary[1:] = block_ids[1:]!=block_ids[:-1]
                unique = block_ids[boundary]
                inverse = np.cumsum(boundary,dtype=np.int64)-1
                end = count+len(unique)
                if segment_ends is None:
                    packed = values[count:end].view(np.uint32)
                    packed.fill(0)
                    packed[inverse,scalars%BLOCK] = bits
                else:
                    # Each logical block is shifted past preceding segment
                    # sentinels. Vectorize across trajectory boundaries.
                    segment = np.searchsorted(segment_ends,start+unique//blocks,side="right")
                    destination = count+inverse+segment[inverse]
                    values.view(np.uint32)[destination,scalars%BLOCK] = bits
                positions[count:end] = unique%blocks
                counts = np.bincount(unique//blocks,minlength=len(chunk))
            elif isinstance(first,CompactObservationRow):
                counts = np.empty(len(chunk),dtype=np.int64)
                end = count
                for i,row in enumerate(chunk):
                    pool,index = row.pool,row.index
                    lo,hi = pool.offsets[index:index+2]
                    n = int(hi-lo)
                    positions[end:end+n] = pool.positions[lo:hi]
                    values[end:end+n] = pool.values[lo:hi].detach().numpy()
                    counts[i] = n
                    end += n
            else:
                dense,present = dense_blocks(chunk)
                row,position = np.nonzero(present)
                end = count+len(position)
                positions[count:end] = position
                target = values[count:end].view(np.uint32)
                if full:
                    complete = position<full
                    target[complete] = dense[:,:full*BLOCK].reshape(
                        len(chunk),full,BLOCK)[row[complete],position[complete]]
                if tail:
                    incomplete = position==full
                    target[incomplete] = 0
                    target[incomplete,:tail] = dense[row[incomplete],full*BLOCK:]
                counts = present.sum(axis=1,dtype=np.int64)
            np.cumsum(counts,out=offsets[start+1:stop+1])
            offsets[start+1:stop+1] += count
            count = end
        if segment_ends is not None:
            result = []
            first = 0
            backing = torch.from_numpy(values)
            for segment,last in enumerate(segment_ends.tolist()):
                lo,hi = int(offsets[first]),int(offsets[last])
                result.append(cls(width,offsets[first:last+1]-lo,
                                  positions[lo:hi],backing[lo+segment:hi+segment+1]))
                first = last
            return (result,values) if return_backing else result
        values[count].fill(0)
        if count!=reserved:
            positions = positions[:count].copy()
            values = values[:count+1].copy()
        return cls(width,offsets,positions,torch.from_numpy(values))

    @classmethod
    def from_collector_rows(cls, rows, width, *, max_bytes):
        return cls.from_rows(rows,width,max_bytes=max_bytes)

    def cpu_lookup(self, *, workspace=None):
        if self.device.type != "cpu":
            raise ValueError("Compact host lookup requires CPU storage.")
        if workspace is None:
            lookup = np.empty((len(self),self.blocks),dtype=np.int32)
        else:
            lookup = workspace.lookup(len(self),self.blocks)
        lookup.fill(len(self.positions))
        rows = np.repeat(np.arange(len(self),dtype=np.int64),np.diff(self.offsets))
        lookup[rows,self.positions] = np.arange(len(self.positions),dtype=np.int32)
        return lookup

    def cpu_gather(self, rows, columns, lookup=None):
        if lookup is None:
            lookup = self.cpu_lookup()
        columns = np.asarray(columns,dtype=np.int64)
        return self.values.detach().numpy()[lookup[rows,columns//BLOCK],columns%BLOCK]

    @staticmethod
    def focal_moments_batch(pools,counts,*,backing=None):
        """One native reduction per block column across a bounded cohort."""
        if len(pools)==1:
            return [pools[0].focal_moments(counts[0])]
        blocks,width = pools[0].blocks,pools[0].width
        ends = [int(pool.offsets[count]) for pool,count in zip(pools,counts)]
        positions = np.concatenate([pool.positions[:end].astype(np.int64)+i*blocks
                                    for i,(pool,end) in enumerate(zip(pools,ends))])
        if backing is None:
            values = np.concatenate([pool.values[:end].detach().numpy()
                                     for pool,end in zip(pools,ends)],axis=0)
            indices = slice(None)
        else:
            # Focal prefixes already live in the shared cohort allocation.
            # Gather one column at a time, not a duplicate block matrix.
            bases = np.cumsum([0,*[len(pool.positions)+1 for pool in pools[:-1]]],
                              dtype=np.int64)
            indices = np.concatenate([np.arange(base,base+end,dtype=np.int64)
                                      for base,end in zip(bases,ends)])
            values = backing
        size = len(pools)*blocks
        sums = np.empty((size,BLOCK),dtype=np.float64)
        squares = np.empty_like(sums)
        for column in range(BLOCK):
            x = values[indices,column].astype(np.float64)
            sums[:,column] = np.bincount(positions,weights=x,minlength=size)
            np.square(x,out=x)
            squares[:,column] = np.bincount(positions,weights=x,minlength=size)
        mean = sums.reshape(len(pools),-1)[:,:width]/np.asarray(counts)[:,None]
        square_sum = squares.reshape(len(pools),-1)[:,:width]
        m2 = np.maximum(0.,square_sum-np.asarray(counts)[:,None]*mean*mean)
        finite = np.isfinite(mean).all(axis=1)&np.isfinite(square_sum).all(axis=1)
        return [(mean[i],m2[i]) if ok else None for i,ok in enumerate(finite)]

    def focal_moments(self, count):
        """Accumulate float64 sufficient statistics without dense zero rows."""
        from bees_native_observation_pack import compact_focal_moments
        native = compact_focal_moments((self,),count)
        if native is not None:
            return native
        end = int(self.offsets[count])
        positions = self.positions[:end]
        values = self.values[:end].detach().numpy()
        sums = np.empty((self.blocks,BLOCK),dtype=np.float64)
        squares = np.empty_like(sums)
        for column in range(BLOCK):
            x = values[:,column].astype(np.float64)
            sums[:,column] = np.bincount(positions,weights=x,minlength=self.blocks)
            squares[:,column] = np.bincount(positions,weights=x*x,minlength=self.blocks)
        mean = sums.reshape(-1)[:self.width]/count
        square_sum = squares.reshape(-1)[:self.width]
        if np.isfinite(mean).all() and np.isfinite(square_sum).all():
            return mean,np.maximum(0.,square_sum-count*mean*mean)
        return None

    def reusable_storage(self, spare, device, *, rows=None, blocks=None):
        """Select compatible allocations for the full pool or an exact shard."""
        rows = len(self) if rows is None else rows
        blocks = int(self.offsets[-1]) if blocks is None else blocks
        shapes = {"values": ((blocks+1, BLOCK), torch.float32)}
        if (_PACKED_FEATURE_TRITON and self.blocks <= 32767
                and (blocks+1)*BLOCK < 2**31):
            shapes.update(offsets=((rows+1,), torch.int64),
                          positions=((blocks,), torch.int16))
        selected = {}
        credit = 0
        for name, (shape, dtype) in shapes.items():
            tensor = spare.get(name)
            if (tensor is not None and tensor.device == device and tensor.dtype == dtype
                    and tensor.shape[1:] == shape[1:]
                    and shape[0] <= len(tensor) <= max(shape[0], shape[0]*5//4)):
                selected[name] = tensor
                credit += shape[0]*int(np.prod(shape[1:], dtype=np.int64))*tensor.element_size()
        return selected, credit

    def to(self, device, *, storage=None):
        if self.device == device:
            return self
        if storage is None:
            values = transfer_tensor(self.values, device)
        else:
            values = _resident_buffer(storage, "values", tuple(self.values.shape),
                                      self.values.dtype, device)
            copy_tensor(values, self.values)
        result = type(self)(self.width, self.offsets, self.positions, values)
        result.weapon_index = self.weapon_index
        result.feature_counts = self.feature_counts
        result._prepare_resident_index(storage)
        return result

    def _prepare_resident_index(self, storage=None):
        if self.device.type == "cuda" and self._device_index_eligible():
            # Upload immutable indices once for both contiguous and
            # segmented-derived resident pools.
            offsets = torch.from_numpy(self.offsets)
            positions = torch.from_numpy(self.positions.view(np.int16))
            if storage is None:
                self._device_offsets = transfer_tensor(offsets,self.device)
                self._device_positions = transfer_tensor(positions,self.device)
            else:
                self._device_offsets = _resident_buffer(
                    storage, "offsets", tuple(offsets.shape), offsets.dtype, self.device)
                self._device_positions = _resident_buffer(
                    storage, "positions", tuple(positions.shape), positions.dtype, self.device)
                copy_tensor(self._device_offsets, offsets)
                copy_tensor(self._device_positions, positions)
        if storage is not None:
            self._resident_storage = storage

    def completed_resident_storage(self):
        """Return only allocations, never stale row metadata, after the caller's fence."""
        storage = getattr(self, "_resident_storage", None)
        if storage is not None:
            return storage
        return {name: tensor for name, tensor in (
            ("values", self.values), ("offsets", self._device_offsets),
            ("positions", self._device_positions)) if tensor is not None}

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

    def subset(self, ids, device=None, *, pin=False, keep_metadata=False, storage=None):
        counts, offsets, packed_ids = self._selection(ids)
        positions = self.positions[packed_ids]
        # Include the source's zero block as the selected pool's sentinel.
        value_ids = np.empty(len(packed_ids) + 1, dtype=np.int64)
        value_ids[:-1] = packed_ids
        value_ids[-1] = len(self.positions)
        value_indices = torch.as_tensor(value_ids, dtype=torch.long, device=self.device)
        if pin and self.device.type == "cpu":
            # Gather directly into pinned storage when available. Only the
            # allocation may fall back; indexing failures must propagate.
            try:
                values = torch.empty((len(value_ids), BLOCK), dtype=self.values.dtype,
                                     device="cpu", pin_memory=True)
            except RuntimeError:
                values = torch.empty((len(value_ids), BLOCK), dtype=self.values.dtype,
                                     device="cpu")
                pin = False
            with torch.no_grad():
                torch.index_select(self.values, 0, value_indices, out=values)
        else:
            values = self.values.index_select(0, value_indices)
        if device is not None:
            if storage is None:
                values = transfer_tensor(values,device,non_blocking=pin)
            else:
                target = _resident_buffer(storage,"values",tuple(values.shape),
                                          values.dtype,device)
                copy_tensor(target,values,non_blocking=pin)
                values = target
        result = type(self)(self.width, offsets, positions, values)
        if keep_metadata:
            if self.weapon_index is not None:
                result.weapon_index = self.weapon_index.subset(ids)
            if self.feature_counts is not None:
                result.feature_counts = self.feature_counts[ids]
            if storage is not None:
                result._prepare_resident_index(storage)
        return result

    def select(self, ids, device, *, non_blocking=False):
        selected = self.subset(ids, pin=non_blocking and device.type == "cuda")
        return selected.materialize(device, non_blocking=non_blocking)

    def prepare_feature_counts(self, presence):
        """Count exact consumed feature scalars once for memory admission."""
        if presence is not None:
            self.feature_counts = _compact_feature_counts(presence, len(self))

    def prepare_resident_feature_lookup(self, budget):
        """Build one immutable lookup for all shuffled PPO epochs, if admitted."""
        if self.device.type != "cuda" or self._device_offsets is None:
            return 0
        required = len(self) * self.blocks * 4
        if not required or required > budget or len(self)*self.blocks >= 2**31:
            return 0
        device = self.device
        try:
            lookup = torch.full((len(self),self.blocks),len(self.positions),
                                dtype=torch.int32,device=device)
            with torch.cuda.device(device):
                _scatter_compact_row_lookup[(len(self),)](
                    self._device_offsets, self._device_offsets, self._device_positions,
                    lookup, self.blocks, triton.next_power_of_2(self.blocks),
                    True, num_warps=4)
        except torch.cuda.OutOfMemoryError:
            return 0
        self._resident_feature_lookup = lookup
        from bees_hub_live_metrics import record_kernel_dispatch
        record_kernel_dispatch("compact_row_lookup",device)
        return required

    def encoder_features(self, plan, device, ids=None):
        """Gather consumed features directly from local immutable block storage.

        With row IDs, the backing must already reside on the consumer's
        device. CPU-backed callers stage a bounded selected pool instead.
        """
        from bees_mlagents_structured_policy import (
            _NORMALIZED_FIXED_RANGES, FACTION_INDEX,
            SELF_WEAPON_START, SELF_WEAPON_SIZE, BEES_WEAPON_SLOTS,
            PARENT_START, PARENT_SIZE, ALLY_START, ALLY_SIZE,
            ENEMY_START, ENEMY_SIZE, MINING_START, MINING_SIZE,
            MAP_OBJECT_START, MAP_OBJECT_SIZE, COLLISION_START, COLLISION_SIZE,
        )

        scope = plan["full"]
        if ids is not None and self.device != device:
            raise ValueError("Indexed compact feature gathering requires local backing.")
        n = len(self) if ids is None else len(ids)
        values = self.values
        resident = self.device == device and self._device_offsets is not None
        # Value inference and RAM-backed optimizer shards use a bounded
        # selected pool. Upload its sparse metadata rather than construct
        # and transfer an entire dense lookup table on the host.
        staged = ids is None and n >= 128 and self._device_index_eligible()
        cached_lookup = getattr(self,"_resident_feature_lookup",None)
        use_resident_lookup = (ids is not None and resident and cached_lookup is not None
                               and _PACKED_FEATURE_TRITON and values.dtype==torch.float32
                               and values.is_contiguous() and values.numel()<2**31
                               and all(entry["active"].device.type=="cpu"
                                       for entry in scope.values() if isinstance(entry,dict)
                                       and "active" in entry))
        if use_resident_lookup:
            lookup = cached_lookup
        elif device.type == "cuda" and (resident or staged):
            if resident:
                offsets, positions = self._device_offsets, self._device_positions
            else:
                offsets = transfer_tensor(torch.from_numpy(self.offsets).pin_memory(),
                                          device, non_blocking=True)
                positions = transfer_tensor(
                    torch.from_numpy(self.positions.view(np.int16)).pin_memory(),
                    device, non_blocking=True)
            # An unindexed pool already has exactly the requested row order.
            # Do not allocate or launch an arange merely to read row IDs.
            row_ids = (offsets if ids is None
                       else transfer_tensor(torch.from_numpy(np.asarray(ids,dtype=np.int64)),
                                            device, non_blocking=True))
            lookup = torch.full((n,self.blocks),len(self.positions),
                                dtype=torch.int32,device=device)
            if n:
                with torch.cuda.device(device):
                    _scatter_compact_row_lookup[(n,)](
                        row_ids, offsets, positions, lookup, self.blocks,
                        triton.next_power_of_2(self.blocks), ids is None, num_warps=4)
                from bees_hub_live_metrics import record_kernel_dispatch
                record_kernel_dispatch("compact_row_lookup", device)
        else:
            if ids is None:
                counts = np.diff(self.offsets)
                packed_ids = np.arange(len(self.positions), dtype=np.int64)
            else:
                counts, _, packed_ids = self._selection(ids)
            table = np.full((n, self.blocks), len(self.positions), dtype=np.int32)
            rows = np.repeat(np.arange(n, dtype=np.int64), counts)
            table[rows, self.positions[packed_ids]] = packed_ids.astype(np.int32, copy=False)
            lookup = torch.from_numpy(table)
            if device.type == "cuda":
                lookup = lookup.pin_memory()
            lookup = lookup.to(device=device, non_blocking=True)
        if device.type == "cuda" and values.device.type == "cpu" and not values.is_pinned():
            values = values.pin_memory()
        values = transfer_tensor(values, device, non_blocking=True)
        values = values.reshape(-1)

        def gather(row, column):
            blocks = lookup[row, torch.div(column, BLOCK, rounding_mode="floor")]
            index = blocks.long() * BLOCK + column.remainder(BLOCK)
            return values.index_select(0, index.reshape(-1)).reshape(index.shape)

        fused = (_PACKED_FEATURE_TRITON and device.type == "cuda"
                 and values.dtype == torch.float32 and values.is_contiguous()
                 and lookup.is_contiguous() and values.numel() < 2**31)
        fixed_columns = [col for start, size in _NORMALIZED_FIXED_RANGES
                         for col in range(start, start+size)]
        tail_columns = list(range(SELF_WEAPON_START,
                                  SELF_WEAPON_START + SELF_WEAPON_SIZE * BEES_WEAPON_SLOTS))
        column_ids = fixed_columns + tail_columns + [FACTION_INDEX]
        families = {
            "parent": (PARENT_START, PARENT_SIZE),
            "allies": (ALLY_START, ALLY_SIZE),
            "enemies": (ENEMY_START, ENEMY_SIZE),
            "mining": (MINING_START, MINING_SIZE),
            "map_objects": (MAP_OBJECT_START, MAP_OBJECT_SIZE),
            "collisions": (COLLISION_START, COLLISION_SIZE),
        }
        if fused and all(scope[name]["active"].device.type == "cpu" for name in families):
            # All plan indices were already constructed on the host.
            # Coalesce the six ragged index arrays, fixed columns and
            # launch layout into one transfer and one feature kernel.
            sources = [np.asarray(columns,dtype=np.int64)
                       for columns in (fixed_columns,tail_columns,[FACTION_INDEX])]
            counts = [n,n,n]
            widths = [len(source) for source in sources]
            starts, slots = [0,0,0], [1,1,1]
            for name,(start,width) in families.items():
                entry = scope[name]
                active = entry["active"].numpy()
                sources.append(active)
                counts.append(len(active))
                widths.append(width)
                starts.append(start)
                slots.append(int(entry["slot_count"]))
            tile = 256
            layout = np.zeros(112,dtype=np.int64)
            elements = [count*width for count,width in zip(counts,widths)]
            index_cursor, output_cursor, tiles = len(layout), 0, 0
            for i,(count,width,start,slot,source,size) in enumerate(zip(
                    counts,widths,starts,slots,sources,elements)):
                tiles += (size+tile-1)//tile
                layout[i] = tiles
                layout[16+i] = width
                layout[32+i] = count
                layout[48+i] = start
                layout[64+i] = slot
                layout[80+i] = index_cursor
                layout[96+i] = output_cursor
                index_cursor += len(source)
                output_cursor += size
            layout[len(sources):16] = tiles
            if use_resident_lookup:
                layout[111] = index_cursor
                sources.append(np.asarray(ids,dtype=np.int64))
            metadata = transfer_tensor(torch.from_numpy(np.concatenate([layout,*sources])),
                                       device, non_blocking=True)
            output = values.new_empty(output_cursor)
            if tiles:
                with torch.cuda.device(device):
                    _gather_compact_feature_union[(tiles,)](
                        lookup, values, metadata, output, self.blocks, tile,
                        use_resident_lookup, num_warps=4)
                from bees_hub_live_metrics import record_kernel_dispatch
                record_kernel_dispatch("fused_compact_feature_gather", device)
            result = {}
            for i,name in enumerate(("fixed","self_weapons","faction",*families)):
                start = int(layout[96+i])
                result[name] = output[start:start+elements[i]].view(counts[i],widths[i])
            result["self_weapons"] = result["self_weapons"].view(
                n,BEES_WEAPON_SLOTS,SELF_WEAPON_SIZE)
            return result

        columns = torch.tensor(column_ids,dtype=torch.long,device=device).unsqueeze(0)
        def gather_fused(count, width, active, *, start=0, slots=1, fixed=False):
            output = values.new_empty((count, width))
            if count:
                with torch.cuda.device(device):
                    _gather_compact_features[(triton.cdiv(count*width, 256),)](
                        lookup, values, active, columns, output, count, width,
                        self.blocks, start, slots, fixed, 256, num_warps=4)
                from bees_hub_live_metrics import record_kernel_dispatch
                record_kernel_dispatch("fused_compact_feature_gather", device)
            return output

        if fused:
            fixed = gather_fused(n, columns.numel(), columns, fixed=True)
        else:
            fixed = gather(torch.arange(n, device=device).unsqueeze(1), columns)
        fixed_width = len(fixed_columns)
        result = {
            "fixed": fixed[:, :fixed_width].contiguous(),
            "self_weapons": fixed[:, fixed_width:-1].reshape(
                n, BEES_WEAPON_SLOTS, SELF_WEAPON_SIZE).contiguous(),
            "faction": fixed[:, -1:].contiguous(),
        }
        for name, (start, width) in families.items():
            entry = scope[name]
            active = transfer_tensor(entry["active"], device, dtype=torch.long, non_blocking=True)
            slot_count = int(entry["slot_count"])
            if fused and active.is_contiguous():
                result[name] = gather_fused(active.numel(), width, active,
                                            start=start, slots=slot_count)
            else:
                row = torch.div(active, slot_count, rounding_mode="floor").unsqueeze(1)
                column = (start + active.remainder(slot_count).unsqueeze(1) * width
                          + torch.arange(width, device=device).unsqueeze(0))
                result[name] = gather(row, column)
        return result

    def copy_prefix_into(self, destination):
        """Restore focal rows into an existing CPU value-inference matrix."""
        if (self.device.type != "cpu" or destination.ndim != 2
                or destination.dtype != np.float32 or destination.shape[1] != self.width
                or len(destination) > len(self)):
            raise ValueError("Invalid compact PPO focal destination.")
        destination.fill(0)
        full_blocks, tail = divmod(self.width, BLOCK)
        source = self.values.detach().numpy()
        for start in range(0, len(destination), CHUNK_ROWS):
            stop = min(len(destination), start + CHUNK_ROWS)
            lo, hi = int(self.offsets[start]), int(self.offsets[stop])
            positions = self.positions[lo:hi]
            rows = np.repeat(np.arange(stop-start, dtype=np.int64),
                             np.diff(self.offsets[start:stop+1]))
            values = source[lo:hi]
            target = destination[start:stop]
            if tail:
                complete = positions < full_blocks
                target[:, :full_blocks*BLOCK].reshape(len(target), full_blocks, BLOCK)[
                    rows[complete], positions[complete]] = values[complete]
                target[rows[~complete], full_blocks*BLOCK:] = values[~complete, :tail]
            else:
                target.reshape(len(target), full_blocks, BLOCK)[rows, positions] = values

    def copy_selected_into(self, ids, destination):
        """Restore selected rows directly to a bounded CPU destination."""
        ids = np.asarray(ids, dtype=np.int64)
        if (self.device.type != "cpu" or destination.ndim != 2
                or destination.dtype != np.float32 or destination.shape[1] != self.width
                or len(destination) != len(ids) or ids.ndim != 1
                or np.any(ids < 0) or np.any(ids >= len(self))):
            raise ValueError("Invalid compact PPO selected destination.")
        destination.fill(0)
        full_blocks, tail = divmod(self.width, BLOCK)
        source = self.values.detach().numpy()
        for start in range(0, len(ids), CHUNK_ROWS):
            stop = min(len(ids), start + CHUNK_ROWS)
            counts, _, packed_ids = self._selection(ids[start:stop])
            rows = np.repeat(np.arange(stop-start, dtype=np.int64), counts)
            positions = self.positions[packed_ids]
            target = destination[start:stop]
            if tail:
                complete = positions < full_blocks
                target[:, :full_blocks*BLOCK].reshape(len(target), full_blocks, BLOCK)[
                    rows[complete], positions[complete]] = source[packed_ids[complete]]
                target[rows[~complete], full_blocks*BLOCK:] = source[packed_ids[~complete], :tail]
            else:
                target.reshape(len(target), full_blocks, BLOCK)[rows, positions] = source[packed_ids]

    def materialize(self, device, *, non_blocking=False):
        counts = np.diff(self.offsets)
        flat_positions = (np.repeat(np.arange(len(self), dtype=np.int64), counts)
                          * self.blocks + self.positions.astype(np.int64))
        values = transfer_tensor(self.values[:-1], device, non_blocking=non_blocking)
        target = torch.zeros((len(self) * self.blocks, BLOCK),
                             dtype=values.dtype, device=device)
        if len(flat_positions):
            index = torch.from_numpy(flat_positions)
            if non_blocking and device.type == "cuda":
                index = index.pin_memory()
            target.index_copy_(0, index.to(device=device, non_blocking=non_blocking), values)
        return target.reshape(len(self), self.blocks * BLOCK)[:, :self.width]



class SegmentedCompactObservationPool(CompactObservationPool):
    """Logical focal/group row order over existing immutable CPU blocks.

    Avoid allocating a second full observation pool. Only a selected
    minibatch (or an explicitly admitted GPU replica) is gathered.
    """
    def __init__(self, pools, source, rows, counts):
        pools = tuple(pools)
        # Flatten logical trajectory views into physical storage. One
        # immutable backing may occur in many trajectory and update maps.
        source = np.asarray(source,dtype=np.int32)
        rows = np.asarray(rows,dtype=np.int32)
        physical = []
        identities = {}
        def register(pool):
            key = id(pool)
            if key not in identities:
                identities[key] = len(physical)
                physical.append(pool)
            return identities[key]
        if (len(pools)==1 and isinstance(pools[0],SegmentedCompactObservationPool)
                and len(source) and not source.any()):
            # The staging path selects one existing logical upload table.
            # Its physical row order is already indexed; do not sort the
            # identical source column or construct a second owner remap.
            parent = pools[0]
            self.source,self.rows = parent.source[rows],parent.rows[rows]
            # All these logical views share the exact immutable physical tuple.
            physical = parent.pools
        elif any(isinstance(pool,SegmentedCompactObservationPool) for pool in pools):
            owners = np.empty(len(source),dtype=np.int32)
            local = np.empty(len(rows),dtype=np.int32)
            # Final PPO construction supplies contiguous source spans
            # whenever possible. Use them directly, retaining the stable
            # sort for mixed focal/extra selections.
            if len(source) and np.all(source[1:]>=source[:-1]):
                order = np.arange(len(source),dtype=np.int64)
            else:
                order = np.argsort(source,kind="stable")
            for group in np.split(order,np.flatnonzero(np.diff(source[order]))+1):
                if not len(group):
                    continue
                pool = pools[int(source[group[0]])]
                selected = rows[group]
                if isinstance(pool,SegmentedCompactObservationPool):
                    remap = np.asarray([register(p) for p in pool.pools],dtype=np.int32)
                    owners[group] = remap[pool.source[selected]]
                    local[group] = pool.rows[selected]
                else:
                    owners[group] = register(pool)
                    local[group] = selected
            self.source,self.rows = owners,local
        else:
            remap = np.asarray([register(pool) for pool in pools],dtype=np.int32)
            self.source,self.rows = remap[source],rows
        self.pools = tuple(physical)
        self._row_owner_ref = None
        self.width = pools[0].width
        self.blocks = self.pools[0].blocks
        self.weapon_index = None
        self.feature_counts = None
        self.offsets = np.empty(len(counts)+1,dtype=np.int64)
        self.offsets[0] = 0
        np.cumsum(counts,out=self.offsets[1:])

    @classmethod
    def from_selections(cls,pools,selections,offsets):
        """Build the final physical row map directly from ordered source spans.

        The caller has already computed the final block offsets. Do not
        construct a trajectory-owner column, sort it, flatten it into
        physical owners and then recompute the same offsets.
        """
        pools = tuple(pools)
        physical,identities,plans = [],{},{}
        shared_plans = {}
        def register(pool):
            key = id(pool)
            if key not in identities:
                identities[key] = len(physical)
                physical.append(pool)
            return identities[key]

        # Match the constructor's source-order interning and share the
        # same physical backing when trajectories reference one upload.
        for i in sorted({i for i,rows,_ in selections if len(rows)}):
            pool = pools[i]
            if isinstance(pool,cls):
                identity = id(pool.pools)
                plan = shared_plans.get(identity)
                if plan is None:
                    plan = np.asarray([register(p) for p in pool.pools],dtype=np.int32)
                    # All source pools remain live until the union is built.
                    shared_plans[identity] = plan
                plans[i] = plan
            else:
                plans[i] = register(pool)

        result = cls.__new__(cls)
        result.source = np.empty(len(offsets)-1,dtype=np.int32)
        result.rows = np.empty(len(offsets)-1,dtype=np.int32)
        for i,rows,start in selections:
            if not len(rows):
                continue
            stop = start+len(rows)
            pool,plan = pools[i],plans[i]
            if isinstance(pool,cls):
                # Focal prefixes and consecutive extras can borrow a
                # slice rather than first gathering another index array.
                selected = (slice(int(rows[0]),int(rows[-1])+1)
                            if rows[-1]-rows[0]==len(rows)-1 else rows)
                result.source[start:stop] = plan[pool.source[selected]]
                result.rows[start:stop] = pool.rows[selected]
            else:
                result.source[start:stop] = plan
                result.rows[start:stop] = rows
        result.pools = tuple(physical)
        result.width = pools[0].width
        result.blocks = pools[0].blocks
        result.offsets = offsets
        result.weapon_index = None
        result.feature_counts = None
        result._row_owner_ref = None
        return result

    def slice_rows(self,start,stop):
        """Borrow a contiguous logical range from the same physical cohort."""
        if not 0<=start<=stop<=len(self):
            raise ValueError("Invalid compact cohort row range.")
        selected = slice(start,stop)
        result = type(self).__new__(type(self))
        result.pools = self.pools
        if hasattr(self,"_native_block_sources"):
            result._native_block_sources = self._native_block_sources
        result.width = self.width
        result.blocks = self.blocks
        result.source = self.source[selected]
        result.rows = self.rows[selected]
        result.offsets = self.offsets[start:stop+1]-self.offsets[start]
        result.weapon_index = (None if self.weapon_index is None else
                               self.weapon_index.subset(selected))
        result.feature_counts = (None if self.feature_counts is None else
                                 self.feature_counts[selected])
        result._row_owner_ref = None
        return result

    @property
    def device(self):
        return torch.device("cpu")

    @property
    def dtype(self):
        return torch.float32

    @property
    def nbytes(self):
        return (sum(pool.nbytes for pool in self.pools)+self.source.nbytes
                +self.rows.nbytes+self.offsets.nbytes)

    @property
    def device_bytes(self):
        return int(self.offsets[-1])*(BLOCK*4+2)+BLOCK*4+self.offsets.nbytes

    def subset(self, ids, device=None, *, pin=False, keep_metadata=False, storage=None):
        whole_pool = ids is None
        target = torch.device("cpu") if device is None else torch.device(device)
        if whole_pool:
            ids = np.arange(len(self),dtype=np.int64)
            offsets = self.offsets
        else:
            ids = np.asarray(ids,dtype=np.int64)
            counts = self.offsets[ids+1]-self.offsets[ids]
            offsets = np.empty(len(ids)+1,dtype=np.int64)
            offsets[0] = 0
            np.cumsum(counts,out=offsets[1:])
        positions = np.empty(int(offsets[-1]),dtype=np.uint16)
        shape = (len(positions)+1,BLOCK)
        values = (_resident_buffer(storage,"values",shape,torch.float32,target)
                  if storage is not None else
                  torch.empty(shape,dtype=torch.float32,
                              device=target,pin_memory=pin and target.type=="cpu"))
        values[-1].zero_()
        from bees_native_observation_pack import compact_block_gatherer,compact_block_sources
        # The shared critic/PPO source can span hundreds of physical upload
        # tables. Their pointers are immutable, so never rebuild the entire
        # physical source descriptor for each selected critic/minibatch.
        if not hasattr(self,"_native_block_sources"):
            self._native_block_sources = compact_block_sources(self.pools)
        native_gather = (None if self._native_block_sources is None else
                         compact_block_gatherer(self.pools,self.source,self.rows,ids,offsets,
                                                sources=self._native_block_sources))

        def gather(first,last,destination_values):
            if native_gather is not None:
                native_gather(first,last,positions[int(offsets[first]):int(offsets[last])],
                              destination_values)
                return
            # All destinations are relative to one contiguous output slab.
            # Group only this slab's rows by source, not the entire update.
            base = int(offsets[first])
            selected_ids = ids[first:last]
            owners = self.source[selected_ids]
            local_rows = self.rows[selected_ids]
            order = np.argsort(owners,kind="stable")
            boundaries = np.flatnonzero(np.diff(owners[order]))+1
            for group in np.split(order,boundaries):
                if not len(group):
                    continue
                pool = self.pools[int(owners[group[0]])]
                source_values = pool.values.detach().numpy()
                for start in range(0,len(group),CHUNK_ROWS):
                    selected = group[start:start+CHUNK_ROWS]
                    local = local_rows[selected]
                    # The common residency case retains consecutive rows
                    # from each trajectory. Copy its block range directly.
                    if (int(selected[-1])-int(selected[0])+1==len(selected)
                            and int(local[-1])-int(local[0])+1==len(local)
                            and np.all(np.diff(local)==1)):
                        lo,hi = int(pool.offsets[local[0]]),int(pool.offsets[local[-1]+1])
                        out = int(offsets[first+selected[0]])-base
                        positions[base+out:base+out+hi-lo] = pool.positions[lo:hi]
                        destination_values[out:out+hi-lo] = source_values[lo:hi]
                    else:
                        sizes,local_offsets,packed = pool._selection(local)
                        destination = np.repeat(offsets[first+selected]-base-local_offsets[:-1],sizes)
                        destination += np.arange(len(packed),dtype=np.int64)
                        positions[base+destination] = pool.positions[packed]
                        destination_values[destination] = source_values[packed]

        if target.type=="cpu":
            gather(0,len(ids),values.numpy())
        else:
            # Assemble bounded contiguous slabs and transfer each once.
            # Avoid one GPU allocation, index transfer, scatter and
            # synchronization per trajectory. Never allocate another
            # full-size host pool merely to establish GPU residency.
            slab_blocks = max(1,(32*1024**2)//(BLOCK*4))
            # Alternate two bounded pinned destinations. Gather the next
            # slab while the preceding DMA is in flight; wait only before
            # reusing its host storage and before returning a ready pool.
            stream = torch.cuda.current_stream(target) if target.type=="cuda" else None
            staging = [None,None]
            pending = [None,None]
            slot = first = 0
            while first<len(ids):
                lo = int(offsets[first])
                last = max(first+1,min(len(ids),int(np.searchsorted(
                    offsets,lo+slab_blocks,side="right"))-1))
                hi = int(offsets[last])
                if hi>lo:
                    if pending[slot] is not None:
                        pending[slot].synchronize()
                        pending[slot] = None
                    host_slab = staging[slot]
                    if host_slab is None or len(host_slab)<hi-lo:
                        try:
                            host_slab = torch.empty((max(hi-lo,min(slab_blocks,len(positions)-lo)),BLOCK),dtype=torch.float32,
                                                    device="cpu",pin_memory=stream is not None)
                        except RuntimeError:
                            host_slab = torch.empty((max(hi-lo,min(slab_blocks,len(positions)-lo)),BLOCK),dtype=torch.float32,device="cpu")
                        staging[slot] = host_slab
                    slab = host_slab[:hi-lo]
                    gather(first,last,slab.numpy())
                    asynchronous = stream is not None and slab.is_pinned()
                    values[lo:hi].copy_(slab,non_blocking=asynchronous)
                    if asynchronous:
                        event = torch.cuda.Event(blocking=True)
                        event.record(stream)
                        pending[slot] = event
                    slot = 1-slot
                first = last
            for event in pending:
                if event is not None:
                    event.synchronize()
        result = CompactObservationPool(self.width,offsets,positions,values)
        if keep_metadata:
            if self.weapon_index is not None:
                result.weapon_index = self.weapon_index if whole_pool else self.weapon_index.subset(ids)
            if self.feature_counts is not None:
                result.feature_counts = self.feature_counts if whole_pool else self.feature_counts[ids]
            result._prepare_resident_index(storage)
        return result

    def cpu_lookup(self,*,workspace=None):
        # Each child owns its own zero sentinel. Borrow its lookup
        # independently; a shared workspace cannot hold simultaneous maps.
        return tuple(pool.cpu_lookup() for pool in self.pools)

    def cpu_gather(self,rows,columns,lookup=None):
        if lookup is None:
            lookup = self.cpu_lookup()
        rows,columns = np.broadcast_arrays(np.asarray(rows,dtype=np.int64),
                                          np.asarray(columns,dtype=np.int64))
        result = np.empty(rows.shape,dtype=np.float32)
        # Avoid expanding observations. Only the requested feature
        # columns are gathered from their original physical blocks.
        owners = self.source[rows]
        for owner in np.unique(owners):
            mask = owners==owner
            result[mask] = self.pools[int(owner)].cpu_gather(
                self.rows[rows[mask]],columns[mask],lookup[int(owner)])
        return result

    def copy_prefix_into(self,destination):
        self.copy_selected_into(np.arange(len(destination),dtype=np.int64),destination)

    def copy_selected_into(self,ids,destination):
        ids = np.asarray(ids,dtype=np.int64)
        if len(ids)!=len(destination):
            raise ValueError("Invalid segmented observation destination.")
        for start in range(0,len(ids),CHUNK_ROWS):
            stop = min(len(ids),start+CHUNK_ROWS)
            self.subset(ids[start:stop]).copy_prefix_into(destination[start:stop])

    def focal_moments(self,count):
        # Preserve multiplicity and logical row order without materializing
        # the focal prefix, even across many physical observation chunks.
        from bees_native_observation_pack import compact_focal_moments
        native = compact_focal_moments(self.pools,count,self.source,self.rows)
        if native is not None:
            return native
        if len(self.pools)!=1:
            return self.subset(np.arange(count,dtype=np.int64)).focal_moments(count)
        pool = self.pools[0]
        ids = self.rows[:count]
        _,_,blocks = pool._selection(ids)
        positions = pool.positions[blocks]
        values = pool.values.detach().numpy()
        sums = np.empty((self.blocks,BLOCK),dtype=np.float64)
        squares = np.empty_like(sums)
        for col in range(BLOCK):
            x = values[blocks,col].astype(np.float64)
            sums[:,col] = np.bincount(positions,weights=x,minlength=self.blocks)
            np.square(x,out=x)
            squares[:,col] = np.bincount(positions,weights=x,minlength=self.blocks)
        mean = sums.reshape(-1)[:self.width]/count
        square_sum = squares.reshape(-1)[:self.width]
        if np.isfinite(mean).all() and np.isfinite(square_sum).all():
            return mean,np.maximum(0.,square_sum-count*mean*mean)
        return None

    def to(self, device, *, storage=None):
        if torch.device(device)==self.device:
            return self
        return self.subset(None,device,keep_metadata=True,storage=storage)

    def encoder_features(self, plan, device, ids=None):
        if ids is None:
            ids = np.arange(len(self),dtype=np.int64)
        selected = self.subset(ids,pin=torch.device(device).type=="cuda")
        return selected.encoder_features(plan,device)

    def materialize(self, device, *, non_blocking=False):
        selected = self.subset(np.arange(len(self),dtype=np.int64),
                               pin=non_blocking and torch.device(device).type=="cuda")
        return selected.materialize(device,non_blocking=non_blocking)


class _CompactRowOwner:
    """One redirectable reference per staged pool, not per observation."""

    def __init__(self, pool):
        self.pool = pool
        self.mapping = None


class CompactObservationRow:
    """Immutable CPU row reference used only in completed PPO buffers.

    The same lossless block storage supplies the fast tensor cache and the
    NumPy fallback. Materialize one row at a time when the latter needs it.
    """
    __slots__ = ("_owner", "_index")

    def __init__(self, pool, index):
        owner = pool._row_owner_ref() if pool._row_owner_ref is not None else None
        if owner is None:
            owner = _CompactRowOwner(pool)
            pool._row_owner_ref = weakref.ref(owner)
        self._owner = owner
        self._index = index

    def _resolve(self):
        pool = self._owner.pool
        mapping = self._owner.mapping
        index = self._index if mapping is None else int(mapping[self._index])
        if isinstance(pool,SegmentedCompactObservationPool):
            return pool.pools[int(pool.source[index])],int(pool.rows[index])
        return pool,index

    @property
    def pool(self):
        return self._resolve()[0]

    @property
    def index(self):
        return self._resolve()[1]

    @property
    def shape(self):
        return (self.pool.width,)

    @property
    def dtype(self):
        return np.dtype(np.float32)

    def __array__(self, dtype=None, copy=None):
        pool = self.pool
        lo, hi = pool.offsets[self.index:self.index+2]
        result = np.zeros((pool.blocks, BLOCK), dtype=np.float32)
        result[pool.positions[lo:hi]] = pool.values[lo:hi].detach().numpy()
        result = result.reshape(-1)[:pool.width]
        return result if dtype is None else result.astype(dtype, copy=False)


class _CompletedObservationTable:
    """Lazy typed row access over the same immutable blocks as PPO.

    Retain the redirectable owner rather than the original pool so a
    successful final-cache rebase can release its old block storage.
    Only vendor fallback readers construct Python observation objects.
    """
    _bees_completed_table = True

    def __init__(self, pool, extras):
        owner = pool._row_owner_ref() if pool._row_owner_ref is not None else None
        if owner is None:
            owner = _CompactRowOwner(pool)
            pool._row_owner_ref = weakref.ref(owner)
        self.owner = owner
        self.count = len(pool)
        self.width = pool.width
        self.extras = extras
        self._rows = {}

    def compact_rows(self, indices):
        result = []
        for index in indices.tolist():
            if index >= self.count:
                row = self.extras[index-self.count]
            else:
                row = self._rows.get(index)
                if row is None:
                    row = CompactObservationRow.__new__(CompactObservationRow)
                    row._owner, row._index = self.owner,index
                    self._rows[index] = row
            result.append(row)
        return result


def prepare_completed_observation_rows(source, part, *, typed=False):
    """Build exact replacement references without mutating the live buffer.

    This is model-independent work. The trainer applies the replacements
    only after critic and return evaluation have finished.
    """
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil

    pool = part["pool"]
    count = part["rows"]
    focal_key = ObsUtil.get_name_at(0)
    group_key = GroupObsUtil.get_name_at(0)
    from bees_wan_transport import TypedObservationField

    focal = source[focal_key]
    if isinstance(focal,TypedObservationField) and focal.references is not None:
        table,focal_ids,lengths = focal.references
        group_field = source[group_key]
        group_refs = (group_field.references if isinstance(group_field,TypedObservationField)
                      else None)
        next_fields = [(key,grouped,source[key]) for key,grouped in
                       ((ObsUtil.get_name_at_next(0),False),
                        (GroupObsUtil.get_name_at_next(0),True)) if key in source]
        # Only use wire IDs when every relevant nonempty field names the
        # same table. Mixed/dense fields retain the exact identity fallback.
        if (lengths is None and len(focal_ids)==count
                and (part["groups"].shape[1]==0 or
                     (group_refs is not None and group_refs[0] is table
                      and group_refs[2] is not None))
                and all((isinstance(field,TypedObservationField)
                         and field.references is not None and field.references[0] is table
                         and (field.references[2] is not None)==grouped)
                        or (grouped and not isinstance(field,TypedObservationField) and not any(field))
                        for _,grouped,field in next_fields)):
            if typed:
                # Focal samples stay distinct, group references retain their
                # exact order, and next-only rows are detached once. No
                # Python row objects or group lists are needed on this path.
                focal_indices = np.arange(count,dtype=np.int32)
                lengths_group = (group_refs[2].copy() if part["groups"].shape[1] else
                                 np.zeros(count,dtype=np.int32))
                group_indices = np.ascontiguousarray(
                    part["groups"][part["groups"]>=0],dtype=np.int32)
                plans = {focal_key:(focal_indices,None),
                         group_key:(group_indices,lengths_group)}
                # Observed full-team returns use the lean feed-forward ABI,
                # which has no shifted observation fields. The current
                # focal/group map is already authoritative; there is no
                # next-row identity remapping to perform.
                if not next_fields:
                    completed = _CompletedObservationTable(pool,[])
                    return {key:TypedObservationField(completed,indices,lengths,
                                   padding_value=source[key].padding_value)
                            for key,(indices,lengths) in plans.items()}
                wire_ids = focal_ids
                mapped = focal_indices
                if len(group_indices):
                    wire_ids = np.concatenate((wire_ids,group_refs[1]))
                    mapped = np.concatenate((mapped,group_indices))
                identities, inverse = np.unique(wire_ids,return_inverse=True)
                last = np.zeros(len(identities),dtype=np.int64)
                np.maximum.at(last,inverse,np.arange(len(inverse),dtype=np.int64))
                destinations = mapped[last]
                extras = []
                extra_indices = {}

                def remap(ids):
                    locations = np.searchsorted(identities,ids)
                    locations = np.minimum(locations,len(identities)-1)
                    valid = identities[locations]==ids
                    result = np.empty(len(ids),dtype=np.int32)
                    result[valid] = destinations[locations[valid]]
                    for identity in np.unique(ids[~valid]).tolist():
                        index = extra_indices.get(identity)
                        if index is None:
                            index = len(pool)+len(extras)
                            extra_indices[identity] = index
                            extras.append(np.array(table.row(identity),dtype=np.float32,copy=True))
                        result[ids==identity] = index
                    return result

                for key,grouped,field in next_fields:
                    if isinstance(field,TypedObservationField):
                        _,indices,lengths = field.references
                        plans[key] = (remap(indices),None if lengths is None else lengths.copy())
                    else:
                        plans[key] = (np.empty(0,dtype=np.int32),
                                      np.zeros(len(field),dtype=np.int32))
                completed = _CompletedObservationTable(pool,extras)
                return {key:TypedObservationField(completed,indices,lengths,
                               padding_value=source[key].padding_value)
                        for key,(indices,lengths) in plans.items()}
            rows = [CompactObservationRow(pool, i) for i in range(len(pool))]
            by_wire = dict(zip(focal_ids.tolist(),rows[:count]))
            packed_groups = []
            if part["groups"].shape[1]==0:
                packed_groups = [[] for _ in range(count)]
            else:
                _,group_ids,group_lengths = group_refs
                start = 0
                for n,indices in zip(group_lengths.tolist(),part["groups"]):
                    end = start+n
                    packed = [rows[int(index)] for index in indices[:n]]
                    by_wire.update(zip(group_ids[start:end].tolist(),packed))
                    packed_groups.append(packed)
                    start = end

            def wire_reference(index):
                packed = by_wire.get(index)
                if packed is None:
                    packed = np.array(table.row(index),dtype=np.float32,copy=True)
                    by_wire[index] = packed
                return packed

            replacements = {focal_key:rows[:count],group_key:packed_groups}
            for key,grouped,field in next_fields:
                if not isinstance(field,TypedObservationField):
                    replacements[key] = [[] for _ in range(len(field))]
                    continue
                _,indices,lengths = field.references
                refs = [wire_reference(index) for index in indices.tolist()]
                if not grouped:
                    replacements[key] = refs
                else:
                    groups,start = [],0
                    for n in lengths.tolist():
                        groups.append(refs[start:start+n])
                        start += n
                    replacements[key] = groups
            return replacements

    rows = [CompactObservationRow(pool, i) for i in range(len(pool))]
    by_identity = {id(value): rows[i] for i, value in enumerate(source[focal_key])}
    groups = []
    for group, indices in zip(source[group_key], part["groups"]):
        packed = [rows[int(index)] for index in indices[:len(group)]]
        by_identity.update((id(original), row) for original, row in zip(group, packed))
        groups.append(packed)

    def reference(value):
        packed = by_identity.get(id(value))
        if packed is None:
            # A final next observation may not appear in any current row.
            packed = np.array(value, dtype=np.float32, copy=True)
            by_identity[id(value)] = packed
        return packed

    replacements = {focal_key: rows[:count], group_key: groups}
    for key, grouped in ((ObsUtil.get_name_at_next(0), False),
                         (GroupObsUtil.get_name_at_next(0), True)):
        if key in source:
            replacements[key] = (
                [[reference(row) for row in group] for group in source[key]]
                if grouped else [reference(row) for row in source[key]])
    return replacements


def replace_completed_observation_rows(target, source, start, part, *, replacements=None):
    if replacements is None:
        replacements = prepare_completed_observation_rows(source, part)
    target._bees_compact_buffer_rows = True
    count = part["rows"]
    from bees_wan_transport import TypedObservationField
    for key, values in replacements.items():
        if isinstance(target[key],TypedObservationField):
            target[key] = target[key].to_stock()
        target[key][start:start+count] = values


def restore_completed_observation_rows(buffer):
    """Restore vendor ndarray fields only for the uncached optimizer path."""
    if not getattr(buffer, "_bees_compact_buffer_rows", False):
        return
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil

    from bees_wan_transport import TypedObservationField
    restored = {}

    def restore(row):
        if not isinstance(row, CompactObservationRow):
            return row
        key = (id(row.pool), row.index)
        value = restored.get(key)
        if value is None:
            value = restored[key] = np.asarray(row)
        return value

    # Restore each unique row once, preserving shared group/next references.
    # The dictionary adds references, not a second copy of the dense arrays.
    for key, grouped in ((ObsUtil.get_name_at(0), False),
                         (GroupObsUtil.get_name_at(0), True),
                         (ObsUtil.get_name_at_next(0), False),
                         (GroupObsUtil.get_name_at_next(0), True)):
        if key in buffer:
            field = buffer[key]
            if isinstance(field,TypedObservationField):
                field = buffer[key] = field.to_stock()
            for index, row in enumerate(field):
                field[index] = [restore(value) for value in row] if grouped else restore(row)
    buffer._bees_compact_buffer_rows = False


# Wire identities are assigned once per admitted table. Never use id(table)
# as a persistent integer key: Python may recycle it after a frame is freed.
import threading as _identity_threading
_wire_identity_lock = _identity_threading.Lock()
_next_wire_identity = 0


def wire_observation_identities(table, row_ids):
    """Lossless upload-scoped row identities, independent of wire lifetime."""
    global _next_wire_identity
    with _wire_identity_lock:
        base = getattr(table,"_bees_wire_identity_base",None)
        if base is None:
            base = _next_wire_identity
            _next_wire_identity += len(table.offsets)-1
            if _next_wire_identity>np.iinfo(np.int64).max:
                raise RuntimeError("Observation identity space exhausted.")
            table._bees_wire_identity_base = base
    return np.asarray(row_ids,dtype=np.int64)+base


def indexed_wire_observation_union(parts):
    """Vectorized exact row interning for immutable typed uploads.

    Retain every focal sample, map group observations to the first matching
    focal identity or a unique extra, and never compare or hash the float
    payload. Distinct wire tables are deliberately independent identities.
    Unindexed legacy parts retain their separate content-based path.
    """
    typed = [i for i,part in enumerate(parts)
             if part.get("wire_identities") is not None]
    focal_ends = np.cumsum([0,*[part["rows"] for part in parts]],dtype=np.int64)
    size = int(focal_ends[-1])
    if not typed or all(parts[i]["groups"].shape[1]==0 and
                        len(parts[i]["pool"])==parts[i]["rows"] for i in typed):
        # Focal samples must remain distinct. With no typed group rows,
        # sorting the complete update's wire identities cannot remove
        # anything, and no group lookup needs a cross-trajectory remap.
        return {},[],size
    # Independently completed cohorts cannot acquire new focal representatives
    # or share extras. Keep their maps even if some other upload was split or
    # overlaps a second cohort. Only the unresolved ranges need re-interning.
    independent = []
    if any(parts[i].get("_bees_wire_focal_map") is not None for i in typed):
        ranges = []
        for i in typed:
            part = parts[i]
            ids = part["wire_identities"]
            if not len(ids):
                continue
            bounds = part.get("_bees_wire_range")
            lo,hi = bounds if bounds is not None else (int(ids.min()),int(ids.max()))
            ranges.append((lo,hi,i))
        ranges.sort()
        prior_end = -1
        for j,(lo,hi,i) in enumerate(ranges):
            if (lo>prior_end and (j+1==len(ranges) or hi<ranges[j+1][0])
                    and parts[i].get("_bees_wire_focal_map") is not None):
                independent.append(i)
            prior_end = max(prior_end,hi)
        if independent:
            independent.sort()
            retained = set(independent)
            typed = [i for i in typed if i not in retained]
    maps,extras,next_row = {},[],size
    if typed:
        arrays = [parts[i]["wire_identities"] for i in typed]
        ends = np.cumsum([0,*map(len,arrays)],dtype=np.int64)
        identities = np.concatenate(arrays)
        # Consecutive native uploads allocate contiguous integer identities.
        # A bounded direct map avoids sorting every observation at freeze.
        # Delayed or sparse uploads retain the exact sorted reference path.
        base = int(identities.min()) if len(identities) else 0
        span = int(identities.max())-base+1 if len(identities) else 0
        dense = len(identities)>=65536 and span<=min(2*len(identities),2*1024**2)
        native_result = None
        if dense:
            from bees_native_observation_pack import dense_wire_union
            native_result = dense_wire_union(
                identities,ends,np.asarray([parts[i]["rows"] for i in typed],dtype=np.int64),
                focal_ends[typed],base,span,size)
        if native_result is not None:
            resolved,sources = native_result
        else:
            if dense:
                identities -= base
                inverse = identities
                mapping = np.full(span,size,dtype=np.int64)
            else:
                _,first,inverse = np.unique(identities,return_index=True,return_inverse=True)
                mapping = np.full(len(first),size,dtype=np.int64)
            for j,i in enumerate(typed):
                lo = int(ends[j])
                count = parts[i]["rows"]
                np.minimum.at(mapping,inverse[lo:lo+count],
                              np.arange(focal_ends[i],focal_ends[i+1],dtype=np.int64))
            if dense:
                # Only group identities without a focal representative need extras.
                # Their first occurrence fixes the exact original source order.
                positions = np.flatnonzero(mapping[inverse]==size)
                first = np.full(span,len(inverse),dtype=np.int64)
                np.minimum.at(first,inverse[positions],positions)
                sources = positions[first[inverse[positions]]==positions]
                missing = inverse[sources]
            else:
                missing = np.flatnonzero(mapping==size)
                missing = missing[np.argsort(first[missing])]
                sources = first[missing]
            mapping[missing] = size+np.arange(len(missing),dtype=np.int64)
            resolved = mapping[inverse]
        cuts = np.searchsorted(sources,ends)
        for j,i in enumerate(typed):
            lo,hi = int(ends[j]),int(ends[j+1])
            maps[i] = resolved[lo:hi]
            rows = sources[cuts[j]:cuts[j+1]]-lo
            if len(rows):
                extras.append((i,rows))
        next_row += len(sources)
    for i in independent:
        part = parts[i]
        rows = part["rows"]
        total = len(part["wire_identities"])
        mapping = np.empty(total,dtype=np.int64)
        mapping[:rows] = part["_bees_wire_focal_map"]+focal_ends[i]
        if total>rows:
            mapping[rows:] = np.arange(next_row,next_row+total-rows,dtype=np.int64)
            extras.append((i,np.arange(rows,total,dtype=np.int64)))
            next_row += total-rows
        maps[i] = mapping
    if independent and typed and extras:
        # Independent and unresolved extras were assigned separately.
        # Restore the original FIFO source order, without revisiting any
        # observation payload or changing the focal representatives.
        extras.sort(key=lambda entry:entry[0])
        remap = np.empty(next_row-size,dtype=np.int64)
        cursor = size
        for i,rows in extras:
            remap[maps[i][rows]-size] = np.arange(cursor,cursor+len(rows),dtype=np.int64)
            cursor += len(rows)
        for mapping in maps.values():
            extra = mapping>=size
            mapping[extra] = remap[mapping[extra]-size]
    return maps,extras,next_row


def complete_native_observation_cohorts(parts):
    """Reuse a shared numerical cohort only if its original FIFO parts survive."""
    result = []
    i = 0
    while i < len(parts):
        marker = parts[i].get("_bees_native_cohort")
        if marker is not None:
            merged, position, length = marker
            if (position == 0 and i + length <= len(parts)
                    and all((entry := parts[i+j].get("_bees_native_cohort")) is not None
                            and entry[0] is merged and entry[1] == j
                            for j in range(length))):
                result.append(merged)
                i += length
                continue
        result.append(parts[i])
        i += 1
    return result


def _compact_feature_counts(presence, rows):
    """Count exact consumed feature scalars once for memory admission."""
    from bees_mlagents_structured_policy import (
        _NORMALIZED_FIXED_RANGES, SELF_WEAPON_SIZE, BEES_WEAPON_SLOTS,
        PARENT_SIZE, ALLY_SIZE, ENEMY_SIZE, MINING_SIZE,
        MAP_OBJECT_SIZE, COLLISION_SIZE,
    )
    if presence is None:
        return
    counts = np.full(rows, sum(size for _, size in _NORMALIZED_FIXED_RANGES)
                     + SELF_WEAPON_SIZE * BEES_WEAPON_SLOTS + 1, dtype=np.int32)
    widths = {
        "parent": PARENT_SIZE, "allies": ALLY_SIZE, "enemies": ENEMY_SIZE,
        "mining": MINING_SIZE, "map_objects": MAP_OBJECT_SIZE, "collisions": COLLISION_SIZE,
    }
    for name, width in widths.items():
        counts += presence[name].sum(axis=1, dtype=np.int32) * width
    return counts


class _NativeObservationAssembly:
    """Write the final focal-first metadata while immutable FIFO cohorts arrive.

    Physical observation blocks remain in their original upload storage. Only
    extra rows and overlapping wire-identity ranges need final reconciliation.
    """
    def __init__(self, focal_capacity):
        self.focal_capacity = focal_capacity
        self.rows = self.extra_bound = 0
        self.physical, self.owners, self.remaps = [], {}, {}
        self.columns, self.focal_columns = {}, {}
        self.groups = np.empty((0, 0), dtype=np.int32)
        self.records = []
        self.limits = {}
        self.weapons = True

    @staticmethod
    def _reserve(columns, templates, capacity, used):
        for name, template in templates.items():
            old = columns.get(name)
            shape = (capacity, *template.shape[1:])
            if old is not None and old.shape[1:] != shape[1:]:
                raise RuntimeError("Native observation metadata width changed.")
            if old is None or len(old) < capacity:
                array = np.empty(shape, dtype=template.dtype)
                if old is not None:
                    array[:used] = old[:used]
                columns[name] = array

    def _register_pool(self, pool):
        def register(physical):
            index = self.owners.get(id(physical))
            if index is None:
                index = len(self.physical)
                self.owners[id(physical)] = index
                self.physical.append(physical)
            return index
        if not isinstance(pool, SegmentedCompactObservationPool):
            return register(pool)
        key = id(pool.pools)
        mapping = self.remaps.get(key)
        if mapping is None:
            mapping = np.asarray([register(p) for p in pool.pools], dtype=np.int32)
            self.remaps[key] = mapping
        return mapping

    def _write_rows(self, part, owner, selected, start, stop):
        pool = part["pool"]
        columns = self.columns
        if isinstance(pool, SegmentedCompactObservationPool):
            columns["source"][start:stop] = owner[pool.source[selected]]
            columns["rows"][start:stop] = pool.rows[selected]
        else:
            columns["source"][start:stop] = owner
            columns["rows"][start:stop] = (np.arange(selected.start, selected.stop, dtype=np.int32)
                                            if isinstance(selected, slice) else selected)
        offsets = columns["offsets"]
        if isinstance(selected, slice):
            lo, hi = selected.start, selected.stop
            offsets[start+1:stop+1] = pool.offsets[lo+1:hi+1]
            offsets[start+1:stop+1] += offsets[start] - pool.offsets[lo]
        else:
            np.cumsum(pool.offsets[selected+1]-pool.offsets[selected],
                      out=offsets[start+1:stop+1])
            offsets[start+1:stop+1] += offsets[start]
        presence = {name: mask[selected] for name, mask in part["presence"].items()}
        for name, mask in presence.items():
            columns[("presence", name)][start:stop] = mask
        columns["feature_counts"][start:stop] = _compact_feature_counts(presence, stop-start)
        if self.weapons:
            for name, ids in part["weapon_ids"].items():
                np.take(part["weapon_mapping"], ids[selected],
                        out=columns[("weapon", name)][start:stop], mode="wrap")

    def append(self, parts, *, weapons):
        if not parts:
            return
        start = self.rows
        end = start + sum(part["rows"] for part in parts)
        self.extra_bound += sum(len(part["pool"])-part["rows"] for part in parts)
        self.focal_capacity = max(end, self.focal_capacity)
        # Reserve the eventual extra tail before freezing, so even an
        # overflowing final trajectory cannot require a full focal re-copy.
        required = self.focal_capacity + self.extra_bound
        old = len(self.columns.get("rows", ()))
        capacity = max(required, old + old//4) if required > old else old
        self.weapons = self.weapons and weapons
        if not self.weapons:
            for key in tuple(self.columns):
                if isinstance(key, tuple) and key[0] == "weapon":
                    del self.columns[key]
        first = parts[0]
        templates = {"source": np.empty(0, dtype=np.int32),
                     "rows": np.empty(0, dtype=np.int32),
                     "feature_counts": np.empty(0, dtype=np.int32)}
        templates.update({("presence", name): mask for name, mask in first["presence"].items()})
        if self.weapons:
            templates.update({("weapon", name): ids for name, ids in first["weapon_ids"].items()})
        self._reserve(self.columns, templates, capacity, start)
        self._reserve(self.columns, {"offsets": np.empty(0, dtype=np.int64)}, capacity+1, start+1)
        self.columns["offsets"][0] = 0
        self._reserve(self.focal_columns, {name:first[name] for name in ("movement", "faction")},
                      self.focal_capacity, start)
        width = max(self.groups.shape[0], max(part["groups"].shape[1] for part in parts))
        if self.groups.shape != (width, self.focal_capacity):
            groups = np.empty((width, self.focal_capacity), dtype=np.int32)
            groups[:self.groups.shape[0], :start] = self.groups[:, :start]
            groups[self.groups.shape[0]:, :start] = -1
            self.groups = groups
        for part in parts:
            count = part["rows"]
            stop = start+count
            owner = self._register_pool(part["pool"])
            self._write_rows(part, owner, slice(0, count), start, stop)
            for name, column in self.focal_columns.items():
                column[start:stop] = part[name]
            for name, limit in part["limits"].items():
                self.limits[name] = max(self.limits.get(name, 0), limit)
            ids = part.get("wire_identities")
            bounds = None if ids is None else part.get("_bees_wire_range")
            if ids is not None and bounds is None:
                bounds = (int(ids.min()), int(ids.max()))
            local = part["groups"]
            self.groups[:, start:stop] = -1
            extra_rows = np.empty(0, dtype=np.int64)
            extra_refs = None
            if local.shape[1]:
                valid = local >= 0
                if part.get("_bees_wire_focal_map") is not None:
                    # Completed native cohorts already contain the exact
                    # local canonical group IDs. No second interning pass.
                    mapped = local[valid]
                    extra_rows = np.arange(count, len(part["pool"]), dtype=np.int64)
                else:
                    maps, extras, _ = indexed_wire_observation_union([part])
                    mapped = maps[0][local[valid]]
                    if extras:
                        extra_rows = extras[0][1]
                dest = self.groups[:local.shape[1], start:stop].T
                dest[valid] = np.where(mapped < count, mapped+start, mapped-count)
                if len(extra_rows):
                    rr, cc = np.nonzero(valid)
                    extra = mapped >= count
                    extra_refs = (cc[extra], rr[extra]+start, mapped[extra]-count)
            self.records.append((part, start, owner, bounds, extra_rows, extra_refs))
            start = stop
        self.rows = end

    def finish(self, registered):
        # Only intersecting wire ranges can share a future focal representative.
        # Resolve those components separately, retaining FIFO focal and extra IDs.
        ranges = (sorted((record[3][0], record[3][1], i)
                         for i, record in enumerate(self.records) if record[3] is not None)
                  if self.groups.shape[0] else [])
        components, end = [], -1
        for lo, hi, i in ranges:
            if lo > end:
                components.append([])
                end = hi
            else:
                end = max(end, hi)
            components[-1].append(i)
        extras = [record[4] for record in self.records]
        overlaps, affected = [], set()
        for component in components:
            if len(component) < 2:
                continue
            component.sort()
            parts = [self.records[i][0] for i in component]
            if not any(part["groups"].shape[1] for part in parts):
                continue
            maps, selected, total = indexed_wire_observation_union(parts)
            focal = sum(part["rows"] for part in parts)
            for i in component:
                extras[i] = np.empty(0, dtype=np.int64)
            for j, rows in selected:
                extras[component[j]] = rows
            overlaps.append((component, maps, focal, total, selected))
            affected.update(component)
        cursor = self.rows
        extra_starts = []
        for i, ((part, start, owner, _, _, refs), rows) in enumerate(zip(self.records, extras)):
            extra_starts.append(cursor)
            if len(rows):
                stop = cursor+len(rows)
                self._write_rows(part, owner, rows, cursor, stop)
                if i not in affected and refs is not None:
                    cols, focal_rows, local = refs
                    self.groups[cols, focal_rows] = cursor+local
                cursor = stop
        for component, maps, focal, total, selected in overlaps:
            translated = np.empty(total, dtype=np.int64)
            offset = 0
            for i in component:
                part, start, *_ = self.records[i]
                count = part["rows"]
                translated[offset:offset+count] = np.arange(start, start+count, dtype=np.int64)
                offset += count
            for j, rows in selected:
                base = extra_starts[component[j]]
                translated[maps[j][rows]] = np.arange(base, base+len(rows), dtype=np.int64)
            for j, i in enumerate(component):
                part, start, *_ = self.records[i]
                local = part["groups"]
                if local.shape[1]:
                    dest = self.groups[:local.shape[1], start:start+part["rows"]].T
                    valid = local >= 0
                    dest[valid] = translated[maps[j][local[valid]]]
        columns = self.columns
        pool = SegmentedCompactObservationPool.__new__(SegmentedCompactObservationPool)
        pool.pools = tuple(self.physical)
        pool.width = self.records[0][0]["pool"].width
        pool.blocks = pool.pools[0].blocks
        pool.source, pool.rows = columns["source"][:cursor], columns["rows"][:cursor]
        pool.offsets = columns["offsets"][:cursor+1]
        pool.feature_counts = columns["feature_counts"][:cursor]
        pool.weapon_index = None
        pool._row_owner_ref = None
        presence = {name:columns[("presence", name)][:cursor, :self.limits.get(name, mask.shape[1])]
                    for name, mask in self.records[0][0]["presence"].items()}
        if self.weapons:
            from bees_mlagents_structured_policy import ENTITY_WEAPON_COUNT
            ids = {name:columns[("weapon", name)][:cursor, :self.limits.get(name, value.shape[1])]
                   for name, value in self.records[0][0]["weapon_ids"].items()}
            active = np.asarray(registered.weapon_active, dtype=np.bool_).reshape(-1, ENTITY_WEAPON_COUNT)
            pool.weapon_index = WeaponSetIndex(ids, active)
        return {"pool":pool, "presence":presence, "groups":self.groups[:, :self.rows].T,
                "limits":self.limits, **{name:value[:self.rows] for name, value in self.focal_columns.items()}}


class PreparedObservationChunks:
    """CPU-only compact observation staging for a growing, unshuffled buffer.

    Each chunk contains its focal rows first and locally interned group rows
    afterwards. Cross-chunk interning uses exact compact bit keys; the final
    pool retains every focal row in original order, including duplicates.
    """
    def __init__(self, *, defer_registration=False, focal_capacity=0):
        self.defer_registration = defer_registration
        self._assembly = _NativeObservationAssembly(focal_capacity) if focal_capacity else None
        self.chunks = []
        self.candidates = {}
        self.canonical = []
        self.canonical_keys = []
        self.focal = []
        self.rows = 0
        self.nbytes = 0
        self.weapon_keys = {}
        self.weapon_active = []
        self.weapon_metadata_bytes = 0
        self._weapon_mapping_cache = {}
        self._physical_pools = set()
        self._physical_pool_groups = set()

    @staticmethod
    def fingerprints(pool, *, table=None, row_ids=None):
        import hashlib
        values = pool.values.detach().numpy()
        result = []
        cached = None
        if table is not None and row_ids is not None and len(row_ids)==len(pool):
            # A wire table spans all trajectories in one upload. The same
            # verified observation ID always packs to the same exact block
            # bytes, even when it appears in another ship's group. Share
            # immutable digests across preparation tasks. Concurrent cache
            # misses may hash the same row, but publish identical bytes.
            cached = getattr(table,"_block_fingerprints",None)
            if cached is None:
                cached = table.__dict__.setdefault(
                    "_block_fingerprints",[None]*(len(table.offsets)-1))
            row_ids = row_ids.tolist()
        for index,(lo,hi) in enumerate(zip(pool.offsets[:-1],pool.offsets[1:])):
            identity = row_ids[index] if cached is not None else None
            key = cached[identity] if cached is not None else None
            if key is None:
                digest = hashlib.blake2b(digest_size=16)
                digest.update(pool.positions[lo:hi].view(np.uint8))
                digest.update(values[lo:hi].view(np.uint8).reshape(-1))
                key = digest.digest()
                if cached is not None:
                    cached[identity] = key
            result.append(key)
        return result

    @staticmethod
    def _equal(first, i, second, j):
        a,b = first.offsets[i:i+2]
        c,d = second.offsets[j:j+2]
        return (b-a == d-c and
                np.array_equal(first.positions[a:b], second.positions[c:d]) and
                np.array_equal(first.values[a:b].numpy().view(np.uint32),
                               second.values[c:d].numpy().view(np.uint32)))

    def registered(self):
        """Build the indexes once, without modifying the staged source parts."""
        if not self.defer_registration:
            return self
        result = PreparedObservationChunks()
        result.append_many([dict(part) for part in self.chunks])
        return result

    def append_many(self, chunks):
        """Register native indexed parts together without rebuilding rows."""
        if not chunks:
            return
        if self.defer_registration:
            self.chunks.extend(chunks)
            self.rows += sum(part["rows"] for part in chunks)
            return
        if not all((len(part["pool"]) == part["rows"] if part["groups"].shape[1] == 0
                    else part.get("wire_identities") is not None) for part in chunks):
            for part in chunks:
                self.append(part)
            return
        # Indexed parts have no incremental canonical-row dependency.
        self.chunks.extend(chunks)
        for part in chunks:
            part.pop("fingerprints")
            part["canonical"] = None
            self._account_chunk(part, None)
        self.rows += sum(part["rows"] for part in chunks)
        if self._assembly is not None:
            try:
                self._assembly.append(chunks, weapons=self.weapon_keys is not None)
            except MemoryError:
                # Preserve exact chunks when optional incremental storage
                # cannot fit; malformed metadata must fail, not hide here.
                print("[Bees PPO compact] incremental assembly exhausted memory; using fallback",flush=True)
                self._assembly = None

    def append(self, chunk):
        if self.defer_registration:
            self.chunks.append(chunk)
            self.rows += chunk["rows"]
            return
        # Non-indexed content interning retains the reference implementation.
        self._assembly = None
        pool = chunk["pool"]
        index = len(self.chunks)
        self.chunks.append(chunk)
        fingerprints = chunk.pop("fingerprints")
        if chunk["groups"].shape[1] == 0:
            # Duel samples have no teammate rows. Focal rows must always
            # remain distinct PPO samples, so hashing and interning them
            # cannot reduce this chunk. Later fleet chunks can maintain
            # their own canonical rows without changing any values.
            if len(pool) != chunk["rows"]:
                raise RuntimeError("Unexpected extra observations in a focal-only chunk.")
            ids = None
        elif chunk.get("wire_identities") is not None:
            # Global vectorized interning is performed once at freeze, not
            # one Python dictionary operation per row on the trainer thread.
            ids = None
        else:
            ids = np.empty(len(pool), dtype=np.int64)
            for row,key in enumerate(fingerprints):
                candidates = self.candidates.setdefault(key, [])
                identity = None
                for candidate in candidates:
                    prior_chunk, prior_row = self.canonical[candidate]
                    # The exact same cached digest object is shared only
                    # by the same immutable wire row. Equal digests from
                    # distinct rows still require bitwise comparison.
                    if (key is self.canonical_keys[candidate] or
                            self._equal(self.chunks[prior_chunk]["pool"],prior_row,pool,row)):
                        identity = candidate
                        break
                if identity is None:
                    identity = len(self.canonical)
                    self.canonical.append((index,row))
                    self.canonical_keys.append(key)
                    self.focal.append(-1)
                    candidates.append(identity)
                ids[row] = identity
                if row < chunk["rows"] and self.focal[identity] < 0:
                    self.focal[identity] = self.rows+row
        chunk["canonical"] = ids
        self.rows += chunk["rows"]
        self._account_chunk(chunk, ids)

    def _account_chunk(self, chunk, ids):
        pool = chunk["pool"]
        storage_bytes = 0
        segmented = isinstance(pool,SegmentedCompactObservationPool)
        physical_pools = pool.pools if segmented else (pool,)
        # A whole upload can supply many trajectories. Charge physical
        # bytes once per shared group rather than visiting every physical
        # backing for every trajectory. self.chunks keeps those tuples alive.
        if not segmented or id(physical_pools) not in self._physical_pool_groups:
            for physical in physical_pools:
                if id(physical) not in self._physical_pools:
                    self._physical_pools.add(id(physical))
                    storage_bytes += physical.nbytes
            if segmented:
                self._physical_pool_groups.add(id(physical_pools))
        if segmented:
            storage_bytes += pool.source.nbytes+pool.rows.nbytes+pool.offsets.nbytes
        self.nbytes += (storage_bytes + chunk["groups"].nbytes
                        + sum(mask.nbytes for mask in chunk["presence"].values())
                        + chunk["movement"].nbytes + chunk["faction"].nbytes
                        + (ids.nbytes + len(pool)*256 if ids is not None else 0)
                        + (chunk["wire_identities"].nbytes
                           if chunk.get("wire_identities") is not None else 0))
        weapons = chunk.pop("weapons")
        if self.weapon_keys is not None and weapons is not None:
            # Intern exact occupied weapon-set bit keys during ingestion,
            # so repeated sets across trajectories still share one ID.
            # Bound the extra CPU metadata independently of packed rows.
            cached = self._weapon_mapping_cache.get(id(weapons.keys))
            if cached is not None:
                mapping = cached[1]
            else:
                # Reserve the final entry for the absent-slot sentinel (-1).
                mapping = np.empty(len(weapons.active)+1,dtype=np.int32)
                mapping[-1] = -1
                for i,key in enumerate(weapons.keys):
                    key = bytes(key)
                    identity = self.weapon_keys.get(key)
                    if identity is None:
                        identity = len(self.weapon_active)
                        self.weapon_keys[key] = identity
                        self.weapon_active.append(weapons.active[i].copy())
                        self.weapon_metadata_bytes += len(key)+160
                    mapping[i] = identity
                if getattr(weapons,"shared_keys",False):
                    # Retain the key object to prevent Python ID reuse.
                    self._weapon_mapping_cache[id(weapons.keys)] = (weapons.keys,mapping)
                    self.weapon_metadata_bytes += weapons.keys.nbytes+mapping.nbytes
                else:
                    self.weapon_metadata_bytes += mapping.nbytes
            # Retain local IDs. Map directly into the final cache instead
            # of rewriting each source array and then copying it again.
            self.weapon_metadata_bytes += sum(ids.nbytes for ids in weapons.ids.values())
            chunk["weapon_ids"] = weapons.ids
            chunk["weapon_mapping"] = mapping
            if self.weapon_metadata_bytes > 256*1024**2:
                self._drop_weapons()
        elif self.weapon_keys is not None:
            self._drop_weapons()

    def _drop_weapons(self):
        self.weapon_keys = None
        self.weapon_active.clear()
        self._weapon_mapping_cache.clear()
        self.weapon_metadata_bytes = 0
        for chunk in self.chunks:
            chunk.pop("weapon_ids",None)
            chunk.pop("weapon_mapping",None)

    def finish_segmented(self):
        # Native staging has already constructed the shared upload row
        # maps. Reconcile only the surviving cohort boundaries.
        if self.defer_registration:
            parts = complete_native_observation_cohorts(self.chunks)
            registered = PreparedObservationChunks(focal_capacity=self.rows)
            registered.append_many([dict(part) for part in parts])
            return registered.finish(segmented=True)
        return self.finish(segmented=True)

    @staticmethod
    def segmented_from_parts(parts, *, limits=None):
        """Retain the original blocks; assemble only narrow row metadata."""
        if not parts:
            return None
        pools = [part["pool"] for part in parts]
        total = sum(map(len,pools))
        offsets = np.empty(total+1,dtype=np.int64)
        offsets[0] = 0
        selections = []
        limits = (limits if limits is not None else
                  {name:max(part["limits"][name] for part in parts)
                   for name in parts[0]["limits"]})
        presence = {name:np.empty((total,limits.get(name,mask.shape[1])),dtype=mask.dtype)
                    for name,mask in parts[0]["presence"].items()}
        maximum = max(part["groups"].shape[1] for part in parts)
        focal_count = sum(part["rows"] for part in parts)
        groups = np.full((focal_count,maximum),-1,dtype=np.int32)
        focal,extra = 0,focal_count
        for index,part in enumerate(parts):
            count = part["rows"]
            pool = part["pool"]
            tail = len(pool)-count
            for first,last,lo,hi in ((focal,focal+count,0,count),
                                     (extra,extra+tail,count,len(pool))):
                if last>first:
                    selections.append((index,np.arange(lo,hi,dtype=np.int32),first))
                    # Store the local cumulative offsets. Their absolute
                    # bases are established in final row order below.
                    offsets[first+1:last+1] = pool.offsets[lo+1:hi+1]-pool.offsets[lo]
                for name,mask in presence.items():
                    mask[first:last] = part["presence"][name][lo:hi,:mask.shape[1]]
            local = part["groups"]
            valid = local>=0
            dest = groups[focal:focal+count,:local.shape[1]]
            ids = local[valid]
            dest[valid] = np.where(ids<count,ids+focal,ids-count+extra)
            focal += count
            extra += tail
        selections.sort(key=lambda selection:selection[2])
        for _,rows,first in selections:
            offsets[first+1:first+len(rows)+1] += offsets[first]
        pool = SegmentedCompactObservationPool.from_selections(pools,selections,offsets)
        pool.prepare_feature_counts(presence)
        return {"pool":pool,"presence":presence,"groups":groups,"limits":limits,
                "movement":np.concatenate([part["movement"] for part in parts]),
                "faction":np.concatenate([part["faction"] for part in parts])}

    def finish(self, *, segmented=False):
        """Assemble the logical pool, optionally retaining existing block storage."""
        if self.defer_registration:
            return self.registered().finish(segmented=segmented)
        if not self.chunks:
            return None
        # Logical trajectory views already share physical storage. Keep
        # their final union indexed, including on the CPU fallback.
        segmented = segmented or any(isinstance(p["pool"],SegmentedCompactObservationPool)
                                     for p in self.chunks)
        if segmented and self._assembly is not None:
            if self._assembly.rows != self.rows:
                raise RuntimeError("Incremental observation assembly has incomplete FIFO coverage.")
            return self._assembly.finish(self)
        # All focal rows remain distinct PPO samples. Interned group rows
        # resolve to the first equal focal row if present, otherwise an extra.
        remap = np.asarray(self.focal, dtype=np.int64)
        extras = [[] for _ in self.chunks]
        wire_maps,wire_extras,next_row = indexed_wire_observation_union(self.chunks)
        # Order extras by backing chunk so block copies are vectorized.
        # Only unmatched canonical observations need an extra row.
        # Do not iterate the potentially much larger set already resolved
        # to a focal sample in Python.
        for identity in np.flatnonzero(remap < 0):
            chunk,row = self.canonical[identity]
            extras[chunk].append((identity,row))
        selections = [(chunk,np.arange(part["rows"],dtype=np.int64))
                      for chunk,part in enumerate(self.chunks)]
        selections.extend(wire_extras)
        for chunk,items in enumerate(extras):
            if items:
                identities,rows = np.asarray(items,dtype=np.int64).T
                remap[identities] = np.arange(next_row,next_row+len(rows),dtype=np.int64)
                next_row += len(rows)
                selections.append((chunk,rows))

        width = self.chunks[0]["pool"].width
        def contiguous(rows):
            # Selections are ordered and contain no duplicate row IDs.
            return bool(len(rows) and rows[-1]-rows[0] == len(rows)-1)

        # Assemble final row offsets directly, without first concatenating
        # a second count array or gathering the focal prefixes by index.
        offsets = np.empty(next_row+1,dtype=np.int64)
        offsets[0] = 0
        row_cursor = 0
        for i,rows in selections:
            source = self.chunks[i]["pool"].offsets
            end = row_cursor+len(rows)
            if contiguous(rows):
                lo,hi = int(rows[0]),int(rows[-1])+1
                offsets[row_cursor+1:end+1] = source[lo+1:hi+1]
                offsets[row_cursor+1:end+1] += offsets[row_cursor]-source[lo]
            else:
                counts = source[rows+1]-source[rows]
                np.cumsum(counts,out=offsets[row_cursor+1:end+1])
                offsets[row_cursor+1:end+1] += offsets[row_cursor]
            row_cursor = end
        if not segmented:
            positions = np.empty(int(offsets[-1]),dtype=np.uint16)
            values = np.empty((len(positions)+1,BLOCK),dtype=np.float32)
            values[-1].fill(0)
        limits = {name:max(part["limits"][name] for part in self.chunks)
                  for name in self.chunks[0]["limits"]}
        # Allocate exactly the final slot prefixes. Previously every chunk
        # contributed a full-width gathered mask before a second wide
        # concatenation and a final narrow contiguous copy.
        presence = {name:np.empty((next_row,limits.get(name,mask.shape[1])),dtype=mask.dtype)
                    for name,mask in self.chunks[0]["presence"].items()}
        weapon_ids = {}
        if self.weapon_keys is not None:
            weapon_ids = {name:np.empty((next_row,limits.get(name,ids.shape[1])),dtype=ids.dtype)
                          for name,ids in self.chunks[0]["weapon_ids"].items()}
        # Prefix offsets already establish disjoint destination ranges.
        # Copy large native arrays in parallel, bounded by the actual job
        # CPU lease. Noncontiguous extras retain serial gathering to bound RAM.
        copies = []
        row_cursor = 0
        for i,rows in selections:
            copies.append((i,rows,row_cursor))
            row_cursor += len(rows)

        def copy_rows(work):
            for i,rows,row_cursor in work:
                part = self.chunks[i]
                pool = part["pool"]
                row_end = row_cursor+len(rows)
                row_selection = (slice(int(rows[0]),int(rows[-1])+1)
                                 if contiguous(rows) else rows)
                if not segmented:
                    cursor,end = int(offsets[row_cursor]),int(offsets[row_end])
                    if isinstance(row_selection,slice):
                        selected = slice(int(pool.offsets[row_selection.start]),
                                         int(pool.offsets[row_selection.stop]))
                    else:
                        _,_,selected = pool._selection(rows)
                    positions[cursor:end] = pool.positions[selected]
                    values[cursor:end] = pool.values.numpy()[selected]
                for name,dest in presence.items():
                    dest[row_cursor:row_end] = part["presence"][name][row_selection,:dest.shape[1]]
                for name,dest in weapon_ids.items():
                    local = part["weapon_ids"][name][row_selection,:dest.shape[1]]
                    np.take(part["weapon_mapping"], local,
                            out=dest[row_cursor:row_end], mode="wrap")

        # Both focal prefixes and contiguous group-only ranges are direct
        # copies. They can share the bounded worker pool without allocating
        # any gathered feature matrix. Keep scattered extras serial.
        direct_copies = [work for work in copies if contiguous(work[1])]
        scattered_copies = [work for work in copies if not contiguous(work[1])]
        workers = 1
        available = None
        if not segmented and values.nbytes>=64*1024**2 and len(direct_copies)>1:
            from bees_runtime_capacity import cpu_and_memory
            cpus,available = cpu_and_memory()
            workers = min(4,cpus//4,len(direct_copies))
        if workers>1 and available is not None and available>=256*1024**2:
            from bees_runtime_capacity import PocaExecutor
            # Interleave trajectory chunks to balance independent copies;
            # no worker writes the same row or packed-block range.
            with PocaExecutor() as executor:
                pending = [executor.submit(copy_rows,direct_copies[i::workers])
                           for i in range(1,workers)]
                copy_rows(direct_copies[::workers])
                for future in pending:
                    future.result()
        else:
            copy_rows(direct_copies)
        copy_rows(scattered_copies)
        pool = (SegmentedCompactObservationPool.from_selections(
                    [part["pool"] for part in self.chunks],copies,offsets)
                if segmented else
                CompactObservationPool(width,offsets,positions,torch.from_numpy(values)))
        pool.prepare_feature_counts(presence)

        if self.weapon_keys is not None:
            from bees_mlagents_structured_policy import ENTITY_WEAPON_COUNT
            active = np.asarray(self.weapon_active,dtype=np.bool_).reshape(-1,ENTITY_WEAPON_COUNT)
            pool.weapon_index = WeaponSetIndex(weapon_ids,active)

        maximum = max(part["groups"].shape[1] for part in self.chunks)
        groups = np.full((self.rows,maximum),-1,dtype=np.int32)
        if maximum:
            start = 0
            for i,part in enumerate(self.chunks):
                local = part["groups"]
                if local.shape[1]:
                    dest = groups[start:start+part["rows"],:local.shape[1]]
                    valid = local>=0
                    if i in wire_maps:
                        dest[valid] = wire_maps[i][local[valid]]
                    elif part["canonical"] is not None:
                        dest[valid] = remap[part["canonical"][local[valid]]]
                start += part["rows"]
        # The frozen buffer still owns references into each original pool.
        # Preserve an exact row map so it can use the combined pool too,
        # including its stock fallback and next-observation fields.
        result = {"pool":pool,"presence":presence,"groups":groups,"limits":limits,
                  "movement":np.concatenate([part["movement"] for part in self.chunks]),
                  "faction":np.concatenate([part["faction"] for part in self.chunks])}
        if segmented:
            return result
        row_maps = {}
        start = 0
        for i,part in enumerate(self.chunks):
            focal_rows = np.arange(start,start+part["rows"],dtype=np.int64)
            if i in wire_maps:
                mapping = wire_maps[i].copy()
                mapping[:part["rows"]] = focal_rows
            elif part["canonical"] is None:
                mapping = focal_rows
            else:
                mapping = remap[part["canonical"]].copy()
                mapping[:part["rows"]] = focal_rows
            row_maps[id(part["pool"])] = mapping
            start += part["rows"]
        result["row_maps"] = row_maps
        return result


def rebase_completed_observation_rows(buffer, pool, row_maps, *, source_pools=None):
    """Share one compact pool with the cache without expanding any rows.

    Only references into known source pools are replaced. Unmatched bootstrap
    tails and other fallback observations retain their exact original values.
    """
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil

    if not getattr(buffer,"_bees_compact_buffer_rows",False):
        return
    if source_pools is not None:
        # Redirect the shared owners after the final pool and all mappings
        # are complete. Existing focal, group and next-row aliases remain
        # exact, and their old compressed storage can be released at once.
        # This costs O(chunks), rather than scanning every buffer field and
        # allocating another Python object for each PPO experience.
        for source in source_pools:
            mapping = row_maps.get(id(source))
            owner = source._row_owner_ref() if source._row_owner_ref is not None else None
            if owner is not None and mapping is not None:
                owner.mapping = mapping
                owner.pool = pool
        return
    references = {}
    def rebase(value):
        if not isinstance(value,CompactObservationRow):
            return value
        mapping = row_maps.get(id(value.pool))
        if mapping is None:
            return value
        index = int(mapping[value.index])
        row = references.get(index)
        if row is None:
            row = references[index] = CompactObservationRow(pool,index)
        return row

    for key,grouped in ((ObsUtil.get_name_at(0),False),
                        (GroupObsUtil.get_name_at(0),True),
                        (ObsUtil.get_name_at_next(0),False),
                        (GroupObsUtil.get_name_at_next(0),True)):
        if key not in buffer:
            continue
        field = buffer[key]
        for i,row in enumerate(field):
            if grouped:
                # Duel curricula have no teammate observations. Do not
                # allocate a replacement empty list for every sample.
                if row:
                    field[i] = [rebase(value) for value in row]
            else:
                field[i] = rebase(row)


class WeaponSetIndex:
    """Exact observed weapon-set IDs, interned once per immutable pool."""

    def __init__(self, ids, active):
        self.ids = ids
        self.active = active

    @classmethod
    def build(cls, sources, presence, *, max_bytes, retain_keys=False, compact_lookup=None):
        from bees_mlagents_structured_policy import (
            PARENT_START, PARENT_SIZE, ALLY_START, ALLY_SIZE, ENEMY_START,
            ENEMY_SIZE, ENTITY_BASE_SIZE, OBSERVED_WEAPON_SIZE, ENTITY_WEAPON_COUNT,
        )

        if presence is None:
            return None
        families = {
            "parent": (PARENT_START, PARENT_SIZE),
            "allies": (ALLY_START, ALLY_SIZE),
            "enemies": (ENEMY_START, ENEMY_SIZE),
        }
        masks = {name: presence[name] for name in families}
        rows = len(masks["parent"])
        counts = {name: int(mask.sum()) for name, mask in masks.items()}
        total = sum(counts.values())
        width = ENEMY_SIZE - ENTITY_BASE_SIZE
        # Account for full keys, sort/inverse workspace and persistent IDs.
        # Avoid a large sort for late-curriculum fleets unless RAM permits.
        ids_bytes = sum(mask.size * 4 for mask in masks.values())
        if ids_bytes + total * (width * 4 * (4 if retain_keys else 3) + 32) > max_bytes:
            return None
        if not total and not retain_keys:
            return None

        ids = {name: np.full(mask.shape, -1, dtype=np.int32)
               for name, mask in masks.items()}
        if not total:
            result = cls(ids,np.empty((0,ENTITY_WEAPON_COUNT),dtype=np.bool_))
            result.keys = np.empty(0,dtype=np.dtype((np.void,width*4)))
            return result
        sets = np.empty((total, width), dtype=np.float32)
        cursor = 0
        row_offset = 0
        for tensor, selected_ids in sources:
            compact = isinstance(tensor,CompactObservationPool)
            array = None if compact else tensor.detach().numpy()
            count = len(tensor) if selected_ids is None else len(selected_ids)
            lookup = (compact_lookup if compact_lookup is not None else tensor.cpu_lookup()) if compact else None
            for start in range(0, count, CHUNK_ROWS):
                stop = min(count,start+CHUNK_ROWS)
                selected = None if compact else (array[start:stop] if selected_ids is None
                            else array[selected_ids[start:stop]])
                lo = row_offset + start
                hi = row_offset + stop
                for name, (base, stride) in families.items():
                    local_rows, slots = np.nonzero(masks[name][lo:hi])
                    n = len(local_rows)
                    if n == 0:
                        continue
                    columns = base + slots[:, None] * stride + ENTITY_BASE_SIZE + np.arange(width)
                    if compact:
                        row_ids = start+local_rows
                        if selected_ids is not None:
                            row_ids = selected_ids[row_ids]
                        sets[cursor:cursor+n] = tensor.cpu_gather(row_ids[:,None],columns,lookup)
                    else:
                        sets[cursor:cursor+n] = selected[local_rows[:, None], columns]
                    ids[name][lo+local_rows, slots] = np.arange(cursor, cursor+n, dtype=np.int32)
                    cursor += n
            row_offset += count
        if cursor != total or row_offset != rows:
            raise RuntimeError("Weapon metadata does not describe the compact observation pool.")
        keys = sets.view(np.dtype((np.void, width * 4))).reshape(-1)
        _, first, inverse = np.unique(keys, return_index=True, return_inverse=True)
        # The same index also records occupied weapons, even when the
        # immutable pool has few duplicate sets. Keep it within the budget
        # already checked above so sparse training need not rescan GPU data.
        for name, values in ids.items():
            valid = values >= 0
            values[valid] = inverse[values[valid]].astype(np.int32, copy=False)
        active = sets[first].reshape(len(first), -1, OBSERVED_WEAPON_SIZE)[:, :, 0] > 0.0
        result = cls(ids, active)
        if retain_keys:
            result.keys = keys[first].copy()
        return result

    def subset(self, rows):
        return type(self)({name: ids[rows] for name, ids in self.ids.items()}, self.active)

    def add_plan(self, plan, rows):
        """Attach exact intra-minibatch reuse metadata to an occupied-slot plan."""
        if plan is None:
            return
        rows = np.asarray(rows, dtype=np.int64)
        scope = plan["full"]
        parts = []
        for name in ("parent", "allies", "enemies"):
            entry = scope[name]
            row, slot = np.divmod(entry["active"].numpy(), entry["slot_count"])
            parts.append(self.ids[name][rows[row], slot])
        ids = np.concatenate(parts)
        if len(ids) == 0 or (ids < 0).any():
            return
        unique, first, inverse = np.unique(ids, return_index=True, return_inverse=True)
        if len(unique) * 2 <= len(ids):
            scope["entity_weapon_sets"] = {
                "input_rows": int(len(ids)),
                "unique": torch.from_numpy(first.astype(np.int64, copy=False)),
                "inverse": torch.from_numpy(inverse.astype(np.int64, copy=False)),
                "active": torch.from_numpy(np.flatnonzero(self.active[unique].reshape(-1))),
            }
        else:
            # Sparse encoding does not require duplicate weapon sets.
            # Retain the dense GEMM for high occupancy, where selecting
            # and scattering almost every row would add avoidable work.
            occupied = self.active[ids].reshape(-1)
            active = np.flatnonzero(occupied)
            if 0 < len(active) * 2 <= occupied.size:
                scope["entity_weapon_sets"] = {
                    "input_rows": int(len(ids)),
                    "active": torch.from_numpy(active),
                }
