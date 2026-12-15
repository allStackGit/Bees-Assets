"""Native MA-POCA optimizer state and checkpoint contract."""


class NativePocaExtrinsicRewardProvider:
    """Evaluate Bees' extrinsic, teammate, and POCA group reward streams."""

    __slots__ = (
        "gamma", "strength", "add_groupmate_rewards", "ignore_done",
    )

    def __init__(self, settings):
        self.gamma = settings.gamma
        self.strength = settings.strength
        self.add_groupmate_rewards = True
        self.ignore_done = False

    @property
    def name(self):
        return "Extrinsic"

    def evaluate(self, mini_batch):
        import numpy as np

        from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

        rewards = np.array(
            mini_batch[FieldKey.ENVIRONMENT_REWARDS], dtype=np.float32,
        )
        if (self.add_groupmate_rewards and
                FieldKey.GROUPMATE_REWARDS in mini_batch):
            groupmate_rewards = np.array(
                [sum(row) for row in mini_batch[FieldKey.GROUPMATE_REWARDS]],
                dtype=np.float32,
            )
            rewards += groupmate_rewards
        if FieldKey.GROUP_REWARD in mini_batch:
            rewards += np.array(
                mini_batch[FieldKey.GROUP_REWARD], dtype=np.float32,
            )
        return rewards

    def evaluate_into(self, mini_batch, destination):
        from bees_native_poca_buffer import NativePocaFieldKey as FieldKey

        groupmate_rewards = (
            mini_batch[FieldKey.GROUPMATE_REWARDS]
            if self.add_groupmate_rewards and
            FieldKey.GROUPMATE_REWARDS in mini_batch else None
        )
        group_rewards = (
            mini_batch[FieldKey.GROUP_REWARD]
            if FieldKey.GROUP_REWARD in mini_batch else None
        )
        return destination.extend_extrinsic_rewards(
            mini_batch[FieldKey.ENVIRONMENT_REWARDS],
            groupmate_rewards,
            group_rewards,
            self.strength,
        )

    def update(self, mini_batch):
        return {}

    def get_modules(self):
        return {}


def native_poca_lambda_return(rewards, value_estimates, gamma, lambd, value_next):
    """Apply the preserved POCA lambda-return recurrence to one signal."""
    import numpy as np

    returns = np.empty_like(rewards)
    returns[-1] = rewards[-1] + gamma * value_next
    for index in reversed(range(rewards.size - 1)):
        returns[index] = (
            gamma * lambd * returns[index + 1]
            + rewards[index]
            + (1 - lambd) * gamma * value_estimates[index + 1]
        )
    return returns


def native_poca_lambda_return_inplace(
    rewards, value_estimates, gamma, lambd, value_next,
):
    """Replace a native contiguous value row with POCA returns in place."""
    next_value_estimate = value_estimates[-1]
    value_estimates[-1] = rewards[-1] + gamma * value_next
    for index in reversed(range(rewards.size - 1)):
        current_value_estimate = value_estimates[index]
        value_estimates[index] = (
            gamma * lambd * value_estimates[index + 1]
            + rewards[index]
            + (1 - lambd) * gamma * next_value_estimate
        )
        next_value_estimate = current_value_estimate
    return value_estimates


class NativePocaDecayedValue:
    """Constant or linear POCA schedule owned by the native learner."""

    __slots__ = ("schedule", "initial_value", "min_value", "max_step")

    def __init__(self, schedule, initial_value, min_value, max_step):
        self.schedule = getattr(schedule, "value", schedule)
        self.initial_value = initial_value
        self.min_value = min_value
        self.max_step = max_step

    def get_value(self, global_step):
        if self.schedule == "constant":
            return self.initial_value
        if self.schedule == "linear":
            step = min(global_step, self.max_step)
            return (
                (self.initial_value - self.min_value)
                * (1 - float(step) / self.max_step)
                + self.min_value
            )
        raise ValueError(f"unsupported native POCA schedule: {self.schedule}")


