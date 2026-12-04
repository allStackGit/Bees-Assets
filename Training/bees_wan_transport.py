"""Per-uploader adaptive lossless trajectory encoding.

Use accepted requests to estimate CPU and link costs. Never change an encoded
cohort during retries or choose raw on an unmeasured slow link.
"""
from __future__ import annotations

import math
import pickle
import struct
from dataclasses import dataclass
from typing import Any, NamedTuple


HYBRID_SELF_PLAY_FLAG = "--bees-hybrid-self-play-latest-ratio"


def hybrid_self_play_ratio(run_options):
    """The native learner and its collectors must agree on the Unity role ABI."""
    args = getattr(getattr(run_options, "env_settings", None), "env_args", None) or []
    if HYBRID_SELF_PLAY_FLAG not in args:
        return None
    if args.count(HYBRID_SELF_PLAY_FLAG) != 1:
        raise ValueError("Duplicate hybrid self-play configuration.")
    index = args.index(HYBRID_SELF_PLAY_FLAG)
    if index + 1 >= len(args):
        raise ValueError("Missing hybrid self-play latest ratio.")
    ratio = float(args[index + 1])
    if not math.isfinite(ratio) or not 0 <= ratio <= 1:
        raise ValueError("Hybrid self-play latest ratio must be in [0, 1].")
    return ratio


def hybrid_self_play_behaviors(ratio):
    return {f"BeesRL1v1?team={team}" for team in range(4 if ratio < 1 else 2)}


def is_current_self_play_behavior(behavior_id):
    return behavior_id in ("BeesRL1v1?team=0", "BeesRL1v1?team=1")


# Protocol 5 separates large contiguous observation buffers from pickle's
# object graph. The broker can validate arrays directly over the received
# frame. The learner takes independently owned writable buffers; it does not
# retain shared-memory mappings or entire batches through a single array.
_FRAME_MAGIC = b"BEESBUF1"
_FRAME_HEADER = struct.Struct("!8sQQ")
_FRAME_LENGTH = struct.Struct("!Q")
_MIN_EXTERNAL_BUFFER = 4096


def encode_trajectory_frame(payload):
    chunks = []

    def externalize(buffer):
        view = buffer.raw()
        if view.nbytes < _MIN_EXTERNAL_BUFFER:
            return True
        chunks.append(view)
        return False

    metadata = pickle.dumps(payload, protocol=5, buffer_callback=externalize)
    if not chunks:
        return metadata
    table = b"".join(_FRAME_LENGTH.pack(chunk.nbytes) for chunk in chunks)
    return b"".join((
        _FRAME_HEADER.pack(_FRAME_MAGIC, len(metadata), len(chunks)),
        table, metadata, *chunks,
    ))


def decode_trajectory_frame(data, *, own_buffers=False):
    view = memoryview(data)
    if len(view) < len(_FRAME_MAGIC) or view[:len(_FRAME_MAGIC)] != _FRAME_MAGIC:
        return pickle.loads(view)
    if len(view) < _FRAME_HEADER.size:
        raise ValueError("Truncated WAN trajectory frame.")
    _, metadata_bytes, count = _FRAME_HEADER.unpack_from(view)
    table_end = _FRAME_HEADER.size + count * _FRAME_LENGTH.size
    data_start = table_end + metadata_bytes
    if not count or not metadata_bytes or data_start > len(view):
        raise ValueError("Invalid WAN trajectory frame header.")
    # Validate the complete frame before invoking pickle. No length-driven
    # allocations are made until the total is known to fit the received body.
    lengths = view[_FRAME_HEADER.size:table_end]
    total = data_start
    for (size,) in _FRAME_LENGTH.iter_unpack(lengths):
        if size < _MIN_EXTERNAL_BUFFER or total + size > len(view):
            raise ValueError("Invalid WAN trajectory external buffer length.")
        total += size
    if total != len(view):
        raise ValueError("Unexpected trailing WAN trajectory frame bytes.")

    def buffers():
        offset = data_start
        for (size,) in _FRAME_LENGTH.iter_unpack(lengths):
            chunk = view[offset:offset + size]
            # Only the learner mutates its own data or retains it after IPC
            # release. Admission is read-only and retains the original frame.
            yield bytearray(chunk) if own_buffers else chunk.toreadonly()
            offset += size

    external = buffers()
    value = pickle.loads(view[table_end:data_start], buffers=external)
    if next(external, None) is not None:
        raise ValueError("Unused external buffers in WAN trajectory frame.")
    return value


