"""Native experience records for the offline Bees MA-POCA learner."""

from contextlib import contextmanager
from collections.abc import Sequence
from struct import Struct
from typing import Any, NamedTuple

_DEFAULT_ACTION_MASKS = {}
_DEFAULT_ZERO_ACTIONS = {}
_EPISODE_IDENTITY = Struct(">QQ")


class _MappedSequence:
    """Indexed projection over trajectory rows without a temporary column list."""

    __slots__ = ("_source", "_project", "_start", "_stop", "_tail")

    def __init__(self, source, project, *, start=0, stop=None, tail=()):
        self._source = source
        self._project = project
        self._start = start
        self._stop = len(source) if stop is None else stop
        self._tail = tail

    def __len__(self):
        return self._stop - self._start + len(self._tail)

    def __getitem__(self, index):
        if isinstance(index, slice):
            return [self[position] for position in range(*index.indices(len(self)))]
        if index < 0:
            index += len(self)
        if not 0 <= index < len(self):
            raise IndexError("native trajectory column index out of range")
        source_count = self._stop - self._start
        if index < source_count:
            return self._project(self._source[self._start + index])
        return self._tail[index - source_count]

    def __iter__(self):
        for index in range(self._start, self._stop):
            yield self._project(self._source[index])
        yield from self._tail


class NativeEpisodeIdentityIndex:
    """Detect duplicate rollout identities with bounded resident storage."""

    def __init__(self, memory_limit=262144):
        if type(memory_limit) is not int or memory_limit < 1:
            raise ValueError("episode identity memory limit must be positive")
        self._limit = memory_limit
        self._keys = set()
        self._count = 0
        self._directory = None
        self._connection = None

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        try:
            if self._connection is not None:
                self._connection.close()
                self._connection = None
        finally:
            if self._directory is not None:
                self._directory.cleanup()
                self._directory = None

    @staticmethod
    def _encode(key):
        # Both source IDs are uint64. A fixed-width BLOB preserves their
        # full range without decimal formatting or SQLite signed-int limits.
        return _EPISODE_IDENTITY.pack(*key)

    def _spill(self):
        import sqlite3
        import tempfile
        from pathlib import Path

        self._directory = tempfile.TemporaryDirectory(prefix="bees-episode-index-")
        self._connection = sqlite3.connect(Path(self._directory.name) / "identities.db")
        db = self._connection
        # This index is disposable and is never used to recover a round.
        db.execute("PRAGMA journal_mode=OFF")
        db.execute("PRAGMA synchronous=OFF")
        db.execute("PRAGMA cache_size=-8192")
        db.execute("PRAGMA mmap_size=0")
        db.execute("CREATE TABLE identities (key BLOB PRIMARY KEY) WITHOUT ROWID")
        db.executemany(
            "INSERT INTO identities VALUES (?)",
            ((self._encode(key),) for key in self._keys),
        )
        db.commit()
        self._keys.clear()

    def add(self, key):
        """Return whether this identity was newly inserted."""
        if self._connection is None:
            if key in self._keys:
                return False
            if len(self._keys) < self._limit:
                self._keys.add(key)
                self._count += 1
                return True
            self._spill()
        cursor = self._connection.execute(
            "INSERT OR IGNORE INTO identities VALUES (?)", (self._encode(key),),
        )
        if cursor.rowcount == 0:
            return False
        self._count += 1
        if self._count % 8192 == 0:
            self._connection.commit()
        return True

    def add_many(self, keys):
        """Insert a bounded handoff of identities, rejecting duplicates."""
        keys = iter(keys)
        while self._connection is None:
            try:
                key = next(keys)
            except StopIteration:
                return True
            if not self.add(key):
                return False
        db = self._connection
        before = db.total_changes
        count = 0

        def encoded():
            nonlocal count
            for key in keys:
                count += 1
                yield (self._encode(key),)

        db.executemany("INSERT OR IGNORE INTO identities VALUES (?)", encoded())
        inserted = db.total_changes - before
        previous = self._count
        self._count += inserted
        if previous // 8192 != self._count // 8192:
            db.commit()
        return inserted == count

    def __len__(self):
        return self._count


