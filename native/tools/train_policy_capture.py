"""Run one MA-POCA update on observed native decision intervals."""

import argparse
from array import array
from bisect import bisect_left, bisect_right, insort
from collections import OrderedDict, defaultdict, deque
from collections.abc import Mapping
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager, nullcontext
import hashlib
from itertools import chain, pairwise
import json
import os
import pickle
import random
import re
import struct
import tempfile
from pathlib import Path
import sys
import time

if __name__ == "__main__":
    sys.dont_write_bytecode = True
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

import numpy as np

_TRAINING_DIRECTORY = str(Path(__file__).resolve().parents[2] / "Training")
if _TRAINING_DIRECTORY not in sys.path:
    sys.path.insert(0, _TRAINING_DIRECTORY)

from policy_worker import file_sha256, stream_sha256
from read_policy_capture import capture_frames
from native_training_outcomes import accumulate_training_outcome, record_combat_hit
from native_training_artifacts import (
    DigestWriter, sync_directory, read_pinned_rollout_list, publish_new_file, learner_runtime_sha256,
    publish_verified_snapshot, load_unique_json, open_regular_artifact, read_bounded_snapshot,
)
from native_gpu_allocation import OptimizerResourceSampler
from native_mission_contract import (
    OBJECTIVE_START as NATIVE_MISSION_ACTIVE_INDEX,
    MISSION_FEATURE_SLOTS, OBJECTIVE_WIDTH, verified_policy_observations,
)

# A resident service retains imported Python modules across rounds. Pin their
# source at process startup so a later round cannot attest to newer files
# while executing the previously imported implementation.
_LOADED_LEARNER_SOURCE_SHA = learner_runtime_sha256()
_RESIDENT_LEARNER = None
_RESIDENT_DISTRIBUTED_SERVICE = False
_PENDING_RESIDENT_LEARNER = None
MAX_LEARNER_DOCUMENT_BYTES = 16 * 1024 * 1024
MAX_JOURNAL_RECORD_BYTES = 64 * 1024 * 1024


def native_journal_records(stream):
    """Read complete records within the native journal writer's limit."""
    while True:
        line = stream.readline(MAX_JOURNAL_RECORD_BYTES + 1)
        if not line:
            return
        size = len(line) if isinstance(line, bytes) else len(line.encode("utf-8"))
        newline = b"\n" if isinstance(line, bytes) else "\n"
        if size > MAX_JOURNAL_RECORD_BYTES or not line.endswith(newline):
            raise ValueError("native journal record is oversized or incomplete")
        yield line


def read_learner_document(path):
    """Read bounded configuration bytes once for parsing and identity."""
    return read_bounded_snapshot(Path(path).resolve(strict=True), MAX_LEARNER_DOCUMENT_BYTES)
_TORCH_THREAD_COUNT = None
_TORCH_THREAD_CONFIGURATION_SET = False


def native_learner_numerical_environment(torch, device):
    """Portable numerical-library identity for distributed learner agreement."""
    return {
        "torch": str(torch.__version__),
        "torch_git": str(torch.version.git_version),
        "numpy": str(np.__version__),
        "cuda": torch.version.cuda,
        "hip": torch.version.hip,
        "cudnn": (
            torch.backends.cudnn.version()
            if device.type == "cuda" and torch.version.cuda is not None else None
        ),
    }


def seed_native_learner_streams(torch, device, seed):
    """Set the round's sampling streams independently of model construction."""
    random.seed(seed)
    np.random.seed(seed & 0xffffffff)
    torch.manual_seed(seed)
    if device.type == "cuda":
        torch.cuda.manual_seed_all(seed)


@contextmanager
def native_distributed_stage(torch, workers, name):
    """Propagate local validation failures before peers enter the next stage."""
    if workers == 1:
        yield
        return
    failure = None
    try:
        yield
    except Exception as error:
        failure = error
    reports = [None] * workers
    message = None if failure is None else f"{type(failure).__name__}: {failure}"[:1000]
    torch.distributed.all_gather_object(reports, message)
    for rank, report in enumerate(reports):
        if report is not None:
            raise RuntimeError(
                f"native learner {name} failed on rank {rank}: {report}"
            ) from failure


def clear_resident_learner():
    """Discard in-memory learner state after an unsuccessful service request."""
    global _RESIDENT_LEARNER, _PENDING_RESIDENT_LEARNER
    _RESIDENT_LEARNER = None
    _PENDING_RESIDENT_LEARNER = None


def enable_resident_distributed_learner():
    """Keep the local service's initialized process group and rank state."""
    global _RESIDENT_DISTRIBUTED_SERVICE
    import torch

    if not torch.distributed.is_initialized() or torch.distributed.get_world_size() < 2:
        raise RuntimeError("resident distributed learner requires an initialized process group")
    _RESIDENT_DISTRIBUTED_SERVICE = True


def _retain_native_learner(trainer, checkpoint_sha, config_sha, device, torch_threads):
    global _RESIDENT_LEARNER
    _RESIDENT_LEARNER = {
        "trainer": trainer,
        "checkpoint_sha256": checkpoint_sha,
        "trainer_config_sha256": config_sha,
        "device": str(device),
        "torch_threads": torch_threads,
    }


def resident_distributed_checkpoint_sha256():
    if not _RESIDENT_DISTRIBUTED_SERVICE or _RESIDENT_LEARNER is None:
        raise RuntimeError("native learner has no committed resident checkpoint")
    return _RESIDENT_LEARNER["checkpoint_sha256"]


def commit_resident_distributed_checkpoint(checkpoint_sha):
    """Bind a non-publishing rank to the publisher's durable checkpoint."""
    global _PENDING_RESIDENT_LEARNER
    if (not _RESIDENT_DISTRIBUTED_SERVICE or _PENDING_RESIDENT_LEARNER is None or
            not isinstance(checkpoint_sha, str) or
            re.fullmatch(r"[a-f0-9]{64}", checkpoint_sha) is None):
        raise ValueError("invalid resident native checkpoint acknowledgement")
    trainer, config_sha, device, threads = _PENDING_RESIDENT_LEARNER
    _retain_native_learner(trainer, checkpoint_sha, config_sha, device, threads)
    _PENDING_RESIDENT_LEARNER = None


def configure_native_learner_threads(torch, effective_threads):
    """Set Torch's process-wide pools once, before any learner work."""
    global _TORCH_THREAD_COUNT, _TORCH_THREAD_CONFIGURATION_SET
    if not _TORCH_THREAD_CONFIGURATION_SET:
        torch.set_num_threads(effective_threads)
        torch.set_num_interop_threads(effective_threads)
        _TORCH_THREAD_COUNT = effective_threads
        _TORCH_THREAD_CONFIGURATION_SET = True
    elif _TORCH_THREAD_COUNT != effective_threads:
        raise ValueError("resident learner cannot change Torch thread counts")


def publish_immutable_optimizer_artifact(destination, writer, *, binary=False):
    """Commit a final optimizer artifact only after its bytes are durable.

    An interrupted rank may leave a private staging file, never a partial
    checkpoint, model manifest, node consensus or training metrics at the
    authoritative path. Publication is create-only on Windows and Linux.
    """
    temporary = None
    digest_writer = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w+b" if binary else "w+", encoding=None if binary else "utf-8",
            prefix="." + destination.name + "-", suffix=".pending",
            dir=destination.parent, delete=False,
        ) as stream:
            temporary = Path(stream.name)
            if binary:
                digest_writer = DigestWriter(stream)
            writer(digest_writer if binary else stream)
            stream.flush()
            os.fsync(stream.fileno())
        publish_new_file(temporary, destination)
        sync_directory(destination.parent)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return digest_writer.digest.hexdigest() if digest_writer is not None else None


def _agent_decision_periods(context, agents):
    """Resolve captured per-agent clocks, retaining the legacy episode default."""
    default = context.get("decision_period")
    if type(default) is not int or default <= 0:
        raise ValueError("native episode has an invalid default decision period")
    configured = context.get("decision_period_by_agent", {})
    if not isinstance(configured, dict):
        raise ValueError("native episode has an invalid per-agent decision period map")
    allowed = {int(agent) for agent in agents}
    periods = {}
    for agent in allowed:
        value = configured.get(str(agent), configured.get(agent, default))
        if type(value) is not int or value <= 0:
            raise ValueError("native episode has an invalid per-agent decision period")
        periods[agent] = value
    if any(not str(key).isdigit() or int(key) not in allowed for key in configured):
        raise ValueError("native episode period map references an unknown group Agent")
    return periods


class _CaptureRowView:
    """Keep one row of an immutable mmap-backed frame without copying it."""

    __slots__ = ("_frame", "_index")

    def __init__(self, frame, index):
        self._frame = frame
        self._index = index

    def __getitem__(self, field):
        return self._frame.columns[field][self._index]


class _CaptureFrameView:
    """Cache column views once for all retained rows from one capture frame."""

    __slots__ = ("columns",)

    def __init__(self, rows):
        self.columns = {name: rows[name] for name in rows.dtype.names}

# Keep a bounded pointer window for each dynamic learner. The observation
# arrays themselves are released as soon as they fall outside that window;
# occasional batch compaction also releases the otherwise-growing list slots.
DYNAMIC_OBSERVATION_COMPACT_INTERVAL = 4096
OBSERVATION_VALIDATION_CHUNK_ROWS = 256
ACTION_MASK_CACHE_MAX_ENTRIES = 4096
_CAPTURE_DECISION_INDEX = struct.Struct("<QQIIQQBB")
_CAPTURE_DECISION_DTYPE = np.dtype([
    ("tick", "<u8"), ("agent", "<u8"), ("slot", "<u4"), ("row", "<u4"),
    ("ship", "<u8"), ("binding", "<u8"), ("team", "u1"), ("opponent", "u1"),
])
assert _CAPTURE_DECISION_DTYPE.itemsize == _CAPTURE_DECISION_INDEX.size


def _capture_episode_row_groups(columns, *, grouped_first=False):
    """Group frame indices without copying observation payloads."""
    world, episode = columns["world"], columns["episode"]
    if not len(world):
        return
    changes = np.flatnonzero(
        (world[1:] != world[:-1]) | (episode[1:] != episode[:-1])
    ) + 1
    # Most inference frames already contain contiguous episode blocks.
    # Avoid sorting their indices when each episode occurs only once.
    if len(changes) < 64:
        starts = np.concatenate(([0], changes))
        stops = np.concatenate((changes, [len(world)]))
        keys = [(int(world[start]), int(episode[start])) for start in starts]
        if len(set(keys)) == len(keys):
            groups = range(len(keys))
            if grouped_first:
                agents = columns["group_agent"]
                groups = sorted(groups, key=lambda i: (
                    not np.any(agents[starts[i]:stops[i]]), int(starts[i]),
                ))
            for group in groups:
                yield keys[group], np.arange(starts[group], stops[group], dtype=np.intp)
            return
    order = np.lexsort((episode, world))
    sorted_world, sorted_episode = world[order], episode[order]
    changes = np.flatnonzero(
        (sorted_world[1:] != sorted_world[:-1]) |
        (sorted_episode[1:] != sorted_episode[:-1])
    ) + 1
    offsets = np.concatenate(([0], changes))
    stops = np.concatenate((changes, [len(order)]))
    priority = (
        np.where(columns["group_agent"][order] != 0, order, len(order))
        if grouped_first else order
    )
    first = np.minimum.reduceat(priority, offsets)
    for group in np.argsort(first, kind="stable"):
        indices = order[offsets[group]:stops[group]]
        row = indices[0]
        yield (int(world[row]), int(episode[row])), indices


def _capture_group_members(members):
    """Keep normal uint64 agent IDs compact and searchable in batches."""
    if all(type(agent) is int and 0 <= agent < 1 << 64 for agent in members):
        return np.sort(np.asarray(members, dtype=np.uint64))
    return frozenset(members)


def _capture_group_members_valid(members, agents):
    agents = agents[agents != 0]
    if not len(agents):
        return True
    if isinstance(members, frozenset):
        return all(int(agent) in members for agent in np.unique(agents))
    if not len(members):
        return False
    positions = np.searchsorted(members, agents)
    return bool(np.all(positions < len(members)) and
                np.all(members[positions] == agents))


def _validate_finite_observations(rows):
    """Check capture observations in bounded vectorized blocks."""
    observations = rows["observations"]
    for start in range(0, len(rows), OBSERVATION_VALIDATION_CHUNK_ROWS):
        stop = min(len(rows), start + OBSERVATION_VALIDATION_CHUNK_ROWS)
        if not np.isfinite(observations[start:stop]).all():
            raise ValueError("nonfinite policy boundary observation")


def _cached_action_masks(row, cache):
    """Reuse flattened masks with a fixed cap across long learner rounds."""
    while len(cache) > ACTION_MASK_CACHE_MAX_ENTRIES:
        del cache[next(iter(cache))]
    key = bytes(row["fire_allowed"]), bytes(row["special_allowed"])
    mask = cache.get(key)
    if mask is None:
        branches = [np.array([False, not bit]) for bit in row["fire_allowed"]]
        branches.append(row["special_allowed"] == 0)
        mask = np.empty(sum(branch.size for branch in branches), dtype=np.int64)
        offset = 0
        for branch in branches:
            end = offset + branch.size
            np.subtract(1, branch, out=mask[offset:end])
            offset = end
        # AgentBuffer retains its input array. Shared cache entries are safe
        # because the trajectory and PPO paths only read action masks.
        mask.flags.writeable = False
        if len(cache) >= ACTION_MASK_CACHE_MAX_ENTRIES:
            del cache[next(iter(cache))]
        cache[key] = mask
    else:
        move_to_end = getattr(cache, "move_to_end", None)
        if move_to_end is not None:
            move_to_end(key)
    return mask


class GroupRewardSeries:
    """Compact source-order group rewards with float64 journal precision.

    Every reward from a completed world is needed to attribute PPO group
    returns. Two typed arrays avoid one Python tuple and two boxed objects
    per event; maintain the original timestamp and amount iteration contract.
    """
    __slots__ = ("ticks", "amounts")

    def __init__(self):
        self.ticks = array("Q")
        self.amounts = array("d")

    def add(self, tick, amount):
        self.ticks.append(tick)
        self.amounts.append(amount)

    def __iter__(self):
        return zip(self.ticks, self.amounts)

    def prefix(self):
        # Cumulative group rewards are float64 in the original learner.
        # Take a borrowed numeric view; neither source array is modified
        # once an episode has completed.
        cumulative = np.empty(len(self.amounts) + 1, dtype=np.float64)
        cumulative[0] = 0.0
        np.cumsum(np.frombuffer(self.amounts, dtype=np.float64), out=cumulative[1:])
        return self.ticks, cumulative


class GroupRewardStore:
    """Bound resident journal reward payloads across interleaved episodes.

    Completed chunks live in a disposable file. Each series links its own
    chunks, so the index stays constant-sized even for a long-running world.
    The capture reader materializes only the episode being handed to PPO.
    """
    _header = struct.Struct("<qQ")
    _chunk_events = 4096
    _resident_events = 524288

    def __init__(self):
        self._pending = OrderedDict()
        self._count = 0
        self._file = None

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if self._file is not None:
            self._file.close()
        self._pending.clear()

    def series(self):
        return _StoredGroupRewards(self)

    def added(self, series):
        self._count += 1
        self._pending[series] = None
        self._pending.move_to_end(series)
        if len(series.pending.ticks) >= self._chunk_events:
            self.flush(series)
        while self._count > self._resident_events:
            self.flush(next(iter(self._pending)))

    def remove_pending(self, series):
        self._pending.pop(series, None)
        self._count -= len(series.pending.ticks)

    def flush(self, series):
        pending = series.pending
        if not pending.ticks:
            return
        if self._file is None:
            self._file = tempfile.TemporaryFile()
        self._file.seek(0, os.SEEK_END)
        offset = self._file.tell()
        self._file.write(self._header.pack(series.head, len(pending.ticks)))
        self._file.write(memoryview(pending.ticks).cast("B"))
        self._file.write(memoryview(pending.amounts).cast("B"))
        series.head = offset
        series.spilled += len(pending.ticks)
        series.finite &= bool(np.isfinite(np.frombuffer(pending.amounts, dtype=np.float64)).all())
        self.remove_pending(series)
        series.pending = GroupRewardSeries()

    def materialize(self, series):
        if not series.spilled:
            # Transfer ownership on the common short-episode path. No numeric
            # copy is needed when the series never touched the spool.
            result = series.pending
            self.remove_pending(series)
            series.pending = GroupRewardSeries()
            return result
        result = GroupRewardSeries()
        count = series.spilled + len(series.pending.ticks)
        result.ticks = array("Q", [0]) * count
        result.amounts = array("d", [0]) * count
        ticks = memoryview(result.ticks).cast("B")
        amounts = memoryview(result.amounts).cast("B")
        end = series.spilled
        tick_size, amount_size = result.ticks.itemsize, result.amounts.itemsize
        ticks[end * tick_size:] = memoryview(series.pending.ticks).cast("B")
        amounts[end * amount_size:] = memoryview(series.pending.amounts).cast("B")
        offset = series.head
        while offset != -1:
            self._file.seek(offset)
            header = self._file.read(self._header.size)
            previous, rows = self._header.unpack(header)
            start = end - rows
            if start < 0:
                raise ValueError("invalid native reward spool chunk")
            for target, size in ((ticks, tick_size), (amounts, amount_size)):
                destination = target[start * size:end * size]
                if self._file.readinto(destination) != len(destination):
                    raise ValueError("truncated native reward spool")
            offset, end = previous, start
        if end:
            raise ValueError("incomplete native reward spool")
        self.remove_pending(series)
        series.pending = GroupRewardSeries()
        return result


class _StoredGroupRewards:
    def __init__(self, store):
        self.store = store
        self.pending = GroupRewardSeries()
        self.head = -1
        self.spilled = 0
        self.last_tick = None
        self.finite = True

    def add(self, tick, amount):
        self.pending.add(tick, amount)
        self.last_tick = tick
        self.store.added(self)

    def valid(self, final_tick):
        return ((self.last_tick is None or self.last_tick <= final_tick) and self.finite and
                np.isfinite(np.frombuffer(self.pending.amounts, dtype=np.float64)).all())

    def __len__(self):
        return self.spilled + len(self.pending.ticks)

    def materialize(self):
        return self.store.materialize(self)

    def discard(self):
        self.store.remove_pending(self)
        self.pending = GroupRewardSeries()


