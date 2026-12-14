"""Local fixed-layout arena actions shared by inference, collector and Unity.

The collector owns the boundary commit, not the numeric actions. GPU owners
can write each behavior's disjoint rows as soon as inference completes.
The existing control reply orders Unity's read after the boundary commit.
"""
from __future__ import annotations

from collections import OrderedDict
import ctypes
import mmap
import os
from pathlib import Path
import re
import stat
import struct
import tempfile

import numpy as np

MAX_ARENAS = 16
CAPACITY = 4096
WIDTH = 11
HEADER = 64
SLOT_HEADER = 32
# The native policy's packed row is the authoritative action AND PPO
# record. Unity reads only the clipped continuous and discrete columns.
PACKED_WIDTH = 5 * WIDTH + 1
ROW_BYTES = PACKED_WIDTH * 4
READY_OFFSET = SLOT_HEADER + CAPACITY * ROW_BYTES
SLOT_BYTES = READY_OFFSET + CAPACITY * 8
OBSERVATION_BASE = HEADER + MAX_ARENAS * SLOT_BYTES
# Sparse file-backed allocation: only written pages consume tmpfs. The
# per-arena limit also bounds payload memory for very large fleets.
OBSERVATION_SLOT_BYTES = 4 * 1024 * 1024
CONTROL_BASE = OBSERVATION_BASE + MAX_ARENAS * OBSERVATION_SLOT_BYTES
CONTROL_HEADER = 64
REQUEST_BYTES = 8 * 1024 * 1024
REPLY_BYTES = 256 * 1024
CONTROL_SLOT_BYTES = CONTROL_HEADER + REQUEST_BYTES + REPLY_BYTES
GLOBAL_CONTROL_BASE = CONTROL_BASE + MAX_ARENAS * CONTROL_SLOT_BYTES
FILE_BYTES = GLOBAL_CONTROL_BASE + CONTROL_HEADER + REPLY_BYTES
MAGIC = b"BAM8"
OBSERVATION_REFERENCE = b"BSO1"
OBSERVATION_WIDTH = 7743
OBSERVATION_ROW_BYTES = OBSERVATION_WIDTH * 4
# Existing learner block-column layout in one collector allocation.
OBS_CHUNK_ROWS = 512
OBS_CHUNK_BLOCKS = 8192
OBS_CHUNK_OFFSETS = 64
OBS_CHUNK_POSITIONS = OBS_CHUNK_OFFSETS + (OBS_CHUNK_ROWS+1)*8
OBS_CHUNK_VALUES = (OBS_CHUNK_POSITIONS + OBS_CHUNK_BLOCKS*2 + 63)&~63
OBS_CHUNK_BYTES = OBS_CHUNK_VALUES + (OBS_CHUNK_BLOCKS+1)*128
INDEXED_OBSERVATION_REFERENCE = b"BSI1"
NAME = re.compile(r"arena-actions-[a-zA-Z0-9_]+")
ENV = "BEES_ARENA_ACTION_MEMORY"


_atomic_store = None
_atomic_increment = None
_libc = None
_WAKE_OFFSET = 24

def _release_store():
    global _atomic_store, _atomic_increment, _libc
    if _atomic_store is None:
        lib = ctypes.CDLL("libatomic.so.1")
        store = getattr(lib, "__atomic_store_8")
        store.argtypes = (ctypes.c_void_p, ctypes.c_uint64, ctypes.c_int)
        store.restype = None
        increment = getattr(lib, "__atomic_fetch_add_4")
        increment.argtypes = (ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int)
        increment.restype = ctypes.c_uint32
        libc = ctypes.CDLL(None, use_errno=True)
        libc.syscall.restype = ctypes.c_long
        _atomic_increment, _libc, _atomic_store = increment, libc, store
    return _atomic_store


def early_release_available():
    # Aligned 64-bit reads and Linux x86-64's shared futex ABI.
    import platform
    if platform.system() != "Linux" or platform.machine().lower() not in ("x86_64", "amd64"):
        return False
    try:
        _release_store()
        return True
    except (OSError, AttributeError):
        return False


def _offset(arena):
    if type(arena) is not int or not 0 <= arena < MAX_ARENAS:
        raise ValueError("Invalid shared action arena.")
    return HEADER + arena * SLOT_BYTES


class IndexedObservationRow:
    """Borrowed learner-native row, not a second numerical representation."""
    ndim = 1

    def __init__(self,positions,values):
        self.positions,self.values = positions,values

    @property
    def nbytes(self):
        return self.positions.nbytes+self.values.nbytes

    def copy_into(self, destination):
        if destination.shape != (OBSERVATION_WIDTH,) or destination.dtype != np.float32:
            raise ValueError("Invalid indexed observation destination.")
        destination.fill(0)
        positions,values = self.positions,self.values
        full,tail = divmod(OBSERVATION_WIDTH,32)
        if tail and len(positions) and positions[-1]==full:
            destination[full*32:] = values[-1,:tail]
            positions,values = positions[:-1],values[:-1]
        destination[:full*32].reshape(full,32)[positions] = values

    def dense(self):
        out = np.empty((1,OBSERVATION_WIDTH),dtype=np.float32)
        self.copy_into(out[0])
        return out


def _make_windows_sparse(fd):
    """Never reserve an entire multi-arena mapping on a non-sparse volume."""
    import msvcrt
    from ctypes import wintypes
    device_io = ctypes.WinDLL("kernel32", use_last_error=True).DeviceIoControl
    device_io.argtypes = (wintypes.HANDLE, wintypes.DWORD, wintypes.LPVOID,
                          wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD,
                          ctypes.POINTER(wintypes.DWORD), wintypes.LPVOID)
    device_io.restype = wintypes.BOOL
    returned = wintypes.DWORD()
    # FSCTL_SET_SPARSE with a null input buffer marks the file sparse.
    if not device_io(msvcrt.get_osfhandle(fd), 0x900C4, None, 0,
                     None, 0, ctypes.byref(returned), None):
        raise ctypes.WinError(ctypes.get_last_error())