@contextmanager
def prefetched_native_rollouts(source, timing):
    """Read one item ahead while keeping source ownership on the reader thread."""
    from queue import SimpleQueue
    from threading import Event, Semaphore, Thread
    import time

    messages = SimpleQueue()
    available = Semaphore(1)
    stopped = Event()

    def read():
        iterator = None
        error = None
        try:
            iterator = iter(source)
            while not stopped.is_set():
                if not available.acquire(timeout=0.1):
                    continue
                if stopped.is_set():
                    break
                started = time.perf_counter()
                cpu_started = time.thread_time()
                try:
                    rollout = next(iterator)
                except StopIteration:
                    break
                finally:
                    timing["wall"] += time.perf_counter() - started
                    timing["cpu"] += time.thread_time() - cpu_started
                messages.put((True, rollout))
                del rollout
        except BaseException as exc:
            error = exc
        finally:
            try:
                close = getattr(iterator, "close", None)
                if close is not None:
                    close()
            except BaseException as exc:
                if error is None:
                    error = exc
            messages.put((False, error))

    def consume():
        while True:
            has_rollout, value = messages.get()
            if not has_rollout:
                if value is not None:
                    raise value
                return
            available.release()
            yield value

    worker = Thread(target=read, name="bees-rollout-reader")
    worker.start()
    try:
        yield consume()
    finally:
        stopped.set()
        available.release()
        worker.join()


def chunked_native_trajectory_events(events, *, max_events=32, max_experiences=256):
    """Group reader handoffs without retaining an unbounded number of rows."""
    if max_events < 1 or max_experiences < 1:
        raise ValueError("native trajectory handoff bounds must be positive")
    iterator = iter(events)
    chunk = []
    experiences = 0
    try:
        for event in iterator:
            count = 0 if event[1] is None else event[1].step_count
            if chunk and experiences + count > max_experiences:
                yield chunk
                chunk, experiences = [], 0
            chunk.append(event)
            experiences += count
            if len(chunk) >= max_events or experiences >= max_experiences:
                yield chunk
                chunk, experiences = [], 0
        if chunk:
            yield chunk
    finally:
        close = getattr(iterator, "close", None)
        if close is not None:
            close()


def _default_action_mask(shape):
    import numpy as np

    key = tuple(int(dimension) for dimension in shape)
    mask = _DEFAULT_ACTION_MASKS.get(key)
    if mask is None:
        mask = np.ones(key, dtype=np.float32)
        mask.setflags(write=False)
        _DEFAULT_ACTION_MASKS[key] = mask
    return mask


def _default_zero_action(shape, dtype):
    import numpy as np

    key = (tuple(int(dimension) for dimension in shape), np.dtype(dtype).str)
    action = _DEFAULT_ZERO_ACTIONS.get(key)
    if action is None:
        action = np.zeros(key[0], dtype=np.dtype(dtype))
        action.setflags(write=False)
        _DEFAULT_ZERO_ACTIONS[key] = action
    return action


class NativeAgentStatus(NamedTuple):
    obs: Any
    reward: float
    action: Any
    done: bool


class NativePolicyAction(NamedTuple):
    """Captured policy action used to build native centralized-critic rows."""

    continuous: Any
    discrete: Any


class NativeActionLogProbs(NamedTuple):
    """Captured action likelihoods retained for the native PPO update."""

    continuous: Any
    discrete: Any


class NativeAgentExperience(NamedTuple):
    obs: Any
    reward: float
    done: bool
    action: Any
    action_probs: Any
    action_mask: Any
    prev_action: Any
    interrupted: bool
    memory: Any
    group_status: Any
    group_reward: float


class NativeGroupStatusRows:
    """Shared immutable status rows with a lazily built agent index."""

    __slots__ = ("_entries", "_indices", "_zero_rewards", "_finite_rewards")

    def __init__(self, entries):
        self._entries = entries
        self._indices = None
        self._zero_rewards = None
        self._finite_rewards = None

    def observation_at(self, index):
        return self._entries[index][1].obs

    def __len__(self):
        return len(self._entries)

    def __iter__(self):
        return iter(self._entries)

    def __getitem__(self, index):
        return self._entries[index]

    def index_of(self, agent):
        if self._indices is None:
            self._indices = {
                agent_id: index for index, (agent_id, _) in enumerate(self._entries)
            }
        return self._indices[agent]

    def rewards_are_zero(self):
        if self._zero_rewards is None:
            self._zero_rewards = all(
                type(status.reward) in (int, float) and status.reward == 0
                for _, status in self._entries
            )
        return self._zero_rewards

    def rewards_are_finite_scalars(self):
        """Validate shared rewards once; excluded invalid rows need a fallback."""
        if self._finite_rewards is None:
            import numpy as np

            try:
                rewards = np.asarray(
                    [status.reward for _, status in self._entries], dtype=np.float32,
                )
                self._finite_rewards = (
                    rewards.shape == (len(self._entries),) and bool(np.isfinite(rewards).all())
                )
            except (TypeError, ValueError, OverflowError):
                self._finite_rewards = False
        return self._finite_rewards


