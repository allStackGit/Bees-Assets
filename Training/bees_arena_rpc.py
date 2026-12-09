"""Identity-routed unary RPCs for the owned-arena transport.

The gRPC handler and the communicator receive/reply loop share one asyncio
event loop. Each player has one router; the existing worker generation
identifies the player connection. No per-arena thread or queue is required.
Legacy Academy initialization and process-wide controls are outside this
router. Enter a new reset epoch only after draining its action obligations.
"""
from __future__ import annotations

import asyncio
from collections import deque
from dataclasses import dataclass

PROTOCOL_VERSION = "1"
MAX_ARENAS = 16
_MAX_SEQUENCE = (1 << 64) - 1
_HEADERS = (
    "bees-arena-protocol",
    "bees-arena-id",
    "bees-arena-epoch",
    "bees-arena-boundary",
)


class ArenaProtocolError(RuntimeError):
    pass


class ArenaTransportClosed(RuntimeError):
    pass


@dataclass(frozen=True, slots=True)
class ArenaBoundary:
    arena: int
    epoch: int
    sequence: int

    @classmethod
    def from_metadata(cls, metadata):
        fields = {}
        for key, value in metadata:
            if key not in _HEADERS:
                continue
            if key in fields:
                raise ArenaProtocolError("Duplicate arena RPC header: " + key)
            fields[key] = value
        if set(fields) != set(_HEADERS) or fields[_HEADERS[0]] != PROTOCOL_VERSION:
            raise ArenaProtocolError("Missing or unsupported arena RPC protocol.")

        def number(key, minimum, maximum):
            value = fields[key]
            if (not isinstance(value, str) or not value.isascii()
                    or not value.isdecimal() or len(value) > 20):
                raise ArenaProtocolError("Invalid arena RPC header: " + key)
            result = int(value)
            if not minimum <= result <= maximum or str(result) != value:
                raise ArenaProtocolError("Out-of-range arena RPC header: " + key)
            return result

        return cls(
            number(_HEADERS[1], 0, MAX_ARENAS - 1),
            number(_HEADERS[2], 0, _MAX_SEQUENCE),
            number(_HEADERS[3], 1, _MAX_SEQUENCE),
        )


@dataclass(slots=True)
class _Obligation:
    boundary: ArenaBoundary
    request: object
    reply: asyncio.Future
    delivered: bool = False