class ActionMemory:
    def __init__(self, path, mapping, *, owned=False):
        self.path, self.mapping, self.owned = Path(path), mapping, owned
        self._acknowledged = False
        self._observation_chunks = {}
        self._base_address = ctypes.addressof(ctypes.c_char.from_buffer(mapping))

    @classmethod
    def create(cls, directory, arena_count):
        if not 1 <= arena_count <= MAX_ARENAS:
            raise ValueError("Invalid shared action population.")
        fd, name = tempfile.mkstemp(prefix="arena-actions-", dir=directory)
        mapping = None
        try:
            try:
                if os.name == "nt":
                    _make_windows_sparse(fd)
                os.ftruncate(fd, FILE_BYTES)
                mapping = mmap.mmap(fd, FILE_BYTES, access=mmap.ACCESS_WRITE)
                struct.pack_into("<4sIII", mapping, 0, MAGIC, arena_count, CAPACITY, WIDTH)
                return cls(name, mapping, owned=True)
            finally:
                os.close(fd)
        except BaseException:
            if mapping is not None:
                mapping.close()
            os.unlink(name)
            raise

    @classmethod
    def open(cls, directory, name):
        if not isinstance(name, str) or NAME.fullmatch(name) is None:
            raise ValueError("Invalid shared action mapping name.")
        path = Path(directory) / name
        if os.name == "nt":
            # All mappings live under the authenticated inference group's
            # private temporary directory. Reject reparse-point redirection
            # and a replaced file before borrowing any of its rows.
            before = path.lstat()
            reparse = stat.FILE_ATTRIBUTE_REPARSE_POINT
            if (not stat.S_ISREG(before.st_mode)
                    or before.st_file_attributes & reparse):
                raise ValueError("Invalid Windows shared action mapping.")
            flags = os.O_RDWR | os.O_BINARY
        else:
            flags = os.O_RDWR | os.O_NOFOLLOW
        fd = os.open(path, flags)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size != FILE_BYTES:
                raise ValueError("Invalid shared action mapping.")
            if os.name == "nt":
                after = path.lstat()
                if (not stat.S_ISREG(after.st_mode) or after.st_file_attributes & reparse
                        or (before.st_dev,before.st_ino)!=(after.st_dev,after.st_ino)
                        or (info.st_ino and (info.st_dev,info.st_ino)!=(after.st_dev,after.st_ino))):
                    raise ValueError("Windows shared action mapping changed.")
            elif info.st_uid != os.getuid() or info.st_mode & 0o077:
                raise ValueError("Invalid shared action mapping ownership.")
            mapping = mmap.mmap(fd, FILE_BYTES, access=mmap.ACCESS_WRITE)
        finally:
            os.close(fd)
        if mapping[:4] != MAGIC:
            mapping.close()
            raise ValueError("Unsupported shared action layout.")
        return cls(path, mapping)

    def acknowledged(self):
        if not self._acknowledged:
            self._acknowledged = struct.unpack_from("<I", self.mapping, 16)[0] == 1
        if not self._acknowledged:
            raise RuntimeError("Unity did not negotiate the shared action layout.")

    def _rows(self, arena, first, count):
        if (type(first) is not int or type(count) is not int
                or not 0 <= first <= first + count <= CAPACITY):
            raise ValueError("Invalid shared action row range.")
        return np.ndarray((count, PACKED_WIDTH), dtype="<f4", buffer=self.mapping,
                          offset=_offset(arena) + SLOT_HEADER + first * ROW_BYTES)

    def write(self, arena, first, continuous, discrete):
        if (not isinstance(continuous, np.ndarray) or not isinstance(discrete, np.ndarray)
                or continuous.ndim != 2 or continuous.shape[1] != WIDTH
                or discrete.shape != continuous.shape):
            raise ValueError("Invalid shared action shape.")
        rows = self._rows(arena, first, len(continuous))
        # CPU/ONNX decisions already have their training record on the
        # collector. Publish only the columns that Unity consumes.
        np.copyto(rows[:, WIDTH:2*WIDTH], continuous, casting="same_kind")
        np.copyto(rows[:, 2*WIDTH:3*WIDTH], discrete, casting="same_kind")

    def write_packed(self, arena, first, rows):
        if not isinstance(rows, np.ndarray) or rows.ndim != 2 or rows.shape[1] != PACKED_WIDTH:
            raise ValueError("Invalid packed inference record.")
        np.copyto(self._rows(arena, first, len(rows)), rows, casting="same_kind")

    def check_packed_actions(self,arena,first,count):
        # Match the vendor continuous-action NaN check without retaining
        # a historical opponent's numerical training record.
        if np.isnan(np.sum(self._rows(arena,first,count)[:,:WIDTH])):
            raise RuntimeError("Continuous NaN action detected.")

    def packed_action_view(self,arena,first,count):
        # Borrow only during synchronous collection; the next inference
        # for this arena may overwrite the mapped action records.
        return self._rows(arena,first,count)

    def retain_packed(self, arena, first, count):
        # PPO retains rows after Unity advances. This is the only ownership
        # copy; no serialized inference array or reassembly is needed.
        return self._rows(arena, first, count).copy()

    def _commit_header(self,boundary,count,armed):
        offset = _offset(boundary.arena)
        if struct.unpack_from("<I",self.mapping,20)[0]:
            # The matching sequence, published last, is the only ordinary
            # action release. Unity no longer needs a STEP control reply.
            store = _release_store()
            address = ctypes.addressof(ctypes.c_char.from_buffer(self.mapping,offset+8))
            store(address,0,3)
            struct.pack_into("<Q",self.mapping,offset,boundary.epoch)
            struct.pack_into("<II",self.mapping,offset+16,count,armed)
            store(address,boundary.sequence,3)
            if not armed:
                self.notify()
        else:
            struct.pack_into("<QQII",self.mapping,offset,
                             boundary.epoch,boundary.sequence,count,armed)

    def commit(self, boundary, count):
        if type(count) is not int or not 0 <= count <= CAPACITY:
            raise ValueError("Invalid shared action count.")
        self._commit_header(boundary,count,0)

    def completed_count(self,boundary):
        epoch,sequence,count,_ = struct.unpack_from("<QQII",self.mapping,_offset(boundary.arena))
        if (epoch,sequence)!=(boundary.epoch,boundary.sequence) or count>CAPACITY:
            raise RuntimeError("Unity advanced without matching shared actions.")
        return count

    def arm(self, boundary, count):
        if type(count) is not int or not 0 < count <= CAPACITY:
            raise ValueError("Invalid early action count.")
        offset = _offset(boundary.arena)
        # One writer per behavior, one aligned release marker per range.
        # Clear markers before issuing requests, while Unity is parked.
        self.mapping[offset+READY_OFFSET:offset+READY_OFFSET+count*8] = bytes(count*8)
        self._commit_header(boundary,count,1)

    def publish(self, arena, first, count, epoch, sequence, *, packed, validated=False):
        offset = _offset(arena)
        e, s, rows, armed = struct.unpack_from("<QQII", self.mapping, offset)
        if (not armed or (e, s) != (epoch, sequence)
                or not 0 <= first < first+count <= rows):
            raise RuntimeError("Early action publication lost boundary ownership.")
        # The simulator must never advance on invalid numerical actions.
        first_column = 0 if packed else WIDTH
        if not validated and not np.isfinite(self._rows(arena, first, count)[:, first_column:3*WIDTH]).all():
            raise RuntimeError("Nonfinite shared arena actions.")
        address = ctypes.addressof(ctypes.c_char.from_buffer(
            self.mapping, offset+READY_OFFSET+first*8))
        _release_store()(address, sequence, 3)  # __ATOMIC_RELEASE

    def notify(self):
        # Increment before wake, so a reader that is about to sleep cannot
        # miss publication. The wake word is shared by all arenas in this
        # Unity process; no per-arena thread or event object is necessary.
        address = ctypes.addressof(ctypes.c_char.from_buffer(self.mapping, _WAKE_OFFSET))
        _atomic_increment(address, 1, 3)
        _libc.syscall(ctypes.c_long(202), ctypes.c_void_p(address),
                      ctypes.c_int(1), ctypes.c_int(1), ctypes.c_void_p(),
                      ctypes.c_void_p(), ctypes.c_int(0))

    def observation(self, arena, reference):
        if (not isinstance(reference, bytes) or len(reference) != 12
                or reference[:4] != OBSERVATION_REFERENCE):
            raise ValueError("Invalid shared observation reference.")
        _offset(arena)
        offset, size = struct.unpack_from("<II", reference, 4)
        if (offset % 4 or not 0 < size <= 7743 * 4
                or offset + size > OBSERVATION_SLOT_BYTES):
            raise ValueError("Invalid shared observation extent.")
        start = OBSERVATION_BASE + arena * OBSERVATION_SLOT_BYTES + offset
        # The player remains parked until the collector commits its action
        # boundary. The consumer must retain independent trajectory storage.
        return memoryview(self.mapping)[start:start + size]

    def read_mapped_request(self,boundary):
        if not 0 <= boundary.arena < struct.unpack_from("<I",self.mapping,4)[0]:
            raise ValueError("Invalid mapped metadata arena.")
        offset = CONTROL_BASE+boundary.arena*CONTROL_SLOT_BYTES
        epoch,sequence,size = struct.unpack_from("<QQI",self.mapping,offset)
        if (epoch!=boundary.epoch or sequence!=boundary.sequence or
                not MAPPED_HEADER.size<=size<=REQUEST_BYTES):
            raise RuntimeError("Mapped metadata ownership changed before collection.")
        start = offset+CONTROL_HEADER
        return MappedArenaRequest(self.mapping[start:start+size])

    def dense_observation_parts(self, arena, references):
        """Borrow contiguous original vector rows, with no gather or decode."""
        _offset(arena)
        if arena >= struct.unpack_from("<I", self.mapping, 4)[0]:
            raise ValueError("Invalid observation arena population.")
        spans = []
        for reference in references:
            if (not isinstance(reference, bytes) or len(reference) != 12
                    or reference[:4] != OBSERVATION_REFERENCE):
                raise ValueError("Invalid dense observation reference.")
            offset, size = struct.unpack_from("<II", reference, 4)
            if offset % 4 or size != OBSERVATION_ROW_BYTES or offset+size > OBSERVATION_SLOT_BYTES:
                raise ValueError("Invalid mapped dense observation extent.")
            if spans and spans[-1][0]+spans[-1][1]*size == offset:
                first, count = spans[-1]
                spans[-1] = (first, count+1)
            else:
                spans.append((offset, 1))
        start = OBSERVATION_BASE + arena*OBSERVATION_SLOT_BYTES
        return tuple(np.ndarray((count, OBSERVATION_WIDTH), dtype="<f4",
                                buffer=self.mapping, offset=start+first)
                     for first,count in spans)

    def set_observation_chunk(self,arena,descriptor):
        # The collector calls this while the matching arena is parked.
        _offset(arena)
        struct.pack_into("<IIII",self.mapping,CONTROL_BASE+arena*CONTROL_SLOT_BYTES+48,
                         *(descriptor if descriptor is not None else (0,0,0,0)))

    def indexed_observation(self,arena,reference):
        if len(reference)!=24 or reference[:4]!=INDEXED_OBSERVATION_REFERENCE:
            raise ValueError("Invalid indexed observation reference.")
        _,pid,fd,offset,token,row = struct.unpack("<4sIIIII",reference)
        view,delta,lo,hi=self._indexed_extent(arena,pid,fd,offset,token,row)
        positions = np.ndarray(hi-lo,dtype="<u2",buffer=view,offset=delta+OBS_CHUNK_POSITIONS+lo*2)
        values = np.ndarray((hi-lo,32),dtype="<f4",buffer=view,offset=delta+OBS_CHUNK_VALUES+lo*128)
        return IndexedObservationRow(positions,values)

    def _indexed_extent(self,arena,pid,fd,offset,token,row):
        import fcntl
        if not pid or not token or row>=OBS_CHUNK_ROWS or offset%64:
            raise ValueError("Invalid indexed observation extent.")
        key = (pid,fd,offset,token)
        cached = self._observation_chunks.get(arena)
        if cached is None or cached[0]!=key:
            source = os.open(f"/proc/{pid}/fd/{fd}",os.O_RDONLY|os.O_CLOEXEC)
            try:
                info = os.fstat(source)
                seals = fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW
                if (not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid()
                        or offset+OBS_CHUNK_BYTES>info.st_size
                        or fcntl.fcntl(source,fcntl.F_GET_SEALS)&seals!=seals):
                    raise ValueError("Invalid shared observation chunk backing.")
                base = offset//mmap.PAGESIZE*mmap.PAGESIZE
                delta = offset-base
                view = mmap.mmap(source,delta+OBS_CHUNK_BYTES,access=mmap.ACCESS_READ,offset=base)
            finally:
                os.close(source)
            cached = (key,view,delta)
            # Existing ndarray views keep an older mapping alive until
            # the entire inference preparation wave has finished.
            self._observation_chunks[arena] = cached
        _,view,delta = cached
        magic,version,count,used = struct.unpack_from("<4sIII",view,delta)
        if magic!=b"BOC1" or version!=token or not row<count<=OBS_CHUNK_ROWS or used>OBS_CHUNK_BLOCKS:
            raise ValueError("Indexed observation ownership changed.")
        lo,hi = struct.unpack_from("<qq",view,delta+OBS_CHUNK_OFFSETS+row*8)
        if not 0<=lo<=hi<=used or hi-lo>(OBSERVATION_WIDTH+31)//32:
            raise ValueError("Invalid indexed observation row.")
        return view,delta,lo,hi

    def append_native_observations(self,arena,references,sources):
        """Resolve the validated wire descriptors directly into native pointers."""
        _offset(arena)
        if arena>=struct.unpack_from("<I",self.mapping,4)[0]:
            raise ValueError("Invalid observation arena population.")
        start=OBSERVATION_BASE+arena*OBSERVATION_SLOT_BYTES
        descriptors=(references.descriptors() if isinstance(references,PackedObservationReferences)
                     else _observation_descriptors(references))
        previous_dense=False
        for descriptor in descriptors:
            if descriptor[0]==INDEXED_OBSERVATION_REFERENCE:
                previous_dense=False
                view,delta,lo,hi=self._indexed_extent(arena,*descriptor[1:])
                base=sources.chunk_address(view)+delta
                sources.append(base+OBS_CHUNK_VALUES+lo*128,
                               base+OBS_CHUNK_POSITIONS+lo*2,1,hi-lo,(hi-lo)*130)
                continue
            _,offset,size=descriptor
            if (offset%4 or not 0<size<=OBSERVATION_ROW_BYTES
                    or offset+size>OBSERVATION_SLOT_BYTES):
                raise ValueError("Invalid mapped observation extent.")
            if size==OBSERVATION_ROW_BYTES:
                encoding=-1
            else:
                if (not 36<=size<OBSERVATION_ROW_BYTES or (size-36)%128
                        or self.mapping[start+offset:start+offset+4]!=b"BBO2"):
                    raise ValueError("Invalid mapped sparse observation.")
                encoding=(size-36)//128
            sources.append(self._base_address+start+offset,0,1,encoding,size,
                           merge_dense=previous_dense)
            previous_dense=encoding==-1

    def observation_parts(self,arena,references):
        _offset(arena)
        if arena >= struct.unpack_from("<I",self.mapping,4)[0]:
            raise ValueError("Invalid observation arena population.")
        # Keep dense spans contiguous; each sparse source is an aligned
        # byte record in the original arena mapping.
        parts=[]
        dense=[]
        for ref in references:
            if isinstance(ref,bytes) and ref[:4]==INDEXED_OBSERVATION_REFERENCE:
                if dense:
                    parts.extend(self.dense_observation_parts(arena,dense))
                    dense.clear()
                parts.append(self.indexed_observation(arena,ref))
                continue
            if (not isinstance(ref,bytes) or len(ref)!=12 or ref[:4]!=OBSERVATION_REFERENCE):
                raise ValueError("Invalid mapped observation reference.")
            offset,size=struct.unpack_from("<II",ref,4)
            if size==OBSERVATION_ROW_BYTES:
                dense.append(ref)
                continue
            if dense:
                parts.extend(self.dense_observation_parts(arena,dense))
                dense.clear()
            view=self.observation(arena,ref)
            if not (36<=size<OBSERVATION_ROW_BYTES and (size-36)%128==0
                    and bytes(view[:4])==b"BBO2"):
                raise ValueError("Invalid mapped sparse observation.")
            parts.append(np.frombuffer(view,dtype=np.uint8))
        if dense:
            parts.extend(self.dense_observation_parts(arena,dense))
        return tuple(parts)

    def close(self):
        self._observation_chunks.clear()
        self.mapping.close()
        if self.owned:
            Path(str(self.path)+".notify").unlink(missing_ok=True)
            self.path.unlink(missing_ok=True)