class NativeGroupStatusView:
    """Read shared teammate statuses while omitting one agent by identity."""

    __slots__ = ("_entries", "_excluded_agent_id", "_excluded_index", "_length")

    def __init__(self, entries, excluded_agent_id):
        self._entries = entries
        self._excluded_agent_id = excluded_agent_id
        self._excluded_index = None
        # Both trajectory builders include the current live agent in the
        # cached team rows, so its filtered view is exactly one shorter.
        self._length = len(entries) - 1

    def __len__(self):
        return self._length

    def __iter__(self):
        return (status for agent_id, status in self._entries
                if agent_id != self._excluded_agent_id)

    def rewards_are_zero(self):
        return (isinstance(self._entries, NativeGroupStatusRows) and
                self._entries.rewards_are_zero())

    def rewards_are_finite_scalars(self):
        return (isinstance(self._entries, NativeGroupStatusRows) and
                self._entries.rewards_are_finite_scalars())

    def shared_observation_rows(self):
        if not isinstance(self._entries, NativeGroupStatusRows):
            return None
        return self._entries, self._entries.index_of(self._excluded_agent_id)

    def __getitem__(self, index):
        from operator import index as integer_index

        index = integer_index(index)
        if index < 0:
            index += self._length
        if not 0 <= index < self._length:
            raise IndexError("native group status index out of range")
        if self._excluded_index is None:
            if isinstance(self._entries, NativeGroupStatusRows):
                self._excluded_index = self._entries.index_of(self._excluded_agent_id)
            else:
                self._excluded_index = next(
                    i for i, (agent, _) in enumerate(self._entries)
                    if agent == self._excluded_agent_id
                )
        if index >= self._excluded_index:
            index += 1
        return self._entries[index][1]


class NativeGroupStatusColumn(Sequence):
    """A read-only projection of shared teammate statuses for POCA fields."""

    __slots__ = ("_statuses", "_column")

    def __init__(self, statuses, column):
        self._statuses = statuses
        self._column = column

    def __len__(self):
        return len(self._statuses)

    def _value(self, status):
        if self._column == "continuous": return status.action.continuous
        if self._column == "discrete": return status.action.discrete
        return getattr(status, self._column)

    def __getitem__(self, index):
        if isinstance(index, slice):
            return [self[i] for i in range(*index.indices(len(self)))]
        return self._value(self._statuses[index])

    def __iter__(self):
        return (self._value(status) for status in self._statuses)

    def is_zero_reward(self):
        return self._column == "reward" and self._statuses.rewards_are_zero()

    def has_finite_scalar_rewards(self):
        return (self._column == "reward" and
                self._statuses.rewards_are_finite_scalars())

    def shared_observation_rows(self):
        if self._column != "obs":
            return None
        return self._statuses.shared_observation_rows()


class NativeGroupMembers:
    """Shared ordered agent IDs with an index built only when needed."""

    __slots__ = ("_members", "_indices")

    def __init__(self, members):
        self._members = members
        self._indices = None

    def __len__(self):
        return len(self._members)

    def __iter__(self):
        return iter(self._members)

    def index(self, agent):
        if self._indices is None:
            self._indices = {member: i for i, member in enumerate(self._members)}
        return self._indices[agent]