def create_native_poca_critic_type(critic_base, network_body_type, value_heads_type):
    """Build the checkpoint-compatible POCA critic under native ownership."""
    import torch

    def initialize(
        self, stream_names, observation_specs, network_settings, action_spec,
    ):
        import torch

        torch.nn.Module.__init__(self)
        self.network_body = network_body_type(
            observation_specs, network_settings, action_spec,
        )
        if network_settings.memory is not None:
            encoding_size = network_settings.memory.memory_size // 2
        else:
            encoding_size = network_settings.hidden_units
        self.value_heads = value_heads_type(stream_names, encoding_size + 1, 1)

    def memory_size(self):
        return self.network_body.memory_size

    def update_normalization(self, buffer):
        self.network_body.update_normalization(buffer)

    def baseline(
        self, obs_without_actions, obs_with_actions, memories=None,
        sequence_length=1,
    ):
        obs, actions = obs_with_actions
        encoding, memories = self.network_body(
            obs_only=[obs_without_actions], obs=obs, actions=actions,
            memories=memories, sequence_length=sequence_length,
        )
        return self.forward(encoding, memories, sequence_length)

    def critic_pass(self, obs, memories=None, sequence_length=1):
        encoding, memories = self.network_body(
            obs_only=obs, obs=[], actions=[], memories=memories,
            sequence_length=sequence_length,
        )
        return self.forward(encoding, memories, sequence_length)

    def forward(self, encoding, memories=None, sequence_length=1):
        return self.value_heads(encoding), memories

    return type(
        "NativePocaValueNetwork",
        (torch.nn.Module, critic_base),
        {
            "__module__": __name__,
            "__init__": initialize,
            "memory_size": property(memory_size),
            "update_normalization": update_normalization,
            "baseline": baseline,
            "critic_pass": critic_pass,
            "forward": forward,
        },
    )


def create_native_poca_optimizer_type(critic_type, update_impl):
    """Bind the preserved POCA math to the native learner-owned optimizer."""

    def initialize(self, policy, settings):
        import torch

        if settings.behavioral_cloning is not None:
            raise ValueError("native POCA does not support behavioral cloning")
        hyperparameters = settings.hyperparameters
        self.policy = policy
        self.hyperparameters = hyperparameters
        self.bc_module = None
        self.reward_signals = {}
        for signal, signal_settings in settings.reward_signals.items():
            signal_name = getattr(signal, "value", signal)
            if signal_name == "extrinsic":
                provider = NativePocaExtrinsicRewardProvider(signal_settings)
            else:
                from mlagents.trainers.torch_entities.components.reward_providers import (
                    create_reward_provider,
                )

                provider = create_reward_provider(
                    signal, policy.behavior_spec, signal_settings,
                )
            self.reward_signals[signal_name] = provider
        self.stream_names = list(self.reward_signals)
        self._critic = critic_type(
            self.stream_names,
            policy.behavior_spec.observation_specs,
            network_settings=settings.network_settings,
            action_spec=policy.behavior_spec.action_spec,
        )
        actor_device = next(policy.actor.parameters()).device
        self._critic.to(actor_device)
        parameters = list(policy.actor.parameters()) + list(self._critic.parameters())
        self.optimizer = torch.optim.Adam(
            parameters, lr=hyperparameters.learning_rate,
        )
        self.decay_learning_rate = NativePocaDecayedValue(
            hyperparameters.learning_rate_schedule,
            hyperparameters.learning_rate,
            1e-10,
            settings.max_steps,
        )
        self.decay_epsilon = NativePocaDecayedValue(
            hyperparameters.epsilon_schedule,
            hyperparameters.epsilon,
            0.1,
            settings.max_steps,
        )
        self.decay_beta = NativePocaDecayedValue(
            hyperparameters.beta_schedule,
            hyperparameters.beta,
            1e-5,
            settings.max_steps,
        )
        self.stats_name_to_update_name = {
            "Losses/Value Loss": "value_loss",
            "Losses/Policy Loss": "policy_loss",
        }

    def get_modules(self):
        modules = {
            "Optimizer:adam": self.optimizer,
            "Optimizer:critic": self._critic,
        }
        for provider in self.reward_signals.values():
            modules.update(provider.get_modules())
        return modules

    def update_reward_signals(self, batch):
        update_stats = {}
        for provider in self.reward_signals.values():
            update_stats.update(provider.update(batch))
        return update_stats

    return type(
        "NativePocaOptimizer",
        (),
        {
            "__module__": __name__,
            "__init__": initialize,
            "update": update_impl,
            "get_modules": get_modules,
            "update_reward_signals": update_reward_signals,
            "critic": property(lambda self: self._critic),
        },
    )