# The request contains fixed 40-byte agent records, a behavior name
# table, raw side channels, and (only when necessary) vendor registration
# or exceptional sensor rows. The record order is the original agent order.
MAPPED_AGENT = np.dtype([
    ("behavior","<i4"), ("id","<i4"), ("group","<i4"),
    ("reward","<f4"), ("group_reward","<f4"), ("flags","<u4"),
    ("reference","<u4"), ("mask_count","<u4"), ("mask","<u8")])
MAPPED_HEADER = struct.Struct("<IIII")


class MappedArenaRequest:
    def __init__(self, data, *, control_only=False):
        from bees_arena_rpc import ArenaProtocolError
        if len(data) < MAPPED_HEADER.size:
            raise ArenaProtocolError("Truncated mapped arena metadata.")
        count, names, side_bytes, vendor_bytes = MAPPED_HEADER.unpack_from(data)
        cursor = MAPPED_HEADER.size + count*MAPPED_AGENT.itemsize
        if cursor > len(data) or names > 256 or side_bytes+vendor_bytes > len(data)-cursor:
            raise ArenaProtocolError("Invalid mapped arena metadata extent.")
        self.rows = np.frombuffer(data, MAPPED_AGENT, count=count, offset=MAPPED_HEADER.size)
        self.names = []
        stop = len(data)-side_bytes-vendor_bytes
        self.side_channel = data[stop:stop+side_bytes]
        self.vendor = None
        # Direct frames only need row counts and side channels in the
        # communicator. The collector validates the full original request
        # before inference. Vendor registrations retain the full decoder.
        if control_only and not vendor_bytes:
            return
        for _ in range(names):
            if cursor+4 > stop:
                raise ArenaProtocolError("Truncated mapped behavior name.")
            size = struct.unpack_from("<I",data,cursor)[0]
            cursor += 4
            if not 0 < size <= stop-cursor:
                raise ArenaProtocolError("Invalid mapped behavior name.")
            self.names.append(data[cursor:cursor+size].decode("utf-8"))
            cursor += size
        if (cursor != stop or len(set(self.names)) != names or
                np.any(self.rows["behavior"] < 0) or np.any(self.rows["behavior"] >= names)
                or np.any(self.rows["flags"] & ~np.uint32(31))
                or np.any((self.rows["flags"] & 12)==12)
                or np.any(((self.rows["flags"] & 16)!=0)&((self.rows["flags"] & 12)!=0))
                or np.any(self.rows["mask_count"] > 64)):
            raise ArenaProtocolError("Invalid mapped arena agent records.")
        if vendor_bytes:
            from mlagents_envs.communicator_objects.unity_message_pb2 import UnityMessageProto
            self.vendor = UnityMessageProto()
            self.vendor.ParseFromString(data[-vendor_bytes:])
            if (self.vendor.header.status != 200 or
                    not self.vendor.HasField("unity_output") or
                    not self.vendor.unity_output.HasField("rl_output")):
                raise ArenaProtocolError("Invalid mapped vendor registration frame.")