class TerminalExperience(NamedTuple):
    reward: float
    group_reward: float
    done: bool
    interrupted: bool


@dataclass(frozen=True)
class TrajectoryExtent:
    """The pinned ML-Agents POCA/GhostTrainer step interface: length and final rewards.

    All per-experience training fields live in the AgentBuffer. Do not silently
    reconstruct incomplete AgentExperience records for other trainer types.
    """

    count: int
    terminal: TerminalExperience

    def __len__(self):
        return self.count

    def __getitem__(self, index):
        if index in (-1, self.count - 1):
            return self.terminal
        raise TypeError("Prepared POCA trajectories expose only the terminal experience.")


@dataclass
class ObservedTeamTrajectory:
    """Real ship decisions plus the reward suffix observed after this segment.

    Policy versions belong to the original decisions, not the later completion.
    The uploader materializes the normal prepared POCA buffer without copying
    or manufacturing post-death observations.
    """
    trajectory: Any
    observed_team_tail: float
    collection_policy_versions: dict
    battle_duration_seconds: float | None = None

    def __getattr__(self, name):
        return getattr(object.__getattribute__(self, "trajectory"), name)


@dataclass
class PreparedPocaTrajectory:
    """Materialize stock ML-Agents 1.1.0 AgentBuffer on the rollout uploader.

    The buffer replaces, rather than accompanies, the original experience graph.
    Keep the exact bootstrap observations and terminal metadata needed by POCA
    and self-play. Only the learner adds normalization, values, rewards, GAE and
    optimizer state. The buffer has one learner owner after wire decoding.
    """

    agent_id: str
    behavior_id: str
    steps: TrajectoryExtent
    next_obs: Any
    next_group_obs: Any
    all_group_dones_reached: bool
    buffer: Any
    observed_team_tail: float | None = None
    battle_duration_seconds: float | None = None

    @classmethod
    def from_trajectory(cls, trajectory):
        last = trajectory.steps[-1]
        return cls(
            trajectory.agent_id, trajectory.behavior_id,
            TrajectoryExtent(len(trajectory.steps), TerminalExperience(
                last.reward, last.group_reward, last.done, last.interrupted,
            )),
            trajectory.next_obs, trajectory.next_group_obs,
            trajectory.all_group_dones_reached, trajectory.to_agentbuffer(),
            getattr(trajectory, "observed_team_tail", None),
            getattr(trajectory, "battle_duration_seconds", None),
        )

    @property
    def done_reached(self):
        return self.steps.terminal.done

    @property
    def interrupted(self):
        return self.steps.terminal.interrupted

    def to_agentbuffer(self):
        return self.buffer

    def replace_terminal_group_reward(self, reward):
        # The learner strips Bees' ELO-only marker before the wrapped POCA
        # trainer consumes the buffer. Keep terminal metadata and training
        # rewards synchronized without rematerializing the original steps.
        from mlagents.trainers.buffer import BufferKey

        self.buffer[BufferKey.GROUP_REWARD][-1] = reward
        self.steps = TrajectoryExtent(
            self.steps.count, self.steps.terminal._replace(group_reward=reward)
        )

    def validate(self):
        from mlagents.trainers.buffer import AgentBuffer, BufferKey

        if (type(self.steps) is not TrajectoryExtent
                or type(self.steps.count) is not int or self.steps.count <= 0
                or type(self.steps.terminal) is not TerminalExperience
                or not isinstance(self.buffer, AgentBuffer)
                or self.buffer.num_experiences != self.steps.count
                or any(len(field) != self.steps.count for field in self.buffer.values())):
            raise ValueError("Prepared POCA trajectory has an invalid experience count or buffer.")
        tail = getattr(self, "observed_team_tail", None)
        if tail is not None and (not isinstance(tail, (int, float))
                                 or isinstance(tail, bool) or not math.isfinite(tail)):
            raise ValueError("Prepared POCA trajectory has a nonfinite observed team return.")
        duration = getattr(self, 'battle_duration_seconds', None)
        if duration is not None and (type(duration) not in (int, float) or not math.isfinite(duration) or duration < 0):
            raise ValueError('Prepared POCA trajectory has invalid battle duration.')
        terminal = self.steps.terminal
        required = (BufferKey.ENVIRONMENT_REWARDS, BufferKey.GROUP_REWARD,
                    BufferKey.DONE, BufferKey.GROUP_DONES)
        if (any(key not in self.buffer for key in required)
                or self.buffer[BufferKey.ENVIRONMENT_REWARDS][-1] != terminal.reward
                or self.buffer[BufferKey.GROUP_REWARD][-1] != terminal.group_reward
                or bool(self.buffer[BufferKey.DONE][-1]) != bool(terminal.done)
                or all(self.buffer[BufferKey.GROUP_DONES][-1]) != self.all_group_dones_reached):
            raise ValueError("Prepared POCA terminal metadata differs from the training buffer.")


