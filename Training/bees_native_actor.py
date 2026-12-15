"""Native owner of the structured Bees actor and its checkpoint layout."""

import torch
from torch import nn

from bees_mlagents_structured_policy import (
    BeesStructuredActionModel,
    BeesStructuredNetworkBody,
    _is_bees_action_spec,
    _is_bees_observation_specs,
)


class NativeBeesActor(nn.Module):
    """Feed-forward Bees actor shared by collection, bootstrap and learning.

    Export metadata retains the original parameter names so existing policy
    checkpoints load with strict state-dictionary validation.
    """

    def __init__(
        self, observation_specs, network_settings, action_spec,
        conditional_sigma=False, tanh_squash=False,
    ):
        super().__init__()
        if (not _is_bees_observation_specs(observation_specs) or
                not _is_bees_action_spec(action_spec) or
                network_settings.memory is not None):
            raise ValueError("native Bees actor requires the feed-forward Bees policy ABI")
        self.action_spec = action_spec
        self.version_number = nn.Parameter(torch.Tensor([3]), requires_grad=False)
        self.is_continuous_int_deprecated = nn.Parameter(
            torch.Tensor([int(action_spec.is_continuous())]), requires_grad=False,
        )
        self.continuous_act_size_vector = nn.Parameter(
            torch.Tensor([action_spec.continuous_size]), requires_grad=False,
        )
        self.discrete_act_size_vector = nn.Parameter(
            torch.Tensor([action_spec.discrete_branches]), requires_grad=False,
        )
        self.act_size_vector_deprecated = nn.Parameter(
            torch.Tensor([action_spec.continuous_size + sum(action_spec.discrete_branches)]),
            requires_grad=False,
        )
        self.network_body = BeesStructuredNetworkBody(observation_specs, network_settings)
        self.memory_size_vector = nn.Parameter(
            torch.Tensor([self.network_body.memory_size]), requires_grad=False,
        )
        self.action_model = BeesStructuredActionModel(
            network_settings.hidden_units, action_spec,
            conditional_sigma=conditional_sigma, tanh_squash=tanh_squash,
            deterministic=network_settings.deterministic,
        )

    @property
    def memory_size(self):
        return self.network_body.memory_size

    def update_normalization(self, buffer):
        self.network_body.update_normalization(buffer)

    def get_action_and_stats(
        self, inputs, masks=None, memories=None, sequence_length=1,
    ):
        encoding, memories = self.network_body(
            inputs, memories=memories, sequence_length=sequence_length,
        )
        action, log_probs, entropy = self.action_model(encoding, masks)
        return action, {
            "env_action": action.to_action_tuple(clip=self.action_model.clip_action),
            "log_probs": log_probs,
            "entropy": entropy,
        }, memories

    def get_stats(self, inputs, actions, masks=None, memories=None, sequence_length=1):
        encoding, _ = self.network_body(
            inputs, memories=memories, sequence_length=sequence_length,
        )
        log_probs, entropy = self.action_model.evaluate(encoding, masks, actions)
        return {"log_probs": log_probs, "entropy": entropy}

    def forward(self, inputs, masks=None, memories=None):
        """Return the hybrid-action export fields in checkpoint ABI order."""
        encoding, _ = self.network_body(inputs, memories=memories, sequence_length=1)
        continuous, discrete, _, deterministic_continuous, deterministic_discrete = (
            self.action_model.get_action_out(encoding, masks)
        )
        return (
            self.version_number, self.memory_size_vector,
            continuous, self.continuous_act_size_vector, deterministic_continuous,
            discrete, self.discrete_act_size_vector, deterministic_discrete,
        )