class MappedArenaServer:
    """Local arena metadata mailbox over the already owned player mapping.

    The FIFO contains only an arena index; it integrates with the existing
    communicator's control-pipe wait. Responses and GPU completions wake
    the same shared futex. The vendor gRPC server is used only for startup.
    """
    def __init__(self, path, arena_count):
        path = Path(path)
        self.arena_count = arena_count
        self.memory = ActionMemory.open(path.parent,path.name)
        self.path = Path(str(path)+".notify")
        self.reader = None
        self.epoch = 0
        self.last = [0]*arena_count
        self.pending = {}
        self.mapped_control = True
        self.control_version = 0
        try:
            os.mkfifo(self.path,0o600)
            self.reader = os.open(self.path,os.O_RDWR|os.O_NONBLOCK|os.O_CLOEXEC)
        except BaseException:
            self.close()
            raise

    def _control(self, arena):
        if not 0 <= arena < self.arena_count:
            raise ValueError("Invalid mapped control arena.")
        return CONTROL_BASE + arena*CONTROL_SLOT_BYTES

    def receive_ready(self):
        from bees_arena_rpc import ArenaBoundary, ArenaProtocolError
        try:
            notified = os.read(self.reader,MAX_ARENAS)
        except BlockingIOError:
            return
        for arena in notified:
            offset = self._control(arena)
            epoch, sequence, size = struct.unpack_from("<QQI",self.memory.mapping,offset)
            if (epoch != self.epoch or sequence <= self.last[arena]
                    or not 0 < size <= REQUEST_BYTES):
                raise ArenaProtocolError("Invalid mapped arena request boundary.")
            start = offset+CONTROL_HEADER
            request = MappedArenaRequest(self.memory.mapping[start:start+size],
                                         control_only=True)
            boundary = ArenaBoundary(arena,epoch,sequence)
            previous = self.pending.get(arena)
            if previous is not None:
                self.memory.completed_count(previous)
            self.pending[arena] = boundary
            self.last[arena] = sequence
            yield boundary,request

    def acknowledged_control(self):
        return struct.unpack_from("<Q",self.memory.mapping,GLOBAL_CONTROL_BASE+16)[0]

    def publish_controls(self,response):
        """Publish only actual changes; one seqlock per Unity player."""
        data = response.SerializeToString()
        if not 0<len(data)<=REPLY_BYTES:
            raise RuntimeError("Mapped process controls exceed reserved extent.")
        offset = GLOBAL_CONTROL_BASE
        address = ctypes.addressof(ctypes.c_char.from_buffer(self.memory.mapping,offset))
        store = _release_store()
        self.control_version += 2
        # Odd means the payload is being replaced. Readers accept only
        # equal even versions before and after copying the rare control.
        store(address,self.control_version-1,5)
        struct.pack_into("<I",self.memory.mapping,offset+8,len(data))
        self.memory.mapping[offset+CONTROL_HEADER:offset+CONTROL_HEADER+len(data)] = data
        store(address,self.control_version,3)
        self.memory.notify()

    def reply_ready(self, replies):
        from bees_arena_rpc import ArenaProtocolError
        from mlagents_envs.communicator_objects.command_pb2 import STEP, RESET
        prepared = []
        seen = set()
        for boundary,response in replies:
            if boundary.arena in seen or self.pending.get(boundary.arena) != boundary:
                raise ArenaProtocolError("Invalid mapped reply obligation.")
            seen.add(boundary.arena)
            input = response.unity_input.rl_input
            if input.command != RESET or input.agent_actions:
                raise ArenaProtocolError("Mapped per-arena replies are reserved for reset.")
            data = (response.SerializeToString()
                    if input.side_channel or response.header.message else b"")
            if len(data) > REPLY_BYTES:
                raise ArenaProtocolError("Mapped arena control exceeds its reserved extent.")
            prepared.append((boundary,input.command,data))
        for boundary,command,data in prepared:
            offset = self._control(boundary.arena)
            start = offset+CONTROL_HEADER+REQUEST_BYTES
            if data:
                self.memory.mapping[start:start+len(data)] = data
            struct.pack_into("<Q",self.memory.mapping,offset+24,boundary.epoch)
            struct.pack_into("<II",self.memory.mapping,offset+40,len(data),command)
            address = ctypes.addressof(ctypes.c_char.from_buffer(self.memory.mapping,offset+32))
            _release_store()(address,boundary.sequence,3)
            del self.pending[boundary.arena]
        if prepared:
            self.memory.notify()

    def reset(self,replies,epoch):
        if (epoch != self.epoch+1 or len(replies)!=self.arena_count
                or len(self.pending)!=self.arena_count):
            raise RuntimeError("Mapped reset requires a fully parked player.")
        self.reply_ready(replies)
        self.epoch = epoch
        self.last = [0]*self.arena_count

    def close(self):
        if self.reader is not None:
            os.close(self.reader)
            self.reader = None
        self.path.unlink(missing_ok=True)
        self.memory.close()