def supports_prepared_poca(settings):
    return (getattr(settings, "trainer_type", None) == "poca"
            and getattr(getattr(settings, "network_settings", None), "memory", None) is None)


def supports_full_team_returns(settings):
    """Use observed suffixes only for the undiscounted extrinsic Monte Carlo objective."""
    if not supports_prepared_poca(settings):
        return False
    if float(getattr(settings.hyperparameters, "lambd", 0)) != 1.0:
        return False
    signals = {
        getattr(key, "value", key): value
        for key, value in getattr(settings, "reward_signals", {}).items()
    }
    return set(signals) == {"extrinsic"} and float(signals["extrinsic"].gamma) == 1.0


class UploadEncoding:
    def __init__(self):
        self.cost = {}
        self.wire_ratio = None
        self.wire_seconds_per_byte = None
        self.successes = 0
        self.raw_cooldown_until = 0

    def choose_raw(self, size, limit, timeout):
        if size <= 0 or size > limit or self.wire_seconds_per_byte is None:
            return False
        if self.successes < self.raw_cooldown_until:
            return False
        # The observed request includes broker processing and is therefore a
        # deliberately pessimistic estimate of raw transmission duration.
        if size*self.wire_seconds_per_byte > timeout/3:
            return False
        if True not in self.cost:
            return True
        if False not in self.cost:
            return False
        preferred = self.cost[True] < self.cost[False]
        # A periodic alternate sample allows recovery when link or CPU load
        # changes. Only a newly encoded cohort is eligible for exploration.
        if self.successes % 32 == 31:
            return not preferred
        return preferred

    def observe(self, raw, size, wire_bytes, encode_seconds, request_seconds):
        if min(size,wire_bytes,request_seconds)<=0 or encode_seconds<0:
            return
        self.successes += 1
        rate = (encode_seconds+request_seconds)/size
        prior = self.cost.get(raw)
        self.cost[raw] = rate if prior is None else 0.8*prior+0.2*rate
        link = request_seconds/wire_bytes
        previous = self.wire_seconds_per_byte
        self.wire_seconds_per_byte = link if previous is None else 0.8*previous+0.2*link
        if not raw:
            ratio = wire_bytes/size
            self.wire_ratio = ratio if self.wire_ratio is None else 0.8*self.wire_ratio+0.2*ratio

    def raw_failed(self):
        self.raw_cooldown_until = self.successes+32
