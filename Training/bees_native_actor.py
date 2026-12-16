"""Native owner of the structured Bees actor and its checkpoint layout."""

import math
from typing import NamedTuple

import torch
from torch import nn

from bees_native_structure import (
    BEES_CONTINUOUS_ACTIONS, BEES_DISCRETE_BRANCHES,
    BEES_WEAPON_SLOTS, FACTION_TRUNK_SIZE, WEAPON_SLOT_EMBED,
    BeesStructuredNetworkBody,
    _is_bees_action_spec,
    _is_bees_observation_specs, Initialization, linear_layer,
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
        self.action_model = NativeBeesActionModel(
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

    def get_applied_action(self, inputs, masks=None):
        """Sample an environment action without computing PPO statistics."""
        encoding, _ = self.network_body(inputs, sequence_length=1)
        distributions = self.action_model._get_dists(encoding, masks)
        action = self.action_model._sample(distributions)
        return action.to_action_tuple(clip=self.action_model.clip_action)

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


class NativeDistributions(NamedTuple):
    continuous: object
    discrete: list


class NativeActionTuple(NamedTuple):
    continuous: object
    discrete: object


class NativeBeesAction(NamedTuple):
    continuous_tensor: object
    discrete_list: list

    def to_action_tuple(self, clip=False):
        continuous = self.continuous_tensor
        if clip:
            continuous = torch.clamp(continuous, -3, 3)
            continuous.div_(3)
        first_branch = self.discrete_list[0]
        discrete = first_branch.new_empty(
            (*first_branch.shape[:-1], len(self.discrete_list))
        )
        for branch_index, branch in enumerate(self.discrete_list):
            discrete[..., branch_index:branch_index + 1].copy_(branch)
        return NativeActionTuple(continuous, discrete)


class NativeBeesLogProbs(NamedTuple):
    continuous_tensor: object
    discrete_list: list
    all_discrete_list: list

    def flatten(self):
        continuous_size = self.continuous_tensor.shape[-1]
        flat = self.continuous_tensor.new_empty(
            (*self.continuous_tensor.shape[:-1], continuous_size + len(self.discrete_list))
        )
        flat[..., :continuous_size].copy_(self.continuous_tensor)
        for branch_index, branch in enumerate(self.discrete_list):
            flat[..., continuous_size + branch_index].copy_(branch)
        return flat


class NativeGaussian:
    def __init__(self, mean, std):
        self.mean = mean
        self.std = std

    def sample(self):
        return self.mean + torch.randn_like(self.mean) * self.std

    def deterministic_sample(self):
        return self.mean

    def log_prob(self, value):
        return (-((value - self.mean) ** 2) / (2 * self.std ** 2 + 1e-7)
                - torch.log(self.std + 1e-7) - math.log(math.sqrt(2 * math.pi)))


class NativeCategorical:
    def __init__(self, logits):
        self.probs = torch.softmax(logits, dim=-1)

    def sample(self):
        return torch.multinomial(self.probs, 1)

    def deterministic_sample(self):
        return torch.argmax(self.probs, dim=1, keepdim=True)


class NativeGaussianDistribution(nn.Module):
    def __init__(self, hidden_size, num_outputs, conditional_sigma=False, tanh_squash=False):
        super().__init__()
        if conditional_sigma or tanh_squash:
            raise ValueError("native Bees policy requires unconditional unsquashed Gaussian actions")
        self.mu = linear_layer(
            hidden_size, num_outputs, kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=0.2, bias_init=Initialization.Zero,
        )
        self.log_sigma = nn.Parameter(torch.zeros(1, num_outputs))

    def forward(self, inputs):
        with torch.no_grad():
            self.log_sigma.clamp_(max=math.log(1.5))
        mean = self.mu(inputs)
        return NativeGaussian(mean, torch.exp(mean * 0 + self.log_sigma))


class NativeBeesActionModel(nn.Module):
    """Structured action heads and the masked PPO statistics used by Bees."""

    def __init__(self, hidden_size, action_spec, conditional_sigma=False,
                 tanh_squash=False, deterministic=False):
        super().__init__()
        self.encoding_size = hidden_size
        self.action_spec = action_spec
        self.clip_action = True
        self._deterministic = deterministic
        # The faction bit conditions all shared action heads, including each
        # weapon slot, rather than selecting faction-specific weights.
        global_input_size = FACTION_TRUNK_SIZE + 1
        weapon_input_size = global_input_size + WEAPON_SLOT_EMBED
        self.movement = NativeGaussianDistribution(
            global_input_size,
            2,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        self.communication = NativeGaussianDistribution(
            global_input_size,
            4,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        self.weapon_aim = NativeGaussianDistribution(
            weapon_input_size,
            2,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        self.weapon_fire = linear_layer(
            weapon_input_size,
            2,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=0.1,
            bias_init=Initialization.Zero,
        )
        self.special = linear_layer(
            global_input_size,
            5,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=0.1,
            bias_init=Initialization.Zero,
        )

    @staticmethod
    def _masked_logits(logits, allow_mask):
        return logits * allow_mask - 1.0e8 * (-1.0 * allow_mask + 1.0)

    def _get_dists(self, inputs: torch.Tensor, masks: torch.Tensor):
        global_encoding = inputs[:, :FACTION_TRUNK_SIZE]
        weapon_start = FACTION_TRUNK_SIZE
        weapon_end = weapon_start + BEES_WEAPON_SLOTS * WEAPON_SLOT_EMBED
        weapon_embeddings = inputs[:, weapon_start:weapon_end].reshape(
            -1,
            BEES_WEAPON_SLOTS,
            WEAPON_SLOT_EMBED,
        )
        faction = inputs[:, weapon_end : weapon_end + 1]
        shared_input = torch.cat([global_encoding, faction], dim=1)

        if masks is None:
            masks = torch.ones(
                (inputs.shape[0], sum(BEES_DISCRETE_BRANCHES)),
                dtype=inputs.dtype,
                device=inputs.device,
            )

        movement = self.movement(shared_input)
        communication = self.communication(shared_input)

        # Exactly one weapon aim/fire head is shared across all five slots
        # and both factions; capability masks are preserved unchanged.
        weapon_input = torch.cat(
            [
                shared_input.unsqueeze(1).expand(
                    -1,
                    BEES_WEAPON_SLOTS,
                    -1,
                ),
                weapon_embeddings,
            ],
            dim=2,
        ).reshape(
            -1,
            FACTION_TRUNK_SIZE + 1 + WEAPON_SLOT_EMBED,
        )
        aim = self.weapon_aim(weapon_input)
        weapon_means = aim.mean.reshape(inputs.shape[0], -1)
        weapon_stds = aim.std.reshape(inputs.shape[0], -1)

        fire_logits = self.weapon_fire(weapon_input).reshape(
            inputs.shape[0],
            BEES_WEAPON_SLOTS,
            BEES_DISCRETE_BRANCHES[0],
        )
        fire_mask_width = sum(BEES_DISCRETE_BRANCHES[:BEES_WEAPON_SLOTS])
        fire_masks = masks[:, :fire_mask_width].reshape(
            inputs.shape[0],
            BEES_WEAPON_SLOTS,
            BEES_DISCRETE_BRANCHES[0],
        )
        masked_fire_logits = self._masked_logits(fire_logits, fire_masks)
        discrete = [
            NativeCategorical(masked_fire_logits[:, slot, :])
            for slot in range(BEES_WEAPON_SLOTS)
        ]
        continuous = NativeGaussian(
            torch.cat(
                [movement.mean, weapon_means, communication.mean],
                dim=1,
            ),
            torch.cat(
                [movement.std, weapon_stds, communication.std],
                dim=1,
            ),
        )

        special_size = BEES_DISCRETE_BRANCHES[-1]
        special_allow = masks[
            :,
            fire_mask_width : fire_mask_width + special_size,
        ]
        discrete.append(
            NativeCategorical(
                self._masked_logits(
                    self.special(shared_input),
                    special_allow,
                )
            )
        )
        return NativeDistributions(continuous, discrete)

    def _statistics(self, actions, dists, masks):
        from bees_native_policy_contract import (
            _build_bees_continuous_activity_mask, _POLICY_DIMENSION_MASK_STATE,
        )

        continuous = dists.continuous.log_prob(actions.continuous_tensor)
        activity = _build_bees_continuous_activity_mask(self.action_spec, masks, continuous)
        dimension_mask = getattr(_POLICY_DIMENSION_MASK_STATE, "mask", None)
        if activity is not None:
            if (dimension_mask is not None and dimension_mask.shape[0] == activity.shape[0]
                    and dimension_mask.shape[1] >= BEES_CONTINUOUS_ACTIONS):
                activity = activity * dimension_mask[:, :BEES_CONTINUOUS_ACTIONS].to(activity.dtype)
            continuous = continuous * activity
            entropy = (0.5 * torch.log(
                2 * math.pi * math.e * dists.continuous.std ** 2 + 1e-7
            ) * activity).sum(dim=1, keepdim=True)
        else:
            entropy = torch.mean(
                0.5 * torch.log(2 * math.pi * math.e * dists.continuous.std ** 2 + 1e-7),
                dim=1, keepdim=True,
            )
        entropies = [entropy]
        selected, all_probs = [], []
        for index, (action, distribution) in enumerate(zip(actions.discrete_list, dists.discrete)):
            log_probs = torch.log(distribution.probs + 1e-7)
            selected.append(torch.gather(log_probs, 1, action.reshape(-1, 1).long()).squeeze(1))
            all_probs.append(log_probs)
            branch_entropy = -(distribution.probs * log_probs).sum(dim=-1, keepdim=True)
            if (dimension_mask is not None and dimension_mask.shape[0] == branch_entropy.shape[0]
                    and dimension_mask.shape[1] >= BEES_CONTINUOUS_ACTIONS + self.action_spec.discrete_size):
                branch_entropy = branch_entropy * dimension_mask[:, BEES_CONTINUOUS_ACTIONS + index].to(
                    branch_entropy.dtype
                ).unsqueeze(1)
            entropies.append(branch_entropy)
        return NativeBeesLogProbs(continuous, selected, all_probs), torch.cat(entropies, dim=1).sum(dim=1)

    def _sample(self, dists):
        sample = "deterministic_sample" if self._deterministic else "sample"
        return NativeBeesAction(
            getattr(dists.continuous, sample)(),
            [getattr(distribution, sample)() for distribution in dists.discrete],
        )

    def forward(self, inputs, masks):
        dists = self._get_dists(inputs, masks)
        actions = self._sample(dists)
        log_probs, entropy = self._statistics(actions, dists, masks)
        return actions, log_probs, entropy

    def evaluate(self, inputs, masks, actions):
        return self._statistics(actions, self._get_dists(inputs, masks), masks)

    def get_action_out(self, inputs, masks):
        dists = self._get_dists(inputs, masks)
        continuous = torch.clamp(dists.continuous.sample(), -3, 3) / 3
        deterministic_continuous = torch.clamp(dists.continuous.mean, -3, 3) / 3
        discrete = torch.cat([distribution.sample() for distribution in dists.discrete], dim=1)
        deterministic_discrete = torch.cat(
            [distribution.deterministic_sample() for distribution in dists.discrete], dim=1,
        )
        return continuous, discrete, None, deterministic_continuous, deterministic_discrete