class NativeGroupObservationView:
    """Read cached teammate observations without copying a whole group row."""

    __slots__ = (
        "_members", "_observations", "_excluded_agent_id", "_excluded_index", "_length",
    )

    def __init__(self, members, observations, excluded_agent_id,
                 excluded_agent_present=True):
        self._members = members
        self._observations = observations
        self._excluded_agent_id = excluded_agent_id
        self._length = len(members) - int(excluded_agent_present)
        self._excluded_index = None if excluded_agent_present else -1

    def __len__(self):
        return self._length

    def __iter__(self):
        return (observation for agent_id, observation in
                zip(self._members, self._observations)
                if agent_id != self._excluded_agent_id)

    def __getitem__(self, index):
        from operator import index as integer_index

        index = integer_index(index)
        if index < 0:
            index += self._length
        if not 0 <= index < self._length:
            raise IndexError("native group observation index out of range")
        if self._excluded_index is None:
            self._excluded_index = self._members.index(self._excluded_agent_id)
        if self._excluded_index >= 0 and index >= self._excluded_index:
            index += 1
        return self._observations[index]

    def clear(self):
        """Release this trajectory's view without mutating shared cache rows."""
        self._members = ()
        self._observations = ()
        self._length = 0
        self._excluded_index = -1


class NativePocaTrajectory:
    __slots__ = (
        "steps", "next_obs", "next_group_obs", "agent_id", "behavior_id",
        "_step_count", "_done_reached", "_all_group_dones_reached",
        "_interrupted",
    )

    def __init__(self, steps, next_obs, next_group_obs, agent_id, behavior_id):
        self.steps = steps
        self.next_obs = next_obs
        self.next_group_obs = next_group_obs
        self.agent_id = agent_id
        self.behavior_id = behavior_id
        self._step_count = len(steps)
        self._done_reached = None
        self._all_group_dones_reached = None
        self._interrupted = None

    @property
    def step_count(self) -> int:
        return self._step_count

    def release_step_storage(self) -> None:
        """Drop per-step wrappers after their rows have entered the POCA buffer."""
        if not self.steps:
            return
        if self._done_reached is None:
            last_step = self.steps[-1]
            self._done_reached = last_step.done
            self._all_group_dones_reached = all(
                status.done for status in last_step.group_status
            )
            self._interrupted = last_step.interrupted
        self.steps.clear()

    @property
    def done_reached(self) -> bool:
        if self._done_reached is not None:
            return self._done_reached
        return self.steps[-1].done

    @property
    def all_group_dones_reached(self) -> bool:
        if self._all_group_dones_reached is not None:
            return self._all_group_dones_reached
        return all(status.done for status in self.steps[-1].group_status)

    @property
    def interrupted(self) -> bool:
        if self._interrupted is not None:
            return self._interrupted
        return self.steps[-1].interrupted

    def to_poca_buffer(self, *, include_bootstrap_fields=True):
        """Write the native learner's POCA row contract into its buffer."""
        from bees_native_poca_buffer import (
            NativePocaBuffer,
            NativePocaFieldKey as FieldKey,
            NativePocaObservationPrefix as ObservationPrefix,
        )

        if not self.steps:
            raise ValueError("native POCA trajectory must contain at least one step")
        has_memory = self.steps[0].memory is not None

        # Trajectory length is final at this boundary. Preallocate numeric
        # action/reward fields once and keep the ragged group rows in bounded
        # row-reference storage while the learner consumes this trajectory.
        buffer = NativePocaBuffer(capacity=self.step_count)
        # The native capture ABI has one flattened vector observation. Keep
        # that vector directly on each row instead of wrapping it in a
        # one-element list for the lifetime of every trajectory.
        observation_field = buffer[(ObservationPrefix.OBSERVATION, 0)]
        next_observation_field = (
            buffer[(ObservationPrefix.NEXT_OBSERVATION, 0)]
            if include_bootstrap_fields else None
        )
        group_observation_field = buffer[(ObservationPrefix.GROUP_OBSERVATION, 0)]
        next_group_observation_field = (
            buffer[(ObservationPrefix.NEXT_GROUP_OBSERVATION, 0)]
            if include_bootstrap_fields else None
        )
        group_continuous_field = buffer[FieldKey.GROUP_CONTINUOUS_ACTION]
        group_discrete_field = buffer[FieldKey.GROUP_DISCRETE_ACTION]
        groupmate_rewards_field = buffer[FieldKey.GROUPMATE_REWARDS]
        group_reward_field = buffer[FieldKey.GROUP_REWARD]
        group_next_continuous_field = (
            buffer[FieldKey.GROUP_NEXT_CONT_ACTION] if include_bootstrap_fields else None
        )
        group_next_discrete_field = (
            buffer[FieldKey.GROUP_NEXT_DISC_ACTION] if include_bootstrap_fields else None
        )
        masks_field = buffer[FieldKey.MASKS]
        done_field = buffer[FieldKey.DONE]
        group_dones_field = buffer[FieldKey.GROUP_DONES]
        continuous_action_field = buffer[FieldKey.CONTINUOUS_ACTION]
        discrete_action_field = buffer[FieldKey.DISCRETE_ACTION]
        next_continuous_action_field = (
            buffer[FieldKey.NEXT_CONT_ACTION] if include_bootstrap_fields else None
        )
        next_discrete_action_field = (
            buffer[FieldKey.NEXT_DISC_ACTION] if include_bootstrap_fields else None
        )
        continuous_log_probs_field = buffer[FieldKey.CONTINUOUS_LOG_PROBS]
        discrete_log_probs_field = buffer[FieldKey.DISCRETE_LOG_PROBS]
        action_mask_field = buffer[FieldKey.ACTION_MASK]
        previous_action_field = buffer[FieldKey.PREV_ACTION]
        environment_rewards_field = buffer[FieldKey.ENVIRONMENT_REWARDS]
        memory_field = buffer[FieldKey.MEMORY] if has_memory else None
        # Focal actions and scalar values have fixed shapes. Populate these
        # columns in bulk so the bounded fields allocate and convert once per
        # trajectory instead of rechecking the dtype for every decision.
        if any((step.memory is not None) != has_memory for step in self.steps):
            raise ValueError("native POCA trajectory steps must agree on memory state")
        continuous_action_field.extend([step.action.continuous for step in self.steps])
        discrete_action_field.extend([step.action.discrete for step in self.steps])
        continuous_log_probs_field.extend([step.action_probs.continuous for step in self.steps])
        discrete_log_probs_field.extend([step.action_probs.discrete for step in self.steps])
        previous_action_field.extend([step.prev_action for step in self.steps])
        environment_rewards_field.extend([step.reward for step in self.steps])
        group_reward_field.extend([step.group_reward for step in self.steps])
        done_field.extend([step.done for step in self.steps])
        # Keep large immutable capture observations as row references until
        # the update buffer stages them. Batch insertion avoids repeating
        # field type and capacity checks for every decision.
        observation_field.extend(_MappedSequence(self.steps, lambda step: step.obs))
        if next_observation_field is not None:
            next_observation_field.extend(_MappedSequence(
                self.steps, lambda step: step.obs, start=1, tail=(self.next_obs,),
            ))
        masks_field.fill_scalar(True, self.step_count)
        if has_memory:
            memory_field.extend([step.memory for step in self.steps])
        if include_bootstrap_fields:
            last_action = self.steps[-1].action
            next_continuous_action_field.extend([
                *(step.action.continuous for step in self.steps[1:]),
                _default_zero_action(last_action.continuous.shape, last_action.continuous.dtype),
            ])
            next_discrete_action_field.extend([
                *(step.action.discrete for step in self.steps[1:]),
                _default_zero_action(last_action.discrete.shape, last_action.discrete.dtype),
            ])
        next_continuous = None
        next_discrete = None
        next_group_observations = None
        for step_index, experience in enumerate(self.steps):
            is_last_step = step_index == len(self.steps) - 1
            if not include_bootstrap_fields and isinstance(experience.group_status, NativeGroupStatusView):
                # The native collector shares immutable team rows between
                # focal agents. Keep projections of those rows until the
                # critic and reward code consume them.
                statuses = experience.group_status
                next_continuous = next_discrete = next_group_observations = None
                group_continuous_field.append(NativeGroupStatusColumn(statuses, "continuous"))
                group_discrete_field.append(NativeGroupStatusColumn(statuses, "discrete"))
                group_observation_field.append(NativeGroupStatusColumn(statuses, "obs"))
                groupmate_rewards_field.append(NativeGroupStatusColumn(statuses, "reward"))
                group_dones_field.append(NativeGroupStatusColumn(statuses, "done"))
                if is_last_step:
                    self._done_reached = experience.done
                    self._all_group_dones_reached = all(status.done for status in statuses)
                    self._interrupted = experience.interrupted
                if experience.action_mask is not None:
                    action_mask_field.append(experience.action_mask, padding_value=1)
                else:
                    action_mask_field.append(
                        _default_action_mask(experience.action.discrete.shape), padding_value=1,
                    )
                continue
            # The previous row already materialized these same next-step
            # actions and observations. Reuse those completed lists for this
            # row instead of allocating and filling them twice.
            teammate_continuous = next_continuous
            teammate_discrete = next_discrete
            if teammate_continuous is None:
                teammate_continuous = []
                teammate_discrete = []
            teammate_rewards = []
            group_dones = []
            group_observations = next_group_observations
            if group_observations is None:
                group_observations = []
            for status in experience.group_status:
                teammate_rewards.append(status.reward)
                if step_index == 0:
                    teammate_continuous.append(status.action.continuous)
                    teammate_discrete.append(status.action.discrete)
                    group_observations.append(status.obs)
                group_dones.append(status.done)
            group_continuous_field.append(teammate_continuous)
            group_discrete_field.append(teammate_discrete)
            groupmate_rewards_field.append(teammate_rewards)

            next_continuous = []
            next_discrete = []
            next_group_observations = []
            next_statuses = (
                self.steps[step_index + 1].group_status
                if not is_last_step else experience.group_status
            )
            if is_last_step:
                next_continuous = teammate_continuous
                next_discrete = teammate_discrete
            else:
                for status in next_statuses:
                    next_continuous.append(status.action.continuous)
                    next_discrete.append(status.action.discrete)
                    next_group_observations.append(status.obs)
            if is_last_step and next_group_observation_field is not None:
                for teammate in self.next_group_obs:
                    next_group_observations.append(teammate)
            if group_next_continuous_field is not None:
                group_next_continuous_field.append(next_continuous)
                group_next_discrete_field.append(next_discrete)

            group_observation_field.append(group_observations)
            if next_group_observation_field is not None:
                next_group_observation_field.append(next_group_observations)

            group_dones_field.append(group_dones)
            if is_last_step:
                self._done_reached = experience.done
                self._all_group_dones_reached = all(group_dones)
                self._interrupted = experience.interrupted
            if experience.action_mask is not None:
                # The capture reader caches the flattened immutable int64
                # mask by its source action state. The POCA field retains the
                # array, so each decision row can share that cached storage.
                action_mask_field.append(experience.action_mask, padding_value=1)
            else:
                action_shape = experience.action.discrete.shape
                action_mask_field.append(
                    _default_action_mask(action_shape), padding_value=1
                )
        return buffer