def _observation_descriptors(references):
    for ref in references:
        if isinstance(ref,bytes):
            if len(ref)==12 and ref[:4]==OBSERVATION_REFERENCE:
                yield struct.unpack("<4sII",ref)
                continue
            if len(ref)==24 and ref[:4]==INDEXED_OBSERVATION_REFERENCE:
                yield struct.unpack("<4sIIIII",ref)
                continue
        raise ValueError("Invalid mapped observation reference.")


class PackedObservationReferences:
    """One lossless wire buffer instead of a pickle object per observed row."""
    __slots__=("data","count")

    def __init__(self,data,count):
        if (not isinstance(data,bytes) or type(count) is not int or count<0
                or not count*12<=len(data)<=count*24):
            raise ValueError("Invalid packed observation descriptors.")
        self.data,self.count=data,count

    def __len__(self):
        return self.count

    def __reduce__(self):
        return type(self),(self.data,self.count)

    def _ranges(self):
        cursor=0
        for _ in range(self.count):
            tag=self.data[cursor:cursor+4]
            if tag==OBSERVATION_REFERENCE:
                size=12
            elif tag==INDEXED_OBSERVATION_REFERENCE:
                size=24
            else:
                raise ValueError("Invalid packed observation reference.")
            if cursor+size>len(self.data):
                raise ValueError("Truncated packed observation reference.")
            yield cursor,size
            cursor+=size
        if cursor!=len(self.data):
            raise ValueError("Trailing packed observation descriptors.")

    def descriptors(self):
        for cursor,size in self._ranges():
            yield struct.unpack_from("<4sII" if size==12 else "<4sIIIII",
                                     self.data,cursor)

    def __iter__(self):
        for cursor,size in self._ranges():
            yield self.data[cursor:cursor+size]


