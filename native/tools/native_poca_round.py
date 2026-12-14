"""Local owner for one offline Bees MA-POCA training round."""

from collections import defaultdict, deque
from dataclasses import dataclass


@dataclass(frozen=True)
class NativePocaHyperparameters:
    """POCA update values owned by the native learner boundary."""

    batch_size: int
    buffer_size: int
    learning_rate: float
    learning_rate_schedule: object
    beta: float
    beta_schedule: object
    epsilon: float
    epsilon_schedule: object
    lambd: float
    num_epoch: int


@dataclass(frozen=True, slots=True)
class NativePocaOptimizerConfig:
    """Minimal settings consumed by the POCA optimizer implementation."""

    max_steps: int
    hyperparameters: NativePocaHyperparameters
    reward_signals: object
    network_settings: object
    behavioral_cloning: None = None


@dataclass(frozen=True, slots=True)
class NativePocaSettings:
    """Validated values the native capture learner needs from its YAML config."""

    max_steps: int
    time_horizon: int
    hyperparameters: NativePocaHyperparameters
    reward_signals: object
    network_settings: object

    @classmethod
    def from_trainer_settings(cls, settings):
        """Copy the supported POCA values across the legacy config boundary."""
        hyperparameters = settings.hyperparameters
        return cls(
            max_steps=settings.max_steps,
            time_horizon=settings.time_horizon,
            hyperparameters=NativePocaHyperparameters(
                batch_size=hyperparameters.batch_size,
                buffer_size=hyperparameters.buffer_size,
                learning_rate=hyperparameters.learning_rate,
                learning_rate_schedule=hyperparameters.learning_rate_schedule,
                beta=hyperparameters.beta,
                beta_schedule=hyperparameters.beta_schedule,
                epsilon=hyperparameters.epsilon,
                epsilon_schedule=hyperparameters.epsilon_schedule,
                lambd=hyperparameters.lambd,
                num_epoch=hyperparameters.num_epoch,
            ),
            reward_signals=settings.reward_signals,
            network_settings=settings.network_settings,
        )

    @property
    def optimizer_config(self):
        return NativePocaOptimizerConfig(
            max_steps=self.max_steps,
            hyperparameters=self.hyperparameters,
            reward_signals=self.reward_signals,
            network_settings=self.network_settings,
        )