class ArenaRpcRouter:
    """Bounded request/reply ownership, independent of request arrival order.

    Construct and call on the communicator's event loop. The asynchronous
    unary handler awaits exchange(); a single consumer awaits receive() and
    completes requests with reply(). A transport failure closes the entire
    player generation rather than allowing an ambiguous partial replay.
    """

    def __init__(self, arena_count, *, epoch=0):
        if type(arena_count) is not int or not 1 <= arena_count <= MAX_ARENAS:
            raise ValueError("Invalid arena count.")
        if type(epoch) is not int or not 0 <= epoch <= _MAX_SEQUENCE:
            raise ValueError("Invalid reset epoch.")
        self.arena_count = arena_count
        self.epoch = epoch
        self._last_sequence = [0] * arena_count
        self._pending = {}
        self._ready = deque()
        self._changed = asyncio.Event()
        self._closed = False

    @property
    def outstanding(self):
        return len(self._pending)

    async def exchange(self, request, metadata):
        if self._closed:
            raise ArenaTransportClosed("Arena RPC router closed.")
        boundary = ArenaBoundary.from_metadata(metadata)
        arena = boundary.arena
        if arena >= self.arena_count or boundary.epoch != self.epoch:
            raise ArenaProtocolError("Arena RPC addresses a different player or reset epoch.")
        if arena in self._pending or boundary.sequence <= self._last_sequence[arena]:
            raise ArenaProtocolError("Duplicate, stale or overlapping arena boundary.")
        obligation = _Obligation(boundary, request, asyncio.get_running_loop().create_future())
        self._pending[arena] = obligation
        self._last_sequence[arena] = boundary.sequence
        self._ready.append(obligation)
        self._changed.set()
        try:
            return await obligation.reply
        except asyncio.CancelledError:
            # Once accepted, observations may already belong to inference or
            # trajectory processing. A cancellation cannot be retried safely.
            self.close()
            raise

    async def receive(self):
        while not self._ready:
            if self._closed:
                raise ArenaTransportClosed("Arena RPC router closed.")
            self._changed.clear()
            await self._changed.wait()
        obligation = self._ready.popleft()
        obligation.delivered = True
        request, obligation.request = obligation.request, None
        return obligation.boundary, request

    def reply(self, boundary, response):
        self.reply_ready(((boundary, response),))

    def reply_ready(self, replies):
        """Validate a ready subset before publishing any of its replies."""
        if self._closed or not 1 <= len(replies) <= self.arena_count:
            raise ArenaProtocolError("Invalid arena reply batch.")
        obligations = []
        seen = set()
        for boundary, response in replies:
            obligation = self._pending.get(boundary.arena)
            if (boundary.arena in seen or obligation is None
                    or obligation.boundary != boundary
                    or not obligation.delivered or obligation.reply.done()):
                raise ArenaProtocolError("No matching delivered arena RPC obligation.")
            seen.add(boundary.arena)
            obligations.append((obligation, response))
        for obligation, response in obligations:
            del self._pending[obligation.boundary.arena]
            obligation.reply.set_result(response)

    def reset(self, replies, epoch):
        """Release every parked arena in one event-loop turn, then advance."""
        if (self._closed or len(self._pending) != self.arena_count
                or len(replies) != self.arena_count or self._ready
                or type(epoch) is not int or epoch != self.epoch + 1
                or epoch > _MAX_SEQUENCE):
            raise ArenaProtocolError("Arena reset requires all players' boundaries.")
        # A malformed batch must not partially release a reset epoch.
        self.reply_ready(replies)
        self.advance_epoch(epoch)

    def advance_epoch(self, epoch):
        if (self._closed or self._pending or self._ready
                or type(epoch) is not int or epoch != self.epoch + 1
                or epoch > _MAX_SEQUENCE):
            raise ArenaProtocolError("Reset epoch requires a drained player.")
        self.epoch = epoch
        self._last_sequence = [0] * self.arena_count

    def close(self):
        if self._closed:
            return
        self._closed = True
        for obligation in self._pending.values():
            if not obligation.reply.done():
                obligation.reply.set_exception(ArenaTransportClosed("Arena RPC router closed."))
        self._pending.clear()
        self._ready.clear()
        self._changed.set()


class ArenaRpcServicer:
    """The existing Unity Exchange method, routed by metadata on an aio server.

    The supplied legacy exchange handles only negotiation and process
    controls. Its caller must forbid untagged rollout after negotiation.
    The generated vendor registration function can register this servicer
    unchanged; the asyncio handlers do not occupy one thread per arena.
    """

    def __init__(self, router, legacy_exchange):
        self.router = router
        self.legacy_exchange = legacy_exchange
        self.tagged_enabled = False

    async def Exchange(self, request, context):
        import grpc

        metadata = tuple(context.invocation_metadata())
        tagged = any(key in _HEADERS for key, _ in metadata)
        if tagged != self.tagged_enabled:
            await context.abort(grpc.StatusCode.FAILED_PRECONDITION,
                                "Arena transport mode has not been negotiated.")
        if not tagged:
            return await self.legacy_exchange(request, context)
        try:
            if request.header.status != 200 or not request.HasField("unity_output"):
                raise ArenaProtocolError("Invalid arena RPC request.")
            return await self.router.exchange(request, metadata)
        except ArenaProtocolError as exc:
            await context.abort(grpc.StatusCode.INVALID_ARGUMENT, str(exc))
        except ArenaTransportClosed as exc:
            await context.abort(grpc.StatusCode.UNAVAILABLE, str(exc))


