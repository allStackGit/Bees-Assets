"""Local owner for one offline Bees MA-POCA training round."""

from collections import defaultdict, deque
from dataclasses import dataclass


@dataclass(frozen=True)
class NativePocaHyperparameters:
    """Only the POCA update values consumed by the native round owner."""

    batch_size: int
    buffer_size: int
    lambd: float
    num_epoch: int


class _RoundStatistics:
    """The round receipt owns durable metrics; per-trajectory stats are transient."""

    __slots__ = ()

    def add_stat(self, *_args, **_kwargs):
        return None


class NativePocaRound:
    """Own the batch, policy, and optimizer state used by a native training round."""

    def __init__(
        self, behavior_name, *, max_steps, hyperparameters,
        sequence_length, checkpoint_interval, seed, update_policy,
        optimizer_factory, policy_factory,
    ):
        from bees_native_poca_buffer import NativePocaBuffer

        self.brain_name = behavior_name
        self.max_steps = max_steps
        self.hyperparameters = hyperparameters
        self.sequence_length = sequence_length
        self.checkpoint_interval = checkpoint_interval
        self.seed = seed
        self.is_training = True
        self.policy = None
        self.optimizer = None
        self.update_buffer = NativePocaBuffer()
        self.collected_rewards = {"environment": defaultdict(float)}
        self.collected_group_rewards = defaultdict(float)
        self.cumulative_returns_since_policy_update = []
        self.reward_buffer = deque(maxlen=100)
        self.policies = {}
        self._step = 0
        self._update_policy_impl = update_policy
        self._optimizer_factory = optimizer_factory
        self._policy_factory = policy_factory
        self._stats_reporter = _RoundStatistics()
        self.stats_reporter = self._stats_reporter

    def create_policy(self, _parsed_behavior_id, behavior_spec):
        return self._policy_factory(
            self.seed,
            behavior_spec,
        )

    def add_policy(self, parsed_behavior_id, policy):
        self.policy = policy
        self.policies[parsed_behavior_id.behavior_id] = policy
        self.optimizer = self._optimizer_factory(policy)
        for name in self.optimizer.reward_signals:
            self.collected_rewards[name] = defaultdict(float)
        self._step = policy.get_current_step()

    @property
    def should_still_train(self):
        return self.is_training and self._step <= self.max_steps

    def record_trajectory(self, trajectory):
        steps = trajectory.step_count
        self._step += steps
        if self.policy is not None:
            self.policy.increment_step(steps)

    def _process_trajectory(self, trajectory):
        self.record_trajectory(trajectory)

    def _append_to_update_buffer(self, trajectory_buffer):
        if not self.should_still_train:
            return
        if self.sequence_length is None:
            fields = trajectory_buffer.keys()
            if not trajectory_buffer.check_length(fields):
                raise ValueError("native POCA trajectory fields have unequal lengths")
            self.update_buffer.append_buffer(trajectory_buffer, fields)
            return
        trajectory_buffer.resequence_and_append(
            self.update_buffer, training_length=self.sequence_length,
        )

    def _clear_update_buffer(self):
        self.update_buffer.reset_agent()

    def _update_end_episode_stats(self, agent_id, optimizer):
        for name, rewards in self.collected_rewards.items():
            value = rewards.get(agent_id, 0.0)
            if name == "environment":
                self.cumulative_returns_since_policy_update.append(value)
                self.reward_buffer.appendleft(value)
            rewards[agent_id] = 0.0

    def update(self):
        """Apply one learner update through the installed native POCA kernel."""
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        return self._update_policy_impl(self)