class TerminalStore:
    """Spool finalized records and bound both payload and identity caches.

    The private temporary files contain only records parsed from the
    authenticated journal. The ordered identity index spills to SQLite
    when it outgrows its small in-memory representation.
    """
    _identity = struct.Struct(">QQ")
    _memory_index_limit = 65536

    def __init__(self):
        self._file = None
        self._db = None
        self._locations = {}
        self._location_cache = OrderedDict()
        self._count = self._selected_count = self._ordinal = 0
        self._cache = OrderedDict()
        self._cache_bytes = 0
        self.all = _TerminalView(self, False)
        self.selected = _TerminalView(self, True)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        try:
            if self._db is not None:
                self._db.close()
        finally:
            if self._file is not None:
                self._file.close()
            self._cache.clear()

    def _spill_index(self):
        import sqlite3

        # Preparation and ordered consumption may occur on different
        # threads, but ownership is handed off and never concurrent.
        db = sqlite3.connect("", check_same_thread=False)
        self._db = db
        db.execute("PRAGMA journal_mode=OFF")
        db.execute("PRAGMA synchronous=OFF")
        db.execute("PRAGMA cache_size=-4096")
        db.execute("PRAGMA mmap_size=0")
        db.execute("CREATE TABLE terminals (ordinal INTEGER PRIMARY KEY, "
                   "identity BLOB UNIQUE NOT NULL, offset INTEGER NOT NULL, "
                   "size INTEGER NOT NULL, selected INTEGER NOT NULL)")
        db.executemany(
            "INSERT INTO terminals VALUES (?, ?, ?, ?, ?)",
            ((ordinal, self._identity.pack(*key), offset, size, selected)
             for key, (ordinal, offset, size, selected) in self._locations.items()),
        )
        db.commit()
        self._locations.clear()

    def location(self, key, selected=False):
        if self._db is None:
            record = self._locations.get(key)
            return (record[1:3] if record is not None and
                    (not selected or record[3]) else None)
        record = self._location_cache.get(key)
        if record is None:
            record = self._db.execute(
                "SELECT offset, size, selected FROM terminals WHERE identity=?",
                (self._identity.pack(*key),),
            ).fetchone()
            if record is None:
                return None
            self._location_cache[key] = record
            if len(self._location_cache) > 8192:
                self._location_cache.popitem(last=False)
        else:
            self._location_cache.move_to_end(key)
        return record[:2] if not selected or record[2] else None

    def add(self, key, row, selected, state):
        if self.location(key) is not None:
            raise ValueError("duplicate episode terminal")
        if self._file is None:
            self._file = tempfile.TemporaryFile()
        raw = pickle.dumps((row, state), protocol=5)
        self._file.seek(0, os.SEEK_END)
        offset, size = self._file.tell(), len(raw)
        self._file.write(raw)
        if self._db is None and self._count >= self._memory_index_limit:
            self._spill_index()
        if self._db is None:
            self._locations[key] = self._ordinal, offset, size, int(selected)
        else:
            self._db.execute("INSERT INTO terminals VALUES (?, ?, ?, ?, ?)",
                             (self._ordinal, self._identity.pack(*key), offset, size, int(selected)))
            if self._ordinal % 8192 == 0:
                self._db.commit()
        self._ordinal += 1
        self._count += 1
        self._selected_count += int(selected)

    def keys(self, selected):
        if self._db is None:
            return (key for key, record in self._locations.items() if not selected or record[3])
        query = "SELECT identity FROM terminals"
        if selected:
            query += " WHERE selected=1"
        query += " ORDER BY ordinal"
        return (self._identity.unpack(row[0]) for row in self._db.execute(query))

    def remove(self, key, selected):
        location = self.location(key, selected)
        if location is None:
            return None
        was_selected = self.location(key, True) is not None
        if self._db is None:
            if selected:
                ordinal, offset, size, _ = self._locations[key]
                self._locations[key] = ordinal, offset, size, 0
            else:
                del self._locations[key]
        else:
            statement = ("UPDATE terminals SET selected=0 WHERE identity=?" if selected
                         else "DELETE FROM terminals WHERE identity=?")
            self._db.execute(statement, (self._identity.pack(*key),))
            self._location_cache.pop(key, None)
            if not selected and self._count % 8192 == 0:
                self._db.commit()
        if was_selected:
            self._selected_count -= 1
        if not selected:
            self._count -= 1
        return location

    def read(self, key, location):
        cached = self._cache.get(key)
        if cached is not None:
            self._cache.move_to_end(key)
            return cached[0]
        offset, size = location
        self._file.seek(offset)
        raw = self._file.read(size)
        if len(raw) != size:
            raise ValueError("truncated native terminal spool")
        row = pickle.loads(raw)
        # Keep at most one oversized episode so its consumers can reuse it.
        while self._cache and (len(self._cache) >= 128 or
                               self._cache_bytes + size > 16 * 1024 * 1024):
            _, (_, evicted_size) = self._cache.popitem(last=False)
            self._cache_bytes -= evicted_size
        self._cache[key] = row, size
        self._cache_bytes += size
        return row

    def release(self, key):
        cached = self._cache.pop(key, None)
        if cached is not None:
            self._cache_bytes -= cached[1]


class _TerminalView(Mapping):
    def __init__(self, store, selected):
        self.store = store
        self.selected = selected

    def __getitem__(self, key):
        location = self.store.location(key, self.selected)
        if location is None:
            raise KeyError(key)
        return self.store.read(key, location)[0]

    def __contains__(self, key):
        return self.store.location(key, self.selected) is not None

    def __iter__(self):
        return self.store.keys(self.selected)

    def __len__(self):
        return self.store._selected_count if self.selected else self.store._count

    def pop(self, key, default=None):
        location = self.store.remove(key, self.selected)
        if location is None:
            return default
        row = self.store.read(key, location)[0]
        if not self.selected:
            self.store.release(key)
        return row


class _TerminalStateView:
    """Access finalized lifecycle state through the terminal read cache."""
    def __init__(self, store, field, empty_factory):
        self.store = store
        self.field = field
        self.empty_factory = empty_factory

    def __getitem__(self, key):
        location = self.store.location(key, True)
        if location is None:
            return self.empty_factory()
        return self.store.read(key, location)[1][self.field]

    def get(self, key, default=None):
        return self[key] if self.store.location(key, True) is not None else default

    def pop(self, key, default=None):
        if self.store.location(key, True) is None:
            return default
        # The terminal is released immediately after its rollout. Avoid
        # rewriting the immutable spool merely to drop one field.
        return self[key]


class _TerminalRewardView:
    """Read finalized team rewards from the same episode spool."""
    def __init__(self, store):
        self.state = _TerminalStateView(store, "rewards", dict)

    def __getitem__(self, identity):
        key, team = identity
        rewards = self.state[key]
        return rewards[team] if team in rewards else GroupRewardSeries()

    def pop(self, identity, default=None):
        # The complete episode record is released after the rollout.
        return default



def split_rebound_policy_lifetimes(
    ticks, boundaries, terminal, retirements, admissions, rebindings, learning_agents,
    measurements=None, decision_periods=None, binding_periods=None,
):
    """Give each authenticated physical Agent lifetime a separate PPO trajectory.

    The source group Agent keeps its ID and group rewards across ships. Only
    these in-memory trajectory keys are distinct; no game Agent, model row,
    reward, observation, or journal identity is fabricated. A rebind is valid
    only after the previous physical binding's durable retirement and after
    the new binding has appeared in a genuine captured policy observation.
    """
    source_teams = {
        int(agent): int(team)
        for team, members in terminal["evaluation_context"]["group_agents_by_team"].items()
        for agent in members
    }
    teams = dict(source_teams)
    effective_periods = dict(decision_periods or {})
    next_lifetime = max(teams, default=0) + 1
    observed = defaultdict(dict)
    rebound_agents = {record[0] for record in rebindings}
    affected_frames = [[], []]
    frames_scanned = 0
    identity_lookups = 0
    policy_rows_examined = 0
    for source_index, source in enumerate((ticks, boundaries)):
        for tick, frame in source.items():
            frames_scanned += 1
            affected = False
            if len(rebound_agents) < len(frame):
                identity_lookups += len(rebound_agents)
                rows = ((agent, frame[agent]) for agent in rebound_agents
                        if agent in frame)
            else:
                policy_rows_examined += len(frame)
                rows = ((agent, row) for agent, row in frame.items()
                        if agent in rebound_agents)
            for agent, row in rows:
                affected = True
                binding = int(row["ship"]), int(row["binding_revision"])
                previous = observed[agent].get(binding)
                if previous is None or tick < previous:
                    observed[agent][binding] = tick
            if affected:
                affected_frames[source_index].append((tick, frame))

    logical_by_binding = {}
    enrolled = dict(admissions)
    learners = set(learning_agents)
    events_by_agent = defaultdict(list)
    for agent, ship, revision, side, joined in rebindings:
        events_by_agent[agent].append((ship, revision, side, joined))

    for agent, events in events_by_agent.items():
        if agent not in source_teams:
            raise ValueError("rebound policy Agent is not a registered group participant")
        events.sort(key=lambda item: item[3])
        if agent in admissions:
            previous = admissions[agent][:2]
            previous_start = admissions[agent][3]
        else:
            # The original source Agent's first binding was present at
            # episode start, not in the late-admission journal. It must
            # be proven by a captured decision or retirement boundary.
            candidates = {
                binding for binding, tick in observed[agent].items()
                if tick < events[0][3]
            }
            if len(candidates) != 1:
                raise ValueError("recycled source Agent lacks one authentic original binding")
            previous = next(iter(candidates))
            previous_start = 0
        for ship, revision, side, joined in events:
            current = ship, revision
            if (current == previous or current not in observed[agent] or
                    observed[agent][current] < joined or joined < previous_start or
                    retirements.get(previous) is None or
                    not previous_start <= retirements[previous] <= joined or
                    (agent, current) in logical_by_binding):
                raise ValueError("policy rebind lacks a completed prior physical trajectory")
            lifetime = next_lifetime
            next_lifetime += 1
            teams[lifetime] = source_teams[agent]
            if agent in effective_periods:
                effective_periods[lifetime] = effective_periods[agent]
            if binding_periods and (agent, ship, revision) in binding_periods:
                effective_periods[lifetime] = binding_periods[agent, ship, revision]
            enrolled[lifetime] = (ship, revision, side, joined)
            if agent in learning_agents:
                learners.add(lifetime)
            logical_by_binding[agent, current] = lifetime
            previous, previous_start = current, joined

    def split_frames(source, affected):
        # Rebinding affects only the source Agent's rows at its new physical
        # binding. Keep every other frame dictionary in place: duplicating
        # the complete episode here raises peak memory for large captures,
        # even though observations themselves are shared by reference.
        rebuilt = 0
        for tick, frame in affected:
            changes = []
            for agent, row in frame.items():
                if agent not in rebound_agents:
                    continue
                binding = int(row["ship"]), int(row["binding_revision"])
                lifetime = logical_by_binding.get((agent, binding), agent)
                if lifetime != agent:
                    changes.append((agent, lifetime))
            if not changes:
                continue
            lifetimes = dict(changes)
            updated = {}
            for agent, row in frame.items():
                lifetime = lifetimes.get(agent, agent)
                if lifetime in updated:
                    raise ValueError("two physical policy bindings share one trajectory slot")
                updated[lifetime] = row
            source[tick] = updated
            rebuilt += 1
        return source, rebuilt

    ticks, rebuilt_ticks = split_frames(ticks, affected_frames[0])
    boundaries, rebuilt_boundaries = split_frames(boundaries, affected_frames[1])
    if measurements is not None:
        measurements["rebound_frame_dictionaries_scanned"] = (
            measurements.get("rebound_frame_dictionaries_scanned", 0) + frames_scanned
        )
        measurements["rebound_frame_dictionaries_rebuilt"] = (
            measurements.get("rebound_frame_dictionaries_rebuilt", 0) +
            rebuilt_ticks + rebuilt_boundaries
        )
        measurements["rebound_frame_membership_lookups"] = (
            measurements.get("rebound_frame_membership_lookups", 0) + identity_lookups
        )
        measurements["rebound_policy_rows_examined"] = (
            measurements.get("rebound_policy_rows_examined", 0) + policy_rows_examined
        )
    return (
        ticks, boundaries, enrolled, teams, learners, effective_periods,
    )


def _validate_terminal_admissions(key, final, admissions, retirements, rebindings):
    entrants = admissions.get(key)
    if not entrants:
        return
    context = final["evaluation_context"]
    groups = context["group_agents_by_team"]
    original = {int(agent) for members in groups.values() for agent in members}
    for agent, (ship, revision, side, joined) in list(entrants.items()):
        team = context["group_team_by_side"].get(str(side))
        if (team is None or str(team) not in groups or
                joined > final["tick"] or
                (ship, revision) in retirements[key] and
                retirements[key][ship, revision] < joined):
            raise ValueError("native policy admission violates episode group or physical time")
        if agent in original:
            # An existing source Agent is being recycled onto a new
            # physical binding, not added to the group's membership.
            rebindings[key].insert(
                0, (agent, ship, revision, side, joined),
            )
            del entrants[agent]
        else:
            original.add(agent)
            groups[str(team)].append(agent)
    for agent, ship, revision, side, joined in rebindings[key]:
        team = context["group_team_by_side"].get(str(side))
        if (team is None or str(team) not in groups or
                agent not in groups[str(team)] or joined > final["tick"] or
                (ship, revision) in retirements[key] and
                retirements[key][ship, revision] < joined):
            raise ValueError("native rebound Agent changed its source group or physical time")
    for members in groups.values():
        members.sort()

def completed_rollouts(capture, journal, manifest, manifest_sha, checkpoint_sha,
                       learner_slot=None, stats=None, capture_digest=None,
                       journal_digest=None, prepare_barrier=False):
    # The spool belongs to the reader. Each emitted rollout owns its reward
    # arrays, so prefetching or closing the reader cannot invalidate them.
    with GroupRewardStore() as reward_store, TerminalStore() as terminal_store:
        yield from _completed_rollouts(
            capture, journal, manifest, manifest_sha, checkpoint_sha,
            learner_slot, stats, capture_digest, journal_digest, prepare_barrier,
            reward_store, terminal_store,
        )


