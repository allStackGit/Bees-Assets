"""Local owner for one offline Bees MA-POCA training round."""

from collections import defaultdict, deque
from dataclasses import dataclass
from math import isfinite

MAX_NATIVE_TRAINER_CONFIG_BYTES = 16 << 20
MAX_NATIVE_POCA_BUFFER_SIZE = 65_536
MAX_NATIVE_POCA_BATCH_SIZE = 4_096
MAX_NATIVE_POCA_TIME_HORIZON = 2_048


def read_native_trainer_document(path):
    from pathlib import Path
    from native_training_artifacts import read_bounded_snapshot

    raw = read_bounded_snapshot(Path(path).resolve(strict=True), MAX_NATIVE_TRAINER_CONFIG_BYTES)
    return raw, parse_native_trainer_document(raw)


def parse_native_trainer_document(raw):
    """Load a safe YAML mapping without silently overriding duplicate keys."""
    import yaml

    class UniqueTrainerLoader(yaml.SafeLoader):
        def construct_mapping(self, node, deep=False):
            seen = set()
            for key_node, _ in node.value:
                # YAML merges may be overridden explicitly. Check authored
                # keys before SafeLoader expands the merge mapping.
                key = ("<<" if key_node.tag == "tag:yaml.org,2002:merge"
                       else self.construct_object(key_node, deep=deep))
                try:
                    duplicate = key in seen
                    seen.add(key)
                except TypeError as error:
                    raise ValueError("native trainer YAML contains an unhashable key") from error
                if duplicate:
                    raise ValueError(f"native trainer YAML contains duplicate key: {key!r}")
            return super().construct_mapping(node, deep=deep)

    document = yaml.load(raw.decode("utf-8"), Loader=UniqueTrainerLoader)
    if not isinstance(document, dict):
        raise ValueError("native trainer YAML must contain a mapping")
    return document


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
        if not isinstance(behaviors, dict) or set(behaviors) != {"BeesRL1v1"}:
            raise ValueError("native learner requires exactly the BeesRL1v1 behavior")
        behavior = behaviors.get("BeesRL1v1")
        if not isinstance(behavior, dict) or behavior.get("trainer_type", "ppo") != "poca":
            raise ValueError("native learner requires a POCA behavior configuration")
        # Checkpoint cadence, self-play and reporting are owned by the native
        # session controller. Keep the source fields readable while rejecting
        # unknown settings that would otherwise be silently ignored.
        behavior_keys = {
            "trainer_type", "init_path", "behavioral_cloning", "network_settings",
            "hyperparameters", "reward_signals", "max_steps", "time_horizon",
            "keep_checkpoints", "checkpoint_interval", "summary_freq", "threaded", "self_play",
        }
        if set(behavior).difference(behavior_keys):
            raise ValueError("native POCA configuration contains unsupported behavior settings")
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
        from bees_native_policy_contract import NativeBeesNetworkSettings

        network_settings = NativeBeesNetworkSettings(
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
        if (values["batch_size"] > MAX_NATIVE_POCA_BATCH_SIZE or
            values["buffer_size"] > MAX_NATIVE_POCA_BUFFER_SIZE):
            raise ValueError(
                "native POCA batch or experience buffer exceeds its memory bound"
            )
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
        if not 0.0 <= gamma <= 1.0:
            raise ValueError("native POCA extrinsic gamma must be between zero and one")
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
        if time_horizon > MAX_NATIVE_POCA_TIME_HORIZON:
            raise ValueError("native POCA time horizon exceeds its memory bound")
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

        self.global_step = GlobalStepState()
        self._current_step = 0

    def get_current_step(self):
        return self._current_step

    def restore_current_step(self):
        """Adopt the step stored in a newly loaded checkpoint."""
        self._current_step = self.global_step.current_step
        if self._current_step < 0:
            raise ValueError("native POCA checkpoint has a negative global step")

    def increment_step(self, steps):
        if type(steps) is not int or steps < 0:
            raise ValueError("native POCA step increments must be nonnegative integers")
        current_step = self.get_current_step()
        if current_step + steps > (1 << 63) - 1:
            raise OverflowError("native POCA global step exceeds signed 64-bit range")
        self._current_step = current_step + steps
        return self._current_step

    def get_modules(self):
        # The tensor is the checkpoint representation. Keep trajectory and
        # schedule accounting in Python between checkpoint boundaries.
        self.global_step.current_step = self._current_step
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
        # Only installing a newly initialized or restored learner clears a
        # failed update. Its previous optimizer may have been partly advanced.
        self._bees_failed_update = False

    def load_checkpoint(self, behavior_spec, checkpoint):
        """Initialize this round's resident policy and optimizer from weights."""
        from bees_native_policy_contract import native_checkpoint_deterministic

        policy = self.create_policy(behavior_spec)
        if native_checkpoint_deterministic(checkpoint) != policy.network_settings.deterministic:
            raise ValueError("native checkpoint sampling mode differs from the learner configuration")
        policy_modules = policy.get_modules()
        missing_policy_modules = policy_modules.keys() - checkpoint.keys()
        if missing_policy_modules:
            missing = ", ".join(sorted(missing_policy_modules))
            raise ValueError(
                f"native POCA checkpoint is missing policy modules: {missing}"
            )
        for name, module in policy_modules.items():
            module.load_state_dict(checkpoint[name])
        policy.restore_current_step()
        optimizer = self._optimizer_factory(policy)
        optimizer_modules = optimizer.get_modules()
        missing_optimizer_modules = optimizer_modules.keys() - checkpoint.keys()
        if missing_optimizer_modules:
            missing = ", ".join(sorted(missing_optimizer_modules))
            raise ValueError(
                f"native POCA checkpoint has incomplete optimizer state: {missing}"
            )
        for name, module in optimizer_modules.items():
            module.load_state_dict(checkpoint[name])
        optimizer.validate_loaded_state()
        self._install_policy(policy, optimizer)
        return optimizer_modules

    def checkpoint_modules(self):
        """Return the policy and optimizer modules at one update boundary."""
        if getattr(self, "_bees_failed_update", False):
            raise RuntimeError("cannot publish a native POCA learner after a failed update")
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        return {**self.policy.get_modules(), **self.optimizer.get_modules()}

    def begin_next_round(self):
        """Reset collection state while retaining the resident learner and storage."""
        if getattr(self, "_bees_failed_update", False):
            raise RuntimeError("native POCA learner must reload its checkpoint after a failed update")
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
        return (self.is_training and self.policy is not None and
                self.policy.get_current_step() <= self.max_steps)

    def record_trajectory(self, trajectory):
        steps = trajectory.step_count
        if type(steps) is not int or steps < 0:
            raise ValueError("native POCA trajectory steps must be nonnegative integers")
        if self.policy is None:
            raise RuntimeError("native POCA round has no initialized learner")
        self.policy.increment_step(steps)

    def append_trajectory_buffer(self, trajectory_buffer):
        if not self.should_accept_trajectory:
            return
        fields = trajectory_buffer.keys()
        if not trajectory_buffer.check_length(fields):
            raise ValueError("native POCA trajectory fields have unequal lengths")
        if self.sequence_length is None:
            self._check_update_buffer_capacity(trajectory_buffer.num_experiences)
            # Bootstrap values and returns have already been computed. The
            # feed-forward optimizer consumes current observations only.
            # Avoid packing a second full set of observation rows per update.
            trajectory_buffer.discard_bootstrap_observations()
            fields = trajectory_buffer.keys()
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
        if self.policy is None:
            raise RuntimeError("native POCA round has no initialized learner")
        step = self.policy.get_current_step()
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

    def stage_observations(self, trajectories, buffers):
        """Use update storage for critic inputs when every row will be retained."""
        if (not self.is_training or self.policy is None or
                self.sequence_length is not None or
                self.policy.get_current_step() + sum(t.step_count for t in trajectories)
                > self.max_steps):
            return None
        accelerator = next(self.policy.actor.parameters()).device.type == "cuda"
        return self.update_buffer.stage_observations(buffers, pin_memory=accelerator)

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
        # buffer_size. Recurrent padding is applied per trajectory; in the
        # worst case each accepted one-step trajectory takes a full sequence.
        capacity = self.hyperparameters.buffer_size + self.trajectory_chunk_size
        if self.sequence_length is not None:
            capacity *= self.sequence_length
        return capacity

    def complete_episode(self, agent_id):
        for name, rewards in self.collected_rewards.items():
            value = rewards.pop(agent_id, 0.0)
            if name == "environment":
                self.cumulative_returns_since_policy_update.append(value)
                self.reward_buffer.appendleft(value)

    def complete_trajectory(
        self, trajectory, trajectory_buffer, value_estimates,
        baseline_estimates, value_next, prepared_returns=None,
    ):
        """Complete rewards and append the trajectory through the shared native path."""
        from bees_native_poca_optimizer import native_poca_complete_trajectory

        native_poca_complete_trajectory(
            self,
            trajectory,
            trajectory_buffer,
            value_estimates,
            baseline_estimates,
            value_next,
            prepared_returns,
        )

    def prepare_return_batch(self, trajectories, buffers, values, baselines, next_values):
        from bees_native_poca_optimizer import native_poca_prepare_return_batch

        return native_poca_prepare_return_batch(
            self, trajectories, buffers, values, baselines, next_values,
        )

    def update(self):
        """Apply one learner update through the installed native POCA kernel."""
        if self.policy is None or self.optimizer is None:
            raise RuntimeError("native POCA round has no initialized learner")
        return self._update_policy_impl(self)