def mapped_observation_reference(row):
    import struct
    from bees_arena_shared_actions import OBSERVATION_ROW_BYTES, OBSERVATION_SLOT_BYTES, OBS_CHUNK_ROWS
    offset = int(row["reference"])
    if int(row["flags"]) & 16:
        if offset>=OBS_CHUNK_ROWS:
            raise ArenaProtocolError("Invalid indexed mapped observation row.")
        return struct.pack("<4sII",b"BSI1",offset,0)
    size = OBSERVATION_ROW_BYTES
    if int(row["flags"]) & 8:
        count,offset = offset>>22,offset&((1<<22)-1)
        size = 36+count*128
        if size>=OBSERVATION_ROW_BYTES:
            raise ArenaProtocolError("Invalid sparse mapped observation size.")
    if offset % 4 or offset+size > OBSERVATION_SLOT_BYTES:
        raise ArenaProtocolError("Mapped observation outside its arena slot.")
    return struct.pack("<4sII",b"BSO1",offset,size)

def mapped_direct_steps(rows,spec):
    import numpy as np
    from mlagents_envs.base_env import DecisionSteps, TerminalSteps
    from bees_lightweight_unity_communicator import _SharedArenaObservations
    if (len(spec.observation_specs)!=1 or
            tuple(spec.observation_specs[0].shape)!=(7743,)):
        raise ArenaProtocolError("Incompatible direct observation specification.")
    done = (rows["flags"] & 1)!=0
    decision,terminal = rows[~done],rows[done]
    def observations(part):
        return ([_SharedArenaObservations(tuple(("shared",mapped_observation_reference(row)) for row in part))]
                if len(part) else [np.empty((0,7743),dtype=np.float32)])
    masks = None
    branches = spec.action_spec.discrete_branches
    width = int(sum(branches))
    if len(decision) and width:
        bits = np.zeros((len(decision),width),dtype=bool)
        if width<=64:
            valid = decision["mask_count"]==width
            bits[valid] = ((decision["mask"][valid,None] >>
                            np.arange(width,dtype=np.uint64)) & 1)!=0
        masks = np.split(bits,np.cumsum(branches)[:-1],axis=1)
    if not (np.isfinite(rows["reward"]).all() and np.isfinite(rows["group_reward"]).all()):
        raise ArenaProtocolError("Nonfinite mapped arena reward.")
    return (DecisionSteps(observations(decision),decision["reward"].copy(),
                decision["id"].copy(),masks,decision["group"].copy(),decision["group_reward"].copy()),
            TerminalSteps(observations(terminal),terminal["reward"].copy(),
                (terminal["flags"]&2)!=0,terminal["id"].copy(),
                terminal["group"].copy(),terminal["group_reward"].copy()))

def decode_direct_arena_rows(request,specs):
    """The collector alone materializes ordinary mapped decision metadata."""
    import numpy as np
    from mlagents_envs.base_env import DecisionSteps, TerminalSteps
    if request.vendor is not None or np.any(request.rows["flags"]&4):
        raise ArenaProtocolError("Direct mapped frame contains vendor rows.")
    result = {}
    for name,spec in specs.items():
        rows = (request.rows[request.rows["behavior"]==request.names.index(name)]
                if name in request.names else request.rows[:0])
        if not len(rows):
            result[name] = DecisionSteps.empty(spec),TerminalSteps.empty(spec)
            continue
        decision,terminal = mapped_direct_steps(rows,spec)
        if len(set(map(int,decision.agent_id)))!=len(decision):
            raise ArenaProtocolError("Duplicate mapped decision identity.")
        result[name] = decision,terminal
    for index,name in enumerate(request.names):
        if name not in specs and np.any(request.rows["behavior"]==index):
            raise ArenaProtocolError("Unregistered mapped arena behavior: "+name)
    return result