def _completed_rollouts(capture, journal, manifest, manifest_sha, checkpoint_sha,
                        learner_slot, stats, capture_digest, journal_digest,
                        prepare_barrier, reward_store, terminal_store):
    models = {entry["slot"]: entry for entry in manifest["models"]}
    matching = {
        slot for slot, entry in models.items()
        if entry["backend"] == "mlagents" and entry["sha256"] == checkpoint_sha
    }
    if learner_slot is None:
        if not matching or matching != models.keys():
            raise ValueError("mixed-checkpoint captures require an explicit learner slot")
        learner_slots = matching
    else:
        if learner_slot not in matching:
            raise ValueError("learner slot must match the optimizer input checkpoint")
        learner_slots = {learner_slot}
    terminals = terminal_store.selected
    all_terminals = terminal_store.all
    pending_rewards = defaultdict(lambda: defaultdict(reward_store.series))
    reward_events = reward_payload_bytes = 0
    reward_row_bytes = array("Q").itemsize + array("d").itemsize
    ended_teams = defaultdict(dict)
    retirements = defaultdict(dict)
    admissions = defaultdict(dict)
    admission_periods = defaultdict(dict)
    # The same source ML-Agents Agent can complete a ship trajectory
    # and later bind another physical ship. Distinct journal receipts
    # authenticate each replacement; they are never inferred from an
    # untrusted change in captured ship ID.
    rebindings = defaultdict(list)
    # Separate O(1) binding-identity index; a long Queen wave must not
    # rescan every prior newborn for each new real admission.
    admitted_bindings = defaultdict(set)
    # Source combat hits are logged once per physical hit. Retain
    # aggregates, not individual hit events, until their episode closes.
    combat_by_episode = defaultdict(lambda: defaultdict(lambda: defaultdict(int)))
    journal_id = None
    run_id = None
    world_sequences = {}
    world_finals = {}
    with (journal.open("rb") if isinstance(journal, Path)
          else nullcontext(journal)) as stream:
        for sequence, line in enumerate(native_journal_records(stream)):
            if journal_digest is not None:
                if not isinstance(line, bytes):
                    raise TypeError("native journal hashing requires a binary stream")
                journal_digest.update(line)
            row = load_unique_json(line.decode("utf-8") if isinstance(line, bytes) else line)
            if journal_id is None:
                journal_id = row["journal_id"]
                run_id = row["run_id"]
            if (row.get("schema_version") != 2 or
                    not isinstance(journal_id, str) or not journal_id.strip() or
                    not isinstance(run_id, str) or not run_id.strip() or
                    row["journal_id"] != journal_id or row["run_id"] != run_id or
                    type(row["journal_sequence"]) is not int or
                    row["journal_sequence"] != sequence):
                raise ValueError("mixed or incomplete reward journal")
            world, revision = row["world_id"], row["episode_revision"]
            if (type(world) is not int or not 0 <= world < (1 << 64) or
                    type(revision) is not int or not 0 <= revision < (1 << 64)):
                raise ValueError("invalid or retired world episode in reward journal")
            previous = world_sequences.get(world)
            if previous is not None and revision < previous[0]:
                raise ValueError("invalid or retired world episode in reward journal")
            same_episode = previous is not None and revision == previous[0]
            if not same_episode:
                world_finals.pop(world, None)
            expected = previous[1] if same_episode else 0
            tick = row["tick"]
            if (type(row["event_sequence"]) is not int or row["event_sequence"] != expected or
                    type(tick) is not int or not 0 <= tick < (1 << 64) or
                    (same_episode and tick < previous[2])):
                raise ValueError("missing, repeated, or out-of-order world notification")
            world_sequences[world] = (revision, expected + 1, tick)
            key = world, revision
            # The source Level writes EpisodeFinal after all combat and
            # group rewards. Only the immediate command-credit settlement
            # batch may follow, exactly one event later at the same tick.
            # Journal revisions are monotonic per world. A small live-world
            # summary avoids an on-disk terminal lookup for every event.
            final = world_finals.get(world)
            if row["kind"] == "command_outcomes_ready":
                if (final is None or row["event_sequence"] != final[0] + 1 or
                        tick != final[1]):
                    raise ValueError("outcome batch is detached from the episode terminal")
            elif final is not None:
                raise ValueError("notification follows the completed episode terminal")
            if row["kind"] == "episode_final":
                context = row["evaluation_context"]
                world_finals[world] = row["event_sequence"], tick
                # Admissions precede the terminal, so its cohort can be
                # authenticated and finalized before the record is spooled.
                _validate_terminal_admissions(key, row, admissions, retirements, rebindings)
                selected = context["policy_manifest_sha256"] == manifest_sha
                episode_rewards = {}
                for team, events in pending_rewards.pop(key, {}).items():
                    if str(team) not in context["group_agents_by_team"]:
                        raise ValueError("group reward belongs to an unknown episode team")
                    if not events.valid(tick):
                        raise ValueError("invalid or out-of-order group reward journal")
                    reward_events += len(events)
                    reward_payload_bytes += len(events) * reward_row_bytes
                    if selected:
                        episode_rewards[team] = events.materialize()
                    else:
                        events.discard()
                if not selected:
                    row = {
                        "event_sequence": row["event_sequence"],
                        "tick": tick,
                        "evaluation_context": {
                            "policy_generation": context["policy_generation"],
                            "group_agents_by_team": frozenset(context["group_agents_by_team"]),
                            "model_slots_by_team": {
                                team: context["model_slots_by_team"][team]
                                for team in context["group_agents_by_team"]
                            },
                        },
                    }
                # No lifecycle notification may follow this terminal. Move
                # its state out of the active journal indexes immediately.
                combat = combat_by_episode.pop(key, {})
                state = {
                    "rewards": episode_rewards,
                    "ended_teams": ended_teams.pop(key, {}),
                    "retirements": retirements.pop(key, {}),
                    "admissions": admissions.pop(key, {}),
                    "admission_periods": admission_periods.pop(key, {}),
                    "rebindings": rebindings.pop(key, []),
                    "combat": {side: dict(counts) for side, counts in combat.items()},
                } if selected else None
                admitted_bindings.pop(key, None)
                if not selected:
                    for records in (ended_teams, retirements, admissions,
                                    admission_periods, rebindings):
                        records.pop(key, None)
                terminal_store.add(key, row, selected, state)
            elif row["kind"] == "episode_aborted":
                raise ValueError("aborted episode in training capture")
            elif row["kind"] == "policy_controller_admitted":
                payload = row["payload"]
                agent = payload.get("group_agent")
                ship = payload.get("ship_id")
                revision = payload.get("binding_revision")
                side = payload.get("side")
                decision_period = payload.get("decision_period")
                if (any(type(value) is not int or value <= 0
                        for value in (agent, ship, revision, side)) or
                        (decision_period is not None and
                         (type(decision_period) is not int or decision_period <= 0)) or
                        tick == 0 or
                        (ship, revision) in admitted_bindings[key]):
                    raise ValueError("repeated or invalid native policy enrollment")
                if agent in admissions[key]:
                    rebindings[key].append((agent, ship, revision, side, tick))
                else:
                    admissions[key][agent] = (ship, revision, side, tick)
                if decision_period is not None:
                    admission_periods[key][agent, ship, revision] = decision_period
                admitted_bindings[key].add((ship, revision))
            elif row["kind"] == "policy_controller_retired":
                payload = row["payload"]
                controller = payload["ship_id"], payload["binding_revision"]
                if controller in retirements[key]:
                    raise ValueError("duplicate policy controller retirement")
                retirements[key][controller] = row["tick"]
            elif row["kind"] == "combat_hit":
                record_combat_hit(combat_by_episode[key], row["payload"])
            elif row["kind"] == "group_reward":
                event = row["payload"]
                if event["group_kind"] in ("immediate", "terminal"):
                    pending_rewards[key][event["team_id"]].add(row["tick"], event["ppo_reward"])
                elif event["group_kind"] == "end_episode":
                    team = event["team_id"]
                    if team in ended_teams[key]:
                        raise ValueError("duplicate group terminal event")
                    ended_teams[key][team] = row["tick"]

    if not all_terminals:
        raise ValueError("reward journal has no completed episodes")
    # Every enrollment must have a terminal that authenticated its cohort.
    if any(key not in all_terminals for key in admissions):
        raise ValueError("native policy admission belongs to an unfinished episode")
    if pending_rewards:
        raise ValueError("group reward belongs to an unfinished episode")
    if not terminals:
        raise ValueError("capture contains no completed episodes for the selected policy manifest")
    if stats is not None:
        stats["reward_journal_events"] = stats.get("reward_journal_events", 0) + reward_events
        # Logical numeric payload, not Python allocator or peak RSS usage.
        stats["reward_journal_payload_bytes"] = (
            stats.get("reward_journal_payload_bytes", 0) + reward_payload_bytes
        )
    rewards = _TerminalRewardView(terminal_store)
    # Finalized lifecycle records share the terminal spool. Only unfinished
    # episodes remain in the active dictionaries at this point.
    ended_teams = _TerminalStateView(terminal_store, "ended_teams", dict)
    retirements = _TerminalStateView(terminal_store, "retirements", dict)
    admissions = _TerminalStateView(terminal_store, "admissions", dict)
    admission_periods = _TerminalStateView(terminal_store, "admission_periods", dict)
    rebindings = _TerminalStateView(terminal_store, "rebindings", list)
    combat_by_episode = _TerminalStateView(terminal_store, "combat", dict)
    # Resolve learner ownership only for episodes whose terminal boundaries
    # are being processed, rather than retaining IDs for the whole run.
    learner_agents_by_episode = {}
    decision_members_by_episode = {}
    # Keep only active episodes in memory. The writer emits a final
    # observation frame for each completed world before recycling it.
    # Preserve the original first-decision episode order for optimizer input.
    # In-flight decisions retain one compact unsigned-index record per row:
    # (tick, agent, frame slot, source row, ship, binding, team, compact-opponent).
    # The previous nested dict held a Python row wrapper and dict entry for
    # every decision, several times larger than this fixed-width record.
    frames = {}
    capture_frame_rows = []
    capture_frame_references = []
    reusable_capture_frame_slots = []
    decision_record_width = _CAPTURE_DECISION_INDEX.size
    boundaries = defaultdict(dict)
    first_seen = deque()
    ready = set()
    completed_count = 0
    queued_decisions = 0
    selected_terminal_count = len(terminals)
    all_episodes_match = selected_terminal_count == len(all_terminals)

    if prepare_barrier:
        # The next input's journal can be validated while the current input's
        # capture is consumed. Resume this generator on the ordered reader
        # thread before decoding any capture rows.
        yield None

    def retain_capture_frame(rows):
        if reusable_capture_frame_slots:
            slot = reusable_capture_frame_slots.pop()
            capture_frame_rows[slot] = rows
            capture_frame_references[slot] = 0
            return slot
        capture_frame_rows.append(rows)
        capture_frame_references.append(0)
        return len(capture_frame_rows) - 1

    def decode_episode_frames(key):
        records = frames.pop(key)
        if len(records) % decision_record_width:
            raise ValueError("truncated in-flight policy decision index")
        ticks = {}
        decoded_frames = {}
        for offset in range(0, len(records), decision_record_width):
            (tick, agent, source_slot, source_row, ship, binding, team,
             compact_opponent) = _CAPTURE_DECISION_INDEX.unpack_from(records, offset)
            if compact_opponent:
                row = {
                    "ship": ship,
                    "binding_revision": binding,
                    "team": team,
                }
            else:
                if not 0 <= source_slot < len(capture_frame_rows):
                    raise ValueError("policy decision references an unknown capture frame")
                source = capture_frame_rows[source_slot]
                if source is None or not 0 <= source_row < len(source):
                    raise ValueError("policy decision references a released capture row")
                frame = decoded_frames.get(source_slot)
                if frame is None:
                    frame = _CaptureFrameView(source)
                    decoded_frames[source_slot] = frame
                row = _CaptureRowView(frame, source_row)
                capture_frame_references[source_slot] -= 1
                if capture_frame_references[source_slot] == 0:
                    capture_frame_rows[source_slot] = None
                    reusable_capture_frame_slots.append(source_slot)
            tick_rows = ticks.setdefault(tick, {})
            if agent in tick_rows:
                raise ValueError("duplicate agent at a decision tick")
            tick_rows[agent] = row
        # Returned row wrappers keep their frame-column views alive through
        # trajectory construction after the compact source slot is recycled.
        queued_decisions_delta = len(records) // decision_record_width
        return ticks, queued_decisions_delta

    def take_episode_frames(key):
        nonlocal queued_decisions
        ticks, decision_count = decode_episode_frames(key)
        queued_decisions -= decision_count
        return ticks

    def emit_ready():
        nonlocal completed_count
        while first_seen and first_seen[0] in ready:
            key = first_seen.popleft()
            ready.remove(key)
            ticks = take_episode_frames(key)
            episode_boundaries = boundaries.pop(key, {})
            completed_count += 1
            learning_agents = learner_agents_by_episode.pop(key)
            enrolled = admissions.get(key, {})
            source_agents = {
                int(agent) for members in
                terminals[key]["evaluation_context"]["group_agents_by_team"].values()
                for agent in members
            }
            effective_periods = _agent_decision_periods(
                terminals[key]["evaluation_context"], source_agents,
            )
            binding_periods = admission_periods.get(key, {})
            for (agent, _ship, _revision), period in binding_periods.items():
                if agent not in source_agents:
                    effective_periods[agent] = period
            for agent, (ship, revision, _side, _joined) in enrolled.items():
                if (agent, ship, revision) in binding_periods:
                    effective_periods[agent] = binding_periods[agent, ship, revision]
            if rebindings.get(key):
                (ticks, episode_boundaries, enrolled, effective_teams,
                 learning_agents, effective_periods) = (
                    split_rebound_policy_lifetimes(
                        ticks, episode_boundaries, terminals[key],
                        retirements[key], enrolled, rebindings[key], learning_agents,
                        stats, effective_periods, binding_periods,
                    )
                )
                rollout = _validate_dynamic_episode(
                    key, ticks, episode_boundaries, terminals, ended_teams,
                    retirements, rewards, learning_agents, journal_id,
                    enrolled, effective_teams, effective_periods,
                )
                if stats is not None:
                    stats["recycled_policy_bindings"] = (
                        stats.get("recycled_policy_bindings", 0) + len(rebindings[key])
                    )
            else:
                rollout = _validate_completed_episode(
                    key, ticks, episode_boundaries, terminals, ended_teams,
                    retirements, rewards, learning_agents, journal_id, enrolled,
                    effective_periods,
                )
            # The durable source terminal proves whether a physical
            # objective was active. Verify the actual optimizer-bound
            # learner rows *before* they can enter PPO, including when a
            # capture is ingested directly without a round summary.
            # Ordinary v26 non-mission rows remain source-compatible.
            mission = terminals[key]["payload"].get("mission")
            if mission is not None:
                if (not isinstance(mission, dict) or
                        type(mission.get("kind")) is not str or
                        mission.get("kind") not in MISSION_FEATURE_SLOTS or
                        type(mission.get("objective_side")) is not int):
                    raise ValueError("native mission terminal has invalid kind or owner")
                context = terminals[key]["evaluation_context"]
                team_side = {
                    int(team): int(side)
                    for side, team in context["group_team_by_side"].items()
                }
                if mission["objective_side"] not in team_side.values():
                    raise ValueError("native mission target faction is not in the policy episode")
                observed = 0
                learner_agents = rollout[6]
                for frame in ticks.values():
                    for agent, row in frame.items():
                        if agent not in learner_agents:
                            continue
                        goal = row["observations"][
                            NATIVE_MISSION_ACTIVE_INDEX:
                            NATIVE_MISSION_ACTIVE_INDEX + OBJECTIVE_WIDTH
                        ]
                        role = 1.0 if team_side[rollout[1][agent]] == mission["objective_side"] else -1.0
                        kind_slot = MISSION_FEATURE_SLOTS[mission["kind"]]
                        if (goal[0] != 1.0 or goal[kind_slot] != 1.0 or
                                np.count_nonzero(goal[1:5]) != 1 or
                                goal[5] != role or not np.isfinite(goal).all()):
                            raise ValueError(
                                "native mission decision does not match its authoritative "
                                "kind, objective faction or reserved-channel encoding"
                            )
                        observed += 1
                if stats is not None:
                    stats["native_mission_learner_decision_rows_validated"] = (
                        stats.get("native_mission_learner_decision_rows_validated", 0) + observed
                    )
                    by_kind = stats.setdefault("native_mission_learner_decisions_by_kind", {})
                    kind = mission["kind"]
                    by_kind[kind] = by_kind.get(kind, 0) + observed
            if stats is not None:
                if not ticks:
                    stats["episodes_without_policy_decisions"] = (
                        stats.get("episodes_without_policy_decisions", 0) + 1
                    )
                elif not any(agent in rollout[6] for frame in ticks.values()
                             for agent in frame):
                    stats["episodes_without_learner_decisions"] = (
                        stats.get("episodes_without_learner_decisions", 0) + 1
                    )
                if enrolled:
                    decided = {agent for frame in ticks.values() for agent in frame}
                    stats["dynamic_policy_episodes"] = (
                        stats.get("dynamic_policy_episodes", 0) + 1
                    )
                    stats["dynamic_policy_admissions"] = (
                        stats.get("dynamic_policy_admissions", 0) + len(enrolled)
                    )
                    stats["dynamic_policy_admissions_without_decisions"] = (
                        stats.get("dynamic_policy_admissions_without_decisions", 0) +
                        len(enrolled.keys() - decided)
                    )
                    period_context = terminals[key]["evaluation_context"]
                    phase_agents = {
                        int(agent) for members in
                        period_context["group_agents_by_team"].values()
                        for agent in members
                    } | {
                        int(agent) for frame in ticks.values() for agent in frame
                    }
                    phase_periods = _agent_decision_periods(period_context, phase_agents)
                    if effective_periods is not None:
                        phase_periods.update(effective_periods)
                    stats["dynamic_policy_decision_phases_max"] = max(
                        stats.get("dynamic_policy_decision_phases_max", 0),
                        len({(phase_periods[int(agent)],
                              tick % phase_periods[int(agent)])
                             for tick, frame in ticks.items() for agent in frame}),
                    )
                    stats["dynamic_policy_decision_rows"] = (
                        stats.get("dynamic_policy_decision_rows", 0) +
                        sum(agent in enrolled for frame in ticks.values() for agent in frame)
                    )
                    learner_agents = rollout[6]
                    stats["dynamic_policy_learner_decision_rows"] = (
                        stats.get("dynamic_policy_learner_decision_rows", 0) +
                        sum(agent in learner_agents and agent in enrolled
                            for frame in ticks.values() for agent in frame)
                    )
                    # Physical participation is [binding, retirement);
                    # count simultaneous controllers, not total historical
                    # wave births or reserved future reinforcement IDs.
                    intervals = sorted(
                        [(start, 1) for agent, start in rollout[7].items()
                         if rollout[3][agent] > start] +
                        [(end, -1) for agent, end in rollout[3].items()
                         if end > rollout[7][agent]]
                    )
                    living = peak = 0
                    for _, delta in intervals:
                        living += delta
                        peak = max(peak, living)
                    stats["dynamic_policy_peak_live_agents"] = max(
                        stats.get("dynamic_policy_peak_live_agents", 0), peak,
                    )
                accumulate_training_outcome(
                    stats, terminals[key], rollout[5], learner_slots,
                    combat_by_episode.get(key, {}),
                )
            # The rollout retains its own reward-list references. Drop the
            # journal's completed-episode indices before ingesting the next
            # episode, without weakening post-terminal identity checks.
            combat_by_episode.pop(key, None)
            ended_teams.pop(key, None)
            retirements.pop(key, None)
            # All future identity checks for this episode have already
            # completed; release the per-episode admission index too.
            admitted_bindings.pop(key, None)
            admissions.pop(key, None)
            admission_periods.pop(key, None)
            rebindings.pop(key, None)
            decision_members_by_episode.pop(key, None)
            for team in set(rollout[1].values()):
                rewards.pop((key, team), None)
            yield rollout
            del rollout
            # Keep only in-flight terminal records. A later boundary or
            # decision for this episode is rejected as unknown after release.
            terminals.pop(key, None)
            all_terminals.pop(key, None)

    for generation, rows in capture_frames(capture, journal_id, digest=capture_digest):
        # Retain full observations only for the selected learner. Row views
        # borrow the read-only completed capture mapping, so retained learner
        # rows do not copy their 7,743-float observations.
        source_rows = rows
        frame_view = _CaptureFrameView(rows)
        retained_frame_slot = None
        if generation is None:
            # With one matching manifest, every boundary belongs to the
            # optimizer's validated episode set. Check the same full rows in
            # bounded NumPy blocks instead of dispatching one finite scan per
            # observation. Mixed-manifest inputs retain the selective path.
            if all_episodes_match:
                _validate_finite_observations(source_rows)
            columns = frame_view.columns
            for key, indices in _capture_episode_row_groups(columns):
                terminal = all_terminals.get(key)
                if terminal is None:
                    raise ValueError("policy boundary belongs to an unknown completed episode")
                if key not in terminals:
                    continue
                ticks = columns["tick"][indices]
                if np.any(ticks == 0) or np.any(ticks > terminal["tick"]):
                    raise ValueError("invalid policy boundary observation identity")
                # Mixed manifests require validating only the selected
                # episode's observations. Bound temporary arrays by chunk size.
                if not all_episodes_match:
                    for start in range(0, len(indices), OBSERVATION_VALIDATION_CHUNK_ROWS):
                        selection = indices[start:start + OBSERVATION_VALIDATION_CHUNK_ROWS]
                        if not np.isfinite(columns["observations"][selection]).all():
                            raise ValueError("nonfinite policy boundary observation")
                if key not in learner_agents_by_episode:
                    context = terminal["evaluation_context"]
                    learner_agents_by_episode[key] = {
                        int(member)
                        for team, members in context["group_agents_by_team"].items()
                        if context["model_slots_by_team"][team] in learner_slots
                        for member in members
                    }
                learner_agents = learner_agents_by_episode[key]
                for index, tick, agent in zip(indices, ticks, columns["group_agent"][indices]):
                    tick, agent = int(tick), int(agent)
                    frame = boundaries[key].setdefault(tick, {})
                    if agent in frame:
                        raise ValueError("invalid policy boundary observation identity")
                    if agent in learner_agents:
                        frame[agent] = _CaptureRowView(frame_view, int(index))
                    else:
                        frame[agent] = {
                            "ship": int(columns["ship"][index]),
                            "binding_revision": int(columns["binding_revision"][index]),
                        }
                        if stats is not None:
                            stats["compact_opponent_boundaries"] = (
                                stats.get("compact_opponent_boundaries", 0) + 1
                            )
                    if tick == terminal["tick"]:
                        ready.add(key)

        else:
            # An inference batch containing no ML-Agents controllers uses a
            # normal action frame without behavior probabilities. Preserve
            # those genuine opponent decisions; only ML-Agents slots must
            # carry sampled policy data for PPO.
            has_behavior = "continuous_log_probs" in rows.dtype.names
            columns = frame_view.columns
            # Stable grouping preserves the first grouped decision's episode
            # order while avoiding copies of the observation payload.
            for key, indices in _capture_episode_row_groups(columns, grouped_first=True):
                terminal = all_terminals.get(key)
                if terminal is None:
                    raise ValueError("policy decision belongs to an unknown completed episode")
                context = terminal["evaluation_context"]
                if generation != context["policy_generation"]:
                    raise ValueError("rollout includes decisions outside the recorded policy generation")
                if key not in terminals:
                    continue
                if key in ready:
                    raise ValueError("policy decision follows its completed boundary")
                # Contiguous episode blocks can borrow column slices instead
                # of gathering each identity column into a temporary array.
                selection = (
                    slice(int(indices[0]), int(indices[-1]) + 1)
                    if int(indices[-1]) - int(indices[0]) + 1 == len(indices)
                    else indices
                )
                slots = columns["model_slot"][selection]
                teams = columns["team"][selection]
                agents = columns["group_agent"][selection]
                for slot, count in zip(*np.unique(slots, return_counts=True)):
                    model = models.get(int(slot))
                    if model is None:
                        raise ValueError("rollout includes an unknown model slot")
                    if model["backend"] == "mlagents" and not has_behavior:
                        raise ValueError("ML-Agents decision lacks captured behavior statistics")
                    if stats is not None:
                        counts = stats.setdefault("policy_decisions_by_slot", {})
                        counts[int(slot)] = counts.get(int(slot), 0) + int(count)
                members_by_team = decision_members_by_episode.get(key)
                if members_by_team is None:
                    members_by_team = {
                        side: _capture_group_members(members)
                        for side, members in context["group_agents_by_team"].items()
                    }
                    decision_members_by_episode[key] = members_by_team
                if np.any(columns["tick"][selection] >= terminal["tick"]):
                    raise ValueError("decision disagrees with its authored episode")
                for team in np.unique(teams):
                    team_key = str(int(team))
                    if team_key not in members_by_team:
                        raise ValueError("decision disagrees with its authored episode")
                    team_rows = teams == team
                    if np.any(slots[team_rows] != context["model_slots_by_team"][team_key]):
                        raise ValueError("decision disagrees with its authored episode")
                    members = members_by_team[team_key]
                    if not _capture_group_members_valid(members, agents[team_rows]):
                        raise ValueError("decision references an unregistered MA-POCO group agent")
                grouped = agents != 0
                if stats is not None:
                    ungrouped = int(np.count_nonzero(~grouped))
                    if ungrouped:
                        stats["ungrouped_policy_decision_rows"] = (
                            stats.get("ungrouped_policy_decision_rows", 0) + ungrouped
                        )
                selected = indices if np.all(grouped) else indices[grouped]
                data_selection = selection if len(selected) == len(indices) else selected
                if not selected.size:
                    continue
                if key not in frames:
                    frames[key] = bytearray()
                    first_seen.append(key)
                learner = np.isin(columns["model_slot"][data_selection], tuple(learner_slots))
                learner_count = int(np.count_nonzero(learner))
                if learner_count and retained_frame_slot is None:
                    retained_frame_slot = retain_capture_frame(source_rows)
                source_slot = retained_frame_slot if learner_count else 0
                if source_slot > 0xffffffff:
                    raise ValueError("capture decision frame index exceeds its compact field")
                # Opponents retain only identity; learner rows borrow the
                # immutable capture frame until their episode is consumed.
                records = np.empty(len(selected), dtype=_CAPTURE_DECISION_DTYPE)
                records["tick"] = columns["tick"][data_selection]
                records["agent"] = columns["group_agent"][data_selection]
                records["slot"] = np.where(learner, source_slot, 0)
                records["row"] = np.where(learner, selected, 0)
                records["ship"] = columns["ship"][data_selection]
                records["binding"] = columns["binding_revision"][data_selection]
                records["team"] = columns["team"][data_selection]
                records["opponent"] = ~learner
                frames[key].extend(records.tobytes())
                if learner_count:
                    capture_frame_references[source_slot] += learner_count
                if stats is not None and learner_count != len(selected):
                    stats["compact_opponent_decisions"] = (
                        stats.get("compact_opponent_decisions", 0) +
                        len(selected) - learner_count
                    )
                queued_decisions += len(selected)

        if stats is not None:
            stats["peak_inflight_decisions"] = max(
                stats.get("peak_inflight_decisions", 0), queued_decisions,
            )
            stats["peak_inflight_episodes"] = max(
                stats.get("peak_inflight_episodes", 0), len(frames),
            )

        # A completed episode can be handed to MA-POCA and released before
        # the rest of a long capture is loaded. Do not reorder episodes:
        # keep the learner's trajectory input sequence stable.
        yield from emit_ready()

    # A real native episode can finish before either model's first
    # DecisionRequester tick. The journal still supplies a terminal and
    # the capture may supply retirement/terminal observations, but there
    # are correctly zero action rows and therefore no entry in frames.
    # Admit that episode to the same validator instead of silently losing
    # its outcome or failing the entire multi-world training round.
    for key, terminal in terminals.items():
        if key in frames:
            continue
        frames[key] = bytearray()
        context = terminal["evaluation_context"]
        learner_agents_by_episode[key] = {
            int(agent)
            for team, members in context["group_agents_by_team"].items()
            if context["model_slots_by_team"][team] in learner_slots
            for agent in members
        }
        first_seen.append(key)
        if terminal["tick"] in boundaries.get(key, {}):
            ready.add(key)

    # The capture writes no terminal frame when *no bound policy ship*
    # remains. An empty observation boundary is valid only if all group
    # controllers retired before terminal according to the same durable
    # source journal. Never invent missing policy observations or actions.
    for key in first_seen:
        if key in ready:
            continue
        terminal_tick = terminals[key]["tick"]
        if terminal_tick in boundaries.get(key, {}):
            continue
        original = terminals[key]["evaluation_context"]["group_agents_by_team"]
        members = {int(agent) for agents in original.values() for agent in agents}
        observed = {}
        records = frames[key]
        if len(records) % decision_record_width:
            raise ValueError("truncated in-flight policy decision index")
        for offset in range(0, len(records), decision_record_width):
            (_tick, agent, _slot, _row, ship, revision, _team,
             _opponent) = _CAPTURE_DECISION_INDEX.unpack_from(records, offset)
            binding = ship, revision
            if agent in observed and observed[agent] != binding:
                raise ValueError("policy identity changed before the empty terminal")
            observed[agent] = binding
        for frame in boundaries.get(key, {}).values():
            for agent, row in frame.items():
                binding = int(row["ship"]), int(row["binding_revision"])
                if agent in observed and observed[agent] != binding:
                    raise ValueError("policy identity changed before the empty terminal")
                observed[agent] = binding
        for agent, (ship, revision, _side, _tick) in admissions.get(key, {}).items():
            binding = ship, revision
            if agent in observed and observed[agent] != binding:
                raise ValueError("late agent identity disagrees with enrollment")
            observed[agent] = binding
        if (members and observed.keys() == members and
                all(retirements[key].get(binding, terminal_tick) < terminal_tick
                    for binding in observed.values())):
            boundaries[key][terminal_tick] = {}
            ready.add(key)
            if stats is not None:
                stats["empty_policy_terminal_boundaries"] = (
                    stats.get("empty_policy_terminal_boundaries", 0) + 1
                )
    # Preserve the capture order of learner rows within each decision tick
    # while releasing compact indices as soon as their episode is ready.
    yield from emit_ready()

    if completed_count != selected_terminal_count:
        raise ValueError("completed episode missing decisions or policy boundary")


