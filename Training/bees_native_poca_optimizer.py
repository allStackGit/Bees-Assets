"""Native MA-POCA optimizer state and checkpoint contract."""


def create_native_poca_optimizer_type(critic_type, update_impl):
    """Bind the preserved POCA math to the native learner-owned optimizer."""

    def initialize(self, policy, settings):
        from mlagents.torch_utils import default_device, torch
        from mlagents.trainers.torch_entities.components.reward_providers import (
            ExtrinsicRewardProvider, create_reward_provider,
        )
        from mlagents.trainers.torch_entities.utils import ModelUtils

        if settings.behavioral_cloning is not None:
            raise ValueError("native POCA does not support behavioral cloning")
        hyperparameters = settings.hyperparameters
        self.policy = policy
        self.hyperparameters = hyperparameters
        self.update_dict = {}
        self.value_heads = {}
        self.memory_in = None
        self.memory_out = None
        self.m_size = 0
        self.global_step = torch.tensor(0)
        self.bc_module = None
        self.critic_memory_dict = {}
        self.value_memory_dict = {}
        self.baseline_memory_dict = {}
        self.reward_signals = {}
        for signal, signal_settings in settings.reward_signals.items():
            provider = create_reward_provider(
                signal, policy.behavior_spec, signal_settings,
            )
            if isinstance(provider, ExtrinsicRewardProvider):
                provider.add_groupmate_rewards = True
            self.reward_signals[signal.value] = provider
        self.stream_names = list(self.reward_signals)
        self._critic = critic_type(
            self.stream_names,
            policy.behavior_spec.observation_specs,
            network_settings=settings.network_settings,
            action_spec=policy.behavior_spec.action_spec,
        )
        self._critic.to(default_device())
        parameters = list(policy.actor.parameters()) + list(self._critic.parameters())
        self.optimizer = torch.optim.Adam(
            parameters, lr=hyperparameters.learning_rate,
        )
        self.decay_learning_rate = ModelUtils.DecayedValue(
            hyperparameters.learning_rate_schedule,
            hyperparameters.learning_rate,
            1e-10,
            settings.max_steps,
        )
        self.decay_epsilon = ModelUtils.DecayedValue(
            hyperparameters.epsilon_schedule,
            hyperparameters.epsilon,
            0.1,
            settings.max_steps,
        )
        self.decay_beta = ModelUtils.DecayedValue(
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