class ArenaFrameCodec:
    """Decode one arena's vendor protobufs and validate its matching actions.

    Use the environment's existing behavior-spec and side-channel registries,
    but never mutate its process-wide _env_state or _env_actions. Retain only
    action identities per outstanding boundary; observations and terminal
    statistics belong to the collector after decode.
    """

    def __init__(self, env, stats, arena_count):
        if type(arena_count) is not int or not 1 <= arena_count <= MAX_ARENAS:
            raise ValueError("Invalid arena count.")
        self.env = env
        self.stats = stats
        self.arena_count = arena_count
        self._expected = {}

    def decode(self, boundary, request):
        from mlagents_envs.base_env import DecisionSteps, TerminalSteps
        from mlagents_envs.rpc_utils import behavior_spec_from_proto, steps_from_proto

        from bees_arena_shared_actions import MappedArenaRequest
        if isinstance(request, MappedArenaRequest):
            return self.decode_mapped(boundary,request)
        if (not 0 <= boundary.arena < self.arena_count
                or boundary.arena in self._expected
                or request.header.status != 200
                or not request.HasField("unity_output")
                or not request.unity_output.HasField("rl_output")):
            raise ArenaProtocolError("Invalid or overlapping arena observation frame.")
        output = request.unity_output
        infos = output.rl_output.agentInfos
        specs = self.env._env_specs
        for brain in output.rl_initialization_output.brain_parameters:
            name = brain.brain_name
            if name not in infos or not infos[name].value:
                raise ArenaProtocolError("Arena behavior registration has no observation.")
            spec = behavior_spec_from_proto(brain, infos[name].value[0])
            if name in specs and spec != specs[name]:
                raise ArenaProtocolError("Arena behavior specification changed within a player.")
            specs[name] = spec

        result = {}
        expected = {}
        for name, agents in infos.items():
            if agents.value and name not in specs:
                raise ArenaProtocolError("Unregistered arena behavior: " + name)
        # Match UnityEnvironment._update_state: even an absent behavior
        # must see the frame's stats (including terminal team returns).
        for name, spec in specs.items():
            if name in infos and infos[name].value:
                decision, terminal = steps_from_proto(infos[name].value, spec)
            else:
                decision, terminal = DecisionSteps.empty(spec), TerminalSteps.empty(spec)
            result[name] = (decision, terminal)
            if len(decision):
                ids = tuple(map(int, decision.agent_id))
                if len(set(ids)) != len(ids):
                    raise ArenaProtocolError("Duplicate decision agent identity.")
                expected[name] = ids

        # Group-completion side-channel records and terminal rows are
        # delivered in the same frame. Do not aggregate stats across RPCs.
        self.env._side_channel_manager.process_side_channel_message(
            output.rl_output.side_channel
        )
        stats = self.stats.get_and_reset_stats()
        self._expected[boundary.arena] = (boundary, expected)
        return result, stats

    def accept_direct(self,boundary,request):
        """Record only the control obligation, without constructing steps."""
        import numpy as np
        if (not 0 <= boundary.arena < self.arena_count or boundary.arena in self._expected
                or request.vendor is not None or np.any(request.rows["flags"]&4)):
            raise ArenaProtocolError("Invalid direct arena observation obligation.")
        self._expected[boundary.arena] = (
            boundary,int(np.count_nonzero((request.rows["flags"]&1)==0)))
        self.env._side_channel_manager.process_side_channel_message(request.side_channel)
        return self.stats.get_and_reset_stats()

    def decode_mapped(self, boundary, request):
        """Consume original fixed metadata; vendor conversion is exceptional."""
        import numpy as np
        from mlagents_envs.base_env import DecisionSteps, TerminalSteps
        from mlagents_envs.rpc_utils import behavior_spec_from_proto, steps_from_proto

        if not 0 <= boundary.arena < self.arena_count or boundary.arena in self._expected:
            raise ArenaProtocolError("Invalid mapped arena boundary.")
        specs = self.env._env_specs
        infos = {}
        if request.vendor is not None:
            output = request.vendor.unity_output
            infos = output.rl_output.agentInfos
            for brain in output.rl_initialization_output.brain_parameters:
                name = brain.brain_name
                if name not in infos or not infos[name].value:
                    raise ArenaProtocolError("Mapped behavior registration has no observation.")
                spec = behavior_spec_from_proto(brain,infos[name].value[0])
                if name in specs and specs[name] != spec:
                    raise ArenaProtocolError("Arena behavior specification changed within a player.")
                specs[name] = spec

        def mixed_steps(rows,name,spec):
            # New registrations and exceptional sensors use the pinned
            # vendor decoder. Reconstruct mapped rows only in a mixed
            # behavior, retaining their original order relative to terminals.
            from mlagents_envs.communicator_objects.agent_info_pb2 import AgentInfoProto
            vendor = infos[name].value if name in infos else ()
            records, cursor = [],0
            for row in rows:
                if row["flags"]&4:
                    if int(row["reference"])!=cursor or cursor>=len(vendor):
                        raise ArenaProtocolError("Invalid vendor row reference.")
                    records.append(vendor[cursor])
                    cursor += 1
                    continue
                agent = AgentInfoProto(id=int(row["id"]),group_id=int(row["group"]),
                    reward=float(row["reward"]),group_reward=float(row["group_reward"]),
                    done=bool(row["flags"]&1),max_step_reached=bool(row["flags"]&2))
                agent.action_mask.extend(bool(int(row["mask"])>>i&1)
                                         for i in range(int(row["mask_count"])))
                observation = agent.observations.add()
                observation.shape.append(7743)
                observation.compressed_data = mapped_observation_reference(row)
                records.append(agent)
            if cursor!=len(vendor):
                raise ArenaProtocolError("Unreferenced vendor observation rows.")
            return steps_from_proto(records,spec)

        result = {name:(DecisionSteps.empty(spec),TerminalSteps.empty(spec))
                  for name,spec in specs.items()}
        expected = {}
        for index,name in enumerate(request.names):
            rows = request.rows[request.rows["behavior"]==index]
            if not len(rows):
                if name in infos and infos[name].value:
                    raise ArenaProtocolError("Unreferenced vendor behavior.")
                continue
            if name not in specs:
                raise ArenaProtocolError("Unregistered mapped arena behavior: "+name)
            if np.any(rows["flags"]&4):
                decision,terminal = mixed_steps(rows,name,specs[name])
            else:
                if name in infos and infos[name].value:
                    raise ArenaProtocolError("Unreferenced vendor behavior.")
                decision,terminal = mapped_direct_steps(rows,specs[name])
            result[name] = (decision,terminal)
            if len(decision):
                ids = tuple(map(int,decision.agent_id))
                if len(set(ids)) != len(ids):
                    raise ArenaProtocolError("Duplicate mapped decision identity.")
                expected[name] = ids
        if any(name not in request.names and agents.value for name,agents in infos.items()):
            raise ArenaProtocolError("Unreferenced mapped vendor behavior.")
        self.env._side_channel_manager.process_side_channel_message(request.side_channel)
        stats = self.stats.get_and_reset_stats()
        self._expected[boundary.arena] = (boundary,expected)
        return result,stats

    def encode(self, boundary, actions):
        from mlagents_envs.communicator_objects.command_pb2 import STEP
        from mlagents_envs.communicator_objects.unity_message_pb2 import UnityMessageProto

        record = self._expected.get(boundary.arena)
        if record is None or record[0] != boundary:
            raise ArenaProtocolError("Missing matching arena action obligation.")
        expected = record[1]
        if set(actions) != set(expected):
            raise ArenaProtocolError("Incomplete or extra arena action behaviors.")

        response = UnityMessageProto()
        response.header.status = 200
        rl = response.unity_input.rl_input
        rl.command = STEP
        for name, ids in expected.items():
            supplied_ids, action = actions[name]
            if tuple(map(int, supplied_ids)) != ids:
                raise ArenaProtocolError("Arena action identities or order changed.")
            self.env._env_specs[name].action_spec._validate_action(action, len(ids), name)
            rows = rl.agent_actions[name].value
            for index in range(len(ids)):
                row = rows.add()
                # Preserve the pinned UnityEnvironment action wire format.
                row.continuous_actions.extend(action.continuous[index])
                row.discrete_actions.extend(action.discrete[index])
                row.vector_actions_deprecated.extend(action.continuous[index])
                row.vector_actions_deprecated.extend(action.discrete[index])
        del self._expected[boundary.arena]
        return response

    def retire_shared(self,boundary,count):
        record = self._expected.get(boundary.arena)
        if (record is None or record[0] != boundary
                or count != (record[1] if type(record[1]) is int
                             else sum(map(len, record[1].values())))):
            raise ArenaProtocolError("Missing matching shared arena actions.")
        del self._expected[boundary.arena]

    def encode_shared(self, boundary, count):
        from mlagents_envs.communicator_objects.command_pb2 import STEP
        from mlagents_envs.communicator_objects.unity_message_pb2 import UnityMessageProto

        self.retire_shared(boundary,count)
        response = UnityMessageProto()
        response.header.status = 200
        response.unity_input.rl_input.command = STEP
        return response

    def reset_replies(self, boundaries):
        from mlagents_envs.communicator_objects.command_pb2 import RESET
        from mlagents_envs.communicator_objects.unity_message_pb2 import UnityMessageProto

        if (len(boundaries) != self.arena_count
                or {b.arena: b for b in boundaries}
                   != {arena: record[0] for arena, record in self._expected.items()}):
            raise ArenaProtocolError("Reset requires all outstanding arena frames.")
        replies = []
        for boundary in boundaries:
            response = UnityMessageProto()
            response.header.status = 200
            response.unity_input.rl_input.command = RESET
            replies.append((boundary, response))
        self._expected.clear()
        return replies

    def require_drained(self):
        if self._expected:
            raise ArenaProtocolError("Arena codec still owns action obligations.")


