"""Fixed Bees policy ABI and shared action activity state."""

from dataclasses import dataclass
import threading

BEES_OBSERVATION_SIZE = 7743
BEES_CONTINUOUS_ACTIONS = 16
BEES_DISCRETE_BRANCHES = (2, 2, 2, 2, 2, 5)
BEES_WEAPON_SLOTS = 5
BEES_MOVEMENT_CONTINUOUS_ACTIONS = 2
BEES_WEAPON_AIM_ACTIONS_PER_SLOT = 2
BEES_COMMUNICATION_CONTINUOUS_ACTIONS = 4
BEES_HEALING_SPECIAL_ACTION = 3

_POLICY_DIMENSION_MASK_STATE = threading.local()


def flatten_native_log_prob_fields(continuous_tensor, discrete_list):
    """Pack continuous and per-branch PPO log probabilities in ABI order."""
    import torch

    if continuous_tensor is not None:
        reference = continuous_tensor
        continuous_size = reference.shape[-1]
        output_shape = reference.shape[:-1]
    elif discrete_list:
        reference = discrete_list[0]
        continuous_size = 0
        output_shape = reference.shape
    else:
        return torch.cat([], dim=1)

    branch_count = len(discrete_list) if discrete_list is not None else 0
    flat = reference.new_empty((*output_shape, continuous_size + branch_count))
    if continuous_tensor is not None:
        flat[..., :continuous_size].copy_(continuous_tensor)
    for branch_index, branch in enumerate(discrete_list or ()):
        flat[..., continuous_size + branch_index].copy_(branch)
    return flat


@dataclass(frozen=True)
class NativeBeesActionSpec:
    continuous_size: int = BEES_CONTINUOUS_ACTIONS
    discrete_branches: tuple = BEES_DISCRETE_BRANCHES

    @property
    def discrete_size(self):
        return len(self.discrete_branches)

    def is_continuous(self):
        return self.discrete_size == 0 and self.continuous_size > 0


@dataclass(frozen=True)
class NativeBeesObservationSpec:
    shape: tuple = (BEES_OBSERVATION_SIZE,)


@dataclass(frozen=True)
class NativeBeesBehaviorSpec:
    observation_specs: tuple = (NativeBeesObservationSpec(),)
    action_spec: NativeBeesActionSpec = NativeBeesActionSpec()


@dataclass(frozen=True)
class NativeBeesNetworkSettings:
    normalize: bool = True
    hidden_units: int = 128
    num_layers: int = 3
    vis_encode_type: str = "simple"
    memory: None = None
    goal_conditioning_type: str = "hyper"
    deterministic: bool = False


def native_checkpoint_deterministic(checkpoint):
    """Read the sampling mode, defaulting older checkpoints to the original mode."""
    value = checkpoint.get("NativePolicyDeterministic", False)
    if type(value) is not bool:
        raise ValueError("native checkpoint sampling mode must be a boolean")
    return value


def native_checkpoint_state(modules, deterministic):
    """Include sampling behavior alongside the tensor state that does not encode it."""
    if type(deterministic) is not bool:
        raise ValueError("native checkpoint sampling mode must be a boolean")
    return {
        **{name: module.state_dict() for name, module in modules.items()},
        "NativePolicyDeterministic": deterministic,
    }


def _is_bees_action_spec(action_spec):
    return (
        action_spec is not None
        and int(action_spec.continuous_size) == BEES_CONTINUOUS_ACTIONS
        and tuple(int(value) for value in action_spec.discrete_branches)
        == BEES_DISCRETE_BRANCHES
    )


def _build_bees_continuous_activity_mask(
    action_spec, masks, reference, *, output=None,
):
    """Return 1 for continuous actions that physically exist for each agent sample.

    The first two continuous actions are movement. Each of the five weapon slots
    reserves two aim outputs. Unity masks the Fire action of a weapon branch when
    that slot has no turret, making the matching discrete mask a reliable per-sample
    signal for whether that aim pair can affect the environment.
    """

    if masks is None or reference is None or not _is_bees_action_spec(action_spec):
        return None
    if masks.ndim != 2 or reference.ndim != 2:
        return None
    if reference.shape[1] != BEES_CONTINUOUS_ACTIONS:
        return None
    if masks.shape[1] < sum(BEES_DISCRETE_BRANCHES):
        return None

    activity = reference.new_ones(reference.shape) if output is None else output
    if output is not None:
        activity.fill_(1)
    fire_mask_end = BEES_WEAPON_SLOTS * 2
    weapon_activity = (
        masks[:, 1:fire_mask_end:2] > 0.5
    ).to(activity.dtype)
    aim_start = BEES_MOVEMENT_CONTINUOUS_ACTIONS
    aim_end = (
        aim_start
        + BEES_WEAPON_SLOTS * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
    )
    activity[:, aim_start:aim_end] = weapon_activity.unsqueeze(2).expand(
        -1,
        -1,
        BEES_WEAPON_AIM_ACTIONS_PER_SLOT,
    ).reshape(activity.shape[0], -1)
    return activity