class MappedLocalDecisions:
    """Inference request containing only player observation references and metadata.

    The collector owns the boundary until inference completes (including
    early-authorized waves). Unity cannot replace the observed rows until
    the corresponding policy has consumed them and published its actions.
    """
    def __init__(self, sources, reward, agent_id, action_mask, group_id, group_reward):
        self.sources = sources
        self.reward, self.agent_id, self.action_mask = reward, agent_id, action_mask
        self.group_id, self.group_reward = group_id, group_reward

    def __len__(self):
        return len(self.agent_id)

    def __reduce_ex__(self,protocol):
        if protocol<5 or type(self) is not MappedLocalDecisions:
            return super().__reduce_ex__(protocol)
        # Retain all vendor metadata and dynamically attached action
        # ownership. Only the already mapped row descriptors change form.
        state=self.__dict__.copy()
        sources=state.pop("sources")
        packed=tuple((name,arena,refs if isinstance(refs,PackedObservationReferences)
                      else PackedObservationReferences(b"".join(refs),len(refs)))
                     for name,arena,refs in sources)
        fields=tuple(state.pop(name) for name in
                     ("reward","agent_id","action_mask","group_id","group_reward"))
        return type(self),(packed,*fields),state or None

    @classmethod
    def from_entries(cls, entries, action_spec):
        steps = tuple(steps for _,steps in entries)
        sources = tuple(getattr(row,"_bees_mapped_observations",None) for row in steps)
        if not sources or any(source is None or len(source[2]) != len(row)
                              for source,row in zip(sources,steps)):
            return None
        if len(steps)==1:
            # The exact same immutable decision metadata already belongs
            # to this outstanding boundary. No branch-mask concatenations
            # or temporary per-field lists are needed for an isolated arena.
            row = steps[0]
            return cls(sources,row.reward,row.agent_id,
                       row.action_mask if action_spec.discrete_size else None,
                       row.group_id,row.group_reward)
        def field(name):
            return np.concatenate([getattr(row,name) for row in steps],axis=0)
        masks = None
        if action_spec.discrete_size and any(row.action_mask is not None for row in steps):
            masks = [np.concatenate([
                row.action_mask[i] if row.action_mask is not None
                else np.zeros((len(row),width),dtype=bool) for row in steps])
                for i,width in enumerate(action_spec.discrete_branches)]
        return cls(sources,field("reward"),field("agent_id"),masks,
                   field("group_id"),field("group_reward"))

    @classmethod
    def merge(cls, rows, action_spec):
        if not rows:
            raise ValueError("Cannot merge empty mapped inference decisions.")
        if len(rows) == 1:
            return rows[0]
        sources = tuple(source for row in rows for source in row.sources)
        def field(name):
            return np.concatenate([getattr(row, name) for row in rows], axis=0)
        masks = None
        if action_spec.discrete_size and any(row.action_mask is not None for row in rows):
            masks = [np.concatenate([
                row.action_mask[i] if row.action_mask is not None else
                np.zeros((len(row), width), dtype=bool) for row in rows])
                for i, width in enumerate(action_spec.discrete_branches)]
        return cls(sources, field("reward"), field("agent_id"), masks,
                   field("group_id"), field("group_reward"))

    def append_native_observations(self,mappings,protected,sources):
        before=sources.row_count
        for name,arena,references in self.sources:
            memory=mappings.get(name,protected)
            protected.add(memory)
            memory.append_native_observations(arena,references,sources)
        if sources.row_count-before!=len(self):
            raise ValueError("Incomplete mapped inference observation rows.")

    def observation_parts(self,mappings,protected):
        parts=[]
        for name, arena, references in self.sources:
            memory = mappings.get(name, protected)
            protected.add(memory)
            parts.extend(memory.observation_parts(arena,references))
        if sum(len(part) if part.ndim==2 else 1 for part in parts) != len(self):
            raise ValueError("Incomplete mapped inference observation rows.")
        return tuple(parts)

    def resolve(self, mappings, *, structured):
        from bees_mlagents_structured_policy import CompactInferenceObservations, CompactLocalDecisions
        from mlagents_envs.base_env import DecisionSteps

        parts=self.observation_parts(mappings,set())
        if not structured:
            # Frozen ONNX requires the original dense ABI, but not a
            # temporary dense allocation for every compact observation.
            # Decode directly into the single final input batch.
            from bees_lightweight_unity_communicator import _PackedArenaObservations
            dense = np.empty((len(self),OBSERVATION_WIDTH),dtype=np.float32)
            cursor = 0
            for part in parts:
                if part.ndim == 2:
                    end = cursor + len(part)
                    dense[cursor:end] = part
                    cursor = end
                else:
                    if isinstance(part,IndexedObservationRow):
                        part.copy_into(dense[cursor])
                    else:
                        dense[cursor] = _PackedArenaObservations.from_rows(
                            (("compact",part),)).unpack()[0][0]
                    cursor += 1
            if cursor != len(self):
                raise ValueError("Incomplete dense inference observation batch.")
            return DecisionSteps(obs=[dense],reward=self.reward,agent_id=self.agent_id,
                action_mask=self.action_mask,group_id=self.group_id,group_reward=self.group_reward)
        if any(part.ndim==1 for part in parts):
            # Only legacy or graph-disabled evaluation materializes the
            # vendor dense ABI. The normal mapped graph reads blocks in place.
            from bees_lightweight_unity_communicator import _PackedArenaObservations
            parts=tuple(part if part.ndim==2 else part.dense() if isinstance(part,IndexedObservationRow) else
                        _PackedArenaObservations.from_rows((("compact",part),)).unpack()[0]
                        for part in parts)
        # The native packer consumes the original mapped row spans. It
        # owns its compact result, so no map survives into graph execution.
        observations = CompactInferenceObservations.pack_native(tuple(parts)) if structured else None
        if observations is None:
            dense = np.concatenate(parts,axis=0) if len(parts)>1 else parts[0].copy()
            if structured:
                observations = CompactInferenceObservations.pack_numpy(dense)
            if observations is None:
                return DecisionSteps(obs=[dense],reward=self.reward,agent_id=self.agent_id,
                    action_mask=self.action_mask,group_id=self.group_id,group_reward=self.group_reward)
        return CompactLocalDecisions(observations,self.reward,self.agent_id,self.action_mask,
                                     self.group_id,self.group_reward)


class WindowsActionMappingPool:
    """Cache each live Windows player mapping until explicit retirement."""

    def __init__(self, directory):
        import threading
        self.directory = directory
        self.lock = threading.Lock()
        self.active = {}

    def borrow(self, name):
        with self.lock:
            entry = self.active.get(name)
            if entry is None:
                memory = ActionMemory.open(self.directory, name)
                self.active[name] = (memory, 1)
                return memory
            memory, count = entry
            self.active[name] = (memory, count + 1)
            return memory

    def release(self, memory):
        name = memory.path.name
        with self.lock:
            current, count = self.active[name]
            if current is not memory:
                raise RuntimeError("Shared inference mapping generation differs.")
            if count <= 0:
                raise RuntimeError("Shared inference mapping released twice.")
            self.active[name] = (memory, count - 1)

    def retire(self, name):
        if not isinstance(name,str) or NAME.fullmatch(name) is None:
            raise ValueError("Invalid retired shared action mapping name.")
        with self.lock:
            entry = self.active.get(name)
            if entry is None:
                return
            memory,count = entry
            if count:
                raise RuntimeError("Cannot retire a borrowed shared inference mapping.")
            memory.close()
            del self.active[name]

    def close(self):
        for name in tuple(self.active):
            self.retire(name)


