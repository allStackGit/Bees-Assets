"""Lightweight Unity communicator for local shared-inference collectors.

Only the collector imports ML-Agents trainers, policy/optimizer code and Torch.
The spawned communicator uses ML-Agents Env APIs, and exchanges plain command
names, action arrays, step results and pre-encoded side-channel messages. The
collector adapts this transport to the existing SubprocessEnvManager contract,
including live resize, restart, timer sampling and shutdown.
"""
from __future__ import annotations

import multiprocessing as mp
from collections import deque
from multiprocessing.connection import wait
from queue import Empty
import os
import pickle
import secrets
import sys
import tempfile
from pathlib import Path

import cloudpickle

# Each environment permits only one outstanding STEP. Its next command is
# dispatched by the collector after the previous step response is consumed.
# The collector owns independent copies of the arrays retained for PPO.
_STEP_SHARED_BYTES = 2 * 1024**2
_STEP_SHARED_MIN_BYTES = 16 * 1024


class _StepSharedWriter:
    """Producer-owned frame; decode wide vectors directly into the IPC slab.

    A subsequent STEP is the acknowledgement that the collector consumed the
    previous frame. Retained trajectory arrays must remain collector-owned.
    """

    def __init__(self, shared):
        import numpy as np

        self.storage=np.frombuffer(shared,dtype=np.uint8)
        self.base=self.storage.ctypes.data
        self.cursor=0
        self.active=False

    def begin(self):
        self.cursor=0
        self.active=True

    def _reserve(self, size):
        offset=(self.cursor+7)&~7
        end=offset+size
        if end>self.storage.size:
            return None
        self.cursor=end
        return offset

    def observations(self, count, width):
        import numpy as np

        if not self.active:
            return None
        offset=self._reserve(count*width*4)
        if offset is None:
            return None
        return np.ndarray((count,width),dtype=np.float32,
                          buffer=self.storage,offset=offset)

    def encode(self, payload):
        import numpy as np

        buffers=[]
        metadata=pickle.dumps(payload,protocol=5,buffer_callback=buffers.append)
        views=[np.frombuffer(buffer.raw(),dtype=np.uint8) for buffer in buffers]
        total=sum(view.nbytes for view in views)
        if not _STEP_SHARED_MIN_BYTES<=total<=self.storage.size:
            return None
        # Identify direct-decoded buffers before reserving anything for
        # copied metadata arrays. The reserved prefix is never overwritten.
        reserved=self.cursor
        descriptors=[]
        for view in views:
            size=view.nbytes
            offset=view.ctypes.data-self.base
            if not size:
                descriptors.append((0,0))
            elif 0<=offset<self.storage.size:
                if offset+size>reserved:
                    return None
                descriptors.append((offset,size))
            else:
                descriptors.append(None)
        for i,view in enumerate(views):
            if descriptors[i] is not None:
                continue
            offset=self._reserve(view.nbytes)
            if offset is None:
                return None
            self.storage[offset:offset+view.nbytes]=view
            descriptors[i]=(offset,view.nbytes)
        return metadata,tuple(descriptors)


