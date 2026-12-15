"""Local owner for one offline Bees MA-POCA training round."""

from collections import defaultdict, deque
from dataclasses import dataclass
from math import isfinite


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
class NativePocaNetworkSettings:
    """Structural network settings shared by the native Bees actor and critic."""

    normalize: bool
    hidden_units: int
    num_layers: int
    vis_encode_type: str
    memory: None
    goal_conditioning_type: str
    deterministic: bool


@dataclass(frozen=True, slots=True)
class NativePocaRewardSignalSettings:
    """Native-owned settings for the production extrinsic Bees stream."""

    gamma: float
    strength: float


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
    def from_document(cls, document):
        """Build native round settings from the supported Bees YAML contract."""
        if not isinstance(document, dict):
            raise ValueError("native learner configuration must be a mapping")
        behaviors = document.get("behaviors")
        if not isinstance(behaviors, dict):
            raise ValueError("native learner configuration has no behavior mapping")
        behavior = behaviors.get("BeesRL1v1")
        if not isinstance(behavior, dict) or behavior.get("trainer_type", "ppo") != "poca":
            raise ValueError("native learner requires a POCA behavior configuration")
        if behavior.get("init_path") is not None or behavior.get("behavioral_cloning") is not None:
            raise ValueError("native learner does not accept trainer-side initialization or cloning")

        network = behavior.get("network_settings")
        if not isinstance(network, dict) or (
            network.get("normalize") is not True or
            network.get("hidden_units") != 128 or
            network.get("num_layers") != 3 or
            network.get("memory") is not None
        ):
            raise ValueError("native learner requires the normalized feed-forward v26 network")
        network_keys = {
            "normalize", "hidden_units", "num_layers", "vis_encode_type",
            "memory", "goal_conditioning_type", "deterministic",
        }
        if set(network).difference(network_keys):
            raise ValueError("native v26 network settings contain unsupported fields")
        vis_encode_type = network.get("vis_encode_type", "simple")
        goal_conditioning_type = network.get("goal_conditioning_type", "hyper")
        deterministic = network.get("deterministic", False)
        if (vis_encode_type not in ("simple", "nature_cnn", "resnet") or
            goal_conditioning_type not in ("hyper", "none") or
            type(deterministic) is not bool):
            raise ValueError("native v26 network settings are invalid")
        network_settings = NativePocaNetworkSettings(
            normalize=True,
            hidden_units=128,
            num_layers=3,
            vis_encode_type=vis_encode_type,
            memory=None,
            goal_conditioning_type=goal_conditioning_type,
            deterministic=deterministic,
        )

        values = behavior.get("hyperparameters")
        if not isinstance(values, dict):
            raise ValueError("native POCA hyperparameters must be a mapping")
        if set(values).difference({
            "batch_size", "buffer_size", "learning_rate", "learning_rate_schedule",
            "beta", "beta_schedule", "epsilon", "epsilon_schedule", "lambd", "num_epoch",
        }):
            raise ValueError("native POCA configuration contains unsupported hyperparameters")
        defaults = {
            "batch_size": 1024,
            "buffer_size": 10240,
            "learning_rate": 3.0e-4,
            "learning_rate_schedule": "linear",
            "beta": 5.0e-3,
            "beta_schedule": "linear",
            "epsilon": 0.2,
            "epsilon_schedule": "linear",
            "lambd": 0.95,
            "num_epoch": 3,
        }
        values = dict(values)
        learning_rate_schedule = values.get(
            "learning_rate_schedule", defaults["learning_rate_schedule"],
        )
        values.setdefault("learning_rate_schedule", learning_rate_schedule)
        values.setdefault("beta_schedule", learning_rate_schedule)
        values.setdefault("epsilon_schedule", learning_rate_schedule)
        values = {name: values.get(name, default)
                  for name, default in defaults.items()}
        schedules = (
            "learning_rate_schedule", "beta_schedule", "epsilon_schedule",
        )
        if any(values[name] not in ("constant", "linear") for name in schedules):
            raise ValueError("native POCA schedules must be constant or linear")
        numeric = ("learning_rate", "beta", "epsilon", "lambd")
        if any(type(values[name]) not in (int, float) or
               not isfinite(values[name]) for name in numeric):
            raise ValueError("native POCA numeric hyperparameters must be finite")
        if (type(values["batch_size"]) is not int or values["batch_size"] <= 0 or
            type(values["buffer_size"]) is not int or values["buffer_size"] <= 0 or
            type(values["num_epoch"]) is not int or values["num_epoch"] <= 0 or
            values["learning_rate"] <= 0 or values["beta"] < 0 or
            not 0 < values["epsilon"] < 1 or not 0 <= values["lambd"] <= 1):
            raise ValueError("native POCA hyperparameters are outside supported ranges")
        hyperparameters = NativePocaHyperparameters(
            batch_size=values["batch_size"],
            buffer_size=values["buffer_size"],
            learning_rate=float(values["learning_rate"]),
            learning_rate_schedule=values["learning_rate_schedule"],
            beta=float(values["beta"]),
            beta_schedule=values["beta_schedule"],
            epsilon=float(values["epsilon"]),
            epsilon_schedule=values["epsilon_schedule"],
            lambd=float(values["lambd"]),
            num_epoch=values["num_epoch"],
        )

        signals = behavior.get("reward_signals", {
            "extrinsic": {"gamma": 0.99, "strength": 1.0},
        })
        if (not isinstance(signals, dict) or set(signals) != {"extrinsic"} or
                not isinstance(signals["extrinsic"], dict)):
            raise ValueError(
                "native Bees POCA currently requires its extrinsic reward signal"
            )
        extrinsic = signals["extrinsic"]
        if set(extrinsic).difference({"gamma", "strength"}):
            raise ValueError("native POCA extrinsic settings contain unsupported fields")
        gamma = extrinsic.get("gamma", 0.99)
        strength = extrinsic.get("strength", 1.0)
        if (type(gamma) not in (int, float) or
            type(strength) not in (int, float) or
            not isfinite(gamma) or not isfinite(strength)):
            raise ValueError("native POCA extrinsic settings must be finite numbers")
        reward_signals = {
            "extrinsic": NativePocaRewardSignalSettings(
                gamma=float(gamma), strength=float(strength),
            ),
        }

        max_steps = behavior.get("max_steps", 500000)
        time_horizon = behavior.get("time_horizon", 64)
        if (type(max_steps) not in (int, float) or
            (type(max_steps) is float and
             (not isfinite(max_steps) or not max_steps.is_integer())) or
            type(time_horizon) is not int or time_horizon <= 0):
            raise ValueError("native POCA max_steps and time_horizon must be positive integers")
        max_steps = int(max_steps)
        if not 0 < max_steps <= (1 << 63) - 1:
            raise ValueError("native POCA max_steps and time_horizon must be positive integers")
        return cls(
            max_steps=max_steps,
            time_horizon=time_horizon,
            hyperparameters=hyperparameters,
            reward_signals=reward_signals,
            network_settings=network_settings,
        )

    @property
    def optimizer_config(self):
        return NativePocaOptimizerConfig(
            max_steps=self.max_steps,
            hyperparameters=self.hyperparameters,
            reward_signals=self.reward_signals,
            network_settings=self.network_settings,
        )