def _build_bees_policy_dimension_mask(
    action_spec,
    action_masks,
    movement_activity=None,
    discrete_actions=None,
    communication_activity=None,
):
    """Build PPO loss weights for action dimensions that affect gameplay."""
    import torch

    if action_masks is None or not _is_bees_action_spec(action_spec):
        return None
    continuous_activity = torch.empty(
        (action_masks.shape[0], action_spec.continuous_size),
        dtype=action_masks.dtype,
        device=action_masks.device,
    )
    continuous_activity = _build_bees_continuous_activity_mask(
        action_spec, action_masks, continuous_activity,
        output=continuous_activity,
    )
    if continuous_activity is None:
        return None
    if (movement_activity is not None and
            movement_activity.shape[0] == continuous_activity.shape[0]):
        continuous_activity[:, :BEES_MOVEMENT_CONTINUOUS_ACTIONS] = (
            movement_activity.to(
                dtype=continuous_activity.dtype,
                device=continuous_activity.device,
            ).unsqueeze(1)
        )
    if (communication_activity is not None and
            communication_activity.shape[0] == continuous_activity.shape[0]):
        start = BEES_MOVEMENT_CONTINUOUS_ACTIONS + (
            BEES_WEAPON_SLOTS * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
        )
        continuous_activity[
            :, start:start + BEES_COMMUNICATION_CONTINUOUS_ACTIONS
        ] = communication_activity.to(
            dtype=continuous_activity.dtype,
            device=continuous_activity.device,
        ).unsqueeze(1)

    discrete_activity = torch.empty(
        (action_masks.shape[0], action_spec.discrete_size),
        dtype=continuous_activity.dtype,
        device=continuous_activity.device,
    )
    fire_effective = None
    if (discrete_actions is not None and discrete_actions.ndim == 2 and
            discrete_actions.shape[0] == action_masks.shape[0] and
            discrete_actions.shape[1] >= len(BEES_DISCRETE_BRANCHES)):
        fire_effective = (
            discrete_actions[:, BEES_WEAPON_SLOTS]
            != BEES_HEALING_SPECIAL_ACTION
        ).to(discrete_activity.dtype)
    fire_mask_end = BEES_WEAPON_SLOTS * 2
    slot_activity = (
        action_masks[:, 1:fire_mask_end:2] > 0.5
    ).to(discrete_activity.dtype)
    if fire_effective is not None:
        slot_activity = slot_activity * fire_effective.unsqueeze(1)
    discrete_activity[:, :BEES_WEAPON_SLOTS] = slot_activity

    special_start = sum(BEES_DISCRETE_BRANCHES[:-1])
    special_end = special_start + BEES_DISCRETE_BRANCHES[-1]
    discrete_activity[:, BEES_WEAPON_SLOTS] = (
        torch.sum(action_masks[:, special_start + 1:special_end], dim=1) > 0.5
    ).to(discrete_activity.dtype)
    dimension_mask = torch.empty(
        (action_masks.shape[0], action_spec.continuous_size + action_spec.discrete_size),
        dtype=continuous_activity.dtype,
        device=continuous_activity.device,
    )
    dimension_mask[:, :action_spec.continuous_size].copy_(continuous_activity)
    dimension_mask[:, action_spec.continuous_size:].copy_(discrete_activity)
    return dimension_mask


_NATIVE_DEVICE = None


def configure_native_device(device, *, threads=None):
    """Set the learner's device before creating any modules or worker threads."""
    import torch

    if threads is None:
        from bees_cpu_budget import default_native_torch_threads
        threads = default_native_torch_threads()
    torch.set_num_threads(threads)
    global _NATIVE_DEVICE
    _NATIVE_DEVICE = torch.device(device)
    torch.set_default_dtype(torch.float32)
    torch.set_default_device(_NATIVE_DEVICE if _NATIVE_DEVICE.type == "cuda" else None)
    return _NATIVE_DEVICE


def default_device():
    if _NATIVE_DEVICE is not None:
        return _NATIVE_DEVICE
    # Legacy callers may already have selected a device through ML-Agents.
    # Reuse that selection when present without importing its trainer stack
    # into native-only processes.
    import sys

    legacy = sys.modules.get("mlagents.torch_utils")
    if legacy is not None:
        return legacy.default_device()
    import torch

    return torch.device("cuda" if torch.cuda.is_available() else "cpu")