class ActionMappings:
    """Inference owner cache; unique filenames cannot be rebound on resize."""
    def __init__(self, directory, *, borrow_pool=None):
        self.directory = Path(directory)
        self.mappings = OrderedDict()
        self.dma = None
        self.dma_plan_rejections = 0
        self.dma_unmapped_rejections = 0
        self.dma_registration_rejections = 0
        self.borrow_pool = borrow_pool

    def _evict(self, name):
        memory = self.mappings[name]
        if self.dma is not None:
            self.dma.unregister(memory)
        if self.borrow_pool is None:
            memory.close()
        else:
            self.borrow_pool.release(memory)
        del self.mappings[name]

    def reap_retired(self, protected=()):
        # Unlinking an arena file does not release its tmpfs pages while an
        # inference owner still maps it. Retired generations must not linger
        # in the LRU until hundreds of replacement players have appeared.
        # Call only on this cache's owning lane, or after preparation drains.
        for name, memory in tuple(self.mappings.items()):
            if (memory not in protected
                    and (self.dma is None or not self.dma.busy(memory))
                    and not memory.path.exists()):
                self._evict(name)

    def get(self, name, protected=()):
        memory = self.mappings.pop(name, None)
        if memory is None:
            # New player generation: release retired mappings before opening
            # another one. The steady-state cache hit performs no filesystem IO.
            if self.borrow_pool is None:
                self.reap_retired(protected)
                memory = ActionMemory.open(self.directory, name)
            else:
                # Each slot releases its borrow before completion; the
                # owner retains the mapping until the player retires.
                memory = self.borrow_pool.borrow(name)
        self.mappings[name] = memory
        if len(self.mappings) > 256:
            candidate = next((key for key, item in self.mappings.items()
                              if key != name and item not in protected
                              and (self.dma is None or not self.dma.busy(item))), None)
            if candidate is not None:
                self._evict(candidate)
        return memory

    def direct_transfer(self, torch, group):
        if not getattr(torch.version, "hip", None):
            return None
        if self.dma is not None and not self.dma.available:
            return None
        # Every row must have a final shared destination. Coalesce adjacent
        # action ranges and regular arena strides; do not submit one HIP
        # operation per agent or serialize a highly fragmented cohort.
        ranges = []
        base_row = 0
        for steps, _, _ in group:
            cursor = 0
            for name, arena, first, start, end in getattr(steps, "_bees_shared_action_targets", ()):
                if not 0 <= start < end <= len(steps) or start != cursor:
                    return None
                if type(first) is not int or not 0 <= first <= first+end-start <= CAPACITY:
                    raise ValueError("Invalid direct action destination.")
                offset = _offset(arena) + SLOT_HEADER + first * ROW_BYTES
                rows = end-start
                if ranges:
                    old_name, old_arena, old_offset, old_start, old_rows = ranges[-1]
                    if (name == old_name and arena == old_arena
                            and offset == old_offset+old_rows*ROW_BYTES
                            and base_row+start == old_start+old_rows):
                        ranges[-1] = (name, arena, old_offset, old_start, old_rows+rows)
                    else:
                        ranges.append((name, arena, offset, base_row+start, rows))
                else:
                    ranges.append((name, arena, offset, base_row+start, rows))
                cursor = end
            if cursor != len(steps):
                self.dma_unmapped_rejections += 1
                return None
            base_row += len(steps)
        if not ranges:
            return None
        if self.dma is None:
            self.dma = _HipActionDMA()
        if not self.dma.available:
            return None
        # Copies write disjoint destinations; submission order is not
        # decision order. Group a player's ranges even if another player's
        # requests were interleaved in the inference batch. HIP 2D supports
        # independent source and destination pitches, so a regular stride
        # through the output matrix needs only one submission as well.
        ranges.sort(key=lambda row:(row[0],row[3]))
        plans = []
        index = 0
        while index < len(ranges):
            name, arena, offset, start, rows = ranges[index]
            width = rows*ROW_BYTES
            height, pitch, source_pitch = 1, width, width
            if self.dma.copy_2d is not None and index+1 < len(ranges):
                nn, na, no, ns, nr = ranges[index+1]
                stride = no-offset
                source_stride = (ns-start)*ROW_BYTES
                if (nn == name and na != arena and nr == rows
                        and stride >= width and source_stride >= width):
                    pitch,source_pitch = stride,source_stride
                    height = 2
                    while index+height < len(ranges):
                        nn, _, no, ns, nr = ranges[index+height]
                        if (nn != name or nr != rows or no != offset+height*pitch
                                or (ns-start)*ROW_BYTES != height*source_pitch):
                            break
                        height += 1
            plans.append((name, offset, start, width, height, pitch,source_pitch))
            if len(plans) > self.dma.MAX_COPY_SUBMISSIONS:
                self.dma_plan_rejections += 1
                return None
            index += height
        # Opening another mapping may evict a previous one. Protect every
        # destination until prepare has acquired the registration leases.
        memories = {}
        destinations = []
        for name, offset, start, width, height, pitch,source_pitch in plans:
            memory = memories.get(name)
            if memory is None:
                memory = self.get(name, protected=memories.values())
                memories[name] = memory
            arena_count = struct.unpack_from("<I", memory.mapping, 4)[0]
            last = offset+(height-1)*pitch
            if not 1 <= arena_count <= MAX_ARENAS or last >= _offset(arena_count-1)+SLOT_BYTES:
                raise ValueError("Invalid direct action arena.")
            destinations.append((memory, offset, start, width, height, pitch,source_pitch))
        transfer = self.dma.prepare(destinations, base_row)
        if transfer is None:
            self.dma_registration_rejections += 1
        return transfer

    def write(self, steps, continuous, discrete):
        targets = getattr(steps, "_bees_shared_action_targets", ())
        for name, arena, first, start, end in targets:
            if not 0 <= start < end <= len(continuous):
                raise ValueError("Invalid shared action source range.")
            self.get(name).write(arena, first, continuous[start:end], discrete[start:end])

    def write_packed(self, steps, rows):
        targets = getattr(steps, "_bees_shared_action_targets", ())
        if not targets:
            return False
        cursor = 0
        complete = True
        for name, arena, first, start, end in targets:
            if not 0 <= start < end <= len(rows) or start < cursor:
                raise ValueError("Invalid shared packed inference range.")
            complete &= start == cursor
            self.get(name).write_packed(arena, first, rows[start:end])
            cursor = end
        return complete and cursor == len(rows)

    def publish_packed_cohort(self,group,rows,scratch,target_count,changed):
        """Native copy and release for fully mapped, early-authorized cohorts."""
        from bees_native_observation_pack import available,publish_packed_actions
        if (not target_count or not available() or rows.dtype!=np.float32
                or rows.ndim!=2 or rows.shape[1]!=PACKED_WIDTH
                or not rows.flags.c_contiguous or not rows.flags.aligned):
            return False
        # The native path is only for exact, complete early authorization.
        # Mixed/legacy ranges retain the existing per-request path.
        jobs=scratch.get("delivery_jobs")
        if jobs is None or len(jobs)<target_count:
            jobs=scratch["delivery_jobs"]=np.empty(
                (1<<(target_count-1).bit_length(),6),dtype=np.uint64)
        memories={}
        cursor=index=0
        for steps,_,_ in group:
            targets=getattr(steps,"_bees_shared_action_targets",())
            early=getattr(steps,"_bees_early_action_targets",())
            if not targets or len(targets)!=len(early):
                return False
            local=0
            for target,marker in zip(targets,early):
                if target!=marker[:5]:
                    return False
                name,arena,first,start,end=target
                if (start!=local or not start<end<=len(steps)
                        or type(first) is not int or not 0<=first<first+end-start<=CAPACITY
                        or index>=target_count):
                    return False
                memory=memories.get(name)
                if memory is None:
                    memory=self.get(name,protected=memories.values())
                    memories[name]=memory
                offset=_offset(arena)
                if arena>=struct.unpack_from("<I",memory.mapping,4)[0]:
                    raise ValueError("Invalid shared action arena.")
                jobs[index]=(memory._base_address+offset,first,cursor+start,
                             end-start,marker[5],marker[6])
                local=end
                index+=1
            if local!=len(steps):
                return False
            cursor+=local
        if index!=target_count or cursor!=len(rows):
            return False
        # Native release stores use the same Linux atomic/futex ABI.
        # Initialize the existing wake primitive before any marker is visible.
        _release_store()
        if not publish_packed_actions(rows,jobs[:index],CAPACITY,SLOT_HEADER,3*WIDTH):
            return False
        changed.update(memories.values())
        return True

    def publish_early(self, steps, *, packed, changed=None, validated=False):
        targets = getattr(steps, "_bees_early_action_targets", ())
        own_notifications = changed is None
        if own_notifications:
            changed = set()
        try:
            for name, arena, first, start, end, epoch, sequence in targets:
                memory = self.get(name)
                memory.publish(arena,first,end-start,epoch,sequence,packed=packed,
                               validated=validated)
                changed.add(memory)
        finally:
            if own_notifications:
                for memory in changed:
                    memory.notify()

    def close(self):
        if self.dma is not None:
            self.dma.close()
        for memory in self.mappings.values():
            if self.borrow_pool is None:
                memory.close()
            else:
                self.borrow_pool.release(memory)
        self.mappings.clear()