class _LegacyMailbox:
    """Bridge the pinned synchronous Academy handshake to the aio server."""

    def __init__(self, loop):
        from threading import Condition

        self.loop = loop
        self.condition = Condition()
        self.pending = None
        self.closed = False

    async def exchange(self, request, context):
        import grpc

        future = self.loop.create_future()
        with self.condition:
            rejected = self.closed or self.pending is not None
            if not rejected:
                self.pending = [request, future, False]
                self.condition.notify_all()
        if rejected:
            await context.abort(grpc.StatusCode.FAILED_PRECONDITION,
                                "Overlapping legacy Academy exchange.")
        try:
            return await future
        except asyncio.CancelledError:
            self.close()
            raise

    def poll(self, timeout=0):
        with self.condition:
            return self.condition.wait_for(
                lambda: self.closed or (
                    self.pending is not None and not self.pending[2]),
                timeout,
            )

    def recv(self):
        with self.condition:
            self.condition.wait_for(
                lambda: self.closed or (
                    self.pending is not None and not self.pending[2]))
            if self.closed:
                raise EOFError("Legacy Academy mailbox closed.")
            request = self.pending[0]
            self.pending[0] = None
            self.pending[2] = True
            return request

    def send(self, response):
        with self.condition:
            if self.closed or self.pending is None or not self.pending[2]:
                raise BrokenPipeError("No matching legacy Academy request.")
            future = self.pending[1]
            self.pending = None

        def complete():
            if not future.done():
                future.set_result(response)

        self.loop.call_soon_threadsafe(complete)

    def close(self):
        with self.condition:
            if self.closed:
                return
            self.closed = True
            pending, self.pending = self.pending, None
            self.condition.notify_all()
        if pending is not None:
            try:
                self.loop.call_soon_threadsafe(pending[1].cancel)
            except RuntimeError:
                pass


