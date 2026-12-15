"""ML-Agents adapter for the shared structured Bees network."""

from bees_native_structure import *
from bees_native_structure import _is_bees_action_spec
import bees_native_structure as _native
from mlagents.trainers.torch_entities.action_model import (
    ActionModel as _OriginalActionModel, DistInstances,
)
from mlagents.trainers.torch_entities.distributions import (
    CategoricalDistInstance, GaussianDistInstance, GaussianDistribution,
)
from mlagents.trainers.torch_entities.layers import Initialization, linear_layer
from mlagents.trainers.torch_entities.networks import (
    NetworkBody as _OriginalNetworkBody,
    ObservationEncoder as _OriginalObservationEncoder,
)

_INSTALLED_STATE = None


def __getattr__(name):
    return getattr(_native, name)


class BeesStructuredActionModel(_OriginalActionModel):
    """One faction-conditioned set of action heads, shared across Bee and Human."""

    def __init__(
        self,
        hidden_size: int,
        action_spec,
        conditional_sigma: bool = False,
        tanh_squash: bool = False,
        deterministic: bool = False,
    ) -> None:
        if not _is_bees_action_spec(action_spec):
            super().__init__(
                hidden_size,
                action_spec,
                conditional_sigma=conditional_sigma,
                tanh_squash=tanh_squash,
                deterministic=deterministic,
            )
            self._bees = False
            return

        nn.Module.__init__(self)
        self._bees = True
        self.encoding_size = hidden_size
        self.action_spec = action_spec
        self.clip_action = not tanh_squash
        self._deterministic = deterministic

        # The faction bit conditions all shared action heads, including each
        # weapon slot, rather than selecting faction-specific weights.
        global_input_size = FACTION_TRUNK_SIZE + 1
        weapon_input_size = global_input_size + WEAPON_SLOT_EMBED
        self.movement = GaussianDistribution(
            global_input_size,
            2,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        self.communication = GaussianDistribution(
            global_input_size,
            4,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        self.weapon_aim = GaussianDistribution(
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
    def _masked_logits(
        logits: torch.Tensor,
        allow_mask: torch.Tensor,
    ) -> torch.Tensor:
        block_mask = -1.0 * allow_mask + 1.0
        return logits * allow_mask - 1.0e8 * block_mask

    def _get_dists(self, inputs: torch.Tensor, masks: torch.Tensor):
        if not self._bees:
            return super()._get_dists(inputs, masks)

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
            CategoricalDistInstance(masked_fire_logits[:, slot, :])
            for slot in range(BEES_WEAPON_SLOTS)
        ]
        continuous = GaussianDistInstance(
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
            CategoricalDistInstance(
                self._masked_logits(
                    self.special(shared_input),
                    special_allow,
                )
            )
        )
        return DistInstances(continuous, discrete)


def install_structured_policy():
    """Install the exact-shape Bees structured actor/encoder patch."""

    global _INSTALLED_STATE
    if _INSTALLED_STATE is not None:
        return None

    import mlagents.trainers.torch_entities.action_model as action_model_module
    import mlagents.trainers.torch_entities.networks as networks_module

    state = (
        networks_module.ObservationEncoder,
        networks_module.NetworkBody,
        networks_module.ActionModel,
        action_model_module.ActionModel,
    )
    networks_module.ObservationEncoder = BeesStructuredObservationEncoder
    networks_module.NetworkBody = BeesStructuredNetworkBody
    networks_module.ActionModel = BeesStructuredActionModel
    action_model_module.ActionModel = BeesStructuredActionModel
    _INSTALLED_STATE = state
    return state


def restore_structured_policy(state=None) -> None:
    """Restore upstream ML-Agents network classes."""

    global _INSTALLED_STATE
    installed = _INSTALLED_STATE
    if installed is None:
        return
    originals = state or installed

    import mlagents.trainers.torch_entities.action_model as action_model_module
    import mlagents.trainers.torch_entities.networks as networks_module

    (
        networks_module.ObservationEncoder,
        networks_module.NetworkBody,
        networks_module.ActionModel,
        action_model_module.ActionModel,
    ) = originals
    _INSTALLED_STATE = None