def _loaded_hip_runtime():
    """Bind the HIP runtime that owns PyTorch's device pointers and streams.

    ROCm wheels can ship a versioned library in a private package directory
    without installing an unversioned linker name on the system search path.
    Never load another ROCm runtime merely to resolve the C API.
    """
    paths = set()
    with open("/proc/self/maps", encoding="utf-8") as mappings:
        for line in mappings:
            fields = line.rstrip("\n").split(None, 5)
            if len(fields) != 6 or not fields[5].startswith("/"):
                continue
            path = fields[5]
            if re.fullmatch(r"libamdhip64(?:-[A-Za-z0-9_]+)?\.so(?:\.\d+)*",
                            os.path.basename(path)):
                paths.add(os.path.realpath(path))
    if len(paths) != 1:
        raise RuntimeError("Expected exactly one loaded HIP runtime; found "
                           + (", ".join(sorted(paths)) or "none"))
    path, = paths
    # NOLOAD proves the selected object already belongs to this process.
    # Inference has selected its PyTorch CUDA/HIP stream before this call.
    return ctypes.CDLL(path, mode=os.RTLD_NOLOAD | os.RTLD_NOW)


class _HipActionDMA:
    """Register the existing action pages once, not the observation slab.

    A failed registration selects the existing staging path for that
    mapping. Only the inference owner loads HIP or submits device copies.
    """
    MAX_PINNED = 512 * 1024 * 1024
    # A local cohort can span several independent players. Permit a
    # bounded number of extra asynchronous copies instead of forcing an
    # entire moderately fragmented batch through host staging.
    MAX_COPY_SUBMISSIONS = 8

    def __init__(self):
        self.available = False
        self.copy_2d = None
        self.registered = OrderedDict()
        self.inflight = {}
        self.rejected = set()
        self.pinned_bytes = 0
        try:
            self.lib = _loaded_hip_runtime()
            ptr, size, integer = ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int
            self.lib.hipHostRegister.argtypes = (ptr, size, ctypes.c_uint)
            self.lib.hipHostRegister.restype = integer
            self.lib.hipHostUnregister.argtypes = (ptr,)
            self.lib.hipHostUnregister.restype = integer
            self.lib.hipMemcpyAsync.argtypes = (ptr, ptr, size, integer, ptr)
            self.lib.hipMemcpyAsync.restype = integer
            self.copy_2d = getattr(self.lib, "hipMemcpy2DAsync", None)
            if self.copy_2d is not None:
                self.copy_2d.argtypes = (ptr, size, ptr, size, size, size, integer, ptr)
                self.copy_2d.restype = integer
            self.lib.hipGetErrorString.argtypes = (integer,)
            self.lib.hipGetErrorString.restype = ctypes.c_char_p
            self.available = True
            print(f"[Bees local inference] HIP direct action DMA bound to {self.lib._name}.",
                  flush=True)
        except (OSError, AttributeError, RuntimeError) as exc:
            print(f"[Bees local inference] HIP direct action DMA unavailable: {exc}; "
                  "using pinned staging.", flush=True)

    def error(self, status):
        detail = self.lib.hipGetErrorString(status)
        return f"{status}: {detail.decode('utf-8', errors='replace') if detail else 'unknown HIP error'}"

    def busy(self, memory):
        return bool(self.inflight.get(memory))

    def unregister(self, memory):
        if self.busy(memory):
            raise RuntimeError("Cannot unmap an outstanding shared action DMA.")
        record = self.registered.get(memory)
        if record is not None:
            base, size = record
            status = self.lib.hipHostUnregister(base)
            if status:
                raise RuntimeError(f"HIP shared action unregister failed ({status}).")
            del self.registered[memory]
            self.pinned_bytes -= size
        self.rejected.discard(memory.path.name)

    def _register(self, memory):
        record = self.registered.get(memory)
        if record is not None:
            self.registered.move_to_end(memory)
            return record[0]
        if memory.path.name in self.rejected:
            return None
        arena_count = struct.unpack_from("<I", memory.mapping, 4)[0]
        if not 1 <= arena_count <= MAX_ARENAS:
            raise ValueError("Invalid mapped player population.")
        page = mmap.PAGESIZE
        size = (HEADER + arena_count*SLOT_BYTES + page-1)//page*page
        while self.pinned_bytes+size > self.MAX_PINNED:
            candidate = next((item for item in self.registered if not self.busy(item)), None)
            if candidate is None:
                return None
            self.unregister(candidate)
        base = ctypes.addressof(ctypes.c_char.from_buffer(memory.mapping))
        status = self.lib.hipHostRegister(base, size, 0)
        if status:
            self.rejected.add(memory.path.name)
            print(f"[Bees local inference] Shared action registration failed "
                  f"({self.error(status)}); "
                  "using pinned staging for this player.", flush=True)
            return None
        self.registered[memory] = (base, size)
        self.pinned_bytes += size
        return base

    def prepare(self, destinations, count):
        held, planned = set(), []
        try:
            for memory, offset, start, width, height, pitch,source_pitch in destinations:
                base = self._register(memory)
                if base is None:
                    return None
                if memory not in held:
                    self.inflight[memory] = self.inflight.get(memory, 0)+1
                    held.add(memory)
                planned.append((base+offset, start, width, height, pitch,source_pitch))
            result = _HipActionTransfer(self, planned, held, count)
            held = set()
            return result
        finally:
            self.release(held)

    def release(self, held):
        for memory in held:
            remaining = self.inflight[memory]-1
            if remaining:
                self.inflight[memory] = remaining
            else:
                del self.inflight[memory]

    def close(self):
        if self.inflight:
            raise RuntimeError("Shared action DMA closed with outstanding transfers.")
        for memory in tuple(self.registered):
            self.unregister(memory)


class HipActionCopyError(RuntimeError):
    pass


class _HipActionTransfer:
    def __init__(self, owner, destinations, held, count):
        self.owner, self.destinations, self.held, self.count = owner, destinations, held, count
        self.submitted = False
        self.failed_strided = False

    def copy(self, output, stream):
        if (self.submitted or output.ndim != 2 or output.shape[0] < self.count
                or output.shape[1] != PACKED_WIDTH or output.element_size() != 4
                or not output.is_cuda or not output.is_contiguous()):
            raise RuntimeError("Invalid packed GPU output for direct shared action DMA.")
        source = output.data_ptr()
        self.submitted = True
        for address, start, width, height, pitch,source_pitch in self.destinations:
            origin = source+start*ROW_BYTES
            if height == 1:
                status = self.owner.lib.hipMemcpyAsync(address, origin, width,
                                                       2, stream.cuda_stream)
            else:
                status = self.owner.copy_2d(address, pitch, origin, source_pitch, width,
                                            height, 2, stream.cuda_stream)
            if status:
                self.failed_strided = height > 1
                # The owner must synchronize before releasing destinations
                # after any partially submitted set of copies.
                raise HipActionCopyError(f"HIP shared action copy failed ({self.owner.error(status)}).")

    def disable(self):
        # A runtime can export 2D copy but reject this registered host pitch.
        # Preserve ordinary direct copies if only the strided path failed.
        if self.failed_strided:
            self.owner.copy_2d = None
        else:
            self.owner.available = False
        self.release()

    def release(self):
        self.owner.release(self.held)
        self.held.clear()
