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
        obligation = self._pending.get(boundary.arena)
        if (self._closed or obligation is None or obligation.boundary != boundary
                or not obligation.delivered or obligation.reply.done()):
            raise ArenaProtocolError("No matching delivered arena RPC obligation.")
        del self._pending[boundary.arena]
        obligation.reply.set_result(response)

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