class NativeEpisodeReturnSummary:
    """Bounded statistics for completed episode returns in one capture."""

    __slots__ = ("count", "mean", "minimum", "maximum", "all_finite")

    def __init__(self):
        self.clear()

    def clear(self):
        self.count = 0
        self.mean = None
        self.minimum = None
        self.maximum = None
        self.all_finite = True

    def append(self, value):
        value = float(value)
        self.count += 1
        if not isfinite(value):
            self.all_finite = False
            return
        if self.mean is None:
            self.mean = value
        else:
            weight = 1.0 / self.count
            if (self.mean < 0.0 < value) or (value < 0.0 < self.mean):
                self.mean = self.mean * (1.0 - weight) + value * weight
            else:
                self.mean += (value - self.mean) * weight
            if not isfinite(self.mean):
                self.all_finite = False
        self.minimum = value if self.minimum is None else min(self.minimum, value)
        self.maximum = value if self.maximum is None else max(self.maximum, value)


class NativePocaPolicy:
    """Native owner of the actor contract required by the POCA optimizer."""

    def __init__(
        self, seed, behavior_spec, network_settings, actor_type, actor_kwargs,
        device,
    ):
        import torch

        self.seed = seed
        self.behavior_spec = behavior_spec
        self.network_settings = network_settings
        self.normalize = network_settings.normalize
        self.use_recurrent = network_settings.memory is not None
        if self.use_recurrent:
            raise ValueError("native POCA policy currently requires feed-forward settings")
        self.sequence_length = 1
        self.actor = actor_type(
            observation_specs=behavior_spec.observation_specs,
            network_settings=network_settings,
            action_spec=behavior_spec.action_spec,
            **actor_kwargs,
        ).to(device)
        self.m_size = self.actor.memory_size

        class GlobalStepState(torch.nn.Module):
            """Retain the checkpoint key used by the original POCA actor."""

            def __init__(self):
                super().__init__()
                # Schedule reads happen on every optimizer minibatch. Keep
                # this scalar on CPU so get_current_step() never synchronizes
                # the policy device, while retaining its checkpoint key.
                value = torch.tensor([0], dtype=torch.int64, device="cpu")
                self.register_parameter(
                    "_GlobalSteps__global_step",
                    torch.nn.Parameter(value, requires_grad=False),
                )

            @property
            def current_step(self):
                return int(self._GlobalSteps__global_step.item())

            @current_step.setter
            def current_step(self, value):
                with torch.no_grad():
                    self._GlobalSteps__global_step.fill_(value)

            def increment(self, value):
                with torch.no_grad():
                    self._GlobalSteps__global_step.add_(value)

        self.global_step = GlobalStepState()

    def get_current_step(self):
        return self.global_step.current_step

    def increment_step(self, steps):
        if type(steps) is not int or steps < 0:
            raise ValueError("native POCA step increments must be nonnegative integers")
        current_step = self.get_current_step()
        if current_step + steps > (1 << 63) - 1:
            raise OverflowError("native POCA global step exceeds signed 64-bit range")
        self.global_step.increment(steps)
        return current_step + steps

    def get_modules(self):
        return {"Policy": self.actor, "global_step": self.global_step}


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
        self.cumulative_returns_since_policy_update = NativeEpisodeReturnSummary()
        self.group_returns_since_policy_update = NativeEpisodeReturnSummary()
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
        self._install_policy(policy, self._optimizer_factory(policy))

    def _install_policy(self, policy, optimizer):
        self.policy = policy
        self.optimizer = optimizer
        for name in self.optimizer.reward_signals:
            self.collected_rewards[name] = defaultdict(float)
        self._step = policy.get_current_step()

    def load_checkpoint(self, behavior_spec, checkpoint):
        """Initialize this round's resident policy and optimizer from weights."""
        policy = self.create_policy(behavior_spec)
        policy_modules = policy.get_modules()
        missing_policy_modules = policy_modules.keys() - checkpoint.keys()
        if missing_policy_modules:
            missing = ", ".join(sorted(missing_policy_modules))
            raise ValueError(
                f"native POCA checkpoint is missing policy modules: {missing}"
            )
        for name, module in policy_modules.items():
            module.load_state_dict(checkpoint[name])
        optimizer = self._optimizer_factory(policy)
        optimizer_modules = optimizer.get_modules()
        present_optimizer_modules = optimizer_modules.keys() & checkpoint.keys()
        if (present_optimizer_modules and
                present_optimizer_modules != optimizer_modules.keys()):
            missing = ", ".join(sorted(optimizer_modules.keys() - checkpoint.keys()))
            raise ValueError(
                f"native POCA checkpoint has incomplete optimizer state: {missing}"
            )
        if present_optimizer_modules:
            for name, module in optimizer_modules.items():
                module.load_state_dict(checkpoint[name])
        self._install_policy(policy, optimizer)
        return optimizer_modules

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
        self.group_returns_since_policy_update.clear()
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
        if type(steps) is not int or steps < 0:
            raise ValueError("native POCA trajectory steps must be nonnegative integers")
        if self.policy is not None:
            self.policy.increment_step(steps)
        self._step += steps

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
            value = rewards.pop(agent_id, 0.0)
            if name == "environment":
                self.cumulative_returns_since_policy_update.append(value)
                self.reward_buffer.appendleft(value)

    def complete_trajectory(
        self, trajectory, trajectory_buffer, value_estimates,
        baseline_estimates, value_next,
    ):
        """Own reward evaluation, POCA returns, and buffer admission."""
        import numpy as np
        from bees_native_poca_optimizer import (
            NativePocaExtrinsicRewardProvider,
            native_poca_lambda_return_inplace,
        )

        from bees_native_poca_buffer import (
            NativePocaFieldKey as FieldKey,
            NativePocaRewardKeyPrefix as RewardPrefix,
        )

        agent_id = trajectory.agent_id
        reward_signals = self.reward_signals
        unsupported_signals = [
            name for name, provider in reward_signals.items()
            if not isinstance(provider, NativePocaExtrinsicRewardProvider)
        ]
        if unsupported_signals:
            raise RuntimeError(
                "native POCA cannot complete reward signals "
                + ", ".join(repr(name) for name in unsupported_signals)
            )
        for name, values in value_estimates.items():
            trajectory_buffer[(RewardPrefix.VALUE_ESTIMATES, name)].extend(values)
            trajectory_buffer[(RewardPrefix.BASELINES, name)].extend(
                baseline_estimates[name]
            )

        self.collected_rewards["environment"][agent_id] += np.sum(
            trajectory_buffer[FieldKey.ENVIRONMENT_REWARDS]
        )
        self.collected_group_rewards[agent_id] += np.sum(
            trajectory_buffer[FieldKey.GROUP_REWARD]
        )

        for name, reward_signal in reward_signals.items():
            reward_field = trajectory_buffer[(RewardPrefix.REWARDS, name)]
            reward_total = reward_signal.evaluate_into(
                trajectory_buffer, reward_field,
            )
            self.collected_rewards[name][agent_id] += reward_total

        global_advantages = None
        global_advantages_field = trajectory_buffer[FieldKey.ADVANTAGES]
        global_advantages_in_field = False
        advantage_count = 0

        def float32_field_view(field):
            view = getattr(field, "_numeric_array_view", None)
            if callable(view):
                values = view()
                if (values is not None and values.ndim == 1 and
                        values.dtype == np.float32):
                    return values
            return None

        for name, reward_signal in reward_signals.items():
            reward_field = trajectory_buffer[(RewardPrefix.REWARDS, name)]
            baseline_field = trajectory_buffer[(RewardPrefix.BASELINES, name)]
            values_field = trajectory_buffer[(RewardPrefix.VALUE_ESTIMATES, name)]
            local_rewards = float32_field_view(reward_field)
            if local_rewards is None:
                local_rewards = np.asarray(reward_field, dtype=np.float32)
            baseline = float32_field_view(baseline_field)
            if baseline is None:
                baseline = np.asarray(baseline_field, dtype=np.float32)
            returns_field = trajectory_buffer[(RewardPrefix.RETURNS, name)]
            if values_field is returns_field:
                raise RuntimeError(
                    "native POCA rollout values and computed returns "
                    "must be distinct fields"
                )
            values_view = float32_field_view(values_field)
            if values_view is None:
                # Materializing the list-backed rollout field already gives
                # returns an independent writable array; reuse that allocation.
                returns = np.asarray(values_field, dtype=np.float32)
                returns = native_poca_lambda_return_inplace(
                    local_rewards,
                    returns,
                    reward_signal.gamma,
                    self.lambd,
                    value_next[name],
                )
                returns_field.set(returns)
            else:
                # Borrowed native storage holds the clipped-loss predictions,
                # so copy those rows into the distinct returns field first.
                returns_field.extend(values_view)
                returns_view = float32_field_view(returns_field)
                if returns_view is None:
                    returns = np.asarray(returns_field, dtype=np.float32)
                else:
                    returns = returns_view
                returns = native_poca_lambda_return_inplace(
                    local_rewards,
                    returns,
                    reward_signal.gamma,
                    self.lambd,
                    value_next[name],
                )
                if returns_view is None:
                    returns_field.set(returns)
            advantage_field = trajectory_buffer[(RewardPrefix.ADVANTAGE, name)]
            set_difference = getattr(advantage_field, "set_difference", None)
            if callable(set_difference):
                advantage = set_difference(returns, baseline)
            else:
                advantage = returns - baseline
                advantage_field.set(advantage)
            if global_advantages is None:
                global_advantages_field.set(advantage)
                global_advantages = float32_field_view(
                    global_advantages_field,
                )
                global_advantages_in_field = global_advantages is not None
                if global_advantages is None:
                    global_advantages = np.array(
                        advantage, dtype=np.float32, copy=True,
                    )
            else:
                np.add(
                    global_advantages,
                    advantage,
                    out=global_advantages,
                    casting="unsafe",
                )
            advantage_count += 1

        np.divide(
            global_advantages,
            np.float32(advantage_count),
            out=global_advantages,
        )
        if not global_advantages_in_field:
            global_advantages_field.set(global_advantages)
        self.append_trajectory_buffer(trajectory_buffer)
        trajectory_buffer.reset_agent()

        if trajectory.done_reached:
            self.complete_episode(agent_id)
            if trajectory.all_group_dones_reached:
                self.group_returns_since_policy_update.append(
                    self.collected_group_rewards.get(agent_id, 0.0)
                )
            self.collected_group_rewards.pop(agent_id, None)

    def update(self):
        """Apply one learner update through the installed native POCA kernel."""
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        return self._update_policy_impl(self)