class NativePocaRound:
    """Own the batch, policy, and optimizer state used by a native training round."""

    def __init__(
        self, *, max_steps, hyperparameters,
        sequence_length, trajectory_chunk_size, seed, update_policy,
        optimizer_factory, policy_factory,
    ):
        from bees_native_poca_buffer import NativePocaBuffer

        self.max_steps = max_steps
        self.hyperparameters = hyperparameters
        self.sequence_length = sequence_length
        self.trajectory_chunk_size = trajectory_chunk_size
        self.seed = seed
        self.is_training = True
        self.policy = None
        self.optimizer = None
        self.update_buffer = NativePocaBuffer(capacity=self.update_buffer_capacity)
        self.collected_rewards = {"environment": defaultdict(float)}
        self.collected_group_rewards = defaultdict(float)
        self.cumulative_returns_since_policy_update = []
        self.reward_buffer = deque(maxlen=100)
        self._step = 0
        self._update_policy_impl = update_policy
        self._optimizer_factory = optimizer_factory
        self._policy_factory = policy_factory

    def create_policy(self, behavior_spec):
        return self._policy_factory(
            self.seed,
            behavior_spec,
        )

    def add_policy(self, policy):
        self.policy = policy
        self.optimizer = self._optimizer_factory(policy)
        for name in self.optimizer.reward_signals:
            self.collected_rewards[name] = defaultdict(float)
        self._step = policy.get_current_step()

    def load_checkpoint(self, behavior_spec, checkpoint):
        """Initialize this round's resident policy and optimizer from weights."""
        policy = self.create_policy(behavior_spec)
        for name, module in policy.get_modules().items():
            module.load_state_dict(checkpoint[name])
        self.add_policy(policy)
        optimizer_modules = self.optimizer.get_modules()
        if any(name in checkpoint for name in optimizer_modules):
            for name, module in optimizer_modules.items():
                module.load_state_dict(checkpoint[name])
        return optimizer_modules

    def load_next_checkpoint(self, checkpoint):
        """Restore a successor round into the existing policy and optimizer.

        Native round checkpoints contain every module returned by
        ``checkpoint_modules``. Require that full set before mutating the
        resident learner so a partial checkpoint cannot start a new round.
        """
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        if any(len(field) for field in self.update_buffer.values()):
            raise RuntimeError(
                "cannot load a successor checkpoint with unconsumed experiences"
            )
        modules = self.checkpoint_modules()
        missing = modules.keys() - checkpoint.keys()
        if missing:
            raise ValueError(
                "successor checkpoint is missing learner modules: "
                + ", ".join(sorted(missing))
            )
        for name, module in modules.items():
            module.load_state_dict(checkpoint[name])
        self.begin_next_round()

    def checkpoint_modules(self):
        """Return the policy and optimizer modules at one update boundary."""
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        return {**self.policy.get_modules(), **self.optimizer.get_modules()}

    def begin_next_round(self):
        """Reset collection state while retaining the resident learner and storage."""
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        if any(len(field) for field in self.update_buffer.values()):
            raise RuntimeError(
                "cannot begin a native POCA round with unconsumed experiences"
            )
        self.update_buffer.reset_agent()
        self.collected_rewards = {
            name: defaultdict(float) for name in self.collected_rewards
        }
        self.collected_group_rewards.clear()
        self.cumulative_returns_since_policy_update.clear()
        self.reward_buffer.clear()
        self._step = self.policy.get_current_step()
        self.is_training = True

    @property
    def reward_signals(self):
        """Reward-signal implementations used by trajectory bookkeeping."""
        if self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized optimizer")
        return self.optimizer.reward_signals

    @property
    def lambd(self):
        """POCA return parameter without exposing trainer hyperparameters."""
        return self.hyperparameters.lambd

    @property
    def should_accept_trajectory(self):
        return self.is_training and self._step <= self.max_steps

    def record_trajectory(self, trajectory):
        steps = trajectory.step_count
        self._step += steps
        if self.policy is not None:
            self.policy.increment_step(steps)

    def append_trajectory_buffer(self, trajectory_buffer):
        if not self.should_accept_trajectory:
            return
        fields = trajectory_buffer.keys()
        if not trajectory_buffer.check_length(fields):
            raise ValueError("native POCA trajectory fields have unequal lengths")
        if self.sequence_length is None:
            self._check_update_buffer_capacity(trajectory_buffer.num_experiences)
            self.update_buffer.append_buffer(trajectory_buffer, fields)
            return
        experiences = trajectory_buffer.num_experiences
        padded_experiences = (
            (experiences + self.sequence_length - 1)
            // self.sequence_length
            * self.sequence_length
        )
        self._check_update_buffer_capacity(padded_experiences)
        trajectory_buffer.resequence_and_append(
            self.update_buffer, training_length=self.sequence_length,
        )

    def ensure_trajectory_batch_capacity(self, trajectories):
        """Preflight rows that will be retained before critic batch work starts."""
        step = self._step
        incoming = 0
        for trajectory in trajectories:
            step += trajectory.step_count
            if not self.is_training or step > self.max_steps:
                continue
            rows = trajectory.step_count
            if self.sequence_length is not None and rows:
                rows = (
                    (rows + self.sequence_length - 1)
                    // self.sequence_length
                    * self.sequence_length
                )
            incoming += rows
        self._check_update_buffer_capacity(incoming)

    def _check_update_buffer_capacity(self, incoming_experiences):
        retained = self.update_buffer.num_experiences
        if incoming_experiences > self.update_buffer_capacity - retained:
            raise ValueError(
                "native POCA capture exceeds configured buffer capacity "
                f"({retained} retained + {incoming_experiences} incoming > "
                f"{self.update_buffer_capacity}); increase buffer_size for the complete input"
            )

    @property
    def update_buffer_capacity(self):
        # PPO collection stops after the threshold is crossed, so the last
        # accepted trajectory may take the buffer up to one horizon beyond
        # buffer_size. Recurrent rows can add at most one partial sequence.
        capacity = self.hyperparameters.buffer_size + self.trajectory_chunk_size
        if self.sequence_length is not None:
            capacity += self.sequence_length - 1
        return capacity

    def complete_episode(self, agent_id):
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