def prepare_native_poca_trajectory_batch(trajectories):
    """Materialize CPU fields without accessing or modifying learner state."""
    import time
    from bees_learner_stall_diagnostics import learner_stage

    prepare_started = time.perf_counter()
    prepare_cpu_started = time.thread_time()
    with learner_stage("trajectory.to_poca_buffer"):
        buffers = []
        for trajectory in trajectories:
            # Bootstrap evaluation reads trajectory.next_obs and
            # trajectory.next_group_obs directly. The feed-forward update
            # never consumes per-step next fields.
            buffers.append(trajectory.to_poca_buffer(include_bootstrap_fields=False))
            # The buffer owns the required rows now. Release each trajectory's
            # step wrappers before materializing the next one.
            trajectory.release_step_storage()
    return (
        buffers,
        time.perf_counter() - prepare_started,
        time.thread_time() - prepare_cpu_started,
    )


def process_prepared_native_poca_trajectory_batch(
    trainer, trajectories, buffers, materialize_seconds,
):
    """Apply prepared trajectories in order on the learner thread."""
    from bees_poca_trajectory_batch import _process_prepared_poca_trajectory_batch

    _process_prepared_poca_trajectory_batch(trainer, trajectories, buffers)
    # The prepared helper reports model-side preparation separately. Preserve visibility
    # into raw trajectory materialization without putting it back on the critical GPU path.
    if materialize_seconds >= 0.05:
        print(
            "[Bees PPO pipeline] trajectory materialization "
            f"trajectories={len(trajectories)} seconds={materialize_seconds:.6f}",
            flush=True,
        )