class _ArenaStepSlabs:
    """Partition the existing worker slab, not allocate a slab per arena.

    A matching arena action reply acknowledges that the collector copied
    that region. Other arenas can decode and publish while it is retained.
    Large frames use the existing pipe fallback rather than overwrite a
    neighboring region or wait for its actions.
    """

    def __init__(self, shared, arena_count):
        from bees_arena_rpc import MAX_ARENAS

        if type(arena_count) is not int or not 1 <= arena_count <= MAX_ARENAS:
            raise ValueError("Invalid shared arena count.")
        self.slot_bytes = (_STEP_SHARED_BYTES // arena_count) & ~7
        self.storage = memoryview(shared).cast("B")
        self.writers = [
            _StepSharedWriter(self.storage[i*self.slot_bytes:(i+1)*self.slot_bytes])
            for i in range(arena_count)
        ]
        self.current = None
        self.pending = {}

    def observations(self, count, width):
        return (self.current.observations(count, width)
                if self.current is not None else None)

    def decode(self, codec, boundary, request):
        if self.current is not None or boundary.arena in self.pending:
            raise RuntimeError("Arena observation slab still owns a frame.")
        writer = self.writers[boundary.arena]
        self.current = writer
        writer.begin()
        try:
            decoded = codec.decode(boundary, request)
        finally:
            writer.active = False
            self.current = None
        self.pending[boundary.arena] = boundary
        return decoded

    def encode(self, boundary, payload):
        if self.pending.get(boundary.arena) != boundary:
            raise RuntimeError("Arena observation slab identity changed.")
        return self.writers[boundary.arena].encode(payload)

    def retire(self, boundary):
        if self.pending.get(boundary.arena) != boundary:
            raise RuntimeError("Invalid arena observation acknowledgement.")
        del self.pending[boundary.arena]


class _PackedArenaObservations:
    """One lossless batch, retained in source block layout until the collector."""
    WIDTH = 7743
    BLOCKS = (WIDTH + 31) // 32
    HEADER = 4 + (BLOCKS + 7) // 8

    def __init__(self, offsets, positions, values):
        self.offsets, self.positions, self.values = offsets, positions, values

    @classmethod
    def from_protos(cls, observations):
        import numpy as np
        from bees_arena_shared_actions import OBSERVATION_REFERENCE,INDEXED_OBSERVATION_REFERENCE

        rows = []
        shared = False
        for obs in observations:
            if obs.WhichOneof("observation_data") == "compressed_data":
                data = obs.compressed_data
                if obs.compression_type != 0 or tuple(obs.shape) != (cls.WIDTH,):
                    raise ValueError("Invalid compact arena observation.")
                if data[:4] in (OBSERVATION_REFERENCE,INDEXED_OBSERVATION_REFERENCE):
                    if len(data) != 12:
                        raise ValueError("Invalid shared observation descriptor.")
                    shared = True
                    rows.append(("shared", data))
                else:
                    rows.append(("compact", data))
            else:
                raw = np.asarray(obs.float_data.data, dtype=np.float32)
                rows.append(("dense", raw))
        if shared:
            # Only descriptors pass through the communicator and collector
            # response pipe. The collector reads the player's mapping itself.
            return _SharedArenaObservations(tuple(rows))
        return cls.from_rows(rows)

    @classmethod
    def compact_row(cls, data):
        import numpy as np

        magic = bytes(data[:4])
        header = 36 if magic==b"BBO2" else cls.HEADER
        if len(data) < header or magic not in (b"BBO1",b"BBO2"):
            raise ValueError("Invalid compact arena observation.")
        bitmap = np.unpackbits(np.frombuffer(data, dtype=np.uint8,
            offset=4, count=header-4), bitorder="little")
        if bitmap[cls.BLOCKS:].any():
            raise ValueError("Invalid compact observation block index.")
        pos = np.flatnonzero(bitmap[:cls.BLOCKS]).astype(np.uint16)
        if len(data) != header+len(pos)*128:
            raise ValueError("Invalid compact arena observation length.")
        val = np.frombuffer(data, dtype="<f4", offset=header).reshape(-1,32)
        if len(pos) and pos[-1] == cls.BLOCKS-1 and val[-1,cls.WIDTH%32:].view(np.uint32).any():
            raise ValueError("Nonzero compact observation padding.")
        return pos, val

    @classmethod
    def from_rows(cls, rows):
        import numpy as np

        positions, values = [], []
        offsets = np.empty(len(rows)+1, dtype=np.int64)
        offsets[0] = 0
        for i, (kind, data) in enumerate(rows):
            if kind == "compact":
                pos, val = cls.compact_row(data)
            elif kind == "dense":
                raw = data
                if raw.shape != (cls.WIDTH,):
                    raise ValueError("Invalid dense arena observation shape.")
                padded = np.zeros(cls.BLOCKS*32,dtype=np.float32)
                padded[:cls.WIDTH] = raw
                blocks = padded.reshape(-1,32)
                pos = np.flatnonzero(np.bitwise_or.reduce(
                    blocks.view(np.uint32),axis=1)).astype(np.uint16)
                val = blocks[pos]
            else:
                raise ValueError("Unsupported arena observation storage.")
            if not np.isfinite(val).all():
                raise ValueError("Nonfinite arena observation.")
            positions.append(pos)
            values.append(val)
            offsets[i+1] = offsets[i]+len(pos)
        # Concatenation is the single retention copy. Shared input slots
        # may be reused by Unity once this boundary receives its actions.
        return cls(offsets, np.concatenate(positions), np.concatenate(values,axis=0))

    def retained(self):
        from bees_wan_transport import CollectorBlockObservation, _BlockWireObservationBacking
        backing = _BlockWireObservationBacking(self.WIDTH,self.offsets,self.positions,self.values)
        return [CollectorBlockObservation(backing,i) for i in range(len(self.offsets)-1)]

    def unpack(self):
        import numpy as np

        # Both the retained trajectory and dense inference view originate
        # from the exact same received blocks. Do not repack retained rows.
        count = len(self.offsets)-1
        dense = np.zeros((count,self.WIDTH),dtype=np.float32)
        owners = np.repeat(np.arange(count),np.diff(self.offsets))
        full,tail = divmod(self.WIDTH,32)
        ordinary = self.positions < full
        dense[:,:full*32].reshape(count,full,32)[owners[ordinary],self.positions[ordinary]] = self.values[ordinary]
        if tail:
            dense[owners[~ordinary],full*32:] = self.values[~ordinary,:tail]
        return dense, self.retained()


class _RetainedObservationBatch:
    """Immutable block rows; dense materialization is a compatibility operation."""
    def __init__(self,rows):
        import numpy as np
        self.rows=tuple(rows)
        self.shape=(len(rows),_PackedArenaObservations.WIDTH)
        self.dtype=np.dtype(np.float32)
        self.ndim=2

    def __len__(self):
        return len(self.rows)

    def __getitem__(self,index):
        if isinstance(index,(int,)):
            return self.rows[index]
        import numpy as np
        if isinstance(index,np.integer):
            return self.rows[int(index)]
        return np.asarray(self)[index]

    def copy_into(self,destination):
        if destination.shape!=self.shape or destination.dtype!=self.dtype:
            raise ValueError("Invalid retained observation destination.")
        for i,row in enumerate(self.rows):
            row.copy_into(destination[i])

    def __array__(self,dtype=None,copy=None):
        import numpy as np
        result=np.empty(self.shape,dtype=self.dtype)
        self.copy_into(result)
        return result if dtype is None else result.astype(dtype,copy=False)


class _InferenceOnlyObservationBatch(_RetainedObservationBatch):
    """Borrowed frozen-policy input, materialized only for a CPU/vendor fallback."""
    def __init__(self,matrix,memory,boundary,count):
        import numpy as np
        self.matrix,self.memory,self.boundary = matrix,memory,boundary
        self.shape=(count,_PackedArenaObservations.WIDTH)
        self.dtype=np.dtype(np.float32)
        self.ndim=2
        self.dense=None

    def __len__(self):
        return self.shape[0]

    def copy_into(self,destination):
        if destination.shape!=self.shape or destination.dtype!=self.dtype:
            raise ValueError("Invalid borrowed observation destination.")
        if self.dense is not None:
            destination[:]=self.dense
            return
        # This object is only constructed for a fully mapped non-indexed
        # boundary. Borrow its original spans until the final copy finishes.
        from bees_arena_shared_actions import MappedLocalDecisions
        refs=self.matrix.mapped_references()
        if not refs:
            raise ValueError("Missing borrowed observation references.")
        import numpy as np
        parts=self.memory.observation_parts(self.boundary.arena,refs)
        # The existing vendor materialization rejects nonfinite dense
        # observations. Preserve that check without scanning the sparse
        # rows again after the compact decoder validates their values.
        if any(part.ndim==2 and not np.isfinite(part).all() for part in parts):
            raise ValueError("Nonfinite mapped arena observation.")
        MappedLocalDecisions._copy_observation_parts(parts,destination)

    def __array__(self,dtype=None,copy=None):
        import numpy as np
        if self.dense is None:
            # Preserve the legacy materialization contract outside the
            # direct frozen-inference copy path.
            self.dense=np.asarray(self.matrix.unpack(self.memory,self.boundary)[0])
            self.matrix=self.memory=self.boundary=None
        result=self.dense if dtype is None else self.dense.astype(dtype,copy=False)
        return result.copy() if copy else result

    def __getitem__(self,index):
        import numpy as np
        return np.asarray(self)[index]


class _SharedArenaObservations:
    """Small descriptors for player-owned observation bytes, not a second slab."""
    def __init__(self, rows):
        self.rows = rows

    def mapped_references(self):
        import struct
        from bees_arena_shared_actions import OBSERVATION_ROW_BYTES
        if all(kind=="shared" and (data[:4]==b"BSI1"
                or (data[:4]==b"BSO1" and (struct.unpack_from("<I",data,8)[0]==OBSERVATION_ROW_BYTES
                or (36<=struct.unpack_from("<I",data,8)[0]<OBSERVATION_ROW_BYTES
                    and (struct.unpack_from("<I",data,8)[0]-36)%128==0))))
               for kind,data in self.rows):
            return tuple(data for _,data in self.rows)
        return None

    def dense_references(self):
        from bees_arena_shared_actions import OBSERVATION_ROW_BYTES
        import struct
        if all(kind == "shared" and struct.unpack_from("<I",data,8)[0] == OBSERVATION_ROW_BYTES
               for kind,data in self.rows):
            return tuple(data for _,data in self.rows)
        return None

    def unpack(self, memory, boundary, store=None, identity=None, *, retained_only=False):
        import numpy as np
        if memory is None:
            raise RuntimeError("Shared observation arrived without its player mapping.")
        references = self.dense_references()
        if references:
            from bees_wan_transport import CollectorBlockObservation
            parts = memory.dense_observation_parts(boundary.arena,references)
            if store is not None:
                retained = store.retain_dense(identity,_PackedArenaObservations.WIDTH,parts)
                return _RetainedObservationBatch(retained),retained
            if retained_only:
                # CPU prepared collectors consume the retained block rows.
                # Never allocate a dense wave solely to discard it in inference.
                retained = []
                for part in parts:
                    if not np.isfinite(part).all():
                        raise ValueError("Nonfinite mapped arena observation.")
                    retained.extend(CollectorBlockObservation.pack_rows(part))
                return _RetainedObservationBatch(retained),retained
            # Preserve the vendor DecisionSteps contract for legacy callers.
            dense = np.concatenate(parts,axis=0) if len(parts)>1 else parts[0].copy()
            if not np.isfinite(dense).all():
                raise ValueError("Nonfinite mapped arena observation.")
            return dense, CollectorBlockObservation.pack_rows(dense)
        rows = []
        for kind, data in self.rows:
            if kind != "shared":
                rows.append((kind, data))
                continue
            view = memory.observation(boundary.arena, data)
            if len(view) == _PackedArenaObservations.WIDTH * 4:
                rows.append(("dense", np.frombuffer(view, dtype="<f4")))
            else:
                rows.append(("compact", view))
        references=self.mapped_references()
        if references and all(kind=="compact" and bytes(data[:4])==b"BBO2"
                              for kind,data in rows):
            from bees_wan_transport import CollectorBitmapObservation
            retained = (store.retain(identity,_PackedArenaObservations.WIDTH,
                                     [data for _,data in rows]) if store is not None
                        else [CollectorBitmapObservation(_PackedArenaObservations.WIDTH,data)
                              for _,data in rows])
            return _RetainedObservationBatch(retained),retained
        if (store is not None and references
                and all((kind=="compact" and bytes(data[:4])==b"BBO2")
                        or kind=="dense" for kind,data in rows)):
            # A rare dense row among compact records uses the same final
            # storage. Do not expand the wave or retain a second backing.
            from itertools import groupby
            retained = []
            for kind,group in groupby(rows,key=lambda item:item[0]):
                sources = [data for _,data in group]
                if kind=="dense":
                    retained.extend(store.retain_dense(identity,_PackedArenaObservations.WIDTH,
                                      (row.reshape(1,-1) for row in sources)))
                else:
                    retained.extend(store.retain(identity,_PackedArenaObservations.WIDTH,sources))
            return _RetainedObservationBatch(retained),retained
        packed=_PackedArenaObservations.from_rows(rows)
        if retained_only or (references and all((kind=="compact" and bytes(data[:4])==b"BBO2")
                              or kind=="dense" for kind,data in rows)):
            retained=packed.retained()
            return _RetainedObservationBatch(retained),retained
        return packed.unpack()


def _restore_arena_observations(payload, memory=None, boundary=None, inference_only=(),
                                store=None, worker=None, stored_behaviors=(), retained_behaviors=()):
    result, _, stats = payload
    identity = (worker,boundary.arena) if memory is not None and boundary is not None else None
    producer = store.accept_boundary(identity) if store is not None and identity is not None else None
    for behavior,(decision,terminal) in result.items():
        for steps in (decision,terminal):
            packed = {}
            for index, matrix in enumerate(steps.obs):
                if isinstance(matrix,_SharedArenaObservations):
                    references = matrix.mapped_references()
                    indexed = any(kind=="shared" and data[:4]==b"BSI1" for kind,data in matrix.rows)
                    if indexed:
                        if producer is None:
                            raise RuntimeError("Indexed observation arrived without its producer allocation.")
                        from itertools import groupby
                        retained = []
                        for direct,group in groupby(matrix.rows,
                                key=lambda row:row[0]=="shared" and row[1][:4]==b"BSI1"):
                            rows = tuple(group)
                            if direct:
                                retained.extend(producer.producer_row(data) for _,data in rows)
                            else:
                                _,fallback = _SharedArenaObservations(rows).unpack(
                                    memory,boundary,store if behavior in stored_behaviors else None,identity,
                                    retained_only=True)
                                retained.extend(fallback)
                        steps.obs[index] = _RetainedObservationBatch(retained)
                        packed[index] = retained
                        if references:
                            references = tuple(producer.inference_reference(ref) if ref[:4]==b"BSI1" else ref
                                               for ref in references)
                    elif behavior in inference_only and references and memory is not None:
                        steps.obs[index] = _InferenceOnlyObservationBatch(matrix,memory,boundary,len(steps))
                    else:
                        steps.obs[index], packed[index] = matrix.unpack(
                            memory,boundary,store if behavior in stored_behaviors else None,
                            identity,retained_only=behavior in retained_behaviors)
                    if steps is decision and len(steps.obs)==1 and references:
                        steps._bees_mapped_observations = (
                            memory.path.name,boundary.arena,references)
                elif isinstance(matrix,_PackedArenaObservations):
                    if behavior in retained_behaviors:
                        # These collectors already consume the immutable
                        # block rows directly for trajectory retention.
                        retained = matrix.retained()
                        steps.obs[index], packed[index] = _RetainedObservationBatch(retained), retained
                    else:
                        steps.obs[index], packed[index] = matrix.unpack()
            if packed:
                steps._bees_received_blocks = packed
    if store is not None and identity is not None:
        store.finish_boundary(identity,memory,stats)
    return payload


def decode_arena_step_packet(name, payload, shared, generation, arena_count, action_memory=None,
                             inference_only=(),store=None,worker=None,stored_behaviors=(),retained_behaviors=()):
    """Collector-side decode, retaining independent trajectory-owned arrays."""
    from bees_arena_rpc import ArenaBoundary, MAX_ARENAS

    if name not in ("ARENA_STEP", "ARENA_STEP_SHARED"):
        raise ValueError("Not an arena step packet.")
    token, boundary, *body = payload
    if (token != generation or type(boundary) is not ArenaBoundary
            or type(arena_count) is not int or not 1 <= arena_count <= MAX_ARENAS
            or not 0 <= boundary.arena < arena_count
            or boundary.sequence <= 0 or boundary.epoch < 0):
        raise RuntimeError("Invalid or retired arena step identity.")
    if name == "ARENA_STEP":
        result, = body
        return boundary, _restore_arena_observations(result, action_memory, boundary,
            inference_only,store,worker,stored_behaviors,retained_behaviors)

    metadata, descriptors = body
    slot_bytes = (_STEP_SHARED_BYTES // arena_count) & ~7
    if (not isinstance(descriptors, tuple)
            or any(not isinstance(pair, tuple) or len(pair) != 2
                   or any(type(v) is not int for v in pair)
                   or not 0 <= pair[0] <= pair[0]+pair[1] <= slot_bytes
                   for pair in descriptors)
            or not _STEP_SHARED_MIN_BYTES <= sum(size for _, size in descriptors) <= slot_bytes):
        raise RuntimeError("Invalid arena shared step descriptors.")
    start = boundary.arena * slot_bytes
    with memoryview(shared).cast("B") as source:
        buffers = [bytearray(source[start+offset:start+offset+size])
                   for offset, size in descriptors]
    return boundary, _restore_arena_observations(
        pickle.loads(metadata, buffers=buffers), action_memory, boundary,
        inference_only,store,worker,stored_behaviors,retained_behaviors)


def _install_native_float_observations(shared_writer=None, *, tagged=False):
    """Decode native packed protobuf float vectors without boxing every scalar."""
    import math
    import numpy as np
    from google.protobuf.internal import api_implementation
    from mlagents_envs import rpc_utils
    from mlagents_envs.communicator_objects.observation_pb2 import ObservationProto
    from mlagents_envs.timers import hierarchical_timer

    field = ObservationProto.FloatData.DESCRIPTOR.fields_by_name.get("data")
    native = (api_implementation.Type() in ("upb", "cpp") and field is not None
              and field.number == 1 and field.type == field.TYPE_FLOAT
              and field.label == field.LABEL_REPEATED)
    if not native and not tagged:
        return
    original = rpc_utils._process_rank_one_or_two_observation

    def decode(obs_index, observation_spec, agent_info_list):
        shape = tuple(observation_spec.shape)
        count = len(agent_info_list)
        width = math.prod(shape)
        if tagged and shape == (_PackedArenaObservations.WIDTH,) and count:
            observations = [agent.observations[obs_index] for agent in agent_info_list]
            if any(obs.WhichOneof("observation_data") == "compressed_data" for obs in observations):
                return _PackedArenaObservations.from_protos(observations)
        # Small or empty fields have little to gain. Native serialization
        # of FloatData uses one packed little-endian fixed32 field (tag 0x0a).
        if not native or not count or width < 256:
            return original(obs_index, observation_spec, agent_info_list)
        length = width * 4
        prefix = bytearray(b"\x0a")
        remaining = length
        while remaining >= 128:
            prefix.append((remaining & 127) | 128)
            remaining >>= 7
        prefix.append(remaining)
        prefix = bytes(prefix)
        with hierarchical_timer("_process_rank_one_or_two_observation"):
            output=(shared_writer.observations(count,width)
                    if shared_writer is not None else None)
            if output is None:
                output=np.empty((count,width),dtype=np.float32)
            for i, agent in enumerate(agent_info_list):
                data = agent.observations[obs_index].float_data.SerializeToString()
                if len(data) != len(prefix)+length or not data.startswith(prefix):
                    # Different schemas, unknown fields or malformed rows
                    # retain the original vendor shape/error handling.
                    return original(obs_index, observation_spec, agent_info_list)
                output[i] = np.frombuffer(data, dtype="<f4", count=width, offset=len(prefix))
            output = output.reshape((count,)+shape)
            rpc_utils._raise_on_nan_and_inf(output, "observations")
            return output

    rpc_utils._process_rank_one_or_two_observation = decode


def _install_in_process_rpc_mailbox():
    """Hand protobuf objects directly between Unity RPC and environment threads.

    ML-Agents 1.1.0 uses a multiprocessing.Pipe between two threads in
    the same process. That pickles and unpickles the complete protobuf
    request and response on every step. Its synchronous one-client
    protocol needs only an ordered, close-aware object mailbox.
    """
    import threading
    from mlagents_envs import rpc_communicator

    original = rpc_communicator.UnityToExternalServicerImplementation

    class Mailbox:
        def __init__(self, condition, incoming, outgoing, closed, index):
            self.condition = condition
            self.incoming = incoming
            self.outgoing = outgoing
            self.closed = closed
            self.index = index

        def send(self, message):
            with self.condition:
                if self.closed[self.index] or self.closed[1-self.index]:
                    raise BrokenPipeError("Unity RPC mailbox closed.")
                self.outgoing.append(message)
                self.condition.notify_all()

        def recv(self):
            with self.condition:
                self.condition.wait_for(lambda: self.incoming or any(self.closed))
                if not self.incoming or self.closed[self.index]:
                    raise EOFError("Unity RPC mailbox closed.")
                return self.incoming.popleft()

        def poll(self, timeout=0):
            with self.condition:
                # A closed peer is readable as EOF, just like a Pipe.
                return self.condition.wait_for(
                    lambda: bool(self.incoming or any(self.closed)), timeout)

        def close(self):
            with self.condition:
                self.closed[self.index] = True
                self.incoming.clear()
                self.condition.notify_all()

    class Servicer(original):
        def __init__(self):
            condition = threading.Condition()
            requests, responses = deque(), deque()
            closed = [False, False]
            self.parent_conn = Mailbox(condition, requests, responses, closed, 0)
            self.child_conn = Mailbox(condition, responses, requests, closed, 1)

    # Preserve the pinned Initialize/Exchange and RpcCommunicator
    # handshake, timeout, port ownership and shutdown logic. The original
    # servicer methods transfer message ownership exactly once.
    rpc_communicator.UnityToExternalServicerImplementation = Servicer


def _install_loopback_rpc_server():
    """Keep the older private gRPC library unreachable from other machines."""
    from concurrent.futures import ThreadPoolExecutor
    from mlagents_envs import rpc_communicator

    def create_server(self):
        self.check_port(self.port)
        try:
            self.server = rpc_communicator.grpc.server(
                thread_pool=ThreadPoolExecutor(max_workers=2),
                options=(("grpc.so_reuseport", 0),),
            )
            self.unity_to_external = rpc_communicator.UnityToExternalServicerImplementation()
            rpc_communicator.add_UnityToExternalProtoServicer_to_server(
                self.unity_to_external, self.server)
            # Unity's C# client dials localhost. Both sides run in the
            # same native worker's network namespace; no remote client
            # or container port mapping is required on this path.
            if self.server.add_insecure_port("127.0.0.1:" + str(self.port)) != self.port:
                raise RuntimeError("Unity loopback gRPC port could not be bound.")
            self.server.start()
            self.is_open = True
        except Exception as exc:
            if self.server is not None:
                self.server.stop(0)
            raise rpc_communicator.UnityWorkerInUseException(self.worker_id) from exc

    rpc_communicator.RpcCommunicator.create_server = create_server


def _install_arena_rpc_server(arena_count):
    from bees_arena_rpc import ArenaRpcServer
    from mlagents_envs import rpc_communicator

    def create_server(self):
        self.check_port(self.port)
        try:
            server = ArenaRpcServer(self.port, arena_count)
            self.server = server
            self.unity_to_external = server
            self.is_open = True
        except Exception as exc:
            raise rpc_communicator.UnityWorkerInUseException(self.worker_id) from exc

    def close(self):
        if self.is_open:
            self.is_open = False
            self.server.stop(0)

    rpc_communicator.RpcCommunicator.create_server = create_server
    rpc_communicator.RpcCommunicator.close = close


def _run_arena_frames(conn, steps, env, stats, frame, server, worker_id,
                      generation, timer_interval, parameters, analytics):
    """Service ready actions and received observations without env.step()."""
    from bees_arena_rpc import ArenaFrameCodec, ArenaTransportClosed
    from bees_arena_shared_actions import MappedArenaRequest
    from mlagents_envs.exception import UnityCommunicationException
    from mlagents_envs.timers import get_timer_root, reset_timers

    codec = ArenaFrameCodec(env, stats, server.arena_count)
    validators = tuple(callback for callback in (
        getattr(env, "_bees_verify_population", None),
        getattr(env, "_bees_verify_hybrid", None)) if callback is not None)
    startup_arenas = set()
    count = 0
    instrument = getattr(env, "_bees_profile_communicator", None)
    wait_ready = wait
    decode_frame = frame.decode
    accept_direct = codec.accept_direct
    sent_specs = None
    encode_action = codec.encode
    send_packet = steps.send
    if instrument is not None:
        wait_ready = instrument("arena_wait", wait_ready)
        decode_frame = instrument("arena_decode", decode_frame)
        accept_direct = instrument("arena_decode", accept_direct)
        encode_action = instrument("arena_action_encode", encode_action)
        send_packet = instrument("arena_ipc_send", send_packet)
    # Ordered, unacknowledged side-channel publications. Each reply carries
    # the outstanding suffix. Unity consumes each serial once, even when
    # newer replies overtake older ones, without re-seeding samplers.
    control_serial = 0
    controls = deque()
    control_sent = {}
    mapped = getattr(server,"mapped_control",False)

    def publish_mapped_controls():
        nonlocal control_serial
        from mlagents_envs.communicator_objects.unity_message_pb2 import UnityMessageProto
        from mlagents_envs.communicator_objects.command_pb2 import STEP
        acknowledged = server.acknowledged_control()
        if acknowledged > control_serial:
            raise RuntimeError("Invalid mapped control acknowledgement.")
        while controls and controls[0][0]<=acknowledged:
            controls.popleft()
        data = bytes(env._side_channel_manager.generate_side_channel_messages())
        if not data:
            return
        control_serial += 1
        controls.append((control_serial,data))
        response = UnityMessageProto()
        response.header.status = 200
        response.header.message = str(controls[0][0])+":"+ ",".join(
            str(len(data)) for _,data in controls)
        response.unity_input.rl_input.command = STEP
        response.unity_input.rl_input.side_channel = b"".join(data for _,data in controls)
        server.publish_controls(response)

    def attach_controls(response, boundary):
        nonlocal control_serial
        data = bytes(env._side_channel_manager.generate_side_channel_messages())
        if data:
            control_serial += 1
            controls.append((control_serial, data))
        if controls:
            response.header.message = str(controls[0][0]) + ":" + ",".join(
                str(len(data)) for _, data in controls)
            response.unity_input.rl_input.side_channel = b"".join(data for _, data in controls)
            control_sent[boundary.arena] = (boundary.sequence, controls[-1][0])
    while True:
        ready = wait_ready((conn, server.reader), timeout=1.0)
        if not ready:
            # Unlike env.step(), an arena communicator may legitimately
            # remain idle while the collector holds all action obligations.
            # Check actual process exit, not elapsed simulation inactivity.
            if env._process is not None and env._process.poll() is not None:
                raise UnityCommunicationException("Tagged Unity player exited.")
            continue
        if conn in ready:
            command, payload = conn.recv()
            if command == "CLOSE":
                return
            if command in ("ARENA_ACTION", "ARENA_ACTIONS"):
                if mapped:
                    raise RuntimeError("Mapped actions must not use the communicator pipe.")
                items = (payload,) if command == "ARENA_ACTION" else payload
                if not 1 <= len(items) <= server.arena_count:
                    raise RuntimeError("Invalid ready arena action batch.")
                replies = []
                for token, boundary, actions in items:
                    if token != generation or frame.pending.get(boundary.arena) != boundary:
                        raise RuntimeError("Invalid arena action generation.")
                    response = (codec.encode_shared(boundary, actions) if type(actions) is int
                                else encode_action(boundary, actions))
                    attach_controls(response, boundary)
                    frame.retire(boundary)
                    replies.append((boundary, response))
                try:
                    server.reply_ready(replies)
                except ArenaTransportClosed as exc:
                    raise UnityCommunicationException("Tagged Unity connection closed.") from exc
            elif command == "RESET_TAGGED":
                token, boundaries, epoch = payload
                if (token != generation or len(boundaries) != server.arena_count
                        or {b.arena: b for b in boundaries} != frame.pending
                        or any(b.epoch + 1 != epoch for b in boundaries)):
                    raise RuntimeError("Tagged reset requires a complete parked player.")
                replies = codec.reset_replies(boundaries)
                if mapped:
                    publish_mapped_controls()
                for boundary, response in replies:
                    if not mapped:
                        attach_controls(response, boundary)
                    frame.retire(boundary)
                try:
                    server.reset(replies, epoch)
                except ArenaTransportClosed as exc:
                    raise UnityCommunicationException("Tagged Unity connection closed.") from exc
                # Every new-epoch frame proves the whole reset and control
                # suffix were applied, regardless of the restarted sequence.
                if not mapped:
                    controls.clear()
                    control_sent.clear()
                conn.send((command, worker_id, epoch))
            elif command == "ENVIRONMENT_PARAMETERS":
                parameters.message_queue.extend(payload)
                if mapped:
                    publish_mapped_controls()
                    conn.send(("MAPPED_CONTROL",worker_id,command))
            elif command == "TRAINING_STARTED":
                if analytics is not None:
                    analytics.message_queue.extend(payload)
                if mapped:
                    publish_mapped_controls()
                    conn.send(("MAPPED_CONTROL",worker_id,command))
            elif command == "BEHAVIOR_SPECS":
                for validate in validators:
                    validate({}, complete=True)
                conn.send((command, worker_id, env.behavior_specs))
            else:
                raise RuntimeError("Unsupported tagged arena control: " + command)
        if server.reader in ready:
            packets = []
            try:
                for boundary, request in server.receive_ready():
                    if mapped:
                        previous = frame.pending.get(boundary.arena)
                        if previous is not None:
                            codec.retire_shared(previous,server.memory.completed_count(previous))
                            frame.retire(previous)
                    delivered = control_sent.pop(boundary.arena, None)
                    if delivered is not None:
                        sequence, serial = delivered
                        if boundary.sequence <= sequence:
                            raise RuntimeError("Arena control acknowledgement did not advance.")
                        while controls and controls[0][0] <= serial:
                            controls.popleft()
                    direct = isinstance(request,MappedArenaRequest) and request.vendor is None
                    if direct:
                        if boundary.arena in frame.pending:
                            raise RuntimeError("Mapped arena still owns a previous frame.")
                        env_stats = accept_direct(boundary,request)
                        frame.pending[boundary.arena] = boundary
                    else:
                        result, env_stats = decode_frame(codec, boundary, request)
                    if mapped:
                        publish_mapped_controls()
                    startup_arenas.add(boundary.arena)
                    complete = len(startup_arenas) == server.arena_count
                    for validate in validators:
                        validate(env_stats, complete=complete)
                    count += 1
                    sampled = count % timer_interval == 0
                    tree = get_timer_root() if sampled else None
                    if direct:
                        # Only publish the boundary and infrequent schema
                        # changes. The collector reads the original agent
                        # records in the Unity mapping, not a pickled copy.
                        current_specs = env._env_specs
                        updated_specs = None
                        if sent_specs != current_specs:
                            sent_specs = updated_specs = dict(current_specs)
                        packets.append(("ARENA_STEP_MAPPED",
                            (generation,boundary,updated_specs,tree,env_stats)))
                    else:
                        payload = (result,tree,env_stats)
                        encoded = frame.encode(boundary, payload)
                        if encoded is None:
                            packets.append(("ARENA_STEP", (generation, boundary, payload)))
                        else:
                            metadata, descriptors = encoded
                            packets.append(("ARENA_STEP_SHARED", (generation, boundary, metadata, descriptors)))
                    if sampled:
                        reset_timers()
            except ArenaTransportClosed as exc:
                raise UnityCommunicationException("Tagged Unity connection closed.") from exc
            if len(packets) == 1:
                name, payload = packets[0]
                send_packet((name, worker_id, payload))
            elif packets:
                send_packet(("ARENA_STEPS", worker_id, packets))


def communicator(conn, steps, factory_bytes, worker_id, engine_config,
                 analytics_messages, log_level, timer_interval, shared, generation,
                 arena_count=0, action_path=None):
    # Halifax uses the patched native wheel. Hub remote actors supply
    # a separately provisioned official low-thread wheel, loaded only
    # in this process before any ML-Agents imports.
    os.environ["BEES_GRPC_SMALL_EVENT_ENGINE"] = "1"
    from bees_unity_grpc_runtime import RUNTIME_ENV, activate
    private_grpc = os.environ.get(RUNTIME_ENV)
    if private_grpc:
        activate(private_grpc)
    from mlagents_envs import logging_util
    from mlagents_envs.side_channel import DefaultTrainingAnalyticsSideChannel
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel
    from mlagents_envs.side_channel.environment_parameters_channel import EnvironmentParametersChannel
    from mlagents_envs.side_channel.stats_side_channel import StatsSideChannel
    from mlagents_envs.timers import get_timer_root, reset_timers

    logging_util.set_log_level(log_level)
    frame=(_ArenaStepSlabs(shared, arena_count) if arena_count
           else _StepSharedWriter(shared))
    _install_native_float_observations(frame, tagged=bool(arena_count))
    if arena_count:
        _install_arena_rpc_server(arena_count)
    else:
        _install_in_process_rpc_mailbox()
        if private_grpc:
            _install_loopback_rpc_server()
    logger = logging_util.get_logger(__name__)
    env = None
    try:
        factory = cloudpickle.loads(factory_bytes)
        parameters = EnvironmentParametersChannel()
        engine = EngineConfigurationChannel()
        engine.set_configuration(engine_config)
        stats = StatsSideChannel()
        channels = [parameters, engine, stats]
        analytics = DefaultTrainingAnalyticsSideChannel() if worker_id == 0 else None
        if analytics is not None:
            channels.append(analytics)
        if action_path is not None:
            from bees_arena_shared_actions import ENV
            os.environ[ENV] = action_path
        env = factory(worker_id, channels)
        # Catch accidental dependency creep at the actual worker boundary,
        # after importing the environment factory and creating the player.
        if "torch" in sys.modules:
            raise RuntimeError("Lightweight Unity communicator unexpectedly imported Torch.")
        if not env.academy_capabilities or not env.academy_capabilities.trainingAnalytics:
            analytics = None
        if analytics is not None:
            analytics.message_queue.extend(analytics_messages)

        def observations():
            return {name: env.get_steps(name) for name in env.behavior_specs}

        count = 0
        while True:
            command, payload = conn.recv()
            if arena_count and command == "START_TAGGED":
                from mlagents_envs.communicator_objects.unity_message_pb2 import UnityMessageProto
                from bees_arena_rpc import PROTOCOL_VERSION

                if not env._is_first_message or env._env_state:
                    raise RuntimeError("Tagged negotiation must precede the first Unity reset.")
                server = env._communicator.server
                parameters.set_float_parameter("bees_arena_protocol_version",
                                               float(PROTOCOL_VERSION))
                parameters.set_float_parameter("bees_arena_protocol_count", arena_count)
                parameters.set_float_parameter("bees_arena_compact_observations", 1.0)
                mapped_server = None
                if action_path is not None:
                    parameters.set_float_parameter("bees_arena_shared_actions", 1.0)
                    from bees_arena_shared_actions import MappedArenaServer, early_release_available
                    if early_release_available():
                        mapped_server = MappedArenaServer(action_path,arena_count)
                        parameters.set_float_parameter("bees_arena_mapped_control",1.0)
                message = UnityMessageProto()
                message.header.status = 200
                message.unity_input.CopyFrom(env._generate_reset_input())
                # The second vendor initialization RPC is already pending.
                # Release it with the normal RESET and negotiated protocol;
                # the first observations arrive as independent tagged RPCs.
                server.enable_tagged()
                server.parent_conn.send(message)
                env._is_first_message = False
                conn.send((command, worker_id, (generation,mapped_server is not None)))
                try:
                    _run_arena_frames(conn, steps, env, stats, frame, mapped_server or server,
                                      worker_id, generation, timer_interval, parameters, analytics)
                finally:
                    if mapped_server is not None:
                        mapped_server.close()
                break
            if arena_count and command in ("STEP", "RESET"):
                raise RuntimeError("Tagged Unity communicator requires START_TAGGED.")
            if command == "STEP":
                for name, actions in payload.items():
                    env.set_actions(name, actions)
                frame.begin()
                try:
                    env.step()
                finally:
                    frame.active=False
                result = observations()
                count += 1
                sampled = count % timer_interval == 0
                tree = get_timer_root() if sampled else None
                payload = (result, tree, stats.get_and_reset_stats())
                if sum(obs.nbytes for pair in result.values()
                       for state in pair for obs in state.obs) >= _STEP_SHARED_MIN_BYTES:
                    encoded=frame.encode(payload)
                    if encoded is not None:
                        metadata,descriptors=encoded
                        steps.send(("STEP_SHARED",worker_id,(generation,metadata,descriptors)))
                    else:
                        steps.send(("STEP",worker_id,payload))
                else:
                    steps.send(("STEP", worker_id, payload))
                if sampled:
                    reset_timers()
            elif command == "BEHAVIOR_SPECS":
                conn.send((command, worker_id, env.behavior_specs))
            elif command == "ENVIRONMENT_PARAMETERS":
                parameters.message_queue.extend(payload)
            elif command == "TRAINING_STARTED":
                if analytics is not None:
                    analytics.message_queue.extend(payload)
            elif command == "RESET":
                env.reset()
                conn.send((command, worker_id, observations()))
            elif command == "CLOSE":
                break
            else:
                raise RuntimeError(f"Unknown Unity worker command: {command}")
    except (KeyboardInterrupt, Exception) as exc:
        logger.exception("Unity communicator %s stopping", worker_id)
        try:
            steps.send(("ENV_EXITED", worker_id, exc))
            conn.send(("ENV_EXITED", worker_id, exc))
        except (EOFError, OSError):
            pass
    finally:
        try:
            if env is not None:
                env.close()
        finally:
            conn.close()
            try:
                steps.send(("CLOSED", worker_id, generation))
            except (EOFError, OSError):
                pass
            finally:
                steps.close()


def create_manager(factory, options, count, timer_interval, *, arena_count=0, observation_store=None,
                   local_cpu_mapping=False, retire_shared_mapping=None):
    # This function runs only in the collector. Do not move these imports
    # to module scope: spawn imports this module in the communicator too.
    from typing import NamedTuple
    from mlagents.trainers.env_manager import EnvManager, EnvironmentStep
    from mlagents.trainers.subprocess_env_manager import (
        EnvironmentCommand, EnvironmentResponse, StepResponse,
        SubprocessEnvManager, UnityEnvWorker, logger,
    )
    from mlagents.trainers.settings import ParameterRandomizationSettings
    from mlagents.trainers.training_analytics_side_channel import TrainingAnalyticsSideChannel
    from mlagents_envs.exception import UnityCommunicationException
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfig
    from mlagents_envs.side_channel.environment_parameters_channel import EnvironmentParametersChannel

    # Forking an already initialized collector inherits policy/trajectory
    # heaps and native-library state. Every communicator starts clean.
    ctx = mp.get_context("spawn")

    class ArenaStepResponse(NamedTuple):
        cmd: object
        worker_id: int
        payload: object
        boundary: object
        generation: str

    class ArenaEnvironmentStep(NamedTuple):
        current_all_step_result: dict
        worker_id: int
        brain_name_to_action_info: dict
        environment_stats: dict
        arena_boundary: object

        @property
        def name_behavior_ids(self):
            return self.current_all_step_result.keys()

    def decode(response):
        name, worker_id, payload = response
        command = EnvironmentCommand[name]
        if command == EnvironmentCommand.STEP:
            payload = StepResponse(*payload)
        return EnvironmentResponse(command, worker_id, payload)

    class StepQueue:
        """One direct response pipe per Unity worker; no shared feeder threads."""

        def __init__(self):
            self.shared = {}
            self.action_memory = {}
            self.mapped_specs = {}
            self.inference_only_behaviors = frozenset()
            self.retained_behaviors = frozenset()
            self.cpu_mapping = None
            if arena_count and local_cpu_mapping and (os.name == "nt" or sys.platform.startswith("linux")):
                from bees_arena_shared_actions import early_release_available
                if os.name == "nt" or early_release_available():
                    # CPU actors own their mappings directly. Windows keeps
                    # the ordered RPC control reply (no POSIX futex/FIFO).
                    self.cpu_mapping = tempfile.TemporaryDirectory(prefix="bees-cpu-arenas-")
            self.observation_store = observation_store
            self.stored_behaviors = frozenset()
            self.connections = {}
            self.ready = deque()
            self.local = deque()
            self.failed = set()

        def allocate(self, worker_id):
            previous = self.shared.get(worker_id)
            if previous is not None:
                self.release(worker_id, previous[0])
            self.retire_action_memory(worker_id)
            # Replacements cannot receive notifications from retired
            # generations, including synthetic EOF shutdown messages.
            self.local = deque(row for row in self.local if row.worker_id != worker_id)
            generation = secrets.token_hex(8)
            shared = ctx.RawArray("B", _STEP_SHARED_BYTES)
            inference = os.environ.get("BEES_LOCAL_INFERENCE_DIRECTORY")
            reader, writer = ctx.Pipe(duplex=False)
            try:
                if arena_count and ((inference and (sys.platform.startswith("linux") or os.name=="nt"))
                                    or self.cpu_mapping is not None):
                    from bees_arena_shared_actions import ActionMemory
                    directory = Path(inference).parent if inference else Path(self.cpu_mapping.name)
                    try:
                        memory = ActionMemory.create(directory, arena_count)
                    except (OSError, MemoryError) as exc:
                        if self.cpu_mapping is None and os.name!="nt":
                            raise
                        # A sparse mapping may be unavailable on a Windows
                        # filesystem. Retain the existing lightweight RPC
                        # transport for this player, not a dense file.
                        print("[Bees arenas] Shared mapping unavailable; using RPC: "
                              + str(exc)[:300], flush=True)
                    else:
                        self.action_memory[worker_id] = memory
                        if self.observation_store is not None:
                            for arena in range(arena_count):
                                self.observation_store.offer_chunk((worker_id,arena),memory)
            except BaseException:
                self.retire_action_memory(worker_id)
                reader.close()
                writer.close()
                raise
            self.shared[worker_id] = (generation, shared, reader)
            self.connections[reader] = (worker_id, generation)
            return generation, shared, writer

        def release(self, worker_id, generation):
            current = self.shared.get(worker_id)
            if current is not None and current[0] == generation:
                del self.shared[worker_id]
                reader = current[2]
                self.connections.pop(reader, None)
                self.failed.discard(reader)
                reader.close()

        def retire_action_memory(self, worker_id):
            self.mapped_specs.pop(worker_id,None)
            if self.observation_store is not None:
                self.observation_store.retire(worker_id)
            memory = self.action_memory.get(worker_id)
            if memory is not None:
                if retire_shared_mapping is not None:
                    retire_shared_mapping(memory.path.name)
                memory.close()
                del self.action_memory[worker_id]

        def drop_worker(self, worker_id):
            # Called only after the process has stopped and inference has
            # drained. EOF alone cannot revoke the outstanding GPU target.
            # Called only after the process has stopped. Its independent
            # pipe can be retired without draining other workers or waiting
            # for a quiet interval on a shared queue.
            current = self.shared.get(worker_id)
            if current is not None:
                self.release(worker_id, current[0])
            self.retire_action_memory(worker_id)
            self.local = deque(row for row in self.local if row.worker_id != worker_id)

        @property
        def wait_readers(self):
            return tuple(self.connections)

        @property
        def has_buffered(self):
            return bool(self.local or self.ready)

        def has_buffered_for(self, eligible):
            return bool(self.ready or any(eligible(row) for row in self.local))

        def remember_ready_readers(self, readers):
            # The collector already waited on these same connections while
            # also watching inference and upload wakeups. Cache that result
            # instead of registering and polling every player pipe again.
            for reader in readers:
                if reader in self.connections and reader not in self.ready:
                    self.ready.append(reader)

        def get(self, block=True, timeout=None, *, eligible=None):
            import time
            deadline = None if timeout is None else time.monotonic()+max(0.,timeout)
            while True:
                if self.local:
                    if eligible is None:
                        return self.local.popleft()
                    # An early-released arena can publish before its action
                    # record arrives. Leave it in this same bounded buffer
                    # and serve the next eligible independent arena.
                    for _ in range(len(self.local)):
                        row = self.local.popleft()
                        if eligible(row):
                            return row
                        self.local.append(row)
                if not self.ready:
                    if not self.connections:
                        raise Empty
                    remaining = (0. if not block else None if deadline is None
                                 else max(0.,deadline-time.monotonic()))
                    self.ready.extend(wait(self.wait_readers, timeout=remaining))
                    if not self.ready:
                        raise Empty
                reader = self.ready.popleft()
                identity = self.connections.get(reader)
                if identity is None:
                    continue
                worker_id, generation = identity
                try:
                    response = reader.recv()
                except (EOFError, OSError):
                    already_failed = reader in self.failed
                    self.release(worker_id, generation)
                    closed = decode(("CLOSED", worker_id, None))
                    if already_failed:
                        return closed
                    self.local.append(closed)
                    return decode(("ENV_EXITED", worker_id,
                        UnityCommunicationException("Unity communicator response pipe closed.")))
                name, sender, payload = response
                if sender != worker_id:
                    raise UnityCommunicationException("Mismatched Unity response pipe identity.")
                if name in ("ARENA_STEP", "ARENA_STEP_SHARED", "ARENA_STEP_MAPPED", "ARENA_STEPS"):
                    if not arena_count:
                        raise UnityCommunicationException("Unexpected tagged Unity step.")
                    current = self.shared.get(worker_id)
                    if current is None:
                        raise UnityCommunicationException("Retired arena response pipe.")
                    packets = payload if name == "ARENA_STEPS" else ((name, payload),)
                    if not 1 <= len(packets) <= arena_count:
                        raise UnityCommunicationException("Invalid ready arena observation batch.")
                    decoded = []
                    for kind, packet in packets:
                        memory = self.action_memory.get(worker_id)
                        if kind == "ARENA_STEP_MAPPED":
                            from bees_arena_rpc import ArenaBoundary, decode_direct_arena_rows
                            token,boundary,specs,tree,stats = packet
                            if (token != generation or type(boundary) is not ArenaBoundary
                                    or not 0<=boundary.arena<arena_count or boundary.sequence<=0
                                    or boundary.epoch<0 or memory is None):
                                raise UnityCommunicationException("Invalid mapped arena step identity.")
                            if specs is not None:
                                self.mapped_specs[worker_id] = specs
                            if worker_id not in self.mapped_specs:
                                raise UnityCommunicationException("Mapped arena behavior schema is absent.")
                            request = memory.read_mapped_request(boundary)
                            result = decode_direct_arena_rows(request,self.mapped_specs[worker_id])
                            frame = _restore_arena_observations((result,tree,stats),memory,boundary,
                                self.inference_only_behaviors,self.observation_store,
                                worker_id,self.stored_behaviors,self.retained_behaviors)
                        else:
                            boundary, frame = decode_arena_step_packet(
                                kind, packet, current[1], generation, arena_count,memory,
                                self.inference_only_behaviors,self.observation_store,
                                worker_id,self.stored_behaviors,self.retained_behaviors)
                        decoded.append(ArenaStepResponse(EnvironmentCommand.STEP, worker_id,
                                           StepResponse(*frame), boundary, generation))
                    if eligible is None:
                        self.local.extend(decoded[1:])
                        return decoded[0]
                    self.local.extend(decoded)
                    continue
                if name == "STEP_SHARED":
                    token, metadata, descriptors = payload
                    current = self.shared.get(worker_id)
                    if (current is None or token != generation
                            or not isinstance(descriptors,tuple)
                            or any(not isinstance(pair,tuple) or len(pair)!=2
                                   or any(type(v) is not int for v in pair)
                                   or not 0<=pair[0]<=pair[0]+pair[1]<=_STEP_SHARED_BYTES
                                   for pair in descriptors)
                            or not _STEP_SHARED_MIN_BYTES<=sum(size for _,size in descriptors)<=_STEP_SHARED_BYTES):
                        raise UnityCommunicationException("Stale or invalid shared Unity step response.")
                    # Only the receiver copy remains. Native protobuf
                    # decoding writes directly into the persistent slab.
                    # Independent arrays are needed because AgentProcessor
                    # can retain rows beyond the acknowledgement/next STEP.
                    with memoryview(current[1]).cast("B") as source:
                        buffers=[bytearray(source[offset:offset+size])
                                 for offset,size in descriptors]
                    response = ("STEP", worker_id, pickle.loads(metadata, buffers=buffers))
                elif name == "ENV_EXITED":
                    self.failed.add(reader)
                elif name == "CLOSED":
                    if payload != generation:
                        raise UnityCommunicationException("Stale Unity shutdown response.")
                    self.release(worker_id, generation)
                    response = ("CLOSED", worker_id, None)
                return decode(response)

        def get_nowait(self, *, eligible=None):
            return self.get(False, eligible=eligible)

        def put(self, response):
            # Requeued resize/recovery messages already belong to the
            # collector; do not serialize them through an OS pipe again.
            self.local.append(response)

        def empty(self):
            return not self.has_buffered and not (
                self.connections and wait(self.wait_readers, timeout=0))

        def close(self):
            for worker_id, (generation, _, _) in tuple(self.shared.items()):
                self.release(worker_id, generation)
            for worker_id in tuple(self.action_memory):
                self.retire_action_memory(worker_id)
            self.ready.clear()
            self.local.clear()
            if self.cpu_mapping is not None:
                self.cpu_mapping.cleanup()
                self.cpu_mapping = None

        def join_thread(self):
            # The direct transport has no feeder thread.
            pass

    class ArenaSlot:
        """Action/transition ownership; process identity stays unchanged."""

        def __init__(self, worker, arena):
            self.worker = worker
            self.worker_id = worker.worker_id
            self._bees_schedule_key = (self.worker_id, arena)
            self.arena = arena
            self.boundary = None
            self.epoch = 0
            self.at_battle_start = True
            self.waiting = True
            self.previous_step = EnvironmentStep.empty(self.worker_id)
            self.previous_all_action_info = {}
            self.direct_behaviors = set()
            self.early_pending = False
            self._action_layout = None

        @property
        def waiting(self):
            return self._waiting

        @waiting.setter
        def waiting(self,value):
            self._waiting = value
            # One owner of readiness: the slot's existing state change.
            # Candidate players maintain private ready sets until activation.
            if value:
                self.worker.ready_slots.pop(self.arena,None)
            else:
                self.worker.ready_slots[self.arena] = self

        def accept(self, response):
            boundary = response.boundary
            previous = self.boundary
            if (not self.waiting or self.early_pending or response.generation != self.worker.generation
                    or boundary.arena != self.arena or boundary.epoch != self.epoch
                    or (previous is not None and boundary.sequence <= previous.sequence)):
                raise UnityCommunicationException("Unexpected arena observation boundary.")
            self.boundary = boundary
            self.at_battle_start = (previous is None or any(
                name.startswith("Bees/FullTeamReturns/End/")
                for name in response.payload.environment_stats))
            self._action_layout = None
            self.direct_behaviors.clear()
            self.waiting = False
            payload = response.payload
            self.previous_step = ArenaEnvironmentStep(
                payload.all_step_result, self.worker_id,
                self.previous_all_action_info, payload.environment_stats, boundary)
            return self.previous_step

        def action_layout(self):
            # The accepted boundary owns immutable decision rows until its
            # actions are committed. All shared-action paths use this layout.
            if self._action_layout is None:
                from bees_arena_shared_actions import CAPACITY
                expected = self.previous_step.current_all_step_result
                ranges = {}
                count = 0
                for name in sorted(expected):
                    rows = expected[name][0]
                    if len(rows):
                        ranges[name] = (count, rows)
                        count += len(rows)
                if count > CAPACITY:
                    raise UnityCommunicationException("Arena exceeds the shared action capacity.")
                self._action_layout = ranges, count
            return self._action_layout

        def action_destination(self, name, decisions):
            memory = self.worker.action_memory
            if memory is None:
                return None
            memory.acknowledged()
            ranges, _ = self.action_layout()
            target = ranges.get(name)
            if target is None:
                raise UnityCommunicationException("Shared action behavior is absent.")
            first, rows = target
            if rows is not decisions:
                raise UnityCommunicationException("Shared action decision identity changed.")
            return memory.path.name, self.arena, first

        def arm_actions(self):
            if self.waiting or self.boundary is None or self.early_pending:
                raise UnityCommunicationException("Cannot authorize an unparked arena.")
            _, count = self.action_layout()
            self.worker.action_memory.arm(self.boundary, count)
            return self.worker.generation, self.boundary, count

        def action_packet(self, payload):
            if self.waiting or self.boundary is None:
                raise UnityCommunicationException("No outstanding arena action boundary.")
            memory = self.worker.action_memory
            if memory is None:
                actions = {name: (tuple(info.agent_ids), info.env_action)
                           for name, info in payload.items() if len(info.agent_ids)}
                return self.worker.generation, self.boundary, actions
            memory.acknowledged()
            ranges, count = self.action_layout()
            if ranges.keys() != {name for name, info in payload.items() if len(info.agent_ids)}:
                raise UnityCommunicationException("Incomplete shared arena action behaviors.")
            for name, (first, rows) in ranges.items():
                info = payload[name]
                if tuple(info.agent_ids) != tuple(rows.agent_id):
                    raise UnityCommunicationException("Shared arena action identities changed.")
                if name not in self.direct_behaviors:
                    memory.write(self.arena, first, info.env_action.continuous,
                                 info.env_action.discrete)
            memory.commit(self.boundary, count)
            return self.worker.generation, self.boundary, count

        def send(self, cmd, payload=None):
            if cmd != EnvironmentCommand.STEP:
                raise RuntimeError("Arena controls require a player-level barrier.")
            self.worker.send_arena_actions((self.action_packet(payload),))

    class Worker(UnityEnvWorker):
        def __init__(self, process, worker_id, conn, analytics, generation, action_memory=None):
            super().__init__(process, worker_id, conn)
            self.analytics = analytics
            self.generation = generation
            self.action_memory = action_memory
            self.mapped_control = False
            self.ready_slots = {}
            self.arena_slots = ([ArenaSlot(self, arena) for arena in range(arena_count)]
                                if arena_count else None)

        def send_arena_actions(self, packets):
            if self.mapped_control:
                return
            try:
                self.conn.send(("ARENA_ACTIONS", packets))
            except (BrokenPipeError, EOFError, OSError) as exc:
                raise UnityCommunicationException("Unity arena action send failed.") from exc

        def start_tagged(self):
            self.conn.send(("START_TAGGED", None))

        def reset_tagged(self):
            slots = self.arena_slots
            if any(slot.waiting or slot.boundary is None for slot in slots):
                raise RuntimeError("Reset requires a parked Unity player.")
            epoch = slots[0].epoch + 1
            boundaries = tuple(slot.boundary for slot in slots)
            self.conn.send(("RESET_TAGGED", (self.generation, boundaries, epoch)))
            for slot in slots:
                slot.epoch = epoch
                slot.boundary = None
                slot._action_layout = None
                slot.waiting = True
                slot.previous_step = EnvironmentStep.empty(self.worker_id)
                slot.previous_all_action_info = {}
            return epoch

        def confirm_reset(self, epoch, timeout):
            if not self.conn.poll(timeout):
                raise TimeoutError("Timed out acknowledging tagged reset.")
            name, worker, payload = self.conn.recv()
            if name == "ENV_EXITED":
                raise payload
            if (name, worker, payload) != ("RESET_TAGGED", self.worker_id, epoch):
                raise UnityCommunicationException("Invalid tagged reset acknowledgement.")

        def confirm_tagged(self, timeout):
            if not self.conn.poll(timeout):
                raise TimeoutError("Timed out negotiating tagged arena startup.")
            name, worker, payload = self.conn.recv()
            if name == "ENV_EXITED":
                raise payload
            if (name != "START_TAGGED" or worker != self.worker_id
                    or not isinstance(payload,tuple) or len(payload)!=2
                    or payload[0]!=self.generation or type(payload[1]) is not bool):
                raise UnityCommunicationException("Invalid tagged startup acknowledgement.")
            self.mapped_control = payload[1]

        def send(self, cmd, payload=None):
            if cmd == EnvironmentCommand.STEP:
                payload = {name: info.env_action for name, info in payload.items()
                           if len(info.agent_ids)}
            elif cmd == EnvironmentCommand.ENVIRONMENT_PARAMETERS:
                channel = EnvironmentParametersChannel()
                for name, settings in (payload or {}).items():
                    if isinstance(settings, ParameterRandomizationSettings):
                        settings.apply(name, channel)
                payload = channel.message_queue
            elif cmd == EnvironmentCommand.TRAINING_STARTED:
                if self.analytics is not None:
                    self.analytics.training_started(*payload)
                    payload = self.analytics.message_queue[:]
                    self.analytics.message_queue.clear()
                else:
                    payload = []
            elif cmd == EnvironmentCommand.RESET:
                # Upstream RESET ignores its payload; parameters are sent
                # separately by set_env_parameters before every reset.
                payload = None
            try:
                self.conn.send((cmd.name, payload))
                if self.mapped_control and cmd in (EnvironmentCommand.ENVIRONMENT_PARAMETERS,
                                                   EnvironmentCommand.TRAINING_STARTED):
                    # A real policy/curriculum update is synchronous once,
                    # not once per decision. Inference may only resume
                    # after the new shared control publication exists.
                    if not self.conn.poll(float(options.env_settings.timeout_wait)):
                        raise TimeoutError("Timed out publishing mapped process controls.")
                    name,worker,reply = self.conn.recv()
                    if name == "ENV_EXITED":
                        raise reply
                    if (name,worker,reply)!=("MAPPED_CONTROL",self.worker_id,cmd.name):
                        raise UnityCommunicationException("Invalid mapped control acknowledgement.")
            except (BrokenPipeError, EOFError) as exc:
                raise UnityCommunicationException("UnityEnvironment worker: send failed.") from exc

        def recv(self):
            try:
                response = decode(self.conn.recv())
            except (BrokenPipeError, EOFError) as exc:
                raise UnityCommunicationException("UnityEnvironment worker: recv failed.") from exc
            if response.cmd == EnvironmentCommand.ENV_EXITED:
                raise response.payload
            return response

        def request_close(self):
            try:
                self.send(EnvironmentCommand.CLOSE)
            except UnityCommunicationException:
                pass

    class Manager(SubprocessEnvManager):
        def __init__(self):
            EnvManager.__init__(self)
            self.env_workers = []
            self.step_queue = StepQueue()
            self.workers_alive = 0
            self.env_factory = factory
            self.run_options = options
            self.env_parameters = None
            self.recent_restart_timestamps = [[] for _ in range(count)]
            self.restart_counts = [0] * count
            self._tagged_started = False
            self._candidate_responses = {}
            if arena_count:
                self._bees_scheduling_slots = self._arena_slots
                self._bees_ready_scheduling_slots = self._ready_arena_slots
                self._bees_any_waiting = self._any_arena_waiting
                self._bees_active_slot_count = self._active_arena_count
                self._bees_response_slot = self._arena_response_slot
                self._bees_step_slot = self._arena_step_slot
                self._bees_drain_arena_steps = self._drain_arena_steps
                self._bees_publish_policy_telemetry = self._publish_policy_telemetry
                self._bees_accept_candidate_response = self._accept_candidate_response
            try:
                for worker_id in range(count):
                    self.env_workers.append(self.create_worker(
                        worker_id, self.step_queue, factory, options))
                    self.workers_alive += 1
            except BaseException:
                self.close()
                raise

        def _arena_slots(self):
            return [slot for worker in self.env_workers for slot in worker.arena_slots]

        def _ready_arena_slots(self):
            # Preserve deterministic player/arena order without walking
            # every running simulator on every inference submission.
            return [worker.ready_slots[arena] for worker in self.env_workers
                    for arena in sorted(worker.ready_slots)]

        def _any_arena_waiting(self):
            return any(len(worker.ready_slots)!=len(worker.arena_slots)
                       for worker in self.env_workers)

        def _active_arena_count(self,retiring):
            return sum(len(worker.arena_slots) for worker in self.env_workers
                       if worker.worker_id!=retiring)

        def _accept_candidate_response(self, response):
            if (response.worker_id == getattr(self, "_bees_resize_candidate_id", None)
                    or response.worker_id in getattr(self, "_bees_resize_candidate_ids", ())):
                self._candidate_responses.setdefault(response.worker_id, deque()).append(response)

        def candidate_steps(self, candidate):
            """Accept private startup frames without scheduling the player."""
            frames = self._candidate_responses.pop(candidate.worker_id, ())
            for response in frames:
                if response.cmd == EnvironmentCommand.ENV_EXITED:
                    raise response.payload
                if (not isinstance(response, ArenaStepResponse)
                        or response.generation != candidate.generation):
                    raise UnityCommunicationException("Invalid candidate arena response.")
                candidate.arena_slots[response.boundary.arena].accept(response)
            if any(slot.waiting for slot in candidate.arena_slots):
                return None
            return [slot.previous_step for slot in candidate.arena_slots]

        def discard_candidate_steps(self, worker_id):
            self._candidate_responses.pop(worker_id, None)

        def player_parked(self, worker):
            pending = getattr(self, "_bees_inference_workers", ())
            return all(not slot.waiting and slot._bees_schedule_key not in pending
                       for slot in worker.arena_slots)

        def _arena_response_slot(self, response):
            worker = self.env_workers[response.worker_id]
            if (not isinstance(response, ArenaStepResponse)
                    or response.generation != worker.generation):
                raise UnityCommunicationException("Invalid arena response identity.")
            return worker.arena_slots[response.boundary.arena]

        def _arena_step_slot(self, step):
            return self.env_workers[step.worker_id].arena_slots[step.arena_boundary.arena]

        def _publish_policy_telemetry(self, parameters):
            if any(slot.waiting for slot in self._arena_slots()):
                raise RuntimeError("Policy telemetry requires drained arena actions.")
            for worker in self.env_workers:
                worker.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS, parameters)

        def _drain_arena_steps(self, worker_offset, timeout_seconds, *, retain_completed):
            import time
            from bees_wan_actor_worker import _remap_completed_steps

            deadline = time.monotonic() + timeout_seconds
            responses = []
            pending = {slot._bees_schedule_key for slot in self._arena_slots() if slot.waiting}
            while pending:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("Timed out draining tagged arena actions.")
                try:
                    response = self.step_queue.get(timeout=remaining)
                except Empty as exc:
                    raise TimeoutError("Timed out draining tagged arena actions.") from exc
                if (response.worker_id == getattr(self, "_bees_resize_candidate_id", None)
                        or response.worker_id in getattr(self, "_bees_resize_candidate_ids", ())):
                    self._accept_candidate_response(response)
                    continue
                if response.cmd == EnvironmentCommand.ENV_EXITED:
                    raise response.payload
                if response.cmd == EnvironmentCommand.CLOSED:
                    raise UnityCommunicationException("Unity player closed during the policy boundary.")
                slot = self._arena_response_slot(response)
                if slot._bees_schedule_key not in pending:
                    raise UnityCommunicationException("Unexpected arena response at policy boundary.")
                pending.remove(slot._bees_schedule_key)
                responses.append(response)
            if not responses:
                return 0
            mapped = _remap_completed_steps(self, self._postprocess_steps(responses), worker_offset)
            if retain_completed:
                self.process_steps(mapped)
                return len(mapped)
            return 0

        def _reset_env(self, config=None):
            if not arena_count:
                return super()._reset_env(config)
            import time

            self.set_env_parameters(config)
            timeout = float(self.run_options.env_settings.timeout_wait)
            deadline = time.monotonic() + timeout
            if self._tagged_started:
                epochs = [(worker, worker.reset_tagged()) for worker in self.env_workers]
                for worker, epoch in epochs:
                    worker.confirm_reset(epoch, max(0.0, deadline-time.monotonic()))
            else:
                for worker in self.env_workers:
                    worker.start_tagged()
                for worker in self.env_workers:
                    worker.confirm_tagged(max(0.0, deadline-time.monotonic()))

            # Exactly one initial boundary per arena, not one per process.
            # Do not dispatch actions until policies and AgentManagers are installed.
            responses = []
            seen = set()
            expected = len(self.env_workers)*arena_count
            while len(seen) < expected:
                remaining = deadline-time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("Timed out collecting initial tagged arena observations.")
                try:
                    response = self.step_queue.get(timeout=remaining)
                except Empty as exc:
                    raise TimeoutError("Timed out collecting initial tagged arena observations.") from exc
                if (response.worker_id == getattr(self, "_bees_resize_candidate_id", None)
                        or response.worker_id in getattr(self, "_bees_resize_candidate_ids", ())):
                    self._accept_candidate_response(response)
                    continue
                if response.cmd == EnvironmentCommand.ENV_EXITED:
                    raise response.payload
                slot = self._arena_response_slot(response)
                if slot._bees_schedule_key in seen:
                    raise UnityCommunicationException("Duplicate initial arena boundary.")
                seen.add(slot._bees_schedule_key)
                responses.append(response)
            self._tagged_started = True
            return self._postprocess_steps(responses)

        def _postprocess_steps(self, env_steps):
            if not arena_count:
                return super()._postprocess_steps(env_steps)
            from mlagents_envs.timers import hierarchical_timer

            steps = []
            timer_nodes = []
            for response in env_steps:
                slot = self._arena_response_slot(response)
                steps.append(slot.accept(response))
                if response.payload.timer_root:
                    timer_nodes.append(response.payload.timer_root)
            if timer_nodes:
                with hierarchical_timer("workers") as main_timer_node:
                    for node in timer_nodes:
                        main_timer_node.merge(node, root_name="worker_root", is_parallel=True)
            return steps

        @staticmethod
        def create_worker(worker_id, step_queue, env_factory, run_options):
            parent, child = ctx.Pipe()
            process = None
            generation = writer = None
            try:
                generation, shared, writer = step_queue.allocate(worker_id)
                settings = run_options.engine_settings
                engine = EngineConfig(*(getattr(settings, name) for name in EngineConfig._fields))
                analytics = TrainingAnalyticsSideChannel() if worker_id == 0 else None
                messages = []
                if analytics is not None:
                    analytics.environment_initialized(run_options)
                    messages = analytics.message_queue[:]
                    analytics.message_queue.clear()
                action_memory = step_queue.action_memory.get(worker_id)
                process = ctx.Process(
                    target=communicator,
                    name=f"bees-unity-communicator-{worker_id}",
                    args=(child, writer, cloudpickle.dumps(env_factory),
                          worker_id, engine, messages, logger.level, timer_interval,
                          shared, generation, arena_count,
                          str(action_memory.path) if action_memory else None),
                )
                process.start()
                return Worker(process, worker_id, parent, analytics, generation, action_memory)
            except BaseException:
                parent.close()
                if process is not None and process.pid is not None and process.is_alive():
                    process.terminate()
                    process.join()
                if generation is not None:
                    step_queue.drop_worker(worker_id)
                raise
            finally:
                child.close()
                if writer is not None:
                    writer.close()

    return Manager()