def _validate_completed_episode(
    key, episode_ticks, episode_boundaries, terminals, ended_teams,
    retirements, rewards, learning_agents, journal_id, admissions=None,
    effective_periods=None,
):
    """Preserve the fast aligned path; accept real early controller deaths."""
    initial_groups = terminals[key]["evaluation_context"]["group_agents_by_team"]
    initial_agents = {int(agent) for members in initial_groups.values()
                      for agent in members}
    first_frame = next(iter(episode_ticks.values()), {})
    context = terminals[key]["evaluation_context"]
    if (admissions or not episode_ticks or first_frame.keys() != initial_agents or
            context.get("decision_period_by_agent")):
        return _validate_dynamic_episode(
            key, episode_ticks, episode_boundaries, terminals, ended_teams,
            retirements, rewards, learning_agents, journal_id, admissions or {},
            effective_periods=effective_periods,
        )
    ticks = episode_ticks
    context = terminals[key]["evaluation_context"]
    period = context["decision_period"]
    expected = {
        agent: int(team)
        for team, agents in context["group_agents_by_team"].items()
        for agent in agents
    }
    if not ticks or period <= 0:
        raise ValueError("episode has no observed decision interval")
    identities = {
        agent: (int(row["ship"]), int(row["binding_revision"]))
        for agent, row in next(iter(ticks.values())).items()
    }
    terminal = terminals[key]
    terminal_tick = terminal["tick"]
    bee_team = context["group_team_by_side"][str(context["bee_side"])]
    closing = dict.fromkeys(expected, terminal_tick)
    early = {}
    for agent, controller in identities.items():
        retired_at = retirements[key].get(controller)
        if retired_at is None:
            continue
        eliminated = terminal["payload"][
            "bee_side_eliminated" if expected[agent] == bee_team else "human_side_eliminated"
        ]
        if retired_at != terminal_tick or not eliminated:
            closing[agent] = retired_at
            early[agent] = retired_at
    for index, (tick, frame) in enumerate(ticks.items(), 1):
        active = {agent for agent, end in closing.items() if tick < end}
        if (tick != index * period - 1 or frame.keys() != active or
                any(int(row["team"]) != expected[agent] or
                    (row["ship"], row["binding_revision"]) != identities.get(agent)
                    for agent, row in frame.items())):
            raise ValueError("decision cohort disagrees with recorded controller retirements")
    last_decision = {}
    for tick, frame in ticks.items():
        last_decision.update(dict.fromkeys(frame, tick))
    if (last_decision.keys() != expected.keys() or
            any(not 0 < end - last_decision[agent] <= period for agent, end in closing.items())):
        raise ValueError("controller is missing its final decision interval")
    expected_boundaries = {}
    for end in set(early.values()) | {terminal_tick}:
        expected_boundaries[end] = {
            agent for agent, close in closing.items() if close >= end
        }
    if (ended_teams[key] != dict.fromkeys(expected.values(), terminal_tick) or
            episode_boundaries.keys() != expected_boundaries.keys()):
        raise ValueError("missing MA-POCA terminal or retirement boundary")
    for end, frame in episode_boundaries.items():
        if (frame.keys() != expected_boundaries[end] or
                any((row["ship"], row["binding_revision"]) != identities.get(agent)
                    for agent, row in frame.items())):
            raise ValueError("policy boundary observations disagree with controller lifetimes")
    if not learning_agents:
        raise ValueError("completed episode has no decisions from the learner slot")
    return (journal_id, *key), expected, ticks.items(), closing, episode_boundaries, {
        team: rewards[key, team] for team in set(expected.values())
    }, learning_agents


def _validate_dynamic_episode(
    key, episode_ticks, episode_boundaries, terminals, ended_teams,
    retirements, rewards, learning_agents, journal_id, admissions,
    effective_teams=None, effective_periods=None,
):
    """Validate the *real* variable cohort and each controller's own clock.

    Queen children and reinforcement policies join after tick zero. Their
    DecisionRequester clocks start at physical binding, not at the world's
    first inference tick. The journal, not the finished group size, proves
    those admission times and source controller identities.
    """
    final = terminals[key]
    context = final["evaluation_context"]
    terminal_tick = final["tick"]
    period = context["decision_period"]
    source_teams = {
        int(agent): int(team)
        for team, members in context["group_agents_by_team"].items()
        for agent in members
    }
    teams = effective_teams if effective_teams is not None else source_teams
    if type(period) is not int or period <= 0 or not teams:
        raise ValueError("dynamic MA-POCA episode has no authenticated cohort")
    periods = effective_periods or _agent_decision_periods(context, teams)
    if (not set(periods).issubset(teams) or
            any(type(value) is not int or value <= 0 for value in periods.values())):
        raise ValueError("dynamic MA-POCA episode has invalid per-controller clocks")
    if (len(source_teams) != sum(len(members) for members in
                                context["group_agents_by_team"].values()) or
            any(teams.get(agent) != team for agent, team in source_teams.items())):
        # Synthesized keys separate physical lifetimes only inside the
        # optimizer; they must never change actual source group ownership.
        raise ValueError("duplicate or misrouted native policy group identity")
    starts = {agent: (admissions[agent][3] if agent in admissions else 0)
              for agent in teams}
    ticks = episode_ticks.items()
    if any(a >= b for (a, _), (b, _) in pairwise(ticks)):
        raise ValueError("non-monotonic dynamic policy decision ticks")

    by_agent = defaultdict(list)
    identities = {}
    for tick, frame in ticks:
        if tick < 0 or tick >= terminal_tick:
            raise ValueError("dynamic decision outside completed episode")
        for agent, row in frame.items():
            if agent not in teams or tick < starts[agent]:
                raise ValueError("decision by a not-yet-admitted native controller")
            identity = int(row["ship"]), int(row["binding_revision"])
            if agent in admissions and identity != admissions[agent][:2]:
                raise ValueError("dynamic policy binding differs from admission receipt")
            if agent in identities and identities[agent] != identity:
                raise ValueError("reused policy group identity changed physical binding")
            if int(row["team"]) != teams[agent]:
                raise ValueError("dynamic policy decision changed team")
            identities[agent] = identity
            by_agent[agent].append(tick)

    # A controller can die before its first neural decision. Its authentic
    # terminal/retirement boundary still identifies the physical binding.
    # Read it before determining whether a decision was due.
    for frame in episode_boundaries.values():
        for agent, row in frame.items():
            if agent not in teams:
                raise ValueError("unknown controller in dynamic policy boundary")
            identity = int(row["ship"]), int(row["binding_revision"])
            if agent in admissions and identity != admissions[agent][:2]:
                raise ValueError("dynamic policy boundary disagrees with enrollment")
            if agent in identities and identities[agent] != identity:
                raise ValueError("policy identity changed across decision and boundary")
            identities[agent] = identity
    # A controller can be born and die before requesting its first action.
    # It still participates in the group but contributes no PPO trajectory.
    closing = {}
    for agent in teams:
        if agent in admissions:
            identities.setdefault(agent, admissions[agent][:2])
        end = retirements[key].get(identities[agent], terminal_tick) if agent in identities else terminal_tick
        start = starts[agent]
        if not start <= end <= terminal_tick:
            raise ValueError("policy controller retired before joining its group")
        closing[agent] = end
        decisions = by_agent.get(agent, ())
        agent_period = periods.get(agent, period)
        first_due = start + agent_period - 1
        if not decisions:
            if end > first_due:
                raise ValueError("active group agent omitted its due policy decision")
            continue
        if decisions[0] != first_due or decisions[-1] >= end or (
            any(b - a != agent_period for a, b in pairwise(decisions))
        ) or not 0 < end - decisions[-1] <= agent_period:
            raise ValueError("dynamic policy decision schedule differs from binding clock")

    # A terminal boundary and one full-cohort snapshot at each retirement
    # are emitted by the shared Level, even when controllers have independent
    # inference phases. Never invent inactive observations in Python.
    closing_ticks = {end for end in closing.values() if end < terminal_tick}
    admission_ticks = {start for start in starts.values() if start > 0}
    required_ticks = closing_ticks | admission_ticks | {terminal_tick}
    if episode_boundaries.keys() != required_ticks:
        raise ValueError("dynamic policy boundary misses an enrollment, retirement or terminal")
    for tick, frame in episode_boundaries.items():
        if tick in admission_ticks and tick not in closing_ticks and tick != terminal_tick:
            # An admission-only observation frame contains exactly the
            # newborn policy controllers. Death and episode boundaries
            # still contain the entire real active cohort. Avoid decoding
            # 7,743 floats for every living teammate on every Queen birth.
            active = {agent for agent in teams if starts[agent] == tick}
        else:
            active = {agent for agent in teams if starts[agent] <= tick <= closing[agent]}
        if frame.keys() != active:
            raise ValueError("dynamic policy boundary disagrees with physical cohort")
        for agent, row in frame.items():
            identity = int(row["ship"]), int(row["binding_revision"])
            if agent in identities and identity != identities[agent]:
                raise ValueError("dynamic policy terminal changed physical controller")
            identities.setdefault(agent, identity)

    expected_teams = set(teams.values())
    if ended_teams[key] != dict.fromkeys(expected_teams, terminal_tick):
        raise ValueError("native dynamic group did not end both physical teams")
    # A valid short episode may have no neural decisions at all, or
    # only opponent decisions if the learner's ships were killed before
    # their first due tick. The exact source clock above proves this;
    # never invent experiences to make a minibatch large enough.
    return (
        (journal_id, *key), teams, ticks, closing, episode_boundaries,
        {team: rewards[key, team] for team in expected_teams},
        learning_agents, starts,
    )


def _record_training_row(agent, row, learning_agents, measurements):
    """Count and validate one decision during trajectory row assembly."""
    if agent not in learning_agents:
        if measurements is not None:
            measurements["native_capture_opponent_steps"] = (
                measurements.get("native_capture_opponent_steps", 0) + 1
            )
        return
    mission_present = row["observations"][NATIVE_MISSION_ACTIVE_INDEX]
    if mission_present == 1.0:
        if measurements is not None:
            measurements["native_capture_mission_learner_decisions"] = (
                measurements.get("native_capture_mission_learner_decisions", 0) + 1
            )
    elif mission_present != 0.0:
        raise ValueError(
            "native mission observation flag is neither zero nor one"
        )