class ArenaRpcServer:
    """One loopback aio server per Unity player.

    The communicator retains its single synchronous pipe loop and vendor
    initialization APIs. The server loop owns all RPC futures. A small
    notification pipe exposes received frames to multiprocessing.connection.wait
    on both Linux and Windows; protobuf objects remain in process, not in
    the pipe. There is one event-loop thread per player, never per arena.
    """

    def __init__(self, port, arena_count):
        from concurrent.futures import Future
        from multiprocessing import Pipe
        from threading import Lock, Thread

        self.port = port
        self.arena_count = arena_count
        self.reader, self._writer = Pipe(duplex=False)
        self._incoming = deque()
        self._incoming_lock = Lock()
        self._received = deque()
        self._started = Future()
        self._thread = Thread(target=self._run, name="bees-arena-rpc", daemon=True)
        self._thread.start()
        try:
            self._started.result()
        except BaseException:
            self._thread.join()
            self.reader.close()
            self._writer.close()
            raise

    def _run(self):
        try:
            asyncio.run(self._serve())
        except BaseException as exc:
            if not self._started.done():
                self._started.set_exception(exc)
            else:
                self._notify(exc)

    def _notify(self, item):
        # One readiness byte per nonempty mailbox, not per arena.
        # The lock covers the transition and byte consumption together:
        # a publisher cannot race an emptying reader and lose a wakeup.
        with self._incoming_lock:
            wake = not self._incoming
            self._incoming.append(item)
            if wake:
                self._writer.send_bytes(b"1")

    async def _serve(self):
        import grpc
        from mlagents_envs.communicator_objects.unity_to_external_pb2_grpc import (
            add_UnityToExternalProtoServicer_to_server,
        )

        self._loop = asyncio.get_running_loop()
        self._stop = asyncio.Event()
        self.parent_conn = _LegacyMailbox(self._loop)
        self.router = ArenaRpcRouter(self.arena_count)
        self.servicer = ArenaRpcServicer(self.router, self.parent_conn.exchange)
        server = grpc.aio.server(options=(("grpc.so_reuseport", 0),))
        pump = None
        try:
            add_UnityToExternalProtoServicer_to_server(self.servicer, server)
            bound = server.add_insecure_port("127.0.0.1:" + str(self.port))
            if not bound or (self.port != 0 and bound != self.port):
                raise RuntimeError("Unity arena RPC port could not be bound.")
            self.port = bound
            await server.start()
            pump = asyncio.create_task(self._pump_requests())
            self._started.set_result(None)
            await self._stop.wait()
        finally:
            self.router.close()
            self.parent_conn.close()
            if pump is not None:
                pump.cancel()
                await asyncio.gather(pump, return_exceptions=True)
            await server.stop(0)

    async def _pump_requests(self):
        try:
            while True:
                self._notify(await self.router.receive())
        except ArenaTransportClosed as exc:
            if not self._stop.is_set():
                self._notify(exc)

    def receive_ready(self):
        """Drain only frames already queued; never wait for more arenas."""
        if not self._received:
            self.reader.recv_bytes()
            with self._incoming_lock:
                self._received, self._incoming = self._incoming, self._received
        while self._received:
            item = self._received.popleft()
            if isinstance(item, BaseException):
                raise item
            yield item

    def _on_loop(self, function, *args):
        async def call():
            return function(*args)

        if not self._thread.is_alive():
            raise ArenaTransportClosed("Arena RPC server stopped.")
        return asyncio.run_coroutine_threadsafe(call(), self._loop).result()

    def enable_tagged(self):
        # Called before releasing the negotiated startup RESET response.
        # No ordinary untagged rollout is allowed after this transition.
        def enable():
            if self.router.outstanding or self.servicer.tagged_enabled:
                raise ArenaProtocolError("Invalid arena transport activation.")
            self.servicer.tagged_enabled = True

        self._on_loop(enable)

    def reply(self, boundary, response):
        self.reply_ready(((boundary, response),))

    def reply_ready(self, replies):
        # One event-loop notification for an already available action
        # cohort. Futures are still individually owned by their arenas.
        def complete():
            try:
                self.router.reply_ready(replies)
            except ArenaProtocolError:
                self.router.close()

        if not self._thread.is_alive():
            raise ArenaTransportClosed("Arena RPC server stopped.")
        self._loop.call_soon_threadsafe(complete)

    def reset(self, replies, epoch):
        self._on_loop(self.router.reset, replies, epoch)

    def stop(self, grace=0):
        if self._thread.is_alive():
            self._loop.call_soon_threadsafe(self._stop.set)
            self._thread.join()
        self.reader.close()
        self._writer.close()
