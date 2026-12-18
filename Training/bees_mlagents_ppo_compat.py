"""Narrow compatibility fixes and exploration guardrails for Bees PPO/MA-POCA training."""

from __future__ import annotations

import faulthandler
import json
import math
import os
import shutil
import subprocess
import sys
import threading
import time
from bees_learner_stall_diagnostics import learner_stage
from bees_poca_device_exchange import transfer_tensor, copy_tensor
from bees_wan_transport import (
    CollectorObservation, TypedActionField, TypedObservationField,
    materialize_poca_trajectory, restore_typed_buffer_fields,
)
from dataclasses import dataclass
from typing import Callable, Optional


VALUE_KEY_PROBE = "__bees_value_key_probe__"
MAX_CONTINUOUS_SIGMA = 1.5
BEES_MOVEMENT_CONTINUOUS_ACTIONS = 2
BEES_WEAPON_SLOTS = 5
BEES_WEAPON_AIM_ACTIONS_PER_SLOT = 1
BEES_COMMUNICATION_CONTINUOUS_ACTIONS = 4
BEES_CONTINUOUS_ACTIONS = (
    BEES_MOVEMENT_CONTINUOUS_ACTIONS
    + BEES_WEAPON_SLOTS * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
    + BEES_COMMUNICATION_CONTINUOUS_ACTIONS
)
BEES_AIM_CHANGE_BRANCH_START = BEES_WEAPON_SLOTS
BEES_SPECIAL_BRANCH = 2 * BEES_WEAPON_SLOTS
BEES_DISCRETE_BRANCHES = (2,) * BEES_SPECIAL_BRANCH + (5,)
BEES_OBSERVATION_SIZE = 7743
BEES_SELF_SHIP_TYPE_INDEX = 1
BEES_SELF_IS_MOBILE_INDEX = 16
BEES_CAPABILITY_START = 25
BEES_CAPABILITY_SPECIAL_PHASE_INDEX = BEES_CAPABILITY_START + 4
BEES_BARGE_SHIP_TYPE_SCALAR = -1.0 / 23.0
BEES_HEALING_SPECIAL_ACTION = 3
ACTION_ENTROPY_EPSILON = 1e-7
ENTROPY_GROUPS = ("movement", "aiming", "firing", "special_abilities", "communication")


def _load_action_group_entropy():
    """Read immutable per-job absolute coefficients, not multipliers of beta."""
    raw = os.environ.get("BEES_ACTION_GROUP_ENTROPY")
    if raw is None:
        return None
    values = json.loads(raw)
    if (not isinstance(values, dict) or set(values) != set(ENTROPY_GROUPS)
            or any(type(value) not in (int, float) or not math.isfinite(value)
                   or not 0 <= value <= 0.5 for value in values.values())):
        raise ValueError("Invalid Bees action-group entropy coefficients.")
    return values


_ACTION_GROUP_ENTROPY = _load_action_group_entropy()


def _entropy_loss_scale(beta):
    return beta if _ACTION_GROUP_ENTROPY is None else 1.0


def _entropy_coefficient_stats(beta):
    if _ACTION_GROUP_ENTROPY is None:
        return {"Policy/Beta": beta}
    return {"Policy/Beta/" + group: value
            for group, value in _ACTION_GROUP_ENTROPY.items()}


POCA_ENCODER_CHUNK_ROWS = 2048
POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES = 2048
POCA_TRAJECTORY_TIMING_REPORT_SECONDS = 30.0
# A normal optimizer update is measured in seconds. A ten-minute incomplete update
# means its mutable CUDA/optimizer state cannot safely be checkpointed or cancelled.
POCA_ASYNC_UPDATE_DEADLINE_SECONDS = 600.0
POCA_PACKED_GROUP_CACHE_MAX_BYTES = 8 * 1024 * 1024 * 1024
POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES = 6 * 1024 * 1024 * 1024
POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS = 512
POCA_GPU_CACHE_MIN_RESERVE_BYTES = 2 * 1024 * 1024 * 1024
POCA_GPU_CACHE_RESERVE_FRACTION = 0.30
# Limit outstanding full-width group minibatches rather than creating a
# host-sized pool for every optimizer update.
POCA_CPU_PREPARE_MAX_WORKERS = 4
POCA_DEDUP_MIN_SAVED_ROWS = 8
POCA_HARDWARE_SAMPLE_SECONDS = 2.0
POCA_VARIABILITY_HISTORY_LIMIT = 64
POCA_PROFILE_WAIT_MINIBATCHES = 2
POCA_PROFILE_WARMUP_MINIBATCHES = 1
POCA_PROFILE_ACTIVE_MINIBATCHES = 6
POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS = 32
_POCA_VARIABILITY_HISTORY = []


@dataclass(frozen=True)
class PocaLearnerOptimizationOptions:
    """Opt-in learner execution experiments; all preserve the logical PPO minibatch."""

    sync_cleanup: bool = False
    stream_shards: int = 1
    minibatch_prefetch: bool = False
    critic_baseline_overlap: bool = False
    cuda_graphs: bool = False
    graph_eager_diagnostic: bool = False
    profile_once: bool = False
    detailed_diagnostics: bool = False

    @property
    def diagnostics_enabled(self) -> bool:
        return self.detailed_diagnostics or self.profile_once

    @property
    def effective_sync_cleanup(self) -> bool:
        return bool(
            self.sync_cleanup
            or self.stream_shards > 1
            or self.critic_baseline_overlap
            or self.cuda_graphs
        )


_POCA_OPTIMIZATIONS = PocaLearnerOptimizationOptions()


def configure_poca_learner_optimizations(
    *,
    sync_cleanup: bool = False,
    stream_shards: int = 1,
    minibatch_prefetch: bool = False,
    critic_baseline_overlap: bool = False,
    cuda_graphs: bool = False,
    graph_eager_diagnostic: bool = False,
    profile_once: bool = False,
    detailed_diagnostics: bool = False,
) -> PocaLearnerOptimizationOptions:
    """Configure experimental execution optimizations before trainer construction."""

    global _POCA_OPTIMIZATIONS
    shards = int(stream_shards)
    if shards not in (1, 2, 4):
        raise ValueError("POCA stream_shards must be one of 1, 2, or 4.")
    _POCA_OPTIMIZATIONS = PocaLearnerOptimizationOptions(
        sync_cleanup=bool(sync_cleanup),
        stream_shards=shards,
        minibatch_prefetch=bool(minibatch_prefetch),
        critic_baseline_overlap=bool(critic_baseline_overlap),
        cuda_graphs=bool(cuda_graphs),
        graph_eager_diagnostic=bool(cuda_graphs and graph_eager_diagnostic),
        profile_once=bool(profile_once),
        detailed_diagnostics=bool(detailed_diagnostics),
    )
    return _POCA_OPTIMIZATIONS


def poca_learner_optimization_options() -> PocaLearnerOptimizationOptions:
    return _POCA_OPTIMIZATIONS


_ORIGINAL_GAUSSIAN_FORWARD = None
_ORIGINAL_ACTION_MODEL_FORWARD = None
_ORIGINAL_ACTION_MODEL_EVALUATE = None
_ORIGINAL_PPO_UPDATE = None
_ORIGINAL_POCA_UPDATE = None
_ORIGINAL_POCA_TRAJECTORY_VALUES = None
_ORIGINAL_POCA_UPDATE_POLICY = None
_ORIGINAL_POCA_ADVANCE = None
_ORIGINAL_POCA_SAVE_MODEL = None
_ORIGINAL_POCA_APPEND_UPDATE_BUFFER = None
_ORIGINAL_MULTI_AGENT_FORWARD = None
_ORIGINAL_TRUST_REGION_POLICY_LOSS = None
_ORIGINAL_MASKED_MEAN = None
_ORIGINAL_BC_UPDATE_BATCH = None
_ORIGINAL_BC_LOSS = None
_ORIGINAL_PPO_CREATE_OPTIMIZER = None
_ORIGINAL_PPO_PROCESS_TRAJECTORY = None
_POLICY_DIMENSION_MASK_STATE = threading.local()
_BC_MASK_STATE = threading.local()
_POCA_TIMING_STATE = threading.local()
_POCA_GROUP_BATCH_STATE = threading.local()
_POCA_UPDATE_CACHE_STATE = threading.local()
_POCA_ASYNC_UPDATE_STATE = threading.local()
_POCA_UPDATE_BUSY_LOCK = threading.Lock()
_POCA_PROFILE_LOCK = threading.Lock()
_POCA_PROFILE_CLAIMED = False
_POCA_NSIGHT_CAPTURE_CLAIMED = False
_POCA_NSIGHT_CAPTURE_LOCK = threading.Lock()
_POCA_NSIGHT_STATE = threading.local()
_POCA_UPDATE_BUSY_SECONDS_TOTAL = 0.0
_POCA_TRAJECTORY_TIMING_LOCK = threading.Lock()
_POCA_TRAJECTORY_TIMING = {
    "last_report": 0.0,
    "batches": 0,
    "trajectories": 0,
    "experiences": 0,
    "cohort_experiences": 0,
    "cohort_rejections": {},
    "prepare": 0.0,
    "evaluate": 0.0,
    "complete": 0.0,
    "total": 0.0,
}


def poca_update_busy_seconds_total() -> float:
    """Return cumulative wall time spent inside Bees POCA policy updates."""

    with _POCA_UPDATE_BUSY_LOCK:
        return float(_POCA_UPDATE_BUSY_SECONDS_TOTAL)


def _record_poca_update_busy_seconds(seconds: float) -> None:
    global _POCA_UPDATE_BUSY_SECONDS_TOTAL

    value = max(0.0, float(seconds))
    with _POCA_UPDATE_BUSY_LOCK:
        _POCA_UPDATE_BUSY_SECONDS_TOTAL += value


def _poca_nsight_claim_minibatch() -> bool:
    """Select the first warmed-up minibatch of this learner process."""
    global _POCA_NSIGHT_CAPTURE_CLAIMED
    if os.environ.get("BEES_POCA_NSIGHT_SAMPLE") != "1":
        return False
    from mlagents.torch_utils import torch

    if not torch.cuda.is_available():
        return False
    with _POCA_NSIGHT_CAPTURE_LOCK:
        if _POCA_NSIGHT_CAPTURE_CLAIMED:
            return False
        _POCA_NSIGHT_CAPTURE_CLAIMED = True
        return True


def _poca_nsight_begin(name: str) -> bool:
    """Annotate CUDA work only during the explicitly requested sample."""
    if not getattr(_POCA_NSIGHT_STATE, "active", False):
        return False
    from mlagents.torch_utils import torch

    torch.cuda.nvtx.range_push(name)
    return True


def _poca_nsight_end(active: bool) -> None:
    if active:
        from mlagents.torch_utils import torch

        torch.cuda.nvtx.range_pop()


def _poca_profile_pending() -> bool:
    if not _POCA_OPTIMIZATIONS.profile_once:
        return False
    from bees_hub_live_metrics import completed_ppo_work
    # Initial compilation and library setup are not steady-state PPO costs.
    if completed_ppo_work()["completed_ppo_updates"] < 8:
        return False
    with _POCA_PROFILE_LOCK:
        return not _POCA_PROFILE_CLAIMED


def _start_poca_one_update_profile():
    """Profile a representative slice of exactly one PPO update."""

    global _POCA_PROFILE_CLAIMED
    if not _poca_profile_pending():
        return None
    with _POCA_PROFILE_LOCK:
        if _POCA_PROFILE_CLAIMED:
            return None
        _POCA_PROFILE_CLAIMED = True

    from mlagents.torch_utils import torch

    activities = [torch.profiler.ProfilerActivity.CPU]
    if torch.cuda.is_available():
        activities.append(torch.profiler.ProfilerActivity.CUDA)
    try:
        profiler = torch.profiler.profile(
            activities=activities,
            schedule=torch.profiler.schedule(
                wait=POCA_PROFILE_WAIT_MINIBATCHES,
                warmup=POCA_PROFILE_WARMUP_MINIBATCHES,
                active=POCA_PROFILE_ACTIVE_MINIBATCHES,
                repeat=1,
            ),
            record_shapes=True,
            profile_memory=False,
            with_stack=False,
        )
        profiler.__enter__()
    except Exception as exc:
        print(
            "[Bees PPO profile] could not start; continuing unprofiled: "
            f"{type(exc).__name__}: {exc}",
            flush=True,
        )
        return None
    print(
        "[Bees PPO profile] armed one-update sample "
        f"wait={POCA_PROFILE_WAIT_MINIBATCHES} "
        f"warmup={POCA_PROFILE_WARMUP_MINIBATCHES} "
        f"active={POCA_PROFILE_ACTIVE_MINIBATCHES}",
        flush=True,
    )
    return profiler


def _finish_poca_one_update_profile(profiler) -> None:
    if profiler is None:
        return
    try:
        profiler.__exit__(None, None, None)
        averages = profiler.key_averages(group_by_input_shape=True)
        from mlagents.torch_utils import torch
        report = [
            "[Bees PPO profile] backend: torch=%s hip=%s cuda=%s registration=%s auto_registration=%s" % (
                torch.__version__,torch.version.hip,torch.version.cuda,
                os.environ.get("ROCPROFILER_REGISTER_LIBRARY","unset"),
                os.environ.get("ROCPROFILER_SET_ROCPROFILER_REGISTER_LIBRARY","unset")),
            "[Bees PPO profile] top CUDA operators\n"
            + averages.table(sort_by="self_cuda_time_total", row_limit=30),
            "[Bees PPO profile] top CPU operators\n"
            + averages.table(sort_by="self_cpu_time_total", row_limit=20),
        ]
        # The operator table can aggregate several GPU launches into one
        # CPU operator. Also report the actual device event names from
        # this same capture, without saving an unbounded trace.
        try:
            from mlagents.torch_utils import torch
            kernels = {}
            for event in profiler.events():
                if event.device_type != torch.autograd.DeviceType.CUDA:
                    continue
                duration = event.time_range.elapsed_us()
                total, count = kernels.get(event.name, (0.0, 0))
                kernels[event.name] = (total + duration, count + 1)
            lines = ["[Bees PPO profile] top GPU device events (summed duration; may overlap)",
                     "total_ms    calls    mean_us    event"]
            for name, (total, count) in sorted(
                    kernels.items(), key=lambda item: item[1][0], reverse=True)[:40]:
                lines.append(f"{total/1000:9.3f} {count:8d} {total/count:10.3f}    {name}")
            if not kernels:
                lines.append("No GPU device events available from this capture.")
            report.append("\n".join(lines))
        except Exception as exc:
            report.append(f"[Bees PPO profile] device event summary unavailable: {type(exc).__name__}: {exc}")
        report.append("[Bees PPO profile] sample complete")
        output = "\n\n".join(report) + "\n"
        # Preserve the sample independently of the rotating/category-filtered
        # learner console. The existing job export includes this text file.
        root = os.environ.get("BEES_TRAINING_LOG_DIR")
        if root:
            try:
                from pathlib import Path
                destination = Path(root) / "ppo-operator-profile.txt"
                destination.write_text(output, encoding="utf-8")
            except OSError as exc:
                print(f"[Bees PPO profile] report write failed: {exc}", flush=True)
        print(output, end="", flush=True)
    except Exception as exc:
        print(
            "[Bees PPO profile] reporting failed: "
            f"{type(exc).__name__}: {exc}",
            flush=True,
        )


def _is_bees_action_spec(action_spec) -> bool:
    if action_spec is None or action_spec.continuous_size != BEES_CONTINUOUS_ACTIONS:
        return False
    return tuple(int(size) for size in action_spec.discrete_branches) == BEES_DISCRETE_BRANCHES


def _build_bees_continuous_activity_mask(action_spec, masks, reference, *, out=None):
    """Return 1 for continuous actions that physically exist for each agent sample.

    The first two continuous actions are movement. Each weapon slot reserves
    one circular aim angle. Unity masks its change-aim branch for absent turrets.
    """

    if masks is None or reference is None or not _is_bees_action_spec(action_spec):
        return None
    if masks.ndim != 2 or reference.ndim != 2:
        return None
    if reference.shape[1] != BEES_CONTINUOUS_ACTIONS:
        return None
    if masks.shape[1] < sum(BEES_DISCRETE_BRANCHES):
        return None

    activity = reference.new_ones(reference.shape) if out is None else out.fill_(1)
    fire_mask_end = BEES_WEAPON_SLOTS * 2
    weapon_activity = (
        masks[:, fire_mask_end + 1:2 * fire_mask_end:2] > 0.5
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


def _bees_movement_activity(policy, batch, *, current_observations_cpu=None):
    """Return 1 where the ship can use the policy movement outputs."""

    import numpy as np
    from mlagents.trainers.trajectory import ObsUtil

    if not _is_bees_action_spec(policy.behavior_spec.action_spec):
        return None
    if len(policy.behavior_spec.observation_specs) != 1:
        return None

    if current_observations_cpu is None:
        observations = ObsUtil.from_buffer(batch, 1)
        raw = np.asarray(observations[0].to_ndarray(), dtype=np.float32)
    else:
        if current_observations_cpu.device.type != "cpu":
            raise ValueError("Movement activity source must be a CPU tensor.")
        raw = current_observations_cpu.numpy()
    if raw.ndim != 2 or raw.shape[1] != BEES_OBSERVATION_SIZE:
        return None

    mobile = raw[:, BEES_SELF_IS_MOBILE_INDEX] > 0.5
    # Barge charge phases 1-3 all lock ordinary movement orders. The charge phase
    # is already part of the frozen capability observation, so this requires no ABI change.
    is_barge = np.isclose(
        raw[:, BEES_SELF_SHIP_TYPE_INDEX],
        BEES_BARGE_SHIP_TYPE_SCALAR,
        rtol=0.0,
        atol=1.0e-5,
    )
    barge_charge_active = (
        is_barge
        & (raw[:, BEES_CAPABILITY_SPECIAL_PHASE_INDEX] > 1.0e-6)
    )
    return (mobile & ~barge_charge_active).astype(np.float32)


def _bees_bc_weapon_activity(policy, mini_batch):
    """Return per-sample turret activity from the frozen self-weapon observation slots."""

    import numpy as np
    from mlagents.trainers.trajectory import ObsUtil
    from bees_mlagents_structured_policy import (
        BEES_OBSERVATION_SIZE,
        SELF_WEAPON_SIZE,
        SELF_WEAPON_START,
        RESERVED_START,
    )

    if not _is_bees_action_spec(policy.behavior_spec.action_spec):
        return None
    if len(policy.behavior_spec.observation_specs) != 1:
        return None

    observations = ObsUtil.from_buffer(mini_batch, 1)
    raw = np.asarray(observations[0].to_ndarray(), dtype=np.float32)
    if raw.ndim != 2 or raw.shape[1] != BEES_OBSERVATION_SIZE:
        return None

    # SelfWeaponObservation index 10 is the explicit "is turret" flag. Only turrets
    # have aim/fire actions; other weapon objects occupying a slot must remain inactive.
    activity = np.zeros((raw.shape[0], BEES_WEAPON_SLOTS), dtype=np.float32)
    for slot in range(BEES_WEAPON_SLOTS):
        turret_index = SELF_WEAPON_START + slot * SELF_WEAPON_SIZE + 10
        activity[:, slot] = (raw[:, turret_index] > 0.5).astype(np.float32)
    command = raw[:, RESERVED_START:RESERVED_START+3*BEES_WEAPON_SLOTS].reshape(-1, BEES_WEAPON_SLOTS, 3)
    independent = activity * (np.sum(command[:, :, :2] ** 2, axis=2) > 0.5)
    return (activity, independent)


def _bees_masked_behavioral_cloning_loss(
    policy,
    selected_actions,
    log_probs,
    expert_actions,
    weapon_activity,
    movement_activity=None,
):
    """BC loss that excludes movement/weapon actions with no physical effect."""

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.utils import ModelUtils

    action_spec = policy.behavior_spec.action_spec
    if weapon_activity is None or not _is_bees_action_spec(action_spec):
        return None

    reference = (
        selected_actions.continuous_tensor
        if action_spec.continuous_size > 0
        else log_probs.all_discrete_tensor
    )
    fire_activity, aim_activity = weapon_activity if isinstance(weapon_activity, tuple) else (weapon_activity, weapon_activity)
    activity = torch.as_tensor(fire_activity, dtype=reference.dtype, device=reference.device)
    aim_activity = torch.as_tensor(aim_activity, dtype=reference.dtype, device=reference.device)

    loss = reference.new_tensor(0.0)
    if action_spec.continuous_size > 0:
        continuous_mask = torch.ones_like(selected_actions.continuous_tensor)
        if movement_activity is not None:
            movement = torch.as_tensor(
                movement_activity,
                dtype=reference.dtype,
                device=reference.device,
            )
            if movement.shape[0] == continuous_mask.shape[0]:
                continuous_mask[:, :BEES_MOVEMENT_CONTINUOUS_ACTIONS] = (
                    movement.unsqueeze(1)
                )
        for slot in range(BEES_WEAPON_SLOTS):
            aim_start = (
                BEES_MOVEMENT_CONTINUOUS_ACTIONS
                + slot * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
            )
            continuous_mask[
                :,
                aim_start : aim_start + BEES_WEAPON_AIM_ACTIONS_PER_SLOT,
            ] = aim_activity[:, slot : slot + 1] * expert_actions.discrete_tensor[:, BEES_AIM_CHANGE_BRANCH_START+slot:BEES_AIM_CHANGE_BRANCH_START+slot+1]

        # Passive Human/HiveMind recorders have no communication control surface and
        # intentionally leave these RL-private channels at zero. Zero is not an expert
        # message, so never use demonstration loss to suppress emergent communication.
        communication_start = (
            BEES_MOVEMENT_CONTINUOUS_ACTIONS
            + BEES_WEAPON_SLOTS * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
        )
        continuous_mask[
            :,
            communication_start :
            communication_start + BEES_COMMUNICATION_CONTINUOUS_ACTIONS,
        ] = 0.0

        squared_error = (
            selected_actions.continuous_tensor - expert_actions.continuous_tensor
        ) ** 2
        # Expert angles are normalized Unity actions; learner samples are raw
        # ML-Agents actions. Compare modulo one turn instead of across its seam.
        aim_begin = BEES_MOVEMENT_CONTINUOUS_ACTIONS
        aim_end = aim_begin + BEES_WEAPON_SLOTS
        aim_delta = selected_actions.continuous_tensor[:, aim_begin:aim_end] / 3.0 - expert_actions.continuous_tensor[:, aim_begin:aim_end]
        aim_delta = aim_delta - 2.0 * torch.floor((aim_delta + 1.0) * 0.5)
        squared_error = torch.cat((squared_error[:, :aim_begin], aim_delta.square(), squared_error[:, aim_end:]), dim=1)
        loss = loss + (squared_error * continuous_mask).sum() / torch.clamp(
            continuous_mask.sum(),
            min=1.0,
        )

    if action_spec.discrete_size > 0:
        one_hot_expert_actions = ModelUtils.actions_to_onehot(
            expert_actions.discrete_tensor,
            action_spec.discrete_branches,
        )
        log_prob_branches = ModelUtils.break_into_branches(
            log_probs.all_discrete_tensor,
            action_spec.discrete_branches,
        )
        branch_losses = []
        expert_special = expert_actions.discrete_tensor[:, BEES_SPECIAL_BRANCH]
        fire_effective = (
            expert_special != BEES_HEALING_SPECIAL_ACTION
        ).to(reference.dtype)
        for branch_index, (log_prob_branch, expert_branch) in enumerate(
            zip(log_prob_branches, one_hot_expert_actions)
        ):
            per_sample = torch.sum(
                -torch.nn.functional.log_softmax(log_prob_branch, dim=1)
                * expert_branch,
                dim=1,
            )
            if branch_index < BEES_WEAPON_SLOTS:
                branch_activity = (
                    activity[:, branch_index] * fire_effective
                )
                active_count = branch_activity.sum()
                if float(active_count.detach().cpu().item()) <= 0.0:
                    continue
                branch_losses.append(
                    (per_sample * branch_activity).sum()
                    / torch.clamp(active_count, min=1.0)
                )
            elif branch_index < BEES_SPECIAL_BRANCH:
                branch_activity = aim_activity[:, branch_index - BEES_AIM_CHANGE_BRANCH_START]
                active_count = branch_activity.sum()
                if float(active_count.detach().cpu().item()) <= 0.0:
                    continue
                branch_losses.append((per_sample * branch_activity).sum() / torch.clamp(active_count, min=1.0))
            else:
                # Ordinary passive demonstrations intentionally write NoSpecialAction.
                # ML-Agents 1.1.0 demo buffers do not preserve action masks, so the
                # authoritative signal is the nonzero action itself: only explicit
                # capability-event demonstrations supervise this branch.
                special = (
                    expert_special != 0
                ).to(per_sample.dtype)
                active_count = special.sum()
                if float(active_count.detach().cpu().item()) <= 0.0:
                    continue
                branch_losses.append(
                    (per_sample * special).sum()
                    / torch.clamp(active_count, min=1.0)
                )

        if branch_losses:
            loss = loss + torch.mean(torch.stack(branch_losses))

    return loss


def _poca_actor_stats(actor, *args, **kwargs):
    """Collect unweighted entropy alongside the entropy used by the loss."""
    from mlagents.torch_utils import torch
    previous = getattr(_POLICY_DIMENSION_MASK_STATE, "report_entropy", False)
    _POLICY_DIMENSION_MASK_STATE.report_entropy = True
    try:
        result = actor.get_stats(*args, **kwargs)
        # Unpatched actors (e.g. external test fixtures) already return raw entropy.
        entropy = result["entropy"]
        if entropy.ndim == 1:
            if _ACTION_GROUP_ENTROPY is not None:
                raise RuntimeError("POCA actor did not supply separate unweighted entropy.")
            result["entropy"] = torch.stack((entropy, entropy.detach()), dim=1)
        return result
    finally:
        _POLICY_DIMENSION_MASK_STATE.report_entropy = previous


def _masked_action_log_probs_and_entropy(action_model, actions, dists, masks,
                                         *, entropy_coefficients=None,
                                         report_entropy=False):
    """Mirror ML-Agents 1.1.0 action statistics while excluding nonexistent aim slots."""

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.action_log_probs import ActionLogProbs

    if masks is None and _is_bees_action_spec(action_model.action_spec):
        masks = actions.continuous_tensor.new_ones((actions.continuous_tensor.shape[0], sum(BEES_DISCRETE_BRANCHES)))
    if entropy_coefficients is not None and not _is_bees_action_spec(action_model.action_spec):
        raise ValueError("Action-group entropy requires the Bees v27 action schema.")
    entropies = []
    collect_groups = report_entropy and _is_bees_action_spec(action_model.action_spec)
    raw_entropies = [] if report_entropy and (collect_groups or entropy_coefficients is not None) else None
    continuous_log_prob = None
    discrete_log_probs = None
    all_discrete_log_probs = None

    if dists.continuous is not None:
        from mlagents.trainers.torch_entities.distributions import GaussianDistInstance, EPSILON

        gaussian = type(dists.continuous) is GaussianDistInstance
        dist = dists.continuous
        circular = hasattr(dist, "entropy_per_dimension") and _is_bees_action_spec(action_model.action_spec)
        # Both supported Bees distributions already have the action
        # shape/device. Do not run a reference log-density computation
        # before deciding whether the fused statistics kernel is eligible.
        if not gaussian and not circular:
            continuous_log_prob = dist.log_prob(actions.continuous_tensor)
        activity = _build_bees_continuous_activity_mask(
            action_model.action_spec, masks,
            dist.mean if gaussian else (actions.continuous_tensor if circular else continuous_log_prob),
        )
        entropy_activity = activity
        if circular and activity is not None:
            # Marginalize angles when retain is selected; entropy uses expected
            # gate activity rather than the observed categorical action.
            start = BEES_MOVEMENT_CONTINUOUS_ACTIONS
            end = start + BEES_WEAPON_SLOTS
            # ML-Agents samples categorical branches as [rows, 1, branches],
            # while AgentAction.from_buffer supplies [rows, branches].
            discrete = actions.discrete_tensor.reshape(
                actions.continuous_tensor.shape[0], len(BEES_DISCRETE_BRANCHES)
            )
            changed = discrete[:, BEES_AIM_CHANGE_BRANCH_START:BEES_SPECIAL_BRANCH]
            activity = torch.cat((activity[:, :start], activity[:, start:end] * changed,
                                  activity[:, end:]), dim=1)
            binary_probs = getattr(dists.discrete[0], "batched_probs", None)
            p_change = (binary_probs[:, BEES_AIM_CHANGE_BRANCH_START:BEES_SPECIAL_BRANCH, 1]
                        if binary_probs is not None else
                        torch.stack([d.probs[:, 1] for d in
                                     dists.discrete[BEES_AIM_CHANGE_BRANCH_START:BEES_SPECIAL_BRANCH]], dim=1))
            entropy_activity = torch.cat((entropy_activity[:, :start],
                                          entropy_activity[:, start:end] * p_change,
                                          entropy_activity[:, end:]), dim=1)
            # Sample conditional precision from the existing bounded fixed-weight
            # policy-lag probe, not from variation across unrelated decisions.
            if getattr(_POCA_UPDATE_CACHE_STATE, 'policy_lag_probe', False):
                with torch.no_grad():
                    slots = (masks[:, 2*BEES_AIM_CHANGE_BRANCH_START+1:2*BEES_SPECIAL_BRANCH:2] > 0.5)
                    variance = dist.aim.circular_variance()
                    count = int(slots.sum().cpu())
                    _POCA_UPDATE_CACHE_STATE.aim_probe = ({
                        'aim_circular_variance': float(variance[slots].mean().cpu()),
                        'aim_change_probability': float(p_change[slots].mean().cpu()),
                        'aim_probe_slots': count,
                    } if count else {})
        policy_dimension_mask = getattr(
            _POLICY_DIMENSION_MASK_STATE,
            "mask",
            None,
        )
        if (
            activity is not None
            and policy_dimension_mask is not None
            and policy_dimension_mask.shape[0] == activity.shape[0]
            and policy_dimension_mask.shape[1] >= BEES_CONTINUOUS_ACTIONS
        ):
            dimension_activity = policy_dimension_mask[:, :BEES_CONTINUOUS_ACTIONS].to(activity.dtype)
            activity = activity * dimension_activity
            if circular:
                # The PPO mask includes the realized retain/change selection.
                # Do not apply that selection to the expected angular entropy.
                entropy_activity = torch.cat((entropy_activity[:, :start] * dimension_activity[:, :start],
                                              entropy_activity[:, start:end],
                                              entropy_activity[:, end:] * dimension_activity[:, end:]), dim=1)
            else:
                entropy_activity = activity
        if activity is None:
            if entropy_coefficients is not None:
                raise ValueError("Action-group entropy requires valid Bees action masks.")
            if gaussian or circular:
                continuous_log_prob = dist.log_prob(actions.continuous_tensor)
            entropies.append(dist.entropy())
        else:
            fused = None
            if gaussian and EPSILON == ACTION_ENTROPY_EPSILON:
                from bees_poca_fused_losses import gaussian_stats
                fused = gaussian_stats(dist.mean, dist.std, actions.continuous_tensor,
                                       activity, EPSILON)
            elif circular and EPSILON == ACTION_ENTROPY_EPSILON:
                from bees_poca_fused_losses import mixed_continuous_stats
                fused = mixed_continuous_stats(dist, actions.continuous_tensor,
                                               activity, entropy_activity, EPSILON)
            if fused is not None:
                continuous_log_prob, active_entropy = fused
            elif circular:
                continuous_log_prob = dist.log_prob(actions.continuous_tensor) * activity
                active_entropy = dist.entropy_per_dimension() * entropy_activity
            else:
                variance = dist.std**2
                if gaussian:
                    # Same epsilon, ordering and Gaussian formula as the
                    # pinned vendor; reuse variance for both statistics.
                    continuous_log_prob = (
                        -((actions.continuous_tensor-dist.mean)**2)/(2*variance+EPSILON)
                        - torch.log(dist.std+EPSILON) - math.log(math.sqrt(2*math.pi))
                    )
                continuous_log_prob = continuous_log_prob * activity
                active_entropy = (0.5 * torch.log(
                    2 * math.pi * math.e * variance + ACTION_ENTROPY_EPSILON
                )) * activity
            if raw_entropies is not None:
                raw_entropies.append(active_entropy.detach() if collect_groups else
                                     active_entropy.detach().sum(dim=1, keepdim=True))
            if entropy_coefficients is not None:
                aim_start = BEES_MOVEMENT_CONTINUOUS_ACTIONS
                comm_start = BEES_CONTINUOUS_ACTIONS - BEES_COMMUNICATION_CONTINUOUS_ACTIONS
                entropies.extend((
                    active_entropy[:, :aim_start].sum(dim=1, keepdim=True)
                    * entropy_coefficients["movement"],
                    active_entropy[:, aim_start:comm_start].sum(dim=1, keepdim=True)
                    * entropy_coefficients["aiming"],
                    active_entropy[:, comm_start:].sum(dim=1, keepdim=True)
                    * entropy_coefficients["communication"],
                ))
            else:
                entropies.append(active_entropy.sum(dim=1, keepdim=True))

    if dists.discrete is not None:
        discrete_log_probs = []
        all_discrete_log_probs = []
        policy_dimension_mask = getattr(
            _POLICY_DIMENSION_MASK_STATE,
            "mask",
            None,
        )
        first_branch = 0
        # The ten weapon fire/aim-change decisions share width two. For the Bees
        # structured head they already share one batched softmax tensor.
        # Keep the generic path for other behaviors and ordinary distributions.
        if (_is_bees_action_spec(action_model.action_spec)
                and len(dists.discrete) == len(BEES_DISCRETE_BRANCHES)
                and len(actions.discrete_list) == len(BEES_DISCRETE_BRANCHES)):
            fire_probs = getattr(dists.discrete[0], "batched_probs", None)
            if (fire_probs is not None
                    and fire_probs.ndim == 3
                    and fire_probs.shape[1:] == (BEES_SPECIAL_BRANCH, 2)
                    and all(getattr(dist, "batched_probs", None) is fire_probs
                            and getattr(dist, "slot", None) == slot
                            for slot,dist in enumerate(dists.discrete[:BEES_SPECIAL_BRANCH]))):
                fire_actions = torch.stack(
                    [action.reshape(-1) for action in actions.discrete_list[:BEES_SPECIAL_BRANCH]], dim=1
                ).long()
                special_probs = dists.discrete[-1].probs
                # One pointwise log/product for all 25 categorical
                # probabilities. Gather each branch separately so invalid
                # action IDs retain their original bounds checks.
                combined_stats = (fire_probs.device.type == "cuda"
                                  and special_probs.shape == (fire_probs.shape[0], 5)
                                  and special_probs.dtype == fire_probs.dtype
                                  and special_probs.device == fire_probs.device)
                if combined_stats:
                    from bees_poca_fused_losses import categorical_stats
                    fused = categorical_stats(fire_probs, special_probs, ACTION_ENTROPY_EPSILON)
                    if fused is not None:
                        logs, branch_entropy = fused
                        fire_entropy = branch_entropy[:, :BEES_SPECIAL_BRANCH]
                        special_entropy = branch_entropy[:, BEES_SPECIAL_BRANCH:]
                    else:
                        probs = torch.cat((fire_probs.flatten(1), special_probs), dim=1)
                        logs = torch.log(probs + ACTION_ENTROPY_EPSILON)
                        products = probs * logs
                        fire_entropy = -products[:, :2 * BEES_SPECIAL_BRANCH].reshape_as(fire_probs).sum(dim=2)
                        special_entropy = -products[:, 2 * BEES_SPECIAL_BRANCH:].sum(dim=1, keepdim=True)
                    fire_log_probs = logs[:, :2 * BEES_SPECIAL_BRANCH].reshape_as(fire_probs)
                    special_logs = logs[:, 2 * BEES_SPECIAL_BRANCH:]
                else:
                    fire_log_probs = torch.log(fire_probs + ACTION_ENTROPY_EPSILON)
                    fire_entropy = -(fire_probs * fire_log_probs).sum(dim=2)
                selected = fire_log_probs.gather(2, fire_actions.unsqueeze(2)).squeeze(2)
                discrete_log_probs.extend(selected.unbind(dim=1))
                all_discrete_log_probs.extend(fire_log_probs.unbind(dim=1))
                if (policy_dimension_mask is not None
                        and policy_dimension_mask.shape[0] == fire_entropy.shape[0]
                        and policy_dimension_mask.shape[1]
                        >= BEES_CONTINUOUS_ACTIONS + action_model.action_spec.discrete_size):
                    fire_entropy = fire_entropy * policy_dimension_mask[
                        :, BEES_CONTINUOUS_ACTIONS:BEES_CONTINUOUS_ACTIONS+BEES_SPECIAL_BRANCH
                    ].to(fire_entropy.dtype)
                if raw_entropies is not None:
                    raw_entropies.append(fire_entropy.detach())
                if entropy_coefficients is not None:
                    fire_entropy = torch.cat((
                        fire_entropy[:, :BEES_AIM_CHANGE_BRANCH_START] * entropy_coefficients["firing"],
                        fire_entropy[:, BEES_AIM_CHANGE_BRANCH_START:] * entropy_coefficients["aiming"],
                    ), dim=1)
                # Keep each branch's contribution and ordering unchanged.
                entropies.append(fire_entropy)
                first_branch = BEES_SPECIAL_BRANCH
                if combined_stats:
                    special_action = actions.discrete_list[-1].reshape(-1, 1).long()
                    discrete_log_probs.append(special_logs.gather(1, special_action).squeeze(1))
                    all_discrete_log_probs.append(special_logs)
                    if (policy_dimension_mask is not None
                            and policy_dimension_mask.shape[0] == special_entropy.shape[0]
                            and policy_dimension_mask.shape[1]
                            >= BEES_CONTINUOUS_ACTIONS + action_model.action_spec.discrete_size):
                        special_entropy = special_entropy * policy_dimension_mask[
                            :, BEES_CONTINUOUS_ACTIONS+BEES_SPECIAL_BRANCH:
                               BEES_CONTINUOUS_ACTIONS+BEES_SPECIAL_BRANCH+1
                        ].to(special_entropy.dtype)
                    if raw_entropies is not None:
                        raw_entropies.append(special_entropy.detach())
                    if entropy_coefficients is not None:
                        special_entropy = special_entropy * entropy_coefficients["special_abilities"]
                    entropies.append(special_entropy)
                    first_branch = len(BEES_DISCRETE_BRANCHES)
        for branch_index in range(first_branch, min(len(actions.discrete_list), len(dists.discrete))):
            discrete_action = actions.discrete_list[branch_index]
            discrete_dist = dists.discrete[branch_index]
            # ML-Agents 1.1.0 CategoricalDistInstance.log_prob() constructs a
            # batch-by-batch advanced-indexing temporary before taking its diagonal.
            # Gather directly from the already-normalized branch probabilities and
            # reuse the same log tensor for selected log-prob, entropy, and PPO state.
            all_log_prob = torch.log(
                discrete_dist.probs + ACTION_ENTROPY_EPSILON
            )
            selected_log_prob = torch.gather(
                all_log_prob,
                1,
                discrete_action.reshape(-1, 1).long(),
            ).squeeze(1)
            discrete_log_probs.append(selected_log_prob)
            all_discrete_log_probs.append(all_log_prob)
            branch_entropy = -torch.sum(
                discrete_dist.probs * all_log_prob,
                dim=1,
                keepdim=True,
            )
            if (
                policy_dimension_mask is not None
                and policy_dimension_mask.shape[0] == branch_entropy.shape[0]
                and policy_dimension_mask.shape[1]
                >= BEES_CONTINUOUS_ACTIONS + action_model.action_spec.discrete_size
            ):
                branch_activity = policy_dimension_mask[
                    :,
                    BEES_CONTINUOUS_ACTIONS + branch_index,
                ].to(branch_entropy.dtype)
                branch_entropy = branch_entropy * branch_activity.unsqueeze(1)
            if raw_entropies is not None:
                raw_entropies.append(branch_entropy.detach())
            if entropy_coefficients is not None:
                group = ("firing" if branch_index < BEES_AIM_CHANGE_BRANCH_START else
                         "aiming" if branch_index < BEES_SPECIAL_BRANCH else "special_abilities")
                branch_entropy = branch_entropy * entropy_coefficients[group]
            entropies.append(branch_entropy)

    action_log_probs = ActionLogProbs(
        continuous_log_prob,
        discrete_log_probs,
        all_discrete_log_probs,
    )
    entropy_sum = torch.sum(torch.cat(entropies, dim=1), dim=1)
    if report_entropy:
        raw_parts = torch.cat(raw_entropies, dim=1) if raw_entropies else None
        raw = (entropy_sum.detach() if entropy_coefficients is None or raw_parts is None
               else raw_parts.sum(dim=1))
        entropy_sum = torch.stack((entropy_sum, raw), dim=1)
        if (collect_groups and raw_parts is not None and
                raw_parts.shape[1] == BEES_CONTINUOUS_ACTIONS + len(BEES_DISCRETE_BRANCHES)):
            aim_start = BEES_MOVEMENT_CONTINUOUS_ACTIONS
            comm_start = BEES_CONTINUOUS_ACTIONS - BEES_COMMUNICATION_CONTINUOUS_ACTIONS
            fire_start = BEES_CONTINUOUS_ACTIONS
            gate_start = fire_start + BEES_AIM_CHANGE_BRANCH_START
            special = fire_start + BEES_SPECIAL_BRANCH
            # Unweighted joint entropy: aim includes the retain/change gate
            # and expected active angular entropy, not the sampled angle alone.
            groups = torch.stack((
                raw_parts[:, :aim_start].sum(dim=1),
                raw_parts[:, aim_start:comm_start].sum(dim=1) +
                    raw_parts[:, gate_start:special].sum(dim=1),
                raw_parts[:, fire_start:gate_start].sum(dim=1),
                raw_parts[:, special],
                raw_parts[:, comm_start:fire_start].sum(dim=1),
            ), dim=1)
            entropy_sum = torch.cat((entropy_sum, groups), dim=1)
    return action_log_probs, entropy_sum


def _poca_entropy_statistics(entropy, masks, *, include_objective=False):
    """Reduce detached statistics and optionally share the objective row mass."""
    from mlagents.torch_utils import torch

    original_masks = masks
    values = entropy[:, 1:].detach()
    sample_weights = getattr(_POLICY_DIMENSION_MASK_STATE, "sample_weights", None)
    if sample_weights is not None and sample_weights.shape[0] == masks.shape[0]:
        masks = masks.to(sample_weights.dtype) * sample_weights
    masks = masks.to(values.device)
    mass = getattr(_POLICY_DIMENSION_MASK_STATE, "global_mean_mass", None)
    if mass is None:
        mass = masks.sum(dtype=torch.float32)
    denominator = torch.clamp(mass, min=1.0)
    stats = tuple(((values * masks.unsqueeze(1)).sum(dim=0) /
                   denominator).unbind())
    if not include_objective:
        return stats
    # Match weighted_masked_mean's ordinary FP32 row-vector path exactly.
    # Reporting stays detached; only the objective column receives gradients.
    if (entropy.dtype == torch.float32 and masks.ndim == 1
            and masks.numel() == entropy.shape[0]
            and masks.dtype in (torch.bool, torch.float32)):
        mean = (entropy[:, 0] * masks).sum() / denominator
    else:
        from mlagents.trainers.torch_entities.utils import ModelUtils
        mean = ModelUtils.masked_mean(entropy[:, 0], original_masks)
    return mean, stats


def _poca_entropy_stat_dict(stats, *, clone=False, scalar=False):
    names = ("Policy/Entropy", *("Policy/Entropy/" + group for group in ENTROPY_GROUPS))
    return {name: (value.item() if scalar else
                   value.detach().clone() if clone else value.detach())
            for name, value in zip(names, stats)}


def _build_bees_policy_dimension_mask(
    action_spec,
    action_masks,
    movement_activity=None,
    discrete_actions=None,
    communication_activity=None,
    *,
    out=None,
):
    """Build PPO loss weights directly in their final numerical storage."""

    from mlagents.torch_utils import torch

    if (action_masks is None or not _is_bees_action_spec(action_spec)
            or action_masks.ndim!=2 or action_masks.shape[1]<sum(BEES_DISCRETE_BRANCHES)):
        return None
    shape = (action_masks.shape[0], action_spec.continuous_size+action_spec.discrete_size)
    result = action_masks.new_empty(shape) if out is None else out
    if (result.shape!=shape or result.dtype!=action_masks.dtype
            or result.device!=action_masks.device):
        raise ValueError("Policy dimension mask destination does not match its source.")
    continuous = result[:,:action_spec.continuous_size]
    continuous_activity = _build_bees_continuous_activity_mask(
        action_spec, action_masks, continuous, out=continuous,
    )
    if continuous_activity is None:
        return None
    if (
        movement_activity is not None
        and movement_activity.shape[0] == continuous_activity.shape[0]
    ):
        continuous_activity[:, :BEES_MOVEMENT_CONTINUOUS_ACTIONS] = (
            movement_activity.to(
                dtype=continuous_activity.dtype,
                device=continuous_activity.device,
            ).unsqueeze(1)
        )
    if (
        communication_activity is not None
        and communication_activity.shape[0] == continuous_activity.shape[0]
    ):
        communication_start = (
            BEES_MOVEMENT_CONTINUOUS_ACTIONS
            + BEES_WEAPON_SLOTS * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
        )
        continuous_activity[
            :,
            communication_start :
            communication_start + BEES_COMMUNICATION_CONTINUOUS_ACTIONS,
        ] = communication_activity.to(
            dtype=continuous_activity.dtype,
            device=continuous_activity.device,
        ).unsqueeze(1)

    # A masked fire branch has only "cease" available, so its selected log-probability
    # is effectively constant and has zero gradient. Exclude it from the loss denominator
    # as well; otherwise ships with fewer turrets receive systematically smaller updates.
    discrete_activity = result[:,action_spec.continuous_size:].fill_(1)
    fire_effective = None
    if (
        discrete_actions is not None
        and discrete_actions.ndim == 2
        and discrete_actions.shape[0] == action_masks.shape[0]
        and discrete_actions.shape[1] >= len(BEES_DISCRETE_BRANCHES)
    ):
        fire_effective = (
            discrete_actions[:, BEES_SPECIAL_BRANCH]
            != BEES_HEALING_SPECIAL_ACTION
        ).to(discrete_activity.dtype)

    fire_mask_end = BEES_WEAPON_SLOTS * 2
    slot_activity = (
        action_masks[:, 1:fire_mask_end:2] > 0.5
    ).to(discrete_activity.dtype)
    aim_activity = (action_masks[:, fire_mask_end+1:2*fire_mask_end:2] > 0.5).to(discrete_activity.dtype)
    discrete_activity[:, BEES_AIM_CHANGE_BRANCH_START:BEES_SPECIAL_BRANCH] = aim_activity
    if fire_effective is not None:
        continuous_activity[:, BEES_MOVEMENT_CONTINUOUS_ACTIONS:BEES_MOVEMENT_CONTINUOUS_ACTIONS+BEES_WEAPON_SLOTS] *= (
            discrete_actions[:, BEES_AIM_CHANGE_BRANCH_START:BEES_SPECIAL_BRANCH].to(continuous_activity.dtype)
        )
    if fire_effective is not None:
        slot_activity = slot_activity * fire_effective.unsqueeze(1)
    discrete_activity[:, :BEES_WEAPON_SLOTS] = slot_activity

    special_start = sum(BEES_DISCRETE_BRANCHES[:-1])
    discrete_activity[:, BEES_SPECIAL_BRANCH] = (
        torch.sum(
            action_masks[
                :,
                special_start + 1 :
                special_start + BEES_DISCRETE_BRANCHES[-1],
            ],
            dim=1,
        ) > 0.5
    ).to(discrete_activity.dtype)
    return result


def _trust_region_policy_loss_with_dimension_mask(
    advantages,
    log_probs,
    old_log_probs,
    loss_masks,
    epsilon,
    dimension_mask,
    sample_weights=None,
):
    """PPO/POCA loss with inactive actions and optional group-size weighting."""

    from mlagents.torch_utils import torch

    from bees_poca_fused_losses import policy_loss
    global_mass = getattr(_POLICY_DIMENSION_MASK_STATE, "global_policy_mass", None)
    fused = policy_loss(log_probs, old_log_probs, advantages, loss_masks,
                        dimension_mask, sample_weights, global_mass, epsilon)
    if fused is not None:
        return fused

    advantage = advantages.unsqueeze(-1)
    r_theta = torch.exp(log_probs - old_log_probs)
    p_opt_a = r_theta * advantage
    low, high = (epsilon[0], epsilon[1]) if torch.is_tensor(epsilon) else (1.0-epsilon, 1.0+epsilon)
    p_opt_b = torch.clamp(r_theta, low, high) * advantage
    element_loss = -torch.min(p_opt_a, p_opt_b)

    valid_steps = loss_masks.to(element_loss.dtype).unsqueeze(-1)
    valid_dimensions = dimension_mask.to(element_loss.dtype)
    weights = valid_steps * valid_dimensions
    if sample_weights is not None and sample_weights.shape[0] == weights.shape[0]:
        weights = weights * sample_weights.to(element_loss.dtype).unsqueeze(-1)
    denominator = weights.sum() if global_mass is None else global_mass
    return (element_loss * weights).sum() / torch.clamp(denominator, min=1.0)


def _poca_value_losses(values, baselines, old_values, old_baselines, returns,
                       epsilon, masks):
    """Return value and baseline losses, preserving the vendor fallback."""
    from mlagents.trainers.torch_entities.utils import ModelUtils
    from bees_poca_fused_losses import paired_value_losses

    fused = paired_value_losses(
        values, baselines, old_values, old_baselines, returns, masks,
        getattr(_POLICY_DIMENSION_MASK_STATE, "sample_weights", None),
        getattr(_POLICY_DIMENSION_MASK_STATE, "global_mean_mass", None),
        epsilon,
    )
    if fused is not None:
        return fused
    from mlagents.torch_utils import torch
    if torch.is_tensor(epsilon):
        epsilon = epsilon[2]
    baseline = ModelUtils.trust_region_value_loss(baselines, old_baselines, returns, epsilon, masks)
    value = ModelUtils.trust_region_value_loss(values, old_values, returns, epsilon, masks)
    return value, baseline


def _structured_training_slot_limits(
    policy,
    batch,
    extra_observations=(),
    *,
    include_group_observations: bool = True,
    current_observations_cpu=None,
    packed_group_observations=None,
):
    """Find occupied structured-slot prefixes needed by the active structured encoders."""

    import numpy as np
    from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
    from bees_mlagents_structured_policy import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        BEES_OBSERVATION_SIZE,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        ENTITY_BASE_SIZE,
        ENTITY_WEAPON_COUNT,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
        OBSERVED_WEAPON_SIZE,
        PARENT_SIZE,
        PARENT_START,
    )

    if len(policy.behavior_spec.observation_specs) != 1:
        return None

    if current_observations_cpu is None:
        current_obs = ObsUtil.from_buffer(batch, 1)
        current = np.asarray(current_obs[0].to_ndarray(), dtype=np.float32)
    else:
        if current_observations_cpu.device.type != "cpu":
            raise ValueError("Structured slot-limit source must be a CPU tensor.")
        current = current_observations_cpu.numpy()
    if (
        current.ndim != 2
        or current.shape[0] <= 0
        or current.shape[1] != BEES_OBSERVATION_SIZE
    ):
        return None

    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (MAP_OBJECT_START, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE),
        "collisions": (COLLISION_START, COLLISION_COUNT, COLLISION_SIZE),
    }
    presence_indices = {
        name: np.asarray(
            [start + slot * size for slot in range(count)],
            dtype=np.int64,
        )
        for name, (start, count, size) in families.items()
    }
    weapon_presence_indices = []
    entity_families = (
        (PARENT_START, 1, PARENT_SIZE),
        (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
    )
    for weapon_index in range(ENTITY_WEAPON_COUNT):
        indices = []
        for start, count, size in entity_families:
            indices.extend(
                start
                + slot * size
                + ENTITY_BASE_SIZE
                + weapon_index * OBSERVED_WEAPON_SIZE
                for slot in range(count)
            )
        weapon_presence_indices.append(np.asarray(indices, dtype=np.int64))

    # Presence tests need only a small subset of the 7,743-float observation.
    # Ragged group rows can be projected directly, instead of first copying a
    # dense batch of repeated full observations just to read these columns.
    columns = np.unique(np.concatenate([
        *presence_indices.values(), *weapon_presence_indices,
    ]))
    projected_presence = {
        name: np.searchsorted(columns, indices)
        for name, indices in presence_indices.items()
    }
    projected_weapons = [
        np.searchsorted(columns, indices) for indices in weapon_presence_indices
    ]
    highest = {name: 0 for name in families}
    entity_weapon_highest = 0

    def saturated():
        return (entity_weapon_highest == ENTITY_WEAPON_COUNT and
                all(highest[name] == count for name, (_, count, _) in families.items()))

    def scan(values, *, projected=False):
        nonlocal entity_weapon_highest
        if saturated():
            return
        width = len(columns) if projected else BEES_OBSERVATION_SIZE
        candidate = np.asarray(values, dtype=np.float32)
        if candidate.ndim == 1:
            if candidate.shape[0] != width:
                return
            candidate = candidate.reshape(1, -1)
        if candidate.ndim != 2 or candidate.shape[1] != width:
            return

        indices_by_family = projected_presence if projected else presence_indices
        weapon_indices = projected_weapons if projected else weapon_presence_indices
        for name, indices in indices_by_family.items():
            if highest[name] == len(indices):
                continue
            # A prefix already known to be occupied cannot increase the
            # required slot limit. Read only the remaining columns.
            previous = highest[name]
            presence = candidate[:, indices[previous:]]
            occupied = np.any(
                np.isfinite(presence) & (presence > 0.0),
                axis=0,
            )
            occupied_indices = np.flatnonzero(occupied)
            if occupied_indices.size:
                highest[name] = max(
                    highest[name],
                    previous + int(occupied_indices[-1]) + 1,
                )

        for weapon_index in range(ENTITY_WEAPON_COUNT - 1, entity_weapon_highest - 1, -1):
            presence = candidate[:, weapon_indices[weapon_index]]
            if np.any(np.isfinite(presence) & (presence > 0.0)):
                entity_weapon_highest = weapon_index + 1
                break

    def scan_matrix(values):
        # Bound column-gather temporaries even with a very large PPO buffer.
        for start in range(0, len(values), 2048):
            if saturated():
                break
            scan(values[start:start + 2048])

    scan_matrix(current)

    if include_group_observations and not saturated():
        if isinstance(packed_group_observations, _PocaPackedGroupObs):
            # Every position references the complete immutable unique pool.
            # Scanning shared storage once gives exactly the same occupied
            # prefixes as scanning the repeated original group rows.
            seen = set()
            for field in packed_group_observations.fields:
                for position in field:
                    if saturated():
                        break
                    if position is None or id(position.values) in seen:
                        continue
                    seen.add(id(position.values))
                    scan_matrix(position.values.numpy())
        else:
            # Ragged caches still need every occupied group position, but
            # stop once all prefix limits have reached their legal maxima.
            group_field = batch[GroupObsUtil.get_name_at(0)]
            # Every row retained by the AgentBuffer has a stable identity.
            # An observation already scanned as focal or as another member
            # cannot increase any occupied prefix.
            seen = {id(row) for row in ObsUtil.from_buffer(batch, 1)[0]
                    if isinstance(row, np.ndarray)}
            group_chunk = []
            for group_entry in group_field:
                if saturated():
                    break
                for row in group_entry:
                    if isinstance(row, np.ndarray):
                        identity = id(row)
                        if identity in seen:
                            continue
                        seen.add(identity)
                    array = np.asarray(row, dtype=np.float32)
                    if array.shape != (BEES_OBSERVATION_SIZE,):
                        continue
                    group_chunk.append(array[columns])
                    if len(group_chunk) == 128:
                        scan(group_chunk, projected=True)
                        group_chunk.clear()
                        if saturated():
                            break
            if group_chunk and not saturated():
                scan(group_chunk, projected=True)

    def add_extra(value):
        if isinstance(value, (list, tuple)):
            for item in value:
                add_extra(item)
            return
        scan(value)

    add_extra(extra_observations)

    return {
        # Bootstrap and stock rows have not supplied the compact zero proof.
        "self_weapons": BEES_WEAPON_SLOTS,
        "allies": max(1, min(ALLY_COUNT, highest["allies"])),
        "enemies": max(1, min(ENEMY_COUNT, highest["enemies"])),
        "entity_weapons": max(
            1,
            min(ENTITY_WEAPON_COUNT, entity_weapon_highest),
        ),
        "mining": max(1, min(MINING_COUNT, highest["mining"])),
        "map_objects": max(
            1,
            min(MAP_OBJECT_COUNT, highest["map_objects"]),
        ),
        "collisions": max(
            1,
            min(COLLISION_COUNT, highest["collisions"]),
        ),
    }


def _poca_staged_action_span(parts, size):
    """Return the single immutable numerical span of an exact admitted prefix."""
    if not parts:
        return None
    marker = parts[0].get("_bees_staged_actions")
    if marker is None:
        return None
    storage,first = marker
    end = first
    for part in parts:
        marker = part.get("_bees_staged_actions")
        if marker is None or marker[0] is not storage or marker[1]!=end:
            return None
        end += part["rows"]
    return (storage,slice(first,end)) if end-first==size else None


def _poca_buffer_action_span(buffer, size):
    staged = getattr(buffer,"_bees_observation_chunks",None)
    if (isinstance(buffer,_PocaPreparedUpdateBuffer) and buffer._stock is None
            and staged is not None and staged.rows==size):
        return _poca_staged_action_span(staged.chunks,size)
    return None


def _poca_prepared_group_counts(parts, size):
    """One authoritative membership column, including empty duel groups."""
    import numpy as np
    span = _poca_staged_action_span(parts,size)
    if span is not None:
        storage,rows = span
        return storage.counts[rows]
    counts = np.zeros(size, dtype=np.int32)
    start = 0
    for part in parts:
        groups = part["groups"]
        end = start + part["rows"]
        if groups.shape[0] != part["rows"] or end > size:
            raise RuntimeError("Prepared POCA group row count differs from its source.")
        prepared_counts = part.get("_bees_group_counts")
        if prepared_counts is not None:
            counts[start:end] = prepared_counts
        elif groups.shape[1]:
            counts[start:end] = np.count_nonzero(groups >= 0, axis=1)
        start = end
    if start != size:
        raise RuntimeError("Prepared POCA group counts do not cover the buffer.")
    return counts


def _poca_groupmate_counts(policy, batch, batch_size):
    """Return raw MA-POCA groupmate counts without padding any observations."""

    import numpy as np
    from mlagents.trainers.trajectory import GroupObsUtil

    if len(policy.behavior_spec.observation_specs) != 1 or batch_size <= 0:
        return None

    # Native updates have no aggregate group field to read. Membership is
    # already authoritative in their prepared observation chunks.
    if isinstance(batch, _PocaPreparedUpdateBuffer):
        staged = batch._bees_observation_chunks
        if staged is not None and staged.rows == batch_size:
            return _poca_prepared_group_counts(staged.chunks, batch_size)
    group_field = batch[GroupObsUtil.get_name_at(0)]
    if len(group_field) != batch_size:
        return None
    if isinstance(group_field,TypedObservationField):
        counts = group_field.group_counts()
        if counts is not None:
            return counts

    # Prepared chunks already contain the exact row-aligned group
    # membership. Avoid traversing a quarter-million Python row objects
    # during both advantage normalization and frozen cache construction.
    staged = getattr(batch,"_bees_observation_chunks",None)
    if staged is not None and staged.rows == batch_size:
        return _poca_prepared_group_counts(staged.chunks, batch_size)
    try:
        counts = np.fromiter(
            (len(group_entry) for group_entry in group_field),
            dtype=np.int32,
            count=batch_size,
        )
    except TypeError:
        return None
    return counts


def _compact_factorized_poca_buffer_group_observations(buffer):
    """Store only the factorized critic's groupmate inputs in PPO buffers.

    Full focal observations remain untouched. Trajectory value/bootstrap
    inference runs before the persistent PPO-buffer append.
    """

    import numpy as np
    from mlagents.trainers.trajectory import GroupObsUtil
    from bees_mlagents_factorized_poca import (
        GROUP_COMPACT_WIDTH,
        compact_group_observation_numpy,
    )

    field = buffer[GroupObsUtil.get_name_at(0)]
    if not field:
        return

    groups = []
    pending = []
    destinations = []

    def project_pending():
        if not pending:
            return
        # Bound temporary projection storage independently of group size.
        compact = compact_group_observation_numpy(np.stack(pending, axis=0))
        for (destination, position), row in zip(destinations, compact):
            destination[position] = row
        pending.clear()
        destinations.clear()

    for original_group in field:
        group = [None] * len(original_group)
        groups.append(group)
        for position, original in enumerate(original_group):
            values = np.asarray(original, dtype=np.float32)
            if values.ndim != 1:
                raise RuntimeError("POCA groupmate observation must be one vector.")
            if int(values.shape[0]) == GROUP_COMPACT_WIDTH:
                group[position] = values
            elif int(values.shape[0]) == BEES_OBSERVATION_SIZE:
                pending.append(values)
                destinations.append((group, position))
                if len(pending) >= 128:
                    project_pending()
            else:
                raise RuntimeError("Unexpected POCA groupmate observation width.")

    project_pending()
    field.set(groups)


def _poca_groupmate_valid_row_indices(groupmate_counts):
    """Return valid minibatch rows for each raw MA-POCA groupmate position."""

    import numpy as np

    if groupmate_counts is None:
        return None
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    if counts.ndim != 1:
        return None
    max_groupmates = int(counts.max()) if counts.size else 0
    return [
        np.flatnonzero(counts > position).astype(np.int64, copy=False)
        for position in range(max_groupmates)
    ]


def _poca_communication_activity(groupmate_counts):
    """Return 1 where at least one live MA-POCA groupmate can receive communication."""

    import numpy as np

    if groupmate_counts is None:
        return None
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    if counts.ndim != 1:
        return None
    return (counts > 0).astype(np.float32, copy=False)


def _poca_inverse_group_size_weight_array(
    policy,
    batch,
    batch_size,
    groupmate_counts=None,
    loss_masks=None,
):
    """Return exact 1/N active-group weights as a NumPy vector."""

    import numpy as np
    from mlagents.trainers.buffer import BufferKey

    counts = (
        _poca_groupmate_counts(policy, batch, batch_size)
        if groupmate_counts is None
        else np.asarray(groupmate_counts, dtype=np.int32)
    )
    if counts is None or counts.ndim != 1 or counts.shape[0] != batch_size:
        return None

    weights = 1.0 / np.maximum(counts.astype(np.float32) + 1.0, 1.0)
    loss_masks = np.asarray(batch[BufferKey.MASKS].get_batch() if loss_masks is None
                            else loss_masks, dtype=np.float32)
    if loss_masks.shape[0] == batch_size:
        weights *= (loss_masks > 0.0).astype(np.float32)
    return weights


def _poca_inverse_group_size_weights(
    policy,
    batch,
    reference,
    groupmate_counts=None,
):
    """Weight each sample so every active team-timestep contributes roughly unit weight."""

    weights = _poca_inverse_group_size_weight_array(
        policy,
        batch,
        int(reference.shape[0]),
        groupmate_counts=groupmate_counts,
    )
    return None if weights is None else reference.new_tensor(weights)


def _poca_column_parts(column):
    """A staged fixed field is either an array or immutable array chunks."""
    return column if isinstance(column,tuple) else (column,)


def _poca_join_staged_column(chunks,key,*,dtype=None):
    import numpy as np
    arrays = [array for part in chunks for array in _poca_column_parts(part[1][key])]
    if len(arrays)==1:
        return np.ascontiguousarray(arrays[0],dtype=dtype)
    result = np.empty((sum(map(len,arrays)),*arrays[0].shape[1:]),
                      dtype=np.result_type(*(array.dtype for array in arrays)) if dtype is None else dtype)
    # A single contiguous destination is already NumPy's native fast
    # path. Avoid building a ctypes descriptor for every short trajectory.
    np.concatenate(arrays,axis=0,out=result,casting="unsafe")
    return result


def _normalize_poca_advantages(policy, batch, *, write_back=True,
                               groupmate_counts=None, loss_masks=None,
                               prepared_weights=None):
    """Standardize advantages with the same 1/N team-timestep weighting as the loss."""

    import numpy as np
    from mlagents.trainers.buffer import BufferKey

    chunks = getattr(batch, "_bees_action_chunks", None)
    def staged(key):
        if (chunks and sum(part[0] for part in chunks)==batch.num_experiences
                and all(key in part[1] for part in chunks)):
            return _poca_join_staged_column(chunks,key)
        return None
    advantages = (batch.target_column(BufferKey.ADVANTAGES)
                  if isinstance(batch, _PocaPreparedUpdateBuffer) else None)
    destination = (batch._target_storage[4,:batch.num_experiences]
                   if advantages is not None and not write_back else None)
    if advantages is None:
        advantages = staged(BufferKey.ADVANTAGES)
    if advantages is None:
        advantages = np.asarray(batch[BufferKey.ADVANTAGES].get_batch(),dtype=np.float32)
    if advantages.size == 0:
        return advantages

    weights = prepared_weights
    if weights is None:
        weights = _poca_inverse_group_size_weight_array(
            policy,
            batch,
            int(advantages.shape[0]),
            groupmate_counts=groupmate_counts,
            loss_masks=staged(BufferKey.MASKS) if loss_masks is None else loss_masks,
        )
    if weights is None:
        weights = np.ones(advantages.shape[0], dtype=np.float32)

    weight_sum = float(weights.sum())
    if weight_sum <= 0.0:
        normalized = (np.zeros_like(advantages,dtype=np.float32) if destination is None
                      else destination)
        if destination is not None:
            destination.fill(0)
    else:
        mean = float(np.sum(weights * advantages) / weight_sum)
        if destination is None:
            centered = advantages - mean
            variance = float(np.sum(weights * centered * centered) / weight_sum)
            normalized = centered / (math.sqrt(max(0.0, variance)) + 1e-10)
        else:
            np.subtract(advantages,mean,out=destination)
            weighted = weights * destination
            np.multiply(weighted,destination,out=weighted)
            variance = float(weighted.sum() / weight_sum)
            np.divide(destination,math.sqrt(max(0.0,variance))+1e-10,out=destination)
            normalized = destination

    if write_back:
        field = batch[BufferKey.ADVANTAGES]
        if isinstance(field,TypedActionField):
            batch[BufferKey.ADVANTAGES] = field = field.to_stock()
        field.set(normalized)
    return normalized


def _poca_numeric_summary(values):
    clean = [float(value) for value in values if value is not None and math.isfinite(float(value))]
    if not clean:
        return {"count": 0, "avg": 0.0, "min": 0.0, "max": 0.0}
    return {
        "count": len(clean),
        "avg": sum(clean) / len(clean),
        "min": min(clean),
        "max": max(clean),
    }


def _poca_percentiles(values, *percentiles):
    """Compute all requested linear percentiles with one native partition."""
    import numpy as np

    clean = np.asarray(values, dtype=np.float64)
    # None becomes NaN; preserve the previous finite-only convention.
    finite = np.isfinite(clean)
    if not finite.all():
        clean = clean[finite]
    if not clean.size:
        return (0.0,) * len(percentiles)
    return tuple(float(value) for value in np.percentile(clean, percentiles, method="linear"))


def _poca_parse_nvidia_smi_sample(line):
    fields = [field.strip() for field in str(line).strip().split(",")]
    if len(fields) < 9:
        return None

    def number(value):
        text = str(value).strip()
        if not text or text.lower() in {"n/a", "[n/a]", "na"}:
            return None
        try:
            return float(text)
        except ValueError:
            return None

    return {
        "gpu_util": number(fields[0]),
        "memory_util": number(fields[1]),
        "memory_used_mib": number(fields[2]),
        "memory_total_mib": number(fields[3]),
        "temperature_c": number(fields[4]),
        "power_w": number(fields[5]),
        "graphics_clock_mhz": number(fields[6]),
        "memory_clock_mhz": number(fields[7]),
        "pstate": fields[8],
    }


class _PocaUpdateHardwareProfiler:
    """Low-overhead hardware sampler for the repeated PPO minibatch loop."""

    def __init__(self):
        self._stop = threading.Event()
        self._cpu_samples = []
        self._gpu_samples = []
        self._thread = None
        self._gpu_process = None
        self._process_cpu_start = 0.0
        self._cuda_start = {}
        self._psutil = None
        self._process = None
        self._cpu_diagnostics_enabled = os.environ.get("BEES_DIAGNOSTICS_CPU", "1") != "0"
        self._gpu_diagnostics_enabled = os.environ.get("BEES_DIAGNOSTICS_GPU", "1") != "0"
        self._nvidia_smi = self._find_nvidia_smi() if self._gpu_diagnostics_enabled else None

    @staticmethod
    def _find_nvidia_smi():
        resolved = shutil.which("nvidia-smi")
        if resolved:
            return resolved
        candidates = []
        if os.name == "nt":
            program_files = os.environ.get("ProgramW6432") or os.environ.get(
                "ProgramFiles",
                r"C:\Program Files",
            )
            system_root = os.environ.get("SystemRoot", r"C:\Windows")
            candidates.extend(
                [
                    os.path.join(
                        program_files,
                        "NVIDIA Corporation",
                        "NVSMI",
                        "nvidia-smi.exe",
                    ),
                    os.path.join(
                        system_root,
                        "System32",
                        "nvidia-smi.exe",
                    ),
                ]
            )
        for candidate in candidates:
            if os.path.isfile(candidate):
                return candidate
        return None

    def start(self):
        self._process_cpu_start = time.process_time()
        if self._cpu_diagnostics_enabled:
            try:
                import psutil

                self._psutil = psutil
                self._process = psutil.Process(os.getpid())
                self._process.cpu_percent(None)
                psutil.cpu_percent(None, percpu=True)
            except (ImportError, OSError):
                self._psutil = None
                self._process = None

        try:
            from mlagents.torch_utils import torch

            if self._gpu_diagnostics_enabled and torch.cuda.is_available():
                device = int(torch.cuda.current_device())
                free_bytes, total_bytes = torch.cuda.mem_get_info(device)
                self._cuda_start = {
                    "device": device,
                    "allocated": int(torch.cuda.memory_allocated(device)),
                    "reserved": int(torch.cuda.memory_reserved(device)),
                    "free": int(free_bytes),
                    "total": int(total_bytes),
                }
                torch.cuda.reset_peak_memory_stats(device)
        except (ImportError, AttributeError, RuntimeError):
            self._cuda_start = {}

        if not (self._cpu_diagnostics_enabled or self._gpu_diagnostics_enabled):
            return self
        self._thread = threading.Thread(
            target=self._sample_loop,
            name="bees-poca-hardware-profiler",
            daemon=True,
        )
        self._thread.start()
        return self

    def _sample_cpu(self):
        if self._psutil is None or self._process is None:
            return
        try:
            per_core = self._psutil.cpu_percent(None, percpu=True)
            memory = self._process.memory_info()
            system_memory = self._psutil.virtual_memory()
            context = self._process.num_ctx_switches()
            self._cpu_samples.append(
                {
                    "process_cpu": float(self._process.cpu_percent(None)),
                    "system_cpu": float(self._psutil.cpu_percent(None)),
                    "hottest_core": max(per_core) if per_core else 0.0,
                    "rss_mib": float(memory.rss) / (1024.0 * 1024.0),
                    "system_ram_percent": float(system_memory.percent),
                    "system_ram_available_mib": (
                        float(system_memory.available) / (1024.0 * 1024.0)
                    ),
                    "threads": float(self._process.num_threads()),
                    "ctx_voluntary": float(context.voluntary),
                    "ctx_involuntary": float(context.involuntary),
                    "swap_percent": float(self._psutil.swap_memory().percent),
                }
            )
        except (OSError, RuntimeError):
            return

    def _start_gpu_sampler(self):
        if not self._nvidia_smi:
            return None
        command = [
            self._nvidia_smi,
            "--query-gpu=utilization.gpu,utilization.memory,memory.used,memory.total,"
            "temperature.gpu,power.draw,clocks.current.graphics,clocks.current.memory,pstate",
            "--format=csv,noheader,nounits",
            "-l",
            str(max(1, int(POCA_HARDWARE_SAMPLE_SECONDS))),
        ]
        if self._cuda_start:
            command.extend(["-i", str(self._cuda_start.get("device", 0))])
        try:
            return subprocess.Popen(
                command,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                bufsize=1,
                creationflags=(
                    subprocess.CREATE_NO_WINDOW
                    if hasattr(subprocess, "CREATE_NO_WINDOW")
                    else 0
                ),
            )
        except OSError:
            return None

    @staticmethod
    def _terminate_gpu_process(process):
        if process is None or process.poll() is not None:
            return
        try:
            process.terminate()
            process.wait(timeout=1.0)
        except (OSError, subprocess.SubprocessError):
            try:
                process.kill()
            except OSError:
                pass

    def _sample_loop(self):
        self._gpu_process = self._start_gpu_sampler()
        process = self._gpu_process
        if process is None or process.stdout is None:
            while not self._stop.wait(POCA_HARDWARE_SAMPLE_SECONDS):
                self._sample_cpu()
            return

        try:
            while not self._stop.is_set():
                line = process.stdout.readline()
                if not line:
                    if process.poll() is not None:
                        break
                    continue
                sample = _poca_parse_nvidia_smi_sample(line)
                if sample is not None:
                    self._gpu_samples.append(sample)
                self._sample_cpu()
        finally:
            try:
                process.stdout.close()
            except OSError:
                pass
            self._terminate_gpu_process(process)

    def stop(self, wall_seconds):
        self._stop.set()
        process = self._gpu_process
        self._terminate_gpu_process(process)
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None
        self._gpu_process = None

        process_cpu_seconds = max(
            0.0,
            time.process_time() - self._process_cpu_start,
        )
        result = {
            "process_cpu_seconds": process_cpu_seconds,
            "process_cpu_equivalent_percent": (
                process_cpu_seconds
                * 100.0
                / max(float(wall_seconds), 1e-9)
            ),
            "cpu_samples": len(self._cpu_samples),
            "gpu_samples": len(self._gpu_samples),
        }

        for key in (
            "process_cpu",
            "system_cpu",
            "hottest_core",
            "rss_mib",
            "system_ram_percent",
            "system_ram_available_mib",
            "threads",
            "swap_percent",
        ):
            summary = _poca_numeric_summary(
                sample.get(key) for sample in self._cpu_samples
            )
            result[f"{key}_avg"] = summary["avg"]
            result[f"{key}_min"] = summary["min"]
            result[f"{key}_max"] = summary["max"]

        if self._cpu_samples:
            first = self._cpu_samples[0]
            last = self._cpu_samples[-1]
            result["ctx_voluntary_delta"] = max(
                0.0,
                last["ctx_voluntary"] - first["ctx_voluntary"],
            )
            result["ctx_involuntary_delta"] = max(
                0.0,
                last["ctx_involuntary"] - first["ctx_involuntary"],
            )

        for key in (
            "gpu_util",
            "memory_util",
            "memory_used_mib",
            "temperature_c",
            "power_w",
            "graphics_clock_mhz",
            "memory_clock_mhz",
        ):
            summary = _poca_numeric_summary(
                sample.get(key) for sample in self._gpu_samples
            )
            result[f"{key}_avg"] = summary["avg"]
            result[f"{key}_min"] = summary["min"]
            result[f"{key}_max"] = summary["max"]

        pstates = [
            sample["pstate"]
            for sample in self._gpu_samples
            if sample.get("pstate")
        ]
        if pstates:
            result["pstate"] = max(set(pstates), key=pstates.count)

        try:
            from mlagents.torch_utils import torch

            if self._gpu_diagnostics_enabled and torch.cuda.is_available():
                device = int(torch.cuda.current_device())
                free_bytes, total_bytes = torch.cuda.mem_get_info(device)
                result.update(
                    {
                        "cuda_allocated_end_mib": (
                            int(torch.cuda.memory_allocated(device))
                            / (1024.0 * 1024.0)
                        ),
                        "cuda_reserved_end_mib": (
                            int(torch.cuda.memory_reserved(device))
                            / (1024.0 * 1024.0)
                        ),
                        "cuda_peak_allocated_mib": (
                            int(torch.cuda.max_memory_allocated(device))
                            / (1024.0 * 1024.0)
                        ),
                        "cuda_peak_reserved_mib": (
                            int(torch.cuda.max_memory_reserved(device))
                            / (1024.0 * 1024.0)
                        ),
                        "cuda_free_end_mib": int(free_bytes) / (1024.0 * 1024.0),
                        "cuda_total_mib": int(total_bytes) / (1024.0 * 1024.0),
                    }
                )
        except (ImportError, AttributeError, RuntimeError):
            pass
        return result


def _poca_structured_slot_profile(cache):
    """Describe actual occupied structured prefixes without changing training tensors."""

    import numpy as np
    from bees_mlagents_structured_policy import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        FACTION_INDEX,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
    )

    if cache is None:
        return {}

    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (MAP_OBJECT_START, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE),
        "collisions": (COLLISION_START, COLLISION_COUNT, COLLISION_SIZE),
    }
    indices = {
        name: np.asarray(
            [start + slot * size for slot in range(count)],
            dtype=np.int64,
        )
        for name, (start, count, size) in families.items()
    }
    if cache.get("compact_observations_staged"):
        # The compact sidecar already scanned the exact observation bits.
        # Profile occupied prefixes without rebuilding wide matrices.
        presence = cache["_dual_focal_presence"]
        group = cache["groupmate_obs"]
        if group.fields and group.fields[0]:
            presence = group.fields[0][0].presence
        result = {"slot_profile_rows":len(presence["allies"])}
        for name in families:
            mask = presence[name]
            highest = np.max(np.where(mask,np.arange(1,mask.shape[1]+1,dtype=np.int16),0),axis=1,initial=0)
            p50,p90,p99 = _poca_percentiles(highest,50,90,99)
            result.update({f"{name}_p50":p50,
                           f"{name}_p90":p90,
                           f"{name}_p99":p99,
                           f"{name}_max":int(highest.max(initial=0))})
        return result
    samples = {name: [] for name in families}
    tensors = []
    current = cache.get("current_obs") or []
    if current and getattr(current[0], "device", None) is not None:
        if current[0].device.type == "cpu":
            tensors.append(current[0])

    group_cache = cache.get("groupmate_obs")
    if isinstance(group_cache, _PocaPackedGroupObs) and group_cache.fields:
        for position in group_cache.fields[0]:
            if (
                position is not None
                and position.values.device.type == "cpu"
            ):
                tensors.append(position.values)

    for tensor in tensors:
        values = tensor.detach().numpy()
        if values.ndim != 2 or values.shape[1] != BEES_OBSERVATION_SIZE:
            continue
        for name, family_indices in indices.items():
            presence = values[:, family_indices]
            occupied = np.isfinite(presence) & (presence > 0.0)
            slot_numbers = np.arange(
                1,
                family_indices.size + 1,
                dtype=np.int16,
            )
            highest = np.max(
                np.where(occupied, slot_numbers, 0),
                axis=1,
                initial=0,
            )
            samples[name].append(highest)

    result = {"slot_profile_rows": sum(part.size for part in samples["allies"])}
    for name, parts in samples.items():
        values = np.concatenate(parts) if parts else np.empty(0,dtype=np.int16)
        p50,p90,p99 = _poca_percentiles(values,50,90,99)
        result[f"{name}_p50"] = p50
        result[f"{name}_p90"] = p90
        result[f"{name}_p99"] = p99
        result[f"{name}_max"] = int(values.max(initial=0))
    return result


def _poca_update_workload_profile(cache, device_cache):
    import numpy as np

    if cache is None:
        return {}

    counts = np.asarray(cache.get("groupmate_counts", ()), dtype=np.int32)
    faction = np.asarray(cache.get("faction_values", ()), dtype=np.float32)
    bee_weight = np.clip((faction + 1.0) * 0.5, 0.0, 1.0)
    limits = cache.get("slot_limits") or {}
    p50,p90,p99 = _poca_percentiles(counts,50,90,99)
    result = {
        "experiences": int(cache.get("size", 0)),
        "groupmates_mean": float(counts.mean()) if counts.size else 0.0,
        "groupmates_p50": p50,
        "groupmates_p90": p90,
        "groupmates_p99": p99,
        "groupmates_max": int(counts.max()) if counts.size else 0,
        "groupmate_rows": int(counts.astype(np.int64, copy=False).sum())
        if counts.size
        else 0,
        "bee_rows": int(np.count_nonzero(bee_weight >= 1.0)),
        "human_rows": int(np.count_nonzero(bee_weight <= 0.0)),
        "mixed_rows": int(
            np.count_nonzero((bee_weight > 0.0) & (bee_weight < 1.0))
        ),
        "cache_storage": str(device_cache.get("storage", "off")),
        "cache_mib": float(device_cache.get("bytes", 0)) / (1024.0 * 1024.0),
        "group_cache_storage": str(device_cache.get("group_storage", "off")),
        "group_cache_mib": float(device_cache.get("group_bytes", 0))
        / (1024.0 * 1024.0),
        "group_cache_input_rows": int(
            getattr(cache.get("groupmate_obs"), "input_rows", 0)
        ),
        "group_cache_unique_rows": int(
            getattr(cache.get("groupmate_obs"), "unique_rows", 0)
        ),
    }
    for name, value in limits.items():
        result[f"limit_{name}"] = int(value)
    result.update(_poca_structured_slot_profile(cache))
    return result


def _poca_timing_distribution(label):
    samples = getattr(_POCA_TIMING_STATE, "timing_samples", None) or {}
    values = samples.get(label, ())
    p50,p90 = _poca_percentiles(values,50,90)
    return {
        "p50": p50,
        "p90": p90,
        "max": max(values) if values else 0.0,
    }


def _poca_cuda_unattributed_distribution():
    samples = getattr(_POCA_TIMING_STATE, "timing_samples", None) or {}
    labels = (
        "cuda_optimizer_total",
        "cuda_actor_get_stats",
        "cuda_critic_pass",
        "cuda_baseline",
        "cuda_backward",
        "cuda_optimizer_step",
    )
    arrays = [samples.get(label, ()) for label in labels]
    if not arrays or not all(arrays):
        return {"p50": 0.0, "p90": 0.0, "max": 0.0}
    count = min(len(values) for values in arrays)
    values = []
    for index in range(count):
        span = arrays[0][index]
        accounted = sum(array[index] for array in arrays[1:])
        values.append(float(span) - float(accounted))
    p50,p90 = _poca_percentiles(values,50,90)
    return {
        "p50": p50,
        "p90": p90,
        "max": max(values) if values else 0.0,
    }


def _poca_record_variability_history(update_seconds, workload, hardware):
    minibatch = _poca_timing_distribution("minibatch_total")
    cuda_span = _poca_timing_distribution("cuda_optimizer_total")
    record = {
        "seconds": float(update_seconds),
        "gpu_util": float(hardware.get("gpu_util_avg", 0.0)),
        "gpu_clock": float(hardware.get("graphics_clock_mhz_avg", 0.0)),
        "process_cpu": float(hardware.get("process_cpu_avg", 0.0)),
        "hottest_core": float(hardware.get("hottest_core_avg", 0.0)),
        "group_p90": float(workload.get("groupmates_p90", 0.0)),
        "allies_p90": float(workload.get("allies_p90", 0.0)),
        "enemies_p90": float(workload.get("enemies_p90", 0.0)),
        "collisions_p90": float(workload.get("collisions_p90", 0.0)),
        "minibatch_p50": float(minibatch["p50"]),
        "cuda_span_p50": float(cuda_span["p50"]),
    }
    _POCA_VARIABILITY_HISTORY.append(record)
    if len(_POCA_VARIABILITY_HISTORY) > POCA_VARIABILITY_HISTORY_LIMIT:
        del _POCA_VARIABILITY_HISTORY[:-POCA_VARIABILITY_HISTORY_LIMIT]
    if len(_POCA_VARIABILITY_HISTORY) < 2:
        return
    fastest = min(_POCA_VARIABILITY_HISTORY, key=lambda item: item["seconds"])
    slowest = max(_POCA_VARIABILITY_HISTORY, key=lambda item: item["seconds"])
    ratio = slowest["seconds"] / max(fastest["seconds"], 1e-9)
    print(
        "[Bees PPO variability] contrast "
        f"n={len(_POCA_VARIABILITY_HISTORY)} "
        f"fast={fastest['seconds']:.3f} slow={slowest['seconds']:.3f} ratio={ratio:.2f} "
        f"gpu_util={fastest['gpu_util']:.1f}->{slowest['gpu_util']:.1f} "
        f"gpu_clock={fastest['gpu_clock']:.0f}->{slowest['gpu_clock']:.0f} "
        f"process_cpu={fastest['process_cpu']:.1f}->{slowest['process_cpu']:.1f} "
        f"hottest_core={fastest['hottest_core']:.1f}->{slowest['hottest_core']:.1f} "
        f"group_p90={fastest['group_p90']:.1f}->{slowest['group_p90']:.1f} "
        f"allies_p90={fastest['allies_p90']:.1f}->{slowest['allies_p90']:.1f} "
        f"enemies_p90={fastest['enemies_p90']:.1f}->{slowest['enemies_p90']:.1f} "
        f"collisions_p90={fastest['collisions_p90']:.1f}->{slowest['collisions_p90']:.1f} "
        f"minibatch_p50={fastest['minibatch_p50']:.3f}->{slowest['minibatch_p50']:.3f} "
        f"cuda_span_p50={fastest['cuda_span_p50']:.3f}->{slowest['cuda_span_p50']:.3f}",
        flush=True,
    )


def _poca_record_timing(label, seconds):
    totals = getattr(_POCA_TIMING_STATE, "timing_totals", None)
    counts = getattr(_POCA_TIMING_STATE, "timing_counts", None)
    if totals is None or counts is None:
        return
    value = float(seconds)
    totals[label] = totals.get(label, 0.0) + value
    counts[label] = counts.get(label, 0) + 1
    samples = getattr(_POCA_TIMING_STATE, "timing_samples", None)
    if samples is not None:
        samples.setdefault(label, []).append(value)


def _poca_cuda_timing_begin(label):
    """Record a CUDA event pair without synchronizing the training stream."""

    events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
    if events is None:
        return None

    try:
        from mlagents.torch_utils import torch

        if not torch.cuda.is_available():
            return None
        device = torch.cuda.current_device()
        pools = getattr(_POCA_TIMING_STATE, "cuda_timing_pool", None)
        if pools is None:
            pools = _POCA_TIMING_STATE.cuda_timing_pool = {}
        available = pools.setdefault(device, [])
        if available:
            start, end = available.pop()
        else:
            start = torch.cuda.Event(enable_timing=True)
            end = torch.cuda.Event(enable_timing=True)
        start.record()
    except (AttributeError, RuntimeError):
        return None

    return label, start, end


def _poca_cuda_timing_end(marker):
    if marker is None:
        return

    events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
    if events is None:
        return

    try:
        marker[2].record()
    except (AttributeError, RuntimeError):
        return
    events.append(marker)


def _poca_flush_cuda_timings():
    """Resolve events after the caller's completed-update device barrier."""

    events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
    if not events:
        return

    try:
        from mlagents.torch_utils import torch

        for label, start, end in events:
            _poca_record_timing(
                f"cuda_{label}",
                float(start.elapsed_time(end)) / 1000.0,
            )
            # The update barrier and successful elapsed_time guarantee
            # completion. Re-record these pairs next update on their own
            # device; no allocation/destruction per measured operation.
            pool = _POCA_TIMING_STATE.cuda_timing_pool[start.device.index]
            pool.append((start, end))
    except (AttributeError, RuntimeError):
        pass
    finally:
        events.clear()


def _poca_average_timing(label):
    totals = getattr(_POCA_TIMING_STATE, "timing_totals", None) or {}
    counts = getattr(_POCA_TIMING_STATE, "timing_counts", None) or {}
    count = counts.get(label, 0)
    return totals.get(label, 0.0) / count if count else 0.0


def _record_poca_trajectory_batch_timing(
    *,
    trajectories: int,
    experiences: int,
    prepare_seconds: float,
    evaluate_seconds: float,
    complete_seconds: float,
    total_seconds: float,
    cohort_completed: bool = False,
    cohort_rejection: str | None = None,
) -> None:
    # These elapsed times are already measured by the learner. Always
    # aggregate them independently of optional expensive PPO profiling.
    now = time.monotonic()
    report = None
    with _POCA_TRAJECTORY_TIMING_LOCK:
        state = _POCA_TRAJECTORY_TIMING
        if state["last_report"] <= 0.0:
            state["last_report"] = now
        state["batches"] += 1
        state["trajectories"] += int(trajectories)
        state["experiences"] += int(experiences)
        if cohort_completed:
            state["cohort_experiences"] += int(experiences)
        elif cohort_rejection is not None:
            rejected = state["cohort_rejections"]
            rejected[cohort_rejection] = rejected.get(cohort_rejection, 0) + int(experiences)
        state["prepare"] += float(prepare_seconds)
        state["evaluate"] += float(evaluate_seconds)
        state["complete"] += float(complete_seconds)
        state["total"] += float(total_seconds)
        if now - state["last_report"] >= POCA_TRAJECTORY_TIMING_REPORT_SECONDS:
            report = dict(state)
            state.update(
                {
                    "last_report": now,
                    "batches": 0,
                    "trajectories": 0,
                    "experiences": 0,
                    "cohort_experiences": 0,
                    "cohort_rejections": {},
                    "prepare": 0.0,
                    "evaluate": 0.0,
                    "complete": 0.0,
                    "total": 0.0,
                }
            )
    if report is None:
        return
    batches = max(1, int(report["batches"]))
    total_seconds = max(1.0e-9, float(report["total"]))
    print(
        "[Bees trajectory timing] "
        f"batches={report['batches']} "
        f"trajectories={report['trajectories']} "
        f"experiences={report['experiences']} "
        f"avg_batch_exp={report['experiences'] / batches:.1f} "
        f"compute_exp_per_s={report['experiences'] / total_seconds:.1f} "
        f"avg_prepare={report['prepare'] / batches:.6f} "
        f"avg_evaluate={report['evaluate'] / batches:.6f} "
        f"avg_complete={report['complete'] / batches:.6f} "
        f"avg_total={report['total'] / batches:.6f} "
        f"cohort_experiences={report['cohort_experiences']} "
        f"cohort_rejections={json.dumps(report['cohort_rejections'], separators=(',', ':'))}",
        flush=True,
    )


def _merge_agent_buffers(buffers, *, critic_only=False, prepared_group_actions=None):
    """Concatenate only the fields required by the consumer."""
    from mlagents.trainers.buffer import AgentBuffer, BufferKey
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil

    keys = None
    if critic_only:
        # Prepared full-team POCA uses current observations/actions and
        # extrinsic rewards. Bootstrap rows are constructed independently
        # from the trajectories. The original buffers remain authoritative
        # for all subsequent per-trajectory and PPO bookkeeping.
        keys = {ObsUtil.get_name_at(0),GroupObsUtil.get_name_at(0)}
        # Prepared Monte Carlo targets already contain the exact reward
        # evaluation. Only the original per-trajectory buffers need rewards
        # for episode accounting; the critic's merged buffer does not.
        if not all(getattr(buffer,"_bees_prepared_mc",None) is not None
                   for buffer in buffers):
            keys.update((BufferKey.ENVIRONMENT_REWARDS,BufferKey.GROUP_REWARD,
                         BufferKey.GROUPMATE_REWARDS))
        if prepared_group_actions is None:
            keys.update((BufferKey.GROUP_CONTINUOUS_ACTION,BufferKey.GROUP_DISCRETE_ACTION))
    merged = AgentBuffer()
    # The native observed-return critic needs only the two immutable typed
    # observation columns when its group actions and rewards are prepared.
    # Join their descriptors directly instead of visiting every buffer field.
    obs_keys = (ObsUtil.get_name_at(0), GroupObsUtil.get_name_at(0))
    if (critic_only and keys == set(obs_keys) and buffers
            and all(key in buffer and isinstance(buffer[key], TypedObservationField)
                    for buffer in buffers for key in obs_keys)):
        for key in obs_keys:
            fields = [buffer[key] for buffer in buffers]
            combined = TypedObservationField(padding_value=merged[key].padding_value)
            combined.parts = [part for field in fields for part in field.parts]
            combined.count = sum(map(len, fields))
            combined.group_plan = fields[0].group_plan if len(fields) == 1 else None
            merged[key] = combined
        return merged
    for buffer in buffers:
        for key, field in buffer.items():
            if keys is None or key in keys:
                if isinstance(field,TypedObservationField):
                    field.append_to(merged,key)
                else:
                    destination = merged[key]
                    if isinstance(destination,TypedObservationField):
                        destination = merged[key] = destination.to_stock()
                    destination.extend(field)
    return merged


class _PocaIndexedGroupChunk:
    """Keep indexed team actions until the actual critic/update destination exists."""
    def __init__(self,array,lengths):
        self.array,self.lengths = array,lengths
        self.maximum = int(lengths.max(initial=0))

    def __len__(self):
        return self.maximum

    @property
    def row_shape(self):
        return self.array.shape[1:]

    def write(self,destination):
        self.array.write_padded(self.lengths,destination)


def _poca_merge_group_action_chunks(chunks, key, size, dtype):
    """Combine position-major typed group arrays with stock zero padding."""
    import numpy as np

    if not chunks or not all(key in part[2] for part in chunks):
        return None
    groups = [part[2][key] for part in chunks]
    maximum = max(map(len,groups),default=0)
    if maximum==0:
        return ()
    first = next(group for group in groups if len(group))
    shape = first.row_shape if isinstance(first,_PocaIndexedGroupChunk) else first[0].shape[1:]
    def valid(group,count):
        if isinstance(group,_PocaIndexedGroupChunk):
            return (group.row_shape==shape and len(group.lengths)==count
                    and group.array.dtype==np.dtype(dtype))
        return all(array.shape[1:]==shape and len(array)==count for array in group)
    if (sum(part[0] for part in chunks)!=size or
            not all(valid(group,part[0]) for group,part in zip(groups,chunks))):
        return None
    if len(groups)==1 and not isinstance(groups[0],_PocaIndexedGroupChunk):
        return tuple(np.ascontiguousarray(array,dtype=dtype) for array in groups[0])
    # Every live entry is overwritten. Zero only missing group positions
    # instead of clearing the entire padded allocation first.
    packed = np.empty((maximum,size,*shape),dtype=dtype)
    jobs = []
    start = 0
    for group,part in zip(groups,chunks):
        end = start+part[0]
        if isinstance(group,_PocaIndexedGroupChunk):
            # The native batch fills every position, including padding.
            # One GIL release/reacquisition per column instead of one per
            # trajectory, while the asynchronous ingestion thread runs.
            jobs.append((group.array,group.lengths,packed[:,start:end]))
        else:
            for position,array in enumerate(group):
                packed[position,start:end] = array
            if len(group)<maximum:
                packed[len(group):,start:end].fill(0)
        start = end
    if jobs:
        from bees_native_observation_pack import pad_action_jobs
        if not pad_action_jobs(jobs):
            for array,lengths,destination in jobs:
                array.write_padded(lengths,destination)
    return packed


def _poca_compact_group_action_cache(chunks,size,counts,*,staged=None,first=0):
    """Retain one numerical action table and one joint membership lookup.

    The local collector already published indexed team actions. Do not
    expand every focal/groupmate combination into the frozen PPO cache.
    Preserve the legacy padded path when indexed storage is not smaller,
    when action/group observation membership differs, or for older workers.
    """
    import numpy as np
    from mlagents.torch_utils import torch
    from mlagents.trainers.buffer import BufferKey
    from bees_wan_transport import _IndexedActionRows,_SegmentedActionTable
    from bees_native_observation_pack import pad_action_jobs, pad_indexed_action_rows

    if not chunks or sum(part[0] for part in chunks)!=size:
        return None
    maximum = int(counts.max(initial=0))
    if maximum<2 and staged is None:
        return None
    keys = (BufferKey.GROUP_CONTINUOUS_ACTION,BufferKey.GROUP_DISCRETE_ACTION)
    dtypes = (np.dtype(np.float32),np.dtype(np.int64))
    parts,part_bases,tables,plans = [],{}, {},[]
    total,start = (staged.group_rows if staged is not None else 1),0
    original_total = total  # row zero is stock missing-member padding

    def register(left,right):
        nonlocal total
        if (left.ndim!=2 or right.shape!=left.shape or left.shape[1]!=11
                or left.dtype!=dtypes[0] or right.dtype!=dtypes[1]
                or not left.flags.c_contiguous or not right.flags.c_contiguous):
            return None
        # Keep the arrays alive in parts. Equal memory spans can occur
        # under distinct views of the same upload; never hash values.
        identity = (left.ctypes.data,right.ctypes.data,len(left))
        base = part_bases.get(identity)
        if base is None and staged is not None:
            prior = staged.group_bases.get(identity)
            # The weak references guard pointer reuse without retaining
            # consumed wire upload allocations for the life of the update.
            if prior is not None and prior[1]() is not None and prior[2]() is not None:
                base = prior[0]
        if base is None:
            base = total
            total += len(left)
            if total>np.iinfo(np.int32).max:
                return None
            part_bases[identity] = base
            parts.append((left,right))
        return base

    for rows,_,grouped in chunks:
        end = start+rows
        pair = [grouped.get(key) for key in keys]
        if any(group is None for group in pair):
            return None
        if all(len(group)==0 for group in pair):
            if counts[start:end].any():
                return None
            plans.append((start,end,None,None,None))
            start = end
            continue
        if not all(isinstance(group,_PocaIndexedGroupChunk) and
                   type(group.array) is _IndexedActionRows for group in pair):
            return None
        left,right = pair
        if (len(left.lengths)!=rows or not np.array_equal(left.lengths,counts[start:end])
                or not np.array_equal(left.lengths,right.lengths)
                or not np.array_equal(left.array.indices,right.array.indices)):
            return None
        a,b = left.array.table,right.array.table
        identity = (id(a),id(b))
        mapping = tables.get(identity)
        if mapping is None:
            if type(a) is _SegmentedActionTable and type(b) is _SegmentedActionTable:
                if (len(a.parts)!=len(b.parts)
                        or not np.array_equal(a.owners,b.owners)
                        or not np.array_equal(a.local,b.local)):
                    return None
                bases = [register(x,y) for x,y in zip(a.parts,b.parts)]
                if any(base is None for base in bases):
                    return None
                mapping = np.asarray(bases,dtype=np.int32)[a.owners]+a.local
            elif type(a) is np.ndarray and type(b) is np.ndarray:
                base = register(a,b)
                if base is None:
                    return None
                mapping = np.arange(base,base+len(a),dtype=np.int32)
            else:
                return None
            tables[identity] = mapping
        plans.append((start,end,mapping,left.array.indices,left.lengths))
        start = end

    # Include the one shared lookup and both numerical action types.
    row_bytes = 11*(4+8)
    if staged is None:
        if total*row_bytes+size*maximum*4>=size*maximum*row_bytes:
            return None
        lookup_rows = np.empty((maximum,size,1),dtype=np.int32)
        lookup = lookup_rows[:,:,0]
        continuous = np.empty((total,11),dtype=dtypes[0])
        discrete = np.empty((total,11),dtype=dtypes[1])
        continuous[0].fill(0)
        discrete[0].fill(0)
    else:
        # All writes are to reserved focal rows and newly assigned action
        # IDs. Existing views remain immutable if the backing grows.
        if not staged.reserve_group(total,maximum):
            return None
        if maximum==0:
            # Reclaimed storage can contain prior-update group indices.
            # An empty-group cohort publishes zero padding even if a
            # later fleet cohort raises the buffer's maximum group width.
            if staged.group_lookup is not None:
                staged.group_lookup[:,first:first+size].fill(0)
            staged.group_valid[first:first+size] = True
            return True
        # A later cohort may expose the entire retained lookup width. Pad
        # every reserved column, including positions above this cohort's
        # maximum, so recycled storage cannot expose prior-update action IDs.
        lookup_rows = staged.group_lookup[:,first:first+size]
        lookup = lookup_rows[:,:,0]
        continuous,discrete = staged.group_tables
    jobs = []
    for start,end,mapping,indices,lengths in plans:
        if mapping is None:
            lookup[:,start:end].fill(0)
        else:
            jobs.append((_IndexedActionRows(mapping[:,None],indices),
                         lengths,lookup_rows[:,start:end]))
    if jobs and not pad_action_jobs(jobs):
        for source,lengths,destination in jobs:
            pad_indexed_action_rows(source.table,source.indices,lengths,destination)
    def table_spans():
        cursor = original_total
        for left,right in parts:
            end = cursor+len(left)
            yield left,continuous[cursor:end]
            yield right,discrete[cursor:end]
            cursor = end
    from bees_native_observation_pack import copy_column_spans
    if not copy_column_spans(table_spans()):
        for array,destination in table_spans():
            destination[:] = array
    if staged is not None:
        import weakref
        cursor = original_total
        for left,right in parts:
            identity = (left.ctypes.data,right.ctypes.data,len(left))
            staged.group_bases[identity] = (cursor,weakref.ref(left),weakref.ref(right))
            cursor += len(left)
        staged.group_rows = total
        staged.group_valid[first:first+size] = True
        return True
    return {"lookup":torch.from_numpy(lookup),
            # The existing host lookup is also the exact action identity
            # metadata for CPU minibatch planning. No action payload copy.
            "lookup_cpu":lookup,
            "continuous":torch.from_numpy(continuous),
            "discrete":torch.from_numpy(discrete)}


def _poca_prepare_group_action_batch(buffers):
    import numpy as np
    from mlagents.trainers.buffer import BufferKey

    chunks = [getattr(buffer,"_bees_prepared_actions",None) for buffer in buffers]
    if not chunks or any(part is None or part[0]!=buffer.num_experiences
                         for part,buffer in zip(chunks,buffers)):
        return None
    size = sum(part[0] for part in chunks)
    result = []
    for key,dtype in ((BufferKey.GROUP_CONTINUOUS_ACTION,np.float32),
                      (BufferKey.GROUP_DISCRETE_ACTION,np.int64)):
        if not any(key in buffer for buffer in buffers):
            result.append(())
            continue
        arrays = _poca_merge_group_action_chunks(chunks,key,size,dtype)
        if arrays is None:
            return None
        result.append(arrays)
    return tuple(result)


def _poca_index_transfers(indices):
    """Reuse one CPU index and one transfer per consuming device."""
    from mlagents.torch_utils import torch

    cpu = torch.device("cpu")
    host = torch.as_tensor(indices,dtype=torch.long,device=cpu)
    cached = {cpu:host}
    pinned = None
    pin_available = True

    def index_on(device):
        nonlocal pinned,pin_available
        result = cached.get(device)
        if result is None:
            if device.type=="cuda" and pinned is None and pin_available:
                try:
                    pinned = host if host.is_pinned() else host.pin_memory()
                except RuntimeError:
                    pin_available = False
            result = transfer_tensor(pinned if pinned is not None else host,device,
                                     non_blocking=pinned is not None)
            cached[device] = result
        return result
    return index_on


def _poca_gather_transfer(tensor, dim, ids, device, *, non_blocking=False):
    """Gather immutable CPU columns directly into their DMA source."""
    from mlagents.torch_utils import torch

    if (non_blocking and tensor.device.type=="cpu" and device.type=="cuda"
            and not tensor.requires_grad):
        shape = list(tensor.shape)
        shape[dim] = ids.numel()
        try:
            selected = torch.empty(shape,dtype=tensor.dtype,device="cpu",pin_memory=True)
        except RuntimeError:
            # Pinning is an optimization, not a requirement for correctness.
            non_blocking = False
        else:
            torch.index_select(tensor,dim,ids,out=selected)
            return transfer_tensor(selected,device,non_blocking=True)
    return transfer_tensor(tensor.index_select(dim,ids),device,non_blocking=non_blocking)


def _poca_select_compact_group_actions(compact, ids, maximum, device, *, non_blocking=False):
    """Both consumers select exact group rows from the same indexed table."""
    from mlagents.torch_utils import torch

    selected = compact["lookup"][:maximum].index_select(1,ids)
    flat = selected.reshape(-1).to(dtype=torch.long)
    def gather(key):
        table = compact[key]
        return _poca_gather_transfer(table,0,flat.to(device=table.device),device,
                                     non_blocking=non_blocking).reshape(maximum,len(ids),-1)
    return gather("continuous"),gather("discrete")


def _poca_group_action_views(packed):
    """Vendor action objects are views of the same position-major matrices."""
    from mlagents.trainers.torch_entities.agent_action import AgentAction
    continuous,discrete = packed
    return [AgentAction(c,[d[...,i] for i in range(d.shape[-1])])
            for c,d in zip(continuous,discrete)]


def _poca_shared_group_actions(fixed, indices, maximum, device):
    """Read the prepared PPO group-action table for a critic cohort."""
    from mlagents.torch_utils import torch

    if not maximum:
        return [], []
    index_on = _poca_index_transfers(indices)
    compact = fixed.get("compact_group_actions")
    if compact is not None:
        ids = index_on(compact["lookup"].device)
        continuous,discrete = _poca_select_compact_group_actions(
            compact,ids,maximum,device,non_blocking=True)
    else:
        def gather(values):
            values = values[:maximum]
            first = values[0]
            if (device.type=="cuda" and first.device.type=="cpu"
                    and all(value.device==first.device and value.dtype==first.dtype
                            and value.shape==first.shape and not value.requires_grad
                            for value in values)):
                ids = index_on(first.device)
                try:
                    selected = torch.empty((len(values),len(ids),*first.shape[1:]),
                                           dtype=first.dtype,device="cpu",pin_memory=True)
                except RuntimeError:
                    pass
                else:
                    for position,value in enumerate(values):
                        torch.index_select(value,0,ids,out=selected[position])
                    return transfer_tensor(selected,device,non_blocking=True)
            selected = torch.stack([value.index_select(0,index_on(value.device))
                                    for value in values])
            return transfer_tensor(selected,device)
        continuous = gather(fixed["group_continuous"])
        discrete = gather(fixed["group_discrete"])
    packed = (continuous,discrete)
    return _poca_group_action_views(packed),packed


def _poca_group_actions_from_arrays(arrays,*,device,start=0,stop=None,maximum=None,packed=None):
    """Move prepared numerical rows directly to their consuming device.

    Split discrete branches only after the complete row matrix arrives.
    In particular, a secondary critic shard must not round-trip its
    actions through the primary GPU or transfer one branch at a time.
    """
    from itertools import zip_longest
    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction

    import numpy as np
    def move(arrays,dtype):
        if isinstance(arrays,np.ndarray):
            # A position-major allocation has one backing. Pack only
            # this shard and submit one transfer, not one per teammate.
            source = torch.from_numpy(np.ascontiguousarray(arrays[:maximum,start:stop]))
            received = transfer_tensor(source,device,dtype=dtype,non_blocking=True)
            if packed is not None:
                packed.append(received)
            return received.unbind(0)
        if packed is not None:
            packed.append(None)
        return [transfer_tensor(torch.from_numpy(array[start:stop]),device,
                                dtype=dtype,non_blocking=True)
                for array in arrays[:maximum]]

    continuous = move(arrays[0],torch.float32)
    discrete = move(arrays[1],torch.long)
    return [AgentAction(cont,None if disc is None else
                        [disc[...,i] for i in range(disc.shape[-1])])
            for cont,disc in zip_longest(continuous,discrete)]


def _build_poca_next_observation_buffer(trajectories, n_obs):
    """Represent one bootstrap observation per trajectory as an AgentBuffer."""

    from mlagents.trainers.buffer import AgentBuffer
    from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil

    buffer = AgentBuffer()
    for trajectory in trajectories:
        for obs_index in range(n_obs):
            buffer[ObsUtil.get_name_at(obs_index)].append(
                trajectory.next_obs[obs_index]
            )
            buffer[GroupObsUtil.get_name_at(obs_index)].append(
                [
                    groupmate_obs[obs_index]
                    for groupmate_obs in trajectory.next_group_obs
                ]
            )
    return buffer


def _poca_observed_bootstrap_members(trajectories):
    """Count exact vendor-visible bootstrap members without expanding wire rows.

    ML-Agents 1.1.0 MultiAgentNetworkBody._get_masks_from_nans masks
    each member iff its first observation scalar is NaN. Padding does not
    count. Unknown layouts retain the full reference bootstrap pass.
    """
    import numpy as np

    def visible(observations):
        if len(observations) != 1:
            return None
        row = observations[0]
        if isinstance(row, CollectorObservation):
            if row.width != BEES_OBSERVATION_SIZE:
                return None
            bits = row.first_scalar_bits()
            if bits is None:
                return None
            return not ((bits & 0x7f800000) == 0x7f800000 and
                        (bits & 0x007fffff) != 0)
        if (not isinstance(row, np.ndarray) or row.dtype != np.float32
                or row.shape != (BEES_OBSERVATION_SIZE,)):
            return None
        return not np.isnan(row[0])

    counts = np.empty(len(trajectories), dtype=np.int32)
    for index, trajectory in enumerate(trajectories):
        if not trajectory.next_group_obs:
            # The running maximum starts at one and cannot decrease.
            # Even a masked focal-only tail cannot change it.
            counts[index] = 1
            continue
        focal = visible(trajectory.next_obs)
        if focal is None:
            return None
        count = int(focal)
        for groupmate in trajectory.next_group_obs:
            present = visible(groupmate)
            if present is None:
                return None
            count += int(present)
        counts[index] = count
    return counts


def _poca_group_obs_tensors_from_buffer(
    policy,
    buffer,
    counts,
    device,
    *,
    factorized: bool = False,
):
    """Create group tensors for trajectory value evaluation.

    Factorized POCA transfers only real compact critic rows. Generic POCA keeps
    stock-equivalent NaN-padded full observations.
    """

    import numpy as np
    from mlagents.torch_utils import torch
    from mlagents.trainers.trajectory import GroupObsUtil

    counts = np.asarray(counts, dtype=np.int32)
    batch_size = int(counts.shape[0])
    max_groupmates = int(counts.max()) if counts.size else 0
    if max_groupmates <= 0:
        return []

    separated = []
    for obs_index, spec in enumerate(policy.behavior_spec.observation_specs):
        field = buffer[GroupObsUtil.get_name_at(obs_index)]
        positions = []
        for position in range(max_groupmates):
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if valid_rows.size == 0:
                continue
            rows = [field[int(row)][position] for row in valid_rows]
            compact = _poca_bounded_observation_tensor(rows, rows[0].shape).numpy()
            if factorized:
                from bees_mlagents_factorized_poca import (
                    compact_group_observation_numpy,
                )

                compact = compact_group_observation_numpy(compact)
            compact_tensor = torch.as_tensor(
                np.ascontiguousarray(compact),
                dtype=torch.float32,
                device=device,
            )
            if factorized or valid_rows.size == batch_size:
                # All rows present: the compact tensor is already the exact
                # dense POCA input, with no missing members to pad.
                positions.append(compact_tensor)
                continue

            padded = torch.full(
                (batch_size, *tuple(spec.shape)),
                float("nan"),
                dtype=torch.float32,
                device=device,
            )
            padded.index_copy_(
                0,
                torch.as_tensor(
                    valid_rows,
                    dtype=torch.long,
                    device=device,
                ),
                compact_tensor,
            )
            positions.append(padded)
        separated.append(positions)

    return [
        [separated[obs_index][position] for obs_index in range(len(separated))]
        for position in range(max_groupmates)
    ]


def _poca_staged_value_source(parts, counts, limits):
    """Join already-packed trajectory chunks without copying observation blocks."""
    import numpy as np

    if not parts or limits is None:
        return None
    size = len(counts)
    maximum = int(counts.max()) if size else 0
    if sum(part["rows"] for part in parts) != size:
        return None
    from bees_poca_compact_observations import complete_native_observation_cohorts
    parts = complete_native_observation_cohorts(parts)
    first_scalars_present = all(part.get("_bees_first_scalars_present", False)
                                for part in parts)

    def segmented_source():
        from bees_poca_compact_observations import PreparedObservationChunks
        result = PreparedObservationChunks.segmented_from_parts(parts,limits=limits)
        if not np.array_equal((result["groups"]>=0).sum(axis=1),counts):
            return None
        pool,presence,groups = result["pool"],result["presence"],result["groups"]
        fields = tuple(_PocaPackedGroupPosition(
            np.ascontiguousarray(groups[:,i]),pool,presence) for i in range(maximum))
        return {"current_obs":[pool],"groupmate_counts":counts,
                "_bees_first_scalars_present": first_scalars_present,
                "_dual_focal_presence":{name:mask[:size] for name,mask in presence.items()},
                "groupmate_obs":_PocaPackedGroupObs(
                    (fields,),groups.nbytes,focal_ids=np.arange(size,dtype=np.int32))}

    if len(parts) == 1:
        # The stager already placed focal rows first and extra group rows
        # last. For a single trajectory the value union is exactly that
        # immutable pool; no concatenation, allocation or remapping.
        part = parts[0]
        pool = part["pool"]
        groups = part["groups"]
        if not np.array_equal((groups >= 0).sum(axis=1), counts):
            return None
        presence = {name: np.ascontiguousarray(mask[:, :limits.get(name, mask.shape[1])])
                    for name, mask in part["presence"].items()}
        fields = tuple(_PocaPackedGroupPosition(
            np.ascontiguousarray(groups[:, i]), pool, presence)
            for i in range(maximum))
        return {"current_obs": [pool], "groupmate_counts": counts,
                "_bees_first_scalars_present": first_scalars_present,
                "_dual_focal_presence": {name:mask[:size] for name,mask in presence.items()},
                "groupmate_obs": _PocaPackedGroupObs(
                    (fields,), groups.nbytes, focal_ids=np.arange(size, dtype=np.int32))}
    try:
        # The same ship observation often occurs as a focal sample in
        # one trajectory and a groupmate in another. The staging worker
        # already computed lossless fingerprints. Intern only referenced
        # group identities against focal rows and earlier extras before
        # allocating the value union; retain every focal training sample.
        from bees_poca_compact_observations import (
            PreparedObservationChunks,indexed_wire_observation_union)
        selections = [(part, np.arange(part["rows"],dtype=np.int64)) for part in parts]
        groups = np.full((size, maximum), -1, dtype=np.int32)
        wire_maps,wire_extras,total_rows = indexed_wire_observation_union(parts)
        selections.extend((parts[i],rows) for i,rows in wire_extras)
        if maximum:
            bases = np.cumsum([0,*[part["rows"] for part in parts]],dtype=np.int64)
            fingerprints = [part.get("fingerprints") for part in parts]
            # Typed wire identities already supply the exact union map.
            # Only legacy fields require a separate reference discovery.
            referenced = [None if i in wire_maps else
                          np.unique(part["groups"][part["groups"]>=0])
                          for i,part in enumerate(parts)]
            needed = {keys[int(row)] for keys,refs in zip(fingerprints,referenced)
                      if keys is not None and refs is not None for row in refs}
            candidates = {}

            def intern(part_index, row, proposed):
                keys = fingerprints[part_index]
                if keys is None:
                    return proposed
                key = keys[row]
                if key not in needed:
                    return proposed
                matches = candidates.setdefault(key, [])
                pool = parts[part_index]["pool"]
                for other_index,other_row,identity in matches:
                    if ((other_index == part_index and other_row == row)
                            or fingerprints[other_index][other_row] is key
                            or PreparedObservationChunks._equal(
                                parts[other_index]["pool"],other_row,pool,row)):
                        return identity
                matches.append((part_index,row,proposed))
                return proposed

            if needed:
                for i,part in enumerate(parts):
                    keys = fingerprints[i]
                    if keys is not None:
                        for row,key in enumerate(keys[:part["rows"]]):
                            if key in needed:
                                intern(i,row,int(bases[i])+row)
            for i,part in enumerate(parts):
                lo,hi = int(bases[i]),int(bases[i+1])
                lookup = part["groups"]
                if i in wire_maps:
                    destination = groups[lo:hi,:lookup.shape[1]]
                    valid = lookup>=0
                    destination[valid] = wire_maps[i][lookup[valid]]
                    continue
                mapping = np.full(len(part["pool"]),-1,dtype=np.int32)
                mapping[:part["rows"]] = np.arange(lo,hi,dtype=np.int32)
                extras = []
                for row in referenced[i]:
                    row = int(row)
                    proposed = lo+row if row<part["rows"] else total_rows
                    identity = intern(i,row,proposed)
                    mapping[row] = identity
                    if row>=part["rows"] and identity==total_rows:
                        extras.append(row)
                        total_rows += 1
                if extras:
                    selections.append((part,np.asarray(extras,dtype=np.int64)))
                destination = groups[lo:hi,:lookup.shape[1]]
                valid = lookup>=0
                destination[valid] = mapping[lookup[valid]]
        if not np.array_equal((groups >= 0).sum(axis=1), counts):
            return None

        # Keep the exact deduplicated logical row map over existing blocks.
        # The forward plan selects only the required rows into its final
        # transfer buffer; a second complete host critic pool is redundant.
        from bees_poca_compact_observations import SegmentedCompactObservationPool
        offsets = np.empty(total_rows+1,dtype=np.int64)
        offsets[0] = 0
        physical_selections = []
        presence = {name:np.empty((total_rows,limits.get(name,mask.shape[1])),
                                  dtype=mask.dtype)
                    for name,mask in parts[0]["presence"].items()}
        part_indices = {id(part):i for i,part in enumerate(parts)}
        cursor = 0
        for part,rows in selections:
            if not len(rows):
                continue
            pool = part["pool"]
            end = cursor+len(rows)
            physical_selections.append((part_indices[id(part)],rows,cursor))
            row_selection = (slice(int(rows[0]),int(rows[-1])+1)
                             if int(rows[-1])-int(rows[0])+1==len(rows) else rows)
            if isinstance(row_selection,slice):
                lo,hi = row_selection.start,row_selection.stop
                offsets[cursor+1:end+1] = pool.offsets[lo+1:hi+1]
                offsets[cursor+1:end+1] += offsets[cursor]-pool.offsets[lo]
            else:
                np.cumsum(pool.offsets[rows+1]-pool.offsets[rows],
                          out=offsets[cursor+1:end+1])
                offsets[cursor+1:end+1] += offsets[cursor]
            for name,dest in presence.items():
                dest[cursor:end] = part["presence"][name][row_selection,:dest.shape[1]]
            cursor = end
        pool = SegmentedCompactObservationPool.from_selections(
            [part["pool"] for part in parts],physical_selections,offsets)
        fields = tuple(_PocaPackedGroupPosition(
            np.ascontiguousarray(groups[:, i]), pool, presence)
            for i in range(maximum))
        return {"current_obs": [pool], "groupmate_counts": counts,
                "_bees_first_scalars_present": first_scalars_present,
                "_dual_focal_presence": {name:mask[:size] for name,mask in presence.items()},
                "groupmate_obs": _PocaPackedGroupObs(
                    (fields,), groups.nbytes, focal_ids=np.arange(size, dtype=np.int32))}
    except MemoryError:
        return segmented_source()


def _evaluate_poca_trajectory_batch(
    trainer, merged, trajectories, current_observations_cpu, normalized_device_inputs=None,
    prepared_current_limits=None, prepared_current_parts=None, prepared_value_input=None,
    prepared_group_actions=None, normalize_current=False, source_buffers=None,
):
    """Evaluate feed-forward POCA value, baseline and bootstrap targets in batches."""

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction
    from mlagents.trainers.torch_entities.utils import ModelUtils
    from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
    from bees_hub_live_metrics import learner_gpu_priority
    from bees_mlagents_structured_policy import (
        reset_training_slot_limits,
        set_training_slot_limits,
        reset_training_packed_entity_plan,
        set_training_packed_entity_plan,
    )
    if trainer.policy.use_recurrent:
        raise RuntimeError(
            "Batched Bees POCA trajectory evaluation requires a feed-forward policy."
        )

    import numpy as np
    n_obs = len(trainer.policy.behavior_spec.observation_specs)
    # Full-team Monte Carlo returns never use critic bootstrap values.
    # Preserve the stock feed-forward critic's running maximum team size
    # from its exact first-scalar NaN mask, without encoding unused rows.
    # Other critics, unknown row layouts and other return modes keep the
    # reference forward path.
    from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
    body = trainer.optimizer.critic.network_body
    observed_bootstrap = (
        prepared_current_limits is not None
        and n_obs == 1
        and type(body) is MultiAgentNetworkBody
        and getattr(body.observation_encoder, "_bees", False)
        and hasattr(body, "_current_max_agents")
        and not getattr(trainer.optimizer, "_bees_factorized_poca", False)
        and all(getattr(t,"observed_team_tail",None) is not None for t in trajectories)
        and len(trainer.optimizer.reward_signals) == 1
        and "extrinsic" in trainer.optimizer.reward_signals
        and trainer.optimizer.reward_signals["extrinsic"].gamma == 1.0
        and trainer.hyperparameters.lambd == 1.0
    )
    bootstrap_members = ((prepared_value_input["bootstrap_members"]
                          if prepared_value_input is not None else
                          _poca_observed_bootstrap_members(trajectories))
                         if observed_bootstrap else None)
    skip_bootstrap = bootstrap_members is not None
    next_buffer = (None if skip_bootstrap else
                   _build_poca_next_observation_buffer(trajectories, n_obs))
    factorized_poca = bool(
        getattr(trainer.optimizer, "_bees_factorized_poca", False)
    )
    # CPU-only preparation must not hold the inference/optimizer GPU lock.
    current_counts = (prepared_value_input["counts"] if prepared_value_input is not None else
                      _poca_groupmate_counts(trainer.policy, merged, merged.num_experiences))
    current_valid_rows = (prepared_value_input["valid_rows"] if prepared_value_input is not None
                          else _poca_groupmate_valid_row_indices(current_counts))
    size = len(current_counts)
    # Reconstruct the vendor buffer only if the compact contract changes.
    # Original source buffers are still owned by the trainer.
    def require_merged():
        return _merge_agent_buffers(source_buffers,critic_only=True,
                                    prepared_group_actions=prepared_group_actions)
    if merged is None and not skip_bootstrap:
        merged = require_merged()
    if skip_bootstrap:
        next_cpu = []
    else:
        with learner_stage("trajectory.bootstrap_observations"):
            next_cpu = [
                _poca_bounded_observation_tensor(field, spec.shape)
                for field, spec in zip(ObsUtil.from_buffer(next_buffer, n_obs),
                                       trainer.policy.behavior_spec.observation_specs)
            ]
    if skip_bootstrap:
        slot_limits = prepared_current_limits
    elif prepared_current_limits is not None and not factorized_poca:
        # The staged compact chunks already scanned every focal and real group
        # row. Only the bootstrap rows can increase those exact prefix maxima.
        next_limits = _structured_training_slot_limits(
            trainer.policy, next_buffer, current_observations_cpu=next_cpu[0])
        slot_limits = {name: max(limit, next_limits[name])
                       for name, limit in prepared_current_limits.items()}
    else:
        slot_limits = _structured_training_slot_limits(
            trainer.policy,
            merged,
            extra_observations=[
                trajectory.next_obs if factorized_poca else
                (trajectory.next_obs, trajectory.next_group_obs)
                for trajectory in trajectories
            ],
            include_group_observations=not factorized_poca,
            current_observations_cpu=current_observations_cpu,
        )
    next_counts = (np.zeros(len(trajectories), dtype=np.int32) if skip_bootstrap else
                   _poca_groupmate_counts(
                       trainer.policy, next_buffer, next_buffer.num_experiences))
    next_valid_rows = _poca_groupmate_valid_row_indices(next_counts)

    def prepare_group_inputs(buffer, counts, parts=None):
        # Pack each real group position exactly once, outside GPU admission.
        # The same immutable CPU source serves either device placement and
        # the fallback if secondary memory admission fails.
        if parts is not None and n_obs == 1 and not factorized_poca:
            # The trajectory stager has already losslessly packed these
            # observations, including groupmates. Restore each group position
            # in bulk instead of unpacking individual collector wire rows again.
            positions = []
            maximum = int(counts.max()) if counts.size else 0
            for position in range(maximum):
                valid_rows = np.flatnonzero(counts > position)
                values = np.empty((len(valid_rows), BEES_OBSERVATION_SIZE), dtype=np.float32)
                offset = 0
                for part in parts:
                    lookup = part["groups"]
                    if position >= lookup.shape[1]:
                        continue
                    ids = lookup[:, position]
                    ids = ids[ids >= 0]
                    end = offset + len(ids)
                    if end > offset:
                        part["pool"].copy_selected_into(ids, values[offset:end])
                    offset = end
                if offset != len(valid_rows):
                    raise RuntimeError("Staged POCA group row count mismatch.")
                positions.append(_PocaPreparedGroupPosition(valid_rows, torch.from_numpy(values)))
            prepared = _PocaPreparedGroupObs((positions,), buffer.num_experiences)
        else:
            ragged = _PocaRaggedGroupObs(tuple(
                buffer[GroupObsUtil.get_name_at(i)] for i in range(n_obs)
            ))
            prepared = _poca_prepare_compact_group_obs(
                ragged, np.arange(buffer.num_experiences, dtype=np.int64), counts,
                factorized=factorized_poca,
            )
        positions = []
        nbytes = 0
        for field in prepared.fields:
            packed = []
            for position in field:
                if position is None:
                    packed.append(None)
                    continue
                lookup = np.full(buffer.num_experiences, -1, dtype=np.int32)
                lookup[position.valid_rows] = np.arange(len(position.valid_rows), dtype=np.int32)
                packed.append(_PocaPackedGroupPosition(lookup, position.values))
                nbytes += lookup.nbytes + position.values.numel() * position.values.element_size()
            positions.append(tuple(packed))
        return prepared, _PocaPackedGroupObs(positions, nbytes)

    import numpy as np
    current_prepared = current_packed = next_prepared = next_packed = None
    compact_source = None
    body = trainer.optimizer.critic.network_body
    if (prepared_current_parts is not None and not factorized_poca
            and next(trainer.optimizer.critic.parameters()).device.type == "cuda"
            and getattr(body.observation_encoder, "_bees", False)
            and len(getattr(body.observation_encoder, "processors", ())) == 1):
        with learner_stage("trajectory.group_cpu_preparation"):
            # For observed returns the staged limits already include all
            # required current rows. A lookahead built with the same limits
            # can be used without assembling another packed union.
            if (prepared_value_input is not None and prepared_value_input["source"] is not None
                    and prepared_value_input["limits"] == slot_limits):
                compact_source = prepared_value_input["source"]
            else:
                compact_source = _poca_staged_value_source(
                    prepared_current_parts, current_counts, slot_limits)
    forward_plans = (prepared_value_input["forward_plans"]
                     if prepared_value_input is not None and compact_source is not None
                     and compact_source is prepared_value_input["source"] else None)
    shared_indices = (prepared_value_input.get("shared_indices")
                        if prepared_value_input is not None
                        and compact_source is not None
                        and compact_source is prepared_value_input["source"]
                        else None)
    if merged is None and (compact_source is None or
            (current_counts.any() and shared_indices is None and prepared_group_actions is None)):
        merged = require_merged()
    if compact_source is None and current_observations_cpu is None:
        with learner_stage("trajectory.observations.copy"):
            current_observations_cpu = _poca_staged_focal_tensor(
                prepared_current_parts, size)
    # Packed preparation holds all real group rows until both value passes
    # finish. On a small RAM lease retain the previous streaming gather path.
    group_bytes = sum(int(np.prod(spec.shape)) * 4
                      for spec in trainer.policy.behavior_spec.observation_specs)
    estimated = ((0 if compact_source is not None else int(current_counts.sum(dtype=np.int64))) +
                 int(next_counts.sum(dtype=np.int64))) * group_bytes
    # The compact observed-return path already has every required input.
    # Do not sample host/cgroup capacity for a zero-work packing branch.
    cpus, available = ((1, None) if skip_bootstrap and compact_source is not None
                       else _poca_cpu_resources())
    if (available is not None and estimated <=
            max(0, available - POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES) // 2):
        with learner_stage("trajectory.group_cpu_preparation"):
            if skip_bootstrap:
                if compact_source is None:
                    current_prepared, current_packed = prepare_group_inputs(
                        merged, current_counts, prepared_current_parts)
            elif compact_source is not None:
                next_prepared, next_packed = prepare_group_inputs(next_buffer, next_counts)
            elif (size >= 512 and next_counts.sum() >= 32
                    and cpus >= 8):
                from bees_runtime_capacity import PocaExecutor
                with PocaExecutor() as executor:
                    future = executor.submit(prepare_group_inputs, next_buffer, next_counts)
                    current_prepared, current_packed = prepare_group_inputs(merged, current_counts, prepared_current_parts)
                    next_prepared, next_packed = future.result()
            else:
                current_prepared, current_packed = prepare_group_inputs(merged, current_counts, prepared_current_parts)
                next_prepared, next_packed = prepare_group_inputs(next_buffer, next_counts)
    slot_token = set_training_slot_limits(slot_limits)
    try:
        with learner_gpu_priority(), torch.no_grad():
            # Preserve per-cohort normalization and current critic weights,
            # but avoid relinquishing and synchronizing the GPU between them.
            if normalize_current:
                current_observations_cpu, normalized_device_inputs = (
                    _poca_normalize_trajectory_for_value(
                        trainer, prepared_current_parts, prepared_current_limits,
                        current_observations_cpu, prepared_value_input,
                        None if shared_indices is not None else compact_source))
            from mlagents.torch_utils import default_device
            direct_group_arrays = prepared_group_actions if current_counts.any() else None
            groupmate_actions = ([] if not current_counts.any() else
                                 None if direct_group_arrays is not None or shared_indices is not None else
                                 AgentAction.group_from_buffer(merged))
            _POCA_GROUP_BATCH_STATE.valid_rows = current_valid_rows
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            primary_device = next(trainer.optimizer.critic.parameters()).device
            normalized_current = (normalized_device_inputs or {}).get((primary_device, torch.float32))
            with learner_stage("trajectory.dual_device_values"):
                shared_values = _poca_try_dual_values(
                    trainer.optimizer, merged, [current_observations_cpu], groupmate_actions,
                    current_counts, slot_limits, packed_groups=current_packed,
                    primary_observations=normalized_current, compact_source=compact_source,
                    forward_plans=forward_plans,group_action_arrays=direct_group_arrays,
                    shared_indices=shared_indices,
                    shared_fixed=(prepared_value_input["shared_fixed"]
                                  if shared_indices is not None else None))
            packed_group_actions = []
            if shared_values is None and shared_indices is not None:
                groupmate_actions,packed_group_actions = _poca_shared_group_actions(
                    prepared_value_input["shared_fixed"],shared_indices,
                    int(current_counts.max(initial=0)),primary_device)
            elif shared_values is None and direct_group_arrays is not None:
                # Retain the original transferred position-major tensors,
                # not another stacked copy of their AgentAction views.
                groupmate_actions = _poca_group_actions_from_arrays(
                    direct_group_arrays,device=primary_device,
                    packed=packed_group_actions if compact_source is not None else None)
            if shared_values is not None:
                value_estimates, baseline_estimates = shared_values
            elif compact_source is not None:
                with learner_stage("trajectory.current_observations"):
                    current_obs, groupmate_obs, plan, dedup = _poca_dual_forward_inputs(
                        compact_source, (np.arange(size,dtype=np.int64)
                                         if shared_indices is None else shared_indices),
                        primary_device,plan=None if forward_plans is None else forward_plans["full"],
                        group_action_arrays=direct_group_arrays)
                    if dedup is not None:
                        # Even cohorts without enough identical pairs for
                        # deduplication already own these numerical matrices.
                        dedup["trajectory_action_tensors"] = packed_group_actions
                prior_dedup = getattr(_POCA_GROUP_BATCH_STATE, "dedup_plan", None)
                token = set_training_packed_entity_plan(plan, current_obs[0])
                _POCA_GROUP_BATCH_STATE.dedup_plan = dedup
                try:
                    with learner_stage("trajectory.critic_current"):
                        value_estimates, _ = trainer.optimizer.critic.critic_pass(
                            [current_obs] + groupmate_obs, memories=None,
                            sequence_length=size)
                    with learner_stage("trajectory.critic_baseline"):
                        if _poca_shared_duel_value(trainer.optimizer.critic, groupmate_obs, groupmate_actions):
                            baseline_estimates = value_estimates
                        else:
                            baseline_estimates, _ = trainer.optimizer.critic.baseline(
                                current_obs, (groupmate_obs, groupmate_actions),
                                memories=None, sequence_length=size)
                finally:
                    _POCA_GROUP_BATCH_STATE.dedup_plan = prior_dedup
                    reset_training_packed_entity_plan(token)
            else:
                with learner_stage("trajectory.current_observations"):
                    device = default_device()
                    # The actor and critic normalizers read the same focal
                    # tensor. Reuse its existing device copy when available.
                    current = normalized_current
                    if current is None:
                        current = current_observations_cpu.to(device=device)
                    current_obs = [current]
                    if current_prepared is None:
                        groupmate_obs = _poca_group_obs_tensors_from_buffer(
                            trainer.policy, merged, current_counts, device, factorized=factorized_poca)
                    else:
                        groupmate_obs = (
                            _poca_transfer_prepared_group_obs_compact(current_prepared, device)
                            if factorized_poca else
                            _poca_expand_prepared_group_obs(current_prepared, device)
                        )
                all_obs = [current_obs] + groupmate_obs
                with learner_stage("trajectory.critic_current"):
                    value_estimates, _ = trainer.optimizer.critic.critic_pass(
                        all_obs,
                        memories=None,
                        sequence_length=size,
                    )
                with learner_stage("trajectory.critic_baseline"):
                    if _poca_shared_duel_value(trainer.optimizer.critic, groupmate_obs, groupmate_actions):
                        baseline_estimates = value_estimates
                    else:
                        baseline_estimates, _ = trainer.optimizer.critic.baseline(
                            current_obs,
                            (groupmate_obs, groupmate_actions),
                            memories=None,
                            sequence_length=size,
                        )

            # The current group inputs have served both critic passes.
            # Drop CPU staging before the bootstrap pass.
            current_prepared = current_packed = compact_source = None
            if skip_bootstrap:
                # This helper adds the focal member; subtract one from
                # the authoritative total (which can include a masked focal).
                _poca_prepare_parallel_max_agents(trainer.optimizer, bootstrap_members-1)
                # This exact observed-return path still needs CPU values
                # for episode statistics and float32 advantage bookkeeping.
                # Transfer both heads in one operation, retaining their
                # small immutable GPU allocation for the frozen PPO cache.
                from mlagents.trainers.poca.optimizer_torch import TorchPOCAOptimizer
                device_values = None
                if (type(trainer.optimizer.critic) is TorchPOCAOptimizer.POCAValueNetwork
                        and trainer.should_still_train
                        and set(value_estimates)=={"extrinsic"}
                        and set(baseline_estimates)=={"extrinsic"}):
                    value,baseline = value_estimates["extrinsic"],baseline_estimates["extrinsic"]
                    if (value.device.type=="cuda" and baseline.device==value.device
                            and value.dtype==baseline.dtype==torch.float32
                            and value.shape==baseline.shape==(size,)):
                        try:
                            # Own the allocation independently of any
                            # reusable critic output or graph workspace.
                            device_values = torch.stack((value,) if baseline is value else
                                                        (value,baseline)).detach()
                        except torch.cuda.OutOfMemoryError:
                            device_values = None
                if device_values is not None:
                    host = ModelUtils.to_numpy(device_values)
                    value_numpy = {"extrinsic":host[0]}
                    baseline_numpy = {"extrinsic":host[-1]}
                else:
                    value_numpy = {name: ModelUtils.to_numpy(value) for name,value in value_estimates.items()}
                    baseline_numpy = (value_numpy if baseline_estimates is value_estimates else
                                      {name: ModelUtils.to_numpy(value) for name,value in baseline_estimates.items()})
                return (value_numpy,baseline_numpy,
                        {"extrinsic": np.zeros(len(trajectories), dtype=np.float32)},device_values)
            _POCA_GROUP_BATCH_STATE.valid_rows = next_valid_rows
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            with learner_stage("trajectory.critic_bootstrap"):
                # A tiny bootstrap batch does not amortize refreshing and
                # transferring the secondary critic. Preserve its actual value
                # pass (including the running group-size maximum) on the primary.
                shared_bootstrap = None
                if next_buffer.num_experiences >= 128:
                    shared_bootstrap = _poca_try_dual_values(
                        trainer.optimizer, next_buffer, next_cpu, None, next_counts, slot_limits,
                        packed_groups=next_packed)
                if shared_bootstrap is not None:
                    next_value_estimates = shared_bootstrap[0]
                else:
                    next_obs = [tensor.to(device=default_device()) for tensor in next_cpu]
                    if next_prepared is None:
                        next_groupmate_obs = _poca_group_obs_tensors_from_buffer(
                            trainer.policy, next_buffer, next_counts, next_obs[0].device,
                            factorized=factorized_poca)
                    else:
                        next_groupmate_obs = (
                            _poca_transfer_prepared_group_obs_compact(next_prepared, next_obs[0].device)
                            if factorized_poca else
                            _poca_expand_prepared_group_obs(next_prepared, next_obs[0].device)
                        )
                    next_value_estimates, _ = trainer.optimizer.critic.critic_pass(
                        [next_obs] + next_groupmate_obs,
                        memories=None,
                        sequence_length=next_buffer.num_experiences,
                    )
            # Keep the device priority through the final synchronization and
            # device-to-host copies, not only through kernel submission.
            value_numpy = {name: ModelUtils.to_numpy(value) for name,value in value_estimates.items()}
            baseline_numpy = (value_numpy if baseline_estimates is value_estimates else
                              {name: ModelUtils.to_numpy(value) for name,value in baseline_estimates.items()})
            return (value_numpy,baseline_numpy,
                    {name: ModelUtils.to_numpy(value) for name,value in next_value_estimates.items()},None)
    finally:
        reset_training_slot_limits(slot_token)
        _POCA_GROUP_BATCH_STATE.valid_rows = None
        _POCA_GROUP_BATCH_STATE.encoded_cache = None


def _poca_append_policy_segment(segments,start,end,collected):
    """Coalesce adjacent experience from the same learner version."""
    if segments and segments[-1][1]==start and segments[-1][2]==collected:
        segments[-1] = (segments[-1][0],end,collected)
    else:
        segments.append((start,end,collected))


def _poca_finish_episode_reward_stats(trainer, agent_id):
    """Stock episode statistics retain zero entries for retired episode IDs."""
    from mlagents.trainers.trainer.rl_trainer import RLTrainer
    trainer._update_end_episode_stats(agent_id, trainer.optimizer)
    # Preserve the contract of custom hooks. The stock dictionaries are
    # defaultdicts; the next episode starts from zero even if an ID repeats.
    if getattr(trainer._update_end_episode_stats, "__func__", None) is RLTrainer._update_end_episode_stats:
        for rewards in trainer.collected_rewards.values():
            rewards.pop(agent_id, None)


def _complete_poca_trajectory(
    trainer,
    trajectory,
    agent_buffer_trajectory,
    value_estimates,
    baseline_estimates,
    value_next,
    prepared_rewards=None,
    prepared_mc_returns=None,
    prepared_reward_totals=None,
    device_value_span=None,
):
    """Finish stock ML-Agents 1.1.0 POCA bookkeeping after batched value inference."""

    import numpy as np
    from mlagents_envs.side_channel.stats_side_channel import (
        StatsAggregationMethod,
    )
    from mlagents.trainers.buffer import BufferKey, RewardSignalUtil
    from mlagents.trainers.trainer.trainer_utils import lambda_return

    agent_id = trajectory.agent_id
    # The compact feed-forward path already owns typed action chunks.
    # Retain new scalar targets in exactly the same representation instead
    # of manufacturing one Python scalar per row only to tensorize it again.
    # Custom/prepopulated fields continue through the stock mutation path.
    typed_targets = getattr(agent_buffer_trajectory,"_bees_prepared_actions",None) is not None

    def store_target(key,values,*,replace=False):
        field = agent_buffer_trajectory[key]
        if (typed_targets and not len(field) and isinstance(values,np.ndarray)
                and values.ndim==1 and len(values)==agent_buffer_trajectory.num_experiences):
            array = np.ascontiguousarray(values)
            agent_buffer_trajectory[key] = TypedActionField(
                array,padding_value=field.padding_value)
            return array
        if replace:
            field.set(values)
        else:
            field.extend(values)
        return values

    for name, values in value_estimates.items():
        store_target(RewardSignalUtil.value_estimates_key(name),values)
        store_target(RewardSignalUtil.baseline_estimates_key(name),baseline_estimates[name])
        trainer._stats_reporter.add_stat(
            f"Policy/{trainer.optimizer.reward_signals[name].name.capitalize()} "
            "Baseline Estimate",
            np.mean(baseline_estimates[name]),
        )
        trainer._stats_reporter.add_stat(
            f"Policy/{trainer.optimizer.reward_signals[name].name.capitalize()} "
            "Value Estimate",
            np.mean(value_estimates[name]),
        )

    if prepared_reward_totals is None:
        environment_total = np.sum(agent_buffer_trajectory[BufferKey.ENVIRONMENT_REWARDS])
        group_total = np.sum(agent_buffer_trajectory[BufferKey.GROUP_REWARD])
    else:
        environment_total,group_total,_ = prepared_reward_totals
    trainer.collected_rewards["environment"][agent_id] += environment_total
    trainer.collected_group_rewards[agent_id] += group_total

    evaluated_rewards = {}
    for name, reward_signal in trainer.optimizer.reward_signals.items():
        evaluate_result = (prepared_rewards[name] if prepared_rewards is not None else
                           reward_signal.evaluate(agent_buffer_trajectory)*reward_signal.strength)
        evaluated_rewards[name] = store_target(RewardSignalUtil.rewards_key(name),evaluate_result)
        trainer.collected_rewards[name][agent_id] += (
            prepared_reward_totals[2][name] if prepared_reward_totals is not None
            else np.sum(evaluate_result))

    def reuse_array(key, values, dtype=None):
        field = agent_buffer_trajectory[key]
        # Sequence-one get_batch() returns a complete list slice. Fresh
        # trajectory fields contain exactly these already-materialized rows.
        # Preserve the full-field semantics if a custom buffer had prior rows.
        return np.asarray(values if len(field) == len(values) else field, dtype=dtype)

    tmp_advantages = []
    finalized_targets = {}
    for name in trainer.optimizer.reward_signals:
        local_rewards = reuse_array(
            RewardSignalUtil.rewards_key(name), evaluated_rewards[name], np.float32)
        baseline_estimate = reuse_array(
            RewardSignalUtil.baseline_estimates_key(name), baseline_estimates[name])
        v_estimates = reuse_array(
            RewardSignalUtil.value_estimates_key(name), value_estimates[name])

        observed_tail = getattr(trajectory, "observed_team_tail", None)
        continuation = value_next[name]
        if observed_tail is not None:
            signal = trainer.optimizer.reward_signals[name]
            if (name != "extrinsic" or signal.gamma != 1.0
                    or trainer.hyperparameters.lambd != 1.0
                    or len(trainer.optimizer.reward_signals) != 1):
                raise RuntimeError("Observed team returns require undiscounted extrinsic Monte Carlo targets.")
            # The segment's actual group rewards remain unchanged. Its suffix
            # includes only subsequent team rewards, never individual rewards
            # after this ship's death or fabricated decisions.
            continuation = float(observed_tail) * signal.strength

        gamma = trainer.optimizer.reward_signals[name].gamma
        lambd = trainer.hyperparameters.lambd
        # The vendor recurrence stores float32 at each step. Seed its last
        # element first, then accumulate in the same reverse order and dtype.
        # Retain the stock path for other targets and nonfinite critic values.
        if (gamma == 1.0 and lambd == 1.0 and local_rewards.ndim == 1
                and local_rewards.size and np.isfinite(local_rewards).all()
                and np.isfinite(v_estimates).all()
                and np.asarray(continuation).size == 1
                and np.isfinite(continuation).all()):
            if (prepared_mc_returns is not None and name in prepared_mc_returns
                    and len(agent_buffer_trajectory[RewardSignalUtil.rewards_key(name)])==len(local_rewards)
                    and len(prepared_mc_returns[name])==len(local_rewards)):
                lambd_returns = prepared_mc_returns[name]
            else:
                reversed_rewards = local_rewards[::-1].copy()
                reversed_rewards[0] = local_rewards[-1] + gamma * np.asarray(continuation).reshape(-1)[0]
                np.add.accumulate(reversed_rewards, dtype=local_rewards.dtype, out=reversed_rewards)
                lambd_returns = reversed_rewards[::-1]
        else:
            lambd_returns = lambda_return(
                r=local_rewards,
                value_estimates=v_estimates,
                gamma=gamma,
                lambd=lambd,
                value_next=continuation,
            )
        local_advantage = (
            np.asarray(lambd_returns)
            - np.asarray(baseline_estimate)
        )
        lambd_returns = store_target(RewardSignalUtil.returns_key(name),lambd_returns,replace=True)
        local_advantage = store_target(RewardSignalUtil.advantage_key(name),local_advantage,replace=True)
        tmp_advantages.append(local_advantage)
        # Reuse the exact arrays already used by stock trajectory bookkeeping.
        # The update cache need not reconstruct these scalars from Python lists.
        finalized_targets[RewardSignalUtil.returns_key(name)] = np.ascontiguousarray(lambd_returns,dtype=np.float32)
        finalized_targets[RewardSignalUtil.value_estimates_key(name)] = np.ascontiguousarray(v_estimates,dtype=np.float32)
        finalized_targets[RewardSignalUtil.baseline_estimates_key(name)] = np.ascontiguousarray(baseline_estimate,dtype=np.float32)

    global_advantages = (
        np.asarray(tmp_advantages[0], dtype=np.float32)
        if len(tmp_advantages) == 1
        else np.mean(np.asarray(tmp_advantages, dtype=np.float32), axis=0)
    )
    global_advantages = store_target(BufferKey.ADVANTAGES,global_advantages,replace=True)
    finalized_targets[BufferKey.ADVANTAGES] = np.ascontiguousarray(global_advantages,dtype=np.float32)
    agent_buffer_trajectory._bees_finalized_targets = finalized_targets
    # Only retain device outputs if the exact host views became the
    # authoritative scalar targets. Custom/prepopulated buffers can use
    # the original CPU promotion path without changing their semantics.
    if device_value_span is not None:
        value_key = RewardSignalUtil.value_estimates_key("extrinsic")
        baseline_key = RewardSignalUtil.baseline_estimates_key("extrinsic")
        if (not typed_targets or value_key not in finalized_targets
                or baseline_key not in finalized_targets
                or not np.shares_memory(finalized_targets[value_key],value_estimates["extrinsic"])
                or not np.shares_memory(finalized_targets[baseline_key],baseline_estimates["extrinsic"])):
            device_value_span = None
    target = trainer.update_buffer
    before = target.num_experiences
    trainer._append_to_update_buffer(agent_buffer_trajectory)
    after = trainer.update_buffer.num_experiences
    if after>before:
        target = trainer.update_buffer
        spans = [] if before==0 else getattr(target,"_bees_device_value_spans",None)
        if (spans is not None and device_value_span is not None
                and device_value_span[2]-device_value_span[1]==after-before
                and getattr(target,"_bees_action_chunks",None) is not None
                and not (isinstance(target, _PocaPreparedUpdateBuffer)
                         and target.target_column(BufferKey.ADVANTAGES) is not None)):
            pack,lo,hi = device_value_span
            if spans and spans[-1][0] is pack and spans[-1][2]==lo:
                spans[-1] = (pack,spans[-1][1],hi)
            else:
                spans.append(device_value_span)
        else:
            # Coverage is all-or-nothing. Drop retained GPU allocations
            # immediately if any part used the stock/custom append path.
            spans = None
        target._bees_device_value_spans = spans
    if before == 0:
        trainer.update_buffer._bees_policy_segments = []
    collected = getattr(trajectory, 'collection_learner_update', None)
    if type(collected) is int and after > before:
        segments = getattr(trainer.update_buffer, '_bees_policy_segments', None)
        if segments is None:
            segments = trainer.update_buffer._bees_policy_segments = []
        _poca_append_policy_segment(segments,before,after,collected)

    if trajectory.done_reached:
        _poca_finish_episode_reward_stats(trainer, agent_id)
        if not trajectory.all_group_dones_reached:
            trainer.collected_group_rewards.pop(agent_id)

    if trajectory.all_group_dones_reached and trajectory.done_reached:
        trainer.stats_reporter.add_stat(
            "Environment/Group Cumulative Reward",
            trainer.collected_group_rewards.get(agent_id, 0),
            aggregation=StatsAggregationMethod.HISTOGRAM,
        )
        trainer.collected_group_rewards.pop(agent_id)


def _append_poca_cohort_field(target, key, fields, rows):
    """Append one column of immutable chunks without building trajectory buffers."""
    if all(isinstance(field, TypedObservationField) for field in fields):
        combined = TypedObservationField(padding_value=fields[0].padding_value)
        combined.parts = [part for field in fields for part in field.parts]
        combined.count = rows
        combined.group_plan = fields[0].group_plan if len(fields) == 1 else None
        combined.append_to(target, key)
        return
    if all(isinstance(field, TypedActionField) for field in fields):
        parts = [part for field in fields for part in field.parts]
        if parts:
            first, lengths = parts[0]
            if all((other_lengths is None) == (lengths is None)
                   and array.shape[1:] == first.shape[1:]
                   and array.dtype == first.dtype
                   for array, other_lengths in parts):
                combined = TypedActionField(padding_value=fields[0].padding_value)
                combined.parts = parts
                combined.count = rows
                combined.append_to(target, key)
                return
    # Preserve the existing typed/stock behavior for heterogeneous columns.
    from itertools import chain
    if not any(isinstance(field, (TypedActionField, TypedObservationField))
               for field in fields):
        destination = target[key]
        if isinstance(destination, (TypedActionField, TypedObservationField)):
            destination = target[key] = destination.to_stock()
        destination.extend(chain.from_iterable(fields))
        return
    for field in fields:
        if isinstance(field, (TypedActionField, TypedObservationField)):
            field.append_to(target, key)
        else:
            destination = target[key]
            if isinstance(destination, (TypedActionField, TypedObservationField)):
                destination = target[key] = destination.to_stock()
            destination.extend(field)


class _PocaPreparedUpdateBuffer:
    """Authoritative compact observation and numerical action/target chunks.

    No growing AgentBuffer columns exist on this path. Keep only the
    original fields not represented by those chunks for an exact, rare
    vendor fallback. Reconstruct optimizer fields from the same numerical
    data only if the cached consumer cannot accept the frozen update.
    """
    def __init__(self, keys, *, defer_registration=False, target_capacity=0,
                 target_tensor=None):
        from bees_poca_compact_observations import PreparedObservationChunks

        self._keys = set(keys)
        # The four finalized optimizer columns are small, but their
        # trajectory-fragmented representation is expensive to rejoin.
        # Allocate only for the admitted buffer, not speculative lookahead.
        self._target_capacity = int(target_capacity)
        self._target_tensor = target_tensor
        self._target_storage = None if target_tensor is None else target_tensor.numpy()
        self._target_rows = 0
        self._records = []
        self._stock = None
        self.num_experiences = 0
        self._bees_action_chunks = []
        # Register immutable source parts once, at lookahead or freeze.
        self._bees_observation_chunks = PreparedObservationChunks(
            defer_registration=defer_registration)
        self._bees_observation_suffix = {}
        self._bees_policy_segments = []
        self._bees_device_value_spans = []
        self._bees_compact_buffer_rows = True

    def keys(self):
        return self._keys

    def __contains__(self, key):
        return key in self._keys

    @staticmethod
    def record(buffer, part, action, replacements, keys):
        from mlagents.trainers.buffer import BufferKey, RewardSignalUtil
        from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil

        if (part is None or action is None or replacements is None
                or part["rows"] != action[0] or not action[0]
                or len(part["groups"]) != action[0]
                or len(part["pool"]) < action[0]):
            return None
        focal, group = ObsUtil.get_name_at(0), GroupObsUtil.get_name_at(0)
        if not all(key in replacements and len(replacements[key]) == action[0]
                   for key in (focal, group)):
            return None
        fixed, grouped = action[1:]
        if not all(key in fixed for key in (
                BufferKey.CONTINUOUS_ACTION, BufferKey.DISCRETE_ACTION,
                BufferKey.ACTION_MASK, BufferKey.MASKS, BufferKey.ADVANTAGES,
                BufferKey.CONTINUOUS_LOG_PROBS, BufferKey.DISCRETE_LOG_PROBS,
                RewardSignalUtil.returns_key("extrinsic"),
                RewardSignalUtil.value_estimates_key("extrinsic"),
                RewardSignalUtil.baseline_estimates_key("extrinsic"))):
            return None
        if not keys.issuperset(fixed):
            return None
        if not all(key in grouped for key in (
                BufferKey.GROUP_CONTINUOUS_ACTION, BufferKey.GROUP_DISCRETE_ACTION)):
            return None
        # The indexed action table already owns the exact ragged rows.
        # Only older padded group columns need their original field for
        # fallback; no second numerical copy is made for any field.
        residual = {key: buffer[key] for key in keys
                    if key not in (focal, group) and key not in fixed
                    and not isinstance(grouped.get(key), _PocaIndexedGroupChunk)}
        return part, action, residual

    def retain(self, records, *, finalized_targets=None):
        rows = sum(record[1][0] for record in records)
        self._retain_targets(records, rows, finalized_targets)
        self._records.extend(records)
        self.num_experiences += rows

    @staticmethod
    def _optimizer_target_keys():
        from mlagents.trainers.buffer import BufferKey, RewardSignalUtil

        return (BufferKey.ADVANTAGES,
                RewardSignalUtil.returns_key("extrinsic"),
                RewardSignalUtil.value_estimates_key("extrinsic"),
                RewardSignalUtil.baseline_estimates_key("extrinsic"))

    def _retain_targets(self, records, rows, finalized_targets):
        """Write targets once in admitted FIFO order, before freezing the update."""
        import numpy as np

        if not self._target_capacity or self._target_rows != self.num_experiences:
            return
        keys = self._optimizer_target_keys()
        before = self.num_experiences
        end = before + rows
        try:
            if self._target_storage is None or end > self._target_storage.shape[1]:
                old = self._target_storage
                capacity = max(end, self._target_capacity,
                               0 if old is None else 2 * old.shape[1])
                # The final five (or six) rows are also the optimizer's
                # transfer pack. Keep the raw advantages separate until
                # normalization, and write directly into pinned storage
                # on GPU jobs instead of repacking at update promotion.
                from mlagents.torch_utils import default_device, torch
                shape = (len(keys)+3, capacity)
                # Preserve the actual torch allocation context through
                # DMA, not a tensor recreated from an offset NumPy view.
                self._target_tensor = None
                if default_device().type == "cuda":
                    try:
                        self._target_tensor = torch.empty(
                            shape,dtype=torch.float32,device="cpu",pin_memory=True)
                    except RuntimeError:
                        pass
                if self._target_tensor is None:
                    # Preserve the old NumPy allocation/fallback contract
                    # if pinning is unavailable or this is a CPU job.
                    self._target_storage = np.empty(shape,dtype=np.float32)
                    self._target_tensor = torch.from_numpy(self._target_storage)
                else:
                    self._target_storage = self._target_tensor.numpy()
                if old is not None:
                    self._target_storage[:len(keys), :before] = old[:len(keys), :before]
            if finalized_targets is not None:
                # Cohort completion already produced contiguous arrays.
                # Never split and rejoin them to build the PPO cache.
                for index, key in enumerate(keys):
                    column = finalized_targets[key]
                    if column.shape != (rows,) or column.dtype != np.float32:
                        raise ValueError("Unexpected native PPO target column layout")
                    self._target_storage[index, before:end] = column
            else:
                # Boundary trajectories use exactly the same admitted rows.
                cursor = before
                for _, (count, fixed, _), _ in records:
                    for index, key in enumerate(keys):
                        offset = cursor
                        for column in _poca_column_parts(fixed[key]):
                            if column.ndim != 1 or column.dtype != np.float32:
                                raise ValueError("Unexpected native PPO target column layout")
                            stop = offset + len(column)
                            if stop > cursor + count:
                                raise ValueError("Unexpected native PPO target row count")
                            self._target_storage[index, offset:stop] = column
                            offset = stop
                        if offset != cursor + count:
                            raise ValueError("Unexpected native PPO target row count")
                    cursor += count
            # Once committed, the per-trajectory fallback descriptors
            # reference the same final target allocation as the optimizer.
            cursor = before
            for _,(count,fixed,_),_ in records:
                stop = cursor+count
                for index,key in enumerate(keys):
                    fixed[key] = self._target_storage[index,cursor:stop]
                cursor = stop
            self._target_rows = end
        except (KeyError, ValueError, MemoryError):
            # The retained records remain the exact compatibility source.
            self._target_storage = None
            self._target_tensor = None
            self._target_rows = -1

    def target_column(self, key):
        if (self._stock is not None or self._target_storage is None
                or self._target_rows != self.num_experiences):
            return None
        keys = self._optimizer_target_keys()
        if key not in keys:
            return None
        return self._target_storage[keys.index(key), :self._target_rows]

    def finalize_scalar_pack(self,cache,normalized_advantages):
        """Use the admitted storage itself as the final homogeneous GPU upload."""
        from mlagents.torch_utils import torch
        import numpy as np

        if (self.target_column(self._optimizer_target_keys()[0]) is None
                or set(cache["returns"])!={"extrinsic"} or normalized_advantages is None):
            return
        storage = self._target_storage
        size = self.num_experiences
        weights = cache["sample_weights"]
        movement = cache.get("movement_activity")
        if not (isinstance(weights,torch.Tensor) and weights.device.type=="cpu"
                and weights.dtype==torch.float32 and weights.shape==(size,)):
            return
        if movement is not None and not (
                isinstance(movement,torch.Tensor) and movement.device.type=="cpu"
                and movement.dtype==torch.float32 and movement.shape==(size,)):
            return
        # Rows 1..3 are the admitted return/value/baseline columns.
        # Row 0 stays raw for compatibility; row 4 receives the normalized
        # advantages exactly once, then weights and optional movement.
        if normalized_advantages.ctypes.data != storage[4].ctypes.data:
            np.copyto(storage[4,:size],normalized_advantages)
        np.copyto(storage[5,:size],weights.numpy())
        names = [("returns","extrinsic"),("old_values","extrinsic"),
                 ("old_baselines","extrinsic"),(None,"advantages"),
                 (None,"sample_weights")]
        if movement is not None:
            np.copyto(storage[6,:size],movement.numpy())
            names.append((None,"movement_activity"))
        host = self._target_tensor[1:1+len(names),:size]
        # This is a descriptor of existing field storage, not a second
        # tensor cache. It is intentionally not counted twice in admission.
        cache["_admitted_scalar_pack"] = (host,tuple(names))
        for i,(parent,key) in enumerate(names):
            owner = cache if parent is None else cache[parent]
            owner[key] = host[i]

    def materialize(self):
        """Build the stock representation only at a compatibility boundary."""
        if self._stock is not None:
            return self._stock
        if self.num_experiences and not self._records:
            raise RuntimeError("PPO source fields already released to the numerical optimizer cache.")
        import numpy as np
        from mlagents.trainers.buffer import AgentBuffer
        from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil
        from bees_poca_compact_observations import _CompletedObservationTable

        stock = AgentBuffer()
        focal, group = ObsUtil.get_name_at(0), GroupObsUtil.get_name_at(0)
        # Preserve the original row order for every field, including reward
        # fields that are not consumed by the cached PPO optimizer.
        for part, (rows, fixed, grouped), residual in self._records:
            table = _CompletedObservationTable(part["pool"], [])
            groups = part["groups"]
            fields = {
                focal: TypedObservationField(table, np.arange(rows, dtype=np.int32), None),
                group: TypedObservationField(table,
                    np.ascontiguousarray(groups[groups >= 0], dtype=np.int32),
                    np.count_nonzero(groups >= 0, axis=1).astype(np.int32, copy=False)),
                **residual,
            }
            for key, column in fixed.items():
                field = TypedActionField(padding_value=stock[key].padding_value)
                field.parts = [(array, None) for array in _poca_column_parts(column)]
                field.count = rows
                fields[key] = field
            for key, value in grouped.items():
                if isinstance(value, _PocaIndexedGroupChunk):
                    fields[key] = TypedActionField(value.array, value.lengths,
                                                   padding_value=stock[key].padding_value)
            for key in self._keys:
                _append_poca_cohort_field(stock, key, [fields[key]], rows)
        for name in ("_bees_action_chunks", "_bees_observation_chunks",
                     "_bees_observation_suffix", "_bees_policy_segments",
                     "_bees_device_value_spans", "_bees_compact_buffer_rows"):
            setattr(stock, name, getattr(self, name))
        if stock.num_experiences != self.num_experiences:
            raise RuntimeError("Materialized PPO buffer row count differs from its numerical source.")
        self._stock = stock
        return stock

    def __getitem__(self, key):
        return self.materialize()[key]

    def __setitem__(self, key, value):
        self.materialize()[key] = value

    def release_sources(self):
        # Once the optimizer owns the finished numerical cache, there is
        # no future stock reader. Release fallback-only fields immediately.
        self._records.clear()
        self._stock = None
        self._target_storage = None
        self._target_tensor = None
        self._target_rows = -1

    def reset_agent(self):
        self.release_sources()
        self.num_experiences = 0
        self._target_rows = 0
        self._bees_action_chunks = None
        self._bees_observation_chunks = None
        self._bees_observation_suffix = None
        self._bees_policy_segments = []
        self._bees_device_value_spans = None


def _new_poca_prepared_buffer(trainer, keys, parts):
    plan = getattr(trainer,"_bees_poca_next_cache",None)
    # The last whole trajectory can cross the nominal PPO threshold.
    capacity = int(trainer.hyperparameters.buffer_size) + max(
        1, int(getattr(trainer.trainer_settings, "time_horizon", 1)))
    spare = getattr(trainer, "_bees_idle_target_tensor", None)
    trainer._bees_idle_target_tensor = None
    target_rows = len(_PocaPreparedUpdateBuffer._optimizer_target_keys()) + 3
    if (spare is not None and (spare.ndim != 2 or spare.shape[0] != target_rows
            or not capacity <= spare.shape[1] <= capacity * 5 // 4)):
        spare = None
    # Only the completed optimizer can publish an idle pinned target pack.
    # Reuse its allocation without reusing any previous update's values.
    return _PocaPreparedUpdateBuffer(keys,
        defer_registration=(bool(plan and plan[0] is not None)
                            or any(part.get("_bees_native_cohort") is not None
                                   for part in parts)),
        target_capacity=capacity,target_tensor=spare)


def _try_complete_prepared_mc_cohort(trainer, trajectories, buffers, values,
                                     baselines, prepared_mc, device_values):
    """Complete an observed-team cohort with shared numerical target columns.

    Only the exact native feed-forward contract is eligible. Summary/save
    crossings, custom providers, incomplete staging and nonfinite values
    retain the per-trajectory implementation.
    """
    import numpy as np
    from mlagents.trainers.buffer import BufferKey, RewardSignalUtil
    from mlagents.trainers.trainer.rl_trainer import RLTrainer
    from mlagents.trainers.poca.trainer import POCATrainer
    from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider
    from mlagents_envs.side_channel.stats_side_channel import StatsAggregationMethod
    from bees_wan_transport import unused_feedforward_extrinsic_fields
    from bees_poca_compact_observations import PreparedObservationChunks

    provider = trainer.optimizer.reward_signals.get("extrinsic")
    if (not buffers or not trainer.should_still_train
            or getattr(trainer._increment_step, "__func__", None) is not RLTrainer._increment_step
            or _ORIGINAL_POCA_APPEND_UPDATE_BUFFER is not RLTrainer._append_to_update_buffer
            or getattr(trainer._append_to_update_buffer, "__func__", None)
               is not POCATrainer._append_to_update_buffer
            or trainer.policy.sequence_length != 1
            or trainer.trainer_settings.network_settings.memory is not None
            or len(trainer.optimizer.reward_signals) != 1
            or type(provider) is not ExtrinsicRewardProvider
            or getattr(provider.evaluate, "__func__", None) is not ExtrinsicRewardProvider.evaluate
            or provider.gamma != 1.0 or trainer.hyperparameters.lambd != 1.0
            or not all(item is not None for item in prepared_mc)
            or set(values) != {"extrinsic"} or set(baselines) != {"extrinsic"}):
        return "contract"

    lengths = [buffer.num_experiences for buffer in buffers]
    rows = sum(lengths)
    behavior = trajectories[0].behavior_id
    # GhostTrainer forwards team-qualified behavior IDs unchanged, while
    # POCA exposes the same trainable policy for each learning team. Batch
    # the step update only when all IDs resolve to the identical policy.
    policy = trainer.get_policy(behavior)
    if (not all(length > 0 and length == len(trajectory.steps)
                and getattr(trajectory, "observed_team_tail", None) is not None
                for trajectory, length in zip(trajectories, lengths))
            or any(trainer.get_policy(name) is not policy
                   for name in {trajectory.behavior_id for trajectory in trajectories})):
        return "trajectory_policy"
    end_step = trainer.get_step + rows
    summary = trainer._next_summary_step or trainer._get_next_interval_step(trainer.summary_freq)
    save = trainer._next_save_step or trainer._get_next_interval_step(
        trainer.trainer_settings.checkpoint_interval)
    if end_step >= min(summary, save) or end_step > trainer.get_max_steps:
        return "boundary"

    target = trainer.update_buffer
    before = target.num_experiences
    actions = getattr(target, "_bees_action_chunks", None) if before else []
    observations = getattr(target, "_bees_observation_chunks", None) if before else PreparedObservationChunks()
    if actions is None:
        return "action_cache"
    if observations is not None and observations.rows != before:
        observations = None

    value_key = RewardSignalUtil.value_estimates_key("extrinsic")
    baseline_key = RewardSignalUtil.baseline_estimates_key("extrinsic")
    reward_key = RewardSignalUtil.rewards_key("extrinsic")
    return_key = RewardSignalUtil.returns_key("extrinsic")
    advantage_key = RewardSignalUtil.advantage_key("extrinsic")
    target_keys = (value_key, baseline_key, reward_key, return_key, advantage_key, BufferKey.ADVANTAGES)
    excluded = set(unused_feedforward_extrinsic_fields())
    keys = [key for key in buffers[0].keys() if key not in excluded and key not in target_keys]
    base_keys = set(keys)
    expected_keys = base_keys.union(target_keys)
    if before and set(target.keys()) - excluded != expected_keys:
        return "schema"

    action_parts = []
    observation_parts = []
    replacements = []
    reward_parts = []
    return_parts = []
    for buffer, length, item in zip(buffers, lengths, prepared_mc):
        part = getattr(buffer, "_bees_prepared_observations", None)
        action = getattr(buffer, "_bees_prepared_actions", None)
        replacement = getattr(buffer, "_bees_completed_observation_rows", None)
        if (part is None or part["rows"] != length or action is None or action[0] != length
                or replacement is None
                or set(buffer.keys()) - excluded - set(target_keys) != base_keys
                or any(key in buffer and len(buffer[key]) for key in target_keys)
                or any(len(buffer[key]) != length for key in keys)
                or any(len(field) != length for key, field in replacement.items() if key in base_keys)):
            return "staging"
        reward, ret = item[0]["extrinsic"], item[1]["extrinsic"]
        if (not isinstance(reward, np.ndarray) or reward.shape != (length,)
                or reward.dtype != np.float32 or not isinstance(ret, np.ndarray)
                or ret.shape != (length,) or ret.dtype != np.float32):
            return "reward_dtype"
        action_parts.append(action)
        observation_parts.append(part)
        replacements.append(replacement)
        reward_parts.append(reward)
        return_parts.append(ret)

    value = np.asarray(values["extrinsic"])
    baseline = np.asarray(baselines["extrinsic"])
    if (value.shape != (rows,) or baseline.shape != (rows,)
            or value.dtype != np.float32 or baseline.dtype != np.float32
            or not np.isfinite(value).all() or not np.isfinite(baseline).all()):
        return "critic_values"
    returns = np.concatenate(return_parts)
    rewards = np.concatenate(reward_parts)
    if not np.isfinite(returns).all() or not np.isfinite(rewards).all():
        return "reward_nonfinite"
    value = np.ascontiguousarray(value)
    baseline = np.ascontiguousarray(baseline)
    advantages = returns - baseline
    columns = {value_key: value, baseline_key: baseline, reward_key: rewards,
               return_key: returns, advantage_key: advantages, BufferKey.ADVANTAGES: advantages}
    ends = np.cumsum(lengths, dtype=np.int64)
    starts = ends - lengths
    # Stats remain one sample per trajectory, not one sample per experience.
    value_means = np.divide(np.add.reduceat(value, starts), lengths, dtype=np.float32)
    baseline_means = np.divide(np.add.reduceat(baseline, starts), lengths, dtype=np.float32)

    # Install the finalized targets directly in the authoritative action
    # chunks. No compatibility columns are assembled for a native update.
    for index, action in enumerate(action_parts):
        lo, hi = int(starts[index]), int(ends[index])
        for key, column in columns.items():
            action[1][key] = column[lo:hi]
    records = None
    if not before or isinstance(target, _PocaPreparedUpdateBuffer):
        records = [_PocaPreparedUpdateBuffer.record(buffer, part, action, replacement, expected_keys)
                   for buffer, part, action, replacement in
                   zip(buffers, observation_parts, action_parts, replacements)]
        if any(record is None for record in records):
            records = None
        elif not before:
            target = trainer.update_buffer = _new_poca_prepared_buffer(
                trainer,expected_keys,observation_parts)
            actions = target._bees_action_chunks
            observations = target._bees_observation_chunks

    if records is None and isinstance(target, _PocaPreparedUpdateBuffer):
        target = trainer.update_buffer = target.materialize()

    # No summary or checkpoint can be crossed here. One step increment also
    # avoids repeated policy-counter updates and scalar reads on short episodes.
    trainer._maybe_write_summary(end_step)
    trainer._maybe_save_model(end_step)
    trainer._increment_step(rows, behavior)

    if records is not None:
        target.retain(records, finalized_targets=columns)
    else:
        for key in excluded:
            target.pop(key, None)
        for key in keys:
            _append_poca_cohort_field(target, key,
                                      [replacement.get(key, buffer[key])
                                       for replacement, buffer in zip(replacements, buffers)], rows)
        for key, column in columns.items():
            TypedActionField(column, padding_value=target[key].padding_value).append_to(target, key)
    if not before:
        target._bees_observation_suffix = {}
        target._bees_policy_segments = []
    target._bees_compact_buffer_rows = True

    # Register the complete indexed observation cohort once. A failed
    # compact registration is recoverable from the exact compatibility rows.
    if observations is not None:
        try:
            observations.append_many(observation_parts)
        except MemoryError:
            observations = None
            target._bees_observation_suffix = {}
    else:
        suffix = getattr(target, "_bees_observation_suffix", None)
        if suffix is None:
            suffix = target._bees_observation_suffix = {}
        suffix.update((before + int(lo), part)
                      for lo, part in zip(starts, observation_parts))

    # The stock writers' per-sample callback is a no-op. Extend the exact
    # per-trajectory sample lists once, retaining weighting and histograms.
    # Any custom writer/reporter or episode hook retains the ordered API.
    from mlagents.trainers.stats import StatsReporter, StatsWriter
    reporter = trainer._stats_reporter
    bulk_stats = (type(reporter) is StatsReporter
                  and trainer.stats_reporter is reporter
                  and getattr(reporter.add_stat, "__func__", None) is StatsReporter.add_stat
                  and getattr(trainer._update_end_episode_stats, "__func__", None)
                      is RLTrainer._update_end_episode_stats
                  and all(getattr(writer.on_add_stat, "__func__", None) is StatsWriter.on_add_stat
                          for writer in StatsReporter.writers))
    stat_prefix = "Policy/" + provider.name.capitalize()
    baseline_stat, value_stat = stat_prefix + " Baseline Estimate", stat_prefix + " Value Estimate"
    reward_stat = stat_prefix + " Reward"
    environment_stat = "Environment/Cumulative Reward"
    group_stat = "Environment/Group Cumulative Reward"
    environment_samples, reward_samples, group_samples = [], [], []
    # The stock episode operation maintains per-agent totals and the
    # trainer's reward/checkpoint history; do not reorder those mutations.
    segments = getattr(target, "_bees_policy_segments", None)
    for index, (trajectory, buffer, action, item) in enumerate(zip(
            trajectories, buffers, action_parts, prepared_mc)):
        lo, hi = int(starts[index]), int(ends[index])
        actions.append(action)
        collected = getattr(trajectory, "collection_learner_update", None)
        if type(collected) is int and segments is not None:
            _poca_append_policy_segment(segments,before+lo,before+hi,collected)
        buffer._bees_prepared_actions = None
        buffer._bees_prepared_observations = None
        buffer._bees_completed_observation_rows = None
        buffer._bees_prepared_mc = None

        agent_id = trajectory.agent_id
        environment_total, group_total, evaluated_totals = item[2]
        if not bulk_stats:
            reporter.add_stat(baseline_stat, baseline_means[index])
            reporter.add_stat(value_stat, value_means[index])
        trainer.collected_rewards["environment"][agent_id] += environment_total
        trainer.collected_group_rewards[agent_id] += group_total
        trainer.collected_rewards["extrinsic"][agent_id] += evaluated_totals["extrinsic"]
        if trajectory.done_reached:
            if bulk_stats:
                # Match RLTrainer._update_end_episode_stats for the
                # admitted single stock extrinsic reward provider.
                environment_rewards = trainer.collected_rewards["environment"]
                extrinsic_rewards = trainer.collected_rewards["extrinsic"]
                environment_reward = environment_rewards.pop(agent_id, 0)
                environment_samples.append(environment_reward)
                reward_samples.append(extrinsic_rewards.pop(agent_id, 0))
                trainer.cumulative_returns_since_policy_update.append(environment_reward)
                trainer.reward_buffer.appendleft(environment_reward)
            else:
                _poca_finish_episode_reward_stats(trainer, agent_id)
            if not trajectory.all_group_dones_reached:
                trainer.collected_group_rewards.pop(agent_id)
            else:
                group_reward = trainer.collected_group_rewards.get(agent_id, 0)
                if bulk_stats:
                    group_samples.append(group_reward)
                else:
                    reporter.add_stat(group_stat, group_reward,
                                      aggregation=StatsAggregationMethod.HISTOGRAM)
                trainer.collected_group_rewards.pop(agent_id)

    if bulk_stats:
        with StatsReporter.lock:
            stats = StatsReporter.stats_dict[reporter.category]
            aggregation = StatsReporter.stats_aggregation[reporter.category]
            for key, samples, method in (
                    (baseline_stat, baseline_means, StatsAggregationMethod.AVERAGE),
                    (value_stat, value_means, StatsAggregationMethod.AVERAGE),
                    (environment_stat, environment_samples, StatsAggregationMethod.HISTOGRAM),
                    (reward_stat, reward_samples, StatsAggregationMethod.AVERAGE),
                    (group_stat, group_samples, StatsAggregationMethod.HISTOGRAM)):
                if len(samples):
                    stats[key].extend(samples)
                    aggregation[key] = method

    target._bees_action_chunks = actions
    target._bees_observation_chunks = observations
    spans = [] if not before else getattr(target, "_bees_device_value_spans", None)
    if (spans is not None and device_values is not None
            and np.shares_memory(value, values["extrinsic"])
            and np.shares_memory(baseline, baselines["extrinsic"])
            and not (isinstance(target, _PocaPreparedUpdateBuffer)
                     and target.target_column(BufferKey.ADVANTAGES) is not None)):
        spans.append((device_values, 0, rows))
    else:
        spans = None
    target._bees_device_value_spans = spans
    return None


def _poca_staged_focal_tensor(parts, size):
    """Dense fallback for a staged batch that cannot use compact value inputs."""
    import numpy as np
    from mlagents.torch_utils import torch

    dense = np.empty((size, BEES_OBSERVATION_SIZE), dtype=np.float32)
    offset = 0
    for part in parts:
        end = offset + part["rows"]
        part["pool"].copy_prefix_into(dense[offset:end])
        offset = end
    return _poca_cpu_tensor(dense, torch.float32)


def _poca_merge_focal_moments(parts, *, source=None):
    """Reduce a closed logical cohort; never retain ABI-width trajectory sidecars."""
    import numpy as np

    if not parts or any(not part.get("normalize_focal", False) for part in parts):
        return None
    if source is not None:
        # The value union preserves every focal row in FIFO order, even
        # when group observations share a physical row with a focal sample.
        pool = source["current_obs"][0]
        moments = pool.focal_moments(sum(part["rows"] for part in parts))
        return None if moments is None else np.stack(moments)
    # A canonical cohort already owns the exact focal prefix. Reduce it
    # once, rather than invoking the physical-block reducer per trajectory.
    from bees_poca_compact_observations import complete_native_observation_cohorts
    parts = complete_native_observation_cohorts(parts)
    count = 0
    mean = np.zeros(BEES_OBSERVATION_SIZE,dtype=np.float64)
    m2 = np.zeros_like(mean)
    for part in parts:
        n = part["rows"]
        moments = part["pool"].focal_moments(n)
        if moments is None:
            return None
        local_mean,local_m2 = moments
        delta = local_mean-mean
        combined = count+n
        m2 += local_m2 + delta*delta*(count*n/combined)
        mean += delta*(n/combined)
        count = combined
    return np.stack((mean,m2))


def _poca_normalize_staged_focal(parts, vectors, *, prepared_moments=None, compact_source=None):
    """Update every stock normalizer channel using bounded device-local tiles.

    The compact source is exact, including negative zero and NaNs. Preserve
    the stock per-channel mean/variance formula and one step-count increment
    per logical batch; never normalize successive trajectory chunks separately.
    """
    import numpy as np
    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.encoders import Normalizer, VectorInput
    from bees_poca_compact_observations import BLOCK

    if any(type(vector) is not VectorInput for vector in vectors):
        return False
    stages = ("trajectory.normalization.actor", "trajectory.normalization.critic")
    normalizers = [(vector.normalizer, stage) for vector, stage in zip(vectors, stages)
                   if vector.normalizer is not None]
    if not normalizers:
        return True
    if (len({id(n) for n, _ in normalizers}) != len(normalizers)
            or any(type(n) is not Normalizer or n.running_mean.dtype != torch.float32
                   or n.running_variance.dtype != torch.float32
                   or n.running_mean.numel() != BEES_OBSERVATION_SIZE
                   for n, _ in normalizers)):
        return False
    size = sum(part["rows"] for part in parts)
    if not size:
        return False
    # Merge raw sufficient statistics using the parallel variance formula.
    # This is algebraically the stock update:
    # sum((x-new_mean)*(x-old_mean)) = M2 + n*(mean-new_mean)*(mean-old_mean).
    # Compute in float64 on the CPU to avoid cancellation in the merge;
    # the resulting normalizer buffers retain their original float32 ABI.
    moments = (prepared_moments if prepared_moments is not None else
               _poca_merge_focal_moments(parts,source=compact_source))
    if moments is not None:
        device_moments = {}
        with torch.no_grad():
            for normalizer, stage in normalizers:
                with learner_stage(stage):
                    device = normalizer.running_mean.device
                    if device not in device_moments:
                        # Only two ABI-width vectors, rather than the entire
                        # batch of 7,743-channel observations, cross PCIe.
                        device_moments[device] = transfer_tensor(
                            torch.from_numpy(moments.astype(np.float32,copy=False)),
                            device,non_blocking=True)
                    batch_mean, batch_m2 = device_moments[device]
                    steps = normalizer.normalization_steps + size
                    delta = batch_mean-normalizer.running_mean
                    new_mean = normalizer.running_mean + delta*(size/steps)
                    new_variance = (normalizer.running_variance + batch_m2
                                    + size*delta*(batch_mean-new_mean))
                    # The preceding optimizer has completed. Preserve the
                    # buffer addresses owned by a retained CUDA graph while
                    # publishing exactly the same new normalization values.
                    normalizer.running_mean.copy_(new_mean)
                    normalizer.running_variance.copy_(new_variance)
                    normalizer.normalization_steps.copy_(steps)
        return True
    # Older/unavailable/nonfinite sidecars retain the exact reference tile
    # path, including its nonfinite propagation.
    rows_by_part = []
    offset = 0
    for part in parts:
        pool = part["pool"]
        count = part["rows"]
        from bees_poca_compact_observations import SegmentedCompactObservationPool
        if isinstance(pool,SegmentedCompactObservationPool):
            pool = pool.subset(np.arange(count,dtype=np.int64))
        stop = int(pool.offsets[count])
        row_ids = np.repeat(np.arange(offset, offset+count, dtype=np.int64),
                            np.diff(pool.offsets[:count+1]))
        rows_by_part.append((row_ids, pool.positions[:stop],
                             pool.values.detach().numpy()[:stop]))
        offset += count
    states = [(n, stage, n.normalization_steps + size, torch.empty_like(n.running_mean),
               torch.empty_like(n.running_variance)) for n, stage in normalizers]
    with torch.no_grad():
        total_blocks = (BEES_OBSERVATION_SIZE + BLOCK - 1) // BLOCK
        # At most 2,048 columns resident per device, independent of ABI width.
        for first in range(0, total_blocks, 64):
            last = min(total_blocks, first+64)
            blocks = last-first
            selected_indices, selected_values = [], []
            for rows, positions, values in rows_by_part:
                mask = (positions >= first) & (positions < last)
                selected_indices.append(rows[mask]*blocks + positions[mask].astype(np.int64)-first)
                selected_values.append(values[mask])
            index = torch.from_numpy(np.concatenate(selected_indices))
            source = torch.from_numpy(np.concatenate(selected_values, axis=0))
            lo, hi = first*BLOCK, min(last*BLOCK, BEES_OBSERVATION_SIZE)
            device_tiles = {}
            for n, stage, steps, mean, variance in states:
                device = n.running_mean.device
                tile = device_tiles.get(device)
                if tile is None:
                    with learner_stage("trajectory.observations.copy"):
                        tile = torch.zeros((size*blocks, BLOCK), device=device, dtype=torch.float32)
                        tile.index_copy_(0, index.to(device=device), source.to(device=device))
                        tile = tile.reshape(size, blocks*BLOCK)[:, :hi-lo]
                        device_tiles[device] = tile
                with learner_stage(stage):
                    old_mean = n.running_mean[lo:hi]
                    delta = tile-old_mean
                    new_mean = old_mean+(delta/steps).sum(0)
                    mean[lo:hi] = new_mean
                    variance[lo:hi] = n.running_variance[lo:hi]+((tile-new_mean)*delta).sum(0)
            del device_tiles, tile, delta, new_mean
        # Publish only completed statistics, without invalidating graph
        # references to the existing normalizer buffers.
        for n, _, steps, mean, variance in states:
            n.running_mean.copy_(mean)
            n.running_variance.copy_(variance)
            n.normalization_steps.copy_(steps)
    return True


def _poca_shared_duel_value(critic, group_obs, group_actions, value_memories=None,
                            baseline_memories=None):
    """Stock POCA uses the same network body and heads for both empty-group passes."""
    from mlagents.trainers.poca.optimizer_torch import TorchPOCAOptimizer

    return (
        type(critic) is TorchPOCAOptimizer.POCAValueNetwork
        and not critic.memory_size
        and not group_obs
        and not group_actions
        and (value_memories is None or isinstance(value_memories, list) and not value_memories)
        and (baseline_memories is None or isinstance(baseline_memories, list) and not baseline_memories)
    )


def _poca_normalize_trajectory_for_value(trainer, parts, prepared_current_limits,
                                         current_observations_cpu, prepared_value_input,
                                         compact_source=None):
    """Apply the existing normalization under the caller's critic GPU lease."""
    normalization_inputs = {}
    if trainer.is_training:
        actor_vector = (
            trainer.policy.actor.network_body
            .observation_encoder.vector_input
        )
        critic_vector = (
            trainer.optimizer.critic.network_body
            .observation_encoder.vector_input
        )
        normalized = False
        if prepared_current_limits is not None:
            normalized = _poca_normalize_staged_focal(
                parts,(actor_vector,critic_vector),
                prepared_moments=(None if prepared_value_input is None else
                                  prepared_value_input.get("moments")),
                compact_source=compact_source)
        if not normalized:
            if current_observations_cpu is None:
                with learner_stage("trajectory.observations.copy"):
                    current_observations_cpu = _poca_staged_focal_tensor(
                        parts, sum(part["rows"] for part in parts))
            for vector, stage in (
                (actor_vector, "trajectory.normalization.actor"),
                (critic_vector, "trajectory.normalization.critic"),
            ):
                with learner_stage(stage):
                    normalizer = vector.normalizer
                    values = current_observations_cpu
                    if normalizer is not None:
                        key = (normalizer.running_mean.device, normalizer.running_mean.dtype)
                        if key not in normalization_inputs:
                            normalization_inputs[key] = current_observations_cpu.to(
                                device=key[0], dtype=key[1])
                        values = normalization_inputs[key]
                    vector.update_normalization(values)
            del values
    return current_observations_cpu, normalization_inputs


def _poca_value_forward_plans(source, indices, counts, share, group_actions=None,
                              staging_budget=0):
    """Prepare device placement from the same immutable numerical source."""
    from mlagents.torch_utils import torch
    from bees_poca_device_exchange import secondary_row_count
    from bees_poca_compact_observations import SegmentedCompactObservationPool

    if source is None:
        return None
    primary = torch.device("cuda",0)
    rows = secondary_row_count(counts,share)
    selections = ((indices[:-rows],primary),
                  (indices[-rows:],torch.device("cuda",1))) if rows else ((indices,primary),)
    built = []
    for ids,device in selections:
        snapshot = _poca_dual_plan_source(source,ids,device,
            group_action_arrays=group_actions if not share else None)
        plan = _poca_dual_input_plan(snapshot)
        dedup = plan["dedup"]
        # A borrowed GPU can reject placement. Do not stage an extra
        # copy for that case, or for a pool already resident on its device.
        if (not share and staging_budget > 0
                and isinstance(source["current_obs"][0],SegmentedCompactObservationPool)
                and plan["actor"] is not None
                and (not source["groupmate_counts"][ids].any() or
                     (snapshot[10] and dedup is not None
                      and dedup["packed_entity_plan"] is not None))):
            staging_budget -= _poca_stage_dual_plan_cpu(plan,snapshot,staging_budget)
        built.append(plan)
    return {"full":None if rows else built[0],"secondary_rows":rows,
            "dual":tuple(built) if rows else None}


def _prepare_poca_value_input(trajectories, buffers, parts, limits, critic_only, share,
                              staging_budget=0):
    import numpy as np
    # No live model or device state is read on this worker.
    counts = _poca_prepared_group_counts(parts, sum(part["rows"] for part in parts))
    source = _poca_staged_value_source(parts,counts,limits)
    span = _poca_staged_action_span(parts,len(counts)) if critic_only and source is not None else None
    compact = (span[0].group_view(span[1]) if span is not None and counts.any()
               and all(getattr(buffer,"_bees_prepared_mc",None) is not None for buffer in buffers)
               else None)
    if compact is not None:
        indices = np.arange(len(counts),dtype=np.int64)
        source["compact_group_actions"] = compact
        plans = _poca_value_forward_plans(source,indices,counts,share,
                                          staging_budget=staging_budget)
        return {"merged":None,"counts":counts,"limits":limits,"source":source,
                "forward_plans":plans,"moments":_poca_merge_focal_moments(parts,source=source),
                "valid_rows":_poca_groupmate_valid_row_indices(counts),
                "bootstrap_members":_poca_observed_bootstrap_members(trajectories),
                "group_actions":None,"shared_indices":indices,
                "shared_fixed":{"compact_group_actions":compact}}
    group_actions = (((),()) if not counts.any() else
                     _poca_prepare_group_action_batch(buffers)) if critic_only else None
    # The prepared compact critic reads the same numerical source
    # directly. No merged AgentBuffer is necessary when rewards and
    # group actions have already been finalized by preparation.
    merged = (None if critic_only and source is not None
              and group_actions is not None
              and all(getattr(buffer,"_bees_prepared_mc",None) is not None
                      for buffer in buffers)
              else _merge_agent_buffers(buffers,critic_only=critic_only,
                                        prepared_group_actions=group_actions))
    plans = _poca_value_forward_plans(
        source,np.arange(len(counts),dtype=np.int64),counts,share,group_actions,staging_budget)
    return {"merged": merged, "counts": counts, "limits": limits,
            "source": source, "forward_plans": plans,
            "moments": _poca_merge_focal_moments(parts,source=source),
            "valid_rows": _poca_groupmate_valid_row_indices(counts),
            "bootstrap_members": _poca_observed_bootstrap_members(trajectories),
            "group_actions":group_actions}

def _process_prepared_poca_trajectory_batch(trainer, trajectories, buffers, *, prepared_value_input=None):
    """Finish a CPU-materialized trajectory batch once the learner model is available."""

    import numpy as np
    from mlagents.trainers.trainer.rl_trainer import RLTrainer
    from mlagents.trainers.trajectory import ObsUtil

    batch_started = time.perf_counter()
    prepare_started = batch_started
    experiences = sum(buffer.num_experiences for buffer in buffers)
    prepared_current_limits = None
    parts = [getattr(buffer, "_bees_prepared_observations", None) for buffer in buffers]
    if parts and all(part is not None and part["rows"] == buffer.num_experiences
                     for part, buffer in zip(parts, buffers)):
        prepared_current_limits = (prepared_value_input["limits"]
            if prepared_value_input is not None else {
                key: max(part["limits"][key] for part in parts)
                for key in parts[0]["limits"]
            })
    with learner_stage("trajectory.merge_and_normalize"):
        from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider
        critic_only = (prepared_current_limits is not None
                       and all(getattr(t,"observed_team_tail",None) is not None for t in trajectories)
                       and all(type(provider) is ExtrinsicRewardProvider
                               and getattr(provider.evaluate,"__func__",None) is ExtrinsicRewardProvider.evaluate
                               for provider in trainer.optimizer.reward_signals.values()))
        if (prepared_value_input is None and critic_only
                and all(getattr(buffer,"_bees_prepared_mc",None) is not None
                        for buffer in buffers)):
            # A missed CPU lookahead must not restore the aggregate vendor
            # buffer and independently rebuild its compact critic input.
            body = trainer.optimizer.critic.network_body
            if (next(trainer.optimizer.critic.parameters()).device.type=="cuda"
                    and getattr(body.observation_encoder,"_bees",False)
                    and len(getattr(body.observation_encoder,"processors",()))==1):
                from bees_hub_live_metrics import secondary_learner_share
                share = (secondary_learner_share()
                         if _poca_secondary_retry_ready(trainer.optimizer) else 0)
                prepared_value_input = _prepare_poca_value_input(
                    trajectories,buffers,parts,prepared_current_limits,True,share)
        if prepared_value_input is not None:
            prepared_group_actions = prepared_value_input["group_actions"]
            merged = prepared_value_input["merged"]
            if merged is None and (prepared_current_limits is None or
                    not all(getattr(buffer,"_bees_prepared_mc",None) is not None
                            for buffer in buffers)):
                merged = _merge_agent_buffers(buffers,critic_only=critic_only,
                                              prepared_group_actions=prepared_group_actions)
        else:
            prepared_group_actions = (_poca_prepare_group_action_batch(buffers)
                                      if critic_only else None)
            merged = _merge_agent_buffers(buffers,critic_only=critic_only,
                                          prepared_group_actions=prepared_group_actions)
        current_observations_cpu = None
        if prepared_current_limits is None:
            with learner_stage("trajectory.observations.copy"):
                current_observations_cpu = _poca_bounded_observation_tensor(
                    ObsUtil.from_buffer(merged, 1)[0], (BEES_OBSERVATION_SIZE,))
    prepare_seconds = time.perf_counter() - prepare_started

    evaluate_started = time.perf_counter()
    with learner_stage("trajectory.value_evaluation"):
        values, baselines, next_values, device_values = _evaluate_poca_trajectory_batch(
            trainer,
            merged,
            trajectories,
            current_observations_cpu,
            None,
            prepared_current_limits,
            parts if prepared_current_limits is not None else None,
            prepared_value_input=prepared_value_input,
            prepared_group_actions=prepared_group_actions,
            normalize_current=True,source_buffers=buffers,
        )
    for part in parts:
        if part is not None:
            part.pop("normalize_focal", None)
    evaluate_seconds = time.perf_counter() - evaluate_started

    complete_started = time.perf_counter()
    # Exact stock extrinsic evaluation is row-local. Evaluate the complete
    # merged batch once; preserve episode, checkpoint and summary ordering
    # below. Custom providers retain their original per-trajectory calls.
    from mlagents.trainers.buffer import BufferKey
    from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider
    reward_fields = (BufferKey.ENVIRONMENT_REWARDS,BufferKey.GROUP_REWARD,BufferKey.GROUPMATE_REWARDS)
    batch_rewards = None
    prepared_mc = [getattr(buffer,"_bees_prepared_mc",None) for buffer in buffers]
    if (not all(item is not None for item in prepared_mc)
            and all(type(provider) is ExtrinsicRewardProvider
            and getattr(provider.evaluate,"__func__",None) is ExtrinsicRewardProvider.evaluate
            for provider in trainer.optimizer.reward_signals.values())
            and all(all((key in buffer)==(key in merged) for key in reward_fields)
                    for buffer in buffers)):
        batch_rewards = {name:provider.evaluate(merged)*provider.strength
                         for name,provider in trainer.optimizer.reward_signals.items()}
    with learner_stage("trajectory.complete_bookkeeping"):
        cohort_rejection = _try_complete_prepared_mc_cohort(
            trainer, trajectories, buffers, values, baselines, prepared_mc, device_values)
        cohort_completed = cohort_rejection is None
        if not cohort_completed:
            offset = 0
            for trajectory_index, (trajectory, buffer) in enumerate(
                zip(trajectories, buffers)
            ):
                # Keep ML-Agents step/checkpoint/summary ordering per trajectory. Value
                # inference is intentionally batched before this bookkeeping; no policy
                # weights are changed by that inference.
                RLTrainer._process_trajectory(trainer, trajectory)
                length = buffer.num_experiences
                end = offset + length

                trajectory_values = {
                    name: np.asarray(value[offset:end])
                    for name, value in values.items()
                }
                trajectory_baselines = {
                    name: np.asarray(value[offset:end])
                    for name, value in baselines.items()
                }
                trajectory_next = {}
                terminal = (
                    trajectory.all_group_dones_reached
                    and trajectory.done_reached
                    and not trajectory.interrupted
                )
                for name, value in next_values.items():
                    next_slice = np.asarray(
                        value[trajectory_index : trajectory_index + 1]
                    ).copy()
                    if (
                        terminal
                        and not trainer.optimizer.reward_signals[name].ignore_done
                    ):
                        next_slice[-1] = 0.0
                    trajectory_next[name] = next_slice

                _complete_poca_trajectory(
                    trainer,
                    trajectory,
                    buffer,
                    trajectory_values,
                    trajectory_baselines,
                    trajectory_next,
                    prepared_rewards=(prepared_mc[trajectory_index][0]
                                      if prepared_mc[trajectory_index] is not None else
                                      None if batch_rewards is None else
                                      {name:array[offset:end] for name,array in batch_rewards.items()}),
                    prepared_mc_returns=(prepared_mc[trajectory_index][1]
                                         if prepared_mc[trajectory_index] is not None else None),
                    prepared_reward_totals=(prepared_mc[trajectory_index][2]
                                            if prepared_mc[trajectory_index] is not None else None),
                    device_value_span=(None if device_values is None else (device_values,offset,end)),
                )
                buffer._bees_prepared_mc = None
                offset = end


    complete_seconds = time.perf_counter() - complete_started
    _record_poca_trajectory_batch_timing(
        trajectories=len(trajectories),
        experiences=experiences,
        prepare_seconds=prepare_seconds,
        evaluate_seconds=evaluate_seconds,
        complete_seconds=complete_seconds,
        total_seconds=time.perf_counter() - batch_started,
        cohort_completed=cohort_completed,
        cohort_rejection=cohort_rejection,
    )


def _process_poca_trajectory_batch(trainer, trajectories):
    """Process multiple short feed-forward trajectories with shared critic passes."""

    prepare_started = time.perf_counter()
    with learner_stage("trajectory.to_agentbuffer"):
        buffers = [materialize_poca_trajectory(trajectory) for trajectory in trajectories]
    materialize_seconds = time.perf_counter() - prepare_started
    batch_started = time.perf_counter()
    _process_prepared_poca_trajectory_batch(trainer, trajectories, buffers)
    # The prepared helper reports model-side preparation separately. Preserve visibility
    # into raw trajectory materialization without putting it back on the critical GPU path.
    if materialize_seconds >= 0.05:
        print(
            "[Bees PPO pipeline] trajectory materialization "
            f"trajectories={len(trajectories)} seconds={materialize_seconds:.6f}",
            flush=True,
        )


def _poca_cpu_tensor(values, dtype):
    """Materialize one update-buffer field once on CPU for repeated PPO epochs."""

    import numpy as np
    from mlagents.torch_utils import torch

    # Materialize list-backed buffer fields directly in the final dtype.
    # Otherwise scalar lists commonly become float64/int64 arrays and a
    # second allocation and conversion is needed by torch.as_tensor.
    numpy_dtype = {
        torch.float32: np.float32,
        torch.long: np.int64,
        torch.bool: np.bool_,
    }.get(dtype)
    with learner_stage("ppo.tensor.numpy_contiguous"):
        array = np.ascontiguousarray(values, dtype=numpy_dtype)
    with learner_stage("ppo.tensor.torch_cpu"):
        return torch.as_tensor(
            array,
            dtype=dtype,
            device=torch.device("cpu"),
        )


# ML-Agents keeps each observation row as a separate NumPy array.
# np.asarray(list_of_rows) recursively constructs a new dense array and can
# stall for minutes under Windows. Copy each row directly into the final
# contiguous float32 allocation, without an intermediate batch allocation.
POCA_OBSERVATION_COPY_CHUNK_ROWS = 256


def _poca_bounded_observation_tensor(field, observation_shape):
    """Copy fixed-shape ML-Agents observation rows directly to one CPU tensor."""

    import numpy as np
    from mlagents.torch_utils import torch

    shape = tuple(int(dimension) for dimension in observation_shape)
    rows = len(field)
    with learner_stage("ppo.observations.allocate"):
        observations = np.empty((rows, *shape), dtype=np.float32)

    def copy_range(start, stop):
        started = time.perf_counter()
        for first in range(start, stop, POCA_OBSERVATION_COPY_CHUNK_ROWS):
            last = min(stop, first + POCA_OBSERVATION_COPY_CHUNK_ROWS)
            chunk = list.__getitem__(field, slice(first, last)) if isinstance(field, list) else field[first:last]
            if all(isinstance(row, np.ndarray) and row.shape == shape
                   and row.dtype == np.float32 for row in chunk):
                # Bounded native copies directly into the final allocation.
                np.stack(chunk, axis=0, out=observations[first:last])
            else:
                for index, row in enumerate(chunk, first):
                    if isinstance(row, CollectorObservation):
                        row.copy_into(observations[index])
                        continue
                    values = row if isinstance(row, np.ndarray) else np.asarray(row, dtype=np.float32)
                    if values.shape != shape:
                        raise ValueError(
                            f"invalid PPO observation shape at row {index}: "
                            f"expected {shape}, got {values.shape}"
                        )
                    observations[index] = values
        seconds = time.perf_counter() - started
        if seconds >= 1.0:
            print(f"[Bees PPO observation copy] rows={start}:{stop} seconds={seconds:.3f}", flush=True)

    with learner_stage("ppo.observations.copy"):
        # Avoid oversubscribing small leases. Two disjoint native copy ranges
        # can release the GIL without multiplying temporary observation storage.
        if rows >= 2048 and _poca_cpu_resources()[0] >= 8:
            from bees_runtime_capacity import PocaExecutor
            split = rows // 2
            with PocaExecutor() as executor:
                future = executor.submit(copy_range, split, rows)
                copy_range(0, split)
                future.result()
        else:
            copy_range(0, rows)

    # The contiguous NumPy allocation is retained by the CPU tensor. No
    # additional full-buffer conversion/copy is needed here.
    return _poca_cpu_tensor(observations, torch.float32)


class _PocaRaggedGroupObs:
    """Borrow the update buffer's ragged group observations without duplicating them."""

    __slots__ = ("fields",)

    def __init__(self, fields) -> None:
        self.fields = tuple(fields)


class _PocaPackedGroupPosition:
    """One groupmate position packed only for rows where that member exists."""

    __slots__ = ("lookup", "values", "presence")

    def __init__(self, lookup, values, presence=None) -> None:
        self.lookup = lookup
        self.values = values
        self.presence = presence


class _PocaPackedGroupObs:
    """Compact CPU cache for ragged group observations reused across PPO epochs."""

    __slots__ = ("fields", "nbytes", "input_rows", "unique_rows", "focal_ids")

    def __init__(
        self,
        fields,
        nbytes: int,
        *,
        input_rows: int = 0,
        unique_rows: int = 0,
        focal_ids=None,
    ) -> None:
        self.fields = tuple(tuple(field) for field in fields)
        # For a shared group pool, map focal rows to their bit-identical
        # entries. -1 denotes a focal observation not referenced by any group.
        self.focal_ids = focal_ids
        self.nbytes = int(nbytes)
        self.input_rows = int(input_rows)
        self.unique_rows = int(unique_rows)


class _PocaPreparedGroupPosition:
    """Compact selected group rows plus their destination minibatch rows."""

    __slots__ = ("valid_rows", "values")

    def __init__(self, valid_rows, values) -> None:
        self.valid_rows = valid_rows
        self.values = values


class _PocaPreparedGroupObs:
    """CPU-prepared compact group observations before GPU padding."""

    __slots__ = ("fields", "batch_size")

    def __init__(self, fields, batch_size: int) -> None:
        self.fields = tuple(tuple(field) for field in fields)
        self.batch_size = int(batch_size)


def _poca_cpu_resources():
    from bees_runtime_capacity import cpu_and_memory
    return cpu_and_memory()


def _build_poca_group_obs_cache(
    policy,
    buffer,
    groupmate_counts,
    *,
    factorized: bool = False,
    current_obs=None,
):
    """Pack real groupmate rows once, sharing bit-identical full observations.

    Stock MA-POCA repeats each ship's 7,743-float observation in multiple teammates'
    group lists.  Keep one float32 copy of every bit-identical observation for the
    complete PPO update and let each group position reference it by integer id.  This
    is storage deduplication only: minibatches reconstruct the exact original float32
    rows before the unchanged critic sees them.
    """

    import numpy as np
    from mlagents.torch_utils import torch
    from mlagents.trainers.trajectory import GroupObsUtil
    from bees_mlagents_structured_policy import (
        EPISODE_PROGRESS_INDEX,
        FACTION_INDEX,
    )

    compact_projector = None
    compact_width = None
    if factorized:
        from bees_mlagents_factorized_poca import (
            GROUP_COMPACT_WIDTH,
            compact_group_observation_numpy,
        )

        compact_projector = compact_group_observation_numpy
        compact_width = int(GROUP_COMPACT_WIDTH)

    counts = np.asarray(groupmate_counts, dtype=np.int32)
    size = int(counts.shape[0])
    max_groupmates = int(counts.max()) if counts.size else 0
    fields = tuple(
        buffer[GroupObsUtil.get_name_at(index)]
        for index in range(len(policy.behavior_spec.observation_specs))
    )
    if max_groupmates <= 0:
        return _PocaPackedGroupObs(
            tuple(() for _ in fields),
            0,
        )

    _, available = _poca_cpu_resources()
    packed_limit = POCA_PACKED_GROUP_CACHE_MAX_BYTES
    if available is not None:
        packed_limit = min(packed_limit, max(
            0, available - POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES
        ))
    if packed_limit == 0:
        return _PocaRaggedGroupObs(fields)

    # The active Bees contract has one fixed vector observation.  In the stock
    # critic path, exploit exact repetition across focal/group rows before
    # allocating the multi-GiB packed cache.  The fallback below preserves the
    # existing generic behavior for any other shape or for the retired factorized
    # critic path.
    can_share_full_rows = bool(
        not factorized
        and len(fields) == 1
        and isinstance(current_obs, (list, tuple))
        and len(current_obs) == 1
        and getattr(current_obs[0], "device", None) is not None
        and current_obs[0].device.type == "cpu"
        and current_obs[0].ndim == 2
        and int(current_obs[0].shape[0]) == size
        and int(current_obs[0].shape[1]) == BEES_OBSERVATION_SIZE
    )
    if can_share_full_rows:
        field = fields[0]
        focal = np.asarray(
            current_obs[0].detach().numpy(),
            dtype=np.float32,
        )
        # A few exact float bits form a cheap candidate key.  Equality is still
        # checked across all 7,743 float32 values, so key collisions cannot alter
        # critic inputs.
        key_indices = (
            0,
            1,
            2,
            3,
            EPISODE_PROGRESS_INDEX,
            FACTION_INDEX,
        )
        focal_candidates = {}
        for row_index, row in enumerate(focal):
            bits = row.view(np.uint32)
            key = tuple(int(bits[index]) for index in key_indices)
            focal_candidates.setdefault(key, []).append(row_index)

        unique_sources = []
        unique_candidates = {}
        focal_to_unique = {}
        # Shared array references survive the prepared WAN upload and buffer
        # merge. Repeated groupmates should not require another full-width
        # bitwise comparison merely because they appear in another list.
        # Both maps are valid for the lifetime of this immutable buffer.
        from mlagents.trainers.trajectory import ObsUtil
        focal_objects = {
            id(row): index for index, row in enumerate(ObsUtil.from_buffer(buffer, 1)[0])
            if isinstance(row, np.ndarray)
        }
        object_to_unique = {}
        position_lookups = []
        input_rows = 0

        def intern_group_row(original):
            nonlocal input_rows
            input_rows += 1
            identity = id(original) if isinstance(original, np.ndarray) else None
            if identity is not None:
                existing = object_to_unique.get(identity)
                if existing is not None:
                    return existing

            row = np.asarray(original, dtype=np.float32)
            if not row.flags.c_contiguous:
                row = np.ascontiguousarray(row)
            bits = row.view(np.uint32)
            key = tuple(int(bits[index]) for index in key_indices)

            def remember(index):
                if identity is not None:
                    object_to_unique[identity] = index
                return index

            def intern_focal(focal_index):
                unique_index = focal_to_unique.get(focal_index)
                if unique_index is None:
                    unique_index = len(unique_sources)
                    unique_sources.append(focal[focal_index])
                    focal_to_unique[focal_index] = unique_index
                    unique_candidates.setdefault(key, []).append(unique_index)
                return remember(unique_index)

            # The focal matrix was copied from exactly these AgentBuffer
            # rows. Object identity is sufficient to establish equality.
            focal_index = focal_objects.get(identity)
            if focal_index is not None:
                return intern_focal(focal_index)

            for focal_index in focal_candidates.get(key, ()):
                if np.array_equal(bits, focal[focal_index].view(np.uint32)):
                    return intern_focal(focal_index)

            for unique_index in unique_candidates.get(key, ()):
                if np.array_equal(bits, unique_sources[unique_index].view(np.uint32)):
                    return remember(unique_index)

            unique_index = len(unique_sources)
            unique_sources.append(row)
            unique_candidates.setdefault(key, []).append(unique_index)
            return remember(unique_index)

        for position in range(max_groupmates):
            source_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if source_rows.size == 0:
                position_lookups.append(None)
                continue
            lookup = np.full(size, -1, dtype=np.int32)
            for source_index in source_rows:
                lookup[int(source_index)] = intern_group_row(
                    field[int(source_index)][position]
                )
                # Unique rows cannot decrease. Stop a doomed full-buffer
                # interning pass before scanning the rest of a huge cohort.
                if len(unique_sources) * BEES_OBSERVATION_SIZE * 4 > packed_limit:
                    return _PocaRaggedGroupObs(fields)
            position_lookups.append(lookup)

        unique_rows = len(unique_sources)
        values_bytes = (
            unique_rows
            * BEES_OBSERVATION_SIZE
            * np.dtype(np.float32).itemsize
        )
        lookup_bytes = sum(
            int(lookup.nbytes)
            for lookup in position_lookups
            if lookup is not None
        )
        if values_bytes + lookup_bytes <= packed_limit:
            unique_values = np.empty(
                (unique_rows, BEES_OBSERVATION_SIZE),
                dtype=np.float32,
            )
            for unique_index, source in enumerate(unique_sources):
                unique_values[unique_index] = source
            shared_values = _poca_cpu_tensor(
                unique_values,
                torch.float32,
            )
            positions = [
                (
                    None
                    if lookup is None
                    else _PocaPackedGroupPosition(
                        lookup,
                        shared_values,
                    )
                )
                for lookup in position_lookups
            ]
            focal_ids = np.full(size, -1, dtype=np.int32)
            for focal_index, unique_index in focal_to_unique.items():
                focal_ids[focal_index] = unique_index
            return _PocaPackedGroupObs(
                (tuple(positions),),
                int(values_bytes + lookup_bytes + focal_ids.nbytes),
                input_rows=input_rows,
                unique_rows=unique_rows,
                focal_ids=focal_ids,
            )

        # The exact unique pool itself would violate the same RAM reserve used by
        # the previous packed implementation.  Fall back rather than weakening
        # that safety boundary.
        return _PocaRaggedGroupObs(fields)

    estimated_bytes = 0
    actual_members = int(counts.astype(np.int64, copy=False).sum())
    for spec in policy.behavior_spec.observation_specs:
        elements = (
            compact_width
            if compact_width is not None
            else int(np.prod(spec.shape, dtype=np.int64))
        )
        estimated_bytes += (
            actual_members
            * elements
            * np.dtype(np.float32).itemsize
        )
    if estimated_bytes > packed_limit:
        return _PocaRaggedGroupObs(fields)

    packed_fields = []
    packed_bytes = 0
    for field in fields:
        positions = []
        for position in range(max_groupmates):
            source_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if source_rows.size == 0:
                positions.append(None)
                continue
            if compact_projector is None:
                compact = np.stack(
                    [
                        np.asarray(
                            field[int(row)][position],
                            dtype=np.float32,
                        )
                        for row in source_rows
                    ],
                    axis=0,
                )
            else:
                compact = np.empty(
                    (int(source_rows.size), int(compact_width)),
                    dtype=np.float32,
                )
                for chunk_start in range(
                    0,
                    int(source_rows.size),
                    POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS,
                ):
                    chunk_rows = source_rows[
                        chunk_start :
                        chunk_start + POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS
                    ]
                    full_chunk = np.stack(
                        [
                            np.asarray(
                                field[int(row)][position],
                                dtype=np.float32,
                            )
                            for row in chunk_rows
                        ],
                        axis=0,
                    )
                    compact[
                        chunk_start :
                        chunk_start + int(chunk_rows.size)
                    ] = compact_projector(full_chunk)
            values = _poca_cpu_tensor(compact, torch.float32)
            lookup = np.full(size, -1, dtype=np.int32)
            lookup[source_rows] = np.arange(
                source_rows.size,
                dtype=np.int32,
            )
            positions.append(_PocaPackedGroupPosition(lookup, values))
            packed_bytes += (
                int(values.numel()) * int(values.element_size())
                + int(lookup.nbytes)
            )
        packed_fields.append(tuple(positions))
    return _PocaPackedGroupObs(
        packed_fields,
        packed_bytes,
        input_rows=actual_members,
        unique_rows=actual_members,
    )


def _poca_group_obs_cache_nbytes(value) -> int:
    return int(value.nbytes) if isinstance(value, _PocaPackedGroupObs) else 0


def _move_poca_packed_group_obs(value, device):
    """Move packed group observation values while retaining CPU lookup metadata."""

    if not isinstance(value, _PocaPackedGroupObs):
        return value
    fields = []
    moved_values = {}
    for field in value.fields:
        positions = []
        for position in field:
            if position is None:
                positions.append(None)
                continue
            identity = id(position.values)
            moved = moved_values.get(identity)
            if moved is None:
                moved = _poca_move_cache_tensors(position.values, device)
                moved_values[identity] = moved
            positions.append(
                _PocaPackedGroupPosition(
                    position.lookup,
                    moved,
                    position.presence,
                )
            )
        fields.append(tuple(positions))
    return _PocaPackedGroupObs(
        fields,
        value.nbytes,
        input_rows=value.input_rows,
        unique_rows=value.unique_rows,
        focal_ids=value.focal_ids,
    )


def _select_poca_ragged_group_obs(
    source,
    indices,
    groupmate_counts,
    device,
    *,
    non_blocking: bool = False,
    factorized: bool = False,
):
    """Pack only the selected minibatch's real groupmate rows.

    ML-Agents normally pads every groupmate position across the complete PPO buffer.
    For Bees' large vector observation that can consume tens of GiB. Keep the original
    ragged rows in AgentBuffer and construct the temporary padded representation only
    for the current minibatch. Missing groupmates remain NaN so stock POCA masking
    semantics are unchanged.
    """

    import numpy as np
    from mlagents.torch_utils import torch

    if not isinstance(
        source,
        (_PocaRaggedGroupObs, _PocaPackedGroupObs),
    ):
        return []
    indices = np.asarray(indices, dtype=np.int64)
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    max_groupmates = int(counts.max()) if counts.size else 0
    if max_groupmates <= 0:
        return []

    separated = []
    for field in source.fields:
        positions = []
        for position in range(max_groupmates):
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if valid_rows.size == 0:
                continue
            if isinstance(source, _PocaPackedGroupObs):
                packed_position = field[position]
                if packed_position is None:
                    continue
                compact_ids = packed_position.lookup[indices]
                selected_ids = compact_ids[valid_rows].astype(
                    np.int64,
                    copy=False,
                )
                compact_tensor = _poca_select_observation_rows(
                    packed_position.values, selected_ids, device,
                    non_blocking=non_blocking,
                )
                if compact_tensor.device != device:
                    if (
                        non_blocking
                        and compact_tensor.device.type == "cpu"
                        and device.type == "cuda"
                        and not compact_tensor.is_pinned()
                    ):
                        compact_tensor = compact_tensor.pin_memory()
                    compact_tensor = transfer_tensor(
                        compact_tensor, device, non_blocking=non_blocking,
                    )
            else:
                rows = [field[int(indices[row])][position] for row in valid_rows]
                compact = _poca_bounded_observation_tensor(rows, rows[0].shape).numpy()
                if factorized:
                    from bees_mlagents_factorized_poca import (
                        compact_group_observation_numpy,
                    )

                    compact = compact_group_observation_numpy(
                        compact
                    )
                compact_tensor = _poca_cpu_tensor(
                    compact,
                    torch.float32,
                )
                if (
                    non_blocking
                    and device.type == "cuda"
                    and not compact_tensor.is_pinned()
                ):
                    compact_tensor = compact_tensor.pin_memory()
                compact_tensor = transfer_tensor(
                    compact_tensor, device, non_blocking=non_blocking,
                )
            if valid_rows.size == len(indices):
                positions.append(compact_tensor)
                continue
            padded = torch.full(
                (len(indices), *compact_tensor.shape[1:]),
                float("nan"),
                dtype=compact_tensor.dtype,
                device=device,
            )
            padded.index_copy_(
                0,
                torch.as_tensor(
                    valid_rows,
                    dtype=torch.long,
                    device=device,
                ),
                compact_tensor,
            )
            positions.append(padded)
        separated.append(positions)

    return [
        [separated[obs_index][position] for obs_index in range(len(separated))]
        for position in range(max_groupmates)
    ]


def _poca_compact_features(gather,row_counts,focal_counts,*,raw=False):
    """Read narrow structured columns once across a bounded cohort."""
    import numpy as np
    from bees_mlagents_structured_policy import (
        FACTION_INDEX, PARENT_START, PARENT_SIZE, ALLY_START, ALLY_COUNT, ALLY_SIZE,
        ENEMY_START, ENEMY_COUNT, ENEMY_SIZE, MINING_START, MINING_COUNT, MINING_SIZE,
        MAP_OBJECT_START, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE, COLLISION_START,
        COLLISION_COUNT, COLLISION_SIZE, ENTITY_BASE_SIZE, ENTITY_WEAPON_COUNT,
        OBSERVED_WEAPON_SIZE,
    )
    rows = np.arange(sum(row_counts),dtype=np.int64)[:,None]
    families = {
        "parent": (PARENT_START,1,PARENT_SIZE),
        "allies": (ALLY_START,ALLY_COUNT,ALLY_SIZE),
        "enemies": (ENEMY_START,ENEMY_COUNT,ENEMY_SIZE),
        "mining": (MINING_START,MINING_COUNT,MINING_SIZE),
        "map_objects": (MAP_OBJECT_START,MAP_OBJECT_COUNT,MAP_OBJECT_SIZE),
        "collisions": (COLLISION_START,COLLISION_COUNT,COLLISION_SIZE),
    }
    presence = {}
    weapon_present = np.zeros((len(rows),ENTITY_WEAPON_COUNT),dtype=np.bool_)
    weapon_offsets = ENTITY_BASE_SIZE+np.arange(ENTITY_WEAPON_COUNT)*OBSERVED_WEAPON_SIZE
    for name,(start,slots,stride) in families.items():
        columns = start+np.arange(slots,dtype=np.int64)*stride
        values = gather(rows,columns)
        positive = values>0
        presence[name] = positive if name=="parent" else np.isfinite(values)&positive
        if name in ("parent","allies","enemies"):
            flags = gather(rows[:,:,None],columns[:,None]+weapon_offsets)
            weapon_present |= (np.isfinite(flags)&(flags>0)).any(axis=1)
    mobile,ship_type,phase,faction = gather(rows,[
        BEES_SELF_IS_MOBILE_INDEX,BEES_SELF_SHIP_TYPE_INDEX,
        BEES_CAPABILITY_SPECIAL_PHASE_INDEX,FACTION_INDEX]).T
    movement = ((mobile>0.5)&~(np.isclose(ship_type,BEES_BARGE_SHIP_TYPE_SCALAR,
                                    rtol=0.,atol=1.e-5)&(phase>1.e-6))).astype(np.float32)
    if raw:
        return presence,weapon_present,movement,faction
    result = []
    start = 0
    for n,count in zip(row_counts,focal_counts):
        stop = start+n
        masks = {name:mask[start:stop] for name,mask in presence.items()}
        limits = {}
        for name,mask in masks.items():
            if name!="parent":
                occupied = np.flatnonzero(mask.any(axis=0))
                limits[name] = int(occupied[-1])+1 if len(occupied) else 1
        occupied = np.flatnonzero(weapon_present[start:stop].any(axis=0))
        limits["entity_weapons"] = int(occupied[-1])+1 if len(occupied) else 1
        result.append((masks,limits,movement[start:start+count],faction[start:start+count].copy()))
        start = stop
    return result


def _poca_cohort_features(pools,backing,counts,workspace):
    """Gather from shared physical blocks with a single reusable lookup."""
    import numpy as np
    from bees_poca_compact_observations import BLOCK
    row_counts = [len(pool) for pool in pools]
    lookup = workspace.lookup(sum(row_counts),pools[0].blocks)
    row_offset = block_offset = 0
    for pool,n in zip(pools,row_counts):
        local = lookup[row_offset:row_offset+n]
        local.fill(block_offset+len(pool.positions))
        rows = np.repeat(np.arange(n,dtype=np.int64),np.diff(pool.offsets))
        local[rows,pool.positions] = block_offset+np.arange(len(pool.positions),dtype=np.int32)
        row_offset += n
        block_offset += len(pool.positions)+1

    def gather(rows,columns):
        columns = np.asarray(columns,dtype=np.int64)
        return backing[lookup[rows,columns//BLOCK],columns%BLOCK]
    return _poca_compact_features(gather,row_counts,counts)


def _poca_all_first_scalars_present(pool):
    """Prove the vendor NaN-mask shortcut on immutable physical CPU blocks.

    An omitted block is positive zero. Inspect only stored block-zero
    values, including the NaN bit patterns of genuine group observations.
    A shared upload is checked once, before the frozen PPO cache exists.
    A masked row outside a logical selection is a conservative rejection.
    """
    import numpy as np
    for backing in getattr(pool,"pools",(pool,)):
        present = getattr(backing,"_bees_first_scalars_present",None)
        if present is None:
            if backing.device.type!="cpu":
                return False
            values = backing.values.detach().numpy()
            present = not np.isnan(values[:len(backing.positions),0][backing.positions==0]).any()
            backing._bees_first_scalars_present = present
        if not present:
            return False
    return True


def _poca_self_weapon_limit(pool):
    """Conservative exact zero-suffix bound on the immutable physical pool."""
    import numpy as np
    from bees_poca_compact_observations import BLOCK
    from bees_mlagents_structured_policy import (
        SELF_WEAPON_START, SELF_WEAPON_SIZE, RESERVED_START,
    )

    limit = 1
    for backing in getattr(pool,"pools",(pool,)):
        local = getattr(backing,"_bees_self_weapon_limit",None)
        if local is None:
            if backing.device.type!="cpu":
                return BEES_WEAPON_SLOTS
            positions = backing.positions
            values = backing.values.detach().numpy()[:len(positions)]
            occupied = np.zeros(BEES_WEAPON_SLOTS,dtype=np.bool_)
            # Inspect only stored blocks intersecting these narrow fields.
            # Missing blocks are zero, including signed zero for masking.
            for start,width in ((SELF_WEAPON_START,SELF_WEAPON_SIZE),(RESERVED_START,3)):
                stop = start+width*BEES_WEAPON_SLOTS
                for block in range(start//BLOCK,(stop-1)//BLOCK+1):
                    lo,hi = max(start,block*BLOCK),min(stop,(block+1)*BLOCK)
                    selected = values[positions==block,lo-block*BLOCK:hi-block*BLOCK]
                    if len(selected):
                        columns = np.flatnonzero(np.any(selected!=0,axis=0))+lo-start
                        occupied[columns//width] = True
                if occupied[-1]:
                    break
            active = np.flatnonzero(occupied)
            local = max(1,int(active[-1])+1) if len(active) else 1
            backing._bees_self_weapon_limit = local
        limit = max(limit,local)
        if limit==BEES_WEAPON_SLOTS:
            break
    return limit


def _prepare_poca_compact_chunk(policy,pool,count,lookups,bound, *, table=None, row_ids=None,
                                workspace=None, prepared_features=None):
    """Derive all sidecar metadata from consumed columns and occupied blocks."""
    from bees_poca_compact_observations import (
        PreparedObservationChunks,WeaponSetIndex,wire_observation_identities)
    if not _is_bees_action_spec(policy.behavior_spec.action_spec):
        return None
    if workspace is None:
        workspace = _poca_preparation_workspace()
    lookup = pool.cpu_lookup(workspace=workspace)
    if prepared_features is None:
        prepared_features = _poca_compact_features(
            lambda rows,columns:pool.cpu_gather(rows,columns,lookup),[len(pool)],[count])[0]
    presence,limits,movement,faction = prepared_features
    limits["self_weapons"] = _poca_self_weapon_limit(pool)
    weapons = WeaponSetIndex.build([(pool,None)],presence,
                   max_bytes=min(bound,32*1024**2),retain_keys=True,compact_lookup=lookup)
    # A decoded group plan may borrow the entire sealed frame. Keep only
    # its narrow lookup matrix once the trajectory is staged.
    if not lookups.flags.owndata:
        lookups = lookups.copy()
    return {"pool":pool,"rows":count,"groups":lookups,"limits":limits,
            "_bees_first_scalars_present":_poca_all_first_scalars_present(pool),
            "presence":presence,"weapons":weapons,"movement":movement,
            "normalize_focal":bool(policy.network_settings.normalize),"faction":faction,
            "wire_identities":wire_observation_identities(table,row_ids)
                               if table is not None and row_ids is not None else None,
            "fingerprints":PreparedObservationChunks.fingerprints(pool)
                           if lookups.shape[1] and table is None else None}


def _poca_typed_observation_plan(buffer):
    """Exact focal-first row selection for an immutable typed trajectory."""
    import numpy as np
    from mlagents.trainers.trajectory import ObsUtil,GroupObsUtil

    count = buffer.num_experiences
    focal = buffer[ObsUtil.get_name_at(0)]
    groups = buffer[GroupObsUtil.get_name_at(0)]
    if not count or len(focal)!=count or len(groups)!=count:
        return None
    if not isinstance(focal,TypedObservationField) or focal.references is None:
        return None
    table,focal_ids,lengths = focal.references
    if lengths is not None or len(focal_ids)!=count or table.width!=BEES_OBSERVATION_SIZE:
        return None
    group_refs = groups.references if isinstance(groups,TypedObservationField) else None
    if group_refs is None:
        if isinstance(groups,TypedObservationField) or any(groups):
            return None
        return table,focal_ids,np.empty((count,0),dtype=np.int32)
    group_table,group_ids,group_lengths = group_refs
    if group_table is not table or group_lengths is None or len(group_lengths)!=count:
        return None
    maximum = int(group_lengths.max(initial=0))
    if not maximum:
        return table,focal_ids,np.empty((count,0),dtype=np.int32)
    plan = getattr(groups,"group_plan",None)
    if plan is not None and np.array_equal(plan[0][:count],focal_ids):
        return table,plan[0],plan[1]
    from bees_wan_transport import wire_group_observation_plan
    row_ids,lookups = wire_group_observation_plan(
        focal_ids,group_ids,group_lengths,len(table.offsets)-1)
    return table,row_ids,lookups


_POCA_PREPARATION_LOCAL = threading.local()


def _poca_preparation_workspace():
    from bees_poca_compact_observations import CompactPreparationWorkspace
    workspace = getattr(_POCA_PREPARATION_LOCAL,"workspace",None)
    if workspace is None:
        workspace = _POCA_PREPARATION_LOCAL.workspace = CompactPreparationWorkspace()
    return workspace


def _prepare_poca_typed_cohort(policy,buffers,available):
    """Share physical observations and derived metadata across typed trajectories."""
    import numpy as np
    from collections import deque
    from bees_poca_compact_observations import (
        CompactObservationPool,SegmentedCompactObservationPool,WeaponSetIndex,
        indexed_wire_observation_union,wire_observation_identities)
    if (len(policy.behavior_spec.observation_specs)!=1 or
            tuple(policy.behavior_spec.observation_specs[0].shape)!=(BEES_OBSERVATION_SIZE,)
            or not _is_bees_action_spec(policy.behavior_spec.action_spec)):
        return {}
    workspace = _poca_preparation_workspace()
    grouped = {}
    for index,buffer in enumerate(buffers):
        plan = _poca_typed_observation_plan(buffer)
        if plan is not None:
            table,rows,lookups = plan
            grouped.setdefault(table,[]).append((index,rows,lookups))
    bound = min(64*1024**2,max(0,available//4)) if available is not None else 64*1024**2
    result = {}

    def pack(table,ids):
        backing = CompactObservationPool.from_rows(
            ids,BEES_OBSERVATION_SIZE,max_bytes=bound,table=table,
            require_savings=False)
        if backing is None:
            return None
        metadata = getattr(table,"static_metadata",None)
        if metadata is None and getattr(table,"_bees_segmented_table",False):
            lock = table.__dict__.setdefault("_bees_metadata_lock",threading.Lock())
            with lock:
                metadata = table.prepared_metadata()
        # A whole-upload selection shares the canonical backing and can
        # borrow all metadata. Subset recovery must not keep the larger
        # upload alive solely through its metadata arrays.
        if metadata is not None:
            presence,flags,movement,faction,weapon_data = metadata
            weapons = None
            complete = len(ids)==table.row_count and np.array_equal(
                ids,np.arange(table.row_count,dtype=np.int32))
            if not complete:
                presence = {name:values[ids] for name,values in presence.items()}
                flags,movement,faction = flags[ids],movement[ids],faction[ids]
            if weapon_data is not None:
                weapon_ids,active,keys = weapon_data
                if not complete:
                    # The uploader already interned exact weapon sets.
                    # Subset and remap integer IDs rather than extracting
                    # and sorting the original floating-point keys again.
                    weapon_ids = {name:values[ids] for name,values in weapon_ids.items()}
                    used = np.unique(np.concatenate(
                        [values[values>=0] for values in weapon_ids.values()]))
                    for values in weapon_ids.values():
                        valid = values>=0
                        values[valid] = np.searchsorted(used,values[valid])
                    active,keys = active[used],keys[used]
                weapons = WeaponSetIndex(weapon_ids,active)
                weapons.keys = keys
        else:
            lookup = backing.cpu_lookup(workspace=workspace)
            presence,flags,movement,faction = _poca_compact_features(
                lambda rows,columns:backing.cpu_gather(rows,columns,lookup),
                [len(backing)],[len(backing)],raw=True)
            weapons = WeaponSetIndex.build([(backing,None)],presence,
                max_bytes=min(bound,32*1024**2),retain_keys=True,compact_lookup=lookup)
        return backing,presence,flags,movement,faction,weapons

    def finish(table,records,packed,selections):
        backing,presence,flags,movement,faction,weapons = packed
        # The physical backing already spans this upload. Select its
        # logical row metadata once for the cohort, then retain only views
        # per trajectory. No repeated registration, hashing or per-column
        # advanced-index allocations inside the trajectory loop.
        selections = tuple(selections)
        if not records:
            return
        lengths = np.asarray([len(rows) for rows in selections],dtype=np.int64)
        focal_counts = np.asarray([buffers[index].num_experiences
                                   for index,_,_ in records],dtype=np.int64)
        if (len(selections)!=len(records) or (focal_counts<=0).any()
                or (lengths<focal_counts).any()
                or any(len(rows)!=n for (_,rows,_),n in zip(records,lengths))):
            raise RuntimeError("Incomplete compact cohort row selection.")
        ends = np.empty(len(lengths)+1,dtype=np.int64)
        ends[0] = 0
        np.cumsum(lengths,out=ends[1:])
        starts = ends[:-1]
        # Copy once so the logical IDs cannot keep a sealed wire manifest
        # alive independently of the physical observation backing.
        selected = np.concatenate(selections,dtype=np.int32)
        cohort = SegmentedCompactObservationPool(
            [backing],np.zeros(len(selected),dtype=np.int32),selected,
            backing.offsets[selected+1]-backing.offsets[selected])
        masks = {name:mask[selected] for name,mask in presence.items()}
        cohort_weapons = None if weapons is None else weapons.subset(selected)
        wire_ids = wire_observation_identities(
            table,np.concatenate([rows for _,rows,_ in records]))
        focal_ends = np.empty(len(focal_counts)+1,dtype=np.int64)
        focal_ends[0] = 0
        np.cumsum(focal_counts,out=focal_ends[1:])
        focal_selection = (selected if focal_ends[-1]==len(selected) else
                           np.concatenate([selected[lo:lo+n]
                                           for lo,n in zip(starts,focal_counts)]))
        cohort_movement,cohort_faction = movement[focal_selection],faction[focal_selection]

        def slot_limits(mask):
            # One segmented reduction for all trajectories. The old
            # per-trajectory rule selects the last occupied slot plus one
            # (at least one), including inactive slots between occupants.
            occupied = np.logical_or.reduceat(mask,starts,axis=0)
            slots = np.arange(1,mask.shape[1]+1,dtype=np.int32)
            return np.maximum(1,np.max(np.where(occupied,slots,0),axis=1,initial=0))

        limits = {name:slot_limits(mask) for name,mask in masks.items()
                  if name!="parent"}
        limits["entity_weapons"] = slot_limits(flags[selected])
        # A physical backing can cover several logical cohorts; the
        # conservative bound is shared, not recomputed per trajectory.
        limits["self_weapons"] = np.full(len(records),_poca_self_weapon_limit(backing),
                                         dtype=np.int32)
        normalize = bool(policy.network_settings.normalize)
        first_scalars_present = _poca_all_first_scalars_present(backing)
        fallback_lookup = None
        for j,(index,_,lookups) in enumerate(records):
            lo,hi = int(ends[j]),int(ends[j+1])
            n = int(focal_counts[j])
            pool = cohort.slice_rows(lo,hi)
            local_masks = {name:mask[lo:hi] for name,mask in masks.items()}
            if cohort_weapons is not None:
                part_weapons = cohort_weapons.subset(slice(lo,hi))
                part_weapons.keys = weapons.keys
                part_weapons.shared_keys = True
            else:
                # The upload may exceed the weapon sort budget although
                # an individual trajectory fits. Preserve that fallback.
                if fallback_lookup is None:
                    fallback_lookup = backing.cpu_lookup(workspace=workspace)
                part_weapons = WeaponSetIndex.build([(backing,selected[lo:hi])],local_masks,
                    max_bytes=min(bound,32*1024**2),retain_keys=True,
                    compact_lookup=fallback_lookup)
            first,last = int(focal_ends[j]),int(focal_ends[j+1])
            result[index] = {
                "pool":pool,"rows":n,"groups":(lookups if lookups.flags.owndata
                                                else lookups.copy()),
                "limits":{name:int(values[j]) for name,values in limits.items()},
                "presence":local_masks,"weapons":part_weapons,
                "movement":cohort_movement[first:last],"faction":cohort_faction[first:last],
                "normalize_focal":normalize,"wire_identities":wire_ids[lo:hi],
                "_bees_first_scalars_present":first_scalars_present,
                "fingerprints":None}

        # These exact contiguous upload trajectories share a physical pool,
        # masks and weapon-key table already. Construct a focal-first
        # logical cohort directly from those arrays, without a second
        # registration, block pack or weapon-key union. A partial FIFO
        # admission still uses the original per-trajectory descriptors.
        if (len(records)<2 or any(index!=records[0][0]+j
                                 for j,(index,_,_) in enumerate(records))):
            return
        parts = [result[index] for index,_,_ in records]
        if cohort_weapons is None and any(part["weapons"] is not None for part in parts):
            return
        size = int(focal_ends[-1])
        maximum = max(part["groups"].shape[1] for part in parts)
        focal_map = None
        if not maximum and size==len(selected):
            merged_pool,merged_masks,merged_ids = cohort,masks,wire_ids
            merged_weapons = cohort_weapons
            groups = np.empty((size,0),dtype=np.int32)
        else:
            # Bound the retained logical metadata, not the shared physical
            # payload. Large fleet cohorts can retain the existing path.
            metadata = (len(selected)*64 + sum(mask.nbytes for mask in masks.values())
                        + size*maximum*4
                        + (0 if cohort_weapons is None else
                           sum(ids.nbytes for ids in cohort_weapons.ids.values())))
            if metadata>min(8*1024**2,max(0,available-1024**3)//16
                            if available is not None else 0):
                return
            maps,extras,total = indexed_wire_observation_union(parts)
            order = np.empty(total,dtype=np.int32)
            for j,(lo,n) in enumerate(zip(starts,focal_counts)):
                first,last = int(focal_ends[j]),int(focal_ends[j+1])
                order[first:last] = np.arange(lo,lo+n,dtype=np.int32)
            cursor = size
            for j,rows in extras:
                end = cursor+len(rows)
                order[cursor:end] = starts[j]+rows
                cursor = end
            if cursor!=total:
                raise RuntimeError("Incomplete native observation cohort union.")
            groups = np.full((size,maximum),-1,dtype=np.int32)
            focal_map = np.empty(size,dtype=np.int64)
            for j,part in enumerate(parts):
                first,last = int(focal_ends[j]),int(focal_ends[j+1])
                focal_map[first:last] = maps[j][:part["rows"]]
                local = part["groups"]
                if local.shape[1]:
                    dest = groups[first:last,:local.shape[1]]
                    valid = local>=0
                    dest[valid] = maps[j][local[valid]]
            merged_rows = selected[order]
            merged_pool = SegmentedCompactObservationPool(
                [backing],np.zeros(total,dtype=np.int32),merged_rows,
                backing.offsets[merged_rows+1]-backing.offsets[merged_rows])
            merged_masks = {name:mask[order] for name,mask in masks.items()}
            merged_ids = wire_ids[order]
            merged_weapons = None if cohort_weapons is None else cohort_weapons.subset(order)
        if merged_weapons is not None:
            merged_weapons.keys = weapons.keys
            merged_weapons.shared_keys = True
        counts = np.count_nonzero(groups>=0,axis=1).astype(np.int32,copy=False)
        merged = {"pool":merged_pool,"rows":size,"groups":groups,
                  "limits":{name:int(values.max()) for name,values in limits.items()},
                  "presence":merged_masks,"weapons":merged_weapons,
                  "movement":cohort_movement,"faction":cohort_faction,
                  "normalize_focal":normalize,"wire_identities":merged_ids,
                  "_bees_first_scalars_present":first_scalars_present,
                  "fingerprints":None,"_bees_group_counts":counts}
        if focal_map is not None:
            # The cohort already resolved every duplicate focal identity
            # and group-only row. Reuse that exact map when other uploads
            # cannot reference any of its identities.
            merged["_bees_wire_focal_map"] = focal_map
            merged["_bees_wire_range"] = (int(merged_ids.min()),int(merged_ids.max()))
        for j,part in enumerate(parts):
            first,last = int(focal_ends[j]),int(focal_ends[j+1])
            part["_bees_group_counts"] = counts[first:last]
            part["_bees_native_cohort"] = (merged,j,len(parts))

    for table,records in grouped.items():
        try:
            # An upload table can straddle many 2,048-experience preparation
            # tasks. Share one bounded immutable backing across those tasks,
            # including a task containing only one fleet trajectory. The
            # cache is owned by the wire table, never a global row cache.
            packed = getattr(table,"_bees_packed_upload",None)
            table_rows = len(table.offsets)-1
            native_blocks = getattr(table,"_bees_block_table",False)
            if getattr(table,"_bees_segmented_table",False):
                share_upload = (table.nbytes<=bound and
                                table_rows*((BEES_OBSERVATION_SIZE+31)//32)*4<=bound)
            elif native_blocks:
                share_upload = (table.offsets.nbytes+table.positions.nbytes+
                                table.values.nbytes<=bound)
                # Metadata gathering also needs a bounded row lookup.
                share_upload = share_upload and table_rows*((BEES_OBSERVATION_SIZE+31)//32)*4<=bound
            else:
                share_upload = (any(lookups.shape[1] for _,_,lookups in records)
                                and table_rows*BEES_OBSERVATION_SIZE*4<=4*bound)
            if (packed is None and share_upload
                    and getattr(table,"_bees_pack_rejected_bound",-1)<bound):
                lock = table.__dict__.setdefault("_bees_pack_lock",threading.Lock())
                with lock:
                    packed = getattr(table,"_bees_packed_upload",None)
                    if (packed is None
                            and getattr(table,"_bees_pack_rejected_bound",-1)<bound):
                        packed = pack(table,np.arange(table_rows,dtype=np.int32))
                        if packed is None:
                            table._bees_pack_rejected_bound = bound
                        else:
                            table._bees_packed_upload = packed
            if packed is not None:
                finish(table,records,packed,(rows for _,rows,_ in records))
                continue
        except MemoryError:
            # Successfully completed parts are authoritative. The remaining
            # parts can use bounded cohort or single-trajectory preparation.
            records = [record for record in records if record[0] not in result]
        pending = deque([records])
        while pending:
            cohort = pending.popleft()
            if len(cohort)<2:
                continue
            try:
                row_ids = np.concatenate([rows for _,rows,_ in cohort])
                unique,inverse = np.unique(row_ids,return_inverse=True)
                packed = (pack(table,unique)
                          if len(unique)*BEES_OBSERVATION_SIZE*4<=4*bound else None)
                if packed is None:
                    middle = len(cohort)//2
                    pending.extendleft((cohort[middle:],cohort[:middle]))
                    continue
                ends = np.cumsum([len(rows) for _,rows,_ in cohort],dtype=np.int64)
                finish(table,cohort,packed,np.split(inverse,ends[:-1]))
            except MemoryError:
                continue
    return result


def _prepare_poca_observation_chunk(policy, buffer, *, recovery=False, memory_available=None):
    """Prepare a bounded trajectory's exact immutable features without model work."""
    import numpy as np
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil
    from bees_poca_compact_observations import CompactObservationPool, CompactObservationRow

    count = buffer.num_experiences
    if (count<=0 or len(policy.behavior_spec.observation_specs)!=1
            or tuple(policy.behavior_spec.observation_specs[0].shape)!=(BEES_OBSERVATION_SIZE,)):
        return None
    focal = ObsUtil.from_buffer(buffer,1)[0]
    groups = buffer[GroupObsUtil.get_name_at(0)]
    if len(focal)!=count or len(groups)!=count:
        return None
    focal_typed = isinstance(focal,TypedObservationField)
    group_typed = isinstance(groups,TypedObservationField)
    typed_counts = groups.group_counts() if group_typed else None
    maximum = (int(typed_counts.max(initial=0)) if typed_counts is not None
               else max(map(len,groups),default=0))
    # Bound compact storage for one trajectory. Leave room for the
    # collector and live optimizer.
    bound = 256*1024**2
    available = memory_available
    if available is None:
        _,available = _poca_cpu_resources()
    if available is not None:
        # Bounded row recovery must not reject a small conversion merely
        # because the full optimizer workspace cannot fit. It never
        # allocates the full wide PPO batch.
        bound = min(bound,max(0,available//(2 if recovery else 4)))
    # Typed transport already recorded exact identity and ragged group
    # indices. Borrow those arrays before the stock buffer is modified.
    # Consume the sidecars so a small later buffer cannot pin the row
    # cache of the entire upload unnecessarily.
    focal_refs = (focal.references if focal_typed else
                  getattr(focal,"__dict__",{}).pop("_bees_observation_refs",None))
    group_refs = (groups.references if group_typed else
                  getattr(groups,"__dict__",{}).pop("_bees_observation_refs",None))
    if focal_refs is not None:
        table, focal_ids, lengths = focal_refs
        if (lengths is None and len(focal_ids)==count and table.width==BEES_OBSERVATION_SIZE
                and (focal_typed or all(row is table._rows[i]
                                       for row,i in zip(focal,focal_ids.tolist())))):
            row_ids = focal_ids
            lookups = np.empty((count,0),dtype=np.int32) if not maximum else None
            if maximum and group_refs is not None:
                group_table, group_ids, group_lengths = group_refs
                if (group_table is table and group_lengths is not None
                        and len(group_lengths)==count
                        and (group_typed or tuple(group_lengths.tolist())==tuple(map(len,groups)))):
                    from itertools import chain
                    if group_typed or all(row is table._rows[i] for row,i in
                                         zip(chain.from_iterable(groups),group_ids.tolist())):
                        plan = getattr(groups,"group_plan",None) if group_typed else None
                        if plan is not None and np.array_equal(plan[0][:count],focal_ids):
                            row_ids,lookups = plan
                        else:
                            from bees_wan_transport import wire_group_observation_plan
                            row_ids,lookups = wire_group_observation_plan(
                                focal_ids,group_ids,group_lengths,len(table.offsets)-1)
            if lookups is not None:
                pool = CompactObservationPool.from_rows(
                    row_ids,BEES_OBSERVATION_SIZE,max_bytes=bound,table=table,
                    require_savings=False)
                if pool is not None:
                    return _prepare_poca_compact_chunk(
                        policy,pool,count,lookups,bound,table=table,row_ids=row_ids)
                return None
    rows = list(focal)
    objects = {id(row):i for i,row in enumerate(rows)}
    lookups = np.full((count,maximum),-1,dtype=np.int32)
    for i,group in enumerate(groups):
        for j,row in enumerate(group):
            index = objects.get(id(row))
            if index is None:
                index = len(rows)
                objects[id(row)] = index
                rows.append(row)
            lookups[i,j] = index
    if any(not isinstance(row,(np.ndarray,CompactObservationRow,CollectorObservation)) or row.dtype!=np.float32
           or row.shape!=(BEES_OBSERVATION_SIZE,) for row in rows):
        return None
    # Supported Bees rows benefit from direct structured-feature gathering
    # even when the block representation is not 25% smaller. A compression
    # ratio is not a reason to reconstruct a full-width PPO cache.
    pool = CompactObservationPool.from_rows(rows,BEES_OBSERVATION_SIZE,max_bytes=bound,
                                            require_savings=False)
    if pool is None:
        return None
    return _prepare_poca_compact_chunk(policy,pool,count,lookups,bound)


def _poca_observation_slice(buffer, start, stop):
    from mlagents.trainers.buffer import AgentBuffer
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil

    result = AgentBuffer()
    for key in (ObsUtil.get_name_at(0),GroupObsUtil.get_name_at(0),
                ObsUtil.get_name_at_next(0),GroupObsUtil.get_name_at_next(0)):
        if key in buffer:
            result[key].extend(buffer[key][start:stop])
    return result


def _take_prepared_poca_observations(policy, buffer, size, groupmate_counts, *, prefinished=None):
    """Consume staged chunks, recovering missing coverage without a dense union."""
    import numpy as np
    from bees_poca_compact_observations import (
        PreparedObservationChunks, replace_completed_observation_rows,
        rebase_completed_observation_rows,
    )

    prepared = getattr(buffer,"_bees_observation_chunks",None)
    buffer._bees_observation_chunks = None
    suffix = getattr(buffer,"_bees_observation_suffix",None) or {}
    buffer._bees_observation_suffix = None
    if prepared is None or prepared.rows != size:
        # Preserve valid prefix chunks. A skipped trajectory must not
        # force every later observation back onto the wide cache path.
        if prepared is None or prepared.rows>size:
            prepared = PreparedObservationChunks()
        start = prepared.rows
        from collections import deque
        saved = deque(sorted((offset,part) for offset,part in suffix.items()
                            if offset>=start and offset+part["rows"]<=size))
        try:
            while start<size:
                if saved and saved[0][0]==start:
                    _,part = saved.popleft()
                    prepared.append(part)
                    start += part["rows"]
                    continue
                stop = min(size,start+512,saved[0][0] if saved else size)
                while True:
                    source = _poca_observation_slice(buffer,start,stop)
                    part = _prepare_poca_observation_chunk(policy,source,recovery=True)
                    if part is not None or stop-start<=1:
                        break
                    stop = start+max(1,(stop-start)//2)
                if part is None:
                    print(f"[Bees PPO compact] recovery unavailable at row {start}/{size}",flush=True)
                    return None
                prepared.append(part)
                replace_completed_observation_rows(buffer,source,start,part)
                start = stop
        except MemoryError:
            return None
        print(f"[Bees PPO compact] recovered full staged coverage rows={size}",flush=True)
    from mlagents.torch_utils import default_device
    from bees_native_observation_pack import available as native_gather_available
    # Native gathering can stream directly into the admitted GPU pool or
    # selected pinned minibatch slabs. Avoid allocating a full host union
    # before the GPU copy. Other devices retain the contiguous fast path.
    result = prefinished
    if result is not None:
        pass  # Complete immutable native union built by the CPU worker.
    elif default_device().type=="cuda" and native_gather_available():
        result = prepared.finish_segmented()
    else:
        prepared = prepared.registered()
        _,available = _poca_cpu_resources()
        if available is None or prepared.nbytes <= max(0,available-512*1024**2):
            try:
                result = prepared.finish()
            except MemoryError:
                pass
        if result is None:
            result = prepared.finish_segmented()
            print(f"[Bees PPO compact] using segmented storage rows={size}",flush=True)
    if result is None or not np.array_equal((result["groups"]>=0).sum(axis=1),groupmate_counts):
        return None
    # The group count comparison above proves that every real group member
    # is represented by a nonnegative lookup. Only a fully certified
    # source may replace the vendor's first-scalar NaN mask reduction.
    result["_bees_first_scalars_present"] = all(
        part.get("_bees_first_scalars_present",False) for part in prepared.chunks)
    try:
        if "row_maps" in result:
            rebase_completed_observation_rows(
                buffer, result["pool"], result.pop("row_maps"),
                source_pools=(part["pool"] for part in prepared.chunks),
            )
    except MemoryError:
        # Partial rebasing is lossless. Keep the valid compact optimizer
        # cache instead of allocating a wide fallback under memory pressure.
        print("[Bees PPO compact] source pool release incomplete under memory pressure",flush=True)
    return result


class _PocaStagedActionStorage:
    """Bounded final numerical columns, filled by existing FIFO staging workers."""
    def __init__(self, capacity):
        self.capacity = capacity
        self.cursor = 0
        self._allocation_lock = threading.Lock()
        self.columns = None
        self.group_rows = 1
        self.group_lookup = None
        self.group_tables = None
        self.group_bases = {}
        self.group_valid = None

    def reset(self):
        """Reuse the completed update's pinned columns for a new FIFO buffer."""
        self.cursor = 0
        self.group_rows = 1
        self.group_bases.clear()
        if self.group_valid is not None:
            self.group_valid.fill(False)

    def reserve_group(self, rows, width):
        """Bound group storage independently; retain already published rows."""
        import numpy as np
        if width==0 and self.group_lookup is None:
            return True
        old_width = 0 if self.group_lookup is None else self.group_lookup.shape[0]
        if (self.group_valid is not None and not self.group_valid.any()
                and old_width > max(8, 2 * width)):
            # This storage has no published group rows yet. Do not carry a
            # much wider fleet lookup into a later narrow curriculum stage.
            self.group_lookup = None
            old_width = 0
        width = max(width,old_width)
        old_rows = 0 if self.group_tables is None else len(self.group_tables[0])
        # Allocate at most 128 MiB beyond the fixed focal columns. Grow
        # geometrically only when the observed action layout requires it.
        budget = 128*1024**2
        limit = (budget-width*self.capacity*4)//(11*(4+8))
        if rows>limit:
            return False
        # A growing lookup can consume previously spare table capacity.
        # Resize the backing, not existing views. Published IDs remain
        # unchanged, and only their populated numerical prefix is copied.
        capacity = (min(old_rows,limit) if rows<=old_rows
                    else min(limit,max(rows,self.capacity+1,2*old_rows)))
        lookup,tables = self.group_lookup,self.group_tables
        if width>old_width:
            # Keep the native gather's trailing element axis from allocation.
            # Reshaping a one-row strided span can invent incompatible strides.
            lookup = np.zeros((width,self.capacity,1),dtype=np.int32)
            if old_width and self.cursor:
                # Preserve only rows belonging to the current FIFO buffer.
                # Reused capacity contains stale rows from the prior update.
                lookup[:old_width, :self.cursor] = self.group_lookup[:, :self.cursor]
        if capacity!=old_rows:
            tables = (np.empty((capacity,11),dtype=np.float32),
                      np.empty((capacity,11),dtype=np.int64))
            if self.group_tables is None:
                for table in tables:
                    table[0].fill(0)
            else:
                for table,old in zip(tables,self.group_tables):
                    table[:self.group_rows] = old[:self.group_rows]
        self.group_lookup,self.group_tables = lookup,tables
        return True

    def group_view(self, rows):
        """Return only a certified immutable FIFO span, without copying."""
        from mlagents.torch_utils import torch
        with self._allocation_lock:
            if self.group_valid is None or not self.group_valid[rows].all():
                return None
            maximum = int(self.counts[rows].max(initial=0))
            if not maximum or self.group_tables is None:
                return None
            lookup = self.group_lookup[:maximum,rows,0]
            continuous,discrete = (table[:self.group_rows] for table in self.group_tables)
            return {"lookup":torch.from_numpy(lookup),"lookup_cpu":lookup,
                    "continuous":torch.from_numpy(continuous),
                    "discrete":torch.from_numpy(discrete)}

    def _allocate(self):
        if self.columns is not None:
            return
        import numpy as np
        from mlagents.trainers.buffer import BufferKey
        from mlagents.torch_utils import torch

        with self._allocation_lock:
            if self.columns is not None:
                return
            capacity = self.capacity
            continuous = BEES_CONTINUOUS_ACTIONS
            discrete = len(BEES_DISCRETE_BRANCHES)

            def empty(shape,dtype):
                # Reusable pinned allocations are owned by PyTorch, so
                # device transfers and allocator lifetime share one contract.
                if sys.platform.startswith("linux"):
                    try:
                        return torch.empty(shape,dtype=dtype,device="cpu",pin_memory=True)
                    except RuntimeError:
                        pass
                numpy_dtype = {torch.float32:np.float32,torch.long:np.int64,
                               torch.bool:np.bool_}[dtype]
                return torch.from_numpy(np.empty(shape,dtype=numpy_dtype))

            log_probs = empty((capacity,continuous+discrete),torch.float32)
            weights = empty(capacity,torch.float32)
            tensors = {
                BufferKey.CONTINUOUS_ACTION:empty((capacity,continuous),torch.float32),
                BufferKey.DISCRETE_ACTION:empty((capacity,discrete),torch.long),
                BufferKey.ACTION_MASK:empty((capacity,sum(BEES_DISCRETE_BRANCHES)),torch.float32),
                BufferKey.MASKS:empty(capacity,torch.bool),
                BufferKey.CONTINUOUS_LOG_PROBS:log_probs[:,:continuous],
                BufferKey.DISCRETE_LOG_PROBS:log_probs[:,continuous:],
            }
            self.log_tensor = log_probs
            self.dimension_tensor = empty((capacity,continuous+discrete),torch.float32)
            self.weight_tensor = weights
            self.tensors = tensors
            self.counts = np.empty(capacity,dtype=np.int32)
            self.group_valid = np.zeros(capacity,dtype=np.bool_)
            self.policy_mass = np.empty(capacity,dtype=np.float32)
            self.weights = weights.numpy()
            self.columns = {key:tensor.numpy() for key,tensor in tensors.items()}

    def write(self, records, action_spec):
        import numpy as np
        from mlagents.torch_utils import torch
        from mlagents.trainers.buffer import BufferKey
        from bees_poca_compact_observations import complete_native_observation_cohorts

        self._allocate()
        first = records[0][0]
        end = records[-1][0]+records[-1][1][0]
        for key,destination in self.columns.items():
            arrays = []
            for _,(count,fixed,_),_ in records:
                column = fixed[key]
                if isinstance(column,tuple):
                    if sum(map(len,column))!=count:
                        raise ValueError("Staged numerical column row count changed.")
                    arrays.extend(column)
                else:
                    if len(column)!=count:
                        raise ValueError("Staged numerical column row count changed.")
                    arrays.append(column)
            np.concatenate(arrays,axis=0,out=destination[first:end],casting="no")
        cursor = first
        movements = []
        for part in complete_native_observation_cohorts([part for _,_,part in records]):
            stop = cursor+part["rows"]
            count = part.get("_bees_group_counts")
            if count is not None:
                self.counts[cursor:stop] = count
            elif part["groups"].shape[1]:
                self.counts[cursor:stop] = np.count_nonzero(part["groups"]>=0,axis=1)
            else:
                self.counts[cursor:stop] = 0
            movement = part["movement"]
            if movement.shape!=(stop-cursor,):
                raise ValueError("Staged movement activity row count changed.")
            movements.append(movement)
            cursor = stop
        if cursor!=end:
            raise RuntimeError("Staged numerical cohort row count changed.")
        # The only temporary is the narrow movement vector for this closed
        # cohort; avoid running the full mask calculation per trajectory.
        movement = movements[0] if len(movements)==1 else np.concatenate(movements)
        mask = _build_bees_policy_dimension_mask(
            action_spec,self.tensors[BufferKey.ACTION_MASK][first:end],
            movement_activity=torch.from_numpy(movement),
            discrete_actions=self.tensors[BufferKey.DISCRETE_ACTION][first:end],
            communication_activity=torch.from_numpy(self.counts[first:end]>0),
            out=self.dimension_tensor[first:end])
        if mask is None:
            raise ValueError("Unsupported staged action dimension mask.")
        weights = self.weights[first:end]
        np.add(self.counts[first:end],1.0,out=weights,dtype=np.float32)
        np.reciprocal(weights,out=weights)
        weights *= self.columns[BufferKey.MASKS][first:end]
        # Every dimension of a logical row has the same sample weight.
        # Reduce the immutable activity mask once, not once per PPO epoch.
        row_mass = self.policy_mass[first:end]
        np.sum(mask.numpy(),axis=1,dtype=np.float32,out=row_mass)
        row_mass *= weights
        # Intern each closed cohort's existing indexed team-action tables
        # directly into the same bounded final storage, not at PPO freeze.
        # The lock covers shared ID allocation; focal writes stay disjoint.
        with self._allocation_lock:
            try:
                _poca_compact_group_action_cache(
                    [action for _,action,_ in records],end-first,self.counts[first:end],
                    staged=self,first=first)
            except MemoryError:
                # No valid marker was published. Discard the ID registry
                # in case allocation failed partway through its update.
                # Already published lookups and table rows remain valid.
                self.group_bases.clear()
        # Publish only after every column is complete. The original
        # action chunk now owns views of these same final columns, including
        # for a partial admission or stock fallback. No duplicate focal
        # action payload survives in the optimizer's retained records.
        for offset,action,part in records:
            stop = offset+action[0]
            for key,destination in self.columns.items():
                action[1][key] = destination[offset:stop]
            part["_bees_staged_actions"] = (self,offset)


def _poca_write_staged_actions(records, reservations, action_spec):
    if reservations is None:
        return
    storage = None
    spans = []

    def flush():
        if spans:
            try:
                storage.write(spans,action_spec)
            except (KeyError,TypeError,ValueError,MemoryError):
                # Unsupported layouts retain the original numerical path.
                pass
            spans.clear()

    for (trajectory,buffer),reservation in zip(records,reservations):
        action = getattr(buffer,"_bees_prepared_actions",None)
        part = getattr(buffer,"_bees_prepared_observations",None)
        candidate,offset = reservation if reservation is not None else (None,0)
        valid = (candidate is not None and action is not None and part is not None
                 and action[0]==part["rows"]==len(trajectory.steps)>0
                 and offset+action[0]<=candidate.capacity)
        if (candidate is not storage or not valid
                or (spans and offset!=spans[-1][0]+spans[-1][1][0])):
            flush()
            storage = candidate
        if valid:
            spans.append((offset,action,part))
    flush()


def _prepare_poca_action_chunk(buffer):
    """Tensorize immutable action fields while trajectories are staged."""
    import numpy as np
    from mlagents.trainers.buffer import BufferKey

    rows = buffer.num_experiences
    fixed = {}
    for key, dtype in ((BufferKey.CONTINUOUS_ACTION, np.float32),
                       (BufferKey.DISCRETE_ACTION, np.int64),
                       (BufferKey.ACTION_MASK, np.float32),
                       (BufferKey.MASKS, np.bool_),
                       (BufferKey.CONTINUOUS_LOG_PROBS, np.float32),
                       (BufferKey.DISCRETE_LOG_PROBS, np.float32)):
        if key not in buffer or len(buffer[key]) != rows:
            continue
        field = buffer[key]
        if (isinstance(field,TypedActionField) and field.parts
                and all(lengths is None and array.dtype==np.dtype(dtype)
                        and array.flags.c_contiguous for array,lengths in field.parts)):
            arrays = tuple(array for array,_ in field.parts)
            if sum(map(len,arrays))==rows:
                # The receiver already owns valid final-dtype numerical
                # chunks. Retain their leases until the single final join.
                fixed[key] = arrays[0] if len(arrays)==1 else arrays
                continue
        array = getattr(field, "_bees_typed_array", None)
        if array is None or len(array) != rows:
            array = field
        fixed[key] = np.ascontiguousarray(array, dtype=dtype)
    grouped = {}
    coordinates = None
    for key, dtype in ((BufferKey.GROUP_CONTINUOUS_ACTION, np.float32),
                       (BufferKey.GROUP_DISCRETE_ACTION, np.int64)):
        if key in buffer and len(buffer[key]) == rows:
            field = buffer[key]
            packed = getattr(field,"_bees_typed_group",None)
            if packed is not None and len(packed[1]) == rows:
                array,lengths = packed
                maximum = int(lengths.max(initial=0))
                if maximum:
                    # Pinned ML-Agents padded_to_batch uses zero for missing
                    # groupmates. Scatter real actions into position-major
                    # storage with one native assignment, preserving row order.
                    writer = getattr(array,"write_padded",None)
                    if writer is not None and array.dtype==np.dtype(dtype):
                        grouped[key] = _PocaIndexedGroupChunk(array,lengths)
                        continue
                    padded = np.zeros((maximum,rows,*array.shape[1:]),dtype=dtype)
                    if coordinates is None or not np.array_equal(coordinates[0],lengths):
                        row_ids = np.repeat(np.arange(rows,dtype=np.int64),lengths)
                        starts = np.cumsum(lengths,dtype=np.int64)-lengths
                        positions = np.arange(len(array),dtype=np.int64)-np.repeat(starts,lengths)
                        coordinates = (lengths,positions,row_ids)
                    padded[coordinates[1],coordinates[2]] = array
                    grouped[key] = tuple(padded)
                else:
                    grouped[key] = ()
            else:
                grouped[key] = tuple(np.ascontiguousarray(array,dtype=dtype)
                                     for array in field.padded_to_batch(dtype=dtype))
    return rows, fixed, grouped


def _poca_update_field_tensor(buffer, chunks, size, key, dtype):
    from mlagents.torch_utils import torch
    import numpy as np

    if isinstance(buffer, _PocaPreparedUpdateBuffer) and dtype == torch.float32:
        column = buffer.target_column(key)
        if column is not None:
            return torch.from_numpy(column)

    if chunks and all(key in part[1] for part in chunks):
        numpy_dtype = {torch.float32:np.float32,torch.long:np.int64,
                       torch.bool:np.bool_}[dtype]
        return torch.from_numpy(_poca_join_staged_column(chunks,key,dtype=numpy_dtype))
    field = buffer[key]
    if len(field) != size:
        raise RuntimeError("PPO cache field length differs from frozen buffer.")
    return _poca_cpu_tensor(field, dtype)


def _build_poca_static_tensor_cache(optimizer, buffer, *, groupmate_counts=None,
                                    prepared_loss_masks=None, lookahead=False,
                                    registered_observations=None):
    """Assemble the immutable observation/action cache, without critic targets."""

    import numpy as np
    from mlagents.torch_utils import torch
    from mlagents.trainers.buffer import BufferKey, RewardSignalUtil
    from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
    from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import (
        ExtrinsicRewardProvider,
    )

    policy = optimizer.policy
    if (
        policy.sequence_length != 1
        or len(policy.behavior_spec.observation_specs) != 1
        or not _is_bees_action_spec(policy.behavior_spec.action_spec)
        or any(
            not isinstance(provider, ExtrinsicRewardProvider)
            for provider in optimizer.reward_signals.values()
        )
    ):
        return None

    size = buffer.num_experiences
    if size <= 0:
        return None
    action_span = _poca_buffer_action_span(buffer,size)
    if groupmate_counts is None:
        groupmate_counts = (action_span[0].counts[action_span[1]] if action_span is not None
                            else _poca_groupmate_counts(policy,buffer,size))
    if groupmate_counts is None:
        return None

    factorized_group_obs = bool(
        getattr(optimizer, "_bees_factorized_poca", False)
    )
    observation_future = None
    def observation_cache(prefinished=None):
        prepared = (None if factorized_group_obs or
                    tuple(policy.behavior_spec.observation_specs[0].shape)!=(BEES_OBSERVATION_SIZE,)
                    else _take_prepared_poca_observations(policy,buffer,size,groupmate_counts,
                                                           prefinished=prefinished))
        if lookahead and prepared is None:
            raise RuntimeError("Lookahead requires complete compact observation coverage.")
        with learner_stage("ppo.cache.observations"):
            if prepared is not None:
                current_obs = [prepared["pool"]]
            else:
                observation_specs = policy.behavior_spec.observation_specs
                current_obs = [
                    _poca_bounded_observation_tensor(field, observation_specs[index].shape)
                    for index, field in enumerate(
                        ObsUtil.from_buffer(buffer, len(observation_specs))
                    )
                ]
        with learner_stage("ppo.cache.group_observations"):
            if prepared is not None:
                groups = prepared["groups"]
                fields = tuple(_PocaPackedGroupPosition(
                    np.ascontiguousarray(groups[:,i]),prepared["pool"],prepared["presence"])
                    for i in range(groups.shape[1]))
                focal_ids = np.arange(size,dtype=np.int32)
                groupmate_obs = _PocaPackedGroupObs(
                    (fields,),groups.nbytes+focal_ids.nbytes,
                    input_rows=int(groupmate_counts.sum(dtype=np.int64)),
                    unique_rows=len(prepared["pool"]),focal_ids=focal_ids)
            else:
                groupmate_obs = _build_poca_group_obs_cache(
                    policy,
                    buffer,
                    groupmate_counts,
                    factorized=factorized_group_obs,
                    current_obs=current_obs,
                )
        return prepared, current_obs, groupmate_obs

    # The authoritative native buffer is frozen. Its segmented observation
    # union reads only immutable chunks; the numerical fields use different
    # columns. Assemble both concurrently without another observation copy.
    observation_executor = None
    staged = getattr(buffer,"_bees_observation_chunks",None)
    if (observation_future is None and isinstance(buffer,_PocaPreparedUpdateBuffer) and buffer._stock is None
            and not factorized_group_obs
            and staged is not None and staged.rows==size
            and tuple(policy.behavior_spec.observation_specs[0].shape)==(BEES_OBSERVATION_SIZE,)):
        from mlagents.torch_utils import default_device
        from bees_native_observation_pack import available as native_gather_available
        if default_device().type=="cuda" and native_gather_available():
            cpus,available = _poca_cpu_resources()
            if (cpus>=8 and available is not None
                    and available>=POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES+1024**3):
                from bees_runtime_capacity import PocaExecutor
                observation_executor = PocaExecutor()
                observation_future = observation_executor.submit(
                    _prepare_poca_observation_union,
                    registered_observations if registered_observations is not None else staged)
    if observation_future is None:
        prepared,current_obs,groupmate_obs = observation_cache(
            registered_observations.finish_segmented()
            if registered_observations is not None else None)

    numerical_started = time.perf_counter()
    try:
        chunks = getattr(buffer, "_bees_action_chunks", None)
        if chunks is not None and sum(part[0] for part in chunks) != size:
            chunks = None

        def field_tensor(key, dtype):
            if action_span is not None:
                storage,rows = action_span
                if key in storage.columns:
                    return storage.tensors[key][rows]
            return _poca_update_field_tensor(buffer,chunks,size,key,dtype)

        with learner_stage("ppo.cache.actions_and_masks"):
            continuous_actions = field_tensor(
                BufferKey.CONTINUOUS_ACTION,
                torch.float32,
            )
            discrete_actions = field_tensor(
                BufferKey.DISCRETE_ACTION,
                torch.long,
            )
            action_masks = field_tensor(BufferKey.ACTION_MASK, torch.float32)
            loss_masks = (field_tensor(BufferKey.MASKS, torch.bool)
                          if prepared_loss_masks is None or action_span is not None else
                          _poca_cpu_tensor(prepared_loss_masks,torch.bool))
            log_keys = [key for key in (BufferKey.CONTINUOUS_LOG_PROBS,
                                         BufferKey.DISCRETE_LOG_PROBS) if key in buffer]
            if not log_keys:
                return None
            if action_span is not None and len(log_keys)==2:
                storage,rows = action_span
                old_log_probs = storage.log_tensor[rows]
            elif (len(log_keys)==2 and chunks
                    and all(all(key in part[1] for key in log_keys) for part in chunks)
                    and all(array.ndim==2 for part in chunks for key in log_keys
                            for array in _poca_column_parts(part[1][key]))):
                widths = [_poca_column_parts(chunks[0][1][key])[0].shape[1] for key in log_keys]
                joined = np.empty((size,sum(widths)),dtype=np.float32)
                offset = 0
                for key,width in zip(log_keys,widths):
                    arrays = []
                    for count,fields,_ in chunks:
                        columns = _poca_column_parts(fields[key])
                        if sum(map(len,columns))!=count:
                            raise RuntimeError("Staged log probability column length changed.")
                        arrays.extend(columns)
                    # NumPy accepts a strided output view. Write the final
                    # joint matrix directly without per-trajectory ctypes
                    # descriptors or an intermediate column allocation.
                    np.concatenate(arrays,axis=0,out=joined[:,offset:offset+width],
                                   casting="unsafe")
                    offset += width
                old_log_probs = torch.from_numpy(joined)
            else:
                parts = [field_tensor(key,torch.float32) for key in log_keys]
                old_log_probs = parts[0] if len(parts)==1 else torch.cat(parts,dim=1)

            def group_tensors(key, numpy_dtype, torch_dtype):
                if key not in buffer:
                    return []
                # Pinned ML-Agents pads absent group actions with zero. Merge
                # position-major typed chunks directly into final storage,
                # including trajectories with fewer surviving teammates.
                packed = _poca_merge_group_action_chunks(chunks,key,size,numpy_dtype)
                if isinstance(packed,np.ndarray):
                    return list(torch.from_numpy(packed).unbind(0))
                if packed is not None:
                    return [_poca_cpu_tensor(array,torch_dtype) for array in packed]
                return [_poca_cpu_tensor(arr, torch_dtype)
                        for arr in buffer[key].padded_to_batch(dtype=numpy_dtype)]

            compact_actions = (action_span[0].group_view(action_span[1])
                               if action_span is not None else None)
            empty_staged = (action_span is not None and not groupmate_counts.any()
                            and action_span[0].group_valid[action_span[1]].all())
            if compact_actions is None and not empty_staged:
                try:
                    compact_actions = _poca_compact_group_action_cache(chunks,size,groupmate_counts)
                except MemoryError:
                    compact_actions = None
            if compact_actions is None and not empty_staged:
                group_continuous = group_tensors(BufferKey.GROUP_CONTINUOUS_ACTION, np.float32, torch.float32)
                group_discrete = group_tensors(BufferKey.GROUP_DISCRETE_ACTION, np.int64, torch.long)
            else:
                group_continuous,group_discrete = [],[]

        if observation_future is not None:
            join_started = time.perf_counter()
            result,union_seconds = observation_future.result()
            wait_seconds = time.perf_counter()-join_started
            if lookahead and result is None:
                return None
            prepared,current_obs,groupmate_obs = observation_cache(result)
            print("[Bees PPO cache assembly] "
                  f"observation_union_seconds={union_seconds:.6f} "
                  f"numerical_seconds={join_started-numerical_started:.6f} "
                  f"observation_join_wait_seconds={wait_seconds:.6f}",flush=True)
    finally:
        if observation_executor is not None:
            observation_executor.shutdown(wait=True)

    movement_activity = (prepared["movement"] if prepared is not None else
                         _bees_movement_activity(
                             policy, buffer, current_observations_cpu=current_obs[0]
                         ))
    movement_tensor = (
        None
        if movement_activity is None
        else _poca_cpu_tensor(movement_activity, torch.float32)
    )
    from bees_mlagents_structured_policy import FACTION_INDEX
    faction_values = (prepared["faction"] if prepared is not None else
                      current_obs[0][:, FACTION_INDEX]
                      .detach().cpu().numpy().astype(np.float32,copy=True))

    prepared_metadata = {}
    if prepared is not None:
        pool = prepared["pool"]
        weapon_bytes = (0 if pool.weapon_index is None else
                        sum(ids.nbytes for ids in pool.weapon_index.ids.values())
                        +pool.weapon_index.active.nbytes)
        prepared_metadata = {
            "_bees_first_scalars_present":prepared.get("_bees_first_scalars_present",False),
            "_dual_focal_presence":{name:mask[:size] for name,mask in prepared["presence"].items()},
            "compact_observation_dense_bytes":len(pool)*BEES_OBSERVATION_SIZE*4,
            "compact_observation_packed_bytes":pool.nbytes+weapon_bytes+pool.feature_counts.nbytes,
            "compact_observation_unique_rows":len(pool),
            "compact_observations_staged":True,
        }

    # These weights depend only on immutable experience, not the current
    # policy. Compute them once rather than launching the same mask
    # arithmetic in every shuffled minibatch and every PPO epoch.
    dimension_mask = (action_span[0].dimension_tensor[action_span[1]]
                      if action_span is not None and prepared is not None else
                      _build_bees_policy_dimension_mask(
                          policy.behavior_spec.action_spec, action_masks,
                          movement_activity=movement_tensor, discrete_actions=discrete_actions,
                          communication_activity=torch.from_numpy((groupmate_counts>0).astype(np.float32))))
    sample_weights = (action_span[0].weight_tensor[action_span[1]]
                      if action_span is not None else torch.from_numpy(
                          1.0/np.maximum(np.asarray(groupmate_counts,dtype=np.float32)+1.0,1.0)
                      ) * loss_masks.to(action_masks.dtype))
    return {
        **prepared_metadata,
        "dimension_mask": dimension_mask,
        "sample_weights": sample_weights,
        "_bees_loss_mass_cpu": ((action_span[0].weights[action_span[1]],
                                action_span[0].policy_mass[action_span[1]])
                               if action_span is not None and prepared is not None else None),
        "size": size,
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "factorized_group_obs": factorized_group_obs,
        "continuous_actions": continuous_actions,
        "discrete_actions": discrete_actions,
        "group_continuous": group_continuous,
        "group_discrete": group_discrete,
        "compact_group_actions": compact_actions,
        "action_masks": action_masks,
        "loss_masks": loss_masks,
        "old_log_probs": old_log_probs,
        "movement_activity": movement_tensor if dimension_mask is None else None,
        "groupmate_counts": np.asarray(
            groupmate_counts,
            dtype=np.int32,
        ),
        "faction_values": faction_values,
        "slot_limits": (prepared["limits"] if prepared is not None else
            _structured_training_slot_limits(
                policy,
                buffer,
                include_group_observations=not factorized_group_obs,
                current_observations_cpu=current_obs[0],
                packed_group_observations=groupmate_obs,
            )),
        "storage": "cpu",
    }


def _build_poca_update_tensor_cache(optimizer, buffer, *, normalized_advantages=None,
                                    groupmate_counts=None, prepared_loss_masks=None,
                                    prepared_static=None, registered_observations=None):
    """Finalize only model-dependent columns after the last critic pass."""
    from mlagents.torch_utils import torch
    from mlagents.trainers.buffer import BufferKey, RewardSignalUtil

    cache = prepared_static
    if cache is None:
        cache = _build_poca_static_tensor_cache(optimizer,buffer,
            groupmate_counts=groupmate_counts,prepared_loss_masks=prepared_loss_masks,
            registered_observations=registered_observations)
    if cache is None:
        return None
    size = buffer.num_experiences
    contiguous_targets = (isinstance(buffer, _PocaPreparedUpdateBuffer)
                          and buffer._stock is None
                          and buffer._target_storage is not None
                          and buffer._target_rows == size
                          and set(optimizer.reward_signals) == {"extrinsic"})
    chunks = None if contiguous_targets else getattr(buffer,"_bees_action_chunks",None)
    if chunks is not None and sum(part[0] for part in chunks)!=size:
        chunks = None
    spans = None if contiguous_targets else getattr(buffer,"_bees_device_value_spans",None)
    if (not spans or set(optimizer.reward_signals)!={"extrinsic"}
            or sum(hi-lo for _,lo,hi in spans)!=size):
        spans = None

    def field(key):
        return _poca_update_field_tensor(buffer,chunks,size,key,torch.float32)

    with learner_stage("ppo.cache.returns_and_values"):
        if contiguous_targets:
            # Targets already occupy the final admitted pinned allocation.
            # Keep PyTorch views of that allocation rather than creating
            # four new NumPy-to-Torch descriptors at PPO freeze.
            targets = buffer._target_tensor[:, :size]
            cache.update({
                "advantages": targets[0],
                "returns": {"extrinsic": targets[1]},
                "old_values": {"extrinsic": targets[2]},
                "old_baselines": {"extrinsic": targets[3]},
                "_critic_value_spans": None,
            })
            buffer.finalize_scalar_pack(cache,normalized_advantages)
        else:
            cache.update({
                "advantages": (field(BufferKey.ADVANTAGES) if normalized_advantages is None
                               else _poca_cpu_tensor(normalized_advantages,torch.float32)),
                "returns": {name:field(RewardSignalUtil.returns_key(name))
                            for name in optimizer.reward_signals},
                "old_values": {name:field(RewardSignalUtil.value_estimates_key(name))
                               for name in optimizer.reward_signals},
                "old_baselines": {name:field(RewardSignalUtil.baseline_estimates_key(name))
                                  for name in optimizer.reward_signals},
                "_critic_value_spans": spans,
            })
    with learner_stage("ppo.cache.retire_chunks"):
        buffer._bees_action_chunks = None
        buffer._bees_device_value_spans = None
        buffer._bees_observation_chunks = None
        buffer._bees_observation_suffix = None
    return cache


def _prepare_poca_observation_union(chunks):
    started = time.perf_counter()
    return chunks.finish_segmented(),time.perf_counter()-started


def _poca_take_observation_storage(optimizer,pool,device,*,rows=None,blocks=None,
                                   required=None,room=None):
    """Claim one completed backing only after choosing an admissible layout."""
    if optimizer is None or not sys.platform.startswith("linux"):
        return None,0
    idle = optimizer.__dict__.setdefault("_bees_idle_observation_storage",{})
    # An active primary partial shard and its lookahead can contend for
    # idle storage. Remove ownership atomically before selecting any tensor.
    spare = idle.pop(device.index,{})
    selected,credit = pool.reusable_storage(spare,device,rows=rows,blocks=blocks)
    if room is not None:
        # Releasing nonmatching backing restores allocator headroom.
        # Return an unused candidate without overwriting a newer retirement.
        released = sum(t.numel()*t.element_size() for name,t in spare.items()
                       if name not in selected)
        if required>room+credit+released:
            if spare:
                idle.setdefault(device.index,spare)
            return None,0
    return selected,credit


_POCA_STATIC_COLUMNS = (
    "continuous_actions","discrete_actions","action_masks","loss_masks",
    "old_log_probs","dimension_mask","group_continuous","group_discrete",
    "compact_group_actions",
)
_POCA_FIXED_COLUMNS = _POCA_STATIC_COLUMNS + (
    "advantages","returns","old_values","old_baselines","movement_activity","sample_weights",
)


def _poca_fixed_columns(cache, *, static=False):
    return {key:cache[key] for key in (_POCA_STATIC_COLUMNS if static else _POCA_FIXED_COLUMNS)
            if key in cache}


def _poca_fixed_source(cache):
    fixed = {**_poca_fixed_columns(cache), **{
        key:cache[key] for key in ("groupmate_counts","faction_values","slot_limits","row_work",
                                   "compact_observations_staged")
        if key in cache}}
    admitted = cache.get("_admitted_scalar_pack")
    if admitted is not None:
        host,names = admitted
        fixed["_admitted_scalar_pack"] = admitted
        fixed["_resident_scalar_pack"] = (host,{
            id((fixed if parent is None else fixed[parent])[key]):index
            for index,(parent,key) in enumerate(names)})
    return fixed


def _poca_fixed_tensor_leaves(value, path=()):
    from mlagents.torch_utils import torch
    if isinstance(value,torch.Tensor):
        yield path,value
    elif isinstance(value,dict):
        for key,child in value.items():
            yield from _poca_fixed_tensor_leaves(child,path+(key,))
    elif isinstance(value,(tuple,list)):
        for key,child in enumerate(value):
            yield from _poca_fixed_tensor_leaves(child,path+(key,))


def _poca_take_fixed_storage(optimizer, columns, device):
    """Claim matching flat backing allocations for the immutable columns."""
    if optimizer is None or not sys.platform.startswith("linux"):
        return None,0
    idle = optimizer.__dict__.setdefault("_bees_idle_fixed_storage",{}).get(device.index,{})
    storage,credit = {},0
    for path,value in _poca_fixed_tensor_leaves(columns):
        backing = idle.pop(path,None)
        size = value.numel()
        if (backing is not None and value.device!=device
                and backing.device==device and backing.dtype==value.dtype
                and size<=backing.numel()<=max(size,size*5//4)):
            storage[path] = backing
            credit += size*value.element_size()
    return storage,credit


def _poca_copy_fixed_tensor(value, device, storage, path, *, non_blocking=False):
    if value.device==device:
        return value
    asynchronous = non_blocking and value.device.type=="cpu" and value.is_pinned()
    if storage is None:
        return transfer_tensor(value,device,non_blocking=asynchronous)
    from bees_poca_compact_observations import _resident_buffer
    target = _resident_buffer(storage,path,(value.numel(),),value.dtype,device).view(value.shape)
    copy_tensor(target,value,non_blocking=asynchronous)
    return target


def _poca_fixed_transfer_bytes(columns):
    # Count actual destinations, even if two source views alias.
    return sum(tensor.numel()*tensor.element_size()
               for _,tensor in _poca_fixed_tensor_leaves(columns))


def _poca_discard_idle_storage(optimizer,index):
    if optimizer is None:
        return False
    observations = getattr(optimizer,"_bees_idle_observation_storage",{}).pop(index,None)
    fixed = getattr(optimizer,"_bees_idle_fixed_storage",{}).pop(index,None)
    return bool(observations or fixed)


def _poca_retire_device_storage(optimizer,pool,fixed_storage,index,reserve):
    """Retain capacity, not metadata, only after the existing device barrier."""
    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool
    if not sys.platform.startswith("linux"):
        return
    free,_ = torch.cuda.mem_get_info(index)
    if free<reserve:
        _poca_discard_idle_storage(optimizer,index)
        return
    observations = optimizer.__dict__.setdefault("_bees_idle_observation_storage",{})
    fixed = optimizer.__dict__.setdefault("_bees_idle_fixed_storage",{})
    if (type(pool) is CompactObservationPool and pool.device.type=="cuda"
            and pool.device.index==index):
        observations[index] = pool.completed_resident_storage()
    else:
        observations.pop(index,None)
    if fixed_storage:
        fixed[index] = fixed_storage
    else:
        fixed.pop(index,None)


def _poca_drop_secondary_residency(cache):
    observations = cache.pop("_dual_observation_shards",None)
    fixed = cache.pop("_dual_fixed_cache",None)
    return observations is not None or fixed is not None


def _preload_poca_observation_pool(optimizer, cache, device, workspace, batch_size, *, build_lookup=False,
                                   active_update=None):
    """Overlap immutable observations, actions and masks with the preceding update.

    The CPU cache remains authoritative until exact FIFO admission. Only
    one preview exists; no extra execution lane or model access is needed.
    """
    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool

    gate = getattr(active_update,"_bees_preload_gate",None)
    if (cache is None or device is None or workspace is None or gate is None
            or not sys.platform.startswith("linux") or device.type!="cuda"):
        return
    # The optimizer opens this gate only after its workspace baseline and
    # execution route have been established. No new capture can start on
    # an update which permits overlap.
    with gate["lock"]:
        if not gate["open"]:
            return
    pool = cache["current_obs"][0]
    groups = cache.get("groupmate_obs")
    if (not isinstance(pool,CompactObservationPool) or pool.device.type!="cpu"
            or not isinstance(groups,_PocaPackedGroupObs) or groups.focal_ids is None
            or not all(p is None or p.values is pool for field in groups.fields for p in field)):
        return
    # These inputs are fixed by FIFO admission. Scalar targets and
    # normalization weights remain on the host until the final critic pass.
    fixed = _poca_fixed_columns(cache,static=True)
    fixed_bytes = _poca_fixed_transfer_bytes(fixed)
    with torch.cuda.device(device):
        storage, credit = _poca_take_observation_storage(optimizer,pool,device)
        fixed_storage,fixed_credit = _poca_take_fixed_storage(optimizer,fixed,device)
        stream = getattr(optimizer,"_bees_observation_preload_stream",None)
        try:
            with gate["lock"]:
                if not gate["open"] or gate["started"]:
                    return
                free,total = torch.cuda.mem_get_info(device)
                reserve,comparable = _poca_workspace_reserve(
                    workspace,_poca_workspace_shape(cache,batch_size),total)
                if not comparable or pool.device_bytes-credit+fixed_bytes-fixed_credit+2*reserve>free:
                    return
                # Global peaks after this claim include next-update
                # inputs. Serialize allocation, not the DMA completion.
                gate["peak_before"] = int(torch.cuda.max_memory_allocated(device))
                gate["started"] = True
                started = time.perf_counter()
                if stream is None or stream.device != device:
                    stream = optimizer._bees_observation_preload_stream = torch.cuda.Stream(device=device)
                with torch.cuda.stream(stream):
                    resident = pool.to(device,storage=storage)
                    resident_fixed = _poca_move_cache_tensors(fixed,device,storage=fixed_storage,non_blocking=True)
                    if (build_lookup and type(resident) is CompactObservationPool
                            and cache.get("_dual_focal_presence") is not None
                            and _poca_dual_options_compatible()):
                        # The first admission snapshot already reserved
                        # room for the entire next cache and two workspaces.
                        # An optional lookup must fit in the remainder;
                        # avoid a second blocking HIP memory query.
                        lookup_room = max(0,free-pool.device_bytes-fixed_bytes-2*reserve)
                        resident.prepare_resident_feature_lookup(lookup_room)
            stream.synchronize()
        except torch.cuda.OutOfMemoryError:
            if stream is not None:
                stream.synchronize()
            return
        cache["_preloaded_static_inputs"] = (resident,resident_fixed,fixed_bytes,fixed_storage)
        print("[Bees PPO observation preload] "
              f"bytes={resident.device_bytes+fixed_bytes} reused_bytes={credit+fixed_credit} "
              f"seconds={time.perf_counter()-started:.6f}",
              flush=True)


def _poca_register_observation_prefix(registered, parts, focal_capacity=0):
    """Extend one lookahead's exact observation registration off the owner thread."""
    from bees_poca_compact_observations import (
        PreparedObservationChunks, complete_native_observation_cohorts,
    )
    try:
        if registered is None:
            registered = PreparedObservationChunks(focal_capacity=focal_capacity)
        registered.append_many([dict(part) for part in
                                complete_native_observation_cohorts(parts)])
        return registered
    except MemoryError:
        print("[Bees PPO lookahead] CPU observation registration exhausted memory; using fallback",flush=True)
        return None


def _poca_preview_cpu_future(worker):
    return getattr(worker, "_bees_cpu_ready", worker)


def _poca_finish_preview_cpu(worker, ready):
    if ready.done():
        return
    if worker.cancelled():
        # This manually published milestone has no executor to notify waiters
        # after cancellation. Publish the absence of a cache as a result.
        ready.set_result(None)
    else:
        error = worker.exception()
        if error is None:
            ready.set_result(worker.result())
        else:
            ready.set_exception(error)


def _poca_pending_preview_work(worker):
    ready = _poca_preview_cpu_future(worker)
    return ready if not ready.done() else worker if not worker.done() else None


def _prepare_poca_static_lookahead(optimizer, source,
                                   preload_device=None, workspace=None, batch_size=0,
                                   active_update=None, build_lookup=False,
                                   prepare_dual=False, registered_prefix=None,
                                   cpu_ready=None):
    """Assemble immutable numerical fields and overlap observation residency."""
    import numpy as np
    started = time.perf_counter()
    try:
        # The same FIFO offsets govern critic access and final PPO
        # admission. Construct once, before the builder detaches chunks.
        offsets = np.cumsum([0,*[part["rows"] for part in
                                 source._bees_observation_chunks.chunks]],dtype=np.int64)
        registered = None
        if registered_prefix is not None:
            registered, prefix_parts = registered_prefix
            registered = _poca_register_observation_prefix(
                registered,source._bees_observation_chunks.chunks[prefix_parts:])
            if registered is not None and registered.rows != source.num_experiences:
                raise RuntimeError("Incomplete incremental observation registration.")
        # Retain the original trajectory descriptors for the contiguous
        # action span and exact FIFO checks. Only observation assembly
        # consumes the already registered prefix.
        cache = _build_poca_static_tensor_cache(
            optimizer,source,lookahead=True,registered_observations=registered)
        if cache is not None:
            cache["_bees_prefix_offsets"] = offsets
            # Keep the cache shape stable for concurrent critic readers.
            # The full-update future publishes the normalized values only
            # after completing the remaining CPU work.
            cache["_bees_normalized_advantages"] = None
            # Placement costs depend only on these immutable rows. Prepare
            # them on the existing CPU lane, not between optimizer updates.
            if prepare_dual:
                _poca_estimate_row_work(cache)
            elif _poca_dual_options_compatible():
                # Exact team identities do not depend on the model or
                # GPU placement. Prepare them before the GPU lease.
                cache["_bees_team_groups"] = _poca_minibatch_team_groups(cache)
        # The critic can consume the exact immutable CPU union immediately.
        # The optimizer still joins the worker before taking GPU ownership.
        if cpu_ready is not None:
            cpu_ready.set_result(cache)
        if (cache is not None and active_update is not None and not active_update.done()
                and preload_device is not None and workspace is not None
                and sys.platform.startswith("linux") and preload_device.type=="cuda"):
            # CPU registration usually finishes before the preceding PPO
            # update opens its GPU-admission gate. Do not permanently miss
            # the one allowed preload merely because CPU preparation won
            # that race. The existing optimizer-ready event also wakes on
            # update failure; it does not hold a GPU lease or the GIL.
            ready = getattr(active_update,"_bees_optimizer_ready",None)
            if ready is not None:
                ready.wait()
            if not active_update.done():
                _preload_poca_observation_pool(optimizer,cache,preload_device,workspace,batch_size,
                                               build_lookup=build_lookup,active_update=active_update)
        if cache is not None:
            # Keep the existing GPU preload and critic-ready milestones ahead
            # of CPU-only advantage normalization. The full-update future
            # still joins this immutable work before PPO admission.
            from mlagents.trainers.buffer import BufferKey
            chunks = source._bees_action_chunks
            if (chunks and sum(part[0] for part in chunks)==source.num_experiences
                    and all(BufferKey.ADVANTAGES in part[1] for part in chunks)):
                cache["_bees_normalized_advantages"] = _normalize_poca_advantages(
                    optimizer.policy,source,write_back=False,
                    groupmate_counts=cache["groupmate_counts"],
                    prepared_weights=cache["sample_weights"].numpy())
        print("[Bees PPO lookahead] "
              f"prepared_rows={source.num_experiences} success={int(cache is not None)} "
              f"prepare_seconds={time.perf_counter()-started:.6f}",flush=True)
        return cache
    except MemoryError as exc:
        print(f"[Bees PPO lookahead] CPU compact preparation exhausted memory: {exc}",flush=True)
        return None


def _poca_select_observation_rows(pool, ids, device, *, non_blocking=False):
    """Select logical observation rows, transferring only packed blocks when available."""
    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool

    if isinstance(pool, CompactObservationPool):
        return pool.select(ids, device, non_blocking=non_blocking)
    index_on = _poca_index_transfers(ids)
    return _poca_gather_transfer(pool,0,index_on(pool.device),device,
                                 non_blocking=non_blocking)


def _poca_tensor_cache_nbytes(value) -> int:
    """Count unique torch tensor storage represented by a nested cache structure."""

    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool
    seen = set()

    def visit(item):
        if isinstance(item, CompactObservationPool):
            identity = id(item)
            if identity in seen:
                return 0
            seen.add(identity)
            return item.device_bytes
        if isinstance(item, torch.Tensor):
            identity = id(item)
            if identity in seen:
                return 0
            seen.add(identity)
            return int(item.numel()) * int(item.element_size())
        if isinstance(item, dict):
            # The admitted pack aliases scalar fields already counted.
            return sum(visit(child) for key,child in item.items()
                       if key!="_admitted_scalar_pack")
        if isinstance(item, (list, tuple)):
            return sum(visit(child) for child in item)
        return 0

    return int(visit(value))


def _poca_promote_fixed_scalar_pack(source,promoted,device,*,critic_spans=None,storage=None):
    """Install one resident scalar backing from CPU targets and retained critic results."""
    from mlagents.torch_utils import torch

    admitted = source.get("_admitted_scalar_pack")
    if admitted is not None and not critic_spans:
        host,names = admitted
        packed = _poca_copy_fixed_tensor(host,device,storage,("_scalar_pack",),non_blocking=True)
        rows = {}
        for index,(parent,key) in enumerate(names):
            owner = promoted if parent is None else promoted[parent]
            owner[key] = packed[index]
            rows[id(owner[key])] = index
        promoted["_resident_scalar_pack"] = (packed,rows)
        return packed

    names = [(None,key) for key in ("advantages","movement_activity","sample_weights")]
    names += [(key,name) for key in ("returns","old_values","old_baselines")
              for name in source.get(key,{})]
    fields = []
    for parent,key in names:
        owner = source if parent is None else source[parent]
        value = owner.get(key)
        if (isinstance(value,torch.Tensor) and value.device.type=="cpu"
                and value.dtype==torch.float32 and value.ndim==1):
            fields.append((parent,key,value))
    if len(fields)<2 or len({len(value) for _,_,value in fields})!=1:
        return None
    # All values are immutable for the lifetime of this PPO update.
    # A native admitted buffer already owns contiguous CPU target columns;
    # its single packed upload replaces the fragmented device-span join.
    # Compatibility buffers may still retain exact critic device spans.
    count = len(fields[0][2])
    resident = []
    if (critic_spans and sum(hi-lo for _,lo,hi in critic_spans)==count
            and all(pack.device==device and pack.dtype==torch.float32
                    and pack.ndim==2 and pack.shape[0] in (1,2)
                    and 0<=lo<hi<=pack.shape[1] for pack,lo,hi in critic_spans)):
        resident = [field for field in fields
                    if field[:2] in (("old_values","extrinsic"),("old_baselines","extrinsic"))]
    cpu_fields = [field for field in fields
                  if not any(field[0]==r[0] and field[1]==r[1] for r in resident)]
    fields = cpu_fields+resident
    try:
        host = torch.empty((len(cpu_fields),count),dtype=torch.float32,
                           device="cpu",pin_memory=True)
    except RuntimeError:
        return None
    for index,(_,_,value) in enumerate(cpu_fields):
        host[index].copy_(value)
    if resident:
        from bees_poca_compact_observations import _resident_buffer
        packed = _resident_buffer(storage,("_scalar_pack",),(len(fields)*count,),
                                  torch.float32,device).view(len(fields),count)
        if cpu_fields:
            copy_tensor(packed[:len(cpu_fields)],host,non_blocking=True)
        for index,(parent,_,_) in enumerate(resident,len(cpu_fields)):
            # Spans were coalesced by critic cohort as trajectories were
            # appended. Join on the device without uploading CPU mirrors.
            values = [pack[0 if parent=="old_values" else -1,lo:hi]
                      for pack,lo,hi in critic_spans]
            if len(values)==1:
                packed[index].copy_(values[0])
            else:
                torch.cat(values,out=packed[index])
    else:
        packed = _poca_copy_fixed_tensor(host,device,storage,("_scalar_pack",),non_blocking=True)
    rows = {}
    for index,(parent,key,_) in enumerate(fields):
        owner = promoted if parent is None else promoted[parent]
        owner[key] = packed[index]
        rows[id(owner[key])] = index
    promoted["_resident_scalar_pack"] = (packed,rows)
    return packed


def _poca_promote_cache(cache,device,*,critic_spans=None,fixed_storage=None):
    """Transfer immutable fixed targets once and retain cache field views."""
    from mlagents.torch_utils import torch

    # Shallow copies of dictionaries permit removing packed fields from
    # the generic mover without changing the authoritative CPU cache.
    source = dict(cache)
    source.pop("_admitted_scalar_pack",None)
    for key in ("returns","old_values","old_baselines"):
        if key in source:
            source[key] = dict(source[key])
    def move_source(value):
        if fixed_storage is None:
            return _poca_move_cache_tensors(value,device)
        static = _poca_fixed_columns(value,static=True)
        moved = _poca_move_cache_tensors(
            {key:child for key,child in value.items() if key not in static},device)
        moved.update(_poca_move_cache_tensors(static,device,storage=fixed_storage))
        moved["_bees_fixed_storage"] = fixed_storage
        return moved

    packed_fields = {}
    try:
        packed_fields = {key:{} for key in ("returns","old_values","old_baselines")}
        packed = _poca_promote_fixed_scalar_pack(cache,packed_fields,device,
                                                critic_spans=critic_spans,storage=fixed_storage)
    except torch.cuda.OutOfMemoryError:
        packed = None
    if packed is None:
        if fixed_storage is not None:
            fixed_storage.pop(("_scalar_pack",),None)
        # Drop only the redundant pack descriptor; the authoritative
        # scalar tensor views still own the underlying CPU storage.
        return move_source({key:value for key,value in cache.items() if key!="_admitted_scalar_pack"})
    for key in ("advantages","movement_activity","sample_weights"):
        if key in packed_fields:
            source.pop(key,None)
    for parent in ("returns","old_values","old_baselines"):
        for key in packed_fields[parent]:
            source[parent].pop(key,None)
    promoted = move_source(source)
    for key,value in packed_fields.items():
        if key in ("returns","old_values","old_baselines"):
            promoted.setdefault(key,{}).update(value)
        else:
            promoted[key] = value
    return promoted


def _poca_move_cache_tensors(value, device, *, non_blocking=False,storage=None,path=()):
    """Move tensor storage, optionally reusing completed fixed allocations."""
    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool
    if isinstance(value,CompactObservationPool):
        return value.to(device)
    if isinstance(value,torch.Tensor):
        return _poca_copy_fixed_tensor(value,device,storage,path,non_blocking=non_blocking)
    def move(key,child):
        return _poca_move_cache_tensors(child,device,non_blocking=non_blocking,
                                        storage=storage,path=path+(key,))
    if isinstance(value,dict):
        return {key:move(key,child) for key,child in value.items()}
    if isinstance(value,list):
        return [move(key,child) for key,child in enumerate(value)]
    if isinstance(value,tuple):
        return tuple(move(key,child) for key,child in enumerate(value))
    return value


def _poca_workspace_shape(cache, batch_size):
    if cache is None:
        return None
    counts = cache["groupmate_counts"]
    return {
        "batch_size": int(batch_size),
        "max_groupmates": int(counts.max()) if counts.size else 0,
        "slot_limits": dict(cache.get("slot_limits") or {}),
    }


def _poca_workspace_covers(measured, current):
    return (
        current["batch_size"] <= measured["batch_size"]
        and current["max_groupmates"] <= measured["max_groupmates"]
        and bool(current["slot_limits"])
        and all(value <= measured["slot_limits"].get(key, -1)
                for key, value in current["slot_limits"].items())
    )


def _poca_workspace_reserve(previous, current, total_bytes):
    reserve = max(
        POCA_GPU_CACHE_MIN_RESERVE_BYTES,
        int(total_bytes * POCA_GPU_CACHE_RESERVE_FRACTION),
    )
    if previous is None or current is None:
        return reserve, False
    peak = int(previous["peak_extra_bytes"])
    # A previously observed workspace is not a universal bound. Only use
    # it to admit a group cache when the new batch has no larger structural
    # envelope; retain at least 50% measured workspace margin and 2 GiB.
    comparable = _poca_workspace_covers(previous, current)
    reserve = max(reserve, int(1.5 * peak) + POCA_GPU_CACHE_MIN_RESERVE_BYTES)
    return reserve, comparable and peak > 0


def _promote_poca_update_tensor_cache(cache, *, batch_size=0,
                                      previous_workspace=None,
                                      allow_group_promotion=False,
                                      optimizer=None, retain_cpu_source=False):
    """Keep exact tensors resident when measured workspace leaves physical VRAM."""

    from mlagents.torch_utils import default_device, torch

    if cache is None:
        return cache, {
            "storage": "off",
            "bytes": 0,
            "copy_seconds": 0.0,
            "group_storage": "off",
            "group_bytes": 0,
            "group_copy_seconds": 0.0,
            "empty_cache_seconds": 0.0,
            "group_empty_cache_seconds": 0.0,
            "free_before": 0,
            "reserve": 0,
        }

    # These spans already reside on the critic's GPU. Do not count them
    # as bytes requiring admission or retain them after a CPU fallback.
    critic_spans = cache.pop("_critic_value_spans",None)
    preload = cache.pop("_preloaded_static_inputs",None)
    cache.pop("_bees_critic_consumer_stream",None)
    cache.pop("_bees_prefix_offsets",None)
    preloaded,preloaded_fixed,preloaded_fixed_bytes,fixed_storage = (
        preload if preload is not None else (None,{},0,None))
    # Drop the tuple reference too, so rejected previews can free storage.
    del preload
    cache_bytes = _poca_tensor_cache_nbytes(cache)
    static_columns = _poca_fixed_columns(cache,static=True)
    cache_bytes += max(0,_poca_fixed_transfer_bytes(static_columns)
                       -_poca_tensor_cache_nbytes(static_columns))
    device = default_device()
    group_cache = cache.get("groupmate_obs")
    group_cache_bytes = _poca_group_obs_cache_nbytes(group_cache)
    result = {
        "storage": "cpu",
        "bytes": int(cache_bytes),
        "copy_seconds": 0.0,
        "group_storage": (
            "cpu" if isinstance(group_cache, _PocaPackedGroupObs) else "off"
        ),
        "group_bytes": int(group_cache_bytes),
        "group_copy_seconds": 0.0,
        "empty_cache_seconds": 0.0,
        "group_empty_cache_seconds": 0.0,
        "free_before": 0,
        "reserve": 0,
    }
    if getattr(device, "type", str(device)) != "cuda" or not torch.cuda.is_available():
        return cache, result

    # PyTorch 2.1.1 mem_get_info() requires an integer or an explicitly
    # indexed CUDA device; ML-Agents default_device() returns torch.device("cuda")
    # with no index. Resolve the current device once and use it consistently.
    device_index = device.index
    if device_index is None:
        device_index = torch.cuda.current_device()
    device_index = int(device_index)
    device = torch.device("cuda", device_index)

    free_bytes, total_bytes = torch.cuda.mem_get_info(device_index)
    allocated_bytes = int(torch.cuda.memory_allocated(device_index))
    reserved_bytes = int(torch.cuda.memory_reserved(device_index))
    allocator_reusable_bytes = max(0, reserved_bytes - allocated_bytes)
    reserve_bytes, comparable = _poca_workspace_reserve(
        previous_workspace, _poca_workspace_shape(cache, batch_size), total_bytes
    )
    from bees_poca_compact_observations import CompactObservationPool
    shared_pool = (
        isinstance(group_cache, _PocaPackedGroupObs)
        and group_cache.focal_ids is not None
        and isinstance(cache["current_obs"][0], CompactObservationPool)
        and all(p is None or p.values is cache["current_obs"][0]
                for field in group_cache.fields for p in field)
    )
    group_candidate = (
        not shared_pool and allow_group_promotion and sys.platform.startswith("linux")
        and comparable and isinstance(group_cache, _PocaPackedGroupObs)
        and group_cache_bytes > 0
    )
    # A completed preload is still speculative until this exact buffer
    # is admitted. Never let it reduce the active optimizer's reserve.
    preloaded_bytes = 0
    if (preloaded is not None and shared_pool and preloaded.device==device
            and preloaded.shape==cache["current_obs"][0].shape):
        preloaded_bytes = preloaded.device_bytes+preloaded_fixed_bytes
    else:
        preloaded = None
        preloaded_fixed = {}
        fixed_storage = None
    # If there is no admitted lookahead, refill the completed backing
    # directly. A resident lookahead already owns the other primary slot.
    storage, credit = None, 0
    if preloaded is None and shared_pool and cache["current_obs"][0].device!=device:
        storage, credit = _poca_take_observation_storage(
            optimizer,cache["current_obs"][0],device)
    fixed_credit = 0
    if shared_pool:
        candidates = _poca_fixed_columns(cache,static=True) if preloaded is None else {}
        admitted = cache.get("_admitted_scalar_pack")
        if admitted is not None and not critic_spans:
            candidates["_scalar_pack"] = admitted[0]
        claimed,fixed_credit = _poca_take_fixed_storage(optimizer,candidates,device)
        if fixed_storage is None:
            fixed_storage = claimed
        elif claimed:
            fixed_storage.update(claimed)
    if not shared_pool:
        _poca_discard_idle_storage(optimizer,device_index)
    needed_bytes = max(0,cache_bytes-preloaded_bytes-credit-fixed_credit)
    requested = needed_bytes + (group_cache_bytes if group_candidate else 0)
    # Claiming compatible buffers or dropping incompatible ones changes
    # allocator availability. Sample after that decision, not before it.
    allocated_bytes = int(torch.cuda.memory_allocated(device_index))
    reserved_bytes = int(torch.cuda.memory_reserved(device_index))
    allocator_reusable_bytes = max(0,reserved_bytes-allocated_bytes)
    # Eager Linux allocations can reuse this process's cached blocks,
    # just as the primary lookahead does. Do not repeatedly release the
    # whole allocator solely because its warm workspace is not counted as
    # driver-free memory. Keep the existing physical-VRAM rule for graph
    # private pools and WDDM; those reserved bytes may not be reusable.
    reuse_allocator = (sys.platform.startswith("linux")
                       and not _POCA_OPTIMIZATIONS.cuda_graphs)
    if requested+reserve_bytes>free_bytes+(allocator_reusable_bytes if reuse_allocator else 0):
        # A spare for the following lookahead must never force this update
        # off its fast path. Its unclaimed storage can be evicted safely.
        if _poca_discard_idle_storage(optimizer,device_index):
            allocated_bytes = int(torch.cuda.memory_allocated(device_index))
            reserved_bytes = int(torch.cuda.memory_reserved(device_index))
            allocator_reusable_bytes = max(0,reserved_bytes-allocated_bytes)
    if (not reuse_allocator
            and not isinstance(group_cache, _PocaRaggedGroupObs)
            and requested + reserve_bytes > free_bytes
            and allocator_reusable_bytes > 0
            and (requested + reserve_bytes <= free_bytes + allocator_reusable_bytes)):
        cleanup_started = time.perf_counter()
        torch.cuda.empty_cache()
        result["empty_cache_seconds"] = time.perf_counter() - cleanup_started
        free_bytes, _ = torch.cuda.mem_get_info(device_index)
        allocated_bytes = int(torch.cuda.memory_allocated(device_index))
        reserved_bytes = int(torch.cuda.memory_reserved(device_index))
        allocator_reusable_bytes = max(0, reserved_bytes - allocated_bytes)
    result["driver_free_before"] = int(free_bytes)
    result["device_total_bytes"] = int(total_bytes)
    result["allocator_reusable_before"] = int(allocator_reusable_bytes)
    admission_free = free_bytes + (allocator_reusable_bytes if reuse_allocator else 0)
    result["free_before"] = int(admission_free)
    result["reserve"] = int(reserve_bytes)

    # A ragged group cache means this update is already large enough that the
    # critic will materialize substantial temporary group tensors per minibatch.
    # Keep the fixed cache on CPU too so model/backprop working memory retains
    # the full physical-VRAM reserve instead of competing with ~550 MiB of
    # long-lived update tensors.
    if isinstance(group_cache, _PocaRaggedGroupObs):
        result["fixed_cache_reason"] = "ragged-group-reserve"
        return cache, result

    cpu_fixed = _poca_fixed_source(cache) if retain_cpu_source else None
    if needed_bytes > max(0, int(admission_free) - int(reserve_bytes)):
        storage = fixed_storage = preloaded = None
        preloaded_fixed = {}
        if reuse_allocator:
            admission_free = free_bytes+max(0,torch.cuda.memory_reserved(device_index)
                                             -torch.cuda.memory_allocated(device_index))
        # A wide compact pool need not force the small action, return and
        # mask tensors back through PCIe every epoch. Preserve the immutable
        # CPU observation pool and its group aliases; promote only fixed
        # fields when the measured workspace leaves room.
        if isinstance(cache["current_obs"][0], CompactObservationPool):
            fixed = _poca_fixed_columns(cache)
            fixed_bytes = _poca_fixed_transfer_bytes(fixed)
            if "_admitted_scalar_pack" in cache:
                fixed["_admitted_scalar_pack"] = cache["_admitted_scalar_pack"]
            if 0 < fixed_bytes <= max(0, int(admission_free) - int(reserve_bytes)):
                started = time.perf_counter()
                try:
                    resident = _poca_promote_cache(fixed, device,critic_spans=critic_spans)
                except torch.cuda.OutOfMemoryError:
                    torch.cuda.empty_cache()
                else:
                    cache.pop("_admitted_scalar_pack",None)
                    cache.update(resident)
                    if cpu_fixed is not None:
                        cache["_cpu_fixed_source"] = cpu_fixed
                    cache["storage"] = "cuda"
                    result.update(storage="cuda", bytes=fixed_bytes,
                                  copy_seconds=time.perf_counter()-started,
                                  fixed_cache_reason="fixed-only-headroom",
                                  group_promotion_reason="physical-vram-headroom")
        return cache, result

    started = time.perf_counter()
    source = cache
    if preloaded is not None:
        # The preload stream has completed. Record consumption on the
        # update stream so allocator reuse cannot race its final kernels.
        consumer = torch.cuda.current_stream(device)
        for tensor in (preloaded.values,preloaded._device_offsets,preloaded._device_positions,
                       getattr(preloaded,"_resident_feature_lookup",None)):
            if tensor is not None:
                tensor.record_stream(consumer)
        def record_resident(value):
            if value.device.type=="cuda":
                value.record_stream(consumer)
            return value
        source = dict(cache)
        source.update(_poca_transform_selected_minibatch(preloaded_fixed,record_resident))
        source["current_obs"] = [preloaded]
    try:
        if preloaded is None and storage is not None and shared_pool:
            source = dict(cache)
            source["current_obs"] = [cache["current_obs"][0].to(device,storage=storage)]
        promoted = _poca_promote_cache(source,device,critic_spans=critic_spans,
                                        fixed_storage=fixed_storage)
    except RuntimeError as exc:
        if "out of memory" not in str(exc).lower():
            raise
        source = cache
        preloaded = None
        preloaded_fixed = {}
        storage = fixed_storage = None
        torch.cuda.empty_cache()
        print(
            "[Bees PPO timing] GPU tensor cache promotion skipped after CUDA OOM; "
            "falling back to CPU minibatch transfers.",
            flush=True,
        )
        return cache, result

    promoted["storage"] = "cuda"
    result["storage"] = "cuda"
    result["copy_seconds"] = time.perf_counter() - started
    result["preloaded_observation_bytes"] = (preloaded.device_bytes if preloaded is not None else 0)
    result["preloaded_fixed_bytes"] = (preloaded_fixed_bytes if preloaded is not None else 0)

    # The original GTX 1660/WDDM behavior remains the fallback. On a
    # Linux GPU with measured workspace headroom, keep the deduplicated
    # group pool on the device across all epochs instead of gathering and
    # transferring the same wide observations for every minibatch.
    if shared_pool:
        # The pool was already promoted with the focal cache. Keep both
        # references attached to the same physical allocation.
        pool = promoted["current_obs"][0]
        fields = tuple(tuple(None if p is None else _PocaPackedGroupPosition(
            p.lookup, pool, p.presence) for p in field) for field in group_cache.fields)
        promoted["groupmate_obs"] = _PocaPackedGroupObs(
            fields, group_cache.nbytes, input_rows=group_cache.input_rows,
            unique_rows=group_cache.unique_rows, focal_ids=group_cache.focal_ids)
        result["group_storage"] = "cuda"
        result["group_promotion_reason"] = "shared-compact-pool"
    elif group_candidate:
        group_free, _ = torch.cuda.mem_get_info(device_index)
        result["group_driver_free_before"] = int(group_free)
        group_reusable = (max(0,torch.cuda.memory_reserved(device_index)
                              -torch.cuda.memory_allocated(device_index))
                          if reuse_allocator else 0)
        result["group_allocator_reusable_before"] = int(group_reusable)
        if group_cache_bytes + reserve_bytes <= group_free + group_reusable:
            group_started = time.perf_counter()
            try:
                promoted["groupmate_obs"] = _move_poca_packed_group_obs(group_cache, device)
            except RuntimeError as exc:
                if "out of memory" not in str(exc).lower():
                    raise
                result["group_promotion_reason"] = "allocation-refused"
            else:
                result["group_storage"] = "cuda"
                result["group_copy_seconds"] = time.perf_counter() - group_started
                result["group_promotion_reason"] = "measured-workspace-headroom"
        else:
            result["group_promotion_reason"] = "physical-vram-headroom"
    if (result["group_storage"] != "cuda" or retain_cpu_source) and all(
        key in cache
        for key in ("current_obs", "groupmate_obs", "groupmate_counts")
    ):
        promoted["_cpu_group_source"] = {
            "current_obs": cache["current_obs"],
            "groupmate_obs": cache["groupmate_obs"],
            "groupmate_counts": cache["groupmate_counts"],
            "_dual_focal_presence": cache.get("_dual_focal_presence"),
            "faction_values": cache["faction_values"],
            "factorized_group_obs": bool(
                cache.get("factorized_group_obs", False)
            ),
        }
    if cpu_fixed is not None:
        promoted["_cpu_fixed_source"] = cpu_fixed
    result["reused_bytes"] = credit+fixed_credit
    result.setdefault("group_promotion_reason", "cpu-resident")
    # The outer CPU preparation phase still references this dictionary.
    # Replace its contents so unneeded fixed CPU tensors are not retained
    # until the end of all epochs.
    cache.clear()
    cache.update(promoted)
    return cache, result


def _poca_pack_resident_scalar_fields(cache):
    """Keep homogeneous PPO targets contiguous in a single gather source."""
    from mlagents.torch_utils import torch

    if cache is None or cache.get("storage") != "cuda" or "_resident_scalar_pack" in cache:
        return
    fields = [(cache, key) for key in ("advantages", "movement_activity", "sample_weights")]
    fields += [(cache[key], name) for key in ("returns", "old_values", "old_baselines")
               for name in cache[key]]
    fields = [(owner, name, owner[name]) for owner, name in fields
              if owner.get(name) is not None and owner[name].device.type == "cuda"
              and owner[name].dtype == torch.float32
              and owner[name].ndim == 1 and len(owner[name]) == cache["size"]]
    if len(fields) < 2 or len({value.device for _, _, value in fields}) != 1:
        return
    # All these fields are read-only for the frozen update. Preserve their
    # original contiguous 1-D shape, including on the stock cache readers.
    # One row-index selection now gathers every scalar reward head and
    # advantage/movement field across every epoch.
    try:
        packed = torch.stack([value for _, _, value in fields])
    except torch.cuda.OutOfMemoryError:
        return
    rows = {}
    for index, (owner, name, _) in enumerate(fields):
        value = packed[index]
        owner[name] = value
        rows[id(value)] = index
    cache["_resident_scalar_pack"] = (packed, rows)


def _poca_resident_observation_shard(cache,indices,device,budget,*,optimizer=None):
    """Retain immutable focal rows and the exact unique group pool on one GPU.

    Membership is fixed for the frozen PPO buffer, not for a policy lifetime.
    A shard's lookup is local to that device; normal CPU/primary gathering
    remains authoritative for a nonresident row or a rejected allocation.
    """
    import numpy as np
    from mlagents.torch_utils import torch

    source = cache.get("_cpu_group_source", cache)
    group = source.get("groupmate_obs")
    if not isinstance(group, _PocaPackedGroupObs):
        return None
    indices = np.asarray(indices, dtype=np.int64)
    if not len(indices):
        return None

    # Multiple group positions can reference the same deduplicated pool.
    # Select each unique observation only once for this device.
    pools = {}
    fields = []
    for field in group.fields:
        positions = []
        for position in field:
            if position is None:
                positions.append(None)
                continue
            lookup = position.lookup[indices]
            valid = lookup >= 0
            if not valid.any():
                positions.append(None)
                continue
            key = id(position.values)
            pool = pools.setdefault(key, {"values": position.values, "ids": [], "presence": position.presence})
            pool["ids"].append(lookup[valid])
            positions.append((key, lookup))
        fields.append(positions)

    focal = source["current_obs"]
    from bees_poca_compact_observations import CompactObservationPool, BLOCK
    # Keep one compact backing on this device too. Focal rows remain the
    # prefix, while groupmate references point either into that prefix or
    # into the appended unique rows.
    if (len(focal) == 1 and isinstance(focal[0], CompactObservationPool)
            and group.focal_ids is not None and len(pools) <= 1
            and all(p["values"] is focal[0] for p in pools.values())):
        backing = focal[0]
        group_ids = np.unique(np.concatenate([
            ids for p in pools.values() for ids in p["ids"]
        ])) if pools else np.empty(0, dtype=np.int64)
        extra = group_ids[~np.isin(group_ids, indices)]
        ordered = np.concatenate((indices, extra))
        counts = backing.offsets[ordered+1] - backing.offsets[ordered]
        blocks = int(counts.sum())
        nbytes = (blocks+1)*BLOCK*4+blocks*2+(len(ordered)+1)*8
        storage,credit = _poca_take_observation_storage(
            optimizer,backing,device,rows=len(ordered),blocks=blocks,
            required=nbytes,room=budget)
        if storage is None and nbytes>budget:
            return None
        # Sorted inverse lookup avoids a dense Python dict per observation.
        sort = np.argsort(ordered)
        sorted_ids = ordered[sort]
        try:
            local_pool = backing.subset(ordered,device,keep_metadata=True,storage=storage)
        except torch.cuda.OutOfMemoryError:
            return None
        presence = next(iter(pools.values()))["presence"] if pools else None
        local_presence = None if presence is None else {
            name: mask[ordered] for name, mask in presence.items()
        }
        resident_fields = []
        for field in fields:
            positions = []
            for position in field:
                if position is None:
                    positions.append(None)
                    continue
                _, ids = position
                valid = ids >= 0
                mapped = np.full(len(indices), -1, dtype=np.int32)
                mapped[valid] = sort[np.searchsorted(sorted_ids, ids[valid])]
                positions.append(_PocaPackedGroupPosition(mapped, local_pool, local_presence))
            resident_fields.append(tuple(positions))
        lookup = np.full(len(cache["groupmate_counts"]), -1, dtype=np.int32)
        lookup[indices] = np.arange(len(indices), dtype=np.int32)
        focal_presence = source.get("_dual_focal_presence")
        return {
            "lookup": lookup, "bytes": nbytes, "rows": len(indices),
            "source": {
                "current_obs": [local_pool],
                "groupmate_obs": _PocaPackedGroupObs(
                    resident_fields, 0, focal_ids=np.arange(len(indices), dtype=np.int32)),
                "groupmate_counts": cache["groupmate_counts"][indices],
                "_dual_focal_presence": None if focal_presence is None else {
                    name: mask[indices] for name, mask in focal_presence.items()
                },
                "faction_values": cache["faction_values"][indices],
            },
        }

    def selected_bytes(tensor, ids):
        if isinstance(tensor, CompactObservationPool):
            counts = tensor.offsets[ids+1] - tensor.offsets[ids]
            return int(counts.sum()) * BLOCK * 4
        return len(ids) * tensor[0].numel() * tensor.element_size()
    nbytes = sum(selected_bytes(t, indices) for t in focal)
    for pool in pools.values():
        ids = np.unique(np.concatenate(pool.pop("ids"))).astype(np.int64, copy=False)
        pool["ids"] = ids
        t = pool["values"]
        nbytes += selected_bytes(t, ids)
    if nbytes > budget:
        return None

    def copy_rows(tensor, rows):
        if isinstance(tensor, CompactObservationPool):
            return tensor.subset(rows, device, keep_metadata=True)
        # Do not allocate a second full-width temporary on the source GPU.
        result = torch.empty((len(rows), *tensor.shape[1:]), dtype=tensor.dtype, device=device)
        for start in range(0, len(rows), 1024):
            selected = tensor.index_select(0, torch.as_tensor(
                rows[start:start+1024], dtype=torch.long, device=tensor.device))
            result[start:start+len(selected)].copy_(selected)
        return result

    with torch.no_grad(), torch.cuda.device(device):
        try:
            resident_focal = [copy_rows(t, indices) for t in focal]
            for pool in pools.values():
                pool["resident"] = copy_rows(pool["values"], pool["ids"])
            resident_fields = []
            for field in fields:
                positions = []
                for position in field:
                    if position is None:
                        positions.append(None)
                        continue
                    key, lookup = position
                    pool = pools[key]
                    local = np.full(len(indices), -1, dtype=np.int32)
                    valid = lookup >= 0
                    local[valid] = np.searchsorted(pool["ids"], lookup[valid])

                    if "resident_presence" not in pool and pool["presence"] is not None:
                        # Compute each shared pool's compact masks once.
                        pool["resident_presence"] = {name: mask[pool["ids"]]
                                                     for name,mask in pool["presence"].items()}
                    positions.append(_PocaPackedGroupPosition(local, pool["resident"], pool.get("resident_presence")))
                resident_fields.append(tuple(positions))
        except torch.cuda.OutOfMemoryError:
            return None
    lookup = np.full(len(cache["groupmate_counts"]), -1, dtype=np.int32)
    lookup[indices] = np.arange(len(indices), dtype=np.int32)
    return {
        "lookup": lookup,
        "source": {"current_obs": resident_focal,
                   "groupmate_obs": _PocaPackedGroupObs(resident_fields, nbytes),
                   "groupmate_counts": cache["groupmate_counts"][indices],
                   "_dual_focal_presence": ({name: mask[indices] for name,mask in source["_dual_focal_presence"].items()}
                                            if source.get("_dual_focal_presence") is not None else None),
                   "faction_values": cache["faction_values"][indices]},
        "bytes": nbytes,
        "rows": len(indices),
    }


def _poca_try_resident_observation_shards(optimizer, cache, share, input_bytes):
    """Admit update-lifetime row residency only inside measured VRAM headroom."""
    import numpy as np
    from mlagents.torch_utils import torch

    if cache.get("_dual_residency_attempted"):
        return
    cache["_dual_residency_attempted"] = True
    counts = cache["groupmate_counts"]
    if len(counts) < 2:
        return
    workspace = getattr(optimizer, "_bees_single_device_workspace", None)
    budget = getattr(optimizer, "_bees_secondary_budget", 0)
    if not workspace or budget <= 0:
        return
    reserve = int(1.5 * workspace["peak_extra_bytes"]) + input_bytes
    reserve += 3 * getattr(optimizer, "_bees_secondary_model_bytes", 0)
    # Prefer a complete replica of the compact immutable pool when it fits.
    # The old disjoint half-pools shrank otherwise balanced shuffled batches,
    # changed graph layouts and wasted lookahead plans. Full replication
    # permits any minibatch membership without a per-row gather/repack.
    from bees_poca_compact_observations import CompactObservationPool
    secondary = torch.device("cuda", 1)
    def available_room():
        allocated = torch.cuda.memory_allocated(1)
        return min(budget-allocated,
                   torch.cuda.mem_get_info(1)[0]+torch.cuda.memory_reserved(1)-allocated
                   -getattr(optimizer,"_bees_secondary_inference_reserve",0))-reserve
    # Static and finalized loss columns are immutable for this update.
    # Upload them directly from their authoritative CPU copies once,
    # rather than copying every secondary minibatch back from GPU 0.
    fixed_source = cache.get("_cpu_fixed_source")
    if fixed_source is None:
        fixed_source = _poca_fixed_source(cache)
    fixed = _poca_fixed_columns(fixed_source)
    if fixed and all(t.device.type=="cpu" for _,t in _poca_fixed_tensor_leaves(fixed)):
        admitted = fixed_source.get("_admitted_scalar_pack")
        candidates = fixed
        if admitted is not None:
            # Claim the same backing keys the ordinary primary promotion
            # uses. Do not retain individual scalar buffers alongside a
            # new scalar pack or credit allocations that will not be used.
            candidates = _poca_fixed_columns(fixed,static=True)
            candidates["_scalar_pack"] = admitted[0]
        fixed_storage,fixed_credit = _poca_take_fixed_storage(optimizer,candidates,secondary)
        room = available_room()
        fixed_bytes = _poca_fixed_transfer_bytes(fixed)
        if fixed_bytes-fixed_credit<=room:
            try:
                if admitted is not None:
                    resident_fixed = _poca_promote_cache(
                        {**fixed,"_admitted_scalar_pack":admitted},secondary,
                        fixed_storage=fixed_storage)
                else:
                    resident_fixed = _poca_move_cache_tensors(fixed,secondary,storage=fixed_storage)
            except torch.cuda.OutOfMemoryError:
                pass
            else:
                cache["_dual_fixed_cache"] = {
                    **{key:value for key,value in fixed_source.items()
                       if key not in fixed and key not in ("_resident_scalar_pack","_admitted_scalar_pack")},
                    **resident_fixed,"_bees_fixed_storage":fixed_storage}
        fixed_storage = None
    room = available_room()
    source = cache.get("_cpu_group_source",cache)
    group = source.get("groupmate_obs")
    focal = source["current_obs"]
    if (len(focal)==1 and isinstance(focal[0], CompactObservationPool)
            and isinstance(group, _PocaPackedGroupObs) and group.focal_ids is not None
            and all(p is None or p.values is focal[0] for f in group.fields for p in f)):
        required = focal[0].device_bytes
        storage,credit = _poca_take_observation_storage(
            optimizer,focal[0],secondary,required=required,room=room)
        pool = None
        if storage is not None or required<=room:
            try:
                pool = focal[0].to(secondary,storage=storage)
            except torch.cuda.OutOfMemoryError:
                pass
        storage = None
        if pool is not None:
            fields = tuple(tuple(None if p is None else _PocaPackedGroupPosition(
                p.lookup, pool, p.presence) for p in field) for field in group.fields)
            shard = {"lookup": np.arange(len(counts), dtype=np.int32),
                     "rows": len(counts), "bytes": pool.device_bytes,
                     "source": {"current_obs": [pool],
                                "groupmate_obs": _PocaPackedGroupObs(
                                    fields, group.nbytes, input_rows=group.input_rows,
                                    unique_rows=group.unique_rows, focal_ids=group.focal_ids),
                                "groupmate_counts": counts,
                                "_dual_focal_presence": source.get("_dual_focal_presence"),
                                "faction_values": source["faction_values"]}}
            cache["_dual_observation_shards"] = {1: shard}
            _POCA_UPDATE_CACHE_STATE.secondary_resident_rows = shard["rows"]
            _POCA_UPDATE_CACHE_STATE.secondary_resident_bytes = shard["bytes"]
            return
    # If the full compact pool cannot fit, retain the bounded partial-shard
    # fallback with the original deterministic placement.
    order = np.random.default_rng(0).permutation(len(counts))
    estimated = cache.get("row_work")
    work = np.cumsum(1 + counts[order] if estimated is None else estimated[order],
                     dtype=np.float64)
    cut = max(1, min(len(order)-1, int(np.searchsorted(work, work[-1]*share/100))+1))
    shard = _poca_resident_observation_shard(
        cache,order[:cut],secondary,available_room(),optimizer=optimizer)
    if shard is None:
        return
    shards = cache["_dual_observation_shards"] = {1: shard}
    _POCA_UPDATE_CACHE_STATE.secondary_resident_rows = shard["rows"]
    _POCA_UPDATE_CACHE_STATE.secondary_resident_bytes = shard["bytes"]

    # When the primary's full observation pool is already resident it is the
    # cheapest fallback as well as the local shard source. Otherwise admit a
    # local complement only if even a full single-device fallback still fits.
    primary = torch.device("cuda", 0)
    group = cache.get("groupmate_obs")
    if (all(t.device == primary for t in cache["current_obs"]) and
            isinstance(group, _PocaPackedGroupObs) and
            all(p is None or p.values.device == primary for f in group.fields for p in f)):
        return
    free, total = torch.cuda.mem_get_info(0)
    primary_reserve, _ = _poca_workspace_reserve(workspace, workspace, total)
    primary_room = free + torch.cuda.memory_reserved(0) - torch.cuda.memory_allocated(0) - primary_reserve
    local = _poca_resident_observation_shard(
        cache,order[cut:],primary,primary_room,optimizer=optimizer)
    if local is not None:
        shards[0] = local


def _poca_resident_minibatch_order(cache, indices, requested, *, alignment=1):
    """Keep the original shuffled minibatch members; reorder only within it."""
    import numpy as np
    shard = cache.get("_dual_observation_shards", {}).get(1)
    if shard is None or shard["rows"] == len(cache["groupmate_counts"]):
        return indices, requested
    resident = shard["lookup"][indices] >= 0
    rows = min(requested, int(resident.sum()), len(indices)-1)
    if rows <= 0:
        return indices, requested
    # Residency may reduce an already aligned request by a few rows.
    # Retain an aligned suffix when possible rather than creating a new
    # graph signature for every random resident count. No row is dropped.
    if alignment>1 and rows>=alignment:
        rows = rows//alignment*alignment
    # All rows sent to the secondary are resident. A smaller admitted shard
    # leaves the remainder on the primary's normal exact fallback path.
    return np.concatenate((indices[~resident], indices[resident])), rows


def _poca_resolve_forward_source(cache, indices, device):
    source = cache
    resident = cache.get("_dual_observation_shards", {}).get(device.index)
    if resident is not None:
        mapped = resident["lookup"][indices]
        if (mapped >= 0).all():
            source = resident["source"]
            indices = mapped
    if source is cache and device.type == "cuda" and device.index == 1:
        # Prefer immutable CPU rows when they remain resident. If the pool
        # has already been promoted, gather compact real rows before peer
        # transfer; never expand the other GPU's padded group batch.
        source = cache.get("_cpu_group_source", cache)
    return source, indices


def _poca_compact_input_bytes(pool, ids, rows, maximum):
    """Bound compact gather storage using the actual selected backing rows."""
    import numpy as np
    from bees_poca_compact_observations import BLOCK

    feature_elements = int(pool.feature_counts[ids].sum(dtype=np.int64))
    blocks = int((pool.offsets[ids+1] - pool.offsets[ids]).sum(dtype=np.int64))
    # Lookup, packed copies, gather indices, features and action/mask workspace.
    return (len(ids) * pool.blocks * 8
            + (blocks + 1) * BLOCK * 8
            + feature_elements * 48
            + rows * (1 + maximum) * 4096)


def _poca_forward_input_bytes(cache, indices, device, *, plan=None):
    """Conservative input allocation bound for the selected exact compact union."""
    source,local = _poca_resolve_forward_source(cache,indices,device)
    return _poca_resolved_input_bytes(source,local,plan=plan)


def _poca_resolved_input_bytes(source, local, *, plan=None):
    import numpy as np
    from bees_poca_compact_observations import CompactObservationPool

    counts = source["groupmate_counts"][local]
    maximum = int(counts.max()) if len(counts) else 0
    dense = len(local) * (1 + maximum) * (BEES_OBSERVATION_SIZE * 8 + 4096)
    if len(source["current_obs"]) != 1:
        return dense
    pool = source["current_obs"][0]
    if (not isinstance(pool, CompactObservationPool)
            or pool.feature_counts is None or source.get("_dual_focal_presence") is None):
        return dense
    if (plan is not None and plan["source_id"]==id(source)
            and np.array_equal(plan["local"],local)):
        union = plan.get("compact_union")
        group = source.get("groupmate_obs")
        if (union is not None and (not maximum or
                (isinstance(group,_PocaPackedGroupObs)
                 and group.focal_ids is not None
                 and np.array_equal(group.focal_ids[local],local)))):
            return _poca_compact_input_bytes(pool,union,len(local),maximum)
    ids = local
    if maximum:
        group = source.get("groupmate_obs")
        if not isinstance(group, _PocaPackedGroupObs) or len(group.fields) != 1:
            return dense
        extras = []
        for position in range(maximum):
            entry = group.fields[0][position]
            if entry is None or entry.values is not pool or entry.presence is None:
                return dense
            selected = entry.lookup[local[counts > position]]
            if (selected < 0).any():
                return dense
            extras.append(selected)
        union = np.unique(np.concatenate(extras))
        ids = np.concatenate((local, union[~np.isin(union, local)]))
    return _poca_compact_input_bytes(pool, ids, len(local), maximum)


_LEARNER_SDPA = os.environ.get("BEES_LEARNER_SDPA") == "1"


def _poca_residual_attention(module, inp, mask):
    """GPU equivalent of pinned ML-Agents ResidualSelfAttention.

    Keep the original parameters/checkpoint layout and embedding-size
    scaling (not head-size scaling). Native layer norm and a single QKV
    projection remove redundant reductions, GEMM launches and input reads.
    """
    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.attention import ResidualSelfAttention
    from mlagents.trainers.torch_entities.layers import LayerNorm
    import torch.nn.functional as F

    if (inp.device.type != "cuda" or inp.dtype != torch.float32
            or torch.onnx.is_in_onnx_export()
            or type(module) is not ResidualSelfAttention
            or type(module.embedding_norm) is not LayerNorm
            or type(module.residual_norm) is not LayerNorm
            or module.max_num_ent not in (None, inp.shape[1])
            or module.attention.embedding_size != inp.shape[-1]):
        return module(inp, [mask])
    layers = (module.fc_q, module.fc_k, module.fc_v)
    if any(type(layer) is not torch.nn.Linear or layer.bias is None for layer in layers):
        return module(inp, [mask])
    batch, width, embedding = inp.shape
    heads = module.attention.n_heads
    head_size = module.attention.head_size
    norm = F.layer_norm(inp, (embedding,), eps=1e-5)
    from bees_mlagents_structured_policy import learner_linear, learner_bmm, _SingletonAttentionValue
    if width == 1:
        output = learner_linear(norm,module.fc_v.weight,module.fc_v.bias)
        if torch.is_grad_enabled():
            # The singleton softmax is constant. Explicit zero gradients
            # retain Adam momentum and step counters for Q/K.
            output = _SingletonAttentionValue.apply(
                output,module.fc_q.weight,module.fc_q.bias,
                module.fc_k.weight,module.fc_k.bias)
    else:
        cache = getattr(_POCA_GROUP_BATCH_STATE, "encoded_cache", None)
        key = ("qkv-parameters", id(module))
        packed = None if cache is None else cache.get(key)
        if packed is None:
            packed = (torch.cat([layer.weight for layer in layers], dim=0),
                      torch.cat([layer.bias for layer in layers], dim=0))
            if cache is not None:
                cache[key] = packed
        qkv = learner_linear(norm, *packed).reshape(batch, width, 3, heads, head_size)
        q, k, v = qkv.permute(2, 0, 3, 1, 4).contiguous().unbind(0)
        # Retain the pinned vendor's numerical key transform. Its in-place
        # export workaround cannot operate on an unbound projection view.
        k = (k - 1.0) + 1.0
        if _LEARNER_SDPA:
            # Let PyTorch select a supported fused backend; FP32 inputs,
            # binary key masks and the original embedding-width scale are
            # retained. Excluded keys have zero probability (the reference
            # uses -1e6, effectively zero for ordinary finite scores).
            # Backend selection may fall back to the math implementation.
            output = F.scaled_dot_product_attention(
                q, k, v, attn_mask=(mask[:, None, None, :] == 0),
                dropout_p=0.0, is_causal=False, scale=1.0/math.sqrt(embedding),
            )
            from bees_hub_live_metrics import record_kernel_dispatch
            record_kernel_dispatch("sdpa_api", inp.device)
        else:
            # Explicit contiguous head layout avoids separate implicit copies
            # when matmul flattens the batch and head dimensions.
            q = q.reshape(batch * heads, width, head_size)
            k = k.reshape(batch * heads, width, head_size)
            v = v.reshape(batch * heads, width, head_size)
            scores = learner_bmm(q, k.transpose(1, 2)).reshape(batch, heads, width, width)
            blocked = mask[:, None, None, :]
            scores = (1.0 - blocked) * scores / math.sqrt(embedding) + blocked * module.attention.NEG_INF
            weights = torch.softmax(scores, dim=-1).reshape(batch * heads, width, width)
            output = learner_bmm(weights, v).reshape(batch, heads, width, head_size)
        output = output.transpose(1, 2).reshape(batch, width, embedding)
    output = F.layer_norm(
        learner_linear(output, module.fc_out.weight, module.fc_out.bias) + norm,
        (embedding,), eps=1e-5,
    )
    present = 1.0 - mask
    return (output * present.unsqueeze(-1)).sum(dim=1) / (
        present.sum(dim=1, keepdim=True) + module.EPSILON
    )


def _poca_dual_presence(tensor, limits):
    """Extract compact, exact occupied-slot metadata before device promotion."""
    import numpy as np
    from bees_mlagents_structured_policy import (
        ALLY_START, ALLY_COUNT, ALLY_SIZE, ENEMY_START, ENEMY_COUNT, ENEMY_SIZE,
        MINING_START, MINING_COUNT, MINING_SIZE, MAP_OBJECT_START, MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE, COLLISION_START, COLLISION_COUNT, COLLISION_SIZE,
        PARENT_START, PARENT_SIZE,
    )
    if tensor.device.type != "cpu" or tensor.ndim != 2 or tensor.shape[1] != BEES_OBSERVATION_SIZE:
        return None
    values = tensor.detach().numpy()
    families = {
        "parent": (PARENT_START, 1, PARENT_SIZE),
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (MAP_OBJECT_START, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE),
        "collisions": (COLLISION_START, COLLISION_COUNT, COLLISION_SIZE),
    }
    result = {}
    for name, (start, count, width) in families.items():
        count = max(1, min(count, int(limits.get(name, count))))
        mask = np.empty((len(values), count), dtype=np.bool_)
        for offset in range(0, len(values), 8192):
            rows = values[offset:offset+8192, start:start+count*width:width]
            mask[offset:offset+len(rows)] = (rows > 0) if name == "parent" else (np.isfinite(rows) & (rows > 0))
        result[name] = mask
    return result


def _poca_prepare_dual_presence(cache):
    """Bound metadata RAM independently of the much wider immutable observations."""
    if (cache is None or len(cache.get("current_obs", ())) != 1
            or cache.get("compact_observations_staged")):
        return
    _, available = _poca_cpu_resources()
    limit = 256 * 1024**2
    if available is not None:
        limit = min(limit, max(0, available - POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES))
    # Maximum number of entity slots in one observation, rounded upward.
    width = 256
    focal = cache["current_obs"][0]
    if len(focal)*width > limit:
        return
    limits = cache.get("slot_limits") or {}
    cache["_dual_focal_presence"] = _poca_dual_presence(focal, limits)
    limit -= len(focal)*width
    group = cache.get("groupmate_obs")
    if not isinstance(group, _PocaPackedGroupObs):
        return
    seen = {}
    for field in group.fields:
        for pos in field:
            if pos is None:
                continue
            identity = id(pos.values)
            if identity not in seen:
                needed = len(pos.values)*width
                seen[identity] = _poca_dual_presence(pos.values, limits) if needed <= limit else None
                if seen[identity] is not None:
                    limit -= needed
            pos.presence = seen[identity]


def _poca_estimate_row_work(cache):
    """Relative encoding/attention work for placement, not a FLOP benchmark."""
    import numpy as np
    if cache is None or "row_work" in cache:
        return
    counts = cache["groupmate_counts"].astype(np.float64, copy=False)
    presence = cache.get("_dual_focal_presence")
    if presence is None:
        return

    def encode_work(masks):
        # One fixed-feature/trunk contribution; entity encoders are larger
        # than set encoders. The coefficients are coarse initial estimates.
        value = np.ones(len(next(iter(masks.values()))), dtype=np.float64)
        for name, mask in masks.items():
            value += mask.sum(axis=1) * (0.25 if name in ("parent", "allies", "enemies") else 0.125)
        return value

    focal = encode_work(presence)
    # Actor and centralized critic have separate learned encoders.
    work = 2.0 * focal
    group = cache.get("groupmate_obs")
    if isinstance(group, _PocaPackedGroupObs) and len(group.fields) == 1:
        costs = {}
        for pos in group.fields[0]:
            if pos is None:
                continue
            valid = pos.lookup >= 0
            if pos.presence is None:
                work[valid] += float(focal.mean())
                continue
            key = id(pos.values)
            if key not in costs:
                costs[key] = encode_work(pos.presence)
            work[valid] += costs[key][pos.lookup[valid]]
    else:
        work += counts * float(focal.mean())
    # Centralized attention has a quadratic group-width component.
    work += (counts + 1.0) ** 2 / 32.0
    cache["row_work"] = work


def _poca_compact_frozen_observations(cache):
    """Replace wide focal/group copies by one exact shared compact pool."""
    import numpy as np
    from bees_poca_compact_observations import CompactObservationPool, WeaponSetIndex

    if cache is None or cache.get("factorized_group_obs") or len(cache.get("current_obs", ())) != 1:
        return
    focal = cache["current_obs"][0]
    if isinstance(focal,CompactObservationPool):
        return
    if focal.device.type != "cpu" or focal.shape[1] != BEES_OBSERVATION_SIZE:
        return
    _, available = _poca_cpu_resources()
    if available is None:
        return
    budget = max(0, available - POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES)
    group = cache.get("groupmate_obs")
    positions = ([p for field in group.fields for p in field if p is not None]
                 if isinstance(group, _PocaPackedGroupObs) else [])
    shared = bool(positions and group.focal_ids is not None
                  and all(p.values is positions[0].values for p in positions))
    sources = [(focal, None)]
    if shared:
        original = positions[0].values
        remap = np.full(len(original), -1, dtype=np.int64)
        for row, identity in enumerate(group.focal_ids):
            if identity >= 0 and remap[identity] < 0:
                remap[identity] = row
        extras = np.flatnonzero(remap < 0)
        remap[extras] = len(focal) + np.arange(len(extras), dtype=np.int64)
        sources.append((original, extras))
    try:
        pool = CompactObservationPool.build(sources, max_bytes=budget)
    except MemoryError:
        return
    if pool is None:
        return
    presence = cache.get("_dual_focal_presence")
    if shared:
        focal_presence = presence
        group_presence = positions[0].presence
        presence = (None if focal_presence is None or group_presence is None else
                    {name: np.concatenate((mask, group_presence[name][extras]), axis=0)
                     for name, mask in focal_presence.items()})
        fields = []
        metadata_bytes = 0
        for field in group.fields:
            mapped = []
            for pos in field:
                if pos is None:
                    mapped.append(None)
                    continue
                lookup = pos.lookup.copy()
                valid = lookup >= 0
                lookup[valid] = remap[lookup[valid]]
                metadata_bytes += lookup.nbytes
                mapped.append(_PocaPackedGroupPosition(lookup, pool, presence))
            fields.append(tuple(mapped))
        focal_ids = np.arange(len(focal), dtype=np.int32)
        cache["groupmate_obs"] = _PocaPackedGroupObs(
            fields, metadata_bytes + focal_ids.nbytes,
            input_rows=group.input_rows, unique_rows=len(pool),
            focal_ids=focal_ids)
    pool.prepare_feature_counts(presence)
    # Global exact weapon identities survive promotion and resident subset
    # creation. Do not repeat the full-width bitwise sort every minibatch.
    _, available = _poca_cpu_resources()
    if available is not None:
        metadata_budget = min(256 * 1024**2, max(0, available - POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES))
        try:
            pool.weapon_index = WeaponSetIndex.build(sources, presence, max_bytes=metadata_budget)
        except MemoryError:
            pass
    dense_bytes = focal.numel() * focal.element_size()
    if shared:
        dense_bytes += original.numel() * original.element_size()
    weapon_bytes = (0 if pool.weapon_index is None else
                    sum(ids.nbytes for ids in pool.weapon_index.ids.values())
                    + pool.weapon_index.active.nbytes)
    cache["compact_observation_dense_bytes"] = int(dense_bytes)
    cache["compact_observation_packed_bytes"] = int(
        pool.nbytes + weapon_bytes + (0 if pool.feature_counts is None else pool.feature_counts.nbytes)
    )
    cache["compact_observation_unique_rows"] = len(pool)
    cache["current_obs"] = [pool]


def _poca_packed_slot_entry(active, batch_size, slot_count):
    """Record singleton occupancy from sorted CPU indices, without a GPU sync."""
    import numpy as np
    from mlagents.torch_utils import torch

    active = np.asarray(active, dtype=np.int64)
    fused = active.size > 0 and os.environ.get("BEES_PACKED_ATTENTION_TRITON") == "1"
    single = slot_count == 1 or active.size < 2
    if fused or not single:
        rows = active // slot_count
        if not single:
            single = not np.any(rows[1:] == rows[:-1])
    entry = {
        "batch_size": int(batch_size),
        "slot_count": int(slot_count),
        "active": torch.from_numpy(active),
        "single_occupied": bool(single),
    }
    # CSR offsets are produced on the CPU alongside the occupied-slot indices.
    # The fused kernel also avoids the singleton score/reduction launches.
    if fused:
        counts = np.bincount(rows, minlength=batch_size)
        offsets = np.empty(batch_size + 1, dtype=np.int32)
        offsets[0] = 0
        np.cumsum(counts, dtype=np.int32, out=offsets[1:])
        entry["attention_segments"] = (
            torch.from_numpy(offsets), int(counts.max())
        )
    return entry


def _poca_plan_from_presence(presence, indices, factions=None):
    """Construct packed indices without reading wide device observations back to CPU."""
    import numpy as np
    if presence is None:
        return None
    indices = np.asarray(indices, dtype=np.int64)
    scopes = {"full": indices}
    return {
        scope: {
            name: _poca_packed_slot_entry(
                np.flatnonzero(mask[rows].reshape(-1)), len(rows), mask.shape[1]
            )
            for name,mask in presence.items()
        }
        for scope,rows in scopes.items()
    }


def _poca_dual_plan_source(cache, indices, device, *, group_action_arrays=None):
    """Snapshot only immutable CPU metadata, never a device tensor or model."""
    source, local = _poca_resolve_forward_source(cache, indices, device)
    group = source.get("groupmate_obs")
    field = None
    if isinstance(group, _PocaPackedGroupObs) and len(group.fields)==1 and len(source["current_obs"])==1:
        field = tuple(None if pos is None else
                      (id(pos.values), pos.lookup, pos.presence) for pos in group.fields[0])
    # CPU tensors are immutable for this frozen update. Device tensors
    # must never be retained by a lookahead that can outlive GPU admission.
    focal_cpu = tuple(t if t.device.type == "cpu" else None for t in source["current_obs"])
    group_cpu = (tuple(None if pos is None or pos.values.device.type != "cpu" else pos.values
                       for pos in group.fields[0]) if field is not None else ())
    return (id(source), local.copy(), source["groupmate_counts"],
            source.get("_dual_focal_presence"), source.get("faction_values"), field,
            focal_cpu, group_cpu,
            group.focal_ids if isinstance(group, _PocaPackedGroupObs) else None,
            getattr(source["current_obs"][0], "weapon_index", None),
            bool(isinstance(group, _PocaPackedGroupObs)
                 and all(p is None or p.values is source["current_obs"][0]
                         for field in group.fields for p in field)),
            (cache.get("compact_group_actions") or {}).get("lookup_cpu"),
            indices,group_action_arrays)


def _poca_minibatch_team_groups(cache):
    """Find exact complete-team observation multisets once per update.

    Only the shared compact observation pool supplies authoritative
    identities for both focal and group observations. No approximate
    observation matching, episode inference or device read is involved.
    """
    import numpy as np
    group = cache.get("groupmate_obs")
    focal = cache.get("current_obs", ())
    counts = cache.get("groupmate_counts")
    if (not isinstance(group, _PocaPackedGroupObs) or len(focal)!=1
            or counts is None or len(group.fields)!=1 or not group.fields[0]
            or group.focal_ids is None):
        return None
    size = len(counts)
    if (size<128 or not np.array_equal(group.focal_ids,np.arange(size))
            or any(p is None or p.values is not focal[0] for p in group.fields[0])):
        return None
    maximum = int(counts.max())
    if not 0<maximum<=len(group.fields[0]):
        return None
    # Use the same exact-team identity and admission rules as the critic
    # itself. The update-wide focal identities are already row indices.
    groups = []
    for i,position in enumerate(group.fields[0][:maximum]):
        rows = np.flatnonzero(counts>i)
        ids = position.lookup[rows]
        if (ids<0).any():
            return None
        groups.append((rows,ids))
    plan = _poca_unique_team_rows(size,groups)
    return None if plan is None else (plan[1],len(plan[0]))


def _poca_shuffle_team_minibatches(order, used, team_groups):
    """Shuffle independent teams, keeping their retained rows adjacent.

    The preceding ordinary row shuffle still decides which tail rows are
    omitted. Every retained row participates exactly once this epoch;
    only minibatch membership/order changes. Reuse applies to the exact
    critic computation, not to actor losses or individual weights.
    """
    import numpy as np
    labels,groups = team_groups
    rank = np.random.permutation(groups)
    rows = order[:used]
    order[:used] = rows[np.argsort(rank[labels[rows]],kind="stable")]


def _poca_unique_team_rows(size, groups):
    """Find repeated complete teams using exact local observation identities.

    The focal identity is distinct for every sample. A repeated team must
    contain another focal identity, in both directions. Screen those
    candidates before constructing keys; retain the ordinary path unless
    at least a quarter of the value rows can be removed.
    """
    import numpy as np

    minimum = max(32, (size+3)//4)
    if size < 128 or not groups:
        return None
    linked = np.zeros(size,dtype=np.bool_)
    referenced = np.zeros(size,dtype=np.bool_)
    for rows,ids in groups:
        focal = ids < size
        linked[rows[focal]] = True
        referenced[ids[focal]] = True
    candidates = np.flatnonzero(linked & referenced)
    if len(candidates) < minimum:
        return None
    # Each key is the multiset of exact focal/group observations, including
    # multiplicity and padding. No float comparison or hash collision is
    # involved. The critic's value attention is permutation invariant.
    candidate_lookup = np.full(size,-1,dtype=np.int32)
    candidate_lookup[candidates] = np.arange(len(candidates),dtype=np.int32)
    teams = np.full((len(candidates),len(groups)+1),-1,dtype=np.int64)
    teams[:,0] = candidates
    for position,(rows,ids) in enumerate(groups,1):
        local = candidate_lookup[rows]
        valid = local>=0
        teams[local[valid],position] = ids[valid]
    teams.sort(axis=1)
    keys = teams.view(np.dtype((np.void,teams.shape[1]*teams.itemsize))).reshape(-1)
    _,first,inverse = np.unique(keys,return_index=True,return_inverse=True)
    if len(candidates)-len(first) < minimum:
        return None
    # Keep representatives in original sample order. The inverse restores
    # every original loss row and sums its gradient into the shared value.
    representative = np.arange(size,dtype=np.int64)
    representative[candidates] = candidates[first[inverse]]
    keep = representative==np.arange(size)
    representatives = np.flatnonzero(keep)
    inverse = np.cumsum(keep,dtype=np.int64)[representative]-1
    # Direct row-major gather from the unique projected observations.
    # Store only the representatives, with -1 for absent members.
    members = np.full((len(representatives),len(groups)+1),-1,dtype=np.int64)
    members[:,0] = representatives
    for position,(rows,ids) in enumerate(groups,1):
        chosen = keep[rows]
        members[inverse[rows[chosen]],position] = ids[chosen]
    return representatives,inverse,members


def _poca_unique_group_action_rows(size, groups, unique_observations,
                                   action_lookup, source_rows, action_arrays):
    """Reuse only bit-identical observation/action pairs in the baseline.

    Native PPO already has exact action table identities. For trajectory
    value batches, verify duplicate actions against the original numerical
    arrays. Never read back GPU actions to discover duplicates.
    """
    import numpy as np

    total = sum(len(rows) for rows,_ in groups)
    minimum = max(64,(total+3)//4)
    if (total<128 or total-unique_observations<minimum
            or (action_lookup is None and action_arrays is None)):
        return None
    width = len(groups)
    source_rows = np.asarray(source_rows,dtype=np.int64)
    if len(source_rows)!=size:
        return None
    observations = np.concatenate([ids for _,ids in groups])
    destinations = np.concatenate([rows*width+i for i,(rows,_) in enumerate(groups)])
    if action_lookup is not None:
        if action_lookup.ndim!=2 or action_lookup.shape[0]<width:
            return None
        actions = np.concatenate([action_lookup[i,source_rows[rows]]
                                  for i,(rows,_) in enumerate(groups)])
        if (actions<=0).any() or observations.max(initial=0)>=2**32:
            return None
        keys = (observations.astype(np.uint64)<<np.uint64(32)) | actions.astype(np.uint64)
        _,first,inverse = np.unique(keys,return_index=True,return_inverse=True)
    else:
        # The value lookahead already owns the padded, position-major
        # numerical columns. Compare only repeated observations' actions.
        if (len(action_arrays)!=2 or not all(isinstance(v,np.ndarray)
                and v.ndim==3 and v.shape[0]==width and v.shape[2]==11
                and v.shape[1]>source_rows.max(initial=-1) for v in action_arrays)
                or action_arrays[0].dtype!=np.float32 or action_arrays[1].dtype!=np.int64):
            return None
        _,first,inverse = np.unique(observations,return_index=True,return_inverse=True)
        repeated = np.arange(total)!=first[inverse]
        left = destinations[repeated]
        right = destinations[first[inverse[repeated]]]
        for values in action_arrays:
            a = values[left%width,source_rows[left//width]]
            b = values[right%width,source_rows[right//width]]
            if not np.array_equal(a.view(np.uint8),b.view(np.uint8)):
                return None
    if total-len(first)<minimum:
        return None
    # First select each pair, then fan its projection out to every original
    # group position. Focal-conditioned baseline attention is still per row.
    return destinations[first],observations[first],inverse,destinations


def _poca_dual_input_plan(snapshot):
    """Construct exact packing/dedup indices without using either GPU."""
    import numpy as np
    source_id, local, counts, presence, factions, field, _, _, *shared = snapshot
    focal_ids = shared[0] if shared else None
    weapon_index = shared[1] if len(shared) > 1 else None
    common_backing = bool(shared[2]) if len(shared) > 2 else False
    action_lookup,source_rows,action_arrays = shared[3:] if len(shared)==6 else (None,None,None)
    counts = counts[local]
    actor_plan = _poca_plan_from_presence(presence, local, factions)
    if weapon_index is not None:
        weapon_index.add_plan(actor_plan, local)
    plan = {"source_id":source_id, "local":local, "actor":actor_plan, "dedup":None}
    max_groups = int(counts.max()) if len(counts) else 0
    if not max_groups:
        if actor_plan is not None:
            plan["compact_union"] = local
        return plan
    if field is None:
        return plan
    pools, selected = {}, []
    for position in range(max_groups):
        entry = field[position]
        rows = np.flatnonzero(counts > position)
        if entry is None:
            return plan
        key, lookup, group_presence = entry
        ids = lookup[local[rows]]
        if (ids < 0).any():
            return plan
        pool = pools.setdefault(key, {"position":position, "presence":group_presence, "parts":[]})
        pool["parts"].append(ids)
        selected.append((rows,key,ids))
    offset = len(local)
    # Exact group IDs already interned against focal rows need not be
    # encoded again. Retain actor row order and map the critic references
    # directly to the first matching focal row in this minibatch.
    shared_ids = first_rows = None
    if focal_ids is not None and len(pools) == 1:
        identities = focal_ids[local]
        shared_ids, first_rows = np.unique(identities, return_index=True)
        valid = shared_ids >= 0
        shared_ids, first_rows = shared_ids[valid], first_rows[valid]
    for pool in pools.values():
        parts = pool.pop("parts")
        ids = np.unique(parts[0] if len(parts) == 1 else np.concatenate(parts)).astype(np.int64, copy=False)
        if shared_ids is not None and len(shared_ids):
            locations = np.searchsorted(shared_ids, ids)
            locations = np.minimum(locations, len(shared_ids)-1)
            in_focal = shared_ids[locations] == ids
            extra = ids[~in_focal]
            lookup = np.empty(len(ids), dtype=np.int64)
            lookup[in_focal] = first_rows[locations[in_focal]]
            lookup[~in_focal] = offset + np.arange(len(extra), dtype=np.int64)
        else:
            extra = ids
            lookup = offset + np.arange(len(ids), dtype=np.int64)
        pool.update(ids=extra, all_ids=ids, inverse=lookup)
        offset += len(extra)
    input_rows = len(local) + int(counts.sum())
    if not common_backing and input_rows-offset < POCA_DEDUP_MIN_SAVED_ROWS:
        return plan
    packed_plan = None
    if actor_plan is not None and all(p["presence"] is not None for p in pools.values()):
        # Reuse the actor's already sorted focal indices. Append only
        # occupied extra-group slots, without constructing a dense union of
        # masks and gathering/scanning the focal masks a second time.
        scope = {}
        for name in presence:
            entry = actor_plan["full"][name]
            slots = entry["slot_count"]
            active = [entry["active"].numpy()]
            row_offset = len(local)
            for pool in pools.values():
                ids = pool["ids"]
                if len(ids):
                    mask = pool["presence"][name]
                    if mask.shape[1] != slots:
                        raise RuntimeError("Inconsistent POCA packed slot width.")
                    active.append(np.flatnonzero(mask[ids].reshape(-1))+row_offset*slots)
                row_offset += len(ids)
            scope[name] = _poca_packed_slot_entry(
                active[0] if len(active)==1 else np.concatenate(active), offset, slots)
        packed_plan = {"full": scope}
        if common_backing:
            union_rows = np.concatenate([local, *(p["ids"] for p in pools.values()
                                                  if len(p["ids"]))])
            plan["compact_union"] = union_rows
            if weapon_index is not None:
                weapon_index.add_plan(packed_plan, union_rows)
    groups = tuple((rows,pools[key]["inverse"][np.searchsorted(pools[key]["all_ids"],ids)])
                   for rows,key,ids in selected)
    plan["dedup"] = {
        "pools":tuple((p["position"],p["ids"]) for p in pools.values() if len(p["ids"])),
        "groups":groups,
        "team_rows":(_poca_unique_team_rows(len(local),groups)
                     if common_backing and packed_plan is not None else None),
        "group_action_rows":(_poca_unique_group_action_rows(
            len(local),groups,sum(len(p["all_ids"]) for p in pools.values()),
            action_lookup,source_rows,action_arrays)
            if common_backing and packed_plan is not None else None),
        "packed_entity_plan":packed_plan, "input_rows":input_rows, "unique_rows":offset,
    }
    return plan


def _poca_stage_dual_plan_cpu(plan, snapshot, budget):
    """Pin a bounded subset of next-minibatch CPU-backed wide rows.

    Never perform GPU work in the lookahead. If host memory is tight or
    pinning is unavailable, materialize the unchanged plan on demand.
    """
    from mlagents.torch_utils import torch
    _, local, _, _, _, _, focal_cpu, group_cpu, *_ = snapshot
    staged = {}
    bytes_used = 0

    def stage(tensor, ids):
        nonlocal bytes_used
        if tensor is None or len(ids) == 0:
            return None
        from bees_poca_compact_observations import CompactObservationPool, BLOCK
        if isinstance(tensor, CompactObservationPool):
            counts = tensor.offsets[ids+1] - tensor.offsets[ids]
            size = int(counts.sum()) * (BLOCK*4 + 2) + (len(ids)+1)*8 + BLOCK*4
            if size > budget-bytes_used:
                return None
            try:
                target = tensor.subset(ids, pin=True)
            except MemoryError:
                return None
            bytes_used += target.nbytes
            return target
        size = len(ids)*tensor[0].numel()*tensor.element_size()
        if size > budget-bytes_used:
            return None
        try:
            # Only pinned allocation is optional. A broken index or source
            # tensor is not a reason to silently abandon forward prefetch.
            target = torch.empty((len(ids), *tensor.shape[1:]),
                                 dtype=tensor.dtype, device="cpu", pin_memory=True)
        except (RuntimeError, MemoryError):
            return None
        with torch.no_grad():
            torch.index_select(tensor, 0, torch.as_tensor(ids,dtype=torch.long,device="cpu"), out=target)
        bytes_used += size
        return target

    # Compact shared inputs need a single union staging buffer, not
    # separate focal/group copies that will be gathered again on use.
    from bees_poca_compact_observations import CompactObservationPool
    pool = focal_cpu[0] if len(focal_cpu) == 1 else None
    union = plan.get("compact_union")
    if isinstance(pool, CompactObservationPool) and union is not None:
        value = stage(pool, union)
        if value is not None:
            plan["staged_cpu"] = {"union": value}
        return bytes_used

    for index,tensor in enumerate(focal_cpu):
        value = stage(tensor,local)
        if value is not None:
            staged[("focal",index)] = value
    dedup = plan["dedup"]
    if dedup is not None:
        for position,ids in dedup["pools"]:
            value = stage(group_cpu[position],ids)
            if value is not None:
                staged[("group",position)] = value
    if staged:
        plan["staged_cpu"] = staged
    return bytes_used


def _poca_dual_forward_inputs(cache, indices, device, plan=None, *, group_action_arrays=None):
    """Materialize one admitted shard using an exact, optionally prefetched plan."""
    import numpy as np
    from mlagents.torch_utils import torch

    source, local = _poca_resolve_forward_source(cache, indices, device)
    if (plan is None or plan["source_id"] != id(source)
            or not np.array_equal(plan["local"], local)):
        plan = _poca_dual_input_plan(_poca_dual_plan_source(
            cache, indices, device, group_action_arrays=group_action_arrays))
    ready = plan.pop("primary_ready", None)
    if ready is not None:
        stream = torch.cuda.current_stream(device)
        def record(tensor):
            if tensor.device.type == "cuda":
                tensor.record_stream(stream)
            return tensor
        return _poca_transform_selected_minibatch(ready, record)
    return _poca_materialize_forward_plan(source, local, device, plan)


def _poca_materialize_forward_plan(source, local, device, plan):
    import numpy as np
    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool
    counts = source["groupmate_counts"][local]
    staged = plan.get("staged_cpu", {})
    group = source.get("groupmate_obs")
    dedup = plan["dedup"]
    actor_plan = plan["actor"]
    pool = source["current_obs"][0]
    direct = (
        isinstance(pool, CompactObservationPool)
        and actor_plan is not None
        and (not counts.any() or (
            dedup is not None and dedup["packed_entity_plan"] is not None
            and all(group.fields[0][position].values is pool
                    for position, _ in dedup["pools"])
        ))
    )
    if direct:
        ids = plan.get("compact_union")
        if ids is None:
            # A legacy plan may have inactive group fields backed by
            # another pool. Preserve its existing direct admission.
            ids = local if dedup is None else np.concatenate(
                (local, *(rows for _, rows in dedup["pools"])))
        # The compact shared union starts with the focal rows, including
        # repeated focal IDs. Reuse the selected fixed/entity features for
        # the actor and critic without encoding either network's activations
        # with the other's parameters.
        packed_plan = actor_plan if dedup is None else dedup["packed_entity_plan"]
        selected = staged.get("union")
        if selected is None and len(ids) == len(local):
            selected = staged.get(("focal", 0))
        if isinstance(selected, CompactObservationPool):
            features = selected.encoder_features(packed_plan, device)
        elif pool.device == device:
            features = pool.encoder_features(packed_plan, device, ids=ids)
        elif len(ids) == len(pool) and np.array_equal(ids,np.arange(len(pool))):
            # The complete value-estimation union is already in requested
            # order. Avoid copying its packed observations just to select
            # every row unchanged.
            features = pool.encoder_features(packed_plan, device)
        else:
            selected = pool.subset(ids, pin=device.type == "cuda")
            features = selected.encoder_features(packed_plan, device)
        def bind(base, values):
            return {"full": {**base["full"], "features": values}}
        n = len(local)
        focal_features = {
            name: values[:(n if name in ("fixed", "self_weapons", "faction")
                            else actor_plan["full"][name]["active"].numel())]
            for name, values in features.items()
        }
        unique = features["fixed"][:, :1].contiguous()
        focal = [unique[:n]]
        actor_plan = bind(actor_plan, focal_features)
        if dedup is None:
            return focal, [], actor_plan, None
        # A single transfer and scatter handles every group position. Keep
        # the original first-scalar NaN semantics and shared inverse views.
        group_count = len(dedup["groups"])
        lengths = [len(ids) for _,ids in dedup["groups"]]
        total = sum(lengths)
        indices = np.empty((2,total),dtype=np.int64)
        cursor = 0
        for position,(rows,ids) in enumerate(dedup["groups"]):
            end = cursor+len(ids)
            indices[0,cursor:end] = ids
            np.add(rows,position*n,out=indices[1,cursor:end])
            cursor = end
        mapping, destinations = transfer_tensor(
            torch.from_numpy(indices),device,non_blocking=True).unbind(0)
        mappings = list(mapping.split(lengths))
        placeholders = unique.new_full((group_count*n,1),float("nan"))
        placeholders.index_copy_(0,destinations,unique.index_select(0,mapping))
        groups = [[row] for row in placeholders.view(group_count,n,1).unbind(0)]
        return focal, groups, actor_plan, {
            "unique_obs": [unique], "current_inverse": torch.arange(n, device=device),
            "group_inverse": mappings, "packed_entity_plan": bind(packed_plan, features),
            "team_rows": dedup.get("team_rows"),
            "group_action_rows":dedup.get("group_action_rows"),
            "valid_rows": [rows for rows,_ in dedup["groups"]],
            "input_rows": dedup["input_rows"], "unique_rows": dedup["unique_rows"],
        }

    def select(tensor, ids, key):
        value = staged.get(key)
        from bees_poca_compact_observations import CompactObservationPool
        if value is None:
            return _poca_select_observation_rows(tensor, ids, device, non_blocking=True)
        if isinstance(value, CompactObservationPool):
            return value.materialize(device, non_blocking=True)
        return transfer_tensor(value, device, non_blocking=True)
    focal = [select(t,local,("focal",i)) for i,t in enumerate(source["current_obs"])]
    group = source.get("groupmate_obs")
    dedup = plan["dedup"]
    if dedup is not None:
        unique = [focal[0]]
        for position, ids in dedup["pools"]:
            values = group.fields[0][position].values
            unique.append(select(values,ids,("group",position)))
        unique_obs = torch.cat(unique, dim=0)
        groups, mappings = [], []
        for rows, ids in dedup["groups"]:
            mappings.append(torch.as_tensor(ids, dtype=torch.long, device=device))
            placeholder = torch.full((len(local),1), float("nan"), dtype=focal[0].dtype, device=device)
            placeholder.index_fill_(0, torch.as_tensor(rows, dtype=torch.long, device=device), 0.0)
            groups.append([placeholder])
        return focal, groups, plan["actor"], {
            "unique_obs":[unique_obs], "current_inverse":torch.arange(len(local),device=device),
            "group_inverse":mappings, "packed_entity_plan":dedup["packed_entity_plan"],
            "valid_rows":[rows for rows,_ in dedup["groups"]],
            "input_rows":dedup["input_rows"], "unique_rows":dedup["unique_rows"],
        }
    groups = _select_poca_ragged_group_obs(
        group, local, counts, device, non_blocking=True,
        factorized=bool(source.get("factorized_group_obs", False)))
    return focal, groups, plan["actor"], None


class _PocaDualPlanPrefetcher:
    """One-minibatch lookahead; only the update-owned primary may stage GPU work."""

    def __init__(self, optimizer=None, *, preload_gate=None):
        from bees_runtime_capacity import PocaExecutor
        # Exactly one outstanding lookahead. Do not compete for the generic
        # CPU pool with unrelated preparation/ingress tasks.
        self.executor = PocaExecutor("prefetch")
        self.optimizer = optimizer
        self.preload_gate = preload_gate
        self.stream = None
        self.fence = None
        self.pending = None
        self.hits = self.misses = 0
        self.wait_seconds = 0.0
        self.staged_bytes = 0
        self.primary_ready = 0
        self.primary_workspace_rejected = 0
        self.primary_headroom_rejected = 0
        self.primary_input_rejected = 0
        self.primary_oom = 0
        self.workspace_shape = None
        self.workspace_cache = None
        self.submit_seconds = self.submit_max_seconds = 0.
        self.resource_seconds = self.device_wait_seconds = 0.

    def submit(self, cache, indices, rows, *, alignment=1):
        from mlagents.torch_utils import torch
        started = time.perf_counter()
        if self.pending is not None:
            raise RuntimeError("Unconsumed PPO minibatch plan.")
        if rows:
            indices, rows = _poca_resident_minibatch_order(cache, indices, rows, alignment=alignment)
        if not 0 <= rows < len(indices):
            return
        selections = (indices[:-rows], indices[-rows:]) if rows else (indices,)
        devices = tuple(torch.device("cuda", i) for i in range(len(selections)))
        snapshots = tuple(_poca_dual_plan_source(cache, ids, device)
                          for ids, device in zip(selections, devices))
        needs_cpu_staging = any(t is not None for snapshot in snapshots
                                for fields in snapshot[6:8] for t in fields)
        gpu_source = None
        # Replay-only updates cannot capture on either device. Reuse their
        # existing admission gate; discovery/qualification stays CPU-only.
        replay_only = bool(getattr(_POCA_UPDATE_CACHE_STATE,"graph_replay_only",False))
        if (self.optimizer is not None and
                (not _POCA_OPTIMIZATIONS.cuda_graphs or replay_only)):
            source, local = _poca_resolve_forward_source(cache, selections[0], devices[0])
            if self.workspace_cache is not cache or self.workspace_shape["batch_size"] != len(indices):
                self.workspace_shape = _poca_workspace_shape(cache, len(indices))
                self.workspace_cache = cache
            shape = self.workspace_shape
            previous = getattr(self.optimizer, "_bees_single_device_workspace", None)
            if previous is None or not _poca_workspace_covers(previous, shape) or previous["peak_extra_bytes"] <= 0:
                self.primary_workspace_rejected += 1
            else:
                if self.stream is None:
                    # The allocator caches freed blocks by stream. Keep the
                    # same stream across completed updates instead of cycling
                    # through the CUDA stream pool and warming a new allocator
                    # working set each time. This scope still owns the only
                    # outstanding prefetch future.
                    pair = getattr(self.optimizer,"_bees_primary_prefetch_pair",None)
                    if pair is None or pair[0].device != devices[0]:
                        with torch.cuda.device(devices[0]):
                            pair = (torch.cuda.Stream(device=devices[0]),torch.cuda.Event())
                        self.optimizer._bees_primary_prefetch_pair = pair
                    self.stream,self.fence = pair
                # wait_stream() creates a new event every call. A consumed
                # or discarded future has joined its previous prefetch, so
                # its producer fence can be recorded again safely.
                self.fence.record(torch.cuda.current_stream(devices[0]))
                gpu_source = (source,local,devices[0],self.stream,self.fence,
                              previous,shape,replay_only)
        self.pending = self.executor.submit(self._build, snapshots, needs_cpu_staging, gpu_source)
        elapsed = time.perf_counter()-started
        self.submit_seconds += elapsed
        self.submit_max_seconds = max(self.submit_max_seconds,elapsed)

    def _build(self, snapshots, needs_cpu_staging, gpu_source):
        from mlagents.torch_utils import torch
        plans = tuple(_poca_dual_input_plan(snapshot) for snapshot in snapshots)
        budget = 0
        if needs_cpu_staging:
            # Sample cgroup RAM immediately before staging, outside the
            # optimizer submission thread and after CPU plan construction.
            started = time.perf_counter()
            _, available = _poca_cpu_resources()
            self.resource_seconds += time.perf_counter()-started
            budget = 0 if available is None else min(512*1024**2, max(
                0, available-POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES))
        used = 0
        for plan, snapshot in zip(plans, snapshots):
            if budget > used:
                used += _poca_stage_dual_plan_cpu(plan, snapshot, budget-used)
        rejection = None
        if gpu_source is not None:
            source,local,device,stream,fence,previous,shape,replay_only = gpu_source
            counts = source["groupmate_counts"][local]
            maximum = int(counts.max()) if len(counts) else 0
            dedup = plans[0]["dedup"]
            if dedup is not None:
                required = (int(dedup["unique_rows"]) * BEES_OBSERVATION_SIZE * 12
                            + len(local) * (maximum * 32 + 4096))
            else:
                required = len(local) * (1 + maximum) * (BEES_OBSERVATION_SIZE * 8 + 4096)
            from bees_poca_compact_observations import CompactObservationPool
            pool = source["current_obs"][0]
            if isinstance(pool,CompactObservationPool):
                required = _poca_resolved_input_bytes(source,local,plan=plans[0])
            from contextlib import nullcontext
            gate = self.preload_gate
            try:
                # Both speculative routes inspect physical headroom and
                # submit allocations under the same existing update gate.
                with gate["lock"] if gate is not None else nullcontext():
                    if replay_only and (gate is None or not gate["open"]):
                        return plans,used,None
                    started = time.perf_counter()
                    free,total = torch.cuda.mem_get_info(device)
                    reserve,comparable = _poca_workspace_reserve(previous,shape,total)
                    # Captured pools are private; do not credit reserved
                    # allocator bytes as reusable on a prefetch stream.
                    reusable = (max(0,torch.cuda.memory_reserved(device)-torch.cuda.memory_allocated(device))
                                if sys.platform.startswith("linux") and not replay_only else 0)
                    self.resource_seconds += time.perf_counter()-started
                    room = max(0,free+reusable-reserve)
                    if not comparable or room<=0:
                        return plans,used,"headroom" if comparable else "workspace"
                    if required>room:
                        return plans,used,"input"
                    with torch.no_grad(),torch.cuda.device(device),torch.cuda.stream(stream):
                        stream.wait_event(fence)
                        ready = _poca_materialize_forward_plan(source,local,device,plans[0])
                started = time.perf_counter()
                stream.synchronize()
                self.device_wait_seconds += time.perf_counter()-started
                plans[0].pop("staged_cpu",None)
                plans[0]["primary_ready"] = ready
            except torch.cuda.OutOfMemoryError:
                stream.synchronize()
                rejection = "oom"
        return plans, used, rejection

    def ready_plan(self, device_index):
        future = self.pending
        if future is None or not future.done() or future.cancelled():
            return None
        plans = future.result()[0]
        return plans[device_index] if device_index<len(plans) else None

    def consume(self, cache, indices, rows):
        import numpy as np
        from mlagents.torch_utils import torch
        future, self.pending = self.pending, None
        if future is None:
            return None
        started = time.perf_counter()
        plans, staged_bytes, rejection = future.result()
        self.primary_input_rejected += int(rejection == "input")
        self.primary_headroom_rejected += int(rejection == "headroom")
        self.primary_workspace_rejected += int(rejection == "workspace")
        self.primary_oom += int(rejection == "oom")
        self.wait_seconds += time.perf_counter()-started
        selections = (indices[:-rows], indices[-rows:]) if rows else (indices,)
        matched = []
        for i,selection in enumerate(selections):
            plan = plans[i] if i<len(plans) else None
            source,local = _poca_resolve_forward_source(cache,selection,torch.device("cuda",i))
            if (plan is not None and plan["source_id"]==id(source)
                    and np.array_equal(plan["local"],local)):
                matched.append(plan)
            else:
                matched.append(None)
        if not any(plan is not None for plan in matched):
            self.misses += 1
            return None
        # Preserve the existing full-hit metric: a partial hit still needs
        # a synchronous plan for the changed shard.
        if all(plan is not None for plan in matched):
            self.hits += 1
            self.staged_bytes += staged_bytes
        else:
            self.misses += 1
        self.primary_ready += int(matched[0] is not None and "primary_ready" in matched[0])
        return tuple(matched)

    def discard(self):
        future, self.pending = self.pending, None
        if future is not None:
            if not future.cancel():
                future.result()
            self.misses += 1

    def close(self):
        try:
            self.discard()
        finally:
            self.executor.shutdown(wait=True)


def _poca_select_forward_observations(cache, indices, device):
    """Gather only a device's assigned observation rows; pad groups on that device."""
    from mlagents.torch_utils import torch

    source, indices = _poca_resolve_forward_source(cache, indices, device)
    counts = source["groupmate_counts"][indices]
    focal = [_poca_select_observation_rows(tensor, indices, device, non_blocking=True)
             for tensor in source["current_obs"]]
    groups = _select_poca_ragged_group_obs(
        source["groupmate_obs"], indices, counts, device,
        non_blocking=True, factorized=bool(source.get("factorized_group_obs", False)),
    )
    return focal, groups


def _select_poca_update_tensor_cache(
    cache,
    indices,
    *,
    device_override=None,
    non_blocking: bool = False,
    groupmate_obs_override=None,
    defer_observations=False,
    defer_group_actions=False,
    forward_plan=None,
    fixed_rows=None,
):
    """Gather numerical rows once, with full logical metadata for dual shards."""

    import numpy as np
    from mlagents.torch_utils import default_device, torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction

    indices = np.asarray(indices, dtype=np.int64)
    device = default_device() if device_override is None else device_override
    if device.type == "cuda" and device.index is None:
        device = torch.device("cuda", torch.cuda.current_device())
    # Keep one immutable CPU index and stage its GPU copies asynchronously.
    # torch.as_tensor(numpy, device="cuda") uses a blocking H2D copy,
    # fencing outstanding kernels even for the 64 KiB shuffled index.
    fixed_indices = indices if fixed_rows is None else indices[:fixed_rows]
    index_on = _poca_index_transfers(fixed_indices)
    scalar_pack = cache.get("_resident_scalar_pack")
    if scalar_pack is None and cache.get("_admitted_scalar_pack") is not None:
        host,names = cache["_admitted_scalar_pack"]
        scalar_pack = (host,{id((cache if parent is None else cache[parent])[key]):i
                             for i,(parent,key) in enumerate(names)})
    selected_scalars = None

    def take(tensor):
        nonlocal selected_scalars
        if scalar_pack is not None and id(tensor) in scalar_pack[1]:
            if selected_scalars is None:
                backing = scalar_pack[0]
                selected_scalars = _poca_gather_transfer(
                    backing,1,index_on(backing.device),device,non_blocking=non_blocking)
            return selected_scalars[scalar_pack[1][id(tensor)]]
        return _poca_gather_transfer(tensor,0,index_on(tensor.device),device,
                                     non_blocking=non_blocking)

    selected_groupmate_counts = cache["groupmate_counts"][indices]
    max_groupmates = (
        int(selected_groupmate_counts.max())
        if selected_groupmate_counts.size
        else 0
    )
    selected_faction = cache["faction_values"][indices]
    # The current actor uses the faction bit as an ordinary feature.
    # Native batches need only the existing graph eligibility predicate.
    faction_rows = None
    if not cache.get("compact_observations_staged"):
        bee_weight = np.clip(
            (selected_faction.astype(np.float32,copy=False)+1.0)*0.5,0.0,1.0)
        faction_rows = {
            "bee":np.flatnonzero(bee_weight>=1.0),
            "human":np.flatnonzero(bee_weight<=0.0),
            "mixed":np.flatnonzero((bee_weight>0.0)&(bee_weight<1.0)),
        }

    actor_plan = dedup_plan = None
    if (
        not defer_observations and groupmate_obs_override is None
        and device.type == "cuda"
        and cache.get("_dual_focal_presence") is not None
        and _poca_dual_options_compatible()
        and not cache.get("factorized_group_obs", False)
    ):
        current_obs, groupmate_obs, actor_plan, dedup_plan = _poca_dual_forward_inputs(
            cache, indices, device, forward_plan
        )
    else:
        current_obs = [] if defer_observations else [
            _poca_select_observation_rows(tensor, indices, device, non_blocking=non_blocking)
            for tensor in cache["current_obs"]
        ]
        groupmate_obs = (
            [] if defer_observations else groupmate_obs_override
            if groupmate_obs_override is not None
            else _select_poca_ragged_group_obs(
                cache["groupmate_obs"], indices, selected_groupmate_counts, device,
                non_blocking=non_blocking, factorized=bool(cache.get("factorized_group_obs", False)),
            )
        )
    continuous_actions = take(cache["continuous_actions"])
    discrete_actions = take(cache["discrete_actions"])
    actions = AgentAction(
        continuous_actions,
        [
            discrete_actions[..., index]
            for index in range(discrete_actions.shape[-1])
        ],
    )

    group_actions = []
    packed_group_actions = None
    compact_actions = cache.get("compact_group_actions")
    # The ordinary compact contract owns both numerical group columns.
    # Only the dual caller can defer them; mixed/legacy layouts stay eager.
    group_actions_deferred = bool(defer_group_actions and compact_actions is not None
                                  and not cache["group_continuous"] and not cache["group_discrete"]
                                  and max_groupmates)
    if compact_actions is not None and max_groupmates and not group_actions_deferred:
        lookup = compact_actions["lookup"]
        group_count = min(max_groupmates,len(lookup))
        continuous,discrete = _poca_select_compact_group_actions(
            compact_actions,index_on(lookup.device),group_count,device,
            non_blocking=non_blocking)
        group_actions = _poca_group_action_views((continuous,discrete))
        if not (cache["group_continuous"] or cache["group_discrete"]):
            packed_group_actions = (continuous,discrete)
            if dedup_plan is not None:
                dedup_plan["trajectory_action_tensors"] = packed_group_actions
    group_count = min(
        max_groupmates,
        max(
            len(cache["group_continuous"]),
            len(cache["group_discrete"]),
        ),
    )
    for position in range(group_count):
        continuous = (
            take(cache["group_continuous"][position])
            if position < len(cache["group_continuous"])
            else None
        )
        discrete = (
            take(cache["group_discrete"][position])
            if position < len(cache["group_discrete"])
            else None
        )
        group_actions.append(
            AgentAction(
                continuous,
                None
                if discrete is None
                else [
                    discrete[..., index]
                    for index in range(discrete.shape[-1])
                ],
            )
        )

    loss_mass = cache.get("_bees_loss_mass_cpu") if defer_group_actions else None
    if loss_mass is not None:
        # Read only two narrow immutable columns on the host. Accumulate
        # in FP64 and round once to the FP32 objective dtype.
        loss_mass = torch.from_numpy(np.asarray([
            column[indices].sum(dtype=np.float64) for column in loss_mass
        ],dtype=np.float32))
    return {
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "observations_deferred": bool(defer_observations),
        "packed_entity_plan": actor_plan,
        "observation_dedup": dedup_plan,
        "actions": actions,
        "groupmate_actions": group_actions,
        # Deferred dual shards have not built their dedup plan yet.
        "packed_group_actions": packed_group_actions if defer_observations else None,
        "group_actions_deferred":group_actions_deferred,
        "fixed_rows":fixed_rows,
        "dual_loss_mass":loss_mass,
        "action_masks": take(cache["action_masks"]),
        "loss_masks": take(cache["loss_masks"]),
        "advantages": take(cache["advantages"]),
        "old_log_probs": take(cache["old_log_probs"]),
        "returns": {
            name: take(tensor)
            for name, tensor in cache["returns"].items()
        },
        "old_values": {
            name: take(tensor)
            for name, tensor in cache["old_values"].items()
        },
        "old_baselines": {
            name: take(tensor)
            for name, tensor in cache["old_baselines"].items()
        },
        "movement_activity": (
            None
            if cache["movement_activity"] is None
            else take(cache["movement_activity"])
        ),
        "discrete_actions": discrete_actions,
        "dimension_mask": None if cache.get("dimension_mask") is None else take(cache["dimension_mask"]),
        "sample_weights": None if cache.get("sample_weights") is None else take(cache["sample_weights"]),
        "groupmate_counts": selected_groupmate_counts,
        "row_work": None if cache.get("row_work") is None else cache["row_work"][indices],
        "faction_rows": faction_rows,
        "graph_faction_present": (any(len(rows) for rows in faction_rows.values())
                                  if faction_rows is not None else
                                  bool(np.any(~np.isnan(selected_faction)))),
        "slot_limits": cache["slot_limits"],
    }


def _poca_prepare_compact_group_obs(
    source,
    indices,
    groupmate_counts,
    *,
    factorized: bool = False,
):
    """Select only real group rows on CPU; leave minibatch padding for CUDA."""

    import numpy as np
    from mlagents.torch_utils import torch

    if not isinstance(
        source,
        (_PocaRaggedGroupObs, _PocaPackedGroupObs),
    ):
        return _PocaPreparedGroupObs((), len(indices))

    indices = np.asarray(indices, dtype=np.int64)
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    max_groupmates = int(counts.max()) if counts.size else 0
    prepared_fields = []

    for field in source.fields:
        positions = []
        for position in range(max_groupmates):
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if valid_rows.size == 0:
                positions.append(None)
                continue

            if isinstance(source, _PocaPackedGroupObs):
                packed_position = field[position]
                if packed_position is None:
                    positions.append(None)
                    continue
                compact_ids = packed_position.lookup[indices]
                selected_ids = compact_ids[valid_rows].astype(
                    np.int64,
                    copy=False,
                )
                values = _poca_select_observation_rows(
                    packed_position.values, selected_ids, torch.device("cpu")
                )
                if values.device.type != "cpu":
                    raise RuntimeError(
                        "POCA CPU group preparation received a non-CPU packed cache."
                    )
            else:
                rows = [field[int(indices[row])][position] for row in valid_rows]
                compact = _poca_bounded_observation_tensor(rows, rows[0].shape).numpy()
                if factorized:
                    from bees_mlagents_factorized_poca import (
                        compact_group_observation_numpy,
                    )

                    compact = compact_group_observation_numpy(
                        compact
                    )
                values = _poca_cpu_tensor(
                    compact,
                    torch.float32,
                )

            positions.append(
                _PocaPreparedGroupPosition(
                    valid_rows,
                    values,
                )
            )
        prepared_fields.append(tuple(positions))

    return _PocaPreparedGroupObs(
        prepared_fields,
        len(indices),
    )


def _poca_transfer_prepared_group_obs_compact(
    prepared,
    device,
):
    """Transfer only real prepared group rows for the factorized critic."""

    if not isinstance(prepared, _PocaPreparedGroupObs):
        return []
    if not prepared.fields:
        return []

    max_positions = max(
        (len(field) for field in prepared.fields),
        default=0,
    )
    members = []
    for position in range(max_positions):
        member = []
        for field in prepared.fields:
            prepared_position = (
                field[position]
                if position < len(field)
                else None
            )
            if prepared_position is None:
                raise RuntimeError(
                    "POCA prepared group fields disagree on groupmate positions."
                )
            values = prepared_position.values
            if values.device != device:
                values = values.to(
                    device=device,
                    non_blocking=True,
                )
            member.append(values)
        members.append(member)
    return members


def _poca_expand_prepared_group_obs(prepared, device):
    """Pad compact prepared rows on the target device in POCA's expected shape."""

    from mlagents.torch_utils import torch

    if not isinstance(prepared, _PocaPreparedGroupObs):
        return []
    if not prepared.fields:
        return []

    separated = []
    max_positions = max((len(field) for field in prepared.fields), default=0)
    for field in prepared.fields:
        positions = []
        for position in range(max_positions):
            prepared_position = (
                field[position]
                if position < len(field)
                else None
            )
            if prepared_position is None:
                positions.append(None)
                continue
            values = prepared_position.values
            if values.device != device:
                values = transfer_tensor(values, device, non_blocking=True)
            if len(prepared_position.valid_rows) == prepared.batch_size:
                positions.append(values)
                continue
            padded = torch.full(
                (prepared.batch_size, *tuple(values.shape[1:])),
                float("nan"),
                dtype=values.dtype,
                device=device,
            )
            padded.index_copy_(
                0,
                torch.as_tensor(
                    prepared_position.valid_rows,
                    dtype=torch.long,
                    device=device,
                ),
                values,
            )
            positions.append(padded)
        separated.append(tuple(positions))

    members = []
    for position in range(max_positions):
        member = []
        for field in separated:
            value = field[position]
            if value is None:
                raise RuntimeError(
                    "POCA prepared group fields disagree on groupmate positions."
                )
            member.append(value)
        members.append(member)
    return members


def _poca_group_obs_uses_dedup(prepared, dedup_plan):
    """Check whether exact mappings make the prepared full-width values redundant."""

    if (
        not isinstance(prepared, _PocaPreparedGroupObs)
        or len(prepared.fields) != 1
        or not isinstance(dedup_plan, dict)
    ):
        return False
    positions = prepared.fields[0]
    mappings = dedup_plan.get("group_inverse")
    if (
        not isinstance(mappings, (list, tuple))
        or len(mappings) != len(positions)
        or any(position is None for position in positions)
    ):
        return False
    return all(
        int(mapping.numel()) == len(position.valid_rows)
        for position, mapping in zip(positions, mappings)
    )


def _poca_group_obs_placeholders(prepared, device, dedup_plan):
    """Create only POCA's NaN-validity surface when exact dedup mappings own values."""

    from mlagents.torch_utils import torch

    if not _poca_group_obs_uses_dedup(prepared, dedup_plan):
        return None
    positions = prepared.fields[0]
    members = []
    for position in positions:
        placeholder = torch.full(
            (prepared.batch_size, 1),
            float("nan"),
            dtype=torch.float32,
            device=device,
        )
        rows = torch.as_tensor(
            position.valid_rows,
            dtype=torch.long,
            device=device,
        )
        if int(rows.numel()) > 0:
            placeholder.index_fill_(0, rows, 0.0)
        members.append([placeholder])
    return members


def _poca_select_group_prepare_source(source, indices):
    """Select CPU observations used by group padding and row deduplication."""

    import numpy as np
    from mlagents.torch_utils import torch

    indices = np.asarray(indices, dtype=np.int64)
    index_tensor = torch.as_tensor(indices, dtype=torch.long, device="cpu")
    counts = np.asarray(
        source["groupmate_counts"][indices],
        dtype=np.int32,
    )
    current_obs = [
        _poca_select_observation_rows(tensor, indices, torch.device("cpu"))
        for tensor in source["current_obs"]
    ]
    return {
        "current_obs": current_obs,
        "prepared_groupmate_obs": _poca_prepare_compact_group_obs(
            source["groupmate_obs"],
            indices,
            counts,
            factorized=bool(
                source.get("factorized_group_obs", False)
            ),
        ),
        "groupmate_counts": counts,
    }


def _poca_current_obs_slot_limits(current_obs):
    """Find exact occupied structured prefixes in selected focal observations."""

    import numpy as np
    from bees_mlagents_structured_policy import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        BEES_OBSERVATION_SIZE,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        ENTITY_BASE_SIZE,
        ENTITY_WEAPON_COUNT,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
        OBSERVED_WEAPON_SIZE,
        PARENT_SIZE,
        PARENT_START,
    )

    if len(current_obs) != 1:
        return None
    tensor = current_obs[0]
    if (
        tensor.device.type != "cpu"
        or tensor.ndim != 2
        or int(tensor.shape[1]) != BEES_OBSERVATION_SIZE
        or int(tensor.shape[0]) <= 0
    ):
        return None

    values = np.asarray(
        tensor.detach().numpy(),
        dtype=np.float32,
    )
    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (
            MAP_OBJECT_START,
            MAP_OBJECT_COUNT,
            MAP_OBJECT_SIZE,
        ),
        "collisions": (
            COLLISION_START,
            COLLISION_COUNT,
            COLLISION_SIZE,
        ),
    }
    limits = {}
    for name, (start, count, width) in families.items():
        presence = values[
            :,
            np.asarray(
                [
                    start + slot * width
                    for slot in range(count)
                ],
                dtype=np.int64,
            ),
        ]
        occupied = np.any(
            np.isfinite(presence) & (presence > 0.0),
            axis=0,
        )
        indices = np.flatnonzero(occupied)
        limits[name] = max(
            1,
            min(
                count,
                int(indices[-1]) + 1
                if indices.size
                else 1,
            ),
        )

    entity_weapon_highest = 0
    entity_families = (
        (PARENT_START, 1, PARENT_SIZE),
        (ALLY_START, limits["allies"], ALLY_SIZE),
        (ENEMY_START, limits["enemies"], ENEMY_SIZE),
    )
    for weapon_index in range(ENTITY_WEAPON_COUNT):
        indices = []
        for start, count, width in entity_families:
            indices.extend(
                start
                + slot * width
                + ENTITY_BASE_SIZE
                + weapon_index * OBSERVED_WEAPON_SIZE
                for slot in range(count)
            )
        if indices:
            presence = values[
                :,
                np.asarray(indices, dtype=np.int64),
            ]
            if np.any(
                np.isfinite(presence)
                & (presence > 0.0)
            ):
                entity_weapon_highest = weapon_index + 1
    limits["entity_weapons"] = max(
        1,
        min(
            ENTITY_WEAPON_COUNT,
            entity_weapon_highest,
        ),
    )
    return limits


def _poca_build_packed_entity_plan(current_obs, slot_limits):
    """Build exact occupied-slot indices on CPU for structured training."""

    import numpy as np
    from mlagents.torch_utils import torch
    from bees_mlagents_structured_policy import (
        ALLY_COUNT,
        ALLY_SIZE,
        ALLY_START,
        BEES_OBSERVATION_SIZE,
        COLLISION_COUNT,
        COLLISION_SIZE,
        COLLISION_START,
        ENEMY_COUNT,
        ENEMY_SIZE,
        ENEMY_START,
        FACTION_INDEX,
        ENTITY_BASE_SIZE,
        PARENT_SIZE,
        PARENT_START,
        MAP_OBJECT_COUNT,
        MAP_OBJECT_SIZE,
        MAP_OBJECT_START,
        MINING_COUNT,
        MINING_SIZE,
        MINING_START,
    )

    if len(current_obs) != 1:
        return None
    tensor = current_obs[0]
    if (
        tensor.device.type != "cpu"
        or tensor.ndim != 2
        or int(tensor.shape[1]) != BEES_OBSERVATION_SIZE
    ):
        return None

    values = np.asarray(tensor.detach().numpy(), dtype=np.float32)
    batch_size = int(values.shape[0])
    families = {
        "allies": (ALLY_START, ALLY_COUNT, ALLY_SIZE),
        "enemies": (ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
        "mining": (MINING_START, MINING_COUNT, MINING_SIZE),
        "map_objects": (
            MAP_OBJECT_START,
            MAP_OBJECT_COUNT,
            MAP_OBJECT_SIZE,
        ),
        "collisions": (
            COLLISION_START,
            COLLISION_COUNT,
            COLLISION_SIZE,
        ),
    }
    # Shared-faction actor and critic execute in original row order.
    scope_rows = {"full": np.arange(batch_size, dtype=np.int64)}

    plan = {scope: {} for scope in scope_rows}
    for name, (start, full_count, width) in families.items():
        slot_count = max(
            1,
            min(
                int(full_count),
                int(slot_limits.get(name, full_count)),
            ),
        )
        family = values[
            :,
            start : start + full_count * width,
        ].reshape(batch_size, full_count, width)
        for scope, rows in scope_rows.items():
            presence = family[:, :slot_count, 0].reshape(-1)
            active = np.flatnonzero(
                np.isfinite(presence)
                & (presence > 0.0)
            ).astype(np.int64, copy=False)
            plan[scope][name] = _poca_packed_slot_entry(
                active, rows.size, slot_count
            )
    # Weapon sets contain observer-independent raw semantic features. Intern their
    # exact float32 bits in the same parent/ally/enemy order used by the encoder.
    for scope, rows in scope_rows.items():
        parent = values[:, PARENT_START : PARENT_START + PARENT_SIZE]
        parent_active = np.flatnonzero(parent[:, 0] > 0.0)
        plan[scope]["parent"] = _poca_packed_slot_entry(
            parent_active, rows.size, 1
        )
        parts = [parent[parent_active, ENTITY_BASE_SIZE:]]
        for name in ("allies", "enemies"):
            start, full_count, width = families[name]
            entry = plan[scope][name]
            family = values[:, start : start + full_count * width].reshape(
                int(rows.size), full_count, width
            )
            active = entry["active"].numpy()
            row_ids, slot_ids = np.divmod(active, entry["slot_count"])
            parts.append(family[row_ids, slot_ids, ENTITY_BASE_SIZE:ENEMY_SIZE])
        weapon_sets = np.ascontiguousarray(np.concatenate(parts, axis=0))
        input_rows = int(weapon_sets.shape[0])
        if input_rows == 0:
            continue
        keys = weapon_sets.view(
            np.dtype((np.void, weapon_sets.shape[1] * 4))
        ).reshape(-1)
        _, first, inverse = np.unique(
            keys, return_index=True, return_inverse=True
        )
        if int(first.size) * 2 <= input_rows:
            plan[scope]["entity_weapon_sets"] = {
                "input_rows": input_rows,
                "unique": torch.from_numpy(
                    first.astype(np.int64, copy=False)
                ),
                "inverse": torch.from_numpy(
                    inverse.astype(np.int64, copy=False)
                ),
                "active": torch.from_numpy(
                    np.flatnonzero(
                        weapon_sets[first].reshape(
                            int(first.size), -1, 5
                        )[:, :, 0].reshape(-1) > 0.0
                    ).astype(np.int64, copy=False)
                ),
            }
        else:
            # Low occupancy is independently useful even when there are
            # too few identical weapon sets to justify deduplication.
            occupied = weapon_sets.reshape(input_rows, -1, 5)[:, :, 0].reshape(-1) > 0.0
            active = np.flatnonzero(occupied)
            if 0 < active.size * 2 <= occupied.size:
                plan[scope]["entity_weapon_sets"] = {
                    "input_rows": input_rows,
                    "active": torch.from_numpy(active.astype(np.int64, copy=False)),
                }
    return plan


def _poca_build_observation_dedup_plan(cached):
    """Find bit-identical current/group observations off the CUDA critical path.

    Episode ship identity + progress + faction form a cheap candidate key. Full
    float32 bit equality is still required before two rows share an encoding, so
    hash/key collisions cannot change the network's numerical semantics.
    """

    import numpy as np
    from mlagents.torch_utils import torch
    from bees_mlagents_structured_policy import (
        EPISODE_PROGRESS_INDEX,
        FACTION_INDEX,
    )

    if (
        cached is None
        or cached.get("factorized_group_obs", False)
        or len(cached.get("current_obs", ())) != 1
    ):
        return None
    current = cached["current_obs"][0]
    if current.device.type != "cpu" or current.ndim != 2:
        return None
    if int(current.shape[1]) != BEES_OBSERVATION_SIZE:
        return None

    counts = np.asarray(cached.get("groupmate_counts", ()), dtype=np.int32)
    if counts.shape[0] != int(current.shape[0]):
        return None
    # With no groupmates there is no cross-agent encoding to reuse. The
    # previous path still compared every 7,743-value focal observation and
    # built a dedup map that almost always failed its minimum-savings check.
    # The ordinary actor/critic path works on the original rows unchanged.
    if not np.any(counts):
        return None

    current_rows = np.asarray(current.detach().numpy(), dtype=np.float32)
    unique_rows = []
    unique_bits = []
    candidates = {}

    def intern(row):
        row = np.asarray(row, dtype=np.float32)
        bits = row.view(np.uint32)
        key = (
            int(bits[0]),
            int(bits[EPISODE_PROGRESS_INDEX]),
            int(bits[FACTION_INDEX]),
        )
        for unique_index in candidates.get(key, ()):
            if np.array_equal(bits, unique_bits[unique_index]):
                return unique_index
        unique_index = len(unique_rows)
        unique_rows.append(row)
        unique_bits.append(bits)
        candidates.setdefault(key, []).append(unique_index)
        return unique_index

    current_inverse = np.empty((current_rows.shape[0],), dtype=np.int64)
    for row_index, row in enumerate(current_rows):
        current_inverse[row_index] = intern(row)

    group_inverse = []
    input_rows = int(current_rows.shape[0])
    prepared_group = cached.get("prepared_groupmate_obs")
    if isinstance(prepared_group, _PocaPreparedGroupObs):
        if len(prepared_group.fields) != 1:
            return None
        for prepared_position in prepared_group.fields[0]:
            if prepared_position is None:
                group_inverse.append(
                    torch.empty((0,), dtype=torch.long)
                )
                continue
            values = prepared_position.values
            if (
                values.device.type != "cpu"
                or values.ndim != 2
                or int(values.shape[1]) != BEES_OBSERVATION_SIZE
            ):
                return None
            member_rows = np.asarray(
                values.detach().numpy(),
                dtype=np.float32,
            )
            compact_inverse = np.empty(
                (member_rows.shape[0],),
                dtype=np.int64,
            )
            for compact_index, row in enumerate(member_rows):
                compact_inverse[compact_index] = intern(row)
            input_rows += int(member_rows.shape[0])
            group_inverse.append(torch.from_numpy(compact_inverse))
    else:
        for position, member in enumerate(cached.get("groupmate_obs", ())):
            if (
                len(member) != 1
                or member[0].device.type != "cpu"
                or member[0].ndim != 2
                or int(member[0].shape[1]) != BEES_OBSERVATION_SIZE
            ):
                return None
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            compact_inverse = np.empty((valid_rows.size,), dtype=np.int64)
            if valid_rows.size:
                member_rows = np.asarray(
                    member[0].detach().numpy(),
                    dtype=np.float32,
                )
                for compact_index, row_index in enumerate(valid_rows):
                    compact_inverse[compact_index] = intern(
                        member_rows[int(row_index)]
                    )
            input_rows += int(valid_rows.size)
            group_inverse.append(torch.from_numpy(compact_inverse))

    unique_count = len(unique_rows)
    saved_rows = input_rows - unique_count
    if saved_rows < POCA_DEDUP_MIN_SAVED_ROWS:
        return None

    return {
        "unique_obs": [
            torch.from_numpy(np.stack(unique_rows, axis=0))
        ],
        "current_inverse": torch.from_numpy(current_inverse),
        "group_inverse": group_inverse,
        "input_rows": int(input_rows),
        "unique_rows": int(unique_count),
        "saved_rows": int(saved_rows),
    }


class _PocaGraphPaddedInput:
    """Immutable prefix and final graph shape, without a temporary padded tensor."""
    def __init__(self, source, rows):
        self.source = source
        self.shape = (rows,*source.shape[1:])
        self.device = source.device
        self.dtype = source.dtype

    def numel(self):
        return math.prod(self.shape)

    def element_size(self):
        return self.source.element_size()


def _poca_transform_selected_minibatch(value, tensor_transform):
    """Apply one tensor transform while preserving AgentAction/container shape."""

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction

    if isinstance(value, (torch.Tensor,_PocaGraphPaddedInput)):
        return tensor_transform(value)
    if isinstance(value, _PocaPreparedGroupObs):
        fields = []
        for field in value.fields:
            positions = []
            for position in field:
                if position is None:
                    positions.append(None)
                else:
                    positions.append(
                        _PocaPreparedGroupPosition(
                            position.valid_rows,
                            tensor_transform(position.values),
                        )
                    )
            fields.append(tuple(positions))
        return _PocaPreparedGroupObs(fields, value.batch_size)
    if isinstance(value, AgentAction):
        continuous = (
            None
            if value.continuous_tensor is None
            else tensor_transform(value.continuous_tensor)
        )
        discrete = (
            None
            if value.discrete_list is None
            else [tensor_transform(item) for item in value.discrete_list]
        )
        return AgentAction(continuous, discrete)
    if isinstance(value, dict):
        return {
            key: _poca_transform_selected_minibatch(child, tensor_transform)
            for key, child in value.items()
        }
    if isinstance(value, list):
        return [
            _poca_transform_selected_minibatch(child, tensor_transform)
            for child in value
        ]
    if isinstance(value, tuple):
        return tuple(
            _poca_transform_selected_minibatch(child, tensor_transform)
            for child in value
        )
    return value


def _poca_place_graph_inputs(value, device):
    """Transfer all immutable host plan leaves in one pack per dtype."""
    from bees_poca_device_exchange import transfer_readonly_tensors
    leaves = {}
    def collect(tensor):
        if tensor.device != device:
            leaves.setdefault(id(tensor),tensor)
        return tensor
    _poca_transform_selected_minibatch(value,collect)
    if not leaves:
        return value
    placed = dict(zip(leaves,transfer_readonly_tensors(list(leaves.values()),device)))
    return _poca_transform_selected_minibatch(
        value,lambda tensor: placed.get(id(tensor),tensor))


def _poca_pin_selected_minibatch(cached):
    from mlagents.torch_utils import torch

    def pin(tensor):
        if tensor.device.type == "cpu" and not tensor.is_pinned():
            return tensor.pin_memory()
        return tensor

    if isinstance(cached, dict) and _poca_group_obs_uses_dedup(
        cached.get("prepared_groupmate_obs"),
        cached.get("observation_dedup"),
    ):
        # Only the unique observations are consumed by the critic. Keep the
        # redundant prepared values on ordinary CPU memory instead of pinning
        # another full-width copy for every queued minibatch.
        selected = {
            key: value
            for key, value in cached.items()
            if key != "prepared_groupmate_obs"
        }
        selected = _poca_transform_selected_minibatch(selected, pin)
        selected["prepared_groupmate_obs"] = cached["prepared_groupmate_obs"]
        return selected
    return _poca_transform_selected_minibatch(cached, pin)


def _poca_move_selected_minibatch(cached, device):
    def move(tensor):
        if tensor.device == device:
            return tensor
        return transfer_tensor(tensor, device, non_blocking=True)

    return _poca_transform_selected_minibatch(cached, move)


def _poca_expand_dedup_encoding(
    unique_encoded,
    mapping,
    valid_rows,
    batch_size: int,
):
    """Fan unique encoded rows back to their exact POCA member positions."""

    from mlagents.torch_utils import torch

    mapping = mapping.to(
        device=unique_encoded.device,
        dtype=torch.long,
    )
    part = unique_encoded.index_select(0, mapping)
    if valid_rows is None:
        if int(part.shape[0]) != int(batch_size):
            raise RuntimeError(
                "POCA dedup current-observation mapping has unexpected size."
            )
        return part

    if int(part.shape[0]) != int(len(valid_rows)):
        raise RuntimeError(
            "POCA dedup group-observation mapping has unexpected size."
        )
    index = torch.as_tensor(
        valid_rows,
        dtype=torch.long,
        device=unique_encoded.device,
    )
    return part.new_zeros(
        (int(batch_size), int(part.shape[1]))
    ).index_copy(
        0,
        index,
        part,
    )


def _poca_cuda_streams(count: int):
    """Reuse non-default CUDA streams for opt-in intra-minibatch parallelism."""

    from mlagents.torch_utils import torch

    if count <= 0 or not torch.cuda.is_available():
        return ()
    pool = getattr(_POCA_TIMING_STATE, "stream_pool", None)
    if pool is None:
        pool = {}
        _POCA_TIMING_STATE.stream_pool = pool
    streams = pool.get(int(count))
    if streams is None:
        streams = tuple(torch.cuda.Stream() for _ in range(int(count)))
        pool[int(count)] = streams
    return streams


def _poca_remap_rows(rows, start: int, end: int):
    import numpy as np

    if rows is None:
        return None
    values = np.asarray(rows, dtype=np.int64)
    selected = values[(values >= start) & (values < end)]
    return selected - int(start)


def _poca_shard_faction_rows(rows, start: int, end: int):
    if rows is None:
        return None
    return {
        name: _poca_remap_rows(rows.get(name, ()), start, end)
        for name in ("bee", "human", "mixed")
    }


def _poca_prepare_parallel_max_agents(optimizer, groupmate_counts) -> None:
    """Advance POCA's running max-agent normalizer before parallel critic branches."""

    import numpy as np
    from mlagents.torch_utils import torch

    body = getattr(getattr(optimizer, "critic", None), "network_body", None)
    current = getattr(body, "_current_max_agents", None)
    if current is None:
        return
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    batch_max = 1 + (int(counts.max()) if counts.size else 0)
    with torch.no_grad():
        # The maximum is a host scalar. Pass it as a kernel argument
        # instead of allocating and synchronously uploading a CUDA tensor
        # after the critic forward has already queued its work.
        current.clamp_min_(batch_max)


def _poca_dual_options_compatible():
    opts = _POCA_OPTIMIZATIONS
    return (
        opts.stream_shards == 1
        and not opts.critic_baseline_overlap
        and not opts.minibatch_prefetch
    )


def _poca_release_dual_graphs(optimizer, device=None, *, synchronized=False):
    """Retire graph-owned storage only at a completed shard boundary."""
    states = getattr(optimizer, "_bees_dual_graphs", None)
    if not states:
        return False
    from mlagents.torch_utils import torch

    keys = tuple(states) if device is None else (device.index,)
    released = False
    for key in keys:
        state = states.get(key)
        if state is None:
            continue
        if state.get("graph") is not None:
            # Graph private allocations cannot be freed while replay or the
            # authoritative optimizer is still using their gradient storage.
            if not synchronized:
                torch.cuda.synchronize(key)
            released = True
        states.pop(key)
    return released


def _poca_graph_candidate_ready(state, signature):
    """Identify a recurring layout without requiring consecutive matches.

    At most sixteen minibatches' signatures are examined before abandoning
    discovery for this frozen update. A chosen layout owns one capture
    stream and at most one graph; other layouts remain eager.
    """
    attempts = state.get("discovery_attempts", 0)
    if attempts >= 16:
        return False, True
    state["discovery_attempts"] = attempts + 1
    candidate = state.get("candidate_signature")
    if candidate is not None:
        return signature == candidate, False
    seen = state.setdefault("candidate_layouts", [])
    if signature in seen:
        state["candidate_signature"] = signature
        state.pop("candidate_layouts", None)
        return True, False
    seen.append(signature)
    return False, False


def _poca_publish_graph_gradients(gradients, *, owned_buffers=None):
    """Expose eager-owned gradients, never graph-private storage.

    The captured backward returns explicit gradient tensors. Reduction,
    Adam, and intervening eager minibatches must not mutate or take
    ownership of the storage used by the next replay.
    """
    from mlagents.torch_utils import torch

    # autograd.grad returns the raw derivative, which may have a different
    # dense stride order from the parameter. AccumulateGrad normally enforces
    # the parameter's gradient layout contract; clone() preserves the source
    # order instead. Fused Adam requires matching parameter/gradient/moment
    # layouts. Copy into parameter-shaped storage, not derivative-shaped
    # storage, while keeping graph-private outputs completely independent.
    from collections import defaultdict

    with torch.no_grad():
        copies = defaultdict(lambda: ([], []))
        for parameter, grad in gradients:
            if grad is None:
                parameter.grad = None
                continue
            if (grad.shape != parameter.shape or grad.dtype != parameter.dtype
                    or grad.device != parameter.device or grad.layout != parameter.layout):
                raise RuntimeError(
                    "Captured PPO gradient does not match parameter: "
                    f"gradient={grad.shape}/{grad.dtype}/{grad.device}/{grad.layout}, "
                    f"parameter={parameter.shape}/{parameter.dtype}/{parameter.device}/{parameter.layout}"
                )
            owned = None if owned_buffers is None else owned_buffers.get(id(parameter))
            if owned is None:
                owned = torch.empty_like(parameter, memory_format=torch.preserve_format)
                if owned_buffers is not None:
                    owned_buffers[id(parameter)] = owned
            if owned.layout == torch.strided:
                targets, sources = copies[(owned.device, owned.dtype)]
                targets.append(owned)
                sources.append(grad)
            else:
                owned.copy_(grad)
            parameter.grad = owned
        for targets, sources in copies.values():
            torch._foreach_copy_(targets, sources)


def _poca_graph_layout_workspace_admitted(optimizer, device, shape):
    """Recheck physical VRAM only once per compatible update envelope.

    A retained graph may miss many shuffled layouts. The full frozen
    update already bounds their workspace, so repeated blocking HIP
    memory queries only serialize the optimizer with its own kernels.
    """
    from mlagents.torch_utils import torch

    index = device.index if hasattr(device, "index") else device
    if index is None:
        index = torch.cuda.current_device()
    index = int(index)
    admissions = getattr(_POCA_UPDATE_CACHE_STATE, "graph_layout_admissions", None)
    cached = None if admissions is None else admissions.get(index)
    if (cached is not None and _poca_workspace_covers(cached[0], shape)
            # A new graph pool can change VRAM residency mid-update. The
            # allocator counter is host-side; only growth needs another HIP
            # free-memory query.
            and torch.cuda.memory_reserved(index) <= cached[2]):
        return cached[1]

    envelope = getattr(_POCA_UPDATE_CACHE_STATE, "graph_layout_envelope", None)
    if envelope is None or not _poca_workspace_covers(envelope, shape):
        envelope = shape
    free, total = torch.cuda.mem_get_info(index)
    reserve, comparable = _poca_workspace_reserve(
        getattr(optimizer, "_bees_single_device_workspace", None), envelope, total)
    admitted = bool(comparable and free >= reserve)
    if admissions is not None:
        admissions[index] = (envelope, admitted, torch.cuda.memory_reserved(index))
    return admitted


def _poca_skip_dual_graph_layout(optimizer, device, counts, slot_limits, batch_rows):
    _POCA_TIMING_STATE.graph_layout_skips = int(
        getattr(_POCA_TIMING_STATE, "graph_layout_skips", 0)) + 1
    # Keep the captured layout for later compatible minibatches only if
    # the measured eager workspace still fits beside its private pool.
    if device.index == 0:
        from mlagents.torch_utils import torch
        shape = _poca_workspace_shape(
            {"groupmate_counts":counts,"slot_limits":slot_limits},batch_rows)
        if not _poca_graph_layout_workspace_admitted(optimizer,device,shape):
            _poca_release_dual_graphs(optimizer,device)
            optimizer._bees_dual_graphs[device.index] = {"disabled":True}


def _poca_device_shard_graph(optimizer, device, live, tensors, modules, counts, execute, *,
                             allow_capture=True, replay_only=False, bucket_key=None):
    """Capture one device-local forward/backward, never the optimizer step.

    The caller serializes graph setup across devices and holds both GPU
    leases. Replay uses stable device-local input and parameter storage.
    Layouts that change execution or gradient participation remain eager.
    Return (outputs, captured_gradients). The secondary reduction reads its
    graph derivatives directly; only authoritative Adam needs owned grads.
    """
    from mlagents.torch_utils import torch

    if _POCA_OPTIMIZATIONS.graph_eager_diagnostic:
        from bees_hub_live_metrics import record_kernel_dispatch
        record_kernel_dispatch("graph_shaped_eager", device)
        return execute(_poca_materialize_graph_inputs(live)), None
    states = getattr(optimizer, "_bees_dual_graphs", None)
    if states is None:
        states = optimizer._bees_dual_graphs = {}
    state = states.setdefault(device.index, {})
    if state.get("disabled"):
        return None
    leaves = []
    parameters = tuple(t for t in tensors.values() if t.requires_grad)
    signature = (
        _poca_graph_inputs_layout(live, leaves),
        tuple((name, id(tensor), tensor.data_ptr(), tuple(tensor.shape),
               tuple(tensor.stride()), tensor.dtype, tensor.device,
               tensor.requires_grad) for name, tensor in sorted(tensors.items())),
        tuple(module.training for module in modules.modules()),
    )
    if state.get("graph") is not None:
        if state["signature"][1:] != signature[1:]:
            # A changed replica or parameter address can never replay the
            # old capture. Drop it before discovering a new layout.
            _poca_release_dual_graphs(optimizer, device)
            return None
        if state["signature"] != signature:
            _poca_skip_dual_graph_layout(optimizer,device,counts,
                                         live["slot_limits"],live["args"][0][0].shape[0])
            return None
        _poca_copy_full_cuda_graph_inputs(state["inputs"], leaves)
        state["graph"].replay()
        if device.index == 0:
            _poca_publish_graph_gradients(state["gradients"],
                                          owned_buffers=state.setdefault("owned_gradients", {}))
        state["used_in_update"] = True
        _POCA_TIMING_STATE.graph_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_replays", 0)
        ) + 1
        _POCA_TIMING_STATE.dual_graph_replays = int(
            getattr(_POCA_TIMING_STATE, "dual_graph_replays", 0)
        ) + 1
        return state["outputs"], (state["gradients"] if device.index == 1 else None)

    if replay_only:
        return None
    ready, exhausted = _poca_graph_candidate_ready(state, signature)
    if exhausted:
        states[device.index] = {"disabled": True}
        return None
    if not ready or not allow_capture:
        return None

    if "warm_active" not in state:
        state["signature"] = signature
        live = _poca_materialize_graph_inputs(live)
        stream = torch.cuda.Stream(device=device)
        stream.wait_stream(torch.cuda.current_stream(device))
        with torch.cuda.stream(stream):
            outputs = execute(live)
        # This is the real minibatch backward, not an extra optimizer
        # step. Order the consumer and transfer allocator ownership just
        # as in the single-device graph warmup. A producer synchronization
        # alone does not protect its gradients from reuse while Adam or
        # secondary gradient packing is still reading them.
        consumer = torch.cuda.current_stream(device)
        consumer.wait_stream(stream)
        for parameter in parameters:
            if parameter.grad is not None:
                parameter.grad.record_stream(consumer)
        for output in outputs:
            output.record_stream(consumer)
        state["stream"] = stream
        state["warm_active"] = tuple(id(p) for p in parameters if p.grad is not None)
        _POCA_TIMING_STATE.graph_warmups = int(
            getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
        ) + 1
        return outputs, None

    # The measured full-minibatch eager workspace is a conservative bound
    # for either shard. Require spare physical VRAM in addition to the
    # graph-owned input buffers and the inference owner's reserve.
    shape = _poca_workspace_shape({
        "groupmate_counts": counts, "slot_limits": live["slot_limits"],
    }, live["args"][0][0].shape[0])
    free, total = torch.cuda.mem_get_info(device.index)
    reserve, comparable = _poca_workspace_reserve(
        getattr(optimizer, "_bees_single_device_workspace", None), shape, total
    )
    static_bytes = sum(t.numel() * t.element_size() for t in leaves)
    inference_reserve = (
        getattr(optimizer, "_bees_secondary_inference_reserve", 0)
        if device.index == 1 else 0
    )
    budget = getattr(optimizer, "_bees_secondary_budget", total) if device.index == 1 else total
    required = reserve + static_bytes
    if comparable and free < required + inference_reserve:
        # Warmup may have left reusable eager blocks in the allocator.
        # Trim only for this capture attempt, under the device leases.
        torch.cuda.empty_cache()
        free, _ = torch.cuda.mem_get_info(device.index)
    if (
        not comparable
        or free < required + inference_reserve
        or torch.cuda.memory_allocated(device.index) + required > budget
    ):
        states[device.index] = {"disabled": True}
        _POCA_TIMING_STATE.graph_memory_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_memory_skips", 0)
        ) + 1
        return None

    # No other device submission is allowed while capturing. The two
    # independent graphs replay asynchronously on their respective streams.
    torch.cuda.synchronize(0)
    torch.cuda.synchronize(1)
    static = _poca_materialize_graph_inputs(live,own=True)
    for parameter in parameters:
        parameter.grad = None
    graph = torch.cuda.CUDAGraph()
    gradients = []

    def captured_backward(objective):
        gradients.extend(zip(parameters, torch.autograd.grad(
            objective, parameters, allow_unused=True)))

    with torch.cuda.graph(graph, stream=state["stream"], capture_error_mode="thread_local"):
        outputs = execute(static, backward=captured_backward)
    active = tuple(id(p) for p, grad in gradients if grad is not None)
    if active != state["warm_active"]:
        states[device.index] = {"disabled": True}
        return None
    # Authoritative Adam mutates its own layout-correct gradients. The
    # secondary graph has no optimizer and its derivatives are read only
    # by the immediate gradient-pack operation on the same stream.
    graph.replay()
    if device.index == 0:
        _poca_publish_graph_gradients(gradients,
                                      owned_buffers=state.setdefault("owned_gradients", {}))
    static_leaves = []
    _poca_graph_inputs_layout(static, static_leaves)
    state.update(
        graph=graph, static=static, inputs=static_leaves, outputs=outputs,
        gradients=tuple(gradients),
        used_in_update=True,
        capture_bucket=bucket_key,
    )
    _POCA_TIMING_STATE.graph_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_captures", 0)
    ) + 1
    _POCA_TIMING_STATE.dual_graph_captures = int(
        getattr(_POCA_TIMING_STATE, "dual_graph_captures", 0)
    ) + 1
    return outputs, (state["gradients"] if device.index == 1 else None)


def _poca_dual_device_forward(
    optimizer, current_obs, actions, act_masks, groupmate_obs, groupmate_actions, cached, share,
    *, forward_source=None, secondary_rows=None, shard_loss=None, shard_targets=None,
    value_executor=None, value_plans=None, group_action_arrays=None,
    shared_group_fixed=None,
):
    """Two device-local shards of one logical minibatch.

    When supplied, shard_loss uses the full minibatch's denominators and
    returns detached loss contributions after local backward. Otherwise
    join differentiable outputs for the existing full-batch loss or values.
    Only the authoritative optimizer ever advances parameters.
    """
    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction
    from mlagents.trainers.torch_entities.action_log_probs import ActionLogProbs
    from bees_mlagents_structured_policy import (
        set_training_faction_rows, reset_training_faction_rows,
        set_training_packed_entity_plan, reset_training_packed_entity_plan,
    )

    primary = current_obs[0].device if forward_source is None else torch.device("cuda",0)
    secondary = torch.device("cuda", 1)
    size = int(current_obs[0].shape[0]) if forward_source is None else len(cached["groupmate_counts"])
    rows = secondary_rows if secondary_rows is not None else max(1,min(size-1,size*share//100))
    split = size - rows
    if primary != torch.device("cuda", 0) or not 0 < rows < size:
        raise RuntimeError("Invalid two-device PPO minibatch placement.")

    class Shard(torch.nn.Module):
        def __init__(self, actor, critic):
            super().__init__()
            if actor is not None:
                self.actor = actor
            self.critic = critic

        def forward(self, observations, action, masks, group, group_actions, actor_plan=None):
            token = set_training_packed_entity_plan(actor_plan, observations[0])
            try:
                actor = (_poca_actor_stats(self.actor, observations, action, masks=masks,
                                              memories=[], sequence_length=1)
                         if action is not None else None)
                # The tensor-owned plan is also valid for the critic's focal
                # observation, but never for its unrelated merged group rows.
                values, _ = self.critic.critic_pass(
                    [observations] + group, memories=[], sequence_length=1)
                baselines = None
                if group_actions is not None:
                    if _poca_shared_duel_value(self.critic, group, group_actions):
                        baselines = values
                    else:
                        baselines, _ = self.critic.baseline(
                            observations, (group, group_actions), memories=[], sequence_length=1)
                return (None if actor is None else actor["log_probs"],
                        None if actor is None else actor["entropy"], values, baselines)
            finally:
                reset_training_packed_entity_plan(token)

    # Reuse both module structures. Their constructors must not close over
    # a minibatch's actions: that would pin its input tensors indefinitely.
    import copy
    actor = optimizer.policy.actor if actions is not None else None
    replica_key = (id(actor) if actor is not None else None, id(optimizer.critic))
    replicas = getattr(optimizer, "_bees_secondary_modules", None)
    if replicas is None:
        replicas = optimizer._bees_secondary_modules = {}
    modules = replicas.get(replica_key)
    if modules is None:
        shard = Shard(actor, optimizer.critic)
        memo = {id(t): t for t in (*shard.parameters(), *shard.buffers())}
        modules = replicas[replica_key] = (shard, copy.deepcopy(shard, memo))
    shard, replica = modules
    # Both critic passes see the same set of present agents. Advance the
    # shared normalization maximum using the complete logical minibatch,
    # exactly once before either shard evaluates it.
    body = optimizer.critic.network_body
    prepared = {}
    executor = value_executor if value_executor is not None else getattr(
        _POCA_UPDATE_CACHE_STATE, "dual_executor", None)
    prefetched_plans = (value_plans if value_plans is not None else
                        getattr(_POCA_UPDATE_CACHE_STATE, "dual_prefetched_plans", None))
    from bees_poca_device_exchange import (
        DeviceExchange, transfer_immutable_tensors, transfer_readonly_tensors,
    )
    # Functional-call replicas have separate Python structures but stable
    # device-local tensor storage. Refresh their weights independently of
    # wide observation packing whenever both shards will train.
    for source_module, target_module in zip(shard.modules(), replica.modules()):
        target_module.training = source_module.training
    exchange = getattr(optimizer, "_bees_secondary_exchange", None)
    if exchange is None:
        exchange = optimizer._bees_secondary_exchange = DeviceExchange()
    state = pairs = None
    transfer_streams = None
    known_maximum = None
    value_only = actions is None and not torch.is_grad_enabled()
    if ((shard_loss is not None or value_only)
            and forward_source is not None and cached is not None
            and forward_source[0].get("_bees_first_scalars_present",False)):
        from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
        if type(body) is MultiAgentNetworkBody:
            # These exact group counts were verified against the complete
            # immutable lookup. No actual focal/group observation is NaN
            # in its first scalar. Padded groups alone are masked.
            known_maximum = int(cached["groupmate_counts"].max())+1
    if known_maximum is not None:
        # One shared running maximum for the logical minibatch, before
        # the replica pack. Its fallback evaluates these same rows.
        with torch.no_grad():
            body._current_max_agents.clamp_min_(known_maximum)

    owner_grad = torch.is_grad_enabled()
    owner_inference = torch.is_inference_mode_enabled()
    if executor is not None and forward_source is not None:
        transfer_streams = getattr(optimizer,"_bees_replica_transfer_streams",None)
        if transfer_streams is None:
            transfer_streams = (torch.cuda.Stream(device=primary),
                                torch.cuda.Stream(device=secondary))
            optimizer._bees_replica_transfer_streams = transfer_streams
        pcopy,scopy = transfer_streams
        pcopy.wait_stream(torch.cuda.current_stream(primary))
        scopy.wait_stream(torch.cuda.current_stream(secondary))

    def refresh_replica(source_ready=None):
        nonlocal state,pairs
        if transfer_streams is None:
            return
        pcopy,scopy = transfer_streams
        deferred = () if known_maximum is not None else ("critic.network_body._current_max_agents",)
        # This runs on the existing secondary submission lane. The
        # non-peer ROCm D2H fence no longer precedes primary preparation.
        with torch.inference_mode(owner_inference),torch.set_grad_enabled(owner_grad):
            with torch.cuda.stream(pcopy),torch.cuda.stream(scopy),torch.cuda.device(secondary):
                state,pairs = exchange.state(shard,secondary,defer_names=deferred,
                                             source_ready=source_ready)

    def finish_replica_transfer():
        if transfer_streams is not None:
            pcopy,scopy = transfer_streams
            torch.cuda.current_stream(primary).wait_stream(pcopy)
            torch.cuda.current_stream(secondary).wait_stream(scopy)

    graph_states = getattr(optimizer, "_bees_dual_graphs", {})
    # Capture policy belongs to the owner update, not the thread-local
    # state of the persistent secondary submission worker.
    replay_only = getattr(_POCA_UPDATE_CACHE_STATE,"graph_replay_only",False)
    graph_setup_possible = (
        not replay_only and shard_loss is not None and _POCA_OPTIMIZATIONS.cuda_graphs
        and any(not graph_states.get(index, {}).get("disabled")
                and graph_states.get(index, {}).get("graph") is None
                and graph_states.get(index, {}).get("candidate_signature") is not None
                for index in (0, 1))
    )

    independent_preparation = (known_maximum is not None
                               and transfer_streams is not None and not graph_setup_possible)

    def prepare_shard(start,end,device,stream):
        source,indices = forward_source
        with torch.no_grad(),torch.cuda.stream(stream),torch.cuda.device(device),torch.device(device):
            if actions is not None or source.get("_dual_focal_presence") is not None:
                result = _poca_dual_forward_inputs(source,indices[start:end],device,
                    None if prefetched_plans is None else prefetched_plans[int(start!=0)])
            else:
                focal,groups = _poca_select_forward_observations(source,indices[start:end],device)
                result = (focal,groups,None,None)
            maximum = None
            if known_maximum is None:
                focal,groups = result[:2]
                mask = body._get_masks_from_nans([focal]+groups)
                maximum = torch.sum(1-mask,dim=1).max()
            return result,maximum

    def prepare_inputs():
        with torch.no_grad():
            if forward_source is None:
                mask = body._get_masks_from_nans([current_obs]+groupmate_obs)
                maximum = transfer_tensor(torch.sum(1-mask,dim=1).max(),
                    body._current_max_agents.device,dtype=body._current_max_agents.dtype)
            else:
                primary_stream = torch.cuda.current_stream(primary)
                secondary_stream = torch.cuda.current_stream(secondary)

                def prepare_secondary():
                    with torch.inference_mode(owner_inference):
                        refresh_replica()
                        return prepare_shard(split,size,secondary,secondary_stream)

                if executor is None:
                    prepared[split],right_max = prepare_secondary()
                    prepared[0],left_max = prepare_shard(0,split,primary,primary_stream)
                else:
                    # Submit the replica copy and secondary preparation
                    # together while the primary constructs its inputs.
                    future = executor.submit(prepare_secondary)
                    try:
                        prepared[0],left_max = prepare_shard(0,split,primary,primary_stream)
                    except BaseException:
                        try:
                            future.result()
                        except BaseException:
                            pass
                        raise
                    prepared[split],right_max = future.result()
                if known_maximum is not None:
                    return
                maximum = torch.maximum(
                    transfer_tensor(left_max,body._current_max_agents.device,
                                    dtype=body._current_max_agents.dtype),
                    transfer_tensor(right_max,body._current_max_agents.device,
                                    dtype=body._current_max_agents.dtype))
            body._current_max_agents.copy_(torch.maximum(body._current_max_agents,maximum))

    try:
        if not independent_preparation:
            prepare_inputs()
            finish_replica_transfer()
        if state is not None and known_maximum is None:
            # Uncertified observations retain the exact device-side mask
            # reduction and the post-reduction scalar refresh.
            with torch.no_grad():
                maximum_replica = state["critic.network_body._current_max_agents"]
                copy_tensor(maximum_replica,body._current_max_agents,non_blocking=True)
                exchange.transferred_bytes += maximum_replica.numel()*maximum_replica.element_size()
    except BaseException:
        if transfer_streams is not None:
            for stream in transfer_streams:
                stream.synchronize()
        raise

    valid_rows = _POCA_GROUP_BATCH_STATE.valid_rows
    encoded_cache = _POCA_GROUP_BATCH_STATE.encoded_cache
    frozen = getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False)
    # Trajectory value/bootstrap evaluation runs on the trainer thread,
    # which need not have entered a policy-loss scope yet.
    dimension_mask = getattr(_POLICY_DIMENSION_MASK_STATE, "mask", None)
    faction_rows = None if cached is None else cached["faction_rows"]
    from bees_mlagents_structured_policy import set_training_slot_limits, reset_training_slot_limits
    slot_limits = None if cached is None else cached.get("slot_limits")
    timings = {}
    packed_secondary_gradients = None
    secondary_losses_on_primary = None
    exchange_stream = None
    # Sample real device work without adding a device synchronization.
    # Only PPO uses the timing model; no-grad value work has different costs.
    sample_timing = (
        actions is not None and cached is not None
        and getattr(optimizer,"_bees_dual_timing",None) is None
        and getattr(_POCA_UPDATE_CACHE_STATE,"dual_minibatches",0)%8 == 0
    )

    def move_value_outputs(output):
        # Preserve the shared duel value/baseline identity. Move immutable
        # reward heads together, on the caller's destination stream.
        shared = output[3] is output[2]
        heads = [(index, name, value)
                 for index in ((2,) if shared else (2, 3))
                 if output[index] is not None
                 for name, value in output[index].items()]
        received = transfer_readonly_tensors(
            [value for _, _, value in heads], primary)
        values = {}
        baselines = values if shared else None if output[3] is None else {}
        for (index, name, _), value in zip(heads, received):
            (values if index == 2 else baselines)[name] = value
        return output[0], output[1], values, baselines

    def run(start, end, device, secondary_shard, replica=None, replica_state=None):
        nonlocal packed_secondary_gradients, secondary_losses_on_primary

        def move(value):
            return transfer_tensor(value[start:end], device, non_blocking=True)

        def move_action(value):
            return AgentAction(
                None if value.continuous_tensor is None else move(value.continuous_tensor),
                None if value.discrete_list is None else [move(t) for t in value.discrete_list],
            )

        # Explicit device context also covers vendor operations that allocate
        # implicit tensors. All per-minibatch metadata must refer to this shard.
        with torch.cuda.device(device), torch.device(device):
            local_fixed = None
            if secondary_shard and actions is not None and forward_source is not None:
                fixed_source = forward_source[0].get("_dual_fixed_cache")
                if fixed_source is None:
                    fixed_source = forward_source[0].get("_cpu_fixed_source")
                if fixed_source is None and cached.get("fixed_rows") is not None:
                    fixed_source = _poca_fixed_source(forward_source[0])
                if fixed_source is not None:
                    local_fixed = _select_poca_update_tensor_cache(
                        fixed_source,forward_source[1][start:end],device_override=device,
                        non_blocking=True,defer_observations=True,
                        defer_group_actions=cached.get("group_actions_deferred",False))
            _POCA_GROUP_BATCH_STATE.valid_rows = (
                [_poca_remap_rows(rows,start,end) for rows in valid_rows]
                if forward_source is None and valid_rows is not None else None)
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            _POCA_GROUP_BATCH_STATE.freeze_max_agents = True
            _POLICY_DIMENSION_MASK_STATE.mask = (
                local_fixed["dimension_mask"] if local_fixed is not None
                and local_fixed["dimension_mask"] is not None else
                None if dimension_mask is None else move(dimension_mask))
            faction = set_training_faction_rows(_poca_shard_faction_rows(faction_rows, start, end))
            packed = set_training_packed_entity_plan(None)
            slots = set_training_slot_limits(slot_limits)
            # Shard-specific cache metadata must never refer to a full batch.
            prior_dedup = getattr(_POCA_GROUP_BATCH_STATE, "dedup_plan", None)
            prior_graph = getattr(_POCA_GROUP_BATCH_STATE, "graph_plan", None)
            _POCA_GROUP_BATCH_STATE.dedup_plan = None
            _POCA_GROUP_BATCH_STATE.graph_plan = None
            try:
                actor_plan = dedup = None
                if forward_source is None:
                    focal = [move(t) for t in current_obs]
                    groups = [[move(t) for t in member] for member in groupmate_obs]
                else:
                    focal,groups,actor_plan,dedup = prepared.pop(start)
                    _POCA_GROUP_BATCH_STATE.dedup_plan = dedup
                    rows = None if dedup is None else dedup.get("valid_rows")
                    _POCA_GROUP_BATCH_STATE.valid_rows = (
                        rows if rows is not None else
                        _poca_groupmate_valid_row_indices(cached["groupmate_counts"][start:end]))
                if shared_group_fixed is not None:
                    # Each critic shard consumes the global FIFO indices
                    # from the same immutable PPO action table. Do not
                    # construct a cohort-wide intermediate action tensor.
                    fixed = (forward_source[0].get("_cpu_group_fixed",shared_group_fixed)
                             if device.index == 1 else shared_group_fixed)
                    selected_actions,packed_actions = _poca_shared_group_actions(
                        fixed,forward_source[1][start:end],len(groups),device)
                    if dedup is not None:
                        dedup["trajectory_action_tensors"] = packed_actions
                elif cached is not None and cached.get("group_actions_deferred"):
                    # The complete minibatch never expands its indexed group
                    # actions on GPU 0. Each shard reads only its own members
                    # from the same immutable table, using local residency
                    # or the authoritative CPU source when available.
                    fixed = forward_source[0]
                    if secondary_shard:
                        fixed = fixed.get("_dual_fixed_cache") or fixed.get("_cpu_fixed_source") or fixed
                    selected_actions,packed_actions = _poca_shared_group_actions(
                        fixed,forward_source[1][start:end],len(groups),device)
                    if dedup is not None:
                        dedup["trajectory_action_tensors"] = packed_actions
                elif (local_fixed is not None and local_fixed.get("packed_group_actions") is not None):
                    packed_actions = tuple(t[:len(groups)] for t in local_fixed["packed_group_actions"])
                    selected_actions = local_fixed["groupmate_actions"][:len(groups)]
                    if dedup is not None:
                        dedup["trajectory_action_tensors"] = packed_actions
                elif local_fixed is not None:
                    selected_actions = local_fixed["groupmate_actions"][:len(groups)]
                elif (actions is not None and cached is not None
                      and cached.get("packed_group_actions") is not None):
                    packed_actions = tuple(transfer_immutable_tensors(
                        (t[:len(groups),start:end],device) for t in cached["packed_group_actions"]))
                    selected_actions = _poca_group_action_views(packed_actions)
                    if dedup is not None:
                        dedup["trajectory_action_tensors"] = packed_actions
                else:
                    selected_actions = (_poca_group_actions_from_arrays(
                        group_action_arrays,device=device,start=start,stop=end,maximum=len(groups))
                        if group_action_arrays is not None else
                        None if groupmate_actions is None else
                        [move_action(a) for a in groupmate_actions[:len(groups)]])
                args = (focal,
                        local_fixed["actions"] if local_fixed is not None else
                        None if actions is None else move_action(actions),
                        local_fixed["action_masks"] if local_fixed is not None else
                        None if act_masks is None else move(act_masks),groups,
                        selected_actions,actor_plan)
                if sample_timing:
                    event_start = torch.cuda.Event(enable_timing=True)
                    event_end = torch.cuda.Event(enable_timing=True)
                    event_start.record()
                targets = None if shard_loss is None else shard_targets(start,end,device,local_fixed)

                def forward(args):
                    if secondary_shard:
                        return torch.func.functional_call(replica, replica_state, args, strict=True)
                    return shard(*args)

                output = captured_gradients = None
                graph_state = getattr(optimizer, "_bees_dual_graphs", {}).get(device.index, {})
                if (targets is not None and _POCA_OPTIMIZATIONS.cuda_graphs
                        and not graph_state.get("disabled")
                        and (not replay_only or graph_state.get("graph") is not None)):
                    # The graph owns every changing tensor and every Python
                    # branch decision. Use finite, bucketed group padding or
                    # gather from the true deduplicated encoding.
                    counts = cached["groupmate_counts"][start:end]
                    dedup = getattr(_POCA_GROUP_BATCH_STATE, "dedup_plan", None)
                    quantum = _poca_graph_entity_quantum(focal[0].shape[0])
                    if focal[0].shape[0]>=2048:
                        quantum *= 2
                    bucket_key = _poca_graph_bucket_key(
                        focal[0],counts,len(groups),args[5],dedup,quantum,
                        POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS)
                    if (graph_state.get("graph") is not None and bucket_key is not None
                            and graph_state.get("capture_bucket") is not None
                            and graph_state["capture_bucket"]!=bucket_key):
                        _poca_skip_dual_graph_layout(optimizer,device,counts,
                                                    slot_limits,focal[0].shape[0])
                    else:
                        graph_plan, _ = _poca_build_group_cuda_graph_plan(
                            counts, len(groups), focal[0], dedup
                        )
                        if graph_plan is not None:
                            graph_dedup = _poca_graph_bucket_dedup(
                                dedup,quantum,defer_device=device,group_plan=graph_plan)
                            graph_actions = (None if graph_dedup is not None
                                             and graph_dedup.get("trajectory_action_tensors") is not None
                                             else args[4])
                            graph_args = (*args[:4],graph_actions,
                                          _poca_graph_bucket_packed_plan(args[5], quantum,defer_device=device))
                            live = _poca_place_graph_inputs({
                                "args": graph_args, "targets": targets,
                                "dimension_mask": _POLICY_DIMENSION_MASK_STATE.mask,
                                "group_plan": graph_plan, "dedup_plan": graph_dedup,
                                "slot_limits": dict(slot_limits or {}),
                            }, device)
                            module = replica if secondary_shard else shard
                            tensors = replica_state if secondary_shard else dict(
                                (*shard.named_parameters(), *shard.named_buffers())
                            )

                            def execute(inputs, backward=None):
                                _POCA_GROUP_BATCH_STATE.graph_plan = inputs["group_plan"]
                                _POCA_GROUP_BATCH_STATE.dedup_plan = inputs["dedup_plan"]
                                _POCA_GROUP_BATCH_STATE.encoded_cache = {}
                                _POLICY_DIMENSION_MASK_STATE.mask = inputs["dimension_mask"]
                                try:
                                    graph_args = inputs["args"]
                                    graph_dedup = inputs["dedup_plan"]
                                    if graph_dedup is not None and graph_dedup.get("trajectory_action_tensors") is not None:
                                        graph_args = (*graph_args[:4],
                                                      _poca_group_action_views(graph_dedup["trajectory_action_tensors"]),
                                                      graph_args[5])
                                    return shard_loss(forward(graph_args), inputs["targets"],
                                                      backward=backward)
                                finally:
                                    _POCA_GROUP_BATCH_STATE.graph_plan = None
                                    _POCA_GROUP_BATCH_STATE.dedup_plan = dedup
                                    _POCA_GROUP_BATCH_STATE.encoded_cache = {}
                                    _POLICY_DIMENSION_MASK_STATE.mask = live["dimension_mask"]

                            graph_result = _poca_device_shard_graph(
                                optimizer, device, live, tensors, module, counts, execute,
                                allow_capture=(executor is None or graph_setup_possible),
                                replay_only=replay_only,bucket_key=bucket_key,
                            )
                            if graph_result is not None:
                                output,captured_gradients = graph_result
                        else:
                            # A plan that cannot be safely bucketed remains
                            # eager. Release its graph pool rather than assume
                            # the workspace bound covers this unsupported plan.
                            _poca_release_dual_graphs(optimizer, device)
                            states = getattr(optimizer, "_bees_dual_graphs", None)
                            if states is None:
                                states = optimizer._bees_dual_graphs = {}
                            states[device.index] = {"disabled": True}
                if output is None:
                    output = forward(args)
                    if targets is not None:
                        output = shard_loss(output, targets)
                if sample_timing:
                    event_end.record()
                    estimated = cached.get("row_work")
                    work = float((cached["groupmate_counts"][start:end]+1).sum()
                                 if estimated is None else estimated[start:end].sum())
                    timings[secondary_shard] = (work,event_start,event_end)
                if secondary_shard and targets is not None:
                    # Local backward is complete on this submission stream.
                    # Queue the coalescing kernel now, rather than after
                    # both shards have finished submitting their backwards.
                    if exchange_stream is None:
                        packed_secondary_gradients = exchange.pack_gradients(
                            pairs,captured_gradients=captured_gradients)
                    else:
                        losses = torch.stack(output)
                        packets,loss_group = exchange.pack_gradients(
                            pairs,losses=losses,loss_destination=primary,
                            captured_gradients=captured_gradients)
                        # Return both immutable results on the independent
                        # reduction stream. Compatible loss statistics
                        # occupy the tail of an existing gradient packet.
                        with torch.cuda.stream(exchange_stream):
                            requests = [(source, destination)
                                        for destination, source, _ in packets]
                            if loss_group is None:
                                requests.append((losses, primary))
                            received_packets = transfer_immutable_tensors(requests)
                            packed_secondary_gradients = []
                            for index,(destination,_,entries) in enumerate(packets):
                                received = received_packets[index]
                                if index==loss_group:
                                    count = sum(length for _,length in entries)
                                    secondary_losses_on_primary = received[count:]
                                    received = received[:count]
                                packed_secondary_gradients.append((destination,received,entries))
                            if loss_group is None:
                                secondary_losses_on_primary = received_packets[-1]
                return output
            finally:
                _POCA_GROUP_BATCH_STATE.dedup_plan = prior_dedup
                _POCA_GROUP_BATCH_STATE.graph_plan = prior_graph
                if secondary_shard:
                    # The persistent submission thread must not retain an
                    # autograd graph or temporary GPU buffers between steps.
                    _POCA_GROUP_BATCH_STATE.valid_rows = None
                    _POCA_GROUP_BATCH_STATE.encoded_cache = None
                    _POCA_GROUP_BATCH_STATE.freeze_max_agents = False
                    _POLICY_DIMENSION_MASK_STATE.mask = None
                reset_training_slot_limits(slots)
                reset_training_packed_entity_plan(packed)
                reset_training_faction_rows(faction)

    try:
        # functional_call temporarily substitutes registered parameters/buffers.
        # Never perform that substitution on modules used by the primary shard.
        # Copy module structure once, sharing original tensor objects only as
        # inert placeholders; the actual secondary forward uses fresh replicas.
        if state is None and not independent_preparation:
            with torch.cuda.device(secondary):
                state,pairs = exchange.state(shard,secondary)
        if pairs:
            _POCA_UPDATE_CACHE_STATE.secondary_gradients = (pairs, None)

        if executor is None or graph_setup_possible:
            # Only discovery/warmup/capture require serialized submissions.
            # A captured graph either replays or runs eager on a mismatch;
            # it cannot recapture in this invocation. Once both shards
            # are captured or disabled, submit their work independently.
            right = run(split, size, secondary, True, replica, state)
            left = run(0, split, primary, False)
        else:
            grad_enabled = torch.is_grad_enabled()
            inference_mode = torch.is_inference_mode_enabled()
            primary_stream = torch.cuda.current_stream(primary)
            secondary_stream = torch.cuda.current_stream(secondary)
            if shard_loss is not None or value_only:
                # Never overlap extra stream submissions with graph capture.
                # At this point both shards have captured or disabled graphs.
                exchange_stream = getattr(optimizer, "_bees_gradient_exchange_stream", None)
                if exchange_stream is None:
                    exchange_stream = torch.cuda.Stream(device=primary)
                    optimizer._bees_gradient_exchange_stream = exchange_stream
                # Secondary action/target slices originate on the primary.
                # Fence only their producers, not the primary forward or
                # backward that is about to be submitted concurrently.
                if shard_loss is not None:
                    exchange_stream.wait_stream(primary_stream)

            counter_names = ("graph_replays","dual_graph_replays",
                             "graph_layout_skips","graph_memory_skips")
            source_ready = None
            if independent_preparation:
                from concurrent.futures import Future
                source_ready = Future()

            def submit_secondary():
                # Autograd/inference modes, streams and structured metadata
                # are thread-local. Adopt the owning update's exact context.
                # Graph counters also live on this persistent thread; return
                # only this invocation's increment to the owning PPO update.
                before = tuple(int(getattr(_POCA_TIMING_STATE, name, 0))
                               for name in counter_names)
                with torch.inference_mode(inference_mode), torch.set_grad_enabled(grad_enabled):
                    with torch.cuda.stream(exchange_stream or primary_stream), torch.cuda.stream(secondary_stream):
                        if independent_preparation:
                            pcopy,scopy = transfer_streams

                            def publish_snapshot():
                                # Same-device event, recorded after all
                                # parameter reads and before host staging.
                                event = torch.cuda.Event()
                                event.record(pcopy)
                                source_ready.set_result(event)
                            refresh_replica(publish_snapshot)
                            prepared[split],_ = prepare_shard(split,size,secondary,secondary_stream)
                            secondary_stream.wait_stream(scopy)
                        output = run(split,size,secondary,True,replica,state)
                        if value_only:
                            output = move_value_outputs(output)
                increments = tuple(int(getattr(_POCA_TIMING_STATE, name, 0)) - count
                                   for name, count in zip(counter_names, before))
                return output, increments

            future = executor.submit(submit_secondary)
            if source_ready is not None:
                def retire_snapshot(completed):
                    # Covers cancellation and errors even before the
                    # secondary worker enters its CUDA stream contexts.
                    if not source_ready.done():
                        try:
                            completed.result()
                        except BaseException as exc:
                            source_ready.set_exception(exc)
                        else:
                            source_ready.set_exception(RuntimeError("Replica snapshot was not published."))
                future.add_done_callback(retire_snapshot)
            try:
                if independent_preparation:
                    prepared[0],_ = prepare_shard(0,split,primary,primary_stream)
                    # Wait for event publication, not DMA completion. The
                    # primary's own stream orders its forward after the
                    # authoritative snapshot while GPU 1 continues loading.
                    primary_stream.wait_event(source_ready.result())
                left = run(0,split,primary,False)
            except BaseException:
                # Do not release the GPU lease or start an OOM fallback while
                # another thread is still submitting work to the old graph.
                try:
                    future.result()
                except BaseException:
                    pass
                raise
            right, counter_increments = future.result()
            for name, count in zip(counter_names, counter_increments):
                setattr(_POCA_TIMING_STATE, name,
                        int(getattr(_POCA_TIMING_STATE, name, 0)) + count)
        if sample_timing:
            optimizer._bees_dual_timing = (timings[False],timings[True])

        if shard_loss is not None:
            if exchange_stream is not None:
                # Wait only at the reduction boundary. Record the consumer
                # stream so temporary destination storage cannot be recycled
                # while authoritative gradients or loss statistics use it.
                consumer = torch.cuda.current_stream(primary)
                consumer.wait_stream(exchange_stream)
                for _, packed, _ in packed_secondary_gradients:
                    packed.record_stream(consumer)
                secondary_losses_on_primary.record_stream(consumer)
                right = secondary_losses_on_primary.unbind(0)
            else:
                # Serialized graph setup also returns one packed loss vector,
                # not a separate non-peer host transfer for every scalar.
                right = transfer_tensor(torch.stack(right),primary,non_blocking=True).unbind(0)
            _POCA_UPDATE_CACHE_STATE.secondary_gradients = (pairs, packed_secondary_gradients)
            # Contributions to one objective, never independently normalized.
            return tuple(a+b for a,b in zip(left,right))

        shared_duel_outputs = (value_only
                               and left[3] is left[2] and right[3] is right[2])
        if value_only:
            if exchange_stream is None:
                right = move_value_outputs(right)
            else:
                # The secondary worker returned immutable heads on an
                # independent destination stream while GPU 0 evaluated
                # its own shard. Join only at the actual consumer.
                consumer = torch.cuda.current_stream(primary)
                consumer.wait_stream(exchange_stream)
                for heads in ((right[2],) if right[3] is right[2] else right[2:4]):
                    if heads is not None:
                        for value in heads.values():
                            value.record_stream(consumer)

        def join(a, b):
            if a is None and b is None:
                return None
            if a is None or b is None:
                raise RuntimeError("POCA shard output schema differs.")
            return torch.cat((a, transfer_tensor(b, primary, non_blocking=True)), dim=0)

        def join_list(a, b):
            if a is None and b is None:
                return None
            if a is None or b is None or len(a) != len(b):
                raise RuntimeError("POCA shard action schema differs.")
            return [join(x, y) for x, y in zip(a, b)]

        probs = None if left[0] is None else ActionLogProbs(
            join(left[0].continuous_tensor, right[0].continuous_tensor),
            join_list(left[0].discrete_list, right[0].discrete_list),
            join_list(left[0].all_discrete_list, right[0].all_discrete_list),
        )
        values = {name: join(value, right[2][name]) for name, value in left[2].items()}
        baselines = (values if shared_duel_outputs else None if left[3] is None else
                     {name: join(value, right[3][name]) for name, value in left[3].items()})
        return probs, join(left[1], right[1]), values, baselines
    except BaseException:
        # OOM fallback must not race an in-flight peer copy or release a
        # device lease while the exchange stream still has outstanding work.
        if exchange_stream is not None:
            exchange_stream.synchronize()
        if independent_preparation:
            for stream in transfer_streams:
                stream.synchronize()
        raise
    finally:
        _POCA_GROUP_BATCH_STATE.valid_rows = valid_rows
        _POCA_GROUP_BATCH_STATE.encoded_cache = encoded_cache
        _POCA_GROUP_BATCH_STATE.freeze_max_agents = frozen
        _POLICY_DIMENSION_MASK_STATE.mask = dimension_mask


def _poca_balanced_share(optimizer, limit):
    from bees_poca_device_exchange import WorkBalance

    balance = getattr(optimizer,"_bees_work_balance",None)
    if balance is None:
        balance = optimizer._bees_work_balance = WorkBalance()
    timing = getattr(optimizer,"_bees_dual_timing",None)
    if timing is not None:
        try:
            if all(end.query() for _,_,end in timing):
                (left,ls,le),(right,rs,re) = timing
                balance.observe(left,right,ls.elapsed_time(le)/1000,re.elapsed_time(re)/1000)
                optimizer._bees_dual_timing = None
        except RuntimeError:
            # Timing is observational, not part of training correctness.
            optimizer._bees_dual_timing = None
    return balance.share(limit)


def _poca_secondary_retry_ready(optimizer):
    return time.monotonic() >= getattr(optimizer, "_bees_dual_retry_at", 0.0)


def _poca_note_secondary_oom(optimizer):
    """Both value and optimizer paths call this while owning the GPU lease."""
    failures = getattr(optimizer, "_bees_dual_oom_streak", 0) + 1
    delay = 30 * 2**min(failures-1, 3)
    optimizer._bees_dual_oom_streak = failures
    optimizer._bees_dual_retry_at = time.monotonic() + delay
    print(f"[Bees PPO] dual forward OOM; retry borrowed GPU after {delay}s",
          flush=True)


def _poca_secondary_memory_admitted(optimizer, shape, input_bytes):
    """Admit borrowed work using the inference owner's measured memory demand.

    The caller owns the secondary GPU slot. Unknown or stale inference
    memory evidence never grants a learner allocation.
    """
    import json
    from pathlib import Path
    from mlagents.torch_utils import torch
    from bees_hub_live_metrics import ROOT_ENV, JOB_ENV

    # No inference allocations can enter the device during this bounded
    # lease. Reuse an admitted workspace for equal or smaller minibatches,
    # rather than synchronizing HIP and rereading telemetry on every one.
    lease = getattr(_POCA_UPDATE_CACHE_STATE, "dual_lease", None)
    if lease is not None and lease.guard is not None:
        admitted = lease.memory_admission
        if (admitted is not None
                and _poca_workspace_covers(admitted[0], shape)
                and input_bytes <= admitted[1]
                # Graph captures may have grown the learner allocator after
                # the last minibatch. This host-side counter keeps the lease
                # cache conservative without another blocking HIP free query.
                and torch.cuda.memory_allocated(1) + admitted[3] <= admitted[2]
                and torch.cuda.memory_reserved(1) <= admitted[4]):
            return True
        lease.memory_admission = None

    def reject():
        # Unknown headroom cannot authorize idle residency. The caller
        # already owns the secondary lease, so unused blocks can be returned.
        if _poca_discard_idle_storage(optimizer,1):
            with torch.cuda.device(1):
                torch.cuda.empty_cache()
        return False

    root, job = os.environ.get(ROOT_ENV), os.environ.get(JOB_ENV)
    if not root or not job:
        return reject()
    try:
        path = Path(root) / "inference-live.json"
        if path.stat().st_size > 8192:
            return reject()
        inference = json.loads(path.read_text())
        peak = inference["gpu_allocator_peak_bytes"]
        resident = inference["gpu_allocator_reserved_bytes"]
        if (inference["job_id"] != job or inference["schema_version"] != 1
                or not 0 <= time.monotonic()-inference["sampled_monotonic"] <= 15
                or inference["unmanaged_gpu_provider"]
                or type(peak) is not int or peak <= 0
                or type(resident) is not int or resident < 0):
            return reject()
    except (OSError, ValueError, TypeError, KeyError):
        return reject()

    free, total = torch.cuda.mem_get_info(1)
    if peak > total or resident > total:
        return reject()
    # Keep the measured inference working set plus growth headroom available.
    # Already resident inference memory is included in the driver's used
    # bytes, so reserve only the additional demand, not the whole working set.
    inference_reserve = max(2*1024**3, peak//2) + max(0, peak-resident)
    allocated = torch.cuda.memory_allocated(1)
    reserved = torch.cuda.memory_reserved(1)
    budget = min(total, max(0, free+reserved-inference_reserve))
    # The single-device workspace is the reference, not a previous reduced
    # primary shard. Require comparable shapes and use its conservative peak.
    workspace = getattr(optimizer, "_bees_single_device_workspace", None)
    _, comparable = _poca_workspace_reserve(workspace, shape, total)
    if not comparable:
        return reject()
    model_bytes = getattr(optimizer, "_bees_secondary_model_bytes", None)
    if model_bytes is None:
        model_bytes = sum(p.numel()*p.element_size()
                          for module in (optimizer.policy.actor, optimizer.critic)
                          for p in module.parameters())
        optimizer._bees_secondary_model_bytes = model_bytes
    request_bytes = int(1.5*workspace["peak_extra_bytes"]) + 3*model_bytes + input_bytes
    if allocated+request_bytes > budget or free < inference_reserve:
        # Idle observation storage is optional. Release it before reducing
        # useful compute or asking inference to surrender any headroom.
        _poca_discard_idle_storage(optimizer,1)
        allocated = torch.cuda.memory_allocated(1)
    if (free<inference_reserve or reserved>budget) and reserved>allocated:
        with torch.cuda.device(1):
            torch.cuda.empty_cache()
        free,_ = torch.cuda.mem_get_info(1)
        reserved = torch.cuda.memory_reserved(1)
        budget = min(total,max(0,free+reserved-inference_reserve))
    if allocated+request_bytes>budget:
        return False
    previous = getattr(optimizer, "_bees_secondary_budget", None)
    if previous != budget:
        # PyTorch 2.8's native caching allocator calls SetDevice(1)
        # without restoring the caller's current device. The primary
        # learner must remain on its authoritative device after admission,
        # including rejected/retired secondary work and value-only calls.
        with torch.cuda.device(1):
            torch.cuda.set_per_process_memory_fraction(budget/total, 1)
        optimizer._bees_secondary_budget = budget
    optimizer._bees_secondary_inference_reserve = inference_reserve
    if lease is not None and lease.guard is not None:
        lease.memory_admission = (dict(shape), input_bytes, budget, request_bytes,
                                  torch.cuda.memory_reserved(1))
    return True

def _poca_try_dual_values(optimizer, buffer, observations_cpu, group_actions, counts, slot_limits,
                          *, packed_groups=None, primary_observations=None, compact_source=None,
                          forward_plans=None,group_action_arrays=None,
                          shared_indices=None,shared_fixed=None):
    """Gather and evaluate no-grad value/bootstrap shards on their own devices."""
    import numpy as np
    from mlagents.torch_utils import default_device, torch
    from mlagents.trainers.trajectory import GroupObsUtil
    from bees_hub_live_metrics import (
        secondary_learner_share, try_gpu_slot, record_secondary_value_batch,
    )
    from bees_poca_device_exchange import secondary_row_count

    share = secondary_learner_share()
    size = len(counts) if compact_source is not None else int(observations_cpu[0].shape[0])
    if (not share or not _poca_secondary_retry_ready(optimizer)
            or counts is None or size < 2 or default_device().type != "cuda"
            or not torch.cuda.is_available() or torch.cuda.device_count()!=2
            or torch.cuda.current_device()!=0 or optimizer.policy.use_recurrent
            or getattr(optimizer,"_bees_factorized_poca",False)
            or not isinstance(optimizer.critic,torch.nn.Module)
            or not hasattr(getattr(optimizer.critic,"network_body",None),"_current_max_agents")):
        return None
    if (shared_indices is not None and
            (shared_fixed is None or
             (compact_source["current_obs"][0].device.type!="cpu"
              and "_cpu_group_source" not in compact_source))):
        # A resident shared input needs its exact CPU alias for the
        # borrowed GPU. Never route its observation or action rows through
        # the primary device merely because placement changed.
        return None
    indices = (np.arange(size,dtype=np.int64) if shared_indices is None else shared_indices)
    rows = secondary_row_count(counts,share)
    with try_gpu_slot(os.environ.get("BEES_SECONDARY_LEARNER_GPU_LOCK"),1) as admitted:
        if not admitted:
            return None
        while rows:
            shape = {"batch_size":rows,"max_groupmates":int(counts[-rows:].max()),
                     "slot_limits":dict(slot_limits or {})}
            input_bytes = rows*(1+shape["max_groupmates"])*(BEES_OBSERVATION_SIZE*8+4096)
            if _poca_secondary_memory_admitted(optimizer,shape,input_bytes):
                break
            rows //= 2
        if not rows:
            return None
        if compact_source is not None:
            source = compact_source
        else:
            source = {
                "current_obs": observations_cpu,
                "groupmate_obs": packed_groups if packed_groups is not None else _PocaRaggedGroupObs(
                    tuple(buffer[GroupObsUtil.get_name_at(i)] for i in range(len(observations_cpu)))),
                "groupmate_counts": counts,
            }
        if (compact_source is None and primary_observations is not None
                and primary_observations.device == torch.device("cuda", 0)
                and primary_observations.dtype == observations_cpu[0].dtype
                and primary_observations.shape == observations_cpu[0].shape
                and len(observations_cpu) == 1):
            # The normalizer already uploaded the original raw focal rows.
            # Reuse that device-local allocation for the primary shard, while
            # retaining the CPU source for direct upload to GPU 1 (no peer copy).
            source = {**source, "current_obs": [primary_observations],
                      "_cpu_group_source": source}
        metadata = {"groupmate_counts": counts, "faction_rows": None, "slot_limits": slot_limits}
        try:
            def evaluate(executor=None):
                return _poca_dual_device_forward(
                    optimizer, [], None, None, [], group_actions, metadata, share,
                    forward_source=(source, indices),
                    secondary_rows=rows, value_executor=executor,
                    group_action_arrays=group_action_arrays,shared_group_fixed=shared_fixed,
                    value_plans=(forward_plans["dual"] if forward_plans is not None
                                 and rows==forward_plans["secondary_rows"] else None))
            # PPO owns its executor only for the optimizer loop. Large
            # trajectory value batches also benefit from independent device
            # submissions, but must join both threads before releasing the
            # borrowed GPU slot or attempting the single-device fallback.
            if (rows >= 128 and size-rows >= 128 and _poca_cpu_resources()[0] >= 4
                    and getattr(_POCA_UPDATE_CACHE_STATE, "dual_executor", None) is None):
                from bees_runtime_capacity import PocaExecutor
                with PocaExecutor("secondary") as executor:
                    _, _, values, baselines = evaluate(executor)
            else:
                _, _, values, baselines = evaluate()
        except torch.cuda.OutOfMemoryError:
            _poca_note_secondary_oom(optimizer)
        else:
            record_secondary_value_batch(rows)
            return values,baselines
        # No optimizer work occurred; restore the ordinary value evaluation
        # after releasing failed temporary allocations.
        torch.cuda.synchronize(1)
        torch.cuda.empty_cache()
    return None


def _poca_parallel_forward(
    optimizer,
    current_obs,
    actions,
    act_masks,
    groupmate_obs,
    groupmate_actions,
    memories,
    value_memories,
    baseline_memories,
    cached,
):
    """Run one logical minibatch on independent CUDA streams without extra Adam steps."""

    # The factorized critic deliberately keeps value/baseline focal and group
    # features in one per-minibatch cache. Its compact group tensors also contain
    # only real rows, so they are not sliceable by dense minibatch ranges. The
    # legacy stream-shard/critic-overlap experiment therefore cannot preserve
    # factorized critic semantics. Fall back to the normal sequential forward
    # rather than racing the shared cache or slicing compact rows incorrectly.
    if getattr(optimizer, "_bees_factorized_poca", False):
        return None

    opts = _POCA_OPTIMIZATIONS
    if opts.stream_shards <= 1 and not opts.critic_baseline_overlap:
        return None

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.action_log_probs import ActionLogProbs
    from bees_mlagents_structured_policy import (
        reset_training_faction_rows,
        set_training_faction_rows,
    )

    if (
        cached is None
        or not torch.cuda.is_available()
        or current_obs[0].device.type != "cuda"
        or memories
        or value_memories
        or baseline_memories
    ):
        return None

    batch_size = int(current_obs[0].shape[0])
    shard_count = min(int(opts.stream_shards), batch_size)
    if shard_count <= 0:
        return None

    ranges = []
    for shard in range(shard_count):
        start = (batch_size * shard) // shard_count
        end = (batch_size * (shard + 1)) // shard_count
        if end > start:
            ranges.append((start, end))
    if not ranges:
        return None

    overlap = bool(opts.critic_baseline_overlap)
    streams_per_shard = 3 if overlap else 1
    streams = _poca_cuda_streams(len(ranges) * streams_per_shard)
    if len(streams) != len(ranges) * streams_per_shard:
        return None

    full_valid_rows = getattr(_POCA_GROUP_BATCH_STATE, "valid_rows", None)
    full_encoded_cache = getattr(_POCA_GROUP_BATCH_STATE, "encoded_cache", None)
    full_dimension_mask = getattr(_POLICY_DIMENSION_MASK_STATE, "mask", None)
    full_freeze = bool(
        getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False)
    )
    faction_rows = cached.get("faction_rows")
    groupmate_counts = cached.get("groupmate_counts", ())
    _poca_prepare_parallel_max_agents(optimizer, groupmate_counts)

    default_stream = torch.cuda.current_stream()
    span_marker = _poca_cuda_timing_begin("parallel_forward")
    submit_started = time.perf_counter()

    actor_outputs = []
    value_outputs = []
    baseline_outputs = []

    def shard_obs(values, start, end):
        return [tensor[start:end] for tensor in values]

    def shard_group_obs(values, start, end):
        return [
            [tensor[start:end] for tensor in member]
            for member in values
        ]

    def shard_group_actions(values, start, end):
        return [value.slice(start, end) for value in values]

    def install_shard_context(start, end, encoded_cache, *, actor=False):
        if full_valid_rows is None:
            _POCA_GROUP_BATCH_STATE.valid_rows = None
        else:
            _POCA_GROUP_BATCH_STATE.valid_rows = [
                _poca_remap_rows(rows, start, end)
                for rows in full_valid_rows
            ]
        _POCA_GROUP_BATCH_STATE.encoded_cache = encoded_cache
        _POCA_GROUP_BATCH_STATE.freeze_max_agents = True
        if actor and full_dimension_mask is not None:
            _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask[start:end]
        return set_training_faction_rows(
            _poca_shard_faction_rows(faction_rows, start, end)
        )

    try:
        for shard_index, (start, end) in enumerate(ranges):
            obs = shard_obs(current_obs, start, end)
            group_obs = shard_group_obs(groupmate_obs, start, end)
            shard_actions = actions.slice(start, end)
            shard_masks = act_masks[start:end]
            shard_group_act = shard_group_actions(
                groupmate_actions,
                start,
                end,
            )

            if overlap:
                actor_stream = streams[shard_index * 3]
                critic_stream = streams[shard_index * 3 + 1]
                baseline_stream = streams[shard_index * 3 + 2]

                with torch.cuda.stream(actor_stream):
                    actor_stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        {},
                        actor=True,
                    )
                    try:
                        actor_marker = _poca_cuda_timing_begin(
                            "actor_get_stats"
                        )
                        actor_output = _poca_actor_stats(optimizer.policy.actor,
                            obs,
                            shard_actions,
                            masks=shard_masks,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(actor_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                        _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask
                    actor_outputs.append(actor_output)

                with torch.cuda.stream(critic_stream):
                    critic_stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        {},
                    )
                    try:
                        critic_marker = _poca_cuda_timing_begin("critic_pass")
                        values, _ = optimizer.critic.critic_pass(
                            [obs] + group_obs,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(critic_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                    value_outputs.append(values)

                with torch.cuda.stream(baseline_stream):
                    baseline_stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        {},
                    )
                    try:
                        baseline_marker = _poca_cuda_timing_begin("baseline")
                        if _poca_shared_duel_value(optimizer.critic, group_obs, shard_group_act):
                            baselines = values
                        else:
                            baselines, _ = optimizer.critic.baseline(
                                obs,
                                (group_obs, shard_group_act),
                                memories=[],
                                sequence_length=optimizer.policy.sequence_length,
                            )
                        _poca_cuda_timing_end(baseline_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                    baseline_outputs.append(baselines)
            else:
                stream = streams[shard_index]
                encoded_cache = {}
                with torch.cuda.stream(stream):
                    stream.wait_stream(default_stream)
                    faction_token = install_shard_context(
                        start,
                        end,
                        encoded_cache,
                        actor=True,
                    )
                    try:
                        actor_marker = _poca_cuda_timing_begin(
                            "actor_get_stats"
                        )
                        actor_output = _poca_actor_stats(optimizer.policy.actor,
                            obs,
                            shard_actions,
                            masks=shard_masks,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(actor_marker)
                        _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask

                        critic_marker = _poca_cuda_timing_begin("critic_pass")
                        values, _ = optimizer.critic.critic_pass(
                            [obs] + group_obs,
                            memories=[],
                            sequence_length=optimizer.policy.sequence_length,
                        )
                        _poca_cuda_timing_end(critic_marker)

                        baseline_marker = _poca_cuda_timing_begin("baseline")
                        if _poca_shared_duel_value(optimizer.critic, group_obs, shard_group_act):
                            baselines = values
                        else:
                            baselines, _ = optimizer.critic.baseline(
                                obs,
                                (group_obs, shard_group_act),
                                memories=[],
                                sequence_length=optimizer.policy.sequence_length,
                            )
                        _poca_cuda_timing_end(baseline_marker)
                    finally:
                        reset_training_faction_rows(faction_token)
                    actor_outputs.append(actor_output)
                    value_outputs.append(values)
                    baseline_outputs.append(baselines)

        _poca_record_timing(
            "parallel_forward_submit",
            time.perf_counter() - submit_started,
        )
        join_started = time.perf_counter()
        for stream in streams:
            default_stream.wait_stream(stream)
        _poca_cuda_timing_end(span_marker)
        _poca_record_timing(
            "parallel_forward_join",
            time.perf_counter() - join_started,
        )
        _POCA_TIMING_STATE.parallel_streams = streams

        def cat_optional(values):
            non_null = [value for value in values if value is not None]
            return torch.cat(non_null, dim=0) if non_null else None

        log_probs = ActionLogProbs(
            cat_optional(
                [output["log_probs"].continuous_tensor for output in actor_outputs]
            ),
            (
                [
                    torch.cat(parts, dim=0)
                    for parts in zip(
                        *[
                            output["log_probs"].discrete_list
                            for output in actor_outputs
                        ]
                    )
                ]
                if actor_outputs
                and actor_outputs[0]["log_probs"].discrete_list is not None
                else None
            ),
            (
                [
                    torch.cat(parts, dim=0)
                    for parts in zip(
                        *[
                            output["log_probs"].all_discrete_list
                            for output in actor_outputs
                        ]
                    )
                ]
                if actor_outputs
                and actor_outputs[0]["log_probs"].all_discrete_list is not None
                else None
            ),
        )
        entropy = torch.cat(
            [output["entropy"] for output in actor_outputs],
            dim=0,
        )
        values = {
            name: torch.cat(
                [output[name] for output in value_outputs],
                dim=0,
            )
            for name in value_outputs[0]
        }
        baselines = {
            name: torch.cat(
                [output[name] for output in baseline_outputs],
                dim=0,
            )
            for name in baseline_outputs[0]
        }
        return log_probs, entropy, values, baselines
    finally:
        _POCA_GROUP_BATCH_STATE.valid_rows = full_valid_rows
        _POCA_GROUP_BATCH_STATE.encoded_cache = full_encoded_cache
        _POCA_GROUP_BATCH_STATE.freeze_max_agents = full_freeze
        _POLICY_DIMENSION_MASK_STATE.mask = full_dimension_mask




class _PocaCpuMinibatchPreparer:
    """Prepare and pin CPU minibatches concurrently; CUDA stays on its default stream."""

    def __init__(self, cache):
        from bees_runtime_capacity import PocaExecutor
        from mlagents.torch_utils import default_device, torch

        self.cache = cache
        self.device = default_device()
        self.full_minibatch = bool(
            cache is not None
            and str(cache.get("storage", "cpu")) == "cpu"
        )
        self.group_source = (
            cache
            if self.full_minibatch
            else (
                cache.get("_cpu_group_source")
                if cache is not None
                else None
            )
        )
        logical_cpus, available = _poca_cpu_resources()
        # Each preparation worker can invoke the process-wide intra-op
        # pool. Reserve one such share for the optimizer. At most four
        # full-width selected minibatches may be prepared simultaneously.
        intraop = max(1, torch.get_num_threads())
        self.workers = max(1, min(
            POCA_CPU_PREPARE_MAX_WORKERS,
            logical_cpus // intraop - 1,
            intraop,
        ))
        if available is not None and available < POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES:
            self.workers = 1
        factorized = bool(
            cache is not None
            and cache.get("factorized_group_obs", False)
        )
        self.enabled = bool(
            cache is not None
            and self.group_source is not None
            and (
                factorized
                or (
                    _POCA_OPTIMIZATIONS.effective_sync_cleanup
                    and _POCA_OPTIMIZATIONS.stream_shards == 1
                    and not _POCA_OPTIMIZATIONS.critic_baseline_overlap
                    and not _POCA_OPTIMIZATIONS.minibatch_prefetch
                )
            )
            and self.device.type == "cuda"
            and torch.cuda.is_available()
        )
        self.executor = (
            PocaExecutor()
            if self.enabled
            else None
        )
        self.depth = self.workers if self.enabled else 0

    def submit(self, indices):
        if not self.enabled:
            return None
        import numpy as np

        copied = np.asarray(indices, dtype=np.int64).copy()
        return self.executor.submit(self._prepare, copied)

    def _prepare(self, indices):
        from mlagents.torch_utils import torch

        started = time.perf_counter()
        observation_source = _poca_select_group_prepare_source(
            self.group_source,
            indices,
        )
        selection_seconds = time.perf_counter() - started
        dedup_started = time.perf_counter()
        dedup_plan = _poca_build_observation_dedup_plan(
            observation_source
        )
        dedup_seconds = time.perf_counter() - dedup_started
        packing_started = time.perf_counter()
        selected_slot_limits = (
            _poca_current_obs_slot_limits(
                observation_source["current_obs"]
            )
            if self.cache.get(
                "factorized_group_obs",
                False,
            )
            else None
        )
        effective_slot_limits = (
            selected_slot_limits
            if selected_slot_limits is not None
            else self.cache.get("slot_limits", {})
        )
        packed_entity_plan = _poca_build_packed_entity_plan(
            observation_source["current_obs"],
            effective_slot_limits,
        )
        if dedup_plan is not None:
            dedup_plan["packed_entity_plan"] = (
                _poca_build_packed_entity_plan(
                    dedup_plan["unique_obs"],
                    effective_slot_limits,
                )
            )
        if self.full_minibatch:
            selected = _select_poca_update_tensor_cache(
                self.cache,
                indices,
                device_override=torch.device("cpu"),
                non_blocking=False,
                groupmate_obs_override=[],
            )
            selected["prepared_groupmate_obs"] = (
                observation_source["prepared_groupmate_obs"]
            )
            selected["observation_dedup"] = dedup_plan
            selected["packed_entity_plan"] = packed_entity_plan
            if selected_slot_limits is not None:
                selected["slot_limits"] = selected_slot_limits
        else:
            selected = {
                "prepared_groupmate_obs": (
                    observation_source["prepared_groupmate_obs"]
                ),
                "observation_dedup": dedup_plan,
                "packed_entity_plan": packed_entity_plan,
                "slot_limits": selected_slot_limits,
            }
        packing_seconds = time.perf_counter() - packing_started
        pin_started = time.perf_counter()
        selected = _poca_pin_selected_minibatch(selected)
        pin_seconds = time.perf_counter() - pin_started
        return (
            selected,
            time.perf_counter() - started,
            (selection_seconds, dedup_seconds, packing_seconds, pin_seconds),
        )

    def consume(self, future):
        if future is None:
            return None
        wait_started = time.perf_counter()
        selected, prepare_seconds, stage_seconds = future.result()
        _poca_record_timing(
            "cpu_prepare_wait",
            time.perf_counter() - wait_started,
        )
        _poca_record_timing("cpu_prepare_work", prepare_seconds)
        for name, seconds in zip(
            ("select", "dedup", "packing", "pin"), stage_seconds
        ):
            _poca_record_timing(f"cpu_prepare_{name}", seconds)

        plan = selected.get("observation_dedup")
        if plan is not None:
            _POCA_TIMING_STATE.dedup_input_rows += int(
                plan.get("input_rows", 0)
            )
            _POCA_TIMING_STATE.dedup_unique_rows += int(
                plan.get("unique_rows", 0)
            )

        transfer_started = time.perf_counter()
        marker = _poca_cuda_timing_begin("cpu_prepare_transfer")
        # Resolve the validity-only surface before moving tensors. A successful
        # dedup plan owns the critic's exact observation values; copying the
        # prepared full-width rows too only consumes transfer time and VRAM.
        prepared_group = selected.pop(
            "prepared_groupmate_obs",
            None,
        )
        placeholders = (
            _poca_group_obs_placeholders(
                prepared_group,
                self.device,
                selected.get("observation_dedup"),
            )
            if not self.cache.get("factorized_group_obs", False)
            else None
        )
        selected = _poca_move_selected_minibatch(
            selected,
            self.device,
        )
        if prepared_group is not None:
            if self.cache.get(
                "factorized_group_obs",
                False,
            ):
                selected["groupmate_obs"] = (
                    _poca_transfer_prepared_group_obs_compact(
                        prepared_group,
                        self.device,
                    )
                )
            else:
                selected["groupmate_obs"] = (
                    placeholders
                    if placeholders is not None
                    else _poca_expand_prepared_group_obs(
                        prepared_group,
                        self.device,
                    )
                )
        _poca_cuda_timing_end(marker)
        _poca_record_timing(
            "cpu_prepare_transfer_submit",
            time.perf_counter() - transfer_started,
        )
        return selected

    def close(self):
        if self.executor is not None:
            self.executor.shutdown(wait=True)
            self.executor = None


class _PocaMinibatchPrefetcher:
    """Prepare the next cached minibatch on a worker thread and CUDA copy stream."""

    def __init__(self, cache):
        from bees_runtime_capacity import PocaExecutor
        from mlagents.torch_utils import default_device, torch

        self.cache = cache
        self.device = default_device()
        self.enabled = bool(
            _POCA_OPTIMIZATIONS.minibatch_prefetch
            and self.device.type == "cuda"
            and torch.cuda.is_available()
        )
        self.executor = PocaExecutor("prefetch") if self.enabled else None
        self.stream = torch.cuda.Stream() if self.enabled else None

    def submit(self, indices):
        if not self.enabled:
            return None
        import numpy as np

        copied = np.asarray(indices, dtype=np.int64).copy()
        return self.executor.submit(self._prepare, copied)

    def _prepare(self, indices):
        from mlagents.torch_utils import torch

        with torch.cuda.stream(self.stream):
            start = torch.cuda.Event(enable_timing=True)
            end = torch.cuda.Event(enable_timing=True)
            start.record()
            selected = _select_poca_update_tensor_cache(
                self.cache,
                indices,
                device_override=self.device,
                non_blocking=True,
            )
            end.record()
        # Keep temporary pinned sources alive until all asynchronous copies finish.
        end.synchronize()
        return selected, ("prefetch", start, end)

    def consume(self, future):
        if future is None:
            return None
        wait_started = time.perf_counter()
        selected, marker = future.result()
        _poca_record_timing(
            "prefetch_cpu_wait",
            time.perf_counter() - wait_started,
        )
        events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
        if events is not None:
            events.append(marker)
        return selected

    def close(self):
        if self.executor is not None:
            self.executor.shutdown(wait=True)
            self.executor = None



def _poca_prepare_cuda_capturable_adam(optimizer) -> bool:
    """Keep CUDA Adam step state on-device without resetting optimizer history."""

    from mlagents.torch_utils import torch

    if not isinstance(optimizer, torch.optim.Adam) or not optimizer.param_groups:
        return False

    parameters = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
    ]
    # Frozen ML-Agents export metadata can live on CPU in the same group as
    # the model weights. Adam ignores parameters without gradients, so only
    # parameters that could be stepped constrain CUDA graph eligibility.
    graph_parameters = [
        parameter for parameter in parameters
        if parameter.requires_grad or parameter.grad is not None
    ]
    if not graph_parameters:
        return False
    if not torch.cuda.is_available() or any(
        parameter.device.type != "cuda" for parameter in graph_parameters
    ):
        # A CUDA checkpoint can retain capturable=True in Adam's param groups.
        # CPU Adam cannot use that mode; keep its moments and step counters intact.
        for group in optimizer.param_groups:
            group["capturable"] = False
            for parameter in group["params"]:
                state = optimizer.state.get(parameter)
                if state and torch.is_tensor(state.get("step")):
                    step = state["step"]
                    if step.device != parameter.device:
                        state["step"] = step.to(device=parameter.device)
        optimizer.defaults["capturable"] = False
        optimizer._bees_capturable_adam_prepared = False
        return False

    # PyTorch 2.1.1's foreach Adam reads each CUDA step tensor back to the host
    # twice per parameter when capturable=False. Keeping the step state on CUDA
    # removes those per-parameter synchronization points while leaving Adam's
    # moments, step counts, and parameter-group hyperparameters unchanged.
    for group in optimizer.param_groups:
        group["capturable"] = True
    optimizer.defaults["capturable"] = True

    if getattr(optimizer, "_bees_capturable_adam_prepared", False):
        return True

    for parameter in graph_parameters:
        parameter_state = optimizer.state.get(parameter)
        if not parameter_state:
            continue
        step = parameter_state.get("step")
        if step is None:
            continue
        if torch.is_tensor(step):
            if step.device != parameter.device:
                parameter_state["step"] = step.to(device=parameter.device)
        else:
            parameter_state["step"] = torch.tensor(
                float(step),
                dtype=torch.float,
                device=parameter.device,
            )

    optimizer._bees_capturable_adam_prepared = True
    return True


def _poca_cuda_graph_minibatch_eligible(cached) -> bool:
    """The shared-faction actor has no faction-dependent parameters."""
    if not _POCA_OPTIMIZATIONS.cuda_graphs or cached is None:
        return False
    if "graph_faction_present" in cached:
        return cached["graph_faction_present"]
    rows = cached.get("faction_rows")
    return isinstance(rows, dict) and any(
        len(rows.get(name, ())) for name in ("bee", "human", "mixed")
    )


def _poca_cuda_graph_bucket(value: int, quantum: int, maximum: int) -> int:
    value = max(0, int(value))
    if value == 0:
        return 0
    return min(
        int(maximum),
        ((value + int(quantum) - 1) // int(quantum)) * int(quantum),
    )


def _poca_graph_entity_quantum(batch_size):
    # Keep padding small for diagnostic minibatches and bounded for the
    # normal large PPO batches. The quantum depends only on focal rows.
    return max(8, min(128, 1 << max(0, (max(1, int(batch_size) // 32)).bit_length() - 1)))


def _poca_graph_bucket_packed_plan(plan, quantum, *, batch_size=None, defer_device=None):
    """Capture-stable occupied-slot buffers with inert finite sentinels.

    A wholly absent family stays absent, preserving the optimizer's
    grad=None semantics. A present family keeps at least one sentinel so
    all minibatches in the same bucket execute identical tensor shapes.
    """
    from mlagents.torch_utils import torch
    if plan is None or "full" not in plan:
        return plan
    source = plan["full"]
    names = ("parent", "allies", "enemies", "mining", "map_objects", "collisions")
    if not all(name in source for name in names):
        return plan
    quantum = int(quantum)

    def capacity(count):
        return 0 if count == 0 else ((count + quantum) // quantum) * quantum

    def pad(tensor, size, fill):
        if tensor.numel() == size:
            return tensor
        return torch.cat((tensor, tensor.new_full((size - tensor.numel(),), fill)))

    scope = {"graph_padded": True}
    features = source.get("features")
    feature_sizes = {}
    if features is not None:
        for name in ("fixed", "self_weapons", "faction"):
            feature_sizes[name] = max(len(features[name]),batch_size or 0)
    old_sizes, new_sizes = {}, {}
    for name in names:
        entry = dict(source[name])
        active = entry["active"]
        count = int(active.numel())
        size = capacity(count)
        old_sizes[name], new_sizes[name] = count, size
        entry["active"] = pad(active, size, -1)
        if features is not None:
            value = features[name]
            if len(value) != count:
                raise RuntimeError("Compact graph features do not match occupied slots.")
            feature_sizes[name] = size
        if batch_size is not None:
            entry["batch_size"] = int(batch_size)
        entry["single_occupied"] = False
        segments = entry.pop("attention_segments", None)
        if name != "parent" and segments is not None and count:
            offsets, max_count = segments
            target_rows = entry["batch_size"]
            if (offsets.ndim == 1 and offsets.numel() == source[name]["batch_size"] + 1
                    and target_rows >= source[name]["batch_size"]
                    and 0 < max_count <= entry["slot_count"]):
                # CSR offsets describe real entities only. Appended dummy
                # observations repeat the final offset; trailing entity
                # sentinels are excluded from every row. Bucket the tile
                # size as well so equivalent shapes can replay a graph.
                extra = target_rows + 1 - offsets.numel()
                if extra:
                    offsets = torch.cat((offsets, offsets[-1:].expand(extra)))
                tile = 1 << (int(max_count) - 1).bit_length()
                entry["attention_segments"] = (offsets, tile)
                entry["attention_padding"] = quantum
        scope[name] = entry
    if features is not None:
        # Allocate the final padded feature layouts together. One batched
        # copy and one batched zero replace per-family zero allocations
        # and concatenation launches; unchanged families retain their view.
        from collections import defaultdict
        grouped = defaultdict(list)
        packed = {}
        for name,size in feature_sizes.items():
            value = features[name]
            if size == len(value):
                packed[name] = value
            elif not value.requires_grad and value.device == defer_device:
                packed[name] = _PocaGraphPaddedInput(value,size)
            elif value.requires_grad or value.device.type != "cuda":
                packed[name] = torch.cat((value,value.new_zeros(
                    (size-len(value),*value.shape[1:]))),dim=0)
            else:
                grouped[(value.device,value.dtype)].append((name,value,size))
        with torch.no_grad():
            for entries in grouped.values():
                lengths = [size*math.prod(value.shape[1:]) for _,value,size in entries]
                storage = entries[0][1].new_empty(sum(lengths))
                offset = 0
                prefixes,sources,tails = [],[],[]
                for (name,value,size),length in zip(entries,lengths):
                    destination = storage[offset:offset+length].view(size,*value.shape[1:])
                    packed[name] = destination
                    if len(value):
                        prefixes.append(destination[:len(value)])
                        sources.append(value)
                    tails.append(destination[len(value):])
                    offset += length
                if prefixes:
                    torch._foreach_copy_(prefixes,sources)
                if tails:
                    torch._foreach_zero_(tails)
        scope["features"] = packed
    weapon = source.get("entity_weapon_sets")
    if weapon is not None:
        family_names = ("parent", "allies", "enemies")
        device = weapon["active"].device
        mapped = []
        old_total = sum(old_sizes[name] for name in family_names)
        new_total = sum(new_sizes[name] for name in family_names)
        offset = 0
        sentinel = None
        for name in family_names:
            count = old_sizes[name]
            size = new_sizes[name]
            if count:
                mapped.append(torch.arange(count, dtype=torch.long, device=device) + offset)
                if sentinel is None:
                    sentinel = offset + count
            offset += size
        if sentinel is None or old_total != int(weapon["input_rows"]):
            return plan
        old_to_new = torch.cat(mapped)
        if "unique" not in weapon:
            from bees_mlagents_structured_policy import ENTITY_WEAPON_COUNT
            active = weapon["active"]
            # Non-deduplicated weapons refer to the concatenated entity
            # rows. Remap around each family's inserted graph sentinels.
            remapped = (old_to_new.index_select(0, active // ENTITY_WEAPON_COUNT)
                        * ENTITY_WEAPON_COUNT + active % ENTITY_WEAPON_COUNT)
            scope["entity_weapon_sets"] = {
                "input_rows": new_total,
                "active": pad(remapped, capacity(int(active.numel())), -1),
                "active_padded": True,
            }
        elif weapon["inverse"].numel() == old_total:
            old_to_new = old_to_new.to(weapon["unique"].device)
            unique = old_to_new.index_select(0, weapon["unique"])
            real_unique = int(unique.numel())
            unique = pad(unique, capacity(real_unique), sentinel)
            inverse = weapon["inverse"].new_full((new_total,), real_unique)
            inverse.index_copy_(0, old_to_new.to(inverse.device), weapon["inverse"])
            active = weapon["active"]
            scope["entity_weapon_sets"] = {
                "input_rows": new_total,
                "unique": unique,
                "inverse": inverse,
                "active": pad(active, capacity(int(active.numel())), -1),
                "active_padded": True,
            }
        else:
            # Never substitute a different encoder path for malformed
            # metadata. Keep the original exact plan.
            return plan
    return {"full": scope}


def _poca_graph_bucket_reuse(dedup, quantum, group_plan):
    """Retain exact team/pair reuse as replay-owned tensor indices.

    Repeat a real representative in unused capacity; no logical row
    references it. Use coarse buckets and keep only substantial savings
    after padding. No model state or differentiable tensors are copied.
    """
    import numpy as np
    from mlagents.torch_utils import torch

    batch = dedup["current_inverse"].numel()
    result = {}

    def bucket(count, total):
        # At most two profitable layouts per already admitted graph shape.
        # Derive capacity from static batch/group buckets, never the exact
        # number of representatives in this particular shuffled batch.
        for fraction in (2,3):
            capacity = min(total, ((total*fraction+4*quantum-1)//(4*quantum))*quantum)
            if count<=capacity:
                return capacity
        return total

    def repeat_rows(values, capacity):
        padded = np.empty((capacity,*values.shape[1:]),dtype=np.int64)
        padded[:len(values)] = values
        padded[len(values):] = values[0]
        return torch.from_numpy(padded)

    teams = dedup.get("team_rows")
    if teams is not None:
        representatives,inverse,members = teams
        capacity = bucket(len(representatives),batch)
        if len(representatives) and capacity*4<=batch*3:
            result["graph_team_rows"] = {
                "selected":repeat_rows(representatives,capacity),
                "inverse":torch.from_numpy(inverse),
                "members":repeat_rows(members+1,capacity),
            }

    pairs = dedup.get("group_action_rows")
    packed = dedup.get("trajectory_action_tensors")
    if (pairs is not None and packed and len(packed)==2
            and all(t is not None and t.ndim==3 for t in packed)):
        source,observations,inverse,destinations = pairs
        width = packed[0].shape[0]
        if width and all(t is not None and t.ndim==3 and t.shape[:2]==(width,batch)
                         for t in packed):
            total = (sum(entry["bucket"] for entry in group_plan["positions"])
                     if group_plan is not None else batch*width)
            capacity = bucket(len(source),total)
            if len(source) and capacity*4<=len(destinations)*3:
                # Source is row-major; the original action table is
                # position-major. Restore absent positions to exact zero.
                restore = np.zeros(batch*width,dtype=np.int64)
                restore[destinations] = inverse+1
                result["graph_action_rows"] = {
                    "actions":repeat_rows(source%width*batch+source//width,capacity),
                    "observations":repeat_rows(observations,capacity),
                    "restore":torch.from_numpy(restore),
                }
    return result


def _poca_graph_bucket_dedup(dedup, quantum, *, defer_device=None, group_plan=None):
    """Pad unique critic observations without adding any logical PPO rows."""
    from mlagents.torch_utils import torch
    if dedup is None:
        return None
    unique = dedup["unique_obs"][0]
    count = int(unique.shape[0])
    size = ((count + quantum - 1) // quantum) * quantum
    if size > count:
        unique = (_PocaGraphPaddedInput(unique,size)
                  if not unique.requires_grad and unique.device == defer_device else
                  torch.cat((unique,unique.new_zeros((size-count,*unique.shape[1:]))),dim=0))
    result = {
        "unique_obs": [unique],
        "current_inverse": dedup["current_inverse"],
        "packed_entity_plan": _poca_graph_bucket_packed_plan(
            dedup.get("packed_entity_plan"), quantum, batch_size=size, defer_device=defer_device
        ),
    }
    if dedup.get("trajectory_action_tensors"):
        result["trajectory_action_tensors"] = dedup["trajectory_action_tensors"]
    result.update(_poca_graph_bucket_reuse(dedup,quantum,group_plan))
    return result


def _poca_graph_bucket_key(reference, counts, group_count, packed, dedup,
                           quantum, group_quantum):
    import numpy as np
    counts = np.asarray(counts)
    if counts.ndim!=1 or len(counts)!=reference.shape[0]:
        return None

    def packed_buckets(plan):
        if plan is None or "full" not in plan:
            return None
        def capacity(count):
            return (count//quantum+1)*quantum if count else 0
        return tuple((name,entry.get("slot_count"),capacity(int(entry["active"].numel())),
                      capacity(int(entry["unique"].numel())) if "unique" in entry else None)
                     for name,entry in sorted(plan["full"].items())
                     if isinstance(entry,dict) and "active" in entry)

    return (
        tuple(reference.shape),
        tuple(_poca_cuda_graph_bucket(int(np.count_nonzero(counts>i)),
                                     group_quantum,len(counts)) for i in range(group_count)),
        packed_buckets(packed),
        None if dedup is None else (
            (len(dedup["unique_obs"][0])+quantum-1)//quantum*quantum,
            packed_buckets(dedup.get("packed_entity_plan"))),
    )


def _poca_build_group_cuda_graph_plan(groupmate_counts, group_count, reference, dedup=None,
                                      *, quantum=POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS):
    import numpy as np
    from mlagents.torch_utils import torch

    counts = np.asarray(groupmate_counts, dtype=np.int32)
    batch_size = int(reference.shape[0])
    if counts.ndim != 1 or int(counts.shape[0]) != batch_size:
        return None, None
    if int(group_count) <= 0:
        return {"group_count": 0, "positions": ()}, ()

    mappings = None if dedup is None else dedup.get("group_inverse")
    if dedup is not None and (mappings is None or len(mappings) != int(group_count)):
        return None, None
    positions = []
    signature = []
    valid_rows = None if dedup is None else dedup.get("valid_rows")
    for position in range(int(group_count)):
        rows = (valid_rows[position] if valid_rows is not None else
                np.flatnonzero(counts > position).astype(np.int64,copy=False))
        count = int(rows.size)
        if count <= 0:
            return None, None
        bucket = _poca_cuda_graph_bucket(
            count,
            quantum,
            batch_size,
        )
        # Pad with a real observation. An absent group row contains NaNs;
        # multiplying its encoded value by a zero mask would not erase them.
        padded = np.full(bucket, rows[0], dtype=np.int64)
        padded[:count] = rows
        mask = np.zeros((bucket, 1), dtype=np.float32)
        mask[:count, 0] = 1.0
        entry = {
            "indices": torch.from_numpy(padded),
            "mask": torch.from_numpy(mask).to(dtype=reference.dtype),
            "bucket": bucket,
        }
        if mappings is not None:
            mapping = mappings[position]
            if not isinstance(mapping, torch.Tensor) or mapping.ndim != 1 or mapping.numel() != count:
                return None, None
            mapping = mapping.to(dtype=torch.long)
            entry["dedup_indices"] = (
                mapping if bucket == count else
                torch.cat((mapping, mapping[:1].expand(bucket - count)))
            )
        positions.append(entry)
        signature.append(bucket)
    # The caller places all graph inputs together, including these index
    # leaves. Do not separately upload the group plan before layout admission.
    return {"group_count":int(group_count),"positions":tuple(positions)},tuple(signature)


def _poca_graph_inputs_layout(value, tensors):
    """Describe all graph inputs and enumerate tensor leaves in the same order.

    Capture may reuse data but never a different Python branch/layout.
    Include scalar plan metadata (slot counts, singleton decisions, kernel
    tiles) and all tensor shapes/dtypes; actual indices are copied on replay.
    """
    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction

    if isinstance(value, (torch.Tensor,_PocaGraphPaddedInput)):
        tensors.append(value)
        return ("tensor", tuple(value.shape), value.dtype, value.device)
    if isinstance(value, AgentAction):
        return ("action", _poca_graph_inputs_layout(value.continuous_tensor, tensors),
                _poca_graph_inputs_layout(value.discrete_list, tensors))
    if isinstance(value, dict):
        return ("dict", tuple((key, _poca_graph_inputs_layout(value[key], tensors))
                              for key in sorted(value)))
    if isinstance(value, (list, tuple)):
        return (type(value), tuple(_poca_graph_inputs_layout(item, tensors) for item in value))
    return ("scalar", value)


def _poca_copy_full_cuda_graph_inputs(static_tensors, live_tensors) -> None:
    from collections import defaultdict
    from mlagents.torch_utils import torch

    # The complete structural signature was matched before this call.
    # Coalesce small index/action/target copies by dtype and device.
    buckets = defaultdict(lambda: ([], []))
    zeros = defaultdict(list)
    with torch.no_grad():
        for target, source in zip(static_tensors, live_tensors):
            key = (target.device,target.dtype)
            if isinstance(source,_PocaGraphPaddedInput):
                prefix = source.source
                zeros[key].append(target[len(prefix):])
                target,source = target[:len(prefix)],prefix
            if source.numel():
                destinations, sources = buckets[key]
                destinations.append(target)
                sources.append(source)
        for destinations, sources in buckets.values():
            torch._foreach_copy_(destinations, sources)
        for tails in zeros.values():
            torch._foreach_zero_(tails)


def _poca_materialize_graph_inputs(live, *, own=False):
    """Only admitted captures/warmups allocate padded tensors; replay writes in place."""
    destinations,sources = [],[]
    def allocate(value):
        if isinstance(value,_PocaGraphPaddedInput):
            result = value.source.new_empty(value.shape)
        elif own:
            from mlagents.torch_utils import torch
            result = torch.empty_like(value,memory_format=torch.preserve_format)
        else:
            return value
        destinations.append(result)
        sources.append(value)
        return result
    result = _poca_transform_selected_minibatch(live,allocate)
    _poca_copy_full_cuda_graph_inputs(destinations,sources)
    return result


def _poca_release_full_cuda_graph(optimizer, *, synchronized=False) -> None:
    if optimizer is None:
        return
    state = getattr(optimizer, "_bees_full_cuda_graph_state", None)
    if state is not None and state.get("graph") is not None:
        from mlagents.torch_utils import torch

        # Finish the last use of private graph storage before relinquishing
        # it. Do not keep captured gradients alive through a later eager
        # forward or clear gradients owned by an intervening eager batch.
        if not synchronized:
            torch.cuda.synchronize(state["device"])
    optimizer._bees_full_cuda_graph_state = None
    optimizer._bees_full_cuda_graph_managed = False


def _poca_update_graph_lifetime(poca_optimizer, shape, secondary_share, *, finished=False):
    """Keep compatible captures with bounded idle retention and workspace room.

    The previous update has completed before entry. On a successful exit,
    all borrowed GPU leases and the primary update barrier have completed.
    An idle capture must not starve inference or a larger curriculum batch.
    """
    from mlagents.torch_utils import torch
    from bees_hub_live_metrics import try_gpu_slot, completed_ppo_work

    adam = poca_optimizer.optimizer
    enabled = (_POCA_OPTIMIZATIONS.cuda_graphs and not poca_optimizer.bc_module)
    previous = getattr(poca_optimizer, "_bees_single_device_workspace", None)
    # An unsuccessful full-graph discovery must not pay for padding,
    # allocator trimming and warmup again on every frozen buffer.
    # Retain the existing opt-in policy and let eager PPO run normally
    # between bounded probes. Do not throttle graph-shaped qualification.
    bounded_probe = enabled and not _POCA_OPTIMIZATIONS.graph_eager_diagnostic and not secondary_share
    bounded_dual = enabled and not _POCA_OPTIMIZATIONS.graph_eager_diagnostic and bool(secondary_share)
    update_index = (completed_ppo_work()["completed_ppo_updates"]
                    if bounded_probe or bounded_dual else 0)
    retry_at = getattr(adam, "_bees_full_graph_retry_at", 0)
    if not finished:
        adam._bees_full_cuda_graph_disabled = bounded_probe and update_index < retry_at

    def keep(state, index, mode):
        if not enabled or not mode or not state or state.get("graph") is None:
            return False
        if finished:
            # One atypical frozen batch should not destroy a compatible
            # capture that may recur on the following update. Bound idle
            # retention and keep all existing physical-memory admission.
            state["idle_updates"] = (0 if state.get("used_in_update")
                                     else state.get("idle_updates",0)+1)
            if state["idle_updates"] >= 2:
                return False
        free, total = torch.cuda.mem_get_info(index)
        reserve, comparable = _poca_workspace_reserve(previous, shape, total)
        if index == 1:
            inference = getattr(poca_optimizer, "_bees_secondary_inference_reserve", None)
            budget = getattr(poca_optimizer, "_bees_secondary_budget", None)
            if inference is None or budget is None or torch.cuda.memory_allocated(1) >= budget:
                return False
            reserve += inference
        if not comparable or free < reserve:
            return False
        if not finished:
            state["used_in_update"] = False
        return True

    full = getattr(adam, "_bees_full_cuda_graph_state", None)
    if full is not None and not keep(full, full["device"], not secondary_share):
        if bounded_probe and full.get("graph") is not None:
            # A retired private pool must not be recreated immediately
            # when a varying layout or workspace made it unprofitable.
            adam._bees_full_cuda_graph_disabled = True
        _poca_release_full_cuda_graph(adam, synchronized=finished)
    if (finished and bounded_probe and previous is not None
            and getattr(adam, "_bees_full_cuda_graph_disabled", False)
            and update_index >= retry_at):
        adam._bees_full_graph_retry_at = update_index + 16

    dual = getattr(poca_optimizer, "_bees_dual_graphs", {})
    for index, state in tuple(dual.items()):
        if bounded_dual and state.get("disabled"):
            retry = state.get("retry_at")
            if finished:
                if retry is None:
                    state["retry_at"] = update_index+16
                continue
            if retry is not None and update_index<retry:
                continue
        if keep(state, index, secondary_share):
            continue
        released = _poca_release_dual_graphs(
            poca_optimizer, torch.device("cuda", index), synchronized=finished)
        if bounded_dual and released:
            # Retired graph memory no longer competes with the eager
            # workspace. Permit ordinary lookahead until the next probe.
            dual[index] = {"disabled":True,"retry_at":update_index+16}
        if released and index == 1:
            # The secondary inference process may now own the GPU.
            # Reclaim unused allocator blocks only under its normal lease.
            with try_gpu_slot(os.environ.get("BEES_SECONDARY_LEARNER_GPU_LOCK"), 1) as admitted:
                if admitted:
                    with torch.cuda.device(1):
                        torch.cuda.empty_cache()


def _poca_graph_coefficients(reference, epsilon, beta):
    """Immutable scheduled values shared by graph inputs on each device.

    Round the clipping endpoints on the host as in the scalar reference.
    Copy the four values only when the schedule changes, not per minibatch.
    """
    from mlagents.torch_utils import torch

    key = (reference.device, float(epsilon), float(beta))
    cache = getattr(_POCA_UPDATE_CACHE_STATE, "graph_coefficients", None)
    if cache is None:
        cache = _POCA_UPDATE_CACHE_STATE.graph_coefficients = {}
    if key not in cache:
        cache[key] = reference.new_tensor(
            (1.0-float(epsilon), 1.0+float(epsilon), float(epsilon),
             float(_entropy_loss_scale(beta))), dtype=torch.float32)
    return cache[key]


def _poca_module_storage_signature(*modules):
    """Captured operations must still address the live model and buffers."""
    return tuple(
        (tuple((name, id(t), t.data_ptr(), tuple(t.shape), tuple(t.stride()),
                t.dtype, t.device, t.requires_grad)
               for name, t in (*module.named_parameters(), *module.named_buffers())),
         tuple(m.training for m in module.modules()))
        for module in modules
    )


def _poca_full_cuda_graph_update(
    poca_optimizer,
    *,
    cached,
    current_obs,
    groupmate_obs,
    actions,
    groupmate_actions,
    act_masks,
    returns,
    old_values,
    old_baseline_values,
    old_log_probs,
    loss_masks,
    advantages,
    decay_lr,
    decay_eps,
    decay_bet,
):
    opts = _POCA_OPTIMIZATIONS
    optimizer = poca_optimizer.optimizer
    if not opts.cuda_graphs:
        return None
    graph_eager = opts.graph_eager_diagnostic
    existing_state = getattr(
        optimizer,
        "_bees_full_cuda_graph_state",
        None,
    )
    if (getattr(optimizer, "_bees_full_cuda_graph_disabled", False)
            or (getattr(_POCA_UPDATE_CACHE_STATE,"graph_replay_only",False)
                and (existing_state is None or existing_state.get("graph") is None))):
        optimizer._bees_full_cuda_graph_managed = False
        return None
    optimizer._bees_full_cuda_graph_managed = False

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.utils import ModelUtils
    if (
        cached is None
        or cached.get("observations_deferred")
        or getattr(_POCA_UPDATE_CACHE_STATE, "dual_share", 0)
        or not torch.cuda.is_available()
        or opts.stream_shards != 1
        or opts.critic_baseline_overlap
        or not current_obs
        or current_obs[0].device.type != "cuda"
        or not _poca_cuda_graph_minibatch_eligible(cached)
    ):
        if (
            existing_state is not None
            and existing_state.get("graph") is not None
        ):
            _poca_release_full_cuda_graph(optimizer)
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return None

    dimension_mask = getattr(
        _POLICY_DIMENSION_MASK_STATE,
        "mask",
        None,
    )
    sample_weights = getattr(
        _POLICY_DIMENSION_MASK_STATE,
        "sample_weights",
        None,
    )
    if (
        dimension_mask is None
        or sample_weights is None
        or dimension_mask.device.type != "cuda"
        or sample_weights.device.type != "cuda"
        or dimension_mask.shape != old_log_probs.shape
        or sample_weights.shape != loss_masks.shape
    ):
        if (
            existing_state is not None
            and existing_state.get("graph") is not None
        ):
            _poca_release_full_cuda_graph(optimizer)
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return None

    dedup = cached.get("observation_dedup")
    packed = cached.get("packed_entity_plan")
    # Graph execution cannot read pageable CPU indices during capture.
    # Move only metadata that is not already on this device.
    device = current_obs[0].device
    # At normal PPO batch sizes, a modestly wider bucket absorbs ordinary
    # shuffled fleet variation. Only graph inputs are padded; eager
    # training retains the exact occupied layout.
    batch_rows = int(current_obs[0].shape[0])
    quantum = _poca_graph_entity_quantum(batch_rows)
    if batch_rows >= 8192:
        quantum = 256
    group_quantum = max(POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS,quantum)
    state = getattr(
        optimizer,
        "_bees_full_cuda_graph_state",
        None,
    )
    if state is None:
        state = {
            "graph": None,
            "signature": None,
            "static": None,
            "outputs": None,
            "grads": None,
            "capture_stream": torch.cuda.Stream(),
            "device": device,
            "capture_warmed": False,
            "candidate_signature": None,
        }
        optimizer._bees_full_cuda_graph_state = state
    def skip_layout():
        # A mismatching minibatch must not synchronize the GPU repeatedly.
        shape = _poca_workspace_shape(cached,batch_rows)
        if _poca_graph_layout_workspace_admitted(poca_optimizer,device,shape):
            optimizer._bees_full_cuda_graph_managed = True
        else:
            _poca_release_full_cuda_graph(optimizer)
            optimizer._bees_full_cuda_graph_disabled = True
        _POCA_TIMING_STATE.graph_skips = getattr(_POCA_TIMING_STATE,"graph_skips",0)+1
        _POCA_TIMING_STATE.graph_layout_skips = getattr(_POCA_TIMING_STATE,"graph_layout_skips",0)+1

    bucket_key = None
    if not graph_eager:
        # Reject incompatible buckets before padding/remapping/placing
        # their GPU inputs. The exact signature still controls every replay.
        bucket_key = _poca_graph_bucket_key(
            current_obs[0],cached.get("groupmate_counts"),len(groupmate_obs),
            packed,dedup,quantum,group_quantum)
        if bucket_key is not None:
            if state["graph"] is not None:
                if state.get("capture_bucket")!=bucket_key:
                    skip_layout()
                    return None
            else:
                seen = state.setdefault("discovery_buckets",set())
                attempts = state.get("discovery_attempts",0)
                if attempts>=16:
                    _poca_release_full_cuda_graph(optimizer)
                    optimizer._bees_full_cuda_graph_disabled = True
                    return None
                candidate_bucket = state.get("candidate_bucket")
                if ((candidate_bucket is not None and candidate_bucket!=bucket_key)
                        or bucket_key not in seen):
                    seen.add(bucket_key)
                    state["discovery_attempts"] = attempts+1
                    return None
    packed = _poca_graph_bucket_packed_plan(packed,quantum,defer_device=device)
    if dedup is not None:
        if (len(dedup.get("unique_obs", ())) != 1
                or dedup["current_inverse"].numel() != current_obs[0].shape[0]):
            _poca_release_full_cuda_graph(optimizer)
            return None
    group_plan, group_signature = _poca_build_group_cuda_graph_plan(
        cached.get("groupmate_counts"), len(groupmate_obs), current_obs[0], dedup,
        quantum=group_quantum,
    )
    if (
        group_plan is None
        or group_signature is None
    ):
        if (
            existing_state is not None
            and existing_state.get("graph") is not None
        ):
            _poca_release_full_cuda_graph(optimizer)
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return None

    live = _poca_place_graph_inputs({
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "actions": actions,
        "groupmate_actions": (None if dedup is not None
                              and dedup.get("trajectory_action_tensors")
                              else groupmate_actions),
        "act_masks": act_masks,
        "returns": returns,
        "old_values": old_values,
        "old_baselines": old_baseline_values,
        "old_log_probs": old_log_probs,
        "loss_masks": loss_masks,
        "advantages": advantages,
        "dimension_mask": dimension_mask,
        "sample_weights": sample_weights,
        "coefficients": _poca_graph_coefficients(current_obs[0], decay_eps, decay_bet),
        "group_plan": group_plan,
        "packed_plan": packed,
        "dedup_plan": _poca_graph_bucket_dedup(
            dedup,quantum,defer_device=device,group_plan=group_plan),
    },device)
    live_tensors = []
    signature = (
        _poca_graph_inputs_layout(live, live_tensors),
        tuple(sorted((cached.get("slot_limits") or {}).items())),
        _poca_module_storage_signature(poca_optimizer.policy.actor, poca_optimizer.critic),
    )
    state = optimizer._bees_full_cuda_graph_state

    trainable = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
        if parameter.requires_grad
    ]
    # Capture forward/backward, not Adam. A fresh eager fused Adam step
    # consumes the captured gradients at the currently scheduled rate.
    # No optimizer state address or learning rate is baked into the graph.
    if state["graph"] is not None and state["signature"][-1] != signature[-1]:
        _poca_release_full_cuda_graph(optimizer)
        return None

    if state["graph"] is not None:
        if state["signature"] != signature:
            skip_layout()
            return None
        optimizer._bees_full_cuda_graph_managed = True
        copy_started = time.perf_counter()
        _poca_copy_full_cuda_graph_inputs(state["static_tensors"], live_tensors)
        _poca_record_timing(
            "cuda_graph_input_copy",
            time.perf_counter() - copy_started,
        )
        replay_started = time.perf_counter()
        state["graph"].replay()
        # The single-device graph and eager Adam use the same ordered
        # stream. Reuse independent, parameter-shaped gradient storage;
        # zero_grad(set_to_none=True) only drops the parameter reference.
        _poca_publish_graph_gradients(
            state["grads"], owned_buffers=state.setdefault("owned_gradients", {}))
        state["used_in_update"] = True
        _poca_optimizer_step(optimizer, graph_eligible=False)
        _POCA_TIMING_STATE.graph_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_replays", 0)
        ) + 1
        _POCA_TIMING_STATE.graph_full_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_full_replays", 0)
        ) + 1
        _poca_record_timing(
            "cuda_graph_replay_submit",
            time.perf_counter() - replay_started,
        )
        # All outputs are graph-private scalars overwritten on replay.
        # One stack snapshots them together instead of launching a separate
        # clone for every metric on each minibatch.
        policy_loss, value_loss, baseline_loss, *entropy_stats = torch.stack(
            [value.detach() for value in state["outputs"]]).unbind()
        return {
            "Losses/Policy Loss": torch.abs(policy_loss),
            "Losses/Value Loss": value_loss,
            "Losses/Baseline Loss": baseline_loss,
            **_poca_entropy_stat_dict(entropy_stats),
            "Policy/Learning Rate": decay_lr,
            "Policy/Epsilon": decay_eps,
            **_entropy_coefficient_stats(decay_bet),
        }

    if not graph_eager:
        # Recurring layouts need not appear consecutively. Do not allocate
        # private pools for every distinct packed layout or probe indefinitely.
        # A coarse bucket can recur with different complete layouts (for
        # example weapon reuse and CSR metadata). Choose a candidate only
        # after the exact signature recurs, not just the coarse bucket.
        # Otherwise one rare layout can lock discovery out for the update.
        ready, exhausted = _poca_graph_candidate_ready(state, signature)
        if exhausted:
            _poca_release_full_cuda_graph(optimizer)
            optimizer._bees_full_cuda_graph_disabled = True
            return None
        if not ready:
            return None
        if bucket_key is not None:
            state["candidate_bucket"] = bucket_key
        # Graphs pin private allocations. Account for the newly owned input
        # buffers and a measured, comparable eager workspace, not just a
        # fixed free-memory threshold. Unknown workspace stays eager.
        device_index = current_obs[0].device.index
        if device_index is None:
            device_index = torch.cuda.current_device()
        previous = getattr(poca_optimizer, "_bees_single_device_workspace", None)
        shape = _poca_workspace_shape(cached, int(current_obs[0].shape[0]))
        # Only one optimizer graph should own a private pool. Release the
        # Adam-only graph before asking how much physical memory is available.
        optimizer._bees_cuda_graph_state = None
        if not getattr(optimizer, "_bees_graph_cache_trimmed", False):
            torch.cuda.empty_cache()
            optimizer._bees_graph_cache_trimmed = True
        free_bytes, total_bytes = torch.cuda.mem_get_info(device_index)
        reserve, comparable = _poca_workspace_reserve(previous, shape, total_bytes)
        static_bytes = sum(t.numel() * t.element_size() for t in live_tensors)
        if not comparable or int(free_bytes) < reserve + static_bytes:
            _poca_release_full_cuda_graph(optimizer)
            optimizer._bees_full_cuda_graph_disabled = True
            _POCA_TIMING_STATE.graph_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_skips", 0)
            ) + 1
            _POCA_TIMING_STATE.graph_memory_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_memory_skips", 0)
            ) + 1
            return None

    optimizer._bees_full_cuda_graph_managed = True

    # Do not synthesize zero gradients for inactive parameters. Doing so
    # would change Adam's momentum, step counters, and checkpoint lineage.
    _poca_prepare_cuda_capturable_adam(optimizer)

    # Own the capture's buffers rather than overwriting a minibatch view
    # that might alias the frozen update cache. Warmup needs no private copy.
    static = _poca_materialize_graph_inputs(
        live,own=not (graph_eager or not state["capture_warmed"]))
    previous_group_plan = getattr(
        _POCA_GROUP_BATCH_STATE,
        "graph_plan",
        None,
    )
    previous_cache = getattr(
        _POCA_GROUP_BATCH_STATE,
        "encoded_cache",
        None,
    )
    previous_dedup = getattr(
        _POCA_GROUP_BATCH_STATE,
        "dedup_plan",
        None,
    )
    previous_dimension_mask = dimension_mask
    previous_sample_weights = sample_weights

    def graph_body(backward=None):
        run_out = _poca_actor_stats(poca_optimizer.policy.actor,
            static["current_obs"],
            static["actions"],
            masks=static["act_masks"],
            memories=[],
            sequence_length=poca_optimizer.policy.sequence_length,
        )
        log_probs = run_out["log_probs"].flatten()
        entropy = run_out["entropy"]
        values, _ = poca_optimizer.critic.critic_pass(
            [static["current_obs"]] + static["groupmate_obs"],
            memories=[],
            sequence_length=poca_optimizer.policy.sequence_length,
        )
        group_actions = static["groupmate_actions"]
        if static["dedup_plan"] is not None and static["dedup_plan"].get("trajectory_action_tensors") is not None:
            group_actions = _poca_group_action_views(static["dedup_plan"]["trajectory_action_tensors"])
        if _poca_shared_duel_value(poca_optimizer.critic, static["groupmate_obs"], group_actions):
            baselines = values
        else:
            baselines, _ = poca_optimizer.critic.baseline(
                static["current_obs"],
                (
                    static["groupmate_obs"],
                    group_actions,
                ),
                memories=[],
                sequence_length=poca_optimizer.policy.sequence_length,
            )
        value_loss, baseline_loss = _poca_value_losses(
            values, baselines, static["old_values"], static["old_baselines"],
            static["returns"], static["coefficients"], static["loss_masks"],
        )
        policy_loss = _trust_region_policy_loss_with_dimension_mask(
            static["advantages"], log_probs, static["old_log_probs"],
            static["loss_masks"], static["coefficients"],
            static["dimension_mask"], static["sample_weights"],
        )
        entropy_mean,entropy_stats = _poca_entropy_statistics(
            entropy,static["loss_masks"],include_objective=True)
        loss = (
            policy_loss
            + 0.5 * (value_loss + 0.5 * baseline_loss)
            - static["coefficients"][3] * entropy_mean
        )
        if backward is None:
            loss.backward()
        else:
            backward(loss)
        return policy_loss, value_loss, baseline_loss, *entropy_stats

    from bees_mlagents_structured_policy import (
        set_training_packed_entity_plan, reset_training_packed_entity_plan,
    )
    packed_token = set_training_packed_entity_plan(
        static["packed_plan"], static["current_obs"][0]
    )
    capture_started = time.perf_counter()
    gradients = []

    def captured_backward(loss):
        gradients.extend(zip(trainable, torch.autograd.grad(
            loss, trainable, allow_unused=True)))

    try:
        _POCA_GROUP_BATCH_STATE.graph_plan = static["group_plan"]
        _POCA_GROUP_BATCH_STATE.encoded_cache = {}
        _POCA_GROUP_BATCH_STATE.dedup_plan = static["dedup_plan"]
        _POLICY_DIMENSION_MASK_STATE.mask = static["dimension_mask"]
        _POLICY_DIMENSION_MASK_STATE.sample_weights = static[
            "sample_weights"
        ]

        capture_stream = state["capture_stream"]
        if graph_eager:
            # Qualification only: run the identical padded graph body on
            # the current stream without recording or replaying a graph.
            from bees_hub_live_metrics import record_kernel_dispatch
            optimizer.zero_grad(set_to_none=True)
            policy_loss, value_loss, baseline_loss, *entropy_stats = graph_body()
            _poca_optimizer_step(optimizer, graph_eligible=False)
            record_kernel_dispatch("graph_shaped_eager", device)
            return {
                "Losses/Policy Loss": torch.abs(policy_loss).detach(),
                "Losses/Value Loss": value_loss.detach(),
                "Losses/Baseline Loss": baseline_loss.detach(),
                **_poca_entropy_stat_dict(entropy_stats),
                "Policy/Learning Rate": decay_lr,
                "Policy/Epsilon": decay_eps,
                **_entropy_coefficient_stats(decay_bet),
            }
        if not state["capture_warmed"]:
            # Warm the exact graph-safe forward/backward on the capture
            # stream and use its gradients for this real optimizer step.
            # Recomputing the same minibatch eagerly would discard useful
            # work. The next matching minibatch captures its own step.
            torch.cuda.synchronize()
            optimizer.zero_grad(set_to_none=True)
            with torch.cuda.stream(capture_stream):
                policy_loss, value_loss, baseline_loss, *entropy_stats = graph_body()
            # Side-stream gradients are subsequently consumed by Adam on
            # the owning stream. Keep their allocation lifetime ordered.
            consumer = torch.cuda.current_stream(device)
            consumer.wait_stream(capture_stream)
            for parameter in trainable:
                if parameter.grad is not None:
                    parameter.grad.record_stream(consumer)
            for output in (policy_loss, value_loss, baseline_loss, *entropy_stats):
                output.record_stream(consumer)
            state["warm_active"] = tuple(id(parameter) for parameter in trainable
                                         if parameter.grad is not None)
            _poca_optimizer_step(optimizer, graph_eligible=False)
            state["capture_warmed"] = True
            _POCA_TIMING_STATE.graph_warmups = int(
                getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
            ) + 1
            return {
                "Losses/Policy Loss": torch.abs(policy_loss).detach(),
                "Losses/Value Loss": value_loss.detach(),
                "Losses/Baseline Loss": baseline_loss.detach(),
                **_poca_entropy_stat_dict(entropy_stats),
                "Policy/Learning Rate": decay_lr,
                "Policy/Epsilon": decay_eps,
                **_entropy_coefficient_stats(decay_bet),
            }

        torch.cuda.synchronize()
        optimizer.zero_grad(set_to_none=True)
        graph = torch.cuda.CUDAGraph()
        with torch.cuda.graph(
            graph,
            stream=capture_stream,
            capture_error_mode="thread_local",
        ):
            policy_loss, value_loss, baseline_loss, *entropy_stats = graph_body(captured_backward)
    finally:
        reset_training_packed_entity_plan(packed_token)
        _POCA_GROUP_BATCH_STATE.graph_plan = previous_group_plan
        _POCA_GROUP_BATCH_STATE.encoded_cache = previous_cache
        _POCA_GROUP_BATCH_STATE.dedup_plan = previous_dedup
        _POLICY_DIMENSION_MASK_STATE.mask = previous_dimension_mask
        _POLICY_DIMENSION_MASK_STATE.sample_weights = previous_sample_weights

    # Capture records backward without running it. The active set must
    # match the warmed layout before the first real optimizer step.
    if tuple(id(p) for p, grad in gradients if grad is not None) != state["warm_active"]:
        optimizer.zero_grad(set_to_none=True)
        _poca_release_full_cuda_graph(optimizer)
        optimizer._bees_full_cuda_graph_disabled = True
        return None
    graph.replay()
    _poca_publish_graph_gradients(
        gradients, owned_buffers=state.setdefault("owned_gradients", {}))
    _poca_optimizer_step(optimizer, graph_eligible=False)
    state["graph"] = graph
    state["used_in_update"] = True
    state["signature"] = signature
    state["capture_bucket"] = bucket_key
    state["static"] = static
    state["static_tensors"] = []
    _poca_graph_inputs_layout(static, state["static_tensors"])
    state["outputs"] = (
        policy_loss,
        value_loss,
        baseline_loss,
        *entropy_stats,
    )
    state["grads"] = tuple(gradients)
    _POCA_TIMING_STATE.graph_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_captures", 0)
    ) + 1
    _POCA_TIMING_STATE.graph_full_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_full_captures", 0)
    ) + 1
    _poca_record_timing(
        "cuda_graph_capture",
        time.perf_counter() - capture_started,
    )
    return {
        "Losses/Policy Loss": torch.abs(policy_loss).detach().clone(),
        "Losses/Value Loss": value_loss.detach().clone(),
        "Losses/Baseline Loss": baseline_loss.detach().clone(),
            **_poca_entropy_stat_dict(entropy_stats, clone=True),
        "Policy/Learning Rate": decay_lr,
        "Policy/Epsilon": decay_eps,
        **_entropy_coefficient_stats(decay_bet),
    }


def _poca_optimizer_step(optimizer, *, graph_eligible: bool = False) -> None:
    """Execute Adam eagerly or replay a captured CUDA optimizer step."""

    opts = _POCA_OPTIMIZATIONS
    from mlagents.torch_utils import torch

    parameters = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
    ]
    trainable = [parameter for parameter in parameters if parameter.requires_grad]
    if (
        not trainable
        or not torch.cuda.is_available()
        or any(parameter.device.type != "cuda" for parameter in trainable)
        or any(
            not parameter.requires_grad and parameter.grad is not None
            for parameter in parameters
        )
    ):
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        return

    if (getattr(optimizer, "_bees_full_cuda_graph_managed", False)
            or all(group.get("fused") is True for group in optimizer.param_groups)):
        # Native fused Adam already coalesces the work. Copying all gradients
        # into a second Adam-only graph adds memory traffic and capture cost.
        optimizer._bees_cuda_graph_state = None
        optimizer.step()
        return
    if not opts.cuda_graphs:
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        return

    from mlagents.torch_utils import torch

    if not torch.cuda.is_available():
        optimizer.step()
        return

    state = getattr(optimizer, "_bees_cuda_graph_state", None)
    if state is None:
        state = {
            "prepared": False,
            "graph": None,
            "signature": None,
            "learning_rates": None,
            "captures": 0,
            "replays": 0,
            "warmups": 0,
            "grad_buffers": None,
        }
        optimizer._bees_cuda_graph_state = state

    def active_parameters():
        return [
            parameter
            for parameter in parameters
            if parameter.requires_grad and parameter.grad is not None
        ]

    def eager_step_and_invalidate() -> None:
        _poca_prepare_cuda_capturable_adam(optimizer)
        optimizer.step()
        state["graph"] = None
        state["signature"] = None
        state["learning_rates"] = None
        state["grad_buffers"] = None

    def migrate_step_state() -> None:
        _poca_prepare_cuda_capturable_adam(optimizer)

    parameters = active_parameters()
    if not graph_eligible or not parameters:
        eager_step_and_invalidate()
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        return

    needs_state = any(not optimizer.state.get(parameter) for parameter in parameters)
    if not state["prepared"] or needs_state:
        # Let eager Adam initialize moments only for parameters that were
        # active in this minibatch; leave unused parameters without state.
        eager_step_and_invalidate()
        migrate_step_state()
        state["prepared"] = True
        state["warmups"] += 1
        _POCA_TIMING_STATE.graph_warmups = int(
            getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
        ) + 1
        return

    migrate_step_state()
    group_indices = {id(parameter): index
                     for index, group in enumerate(optimizer.param_groups)
                     for parameter in group["params"]}

    def parameter_signature(parameter):
        return (
            id(parameter),
            group_indices[id(parameter)],
            int(parameter.data_ptr()),
            tuple(parameter.shape),
            tuple(parameter.stride()),
            str(parameter.dtype),
            # Checkpoint restoration or optimizer-state migration must not
            # leave a replay writing to an obsolete moment/step tensor.
            tuple((name, int(value.data_ptr()), str(value.device), str(value.dtype))
                  for name,value in sorted(optimizer.state[parameter].items())
                  if torch.is_tensor(value)),
        )

    signature = tuple(parameter_signature(parameter) for parameter in parameters)
    learning_rates = tuple(
        (float(group["lr"]), tuple(group["betas"]), float(group["eps"]),
         float(group["weight_decay"]), bool(group.get("amsgrad", False)),
         bool(group.get("maximize", False)), group.get("foreach"), group.get("fused"))
        for group in optimizer.param_groups
    )

    if (
        state["graph"] is not None
        and state["signature"] == signature
        and state["learning_rates"] == learning_rates
    ):
        replay_started = time.perf_counter()
        # New autograd gradients are copied to graph-owned buffers only for
        # the active subset; every other parameter retains grad=None.
        buffers = state["grad_buffers"]
        _poca_copy_full_cuda_graph_inputs(buffers, [p.grad for p in parameters])
        for parameter, buffer in zip(parameters, buffers):
            parameter.grad = buffer
        state["graph"].replay()
        state["replays"] += 1
        _POCA_TIMING_STATE.graph_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_replays", 0)
        ) + 1
        _POCA_TIMING_STATE.graph_adam_replays = int(
            getattr(_POCA_TIMING_STATE, "graph_adam_replays", 0)
        ) + 1
        _poca_record_timing(
            "cuda_graph_replay_submit",
            time.perf_counter() - replay_started,
        )
        return

    # A sparse batch can temporarily change Adam's active set. Keep one
    # existing graph when all its captured parameters, optimizer storage
    # and group hyperparameters remain valid. The current step is eager;
    # a later matching active set can reuse the graph. Do not create
    # additional private pools for alternating active sets.
    if state["graph"] is not None and state["learning_rates"] == learning_rates:
        live_parameters = {id(parameter): parameter for parameter in trainable}
        if all(
            entry[0] in live_parameters
            and optimizer.state.get(live_parameters[entry[0]])
            and parameter_signature(live_parameters[entry[0]]) == entry
            for entry in state["signature"]
        ):
            optimizer.step()
            _POCA_TIMING_STATE.graph_layout_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_layout_skips", 0)
            ) + 1
            return

    # Observe the same active set and optimizer storage on consecutive
    # minibatches before spending capture time.
    candidate = (signature, learning_rates)
    if state.get("candidate") != candidate:
        eager_step_and_invalidate()
        state["candidate"] = candidate
        return
    # Capture one real step with stable gradient inputs. Eager backward
    # uses fresh gradients each minibatch, preserving missing-gradient semantics.
    # If capture fails, propagate the error rather than double-stepping.
    capture_started = time.perf_counter()
    grad_buffers = [torch.empty_like(parameter.grad) for parameter in parameters]
    _poca_copy_full_cuda_graph_inputs(grad_buffers, [p.grad for p in parameters])
    for parameter, buffer in zip(parameters, grad_buffers):
        parameter.grad = buffer
    torch.cuda.synchronize()
    graph = torch.cuda.CUDAGraph()
    with torch.cuda.graph(graph, capture_error_mode="thread_local"):
        optimizer.step()
    graph.replay()
    state["graph"] = graph
    state["signature"] = signature
    state["learning_rates"] = learning_rates
    state["grad_buffers"] = grad_buffers
    state["captures"] += 1
    _POCA_TIMING_STATE.graph_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_captures", 0)
    ) + 1
    _POCA_TIMING_STATE.graph_adam_captures = int(
        getattr(_POCA_TIMING_STATE, "graph_adam_captures", 0)
    ) + 1
    _poca_record_timing(
        "cuda_graph_capture",
        time.perf_counter() - capture_started,
    )


def install_inactive_continuous_action_masking() -> Optional[Callable]:
    """Mask nonexistent weapon actions and normalize MA-POCA fleet-size gradients."""

    from mlagents.trainers.buffer import BufferKey
    from mlagents.trainers.poca.optimizer_torch import TorchPOCAOptimizer
    from mlagents.trainers.poca.trainer import POCATrainer
    from mlagents.trainers.torch_entities.components.bc.module import BCModule
    from mlagents.trainers.ppo.optimizer_torch import TorchPPOOptimizer
    from mlagents.trainers.torch_entities.action_model import ActionModel
    from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
    from mlagents.trainers.torch_entities.utils import ModelUtils

    global _ORIGINAL_ACTION_MODEL_FORWARD
    global _ORIGINAL_ACTION_MODEL_EVALUATE
    global _ORIGINAL_PPO_UPDATE
    global _ORIGINAL_POCA_UPDATE
    global _ORIGINAL_POCA_TRAJECTORY_VALUES
    global _ORIGINAL_POCA_UPDATE_POLICY
    global _ORIGINAL_POCA_ADVANCE
    global _ORIGINAL_POCA_SAVE_MODEL
    global _ORIGINAL_POCA_APPEND_UPDATE_BUFFER
    global _ORIGINAL_MULTI_AGENT_FORWARD
    global _ORIGINAL_TRUST_REGION_POLICY_LOSS
    global _ORIGINAL_MASKED_MEAN
    global _ORIGINAL_BC_UPDATE_BATCH
    global _ORIGINAL_BC_LOSS

    if _ORIGINAL_ACTION_MODEL_FORWARD is not None:
        return None

    original_forward = ActionModel.forward
    original_evaluate = ActionModel.evaluate
    original_ppo_update = TorchPPOOptimizer.update
    original_poca_update = TorchPOCAOptimizer.update
    original_poca_trajectory_values = (
        TorchPOCAOptimizer.get_trajectory_and_baseline_value_estimates
    )
    original_poca_update_policy = POCATrainer._update_policy
    original_poca_advance = POCATrainer.advance
    original_poca_save_model = POCATrainer.save_model
    original_poca_append_update_buffer = POCATrainer._append_to_update_buffer
    original_poca_process_trajectory = POCATrainer._process_trajectory
    original_multi_agent_forward = MultiAgentNetworkBody.forward
    original_policy_loss = ModelUtils.trust_region_policy_loss
    original_masked_mean = ModelUtils.masked_mean
    original_bc_update_batch = BCModule._update_batch
    original_bc_loss = BCModule._behavioral_cloning_loss

    def optimized_multi_agent_forward(
        self,
        obs_only,
        obs,
        actions,
        memories=None,
        sequence_length=1,
    ):
        """Batch Bees group-member encoding and reuse it across POCA value/baseline."""

        valid_rows = getattr(_POCA_GROUP_BATCH_STATE, "valid_rows", None)
        cache = getattr(_POCA_GROUP_BATCH_STATE, "encoded_cache", None)
        dedup_plan = getattr(_POCA_GROUP_BATCH_STATE, "dedup_plan", None)
        graph_plan = getattr(_POCA_GROUP_BATCH_STATE, "graph_plan", None)
        if (
            (valid_rows is None and graph_plan is None)
            or cache is None
            or not getattr(self.observation_encoder, "_bees", False)
            or len(getattr(self.observation_encoder, "processors", ())) != 1
        ):
            return original_multi_agent_forward(
                self,
                obs_only,
                obs,
                actions,
                memories=memories,
                sequence_length=sequence_length,
            )

        from mlagents.torch_utils import torch

        groupmate_count = (
            int(graph_plan["group_count"])
            if graph_plan is not None
            else len(valid_rows)
        )
        if len(obs) > groupmate_count or max(0, len(obs_only) - 1) > groupmate_count:
            return original_multi_agent_forward(
                self,
                obs_only,
                obs,
                actions,
                memories=memories,
                sequence_length=sequence_length,
            )
        if obs and len(actions) != len(obs):
            return original_multi_agent_forward(
                self,
                obs_only,
                obs,
                actions,
                memories=memories,
                sequence_length=sequence_length,
            )

        reference_members = obs_only if obs_only else obs
        if not reference_members or len(reference_members[0]) != 1:
            return original_multi_agent_forward(
                self,
                obs_only,
                obs,
                actions,
                memories=memories,
                sequence_length=sequence_length,
            )
        batch_size = int(reference_members[0][0].shape[0])
        encoded_size = int(self.observation_encoder.total_enc_size)

        def dedup_unique_encoding():
            if dedup_plan is None:
                return None
            unique_obs = dedup_plan.get("unique_obs")
            if (
                not isinstance(unique_obs, list)
                or len(unique_obs) != 1
                or unique_obs[0].device != reference_members[0][0].device
            ):
                return None
            cache_key = ("dedup-unique", id(self))
            encoded = cache.get(cache_key)
            if encoded is None:
                packed_plan = dedup_plan.get("packed_entity_plan")
                if packed_plan is None:
                    encoded = self.observation_encoder(unique_obs)
                else:
                    from bees_mlagents_structured_policy import (
                        reset_training_packed_entity_plan,
                        reset_training_packed_entity_scope,
                        set_training_packed_entity_plan,
                        set_training_packed_entity_scope,
                    )

                    plan_token = set_training_packed_entity_plan(
                        packed_plan, unique_obs[0]
                    )
                    scope_token = set_training_packed_entity_scope(
                        "full"
                    )
                    try:
                        encoded = self.observation_encoder(unique_obs)
                    finally:
                        reset_training_packed_entity_scope(
                            scope_token
                        )
                        reset_training_packed_entity_plan(
                            plan_token
                        )
                cache[cache_key] = encoded
            return encoded

        def encode_members(
            members,
            member_valid_rows,
            dedup_mappings=None,
        ):
            if graph_plan is not None:
                has_current = bool(
                    member_valid_rows
                    and member_valid_rows[0] is None
                )
                current_members = members[:1] if has_current else []
                group_members = members[1:] if has_current else members
                outputs = []

                if current_members:
                    source = current_members[0][0]
                    cache_key = id(source)
                    encoded = cache.get(cache_key)
                    if encoded is None:
                        if dedup_plan is None:
                            encoded = self.observation_encoder([source])
                        else:
                            encoded = dedup_unique_encoding().index_select(
                                0, dedup_plan["current_inverse"]
                            )
                        cache[cache_key] = encoded
                    outputs.append(encoded)

                if group_members:
                    entries = graph_plan["positions"][: len(group_members)]
                    cached_group = [
                        cache.get(id(member[0]))
                        for member in group_members
                    ]
                    if all(value is not None for value in cached_group):
                        outputs.extend(cached_group)
                        return outputs

                    if dedup_plan is not None:
                        # Placeholder observations contain only validity.
                        # Gather from the one exact unique encoding instead.
                        unique_encoded = dedup_unique_encoding()
                        merged_encoded = unique_encoded.index_select(
                            0, torch.cat([entry["dedup_indices"] for entry in entries])
                        )
                    else:
                        selected = [
                            member[0].index_select(0, entry["indices"])
                            for member, entry in zip(group_members, entries)
                        ]
                        merged = selected[0] if len(selected) == 1 else torch.cat(selected, dim=0)
                        merged_encoded = self.observation_encoder([merged])

                    offset = 0
                    encoded_group = []
                    for member, entry in zip(group_members, entries):
                        bucket = int(entry["bucket"])
                        part = merged_encoded[offset : offset + bucket]
                        offset += bucket
                        part = part * entry["mask"]
                        encoded = part.new_zeros(
                            (batch_size, encoded_size)
                        ).index_add(
                            0,
                            entry["indices"],
                            part,
                        )
                        cache[id(member[0])] = encoded
                        encoded_group.append(encoded)
                    outputs.extend(encoded_group)
                return outputs

            outputs = [None] * len(members)
            pending = []
            unique_encoded = (
                dedup_unique_encoding()
                if dedup_mappings is not None
                else None
            )

            for position, (member, valid) in enumerate(zip(members, member_valid_rows)):
                if len(member) != 1 or int(member[0].shape[0]) != batch_size:
                    raise RuntimeError(
                        "Bees POCA optimized group encoder received an unexpected observation shape."
                    )
                source = member[0]
                cache_key = id(source)
                cached = cache.get(cache_key)
                if cached is not None:
                    outputs[position] = cached
                    continue

                mapping = (
                    dedup_mappings[position]
                    if (
                        unique_encoded is not None
                        and position < len(dedup_mappings)
                    )
                    else None
                )
                if mapping is not None:
                    count = batch_size if valid is None else int(len(valid))
                    expected = count
                    if (
                        mapping.device == source.device
                        and int(mapping.numel()) == expected
                    ):
                        encoded = _poca_expand_dedup_encoding(
                            unique_encoded,
                            mapping,
                            valid,
                            batch_size,
                        )
                        if int(encoded.shape[1]) != encoded_size:
                            raise RuntimeError(
                                "POCA dedup encoded width changed unexpectedly."
                            )
                        cache[cache_key] = encoded
                        outputs[position] = encoded
                        continue

                count = batch_size if valid is None else int(len(valid))
                if count == 0:
                    encoded = source.new_zeros((batch_size, encoded_size))
                    cache[cache_key] = encoded
                    outputs[position] = encoded
                    continue
                pending.append((position, member, valid, count, cache_key))

            offset = 0
            while offset < len(pending):
                chunk = []
                chunk_rows = 0
                while offset < len(pending):
                    record = pending[offset]
                    if chunk and chunk_rows + record[3] > POCA_ENCODER_CHUNK_ROWS:
                        break
                    chunk.append(record)
                    chunk_rows += record[3]
                    offset += 1

                selected = []
                prepared = []
                for position, member, valid, count, cache_key in chunk:
                    source = member[0]
                    if valid is None:
                        selected_source = source
                        index = None
                    else:
                        index = torch.as_tensor(
                            valid,
                            dtype=torch.long,
                            device=source.device,
                        )
                        selected_source = source.index_select(0, index)
                    selected.append(selected_source)
                    prepared.append(
                        (position, valid, count, cache_key, index, source)
                    )

                merged = selected[0] if len(selected) == 1 else torch.cat(selected, dim=0)
                merged_encoded = self.observation_encoder([merged])

                encoded_offset = 0
                for position, valid, count, cache_key, index, source in prepared:
                    part = merged_encoded[encoded_offset : encoded_offset + count]
                    encoded_offset += count
                    if valid is None:
                        encoded = part
                    else:
                        encoded = part.new_zeros((batch_size, encoded_size)).index_copy(
                            0,
                            index,
                            part,
                        )
                    cache[cache_key] = encoded
                    outputs[position] = encoded

            return outputs

        self_attn_masks = []
        self_attn_inputs = []

        def projection_indices(member_rows, reference):
            """Skip entirely padded member embeddings before the attention MLP.

            The original attention mask remains authoritative. The CPU
            validity arrays only identify storage padding; do not use them
            to reinterpret NaN masks or change the logical member order.
            """
            if (graph_plan is not None or reference.device.type != "cuda"
                    or batch_size < 64 or not member_rows):
                return None
            width = len(member_rows)
            count = sum(batch_size if rows is None else len(rows) for rows in member_rows)
            if not count or count * 4 > batch_size * width * 3:
                return None
            import numpy as np
            key = ("member-projection-indices", id(self), width,
                   tuple(i for i, rows in enumerate(member_rows) if rows is None),
                   reference.device)
            indices = cache.get(key)
            if indices is None:
                parts = [(np.arange(batch_size, dtype=np.int64) if rows is None
                          else np.asarray(rows, dtype=np.int64)) * width + i
                         for i, rows in enumerate(member_rows)]
                indices = transfer_tensor(torch.from_numpy(np.concatenate(parts)),
                                          reference.device,non_blocking=True)
                cache[key] = indices
            return indices

        def select_members(values, indices):
            if indices is None:
                return values
            return values.reshape(-1, values.shape[-1]).index_select(0, indices).unsqueeze(1)

        def restore_members(values, indices, width):
            if indices is None:
                return values
            return values.new_zeros((batch_size * width, values.shape[-1])).index_copy(
                0, indices, values.squeeze(1)
            ).reshape(batch_size, width, values.shape[-1])

        def compact_dedup_members(encoded, mappings, member_rows):
            # Match the existing position-major sparse projection order.
            # One gather avoids expanding each member to a dense batch,
            # stacking the padded embeddings, and gathering them again.
            # Its backward accumulates directly into the unique encoding.
            if (graph_plan is not None or encoded is None or mappings is None
                    or len(mappings)!=len(member_rows)
                    or any(mapping is None or mapping.device!=encoded.device
                           or mapping.dtype!=torch.long or mapping.ndim!=1
                           or mapping.numel()!=(batch_size if rows is None else len(rows))
                           for mapping,rows in zip(mappings,member_rows))):
                return None
            indices = projection_indices(member_rows,encoded)
            if indices is None:
                return None
            return encoded.index_select(0,torch.cat(mappings)).unsqueeze(1),indices

        def member_projection_inputs(members, member_rows, mappings):
            if (graph_plan is None and mappings is not None
                    and len(members)==len(member_rows)
                    and all(len(member)==1 and member[0].shape[0]==batch_size
                            and member[0].device==reference_members[0][0].device
                            for member in members)):
                compact = compact_dedup_members(
                    dedup_unique_encoding(),mappings,member_rows)
                if compact is not None:
                    return compact
            dense = torch.stack(encode_members(members,member_rows,mappings),dim=1)
            indices = projection_indices(member_rows,dense)
            return select_members(dense,indices),indices

        def project_members(encoder, values, indices, width):
            from mlagents.trainers.torch_entities.attention import EntityEmbedding
            from bees_mlagents_structured_policy import learner_linear_encoder
            if (type(encoder) is EntityEmbedding and encoder.self_size == 0
                    and encoder.entity_num_max_elements < 0
                    and values.device.type == "cuda" and not torch.onnx.is_in_onnx_export()):
                result = learner_linear_encoder(encoder.self_ent_encoder, values)
            else:
                result = encoder(None, values)
            return restore_members(result,indices,width)

        # The value attention is permutation invariant; the action-
        # conditioned baseline is not. Apply the same admission contract
        # whether representatives are gathered before or after expansion.
        def reusable_team_rows(reference, width):
            if (dedup_plan is None or obs
                    or len(obs_only)!=groupmate_count+1
                    or type(self) is not MultiAgentNetworkBody or self.use_lstm
                    or reference.device.type!="cuda" or reference.dtype!=torch.float32
                    or torch.onnx.is_in_onnx_export()):
                return None
            from mlagents.trainers.torch_entities.attention import ResidualSelfAttention
            from mlagents.trainers.torch_entities.layers import LinearEncoder,LayerNorm
            attention = self.self_attn
            if (type(attention) is ResidualSelfAttention
                    and type(self.linear_encoder) is LinearEncoder
                    and type(attention.embedding_norm) is LayerNorm
                    and type(attention.residual_norm) is LayerNorm
                    and attention.max_num_ent in (None,width)
                    and attention.attention.embedding_size==reference.shape[-1]
                    and all(type(layer) is torch.nn.Linear and layer.bias is not None
                            for layer in (attention.fc_q,attention.fc_k,attention.fc_v))):
                return dedup_plan.get("graph_team_rows" if graph_plan is not None else "team_rows")
            return None

        team_selection = None

        def project_unique_observations(mappings, member_rows):
            nonlocal team_selection
            """Reuse the row-wise observation projection, not only its input encoding.

            Each exact observation has the same observation-only embedding
            in every value/baseline occurrence. Gather after this MLP rather
            than replicating its much wider input and projecting every copy.
            The cache lives only for this critic forward/backward.
            """
            if mappings is None or not member_rows or len(mappings) != len(member_rows):
                return None
            from mlagents.trainers.torch_entities.attention import EntityEmbedding
            from mlagents.trainers.torch_entities.layers import LinearEncoder
            encoder = self.obs_encoder
            if (type(encoder) is not EntityEmbedding or encoder.self_size != 0
                    or encoder.entity_num_max_elements >= 0
                    or type(encoder.self_ent_encoder) is not LinearEncoder
                    or reference_members[0][0].device.type != "cuda"
                    or torch.onnx.is_in_onnx_export()):
                return None
            key = ("dedup-observation-projection", id(self))
            projected = cache.get(key)
            if projected is None:
                if len(member_rows) == 1:
                    return None
                unique = dedup_unique_encoding()
                if unique is None:
                    return None
                # In graph mode use static bucket sizes; no live scalar
                # reads or changing Python decisions during replay.
                count = (batch_size + sum(int(entry["bucket"]) for entry in
                         graph_plan["positions"][:len(member_rows)-1])
                         if graph_plan is not None else
                         sum(batch_size if rows is None else len(rows) for rows in member_rows))
                if unique.shape[0]*4 > count*3:
                    return None
                projected = project_members(encoder, unique.unsqueeze(1), None, 1).squeeze(1)
                cache[key] = projected
            if graph_plan is not None:
                if mappings[0].numel() != batch_size:
                    return None
                teams = reusable_team_rows(projected,len(member_rows))
                if teams is not None:
                    # Keep the representative team layout in graph-owned
                    # tensors. Padding references a real team but receives
                    # no loss gradient when the full batch is restored.
                    padded = torch.cat((projected.new_zeros((1,projected.shape[-1])),projected),dim=0)
                    members = teams["members"]
                    team_selection = (teams,teams["selected"],teams["inverse"])
                    return padded.index_select(0,members.reshape(-1)).reshape(
                        members.shape[0],members.shape[1],projected.shape[-1])
                outputs = [projected.index_select(0, mappings[0])]
                for entry in graph_plan["positions"][:len(member_rows)-1]:
                    part = projected.index_select(0, entry["dedup_indices"]) * entry["mask"]
                    outputs.append(part.new_zeros((batch_size, part.shape[1])).index_add(
                        0, entry["indices"], part))
                return torch.stack(outputs, dim=1)
            if any(mapping is None or mapping.numel() != (
                    batch_size if rows is None else len(rows))
                    for mapping, rows in zip(mappings, member_rows)):
                return None
            teams = reusable_team_rows(projected,len(member_rows))
            if teams is not None:
                # The authoritative CPU team plan refers to exactly these
                # unique rows (the direct compact plan has identity focal
                # mapping). Avoid materializing the duplicate teams at all.
                import numpy as np
                representatives,inverse,members = teams
                # Reserve index zero as the inert absent-member embedding.
                packed = transfer_tensor(torch.from_numpy(np.concatenate((
                    representatives,inverse,members.reshape(-1)+1))),
                    projected.device,non_blocking=True)
                selected,team_inverse,member_ids = packed.split(
                    (len(representatives),batch_size,members.size))
                padded = torch.cat((projected.new_zeros((1,projected.shape[-1])),projected),dim=0)
                result = padded.index_select(0,member_ids).reshape(
                    len(representatives),len(member_rows),projected.shape[-1])
                team_selection = (teams,selected,team_inverse)
                return result
            compact = compact_dedup_members(projected,mappings,member_rows)
            if compact is not None:
                values,indices = compact
                return restore_members(values,indices,len(member_rows))
            return torch.stack([
                _poca_expand_dedup_encoding(projected, mapping, rows, batch_size)
                for mapping, rows in zip(mappings, member_rows)
            ], dim=1)

        group_dedup_mappings = (
            dedup_plan.get("group_inverse", ())
            if dedup_plan is not None
            else None
        )
        current_dedup_mapping = (
            dedup_plan.get("current_inverse")
            if dedup_plan is not None
            else None
        )

        # The value pass sees focal then groupmates; the baseline sees the
        # same immutable tensors in separate lists. Reuse the exact vendor
        # NaN mask rather than launching two more stack/isnan/float chains.
        mask_key = ("value-attention-mask", id(self))
        cached_mask = cache.get(mask_key)
        mask_members = tuple(id(member[0]) for member in (*obs_only, *obs))
        shared_mask = (cached_mask[1] if cached_mask is not None
                       and cached_mask[0] == mask_members else None)
        if obs:
            obs_attn_mask = (shared_mask[:, len(obs_only):] if shared_mask is not None
                             else self._get_masks_from_nans(obs))
            pair_inverse = pair_destinations = None
            graph_pairs = (dedup_plan.get("graph_action_rows")
                           if graph_plan is not None and dedup_plan is not None
                           and len(obs)==groupmate_count else None)
            pair_plan = (dedup_plan.get("group_action_rows")
                         if graph_plan is None and dedup_plan is not None
                         and len(obs)==len(valid_rows)
                         and tuple(self.action_spec.discrete_branches)==BEES_DISCRETE_BRANCHES
                         else None)
            unique = None
            if pair_plan is not None or graph_pairs is not None:
                from mlagents.trainers.torch_entities.attention import EntityEmbedding
                from mlagents.trainers.torch_entities.layers import LinearEncoder
                encoder = self.obs_action_encoder
                if (type(encoder) is EntityEmbedding and encoder.self_size==0
                        and encoder.entity_num_max_elements<0
                        and type(encoder.self_ent_encoder) is LinearEncoder
                        and reference_members[0][0].device.type=="cuda"
                        and not torch.onnx.is_in_onnx_export()):
                    unique = dedup_unique_encoding()
            direct_actions = None
            # The compact trajectory path already transferred position-major
            # action matrices. Reuse them for both ordinary and deduplicated
            # baseline projection; never restack their branch views.
            original = (dedup_plan.get("trajectory_action_tensors")
                        if dedup_plan is not None else None)
            if (tuple(self.action_spec.discrete_branches)==BEES_DISCRETE_BRANCHES
                    and original and len(original)==2
                    and all(t is not None and t.ndim==3
                            and not t.requires_grad
                            and t.device==reference_members[0][0].device
                            and t.shape[:2]==(len(obs),batch_size) for t in original)
                    and original[0].dtype==torch.float32
                    and original[1].dtype==torch.long
                    and original[1].shape[-1]==len(BEES_DISCRETE_BRANCHES)):
                direct_actions = original
            action_indices = None
            graph_restore = None
            if graph_pairs is not None and unique is not None and direct_actions is not None:
                action_indices = graph_pairs["actions"]
                member_indices = None
                graph_restore = graph_pairs["restore"]
                encoded_tensor = unique.index_select(0,graph_pairs["observations"]).unsqueeze(1)
            elif pair_plan is not None and unique is not None:
                import numpy as np
                source,observations,inverse,destinations = pair_plan
                if direct_actions is not None:
                    action_indices = source%len(obs)*batch_size+source//len(obs)
                else:
                    action_indices = source
                packed = transfer_tensor(torch.from_numpy(np.concatenate((
                    action_indices,observations,inverse,destinations))),
                                         unique.device,non_blocking=True)
                member_indices,observation_indices,pair_inverse,pair_destinations = packed.split(
                    (len(source),len(observations),len(inverse),len(destinations)))
                encoded_tensor = unique.index_select(0,observation_indices).unsqueeze(1)
                if direct_actions is not None:
                    action_indices = member_indices
            else:
                encoded_tensor,member_indices = member_projection_inputs(
                    obs,valid_rows[:len(obs)],
                    group_dedup_mappings[:len(obs)] if group_dedup_mappings is not None else None)
                if direct_actions is not None and member_indices is not None:
                    # Projection indices address the logical [row,member]
                    # output. Translate once to the existing [member,row]
                    # storage for both numerical action matrices.
                    action_indices = (member_indices.remainder(len(obs))*batch_size
                                      + member_indices.div(len(obs),rounding_mode="floor"))

            def trajectory_actions(tensor):
                if action_indices is None:
                    return tensor.transpose(0,1)
                return select_members(tensor,action_indices)

            # Groupmate action flattening is a major small-kernel hotspot.
            # The same one-hot operations now consume either unique pairs or
            # the original member rows, preserving the action ABI.
            continuous_actions = (
                trajectory_actions(direct_actions[0]) if direct_actions is not None else
                select_members(torch.stack(
                    [action.continuous_tensor for action in actions],dim=1),member_indices))
            if tuple(self.action_spec.discrete_branches) == BEES_DISCRETE_BRANCHES:
                # One stack and two one-hot operations irrespective of
                # fleet size. Preserve the vendor's invalid-index checks.
                if direct_actions is not None:
                    discrete = trajectory_actions(direct_actions[1])
                else:
                    discrete = torch.stack([
                        branch.reshape(batch_size)
                        for action in actions for branch in action.discrete_list
                    ], dim=1).reshape(batch_size, len(actions), len(BEES_DISCRETE_BRANCHES)).long()
                    discrete = select_members(discrete, member_indices)
                fire = torch.nn.functional.one_hot(discrete[:, :, :-1], 2).flatten(start_dim=2)
                special = torch.nn.functional.one_hot(discrete[:, :, -1], 5)
                flat_actions = torch.cat((
                    continuous_actions,
                    torch.cat((fire, special), dim=2).to(continuous_actions.dtype),
                ), dim=2)
            else:
                discrete_one_hot = []
                for branch_index, branch_size in enumerate(self.action_spec.discrete_branches):
                    branch_actions = torch.stack(
                        [a.discrete_list[branch_index] for a in actions], dim=1
                    ).reshape(batch_size, len(actions))
                    branch_actions = select_members(
                        branch_actions.unsqueeze(-1), member_indices
                    ).squeeze(-1)
                    discrete_one_hot.append(torch.nn.functional.one_hot(
                        branch_actions.long(), int(branch_size)
                    ).to(dtype=continuous_actions.dtype))
                flat_actions = torch.cat([continuous_actions, *discrete_one_hot], dim=2)
            f_inp = torch.cat(
                [encoded_tensor, flat_actions],
                dim=2,
            )
            self_attn_masks.append(obs_attn_mask)
            projected = project_members(self.obs_action_encoder,f_inp,
                                        None if pair_inverse is not None else member_indices,len(obs))
            if graph_restore is not None:
                # Every real pair is projected once. Restore each logical
                # baseline member by gather, preserving summed gradients.
                rows = projected.squeeze(1)
                padded = torch.cat((rows.new_zeros((1,rows.shape[-1])),rows),dim=0)
                projected = padded.index_select(0,graph_restore).reshape(
                    batch_size,len(obs),rows.shape[-1])
            elif pair_inverse is not None:
                rows = projected.squeeze(1).index_select(0,pair_inverse)
                projected = rows.new_zeros((batch_size*len(obs),rows.shape[-1])).index_copy(
                    0,pair_destinations,rows).reshape(batch_size,len(obs),rows.shape[-1])
                from bees_hub_live_metrics import record_critic_reuse
                record_critic_reuse("group_action_projection",len(pair_destinations)-len(source),
                                    training=torch.is_grad_enabled())
            self_attn_inputs.append(projected)

        if obs_only:
            obs_only_attn_mask = (shared_mask[:, :len(obs_only)] if shared_mask is not None
                                  else self._get_masks_from_nans(obs_only))
            if not obs:
                cache[mask_key] = (mask_members, obs_only_attn_mask)
            obs_only_valid_rows = [None]
            if len(obs_only) > 1:
                obs_only_valid_rows.extend(valid_rows[: len(obs_only) - 1])
            obs_only_dedup_mappings = None
            if (
                current_dedup_mapping is not None
                and group_dedup_mappings is not None
            ):
                obs_only_dedup_mappings = [
                    current_dedup_mapping,
                    *group_dedup_mappings[: max(0, len(obs_only) - 1)],
                ]
            projected_obs_only = project_unique_observations(
                obs_only_dedup_mappings, obs_only_valid_rows)
            if projected_obs_only is None:
                g_inp,member_indices = member_projection_inputs(
                    obs_only,obs_only_valid_rows,obs_only_dedup_mappings)
                projected_obs_only = project_members(
                    self.obs_encoder,g_inp,member_indices,len(obs_only))
            self_attn_masks.append(obs_only_attn_mask)
            self_attn_inputs.append(projected_obs_only)

        if not self_attn_inputs:
            return original_multi_agent_forward(
                self,
                obs_only,
                obs,
                actions,
                memories=memories,
                sequence_length=sequence_length,
            )

        encoded_entity = (self_attn_inputs[0].contiguous() if len(self_attn_inputs) == 1
                          else torch.cat(self_attn_inputs, dim=1))
        combined_mask = (self_attn_masks[0].contiguous() if len(self_attn_masks) == 1
                         else torch.cat(self_attn_masks, dim=1))

        team_rows = None
        team_inverse = None
        attention_batch_size = batch_size
        if team_selection is not None:
            team_rows,selected,team_inverse = team_selection
            attention_batch_size = selected.numel()
        else:
            team_rows = reusable_team_rows(encoded_entity,encoded_entity.shape[1])
            if graph_plan is not None and team_rows is not None:
                selected,team_inverse = team_rows["selected"],team_rows["inverse"]
                attention_batch_size = selected.numel()
                encoded_entity = encoded_entity.index_select(0,selected)
            elif team_rows is not None:
                representatives,inverse,_ = team_rows
                import numpy as np
                index = transfer_tensor(torch.from_numpy(
                    np.concatenate((representatives,inverse))),
                    encoded_entity.device,non_blocking=True)
                attention_batch_size = len(representatives)
                selected,team_inverse = index.split((attention_batch_size,batch_size))
                encoded_entity = encoded_entity.index_select(0,selected)
        if team_rows is not None:
            combined_mask = combined_mask.index_select(0,selected)
            if graph_plan is None:
                from bees_hub_live_metrics import record_critic_reuse
                record_critic_reuse("team_value",batch_size-attention_batch_size,
                                    training=torch.is_grad_enabled())

        # The vendor ResidualSelfAttention computes Q/K/V for every padded group slot,
        # even though padded keys are forced to -1e6 and padded queries are discarded
        # by the final masked average.  Pack real agents to the front and run the same
        # attention module in small width buckets.  The same learned layers, masks and
        # averaging are used; only zero-gradient padded work is skipped.
        encoded_state = None
        sparse_poca_shape = bool(
            valid_rows is not None
            and (
                (
                    not obs
                    and len(obs_only) == len(valid_rows) + 1
                )
                or (
                    len(obs) == len(valid_rows)
                    and len(obs_only) == 1
                )
            )
        )
        if (
            graph_plan is None
            and sparse_poca_shape
            and attention_batch_size >= 64
        ):
            import numpy as np

            dense_width = int(encoded_entity.shape[1])
            layout_key = ("attention-width-layout", id(self), attention_batch_size, dense_width)
            layout = cache.get(layout_key)
            if layout is None:
                row_counts = np.ones((batch_size,), dtype=np.int32)
                for rows in valid_rows:
                    row_counts[np.asarray(rows, dtype=np.int64)] += 1
                if team_rows is not None:
                    row_counts = row_counts[team_rows[0]]
                widths = np.minimum(dense_width,
                    np.maximum(4, ((np.clip(row_counts, 1, dense_width) + 3) // 4) * 4))
                bucket_rows = {int(width): np.flatnonzero(widths == width)
                               for width in np.unique(widths)}
                packed_slots = int(widths.sum(dtype=np.int64))
                layout = (row_counts, bucket_rows, packed_slots)
                cache[layout_key] = layout
            row_counts, bucket_rows, packed_slots = layout

            dense_slots = attention_batch_size * dense_width
            if packed_slots * 4 <= dense_slots * 3:
                sparse_started = time.perf_counter()
                sparse_output = encoded_entity.new_zeros(
                    (attention_batch_size, int(encoded_entity.shape[2]))
                )
                for width, cpu_rows in sorted(bucket_rows.items()):
                    # Ragged MA-POCA storage supplies groupmates in contiguous
                    # position order. The value pass has the focal ship first;
                    # the baseline pass has it last. Build the exact packed
                    # source indices on CPU from the already known lengths.
                    # This avoids CUDA nonzero(), cumsum and scatter, including
                    # the synchronization to discover a dynamic index shape.
                    cpu_rows = np.asarray(cpu_rows, dtype=np.int64)
                    counts = row_counts[cpu_rows, None]
                    slots = np.arange(width, dtype=np.int64)[None, :]
                    valid = slots < counts
                    positions = np.broadcast_to(slots, valid.shape).copy()
                    if obs:
                        positions = np.where(slots == counts-1, dense_width-1, positions)
                    positions = np.where(valid, positions, 0)
                    # The selected destination rows and flat gather IDs
                    # share one immutable H2D transfer. Do not synchronize
                    # the compute stream for each CPU-built index array.
                    indices = transfer_tensor(torch.from_numpy(np.concatenate((
                        cpu_rows,(cpu_rows[:, None]*dense_width+positions).reshape(-1)))),
                        encoded_entity.device,non_blocking=True)
                    rows,flat_indices = indices.split((len(cpu_rows),valid.size))
                    packed = encoded_entity.reshape(-1, encoded_entity.shape[2]).index_select(
                        0, flat_indices
                    ).reshape(len(cpu_rows), width, encoded_entity.shape[2])
                    # Retain the authoritative NaN-derived mask as well as
                    # the synthetic padding mask, rather than inventing valid
                    # agents from the CPU counts.
                    padded = transfer_tensor(torch.from_numpy(~valid),
                                             encoded_entity.device,non_blocking=True)
                    packed_mask = combined_mask.reshape(-1).index_select(
                        0, flat_indices
                    ).reshape(len(cpu_rows), width).masked_fill(padded, 1)
                    packed = packed.masked_fill(packed_mask.bool().unsqueeze(2), 0.0)
                    bucket_output = _poca_residual_attention(
                        self.self_attn, packed, packed_mask
                    )
                    sparse_output = sparse_output.index_copy(
                        0,
                        rows,
                        bucket_output,
                    )
                encoded_state = sparse_output
                _poca_record_timing(
                    "critic_sparse_attention",
                    time.perf_counter() - sparse_started,
                )

        if encoded_state is None:
            encoded_state = _poca_residual_attention(
                self.self_attn, encoded_entity, combined_mask
            )

        flipped_masks = 1 - combined_mask
        num_agents = torch.sum(flipped_masks, dim=1, keepdim=True)
        freeze_max_agents = bool(
            getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False)
        )
        normalization_max = self._current_max_agents
        if not freeze_max_agents:
            if (_POCA_OPTIMIZATIONS.effective_sync_cleanup or
                    (num_agents.device.type == "cuda" and
                     self._current_max_agents.device == num_agents.device)):
                # Retain the exact running maximum without a host scalar read.
                # Use a separate value for this forward: a later critic branch
                # may update the stored parameter before backward.
                with torch.no_grad():
                    candidate = torch.max(num_agents).to(
                        dtype=self._current_max_agents.dtype,
                        device=self._current_max_agents.device,
                    )
                    normalization_max = torch.maximum(self._current_max_agents, candidate)
                    self._current_max_agents.copy_(normalization_max)
            else:
                max_agents = torch.max(num_agents).item()
                if max_agents > self._current_max_agents:
                    self._current_max_agents = torch.nn.Parameter(
                        torch.as_tensor(max_agents),
                        requires_grad=False,
                    )
                normalization_max = self._current_max_agents

        num_agents = num_agents * 2.0 / normalization_max - 1
        from bees_mlagents_structured_policy import learner_linear_encoder
        encoding = learner_linear_encoder(self.linear_encoder, encoded_state)
        if self.use_lstm:
            encoding = encoding.reshape([-1, sequence_length, self.h_size])
            encoding, memories = self.lstm(encoding, memories)
            encoding = encoding.reshape([-1, self.m_size // 2])
        encoding = torch.cat([encoding, num_agents], dim=1)
        if team_inverse is not None:
            encoding = encoding.index_select(0,team_inverse)
        return encoding, memories

    def masked_bc_update_batch(self, mini_batch_demo, n_sequences):
        _BC_MASK_STATE.weapon_activity = _bees_bc_weapon_activity(
            self.policy,
            mini_batch_demo,
        )
        _BC_MASK_STATE.movement_activity = _bees_movement_activity(
            self.policy,
            mini_batch_demo,
        )
        try:
            return original_bc_update_batch(self, mini_batch_demo, n_sequences)
        finally:
            _BC_MASK_STATE.weapon_activity = None
            _BC_MASK_STATE.movement_activity = None

    def masked_bc_loss(self, selected_actions, log_probs, expert_actions):
        masked = _bees_masked_behavioral_cloning_loss(
            self.policy,
            selected_actions,
            log_probs,
            expert_actions,
            getattr(_BC_MASK_STATE, "weapon_activity", None),
            getattr(_BC_MASK_STATE, "movement_activity", None),
        )
        if masked is not None:
            return masked
        return original_bc_loss(
            self,
            selected_actions,
            log_probs,
            expert_actions,
        )

    def _poca_async_update_buffer():
        return getattr(_POCA_ASYNC_UPDATE_STATE, "buffer", None)

    def _run_poca_async_update(trainer, frozen_buffer):
        # ML-Agents configures a process-wide preferred device, but PyTorch's temporary
        # default-device TorchFunctionMode must be entered on the thread that creates
        # implicit tensors. Do not call torch.set_default_device() here: in PyTorch
        # 2.1.x that function owns one global DeviceContext and attempts to exit the
        # trainer thread's context from this worker thread.
        from mlagents.torch_utils import torch

        # ML-Agents' preferred "cuda" device is unindexed. Bind the
        # update thread to the actual authoritative actor parameters, not
        # the thread's last selected accelerator.
        device = next(trainer.policy.actor.parameters()).device
        _POCA_ASYNC_UPDATE_STATE.buffer = frozen_buffer
        try:
            if getattr(device, "type", None) == "cuda":
                with torch.cuda.device(device), torch.device(device):
                    return trainer._update_policy()
            with torch.device(device):
                return trainer._update_policy()
        finally:
            gate = getattr(frozen_buffer,"_bees_preload_gate",None)
            if gate is not None:
                with gate["lock"]:
                    gate["open"] = False
            _POCA_ASYNC_UPDATE_STATE.buffer = None

    def _abort_stuck_poca_update(future, started_at):
        if future.done():
            return
        elapsed = time.monotonic() - started_at
        error = (
            f"asynchronous PPO update still running after {elapsed:.1f}s "
            f"(limit {POCA_ASYNC_UPDATE_DEADLINE_SECONDS:.0f}s); "
            "optimizer state cannot be saved safely while the update is stuck"
        )
        from bees_process_safety import write_managed_health

        try:
            write_managed_health("error", error=error)
            print(f"[Bees liveness] {error}", file=sys.stderr, flush=True)
            faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
        finally:
            # Killing a CUDA training thread in-process would leave parameters and
            # Adam moments partially modified. Terminate the learner instead;
            # the managed supervisor restarts it from its last valid checkpoint.
            os._exit(75)

    def _ensure_poca_pipeline_state(trainer):
        from collections import deque
        from concurrent.futures import ThreadPoolExecutor

        if getattr(trainer, "_bees_poca_update_executor", None) is None:
            trainer._bees_poca_update_executor = ThreadPoolExecutor(
                max_workers=1,
                thread_name_prefix="bees-poca-update",
            )
            trainer._bees_poca_update_future = None
            trainer._bees_poca_update_deadline = None
        if getattr(trainer, "_bees_poca_staged_trajectories", None) is None:
            # Checkpoint saves may close the executor while already admitted
            # trajectories remain staged. Reopening it must not drop them.
            trainer._bees_poca_staged_trajectories = deque()
            trainer._bees_poca_staged_experiences = 0

    def _can_stage_compact_observations(trainer):
        from mlagents.torch_utils import default_device
        from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider

        return (default_device().type == "cuda" and _poca_dual_options_compatible()
                and trainer.policy.sequence_length == 1
                and _is_bees_action_spec(trainer.policy.behavior_spec.action_spec)
                and not getattr(trainer.optimizer, "_bees_factorized_poca", False)
                and all(isinstance(provider, ExtrinsicRewardProvider)
                        for provider in trainer.optimizer.reward_signals.values()))

    def _prepare_staged_compact_observations(policy, buffer, *, memory_available=None):
        try:
            return _prepare_poca_observation_chunk(policy,buffer,memory_available=memory_available)
        except MemoryError:
            print("[Bees PPO compact] CPU observation preparation exhausted memory; using fallback",flush=True)
            return None

    def _stage_compact_observations(trainer, buffer):
        if not _can_stage_compact_observations(trainer):
            return None
        return _prepare_staged_compact_observations(trainer.policy, buffer)

    def _can_append_poca_rows_directly(trainer, trajectory_buffer):
        from mlagents.trainers.trainer.rl_trainer import RLTrainer
        return (original_poca_append_update_buffer is RLTrainer._append_to_update_buffer
                and trainer.trainer_settings.network_settings.memory is None
                and trajectory_buffer.check_length(list(trajectory_buffer.keys())))

    def _append_poca_rows(trainer, trajectory_buffer, *, direct=None, observations=None):
        # Sequence-one resequencing is exactly a checked full-field extend.
        # Borrow prepared observation references instead of appending the
        # original rows and replacing the same range in a second pass.
        if direct is None:
            direct = _can_append_poca_rows_directly(trainer, trajectory_buffer)
        if direct:
            if trainer.should_still_train:
                target = trainer.update_buffer
                before = target.num_experiences
                for key,field in trajectory_buffer.items():
                    incoming = observations.get(key,field) if observations is not None else field
                    if isinstance(incoming,(TypedActionField,TypedObservationField)):
                        incoming.append_to(target,key)
                    else:
                        destination = target[key]
                        if isinstance(destination,(TypedActionField,TypedObservationField)):
                            destination = target[key] = destination.to_stock()
                        destination.extend(incoming)
                if observations is not None:
                    target._bees_compact_buffer_rows = True
                if _can_stage_compact_observations(trainer):
                    chunks = [] if before == 0 else getattr(target, "_bees_action_chunks", None)
                    if chunks is not None:
                        part = getattr(trajectory_buffer, "_bees_prepared_actions", None)
                        if part is None:
                            part = _prepare_poca_action_chunk(trajectory_buffer)
                        if part[0] == target.num_experiences - before:
                            targets = getattr(trajectory_buffer,"_bees_finalized_targets",None) or {}
                            for key,array in targets.items():
                                if len(array)==part[0] and len(trajectory_buffer[key])==part[0]:
                                    part[1][key] = array
                            chunks.append(part)
                        else:
                            chunks = None
                    target._bees_action_chunks = chunks
                    trajectory_buffer._bees_prepared_actions = None
                    trajectory_buffer._bees_finalized_targets = None
            return None
        from bees_poca_compact_observations import restore_completed_observation_rows
        restore_completed_observation_rows(trajectory_buffer)
        restore_completed_observation_rows(trainer.update_buffer)
        restore_typed_buffer_fields(trajectory_buffer)
        restore_typed_buffer_fields(trainer.update_buffer)
        return original_poca_append_update_buffer(trainer, trajectory_buffer)

    def compact_poca_append_update_buffer(self, trajectory_buffer):
        # Stock bookkeeping remains authoritative. Transfer observation
        # ownership to lossless compact storage only after value/return
        # evaluation and an exact sequence-one append.
        from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil
        from bees_poca_compact_observations import (
            PreparedObservationChunks, replace_completed_observation_rows,
        )

        if getattr(self.optimizer, "_bees_factorized_poca", False):
            _compact_factorized_poca_buffer_group_observations(trajectory_buffer)
            return _append_poca_rows(self, trajectory_buffer)
        before = self.update_buffer.num_experiences
        chunks = getattr(self.update_buffer,"_bees_observation_chunks",None)
        eligible = _can_stage_compact_observations(self)
        # The stock feed-forward extrinsic POCA optimizer reads only
        # current observations/actions and finalized targets. Match the
        # lean upload schema even across older collectors/checkpoints.
        from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider
        providers = self.optimizer.reward_signals
        from mlagents.trainers.trainer.rl_trainer import RLTrainer
        lean = (original_poca_append_update_buffer is RLTrainer._append_to_update_buffer
                and self.policy.sequence_length==1
                and self.trainer_settings.network_settings.memory is None
                and len(providers)==1 and type(providers.get("extrinsic")) is ExtrinsicRewardProvider
                and getattr(providers["extrinsic"].evaluate,"__func__",None) is ExtrinsicRewardProvider.evaluate
                and providers["extrinsic"].gamma==1.0 and self.hyperparameters.lambd==1.0)
        if lean:
            from bees_wan_transport import drop_unused_feedforward_extrinsic_fields
            drop_unused_feedforward_extrinsic_fields(trajectory_buffer)

        # Summary/checkpoint crossings use the exact per-trajectory step
        # and stats order, but must not force the next PPO buffer back to
        # the old accumulated columns.
        target = self.update_buffer
        if (lean and eligible and self.should_still_train
                and (not before or isinstance(target, _PocaPreparedUpdateBuffer))
                and _can_append_poca_rows_directly(self, trajectory_buffer)):
            action = getattr(trajectory_buffer, "_bees_prepared_actions", None)
            part = getattr(trajectory_buffer, "_bees_prepared_observations", None)
            replacements = getattr(trajectory_buffer, "_bees_completed_observation_rows", None)
            keys = set(trajectory_buffer.keys())
            if action is not None:
                for key, array in (getattr(trajectory_buffer, "_bees_finalized_targets", None) or {}).items():
                    if key in keys and len(array) == action[0] == len(trajectory_buffer[key]):
                        action[1][key] = array
            record = _PocaPreparedUpdateBuffer.record(trajectory_buffer, part, action,
                                                       replacements, keys)
            if record is not None and (not before or target.keys() == keys):
                if not before:
                    target = self.update_buffer = _new_poca_prepared_buffer(self,keys,[part])
                target.retain([record])
                target._bees_action_chunks.append(action)
                chunks = target._bees_observation_chunks
                try:
                    if chunks is not None and chunks.rows == before:
                        chunks.append(part)
                    else:
                        target._bees_observation_suffix[before] = part
                except MemoryError:
                    print("[Bees PPO compact] observation chunk registration exhausted memory; using fallback",flush=True)
                    target._bees_observation_chunks = None
                trajectory_buffer._bees_prepared_actions = None
                trajectory_buffer._bees_finalized_targets = None
                trajectory_buffer._bees_prepared_observations = None
                trajectory_buffer._bees_completed_observation_rows = None
                return None

        if isinstance(target, _PocaPreparedUpdateBuffer):
            self.update_buffer = target.materialize()
            chunks = getattr(self.update_buffer, "_bees_observation_chunks", None)
        if lean:
            drop_unused_feedforward_extrinsic_fields(self.update_buffer)
        if before==0 and eligible:
            chunks = PreparedObservationChunks()
            self.update_buffer._bees_observation_suffix = {}
        part = getattr(trajectory_buffer,"_bees_prepared_observations",None)
        trajectory_buffer._bees_prepared_observations = None
        replacements = getattr(trajectory_buffer, "_bees_completed_observation_rows", None)
        if replacements is not None:
            replacements = {key:rows for key,rows in replacements.items()
                            if key in trajectory_buffer}
        trajectory_buffer._bees_completed_observation_rows = None
        direct = _can_append_poca_rows_directly(self, trajectory_buffer)
        if (eligible and direct and replacements is not None and part is not None
                and part["rows"] == trajectory_buffer.num_experiences
                and all(len(trajectory_buffer[key]) == len(rows)
                        for key, rows in replacements.items())):
            result = _append_poca_rows(self, trajectory_buffer, direct=True,
                                       observations=replacements)
            target = self.update_buffer
            after = target.num_experiences
            if after > before:
                try:
                    if chunks is not None and chunks.rows == before:
                        chunks.append(part)
                    else:
                        target._bees_observation_suffix[before] = part
                except MemoryError:
                    print("[Bees PPO compact] observation append exhausted memory; using fallback",flush=True)
                    chunks = None
                target._bees_observation_chunks = chunks
            return result
        result = _append_poca_rows(self, trajectory_buffer, direct=direct)
        target = self.update_buffer
        after = target.num_experiences
        if not eligible or after==before:
            return result
        # Stock resequencing may copy rows even at sequence length one.
        # Use a view of the actual append when object identity differs.
        # Never attach packed metadata derived from different rows.
        source = trajectory_buffer
        valid = part is not None and after-before==part["rows"]
        if valid:
            focal_key = ObsUtil.get_name_at(0)
            group_key = GroupObsUtil.get_name_at(0)
            valid = (all(target[focal_key][before+i] is row
                         for i,row in enumerate(source[focal_key]))
                     and all(len(target[group_key][before+i])==len(group)
                             and all(left is right for left,right in
                                     zip(target[group_key][before+i],group))
                             for i,group in enumerate(source[group_key])))
        if not valid:
            source = _poca_observation_slice(target,before,after)
            part = _stage_compact_observations(self,source)
        if part is not None and part["rows"]==after-before:
            try:
                # Even when an earlier chunk failed, release these dense
                # rows now. Retain contiguous prefix metadata; recover
                # the missing suffix in bounded chunks at update time.
                if chunks is not None and chunks.rows==before:
                    chunks.append(part)
                else:
                    target._bees_observation_suffix[before] = part
                replace_completed_observation_rows(target,source,before,part)
            except MemoryError:
                chunks = None
        target._bees_observation_chunks = chunks
        return result

    def _poca_bookkeeping_boundary(trainer):
        summary = trainer._next_summary_step or trainer._get_next_interval_step(trainer.summary_freq)
        save = trainer._next_save_step or trainer._get_next_interval_step(
            trainer.trainer_settings.checkpoint_interval)
        steps = [step for step in (summary, save) if step > trainer.get_step]
        return min(steps) if steps else None

    def _poca_next_cache_lanes(trainer):
        plan = getattr(trainer,"_bees_poca_next_cache",None)
        if not plan:
            return 0
        # The one worker may use the bounded observation CPU lane.
        lanes = (0 if plan[2].done() else
                 1 if (getattr(plan[2],"_bees_observation_prefix",0)
                       or _poca_preview_cpu_future(plan[2]).done()) else 2)
        if not lanes and plan[0] is None:
            # Release the retired numerical batch once its worker finishes.
            trainer._bees_poca_next_cache = None
        return lanes

    def _retire_poca_next_cache(trainer, plan):
        """Release an unusable preview, retaining only outstanding lane ownership."""
        _,_,prepared_future = plan
        prepared_future.cancel()
        trainer._bees_poca_next_cache = (
            (None,None,prepared_future) if not prepared_future.done() else None
        )

    def _invalidate_poca_next_cache(trainer):
        plan = getattr(trainer,"_bees_poca_next_cache",None)
        if plan and plan[0] is not None:
            _retire_poca_next_cache(trainer,plan)

    def _schedule_poca_next_cache(trainer):
        """Incrementally register the next FIFO update on the existing CPU lanes."""
        plan = getattr(trainer,"_bees_poca_next_cache",None)
        if plan is False or _poca_profile_pending():
            return
        accepted = trainer.update_buffer.num_experiences
        prior_parts,prior_actions,prior_rows = (),(),0
        prior_metadata = registered = None
        if plan:
            if plan[0] is None:
                if _poca_next_cache_lanes(trainer):
                    return
                trainer._bees_poca_next_cache = None
            else:
                prior_metadata = getattr(plan[2],"_bees_observation_prefix",None)
                if prior_metadata is None or not plan[2].done():
                    return
                prior_rows = prior_metadata[0]
                prior_parts,prior_actions = plan[:2]
                registered = plan[2].result()
        # Stock POCA 1.1.0 requires size > buffer_size.
        target = int(trainer.hyperparameters.buffer_size)+1
        ready_rows = accepted+trainer._bees_poca_staged_experiences
        full = ready_rows>=target
        active = getattr(trainer,"_bees_poca_update_future",None)
        if not full:
            # Register closed preparation cohorts while the previous model
            # is busy, not on every individual trajectory or empty poll.
            if (accepted or active is None or active.done()
                    or ready_rows-prior_rows<POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
                    or (prior_rows and registered is None)):
                return
        from bees_runtime_capacity import PocaExecutor,poca_stage_workers
        from bees_native_observation_pack import available as native_gather_available
        if not _can_stage_compact_observations(trainer) or not native_gather_available():
            trainer._bees_poca_next_cache = False
            return
        cpus,available = _poca_cpu_resources()
        busy = (sum(not future.done() for future, _ in
                    (getattr(trainer,"_bees_poca_preparation",None) or ()))
                +sum(not future.done() for _, future in
                     (getattr(trainer,"_bees_poca_value_input",None) or ())))
        if busy+(2 if full else 1)>poca_stage_workers(cpus):
            return
        # Only a narrow metadata union and final numerical tensors are
        # allocated. Leave the normal reserve and room for the active PPO.
        if (cpus<8 or available is None
                or available<POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES+2*1024**3):
            return
        admitted_parts,admitted_actions = (),()
        if accepted:
            buffer = trainer.update_buffer
            if not isinstance(buffer,_PocaPreparedUpdateBuffer) or buffer._stock is not None:
                return
            chunks = buffer._bees_observation_chunks
            if (chunks is None or chunks.rows!=accepted or not chunks.defer_registration
                    or len(chunks.chunks)!=len(buffer._bees_action_chunks)):
                return
            admitted_parts,admitted_actions = chunks.chunks,buffer._bees_action_chunks
            if any("fingerprints" not in part or "weapons" not in part
                   or part["rows"]!=action[0]
                   or (part["groups"].shape[1] and part.get("wire_identities") is None)
                   for part,action in zip(admitted_parts,admitted_actions)):
                return
        # Before admission, extend closed registered cohorts by their suffix.
        # After admission begins, the authoritative prefix and the remaining
        # ready deque together identify the same full numerical preview.
        # The final frozen-buffer identity check still governs ownership.
        staged = trainer._bees_poca_staged_trajectories
        continuing = not full and registered is not None
        parts,actions = [],[]
        if continuing:
            from itertools import islice
            rows,pool_rows,group_width,presence_widths = prior_metadata
            presence_widths = dict(presence_widths)
            records = islice(staged,len(prior_parts),None)
        else:
            parts = list(admitted_parts)
            actions = list(admitted_actions)
            rows = accepted
            pool_rows = sum(len(part["pool"]) for part in parts)
            group_width = max((part["groups"].shape[1] for part in parts),default=0)
            presence_widths = {}
            for part in parts:
                for name,mask in part["presence"].items():
                    presence_widths[name] = max(presence_widths.get(name,0),
                                                mask.shape[1]*mask.dtype.itemsize)
            records = iter(staged)
        for trajectory,buffer in records:
            if rows>=target:
                break
            part = getattr(buffer,"_bees_prepared_observations",None)
            action = getattr(buffer,"_bees_prepared_actions",None)
            count = len(trajectory.steps)
            if (not count or part is None or action is None
                    or part["rows"]!=count or action[0]!=count
                    or getattr(buffer,"_bees_prepared_mc",None) is None
                    or getattr(buffer,"_bees_completed_observation_rows",None) is None
                    or "fingerprints" not in part or "weapons" not in part
                    or (part["groups"].shape[1] and part.get("wire_identities") is None)):
                # An incompatible immutable FIFO record cannot become a
                # compatible preview during this update. Capacity failures,
                # in contrast, can be retried when existing work retires.
                trainer._bees_poca_next_cache = False
                return
            parts.append(part)
            actions.append(action)
            rows += count
            pool_rows += len(part["pool"])
            group_width = max(group_width,part["groups"].shape[1])
            for name,mask in part["presence"].items():
                presence_widths[name] = max(presence_widths.get(name,0),
                                            mask.shape[1]*mask.dtype.itemsize)
            if rows>=target:
                break
        if not parts or (full and rows<target):
            return
        if continuing:
            parts = prior_parts+tuple(parts)
            actions = prior_actions+tuple(actions)
        if (not continuing and registered is not None
                and (len(parts)<len(prior_parts)
                     or not all(a is b for a,b in zip(parts,prior_parts))
                     or not all(a is b for a,b in zip(actions,prior_actions)))):
            # An unadmitted prefix may change at a bookkeeping boundary.
            # Never reuse registration for different observation identities.
            registered = None
            prior_parts = ()
        # Bound final row metadata and the worst-case padded group actions
        # independently of the shared packed blocks. Large fleets can use
        # the ordinary sequential assembly when headroom is tight.
        metadata_bytes = (pool_rows*(512+sum(presence_widths.values()))
                          +rows*(512+160*group_width))
        if available < POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES+max(
                2*1024**3,2*metadata_bytes+256*1024**2):
            return
        executor = getattr(trainer,"_bees_poca_stage_executor",None)
        if executor is None:
            executor = trainer._bees_poca_stage_executor = PocaExecutor("stage")
        prefix_parts = len(prior_parts) if registered is not None else 0
        if not full:
            # A completed preparation task retires all its records together,
            # so a partial (below-target) prefix ends at a closed cohort.
            # Transfer only new descriptors to the existing registration.
            focal_capacity = target + max(1, int(getattr(trainer.trainer_settings, "time_horizon", 1)))
            future = executor.submit(_poca_register_observation_prefix,registered,
                                     [dict(part) for part in parts[prefix_parts:]],focal_capacity)
            future._bees_observation_prefix = (rows,pool_rows,group_width,presence_widths)
            trainer._bees_poca_next_cache = (tuple(parts),tuple(actions),future)
            return
        # Snapshot descriptors, not their arrays. A compatibility fallback
        # may mutate the original dictionaries before preparation retires.
        source = _PocaPreparedUpdateBuffer(set(actions[0][1]) | set(actions[0][2]),
                                            defer_registration=True)
        source.num_experiences = rows
        source._bees_action_chunks = [(count,dict(fixed),dict(grouped))
                                      for count,fixed,grouped in actions]
        source._bees_observation_chunks.append_many([dict(part) for part in parts])
        from bees_hub_live_metrics import secondary_learner_share
        # The existing lookahead worker uses the active update's admission
        # gate. Dedicated-device eager execution and retained graph replay
        # can overlap transfers; capture and workspace sampling cannot.
        share = secondary_learner_share()
        preload_device = (next(trainer.policy.actor.parameters()).device
                          if active is not None and not active.done() else None)
        workspace = getattr(trainer.optimizer,"_bees_single_device_workspace",None)
        from concurrent.futures import Future
        cpu_ready = Future()
        future = executor.submit(_prepare_poca_static_lookahead,trainer.optimizer,source,
                                 preload_device,workspace,int(trainer.hyperparameters.batch_size),active,
                                 trainer.hyperparameters.num_epoch>1 and not share,bool(share),
                                 (registered,prefix_parts) if registered is not None else None,
                                 cpu_ready=cpu_ready)
        future._bees_cpu_ready = cpu_ready
        future.add_done_callback(lambda completed: _poca_finish_preview_cpu(completed, cpu_ready))
        # Retain the transfer ownership on the existing future. A stale
        # preview can be retired on the CPU, but its GPU allocation must
        # finish before a different optimizer starts measuring/capturing.
        future._bees_preload_gate = getattr(active,"_bees_preload_gate",None)
        trainer._bees_poca_next_cache = (tuple(parts),tuple(actions),future)

    def _poca_shared_critic_eligible(trainer):
        from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
        body = trainer.optimizer.critic.network_body
        return (next(trainer.optimizer.critic.parameters()).device.type=="cuda"
                and type(body) is MultiAgentNetworkBody
                and getattr(body.observation_encoder,"_bees",False)
                and hasattr(body,"_current_max_agents")
                and len(getattr(body.observation_encoder,"processors",()))==1
                and set(trainer.optimizer.reward_signals)=={"extrinsic"}
                and trainer.optimizer.reward_signals["extrinsic"].gamma==1.0
                and trainer.hyperparameters.lambd==1.0)

    def _ready_poca_shared_cache(trainer):
        plan = getattr(trainer,"_bees_poca_next_cache",None)
        if not plan or plan[0] is None or getattr(plan[2],"_bees_observation_prefix",0):
            return None
        ready = _poca_preview_cpu_future(plan[2])
        if not ready.done() or ready.cancelled() or not _poca_shared_critic_eligible(trainer):
            return None
        cache = ready.result()
        if cache is None or not cache.get("compact_observations_staged"):
            return None
        return plan,cache

    def _poca_shared_cache_span(trainer, ready, buffers, *, before=None):
        """Resolve an exact current or projected FIFO span on the owner thread."""
        from bisect import bisect_left

        if ready is None or not buffers:
            return None
        plan,cache = ready
        if any(getattr(buffer,"_bees_prepared_mc",None) is None for buffer in buffers):
            return None
        parts = [getattr(buffer,"_bees_prepared_observations",None) for buffer in buffers]
        actions = [getattr(buffer,"_bees_prepared_actions",None) for buffer in buffers]
        if any(part is None for part in parts) or any(action is None for action in actions):
            return None
        target = trainer.update_buffer
        accepted = target.num_experiences
        position = 0
        offsets = cache["_bees_prefix_offsets"]
        if accepted:
            if not isinstance(target,_PocaPreparedUpdateBuffer) or target._stock is not None:
                return None
            chunks = target._bees_observation_chunks
            if chunks is None or chunks.rows!=accepted:
                return None
            position = len(chunks.chunks)
            if (not position or position>len(plan[0])
                    or chunks.chunks[-1] is not plan[0][position-1]
                    or accepted!=offsets[position]):
                return None
        before = accepted if before is None else before
        if before<accepted:
            return None
        position = bisect_left(offsets,before,lo=position)
        end = position+len(parts)
        if (end>len(plan[0]) or offsets[position]!=before
                or not all(a is b for a,b in zip(parts,plan[0][position:end]))
                or not all(a is b for a,b in zip(actions,plan[1][position:end]))):
            return None
        size = sum(part["rows"] for part in parts)
        if (not size or before+size!=offsets[end] or before+size>cache["size"]):
            return None
        return cache,parts,actions,before,size,next(trainer.optimizer.critic.parameters()).device

    def _build_shared_poca_value_input(span, trajectories, share, *, prepare=False,
                                       staging_budget=0):
        """Build critic metadata against the upcoming optimizer's own storage.

        The worker reads immutable CPU metadata; only the owner records a
        resident pool's consuming GPU stream.
        """
        import numpy as np
        from bees_poca_compact_observations import CompactObservationPool

        if span is None:
            return None
        cache,parts,actions,before,size,device = span
        bootstrap = _poca_observed_bootstrap_members(trajectories)
        if bootstrap is None:
            return None
        limits = {key:max(part["limits"][key] for part in parts)
                  for key in parts[0]["limits"]}
        preload = cache.get("_preloaded_static_inputs")
        if (preload is not None
                and type(preload[0]) is CompactObservationPool
                and preload[0].device==device
                and preload[0]._device_offsets is not None
                and preload[0]._device_positions is not None):
            pool,fixed,_,_ = preload
        else:
            # The complete CPU union is equally authoritative. Gather only
            # the current critic's selected compact rows, not a second union.
            pool,fixed = cache["current_obs"][0],cache
        group = cache["groupmate_obs"]
        if (not isinstance(pool,CompactObservationPool)
                or (pool.device.type!="cpu" and pool.device!=device)
                or not isinstance(group,_PocaPackedGroupObs) or group.focal_ids is None
                or cache.get("_dual_focal_presence") is None
                or not all(entry is None or entry.presence is not None
                           for field in group.fields for entry in field)):
            return None
        indices = np.arange(before,before+size,dtype=np.int64)
        counts = cache["groupmate_counts"][before:before+size]
        if not np.array_equal(counts,_poca_prepared_group_counts(parts,size)):
            return None
        maximum = int(counts.max(initial=0))
        if maximum:
            from mlagents.trainers.buffer import BufferKey
            compact = fixed.get("compact_group_actions")
            if compact is None:
                if (len(fixed.get("group_continuous",()))<maximum
                        or len(fixed.get("group_discrete",()))<maximum):
                    return None
                cursor = 0
                for rows,_,grouped in actions:
                    stop = cursor+rows
                    for key in (BufferKey.GROUP_CONTINUOUS_ACTION,
                                BufferKey.GROUP_DISCRETE_ACTION):
                        group_action = grouped.get(key)
                        if (not isinstance(group_action,_PocaIndexedGroupChunk)
                                or not np.array_equal(group_action.lengths,counts[cursor:stop])):
                            # Empty groups use an empty tuple in native chunks.
                            if not (isinstance(group_action,tuple) and not group_action
                                    and not counts[cursor:stop].any()):
                                return None
                    cursor = stop
        # Narrow to exactly the cohort's existing structured slot limits.
        # Every selected focal and group row keeps its original global ID.
        def narrow(presence):
            return {name:mask[:,:limits.get(name,mask.shape[1])]
                    for name,mask in presence.items()}
        fields = tuple(tuple(None if entry is None else _PocaPackedGroupPosition(
            entry.lookup,pool,narrow(entry.presence)) for entry in field[:maximum])
            for field in group.fields)
        source = {
            "current_obs":[pool],"groupmate_counts":cache["groupmate_counts"],
            "_bees_first_scalars_present":cache.get("_bees_first_scalars_present",False),
            "_dual_focal_presence":narrow(cache["_dual_focal_presence"]),
            "groupmate_obs":_PocaPackedGroupObs(fields,group.nbytes,
                input_rows=group.input_rows,unique_rows=group.unique_rows,focal_ids=group.focal_ids),
            "compact_group_actions":fixed.get("compact_group_actions"),
        }
        if pool.device.type == "cuda":
            # Keep the exact CPU aliases for a borrowed secondary shard.
            # Its group actions must also come from the CPU table, never
            # through the primary GPU's resident allocation.
            cpu_pool = cache["current_obs"][0]
            cpu_fields = tuple(tuple(None if entry is None else _PocaPackedGroupPosition(
                entry.lookup,cpu_pool,entry.presence) for entry in field)
                for field in fields)
            source["_cpu_group_source"] = {
                **source, "current_obs":[cpu_pool],
                "groupmate_obs":_PocaPackedGroupObs(cpu_fields,group.nbytes,
                    input_rows=group.input_rows,unique_rows=group.unique_rows,
                    focal_ids=group.focal_ids),
                "compact_group_actions":cache.get("compact_group_actions"),
            }
            source["_cpu_group_fixed"] = cache
        plans = (_poca_value_forward_plans(source,indices,counts,share,
                                             staging_budget=staging_budget)
                 if prepare else None)
        return {"merged":None,"counts":counts,"limits":limits,"source":source,
                "forward_plans":plans,
                "moments":_poca_merge_focal_moments(parts) if prepare else None,
                "valid_rows":_poca_groupmate_valid_row_indices(counts),
                "bootstrap_members":bootstrap,"group_actions":None,
                "shared_indices":indices,"shared_fixed":fixed,"shared_cache":cache}

    def _prepare_scheduled_poca_value_input(span, trajectories, buffers, parts,
                                           limits, critic_only, share, staging_budget):
        if span is not None:
            result = _build_shared_poca_value_input(
                span,trajectories,share,prepare=True,staging_budget=staging_budget)
            if result is not None:
                return result
        return _prepare_poca_value_input(
            trajectories,buffers,parts,limits,critic_only,share,staging_budget)

    def _shared_poca_value_input(trainer, trajectories, buffers):
        from bees_hub_live_metrics import secondary_learner_share
        span = _poca_shared_cache_span(trainer,_ready_poca_shared_cache(trainer),buffers)
        return _build_shared_poca_value_input(span,trajectories,secondary_learner_share())

    def _record_shared_poca_value_input(prepared):
        # The completed device preload is immutable. Record its consumer
        # before any later freshness rejection can release the backing.
        if prepared is None or "shared_cache" not in prepared:
            return
        from mlagents.torch_utils import torch
        cache = prepared["shared_cache"]
        pool = prepared["source"]["current_obs"][0]
        if pool.device.type=="cuda":
            stream = torch.cuda.current_stream(pool.device)
            if cache.get("_bees_critic_consumer_stream")!=stream:
                for tensor in (pool.values,pool._device_offsets,pool._device_positions,
                               getattr(pool,"_resident_feature_lookup",None)):
                    if tensor is not None:
                        tensor.record_stream(stream)
                def record(tensor):
                    if tensor.device.type=="cuda":
                        tensor.record_stream(stream)
                    return tensor
                _poca_transform_selected_minibatch(prepared["shared_fixed"],record)
                cache["_bees_critic_consumer_stream"] = stream

    def _schedule_poca_value_input(trainer, step, boundary):
        """Prepare up to two closed FIFO critic cohorts on spare CPU lanes."""
        if not trainer.threaded or not _can_stage_compact_observations(trainer):
            return
        body = trainer.optimizer.critic.network_body
        if (next(trainer.optimizer.critic.parameters()).device.type != "cuda"
                or not getattr(body.observation_encoder, "_bees", False)
                or len(getattr(body.observation_encoder, "processors", ())) != 1):
            return
        staged = trainer._bees_poca_staged_trajectories
        pending = getattr(trainer, "_bees_poca_value_input", None)
        if pending is None:
            from collections import deque
            pending = trainer._bees_poca_value_input = deque()
        if not staged or len(pending)>=2:
            return
        from bees_hub_live_metrics import secondary_learner_share
        preview = getattr(trainer,"_bees_poca_next_cache",None)
        active = getattr(trainer,"_bees_poca_update_future",None)
        if (preview and preview[0] is not None
                and not _poca_preview_cpu_future(preview[2]).done()
                and not getattr(preview[2],"_bees_observation_prefix",0)
                and active is not None and not active.done()
                and not trainer.update_buffer.num_experiences
                and _poca_shared_critic_eligible(trainer)):
            # The previous optimizer still owns the model. Prefer the
            # one full-update numerical cache over duplicate cohort plans.
            # Once the model is available, ordinary critic preparation
            # resumes immediately if the preview has not completed.
            return
        ready = _ready_poca_shared_cache(trainer)

        # Existing plans are a prefix of the ready deque. Never schedule
        # past a bookkeeping boundary or an unsupported trajectory.
        remaining = iter(staged)
        for expected, _ in pending:
            for identity in expected:
                record = next(remaining,None)
                if record is None or id(record[1])!=identity:
                    return
                step += len(record[0].steps)

        # The drain closes its final cohort at the first whole trajectory
        # reaching the PPO threshold. Use the same projected step here.
        update_end = trainer.get_step-int(trainer.update_buffer.num_experiences)+int(
            trainer.hyperparameters.buffer_size)+1
        if step>=update_end:
            return
        candidates = []
        trajectories,buffers,parts = [],[],[]
        count = 0
        def close():
            nonlocal trajectories,buffers,parts,count,step
            if buffers:
                before = trainer.update_buffer.num_experiences+step-trainer.get_step
                candidates.append((trajectories,buffers,parts,before))
                step += count
                trajectories,buffers,parts,count = [],[],[],0

        for trajectory,buffer in remaining:
            rows = len(trajectory.steps)
            if not rows or (boundary is not None and step+count+rows>=boundary):
                close()
                break
            if count and count+rows>POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES:
                close()
                if len(pending)+len(candidates)>=2:
                    break
            part = getattr(buffer,"_bees_prepared_observations",None)
            if (getattr(trajectory,"observed_team_tail",None) is None
                    or part is None or part["rows"]!=rows):
                break
            trajectories.append(trajectory)
            buffers.append(buffer)
            parts.append(part)
            count += rows
            if step+count>=update_end:
                close()
                break
            if count>=POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES:
                close()
                if len(pending)+len(candidates)>=2:
                    break
        if not candidates:
            return

        cpus,available = _poca_cpu_resources()
        from bees_runtime_capacity import poca_stage_workers,PocaExecutor
        lanes = poca_stage_workers(cpus)
        preparing = (sum(not future.done() for future, _ in
                         getattr(trainer,"_bees_poca_preparation",()))
                     +_poca_next_cache_lanes(trainer))
        # Keep at least one lane for trajectory preparation and bound
        # retained critic plans independently of the PPO buffer size.
        capacity = min(2,lanes-1,max(0,lanes-preparing),
                       available//1024**3 if available is not None else 0)
        capacity -= len(pending)
        if capacity<=0:
            return
        executor = getattr(trainer,"_bees_poca_stage_executor",None)
        if executor is None:
            executor = trainer._bees_poca_stage_executor = PocaExecutor("stage")
        from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider
        critic_only = all(type(provider) is ExtrinsicRewardProvider
                          and getattr(provider.evaluate,"__func__",None) is ExtrinsicRewardProvider.evaluate
                          for provider in trainer.optimizer.reward_signals.values())
        share = secondary_learner_share() if _poca_secondary_retry_ready(trainer.optimizer) else 0
        for trajectories,buffers,parts,before in candidates[:capacity]:
            limits = {key:max(part["limits"][key] for part in parts)
                      for key in parts[0]["limits"]}
            # At most two plans are retained. Bound their combined pinned
            # staging to 128 MiB, and leave the existing memory reserve intact.
            staging_budget = min(64*1024**2, max(
                0,available-POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES)//2)
            span = _poca_shared_cache_span(trainer,ready,buffers,before=before)
            future = executor.submit(_prepare_scheduled_poca_value_input,span,trajectories,
                                     buffers,parts,limits,critic_only,share,staging_budget)
            pending.append((tuple(id(buffer) for buffer in buffers),future))

    def _take_poca_value_input(trainer, buffers):
        pending = getattr(trainer,"_bees_poca_value_input",None)
        if not pending:
            return None
        expected,future = pending[0]
        if expected==tuple(id(buffer) for buffer in buffers):
            pending.popleft()
            # A queued job must not hold the owner behind unrelated CPU
            # preparation. The existing inline path can take ownership.
            return None if future.cancel() else future.result()
        # A control boundary or stale filtering changed the cohort.
        # Cancel queued plans first, then join running readers before
        # bookkeeping can mutate their source parts.
        futures = [future for _,future in pending]
        pending.clear()
        running = [future for future in futures if not future.cancel()]
        for future in running:
            future.result()
        return None

    def _collect_poca_preparation(trainer, *, wait=False):
        """Retire finished CPU work in original queue order, never wait in advance()."""
        pending = getattr(trainer, "_bees_poca_preparation", None)
        if not pending:
            return False
        progress = False
        while pending:
            future, steps = pending[0]
            if not wait and not future.done():
                break
            # Only the trainer owns the ready deque and all bookkeeping.
            records = future.result()
            pending.popleft()
            trainer._bees_poca_preparing_experiences -= steps
            trainer._bees_poca_staged_trajectories.extend(records)
            trainer._bees_poca_staged_experiences += steps
            progress = True
        return progress

    def _release_prepared_wire_observations(trajectory, buffer, replacements):
        """Transfer exact observation ownership on the staging worker.

        Only the exclusively owned stock prepared WAN trajectory is eligible.
        Its original table can otherwise survive for the entire staged queue
        through either the four observation fields or the bootstrap tail.
        """
        from mlagents.trainers.buffer import AgentBufferField
        from bees_wan_transport import PreparedPocaTrajectory, _WireObservationRow, _BlockWireObservationRow

        convert = trajectory.to_agentbuffer
        owner = getattr(convert,"__self__",None)
        if (type(owner) is not PreparedPocaTrajectory or owner.buffer is not buffer
                or getattr(convert,"__func__",None) is not PreparedPocaTrajectory.to_agentbuffer
                or not any(isinstance(buffer[key],TypedObservationField) for key in replacements)
                or any(len(buffer[key])!=len(rows) for key,rows in replacements.items())):
            return replacements

        def detach(row):
            if isinstance(row,_BlockWireObservationRow):
                return row.detached()
            if isinstance(row,_WireObservationRow):
                # Preserve sparse bits, including NaNs and signed zeros,
                # without keeping the complete sealed upload alive.
                return CollectorObservation(row.width,bytes(row.occupancy),bytes(row.values))
            return row

        fields = {}
        for key,rows in replacements.items():
            if isinstance(rows,TypedObservationField):
                fields[key] = rows
            else:
                field = AgentBufferField(rows)
                field.padding_value = buffer[key].padding_value
                fields[key] = field
        next_obs = [detach(row) for row in owner.next_obs]
        next_group_obs = [[detach(row) for row in group] for group in owner.next_group_obs]
        # Commit only after constructing every replacement successfully.
        buffer.update(fields)
        owner.next_obs = next_obs
        owner.next_group_obs = next_group_obs
        buffer._bees_compact_buffer_rows = True
        return fields

    def _prepare_poca_records(trajectories, policy, factorized, compact, mc_provider=None,
                              release_wire=False, action_reservations=None):
        # Read only the immutable observation/action ABI and the exclusively
        # owned trajectories. No model, stats, broker or trainer mutation.
        import numpy as np
        records = []
        # Materialize only the narrow trajectory metadata; pack typed
        # observations across the entire bounded preparation cohort.
        available = _poca_cpu_resources()[1] if compact else None
        buffers = [materialize_poca_trajectory(trajectory,lean=release_wire)
                   for trajectory in trajectories]
        if release_wire:
            # Accept older full-buffer collectors too. Drop the unused
            # shifted fields before building any replacement observations.
            from bees_wan_transport import drop_unused_feedforward_extrinsic_fields
            for buffer in buffers:
                drop_unused_feedforward_extrinsic_fields(buffer)
        prepared = _prepare_poca_typed_cohort(policy,buffers,available) if compact else {}
        for index,(trajectory,buffer) in enumerate(zip(trajectories,buffers)):
            if factorized:
                _compact_factorized_poca_buffer_group_observations(buffer)
            else:
                part = prepared.pop(index,None)
                buffer._bees_prepared_observations = (part if part is not None else
                    _prepare_staged_compact_observations(policy,buffer,memory_available=available)
                    if compact else None)
                if compact:
                    buffer._bees_prepared_actions = _prepare_poca_action_chunk(buffer)
                    part = buffer._bees_prepared_observations
                    if part is not None:
                        from bees_poca_compact_observations import prepare_completed_observation_rows
                        try:
                            detach_wire = (release_wire and
                                getattr(trajectory,"observed_team_tail",None) is not None)
                            replacements = prepare_completed_observation_rows(
                                buffer,part,typed=detach_wire)
                            if detach_wire:
                                replacements = _release_prepared_wire_observations(
                                    trajectory,buffer,replacements)
                            buffer._bees_completed_observation_rows = replacements
                        except MemoryError:
                            print("[Bees PPO compact] completed-row preparation exhausted memory; using fallback",flush=True)
                            buffer._bees_completed_observation_rows = None
            # Undiscounted observed-team returns do not depend on the
            # critic. Prepare the exact stock reward evaluation and reverse
            # float32 recurrence while the optimizer is still running.
            # The owner thread keeps all baseline, episode and stats updates.
            tail = getattr(trajectory,"observed_team_tail",None)
            if mc_provider is not None and tail is not None:
                rewards = mc_provider.evaluate(buffer)*mc_provider.strength
                local = np.asarray(rewards,dtype=np.float32)
                continuation = float(tail)*mc_provider.strength
                if (local.ndim==1 and len(local)==buffer.num_experiences
                        and len(local) and np.isfinite(local).all()
                        and np.isfinite(continuation)):
                    reverse = local[::-1].copy()
                    reverse[0] = local[-1] + 1.0*np.asarray(continuation).reshape(-1)[0]
                    np.add.accumulate(reverse,dtype=local.dtype,out=reverse)
                    from mlagents.trainers.buffer import BufferKey
                    totals = (np.sum(buffer[BufferKey.ENVIRONMENT_REWARDS]),
                              np.sum(buffer[BufferKey.GROUP_REWARD]),
                              {"extrinsic":np.sum(rewards)})
                    buffer._bees_prepared_mc = ({"extrinsic":rewards},
                                                {"extrinsic":reverse[::-1]},totals)
            records.append((trajectory, buffer))
        _poca_write_staged_actions(records,action_reservations,policy.behavior_spec.action_spec)
        return records

    def _reserve_poca_staged_actions(trainer, trajectories, available):
        # Reserve whole trajectories in collection order. Workers write
        # disjoint slices, and views keep allocations alive through PPO.
        target = int(trainer.hyperparameters.buffer_size)+1
        horizon = max(1,int(getattr(trainer.trainer_settings,"time_horizon",1)))
        capacity = target+horizon
        row_bytes = (BEES_CONTINUOUS_ACTIONS*8 + len(BEES_DISCRETE_BRANCHES)*12
                     + sum(BEES_DISCRETE_BRANCHES)*4 + 9
                     + (BEES_CONTINUOUS_ACTIONS+len(BEES_DISCRETE_BRANCHES))*4 + 4)
        if (available is None or capacity*row_bytes>256*1024**2
                or available<POCA_PACKED_GROUP_CACHE_MIN_RAM_RESERVE_BYTES+1024**3):
            trainer._bees_staged_action_storage = None
            trainer._bees_idle_action_storage = None
            return None
        storage = getattr(trainer,"_bees_staged_action_storage",None)
        limit = getattr(trainer,"_bees_staged_action_limit",target)
        reservations = []
        for trajectory in trajectories:
            rows = len(trajectory.steps)
            if not rows or rows>capacity:
                reservations.append(None)
                continue
            if storage is None or storage.cursor+rows>storage.capacity:
                # At most one completed storage is retained. It cannot be
                # reclaimed until the frozen optimizer has finished all
                # host/GPU consumers of the preceding update.
                spare = getattr(trainer, "_bees_idle_action_storage", None)
                trainer._bees_idle_action_storage = None
                if spare is not None and spare.capacity == capacity:
                    spare.reset()
                    storage = spare
                else:
                    try:
                        storage = _PocaStagedActionStorage(capacity)
                    except MemoryError:
                        storage = None
                        reservations.append(None)
                        continue
            reservations.append((storage,storage.cursor))
            storage.cursor += rows
            if storage.cursor>=limit:
                storage = None
                limit = target
        trainer._bees_staged_action_storage = storage
        trainer._bees_staged_action_limit = limit
        return reservations

    def _stage_poca_trajectories(trainer, *, value_step=None, value_boundary=None):
        from collections import deque
        from mlagents.trainers.agent_processor import AgentManagerQueue

        if getattr(trainer, "_bees_poca_staged_trajectories", None) is None:
            trainer._bees_poca_staged_trajectories = deque()
            trainer._bees_poca_staged_experiences = 0
        if getattr(trainer, "_bees_poca_preparation", None) is None:
            trainer._bees_poca_preparation = deque()
            trainer._bees_poca_preparing_experiences = 0
        pending = trainer._bees_poca_preparation
        queried = _collect_poca_preparation(trainer)
        staged = trainer._bees_poca_staged_trajectories
        staged_experiences = int(trainer._bees_poca_staged_experiences)
        preparing = int(trainer._bees_poca_preparing_experiences)
        update = getattr(trainer, "_bees_poca_update_future", None)
        # At the untouched FIFO boundary, admit the shared full-update
        # cache before reserving separate critic or trajectory lanes.
        # This also covers the final preparation retiring just as the
        # preceding optimizer finishes. A projected step is not a boundary.
        if trainer.threaded and value_step is None:
            _schedule_poca_next_cache(trainer)
        if update is not None and update.done():
            return queried
        if trainer.threaded:
            if value_step is None:
                value_step = trainer.get_step
                value_boundary = _poca_bookkeeping_boundary(trainer)
            _schedule_poca_value_input(trainer,value_step,value_boundary)
        # Do not read cgroups, memory.stat and host memory on empty polls.
        # The ready deque has already been retired above.
        queue_snapshot = [(q,q.qsize()) for q in trainer.trajectory_queues]
        if not any(size for _,size in queue_snapshot):
            return queried
        staging_limit = int(trainer.hyperparameters.buffer_size) + POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
        resources = None
        if trainer.threaded and update is None:
            from bees_runtime_capacity import poca_stage_workers
            # The host CPU count is an upper bound on the cgroup lane
            # count. A full ready backlog cannot admit another task under
            # any lease, so skip repeated cgroup reads while draining it.
            maximum_ready = min(staging_limit,
                (poca_stage_workers(os.cpu_count() or 1)+1)*POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES)
            if staged_experiences+preparing >= maximum_ready:
                return queried
            resources = _poca_cpu_resources()
            cpus,_ = resources
            # Keep enough closed cohorts in flight to refill the CPU lanes
            # while the trainer consumes the preceding ready cohort.
            staging_limit = min(staging_limit,
                                (poca_stage_workers(cpus)+1)*POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES)
        if staged_experiences+preparing >= staging_limit:
            return queried

        factorized = bool(getattr(trainer.optimizer, "_bees_factorized_poca", False))
        compact = not factorized and _can_stage_compact_observations(trainer)
        policy = trainer.policy
        from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import ExtrinsicRewardProvider
        providers = trainer.optimizer.reward_signals
        provider = providers.get("extrinsic")
        mc_provider = (provider if compact and len(providers)==1
                       and type(provider) is ExtrinsicRewardProvider
                       and getattr(provider.evaluate,"__func__",None) is ExtrinsicRewardProvider.evaluate
                       and provider.gamma==1.0 and trainer.hyperparameters.lambd==1.0 else None)
        # Keep the stock/factorized fallback on the owner thread. The compact
        # feed-forward Bees path is independent of live parameters.
        async_prepare = trainer.threaded and compact
        from mlagents.trainers.trainer.rl_trainer import RLTrainer
        release_wire = (mc_provider is not None
                        and original_poca_append_update_buffer is RLTrainer._append_to_update_buffer
                        and trainer.trainer_settings.network_settings.memory is None)
        if async_prepare:
            from bees_runtime_capacity import poca_stage_workers
            # A full preparation pool cannot accept another task even at
            # host capacity. Avoid cgroup/psutil reads on blocked polls.
            # Completed followers can wait for FIFO retirement without
            # occupying a CPU lane. Their rows still count against staging_limit.
            active_preparation = sum(not future.done() for future, _ in pending)
            optimizer_ready = getattr(update, "_bees_optimizer_ready", None)
            cpu_phase = optimizer_ready is not None and not optimizer_ready.is_set()
            if ((cpu_phase and active_preparation)
                    or active_preparation >= poca_stage_workers(os.cpu_count() or 1)):
                # The one permitted CPU-phase staging lane is already busy.
                # Avoid repeatedly sampling cgroups on blocked owner polls.
                return queried
            cpus,available = resources if resources is not None else _poca_cpu_resources()
            # Preparation and optimizer input plans use distinct worker
            # pools. Do not serialize the next batch behind active PPO work.
            lanes = poca_stage_workers(cpus)
            lookahead = sum(not future.done() for _, future in
                            (getattr(trainer, "_bees_poca_value_input", None) or ()))
            reserved = (max(lookahead,int(bool(staged) and lanes>1))
                        +_poca_next_cache_lanes(trainer))
            width = max(1,lanes-reserved)
            if available is None:
                width = 1
            else:
                # Each task is a bounded compact cohort. Leave room for
                # its conversion workspace without reducing the storage pool.
                width = min(width,max(1,(available-512*1024**2)//(256*1024**2)))
            # During the current optimizer's CPU preparation, overlap one
            # independent trajectory cohort instead of blocking the owner
            # or starting the entire staging pool. GPU execution restores
            # the normal CPU lane budget at the existing readiness event.
            if cpu_phase:
                width = min(width, 1)
            if active_preparation >= width:
                return queried
            from bees_runtime_capacity import PocaExecutor
            executor = getattr(trainer, "_bees_poca_stage_executor", None)
            if executor is None:
                executor = trainer._bees_poca_stage_executor = PocaExecutor("stage")

        for trajectory_queue,remaining in queue_snapshot:
            drain = getattr(trajectory_queue, "_bees_drain_trajectories", None)
            while remaining > 0 and staged_experiences+preparing < staging_limit:
                if update is not None and update.done():
                    return queried
                if async_prepare and active_preparation >= width:
                    return queried
                if drain is None:
                    try:
                        trajectories = [trajectory_queue.get_nowait()]
                    except AgentManagerQueue.Empty:
                        break
                    removed = 1
                else:
                    budget = staging_limit-staged_experiences-preparing
                    if trainer.threaded:
                        # A compact preparation task is at most one critic
                        # cohort, except for an indivisible longer trajectory.
                        budget = min(budget, POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES)
                    trajectories, removed = drain(remaining, budget)
                    if not removed:
                        break
                remaining -= removed
                if not trajectories:
                    continue
                queried = True
                steps = sum(len(t.steps) for t in trajectories)
                if async_prepare:
                    reservations = (_reserve_poca_staged_actions(trainer,trajectories,available)
                                    if release_wire else None)
                    future = executor.submit(_prepare_poca_records, trajectories,
                                             policy, factorized, compact, mc_provider,release_wire,
                                             reservations)
                    pending.append((future, steps))
                    active_preparation += 1
                    preparing += steps
                    trainer._bees_poca_preparing_experiences = preparing
                else:
                    records = _prepare_poca_records(trajectories,policy,factorized,compact,
                                                    mc_provider,release_wire)
                    staged.extend(records)
                    staged_experiences += steps
                    trainer._bees_poca_staged_experiences = staged_experiences
                    if trainer.threaded:
                        # Return control before another potentially expensive
                        # fallback cohort; publication never waits a full buffer.
                        return queried
        return queried

    def _drain_prepared_poca_trajectories(trainer):
        staged = trainer._bees_poca_staged_trajectories
        pending = []
        pending_experiences = 0

        def remove_staged():
            trajectory, buffer = staged.popleft()
            trainer._bees_poca_staged_experiences = max(
                0,
                int(trainer._bees_poca_staged_experiences)
                - len(trajectory.steps),
            )
            return trajectory, buffer

        def still_current(trajectory, cohorts):
            current_lag = getattr(trajectory, "current_lag", None)
            if not callable(current_lag):
                return True
            # All members of a versioned upload cohort have identical
            # broker freshness. Query once per cohort immediately before
            # its batched value inference, never cache across batches.
            versions = getattr(trajectory, "policy_versions", None)
            if versions is None:
                valid = current_lag() is not None
            else:
                identity = (
                    id(trajectory.broker), tuple(sorted(versions.items())),
                    trajectory.control_epoch, trajectory.learning_team_epoch,
                )
                if identity not in cohorts:
                    cohorts[identity] = current_lag() is not None
                valid = cohorts[identity]
            if not valid:
                trajectory.mark_discarded()
                _invalidate_poca_next_cache(trainer)
            return valid

        def flush_pending():
            nonlocal pending
            nonlocal pending_experiences
            if not pending:
                return
            # Staging already released each remote reservation. Revalidate
            # the entire value-inference cohort with one broker transaction,
            # including stale-disposal accounting, just before it is used.
            cohorts = {}
            accepted = [True] * len(pending)
            grouped = {}
            for index, (trajectory, _) in enumerate(pending):
                request = getattr(trajectory, "consumption_request", None)
                if callable(request):
                    grouped.setdefault(trajectory.broker, []).append((index, trajectory))
                else:
                    accepted[index] = still_current(trajectory, cohorts)
            for owner, records in grouped.items():
                for start in range(0, len(records), 256):
                    chunk = records[start:start + 256]
                    lags = owner.consume_versioned_trajectories([
                        trajectory.consumption_request(delivered=False, ghost=False)
                        for _, trajectory in chunk
                    ])
                    if len(lags) != len(chunk):
                        raise RuntimeError("Incomplete broker freshness validation.")
                    for (index, trajectory), lag in zip(chunk, lags):
                        accepted[index] = trajectory.apply_consumption(
                            lag, delivered=False, ghost=False,
                        )
            if not all(accepted):
                # A rejected FIFO row makes the preview unusable. Release
                # its metadata before draining more trajectories, rather
                # than retaining an entire invalid batch until freeze.
                _invalidate_poca_next_cache(trainer)
            current = [record for record, keep in zip(pending, accepted) if keep]
            buffers = [record[1] for record in current]
            prepared_value_input = _take_poca_value_input(trainer, buffers)
            if current:
                trajectories = [record[0] for record in current]
                next_step = trainer.get_step + sum(len(t.steps) for t in trajectories)
                boundary = _poca_bookkeeping_boundary(trainer)
                # Refill worker lanes as each cohort is removed instead of
                # leaving them idle through the entire model-side drain.
                # FIFO ownership and the existing bookkeeping boundary stay
                # on this thread; submitted tasks only prepare immutable data.
                if trainer.threaded:
                    # The current cohort has been removed but has not
                    # advanced trainer.get_step yet. Schedule against the
                    # projected step before filling trajectory workers.
                    _stage_poca_trajectories(trainer,value_step=next_step,
                                             value_boundary=boundary)
                # A completed plan owns its exact source and placement.
                # Only assemble an inline shared span when no worker plan exists.
                if prepared_value_input is None:
                    prepared_value_input = _shared_poca_value_input(trainer,trajectories,buffers)
                _record_shared_poca_value_input(prepared_value_input)
                _process_prepared_poca_trajectory_batch(
                    trainer, trajectories, buffers,
                    prepared_value_input=prepared_value_input,
                )
            pending = []
            pending_experiences = 0

        # Return regularly to the CPU producer while model-side work is
        # running. Otherwise a full ready deque would starve the producer
        # until the entire next update had been assembled.
        processed = 0
        work_budget = (4*POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES if trainer.threaded
                       else float("inf"))
        # Yield at a completed critic cohort, rather than arbitrarily
        # splitting its FIFO prefix and discarding an already prepared plan.
        while staged and (processed<work_budget or pending) and not trainer._is_ready_update():
            trajectory, buffer = staged[0]
            trajectory_experiences = len(trajectory.steps)
            boundary = _poca_bookkeeping_boundary(trainer)

            if (pending and trainer.threaded
                    and trainer.update_buffer.num_experiences+pending_experiences
                        >trainer.hyperparameters.buffer_size):
                flush_pending()
                continue

            if (
                pending
                and boundary is not None
                and trainer.get_step
                + pending_experiences
                + trajectory_experiences
                >= boundary
            ):
                flush_pending()
                continue

            if (
                pending
                and pending_experiences + trajectory_experiences
                > POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
            ):
                flush_pending()
                continue

            trajectory, buffer = remove_staged()
            processed += trajectory_experiences
            if (
                not pending
                and boundary is not None
                and trainer.get_step != 0
                and trainer.get_step + trajectory_experiences >= boundary
            ):
                _take_poca_value_input(trainer, ())
                if still_current(trajectory, {}):
                    if getattr(trajectory, "observed_team_tail", None) is None:
                        original_poca_process_trajectory(trainer, trajectory)
                    else:
                        prepared = _shared_poca_value_input(trainer,[trajectory],[buffer])
                        _record_shared_poca_value_input(prepared)
                        _process_prepared_poca_trajectory_batch(
                            trainer,[trajectory],[buffer],prepared_value_input=prepared)
                continue

            if not trajectory.steps:
                flush_pending()
                _take_poca_value_input(trainer, ())
                if still_current(trajectory, {}):
                    original_poca_process_trajectory(trainer, trajectory)
                continue

            pending.append((trajectory, buffer))
            pending_experiences += trajectory_experiences

        flush_pending()

    def _finish_poca_async_update(trainer):
        future = getattr(trainer, "_bees_poca_update_future", None)
        if future is None or not future.done():
            return False
        deadline = getattr(trainer, "_bees_poca_update_deadline", None)
        if deadline is not None:
            deadline.cancel()
            trainer._bees_poca_update_deadline = None
        updated = future.result()
        trainer._bees_poca_update_future = None
        # Only a fully consumed FIFO span can be reused. The optimizer has
        # completed its GPU barrier, and later staged reservations would
        # have advanced the cursor or retained the same active storage.
        reclaim = getattr(future, "_bees_frozen_action_storage", None)
        if updated and reclaim is not None:
            completed_storage, end = reclaim
            if (completed_storage.cursor == end
                    and trainer._bees_staged_action_storage is not completed_storage):
                trainer._bees_idle_action_storage = completed_storage
        if updated:
            target = getattr(future, "_bees_frozen_target_tensor", None)
            if target is not None:
                trainer._bees_idle_target_tensor = target
        if updated and _POCA_OPTIMIZATIONS.diagnostics_enabled:
            from bees_hub_live_metrics import native_heap_profile_boundary
            native_heap_profile_boundary()
        boundary_changed = False
        if updated:
            boundary = getattr(trainer, "_bees_curriculum_completed_update", None)
            if boundary is not None:
                boundary_changed = bool(boundary(trainer))
            for policy_queue in trainer.policy_queues:
                policy_queue.put(
                    trainer.get_policy(policy_queue.behavior_id)
                )
        print(
            "[Bees PPO pipeline] async update complete "
            f"staged_experiences={int(trainer._bees_poca_staged_experiences)} "
            f"preparing_experiences={getattr(trainer, '_bees_poca_preparing_experiences', 0)}",
            flush=True,
        )
        return boundary_changed

    def _start_poca_async_update(trainer):
        from mlagents.trainers.buffer import AgentBuffer

        _ensure_poca_pipeline_state(trainer)
        if trainer._bees_poca_update_future is not None:
            return False
        frozen_buffer = trainer.update_buffer
        frozen_experiences = int(frozen_buffer.num_experiences)
        # Admit the prepared cache only for the exact authoritative FIFO
        # prefix. Freshness, checkpoint and compatibility handling all run
        # before this handoff; they may have changed the accepted rows.
        plan = getattr(trainer,"_bees_poca_next_cache",None)
        trainer._bees_poca_next_cache = None
        if plan:
            parts,actions,prepared_future = plan
            observations = getattr(frozen_buffer,"_bees_observation_chunks",None)
            actual_actions = getattr(frozen_buffer,"_bees_action_chunks",None)
            prefix = getattr(prepared_future,"_bees_observation_prefix",None)
            if (parts is not None and not prepared_future.cancelled()
                    and isinstance(frozen_buffer,_PocaPreparedUpdateBuffer)
                    and frozen_buffer._stock is None
                    and observations is not None and observations.rows==frozen_experiences
                    and actual_actions is not None
                    and len(parts)==len(actions)
                    and len(observations.chunks)==len(actual_actions)
                    and (len(parts)<=len(actual_actions) if prefix
                         else len(parts)==len(actual_actions))
                    and all(a is b for a,b in zip(parts,observations.chunks))
                    and all(a is b for a,b in zip(actions,actual_actions))):
                frozen_buffer._bees_prepared_update_future = prepared_future
                if prefix:
                    # The future owns registration of only these exact rows;
                    # the optimizer extends it with the admitted suffix.
                    frozen_buffer._bees_registered_prefix_parts = len(parts)
                if not prepared_future.done():
                    trainer._bees_poca_next_cache = (None,None,prepared_future)
            else:
                _retire_poca_next_cache(trainer,plan)
                preload_gate = getattr(prepared_future,"_bees_preload_gate",None)
                if preload_gate is not None and preload_gate["started"]:
                    # The preceding optimizer has completed and closed
                    # its gate. Join only a GPU transfer that actually
                    # started; ordinary stale CPU work stays asynchronous.
                    from concurrent.futures import wait
                    wait((prepared_future,))
                    trainer._bees_poca_next_cache = None
                    prepared_future = plan = None
                if parts is not None:
                    print("[Bees PPO lookahead] accepted prefix changed; using normal preparation",flush=True)
        trainer.update_buffer = AgentBuffer()
        # Re-anchor at the actual admission boundary after a freshness hole.
        remaining = (trainer._bees_poca_staged_experiences
                     + getattr(trainer,"_bees_poca_preparing_experiences",0))
        target = int(trainer.hyperparameters.buffer_size)+1
        storage = getattr(trainer,"_bees_staged_action_storage",None)
        if remaining<target:
            if storage is not None and storage.cursor==remaining:
                trainer._bees_staged_action_limit = target
            else:
                trainer._bees_staged_action_storage = None
                trainer._bees_staged_action_limit = target-remaining
        # Stock POCA clears this at update start. No trajectory completion occurs while
        # the async optimizer owns the model, so clearing here preserves that boundary.
        trainer.cumulative_returns_since_policy_update.clear()
        # The admitted lookahead already owns the immutable current batch.
        # Do not start another wave of Python staging while its scalar
        # targets and resident GPU cache are on the immediate critical path.
        # Existing preparation tasks and broker/collector ingestion continue.
        ready = (threading.Event() if isinstance(frozen_buffer, _PocaPreparedUpdateBuffer)
                 else None)
        frozen_buffer._bees_optimizer_ready = ready
        gate = {"lock":threading.Lock(),"open":False,"started":False,"peak_before":0}
        frozen_buffer._bees_preload_gate = gate
        # Snapshot the authoritative span before the update worker can
        # detach its source descriptors.
        frozen_actions = _poca_buffer_action_span(frozen_buffer, frozen_experiences)
        frozen_target = (frozen_buffer._target_tensor
                         if isinstance(frozen_buffer, _PocaPreparedUpdateBuffer)
                         and frozen_buffer._target_rows == frozen_experiences else None)
        future = trainer._bees_poca_update_executor.submit(
            _run_poca_async_update,
            trainer,
            frozen_buffer,
        )
        future._bees_optimizer_ready = ready
        future._bees_preload_gate = gate
        future._bees_frozen_target_tensor = frozen_target
        if frozen_actions is not None and frozen_actions[1].start == 0:
            future._bees_frozen_action_storage = (
                frozen_actions[0], frozen_actions[1].stop)
        if ready is not None:
            # Also wake on cancellation or an exception before promotion.
            # The existing update future propagates the original failure.
            future.add_done_callback(lambda _: ready.set())
        trainer._bees_poca_update_future = future
        deadline = threading.Timer(
            POCA_ASYNC_UPDATE_DEADLINE_SECONDS,
            _abort_stuck_poca_update,
            args=(future, time.monotonic()),
        )
        deadline.daemon = True
        trainer._bees_poca_update_deadline = deadline
        deadline.start()
        print(
            "[Bees PPO pipeline] async update started "
            f"buffer={frozen_experiences} "
            f"staged_experiences={int(trainer._bees_poca_staged_experiences)}",
            flush=True,
        )
        return True

    def _wait_poca_activity(trainer):
        # The stock ML-Agents AgentManagerQueue is backed by queue.Queue.
        # When the only possible progress is a new trajectory or a
        # completed future, wait on its existing producer condition.
        # No extra receiver thread or periodic 100us idle polling.
        from queue import Queue

        queues = trainer.trajectory_queues
        update = getattr(trainer, "_bees_poca_update_future", None)
        preparing = getattr(trainer, "_bees_poca_preparation", None)
        preview = getattr(trainer,"_bees_poca_next_cache",None)
        preview_work = (_poca_pending_preview_work(preview[2])
                        if preview and preview[0] is not None else None)
        critic_work = [future for _,future in
                       (getattr(trainer,"_bees_poca_value_input",None) or ())
                       if not future.done()]
        if (update is not None and not preparing
                and trainer._bees_poca_staged_experiences >=
                    int(trainer.hyperparameters.buffer_size)+POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
                and (preview is False or (preview and preview[0] is not None
                     and not getattr(preview[2],"_bees_observation_prefix",0))
                     or not critic_work)):
            # Completion of the shared numerical batch unlocks critic
            # planning, even when collection has filled the ready window.
            if preview_work is not None:
                from concurrent.futures import wait, FIRST_COMPLETED
                wait((update,preview_work),return_when=FIRST_COMPLETED)
                return
            if preview and preview[0] is not None:
                _schedule_poca_value_input(trainer,trainer.get_step,
                                           _poca_bookkeeping_boundary(trainer))
            update.result()
            return
        if len(queues) != 1 or (update is None and trainer._bees_poca_staged_trajectories):
            time.sleep(0.0001)
            return
        source = getattr(queues[0], "_queue", None)
        if type(source) is not Queue:
            time.sleep(0.0001)
            return
        futures = ([update] if update is not None else [])
        if preview_work is not None:
            futures.append(preview_work)
        futures.extend(critic_work)
        if preparing:
            # FIFO retirement still depends on the head, but a completed
            # follower frees a preparation lane. Wake to refill it without
            # treating already-completed followers as a permanent wakeup.
            futures.append(preparing[0][0])
            futures.extend(future for future, _ in list(preparing)[1:]
                           if not future.done())
        with source.not_empty:
            already_queued = bool(source._qsize())
        if already_queued and not futures:
            # Without a completion to wait for, retain the bounded retry.
            time.sleep(0.0001)
            return

        def completed(_):
            with source.not_empty:
                source.not_empty.notify_all()

        for future in futures:
            if getattr(future, "_bees_idle_notify_queue", None) is not source:
                future._bees_idle_notify_queue = source
                # Register outside the queue lock: add_done_callback can
                # invoke synchronously if the future just completed.
                future.add_done_callback(completed)
        with source.not_empty:
            # When queued work was already blocked by a full preparation
            # window, another arrival cannot make it runnable. Wait for the
            # FIFO preparation or optimizer completion instead of spinning
            # through the same queue and memory checks every 100 us.
            source.not_empty.wait_for(
                lambda: (not already_queued and bool(source._qsize()))
                or any(future.done() for future in futures),
                timeout=0.005,
            )

    def batched_poca_advance(self):
        """Pipeline WAN trajectory CPU staging with a frozen-buffer PPO update."""

        if self.policy is None or self.policy.use_recurrent:
            return original_poca_advance(self)
        behavior_spec = self.policy.behavior_spec
        observation_specs = behavior_spec.observation_specs
        if (
            not _is_bees_action_spec(behavior_spec.action_spec)
            or len(observation_specs) != 1
            or tuple(observation_specs[0].shape) != (BEES_OBSERVATION_SIZE,)
        ):
            return original_poca_advance(self)

        from mlagents_envs.timers import hierarchical_timer

        if self.threaded:
            _ensure_poca_pipeline_state(self)
            if _finish_poca_async_update(self):
                # Publish the frozen boundary policy and new curriculum before
                # another optimizer can mutate the just-exported weights.
                return
            # The current optimizer owns all model-dependent operations.
            # Continue only bounded, CPU-only trajectory staging below;
            # its worker budget remains one until GPU cache promotion ends.
        else:
            if getattr(self, "_bees_poca_staged_trajectories", None) is None:
                from collections import deque

                self._bees_poca_staged_trajectories = deque()
                self._bees_poca_staged_experiences = 0

        queried = False
        with hierarchical_timer("process_trajectory"):
            queried = _stage_poca_trajectories(self)
            if self.threaded:
                # Staging can finish after the optimizer; publish completion
                # and resume value evaluation on this advance, not the next.
                if _finish_poca_async_update(self):
                    return

            # The optimizer owns the policy/critic while it updates a frozen buffer.
            # Keep doing CPU-only trajectory materialization, but do not mutate
            # normalization, stats, checkpoints, or model state until it finishes.
            if getattr(self, "_bees_poca_update_future", None) is not None:
                if self.threaded and not queried:
                    _wait_poca_activity(self)
                return

            if self.threaded:
                _schedule_poca_value_input(self,self.get_step,_poca_bookkeeping_boundary(self))
            _drain_prepared_poca_trajectories(self)
            # Refill preparation promptly, including when a critic batch
            # completed while CPU tasks were outstanding.
            if self.threaded and not self._is_ready_update():
                queried = _stage_poca_trajectories(self) or queried

        if self.should_still_train and self._is_ready_update():
            # PyTorch's profiler is deliberately kept on ML-Agents' original trainer
            # thread. The normal asynchronous PPO worker has its own CUDA/default-device
            # context and remains the steady-state path after this one diagnostic update.
            if self.threaded and _poca_profile_pending():
                _invalidate_poca_next_cache(self)
                print(
                    "[Bees PPO profile] running one synchronous profiled update "
                    "before resuming async PPO",
                    flush=True,
                )
                with hierarchical_timer("_update_policy"):
                    if self._update_policy():
                        boundary = getattr(self, "_bees_curriculum_completed_update", None)
                        if boundary is not None:
                            boundary(self)
                        for policy_queue in self.policy_queues:
                            policy_queue.put(
                                self.get_policy(policy_queue.behavior_id)
                            )
            elif self.threaded:
                _start_poca_async_update(self)
            else:
                with hierarchical_timer("_update_policy"):
                    if self._update_policy():
                        for policy_queue in self.policy_queues:
                            policy_queue.put(
                                self.get_policy(policy_queue.behavior_id)
                            )
        elif self.threaded and not queried:
            _wait_poca_activity(self)


    def pipelined_poca_save_model(self):
        """Finish any in-flight optimizer update before writing its checkpoint."""
        invalid = getattr(self, "_bees_invalid_optimizer_state", None)
        if invalid is not None:
            raise RuntimeError("Cannot save invalid PPO optimizer state: " + invalid)
        if getattr(self, "_bees_poca_update_future", None) is not None:
            started = time.perf_counter()
            print(
                "[Bees checkpoint] waiting for in-flight PPO optimizer update.",
                flush=True,
            )
            self._bees_poca_update_future.result()
            # One completion boundary owns recycling, curriculum capture and
            # worker policy publication, including during an intermediate save.
            _finish_poca_async_update(self)
            print(
                f"[Bees checkpoint] PPO optimizer finished in "
                f"{time.perf_counter() - started:.3f}s.",
                flush=True,
            )
        executor = getattr(self, "_bees_poca_update_executor", None)
        if executor is not None:
            executor.shutdown(wait=True)
            self._bees_poca_update_executor = None
        staging_executor = getattr(self, "_bees_poca_stage_executor", None)
        if staging_executor is not None:
            # Keep every admitted trajectory across an intermediate save.
            # Joining the outstanding bounded tasks is sufficient; no model
            # dependent work is allowed on these CPU workers.
            _collect_poca_preparation(self, wait=True)
            staging_executor.shutdown(wait=True)
            self._bees_poca_stage_executor = None
        started = time.perf_counter()
        print("[Bees checkpoint] beginning PyTorch save and ONNX export.", flush=True)
        try:
            return original_poca_save_model(self)
        finally:
            print(
                f"[Bees checkpoint] PyTorch save/ONNX export returned after "
                f"{time.perf_counter() - started:.3f}s.",
                flush=True,
            )

    def configure_fused_cuda_adam(optimizer):
        """Enable PyTorch 2.1 CUDA fused Adam on the existing optimizer state.

        Optimizer moments and step counts remain unchanged. ML-Agents normally
        initializes its Adam before restoring its checkpoint; an ordinary Adam
        checkpoint can contain CPU step counters which fused CUDA Adam requires
        on the same device as the parameters.
        """
        from mlagents.torch_utils import torch

        adam = getattr(optimizer, "optimizer", None)
        if not isinstance(adam, torch.optim.Adam):
            return "not-adam"
        groups = adam.param_groups
        parameters = [param for group in groups for param in group["params"]]
        trainable = [param for param in parameters if param.requires_grad]
        # Stock ML-Agents puts frozen integer export metadata and the POCA
        # agent-count normalization scalar in the same Adam parameter group.
        # Adam.step() ignores parameters with no gradients; PyTorch's fused
        # kernel also receives only that filtered set. Do not reject fused
        # execution because of non-trainable metadata, and do not alter
        # parameter groups (checkpoint compatibility depends on their shape).
        if not trainable or any(
            param.device.type != "cuda" or param.dtype != torch.float32
            for param in trainable
        ):
            return "unsupported-trainable-device-or-dtype"
        if any(
            not param.requires_grad and param.grad is not None
            for param in parameters
        ):
            return "frozen-parameter-has-gradient"
        if any(
            group.get("differentiable", False)
            for group in groups
        ):
            return "differentiable-adam"
        already_enabled = all(group.get("fused") is True for group in groups)

        # Preserve the entire optimizer checkpoint parameter group, but move
        # trainable step counters to CUDA, including after loading a checkpoint
        # whose groups already carry fused=True.
        for param in trainable:
            state = adam.state.get(param)
            if state and "step" in state:
                step = state["step"]
                if not torch.is_tensor(step):
                    step = torch.tensor(float(step), dtype=torch.float32)
                state["step"] = step.to(
                    device=param.device, dtype=torch.float32
                )
        for group in groups:
            group["foreach"] = False
            group["fused"] = True
        adam.defaults["foreach"] = False
        adam.defaults["fused"] = True
        adam._step_supports_amp_scaling = True
        if already_enabled:
            return "already-enabled"
        print(
            "[Bees PPO kernel] fused CUDA Adam enabled "
            f"trainable={len(trainable)} frozen={len(parameters) - len(trainable)} "
            "checkpoint_groups=unchanged state=preserved",
            flush=True,
        )
        return "enabled"

    def weighted_poca_update_policy(self):
        """ML-Agents 1.1.0 on-policy update with cached feed-forward minibatch tensors."""

        async_buffer = _poca_async_update_buffer()
        update_buffer = self.update_buffer if async_buffer is None else async_buffer
        buffer_length = update_buffer.num_experiences
        if async_buffer is None:
            self.cumulative_returns_since_policy_update.clear()

        # The Bees learner installs the stock MA-POCA critic. The retired
        # factorized-critic experiment must never silently change PPO semantics.
        if getattr(self.optimizer, "_bees_factorized_poca", False):
            raise RuntimeError("Retired factorized MA-POCA critic is not supported")
        factorized_poca = False

        batch_size = (
            self.hyperparameters.batch_size
            - self.hyperparameters.batch_size % self.policy.sequence_length
        )
        batch_size = max(batch_size, self.policy.sequence_length)
        update_started = time.perf_counter()
        diagnostics_enabled = _POCA_OPTIMIZATIONS.diagnostics_enabled
        _POCA_TIMING_STATE.timing_totals = {} if diagnostics_enabled else None
        _POCA_TIMING_STATE.timing_counts = {} if diagnostics_enabled else None
        _POCA_TIMING_STATE.timing_samples = {} if diagnostics_enabled else None
        _POCA_TIMING_STATE.cuda_events = [] if diagnostics_enabled else None
        _POCA_TIMING_STATE.graph_warmups = 0
        _POCA_TIMING_STATE.graph_captures = 0
        _POCA_TIMING_STATE.graph_replays = 0
        _POCA_TIMING_STATE.graph_skips = 0
        _POCA_TIMING_STATE.graph_memory_skips = 0
        _POCA_TIMING_STATE.graph_layout_skips = 0
        _POCA_TIMING_STATE.graph_full_captures = 0
        _POCA_TIMING_STATE.graph_full_replays = 0
        _POCA_TIMING_STATE.graph_adam_captures = 0
        _POCA_TIMING_STATE.graph_adam_replays = 0
        _POCA_TIMING_STATE.dual_graph_captures = 0
        _POCA_TIMING_STATE.dual_graph_replays = 0
        # Full-graph admission and bounded retry are set at the GPU phase
        # boundary by _poca_update_graph_lifetime.
        self.optimizer.optimizer._bees_graph_cache_trimmed = False
        _POCA_UPDATE_CACHE_STATE.graph_coefficients = {}
        _POCA_TIMING_STATE.parallel_streams = ()
        _POCA_TIMING_STATE.dedup_input_rows = 0
        _POCA_TIMING_STATE.dedup_unique_rows = 0

        prepared_static = registered_observations = None
        prepared_future = getattr(update_buffer,"_bees_prepared_update_future",None)
        prefix_parts = getattr(update_buffer,"_bees_registered_prefix_parts",0)
        if prepared_future is not None and not prefix_parts:
            update_buffer._bees_prepared_update_future = None
            wait_started = time.perf_counter()
            # These exact rows have been admitted. Reuse the in-flight
            # preparation rather than canceling and rebuilding it.
            prepared_static = prepared_future.result()
            prepared_future = None
            print("[Bees PPO lookahead] "
                  f"rows={buffer_length} reused={int(prepared_static is not None)} "
                  f"wait_seconds={time.perf_counter()-wait_started:.6f}",flush=True)

        normalization_started = time.perf_counter()
        normalized_advantages = (prepared_static.pop("_bees_normalized_advantages", None)
                                 if prepared_static is not None else None)
        with learner_stage("ppo.advantage_normalization"):
            # The frozen buffer's group counts and loss mask are shared
            # by advantage normalization and the minibatch cache. Do not
            # traverse the same trajectory chunks twice.
            import numpy as np
            from mlagents.trainers.buffer import BufferKey
            weights = None
            if prepared_static is not None:
                counts = prepared_static["groupmate_counts"]
                loss_masks = None
                if normalized_advantages is None:
                    loss_masks = prepared_static["loss_masks"].numpy()
                    weights = prepared_static["sample_weights"].numpy()
            else:
                span = _poca_buffer_action_span(update_buffer,buffer_length)
                if span is not None:
                    storage,rows = span
                    counts = storage.counts[rows]
                    loss_masks = storage.columns[BufferKey.MASKS][rows]
                    weights = storage.weights[rows]
                else:
                    counts = _poca_groupmate_counts(self.policy,update_buffer,buffer_length)
                    chunks = getattr(update_buffer,"_bees_action_chunks",None)
                    loss_masks = None
                    if (chunks and sum(part[0] for part in chunks)==buffer_length
                            and all(BufferKey.MASKS in part[1] for part in chunks)):
                        loss_masks = _poca_join_staged_column(chunks,BufferKey.MASKS,dtype=np.bool_)
                    del chunks
            if normalized_advantages is None:
                normalized_advantages = _normalize_poca_advantages(
                    self.policy, update_buffer, write_back=False,
                    groupmate_counts=counts,loss_masks=loss_masks,
                    prepared_weights=weights)
        _poca_record_timing(
            "advantage_normalization",
            time.perf_counter() - normalization_started,
        )

        materialize_started = time.perf_counter()
        with learner_stage("ppo.materialize"):
            if prefix_parts:
                update_buffer._bees_prepared_update_future = None
                update_buffer._bees_registered_prefix_parts = 0
                registered = prepared_future.result()
                prepared_future = None
                if registered is not None:
                    registered_observations = _poca_register_observation_prefix(
                        registered,update_buffer._bees_observation_chunks.chunks[prefix_parts:])
                    if (registered_observations is not None
                            and registered_observations.rows!=buffer_length):
                        raise RuntimeError("Registered PPO prefix differs from admitted rows.")
                del registered
            tensor_cache = _build_poca_update_tensor_cache(
                self.optimizer,
                update_buffer,
                normalized_advantages=normalized_advantages,
                groupmate_counts=counts,prepared_loss_masks=loss_masks,
                prepared_static=prepared_static,
                registered_observations=registered_observations,
            )
        del registered_observations
        if isinstance(update_buffer, _PocaPreparedUpdateBuffer):
            print("[Bees PPO prepared buffer] "
                  f"rows={buffer_length} "
                  f"stock_materialized={int(update_buffer._stock is not None or tensor_cache is None)} "
                  f"cached={int(tensor_cache is not None)}", flush=True)
            if tensor_cache is None:
                stock = update_buffer.materialize()
                if self.update_buffer is update_buffer:
                    self.update_buffer = stock
                update_buffer = stock
            else:
                with learner_stage("ppo.cache.release_sources"):
                    update_buffer.release_sources()
        if tensor_cache is None:
            from mlagents.trainers.buffer import BufferKey
            # The legacy optimizer expects actual vendor ndarray fields.
            # The packed and ragged cache paths can reconstruct bounded rows
            # from compact references without restoring a second full buffer.
            from bees_poca_compact_observations import restore_completed_observation_rows
            restore_completed_observation_rows(update_buffer)
            restore_typed_buffer_fields(update_buffer)
            update_buffer[BufferKey.ADVANTAGES].set(normalized_advantages)
        if factorized_poca and tensor_cache is None:
            raise RuntimeError(
                "Bees factorized POCA requires the cached feed-forward "
                "minibatch path; refusing to fall back to full group observations."
            )
        materialize_seconds = time.perf_counter() - materialize_started
        _poca_record_timing("materialize", materialize_seconds)

        workload_profile = {}
        diagnostic_profile_seconds = 0.0
        if diagnostics_enabled:
            diagnostic_profile_started = time.perf_counter()
            with learner_stage("ppo.workload_profile"):
                workload_profile = _poca_update_workload_profile(
                    tensor_cache,
                    {},
                )
            diagnostic_profile_seconds = (
                time.perf_counter() - diagnostic_profile_started
            )
            _poca_record_timing(
                "diagnostic_profile",
                diagnostic_profile_seconds,
            )

        # The frozen buffer and CPU tensor cache do not require the GPU
        # lease. Optional inference may continue during their construction.
        # Keep GPU ownership across promotion, all optimizer steps, and
        # finalization, so another process never races with queued kernels.
        from bees_hub_live_metrics import learner_gpu_priority, publish_ppo_update, secondary_learner_share
        # Snapshot one placement per logical update and prepare compact slot
        # metadata before taking either GPU away from inference.
        requested_route_share = secondary_learner_share()
        requested_secondary_share = requested_route_share
        # A real OOM is stronger evidence than our estimated workspace.
        # Retry only after a bounded recovery interval, rather than on every
        # frozen buffer. The controller still sees the requested route and
        # the actual number of dual minibatches completed.
        if not _poca_secondary_retry_ready(self.optimizer):
            requested_secondary_share = 0
        from mlagents.torch_utils import default_device
        if default_device().type == "cuda" and _poca_dual_options_compatible():
            _poca_prepare_dual_presence(tensor_cache)
            # Only a split-device update uses row work to choose placement.
            # Single-device packed minibatches still need presence metadata,
            # but never consume a whole-buffer placement cost estimate.
            if (requested_secondary_share and tensor_cache is not None
                    and "row_work" not in tensor_cache):
                _poca_estimate_row_work(tensor_cache)
            _poca_compact_frozen_observations(tensor_cache)
            if (not requested_secondary_share and tensor_cache is not None
                    and "_bees_team_groups" not in tensor_cache):
                tensor_cache["_bees_team_groups"] = _poca_minibatch_team_groups(tensor_cache)
        cpu_preparation_seconds = time.perf_counter() - update_started
        wait_started = time.perf_counter()
        with learner_gpu_priority():
            lock_wait_seconds = time.perf_counter() - wait_started
            gpu_started = time.perf_counter()
            # A value cohort may have failed while CPU preparation was running.
            if not _poca_secondary_retry_ready(self.optimizer):
                requested_secondary_share = 0
            completed_minibatches, cache_metrics = _execute_poca_update(
                self, update_buffer, buffer_length, batch_size, update_started,
                diagnostics_enabled, tensor_cache, materialize_seconds,
                workload_profile, diagnostic_profile_seconds, requested_secondary_share,
            )
            # Start the recovery interval at completed-update time, not
            # at the failed minibatch (the remaining primary work may be long).
            if cache_metrics.get("secondary_forward_oom", 0):
                _poca_note_secondary_oom(self.optimizer)
            elif cache_metrics.get("secondary_minibatches", 0):
                self.optimizer._bees_dual_oom_streak = 0
                self.optimizer._bees_dual_retry_at = 0.0
        gpu_phase_seconds = time.perf_counter() - gpu_started
        cache_metrics["secondary_share"] = requested_route_share
        # Only scalar metrics survive a completed PPO update. Release the
        # consumed future and cache before sampling pinned-host residency.
        del tensor_cache,prepared_static,prepared_future
        if default_device().type == "cuda" and diagnostics_enabled:
            from mlagents.torch_utils import torch
            host_stats = getattr(torch.cuda.memory,"host_memory_stats",None)
            if host_stats is not None:
                try:
                    stats = host_stats()
                    # Unlike device memory_stats, host allocated_bytes
                    # includes cached blocks; active_bytes is checked-out
                    # or awaiting completion of a stream dependency.
                    for key,metric in (("active_bytes.current","host_pinned_allocated_bytes"),
                                       ("allocated_bytes.current","host_pinned_reserved_bytes"),
                                       ("num_host_alloc","host_pinned_allocations"),
                                       ("num_host_free","host_pinned_frees")):
                        if key in stats:
                            cache_metrics[metric] = int(stats[key])
                except (AttributeError,RuntimeError,NotImplementedError):
                    pass
        if diagnostics_enabled:
            from bees_hub_live_metrics import completed_ppo_work, native_heap_sample
            if completed_ppo_work()["completed_ppo_updates"] % 10 == 0:
                cache_metrics.update(native_heap_sample())
                cache_metrics["host_episode_reward_entries"] = sum(
                    len(rewards) for rewards in self.collected_rewards.values())
                cache_metrics["host_timing_event_pairs"] = sum(
                    len(pairs) for pairs in getattr(_POCA_TIMING_STATE,"cuda_timing_pool",{}).values())
        total_seconds = time.perf_counter() - update_started
        _record_poca_update_busy_seconds(total_seconds)
        publish_ppo_update(total_seconds, materialize_seconds,
                           int(completed_minibatches), int(buffer_length),
                           cpu_preparation_seconds=cpu_preparation_seconds,
                           gpu_wait_seconds=lock_wait_seconds,
                           gpu_phase_seconds=gpu_phase_seconds,
                           cache_metrics=cache_metrics)
        return True

    def _poca_policy_age_rows(update_buffer, *, sample_rows=False):
        import numpy as np
        from bees_hub_live_metrics import completed_ppo_work, policy_lag_buckets, policy_lag_bucket
        index = completed_ppo_work()['completed_ppo_updates']
        sample_rows = sample_rows and (index<4 or index%16==0)
        size = update_buffer.num_experiences
        segments = getattr(update_buffer,'_bees_policy_segments',())
        counts = dict.fromkeys(policy_lag_buckets(),0)
        # On ordinary updates only the counts are published. Do not
        # allocate a row-age vector and twelve index arrays for telemetry.
        if not sample_rows:
            cursor = 0
            counts["unknown"] = size
            for start,end,collected in segments:
                if not (0<=start<=end<=size and 0<=collected<=index):
                    continue
                if start<cursor:
                    # Preserve last-writer semantics for unusual stock
                    # callers; the native append contract is ordered.
                    break
                length = end-start
                counts[policy_lag_bucket(index-collected)] += length
                counts["unknown"] -= length
                cursor = end
            else:
                return index+1,counts,None
        ages = np.full(size, -1, dtype=np.int64)
        for start, end, collected in getattr(update_buffer, '_bees_policy_segments', ()):
            if 0 <= start <= end <= len(ages) and 0 <= collected <= index:
                ages[start:end] = index - collected
        groups = {}
        for bucket in policy_lag_buckets():
            if bucket == 'unknown':
                rows = np.flatnonzero(ages < 0)
            elif bucket == '9_15':
                rows = np.flatnonzero((ages >= 9) & (ages <= 15))
            elif bucket == '16_31':
                rows = np.flatnonzero((ages >= 16) & (ages <= 31))
            elif bucket == '32_plus':
                rows = np.flatnonzero(ages >= 32)
            else:
                rows = np.flatnonzero(ages == int(bucket))
            groups[bucket] = rows
        return index+1,{bucket:len(rows) for bucket,rows in groups.items()},(
            groups if sample_rows else None)

    def _sample_poca_policy_lag(self, update_buffer, tensor_cache, batch_size, index, groups):
        """Bounded, fixed-weight actor gradient and action-ratio samples by learner age."""
        import numpy as np
        from mlagents.torch_utils import torch
        if tensor_cache is None or self.policy.sequence_length != 1 or (index > 4 and (index - 1) % 16):
            return None
        params = tuple(p for p in self.policy.actor.parameters() if p.requires_grad)
        if not params:
            return None
        states = (_POCA_UPDATE_CACHE_STATE, _POCA_TIMING_STATE,
                  _POCA_GROUP_BATCH_STATE, _POLICY_DIMENSION_MASK_STATE)
        previous = [state.__dict__.copy() for state in states]
        rng = np.random.default_rng(index + 731)
        metrics = {'policy_lag_probe_update': index}
        fresh = None
        try:
            _POCA_TIMING_STATE.__dict__.clear()
            _POCA_GROUP_BATCH_STATE.freeze_max_agents = True
            _POCA_UPDATE_CACHE_STATE.cache = tensor_cache
            _POCA_UPDATE_CACHE_STATE.actor_update = True
            _POCA_UPDATE_CACHE_STATE.admitted_dual_share = 0
            _POCA_UPDATE_CACHE_STATE.gradient_noise_probe = params
            _POCA_UPDATE_CACHE_STATE.policy_lag_probe = True
            for bucket, available in groups.items():
                if bucket == 'unknown' or not len(available):
                    continue
                count = min(512, batch_size, len(available))
                if count < 2:
                    continue
                indices = rng.choice(available, count, replace=False)
                _POCA_UPDATE_CACHE_STATE.indices = indices
                _POCA_UPDATE_CACHE_STATE.minibatch = None
                grads, sample = _masked_poca_update_impl(self.optimizer, update_buffer, count)
                prefix = 'policy_lag_' + bucket + '_'
                metrics[prefix + 'probe_rows'] = count
                metrics.update({prefix + name: value for name, value in sample.items()})
                with torch.no_grad():
                    vector = torch.cat([(torch.zeros_like(p) if g is None else g.detach()).reshape(-1).float()
                                        for p, g in zip(params, grads)])
                    norm = vector.norm()
                    if bool(torch.isfinite(norm)) and float(norm) > 0:
                        if bucket == '0':
                            fresh = vector / norm
                        elif fresh is not None:
                            cosine = float(fresh.dot(vector / norm).cpu())
                            if math.isfinite(cosine):
                                metrics[prefix + 'gradient_cosine'] = max(-1., min(1., cosine))
                del grads, vector
            return metrics
        except torch.cuda.OutOfMemoryError:
            print("[Bees policy lag] Probe exceeded device memory; sample omitted.", flush=True)
            return None
        finally:
            for state, saved in zip(states, previous):
                state.__dict__.clear()
                state.__dict__.update(saved)

    def _sample_poca_gradient_noise(self, update_buffer, tensor_cache, batch_size):
        """Estimate conditional row-sampling noise at fixed pre-update weights.

        Eight independent, with-replacement draws from the frozen buffer.
        Extrapolation assumes 1/B variance scaling; inverse-team-size loss
        weighting and correlated battle trajectories make this approximate.
        This is not a measure of uncertainty across independent battles.
        """
        import numpy as np
        from mlagents.torch_utils import torch
        from bees_hub_live_metrics import configured, completed_ppo_work

        if not configured() or tensor_cache is None or self.policy.sequence_length != 1:
            return None
        update_index = completed_ppo_work()["completed_ppo_updates"] + 1
        # Capture the rapidly changing early policy rather than leaving
        # short Hub jobs with only a single initialization measurement.
        if update_index > 4 and (update_index - 1) % 16:
            return None
        probe_rows = min(512, batch_size)
        if probe_rows < 2 or update_buffer.num_experiences < probe_rows:
            return None
        draws = 8
        optimizer = self.optimizer
        groups = [
            tuple(p for p in module.parameters() if p.requires_grad)
            for module in (self.policy.actor, optimizer.critic)
        ]
        params = groups[0] + groups[1]
        if not all(groups) or len({id(p) for p in params}) != len(params):
            return None

        # Compare the two actor objectives at identical weights and rows.
        # Keep the original combined-gradient probe for continuity.
        parameter_names = {id(p): name.split(".") for name, p in self.policy.actor.named_parameters()}
        objective_groups = {"actor": list(range(len(groups[0])))}
        heads = {"movement": "movement", "weapon_aim": "aiming",
                 "weapon_fire": "firing", "special": "special",
                 "communication": "communication"}
        for i, p in enumerate(groups[0]):
            parts = parameter_names[id(p)]
            role = next((label for field, label in heads.items() if field in parts), "shared")
            objective_groups.setdefault(role, []).append(i)
            if role == "aiming" and "concentration_logits" in parts:
                objective_groups.setdefault("aim_concentration", []).append(i)
        objective_sums = {}

        # Preserve optimizer state, gradient buffers and critic normalization.
        # Probe time counts toward total update time, not minibatch timings.
        states = (_POCA_UPDATE_CACHE_STATE, _POCA_TIMING_STATE,
                  _POCA_GROUP_BATCH_STATE, _POLICY_DIMENSION_MASK_STATE)
        previous = [state.__dict__.copy() for state in states]
        rng = np.random.default_rng(update_index)
        means = [None, None]
        m2 = [None, None]
        try:
            _POCA_TIMING_STATE.__dict__.clear()
            _POCA_GROUP_BATCH_STATE.freeze_max_agents = True
            _POCA_UPDATE_CACHE_STATE.cache = tensor_cache
            _POCA_UPDATE_CACHE_STATE.actor_update = True
            _POCA_UPDATE_CACHE_STATE.admitted_dual_share = 0
            _POCA_UPDATE_CACHE_STATE.gradient_noise_probe = params
            for draw in range(1, draws + 1):
                _POCA_UPDATE_CACHE_STATE.indices = rng.integers(
                    0, update_buffer.num_experiences, size=probe_rows,
                    dtype=np.int64,
                )
                _POCA_UPDATE_CACHE_STATE.minibatch = None
                grads, reward_grads, entropy_grads = _masked_poca_update_impl(
                    optimizer, update_buffer, probe_rows)
                offset = 0
                with torch.no_grad():
                    for name, indices in objective_groups.items():
                        def flatten(selected):
                            return torch.cat([
                                (torch.zeros_like(groups[0][i]) if selected[i] is None
                                 else selected[i].detach()).reshape(-1).float()
                                for i in indices
                            ])
                        reward = flatten(reward_grads)
                        entropy = flatten(entropy_grads)
                        products = torch.stack((reward.dot(reward), entropy.dot(entropy),
                                                reward.dot(entropy)))
                        if name not in objective_sums:
                            objective_sums[name] = (reward, entropy, products)
                        else:
                            rsum, esum, psum = objective_sums[name]
                            rsum.add_(reward)
                            esum.add_(entropy)
                            psum.add_(products)
                    for role, group in enumerate(groups):
                        vector = torch.cat([
                            (torch.zeros_like(p) if g is None else g.detach()).reshape(-1).float()
                            for p, g in zip(group, grads[offset:offset + len(group)])
                        ])
                        offset += len(group)
                        if draw == 1:
                            means[role] = vector
                            m2[role] = vector.new_zeros(())
                        else:
                            delta = vector - means[role]
                            means[role].add_(delta, alpha=1.0 / draw)
                            m2[role].add_(delta.dot(vector - means[role]))
                del grads, reward_grads, entropy_grads

            metrics = {
                "gradient_noise_sample_update": update_index,
                "gradient_objective_step": int(self.get_step),
                "gradient_noise_probe_rows": probe_rows,
                "gradient_noise_probe_draws": draws,
                "gradient_noise_minibatch_rows": batch_size,
            }
            for role, name in enumerate(("actor", "critic")):
                variance = (m2[role] / (draws - 1)).clamp_min(0)
                signal = means[role].dot(means[role]) - variance / draws
                variance, signal = torch.stack((variance, signal)).cpu().tolist()
                if not math.isfinite(variance) or not math.isfinite(signal):
                    metrics[name + "_gradient_signal_resolved"] = 0
                    continue
                metrics[name + "_gradient_probe_variance"] = variance
                metrics[name + "_gradient_signal_squared"] = signal
                # Unbiased finite-sample signal estimates can be negative.
                scale = probe_rows * variance / signal if signal > 0 else math.inf
                resolved = math.isfinite(scale) and scale <= 1e12
                metrics[name + "_gradient_signal_resolved"] = int(resolved)
                if resolved:
                    metrics[name + "_gradient_noise_scale"] = scale
                    metrics[name + "_gradient_noise_to_signal"] = scale / batch_size
            # Independent-draw cross products remove the same-draw sampling
            # variance from the signal estimates. Estimates may be unresolved
            # or nonpositive; never report a made-up ratio in that case.
            for name, (rsum, esum, psum) in objective_sums.items():
                products = torch.stack((rsum.dot(rsum), esum.dot(esum), rsum.dot(esum)))
                mean_products = products / (draws * draws)
                signal_products = (products - psum) / (draws * (draws - 1))
                mr, me, md, sr, se, sd = torch.cat((mean_products, signal_products)).cpu().tolist()
                if not all(math.isfinite(x) for x in (mr, me, md, sr, se, sd)):
                    continue
                prefix = name + "_objective_"
                metrics[prefix + "reward_mean_norm"] = math.sqrt(max(0.0, mr))
                metrics[prefix + "entropy_mean_norm"] = math.sqrt(max(0.0, me))
                if mr > 0.0:
                    metrics[prefix + "entropy_to_reward_mean_norm"] = math.sqrt(max(0.0, me) / mr)
                metrics[prefix + "reward_signal_squared"] = sr
                metrics[prefix + "entropy_signal_squared"] = se
                metrics[prefix + "signal_dot"] = sd
                metrics[prefix + "signal_resolved"] = int(sr > 0.0 and se > 0.0)
                if sr > 0.0 and se > 0.0:
                    metrics[prefix + "entropy_to_reward_signal"] = math.sqrt(se / sr)
                    cosine = sd / math.sqrt(sr * se)
                    # Finite-sample estimates can violate the cosine bound.
                    if abs(cosine) <= 1.0:
                        metrics[prefix + "signal_cosine"] = cosine
                    metrics[prefix + "reward_direction_multiplier"] = 1.0 + sd / sr
            return metrics
        except torch.cuda.OutOfMemoryError:
            print("[Bees gradient noise] Probe exceeded device memory; sample omitted.", flush=True)
            return None
        finally:
            for state, saved in zip(states, previous):
                state.__dict__.clear()
                state.__dict__.update(saved)

    def _execute_poca_update(
        self, update_buffer, buffer_length, batch_size, update_started,
        diagnostics_enabled, tensor_cache, materialize_seconds,
        workload_profile, diagnostic_profile_seconds, requested_secondary_share,
    ):
        import numpy as np
        from collections import defaultdict

        factorized_poca = False
        group_observation_width = BEES_OBSERVATION_SIZE
        fused_adam = configure_fused_cuda_adam(self.optimizer)
        if fused_adam not in ("enabled", "already-enabled"):
            print(
                "[Bees PPO kernel] fused CUDA Adam inactive "
                f"reason={fused_adam}",
                flush=True,
            )

        exchange = getattr(self.optimizer,"_bees_secondary_exchange",None)
        exchange_start = (0,0,0) if exchange is None else (
            exchange.transferred_bytes,exchange.skipped_bytes,exchange.gradient_transfer_bytes)
        if exchange is not None:
            # Normalization, checkpoint restoration and optional BC occur
            # outside this frozen update's tracked Adam steps.
            exchange.invalidate()
        workspace_shape = _poca_workspace_shape(tensor_cache, batch_size)
        if not requested_secondary_share:
            _poca_discard_idle_storage(self.optimizer,1)
        _poca_update_graph_lifetime(self.optimizer, workspace_shape, requested_secondary_share)
        promotion_started = time.perf_counter()
        with learner_stage("ppo.device_cache_promotion"):
            # Primary residency serves both execution routes. The secondary
            # still obtains its own ordinary inference-aware admission.
            tensor_cache, device_cache = _promote_poca_update_tensor_cache(
                tensor_cache, batch_size=batch_size,
                previous_workspace=getattr(self.optimizer, "_bees_workspace", None),
                optimizer=self.optimizer, retain_cpu_source=bool(requested_secondary_share),
                allow_group_promotion=(
                    self.hyperparameters.num_epoch > 1
                    and not _POCA_OPTIMIZATIONS.effective_sync_cleanup
                    and not _POCA_OPTIMIZATIONS.minibatch_prefetch
                ),
            )
        promotion_seconds = time.perf_counter() - promotion_started
        if diagnostics_enabled:
            print("[Bees PPO cache promotion] "
                  f"wall_seconds={promotion_seconds:.6f} "
                  f"copy_seconds={device_cache['copy_seconds']:.6f} "
                  f"reused_bytes={device_cache.get('reused_bytes',0)}", flush=True)
        from mlagents.torch_utils import default_device, torch
        _poca_pack_resident_scalar_fields(tensor_cache)
        # A resident compact pool already owns the exact input features.
        # Index its original rows directly instead of scattering a fresh
        # block lookup for every minibatch. Charge the one shared lookup
        # against the existing measured workspace reserve.
        if tensor_cache is not None and not requested_secondary_share and self.hyperparameters.num_epoch>1:
            from bees_poca_compact_observations import CompactObservationPool
            pool = tensor_cache["current_obs"][0]
            if (type(pool) is CompactObservationPool and pool.device.type=="cuda"
                    and tensor_cache.get("_dual_focal_presence") is not None
                    and _poca_dual_options_compatible()):
                # Promotion already sampled physical VRAM on this device.
                # Do not issue another blocking HIP memory query just to
                # admit an optional lookup. Charge its entire promoted
                # cache against that snapshot, including any group cache,
                # so this estimate errs on the side of rejecting residency.
                free = max(0,device_cache.get("driver_free_before",0)
                           -device_cache["bytes"]-device_cache["group_bytes"])
                reserve,comparable = _poca_workspace_reserve(
                    getattr(self.optimizer,"_bees_single_device_workspace",None),
                    workspace_shape,device_cache.get("device_total_bytes",0))
                existing_lookup = getattr(pool,"_resident_feature_lookup",None)
                if existing_lookup is not None:
                    device_cache["bytes"] += existing_lookup.numel()*existing_lookup.element_size()
                elif comparable:
                    reusable = (max(0,torch.cuda.memory_reserved(pool.device)
                                    -torch.cuda.memory_allocated(pool.device))
                                if sys.platform.startswith("linux")
                                and not _POCA_OPTIMIZATIONS.cuda_graphs else 0)
                    device_cache["bytes"] += pool.prepare_resident_feature_lookup(
                        max(0,free+reusable-reserve))
        workspace_baseline = None
        if workspace_shape is not None and default_device().type == "cuda":
            workspace_baseline = int(torch.cuda.memory_allocated())
            torch.cuda.reset_peak_memory_stats()
        gate = getattr(update_buffer,"_bees_preload_gate",None)
        _POCA_UPDATE_CACHE_STATE.graph_replay_only = False
        _POCA_UPDATE_CACHE_STATE.graph_layout_admissions = {}
        _POCA_UPDATE_CACHE_STATE.graph_layout_envelope = workspace_shape
        overlap_workspace = getattr(self.optimizer,"_bees_single_device_workspace",None)
        adam = self.optimizer.optimizer
        graph = getattr(adam,"_bees_full_cuda_graph_state",None)
        dual_graphs = getattr(self.optimizer,"_bees_dual_graphs",{})
        stable_graphs = (all(dual_graphs.get(i,{}).get("graph") is not None
                             or dual_graphs.get(i,{}).get("disabled",False)
                             for i in (0,1)) if requested_secondary_share else
                         (getattr(adam,"_bees_full_cuda_graph_disabled",False)
                          or (graph is not None and graph.get("graph") is not None)))
        # Retain a stable graph or run eager while the next buffer transfers.
        # New graph discovery and clean workspace sampling run without
        # concurrent lookahead allocation.
        from bees_hub_live_metrics import completed_ppo_work
        update_index = completed_ppo_work()["completed_ppo_updates"]
        if (gate is not None and sys.platform.startswith("linux")
                and workspace_baseline is not None and overlap_workspace is not None
                and overlap_workspace["peak_extra_bytes"]>0
                and _poca_workspace_covers(overlap_workspace,workspace_shape)
                and not self.optimizer.bc_module
                and update_index%16!=0 and not _poca_profile_pending()
                and (not _POCA_OPTIMIZATIONS.cuda_graphs
                     or (not _POCA_OPTIMIZATIONS.graph_eager_diagnostic
                         and fused_adam in ("enabled","already-enabled")
                         and stable_graphs))):
            _POCA_UPDATE_CACHE_STATE.graph_replay_only = _POCA_OPTIMIZATIONS.cuda_graphs
            with gate["lock"]:
                gate["open"] = True
        ready = getattr(update_buffer,"_bees_optimizer_ready",None)
        if ready is not None:
            ready.set()
        if diagnostics_enabled:
            workload_profile.update(
                {
                    "cache_storage": str(device_cache.get("storage", "off")),
                    "cache_mib": float(device_cache.get("bytes", 0))
                    / (1024.0 * 1024.0),
                    "group_cache_storage": str(
                        device_cache.get("group_storage", "off")
                    ),
                    "group_cache_mib": float(
                        device_cache.get("group_bytes", 0)
                    )
                    / (1024.0 * 1024.0),
                }
            )
        _poca_record_timing(
            "device_cache_copy",
            float(device_cache["copy_seconds"]),
        )
        _poca_record_timing(
            "group_cache_copy",
            float(device_cache.get("group_copy_seconds", 0.0)),
        )

        num_epoch = self.hyperparameters.num_epoch
        batch_update_stats = defaultdict(list)
        # One optimizer update per minibatch per epoch: actor and critic both
        # train in all configured epochs. Do not count minibatches based on
        # retired factorized-critic logic.
        total_minibatches = num_epoch * (buffer_length // batch_size)
        dual_enabled = bool(requested_secondary_share and _poca_dual_options_compatible())
        packed_lookahead = bool(
            tensor_cache is not None
            and tensor_cache.get("_dual_focal_presence") is not None
            and default_device().type == "cuda"
            and torch.cuda.current_device() == 0
            and _poca_dual_options_compatible()
        )
        team_groups = None
        if packed_lookahead and self.policy.sequence_length==1 and not dual_enabled:
            if "_bees_team_groups" in tensor_cache:
                team_groups = tensor_cache.pop("_bees_team_groups")
            else:
                # Placement may have changed after the CPU preparation.
                team_groups = _poca_minibatch_team_groups(tensor_cache)
        elif tensor_cache is not None:
            tensor_cache.pop("_bees_team_groups",None)
        cpu_preparer = (
            _PocaCpuMinibatchPreparer(tensor_cache)
            if tensor_cache is not None and not dual_enabled and not packed_lookahead
            else None
        )
        prefetcher = (
            _PocaMinibatchPrefetcher(tensor_cache)
            if (
                tensor_cache is not None
                and not (cpu_preparer is not None and cpu_preparer.enabled)
            )
            else None
        )
        if diagnostics_enabled:
            print(
                "[Bees PPO timing] update begin "
                f"buffer={buffer_length} actor_batch={batch_size} "
                f"critic_batch={batch_size} epochs={num_epoch} "
                f"actor_epochs={num_epoch} critic_epochs={num_epoch} "
                f"minibatches={total_minibatches} "
                f"factorized={'on' if factorized_poca else 'off'} "
                f"group_width={group_observation_width} "
                f"sync_cleanup={'on' if _POCA_OPTIMIZATIONS.effective_sync_cleanup else 'off'} "
                f"stream_shards={_POCA_OPTIMIZATIONS.stream_shards} "
                f"prefetch={'on' if _POCA_OPTIMIZATIONS.minibatch_prefetch else 'off'} "
                f"cpu_prepare={'on' if cpu_preparer is not None and cpu_preparer.enabled else 'off'} "
                f"cpu_prepare_workers={cpu_preparer.workers if cpu_preparer is not None and cpu_preparer.enabled else 0} "
                f"cpu_prepare_mode={('full' if cpu_preparer.full_minibatch else 'group-only') if cpu_preparer is not None and cpu_preparer.enabled else 'off'} "
                f"critic_baseline_overlap={'on' if _POCA_OPTIMIZATIONS.critic_baseline_overlap else 'off'} "
                f"cuda_graphs={'on' if _POCA_OPTIMIZATIONS.cuda_graphs else 'off'} "
                f"tensor_cache={'on' if tensor_cache is not None else 'off'} "
                f"cache_storage={device_cache['storage']} "
                f"cache_mib={device_cache['bytes'] / (1024 * 1024):.1f} "
                f"cache_free_mib={device_cache['free_before'] / (1024 * 1024):.1f} "
                f"cache_driver_free_mib={device_cache.get('driver_free_before', 0) / (1024 * 1024):.1f} "
                f"cache_allocator_reusable_mib={device_cache.get('allocator_reusable_before', 0) / (1024 * 1024):.1f} "
                f"cache_reserve_mib={device_cache['reserve'] / (1024 * 1024):.1f} "
                f"cache_cleanup={device_cache.get('empty_cache_seconds', 0.0):.6f} "
                f"fixed_cache_reason={device_cache.get('fixed_cache_reason', 'admitted')} "
                f"group_cache_policy={device_cache.get('group_promotion_reason', 'cpu-resident')} "
                f"group_cache_driver_free_mib={device_cache.get('group_driver_free_before', 0) / (1024 * 1024):.1f} "
                f"group_cache_allocator_reusable_mib={device_cache.get('group_allocator_reusable_before', 0) / (1024 * 1024):.1f} "
                f"group_cache_cleanup={device_cache.get('group_empty_cache_seconds', 0.0):.6f} "
                f"cache_copy={device_cache['copy_seconds']:.6f} "
                f"group_obs={'packed' if tensor_cache is not None and isinstance(tensor_cache.get('groupmate_obs'), _PocaPackedGroupObs) else 'ragged-minibatch'} "
                f"group_cache_storage={device_cache.get('group_storage', 'off')} "
                f"group_cache_mib={device_cache.get('group_bytes', 0) / (1024 * 1024):.1f} "
                f"group_cache_copy={device_cache.get('group_copy_seconds', 0.0):.6f} "
                f"materialize={materialize_seconds:.6f} "
                f"diagnostic_profile={diagnostic_profile_seconds:.6f}",
                flush=True,
            )
            print(
                "[Bees PPO variability] workload "
                f"experiences={int(workload_profile.get('experiences', 0))} "
                f"group_rows={int(workload_profile.get('groupmate_rows', 0))} "
                f"group_mean={workload_profile.get('groupmates_mean', 0.0):.2f} "
                f"group_p50={workload_profile.get('groupmates_p50', 0.0):.1f} "
                f"group_p90={workload_profile.get('groupmates_p90', 0.0):.1f} "
                f"group_p99={workload_profile.get('groupmates_p99', 0.0):.1f} "
                f"group_max={int(workload_profile.get('groupmates_max', 0))} "
                f"factions=bee:{int(workload_profile.get('bee_rows', 0))},"
                f"human:{int(workload_profile.get('human_rows', 0))},"
                f"mixed:{int(workload_profile.get('mixed_rows', 0))} "
                f"slot_rows={int(workload_profile.get('slot_profile_rows', 0))} "
                f"allies=p50:{workload_profile.get('allies_p50', 0.0):.1f},"
                f"p90:{workload_profile.get('allies_p90', 0.0):.1f},"
                f"p99:{workload_profile.get('allies_p99', 0.0):.1f},"
                f"max:{int(workload_profile.get('allies_max', 0))} "
                f"enemies=p50:{workload_profile.get('enemies_p50', 0.0):.1f},"
                f"p90:{workload_profile.get('enemies_p90', 0.0):.1f},"
                f"p99:{workload_profile.get('enemies_p99', 0.0):.1f},"
                f"max:{int(workload_profile.get('enemies_max', 0))} "
                f"collisions=p90:{workload_profile.get('collisions_p90', 0.0):.1f},"
                f"p99:{workload_profile.get('collisions_p99', 0.0):.1f},"
                f"max:{int(workload_profile.get('collisions_max', 0))} "
                f"mining_p90={workload_profile.get('mining_p90', 0.0):.1f} "
                f"map_p90={workload_profile.get('map_objects_p90', 0.0):.1f} "
                f"limits=allies:{int(workload_profile.get('limit_allies', 0))},"
                f"enemies:{int(workload_profile.get('limit_enemies', 0))},"
                f"weapons:{int(workload_profile.get('limit_entity_weapons', 0))},"
                f"mining:{int(workload_profile.get('limit_mining', 0))},"
                f"map:{int(workload_profile.get('limit_map_objects', 0))},"
                f"collisions:{int(workload_profile.get('limit_collisions', 0))} "
                f"cache={workload_profile.get('cache_storage', 'off')}:"
                f"{workload_profile.get('cache_mib', 0.0):.1f}MiB "
                f"group_cache={workload_profile.get('group_cache_storage', 'off')}:"
                f"{workload_profile.get('group_cache_mib', 0.0):.1f}MiB "
                f"group_cache_rows={int(workload_profile.get('group_cache_input_rows', 0))}->"
                f"{int(workload_profile.get('group_cache_unique_rows', 0))}",
                flush=True,
            )

        completed_minibatches = 0
        _POCA_UPDATE_CACHE_STATE.cache = tensor_cache
        _POCA_UPDATE_CACHE_STATE.dual_minibatches = 0
        _POCA_UPDATE_CACHE_STATE.dual_rows = 0
        _POCA_UPDATE_CACHE_STATE.dual_attempts = 0
        _POCA_UPDATE_CACHE_STATE.dual_busy = 0
        _POCA_UPDATE_CACHE_STATE.dual_memory_rejections = 0
        _POCA_UPDATE_CACHE_STATE.dual_shrunk = 0
        _POCA_UPDATE_CACHE_STATE.dual_forward_oom = 0
        _POCA_UPDATE_CACHE_STATE.secondary_resident_rows = 0
        _POCA_UPDATE_CACHE_STATE.secondary_resident_bytes = 0
        from bees_hub_live_metrics import try_gpu_slot, SecondaryLearnerLease
        _POCA_UPDATE_CACHE_STATE.dual_lease = SecondaryLearnerLease() if dual_enabled else None
        _POCA_UPDATE_CACHE_STATE.dual_share = requested_secondary_share
        _POCA_UPDATE_CACHE_STATE.dual_executor = None
        _POCA_UPDATE_CACHE_STATE.dual_plan_prefetcher = None
        _POCA_UPDATE_CACHE_STATE.dual_prefetched_plans = None
        _POCA_UPDATE_CACHE_STATE.dual_next_indices = None
        _POCA_UPDATE_CACHE_STATE.dual_last_minibatch = False
        # If the controller retired second-device work, return its unused
        # allocator memory. Do this at a completed-update boundary, not
        # every minibatch (which would also disrupt the primary allocator).
        previous_share = getattr(self.optimizer, "_bees_previous_secondary_share", 0)
        if previous_share and not _POCA_UPDATE_CACHE_STATE.dual_share:
            # Graph lifetime management above retired the former route.
            # Retire its replica storage even if inference is presently busy; trim
            # unused allocator blocks under the GPU lease when available.
            exchange = getattr(self.optimizer,"_bees_secondary_exchange",None)
            if exchange is not None:
                exchange.clear()
            self.optimizer._bees_secondary_modules = {}
            self.optimizer._bees_dual_timing = None
            with try_gpu_slot(os.environ.get("BEES_SECONDARY_LEARNER_GPU_LOCK"), 1) as admitted:
                if admitted and torch.cuda.memory_allocated(1)==0:
                    torch.cuda.empty_cache()
                    self.optimizer._bees_previous_secondary_share = 0
        elif _POCA_UPDATE_CACHE_STATE.dual_share:
            self.optimizer._bees_previous_secondary_share = _POCA_UPDATE_CACHE_STATE.dual_share
        # Only the complete trainer update owns these detached statistics;
        # direct optimizer.update callers retain their existing float API.
        _POCA_UPDATE_CACHE_STATE.defer_stats = True
        hardware_profiler = (
            _PocaUpdateHardwareProfiler().start()
            if diagnostics_enabled else None
        )
        operator_profiler = _start_poca_one_update_profile()
        hardware_started = time.perf_counter() if diagnostics_enabled else 0.0
        hardware_summary = {}
        loop_completed = False
        retired_shards = retired_fixed = None
        try:
            if _POCA_UPDATE_CACHE_STATE.dual_share:
                from bees_runtime_capacity import PocaExecutor
                _POCA_UPDATE_CACHE_STATE.dual_executor = PocaExecutor("secondary")
            if packed_lookahead or (tensor_cache is not None and dual_enabled):
                _POCA_UPDATE_CACHE_STATE.dual_plan_prefetcher = _PocaDualPlanPrefetcher(
                    self.optimizer,preload_gate=gate)
            gradient_noise = _sample_poca_gradient_noise(
                self, update_buffer, tensor_cache, batch_size,
            )
            from bees_hub_live_metrics import configured as metrics_configured
            lag_counts = lag_probe = None
            if metrics_configured():
                lag_index, counts, lag_groups = _poca_policy_age_rows(
                    update_buffer,sample_rows=tensor_cache is not None and self.policy.sequence_length==1)
                lag_counts = {'policy_lag_counts_update': lag_index,
                              **{f'policy_lag_{bucket}_ppo_experiences': count
                                 for bucket,count in counts.items()}}
                if lag_groups is not None:
                    lag_probe = _sample_poca_policy_lag(self,update_buffer,tensor_cache,
                                                        batch_size,lag_index,lag_groups)
                del lag_groups
            for _epoch_index in range(num_epoch):
                _POCA_UPDATE_CACHE_STATE.actor_update = True
                current_batch_size = batch_size
                current_n_sequences = max(
                    int(
                        current_batch_size
                        / self.policy.sequence_length
                    ),
                    1,
                )
                epoch_order = None
                if tensor_cache is None:
                    update_buffer.shuffle(
                        sequence_length=self.policy.sequence_length
                    )
                else:
                    epoch_order = np.arange(
                        buffer_length,
                        dtype=np.int64,
                    )
                    np.random.shuffle(epoch_order)
                    if team_groups is not None:
                        _poca_shuffle_team_minibatches(epoch_order,
                            (buffer_length//current_batch_size)*current_batch_size,
                            team_groups)

                epoch_num_batches = (
                    buffer_length // current_batch_size
                )
                offsets = list(
                    range(
                        0,
                        epoch_num_batches * current_batch_size,
                        current_batch_size,
                    )
                )
                pending_cpu = {}
                if (
                    tensor_cache is not None
                    and cpu_preparer is not None
                    and cpu_preparer.enabled
                    and offsets
                ):
                    for prepare_index in range(
                        min(cpu_preparer.depth, len(offsets))
                    ):
                        prepare_offset = offsets[prepare_index]
                        pending_cpu[prepare_index] = cpu_preparer.submit(
                            epoch_order[
                                prepare_offset :
                                prepare_offset + current_batch_size
                            ]
                        )

                pending_prefetch = None
                if (
                    tensor_cache is not None
                    and not pending_cpu
                    and prefetcher is not None
                    and prefetcher.enabled
                    and offsets
                ):
                    first = offsets[0]
                    pending_prefetch = prefetcher.submit(
                        epoch_order[
                            first : first + current_batch_size
                        ]
                    )

                for offset_index, i in enumerate(offsets):
                    completed_minibatches += 1
                    minibatch_started = time.perf_counter()
                    if tensor_cache is None:
                        minibatch = update_buffer.make_mini_batch(
                            i,
                            i + current_batch_size,
                        )
                        _POCA_UPDATE_CACHE_STATE.indices = None
                    else:
                        indices = epoch_order[
                            i : i + current_batch_size
                        ]
                        if (
                            cpu_preparer is not None
                            and cpu_preparer.enabled
                        ):
                            prepared_cpu = cpu_preparer.consume(
                                pending_cpu.pop(offset_index)
                            )
                            if cpu_preparer.full_minibatch:
                                selected_minibatch = prepared_cpu
                            else:
                                selected_minibatch = (
                                    _select_poca_update_tensor_cache(
                                        tensor_cache,
                                        indices,
                                        groupmate_obs_override=(
                                            prepared_cpu["groupmate_obs"]
                                        ),
                                    )
                                )
                                selected_minibatch[
                                    "observation_dedup"
                                ] = prepared_cpu.get(
                                    "observation_dedup"
                                )
                                selected_minibatch[
                                    "packed_entity_plan"
                                ] = prepared_cpu.get(
                                    "packed_entity_plan"
                                )
                                if prepared_cpu.get(
                                    "slot_limits"
                                ) is not None:
                                    selected_minibatch[
                                        "slot_limits"
                                    ] = prepared_cpu[
                                        "slot_limits"
                                    ]
                            _POCA_UPDATE_CACHE_STATE.minibatch = (
                                selected_minibatch
                            )
                            _POCA_UPDATE_CACHE_STATE.indices = None
                            next_prepare_index = (
                                offset_index + cpu_preparer.depth
                            )
                            if next_prepare_index < len(offsets):
                                prepare_offset = offsets[next_prepare_index]
                                pending_cpu[next_prepare_index] = (
                                    cpu_preparer.submit(
                                        epoch_order[
                                            prepare_offset :
                                            prepare_offset + current_batch_size
                                        ]
                                    )
                                )
                        elif (
                            prefetcher is not None
                            and prefetcher.enabled
                        ):
                            _POCA_UPDATE_CACHE_STATE.minibatch = (
                                prefetcher.consume(pending_prefetch)
                            )
                            _POCA_UPDATE_CACHE_STATE.indices = None
                            next_offset_index = offset_index + 1
                            pending_prefetch = (
                                prefetcher.submit(
                                    epoch_order[
                                        offsets[next_offset_index] :
                                        offsets[next_offset_index]
                                        + current_batch_size
                                    ]
                                )
                                if next_offset_index < len(offsets)
                                else None
                            )
                        else:
                            _POCA_UPDATE_CACHE_STATE.indices = indices
                        # The optimizer reads the selected rows from the cache.
                        # Passing the original buffer preserves the public
                        # ML-Agents optimizer signature without copying fields.
                        minibatch = update_buffer

                    # Capture one representative minibatch after two
                    # warmups. Only this opt-in sample performs a final CUDA
                    # synchronize so Nsight includes all queued kernels.
                    nsight_sample = (
                        completed_minibatches == 3
                        and _poca_nsight_claim_minibatch()
                    )
                    if nsight_sample:
                        from mlagents.torch_utils import torch

                        torch.cuda.nvtx.range_push("BeesPpoSample")
                        _POCA_NSIGHT_STATE.active = True
                        print(
                            "[Bees Nsight] capture started PPO minibatch=3",
                            flush=True,
                        )
                    try:
                        _POCA_UPDATE_CACHE_STATE.dual_last_minibatch = completed_minibatches == total_minibatches
                        if (_POCA_UPDATE_CACHE_STATE.dual_plan_prefetcher is not None
                                and epoch_order is not None and offset_index+1 < len(offsets)):
                            next_offset = offsets[offset_index+1]
                            _POCA_UPDATE_CACHE_STATE.dual_next_indices = epoch_order[next_offset:next_offset+current_batch_size]
                        else:
                            _POCA_UPDATE_CACHE_STATE.dual_next_indices = None
                        update_stats = self.optimizer.update(
                            minibatch,
                            current_n_sequences,
                        )
                    finally:
                        _POCA_UPDATE_CACHE_STATE.indices = None
                        _POCA_UPDATE_CACHE_STATE.minibatch = None
                        if nsight_sample:
                            try:
                                torch.cuda.synchronize()
                            finally:
                                _POCA_NSIGHT_STATE.active = False
                                torch.cuda.nvtx.range_pop()
                            print(
                                "[Bees Nsight] capture range closed; "
                                "training continues normally",
                                flush=True,
                            )

                    # Establish a conservative primary workspace during the
                    # first update, not after all epochs have finished. The
                    # first successful primary minibatch includes Adam state
                    # initialization and any diagnostic probe allocations.
                    # Subsequent secondary admissions still require fresh
                    # inference telemetry, matching shapes and driver headroom.
                    if (workspace_baseline is not None
                            and requested_secondary_share
                            and not _POCA_UPDATE_CACHE_STATE.dual_minibatches
                            and not getattr(self.optimizer, "_bees_single_device_workspace", None)):
                        peak = max(0, int(torch.cuda.max_memory_allocated()) - workspace_baseline)
                        if peak:
                            # The completed minibatch may not contain the
                            # largest group in the frozen buffer. Do not
                            # advertise a structural envelope not measured.
                            measured_counts = tensor_cache["groupmate_counts"][indices]
                            self.optimizer._bees_single_device_workspace = {
                                **workspace_shape,
                                "max_groupmates": int(measured_counts.max()) if measured_counts.size else 0,
                                "peak_extra_bytes": peak,
                            }

                    reward_started = time.perf_counter()
                    if tensor_cache is None:
                        reward_stats = self.optimizer.update_reward_signals(
                            minibatch
                        )
                    else:
                        # The cache is enabled only for extrinsic reward, whose
                        # update() is a no-op. Non-extrinsic providers use the
                        # stock AgentBuffer path above.
                        reward_stats = {}
                    _poca_record_timing(
                        "reward_signals",
                        time.perf_counter() - reward_started,
                    )
                    update_stats.update(reward_stats)
                    _poca_record_timing(
                        "minibatch_total",
                        time.perf_counter() - minibatch_started,
                    )
                    for stat_name, value in update_stats.items():
                        batch_update_stats[stat_name].append(value)
                    if operator_profiler is not None:
                        try:
                            operator_profiler.step()
                        except Exception as exc:
                            print(
                                "[Bees PPO profile] sample step failed; "
                                "continuing unprofiled: "
                                f"{type(exc).__name__}: {exc}",
                                flush=True,
                            )
                            _finish_poca_one_update_profile(
                                operator_profiler
                            )
                            operator_profiler = None
            loop_completed = True
        finally:
            _finish_poca_one_update_profile(operator_profiler)
            hardware_loop_seconds = (
                time.perf_counter() - hardware_started
                if diagnostics_enabled else 0.0
            )
            if hardware_profiler is not None:
                hardware_summary = hardware_profiler.stop(
                    hardware_loop_seconds
                )
            dual_prefetcher = getattr(_POCA_UPDATE_CACHE_STATE, "dual_plan_prefetcher", None)
            if dual_prefetcher is not None:
                dual_prefetcher.close()
                _POCA_UPDATE_CACHE_STATE.dual_plan_prefetcher = None
            _POCA_UPDATE_CACHE_STATE.dual_next_indices = None
            _POCA_UPDATE_CACHE_STATE.dual_prefetched_plans = None
            executor = getattr(_POCA_UPDATE_CACHE_STATE, "dual_executor", None)
            if executor is not None:
                executor.shutdown(wait=True)
                _POCA_UPDATE_CACHE_STATE.dual_executor = None
            lease = getattr(_POCA_UPDATE_CACHE_STATE, "dual_lease", None)
            if lease is not None:
                lease.finish()
                _POCA_UPDATE_CACHE_STATE.dual_lease = None
            if cpu_preparer is not None:
                cpu_preparer.close()
            if prefetcher is not None:
                prefetcher.close()
            if tensor_cache is not None:
                retired_shards = tensor_cache.pop("_dual_observation_shards",None)
                retired_fixed = tensor_cache.pop("_dual_fixed_cache",None)
                tensor_cache.pop("_dual_residency_attempted",None)
            # Successful captures may survive this frozen buffer. A failed
            # update must not leave a partially executed graph for reuse.
            if not loop_completed:
                _poca_release_dual_graphs(self.optimizer)
                _poca_release_full_cuda_graph(self.optimizer.optimizer)
            _POCA_UPDATE_CACHE_STATE.graph_coefficients = {}
            _POCA_UPDATE_CACHE_STATE.dual_last_minibatch = False
            _POCA_UPDATE_CACHE_STATE.cache = None
            _POCA_UPDATE_CACHE_STATE.indices = None
            _POCA_UPDATE_CACHE_STATE.minibatch = None
            _POCA_UPDATE_CACHE_STATE.defer_stats = False
            _POCA_UPDATE_CACHE_STATE.actor_update = True
            _POCA_UPDATE_CACHE_STATE.graph_replay_only = False
            _POCA_UPDATE_CACHE_STATE.graph_layout_admissions = None
            _POCA_UPDATE_CACHE_STATE.graph_layout_envelope = None
            if gate is not None:
                with gate["lock"]:
                    gate["open"] = False

        if getattr(default_device(), "type", None) == "cuda":
            # Complete device work exactly once, also resolving the timing
            # events. Retain the same ownership boundary for trajectory work.
            torch.cuda.synchronize()
        _poca_flush_cuda_timings()
        # The completion barrier above has finished the primary work, and
        # each secondary lease has synchronized before being returned.
        # Retire only successfully consumed buffers; stale previews and
        # OOM paths never publish writable storage for the next update.
        if loop_completed and tensor_cache is not None and default_device().type=="cuda":
            primary_pool = tensor_cache["current_obs"][0]
            if primary_pool.device.type!="cuda" and retired_shards and 0 in retired_shards:
                primary_pool = retired_shards[0]["source"]["current_obs"][0]
            _poca_retire_device_storage(
                self.optimizer,primary_pool,tensor_cache.pop("_bees_fixed_storage",None),
                torch.cuda.current_device(),device_cache["reserve"])
            if requested_secondary_share:
                secondary_pool = (retired_shards[1]["source"]["current_obs"][0]
                                  if retired_shards and 1 in retired_shards else None)
                _poca_retire_device_storage(
                    self.optimizer,secondary_pool,
                    None if retired_fixed is None else retired_fixed.get("_bees_fixed_storage"),
                    1,getattr(self.optimizer,"_bees_secondary_inference_reserve",0))
        retired_shards = retired_fixed = None
        # Keep graph lifetime management at the existing completion boundary.
        _poca_update_graph_lifetime(
            self.optimizer, workspace_shape, requested_secondary_share, finished=True)
        update_seconds = time.perf_counter() - update_started
        if diagnostics_enabled:
            print(
                "[Bees PPO timing] update end "
                f"minibatches={completed_minibatches}/{total_minibatches} "
                f"seconds={update_seconds:.6f} "
                f"normalize={_poca_average_timing('advantage_normalization'):.6f} "
                f"materialize={_poca_average_timing('materialize'):.6f} "
                f"diagnostic_profile={_poca_average_timing('diagnostic_profile'):.6f} "
                f"cache_copy={_poca_average_timing('device_cache_copy'):.6f} "
                f"group_cache_copy={_poca_average_timing('group_cache_copy'):.6f} "
                f"cache_storage={device_cache['storage']} "
                f"transfer={_poca_average_timing('cache_transfer'):.6f} "
                f"avg_minibatch={_poca_average_timing('minibatch_total'):.6f} "
                f"prepare={_poca_average_timing('prepare'):.6f} "
                f"decay={_poca_average_timing('decay'):.6f} "
                f"reward_tensors={_poca_average_timing('reward_tensors'):.6f} "
                f"current_obs={_poca_average_timing('current_obs'):.6f} "
                f"group_pad={_poca_average_timing('group_obs_padding'):.6f} "
                f"group_tensors={_poca_average_timing('group_obs_tensors'):.6f} "
                f"action_masks={_poca_average_timing('action_masks'):.6f} "
                f"current_actions={_poca_average_timing('current_actions'):.6f} "
                f"group_actions={_poca_average_timing('group_actions'):.6f} "
                f"memories={_poca_average_timing('memories'):.6f} "
                f"actor={_poca_average_timing('actor_get_stats'):.6f} "
                f"critic={_poca_average_timing('critic_pass'):.6f} "
                f"baseline={_poca_average_timing('baseline'):.6f} "
                f"sparse_attention={_poca_average_timing('critic_sparse_attention'):.6f} "
                f"cuda_actor={_poca_average_timing('cuda_actor_get_stats'):.6f} "
                f"cuda_critic={_poca_average_timing('cuda_critic_pass'):.6f} "
                f"cuda_baseline={_poca_average_timing('cuda_baseline'):.6f} "
                f"old_probs_masks={_poca_average_timing('old_probs_masks'):.6f} "
                f"losses={_poca_average_timing('losses'):.6f} "
                f"learning_rate={_poca_average_timing('learning_rate'):.6f} "
                f"zero_grad={_poca_average_timing('zero_grad'):.6f} "
                f"backward={_poca_average_timing('backward'):.6f} "
                f"optimizer_step={_poca_average_timing('optimizer_step'):.6f} "
                f"cuda_backward={_poca_average_timing('cuda_backward'):.6f} "
                f"cuda_optimizer_step={_poca_average_timing('cuda_optimizer_step'):.6f} "
                f"parallel_submit={_poca_average_timing('parallel_forward_submit'):.6f} "
                f"parallel_join={_poca_average_timing('parallel_forward_join'):.6f} "
                f"cuda_parallel={_poca_average_timing('cuda_parallel_forward'):.6f} "
                f"backward_join={_poca_average_timing('backward_stream_join'):.6f} "
                f"prefetch_wait={_poca_average_timing('prefetch_cpu_wait'):.6f} "
                f"cuda_prefetch={_poca_average_timing('cuda_prefetch'):.6f} "
                f"cpu_prepare_wait={_poca_average_timing('cpu_prepare_wait'):.6f} "
                f"cpu_prepare_work={_poca_average_timing('cpu_prepare_work'):.6f} "
                f"cpu_prepare_select={_poca_average_timing('cpu_prepare_select'):.6f} "
                f"cpu_prepare_dedup={_poca_average_timing('cpu_prepare_dedup'):.6f} "
                f"cpu_prepare_packing={_poca_average_timing('cpu_prepare_packing'):.6f} "
                f"cpu_prepare_pin={_poca_average_timing('cpu_prepare_pin'):.6f} "
                f"cpu_prepare_transfer={_poca_average_timing('cpu_prepare_transfer_submit'):.6f} "
                f"cuda_cpu_prepare_transfer={_poca_average_timing('cuda_cpu_prepare_transfer'):.6f} "
                f"dedup_rows={int(getattr(_POCA_TIMING_STATE, 'dedup_input_rows', 0))} "
                f"dedup_unique={int(getattr(_POCA_TIMING_STATE, 'dedup_unique_rows', 0))} "
                f"dedup_saved={max(0, int(getattr(_POCA_TIMING_STATE, 'dedup_input_rows', 0)) - int(getattr(_POCA_TIMING_STATE, 'dedup_unique_rows', 0)))} "
                f"graph_warmups={int(getattr(_POCA_TIMING_STATE, 'graph_warmups', 0))} "
                f"graph_captures={int(getattr(_POCA_TIMING_STATE, 'graph_captures', 0))} "
                f"graph_replays={int(getattr(_POCA_TIMING_STATE, 'graph_replays', 0))} "
                f"graph_skips={int(getattr(_POCA_TIMING_STATE, 'graph_skips', 0))} "
                f"graph_memory_skips={int(getattr(_POCA_TIMING_STATE, 'graph_memory_skips', 0))} "
                f"graph_layout_skips={int(getattr(_POCA_TIMING_STATE, 'graph_layout_skips', 0))} "
                f"graph_full_captures={int(getattr(_POCA_TIMING_STATE, 'graph_full_captures', 0))} "
                f"graph_full_replays={int(getattr(_POCA_TIMING_STATE, 'graph_full_replays', 0))} "
                f"graph_adam_captures={int(getattr(_POCA_TIMING_STATE, 'graph_adam_captures', 0))} "
                f"graph_adam_replays={int(getattr(_POCA_TIMING_STATE, 'graph_adam_replays', 0))} "
                f"dual_graph_captures={int(_POCA_TIMING_STATE.dual_graph_captures)} "
                f"dual_graph_replays={int(_POCA_TIMING_STATE.dual_graph_replays)} "
                f"graph_capture={_poca_average_timing('cuda_graph_capture'):.6f} "
                f"graph_input_copy={_poca_average_timing('cuda_graph_input_copy'):.6f} "
                f"graph_replay_submit={_poca_average_timing('cuda_graph_replay_submit'):.6f} "
                f"stats={_poca_average_timing('stats'):.6f} "
                f"optimizer_total={_poca_average_timing('optimizer_total'):.6f} "
                f"cuda_optimizer_total={_poca_average_timing('cuda_optimizer_total'):.6f} "
                f"reward={_poca_average_timing('reward_signals'):.6f}",
                flush=True,
            )

            minibatch_distribution = _poca_timing_distribution(
                "minibatch_total"
            )
            cuda_span_distribution = _poca_timing_distribution(
                "cuda_optimizer_total"
            )
            cuda_unattributed = _poca_cuda_unattributed_distribution()
            print(
                "[Bees PPO variability] hardware "
                f"optimizer_wall={hardware_loop_seconds:.3f} "
                f"cpu_samples={int(hardware_summary.get('cpu_samples', 0))} "
                f"gpu_samples={int(hardware_summary.get('gpu_samples', 0))} "
                f"process_cpu_avg={hardware_summary.get('process_cpu_avg', 0.0):.1f} "
                f"process_cpu_max={hardware_summary.get('process_cpu_max', 0.0):.1f} "
                f"process_cpu_equiv={hardware_summary.get('process_cpu_equivalent_percent', 0.0):.1f} "
                f"system_cpu_avg={hardware_summary.get('system_cpu_avg', 0.0):.1f} "
                f"hottest_core_avg={hardware_summary.get('hottest_core_avg', 0.0):.1f} "
                f"hottest_core_max={hardware_summary.get('hottest_core_max', 0.0):.1f} "
                f"rss_max_mib={hardware_summary.get('rss_mib_max', 0.0):.1f} "
                f"ram_percent_max={hardware_summary.get('system_ram_percent_max', 0.0):.1f} "
                f"ram_available_min_mib={hardware_summary.get('system_ram_available_mib_min', 0.0):.1f} "
                f"swap_max={hardware_summary.get('swap_percent_max', 0.0):.1f} "
                f"ctx_voluntary={hardware_summary.get('ctx_voluntary_delta', 0.0):.0f} "
                f"ctx_involuntary={hardware_summary.get('ctx_involuntary_delta', 0.0):.0f} "
                f"gpu_util_avg={hardware_summary.get('gpu_util_avg', 0.0):.1f} "
                f"gpu_util_min={hardware_summary.get('gpu_util_min', 0.0):.1f} "
                f"gpu_util_max={hardware_summary.get('gpu_util_max', 0.0):.1f} "
                f"gpu_mem_util_avg={hardware_summary.get('memory_util_avg', 0.0):.1f} "
                f"gpu_clock_avg={hardware_summary.get('graphics_clock_mhz_avg', 0.0):.0f} "
                f"gpu_clock_min={hardware_summary.get('graphics_clock_mhz_min', 0.0):.0f} "
                f"gpu_clock_max={hardware_summary.get('graphics_clock_mhz_max', 0.0):.0f} "
                f"gpu_mem_clock_avg={hardware_summary.get('memory_clock_mhz_avg', 0.0):.0f} "
                f"temp_max_c={hardware_summary.get('temperature_c_max', 0.0):.1f} "
                f"power_avg_w={hardware_summary.get('power_w_avg', 0.0):.1f} "
                f"power_max_w={hardware_summary.get('power_w_max', 0.0):.1f} "
                f"pstate={hardware_summary.get('pstate', '-')} "
                f"vram_used_max_mib={hardware_summary.get('memory_used_mib_max', 0.0):.1f} "
                f"cuda_peak_alloc_mib={hardware_summary.get('cuda_peak_allocated_mib', 0.0):.1f} "
                f"cuda_peak_reserved_mib={hardware_summary.get('cuda_peak_reserved_mib', 0.0):.1f} "
                f"cuda_free_end_mib={hardware_summary.get('cuda_free_end_mib', 0.0):.1f}",
                flush=True,
            )
            print(
                "[Bees PPO variability] timing "
                f"minibatch_p50={minibatch_distribution['p50']:.6f} "
                f"minibatch_p90={minibatch_distribution['p90']:.6f} "
                f"minibatch_max={minibatch_distribution['max']:.6f} "
                f"cuda_span_p50={cuda_span_distribution['p50']:.6f} "
                f"cuda_span_p90={cuda_span_distribution['p90']:.6f} "
                f"cuda_span_max={cuda_span_distribution['max']:.6f} "
                f"cuda_unattributed_p50={cuda_unattributed['p50']:.6f} "
                f"cuda_unattributed_p90={cuda_unattributed['p90']:.6f} "
                f"cuda_unattributed_max={cuda_unattributed['max']:.6f}",
                flush=True,
            )
            _poca_record_variability_history(
                update_seconds,
                workload_profile,
                hardware_summary,
            )
        else:
            print(
                "[Bees PPO timing] update end "
                f"minibatches={completed_minibatches}/{total_minibatches} "
                f"seconds={update_seconds:.6f} "
                f"cache_storage={device_cache['storage']} "
                f"dual_graph_captures={int(_POCA_TIMING_STATE.dual_graph_captures)} "
                f"dual_graph_replays={int(_POCA_TIMING_STATE.dual_graph_replays)} "
                "diagnostics=off",
                flush=True,
            )

        _POCA_TIMING_STATE.timing_totals = None
        _POCA_TIMING_STATE.timing_counts = None
        _POCA_TIMING_STATE.timing_samples = None
        _POCA_TIMING_STATE.cuda_events = None
        _POCA_TIMING_STATE.graph_warmups = 0
        _POCA_TIMING_STATE.graph_captures = 0
        _POCA_TIMING_STATE.graph_replays = 0
        _POCA_TIMING_STATE.graph_skips = 0
        _POCA_TIMING_STATE.parallel_streams = ()
        _POCA_TIMING_STATE.dedup_input_rows = 0
        _POCA_TIMING_STATE.dedup_unique_rows = 0

        # Reduce detached GPU statistics on-device, then transfer the
        # small vector once. This removes reporting-induced synchronization
        # without enabling any experimental graph or critic execution mode.
        from mlagents.torch_utils import torch
        tensor_stats = {}
        learning_stats = {}
        for stat, stat_list in batch_update_stats.items():
            if stat_list and torch.is_tensor(stat_list[0]):
                mean = torch.stack([value.detach() for value in stat_list]).mean()
                tensor_stats.setdefault((mean.device, mean.dtype), []).append((stat, mean))
            else:
                mean = float(np.mean(stat_list))
                learning_stats[stat] = mean
                self._stats_reporter.add_stat(stat, mean)
        for group in tensor_stats.values():
            values = torch.stack([value for _, value in group]).cpu().tolist()
            for (stat, _), value in zip(group, values):
                learning_stats[stat] = float(value)
                self._stats_reporter.add_stat(stat, float(value))

        # The Hub intentionally filters nonfinite telemetry, but that must
        # never turn a numerically failed update into a published policy.
        # Check the already reduced statistics before counting this update
        # or allowing the asynchronous pipeline to publish the new weights.
        invalid_stats = [name for name, value in learning_stats.items()
                         if (name.startswith(("Losses/", "Policy/Entropy"))
                             and not math.isfinite(value))]
        if invalid_stats:
            self._bees_invalid_optimizer_state = (
                "nonfinite completed-update statistics: " + ", ".join(invalid_stats))
            raise RuntimeError("[Bees PPO] " + self._bees_invalid_optimizer_state)

        if self.optimizer.bc_module:
            update_stats = self.optimizer.bc_module.update()
            for stat, val in update_stats.items():
                self._stats_reporter.add_stat(stat, val)

        # Check model weights, normalizers and Adam moments at publication,
        # not per minibatch. Batch small tensors into bounded GPU reductions;
        # retain individual checks only for the exceptional nonfinite case.
        with torch.no_grad():
            checks = {}
            for role, module in (("actor", self.optimizer.policy.actor),
                                 ("critic", self.optimizer.critic)):
                for name, tensor in module.state_dict().items():
                    if torch.is_tensor(tensor) and tensor.is_floating_point():
                        checks.setdefault((tensor.device, tensor.dtype), []).append(
                            (role + "." + name, tensor))
            for index, state in enumerate(self.optimizer.optimizer.state.values()):
                for name, tensor in state.items():
                    if torch.is_tensor(tensor) and tensor.is_floating_point():
                        checks.setdefault((tensor.device, tensor.dtype), []).append(
                            (f"adam.{index}.{name}", tensor))

            def finite_pack(parts):
                values = (parts[0] if len(parts) == 1 else
                          torch.cat([part.reshape(-1) for part in parts]))
                return torch.isfinite(values).all()

            invalid_state = []
            for group in checks.values():
                flags, pending, elements = [], [], 0
                limit = max(1, (8 * 1024 * 1024) // group[0][1].element_size())
                for _, tensor in group:
                    if pending and elements + tensor.numel() > limit:
                        flags.append(finite_pack(pending))
                        pending, elements = [], 0
                    pending.append(tensor)
                    elements += tensor.numel()
                if pending:
                    flags.append(finite_pack(pending))
                if not bool(torch.stack(flags).all().item()):
                    invalid_state.extend(
                        name for name, tensor in group
                        if not bool(torch.isfinite(tensor).all().item()))
        if invalid_state:
            self._bees_invalid_optimizer_state = (
                "nonfinite model/Adam state: " + ", ".join(invalid_state[:12]))
            raise RuntimeError("[Bees PPO] " + self._bees_invalid_optimizer_state)

        factorized_critic = getattr(self.optimizer, "critic", None)
        if (
            getattr(self.optimizer, "_bees_factorized_poca", False)
            and factorized_critic is not None
            and hasattr(
                factorized_critic,
                "complete_training_buffer",
            )
        ):
            bootstrap_remaining = (
                factorized_critic.complete_training_buffer()
            )
            if bootstrap_remaining > 0 or not actor_training_enabled:
                print(
                    "[Bees POCA factorized] critic bootstrap "
                    f"buffers_remaining={bootstrap_remaining}",
                    flush=True,
                )

        peak_workspace = None
        if workspace_baseline is not None:
            # Global allocator peaks include allocations on the lookahead
            # stream. Do not feed the next batch's residency back into the
            # optimizer's workspace reserve. Use the uncontaminated prefix
            # and the last measured envelope; every 16th update refreshes
            # the envelope without overlap.
            if gate is not None and gate["started"]:
                peak_workspace = max(
                    int(overlap_workspace["peak_extra_bytes"]),
                    int(gate["peak_before"])-workspace_baseline)
            else:
                peak_workspace = max(0, int(torch.cuda.max_memory_allocated()) - workspace_baseline)
            self.optimizer._bees_workspace = {
                **workspace_shape,
                "peak_extra_bytes": peak_workspace,
            }
            if getattr(_POCA_UPDATE_CACHE_STATE, "dual_minibatches", 0)==0:
                previous = getattr(self.optimizer, "_bees_single_device_workspace", None)
                previous_peak = int(previous["peak_extra_bytes"]) if previous else 0
                # A smaller subsequent buffer must not erase a previously
                # measured larger envelope. Keep the actual dominating shape,
                # never synthesize a larger unmeasured combination of maxima.
                measured = (previous if previous and _poca_workspace_covers(previous, workspace_shape)
                            else workspace_shape)
                self.optimizer._bees_single_device_workspace = {
                    **measured, "peak_extra_bytes": max(previous_peak, peak_workspace),
                }
        # Optional BC runs after the normal optimizer barrier. Even in a
        # single-GPU job, completion must include its device work.
        if self.optimizer.bc_module and default_device().type == "cuda":
            torch.cuda.synchronize()
        update_buffer.reset_agent()
        gpu_group_bytes = 0
        if device_cache["group_storage"] == "cuda":
            # Packed cache accounting includes CPU lookup tables. Count only
            # the unique resident device tensors for the GPU measurement.
            seen = set()
            for field in tensor_cache["groupmate_obs"].fields:
                for position in field:
                    if position is not None and id(position.values) not in seen:
                        seen.add(id(position.values))
                        # Shared compact backing is already charged to the fixed cache.
                        if any(position.values is t for t in tensor_cache["current_obs"]):
                            continue
                        from bees_poca_compact_observations import CompactObservationPool
                        gpu_group_bytes += (position.values.device_bytes
                            if isinstance(position.values, CompactObservationPool)
                            else position.values.numel() * position.values.element_size())
        dual_share = getattr(_POCA_UPDATE_CACHE_STATE, "dual_share", 0)
        _POCA_UPDATE_CACHE_STATE.dual_share = 0
        exchange = getattr(self.optimizer,"_bees_secondary_exchange",None)
        exchange_end = exchange_start if exchange is None else (
            exchange.transferred_bytes,exchange.skipped_bytes,exchange.gradient_transfer_bytes)
        if exchange is not None and self.optimizer.bc_module:
            exchange.invalidate()
        from bees_hub_live_metrics import publish_policy_lag
        if lag_counts is not None:
            publish_policy_lag('policy-lag-counts-live', lag_counts)
        if lag_probe is not None:
            publish_policy_lag('policy-lag-probe-live', lag_probe)
        if gradient_noise is not None:
            from bees_hub_live_metrics import publish_gradient_noise
            publish_gradient_noise(gradient_noise)
        return completed_minibatches, {
            "learning_stats": learning_stats,
            # Count real row visits, including repeated PPO epochs. This is
            # deliberately separate from newly supplied buffer experiences.
            "optimizer_rows": completed_minibatches * batch_size,
            "first_epoch_rows": (buffer_length // batch_size) * batch_size,
            "graph_full_captures": int(getattr(_POCA_TIMING_STATE, "graph_full_captures", 0)),
            "graph_full_replays": int(getattr(_POCA_TIMING_STATE, "graph_full_replays", 0)),
            "graph_adam_captures": int(getattr(_POCA_TIMING_STATE, "graph_adam_captures", 0)),
            "graph_adam_replays": int(getattr(_POCA_TIMING_STATE, "graph_adam_replays", 0)),
            "graph_layout_skips": int(getattr(_POCA_TIMING_STATE, "graph_layout_skips", 0)),
            "graph_memory_skips": int(getattr(_POCA_TIMING_STATE, "graph_memory_skips", 0)),
            "secondary_optimizer_state_transfer_bytes": exchange_end[0]-exchange_start[0],
            "secondary_optimizer_state_skipped_bytes": exchange_end[1]-exchange_start[1],
            "secondary_optimizer_gradient_transfer_bytes": exchange_end[2]-exchange_start[2],
            "secondary_share": dual_share,
            "secondary_plan_prefetch_hits": dual_prefetcher.hits if dual_prefetcher is not None else 0,
            "secondary_plan_prefetch_misses": dual_prefetcher.misses if dual_prefetcher is not None else 0,
            "secondary_plan_prefetch_wait_seconds": dual_prefetcher.wait_seconds if dual_prefetcher is not None else 0.0,
            "secondary_plan_prefetch_staged_bytes": dual_prefetcher.staged_bytes if dual_prefetcher is not None else 0,
            "primary_plan_prefetch_ready": dual_prefetcher.primary_ready if dual_prefetcher is not None else 0,
            **({"primary_prefetch_workspace_rejected":dual_prefetcher.primary_workspace_rejected,
                "primary_prefetch_headroom_rejected":dual_prefetcher.primary_headroom_rejected,
                "primary_prefetch_input_rejected":dual_prefetcher.primary_input_rejected,
                "primary_prefetch_oom":dual_prefetcher.primary_oom,
                "primary_prefetch_submit_seconds":dual_prefetcher.submit_seconds,
                "primary_prefetch_submit_max_seconds":dual_prefetcher.submit_max_seconds,
                "primary_prefetch_resource_seconds":dual_prefetcher.resource_seconds,
                "primary_prefetch_device_wait_seconds":dual_prefetcher.device_wait_seconds} if dual_prefetcher is not None else {}),
            "compact_observation_dense_bytes": (tensor_cache or {}).get("compact_observation_dense_bytes"),
            "compact_observation_packed_bytes": (tensor_cache or {}).get("compact_observation_packed_bytes"),
            "compact_observation_unique_rows": (tensor_cache or {}).get("compact_observation_unique_rows"),
            "compact_observations_staged": int(bool((tensor_cache or {}).get("compact_observations_staged"))),
            "dual_graph_captures": int(getattr(_POCA_TIMING_STATE, "dual_graph_captures", 0)),
            "dual_graph_replays": int(getattr(_POCA_TIMING_STATE, "dual_graph_replays", 0)),
            "secondary_resident_rows": int(_POCA_UPDATE_CACHE_STATE.secondary_resident_rows),
            "secondary_resident_bytes": int(_POCA_UPDATE_CACHE_STATE.secondary_resident_bytes),
            "secondary_minibatches": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_minibatches", 0)),
            "secondary_rows": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_rows", 0)),
            "secondary_attempts": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_attempts", 0)),
            "secondary_busy": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_busy", 0)),
            "secondary_memory_rejections": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_memory_rejections", 0)),
            "secondary_shrunk_minibatches": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_shrunk", 0)),
            "secondary_admission_budget_bytes": (
                getattr(self.optimizer,"_bees_secondary_budget",None)
                if _POCA_UPDATE_CACHE_STATE.dual_minibatches else None),
            "secondary_inference_growth_reserve_bytes": (
                getattr(self.optimizer,"_bees_secondary_inference_reserve",None)
                if _POCA_UPDATE_CACHE_STATE.dual_minibatches else None),
            "secondary_forward_oom": int(getattr(_POCA_UPDATE_CACHE_STATE, "dual_forward_oom", 0)),
            "fixed_cache_bytes": int(device_cache["bytes"]),
            "gpu_fixed_cache_bytes": int(device_cache["bytes"]) if device_cache["storage"] == "cuda" else 0,
            "group_cache_bytes": int(device_cache["group_bytes"]),
            "gpu_group_cache_bytes": int(gpu_group_bytes),
            "peak_workspace_bytes": peak_workspace,
            "gpu_cache_reserve_bytes": int(device_cache["reserve"]),
            "device_cache_copy_seconds": float(device_cache["copy_seconds"]),
            "group_cache_copy_seconds": float(device_cache["group_copy_seconds"]),
        }

    def masked_forward(self, inputs, masks):
        dists = self._get_dists(inputs, masks)
        actions = self._sample_action(dists)
        log_probs, entropy = _masked_action_log_probs_and_entropy(
            self,
            actions,
            dists,
            masks,
        )
        return actions, log_probs, entropy

    def masked_evaluate(self, inputs, masks, actions):
        dists = self._get_dists(inputs, masks)
        return _masked_action_log_probs_and_entropy(
            self,
            actions,
            dists,
            masks,
            entropy_coefficients=_ACTION_GROUP_ENTROPY,
            report_entropy=getattr(_POLICY_DIMENSION_MASK_STATE, "report_entropy", False),
        )

    def weighted_masked_mean(tensor, masks):
        # ML-Agents 1.1.0 builds permutation dimensions with torch.arange().
        # Under CUDA graph capture those dimensions become Tensor objects, while
        # Tensor.permute() requires Python ints. Keep the exact masked-mean
        # algebra but make the dimension order static Python metadata.
        from mlagents.torch_utils import torch

        sample_weights = getattr(
            _POLICY_DIMENSION_MASK_STATE,
            "sample_weights",
            None,
        )
        if (
            sample_weights is not None
            and masks is not None
            and sample_weights.shape[0] == masks.shape[0]
        ):
            masks = masks.to(sample_weights.dtype) * sample_weights

        masks = masks.to(tensor.device)
        permuted = tensor if tensor.ndim == 0 else tensor.permute(
            *range(tensor.ndim - 1, -1, -1)
        )
        weighted = permuted * masks
        global_mass = getattr(_POLICY_DIMENSION_MASK_STATE, "global_mean_mass", None)
        if global_mass is not None:
            # Masked_mean broadcasts a row mask across every nonbatch
            # dimension. All shards share the original total row mass.
            multiplicity = 1 if tensor.ndim == 0 else tensor.numel() // masks.numel()
            denominator = global_mass * multiplicity
        elif (tensor.ndim > 0 and masks.ndim == 1
              and tensor.shape[0] == masks.numel()
              and tensor.dtype == torch.float32
              and masks.dtype in (torch.bool, torch.float32)):
            # A row mask is broadcast over the nonbatch dimensions. Its
            # total mass does not require a tensor-sized ones allocation
            # or a second elementwise multiplication.
            multiplicity = math.prod(tensor.shape[1:])
            denominator = masks.sum(dtype=torch.float32) * multiplicity
        else:
            denominator = (torch.ones_like(permuted) * masks).float().sum()
        return weighted.sum() / torch.clamp(denominator, min=1.0)

    def masked_policy_loss(
        advantages,
        log_probs,
        old_log_probs,
        loss_masks,
        epsilon,
    ):
        dimension_mask = getattr(_POLICY_DIMENSION_MASK_STATE, "mask", None)
        sample_weights = getattr(
            _POLICY_DIMENSION_MASK_STATE,
            "sample_weights",
            None,
        )
        if dimension_mask is None or tuple(dimension_mask.shape) != tuple(log_probs.shape):
            if sample_weights is None:
                return original_policy_loss(
                    advantages,
                    log_probs,
                    old_log_probs,
                    loss_masks,
                    epsilon,
                )
            from mlagents.torch_utils import torch

            advantage = advantages.unsqueeze(-1)
            r_theta = torch.exp(log_probs - old_log_probs)
            p_opt_a = r_theta * advantage
            p_opt_b = torch.clamp(
                r_theta,
                1.0 - epsilon,
                1.0 + epsilon,
            ) * advantage
            return -weighted_masked_mean(
                torch.min(p_opt_a, p_opt_b),
                loss_masks,
            )
        return _trust_region_policy_loss_with_dimension_mask(
            advantages,
            log_probs,
            old_log_probs,
            loss_masks,
            epsilon,
            dimension_mask,
            sample_weights=sample_weights,
        )

    def _set_dimension_mask(
        optimizer,
        batch,
        communication_activity=None,
    ):
        action_masks = ModelUtils.list_to_tensor(batch[BufferKey.ACTION_MASK])
        movement_activity = _bees_movement_activity(
            optimizer.policy,
            batch,
        )
        if movement_activity is not None:
            movement_activity = action_masks.new_tensor(movement_activity)
        discrete_actions = ModelUtils.list_to_tensor(
            batch[BufferKey.DISCRETE_ACTION]
        )
        if communication_activity is not None:
            communication_activity = action_masks.new_tensor(
                communication_activity
            )
        dimension_mask = _build_bees_policy_dimension_mask(
            optimizer.policy.behavior_spec.action_spec,
            action_masks,
            movement_activity=movement_activity,
            discrete_actions=discrete_actions,
            communication_activity=communication_activity,
        )
        _POLICY_DIMENSION_MASK_STATE.mask = dimension_mask
        return action_masks

    def masked_ppo_update(self, batch, num_sequences):
        _set_dimension_mask(self, batch)
        _POLICY_DIMENSION_MASK_STATE.sample_weights = None
        try:
            return original_ppo_update(self, batch, num_sequences)
        finally:
            _POLICY_DIMENSION_MASK_STATE.mask = None
            _POLICY_DIMENSION_MASK_STATE.sample_weights = None

    def compact_poca_trajectory_values(
        self,
        batch,
        next_obs,
        next_groupmate_obs,
        done,
        agent_id="",
    ):
        from mlagents.torch_utils import torch
        from bees_mlagents_structured_policy import (
            reset_training_slot_limits,
            set_training_slot_limits,
        )

        factorized_poca = bool(
            getattr(self, "_bees_factorized_poca", False)
        )
        slot_limits = _structured_training_slot_limits(
            self.policy,
            batch,
            extra_observations=(
                next_obs
                if factorized_poca
                else (next_obs, next_groupmate_obs)
            ),
            include_group_observations=not factorized_poca,
        )
        slot_token = set_training_slot_limits(slot_limits)
        try:
            # Generic POCA retains the vendor path. The factorized critic must
            # not re-enter ML-Agents' full [batch,max_group,7743] padding path
            # merely because one trajectory is processed at a bookkeeping
            # boundary.
            if not factorized_poca:
                with torch.no_grad():
                    return original_poca_trajectory_values(
                        self,
                        batch,
                        next_obs,
                        next_groupmate_obs,
                        done,
                        agent_id,
                    )

            import numpy as np
            from mlagents.trainers.torch_entities.agent_action import (
                AgentAction,
            )
            from mlagents.trainers.torch_entities.utils import (
                ModelUtils,
            )
            from mlagents.trainers.trajectory import ObsUtil
            from bees_mlagents_factorized_poca import (
                compact_group_observation_numpy,
                reset_factorized_group_valid_rows,
                set_factorized_group_valid_rows,
            )

            n_obs = len(
                self.policy.behavior_spec.observation_specs
            )
            current_obs = [
                ModelUtils.list_to_tensor(obs)
                for obs in ObsUtil.from_buffer(batch, n_obs)
            ]
            current_counts = _poca_groupmate_counts(
                self.policy,
                batch,
                batch.num_experiences,
            )
            groupmate_obs = _poca_group_obs_tensors_from_buffer(
                self.policy,
                batch,
                current_counts,
                current_obs[0].device,
                factorized=True,
            )
            groupmate_actions = AgentAction.group_from_buffer(batch)
            current_valid_rows = (
                _poca_groupmate_valid_row_indices(
                    current_counts
                )
            )
            current_group_token = (
                set_factorized_group_valid_rows(
                    current_valid_rows
                )
            )
            try:
                with torch.no_grad():
                    value_estimates, _ = self.critic.critic_pass(
                        [current_obs] + groupmate_obs,
                        memories=None,
                        sequence_length=batch.num_experiences,
                    )
                    if _poca_shared_duel_value(self.critic, groupmate_obs, groupmate_actions):
                        baseline_estimates = value_estimates
                    else:
                        baseline_estimates, _ = self.critic.baseline(
                            current_obs,
                            (
                                groupmate_obs,
                                groupmate_actions,
                            ),
                            memories=None,
                            sequence_length=batch.num_experiences,
                        )
            finally:
                reset_factorized_group_valid_rows(
                    current_group_token
                )

            next_obs_tensors = [
                ModelUtils.list_to_tensor(obs).unsqueeze(0)
                for obs in next_obs
            ]
            next_group_tensors = []
            for groupmate in next_groupmate_obs:
                if len(groupmate) != 1:
                    raise RuntimeError(
                        "Bees factorized POCA requires one vector "
                        "observation per next groupmate."
                    )
                compact = compact_group_observation_numpy(
                    np.asarray(
                        groupmate[0],
                        dtype=np.float32,
                    )
                )
                next_group_tensors.append(
                    [
                        torch.as_tensor(
                            compact,
                            dtype=torch.float32,
                            device=next_obs_tensors[0].device,
                        ).unsqueeze(0)
                    ]
                )

            next_valid_rows = [
                np.asarray([0], dtype=np.int64)
                for _ in next_group_tensors
            ]
            next_group_token = (
                set_factorized_group_valid_rows(
                    next_valid_rows
                )
            )
            try:
                with torch.no_grad():
                    next_value_estimates, _ = (
                        self.critic.critic_pass(
                            [next_obs_tensors]
                            + next_group_tensors,
                            memories=None,
                            sequence_length=1,
                        )
                    )
            finally:
                reset_factorized_group_valid_rows(
                    next_group_token
                )

            self.value_memory_dict[agent_id] = None
            self.baseline_memory_dict[agent_id] = None

            value_numpy = {
                name: ModelUtils.to_numpy(value)
                for name, value in value_estimates.items()
            }
            baseline_numpy = {
                name: ModelUtils.to_numpy(value)
                for name, value in baseline_estimates.items()
            }
            next_numpy = {
                name: ModelUtils.to_numpy(value)
                for name, value in next_value_estimates.items()
            }
            if done:
                for name, estimate in next_numpy.items():
                    if not self.reward_signals[
                        name
                    ].ignore_done:
                        estimate[-1] = 0.0

            return (
                value_numpy,
                baseline_numpy,
                next_numpy,
                None,
                None,
            )
        finally:
            reset_training_slot_limits(slot_token)

    def profiled_poca_update(self, batch, num_sequences):
        """Pinned ML-Agents 1.1.0 POCA update with non-overlapping phase timing."""

        from mlagents.trainers.buffer import RewardSignalUtil
        from mlagents.trainers.torch_entities.action_log_probs import ActionLogProbs
        from mlagents.trainers.torch_entities.agent_action import AgentAction
        from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
        from mlagents.torch_utils import torch

        cached = getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None)
        actor_update = bool(
            getattr(_POCA_UPDATE_CACHE_STATE, "actor_update", True)
        )

        gradient_noise_probe = getattr(_POCA_UPDATE_CACHE_STATE, "gradient_noise_probe", None)

        started = time.perf_counter()
        decay_lr = self.decay_learning_rate.get_value(self.policy.get_current_step())
        decay_eps = self.decay_epsilon.get_value(self.policy.get_current_step())
        decay_bet = self.decay_beta.get_value(self.policy.get_current_step())
        _poca_record_timing("decay", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            returns = {}
            old_values = {}
            old_baseline_values = {}
            for name in self.reward_signals:
                old_values[name] = ModelUtils.list_to_tensor(
                    batch[RewardSignalUtil.value_estimates_key(name)]
                )
                returns[name] = ModelUtils.list_to_tensor(
                    batch[RewardSignalUtil.returns_key(name)]
                )
                old_baseline_values[name] = ModelUtils.list_to_tensor(
                    batch[RewardSignalUtil.baseline_estimates_key(name)]
                )
        else:
            returns = cached["returns"]
            old_values = cached["old_values"]
            old_baseline_values = cached["old_baselines"]
        _poca_record_timing("reward_tensors", time.perf_counter() - started)

        started = time.perf_counter()
        n_obs = len(self.policy.behavior_spec.observation_specs)
        if cached is None:
            current_obs = ObsUtil.from_buffer(batch, n_obs)
            current_obs = [ModelUtils.list_to_tensor(obs) for obs in current_obs]
        else:
            current_obs = cached["current_obs"]
        _poca_record_timing("current_obs", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            groupmate_obs = GroupObsUtil.from_buffer(batch, n_obs)
        else:
            groupmate_obs = cached["groupmate_obs"]
        _poca_record_timing("group_obs_padding", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            groupmate_obs = [
                [ModelUtils.list_to_tensor(obs) for obs in _groupmate_obs]
                for _groupmate_obs in groupmate_obs
            ]
        _poca_record_timing("group_obs_tensors", time.perf_counter() - started)

        started = time.perf_counter()
        act_masks = (
            ModelUtils.list_to_tensor(batch[BufferKey.ACTION_MASK])
            if cached is None
            else cached["action_masks"]
        )
        _poca_record_timing("action_masks", time.perf_counter() - started)

        started = time.perf_counter()
        actions = (
            AgentAction.from_buffer(batch)
            if cached is None
            else cached["actions"]
        )
        _poca_record_timing("current_actions", time.perf_counter() - started)

        started = time.perf_counter()
        groupmate_actions = (
            AgentAction.group_from_buffer(batch)
            if cached is None
            else cached["groupmate_actions"]
        )
        _poca_record_timing("group_actions", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            memories = [
                ModelUtils.list_to_tensor(batch[BufferKey.MEMORY][i])
                for i in range(
                    0,
                    len(batch[BufferKey.MEMORY]),
                    self.policy.sequence_length,
                )
            ]
            if len(memories) > 0:
                memories = torch.stack(memories).unsqueeze(0)
            value_memories = [
                ModelUtils.list_to_tensor(batch[BufferKey.CRITIC_MEMORY][i])
                for i in range(
                    0,
                    len(batch[BufferKey.CRITIC_MEMORY]),
                    self.policy.sequence_length,
                )
            ]
            baseline_memories = [
                ModelUtils.list_to_tensor(batch[BufferKey.BASELINE_MEMORY][i])
                for i in range(
                    0,
                    len(batch[BufferKey.BASELINE_MEMORY]),
                    self.policy.sequence_length,
                )
            ]
            if len(value_memories) > 0:
                value_memories = torch.stack(value_memories).unsqueeze(0)
                baseline_memories = torch.stack(baseline_memories).unsqueeze(0)
        else:
            memories = []
            value_memories = []
            baseline_memories = []
        _poca_record_timing("memories", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            old_log_probs = ActionLogProbs.from_buffer(batch).flatten()
            loss_masks = ModelUtils.list_to_tensor(
                batch[BufferKey.MASKS],
                dtype=torch.bool,
            )
            advantages = ModelUtils.list_to_tensor(
                batch[BufferKey.ADVANTAGES]
            )
        else:
            old_log_probs = cached["old_log_probs"]
            loss_masks = cached["loss_masks"]
            advantages = cached["advantages"]
        _poca_record_timing(
            "old_probs_masks",
            time.perf_counter() - started,
        )

        started = time.perf_counter()
        if gradient_noise_probe is None:
            ModelUtils.update_learning_rate(self.optimizer, decay_lr)
        _poca_record_timing(
            "learning_rate",
            time.perf_counter() - started,
        )

        if (
            actor_update
            and gradient_noise_probe is None
            and not getattr(_POCA_UPDATE_CACHE_STATE, "admitted_dual_share", 0)
            and not getattr(self, "_bees_factorized_poca", False)
            and cached is not None
            and not memories
            and not value_memories
            and not baseline_memories
        ):
            graph_update = _poca_full_cuda_graph_update(
                self,
                cached=cached,
                current_obs=current_obs,
                groupmate_obs=groupmate_obs,
                actions=actions,
                groupmate_actions=groupmate_actions,
                act_masks=act_masks,
                returns=returns,
                old_values=old_values,
                old_baseline_values=old_baseline_values,
                old_log_probs=old_log_probs,
                loss_masks=loss_masks,
                advantages=advantages,
                decay_lr=decay_lr,
                decay_eps=decay_eps,
                decay_bet=decay_bet,
            )
            if graph_update is not None:
                exchange = getattr(self, "_bees_secondary_exchange", None)
                if exchange is not None:
                    exchange.mark_updated(self.optimizer.param_groups)
                _POCA_TIMING_STATE.parallel_streams = ()
                return graph_update

        share = getattr(_POCA_UPDATE_CACHE_STATE, "admitted_dual_share", 0)
        parallel_forward = None
        local_losses = None
        if share and actor_update:
            _poca_release_full_cuda_graph(self.optimizer)
            dimension_mask = getattr(_POLICY_DIMENSION_MASK_STATE, "mask", None)
            sample_weights = getattr(_POLICY_DIMENSION_MASK_STATE, "sample_weights", None)
            shard_loss = shard_targets = None
            if (
                gradient_noise_probe is None
                and dimension_mask is not None
                and sample_weights is not None
                and loss_masks.ndim == sample_weights.ndim == 1
                and dimension_mask.shape == old_log_probs.shape
                and dimension_mask.shape[0] == loss_masks.numel() == sample_weights.numel()
            ):
                with torch.no_grad():
                    loss_mass = cached.get("dual_loss_mass")
                    if loss_mass is not None:
                        mean_mass,policy_mass = loss_mass.unbind()
                    else:
                        # Non-native buffers retain the exact ordinary
                        # reduction over the complete logical minibatch.
                        row_weights = loss_masks.to(sample_weights.dtype) * sample_weights
                        mean_mass = row_weights.float().sum()
                        policy_mass = (row_weights.unsqueeze(-1) * dimension_mask).sum()
                self.optimizer.zero_grad(set_to_none=True)
                graph_coefficients = (_poca_graph_coefficients(old_log_probs, decay_eps, decay_bet)
                                      if _POCA_OPTIMIZATIONS.cuda_graphs else None)

                def shard_targets(start,end,device,local=None):
                    from bees_poca_device_exchange import transfer_readonly_tensors
                    if local is None:
                        groups = (returns,old_values,old_baseline_values)
                        values = [sample_weights[start:end],mean_mass,policy_mass,
                                  loss_masks[start:end],advantages[start:end],old_log_probs[start:end]]
                        values.extend(value[start:end] for group in groups for value in group.values())
                    else:
                        groups = (local["returns"],local["old_values"],local["old_baselines"])
                        weights = local["sample_weights"]
                        values = [sample_weights[start:end] if weights is None else weights,
                                  mean_mass,policy_mass,local["loss_masks"],local["advantages"],
                                  local["old_log_probs"]]
                        values.extend(value for group in groups for value in group.values())
                    if graph_coefficients is not None:
                        # The schedule is identical on both devices.
                        # Construct the cached coefficients locally when
                        # the secondary already owns the loss columns.
                        values.append(graph_coefficients if local is None else
                                      _poca_graph_coefficients(local["old_log_probs"],decay_eps,decay_bet))
                    moved = iter(transfer_readonly_tensors(values,device))
                    result = dict(zip(("sample_weights","mean_mass","policy_mass",
                                       "masks","advantages","old_log_probs"),
                                      (next(moved) for _ in range(6))))
                    for name,group in zip(("returns","old_values","old_baselines"),groups):
                        result[name] = {key:next(moved) for key in group}
                    result["epsilon"] = decay_eps if graph_coefficients is None else next(moved)
                    result["beta"] = decay_bet if graph_coefficients is None else None
                    return result

                def shard_loss(output, targets, backward=None):
                    probs, entropy, values, baselines = output
                    previous_weights = getattr(_POLICY_DIMENSION_MASK_STATE, "sample_weights", None)
                    previous_mean = getattr(_POLICY_DIMENSION_MASK_STATE, "global_mean_mass", None)
                    previous_policy = getattr(_POLICY_DIMENSION_MASK_STATE, "global_policy_mass", None)
                    _POLICY_DIMENSION_MASK_STATE.sample_weights = targets["sample_weights"]
                    _POLICY_DIMENSION_MASK_STATE.global_mean_mass = targets["mean_mass"]
                    _POLICY_DIMENSION_MASK_STATE.global_policy_mass = targets["policy_mass"]
                    try:
                        masks, epsilon = targets["masks"], targets["epsilon"]
                        policy = _trust_region_policy_loss_with_dimension_mask(
                            targets["advantages"], probs.flatten(), targets["old_log_probs"],
                            masks, epsilon, _POLICY_DIMENSION_MASK_STATE.mask,
                            targets["sample_weights"],
                        )
                        value, baseline = _poca_value_losses(
                            values, baselines, targets["old_values"], targets["old_baselines"],
                            targets["returns"], epsilon, masks,
                        )
                        entropy_mean, entropy_stats = _poca_entropy_statistics(
                            entropy, masks, include_objective=True)
                        objective = policy + 0.5 * (value + 0.5 * baseline) - (
                            (epsilon[3] if torch.is_tensor(epsilon) else
                             _entropy_loss_scale(targets["beta"])) * entropy_mean
                        )
                        if backward is None:
                            objective.backward()
                        else:
                            backward(objective)
                        return (policy.detach(), value.detach(), baseline.detach(),
                                *entropy_stats)
                    finally:
                        _POLICY_DIMENSION_MASK_STATE.sample_weights = previous_weights
                        _POLICY_DIMENSION_MASK_STATE.global_mean_mass = previous_mean
                        _POLICY_DIMENSION_MASK_STATE.global_policy_mass = previous_policy

            if cached.get("fixed_rows") is not None and shard_loss is None:
                _POCA_UPDATE_CACHE_STATE.admitted_dual_share = 0
                lease = getattr(_POCA_UPDATE_CACHE_STATE,"dual_lease",None)
                if lease is not None:
                    lease.finish()
                _POCA_UPDATE_CACHE_STATE.minibatch = None
                return _masked_poca_update_impl(self,batch,num_sequences)
            try:
                parallel_forward = _poca_dual_device_forward(
                    self, current_obs, actions, act_masks, groupmate_obs,
                    groupmate_actions, cached, share,
                    forward_source=(
                        (_POCA_UPDATE_CACHE_STATE.cache, _POCA_UPDATE_CACHE_STATE.indices)
                        if cached.get("observations_deferred") else None
                    ),
                    secondary_rows=_POCA_UPDATE_CACHE_STATE.admitted_dual_rows,
                    shard_loss=shard_loss, shard_targets=shard_targets,
                )
                if shard_loss is not None:
                    local_losses = parallel_forward
            except torch.cuda.OutOfMemoryError:
                # Local backward may have completed on one shard, but Adam
                # has not run. Discard partial gradients before eager fallback.
                self.optimizer.zero_grad(set_to_none=True)
                _poca_release_dual_graphs(self)
                exchange = getattr(self, "_bees_secondary_exchange", None)
                if exchange is not None:
                    exchange.clear()
                # The authoritative running max was advanced by exactly the
                # full batch's mask, so the ordinary forward remains valid.
                _POCA_UPDATE_CACHE_STATE.dual_forward_oom += 1
                self._bees_dual_timing = None
                _POCA_UPDATE_CACHE_STATE.secondary_gradients = None
                _POCA_UPDATE_CACHE_STATE.admitted_dual_share = 0
                share = 0
            if parallel_forward is None:
                # Failed forward has not stepped Adam. Release residency
                # on both devices before attempting the full-size fallback.
                cache = _POCA_UPDATE_CACHE_STATE.cache
                if cache is not None:
                    _poca_drop_secondary_residency(cache)
                _POCA_UPDATE_CACHE_STATE.dual_prefetched_plans = None
                lookahead = getattr(_POCA_UPDATE_CACHE_STATE, "dual_plan_prefetcher", None)
                if lookahead is not None:
                    lookahead.discard()
                torch.cuda.synchronize(1)
                torch.cuda.synchronize(0)
                torch.cuda.empty_cache()
                lease = getattr(_POCA_UPDATE_CACHE_STATE, "dual_lease", None)
                if lease is not None:
                    lease.finish()
                if cached.get("fixed_rows") is not None:
                    _POCA_UPDATE_CACHE_STATE.admitted_dual_share = 0
                    _POCA_UPDATE_CACHE_STATE.minibatch = None
                    return _masked_poca_update_impl(self,batch,num_sequences)
                if cached.get("observations_deferred"):
                    current_obs, groupmate_obs = _poca_select_forward_observations(
                        _POCA_UPDATE_CACHE_STATE.cache, _POCA_UPDATE_CACHE_STATE.indices,
                        act_masks.device)
                    cached["current_obs"] = current_obs
                    cached["groupmate_obs"] = groupmate_obs
                    cached["observations_deferred"] = False
                    _POCA_GROUP_BATCH_STATE.valid_rows = _poca_groupmate_valid_row_indices(
                        cached["groupmate_counts"])
                if cached.get("group_actions_deferred"):
                    groupmate_actions,_ = _poca_shared_group_actions(
                        _POCA_UPDATE_CACHE_STATE.cache,_POCA_UPDATE_CACHE_STATE.indices,
                        len(groupmate_obs),act_masks.device)
                    cached["groupmate_actions"] = groupmate_actions
                    cached["group_actions_deferred"] = False
        elif actor_update and gradient_noise_probe is None:
            parallel_forward = _poca_parallel_forward(
                self,
                current_obs,
                actions,
                act_masks,
                groupmate_obs,
                groupmate_actions,
                memories,
                value_memories,
                baseline_memories,
                cached,
            )
        if local_losses is not None:
            policy_loss, value_loss, baseline_loss, *entropy_stats = local_losses
        elif parallel_forward is None:
            log_probs = None
            entropy = None
            if actor_update:
                started = time.perf_counter()
                cuda_timing = _poca_cuda_timing_begin("actor_get_stats")
                nvtx = _poca_nsight_begin("Bees:actor_forward")
                try:
                    run_out = _poca_actor_stats(self.policy.actor,
                        current_obs,
                        actions,
                        masks=act_masks,
                        memories=memories,
                        sequence_length=self.policy.sequence_length,
                    )
                finally:
                    _poca_nsight_end(nvtx)
                _poca_cuda_timing_end(cuda_timing)
                log_probs = run_out["log_probs"]
                entropy = run_out["entropy"]
                _poca_record_timing(
                    "actor_get_stats",
                    time.perf_counter() - started,
                )

            started = time.perf_counter()
            cuda_timing = _poca_cuda_timing_begin("critic_pass")
            all_obs = [current_obs] + groupmate_obs
            nvtx = _poca_nsight_begin("Bees:critic_forward")
            try:
                values, _ = self.critic.critic_pass(
                    all_obs,
                    memories=value_memories,
                    sequence_length=self.policy.sequence_length,
                )
            finally:
                _poca_nsight_end(nvtx)
            _poca_cuda_timing_end(cuda_timing)
            _poca_record_timing("critic_pass", time.perf_counter() - started)

            started = time.perf_counter()
            cuda_timing = _poca_cuda_timing_begin("baseline")
            nvtx = _poca_nsight_begin("Bees:critic_baseline")
            try:
                if _poca_shared_duel_value(self.critic, groupmate_obs, groupmate_actions, value_memories, baseline_memories):
                    baselines = values
                else:
                    baselines, _ = self.critic.baseline(
                        current_obs,
                        (groupmate_obs, groupmate_actions),
                        memories=baseline_memories,
                        sequence_length=self.policy.sequence_length,
                    )
            finally:
                _poca_nsight_end(nvtx)
            _poca_cuda_timing_end(cuda_timing)
            _poca_record_timing("baseline", time.perf_counter() - started)
        else:
            log_probs, entropy, values, baselines = parallel_forward

        if local_losses is None:
            if log_probs is not None:
                log_probs = log_probs.flatten()

            started = time.perf_counter()
            value_loss, baseline_loss = _poca_value_losses(
                values, baselines, old_values, old_baseline_values,
                returns, decay_eps, loss_masks,
            )
            if actor_update:
                policy_loss = ModelUtils.trust_region_policy_loss(
                    advantages,
                    log_probs,
                    old_log_probs,
                    loss_masks,
                    decay_eps,
                )
                entropy_mean, entropy_stats = _poca_entropy_statistics(
                    entropy, loss_masks, include_objective=True)
                loss = (
                    policy_loss
                    + 0.5 * (value_loss + 0.5 * baseline_loss)
                    - _entropy_loss_scale(decay_bet) * entropy_mean
                )
            else:
                policy_loss = value_loss.detach().new_zeros(())
                loss = 0.5 * (value_loss + 0.5 * baseline_loss)
            _poca_record_timing("losses", time.perf_counter() - started)

        if gradient_noise_probe is not None:
            # autograd.grad leaves .grad and optimizer state untouched.
            if getattr(_POCA_UPDATE_CACHE_STATE, 'policy_lag_probe', False):
                sample = getattr(_POCA_UPDATE_CACHE_STATE, 'aim_probe', {})
                _POCA_UPDATE_CACHE_STATE.aim_probe = {}
                with torch.no_grad():
                    delta = log_probs.detach() - old_log_probs
                    mask = getattr(_POLICY_DIMENSION_MASK_STATE, 'mask', None)
                    valid = loss_masks.bool().unsqueeze(-1).expand_as(delta) & torch.isfinite(delta)
                    if mask is not None:
                        valid = valid & mask.bool()
                    chosen = delta[valid]
                    if chosen.numel():
                        low, high = math.log1p(-decay_eps), math.log1p(decay_eps)
                        advantage = advantages.unsqueeze(-1).expand_as(delta)[valid]
                        outside = (chosen < low) | (chosen > high)
                        effective = ((chosen < low) & (advantage < 0)) | ((chosen > high) & (advantage > 0))
                        sample['probe_components'] = int(chosen.numel())
                        kl = float((-chosen).mean().cpu())
                        if math.isfinite(kl):
                            sample['sampled_kl'] = kl
                        sample['clip_fraction'] = float(outside.float().mean().cpu())
                        sample['effective_clip_fraction'] = float(effective.float().mean().cpu())
                return torch.autograd.grad(policy_loss, gradient_noise_probe, allow_unused=True), sample
            # The noise probe owns disjoint actor/critic parameters and has
            # disabled graph replay and dual-device execution. Differentiate
            # the exact signed, weighted entropy term separately, using the
            # same forward pass and normalized advantages as the reward loss.
            actor_params = tuple(p for p in self.policy.actor.parameters() if p.requires_grad)
            reward_grads = torch.autograd.grad(
                policy_loss, actor_params, retain_graph=True, allow_unused=True)
            entropy_grads = torch.autograd.grad(
                -_entropy_loss_scale(decay_bet) * entropy_mean, actor_params,
                retain_graph=True, allow_unused=True)
            combined_grads = torch.autograd.grad(loss, gradient_noise_probe, allow_unused=True)
            return combined_grads, reward_grads, entropy_grads

        graph_eligible = bool(
            actor_update
            and not getattr(self, "_bees_factorized_poca", False)
            and _poca_cuda_graph_minibatch_eligible(cached)
        )
        # Recompute participation for every eager minibatch. Reusing live
        # grad buffers here would turn formerly inactive parameters into
        # zero-gradient Adam updates when the computation graph changes.
        started = time.perf_counter()
        if local_losses is None:
            self.optimizer.zero_grad(set_to_none=True)
        _poca_record_timing("zero_grad", time.perf_counter() - started)

        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("backward")
        nvtx = _poca_nsight_begin("Bees:backward")
        try:
            if local_losses is None:
                loss.backward()
            if share:
                # Reduce only gradients that participated in the secondary
                # graph. An unused faction head must retain grad=None.
                ownership = _POCA_UPDATE_CACHE_STATE.secondary_gradients
                if ownership is None or not ownership[0]:
                    raise RuntimeError("Secondary PPO shard lost its gradient ownership.")
                pairs, packed = ownership
                self._bees_secondary_exchange.reduce(pairs, packed_groups=packed)
        finally:
            _POCA_UPDATE_CACHE_STATE.secondary_gradients = None
            _poca_nsight_end(nvtx)
        _poca_cuda_timing_end(cuda_timing)
        parallel_streams = getattr(_POCA_TIMING_STATE, "parallel_streams", ())
        if parallel_streams:
            join_started = time.perf_counter()
            current_stream = torch.cuda.current_stream()
            for stream in parallel_streams:
                current_stream.wait_stream(stream)
            _poca_record_timing(
                "backward_stream_join",
                time.perf_counter() - join_started,
            )
        _poca_record_timing("backward", time.perf_counter() - started)

        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("optimizer_step")
        nvtx = _poca_nsight_begin("Bees:optimizer_step")
        try:
            _poca_optimizer_step(
                self.optimizer,
                graph_eligible=graph_eligible,
            )
            exchange = getattr(self,"_bees_secondary_exchange",None)
            if exchange is not None:
                exchange.mark_updated(self.optimizer.param_groups)
        finally:
            _poca_nsight_end(nvtx)
        _poca_cuda_timing_end(cuda_timing)
        _poca_record_timing("optimizer_step", time.perf_counter() - started)
        _POCA_TIMING_STATE.parallel_streams = ()

        started = time.perf_counter()
        if (_POCA_OPTIMIZATIONS.effective_sync_cleanup or
                getattr(_POCA_UPDATE_CACHE_STATE, "defer_stats", False)):
            # Do not synchronize CUDA merely to report minibatch statistics. Detached
            # scalars are reduced after the update's one deliberate CUDA synchronization.
            policy_stat = torch.abs(policy_loss).detach()
            value_stat = value_loss.detach()
            baseline_stat = baseline_loss.detach()
        else:
            policy_stat = torch.abs(policy_loss).item()
            value_stat = value_loss.item()
            baseline_stat = baseline_loss.item()
        update_stats = {
            "Losses/Value Loss": value_stat,
            "Losses/Baseline Loss": baseline_stat,
            "Policy/Learning Rate": decay_lr,
            "Policy/Epsilon": decay_eps,
            **_entropy_coefficient_stats(decay_bet),
        }
        if actor_update:
            update_stats["Losses/Policy Loss"] = policy_stat
            update_stats.update(_poca_entropy_stat_dict(entropy_stats, scalar=not torch.is_tensor(policy_stat)))
        _poca_record_timing("stats", time.perf_counter() - started)
        return update_stats

    def masked_poca_update(self, batch, num_sequences):
        """Acquire the optional GPU before gathering wide forward inputs."""
        from bees_hub_live_metrics import secondary_learner_slot
        from bees_poca_device_exchange import secondary_row_count
        from mlagents.torch_utils import default_device, torch

        share = getattr(_POCA_UPDATE_CACHE_STATE, "dual_share", 0)
        cache = getattr(_POCA_UPDATE_CACHE_STATE, "cache", None)
        indices = getattr(_POCA_UPDATE_CACHE_STATE, "indices", None)
        eligible = (
            share and cache is not None and indices is not None and len(indices)>=2
            # An actual dual-forward OOM invalidates admission for this
            # frozen update. Re-evaluate on the next update, not every batch.
            and not getattr(_POCA_UPDATE_CACHE_STATE, "dual_forward_oom", 0)
            and getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None) is None
            and self.policy.sequence_length == 1
            and getattr(_POCA_UPDATE_CACHE_STATE, "actor_update", True)
            and not getattr(self, "_bees_factorized_poca", False)
            and _poca_dual_options_compatible()
            and default_device().type == "cuda"
            and torch.cuda.is_available() and torch.cuda.device_count() == 2
            and torch.cuda.current_device() == 0
            and isinstance(self.policy.actor, torch.nn.Module)
            and isinstance(self.critic, torch.nn.Module)
            and hasattr(getattr(self.critic, "network_body", None), "_current_max_agents")
        )
        lease = getattr(_POCA_UPDATE_CACHE_STATE, "dual_lease", None)
        if eligible:
            _POCA_UPDATE_CACHE_STATE.dual_attempts += 1
            with secondary_learner_slot(lease) as admitted:
                if not admitted:
                    _POCA_UPDATE_CACHE_STATE.dual_busy += 1
                else:
                    # GPU arbitration comes first. When inference owns GPU 1,
                    # skip the entire shard-layout and graph-planning pass.
                    estimated = cache.get("row_work")
                    balanced = _poca_balanced_share(self, share)
                    graph_states = getattr(self, "_bees_dual_graphs", {})
                    alignment = (POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS
                                 if _POCA_OPTIMIZATIONS.cuda_graphs
                                 and any(not graph_states.get(i, {}).get("disabled")
                                         for i in (0, 1)) else 1)
                    rows = secondary_row_count(
                        cache["groupmate_counts"][indices], balanced,
                        work=None if estimated is None else estimated[indices],
                        alignment=alignment)
                    requested_rows = rows
                    original_indices = indices
                    indices, rows = _poca_resident_minibatch_order(cache, indices, rows, alignment=alignment)
                    # Adapt the actual shard to this minibatch's workload and
                    # physical headroom. The configured share is a compute target,
                    # not a reservation of an arbitrary number of agent rows.
                    # If residency itself prevents the requested shard from
                    # fitting, drop it and retry once before shrinking or
                    # reverting to one GPU. Prefer useful compute to caching.
                    plan_prefetcher = getattr(_POCA_UPDATE_CACHE_STATE,"dual_plan_prefetcher",None)
                    secondary_device = torch.device("cuda",1)
                    input_bytes = None
                    while rows:
                        if input_bytes is None:
                            counts = cache["groupmate_counts"][indices[-rows:]]
                            shape = _poca_workspace_shape(cache,rows)
                            shape["max_groupmates"] = int(counts.max()) if counts.size else 0
                            input_bytes = _poca_forward_input_bytes(
                                cache,indices[-rows:],secondary_device,
                                plan=None if plan_prefetcher is None else plan_prefetcher.ready_plan(1))
                        if _poca_secondary_memory_admitted(self,shape,input_bytes):
                            break
                        if _poca_release_dual_graphs(self, torch.device("cuda", 1)):
                            with torch.cuda.device(1):
                                torch.cuda.empty_cache()
                            continue
                        if _poca_drop_secondary_residency(cache):
                            indices, rows = original_indices, requested_rows
                            input_bytes = None
                            continue
                        rows //= 2
                        input_bytes = None
                    if rows:
                        # Re-establish reliable compute after an actual OOM
                        # before spending memory on optional update residency.
                        if not getattr(self, "_bees_dual_oom_streak", 0):
                            _poca_try_resident_observation_shards(self, cache, share, input_bytes)
                        # The newly admitted cache may serve subsequent steps;
                        # this step already has an independently validated split.
                        _POCA_UPDATE_CACHE_STATE.indices = indices
                        if rows < requested_rows:
                            _POCA_UPDATE_CACHE_STATE.dual_shrunk += 1
                        _POCA_UPDATE_CACHE_STATE.admitted_dual_share = share
                        _POCA_UPDATE_CACHE_STATE.admitted_dual_rows = rows
                        _POCA_UPDATE_CACHE_STATE.secondary_gradients = None
                        try:
                            if plan_prefetcher is not None:
                                _POCA_UPDATE_CACHE_STATE.dual_prefetched_plans = plan_prefetcher.consume(cache, indices, rows)
                                following = _POCA_UPDATE_CACHE_STATE.dual_next_indices
                                if following is not None:
                                    predicted = secondary_row_count(
                                        cache["groupmate_counts"][following], balanced,
                                        work=None if estimated is None else estimated[following],
                                        alignment=alignment)
                                    plan_prefetcher.submit(cache, following, predicted, alignment=alignment)
                            result = _masked_poca_update_impl(self,batch,num_sequences)
                            if _POCA_UPDATE_CACHE_STATE.admitted_dual_share:
                                _POCA_UPDATE_CACHE_STATE.dual_minibatches += 1
                                _POCA_UPDATE_CACHE_STATE.dual_rows += rows
                            return result
                        finally:
                            _POCA_UPDATE_CACHE_STATE.secondary_gradients = None
                            _POCA_UPDATE_CACHE_STATE.admitted_dual_share = 0
                            _POCA_UPDATE_CACHE_STATE.admitted_dual_rows = 0
                            _POCA_UPDATE_CACHE_STATE.dual_prefetched_plans = None
                    else:
                        # A resident pool must never prevent training from
                        # obtaining its measured workspace on the second GPU.
                        # Drop it for the rest of this frozen update.
                        _poca_drop_secondary_residency(cache)
                        _POCA_UPDATE_CACHE_STATE.indices = original_indices
                        _POCA_UPDATE_CACHE_STATE.dual_memory_rejections += 1
        # A primary-only minibatch releases GPU 1. Preserve the pending
        # handoff only when this was an eligible but refused GPU 1 attempt.
        if lease is not None:
            if eligible:
                lease.close()
            else:
                lease.finish()
        plan_prefetcher = getattr(_POCA_UPDATE_CACHE_STATE, "dual_plan_prefetcher", None)
        if plan_prefetcher is not None and cache is not None and indices is not None:
            _POCA_UPDATE_CACHE_STATE.indices = indices
            plans = plan_prefetcher.consume(cache, indices, 0)
            _POCA_UPDATE_CACHE_STATE.primary_prefetched_plan = None if plans is None else plans[0]
            following = getattr(_POCA_UPDATE_CACHE_STATE, "dual_next_indices", None)
            if following is not None:
                plan_prefetcher.submit(cache, following, 0)
            try:
                return _masked_poca_update_impl(self, batch, num_sequences)
            finally:
                _POCA_UPDATE_CACHE_STATE.primary_prefetched_plan = None
        if plan_prefetcher is not None:
            plan_prefetcher.discard()
        return _masked_poca_update_impl(self, batch, num_sequences)

    def _masked_poca_update_impl(self, batch, num_sequences):
        prepare_started = time.perf_counter()
        tensor_cache = getattr(_POCA_UPDATE_CACHE_STATE, "cache", None)
        indices = getattr(_POCA_UPDATE_CACHE_STATE, "indices", None)
        cached = getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None)

        if cached is None and tensor_cache is not None and indices is not None:
            transfer_started = time.perf_counter()
            dual = bool(getattr(_POCA_UPDATE_CACHE_STATE, "admitted_dual_share", 0))
            fixed_rows = None
            if (dual and tensor_cache.get("_bees_loss_mass_cpu") is not None
                    and getattr(_POCA_UPDATE_CACHE_STATE,"gradient_noise_probe",None) is None
                    and getattr(_POCA_UPDATE_CACHE_STATE,"actor_update",True)
                    and tensor_cache.get("dimension_mask") is not None
                    and tensor_cache.get("sample_weights") is not None
                    and tensor_cache["dimension_mask"].shape==tensor_cache["old_log_probs"].shape
                    and tensor_cache["loss_masks"].ndim==tensor_cache["sample_weights"].ndim==1
                    and not tensor_cache["group_continuous"] and not tensor_cache["group_discrete"]):
                fixed_rows = len(indices)-_POCA_UPDATE_CACHE_STATE.admitted_dual_rows
            cached = _select_poca_update_tensor_cache(
                tensor_cache, indices,
                device_override=next(self.policy.actor.parameters()).device,
                non_blocking=fixed_rows is not None,
                defer_observations=dual,defer_group_actions=dual,
                forward_plan=getattr(_POCA_UPDATE_CACHE_STATE, "primary_prefetched_plan", None),
                fixed_rows=fixed_rows,
            )
            _POCA_UPDATE_CACHE_STATE.minibatch = cached
            _poca_record_timing(
                "cache_transfer",
                time.perf_counter() - transfer_started,
            )

        if cached is not None:
            groupmate_counts = cached["groupmate_counts"]
            action_masks = cached["action_masks"]
            dimension_mask = cached.get("dimension_mask")
            if dimension_mask is None:
                communication_activity = _poca_communication_activity(groupmate_counts)
                dimension_mask = _build_bees_policy_dimension_mask(
                    self.policy.behavior_spec.action_spec, action_masks,
                    movement_activity=cached["movement_activity"],
                    discrete_actions=cached["discrete_actions"],
                    communication_activity=(None if communication_activity is None
                                            else action_masks.new_tensor(communication_activity)),
                )
            _POLICY_DIMENSION_MASK_STATE.mask = dimension_mask
            weights = cached.get("sample_weights")
            if weights is None:
                import numpy as np
                weights = action_masks.new_tensor(1.0/np.maximum(
                    np.asarray(groupmate_counts,dtype=np.float32)+1.0,1.0)
                ) * cached["loss_masks"].to(action_masks.dtype)
            _POLICY_DIMENSION_MASK_STATE.sample_weights = weights
            slot_limits = cached["slot_limits"]
        else:
            batch_size = len(batch[BufferKey.MASKS])
            groupmate_counts = _poca_groupmate_counts(
                self.policy,
                batch,
                batch_size,
            )
            communication_activity = _poca_communication_activity(
                groupmate_counts,
            )
            action_masks = _set_dimension_mask(
                self,
                batch,
                communication_activity=communication_activity,
            )
            _POLICY_DIMENSION_MASK_STATE.sample_weights = (
                _poca_inverse_group_size_weights(
                    self.policy,
                    batch,
                    action_masks,
                    groupmate_counts=groupmate_counts,
                )
            )
            slot_limits = _structured_training_slot_limits(
                self.policy,
                batch,
            )

        dedup = None if cached is None else cached.get("observation_dedup")
        valid_rows = None if dedup is None else dedup.get("valid_rows")
        _POCA_GROUP_BATCH_STATE.valid_rows = (
            valid_rows if valid_rows is not None else
            None if cached is not None and cached.get("observations_deferred") else
            _poca_groupmate_valid_row_indices(groupmate_counts))
        _POCA_GROUP_BATCH_STATE.encoded_cache = {}
        _POCA_GROUP_BATCH_STATE.dedup_plan = (
            cached.get("observation_dedup")
            if (
                cached is not None
                and _POCA_OPTIMIZATIONS.stream_shards == 1
                and not _POCA_OPTIMIZATIONS.critic_baseline_overlap
            )
            else None
        )

        from bees_mlagents_structured_policy import (
            reset_training_faction_rows,
            reset_training_packed_entity_plan,
            reset_training_slot_limits,
            set_training_faction_rows,
            set_training_packed_entity_plan,
            set_training_slot_limits,
        )
        slot_token = set_training_slot_limits(slot_limits)
        faction_token = set_training_faction_rows(
            None if cached is None else cached["faction_rows"]
        )
        focal_observations = () if cached is None else cached.get("current_obs", ())
        packed_entity_token = set_training_packed_entity_plan(
            cached.get("packed_entity_plan") if focal_observations else None,
            focal_observations[0] if focal_observations else None,
        )
        _poca_record_timing(
            "prepare",
            time.perf_counter() - prepare_started,
        )
        optimizer_started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("optimizer_total")

        try:
            return profiled_poca_update(self, batch, num_sequences)
        finally:
            _poca_cuda_timing_end(cuda_timing)
            _poca_record_timing(
                "optimizer_total",
                time.perf_counter() - optimizer_started,
            )
            reset_training_packed_entity_plan(
                packed_entity_token
            )
            reset_training_faction_rows(faction_token)
            reset_training_slot_limits(slot_token)
            _POLICY_DIMENSION_MASK_STATE.mask = None
            _POLICY_DIMENSION_MASK_STATE.sample_weights = None
            _POCA_GROUP_BATCH_STATE.valid_rows = None
            _POCA_GROUP_BATCH_STATE.encoded_cache = None
            _POCA_GROUP_BATCH_STATE.dedup_plan = None
            _POCA_GROUP_BATCH_STATE.graph_plan = None
            _POCA_UPDATE_CACHE_STATE.minibatch = None

    ActionModel.forward = masked_forward
    ActionModel.evaluate = masked_evaluate
    TorchPPOOptimizer.update = masked_ppo_update
    TorchPOCAOptimizer.update = masked_poca_update
    def learner_priority_values(self, *args, **kwargs):
        from bees_hub_live_metrics import learner_gpu_priority

        with learner_gpu_priority():
            return compact_poca_trajectory_values(self, *args, **kwargs)

    TorchPOCAOptimizer.get_trajectory_and_baseline_value_estimates = (
        learner_priority_values
    )
    POCATrainer._update_policy = weighted_poca_update_policy
    POCATrainer.advance = batched_poca_advance
    POCATrainer.save_model = pipelined_poca_save_model
    POCATrainer._append_to_update_buffer = compact_poca_append_update_buffer
    MultiAgentNetworkBody.forward = optimized_multi_agent_forward
    ModelUtils.trust_region_policy_loss = staticmethod(masked_policy_loss)
    ModelUtils.masked_mean = staticmethod(weighted_masked_mean)
    BCModule._update_batch = masked_bc_update_batch
    BCModule._behavioral_cloning_loss = masked_bc_loss

    _ORIGINAL_ACTION_MODEL_FORWARD = original_forward
    _ORIGINAL_ACTION_MODEL_EVALUATE = original_evaluate
    _ORIGINAL_PPO_UPDATE = original_ppo_update
    _ORIGINAL_POCA_UPDATE = original_poca_update
    _ORIGINAL_POCA_TRAJECTORY_VALUES = original_poca_trajectory_values
    _ORIGINAL_POCA_UPDATE_POLICY = original_poca_update_policy
    _ORIGINAL_POCA_ADVANCE = original_poca_advance
    _ORIGINAL_POCA_SAVE_MODEL = original_poca_save_model
    _ORIGINAL_POCA_APPEND_UPDATE_BUFFER = original_poca_append_update_buffer
    _ORIGINAL_MULTI_AGENT_FORWARD = original_multi_agent_forward
    _ORIGINAL_TRUST_REGION_POLICY_LOSS = original_policy_loss
    _ORIGINAL_MASKED_MEAN = original_masked_mean
    _ORIGINAL_BC_UPDATE_BATCH = original_bc_update_batch
    _ORIGINAL_BC_LOSS = original_bc_loss
    return original_forward


def restore_inactive_continuous_action_masking() -> None:
    """Restore ML-Agents action statistics and optimizer methods."""

    global _ORIGINAL_ACTION_MODEL_FORWARD
    global _ORIGINAL_ACTION_MODEL_EVALUATE
    global _ORIGINAL_PPO_UPDATE
    global _ORIGINAL_POCA_UPDATE
    global _ORIGINAL_POCA_TRAJECTORY_VALUES
    global _ORIGINAL_POCA_UPDATE_POLICY
    global _ORIGINAL_POCA_ADVANCE
    global _ORIGINAL_POCA_SAVE_MODEL
    global _ORIGINAL_POCA_APPEND_UPDATE_BUFFER
    global _ORIGINAL_MULTI_AGENT_FORWARD
    global _ORIGINAL_TRUST_REGION_POLICY_LOSS
    global _ORIGINAL_MASKED_MEAN
    global _ORIGINAL_BC_UPDATE_BATCH
    global _ORIGINAL_BC_LOSS

    if _ORIGINAL_ACTION_MODEL_FORWARD is None:
        return

    from mlagents.trainers.poca.optimizer_torch import TorchPOCAOptimizer
    from mlagents.trainers.poca.trainer import POCATrainer
    from mlagents.trainers.ppo.optimizer_torch import TorchPPOOptimizer
    from mlagents.trainers.torch_entities.components.bc.module import BCModule
    from mlagents.trainers.torch_entities.action_model import ActionModel
    from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
    from mlagents.trainers.torch_entities.utils import ModelUtils

    ActionModel.forward = _ORIGINAL_ACTION_MODEL_FORWARD
    ActionModel.evaluate = _ORIGINAL_ACTION_MODEL_EVALUATE
    TorchPPOOptimizer.update = _ORIGINAL_PPO_UPDATE
    TorchPOCAOptimizer.update = _ORIGINAL_POCA_UPDATE
    TorchPOCAOptimizer.get_trajectory_and_baseline_value_estimates = (
        _ORIGINAL_POCA_TRAJECTORY_VALUES
    )
    POCATrainer._update_policy = _ORIGINAL_POCA_UPDATE_POLICY
    POCATrainer.advance = _ORIGINAL_POCA_ADVANCE
    POCATrainer.save_model = _ORIGINAL_POCA_SAVE_MODEL
    POCATrainer._append_to_update_buffer = _ORIGINAL_POCA_APPEND_UPDATE_BUFFER
    MultiAgentNetworkBody.forward = _ORIGINAL_MULTI_AGENT_FORWARD
    ModelUtils.trust_region_policy_loss = staticmethod(
        _ORIGINAL_TRUST_REGION_POLICY_LOSS
    )
    ModelUtils.masked_mean = staticmethod(_ORIGINAL_MASKED_MEAN)
    BCModule._update_batch = _ORIGINAL_BC_UPDATE_BATCH
    BCModule._behavioral_cloning_loss = _ORIGINAL_BC_LOSS
    _POLICY_DIMENSION_MASK_STATE.mask = None
    _BC_MASK_STATE.weapon_activity = None
    _BC_MASK_STATE.movement_activity = None
    _POLICY_DIMENSION_MASK_STATE.sample_weights = None
    _POCA_GROUP_BATCH_STATE.valid_rows = None
    _POCA_GROUP_BATCH_STATE.encoded_cache = None
    _POCA_GROUP_BATCH_STATE.dedup_plan = None
    _POCA_GROUP_BATCH_STATE.graph_plan = None
    _POCA_UPDATE_CACHE_STATE.cache = None
    _POCA_UPDATE_CACHE_STATE.indices = None
    _POCA_UPDATE_CACHE_STATE.minibatch = None

    _ORIGINAL_ACTION_MODEL_FORWARD = None
    _ORIGINAL_ACTION_MODEL_EVALUATE = None
    _ORIGINAL_PPO_UPDATE = None
    _ORIGINAL_POCA_UPDATE = None
    _ORIGINAL_POCA_TRAJECTORY_VALUES = None
    _ORIGINAL_POCA_UPDATE_POLICY = None
    _ORIGINAL_POCA_ADVANCE = None
    _ORIGINAL_POCA_SAVE_MODEL = None
    _ORIGINAL_POCA_APPEND_UPDATE_BUFFER = None
    _ORIGINAL_MULTI_AGENT_FORWARD = None
    _ORIGINAL_TRUST_REGION_POLICY_LOSS = None
    _ORIGINAL_MASKED_MEAN = None
    _ORIGINAL_BC_UPDATE_BATCH = None
    _ORIGINAL_BC_LOSS = None


def install_continuous_sigma_guard(
    max_sigma: float = MAX_CONTINUOUS_SIGMA,
) -> Optional[Callable]:
    """Cap continuous-action exploration variance without changing the policy ABI.

    ML-Agents 1.1.0 learns one unconstrained ``log_sigma`` parameter per
    continuous action when ``conditional_sigma`` is disabled. Bees uses that
    default layout. Large values can make almost every sample hit ML-Agents'
    downstream action clamp, reducing movement/aiming to saturated directions.

    The guard clamps the learned unconditional parameter before every forward
    pass. Conditional distributions, if introduced later, have their emitted
    standard deviation clamped instead. The lower side is intentionally left
    unconstrained so the policy can still become precise; Bees keeps a nonzero
    PPO beta as the exploration floor.
    """

    if not math.isfinite(max_sigma) or max_sigma <= 0.0:
        raise ValueError(f"max_sigma must be finite and positive; got {max_sigma!r}.")

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.distributions import GaussianDistribution

    global _ORIGINAL_GAUSSIAN_FORWARD
    if _ORIGINAL_GAUSSIAN_FORWARD is not None:
        return None

    original_forward = GaussianDistribution.forward
    max_log_sigma = math.log(max_sigma)

    def guarded_forward(self, inputs):
        if self.conditional_sigma:
            distribution = original_forward(self, inputs)
            distribution.std = torch.clamp(distribution.std, max=max_sigma)
            return distribution

        # Clamp the parameter itself so resumed checkpoints with pathological
        # sigma values are repaired before they can affect an action, loss, or
        # ONNX export. no_grad keeps the projection outside the PPO gradient.
        with torch.no_grad():
            self.log_sigma.clamp_(max=max_log_sigma)
        return original_forward(self, inputs)

    def projected_std(distributions, mean):
        # The Bees shared action head can project all means in two GEMMs.
        # Keep the same in-place unconditional parameter projection and
        # broadcast semantics as guarded_forward; conditional sigma stays
        # on the vendor path. No change to checkpoint parameters.
        if any(type(dist) is not GaussianDistribution or dist.conditional_sigma
               for dist in distributions):
            raise ValueError("Packed Gaussian means require unconditional sigma.")
        from bees_mlagents_structured_policy import _gpu_inference_plan_active
        if _gpu_inference_plan_active() and not torch.is_grad_enabled():
            # Independent inference graphs can read the same immutable
            # actor concurrently. Never record a parameter write inside
            # one of those graphs; project the value out of place.
            sigma = torch.cat([dist.log_sigma.clamp(max=max_log_sigma)
                               for dist in distributions], dim=1)
        else:
            with torch.no_grad():
                for dist in distributions:
                    dist.log_sigma.clamp_(max=max_log_sigma)
            sigma = torch.cat([dist.log_sigma for dist in distributions], dim=1)
        return torch.exp(mean * 0 + sigma)

    guarded_forward._bees_projected_std = projected_std
    GaussianDistribution.forward = guarded_forward
    _ORIGINAL_GAUSSIAN_FORWARD = original_forward
    return original_forward


def restore_continuous_sigma_guard(original: Optional[Callable] = None) -> None:
    """Restore ML-Agents' Gaussian forward method after the trainer exits."""

    global _ORIGINAL_GAUSSIAN_FORWARD
    installed_original = _ORIGINAL_GAUSSIAN_FORWARD
    if installed_original is None:
        return

    from mlagents.trainers.torch_entities.distributions import GaussianDistribution

    GaussianDistribution.forward = original or installed_original
    _ORIGINAL_GAUSSIAN_FORWARD = None


def install_value_estimate_key_fix() -> Optional[Callable[[str], object]]:
    """Install Bees' ML-Agents 1.1.0 PPO compatibility fixes.

    ML-Agents 1.1.0 defines RewardSignalUtil.value_estimates_key() using the
    RETURNS prefix, so PPO overwrites the old critic predictions with calculated
    returns before the optimizer can use value clipping correctly. The Bees
    launcher already pins/guards ML-Agents 1.1.0; this adds a second structural
    guard so an unexpected vendor change cannot be patched silently.

    This installer also enables the continuous-sigma guard and inactive continuous
    weapon-action masking. PPO uses the configured scalar beta unless the
    native job supplies absolute coefficients for the Bees action groups.

    Returns the original static method when the value-key patch was installed,
    or None when the installed package already exposes the correct key.
    """

    from mlagents.trainers.buffer import RewardSignalKeyPrefix, RewardSignalUtil

    original = RewardSignalUtil.value_estimates_key
    value_key = original(VALUE_KEY_PROBE)
    returns_key = RewardSignalUtil.returns_key(VALUE_KEY_PROBE)
    correct_key = (RewardSignalKeyPrefix.VALUE_ESTIMATES, VALUE_KEY_PROBE)
    patched_value_key = False

    if value_key != correct_key:
        if value_key != returns_key:
            raise RuntimeError(
                "Unexpected ML-Agents reward-signal key layout: value_estimates_key() "
                f"returned {value_key!r}, returns_key() returned {returns_key!r}. "
                "Refuse to apply the Bees PPO compatibility patch to unknown internals."
            )

        def fixed_value_estimates_key(name: str):
            return RewardSignalKeyPrefix.VALUE_ESTIMATES, name

        RewardSignalUtil.value_estimates_key = staticmethod(fixed_value_estimates_key)
        patched_value_key = True

        installed_value_key = RewardSignalUtil.value_estimates_key(VALUE_KEY_PROBE)
        if installed_value_key != correct_key or installed_value_key == returns_key:
            RewardSignalUtil.value_estimates_key = staticmethod(original)
            raise RuntimeError(
                "Failed to separate ML-Agents PPO value-estimate and return keys."
            )

    try:
        install_continuous_sigma_guard()
        install_inactive_continuous_action_masking()
    except Exception:
        restore_inactive_continuous_action_masking()
        restore_continuous_sigma_guard()
        if patched_value_key:
            RewardSignalUtil.value_estimates_key = staticmethod(original)
        raise

    return original if patched_value_key else None


def restore_value_estimate_key(original: Optional[Callable[[str], object]]) -> None:
    """Restore vendor PPO methods after the trainer exits."""

    if original is not None:
        from mlagents.trainers.buffer import RewardSignalUtil

        RewardSignalUtil.value_estimates_key = staticmethod(original)

    restore_inactive_continuous_action_masking()
    restore_continuous_sigma_guard()