def _dynamic_trajectories(
    rollout, horizon, behavior_id, measurements, action_mask_cache,
):
    """Reconstruct real per-controller decision intervals for late agents.

    A Queen child or deployed reinforcement has its own fixed decision
    phase. A global-frame zip would truncate its action every time another
    agent requests a decision. Keep the unchanged, faster common aligned
    path for episodes with no late admissions.
    """
    from native_poca_trajectory import (
        NativeActionLogProbs,
        NativeAgentExperience as AgentExperience,
        NativeAgentStatus as AgentStatus,
        NativeGroupMembers,
        NativeGroupObservationView,
        NativeGroupStatusRows,
        NativeGroupStatusView,
        NativePolicyAction,
        NativePocaTrajectory as Trajectory,
    )

    key, teams, frames, closing, boundaries, rewards, learning_agents, starts = rollout
    terminal_tick = max(boundaries)
    prefixes = {team: events.prefix() for team, events in rewards.items()}
    decision_observations = defaultdict(list)
    decision_observation_base = {}
    decision_observation_list_base = {}
    # One uint64 per decision is sufficient for the capture ABI. A Python
    # list of boxed integers costs several times more and grows with each
    # long-lived dynamic controller in a large Queen/reinforcement episode.
    decision_ticks = defaultdict(lambda: array("Q"))
    for tick, frame in frames:
        for agent, row in frame.items():
            _record_training_row(agent, row, learning_agents, measurements)
            if agent in learning_agents:
                decision_ticks[agent].append(tick)
                # Future teammate/bootstrap lookups need only the observation.
                # Keeping full rows here retains sampled actions, log-probabilities
                # and masks after their owning frame has been consumed.
                decision_observations[agent].append(row["observations"])

    latest = {}
    next_index = defaultdict(int)
    experiences = defaultdict(list)
    previous = {}
    latest_actions = {}
    initial_action = np.zeros(6, dtype=np.int32)
    initial_continuous = np.zeros(16, dtype=np.float32)
    initial_action_tuple = NativePolicyAction(initial_continuous, initial_action)
    # Maintain only *living* learning teammates in source group-ID order.
    # A Queen can create thousands of sequential minions without thousands
    # of concurrent ships: rescanning every historical member at each
    # decision would make trajectory assembly quadratic in total births.
    entering = sorted((starts[agent], agent, team) for agent, team in teams.items()
                      if agent in learning_agents)
    leaving = sorted((closing[agent], agent, team) for agent, team in teams.items()
                     if agent in learning_agents)
    entry_ticks = [row[0] for row in entering]
    team_members = defaultdict(list)
    entered = left = 0

    for tick, frame in frames:
        while entered < len(entering) and entering[entered][0] <= tick:
            _, agent, team = entering[entered]
            if closing[agent] > tick:
                insort(team_members[team], agent)
                if starts[agent] > 0:
                    # Genuine post-spawn observation, not a fabricated
                    # policy decision. Until the first action, CombatWorld
                    # holds its source-initialized zero controller.
                    born = boundaries[starts[agent]][agent]
                    latest[agent] = born
            entered += 1
        while left < len(leaving) and leaving[left][0] <= tick:
            _, agent, team = leaving[left]
            members = team_members[team]
            index = bisect_left(members, agent)
            if index < len(members) and members[index] == agent:
                members.pop(index)
            # All actions from this controller were emitted before its
            # retirement tick. Do not retain their 7,743-float feature rows
            # for the remainder of a many-wave episode.
            latest.pop(agent, None)
            latest_actions.pop(agent, None)
            decision_ticks.pop(agent, None)
            decision_observations.pop(agent, None)
            decision_observation_base.pop(agent, None)
            decision_observation_list_base.pop(agent, None)
            left += 1
        latest.update(frame)
        actions = {
            agent: NativePolicyAction(
                row["sampled_continuous"], row["discrete"].astype(np.int32),
            )
            for agent, row in frame.items() if agent in learning_agents
        }
        latest_actions.update(actions)
        # Multiple same-phase agents share the identical teammate state.
        # Cache only for this decision tick; older frames are never held
        # as a second cross-episode observation store.
        group_status_cache = {}
        interval_reward_cache = {}
        next_group_cache = {}
        next_group_observation_cache = {}
        for agent, row in frame.items():
            if agent not in learning_agents:
                continue
            slot = next_index[agent]
            next_index[agent] += 1
            times_for_agent = decision_ticks[agent]
            next_tick = (
                times_for_agent[slot + 1]
                if slot + 1 < len(times_for_agent) else closing[agent]
            )
            done = next_tick == closing[agent]
            team = teams[agent]
            members = team_members[team]
            action = actions[agent]
            cache_key = team, next_tick
            statuses = group_status_cache.get(cache_key)
            if statuses is None:
                status_entries = []
                reused_actions = 0
                for mate in members:
                    if not (starts[mate] <= tick < closing[mate] and
                            mate in latest):
                        continue
                    mate_action = actions.get(mate)
                    if mate_action is None:
                        mate_action = latest_actions.get(mate)
                    if mate_action is None:
                        mate_action = initial_action_tuple
                    else:
                        reused_actions += 1
                    status_entries.append((mate, AgentStatus(
                        latest[mate]["observations"], 0.0,
                        mate_action, closing[mate] <= next_tick,
                    )))
                if measurements is not None and reused_actions:
                    measurements["dynamic_group_action_cache_reuses"] = (
                        measurements.get("dynamic_group_action_cache_reuses", 0)
                        + reused_actions
                    )
                # This list becomes immutable once cached; trajectory views
                # retain it directly so no second O(team_size) copy is made.
                statuses = NativeGroupStatusRows(status_entries)
                group_status_cache[cache_key] = statuses
            group_status = NativeGroupStatusView(statuses, agent)
            masks = _cached_action_masks(row, action_mask_cache)
            reward_ticks, reward_amounts = prefixes[team]
            reward_key = team, next_tick
            reward = interval_reward_cache.get(reward_key)
            if reward is None:
                reward = float(
                    reward_amounts[bisect_right(reward_ticks, next_tick)] -
                    reward_amounts[bisect_right(reward_ticks, tick)]
                )
                interval_reward_cache[reward_key] = reward
                if measurements is not None:
                    measurements["dynamic_interval_reward_cache_builds"] = (
                        measurements.get("dynamic_interval_reward_cache_builds", 0) + 1
                    )
            elif measurements is not None:
                measurements["dynamic_interval_reward_cache_hits"] = (
                    measurements.get("dynamic_interval_reward_cache_hits", 0) + 1
                )
            steps = experiences[agent]
            steps.append(AgentExperience(
                row["observations"], 0.0, done, action,
                NativeActionLogProbs(
                    row["continuous_log_probs"], row["discrete_log_probs"],
                ), masks, previous.get(agent, initial_action), False, None,
                group_status, reward,
            ))
            previous[agent] = action.discrete
            if not done and len(steps) < horizon:
                continue

            next_obs = (
                boundaries[next_tick][agent]["observations"]
                if done else decision_observations[agent][
                    slot + 1 - decision_observation_list_base.get(agent, 0)
                ]
            )
            # Most next actions are only one policy period away. Start from
            # the currently live cohort and add only real admissions in
            # (tick, next_tick], rather than scanning every historical child.
            next_group_key = team, next_tick
            future = next_group_cache.get(next_group_key)
            if future is None:
                future = [
                    mate for mate in members if
                    next_tick == terminal_tick or closing[mate] > next_tick
                ]
                admitted = entering[
                    bisect_right(entry_ticks, tick):bisect_right(entry_ticks, next_tick)
                ]
                for _, mate, mate_team in admitted:
                    if mate_team == team and (
                        next_tick == terminal_tick or closing[mate] > next_tick
                    ):
                        future.append(mate)
                future.sort()
                next_group_cache[next_group_key] = future
                if measurements is not None:
                    measurements["dynamic_next_group_cache_builds"] = (
                        measurements.get("dynamic_next_group_cache_builds", 0) + 1
                    )
                    measurements["dynamic_next_group_members_scanned"] = (
                        measurements.get("dynamic_next_group_members_scanned", 0) +
                        len(members) + len(admitted)
                    )
            elif measurements is not None:
                measurements["dynamic_next_group_cache_hits"] = (
                    measurements.get("dynamic_next_group_cache_hits", 0) + 1
                )
            observation_key = team, next_tick, done
            cached_observations = next_group_observation_cache.get(observation_key)
            if cached_observations is None:
                next_members = []
                observations = []
                for mate in future:
                    if done:
                        row = boundaries[next_tick].get(mate)
                        observation = row["observations"] if row is not None else None
                    else:
                        indices = decision_ticks[mate]
                        found = bisect_right(indices, next_tick) - 1
                        observation = (
                            decision_observations[mate][
                                found - decision_observation_list_base.get(mate, 0)
                            ]
                            if found >= 0 else
                            boundaries.get(starts[mate], {}).get(mate)
                        )
                        if isinstance(observation, dict):
                            observation = observation["observations"]
                    if observation is not None:
                        next_members.append(mate)
                        observations.append(observation)
                cached_observations = NativeGroupMembers(tuple(next_members)), tuple(observations)
                next_group_observation_cache[observation_key] = cached_observations
                if measurements is not None:
                    measurements["dynamic_next_group_observation_cache_builds"] = (
                        measurements.get("dynamic_next_group_observation_cache_builds", 0) + 1
                    )
                    measurements["dynamic_next_group_observation_members_scanned"] = (
                        measurements.get("dynamic_next_group_observation_members_scanned", 0) +
                        len(future)
                    )
            elif measurements is not None:
                measurements["dynamic_next_group_observation_cache_hits"] = (
                    measurements.get("dynamic_next_group_observation_cache_hits", 0) + 1
                )
            next_members, observations = cached_observations
            next_group = NativeGroupObservationView(next_members, observations, agent)
            yield Trajectory(
                steps, next_obs, next_group,
                f"{key[0]}:{key[1]}:{key[2]}:{agent}", behavior_id,
            )
            experiences[agent] = []
        # A later query only needs the latest decision observation before its
        # requested tick. Once this agent has a new decision, older rows can
        # no longer be that latest value. Drop those references while keeping
        # the global indices aligned with decision_ticks and next_index.
        pruned_observation_refs = 0
        for agent in frame:
            if agent not in learning_agents:
                continue
            latest_index = next_index[agent] - 1
            base_index = decision_observation_base.get(agent, 0)
            list_base = decision_observation_list_base.get(agent, 0)
            for index in range(base_index, latest_index):
                decision_observations[agent][index - list_base] = None
                pruned_observation_refs += 1
            if latest_index > base_index:
                decision_observation_base[agent] = latest_index
            if (latest_index - list_base >=
                    DYNAMIC_OBSERVATION_COMPACT_INTERVAL):
                del decision_observations[agent][:latest_index - list_base]
                decision_observation_list_base[agent] = latest_index
                if measurements is not None:
                    measurements["dynamic_observation_index_compactions"] = (
                        measurements.get("dynamic_observation_index_compactions", 0) + 1
                    )
        if measurements is not None and pruned_observation_refs:
            measurements["dynamic_observation_history_refs_pruned"] = (
                measurements.get("dynamic_observation_history_refs_pruned", 0)
                + pruned_observation_refs
            )
        # The caller has already counted opponent steps. Dynamic training
        # does not need to retain another copy of every historical decision
        # frame after its actions and terminal references are handed off.
        frame.clear()


def trajectories(rollouts, horizon, behavior_id, measurements=None,
                action_mask_cache=None):
    from native_poca_trajectory import (
        NativeActionLogProbs,
        NativeAgentExperience as AgentExperience,
        NativeAgentStatus as AgentStatus,
        NativeGroupMembers,
        NativeGroupObservationView,
        NativeGroupStatusRows,
        NativeGroupStatusView,
        NativePolicyAction,
        NativePocaTrajectory as Trajectory,
    )

    if action_mask_cache is None:
        action_mask_cache = OrderedDict()
    for rollout in rollouts:
        if len(rollout) == 8:
            yield from _dynamic_trajectories(
                rollout, horizon, behavior_id, measurements,
                action_mask_cache,
            )
            continue
        key, teams, frames, closing, boundaries, rewards, learning_agents = rollout
        terminal_tick = max(boundaries)
        reward_prefix = {}
        for team, events in rewards.items():
            reward_prefix[team] = events.prefix()
        experiences = {agent: [] for agent in learning_agents}
        previous = {}
        initial_action = np.zeros(6, dtype=np.int32)
        ordered_frames = chain(
            frames,
            ((terminal_tick, boundaries[terminal_tick]),),
        )
        for (tick, frame), (next_tick, following) in pairwise(ordered_frames):
            actions = {}
            for agent, row in frame.items():
                _record_training_row(agent, row, learning_agents, measurements)
                if agent in learning_agents:
                    actions[agent] = NativePolicyAction(
                        row["sampled_continuous"], row["discrete"].astype(np.int32),
                    )
            # Keep the tiny 1v1 path allocation-free. For large mixed-team
            # batches, index the frame once instead of scanning every enemy
            # for each MA-POCA groupmate query. Preserve frame order.
            members_by_team = None
            if len(frame) > 4:
                members_by_team = defaultdict(list)
                for member in frame:
                    members_by_team[teams[member]].append(member)
            # Group rewards depend on team and interval, not on the
            # individual policy controller. Cache only for larger active
            # cohorts; 1v1 avoids the per-frame dictionary allocation.
            interval_rewards = {} if len(actions) > 4 else None
            # AgentStatus is an immutable ML-Agents named tuple. Share its
            # observation/action references within this decision interval
            # rather than building an O(team_size**2) number of identical
            # status objects for each agent's centralized critic input.
            group_status_cache = {} if len(actions) > 4 else None
            next_group_observation_cache = {} if len(actions) > 4 else None
            for agent in actions:
                row = frame[agent]
                end = min(next_tick, closing[agent])
                done = end == closing[agent]
                team = teams[agent]
                members = (
                    members_by_team[team] if members_by_team is not None else
                    [mate for mate in frame if teams[mate] == team]
                )
                if group_status_cache is None:
                    group_status = [
                        AgentStatus(frame[mate]["observations"], 0.0, actions[mate], closing[mate] <= end)
                        for mate in members if mate != agent
                    ]
                else:
                    interval = (team, end)
                    statuses = group_status_cache.get(interval)
                    if statuses is None:
                        statuses = NativeGroupStatusRows(tuple(
                            (member, AgentStatus(
                                frame[member]["observations"], 0.0,
                                actions[member], closing[member] <= end,
                            ))
                            for member in members
                        ))
                        group_status_cache[interval] = statuses
                    # Keep teammate order and exclude self lazily. Same-tick
                    # agents share these immutable rows instead of retaining
                    # O(team_size) references per experience until PPO ingest.
                    group_status = NativeGroupStatusView(statuses, agent)
                mask = _cached_action_masks(row, action_mask_cache)
                if interval_rewards is None:
                    times, amounts = reward_prefix[team]
                    reward = float(amounts[bisect_right(times, end)] -
                                   amounts[bisect_right(times, tick)])
                else:
                    interval = (team, end)
                    reward = interval_rewards.get(interval)
                    if reward is None:
                        times, amounts = reward_prefix[team]
                        reward = float(amounts[bisect_right(times, end)] -
                                       amounts[bisect_right(times, tick)])
                        interval_rewards[interval] = reward
                steps = experiences[agent]
                steps.append(AgentExperience(
                    row["observations"], 0.0, done, actions[agent],
                    NativeActionLogProbs(
                        row["continuous_log_probs"], row["discrete_log_probs"],
                    ),
                    mask, previous.get(agent, initial_action),
                    False, None, group_status,
                    reward,
                ))
                previous[agent] = actions[agent].discrete
                if done or len(steps) == horizon:
                    observation_frame = boundaries[end] if done else following
                    if next_group_observation_cache is None:
                        next_group = [
                            observation_frame[mate]["observations"]
                            for mate in members if mate != agent and
                            (closing[mate] > end or end == terminal_tick)
                        ]
                    else:
                        interval = team, end, done
                        cached_next = next_group_observation_cache.get(interval)
                        if cached_next is None:
                            next_members = tuple(
                                mate for mate in members
                                if closing[mate] > end or end == terminal_tick
                            )
                            observations = tuple(
                                observation_frame[mate]["observations"]
                                for mate in next_members
                            )
                            cached_next = NativeGroupMembers(next_members), observations
                            next_group_observation_cache[interval] = cached_next
                        next_members, observations = cached_next
                        next_group = NativeGroupObservationView(
                            next_members, observations, agent,
                            excluded_agent_present=(
                                not done or end == terminal_tick
                            ),
                        )
                    yield Trajectory(
                        steps, observation_frame[agent]["observations"],
                        next_group,
                        f"{key[0]}:{key[1]}:{key[2]}:{agent}", behavior_id,
                    )
                    experiences[agent] = []


def bundle_captures(receipt_path, manifest_sha, checkpoint_sha, learner_slot,
                    expected_sha=None, partitions=None, verifier=None, pins=None):
    from native_distributed_collection import load_unique_json, read_bundle_receipt

    # Use the same bounded, owned-file receipt reader as the collection
    # barrier before resolving paths or allocating the JSON document.
    content = read_bundle_receipt(receipt_path)
    receipt_path = receipt_path.resolve(strict=True)
    root = receipt_path.parent
    if expected_sha is not None and hashlib.sha256(content).hexdigest() != expected_sha:
        raise ValueError("rollout bundle receipt differs from the approved digest")
    receipt = load_unique_json(content)
    captures = receipt.get("captures")
    if (type(receipt.get("schema_version")) is not int or
            receipt["schema_version"] != 1 or
            receipt.get("kind") != "native_rollout_bundle" or
            receipt.get("input_manifest_sha256") != manifest_sha or
            receipt.get("input_checkpoint_sha256") != checkpoint_sha or
            type(receipt.get("learner_slot")) is not type(learner_slot) or
            receipt.get("learner_slot") != learner_slot or
            not isinstance(captures, list) or not captures):
        raise ValueError("native rollout bundle does not match the learner inputs")
    # A bundle's semantic objective tensor is pinned beside its policy
    # capture. Different machines can compile different binary files, but
    # cannot combine incompatible policy feature layouts into one PPO update.
    metrics = receipt.get("rollout_metrics")
    if metrics is not None:
        if not isinstance(metrics, dict):
            raise ValueError("native rollout bundle contains invalid metrics")
        verified_policy_observations(metrics.get("policy_observations"))
    # Native collectors allocate independent contiguous global world-index
    # windows from the same source run. Never double-train an overlapping
    # window just because the physical collectors generated different
    # per-execution run UUIDs. Older receipts without partition metadata
    # retain their original supported import contract.
    partition = receipt.get("partition")
    if partition is not None:
        if not isinstance(partition, dict):
            raise ValueError("native rollout partition must be an object")
        source = partition.get("source_run_id")
        start = partition.get("world_start")
        count = partition.get("world_count")
        if (not isinstance(source, str) or not source.strip() or
                type(start) is not int or start < 0 or
                type(count) is not int or not 1 <= count <= 1024 or
                start + count > (1 << 63)):
            raise ValueError("native rollout partition has invalid source or world range")
        if (type(receipt.get("rollout_worlds")) is not int or
                receipt["rollout_worlds"] != count):
            raise ValueError("native rollout partition does not match its collected world count")
        if partitions is not None:
            for prior_start, prior_end in partitions[source]:
                if start < prior_end and prior_start < start + count:
                    raise ValueError("overlapping native rollout partitions from the same source run")
            partitions[source].append((start, start + count))
    pending = deque()
    for entry in captures:
        files = []
        for key in ("policy_capture", "notifications"):
            record = entry[key]
            relative = Path(record["path"])
            artifact = (root / relative).resolve(strict=True)
            if (relative.is_absolute() or not artifact.is_relative_to(root) or
                    not artifact.is_file()):
                raise ValueError(f"native rollout bundle has invalid {key} artifact")
            files.append((key, artifact, record["sha256"]))
        if pins is not None:
            # The learner verifies these pins on the same handles it reads.
            for key, artifact, digest in files:
                if artifact in pins and pins[artifact] != digest:
                    raise ValueError(f"conflicting native rollout {key} pins")
                pins[artifact] = digest
            yield tuple(artifact for _, artifact, _ in files)
            continue
        if verifier is None:
            for key, artifact, digest in files:
                if file_sha256(artifact) != digest:
                    raise ValueError(f"native rollout bundle has invalid {key} artifact")
            yield tuple(artifact for _, artifact, _ in files)
        else:
            # Keep at most four artifact pairs in flight. Results are
            # consumed in receipt order even when disk reads finish out of order.
            pending.append([(key, artifact, digest, verifier.submit(file_sha256, artifact))
                            for key, artifact, digest in files])
            if len(pending) < 4:
                continue
            yield _verified_capture_pair(pending.popleft())
    while pending:
        yield _verified_capture_pair(pending.popleft())


def _verified_capture_pair(files):
    for key, _, digest, future in files:
        if future.result() != digest:
            raise ValueError(f"native rollout bundle has invalid {key} artifact")
    return tuple(artifact for _, artifact, _, _ in files)


def verified_training_inputs(inputs, pins):
    """Keep each pair open while its bytes are decoded and verified."""
    for capture_path, journal_path, manifest in inputs:
        with open_regular_artifact(capture_path) as capture, open_regular_artifact(journal_path) as journal:
            def identities():
                return tuple((stat.st_dev, stat.st_ino, stat.st_size,
                              stat.st_mtime_ns, stat.st_ctime_ns)
                             for stat in (os.fstat(stream.fileno()) for stream in (capture, journal)))

            before = identities()
            digests = (hashlib.sha256(), hashlib.sha256())
            yield capture, journal, manifest, digests
            if identities() != before:
                raise ValueError("native rollout changed during learner ingestion")
            for path, digest in zip((capture_path, journal_path), digests):
                if path in pins and digest.hexdigest() != pins[path]:
                    raise ValueError(f"native rollout artifact differs from its pin: {path}")


_CAPTURE_MAX_STATISTICS = frozenset({
    "peak_inflight_decisions", "peak_inflight_episodes",
    "dynamic_policy_decision_phases_max", "dynamic_policy_peak_live_agents",
})


def merge_capture_statistics(destination, incoming):
    """Combine per-input counters in source order, retaining high-water marks."""
    for key, value in incoming.items():
        if isinstance(value, dict):
            merge_capture_statistics(destination.setdefault(key, {}), value)
        elif key in _CAPTURE_MAX_STATISTICS:
            destination[key] = max(destination.get(key, 0), value)
        else:
            destination[key] = destination.get(key, 0) + value


def prefetched_training_inputs(inputs, pins, manifests, checkpoint_sha, learner_slot,
                               statistics, consumed, timing):
    """Validate one upcoming journal while consuming the current capture.

    At most two input journals are resident. Capture decoding, trajectory
    ordering and final file verification remain on the ordered reader.
    """
    def prepare(item):
        started = time.thread_time()
        files = verified_training_inputs((item,), pins)
        source = None
        try:
            capture, journal, path, digests = next(files)
            manifest, manifest_sha = manifests[path]
            local_stats = {}
            source = completed_rollouts(
                capture, journal, manifest, manifest_sha, checkpoint_sha, learner_slot,
                stats=local_stats, capture_digest=digests[0], journal_digest=digests[1],
                prepare_barrier=True,
            )
            if next(source) is not None:
                raise RuntimeError("invalid native journal preparation barrier")
            return (source, files, local_stats, digests, manifest_sha,
                    time.thread_time() - started)
        except BaseException:
            if source is not None:
                source.close()
            files.close()
            raise

    def close_prepared(prepared):
        source, files = prepared[:2]
        source.close()
        files.close()

    items = iter(inputs)
    with ThreadPoolExecutor(max_workers=1, thread_name_prefix="bees-journal-prepare") as pool:
        first = next(items, None)
        pending = pool.submit(prepare, first) if first is not None else None
        try:
            while pending is not None:
                prepared = pending.result()
                pending = None
                source, files, local_stats, digests, manifest_sha, cpu = prepared
                try:
                    following = next(items, None)
                    if following is not None:
                        pending = pool.submit(prepare, following)
                    timing["preparation_cpu"] += cpu
                    yield source
                    # Advancing the file iterator checks the exact handles
                    # consumed by the journal and capture against their pins.
                    if next(files, None) is not None:
                        raise RuntimeError("unexpected additional native input")
                    merge_capture_statistics(statistics, local_stats)
                    consumed.append((digests[0].hexdigest(), digests[1].hexdigest(), manifest_sha))
                finally:
                    close_prepared(prepared)
        finally:
            if pending is not None and not pending.cancel():
                try:
                    close_prepared(pending.result())
                except BaseException:
                    # Preserve the error that stopped ordered ingestion.
                    pass


def synchronized_native_model_digest(modules, torch):
    """Fingerprint the complete source-owned PPO checkpoint on every rank.

    ML-Agents get_modules() may include an Adam optimizer: its state_dict
    contains nested parameter-index maps and non-tensor hyperparameters.
    Do not mistake this for an all-tensor neural-network module. Hash its
    full canonical state alongside actor, critic and running statistics,
    using type/length delimiters and stable key ordering. This runs once
    after training, never during a hot minibatch.
    """
    import math

    digest = hashlib.sha256()
    pending = []
    pending_group = None
    pending_elements = 0

    def flush():
        nonlocal pending_group, pending_elements
        if not pending:
            return
        tensors = [item for item in pending if not isinstance(item, bytes)]
        # One device transfer per bounded group of small tensors. The byte
        # stream still follows the original checkpoint's logical ordering.
        packed = (tensors[0] if len(tensors) == 1 else torch.cat(tensors)).to("cpu")
        if (packed.is_floating_point() or packed.is_complex()) and not bool(
            torch.isfinite(packed).all().item()
        ):
            raise ValueError("native learner produced non-finite checkpoint state")
        offset = 0
        for item in pending:
            if isinstance(item, bytes):
                digest.update(item)
            else:
                count = item.numel()
                digest.update(memoryview(packed[offset:offset + count].view(torch.uint8).numpy()))
                offset += count
        pending.clear()
        pending_group = None
        pending_elements = 0

    def emit(data):
        if pending:
            pending.append(data)
            if len(pending) >= 4096:
                flush()
        else:
            digest.update(data)

    def tensor_block(block):
        nonlocal pending_group, pending_elements
        if block.device.type == "cpu":
            flush()
            if (block.is_floating_point() or block.is_complex()) and not bool(
                torch.isfinite(block).all().item()
            ):
                raise ValueError("native learner produced non-finite checkpoint state")
            digest.update(memoryview(block.view(torch.uint8).numpy()))
            return
        group = (block.device, block.dtype)
        limit = max(1, (8 * 1024 * 1024) // block.element_size())
        if pending and (group != pending_group or pending_elements + block.numel() > limit):
            flush()
        pending_group = group
        pending.append(block)
        pending_elements += block.numel()

    def tagged_header(tag, length):
        emit(tag + length.to_bytes(8, "little"))

    def tagged(tag, value=b""):
        tagged_header(tag, len(value))
        emit(value)

    from bees_native_poca_optimizer import native_checkpoint_tensor_blocks

    def feed(value):
        if isinstance(value, torch.Tensor):
            tagged(b"T", str(value.dtype).encode())
            tagged(b"S", repr(tuple(value.shape)).encode())
            value = value.detach()
            item_size = value.element_size()
            tagged_header(b"V", value.numel() * item_size)
            # Bound both device compaction and host staging. The single
            # length prefix and logical byte order match the full encoding.
            chunk_elements = max(1, (8 * 1024 * 1024) // item_size)
            for block in native_checkpoint_tensor_blocks(value, chunk_elements):
                tensor_block(block)
        elif isinstance(value, dict):
            tagged(b"D", str(len(value)).encode())
            for key in sorted(value, key=lambda k: (type(k).__name__, repr(k))):
                feed(key)
                feed(value[key])
        elif isinstance(value, (list, tuple)):
            tagged(b"L" if isinstance(value, list) else b"Q",
                   str(len(value)).encode())
            for item in value:
                feed(item)
        elif value is None:
            tagged(b"N")
        elif isinstance(value, bool):
            tagged(b"B", b"1" if value else b"0")
        elif isinstance(value, int):
            tagged(b"I", str(value).encode())
        elif isinstance(value, float):
            if not math.isfinite(value):
                raise ValueError("native learner produced non-finite checkpoint state")
            tagged(b"F", value.hex().encode())
        elif isinstance(value, str):
            tagged(b"U", value.encode("utf-8"))
        elif isinstance(value, (torch.dtype, torch.device)):
            tagged(b"P", str(value).encode())
        else:
            raise ValueError(
                "native PPO state has an unsupported checkpoint value: "
                + type(value).__name__
            )

    for name, module in sorted(modules.items()):
        tagged(b"M", name.encode("utf-8"))
        feed(module.state_dict())
    flush()
    return digest.hexdigest()


def main(argv=None):
    global _RESIDENT_LEARNER, _PENDING_RESIDENT_LEARNER
    started_at = time.perf_counter()
    process_cpu_started_at = time.process_time()
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("capture", "journal"):
        parser.add_argument(name, type=Path, nargs="?")
    for name in ("manifest", "checkpoint", "config", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--learner-slot", type=int, help="train only on this manifest slot")
    parser.add_argument("--refresh-opponent-slot", type=int,
                        help="publish the newly trained checkpoint as this opponent slot for the next round")
    parser.add_argument(
        "--torch-threads", type=int,
        help="fixed CPU intra-op thread count for the optimizer, independent of rollout workers",
    )
    parser.add_argument(
        "--device", default="cpu",
        help="optimizer device: cpu, cuda, or cuda:N (ROCm PyTorch also uses cuda)",
    )
    parser.add_argument(
        "--learner-gpus", type=int, choices=tuple(range(1, 9)), default=1,
        help="number of local CUDA/ROCm MA-POCA optimizer ranks",
    )
    parser.add_argument("--learner-nodes", type=int, default=1,
                        help="number of machine-local torchrun process groups in one synchronous update")
    parser.add_argument("--learner-node-rank", type=int, default=0,
                        help="zero-based identity of this machine in the optimizer group")
    parser.add_argument("--learner-backend", choices=("auto", "nccl", "gloo"),
                        default="auto", help="shared distributed gradient backend")
    parser.add_argument("--learner-group-id",
                        help="Hub-authorized immutable optimizer bundle UUID shared by all nodes")
    parser.add_argument(
        "--rollout", type=Path, nargs=3, action="append", default=[],
        metavar=("CAPTURE", "JOURNAL", "MANIFEST"),
        help="add another completed capture sampled from the same learner checkpoint",
    )
    parser.add_argument("--rollout-bundle", type=Path, action="append", default=[],
                        help="import a completed collection receipt and its captures")
    parser.add_argument("--pinned-rollout-bundle", nargs=2, action="append", default=[],
                        metavar=("RECEIPT", "SHA256"), help="import a receipt with an approved digest")
    parser.add_argument("--pinned-rollout-list", nargs=2,
                        metavar=("FILE", "SHA256"), help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    if args.pinned_rollout_list is not None:
        if args.pinned_rollout_bundle or args.rollout_bundle:
            parser.error("use one native collector pin list or individual bundle pins")
        args.pinned_rollout_bundle = read_pinned_rollout_list(*args.pinned_rollout_list)
    bundles = [(path, None) for path in args.rollout_bundle]
    bundles.extend((Path(path), digest) for path, digest in args.pinned_rollout_bundle)
    if (args.capture is None) != (args.journal is None) or (
            args.capture is None and not (bundles or args.rollout)):
        parser.error("supply a capture and journal or completed rollout inputs")

    if args.torch_threads is not None and not 1 <= args.torch_threads <= 256:
        parser.error("--torch-threads must be between 1 and 256")
    learner_source_sha = _LOADED_LEARNER_SOURCE_SHA
    if learner_runtime_sha256() != learner_source_sha:
        raise ValueError("native learner source changed; restart the resident learner")
    import torch
    from bees_cpu_budget import default_native_torch_threads
    effective_torch_threads = (
        args.torch_threads if args.torch_threads is not None
        else default_native_torch_threads(args.learner_gpus)
    )
    configure_native_learner_threads(torch, effective_torch_threads)
    from bees_native_poca_update import native_poca_update_policy
    from bees_native_actor import NativeBeesActor
    from bees_native_policy_contract import NativeBeesBehaviorSpec, native_checkpoint_state
    from bees_native_poca_optimizer import NativePocaOptimizer, native_checkpoint_is_finite
    from native_poca_round import (
        NativePocaPolicy,
        NativePocaRound,
        NativePocaSettings,
        parse_native_trainer_document,
    )

    try:
        device = torch.device(args.device)
    except (TypeError, RuntimeError) as error:
        parser.error(f"invalid optimizer device: {error}")
    if device.type not in ("cpu", "cuda"):
        parser.error("optimizer device must be cpu, cuda, or cuda:N")
    if device.type == "cuda" and (
        not torch.cuda.is_available() or
        (device.index is not None and device.index >= torch.cuda.device_count())
    ):
        parser.error(f"optimizer device {device} is not available")
    if not 1 <= args.learner_nodes <= 8 or not 0 <= args.learner_node_rank < args.learner_nodes:
        parser.error("optimizer node count and node rank must identify 1–8 participating machines")
    if args.learner_nodes > 1:
        if not isinstance(args.learner_group_id, str) or re.fullmatch(
                r"[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}",
                args.learner_group_id) is None:
            parser.error("multi-machine optimizer requires its immutable Hub bundle UUID")
    elif args.learner_group_id is not None:
        parser.error("single-machine optimizer cannot claim a multi-machine Hub bundle")
    learner_workers = args.learner_nodes * args.learner_gpus
    rank = 0
    local_rank = 0
    if learner_workers > 1:
        # Each torchrun rank consumes the SAME verified physical gameplay
        # experience and checkpoint; the existing global MA-POCA sampler
        # assigns disjoint minibatch rows across all machines and GPUs.
        if (device.type != "cuda" or
                torch.cuda.device_count() < args.learner_gpus or
                int(os.environ.get("WORLD_SIZE", "0")) != learner_workers or
                int(os.environ.get("LOCAL_WORLD_SIZE", "0")) != args.learner_gpus):
            parser.error("native distributed optimizer needs the complete GPU torchrun world")
        rank = int(os.environ.get("RANK", "-1"))
        local_rank = int(os.environ.get("LOCAL_RANK", "-1"))
        group_rank = int(os.environ.get("GROUP_RANK", "-1"))
        if (rank not in range(learner_workers) or
                local_rank not in range(args.learner_gpus) or
                rank != args.learner_node_rank * args.learner_gpus + local_rank or
                group_rank != args.learner_node_rank):
            parser.error("native learner global rank disagrees with its authorized node and local GPU")
        torch.cuda.set_device(local_rank)
        device = torch.device("cuda", local_rank)
        backend = args.learner_backend
        if backend == "auto":
            backend = ("nccl" if os.name != "nt" and
                       torch.distributed.is_nccl_available() else "gloo")
        if (backend == "nccl" and not torch.distributed.is_nccl_available() or
                backend == "gloo" and not torch.distributed.is_gloo_available()):
            parser.error("native learner distributed collective backend is unavailable")
        if _RESIDENT_DISTRIBUTED_SERVICE:
            if (args.learner_nodes != 1 or not torch.distributed.is_initialized() or
                    torch.distributed.get_backend() != backend or
                    torch.distributed.get_world_size() != learner_workers):
                raise ValueError("resident native learner process group differs from the request")
        else:
            torch.distributed.init_process_group(backend, init_method="env://")
    elif int(os.environ.get("WORLD_SIZE", "1")) > 1:
        parser.error("distributed native learner must request the full torchrun world")
    from bees_native_policy_contract import configure_native_device
    configure_native_device(device, threads=effective_torch_threads)
    # Every native CUDA/ROCm PPO minibatch previously forced multiple
    # GPU-to-CPU scalar synchronizations for diagnostic losses and
    # centralized-critic normalization. Delay detached statistics until
    # the one authoritative update boundary. This preserves the same
    # losses, gradients, batch order, Adam steps and configured PPO
    # hyperparameters; headless CPU updates keep their existing path.
    from bees_poca_runtime_state import configure_poca_learner_optimizations
    learner_execution = configure_poca_learner_optimizations(
        sync_cleanup=(device.type == "cuda"),
    )
    with native_distributed_stage(torch, learner_workers, "configuration validation"):
        from native_distributed_collection import load_unique_json

        trainer_config_bytes = read_learner_document(args.config)
        trainer_config_sha = hashlib.sha256(trainer_config_bytes).hexdigest()
        trainer_document = parse_native_trainer_document(trainer_config_bytes)
        try:
            native_settings = NativePocaSettings.from_document(trainer_document)
        except (TypeError, ValueError) as error:
            raise ValueError(f"invalid native v26 POCA configuration: {error}") from error
        behavior_id = "BeesRL1v1?team=0"
        native_optimizer_config = native_settings.optimizer_config
        primary_path = args.manifest.resolve(strict=True)
        direct_inputs = [(args.capture, args.journal, primary_path)] if args.capture else []
        inputs = [
            (capture, journal, manifest.resolve(strict=True))
            for capture, journal, manifest in [*direct_inputs, *args.rollout]
        ]
        manifests = {}
        for path in [primary_path, *(path for _, _, path in inputs)]:
            if path not in manifests:
                content = read_learner_document(path)
                document = load_unique_json(content.decode("utf-8"))
                if not isinstance(document, dict):
                    raise ValueError(f"native learner manifest must be an object: {path}")
                manifests[path] = document, hashlib.sha256(content).hexdigest()
        primary_manifest, primary_manifest_sha = manifests[primary_path]
        if args.refresh_opponent_slot is not None:
            if (args.learner_slot is None or
                    args.refresh_opponent_slot == args.learner_slot or
                    not 0 <= args.refresh_opponent_slot < (1 << 32)):
                raise ValueError("opponent refresh requires a distinct explicit uint32 learner and opponent slot")
            candidates = [
                item for item in primary_manifest.get("models", [])
                if item.get("slot") == args.refresh_opponent_slot
            ]
            if len(candidates) != 1 or candidates[0].get("backend") not in ("mlagents", "onnx"):
                raise ValueError("refreshed opponent must be an existing native opponent slot")
    with native_distributed_stage(torch, learner_workers, "checkpoint validation"):
        resident = _RESIDENT_LEARNER
        with open_regular_artifact(args.checkpoint) as source:
            input_sha = stream_sha256(source)
            reuse_resident = (
                resident is not None and
                resident["checkpoint_sha256"] == input_sha and
                resident["trainer_config_sha256"] == trainer_config_sha and
                resident["device"] == str(device) and
                resident["torch_threads"] == args.torch_threads and
                args.learner_nodes == 1 and
                (args.learner_gpus == 1 or _RESIDENT_DISTRIBUTED_SERVICE)
            )
            if reuse_resident:
                # The verified digest already matches the resident state. No
                # checkpoint bytes are consumed after hashing in this path.
                checkpoint = None
            else:
                source.seek(0)
                checkpoint = torch.load(source, map_location="cpu", weights_only=True)
                source.seek(0)
                if stream_sha256(source) != input_sha:
                    raise ValueError("optimizer input checkpoint changed while loading")
                input_finite = native_checkpoint_is_finite(checkpoint, torch)
                if not input_finite:
                    raise ValueError("native optimizer input checkpoint contains non-finite values")
    if not reuse_resident:
        _RESIDENT_LEARNER = None
    # Key global sampling streams to the verified checkpoint so a retry is
    # reproducible while a successor checkpoint receives a fresh minibatch
    # permutation stream. Policy.seed alone does not seed these globals.
    learner_seed = int(input_sha[:16], 16)
    seed_native_learner_streams(torch, device, learner_seed)
    with native_distributed_stage(torch, learner_workers, "input receipts"):
        partitions = defaultdict(list)
        input_pins = {}
        for receipt, digest in bundles:
            inputs.extend(
                (capture, journal, primary_path)
                for capture, journal in bundle_captures(
                    receipt, primary_manifest_sha, input_sha, args.learner_slot, digest,
                    partitions=partitions, pins=input_pins,
                )
            )
        if learner_workers > 1:
            # Compare the issued input identities before allocating the model
            # or decoding captures. The later ingestion check still verifies
            # the actual bytes, including unpinned direct inputs.
            preflight = {
                "runtime": learner_source_sha,
                "config": trainer_config_sha,
                "checkpoint": input_sha,
                "manifest": primary_manifest_sha,
                "learner_slot": args.learner_slot,
                "refresh_opponent_slot": args.refresh_opponent_slot,
                "group": args.learner_group_id,
                "nodes": args.learner_nodes,
                "gpus_per_node": args.learner_gpus,
                "inputs": [
                    (input_pins.get(capture), input_pins.get(journal), manifests[path][1])
                    for capture, journal, path in inputs
                ],
            }
            preflight_sha = hashlib.sha256(json.dumps(
                preflight, sort_keys=True, separators=(",", ":"),
            ).encode("utf-8")).hexdigest()
    if learner_workers > 1:
        preflight_reports = [None] * learner_workers
        torch.distributed.all_gather_object(preflight_reports, preflight_sha)
        if len(set(preflight_reports)) != 1:
            raise ValueError("native learner ranks disagree on issued inputs")
    # Trainer workspaces are machine-local, including on non-publishing
    # nodes. Only global rank zero owns the durable checkpoint/manifest.
    with native_distributed_stage(torch, learner_workers, "output preparation"):
        if local_rank == 0:
            args.output.mkdir()
    def policy_factory(seed, behavior_spec):
        return NativePocaPolicy(
            seed,
            behavior_spec,
            native_settings.network_settings,
            NativeBeesActor,
            {"conditional_sigma": False, "tanh_squash": False},
            device,
        )

    def optimizer_factory(policy):
        return NativePocaOptimizer(policy, native_optimizer_config)

    with native_distributed_stage(torch, learner_workers, "learner initialization"):
        if reuse_resident:
            trainer = resident["trainer"]
            trainer.begin_next_round()
        else:
            _RESIDENT_LEARNER = None
            memory = native_settings.network_settings.memory
            trainer = NativePocaRound(
                max_steps=native_settings.max_steps,
                hyperparameters=native_settings.hyperparameters,
                sequence_length=None if memory is None else memory.sequence_length,
                trajectory_chunk_size=native_settings.time_horizon,
                seed=learner_seed,
                update_policy=native_poca_update_policy,
                optimizer_factory=optimizer_factory,
                policy_factory=policy_factory,
            )
            trainer.load_checkpoint(NativeBeesBehaviorSpec(), checkpoint)
        policy = trainer.policy
        # Fresh construction initializes modules and consumes Torch RNG values.
        # Resident reuse skips that construction. Begin ingestion with identical
        # sampling streams in both cases for the same verified checkpoint.
        seed_native_learner_streams(torch, device, learner_seed)
        # The CPU checkpoint is needed only when initializing a fresh learner.
        # Resident rounds already hold the verified checkpoint state in place.
        del checkpoint
    processing_started = time.perf_counter()
    processing_cpu_started = time.process_time()
    terminal_steps = 0
    from bees_poca_runtime_state import POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
    from native_poca_trajectory import (
        NativeEpisodeIdentityIndex,
            chunked_native_trajectory_events,
        prepare_native_poca_trajectory_batch,
        process_prepared_native_poca_trajectory_batch,
        prefetched_native_rollouts,
    )
    pending_trajectories = []
    pending_experiences = 0
    trajectory_batch_experience_limit = max(
        POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES,
        native_settings.time_horizon,
    )
    queued_trajectory_batch = None
    trajectory_batch_count = 0
    trajectory_batch_trajectories = 0
    trajectory_batch_experiences = 0
    trajectory_batch_max_experiences = 0
    trajectory_batch_wall_seconds = 0.0
    trajectory_batch_cpu_seconds = 0.0
    trajectory_materialization_wall_seconds = 0.0
    trajectory_materialization_cpu_seconds = 0.0
    trajectory_materialization_wait_seconds = 0.0
    trajectory_learner_evaluation_wall_seconds = 0.0

    def process_queued_trajectories():
        nonlocal queued_trajectory_batch, terminal_steps, trajectory_ingest_cpu_seconds
        nonlocal trajectory_batch_count, trajectory_batch_trajectories
        nonlocal trajectory_batch_experiences, trajectory_batch_max_experiences
        nonlocal trajectory_batch_wall_seconds, trajectory_batch_cpu_seconds
        nonlocal trajectory_materialization_wall_seconds, trajectory_materialization_cpu_seconds
        nonlocal trajectory_materialization_wait_seconds, trajectory_learner_evaluation_wall_seconds
        if queued_trajectory_batch is None:
            return
        batch, batch_experiences, prepared = queued_trajectory_batch
        trainer.ensure_trajectory_batch_capacity(batch)
        wait_started = time.perf_counter()
        buffers, materialize_seconds, materialize_cpu_seconds = prepared.result()
        trajectory_materialization_wait_seconds += time.perf_counter() - wait_started
        trajectory_materialization_wall_seconds += materialize_seconds
        trajectory_materialization_cpu_seconds += materialize_cpu_seconds
        trajectory_ingest_cpu_seconds += materialize_cpu_seconds
        batch_wall_started = time.perf_counter()
        batch_cpu_started = time.thread_time()
        process_prepared_native_poca_trajectory_batch(
            trainer, batch, buffers, materialize_seconds,
        )
        queued_trajectory_batch = None
        # Sum the two stages for per-batch service metrics. They may overlap
        # work on another batch, so these totals are not elapsed round time.
        evaluation_seconds = time.perf_counter() - batch_wall_started
        trajectory_learner_evaluation_wall_seconds += evaluation_seconds
        trajectory_batch_wall_seconds += materialize_seconds + evaluation_seconds
        trajectory_batch_cpu_seconds += (
            materialize_cpu_seconds + time.thread_time() - batch_cpu_started
        )
        trajectory_batch_count += 1
        trajectory_batch_trajectories += len(batch)
        trajectory_batch_experiences += batch_experiences
        trajectory_batch_max_experiences = max(
            trajectory_batch_max_experiences,
            batch_experiences,
        )
        terminal_steps += sum(int(trajectory.done_reached) for trajectory in batch)

    def flush_pending_trajectories():
        nonlocal pending_trajectories, pending_experiences, queued_trajectory_batch
        if not pending_trajectories:
            return
        # Prepare the next batch while the learner evaluates the preceding one.
        # Only this CPU materializer runs in the worker. All model, optimizer
        # and update-buffer ownership remains on the learner thread.
        batch, pending_trajectories = pending_trajectories, []
        count, pending_experiences = pending_experiences, 0
        prepared = trajectory_preparer.submit(prepare_native_poca_trajectory_batch, batch)
        previous = queued_trajectory_batch
        queued_trajectory_batch = (batch, count, prepared)
        if previous is not None:
            current = queued_trajectory_batch
            queued_trajectory_batch = previous
            process_queued_trajectories()
            queued_trajectory_batch = current

    with native_distributed_stage(torch, learner_workers, "experience ingestion"):
        with (
            ThreadPoolExecutor(max_workers=1, thread_name_prefix="bees-trajectory-prepare") as trajectory_preparer,
            NativeEpisodeIdentityIndex() as episode_keys,
        ):
            capture_stats = {}
            reader_stats = {}
            reader_timing = {"wall": 0.0, "cpu": 0.0, "preparation_cpu": 0.0}
            action_mask_cache = OrderedDict()
            capture_read_wall_seconds = 0.0
            trajectory_ingest_wall_seconds = 0.0
            capture_read_cpu_seconds = 0.0
            trajectory_ingest_cpu_seconds = 0.0
            consumed_input_digests = []
            trajectory_build_timing = {"wall": 0.0, "cpu": 0.0}

            def trajectory_events(source):
                """Reconstruct ordered trajectories on the bounded reader thread."""
                try:
                    for rollout in source:
                        yield rollout[0], None
                        iterator = iter(trajectories(
                            (rollout,), native_settings.time_horizon, behavior_id,
                            capture_stats, action_mask_cache,
                        ))
                        while True:
                            started = time.perf_counter()
                            cpu_started = time.thread_time()
                            try:
                                trajectory = next(iterator)
                            except StopIteration:
                                break
                            finally:
                                trajectory_build_timing["wall"] += time.perf_counter() - started
                                trajectory_build_timing["cpu"] += time.thread_time() - cpu_started
                            yield None, trajectory
                finally:
                    close = getattr(source, "close", None)
                    if close is not None:
                        close()

            def all_trajectory_events():
                with closing(prefetched_training_inputs(
                    inputs, input_pins, manifests, input_sha, args.learner_slot,
                    reader_stats, consumed_input_digests, reader_timing,
                )) as prepared_inputs:
                    for source in prepared_inputs:
                        yield from trajectory_events(source)

            chunks = chunked_native_trajectory_events(all_trajectory_events())

            def validated_chunks(prepared_chunks):
                nonlocal trajectory_ingest_wall_seconds, trajectory_ingest_cpu_seconds
                for chunk in prepared_chunks:
                    started = time.perf_counter()
                    cpu_started = time.thread_time()
                    keys = [key for key, _ in chunk if key is not None]
                    if keys and not episode_keys.add_many(keys):
                        raise ValueError("the same completed episode was supplied more than once")
                    trajectory_ingest_wall_seconds += time.perf_counter() - started
                    trajectory_ingest_cpu_seconds += time.thread_time() - cpu_started
                    yield chunk

            with prefetched_native_rollouts(chunks, reader_timing) as prepared_chunks:
                for episode_key, trajectory in chain.from_iterable(validated_chunks(prepared_chunks)):
                    ingest_started = time.perf_counter()
                    ingest_cpu_started = time.thread_time()
                    if episode_key is not None:
                        pass  # Already checked as part of the bounded handoff.
                    else:
                        trajectory_experiences = trajectory.step_count
                        if not trajectory_experiences:
                            # Preserve stock handling for bookkeeping-only
                            # trajectories and keep their ordering relative to batches.
                            flush_pending_trajectories()
                            process_queued_trajectories()
                            trainer.record_trajectory(trajectory)
                            terminal_steps += int(trajectory.done_reached)
                        elif (
                            pending_trajectories
                            and pending_experiences + trajectory_experiences
                            > trajectory_batch_experience_limit
                        ):
                            flush_pending_trajectories()
                        if trajectory_experiences:
                            pending_trajectories.append(trajectory)
                            pending_experiences += trajectory_experiences
                            if pending_experiences >= trajectory_batch_experience_limit:
                                flush_pending_trajectories()
                    trajectory_ingest_wall_seconds += time.perf_counter() - ingest_started
                    trajectory_ingest_cpu_seconds += time.thread_time() - ingest_cpu_started
            ingest_started = time.perf_counter()
            ingest_cpu_started = time.thread_time()
            flush_pending_trajectories()
            process_queued_trajectories()
            trajectory_ingest_wall_seconds += time.perf_counter() - ingest_started
            trajectory_ingest_cpu_seconds += time.thread_time() - ingest_cpu_started
        if capture_stats.keys() & reader_stats.keys():
            raise RuntimeError("native reader and trajectory statistics overlap")
        capture_stats.update(reader_stats)
        capture_read_wall_seconds = max(0.0, reader_timing["wall"] - trajectory_build_timing["wall"])
        capture_read_cpu_seconds = max(
            0.0, reader_timing["cpu"] + reader_timing["preparation_cpu"] - trajectory_build_timing["cpu"],
        )
        trajectory_ingest_wall_seconds += trajectory_build_timing["wall"]
        trajectory_ingest_cpu_seconds += trajectory_build_timing["cpu"]
        opponent_steps = capture_stats.get("native_capture_opponent_steps", 0)
        mission_learner_decisions = capture_stats.get(
            "native_capture_mission_learner_decisions", 0,
        )
        # Mission flags and durable physical terminal records must reconcile
        # exactly. This also catches a goal accidentally encoded in a plain
        # elimination battle, even without a parent collector summary.
        verified_goal_rows = capture_stats.get(
            "native_mission_learner_decision_rows_validated", 0,
        )
        verified_kinds = capture_stats.get("native_mission_learner_decisions_by_kind", {})
        if (verified_goal_rows != mission_learner_decisions or
                sum(verified_kinds.values()) != verified_goal_rows):
            raise ValueError(
                "native learner objective features disagree with durable "
                "per-episode mission identities"
            )
        steps = trainer.update_buffer.num_experiences
        if steps < native_settings.hyperparameters.batch_size:
            raise ValueError("capture contains fewer observed intervals than one optimizer minibatch")
    with native_distributed_stage(torch, learner_workers, "input identity preparation"):
        numerical_environment = native_learner_numerical_environment(torch, device)
        global_input_sha = None
        if learner_workers > 1:
            # Across machines paths and local filesystem metadata differ. Agree
            # on exact source bytes rather than merely equal step counts before
            # any gradient reduction or Adam update. The scan is one-time per
            # round, never part of an optimizer minibatch.
            source_identity = {
                "learner_runtime_sha256": learner_source_sha,
                "numerical_environment": numerical_environment,
                "checkpoint": input_sha,
                "manifest": primary_manifest_sha,
                "trainer": trainer_config_sha,
                "optimizer_group_id": args.learner_group_id,
                "learner_nodes": args.learner_nodes,
                "gpus_per_node": args.learner_gpus,
                "collective_backend": torch.distributed.get_backend(),
                "learner_slot": args.learner_slot,
                # A self-play opponent promotion is a group-level training
                # decision. Different node flags must not share gradient work
                # and then publish diverging manifests under one Hub bundle.
                "refresh_opponent_slot": args.refresh_opponent_slot,
                "captures": consumed_input_digests,
            }
            own_source_sha = hashlib.sha256(
                json.dumps(source_identity, sort_keys=True,
                           separators=(",", ":")).encode("utf-8")
            ).hexdigest()
        sources = [None] * learner_workers
        torch.distributed.all_gather_object(sources, own_source_sha)
        if len(set(sources)) != 1:
            raise ValueError("native learner ranks disagree on pinned gameplay or trainer inputs")
        if args.learner_nodes > 1:
            global_input_sha = own_source_sha
    if learner_workers > 1:
        # Exactly equal offline source experience is required by the
        # disjoint-global-minibatch sampler. An accidentally different
        # collector input must fail on every rank before any Adam step.
        evidence = torch.tensor(
            [steps, mission_learner_decisions, len(episode_keys)],
            device=("cpu" if torch.distributed.get_backend() == "gloo" else device),
            dtype=torch.int64,
        )
        low, high = evidence.clone(), evidence.clone()
        torch.distributed.all_reduce(low, op=torch.distributed.ReduceOp.MIN)
        torch.distributed.all_reduce(high, op=torch.distributed.ReduceOp.MAX)
        if not torch.equal(low, high):
            raise ValueError("native GPU learner ranks ingested different gameplay experience")
        # The shared native MA-POCA trainer pins one global permutation
        # per epoch, independently of each rank's forward/backward RNG.
        from bees_poca_runtime_state import configure_native_distributed_shuffle
        configure_native_distributed_shuffle(
            int(input_sha[:8], 16) ^ int(primary_manifest_sha[:8], 16)
        )
    processing_wall_seconds = time.perf_counter() - processing_started
    processing_cpu_seconds = time.process_time() - processing_cpu_started
    with native_distributed_stage(torch, learner_workers, "return validation"):
        controller_returns = trainer.cumulative_returns_since_policy_update
        if not controller_returns.all_finite:
            raise ValueError("native learner produced a non-finite environment return")
        controller_return_count = controller_returns.count
        controller_return_mean = controller_returns.mean
        controller_return_min = controller_returns.minimum
        controller_return_max = controller_returns.maximum
        group_returns = trainer.group_returns_since_policy_update
        if not group_returns.all_finite:
            raise ValueError("native learner produced a non-finite group return")
    with OptimizerResourceSampler(torch, device) as resources:
        update_started = time.perf_counter()
        update_cpu_started = time.process_time()
        if not trainer.update():
            raise RuntimeError("native MA-POCA did not update its policy")
        if device.type == "cuda":
            torch.cuda.synchronize(device)
        update_wall_seconds = time.perf_counter() - update_started
        update_cpu_seconds = time.process_time() - update_cpu_started
    resource_metrics = resources.summary()
    # Report actual accelerated optimizer dispatch, not physical GPU
    # utilization or the mere availability of PyTorch's fast paths.
    from bees_poca_profiling import poca_completed_gpu_execution_metrics
    from bees_poca_runtime_state import poca_learner_optimization_options
    graph_counts = poca_completed_gpu_execution_metrics()
    optimizer_minibatch_execution = {
        name: graph_counts.get(name)
        for name in (
            "completed_minibatches", "update_wall_seconds",
            "minibatches_per_wall_second",
            "tensor_cache_fallback_reason",
            "cpu_prepare_workers", "cpu_prepare_affinity_cpus",
            "cpu_prepare_torch_threads", "cpu_prepare_cpu_budget",
            "cpu_prepare_mode", "tensor_cache_storage",
            "tensor_cache_bytes", "source_buffer_fields_released",
            "group_cache_storage",
            "group_cache_bytes",
        )
        if name in graph_counts
    }
    graph_execution = {
        "graph_captures": graph_counts.get("graph_captures", 0),
        "graph_replays": graph_counts.get("graph_replays", 0),
        "graph_skips": graph_counts.get("graph_skips", 0),
        "graph_memory_skips": graph_counts.get("graph_memory_skips", 0),
        "graph_full_replays": graph_counts.get("graph_full_replays", 0),
        "graph_adam_replays": graph_counts.get("graph_adam_replays", 0),
    } if graph_counts else None
    adam = getattr(trainer.optimizer, "optimizer", None)
    live_groups = getattr(adam, "param_groups", ())
    fused_adam_active = bool(
        isinstance(adam, torch.optim.Adam) and live_groups and
        all(group.get("fused") is True for group in live_groups))
    cuda_graph_requested = bool(poca_learner_optimization_options().cuda_graphs)
    # Execution choices are settings, not measured speedups. The actual
    # host/GPU wall-time and dispatch counters follow below.
    learner_execution_settings = {
        "deferred_cuda_scalar_statistics": bool(
            learner_execution.effective_sync_cleanup),
        "cpu_minibatch_prepare_eligible": bool(
            learner_execution.effective_sync_cleanup and device.type == "cuda"),
        "cuda_graphs_requested": cuda_graph_requested,
        "stream_shards": int(learner_execution.stream_shards),
        "minibatch_prefetch_requested": bool(learner_execution.minibatch_prefetch),
    }
    resource_metrics["update_process_cpu_core_equivalents"] = (
        update_cpu_seconds / update_wall_seconds if update_wall_seconds > 0 else None
    )
    # PyTorch allocator peaks describe this process, not total device VRAM.
    # Read once per round, never in the simulation or optimizer hot loop.
    cuda_metrics = {}
    if device.type == "cuda":
        cuda_metrics = {
            "torch_cuda_device_name": torch.cuda.get_device_name(device),
            "torch_cuda_process_peak_allocated_bytes": torch.cuda.max_memory_allocated(device),
            "torch_cuda_process_peak_reserved_bytes": torch.cuda.max_memory_reserved(device),
        }
    if learner_workers > 1:
        # A completed rank is not proof that the other GPU trained.
        # Publish the existing single checkpoint only after both ranks
        # finished the same number of synchronously reduced PPO minibatches.
        local = {
            "rank": rank, "node_rank": args.learner_node_rank,
            "local_rank": local_rank, "device": str(device),
            "device_name": torch.cuda.get_device_name(device),
            "torch_intraop_threads": torch.get_num_threads(),
            "torch_interop_threads": torch.get_num_interop_threads(),
            "gradient_syncs": getattr(trainer.optimizer, "_bees_distributed_grad_syncs", 0),
            "masked_loss_syncs": getattr(
                trainer.optimizer, "_bees_distributed_masked_loss_syncs", 0,
            ),
            "masked_loss_submission_wall_seconds": getattr(
                trainer.optimizer, "_bees_distributed_masked_loss_submission_seconds", 0.0,
            ),
            "gradient_backend": torch.distributed.get_backend(),
            "gradient_submission_wall_seconds": getattr(
                trainer.optimizer, "_bees_distributed_sync_submission_seconds", 0.0,
            ),
            "update_wall_seconds": update_wall_seconds,
            "fused_adam_active": int(fused_adam_active),
            "cuda_graph_requested": int(cuda_graph_requested),
            "learner_execution_settings": learner_execution_settings,
            "measured_minibatch_execution": optimizer_minibatch_execution,
            **({"graph_execution": graph_execution} if graph_execution is not None else {}),
            "update_resource_measurements": resource_metrics,
            **cuda_metrics,
        }
        gpu_worker_metrics = [None] * learner_workers
        torch.distributed.all_gather_object(gpu_worker_metrics, local)
        if (any(row["rank"] != i or
                row["node_rank"] != i // args.learner_gpus or
                row["local_rank"] != i % args.learner_gpus or
                row["device"] != f"cuda:{i % args.learner_gpus}" or
                row["gradient_syncs"] < 1 or
                row["masked_loss_syncs"] != row["gradient_syncs"]
                for i, row in enumerate(gpu_worker_metrics)) or
                len({row["gradient_syncs"] for row in gpu_worker_metrics}) != 1):
            raise ValueError("native GPUs completed different optimizer minibatch counts")
    else:
        gpu_worker_metrics = None
    # Bundle receipts pin the artifact digests, not only their own JSON.
    # Files may change while an update runs on a different worker; refuse
    # to publish learned weights if any input no longer matches its pin.
    with native_distributed_stage(torch, learner_workers, "publication validation"):
        # Attest to the exact documents used to construct this round. A
        # changed file must not acquire the identity of the loaded settings.
        for path, expected in [
            (args.config, trainer_config_sha),
            *((path, digest) for path, (_, digest) in manifests.items()),
        ]:
            if hashlib.sha256(read_learner_document(path)).hexdigest() != expected:
                raise ValueError(f"native learner document changed during the round: {path}")
        # torchrun ranks on one node share the same bundle paths. Every rank
        # has already verified the bytes it consumed and agreed on their
        # identities. Recheck the current files once per node, then propagate
        # any failure through the stage collective before publication.
        if local_rank == 0:
            with ThreadPoolExecutor(max_workers=4, thread_name_prefix="bees-capture-verify") as verifier:
                for receipt, digest in bundles:
                    for _ in bundle_captures(
                        receipt, primary_manifest_sha, input_sha, args.learner_slot, digest,
                        verifier=verifier,
                    ):
                        pass
        if learner_runtime_sha256() != learner_source_sha:
            raise ValueError("native learner implementation changed during the update")
    modules = trainer.checkpoint_modules()
    if learner_workers == 1 and not native_checkpoint_is_finite(
        {name: module.state_dict() for name, module in modules.items()}, torch,
    ):
        raise ValueError("native learner produced non-finite checkpoint state")
    next_model_consensus_sha = None
    if learner_workers > 1:
        # Every rank must produce identical model and Adam checkpoint state.
        # Check only at the round boundary; the packed gradients remain
        # the sole synchronization path inside each PPO minibatch.
        try:
            own_digest = synchronized_native_model_digest(modules, torch)
            local_consensus = (own_digest, None)
        except Exception as error:
            own_digest = None
            local_consensus = (None, f"{type(error).__name__}: {error}"[:1000])
        consensus = [None] * learner_workers
        torch.distributed.all_gather_object(consensus, local_consensus)
        errors = [error for _, error in consensus if error is not None]
        if errors:
            raise ValueError("native checkpoint consensus failed: " + errors[0])
        if len({digest for digest, _ in consensus}) != 1:
            raise ValueError("native GPU learners disagree on final synchronized checkpoint state")
        next_model_consensus_sha = own_digest
        torch.distributed.barrier()
        if rank != 0:
            if args.learner_nodes > 1 and local_rank == 0:
                # Only one authorized process per non-publishing machine
                # reports its local ranks. Global rank zero remains the sole
                # owner of the actual checkpoint and model manifest.
                node_receipt = {
                    "schema_version": 1,
                    "kind": "native_distributed_optimizer_node_complete",
                    "learner_runtime_sha256": learner_source_sha,
                    "numerical_environment": numerical_environment,
                    "node_rank": args.learner_node_rank,
                    "node_count": args.learner_nodes,
                    "optimizer_group_id": args.learner_group_id,
                    "local_gpu_workers": args.learner_gpus,
                    "global_gpu_workers": learner_workers,
                    "input_checkpoint_sha256": input_sha,
                    "input_manifest_sha256": primary_manifest_sha,
                    "global_input_sha256": global_input_sha,
                    "model_consensus_sha256": next_model_consensus_sha,
                    "gpu_per_device": [
                        worker for worker in gpu_worker_metrics
                        if worker["node_rank"] == args.learner_node_rank
                    ],
                }
                def write_node_result(stream):
                    json.dump(node_receipt, stream, indent=2)
                    stream.write("\n")
                publish_immutable_optimizer_artifact(
                    args.output / "node-result.json", write_node_result,
                )
            # All non-primary GPU ranks must reach the same boundary.
            # Only the per-machine local rank zero publishes a node proof,
            # and it must already be durable before the global publisher
            # is permitted to expose a model checkpoint.
            torch.distributed.barrier()
            if _RESIDENT_DISTRIBUTED_SERVICE:
                # Wait on the local service channel for the publisher's
                # durable identity. Slow disk writes must not hold a GPU
                # collective open or time out its process group.
                _PENDING_RESIDENT_LEARNER = (
                    trainer, trainer_config_sha, device, args.torch_threads,
                )
            else:
                torch.distributed.destroy_process_group()
            return
        # Rank zero cannot commit a group-level checkpoint until every
        # remote node has durably recorded its own consensus and input
        # identity. A crash before this barrier leaves NO committed model
        # and the full group can be restarted as a fresh attempt.
        torch.distributed.barrier()
    next_checkpoint = args.output / "checkpoint.pt"
    # No learner state changes after the update boundary. Serialize it while
    # independent frozen artifacts are verified and published. The executor
    # joins even if snapshot preparation fails.
    def publish_checkpoint():
        started = time.perf_counter()
        digest = publish_immutable_optimizer_artifact(
            next_checkpoint,
            lambda stream: torch.save(
                native_checkpoint_state(modules, native_settings.network_settings.deterministic),
                stream,
            ),
            binary=True,
        )
        return digest, time.perf_counter() - started

    with ThreadPoolExecutor(max_workers=1, thread_name_prefix="bees-checkpoint") as checkpoint_pool:
        checkpoint_future = checkpoint_pool.submit(publish_checkpoint)

        # Default to pinned frozen opponents. An explicitly scheduled self-play
        # round can replace ONE chosen opponent with the just-completed learner
        # checkpoint. Both slots then share immutable weights until the next
        # scheduled promotion. The next native rollout uses the same model worker
        # and source physics; no alternate self-play actor is introduced.
        manifest = primary_manifest
        if args.learner_slot is None:
            learner_slots = {
                entry["slot"] for entry in manifest["models"]
                if entry["backend"] == "mlagents" and entry["sha256"] == input_sha
            }
        else:
            learner_slots = {args.learner_slot}
        # A published checkpoint lineage must be transferable to a different
        # machine (and still runnable after old attempt directories are moved).
        # Source opponent paths can point into older rounds or even other Windows
        # volumes; snapshot the verified frozen bytes beside this manifest.
        # Content-addressed hard links avoid both duplicate disk storage and
        # expensive reads on the common same-filesystem path. A cross-volume
        # copy is measured and verified, never silently substituted.
        frozen_artifacts = {}
        verified_frozen_sources = set()
        frozen_snapshot_copies = 0
        frozen_snapshot_copy_bytes = 0
        frozen_snapshot_started = time.perf_counter()
        snapshots = []
        additional_sources = []
        # After a historical interval, restore the actual learner actor
        # contract instead of putting a Torch checkpoint in an ONNX slot.
        refresh_policy = next((
            dict(entry) for entry in manifest["models"] if entry["slot"] in learner_slots
        ), None)
        for entry in manifest["models"]:
            if entry["slot"] == args.refresh_opponent_slot and entry["backend"] != "mlagents":
                slot = entry["slot"]
                entry.clear()
                entry.update(refresh_policy, slot=slot)
            if (entry["slot"] in learner_slots or
                    entry["slot"] == args.refresh_opponent_slot):
                # The checkpoint is being written concurrently. Fill in its
                # digest after publication completes.
                continue
            expected = entry["sha256"]
            if (not isinstance(expected, str) or len(expected) != 64 or
                    any(char not in "0123456789abcdef" for char in expected)):
                raise ValueError("frozen opponent has an invalid checkpoint digest")
            old_artifact = (args.manifest.parent / entry["path"]).resolve(strict=True)
            if not old_artifact.is_file():
                raise ValueError(f"opponent artifact changed: slot {entry['slot']}")
            source_identity = (old_artifact, expected)
            if expected not in frozen_artifacts:
                directory = args.output / "opponents"
                directory.mkdir(exist_ok=True)
                destination = directory / (expected + ".model")
                if destination.exists():
                    raise ValueError("frozen opponent output was already published")
                frozen_artifacts[expected] = destination
                snapshots.append((old_artifact, destination, expected, entry["slot"]))
                verified_frozen_sources.add(source_identity)
            elif source_identity not in verified_frozen_sources:
                # Distinct files claiming the same digest each require verification.
                additional_sources.append((old_artifact, expected, entry["slot"]))
                verified_frozen_sources.add(source_identity)
            entry["path"] = "opponents/" + expected + ".model"

        # Independent snapshots can be copied and hashed concurrently. Bound
        # workers so large models do not multiply the staging memory without limit.
        if snapshots or additional_sources:
            with ThreadPoolExecutor(max_workers=4, thread_name_prefix="bees-frozen-model") as pool:
                pending = [
                    (destination, slot, pool.submit(publish_verified_snapshot, source, destination, digest))
                    for source, destination, digest, slot in snapshots
                ]
                checks = [
                    (digest, slot, pool.submit(file_sha256, source))
                    for source, digest, slot in additional_sources
                ]
                for destination, slot, future in pending:
                    try:
                        copied = future.result()
                    except ValueError as error:
                        raise ValueError(
                            f"frozen opponent bytes changed during publication: {slot}"
                        ) from error
                    if copied:
                        frozen_snapshot_copies += 1
                        frozen_snapshot_copy_bytes += destination.stat().st_size
                for digest, slot, future in checks:
                    if future.result() != digest:
                        raise ValueError(f"opponent artifact changed: slot {slot}")
        frozen_snapshot_wall_seconds = time.perf_counter() - frozen_snapshot_started
        next_sha, checkpoint_wall_seconds = checkpoint_future.result()
    for entry in manifest["models"]:
        if entry["slot"] in learner_slots or entry["slot"] == args.refresh_opponent_slot:
            entry["path"] = next_checkpoint.name
            entry["sha256"] = next_sha
    next_manifest = args.output / "manifest.json"
    def write_manifest(stream):
        json.dump(manifest, stream, indent=2)
        stream.write("\n")
    publish_immutable_optimizer_artifact(next_manifest, write_manifest)
    metrics = {
        "schema_version": 1,
        "source": "bees-native-ma-poca-v1",
        "learner_runtime_sha256": learner_source_sha,
        "numerical_environment": numerical_environment,
        "input_checkpoint_sha256": input_sha,
        "learner_seed": learner_seed,
        "input_manifest_sha256": primary_manifest_sha,
        "learner_slot": args.learner_slot,
        "refreshed_opponent_slot": args.refresh_opponent_slot,
        "refreshed_opponent_from_checkpoint_sha256":
            next_sha if args.refresh_opponent_slot is not None else None,
        "next_checkpoint": str(next_checkpoint.resolve()),
        "next_checkpoint_sha256": next_sha,
        "next_manifest": str(next_manifest.resolve()),
        "next_manifest_sha256": file_sha256(next_manifest),
        "resident_learner_reused": bool(reuse_resident),
        "optimizer_checkpoint_wall_seconds": checkpoint_wall_seconds,
        "frozen_opponent_snapshots": len(frozen_artifacts),
        "frozen_opponent_snapshot_fallback_copies": frozen_snapshot_copies,
        "frozen_opponent_snapshot_copy_bytes": frozen_snapshot_copy_bytes,
        "frozen_opponent_snapshot_wall_seconds": frozen_snapshot_wall_seconds,
        "optimizer_device": str(device),
        "optimizer_gpu_workers": learner_workers if device.type == "cuda" else 0,
        "optimizer_gpu_nodes": args.learner_nodes if device.type == "cuda" else 0,
        **({"optimizer_group_id": args.learner_group_id}
           if args.learner_group_id is not None else {}),
        "optimizer_gpu_local_workers": args.learner_gpus if device.type == "cuda" else 0,
        **({"optimizer_global_input_sha256": global_input_sha}
           if global_input_sha is not None else {}),
        **({"optimizer_synchronized_minibatches": gpu_worker_metrics[0]["gradient_syncs"],
            "optimizer_masked_loss_normalizations": gpu_worker_metrics[0]["masked_loss_syncs"],
            "optimizer_gpu_model_consensus_sha256": next_model_consensus_sha,
            "optimizer_masked_loss_submission_wall_seconds_sum": sum(
                worker["masked_loss_submission_wall_seconds"]
                for worker in gpu_worker_metrics
            ),
            "optimizer_gpu_per_device": gpu_worker_metrics,
            "optimizer_gradient_backend": gpu_worker_metrics[0]["gradient_backend"],
            "optimizer_gradient_submission_wall_seconds_sum": sum(
                worker["gradient_submission_wall_seconds"]
                for worker in gpu_worker_metrics
            ),
            "optimizer_gpu_update_wall_seconds_max": max(
                worker["update_wall_seconds"] for worker in gpu_worker_metrics
            )}
           if gpu_worker_metrics is not None else {}),
        "optimizer_torch_intraop_threads": torch.get_num_threads(),
        "optimizer_torch_interop_threads": torch.get_num_interop_threads(),
        "optimizer_fused_adam_active": int(fused_adam_active),
        "optimizer_fused_adam_rank_count": (
            sum(row["fused_adam_active"] for row in gpu_worker_metrics)
            if gpu_worker_metrics is not None else int(fused_adam_active)),
        "optimizer_cuda_graph_requested": int(cuda_graph_requested),
        "optimizer_execution_settings": learner_execution_settings,
        "optimizer_measured_minibatch_execution": optimizer_minibatch_execution,
        **({"optimizer_graph_execution": graph_execution} if graph_execution is not None else {}),
        **cuda_metrics,
        "optimizer_update_resource_measurements": resource_metrics,
        "optimizer_input_steps": steps,
        "optimizer_buffer_size": trainer.hyperparameters.buffer_size,
        "optimizer_buffer_capacity_steps": trainer.update_buffer_capacity,
        "optimizer_buffer_used_steps": steps,
        "native_mission_learner_decisions": mission_learner_decisions,
        "native_mission_learner_decision_rows_validated":
            capture_stats.get("native_mission_learner_decision_rows_validated", 0),
        "native_mission_learner_decisions_by_kind": {
            kind: verified_kinds.get(kind, 0)
            for kind in ("survival", "demolition", "escort", "extraction",
                         "target_ship")
        },
        "trajectory_processing_wall_seconds": processing_wall_seconds,
        "trajectory_processing_cpu_seconds": processing_cpu_seconds,
        "capture_read_and_validation_wall_seconds": capture_read_wall_seconds,
        "capture_read_and_validation_cpu_seconds": capture_read_cpu_seconds,
        "trajectory_assembly_and_ingest_wall_seconds": trajectory_ingest_wall_seconds,
        "trajectory_ingest_cpu_seconds": trajectory_ingest_cpu_seconds,
        "trajectory_value_batch_count": trajectory_batch_count,
        "trajectory_value_batch_trajectories": trajectory_batch_trajectories,
        "trajectory_value_batch_experiences": trajectory_batch_experiences,
        "trajectory_value_batch_max_experiences": trajectory_batch_max_experiences,
        "trajectory_materialization_wall_seconds": trajectory_materialization_wall_seconds,
        "trajectory_materialization_cpu_seconds": trajectory_materialization_cpu_seconds,
        "trajectory_materialization_wait_seconds": trajectory_materialization_wait_seconds,
        "trajectory_learner_evaluation_wall_seconds": trajectory_learner_evaluation_wall_seconds,
        "trajectory_value_batch_wall_seconds": trajectory_batch_wall_seconds,
        "trajectory_value_batch_cpu_seconds": trajectory_batch_cpu_seconds,
        "trajectory_value_batch_experiences_per_second": (
            trajectory_batch_experiences / trajectory_batch_wall_seconds
            if trajectory_batch_wall_seconds else None
        ),
        "optimizer_update_wall_seconds": update_wall_seconds,
        "optimizer_update_cpu_seconds": update_cpu_seconds,
        "optimizer_steps_per_update_second": steps / update_wall_seconds if update_wall_seconds else None,
        "total_wall_seconds": time.perf_counter() - started_at,
        "total_cpu_seconds": time.process_time() - process_cpu_started_at,
        "terminal_steps": terminal_steps,
        "episodes": len(episode_keys),
        "learner_controller_episode_returns": controller_return_count,
        "learner_controller_environment_return_mean": controller_return_mean,
        "learner_controller_environment_return_min": controller_return_min,
        "learner_controller_environment_return_max": controller_return_max,
        "learner_group_cumulative_reward_count": group_returns.count,
        "learner_group_cumulative_reward_mean": group_returns.mean,
        "learner_group_cumulative_reward_min": group_returns.minimum,
        "learner_group_cumulative_reward_max": group_returns.maximum,
        "opponent_steps": opponent_steps,
        "capture_policy_decisions_by_slot": capture_stats.get("policy_decisions_by_slot", {}),
        "capture_peak_inflight_decisions": capture_stats.get("peak_inflight_decisions", 0),
        "capture_peak_inflight_episodes": capture_stats.get("peak_inflight_episodes", 0),
        "empty_policy_terminal_boundaries":
            capture_stats.get("empty_policy_terminal_boundaries", 0),
        "capture_compact_opponent_decisions": capture_stats.get("compact_opponent_decisions", 0),
        "capture_ungrouped_policy_decisions": capture_stats.get("ungrouped_policy_decision_rows", 0),
        "capture_compact_opponent_boundaries": capture_stats.get("compact_opponent_boundaries", 0),
        "episodes_without_policy_decisions":
            capture_stats.get("episodes_without_policy_decisions", 0),
        "episodes_without_learner_decisions":
            capture_stats.get("episodes_without_learner_decisions", 0),
        "dynamic_policy_episodes": capture_stats.get("dynamic_policy_episodes", 0),
        "dynamic_policy_admissions": capture_stats.get("dynamic_policy_admissions", 0),
        "recycled_policy_bindings": capture_stats.get("recycled_policy_bindings", 0),
        "rebound_frame_dictionaries_scanned":
            capture_stats.get("rebound_frame_dictionaries_scanned", 0),
        "rebound_frame_dictionaries_rebuilt":
            capture_stats.get("rebound_frame_dictionaries_rebuilt", 0),
        "rebound_frame_membership_lookups":
            capture_stats.get("rebound_frame_membership_lookups", 0),
        "rebound_policy_rows_examined":
            capture_stats.get("rebound_policy_rows_examined", 0),
        "dynamic_policy_admissions_without_decisions":
            capture_stats.get("dynamic_policy_admissions_without_decisions", 0),
        "dynamic_policy_decision_phases_max":
            capture_stats.get("dynamic_policy_decision_phases_max", 0),
        "dynamic_policy_decision_rows": capture_stats.get("dynamic_policy_decision_rows", 0),
        "dynamic_policy_learner_decision_rows":
            capture_stats.get("dynamic_policy_learner_decision_rows", 0),
        "dynamic_policy_peak_live_agents":
            capture_stats.get("dynamic_policy_peak_live_agents", 0),
        "dynamic_observation_history_refs_pruned":
            capture_stats.get("dynamic_observation_history_refs_pruned", 0),
        "dynamic_group_action_cache_reuses":
            capture_stats.get("dynamic_group_action_cache_reuses", 0),
        "dynamic_next_group_cache_builds":
            capture_stats.get("dynamic_next_group_cache_builds", 0),
        "dynamic_next_group_cache_hits":
            capture_stats.get("dynamic_next_group_cache_hits", 0),
        "dynamic_next_group_members_scanned":
            capture_stats.get("dynamic_next_group_members_scanned", 0),
        "dynamic_next_group_observation_cache_builds":
            capture_stats.get("dynamic_next_group_observation_cache_builds", 0),
        "dynamic_next_group_observation_members_scanned":
            capture_stats.get("dynamic_next_group_observation_members_scanned", 0),
        "dynamic_next_group_observation_cache_hits":
            capture_stats.get("dynamic_next_group_observation_cache_hits", 0),
        "dynamic_interval_reward_cache_builds":
            capture_stats.get("dynamic_interval_reward_cache_builds", 0),
        "dynamic_interval_reward_cache_hits":
            capture_stats.get("dynamic_interval_reward_cache_hits", 0),
        "reward_journal_events": capture_stats.get("reward_journal_events", 0),
        "reward_journal_payload_bytes": capture_stats.get("reward_journal_payload_bytes", 0),
        "training_outcomes": {
            **capture_stats.get("training_outcomes", {}),
            "mean_episode_seconds": (
                capture_stats["training_outcomes"]["total_episode_seconds"] /
                capture_stats["training_outcomes"]["episodes"]
            ) if capture_stats.get("training_outcomes") else None,
            "head_to_head_win_rate": (
                capture_stats["training_outcomes"]["learner_wins"] /
                capture_stats["training_outcomes"]["head_to_head_episodes"]
            ) if (capture_stats.get("training_outcomes", {}).get("head_to_head_episodes", 0)) else None,
        },
    }
    def write_metrics(stream):
        json.dump(metrics, stream, indent=2)
        stream.write("\n")
    # Metrics are the last commit record. Readers never infer complete
    # distributed optimizer work from a checkpoint file alone.
    publish_immutable_optimizer_artifact(
        args.output / "metrics.json", write_metrics,
    )
    if learner_workers == 1 or _RESIDENT_DISTRIBUTED_SERVICE:
        _retain_native_learner(trainer, next_sha, trainer_config_sha, device, args.torch_threads)
    if learner_workers > 1 and not _RESIDENT_DISTRIBUTED_SERVICE:
        torch.distributed.destroy_process_group()
    print(json.dumps(metrics))


if __name__ == "__main__":
    main()
