"""Narrow compatibility fixes and exploration guardrails for Bees PPO/MA-POCA training."""

from __future__ import annotations

import faulthandler
import math
import os
import shutil
import subprocess
import sys
import threading
import time
from bees_learner_stall_diagnostics import learner_stage
from dataclasses import dataclass
from typing import Callable, Optional


VALUE_KEY_PROBE = "__bees_value_key_probe__"
MAX_CONTINUOUS_SIGMA = 1.5
BEES_MOVEMENT_CONTINUOUS_ACTIONS = 2
BEES_WEAPON_SLOTS = 5
BEES_WEAPON_AIM_ACTIONS_PER_SLOT = 2
BEES_COMMUNICATION_CONTINUOUS_ACTIONS = 4
BEES_CONTINUOUS_ACTIONS = (
    BEES_MOVEMENT_CONTINUOUS_ACTIONS
    + BEES_WEAPON_SLOTS * BEES_WEAPON_AIM_ACTIONS_PER_SLOT
    + BEES_COMMUNICATION_CONTINUOUS_ACTIONS
)
BEES_DISCRETE_BRANCHES = (2,) * BEES_WEAPON_SLOTS + (5,)
BEES_OBSERVATION_SIZE = 7743
BEES_SELF_SHIP_TYPE_INDEX = 1
BEES_SELF_IS_MOBILE_INDEX = 16
BEES_CAPABILITY_START = 25
BEES_CAPABILITY_SPECIAL_PHASE_INDEX = BEES_CAPABILITY_START + 4
BEES_BARGE_SHIP_TYPE_SCALAR = -1.0 / 23.0
BEES_HEALING_SPECIAL_ACTION = 3
ACTION_ENTROPY_EPSILON = 1e-7
POCA_ENCODER_CHUNK_ROWS = 2048
POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES = 2048
POCA_TRAJECTORY_TIMING_REPORT_SECONDS = 30.0
# A normal optimizer update is measured in seconds. A ten-minute incomplete update
# means its mutable CUDA/optimizer state cannot safely be checkpointed or cancelled.
POCA_ASYNC_UPDATE_DEADLINE_SECONDS = 600.0
POCA_PACKED_GROUP_CACHE_MAX_BYTES = 8 * 1024 * 1024 * 1024
POCA_CACHE_MIN_RAM_RESERVE_BYTES = 6 * 1024 * 1024 * 1024
POCA_GROUP_COMPACT_PROJECT_CHUNK_ROWS = 512
POCA_GPU_CACHE_MIN_RESERVE_BYTES = 2 * 1024 * 1024 * 1024
POCA_GPU_CACHE_RESERVE_FRACTION = 0.30
POCA_CPU_PREPARE_RESERVED_LOGICAL_CPUS = 2
POCA_DEDUP_MIN_SAVED_ROWS = 8
POCA_HARDWARE_SAMPLE_SECONDS = 2.0
POCA_VARIABILITY_HISTORY_LIMIT = 64
POCA_PROFILE_WAIT_MINIBATCHES = 2
POCA_PROFILE_WARMUP_MINIBATCHES = 1
POCA_PROFILE_ACTIVE_MINIBATCHES = 6
POCA_CUDA_GRAPH_FACTION_BUCKET_ROWS = 256
POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS = 32
_POCA_VARIABILITY_HISTORY = []


def _poca_cgroup_memory_remaining_bytes():
    """Return the current Linux memory-cgroup headroom when it is readable."""

    if not sys.platform.startswith("linux"):
        return None
    try:
        memberships = []
        with open("/proc/self/cgroup", encoding="ascii") as stream:
            for line in stream:
                hierarchy, controllers, path = line.rstrip("\n").split(":", 2)
                if hierarchy == "0" and not controllers:
                    memberships.append(("v2", path))
                elif "memory" in controllers.split(","):
                    memberships.append(("v1", path))
        if not memberships:
            return None

        headrooms = []
        for controller, membership in memberships:
            root = (
                "/sys/fs/cgroup" if controller == "v2"
                else "/sys/fs/cgroup/memory"
            )
            target = os.path.normpath(
                os.path.join(root, membership.lstrip("/")),
            )
            if os.path.commonpath((root, target)) != root:
                continue
            maximum_name = (
                "memory.max" if controller == "v2"
                else "memory.limit_in_bytes"
            )
            current_name = (
                "memory.current" if controller == "v2"
                else "memory.usage_in_bytes"
            )
            # A leaf can have an unlimited local setting while a parent
            # limits the entire subtree. Apply the tightest visible limit
            # for both cgroup layouts before selecting a full-update cache.
            directories = [target]
            parent = target
            while parent != root:
                parent = os.path.dirname(parent)
                directories.append(parent)
            remaining = None
            for directory in directories:
                try:
                    with open(
                        os.path.join(directory, maximum_name),
                        encoding="ascii",
                    ) as stream:
                        maximum = stream.read().strip()
                    if maximum == "max":
                        continue
                    with open(
                        os.path.join(directory, current_name),
                        encoding="ascii",
                    ) as stream:
                        current = int(stream.read().strip())
                except OSError:
                    continue
                headroom = max(0, int(maximum) - current)
                remaining = (
                    headroom if remaining is None
                    else min(remaining, headroom)
                )
            if remaining is not None:
                headrooms.append(remaining)
        return min(headrooms) if headrooms else None
    except (OSError, ValueError):
        return None


def _poca_available_ram_bytes():
    """Use the tightest host, cgroup, or Hub Job Object memory headroom."""

    available = None
    try:
        import psutil

        available = int(psutil.virtual_memory().available)
    except (ImportError, AttributeError, OSError):
        pass
    cgroup_headroom = _poca_cgroup_memory_remaining_bytes()
    if cgroup_headroom is not None:
        available = (
            cgroup_headroom if available is None
            else min(available, cgroup_headroom)
        )
    job_object_name = os.environ.get("EXPERIMENT_HUB_JOB_OBJECT_NAME")
    if not job_object_name:
        job_id = os.environ.get("EXPERIMENT_HUB_JOB_ID")
        if job_id:
            job_object_name = (
                "Local\\experiment-hub-" + job_id.replace("-", "")
            )
    if job_object_name:
        try:
            import ctypes
            from ctypes import wintypes

            class MemoryUsage(ctypes.Structure):
                _fields_ = [("JobMemory", ctypes.c_ulonglong),
                            ("PeakJobMemoryUsed", ctypes.c_ulonglong)]

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel32.OpenJobObjectW.argtypes = (
                wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR,
            )
            kernel32.OpenJobObjectW.restype = wintypes.HANDLE
            kernel32.QueryInformationJobObject.argtypes = (
                wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p,
                wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
            )
            kernel32.QueryInformationJobObject.restype = wintypes.BOOL
            kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
            kernel32.CloseHandle.restype = wintypes.BOOL
            handle = kernel32.OpenJobObjectW(
                0x0004, False, job_object_name,
            )
            if not handle:
                return 0
            try:
                usage = MemoryUsage()
                if not kernel32.QueryInformationJobObject(
                    handle, 28, ctypes.byref(usage),
                    ctypes.sizeof(usage), None,
                ):
                    return 0
                limit = int(os.environ["EXPERIMENT_HUB_JOB_MEMORY_LIMIT_BYTES"])
                job_headroom = max(0, limit - int(usage.JobMemory))
            finally:
                kernel32.CloseHandle(handle)
            available = (
                job_headroom if available is None
                else min(available, job_headroom)
            )
        except (ImportError, AttributeError, OSError, ValueError, KeyError):
            # A managed child must choose the safe minibatch path if its
            # aggregate Job Object budget cannot be read.
            return 0
    return available


@dataclass(frozen=True)
class PocaLearnerOptimizationOptions:
    """Opt-in learner execution experiments; all preserve the logical PPO minibatch."""

    sync_cleanup: bool = False
    stream_shards: int = 1
    minibatch_prefetch: bool = False
    critic_baseline_overlap: bool = False
    cuda_graphs: bool = False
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
_NATIVE_DISTRIBUTED_SHUFFLE_SEED = None
_NATIVE_POCA_UPDATE_POLICY = None
_NATIVE_POCA_OPTIMIZER_TYPE = None
_TRAINER_HOOKS_INSTALLED = False


def native_poca_update_policy(round_context) -> bool:
    """Run the installed Bees update kernel on a native round context."""
    update = _NATIVE_POCA_UPDATE_POLICY
    if update is None:
        raise RuntimeError("Bees MA-POCA update kernel has not been installed")
    return update(round_context)


def native_poca_optimizer_type():
    """Return the Bees-owned minibatch optimizer installed for native rounds."""
    optimizer_type = _NATIVE_POCA_OPTIMIZER_TYPE
    if optimizer_type is None:
        raise RuntimeError("Bees MA-POCA optimizer has not been installed")
    return optimizer_type


def configure_native_distributed_shuffle(seed: int) -> None:
    """Pin one independent global minibatch permutation for every GPU rank.

    Each rank trains different rows. Worker-local preprocessing may consume
    different random numbers during an epoch, so never trust their ambient
    NumPy state to stay aligned for the next global minibatch permutation.
    """
    global _NATIVE_DISTRIBUTED_SHUFFLE_SEED
    if type(seed) is not int or not 0 <= seed < (1 << 32):
        raise ValueError("native distributed MA-POCA shuffle seed must be uint32")
    _NATIVE_DISTRIBUTED_SHUFFLE_SEED = seed


def configure_poca_learner_optimizations(
    *,
    sync_cleanup: bool = False,
    stream_shards: int = 1,
    minibatch_prefetch: bool = False,
    critic_baseline_overlap: bool = False,
    cuda_graphs: bool = False,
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
        profile_once=bool(profile_once),
        detailed_diagnostics=bool(detailed_diagnostics),
    )
    return _POCA_OPTIMIZATIONS


def poca_learner_optimization_options() -> PocaLearnerOptimizationOptions:
    return _POCA_OPTIMIZATIONS


def poca_completed_gpu_execution_metrics() -> dict:
    """Actual previous PPO update execution counters, not GPU busy estimates."""
    return dict(getattr(_POCA_TIMING_STATE, "last_update_execution_metrics", None) or {})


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
_ORIGINAL_POCA_UPDATE_END_EPISODE_STATS = None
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
    with _POCA_PROFILE_LOCK:
        return not _POCA_PROFILE_CLAIMED


def _start_poca_one_update_profile():
    """Profile a representative slice of exactly one PPO update."""

    global _POCA_PROFILE_CLAIMED
    if not _POCA_OPTIMIZATIONS.profile_once:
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
        print(
            "[Bees PPO profile] top CUDA operators\n"
            + averages.table(sort_by="self_cuda_time_total", row_limit=30),
            flush=True,
        )
        print(
            "[Bees PPO profile] top CPU operators\n"
            + averages.table(sort_by="self_cpu_time_total", row_limit=20),
            flush=True,
        )
        print("[Bees PPO profile] sample complete", flush=True)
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


def _build_bees_continuous_activity_mask(action_spec, masks, reference):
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

    activity = reference.new_ones(reference.shape)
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


def _bees_movement_activity(policy, batch, observations=None):
    """Return 1 where the ship can use the policy movement outputs."""

    import numpy as np
    from bees_native_poca_buffer import NativePocaBuffer
    if isinstance(batch, NativePocaBuffer):
        observation_fields = batch.observation_fields
    else:
        from mlagents.trainers.trajectory import ObsUtil
        observation_fields = lambda count: ObsUtil.from_buffer(batch, count)

    if not _is_bees_action_spec(policy.behavior_spec.action_spec):
        return None
    if len(policy.behavior_spec.observation_specs) != 1:
        return None

    if observations is None:
        observations = observation_fields(1)[0].to_ndarray()
    elif hasattr(observations, "detach"):
        observations = observations.detach().cpu().numpy()
    raw = np.asarray(observations, dtype=np.float32)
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
    return activity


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
    activity = torch.as_tensor(
        weapon_activity,
        dtype=reference.dtype,
        device=reference.device,
    )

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
            ] = activity[:, slot : slot + 1]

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
        branch_is_active = []
        expert_special = expert_actions.discrete_tensor[:, BEES_WEAPON_SLOTS]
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
                branch_losses.append(
                    (per_sample * branch_activity).sum()
                    / torch.clamp(active_count, min=1.0)
                )
                branch_is_active.append(active_count > 0.0)
            else:
                # Ordinary passive demonstrations intentionally write NoSpecialAction.
                # ML-Agents 1.1.0 demo buffers do not preserve action masks, so the
                # authoritative signal is the nonzero action itself: only explicit
                # capability-event demonstrations supervise this branch.
                special = (
                    expert_special != 0
                ).to(per_sample.dtype)
                active_count = special.sum()
                branch_losses.append(
                    (per_sample * special).sum()
                    / torch.clamp(active_count, min=1.0)
                )
                branch_is_active.append(active_count > 0.0)

        if branch_losses:
            active_weights = torch.stack(branch_is_active).to(reference.dtype)
            loss = loss + (
                torch.sum(torch.stack(branch_losses) * active_weights)
                / torch.clamp(active_weights.sum(), min=1.0)
            )

    return loss


def _masked_action_log_probs_and_entropy(action_model, actions, dists, masks):
    """Mirror ML-Agents 1.1.0 action statistics while excluding nonexistent aim slots."""

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.action_log_probs import ActionLogProbs

    entropies = []
    continuous_log_prob = None
    discrete_log_probs = None
    all_discrete_log_probs = None

    if dists.continuous is not None:
        continuous_log_prob = dists.continuous.log_prob(actions.continuous_tensor)
        activity = _build_bees_continuous_activity_mask(
            action_model.action_spec,
            masks,
            continuous_log_prob,
        )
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
            activity = activity * policy_dimension_mask[
                :, :BEES_CONTINUOUS_ACTIONS
            ].to(activity.dtype)
        if activity is None:
            entropies.append(dists.continuous.entropy())
        else:
            continuous_log_prob = continuous_log_prob * activity
            per_dimension_entropy = 0.5 * torch.log(
                2 * math.pi * math.e * dists.continuous.std**2
                + ACTION_ENTROPY_EPSILON
            )
            entropies.append(
                (per_dimension_entropy * activity).sum(dim=1, keepdim=True)
            )

    if dists.discrete is not None:
        discrete_log_probs = []
        all_discrete_log_probs = []
        policy_dimension_mask = getattr(
            _POLICY_DIMENSION_MASK_STATE,
            "mask",
            None,
        )
        for branch_index, (discrete_action, discrete_dist) in enumerate(zip(
            actions.discrete_list,
            dists.discrete,
        )):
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
            entropies.append(branch_entropy)

    action_log_probs = ActionLogProbs(
        continuous_log_prob,
        discrete_log_probs,
        all_discrete_log_probs,
    )
    entropy_sum = torch.sum(torch.cat(entropies, dim=1), dim=1)
    return action_log_probs, entropy_sum


def _build_bees_policy_dimension_mask(
    action_spec,
    action_masks,
    movement_activity=None,
    discrete_actions=None,
    communication_activity=None,
):
    """Build PPO loss weights that omit action dimensions with no physical effect."""

    from mlagents.torch_utils import torch

    if action_masks is None or not _is_bees_action_spec(action_spec):
        return None
    continuous_reference = torch.ones(
        (action_masks.shape[0], action_spec.continuous_size),
        dtype=action_masks.dtype,
        device=action_masks.device,
    )
    continuous_activity = _build_bees_continuous_activity_mask(
        action_spec,
        action_masks,
        continuous_reference,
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
    discrete_activity = torch.ones(
        (action_masks.shape[0], action_spec.discrete_size),
        dtype=continuous_activity.dtype,
        device=continuous_activity.device,
    )
    fire_effective = None
    if (
        discrete_actions is not None
        and discrete_actions.ndim == 2
        and discrete_actions.shape[0] == action_masks.shape[0]
        and discrete_actions.shape[1] >= len(BEES_DISCRETE_BRANCHES)
    ):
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
    discrete_activity[:, BEES_WEAPON_SLOTS] = (
        torch.sum(
            action_masks[
                :,
                special_start + 1 :
                special_start + BEES_DISCRETE_BRANCHES[-1],
            ],
            dim=1,
        ) > 0.5
    ).to(discrete_activity.dtype)
    return torch.cat((continuous_activity, discrete_activity), dim=1)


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

    advantage = advantages.unsqueeze(-1)
    r_theta = torch.exp(log_probs - old_log_probs)
    p_opt_a = r_theta * advantage
    p_opt_b = torch.clamp(r_theta, 1.0 - epsilon, 1.0 + epsilon) * advantage
    element_loss = -torch.min(p_opt_a, p_opt_b)

    valid_steps = loss_masks.to(element_loss.dtype).unsqueeze(-1)
    valid_dimensions = dimension_mask.to(element_loss.dtype)
    weights = valid_steps * valid_dimensions
    if sample_weights is not None and sample_weights.shape[0] == weights.shape[0]:
        weights = weights * sample_weights.to(element_loss.dtype).unsqueeze(-1)
    denominator = weights.sum()
    # The distributed optimizer needs the *actual* denominator used by
    # this weighted masked loss, not an estimate from shard row counts.
    _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = denominator.detach()
    return (element_loss * weights).sum() / torch.clamp(denominator, min=1.0)


def _structured_training_slot_limits(
    policy,
    batch,
    extra_observations=(),
    *,
    include_group_observations: bool = True,
    current_observations_cpu=None,
):
    """Find occupied structured-slot prefixes needed by the active structured encoders."""

    import numpy as np
    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(batch, NativePocaBuffer):
        observation_fields = batch.observation_fields
        group_observation_key = lambda index: (
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )
    else:
        from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
        observation_fields = lambda count: ObsUtil.from_buffer(batch, count)
        group_observation_key = GroupObsUtil.get_name_at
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
        current_obs = observation_fields(1)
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

    highest = {name: 0 for name in families}
    entity_weapon_highest = 0

    def scan(values):
        nonlocal entity_weapon_highest
        candidate = np.asarray(values, dtype=np.float32)
        if candidate.ndim == 1:
            if candidate.shape[0] != BEES_OBSERVATION_SIZE:
                return
            candidate = candidate.reshape(1, -1)
        if candidate.ndim != 2 or candidate.shape[1] != BEES_OBSERVATION_SIZE:
            return

        for name, indices in presence_indices.items():
            presence = candidate[:, indices]
            occupied = np.any(
                np.isfinite(presence) & (presence > 0.0),
                axis=0,
            )
            occupied_indices = np.flatnonzero(occupied)
            if occupied_indices.size:
                highest[name] = max(
                    highest[name],
                    int(occupied_indices[-1]) + 1,
                )

        for weapon_index, indices in enumerate(weapon_presence_indices):
            presence = candidate[:, indices]
            if np.any(np.isfinite(presence) & (presence > 0.0)):
                entity_weapon_highest = max(
                    entity_weapon_highest,
                    weapon_index + 1,
                )

    scan(current)

    if include_group_observations:
        # Generic POCA feeds full groupmate observations through the structured
        # encoder, so its slot limits must include group rows. The factorized
        # critic never does; scanning those 7,743-wide rows would recreate the
        # dominant CPU data multiplication that this learner removes.
        group_field = batch[group_observation_key(0)]
        group_chunk = []
        for group_entry in group_field:
            group_chunk.extend(group_entry)
            while len(group_chunk) >= 128:
                scan(np.asarray(group_chunk[:128], dtype=np.float32))
                del group_chunk[:128]
        if group_chunk:
            scan(np.asarray(group_chunk, dtype=np.float32))

    def add_extra(value):
        if isinstance(value, (list, tuple)):
            for item in value:
                add_extra(item)
            return
        scan(value)

    add_extra(extra_observations)

    return {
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


def _poca_groupmate_counts(policy, batch, batch_size):
    """Return raw MA-POCA groupmate counts without padding any observations."""

    import numpy as np
    if len(policy.behavior_spec.observation_specs) != 1 or batch_size <= 0:
        return None

    from bees_native_poca_buffer import NativePocaBuffer
    if isinstance(batch, NativePocaBuffer):
        from bees_native_poca_optimizer import native_poca_groupmate_counts

        return native_poca_groupmate_counts(batch, batch_size)

    from mlagents.trainers.trajectory import GroupObsUtil
    group_field = batch[GroupObsUtil.get_name_at(0)]

    if len(group_field) != batch_size:
        return None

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
    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(buffer, NativePocaBuffer):
        group_observation_key = lambda index: (
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )
    else:
        from mlagents.trainers.trajectory import GroupObsUtil
        group_observation_key = GroupObsUtil.get_name_at
    from bees_mlagents_factorized_poca import (
        GROUP_COMPACT_WIDTH,
        compact_group_observation_numpy,
    )

    field = buffer[group_observation_key(0)]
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
    from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey
    if isinstance(batch, NativePocaBuffer):
        from bees_native_poca_optimizer import native_poca_group_size_weights

        counts = (
            _poca_groupmate_counts(policy, batch, batch_size)
            if groupmate_counts is None else groupmate_counts
        )
        masks = (
            batch[NativePocaFieldKey.MASKS]
            if loss_masks is None else loss_masks
        )
        return native_poca_group_size_weights(counts, batch_size, masks)

    from mlagents.trainers.buffer import BufferKey
    loss_mask_key = BufferKey.MASKS

    counts = (
        _poca_groupmate_counts(policy, batch, batch_size)
        if groupmate_counts is None
        else np.asarray(groupmate_counts, dtype=np.int32)
    )
    if counts is None or counts.ndim != 1 or counts.shape[0] != batch_size:
        return None

    weights = 1.0 / np.maximum(counts.astype(np.float32) + 1.0, 1.0)
    loss_masks = np.asarray(
        batch[loss_mask_key] if loss_masks is None else loss_masks,
        dtype=np.float32,
    )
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


def _normalize_poca_advantages(
    policy,
    batch,
    *,
    cached_advantages=None,
    groupmate_counts=None,
    loss_masks=None,
):
    """Standardize advantages with the same 1/N team-timestep weighting as the loss."""

    import numpy as np
    from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey
    if isinstance(batch, NativePocaBuffer):
        advantages_key = NativePocaFieldKey.ADVANTAGES
    else:
        from mlagents.trainers.buffer import BufferKey
        advantages_key = BufferKey.ADVANTAGES

    advantages = np.asarray(
        batch[advantages_key]
        if cached_advantages is None else cached_advantages,
        dtype=np.float32,
    )
    if advantages.size == 0:
        return advantages

    weights = _poca_inverse_group_size_weight_array(
        policy,
        batch,
        int(advantages.shape[0]),
        groupmate_counts=groupmate_counts,
        loss_masks=loss_masks,
    )
    if weights is None:
        weights = np.ones(advantages.shape[0], dtype=np.float32)

    if isinstance(batch, NativePocaBuffer):
        from bees_native_poca_optimizer import native_poca_normalize_advantages

        normalized = native_poca_normalize_advantages(advantages, weights)
        if cached_advantages is None:
            batch[advantages_key].set(normalized)
        else:
            advantages[...] = normalized
        return normalized

    weight_sum = float(weights.sum())
    if weight_sum <= 0.0:
        normalized = np.zeros_like(advantages, dtype=np.float32)
    else:
        scratch = np.empty_like(advantages, dtype=np.float32)
        np.multiply(weights, advantages, out=scratch)
        mean = float(np.sum(scratch) / weight_sum)
        np.subtract(advantages, mean, out=advantages)
        # Preserve NumPy's left-to-right float32 products while reusing one
        # scratch row set instead of allocating both variance intermediates.
        np.multiply(weights, advantages, out=scratch)
        np.multiply(scratch, advantages, out=scratch)
        variance = float(np.sum(scratch) / weight_sum)
        advantages /= math.sqrt(max(0.0, variance)) + 1e-10
        normalized = advantages

    if cached_advantages is None:
        batch[advantages_key].set(normalized)
    else:
        advantages[...] = normalized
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


def _poca_percentile(values, percentile):
    clean = sorted(
        float(value)
        for value in values
        if value is not None and math.isfinite(float(value))
    )
    if not clean:
        return 0.0
    if len(clean) == 1:
        return clean[0]
    position = (len(clean) - 1) * float(percentile) / 100.0
    lower = int(math.floor(position))
    upper = int(math.ceil(position))
    if lower == upper:
        return clean[lower]
    weight = position - lower
    return clean[lower] * (1.0 - weight) + clean[upper] * weight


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
            samples[name].extend(highest.tolist())

    result = {"slot_profile_rows": len(samples["allies"])}
    for name, values in samples.items():
        result[f"{name}_p50"] = _poca_percentile(values, 50)
        result[f"{name}_p90"] = _poca_percentile(values, 90)
        result[f"{name}_p99"] = _poca_percentile(values, 99)
        result[f"{name}_max"] = max(values) if values else 0
    return result


def _poca_update_workload_profile(cache, device_cache):
    import numpy as np

    if cache is None:
        return {}

    counts = np.asarray(cache.get("groupmate_counts", ()), dtype=np.int32)
    faction = np.asarray(cache.get("faction_values", ()), dtype=np.float32)
    bee_weight = np.clip((faction + 1.0) * 0.5, 0.0, 1.0)
    limits = cache.get("slot_limits") or {}
    result = {
        "experiences": int(cache.get("size", 0)),
        "groupmates_mean": float(counts.mean()) if counts.size else 0.0,
        "groupmates_p50": _poca_percentile(counts, 50),
        "groupmates_p90": _poca_percentile(counts, 90),
        "groupmates_p99": _poca_percentile(counts, 99),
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
    return {
        "p50": _poca_percentile(values, 50),
        "p90": _poca_percentile(values, 90),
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
    return {
        "p50": _poca_percentile(values, 50),
        "p90": _poca_percentile(values, 90),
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
    """Resolve queued CUDA events with one synchronization per PPO update."""

    events = getattr(_POCA_TIMING_STATE, "cuda_events", None)
    if not events:
        return

    try:
        from mlagents.torch_utils import torch

        torch.cuda.synchronize()
        for label, start, end in events:
            _poca_record_timing(
                f"cuda_{label}",
                float(start.elapsed_time(end)) / 1000.0,
            )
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
) -> None:
    if not _POCA_OPTIMIZATIONS.diagnostics_enabled:
        return
    now = time.monotonic()
    report = None
    with _POCA_TRAJECTORY_TIMING_LOCK:
        state = _POCA_TRAJECTORY_TIMING
        if state["last_report"] <= 0.0:
            state["last_report"] = now
        state["batches"] += 1
        state["trajectories"] += int(trajectories)
        state["experiences"] += int(experiences)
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
        f"avg_total={report['total'] / batches:.6f}",
        flush=True,
    )


def _merge_agent_buffers(buffers):
    """Expose one read-only batch view over per-trajectory buffer fields."""

    from bees_native_poca_buffer import (
        NativePocaBuffer,
        NativePocaSegmentedField,
    )

    merged = NativePocaBuffer()
    keys = dict.fromkeys(key for buffer in buffers for key in buffer)
    for key in keys:
        merged[key] = NativePocaSegmentedField(
            (buffer[key] for buffer in buffers if key in buffer),
            compact_large_numeric_rows=True,
        )
    return merged


def _build_poca_next_observation_buffer(trajectories, n_obs):
    """Represent bootstrap rows with the native learner's buffer."""

    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )

    if n_obs != 1:
        raise ValueError(
            "native POCA trajectories require one flattened observation field"
        )

    buffer = NativePocaBuffer()
    for trajectory in trajectories:
        buffer[(NativePocaObservationPrefix.OBSERVATION, 0)].append(
            trajectory.next_obs
        )
        buffer[(NativePocaObservationPrefix.GROUP_OBSERVATION, 0)].append(
            list(trajectory.next_group_obs)
        )
    return buffer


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
    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(buffer, NativePocaBuffer):
        get_group_field = lambda index: buffer[(
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )]
    else:
        from mlagents.trainers.trajectory import GroupObsUtil
        get_group_field = lambda index: buffer[GroupObsUtil.get_name_at(index)]

    counts = np.asarray(counts, dtype=np.int32)
    batch_size = int(counts.shape[0])
    max_groupmates = int(counts.max()) if counts.size else 0
    if max_groupmates <= 0:
        return []

    separated = []
    for obs_index, spec in enumerate(policy.behavior_spec.observation_specs):
        field = get_group_field(obs_index)
        positions = []
        for position in range(max_groupmates):
            valid_rows = np.flatnonzero(counts > position).astype(
                np.int64,
                copy=False,
            )
            if valid_rows.size == 0:
                continue
            compact = np.stack(
                [
                    np.asarray(
                        field[int(row)][position],
                        dtype=np.float32,
                    )
                    for row in valid_rows
                ],
                axis=0,
            )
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
            if factorized:
                positions.append(compact_tensor)
                continue
            if valid_rows.size == batch_size:
                # Every sample has this groupmate position, so the compact
                # row order already matches the dense POCA batch. Avoid a
                # same-sized NaN allocation and identity index_copy_.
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


def _evaluate_poca_trajectory_batch(
    trainer, merged, trajectories, current_observations_cpu
):
    """Evaluate feed-forward POCA value, baseline and bootstrap targets in batches."""

    from mlagents.torch_utils import torch
    from bees_mlagents_structured_policy import (
        reset_training_slot_limits,
        set_training_slot_limits,
    )
    if trainer.policy.use_recurrent:
        raise RuntimeError(
            "Batched Bees POCA trajectory evaluation requires a feed-forward policy."
        )

    n_obs = len(trainer.policy.behavior_spec.observation_specs)
    next_buffer = _build_poca_next_observation_buffer(trajectories, n_obs)
    factorized_poca = bool(
        getattr(trainer.optimizer, "_bees_factorized_poca", False)
    )
    slot_limits = _structured_training_slot_limits(
        trainer.policy,
        merged,
        extra_observations=[
            trajectory.next_obs
            for trajectory in trajectories
        ],
        include_group_observations=not factorized_poca,
        current_observations_cpu=current_observations_cpu,
    )
    slot_token = set_training_slot_limits(slot_limits)
    try:
        with torch.no_grad():
            with learner_stage("trajectory.current_observations"):
                from mlagents.torch_utils import default_device

                current_obs = [
                    current_observations_cpu.to(
                        device=default_device(),
                        non_blocking=False,
                    )
                ]
            current_counts = _poca_groupmate_counts(
                trainer.policy,
                merged,
                merged.num_experiences,
            )
            groupmate_obs = _poca_group_obs_tensors_from_buffer(
                trainer.policy,
                merged,
                current_counts,
                current_obs[0].device,
                factorized=factorized_poca,
            )
            from bees_native_poca_optimizer import (
                native_poca_group_actions_from_buffer,
            )

            groupmate_actions = native_poca_group_actions_from_buffer(merged)
            current_valid_rows = (
                _poca_groupmate_valid_row_indices(current_counts)
            )
            _POCA_GROUP_BATCH_STATE.valid_rows = current_valid_rows
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            all_obs = [current_obs] + groupmate_obs
            with learner_stage("trajectory.critic_current"):
                value_estimates, _ = trainer.optimizer.critic.critic_pass(
                    all_obs,
                    memories=None,
                    sequence_length=merged.num_experiences,
                )
            with learner_stage("trajectory.critic_baseline"):
                baseline_estimates, _ = trainer.optimizer.critic.baseline(
                    current_obs,
                    (groupmate_obs, groupmate_actions),
                    memories=None,
                    sequence_length=merged.num_experiences,
                )

            with learner_stage("trajectory.bootstrap_observations"):
                next_obs = [
                    _poca_bounded_observation_tensor(
                        field,
                        spec.shape,
                    ).to(
                        device=current_obs[0].device,
                        non_blocking=False,
                    )
                    for field, spec in zip(
                        next_buffer.observation_fields(n_obs),
                        trainer.policy.behavior_spec.observation_specs,
                    )
                ]
            next_counts = _poca_groupmate_counts(
                trainer.policy,
                next_buffer,
                next_buffer.num_experiences,
            )
            next_groupmate_obs = _poca_group_obs_tensors_from_buffer(
                trainer.policy,
                next_buffer,
                next_counts,
                next_obs[0].device,
                factorized=factorized_poca,
            )
            next_valid_rows = (
                _poca_groupmate_valid_row_indices(next_counts)
            )
            _POCA_GROUP_BATCH_STATE.valid_rows = next_valid_rows
            _POCA_GROUP_BATCH_STATE.encoded_cache = {}
            with learner_stage("trajectory.critic_bootstrap"):
                next_value_estimates, _ = trainer.optimizer.critic.critic_pass(
                    [next_obs] + next_groupmate_obs,
                    memories=None,
                    sequence_length=next_buffer.num_experiences,
                )
    finally:
        reset_training_slot_limits(slot_token)
        _POCA_GROUP_BATCH_STATE.valid_rows = None
        _POCA_GROUP_BATCH_STATE.encoded_cache = None

    return (
        {
            name: value.detach().cpu().numpy()
            for name, value in value_estimates.items()
        },
        {
            name: value.detach().cpu().numpy()
            for name, value in baseline_estimates.items()
        },
        {
            name: value.detach().cpu().numpy()
            for name, value in next_value_estimates.items()
        },
    )


def _add_optional_poca_stat(trainer, reporter_name, *values, **options):
    reporter = getattr(trainer, reporter_name, None)
    if reporter is not None:
        reporter.add_stat(*values, **options)


def _complete_poca_trajectory(
    trainer,
    trajectory,
    agent_buffer_trajectory,
    value_estimates,
    baseline_estimates,
    value_next,
):
    """Finish stock ML-Agents 1.1.0 POCA bookkeeping after batched value inference."""

    native_complete = getattr(trainer, "complete_trajectory", None)
    if native_complete is not None:
        native_complete(
            trajectory,
            agent_buffer_trajectory,
            value_estimates,
            baseline_estimates,
            value_next,
        )
        return

    import numpy as np
    from mlagents_envs.side_channel.stats_side_channel import (
        StatsAggregationMethod,
    )
    from mlagents.trainers.buffer import BufferKey, RewardSignalUtil
    from bees_native_poca_optimizer import native_poca_lambda_return

    agent_id = trajectory.agent_id
    reward_signals = getattr(trainer, "reward_signals", None)
    if reward_signals is None:
        reward_signals = trainer.optimizer.reward_signals
    lambd = getattr(trainer, "lambd", None)
    if lambd is None:
        lambd = trainer.hyperparameters.lambd

    for name, values in value_estimates.items():
        agent_buffer_trajectory[
            RewardSignalUtil.value_estimates_key(name)
        ].extend(values)
        agent_buffer_trajectory[
            RewardSignalUtil.baseline_estimates_key(name)
        ].extend(baseline_estimates[name])
        _add_optional_poca_stat(
            trainer,
            "_stats_reporter",
            f"Policy/{reward_signals[name].name.capitalize()} "
            "Baseline Estimate",
            np.mean(baseline_estimates[name]),
        )
        _add_optional_poca_stat(
            trainer,
            "_stats_reporter",
            f"Policy/{reward_signals[name].name.capitalize()} "
            "Value Estimate",
            np.mean(value_estimates[name]),
        )

    trainer.collected_rewards["environment"][agent_id] += np.sum(
        agent_buffer_trajectory[BufferKey.ENVIRONMENT_REWARDS]
    )
    trainer.collected_group_rewards[agent_id] += np.sum(
        agent_buffer_trajectory[BufferKey.GROUP_REWARD]
    )

    for name, reward_signal in reward_signals.items():
        evaluate_result = (
            reward_signal.evaluate(agent_buffer_trajectory)
            * reward_signal.strength
        )
        agent_buffer_trajectory[RewardSignalUtil.rewards_key(name)].extend(
            evaluate_result
        )
        trainer.collected_rewards[name][agent_id] += np.sum(evaluate_result)

    # Accumulate the reward-signal mean in one float32 row instead of stacking
    # one full trajectory-sized array per signal.
    global_advantages = None
    advantage_count = 0
    for name in reward_signals:
        local_rewards = np.asarray(
            agent_buffer_trajectory[RewardSignalUtil.rewards_key(name)],
            dtype=np.float32,
        )
        baseline_estimate = np.asarray(
            agent_buffer_trajectory[
                RewardSignalUtil.baseline_estimates_key(name)
            ],
            dtype=np.float32,
        )
        v_estimates = np.asarray(
            agent_buffer_trajectory[
                RewardSignalUtil.value_estimates_key(name)
            ],
            dtype=np.float32,
        )

        lambd_returns = native_poca_lambda_return(
            rewards=local_rewards,
            value_estimates=v_estimates,
            gamma=reward_signals[name].gamma,
            lambd=lambd,
            value_next=value_next[name],
        )
        local_advantage = (
            np.asarray(lambd_returns)
            - np.asarray(baseline_estimate)
        )
        agent_buffer_trajectory[RewardSignalUtil.returns_key(name)].set(
            lambd_returns
        )
        agent_buffer_trajectory[RewardSignalUtil.advantage_key(name)].set(
            local_advantage
        )
        if global_advantages is None:
            global_advantages = np.array(
                local_advantage,
                dtype=np.float32,
                copy=True,
            )
        else:
            np.add(
                global_advantages,
                local_advantage,
                out=global_advantages,
                casting="unsafe",
            )
        advantage_count += 1

    np.divide(
        global_advantages,
        np.float32(advantage_count),
        out=global_advantages,
    )
    agent_buffer_trajectory[BufferKey.ADVANTAGES].set(global_advantages)
    append_native_buffer = getattr(trainer, "append_trajectory_buffer", None)
    if append_native_buffer is None:
        trainer._append_to_update_buffer(agent_buffer_trajectory)
    else:
        append_native_buffer(agent_buffer_trajectory)
        from bees_native_poca_buffer import NativePocaBuffer

        if isinstance(agent_buffer_trajectory, NativePocaBuffer):
            # The update buffer now owns every retained row reference. Clear
            # this trajectory's duplicate field containers before the next
            # trajectory is completed, reducing batch peak memory.
            agent_buffer_trajectory.reset_agent()

    if trajectory.done_reached:
        complete_native_episode = getattr(trainer, "complete_episode", None)
        if complete_native_episode is None:
            trainer._update_end_episode_stats(agent_id, trainer.optimizer)
        else:
            complete_native_episode(agent_id)
        if not trajectory.all_group_dones_reached:
            trainer.collected_group_rewards.pop(agent_id)

    if trajectory.all_group_dones_reached and trajectory.done_reached:
        _add_optional_poca_stat(
            trainer,
            "stats_reporter",
            "Environment/Group Cumulative Reward",
            trainer.collected_group_rewards.get(agent_id, 0),
            aggregation=StatsAggregationMethod.HISTOGRAM,
        )
        trainer.collected_group_rewards.pop(agent_id)


def _process_prepared_poca_trajectory_batch(trainer, trajectories, buffers):
    """Finish a CPU-materialized trajectory batch once the learner model is available."""

    import numpy as np
    from bees_native_poca_buffer import NativePocaBuffer
    batch_started = time.perf_counter()
    prepare_started = batch_started
    with learner_stage("trajectory.merge_and_normalize"):
        merged = _merge_agent_buffers(buffers)
        merged_experiences = merged.num_experiences
        with learner_stage("trajectory.observations.copy"):
            # Both structured actor and stock POCA critic normalize the same
            # observations. Reuse one bounded CPU copy instead of repeatedly
            # materializing this ~2,048 x 7,743 field with to_ndarray().
            if isinstance(merged, NativePocaBuffer):
                observation_field = merged.observation_fields(1)[0]
            else:
                from mlagents.trainers.trajectory import ObsUtil

                observation_field = ObsUtil.from_buffer(merged, 1)[0]
            current_observations_cpu = _poca_bounded_observation_tensor(
                observation_field,
                (BEES_OBSERVATION_SIZE,),
            )
        if trainer.is_training:
            actor_vector = (
                trainer.policy.actor.network_body
                .observation_encoder.vector_input
            )
            critic_vector = (
                trainer.optimizer.critic.network_body
                .observation_encoder.vector_input
            )
            for vector, stage in (
                (actor_vector, "trajectory.normalization.actor"),
                (critic_vector, "trajectory.normalization.critic"),
            ):
                with learner_stage(stage):
                    normalizer = vector.normalizer
                    values = current_observations_cpu
                    if normalizer is not None:
                        values = values.to(
                            device=normalizer.running_mean.device,
                            dtype=normalizer.running_mean.dtype,
                        )
                    vector.update_normalization(values)
    prepare_seconds = time.perf_counter() - prepare_started

    evaluate_started = time.perf_counter()
    with learner_stage("trajectory.value_evaluation"):
        values, baselines, next_values = _evaluate_poca_trajectory_batch(
            trainer,
            merged,
            trajectories,
            current_observations_cpu,
        )
    evaluate_seconds = time.perf_counter() - evaluate_started
    # The critic pass has returned detached NumPy value arrays. Bookkeeping
    # below consumes the per-trajectory buffers, not this merged reference
    # list or its dense focal-observation copy. Release both before those
    # buffers are expanded into the next PPO update buffer.
    del merged, current_observations_cpu

    complete_started = time.perf_counter()
    with learner_stage("trajectory.complete_bookkeeping"):
        offset = 0
        for trajectory_index, (trajectory, buffer) in enumerate(
            zip(trajectories, buffers)
        ):
            # Keep native policy-step accounting in trajectory order. Value
            # inference is intentionally batched before this bookkeeping; no
            # policy weights are changed by that inference.
            trainer.record_trajectory(trajectory)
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
            )
            # The completed AgentBuffer now owns the rollout fields needed
            # by PPO. Release step wrappers, teammate status objects and
            # bootstrap observation rows before completing the next row.
            trajectory.release_step_storage()
            trajectory.next_obs = None
            trajectory.next_group_obs.clear()
            offset = end


    complete_seconds = time.perf_counter() - complete_started
    _record_poca_trajectory_batch_timing(
        trajectories=len(trajectories),
        experiences=merged_experiences,
        prepare_seconds=prepare_seconds,
        evaluate_seconds=evaluate_seconds,
        complete_seconds=complete_seconds,
        total_seconds=time.perf_counter() - batch_started,
    )


def _process_poca_trajectory_batch(trainer, trajectories):
    """Process multiple short feed-forward trajectories with shared critic passes."""

    prepare_started = time.perf_counter()
    with learner_stage("trajectory.to_poca_buffer"):
        buffers = [trajectory.to_poca_buffer() for trajectory in trajectories]
        for trajectory in trajectories:
            trajectory.release_step_storage()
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

    with learner_stage("ppo.tensor.numpy_contiguous"):
        array = np.ascontiguousarray(np.asarray(values))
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
    numeric_view = getattr(field, "_numeric_array_view", None)
    if callable(numeric_view):
        source = numeric_view()
        if (source is not None and
                source.shape == (rows, *shape) and
                source.dtype == np.float32 and
                source.flags.c_contiguous):
            # A single dense native segment already has the tensor layout the
            # learner needs. The CPU tensor retains the NumPy owner after the
            # update buffer releases its reference.
            return _poca_cpu_tensor(source, torch.float32)

    with learner_stage("ppo.observations.allocate"):
        observations = np.empty((rows, *shape), dtype=np.float32)

    with learner_stage("ppo.observations.copy"):
        copy_rows = getattr(field, "copy_rows_to", None)
        if callable(copy_rows):
            started = time.perf_counter()
            copy_rows(observations)
            seconds = time.perf_counter() - started
            if seconds >= 1.0:
                print(
                    "[Bees PPO observation copy] "
                    f"rows=0:{rows}/{rows} seconds={seconds:.3f}",
                    flush=True,
                )
        else:
            for start in range(0, rows, POCA_OBSERVATION_COPY_CHUNK_ROWS):
                stop = min(rows, start + POCA_OBSERVATION_COPY_CHUNK_ROWS)
                started = time.perf_counter()
                for row_index in range(start, stop):
                    row = field[row_index]
                    # AgentBufferField entries are already ndarrays. In particular,
                    # avoid np.asarray() over the list of multiple array entries.
                    if isinstance(row, np.ndarray):
                        values = row
                    else:
                        values = np.asarray(row, dtype=np.float32)
                    if values.shape != shape:
                        raise ValueError(
                            f"invalid PPO observation shape at row {row_index}: "
                            f"expected {shape}, got {values.shape}"
                        )
                    observations[row_index] = values
                seconds = time.perf_counter() - started
                if seconds >= 1.0:
                    print(
                        "[Bees PPO observation copy] "
                        f"rows={start}:{stop}/{rows} seconds={seconds:.3f}",
                        flush=True,
                    )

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

    __slots__ = ("lookup", "values")

    def __init__(self, lookup, values) -> None:
        self.lookup = lookup
        self.values = values


class _PocaPackedGroupObs:
    """Compact CPU cache for ragged group observations reused across PPO epochs."""

    __slots__ = ("fields", "nbytes", "input_rows", "unique_rows")

    def __init__(
        self,
        fields,
        nbytes: int,
        *,
        input_rows: int = 0,
        unique_rows: int = 0,
    ) -> None:
        self.fields = tuple(tuple(field) for field in fields)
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


def _build_poca_group_obs_cache(
    policy,
    buffer,
    groupmate_counts,
    *,
    factorized: bool = False,
    current_obs=None,
    max_bytes=None,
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
    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(buffer, NativePocaBuffer):
        group_observation_key = lambda index: (
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )
    else:
        from mlagents.trainers.trajectory import GroupObsUtil
        group_observation_key = GroupObsUtil.get_name_at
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
        buffer[group_observation_key(index)]
        for index in range(len(policy.behavior_spec.observation_specs))
    )
    if max_groupmates <= 0:
        return _PocaPackedGroupObs(
            tuple(() for _ in fields),
            0,
        )

    packed_limit = POCA_PACKED_GROUP_CACHE_MAX_BYTES
    if max_bytes is not None:
        packed_limit = min(packed_limit, max(0, int(max_bytes)))
    available_ram = _poca_available_ram_bytes()
    if available_ram is not None:
        ram_headroom = max(
            0,
            available_ram - POCA_CACHE_MIN_RAM_RESERVE_BYTES,
        )
        packed_limit = min(packed_limit, ram_headroom)
    else:
        # A fixed multi-gigabyte ceiling is not a useful safety bound when
        # the host/container limit itself is unknown. Keep the source rows
        # ragged and let the learner materialize only its active minibatch.
        packed_limit = 0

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
        key_positions = np.asarray(key_indices, dtype=np.intp)
        actual_members = int(np.sum(counts, dtype=np.int64))
        # Each nonempty group position owns a dense row-to-compact lookup,
        # and unique_sources reserves one index per actual group row. Every
        # position through max_groupmates is nonempty by definition, so
        # reject when these fixed-size index arrays alone exceed the memory
        # budget before allocating the arrays or candidate maps.
        lookup_bytes = (
            size * max_groupmates * np.dtype(np.int32).itemsize
        )
        source_bytes = actual_members * np.dtype(np.int64).itemsize
        # The candidate maps retain Python dict entries, six-word byte keys,
        # and row ids while the final packed values are allocated. Reserve a
        # conservative pointer-size-scaled allowance for those transient
        # indexes instead of counting only their NumPy arrays.
        dedup_index_bytes = (
            size + actual_members
        ) * 64 * np.dtype(np.intp).itemsize
        if lookup_bytes + source_bytes + dedup_index_bytes >= packed_limit:
            return _PocaRaggedGroupObs(fields)
        unique_sources = np.empty(actual_members, dtype=np.int64)
        unique_count = 0

        def candidate_key(bits):
            # Compact six uint32 values into one immutable dict key instead of
            # retaining a tuple and six Python integers per candidate row.
            return bits[key_positions].tobytes()

        def add_candidate(candidates, key, value):
            existing = candidates.get(key)
            if existing is None:
                candidates[key] = value
            elif isinstance(existing, int):
                candidates[key] = [existing, value]
            else:
                existing.append(value)

        focal_candidates = {}
        for row_index, row in enumerate(focal):
            bits = row.view(np.uint32)
            key = candidate_key(bits)
            add_candidate(focal_candidates, key, row_index)

        unique_candidates = {}
        focal_to_unique = {}
        position_lookups = []
        input_rows = 0

        def source_row(source_code):
            if source_code < 0:
                return focal[-source_code - 1]
            first, second = divmod(int(source_code), max_groupmates)
            return np.asarray(
                field[first][second],
                dtype=np.float32,
            )

        def intern_focal_index(focal_index, key):
            nonlocal unique_count
            unique_index = focal_to_unique.get(focal_index)
            if unique_index is None:
                unique_sources[unique_count] = -int(focal_index) - 1
                unique_count += 1
                unique_index = unique_count - 1
                focal_to_unique[focal_index] = unique_index
                add_candidate(unique_candidates, key, unique_index)
            return unique_index

        def intern_group_row(row, source):
            nonlocal unique_count
            nonlocal input_rows
            input_rows += 1
            row = np.asarray(row, dtype=np.float32)
            if not row.flags.c_contiguous:
                row = np.ascontiguousarray(row)
            bits = row.view(np.uint32)
            key = candidate_key(bits)

            focal_matches = focal_candidates.get(key)
            if isinstance(focal_matches, int):
                focal_index = focal_matches
                candidate = focal[focal_index]
                if np.array_equal(
                    bits,
                    candidate.view(np.uint32),
                ):
                    return intern_focal_index(focal_index, key)
            elif focal_matches is not None:
                for focal_index in focal_matches:
                    candidate = focal[focal_index]
                    if np.array_equal(
                        bits,
                        candidate.view(np.uint32),
                    ):
                        return intern_focal_index(focal_index, key)

            unique_matches = unique_candidates.get(key)
            if isinstance(unique_matches, int):
                candidate = np.asarray(
                    source_row(unique_sources[unique_matches]),
                    dtype=np.float32,
                )
                if np.array_equal(bits, candidate.view(np.uint32)):
                    return unique_matches
            elif unique_matches is not None:
                for unique_index in unique_matches:
                    candidate = np.asarray(
                        source_row(unique_sources[unique_index]),
                        dtype=np.float32,
                    )
                    if np.array_equal(bits, candidate.view(np.uint32)):
                        return unique_index

            unique_index = unique_count
            unique_sources[unique_count] = (
                int(source[1]) * max_groupmates + int(source[2])
            )
            unique_count += 1
            add_candidate(unique_candidates, key, unique_index)
            return unique_index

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
                row = np.asarray(
                    field[int(source_index)][position],
                    dtype=np.float32,
                )
                lookup[int(source_index)] = intern_group_row(
                    row,
                    ("group", int(source_index), int(position)),
                )
            position_lookups.append(lookup)

        unique_rows = unique_count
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
        if (
            values_bytes + lookup_bytes + source_bytes + dedup_index_bytes
            <= packed_limit
        ):
            unique_values = np.empty(
                (unique_rows, BEES_OBSERVATION_SIZE),
                dtype=np.float32,
            )
            for unique_index in range(unique_count):
                unique_values[unique_index] = source_row(
                    int(unique_sources[unique_index])
                )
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
            return _PocaPackedGroupObs(
                (tuple(positions),),
                int(values_bytes + lookup_bytes),
                input_rows=input_rows,
                unique_rows=unique_rows,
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
                moved = position.values.to(device=device)
                moved_values[identity] = moved
            positions.append(
                _PocaPackedGroupPosition(
                    position.lookup,
                    moved,
                )
            )
        fields.append(tuple(positions))
    return _PocaPackedGroupObs(
        fields,
        value.nbytes,
        input_rows=value.input_rows,
        unique_rows=value.unique_rows,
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
                packed_device = packed_position.values.device
                compact_tensor = packed_position.values.index_select(
                    0,
                    torch.as_tensor(
                        selected_ids,
                        dtype=torch.long,
                        device=packed_device,
                    ),
                )
                if compact_tensor.device != device:
                    if (
                        non_blocking
                        and compact_tensor.device.type == "cpu"
                        and device.type == "cuda"
                        and not compact_tensor.is_pinned()
                    ):
                        compact_tensor = compact_tensor.pin_memory()
                    compact_tensor = compact_tensor.to(
                        device=device,
                        non_blocking=non_blocking,
                    )
            else:
                compact = np.stack(
                    [
                        np.asarray(
                            field[int(indices[row])][position],
                            dtype=np.float32,
                        )
                        for row in valid_rows
                    ],
                    axis=0,
                )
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
                compact_tensor = compact_tensor.to(
                    device=device,
                    non_blocking=non_blocking,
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


def _build_poca_update_tensor_cache(optimizer, buffer):
    """Tensorize PPO fields once and release source rows as soon as they are copied."""

    import numpy as np
    from mlagents.torch_utils import torch
    from bees_native_poca_buffer import (
        NativePocaBuffer,
        NativePocaFieldKey as FieldKey,
        NativePocaObservationPrefix as ObservationPrefix,
        NativePocaRewardKeyPrefix as RewardPrefix,
    )
    from bees_native_poca_optimizer import NativePocaExtrinsicRewardProvider

    native_buffer = isinstance(buffer, NativePocaBuffer)
    if native_buffer:
        field_keys = {
            "continuous_log_probs": FieldKey.CONTINUOUS_LOG_PROBS,
            "discrete_log_probs": FieldKey.DISCRETE_LOG_PROBS,
            "continuous_action": FieldKey.CONTINUOUS_ACTION,
            "discrete_action": FieldKey.DISCRETE_ACTION,
            "action_mask": FieldKey.ACTION_MASK,
            "masks": FieldKey.MASKS,
            "advantages": FieldKey.ADVANTAGES,
            "group_continuous_action": FieldKey.GROUP_CONTINUOUS_ACTION,
            "group_discrete_action": FieldKey.GROUP_DISCRETE_ACTION,
        }
        extrinsic_provider_types = (NativePocaExtrinsicRewardProvider,)
        observation_fields = buffer.observation_fields
        observation_key = lambda index: (ObservationPrefix.OBSERVATION, index)
        next_observation_key = lambda index: (
            ObservationPrefix.NEXT_OBSERVATION, index,
        )
        group_observation_key = lambda index: (
            ObservationPrefix.GROUP_OBSERVATION, index,
        )
        next_group_observation_key = lambda index: (
            ObservationPrefix.NEXT_GROUP_OBSERVATION, index,
        )
        value_estimates_key = lambda name: (RewardPrefix.VALUE_ESTIMATES, name)
        returns_key = lambda name: (RewardPrefix.RETURNS, name)
        baselines_key = lambda name: (RewardPrefix.BASELINES, name)
    else:
        from mlagents.trainers.buffer import BufferKey, RewardSignalUtil
        from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil
        from mlagents.trainers.torch_entities.components.reward_providers.extrinsic_reward_provider import (
            ExtrinsicRewardProvider,
        )

        field_keys = {
            "continuous_log_probs": BufferKey.CONTINUOUS_LOG_PROBS,
            "discrete_log_probs": BufferKey.DISCRETE_LOG_PROBS,
            "continuous_action": BufferKey.CONTINUOUS_ACTION,
            "discrete_action": BufferKey.DISCRETE_ACTION,
            "action_mask": BufferKey.ACTION_MASK,
            "masks": BufferKey.MASKS,
            "advantages": BufferKey.ADVANTAGES,
            "group_continuous_action": BufferKey.GROUP_CONTINUOUS_ACTION,
            "group_discrete_action": BufferKey.GROUP_DISCRETE_ACTION,
        }
        extrinsic_provider_types = (
            ExtrinsicRewardProvider, NativePocaExtrinsicRewardProvider,
        )
        observation_fields = lambda count: ObsUtil.from_buffer(buffer, count)
        observation_key = ObsUtil.get_name_at
        next_observation_key = ObsUtil.get_name_at_next
        group_observation_key = GroupObsUtil.get_name_at
        next_group_observation_key = GroupObsUtil.get_name_at_next
        value_estimates_key = RewardSignalUtil.value_estimates_key
        returns_key = RewardSignalUtil.returns_key
        baselines_key = RewardSignalUtil.baseline_estimates_key

    policy = optimizer.policy
    if (
        policy.sequence_length != 1
        or len(policy.behavior_spec.observation_specs) != 1
        or not _is_bees_action_spec(policy.behavior_spec.action_spec)
        or any(
            not isinstance(provider, extrinsic_provider_types)
            for provider in optimizer.reward_signals.values()
        )
    ):
        return None

    size = buffer.num_experiences
    if size <= 0:
        return None
    available_ram = _poca_available_ram_bytes()
    group_cache_budget = None
    if available_ram is not None:
        observation_bytes = size * sum(
            int(np.prod(spec.shape, dtype=np.int64))
            for spec in policy.behavior_spec.observation_specs
        ) * np.dtype(np.float32).itemsize
        ram_headroom = max(
            0,
            available_ram - POCA_CACHE_MIN_RAM_RESERVE_BYTES,
        )
        cache_fits = observation_bytes < ram_headroom
        group_cache_budget = max(0, ram_headroom - observation_bytes)
    else:
        # The full-update focal tensor duplicates the source observations.
        # If neither the host nor its container reports headroom, retain the
        # bounded minibatch path instead of guessing that this copy fits.
        cache_fits = False
    if (torch.distributed.is_available() and
            torch.distributed.is_initialized()):
        # Every distributed rank must choose the same optimizer path. One
        # rank falling back while another enters the cached path would make
        # their gradient collectives diverge.
        backend = torch.distributed.get_backend()
        collective_device = (
            torch.device("cpu") if backend == "gloo" else
            torch.device("cuda", torch.cuda.current_device())
        )
        cache_fit_flag = torch.tensor(
            [int(cache_fits)], dtype=torch.int32, device=collective_device,
        )
        torch.distributed.all_reduce(
            cache_fit_flag, op=torch.distributed.ReduceOp.MIN,
        )
        cache_fits = bool(cache_fit_flag.item())
    if not cache_fits:
        # The fallback tensorizes only one minibatch at a time. Keep the
        # source rows intact instead of allocating a full update-sized focal
        # observation tensor that would consume the reserved RAM.
        _POCA_UPDATE_CACHE_STATE.cache_fallback_reason = (
            "memory_headroom_unavailable"
            if available_ram is None else
            "focal_observations_exceed_ram_headroom"
        )
        return None
    groupmate_counts = _poca_groupmate_counts(policy, buffer, size)
    if groupmate_counts is None:
        return None
    if not any(
        key in buffer
        for key in (
            field_keys["continuous_log_probs"],
            field_keys["discrete_log_probs"],
        )
    ):
        return None

    released_source_fields = 0
    reusable_source_fields = set()

    def release_source_field(key, *, retain_for_reuse=False):
        nonlocal released_source_fields
        if key in buffer:
            if retain_for_reuse:
                reusable_source_fields.add(key)
                return
            del buffer[key]
            released_source_fields += 1

    with learner_stage("ppo.cache.observations"):
        observation_specs = policy.behavior_spec.observation_specs
        current_obs = [
            _poca_bounded_observation_tensor(field, observation_specs[index].shape)
            for index, field in enumerate(
                observation_fields(len(observation_specs))
            )
        ]

    factorized_group_obs = bool(
        getattr(optimizer, "_bees_factorized_poca", False)
    )
    with learner_stage("ppo.cache.group_observations"):
        groupmate_obs = _build_poca_group_obs_cache(
            policy,
            buffer,
            groupmate_counts,
            factorized=factorized_group_obs,
            current_obs=current_obs,
            max_bytes=group_cache_budget,
        )

    movement_activity = _bees_movement_activity(
        policy,
        buffer,
        current_obs[0],
    )
    movement_tensor = (
        None
        if movement_activity is None
        else _poca_cpu_tensor(movement_activity, torch.float32)
    )
    slot_limits = _structured_training_slot_limits(
        policy,
        buffer,
        include_group_observations=not factorized_group_obs,
        current_observations_cpu=current_obs[0],
    )

    # The focal cache and (when packed) group cache now own the observations
    # needed for every PPO epoch. Drop source row lists before tensorizing the
    # remaining PPO fields to lower the cache construction peak.
    for index in range(len(policy.behavior_spec.observation_specs)):
        release_source_field(observation_key(index))
        release_source_field(next_observation_key(index))
    if not isinstance(groupmate_obs, _PocaRaggedGroupObs):
        for index in range(len(policy.behavior_spec.observation_specs)):
            release_source_field(group_observation_key(index))
            release_source_field(next_group_observation_key(index))

    def field_tensor(key, dtype):
        # Read the field directly: get_batch() makes a full shallow list copy
        # immediately before NumPy materializes the dense tensor array.
        field = buffer[key]
        numeric_view = getattr(field, "_numeric_array_view", None)
        array = numeric_view() if callable(numeric_view) else None
        if array is None:
            tensor = _poca_cpu_tensor(field, dtype)
        else:
            # Let Torch retain contiguous source storage instead of copying
            # it. Native preallocated fields stay in the update buffer until
            # its post-update reset so the next collection can reuse them.
            with learner_stage("ppo.tensor.torch_cpu_borrowed"):
                tensor = torch.as_tensor(
                    array,
                    dtype=dtype,
                    device=torch.device("cpu"),
                )
        borrows_source = bool(
            array is not None
            and tensor.device.type == "cpu"
            and tensor.data_ptr() == array.__array_interface__["data"][0]
            and getattr(buffer, "_capacity", None) is not None
        )
        release_source_field(key, retain_for_reuse=borrows_source)
        return tensor

    with learner_stage("ppo.cache.actions_and_masks"):
        continuous_actions = field_tensor(
            field_keys["continuous_action"],
            torch.float32,
        )
        discrete_actions = field_tensor(
            field_keys["discrete_action"],
            torch.long,
        )
        action_masks = field_tensor(field_keys["action_mask"], torch.float32)
        loss_masks = field_tensor(field_keys["masks"], torch.bool)
        advantages = field_tensor(field_keys["advantages"], torch.float32)

        old_log_prob_parts = []
        if field_keys["continuous_log_probs"] in buffer:
            old_log_prob_parts.append(
                field_tensor(field_keys["continuous_log_probs"], torch.float32)
            )
        if field_keys["discrete_log_probs"] in buffer:
            old_log_prob_parts.append(
                field_tensor(field_keys["discrete_log_probs"], torch.float32)
            )
        old_log_probs = (
            old_log_prob_parts[0]
            if len(old_log_prob_parts) == 1
            else torch.cat(old_log_prob_parts, dim=1)
        )

        group_continuous = []
        if field_keys["group_continuous_action"] in buffer:
            group_continuous = [
                _poca_cpu_tensor(arr, torch.float32)
                for arr in buffer[
                    field_keys["group_continuous_action"]
                ].padded_to_batch()
            ]
            release_source_field(field_keys["group_continuous_action"])
        group_discrete = []
        if field_keys["group_discrete_action"] in buffer:
            group_discrete = [
                _poca_cpu_tensor(arr, torch.long)
                for arr in buffer[
                    field_keys["group_discrete_action"]
                ].padded_to_batch(dtype=np.int64)
            ]
            release_source_field(field_keys["group_discrete_action"])

    with learner_stage("ppo.cache.returns_and_values"):
        returns = {}
        old_values = {}
        old_baselines = {}
        for name in optimizer.reward_signals:
            returns[name] = field_tensor(
                returns_key(name),
                torch.float32,
            )
            old_values[name] = field_tensor(
                value_estimates_key(name),
                torch.float32,
            )
            old_baselines[name] = field_tensor(
                baselines_key(name),
                torch.float32,
            )

    from bees_mlagents_structured_policy import FACTION_INDEX
    faction_values = (
        current_obs[0][:, FACTION_INDEX]
        .detach()
        .cpu()
        .numpy()
        .astype(np.float32, copy=True)
    )

    return {
        "size": size,
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "factorized_group_obs": factorized_group_obs,
        "continuous_actions": continuous_actions,
        "discrete_actions": discrete_actions,
        "group_continuous": group_continuous,
        "group_discrete": group_discrete,
        "action_masks": action_masks,
        "loss_masks": loss_masks,
        "advantages": advantages,
        "old_log_probs": old_log_probs,
        "returns": returns,
        "old_values": old_values,
        "old_baselines": old_baselines,
        "movement_activity": movement_tensor,
        "groupmate_counts": np.asarray(
            groupmate_counts,
            dtype=np.int32,
        ),
        "faction_values": faction_values,
        "slot_limits": slot_limits,
        "source_fields_released_early": released_source_fields,
        "reusable_source_fields": tuple(reusable_source_fields),
        "storage": "cpu",
    }


def _poca_release_cached_update_buffer_fields(buffer, cache) -> int:
    """Release copied rows while preserving borrowed native numeric storage."""

    if cache is None:
        return 0

    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaObservationPrefix,
    )
    if isinstance(buffer, NativePocaBuffer):
        group_observation_key = lambda index: (
            NativePocaObservationPrefix.GROUP_OBSERVATION, index,
        )
    else:
        from mlagents.trainers.trajectory import GroupObsUtil
        group_observation_key = GroupObsUtil.get_name_at

    group_observations = cache.get("groupmate_obs")
    if isinstance(group_observations, _PocaRaggedGroupObs):
        # The ragged cache borrows these AgentBufferFields directly.
        retained = {
            group_observation_key(index)
            for index in range(len(cache.get("current_obs", ())))
        }
    elif isinstance(group_observations, _PocaPackedGroupObs):
        retained = set()
    else:
        return 0
    retained.update(cache.get("reusable_source_fields", ()))
    canonical_key = getattr(buffer, "canonical_key", None)
    if callable(canonical_key):
        retained = {canonical_key(key) for key in retained}

    # The cache owns the original row count. Keep only ragged group rows and
    # contiguous numeric fields whose CPU tensors borrow their storage.
    experience_count = int(cache["size"])
    if any(
        key not in buffer or len(buffer[key]) != experience_count
        for key in retained
    ):
        return 0

    removable_keys = [key for key in buffer if key not in retained]
    for key in removable_keys:
        del buffer[key]
    return int(cache.get("source_fields_released_early", 0)) + len(removable_keys)


def _poca_tensor_cache_nbytes(value) -> int:
    """Count unique torch tensor storage represented by a nested cache structure."""

    from mlagents.torch_utils import torch
    seen = set()

    def visit(item):
        if isinstance(item, torch.Tensor):
            identity = id(item)
            if identity in seen:
                return 0
            seen.add(identity)
            return int(item.numel()) * int(item.element_size())
        if isinstance(item, dict):
            return sum(visit(child) for child in item.values())
        if isinstance(item, (list, tuple)):
            return sum(visit(child) for child in item)
        return 0

    return int(visit(value))


def _poca_move_cache_tensors(value, device):
    """Recursively move only torch tensors, leaving numpy metadata on CPU."""

    from mlagents.torch_utils import torch
    if isinstance(value, torch.Tensor):
        return value.to(device=device)
    if isinstance(value, dict):
        return {
            key: _poca_move_cache_tensors(child, device)
            for key, child in value.items()
        }
    if isinstance(value, list):
        return [
            _poca_move_cache_tensors(child, device)
            for child in value
        ]
    if isinstance(value, tuple):
        return tuple(
            _poca_move_cache_tensors(child, device)
            for child in value
        )
    return value


def _poca_cpu_group_prepare_requested(cache) -> bool:
    """Whether the configured CPU minibatch preparer will consume a group source."""

    if cache is None:
        return False
    return bool(
        cache.get("factorized_group_obs", False)
        or (
            _POCA_OPTIMIZATIONS.effective_sync_cleanup
            and _POCA_OPTIMIZATIONS.stream_shards == 1
            and not _POCA_OPTIMIZATIONS.critic_baseline_overlap
            and not _POCA_OPTIMIZATIONS.minibatch_prefetch
        )
    )


def _promote_poca_update_tensor_cache(cache):
    """Keep the complete PPO tensor cache on GPU when VRAM can safely hold it."""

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

    cache_bytes = _poca_tensor_cache_nbytes(cache)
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

    # Release only unused PyTorch allocator blocks before asking the CUDA
    # driver how much physical VRAM is actually available. On Windows/WDDM,
    # allocator-reserved virtual memory can grow beyond physical VRAM; it must
    # never be counted as additional cache capacity.
    cleanup_started = time.perf_counter()
    torch.cuda.empty_cache()
    result["empty_cache_seconds"] = time.perf_counter() - cleanup_started

    free_bytes, total_bytes = torch.cuda.mem_get_info(device_index)
    allocated_bytes = int(torch.cuda.memory_allocated(device_index))
    reserved_bytes = int(torch.cuda.memory_reserved(device_index))
    allocator_reusable_bytes = max(0, reserved_bytes - allocated_bytes)
    reserve_bytes = max(
        POCA_GPU_CACHE_MIN_RESERVE_BYTES,
        int(total_bytes * POCA_GPU_CACHE_RESERVE_FRACTION),
    )
    result["driver_free_before"] = int(free_bytes)
    result["allocator_reusable_before"] = int(allocator_reusable_bytes)
    result["free_before"] = int(free_bytes)
    result["reserve"] = int(reserve_bytes)

    # A ragged group cache means this update is already large enough that the
    # critic will materialize substantial temporary group tensors per minibatch.
    # Keep the fixed cache on CPU too so model/backprop working memory retains
    # the full physical-VRAM reserve instead of competing with ~550 MiB of
    # long-lived update tensors.
    if isinstance(group_cache, _PocaRaggedGroupObs):
        result["fixed_cache_reason"] = "ragged-group-reserve"
        return cache, result

    if cache_bytes > max(0, int(free_bytes) - int(reserve_bytes)):
        return cache, result

    started = time.perf_counter()
    try:
        promoted = _poca_move_cache_tensors(cache, device)
    except RuntimeError as exc:
        if "out of memory" not in str(exc).lower():
            raise
        torch.cuda.empty_cache()
        print(
            "[Bees PPO timing] GPU tensor cache promotion skipped after CUDA OOM; "
            "falling back to CPU minibatch transfers.",
            flush=True,
        )
        return cache, result

    promoted["storage"] = "cuda"
    if all(
        key in cache
        for key in ("current_obs", "groupmate_obs", "groupmate_counts")
    ) and _poca_cpu_group_prepare_requested(cache):
        # The CPU group preparer needs these rows when enabled. Otherwise drop
        # the full CPU focal-observation tensor after GPU promotion rather than
        # retaining an unused second copy of the PPO observations.
        promoted["_cpu_group_source"] = {
            "current_obs": cache["current_obs"],
            "groupmate_obs": cache["groupmate_obs"],
            "groupmate_counts": cache["groupmate_counts"],
            "factorized_group_obs": bool(
                cache.get("factorized_group_obs", False)
            ),
        }
    result["storage"] = "cuda"
    result["copy_seconds"] = time.perf_counter() - started

    # Packed group observations remain CPU-resident. Even when a multi-GiB
    # packed cache technically fits beside the model, keeping it resident on
    # the GTX 1660 leaves too little headroom for critic/baseline/backprop
    # temporaries and produced severe WDDM paging stalls in live training.
    # Per-minibatch group tensors are transferred on demand instead.
    result["group_storage"] = (
        "cpu" if isinstance(promoted.get("groupmate_obs"), _PocaPackedGroupObs)
        else "off"
    )
    result["group_promotion_reason"] = "cpu-resident"
    return promoted, result


def _select_poca_update_tensor_cache(
    cache,
    indices,
    *,
    device_override=None,
    non_blocking: bool = False,
    pin_cpu_output: bool = False,
    groupmate_obs_override=None,
):
    """Gather one shuffled PPO minibatch from the materialized cache."""

    import numpy as np
    from mlagents.torch_utils import default_device, torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction

    indices = np.asarray(indices, dtype=np.int64)
    device = default_device() if device_override is None else device_override
    cache_storage = str(cache.get("storage", "cpu"))
    index_device = (
        device if cache_storage == "cuda"
        else torch.device("cpu")
    )
    index_tensor = torch.as_tensor(
        indices,
        dtype=torch.long,
        device=index_device,
    )

    def take(tensor):
        local_index = index_tensor
        if tensor.device != index_device:
            local_index = index_tensor.to(device=tensor.device)
        pin_output = (
            tensor.device.type == "cpu"
            and (pin_cpu_output or (non_blocking and device.type == "cuda"))
        )
        if pin_output:
            # Gather directly into the pinned transfer buffer. The prior
            # index_select(...).pin_memory() path first copied the same
            # minibatch into pageable memory, then copied it again to pin it.
            selected = torch.empty(
                (len(indices), *tensor.shape[1:]),
                dtype=tensor.dtype,
                device=torch.device("cpu"),
                pin_memory=True,
            )
            torch.index_select(tensor, 0, local_index, out=selected)
            if selected.device == device:
                return selected
            return selected.to(device=device, non_blocking=non_blocking)
        selected = tensor.index_select(0, local_index)
        if selected.device == device:
            return selected
        if (
            non_blocking
            and selected.device.type == "cpu"
            and device.type == "cuda"
            and not selected.is_pinned()
        ):
            selected = selected.pin_memory()
        return selected.to(device=device, non_blocking=non_blocking)

    selected_groupmate_counts = cache["groupmate_counts"][indices]
    max_groupmates = (
        int(selected_groupmate_counts.max())
        if selected_groupmate_counts.size
        else 0
    )
    selected_faction = cache["faction_values"][indices]
    bee_weight = np.clip(
        (selected_faction.astype(np.float32, copy=False) + 1.0) * 0.5,
        0.0,
        1.0,
    )
    faction_rows = {
        "bee": np.flatnonzero(bee_weight >= 1.0).astype(
            np.int64,
            copy=False,
        ),
        "human": np.flatnonzero(bee_weight <= 0.0).astype(
            np.int64,
            copy=False,
        ),
        "mixed": np.flatnonzero(
            (bee_weight > 0.0) & (bee_weight < 1.0)
        ).astype(np.int64, copy=False),
    }

    current_obs = [take(tensor) for tensor in cache["current_obs"]]
    groupmate_obs = (
        groupmate_obs_override
        if groupmate_obs_override is not None
        else _select_poca_ragged_group_obs(
            cache["groupmate_obs"],
            indices,
            selected_groupmate_counts,
            device,
            non_blocking=non_blocking,
            factorized=bool(
                cache.get("factorized_group_obs", False)
            ),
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

    return {
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "actions": actions,
        "groupmate_actions": group_actions,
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
        "groupmate_counts": selected_groupmate_counts,
        "faction_rows": faction_rows,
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
                source_values = packed_position.values
                selected_indices = torch.as_tensor(
                    selected_ids,
                    dtype=torch.long,
                    device=source_values.device,
                )
                if source_values.device.type == "cpu":
                    values = torch.empty(
                        (len(selected_ids), *source_values.shape[1:]),
                        dtype=source_values.dtype,
                        device=torch.device("cpu"),
                        pin_memory=True,
                    )
                    torch.index_select(
                        source_values, 0, selected_indices, out=values,
                    )
                else:
                    values = source_values.index_select(0, selected_indices)
                if values.device.type != "cpu":
                    raise RuntimeError(
                        "POCA CPU group preparation received a non-CPU packed cache."
                    )
            else:
                compact = np.stack(
                    [
                        np.asarray(
                            field[int(indices[row])][position],
                            dtype=np.float32,
                        )
                        for row in valid_rows
                    ],
                    axis=0,
                )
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
                values = values.to(device=device, non_blocking=True)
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
        if len(position.valid_rows) == prepared.batch_size:
            placeholder = torch.zeros(
                (prepared.batch_size, 1),
                dtype=torch.float32,
                device=device,
            )
        else:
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
            placeholder.index_fill_(0, rows, 0.0)
        members.append([placeholder])
    return members


def _poca_select_group_prepare_source(source, indices):
    """Select CPU observations used by group padding and row deduplication."""

    import numpy as np
    from mlagents.torch_utils import torch

    indices = np.asarray(indices, dtype=np.int64)
    index_tensor = torch.as_tensor(indices, dtype=torch.long)
    counts = np.asarray(
        source["groupmate_counts"][indices],
        dtype=np.int32,
    )
    current_obs = [
        tensor.index_select(0, index_tensor)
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
    faction = values[:, FACTION_INDEX]
    bee_weight = np.clip(
        (faction + 1.0) * 0.5,
        0.0,
        1.0,
    )
    scope_rows = {
        "full": np.arange(batch_size, dtype=np.int64),
        "bee": np.flatnonzero(bee_weight >= 1.0).astype(
            np.int64,
            copy=False,
        ),
        "human": np.flatnonzero(bee_weight <= 0.0).astype(
            np.int64,
            copy=False,
        ),
        "mixed": np.flatnonzero(
            (bee_weight > 0.0) & (bee_weight < 1.0)
        ).astype(np.int64, copy=False),
    }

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
            scoped_family = family[
                rows,
                :slot_count,
                :,
            ]
            presence = scoped_family[:, :, 0].reshape(-1)
            active = np.flatnonzero(
                np.isfinite(presence)
                & (presence > 0.0)
            ).astype(np.int64, copy=False)
            plan[scope][name] = {
                "batch_size": int(rows.size),
                "slot_count": slot_count,
                "active": torch.from_numpy(active.copy()),
            }
    # Weapon sets contain observer-independent raw semantic features. Intern their
    # exact float32 bits in the same parent/ally/enemy order used by the encoder.
    for scope, rows in scope_rows.items():
        parent = values[rows, PARENT_START : PARENT_START + PARENT_SIZE]
        parent_active = np.flatnonzero(parent[:, 0] > 0.0)
        plan[scope]["parent"] = {
            "batch_size": int(rows.size),
            "slot_count": 1,
            "active": torch.from_numpy(
                parent_active.astype(np.int64, copy=False)
            ),
        }
        parts = [parent[parent_active, ENTITY_BASE_SIZE:]]
        for name in ("allies", "enemies"):
            start, full_count, width = families[name]
            entry = plan[scope][name]
            family = values[rows, start : start + full_count * width].reshape(
                int(rows.size), full_count, width
            )[:, :entry["slot_count"], :].reshape(-1, width)
            parts.append(
                family[entry["active"].numpy(), ENTITY_BASE_SIZE:ENEMY_SIZE]
            )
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


def _poca_transform_selected_minibatch(value, tensor_transform):
    """Apply one tensor transform while preserving AgentAction/container shape."""

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.agent_action import AgentAction

    if isinstance(value, torch.Tensor):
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
        return tensor.to(device=device, non_blocking=True)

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
    if int(len(valid_rows)) == int(batch_size):
        return part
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
        candidate = current.new_tensor(batch_max)
        current.copy_(torch.maximum(current, candidate))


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
                        actor_output = optimizer.policy.actor.get_stats(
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
                        actor_output = optimizer.policy.actor.get_stats(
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
        from concurrent.futures import ThreadPoolExecutor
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
        # os.cpu_count() describes the machine, NOT the CPU quota
        # granted to this learner. A Hub-controlled distributed update
        # may launch several local GPU ranks under a small CPU lease.
        # Respect Linux cpusets and the rank's explicit Torch thread
        # allocation before spawning any background packing threads.
        affinity = getattr(os, "sched_getaffinity", None)
        cpu_count = (
            len(affinity(0)) if affinity is not None
            else (getattr(os, "process_cpu_count", os.cpu_count)() or 1)
        )
        self.effective_cpus = max(1, int(cpu_count))
        self.torch_threads = max(1, int(torch.get_num_threads()))
        self.cpu_budget = min(self.effective_cpus, self.torch_threads)
        self.workers = max(
            1,
            self.cpu_budget - POCA_CPU_PREPARE_RESERVED_LOGICAL_CPUS,
        )
        self.enabled = bool(
            cache is not None
            and self.group_source is not None
            and _poca_cpu_group_prepare_requested(cache)
            and self.device.type == "cuda"
            and torch.cuda.is_available()
        )
        self.executor = (
            ThreadPoolExecutor(
                max_workers=self.workers,
                thread_name_prefix="bees-poca-cpu-prepare",
            )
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
                pin_cpu_output=True,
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
        from concurrent.futures import ThreadPoolExecutor
        from mlagents.torch_utils import default_device, torch

        self.cache = cache
        self.device = default_device()
        self.enabled = bool(
            _POCA_OPTIMIZATIONS.minibatch_prefetch
            and self.device.type == "cuda"
            and torch.cuda.is_available()
        )
        self.executor = ThreadPoolExecutor(
            max_workers=1,
            thread_name_prefix="bees-poca-prefetch",
        ) if self.enabled else None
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
    """Require all conditionally executed faction actor parameters to participate."""

    if not _POCA_OPTIMIZATIONS.cuda_graphs or cached is None:
        return False
    rows = cached.get("faction_rows")
    if not isinstance(rows, dict):
        return False
    bee = len(rows.get("bee", ()))
    human = len(rows.get("human", ()))
    mixed = len(rows.get("mixed", ()))
    return bool((bee or mixed) and (human or mixed))


def _poca_cuda_graph_bucket(value: int, quantum: int, maximum: int) -> int:
    value = max(0, int(value))
    if value == 0:
        return 0
    return min(
        int(maximum),
        ((value + int(quantum) - 1) // int(quantum)) * int(quantum),
    )


def _poca_build_faction_cuda_graph_plan(cached, reference):
    import numpy as np
    from mlagents.torch_utils import torch

    rows = cached.get("faction_rows") if cached is not None else None
    if not isinstance(rows, dict):
        return None, None
    batch_size = int(reference.shape[0])
    plan = {"batch_size": batch_size}
    signature = []
    for name in ("bee", "human", "mixed"):
        values = np.asarray(rows.get(name, ()), dtype=np.int64)
        count = int(values.size)
        if count <= 0:
            plan[name] = None
            signature.append(0)
            continue
        bucket = _poca_cuda_graph_bucket(
            count,
            POCA_CUDA_GRAPH_FACTION_BUCKET_ROWS,
            batch_size,
        )
        padded = np.full(bucket, batch_size, dtype=np.int64)
        padded[:count] = values
        mask = np.zeros((bucket, 1), dtype=np.float32)
        mask[:count, 0] = 1.0
        plan[name] = {
            "indices": torch.as_tensor(
                padded,
                dtype=torch.long,
                device=reference.device,
            ),
            "mask": reference.new_tensor(mask),
            "bucket": bucket,
        }
        signature.append(bucket)
    return plan, tuple(signature)


def _poca_build_group_cuda_graph_plan(groupmate_counts, group_count, reference):
    import numpy as np
    from mlagents.torch_utils import torch

    counts = np.asarray(groupmate_counts, dtype=np.int32)
    batch_size = int(reference.shape[0])
    if counts.ndim != 1 or int(counts.shape[0]) != batch_size:
        return None, None
    if int(group_count) <= 0:
        return {"group_count": 0, "positions": ()}, ()

    positions = []
    signature = []
    for position in range(int(group_count)):
        rows = np.flatnonzero(counts > position).astype(
            np.int64,
            copy=False,
        )
        count = int(rows.size)
        if count <= 0:
            return None, None
        bucket = _poca_cuda_graph_bucket(
            count,
            POCA_CUDA_GRAPH_GROUP_BUCKET_ROWS,
            batch_size,
        )
        padded = np.zeros(bucket, dtype=np.int64)
        padded[:count] = rows
        mask = np.zeros((bucket, 1), dtype=np.float32)
        mask[:count, 0] = 1.0
        positions.append(
            {
                "indices": torch.as_tensor(
                    padded,
                    dtype=torch.long,
                    device=reference.device,
                ),
                "mask": reference.new_tensor(mask),
                "bucket": bucket,
            }
        )
        signature.append(bucket)
    return {
        "group_count": int(group_count),
        "positions": tuple(positions),
    }, tuple(signature)


def _poca_copy_cuda_graph_plan(target, source) -> None:
    if target is None or source is None:
        return
    for name in ("bee", "human", "mixed"):
        target_entry = target.get(name)
        source_entry = source.get(name)
        if target_entry is None or source_entry is None:
            continue
        target_entry["indices"].copy_(source_entry["indices"])
        target_entry["mask"].copy_(source_entry["mask"])


def _poca_copy_group_cuda_graph_plan(target, source) -> None:
    if target is None or source is None:
        return
    for target_entry, source_entry in zip(
        target["positions"],
        source["positions"],
    ):
        target_entry["indices"].copy_(source_entry["indices"])
        target_entry["mask"].copy_(source_entry["mask"])


def _poca_copy_agent_action(target, source) -> None:
    if target.continuous_tensor is not None:
        target.continuous_tensor.copy_(source.continuous_tensor)
    for target_branch, source_branch in zip(
        target.discrete_list,
        source.discrete_list,
    ):
        target_branch.copy_(source_branch)


def _poca_full_cuda_graph_signature(
    cached,
    current_obs,
    groupmate_obs,
    actions,
    faction_signature,
    group_signature,
    decay_lr,
    decay_eps,
    decay_bet,
    optimizer,
):
    slot_limits = cached.get("slot_limits", {}) if cached is not None else {}
    return (
        tuple(
            (tuple(tensor.shape), str(tensor.dtype))
            for tensor in current_obs
        ),
        int(len(groupmate_obs)),
        tuple(
            tuple(tensor.shape)
            for member in groupmate_obs
            for tensor in member
        ),
        tuple(actions.continuous_tensor.shape),
        tuple(
            tuple(branch.shape)
            for branch in actions.discrete_list
        ),
        tuple(faction_signature),
        tuple(group_signature),
        tuple(
            (str(name), int(value))
            for name, value in sorted(slot_limits.items())
        ),
        tuple(float(group["lr"]) for group in optimizer.param_groups),
        float(decay_lr),
        float(decay_eps),
        float(decay_bet),
    )


def _poca_copy_full_cuda_graph_inputs(static, live) -> None:
    from mlagents.torch_utils import torch

    with torch.no_grad():
        for target, source in zip(
            static["current_obs"],
            live["current_obs"],
        ):
            target.copy_(source)
        for target_member, source_member in zip(
            static["groupmate_obs"],
            live["groupmate_obs"],
        ):
            for target, source in zip(target_member, source_member):
                target.copy_(source)
        _poca_copy_agent_action(static["actions"], live["actions"])
        for target, source in zip(
            static["groupmate_actions"],
            live["groupmate_actions"],
        ):
            _poca_copy_agent_action(target, source)
        static["act_masks"].copy_(live["act_masks"])
        static["old_log_probs"].copy_(live["old_log_probs"])
        static["loss_masks"].copy_(live["loss_masks"])
        static["advantages"].copy_(live["advantages"])
        for name in static["returns"]:
            static["returns"][name].copy_(live["returns"][name])
            static["old_values"][name].copy_(live["old_values"][name])
            static["old_baselines"][name].copy_(
                live["old_baselines"][name]
            )
        static["dimension_mask"].copy_(live["dimension_mask"])
        static["sample_weights"].copy_(live["sample_weights"])
        _poca_copy_cuda_graph_plan(
            static["faction_plan"],
            live["faction_plan"],
        )
        _poca_copy_group_cuda_graph_plan(
            static["group_plan"],
            live["group_plan"],
        )


def _poca_release_full_cuda_graph(optimizer) -> None:
    if optimizer is None:
        return
    optimizer._bees_full_cuda_graph_state = None
    optimizer._bees_full_cuda_graph_managed = False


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
    existing_state = getattr(
        optimizer,
        "_bees_full_cuda_graph_state",
        None,
    )
    if getattr(optimizer, "_bees_full_cuda_graph_disabled", False):
        optimizer._bees_full_cuda_graph_managed = False
        return None
    optimizer._bees_full_cuda_graph_managed = False

    from mlagents.torch_utils import torch
    from mlagents.trainers.torch_entities.utils import ModelUtils
    from bees_mlagents_structured_policy import (
        reset_training_faction_graph_plan,
        set_training_faction_graph_plan,
    )

    if (
        cached is None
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

    faction_plan, faction_signature = (
        _poca_build_faction_cuda_graph_plan(
            cached,
            current_obs[0],
        )
    )
    group_plan, group_signature = (
        _poca_build_group_cuda_graph_plan(
            cached.get("groupmate_counts"),
            len(groupmate_obs),
            current_obs[0],
        )
    )
    if (
        faction_plan is None
        or faction_signature is None
        or group_plan is None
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

    signature = _poca_full_cuda_graph_signature(
        cached,
        current_obs,
        groupmate_obs,
        actions,
        faction_signature,
        group_signature,
        decay_lr,
        decay_eps,
        decay_bet,
        optimizer,
    )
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
            "capture_warmed": False,
            "candidate_signature": None,
            "candidate_hits": 0,
        }
        optimizer._bees_full_cuda_graph_state = state

    trainable = [
        parameter
        for group in optimizer.param_groups
        for parameter in group["params"]
        if parameter.requires_grad
    ]
    # Adam has no optimizer state for unused POCA modules (for example,
    # groupmate-only paths when every episode is 1v1). Require state only
    # for parameters that actually participated in the preceding backward.
    active = [
        parameter for parameter in trainable
        if parameter.grad is not None
    ]
    if not active or any(
        not optimizer.state.get(parameter) for parameter in active
    ):
        _POCA_TIMING_STATE.graph_warmups = int(
            getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
        ) + 1
        return None

    live = {
        "current_obs": current_obs,
        "groupmate_obs": groupmate_obs,
        "actions": actions,
        "groupmate_actions": groupmate_actions,
        "act_masks": act_masks,
        "returns": returns,
        "old_values": old_values,
        "old_baselines": old_baseline_values,
        "old_log_probs": old_log_probs,
        "loss_masks": loss_masks,
        "advantages": advantages,
        "dimension_mask": dimension_mask,
        "sample_weights": sample_weights,
        "faction_plan": faction_plan,
        "group_plan": group_plan,
    }

    if state["graph"] is not None:
        if state["signature"] != signature:
            # An obsolete graph pins VRAM even when nothing can replay it.
            # Stop trying full-graph capture for this PPO update.
            _poca_release_full_cuda_graph(optimizer)
            optimizer._bees_full_cuda_graph_disabled = True
            _POCA_TIMING_STATE.graph_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_skips", 0)
            ) + 1
            _POCA_TIMING_STATE.graph_layout_skips = int(
                getattr(_POCA_TIMING_STATE, "graph_layout_skips", 0)
            ) + 1
            return None
        optimizer._bees_full_cuda_graph_managed = True
        copy_started = time.perf_counter()
        _poca_copy_full_cuda_graph_inputs(state["static"], live)
        _poca_record_timing(
            "cuda_graph_input_copy",
            time.perf_counter() - copy_started,
        )
        replay_started = time.perf_counter()
        state["graph"].replay()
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
        policy_loss, value_loss, baseline_loss = state["outputs"]
        return {
            "Losses/Policy Loss": torch.abs(policy_loss).detach().clone(),
            "Losses/Value Loss": value_loss.detach().clone(),
            "Losses/Baseline Loss": baseline_loss.detach().clone(),
            "Policy/Learning Rate": decay_lr,
            "Policy/Epsilon": decay_eps,
            "Policy/Beta": decay_bet,
        }

    # Avoid pinning a large graph allocation when the current workload already
    # leaves too little physical VRAM headroom. Release only unused allocator
    # blocks first, then ask the CUDA driver for true physical free VRAM. On
    # Windows/WDDM, reserved virtual memory must not be added to driver-free
    # memory because it can exceed physical VRAM. Active tensors remain intact.
    # This is memory-based rather than ship-count based; any 1-64 workload
    # remains valid and falls back to eager PPO.
    device_index = current_obs[0].device.index
    if device_index is None:
        device_index = torch.cuda.current_device()
    device_index = int(device_index)
    # A repeated empty_cache() on each of 48 minibatches can force WDDM
    # allocator churn precisely when graph capture is already memory-limited.
    # Probe a fresh driver-free budget once per PPO update, then reuse it.
    if not getattr(optimizer, "_bees_graph_cache_trimmed", False):
        torch.cuda.empty_cache()
        optimizer._bees_graph_cache_trimmed = True
    free_bytes, _total_bytes = torch.cuda.mem_get_info(device_index)
    if int(free_bytes) < 768 * 1024 * 1024:
        _POCA_TIMING_STATE.graph_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_skips", 0)
        ) + 1
        _POCA_TIMING_STATE.graph_memory_skips = int(
            getattr(_POCA_TIMING_STATE, "graph_memory_skips", 0)
        ) + 1
        return None

    # Once a full graph has sufficient physical headroom, keep all its warmup
    # and capture steps on the same optimizer ownership path. Do not create
    # a separate Adam-only graph whose private pool would compete for VRAM.
    optimizer._bees_full_cuda_graph_managed = True

    # A full graph has to remain useful long enough to repay its capture
    # cost and pinned private pool. Observe the same bucketed layout twice
    # before warming it; eager steps continue meanwhile.
    if state["candidate_signature"] != signature:
        state["candidate_signature"] = signature
        state["candidate_hits"] = 1
        state["capture_warmed"] = False
        return None
    state["candidate_hits"] += 1

    # Do not synthesize zero gradients for inactive parameters. Doing so
    # would change Adam's momentum, step counters, and checkpoint lineage.
    _poca_prepare_cuda_capturable_adam(optimizer)

    static = live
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

    def graph_body(*, optimizer_step: bool):
        optimizer.zero_grad(set_to_none=False)
        # The padded faction indices are local to the actor's minibatch.
        # Never apply them to MA-POCA critic/baseline encodings, which may
        # invoke the same shared encoder with different row counts.
        faction_token = set_training_faction_graph_plan(
            static["faction_plan"]
        )
        try:
            run_out = poca_optimizer.policy.actor.get_stats(
                static["current_obs"],
                static["actions"],
                masks=static["act_masks"],
                memories=[],
                sequence_length=poca_optimizer.policy.sequence_length,
            )
        finally:
            reset_training_faction_graph_plan(faction_token)
        log_probs = run_out["log_probs"].flatten()
        entropy = run_out["entropy"]
        values, _ = poca_optimizer.critic.critic_pass(
            [static["current_obs"]] + static["groupmate_obs"],
            memories=[],
            sequence_length=poca_optimizer.policy.sequence_length,
        )
        baselines, _ = poca_optimizer.critic.baseline(
            static["current_obs"],
            (
                static["groupmate_obs"],
                static["groupmate_actions"],
            ),
            memories=[],
            sequence_length=poca_optimizer.policy.sequence_length,
        )
        baseline_loss = ModelUtils.trust_region_value_loss(
            baselines,
            static["old_baselines"],
            static["returns"],
            decay_eps,
            static["loss_masks"],
        )
        value_loss = ModelUtils.trust_region_value_loss(
            values,
            static["old_values"],
            static["returns"],
            decay_eps,
            static["loss_masks"],
        )
        policy_loss = ModelUtils.trust_region_policy_loss(
            static["advantages"],
            log_probs,
            static["old_log_probs"],
            static["loss_masks"],
            decay_eps,
        )
        loss = (
            policy_loss
            + 0.5 * (value_loss + 0.5 * baseline_loss)
            - decay_bet
            * ModelUtils.masked_mean(
                entropy,
                static["loss_masks"],
            )
        )
        loss.backward()
        if optimizer_step:
            optimizer.step()
        return policy_loss, value_loss, baseline_loss

    capture_started = time.perf_counter()
    try:
        _POCA_GROUP_BATCH_STATE.graph_plan = static["group_plan"]
        _POCA_GROUP_BATCH_STATE.encoded_cache = {}
        _POCA_GROUP_BATCH_STATE.dedup_plan = None
        _POLICY_DIMENSION_MASK_STATE.mask = static["dimension_mask"]
        _POLICY_DIMENSION_MASK_STATE.sample_weights = static[
            "sample_weights"
        ]

        capture_stream = state["capture_stream"]
        if not state["capture_warmed"]:
            # PyTorch warms graph workloads on the same side stream before
            # capture so cuBLAS/cuDNN/workspace initialization happens outside
            # cudaStreamBeginCapture. Do the exact graph-safe forward/backward
            # path once, but deliberately do not step Adam; the enclosing eager
            # PPO path will apply this minibatch's one real optimizer step.
            torch.cuda.synchronize()
            with torch.cuda.stream(capture_stream):
                graph_body(optimizer_step=False)
            capture_stream.synchronize()
            optimizer.zero_grad(set_to_none=False)
            state["capture_warmed"] = True
            _POCA_TIMING_STATE.graph_warmups = int(
                getattr(_POCA_TIMING_STATE, "graph_warmups", 0)
            ) + 1
            return None

        torch.cuda.synchronize()
        graph = torch.cuda.CUDAGraph()
        with torch.cuda.graph(
            graph,
            stream=capture_stream,
            capture_error_mode="thread_local",
        ):
            policy_loss, value_loss, baseline_loss = graph_body(
                optimizer_step=True
            )
    finally:
        _POCA_GROUP_BATCH_STATE.graph_plan = previous_group_plan
        _POCA_GROUP_BATCH_STATE.encoded_cache = previous_cache
        _POCA_GROUP_BATCH_STATE.dedup_plan = previous_dedup
        _POLICY_DIMENSION_MASK_STATE.mask = previous_dimension_mask
        _POLICY_DIMENSION_MASK_STATE.sample_weights = previous_sample_weights

    state["graph"] = graph
    state["signature"] = signature
    state["static"] = static
    state["outputs"] = (
        policy_loss,
        value_loss,
        baseline_loss,
    )
    state["grads"] = tuple(
        parameter.grad
        for parameter in trainable
    )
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
        "Policy/Learning Rate": decay_lr,
        "Policy/Epsilon": decay_eps,
        "Policy/Beta": decay_bet,
    }



def _native_poca_distributed_context():
    """The existing MA-POCA optimizer uses one rank per leased GPU."""
    from bees_native_poca_optimizer import native_poca_distributed_context

    return native_poca_distributed_context()


def _native_poca_global_loss_scales(poca_optimizer, denominators):
    """Use the true masked-loss denominators for the global PPO minibatch.

    Each rank computes a separately normalized actor/critic/entropy loss.
    Their active-action and inverse-group-size weights can differ even
    when the global minibatch has equally many rows per GPU. Averaging
    those locally normalized gradients without reweighting changes PPO.
    The stock reducer divides gradients by world_size, so scale each
    component by world_size * local_denominator / global_denominator.

    A single tiny packed collective covers all components. Keep these
    factors as device tensors: no CUDA->CPU synchronization in the PPO
    minibatch loop. Zero-weight shards contribute zero numerator.
    """
    from mlagents.torch_utils import torch

    sync_started = time.perf_counter()
    distributed = torch.distributed
    world_size = distributed.get_world_size()
    if any(value is None for value in denominators):
        raise RuntimeError("Native distributed MA-POCA loss lacks masked normalization evidence")
    parameters = [p for group in poca_optimizer.optimizer.param_groups
                  for p in group["params"] if p.requires_grad]
    if not parameters:
        raise RuntimeError("Native distributed learner has no trainable PPO parameters")
    device = parameters[0].device
    backend = distributed.get_backend()
    collective_device = torch.device("cpu") if backend == "gloo" else device
    local = torch.stack([
        value.detach().to(device=collective_device, dtype=torch.float32)
        for value in denominators
    ])
    global_denominators = local.clone()
    distributed.all_reduce(global_denominators, op=distributed.ReduceOp.SUM)
    factors = (
        world_size * torch.clamp(local, min=1.0) /
        torch.clamp(global_denominators, min=1.0)
    )
    if collective_device != device:
        factors = factors.to(device)
    poca_optimizer._bees_distributed_masked_loss_syncs = (
        getattr(poca_optimizer, "_bees_distributed_masked_loss_syncs", 0) + 1
    )
    # NCCL/RCCL operations are asynchronous. Record CPU submission and
    # staging time, never mislabel it as GPU synchronization wall time.
    poca_optimizer._bees_distributed_masked_loss_submission_seconds = (
        getattr(poca_optimizer, "_bees_distributed_masked_loss_submission_seconds", 0.0)
        + time.perf_counter() - sync_started
    )
    return factors.unbind()


def _native_poca_average_gradients(poca_optimizer):
    """Synchronize the stock actor and critic gradients before their one Adam step.

    The native sampler partitions each *global* MA-POCA minibatch across
    ranks, rather than duplicating the loss. Component gradients have
    already been scaled to the global masked-loss denominator above.
    An absent gradient participates
    as zero only if another rank actually trained that parameter; parameters
    unused by every rank remain grad=None, retaining original Adam state.
    A contiguous reduction per dtype avoids one NCCL collective per weight
    matrix. Model weights and checkpoint structure are unchanged.
    """
    from mlagents.torch_utils import torch

    distributed = torch.distributed
    if not distributed.is_available() or not distributed.is_initialized():
        return
    world_size = distributed.get_world_size()
    if world_size <= 1:
        return
    sync_started = time.perf_counter()
    optimizer = poca_optimizer.optimizer
    parameters = [
        parameter for group in optimizer.param_groups
        for parameter in group["params"] if parameter.requires_grad
    ]
    if not parameters or any(parameter.device.type != "cuda" for parameter in parameters):
        raise RuntimeError("Native distributed MA-POCA needs CUDA/ROCm actor and critic parameters")
    device = parameters[0].device
    if any(parameter.device != device for parameter in parameters):
        raise RuntimeError("Native distributed optimizer parameters span local devices")
    # All ranks have the same parameter order. The MAX reduction only
    # decides which parameters had a real backward contribution.
    backend = distributed.get_backend()
    # PyTorch's Windows distributed backend is Gloo. Reduce CPU tensors
    # there, while NCCL/RCCL keeps the same packed reductions entirely on
    # the selected GPU under Linux. The policy and Adam remain GPU-resident.
    collective_device = torch.device("cpu") if backend == "gloo" else device
    presence = torch.tensor(
        [int(parameter.grad is not None) for parameter in parameters],
        device=collective_device, dtype=torch.int32,
    )
    distributed.all_reduce(presence, op=distributed.ReduceOp.MAX)
    # Transfer presence to the host only once rather than triggering one
    # synchronization per weight matrix during GPU gradient scattering.
    active = presence.tolist()
    groups = {}
    for index, parameter in enumerate(parameters):
        if active[index]:
            groups.setdefault(parameter.dtype, []).append((index, parameter))
    for dtype, entries in groups.items():
        # Every rank reduces exactly the same ordered parameter shapes.
        flattened = torch.cat([
            (parameter.grad.detach() if parameter.grad is not None
             else torch.zeros_like(parameter)).reshape(-1)
            for _, parameter in entries
        ])
        reduced = flattened.to(collective_device)
        distributed.all_reduce(reduced, op=distributed.ReduceOp.SUM)
        if collective_device != device:
            reduced = reduced.to(device)
        reduced.mul_(1.0 / world_size)
        offset = 0
        for index, parameter in entries:
            count = parameter.numel()
            value = reduced[offset:offset + count].view_as(parameter)
            if parameter.grad is None:
                parameter.grad = value.clone()
            else:
                parameter.grad.copy_(value)
            offset += count
    poca_optimizer._bees_distributed_grad_syncs = (
        getattr(poca_optimizer, "_bees_distributed_grad_syncs", 0) + 1
    )
    # NCCL/RCCL operations are GPU-asynchronous. This is the host-side
    # submission/copy time; do not mislabel it as synchronized GPU wall time.
    poca_optimizer._bees_distributed_sync_submission_seconds = (
        getattr(poca_optimizer, "_bees_distributed_sync_submission_seconds", 0.0)
        + time.perf_counter() - sync_started
    )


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

    if getattr(optimizer, "_bees_full_cuda_graph_managed", False):
        _poca_prepare_cuda_capturable_adam(optimizer)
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
    signature = tuple(
        (
            id(parameter),
            int(parameter.data_ptr()),
            tuple(parameter.shape),
            str(parameter.dtype),
        )
        for parameter in parameters
    )
    learning_rates = tuple(
        float(group["lr"])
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
        with torch.no_grad():
            for parameter, buffer in zip(parameters, state["grad_buffers"]):
                buffer.copy_(parameter.grad)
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

    # Capture one real step with stable gradient inputs. Eager backward
    # uses fresh gradients each minibatch, preserving missing-gradient semantics.
    # If capture fails, propagate the error rather than double-stepping.
    capture_started = time.perf_counter()
    grad_buffers = [torch.empty_like(parameter.grad) for parameter in parameters]
    with torch.no_grad():
        for parameter, buffer in zip(parameters, grad_buffers):
            buffer.copy_(parameter.grad)
            parameter.grad = buffer
    torch.cuda.synchronize()
    graph = torch.cuda.CUDAGraph()
    with torch.cuda.graph(graph):
        optimizer.step()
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


def install_inactive_continuous_action_masking(
    *, trainer_hooks: bool = True,
) -> Optional[Callable]:
    """Install Bees policy kernels and optional legacy trainer integration."""

    from mlagents.trainers.torch_entities.action_model import ActionModel
    from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
    from mlagents.trainers.torch_entities.networks import Critic
    from mlagents.trainers.torch_entities.decoders import ValueHeads
    if trainer_hooks:
        from mlagents.trainers.torch_entities.utils import ModelUtils
        from mlagents.trainers.poca.optimizer_torch import TorchPOCAOptimizer
        from mlagents.trainers.ppo.optimizer_torch import TorchPPOOptimizer
        from mlagents.trainers.poca.trainer import POCATrainer
        from mlagents.trainers.torch_entities.components.bc.module import BCModule
    else:
        TorchPOCAOptimizer = None
        TorchPPOOptimizer = None

    global _ORIGINAL_ACTION_MODEL_FORWARD
    global _ORIGINAL_ACTION_MODEL_EVALUATE
    global _ORIGINAL_PPO_UPDATE
    global _ORIGINAL_POCA_UPDATE
    global _ORIGINAL_POCA_TRAJECTORY_VALUES
    global _ORIGINAL_POCA_UPDATE_POLICY
    global _ORIGINAL_POCA_ADVANCE
    global _ORIGINAL_POCA_SAVE_MODEL
    global _ORIGINAL_POCA_APPEND_UPDATE_BUFFER
    global _ORIGINAL_POCA_UPDATE_END_EPISODE_STATS
    global _ORIGINAL_MULTI_AGENT_FORWARD
    global _ORIGINAL_TRUST_REGION_POLICY_LOSS
    global _ORIGINAL_MASKED_MEAN
    global _ORIGINAL_BC_UPDATE_BATCH
    global _ORIGINAL_BC_LOSS
    global _NATIVE_POCA_UPDATE_POLICY
    global _NATIVE_POCA_OPTIMIZER_TYPE
    global _TRAINER_HOOKS_INSTALLED

    if _ORIGINAL_ACTION_MODEL_FORWARD is not None:
        if trainer_hooks != _TRAINER_HOOKS_INSTALLED:
            raise RuntimeError(
                "cannot change Bees PPO compatibility mode after installation"
            )
        return None

    original_forward = ActionModel.forward
    original_evaluate = ActionModel.evaluate
    if trainer_hooks:
        original_ppo_update = TorchPPOOptimizer.update
        original_poca_update = TorchPOCAOptimizer.update
        original_poca_trajectory_values = (
            TorchPOCAOptimizer.get_trajectory_and_baseline_value_estimates
        )
        original_poca_update_policy = POCATrainer._update_policy
        original_poca_advance = POCATrainer.advance
        original_poca_save_model = POCATrainer.save_model
        original_poca_append_update_buffer = POCATrainer._append_to_update_buffer
        original_poca_update_end_episode_stats = POCATrainer._update_end_episode_stats
        original_poca_process_trajectory = POCATrainer._process_trajectory
    else:
        original_ppo_update = None
        original_poca_update = None
        original_poca_trajectory_values = None
        original_poca_update_policy = None
        original_poca_advance = None
        original_poca_save_model = None
        original_poca_append_update_buffer = None
        original_poca_update_end_episode_stats = None
        original_poca_process_trajectory = None
    original_multi_agent_forward = MultiAgentNetworkBody.forward
    if trainer_hooks:
        original_policy_loss = ModelUtils.trust_region_policy_loss
        original_masked_mean = ModelUtils.masked_mean
        original_bc_update_batch = BCModule._update_batch
        original_bc_loss = BCModule._behavioral_cloning_loss
    else:
        original_policy_loss = None
        original_masked_mean = None
        original_bc_update_batch = None
        original_bc_loss = None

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
                        packed_plan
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
                        encoded = self.observation_encoder([source])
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

                    selected = []
                    for member, entry in zip(group_members, entries):
                        source = member[0]
                        selected.append(
                            source.index_select(0, entry["indices"])
                        )
                    merged = (
                        selected[0]
                        if len(selected) == 1
                        else torch.cat(selected, dim=0)
                    )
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

        if graph_plan is not None:
            dedup_plan = None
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

        if obs:
            obs_attn_mask = self._get_masks_from_nans(obs)
            encoded_obs = encode_members(
                obs,
                valid_rows[: len(obs)],
                (
                    group_dedup_mappings[: len(obs)]
                    if group_dedup_mappings is not None
                    else None
                ),
            )
            # Groupmate action flattening is a major small-kernel hotspot in
            # ML-Agents 1.1.0: AgentAction.to_flat() one-hots every branch for
            # every group position independently. Stack the group dimension first
            # so each discrete branch needs one one-hot kernel, not one per agent.
            encoded_tensor = torch.stack(encoded_obs, dim=1)
            continuous_actions = torch.stack(
                [action.continuous_tensor for action in actions],
                dim=1,
            )
            discrete_one_hot = []
            for branch_index, branch_size in enumerate(
                self.action_spec.discrete_branches
            ):
                branch_actions = torch.stack(
                    [
                        action.discrete_list[branch_index]
                        for action in actions
                    ],
                    dim=1,
                ).reshape(batch_size, len(actions))
                discrete_one_hot.append(
                    torch.nn.functional.one_hot(
                        branch_actions.long(),
                        int(branch_size),
                    ).to(dtype=continuous_actions.dtype)
                )
            flat_actions = torch.cat(
                [
                    continuous_actions,
                    torch.cat(discrete_one_hot, dim=2),
                ],
                dim=2,
            )
            f_inp = torch.cat(
                [encoded_tensor, flat_actions],
                dim=2,
            )
            self_attn_masks.append(obs_attn_mask)
            self_attn_inputs.append(self.obs_action_encoder(None, f_inp))

        if obs_only:
            obs_only_attn_mask = self._get_masks_from_nans(obs_only)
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
            encoded_obs_only = encode_members(
                obs_only,
                obs_only_valid_rows,
                obs_only_dedup_mappings,
            )
            g_inp = torch.stack(encoded_obs_only, dim=1)
            self_attn_masks.append(obs_only_attn_mask)
            self_attn_inputs.append(self.obs_encoder(None, g_inp))

        if not self_attn_inputs:
            return original_multi_agent_forward(
                self,
                obs_only,
                obs,
                actions,
                memories=memories,
                sequence_length=sequence_length,
            )

        encoded_entity = torch.cat(self_attn_inputs, dim=1)
        combined_mask = torch.cat(self_attn_masks, dim=1)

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
            and batch_size >= 64
        ):
            import numpy as np

            row_counts = np.ones((batch_size,), dtype=np.int32)
            for rows in valid_rows:
                row_counts[np.asarray(rows, dtype=np.int64)] += 1

            dense_width = int(encoded_entity.shape[1])
            bucket_rows = {}
            packed_slots = 0
            for row_index, count in enumerate(row_counts):
                count = max(1, min(int(count), dense_width))
                width = min(
                    dense_width,
                    max(4, ((count + 3) // 4) * 4),
                )
                bucket_rows.setdefault(width, []).append(row_index)
                packed_slots += width

            dense_slots = batch_size * dense_width
            if packed_slots * 4 <= dense_slots * 3:
                sparse_started = time.perf_counter()
                sparse_output = encoded_entity.new_zeros(
                    (batch_size, int(encoded_entity.shape[2]))
                )
                valid_mask = combined_mask < 0.5
                for width, cpu_rows in sorted(bucket_rows.items()):
                    rows = torch.as_tensor(
                        cpu_rows,
                        dtype=torch.long,
                        device=encoded_entity.device,
                    )
                    bucket_entities = encoded_entity.index_select(0, rows)
                    bucket_valid = valid_mask.index_select(0, rows)
                    bucket_counts = torch.as_tensor(
                        row_counts[np.asarray(cpu_rows, dtype=np.int64)],
                        dtype=torch.long,
                        device=encoded_entity.device,
                    )
                    ranks = torch.cumsum(
                        bucket_valid.to(dtype=torch.long),
                        dim=1,
                    ) - 1
                    active = torch.nonzero(
                        bucket_valid,
                        as_tuple=False,
                    )
                    active_ranks = ranks[
                        active[:, 0],
                        active[:, 1],
                    ]
                    selected = bucket_entities[
                        active[:, 0],
                        active[:, 1],
                    ]
                    packed = bucket_entities.new_zeros(
                        (
                            len(cpu_rows),
                            int(width),
                            int(bucket_entities.shape[2]),
                        )
                    ).index_put(
                        (active[:, 0], active_ranks),
                        selected,
                    )
                    packed_mask = (
                        torch.arange(
                            int(width),
                            device=encoded_entity.device,
                        ).unsqueeze(0)
                        >= bucket_counts.unsqueeze(1)
                    ).to(dtype=combined_mask.dtype)
                    bucket_output = self.self_attn(
                        packed,
                        [packed_mask],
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
            encoded_state = self.self_attn(
                encoded_entity,
                self_attn_masks,
            )

        flipped_masks = 1 - combined_mask
        num_agents = torch.sum(flipped_masks, dim=1, keepdim=True)
        freeze_max_agents = bool(
            getattr(_POCA_GROUP_BATCH_STATE, "freeze_max_agents", False)
        )
        if not freeze_max_agents:
            # Keep POCA's running maximum on-device in every mode. Tensor.item()
            # forces a host/device rendezvous for both the value and baseline
            # forwards on each PPO minibatch.
            with torch.no_grad():
                candidate = torch.max(num_agents).to(
                    dtype=self._current_max_agents.dtype,
                    device=self._current_max_agents.device,
                )
                self._current_max_agents.copy_(
                    torch.maximum(self._current_max_agents, candidate)
                )

        num_agents = num_agents * 2.0 / self._current_max_agents - 1
        encoding = self.linear_encoder(encoded_state)
        if self.use_lstm:
            encoding = encoding.reshape([-1, sequence_length, self.h_size])
            encoding, memories = self.lstm(encoding, memories)
            encoding = encoding.reshape([-1, self.m_size // 2])
        encoding = torch.cat([encoding, num_agents], dim=1)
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
        from mlagents.torch_utils import default_device, torch

        device = default_device()
        _POCA_ASYNC_UPDATE_STATE.buffer = frozen_buffer
        try:
            if getattr(device, "type", None) == "cuda":
                with torch.cuda.device(device), torch.device(device):
                    return trainer._update_policy()
            with torch.device(device):
                return trainer._update_policy()
        finally:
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
            trainer._bees_poca_inflight_update_buffer = None
            trainer._bees_poca_recycled_update_buffer = None
            trainer._bees_poca_staged_trajectories = deque()
            trainer._bees_poca_staged_experiences = 0

    def _native_poca_update_buffer_capacity(trainer):
        policy = getattr(trainer, "policy", None)
        if policy is None or policy.use_recurrent:
            # Recurrent POCA pads sequences independently of rollout size.
            # Keep its established path until that storage has a sequence-aware cap.
            return None
        horizon = int(getattr(trainer.trainer_settings, "time_horizon", 0))
        batch_bound = max(POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES, horizon)
        return int(trainer.hyperparameters.buffer_size) + batch_bound

    def compact_poca_append_update_buffer(self, trajectory_buffer):
        # ML-Agents' stock trajectory handler also runs at bookkeeping boundaries.
        if getattr(self.optimizer, "_bees_factorized_poca", False):
            _compact_factorized_poca_buffer_group_observations(trajectory_buffer)
        native_optimizer = _NATIVE_POCA_OPTIMIZER_TYPE
        if native_optimizer is not None and isinstance(self.optimizer, native_optimizer):
            from bees_native_poca_buffer import NativePocaBuffer, NativePocaField

            if not isinstance(self.update_buffer, NativePocaBuffer):
                native_buffer = NativePocaBuffer(
                    capacity=_native_poca_update_buffer_capacity(self),
                )
                for key in self.update_buffer:
                    native_buffer[key] = NativePocaField(self.update_buffer[key])
                native_buffer.last_brain_info = getattr(
                    self.update_buffer, "last_brain_info", None
                )
                native_buffer.last_take_action_outputs = getattr(
                    self.update_buffer, "last_take_action_outputs", None
                )
                self.update_buffer = native_buffer
        return original_poca_append_update_buffer(self, trajectory_buffer)

    def release_completed_poca_rewards(self, agent_id, optimizer):
        original_poca_update_end_episode_stats(self, agent_id, optimizer)
        for rewards in self.collected_rewards.values():
            rewards.pop(agent_id, None)

    def _stage_poca_trajectories(trainer):
        from mlagents.trainers.agent_processor import AgentManagerQueue

        if getattr(trainer, "_bees_poca_staged_trajectories", None) is None:
            from collections import deque

            trainer._bees_poca_staged_trajectories = deque()
            trainer._bees_poca_staged_experiences = 0
        staged = trainer._bees_poca_staged_trajectories
        staged_experiences = int(trainer._bees_poca_staged_experiences)
        # One complete next PPO buffer is enough to keep the learner continuously
        # busy when the in-flight update finishes.  Holding a second full buffer here
        # duplicated several GiB of 7,743-float focal/group observations and eventually
        # forced the optimizer's packed group cache onto the slower ragged path.
        staging_limit = (
            int(trainer.hyperparameters.buffer_size)
            + POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
        )
        queried = False
        for trajectory_queue in trainer.trajectory_queues:
            queue_size = trajectory_queue.qsize()
            for _ in range(queue_size):
                # Count each trajectory's fixed wrapper/buffer overhead as
                # one staging unit so zero-step bookkeeping records cannot
                # bypass the experience-based memory bound.
                if staged_experiences + len(staged) >= staging_limit:
                    break
                try:
                    trajectory = trajectory_queue.get_nowait()
                except AgentManagerQueue.Empty:
                    break
                queried = True
                # Empty bookkeeping trajectories are handled by ML-Agents'
                # original trajectory path during drain. They have no rows
                # to materialize, and NativePocaTrajectory.to_poca_buffer()
                # correctly rejects an empty experience sequence.
                buffer = trajectory.to_poca_buffer() if trajectory.step_count else None
                if buffer is not None and getattr(
                    trainer.optimizer, "_bees_factorized_poca", False
                ):
                    _compact_factorized_poca_buffer_group_observations(buffer)
                staged.append((trajectory, buffer))
                staged_experiences += trajectory.step_count
        trainer._bees_poca_staged_experiences = staged_experiences
        return queried

    def _drain_prepared_poca_trajectories(trainer):
        staged = trainer._bees_poca_staged_trajectories
        pending = []
        pending_experiences = 0

        def next_bookkeeping_boundary():
            next_summary = trainer._next_summary_step
            if next_summary == 0:
                next_summary = trainer._get_next_interval_step(
                    trainer.summary_freq
                )
            next_save = trainer._next_save_step
            if next_save == 0:
                next_save = trainer._get_next_interval_step(
                    trainer.checkpoint_interval
                )
            candidates = [
                step
                for step in (next_summary, next_save)
                if step > trainer.get_step
            ]
            return min(candidates) if candidates else None

        def remove_staged():
            trajectory, buffer = staged.popleft()
            trainer._bees_poca_staged_experiences = max(
                0,
                int(trainer._bees_poca_staged_experiences)
                - trajectory.step_count,
            )
            return trajectory, buffer

        def flush_pending():
            nonlocal pending
            nonlocal pending_experiences
            if not pending:
                return
            _process_prepared_poca_trajectory_batch(
                trainer,
                [record[0] for record in pending],
                [record[1] for record in pending],
            )
            pending = []
            pending_experiences = 0

        while staged and not trainer._is_ready_update():
            trajectory, buffer = staged[0]
            trajectory_experiences = trajectory.step_count
            boundary = next_bookkeeping_boundary()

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

            trajectory, buffer = remove_staged()
            if (
                not pending
                and boundary is not None
                and trainer.get_step != 0
                and trainer.get_step + trajectory_experiences >= boundary
            ):
                original_poca_process_trajectory(trainer, trajectory)
                continue

            if not trajectory.step_count:
                flush_pending()
                original_poca_process_trajectory(trainer, trajectory)
                continue

            if (
                pending
                and pending_experiences + trajectory_experiences
                > POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES
            ):
                flush_pending()

            trajectory.release_step_storage()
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
        released_buffer = getattr(
            trainer, "_bees_poca_inflight_update_buffer", None,
        )
        trainer._bees_poca_inflight_update_buffer = None
        if released_buffer is not None and released_buffer.num_experiences == 0:
            trainer._bees_poca_recycled_update_buffer = released_buffer
        if updated:
            for policy_queue in trainer.policy_queues:
                policy_queue.put(
                    trainer.get_policy(policy_queue.behavior_id)
                )
        print(
            "[Bees PPO pipeline] async update complete "
            f"staged_experiences={int(trainer._bees_poca_staged_experiences)}",
            flush=True,
        )
        return True

    def _start_poca_async_update(trainer):
        from bees_native_poca_buffer import NativePocaBuffer

        _ensure_poca_pipeline_state(trainer)
        if trainer._bees_poca_update_future is not None:
            return False
        frozen_buffer = trainer.update_buffer
        frozen_experiences = int(frozen_buffer.num_experiences)
        next_buffer = getattr(
            trainer, "_bees_poca_recycled_update_buffer", None,
        )
        if next_buffer is None:
            next_buffer = NativePocaBuffer(
                capacity=_native_poca_update_buffer_capacity(trainer),
            )
        elif next_buffer.num_experiences:
            raise RuntimeError("recycled native POCA update buffer is not empty")
        trainer._bees_poca_recycled_update_buffer = None
        trainer._bees_poca_inflight_update_buffer = frozen_buffer
        trainer.update_buffer = next_buffer
        # Stock POCA clears this at update start. No trajectory completion occurs while
        # the async optimizer owns the model, so clearing here preserves that boundary.
        trainer.cumulative_returns_since_policy_update.clear()
        future = trainer._bees_poca_update_executor.submit(
            _run_poca_async_update,
            trainer,
            frozen_buffer,
        )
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
            _finish_poca_async_update(self)
        else:
            if getattr(self, "_bees_poca_staged_trajectories", None) is None:
                from collections import deque

                self._bees_poca_staged_trajectories = deque()
                self._bees_poca_staged_experiences = 0

        queried = False
        with hierarchical_timer("process_trajectory"):
            queried = _stage_poca_trajectories(self)

            # The optimizer owns the policy/critic while it updates a frozen buffer.
            # Keep doing CPU-only trajectory materialization, but do not mutate
            # normalization, stats, checkpoints, or model state until it finishes.
            if getattr(self, "_bees_poca_update_future", None) is not None:
                if self.threaded and not queried:
                    time.sleep(0.0001)
                return

            _drain_prepared_poca_trajectories(self)

        if self.should_still_train and self._is_ready_update():
            # PyTorch's profiler is deliberately kept on ML-Agents' original trainer
            # thread. The normal asynchronous PPO worker has its own CUDA/default-device
            # context and remains the steady-state path after this one diagnostic update.
            if self.threaded and _poca_profile_pending():
                print(
                    "[Bees PPO profile] running one synchronous profiled update "
                    "before resuming async PPO",
                    flush=True,
                )
                with hierarchical_timer("_update_policy"):
                    if self._update_policy():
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
            time.sleep(0.0001)


    def pipelined_poca_save_model(self):
        """Finish any in-flight optimizer update before writing its checkpoint."""
        if getattr(self, "_bees_poca_update_future", None) is not None:
            started = time.perf_counter()
            print(
                "[Bees checkpoint] waiting for in-flight PPO optimizer update.",
                flush=True,
            )
            self._bees_poca_update_future.result()
            deadline = getattr(self, "_bees_poca_update_deadline", None)
            if deadline is not None:
                deadline.cancel()
                self._bees_poca_update_deadline = None
            self._bees_poca_update_future = None
            print(
                f"[Bees checkpoint] PPO optimizer finished in "
                f"{time.perf_counter() - started:.3f}s.",
                flush=True,
            )
        executor = getattr(self, "_bees_poca_update_executor", None)
        if executor is not None:
            executor.shutdown(wait=True)
            self._bees_poca_update_executor = None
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
        if _POCA_OPTIMIZATIONS.cuda_graphs:
            return "cuda-graphs-enabled"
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

        import numpy as np
        from collections import defaultdict

        async_buffer = _poca_async_update_buffer()
        update_buffer = self.update_buffer if async_buffer is None else async_buffer
        buffer_length = update_buffer.num_experiences
        if async_buffer is None:
            self.cumulative_returns_since_policy_update.clear()

        fused_adam = configure_fused_cuda_adam(self.optimizer)
        if fused_adam not in ("enabled", "already-enabled"):
            print(
                "[Bees PPO kernel] fused CUDA Adam inactive "
                f"reason={fused_adam}",
                flush=True,
            )

        # The Bees learner installs the stock MA-POCA critic. The retired
        # factorized-critic experiment must never silently change PPO semantics.
        if getattr(self.optimizer, "_bees_factorized_poca", False):
            raise RuntimeError("Retired factorized MA-POCA critic is not supported")
        factorized_poca = False
        group_observation_width = BEES_OBSERVATION_SIZE

        batch_size = (
            self.hyperparameters.batch_size
            - self.hyperparameters.batch_size % self.policy.sequence_length
        )
        batch_size = max(batch_size, self.policy.sequence_length)
        native_rank, native_workers = _native_poca_distributed_context()
        if (batch_size % native_workers != 0 or
                batch_size // native_workers < self.policy.sequence_length):
            raise ValueError(
                "Global native PPO minibatch cannot be divided among GPU learners"
            )
        shard_batch_size = batch_size // native_workers
        update_started = time.perf_counter()
        diagnostics_enabled = _POCA_OPTIMIZATIONS.diagnostics_enabled
        _POCA_TIMING_STATE.timing_totals = {} if diagnostics_enabled else None
        _POCA_TIMING_STATE.timing_counts = {} if diagnostics_enabled else None
        _POCA_TIMING_STATE.timing_samples = {} if diagnostics_enabled else None
        _POCA_TIMING_STATE.cuda_events = [] if diagnostics_enabled else None
        _POCA_TIMING_STATE.last_update_execution_metrics = None
        _POCA_UPDATE_CACHE_STATE.cache_fallback_reason = None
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
        self.optimizer.optimizer._bees_full_cuda_graph_disabled = False
        self.optimizer.optimizer._bees_graph_cache_trimmed = False
        _POCA_TIMING_STATE.parallel_streams = ()
        _POCA_TIMING_STATE.dedup_input_rows = 0
        _POCA_TIMING_STATE.dedup_unique_rows = 0

        materialize_started = time.perf_counter()
        with learner_stage("ppo.materialize"):
            tensor_cache = _build_poca_update_tensor_cache(
                self.optimizer,
                update_buffer,
            )
        cache_built_at = time.perf_counter()
        normalization_started = time.perf_counter()
        with learner_stage("ppo.advantage_normalization"):
            if tensor_cache is None:
                # Preserve the low-memory minibatch path, which reads from
                # the source buffer after tensor-cache construction declines.
                _normalize_poca_advantages(self.policy, update_buffer)
            else:
                # The source rows are released after caching. Normalize the
                # CPU tensor in place instead of materializing and rewriting
                # a second update-sized NumPy field before the cache copy.
                _normalize_poca_advantages(
                    self.policy,
                    update_buffer,
                    cached_advantages=tensor_cache["advantages"].numpy(),
                    groupmate_counts=tensor_cache["groupmate_counts"],
                    loss_masks=tensor_cache["loss_masks"].numpy(),
                )
        normalization_finished = time.perf_counter()
        _poca_record_timing(
            "advantage_normalization",
            normalization_finished - normalization_started,
        )
        if factorized_poca and tensor_cache is None:
            raise RuntimeError(
                "Bees factorized POCA requires the cached feed-forward "
                "minibatch path; refusing to fall back to full group observations."
            )
        # The cached optimizer will not read these source rows again. Release
        # them before optional GPU promotion so source, CPU cache, and GPU cache
        # do not all remain live through the transfer peak.
        source_fields_released = _poca_release_cached_update_buffer_fields(
            update_buffer,
            tensor_cache,
        )
        materialize_seconds = (
            cache_built_at - materialize_started
            + time.perf_counter() - normalization_finished
        )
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

        with learner_stage("ppo.device_cache_promotion"):
            tensor_cache, device_cache = _promote_poca_update_tensor_cache(
                tensor_cache
            )
        device_cache["source_fields_released"] = source_fields_released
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
        cpu_preparer = (
            _PocaCpuMinibatchPreparer(tensor_cache)
            if tensor_cache is not None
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
                f"cpu_prepare_affinity_cpus={cpu_preparer.effective_cpus if cpu_preparer is not None and cpu_preparer.enabled else 0} "
                f"cpu_prepare_torch_threads={cpu_preparer.torch_threads if cpu_preparer is not None and cpu_preparer.enabled else 0} "
                f"cpu_prepare_budget={cpu_preparer.cpu_budget if cpu_preparer is not None and cpu_preparer.enabled else 0} "
                f"cpu_prepare_mode={('full' if cpu_preparer.full_minibatch else 'group-only') if cpu_preparer is not None and cpu_preparer.enabled else 'off'} "
                f"critic_baseline_overlap={'on' if _POCA_OPTIMIZATIONS.critic_baseline_overlap else 'off'} "
                f"cuda_graphs={'on' if _POCA_OPTIMIZATIONS.cuda_graphs else 'off'} "
                f"tensor_cache={'on' if tensor_cache is not None else 'off'} "
                f"cache_storage={device_cache['storage']} "
                f"source_buffer_fields_released={device_cache.get('source_fields_released', 0)} "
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
        hardware_profiler = (
            _PocaUpdateHardwareProfiler().start()
            if diagnostics_enabled else None
        )
        operator_profiler = _start_poca_one_update_profile()
        hardware_started = time.perf_counter() if diagnostics_enabled else 0.0
        hardware_summary = {}
        if tensor_cache is None and not update_buffer.check_length(
            list(update_buffer)
        ):
            raise ValueError(
                "native PPO cannot shuffle fields with unequal lengths"
            )
        fallback_order = (
            np.arange(buffer_length, dtype=np.int64)
            if tensor_cache is None else None
        )
        indexed_minibatch = None
        if tensor_cache is None:
            from bees_native_poca_buffer import NativePocaBuffer

            indexed_minibatch = NativePocaBuffer()
        epoch_num_batches = buffer_length // batch_size
        # This immutable offset schedule is identical for every epoch. A
        # range supports the length and indexed lookups used by prefetch
        # without allocating a Python integer list on each pass.
        offsets = range(
            native_rank * shard_batch_size,
            epoch_num_batches * batch_size,
            batch_size,
        )
        try:
            for _epoch_index in range(num_epoch):
                if native_workers > 1:
                    if _NATIVE_DISTRIBUTED_SHUFFLE_SEED is None:
                        raise RuntimeError("native GPU learner lacks a pinned global permutation seed")
                    # Actor/critic work on different data shards may
                    # advance rank-local RNGs independently. Re-seed the
                    # stock MA-POCA shuffle at each epoch boundary to
                    # guarantee a globally disjoint sample partition.
                    import random
                    epoch_seed = (
                        _NATIVE_DISTRIBUTED_SHUFFLE_SEED + _epoch_index
                    ) & 0xffffffff
                    np.random.seed(epoch_seed)
                    random.seed(epoch_seed)
                _POCA_UPDATE_CACHE_STATE.actor_update = True
                current_batch_size = shard_batch_size
                current_n_sequences = max(
                    int(
                        current_batch_size
                        / self.policy.sequence_length
                    ),
                    1,
                )
                # Keep the source buffer in place in both the tensor-cache
                # and fallback paths. The same permutation drives minibatch
                # selection, avoiding a full-field Python-list reorder when
                # tensor caching is unavailable.
                if tensor_cache is None:
                    np.random.shuffle(fallback_order)
                    epoch_order = fallback_order
                else:
                    epoch_order = np.arange(buffer_length, dtype=np.int64)
                    np.random.shuffle(epoch_order)

                # Both learners use the same shuffled global row order and
                # disjoint contiguous slices of each global PPO minibatch.
                # No sample is trained twice within an epoch.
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
                    minibatch_started = (
                        time.perf_counter() if diagnostics_enabled else None
                    )
                    if tensor_cache is None:
                        minibatch = update_buffer.fill_indexed_mini_batch(
                            indexed_minibatch,
                            epoch_order[i : i + current_batch_size],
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

                    reward_started = (
                        time.perf_counter() if diagnostics_enabled else None
                    )
                    if tensor_cache is None:
                        reward_stats = self.optimizer.update_reward_signals(
                            minibatch
                        )
                    else:
                        # The cache is enabled only for extrinsic reward, whose
                        # update() is a no-op. Non-extrinsic providers use the
                        # stock AgentBuffer path above.
                        reward_stats = {}
                    if reward_started is not None:
                        _poca_record_timing(
                            "reward_signals",
                            time.perf_counter() - reward_started,
                        )
                    update_stats.update(reward_stats)
                    if minibatch_started is not None:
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
            if cpu_preparer is not None:
                cpu_preparer.close()
            if prefetcher is not None:
                prefetcher.close()
            _POCA_UPDATE_CACHE_STATE.cache = None
            _POCA_UPDATE_CACHE_STATE.indices = None
            _POCA_UPDATE_CACHE_STATE.minibatch = None
            _POCA_UPDATE_CACHE_STATE.actor_update = True

        _poca_flush_cuda_timings()
        if not diagnostics_enabled:
            # Preserve the pre-existing update-completion barrier when CUDA timing
            # events are disabled. The async PPO future publishes policy weights
            # to the main trainer thread only after this update returns.
            from mlagents.torch_utils import default_device, torch

            if getattr(default_device(), "type", None) == "cuda":
                torch.cuda.synchronize()
        _poca_release_full_cuda_graph(
            getattr(self.optimizer, "optimizer", None)
        )
        update_seconds = time.perf_counter() - update_started
        _record_poca_update_busy_seconds(update_seconds)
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
                f"source_buffer_fields_released={device_cache.get('source_fields_released', 0)} "
                "diagnostics=off",
                flush=True,
            )

        # The native optimizer subprocess reports its checkpoint only
        # AFTER update_policy() returns. Preserve small, device-free
        # execution evidence before resetting per-update counters.
        _POCA_TIMING_STATE.last_update_execution_metrics = {
            name: int(getattr(_POCA_TIMING_STATE, name, 0))
            for name in (
                "graph_warmups", "graph_captures", "graph_replays",
                "graph_skips", "graph_memory_skips", "graph_layout_skips",
                "graph_full_captures", "graph_full_replays",
                "graph_adam_captures", "graph_adam_replays")
        }
        _POCA_TIMING_STATE.last_update_execution_metrics.update({
            "completed_minibatches": int(completed_minibatches),
            "tensor_cache_fallback_reason": getattr(
                _POCA_UPDATE_CACHE_STATE, "cache_fallback_reason", None,
            ),
            # These are actual completed update observations, not guessed
            # GPU utilization or hypothetical speedup multipliers.
            "update_wall_seconds": float(update_seconds),
            "minibatches_per_wall_second": (
                float(completed_minibatches / update_seconds)
                if update_seconds > 0 else 0.0
            ),
            "cpu_prepare_workers": int(
                cpu_preparer.workers if cpu_preparer is not None and
                cpu_preparer.enabled else 0
            ),
            "cpu_prepare_affinity_cpus": int(
                cpu_preparer.effective_cpus if cpu_preparer is not None and
                cpu_preparer.enabled else 0
            ),
            "cpu_prepare_torch_threads": int(
                cpu_preparer.torch_threads if cpu_preparer is not None and
                cpu_preparer.enabled else 0
            ),
            "cpu_prepare_cpu_budget": int(
                cpu_preparer.cpu_budget if cpu_preparer is not None and
                cpu_preparer.enabled else 0
            ),
            "cpu_prepare_mode": (
                "full" if cpu_preparer is not None and cpu_preparer.enabled
                and cpu_preparer.full_minibatch else
                "group-only" if cpu_preparer is not None and
                cpu_preparer.enabled else "off"
            ),
            "tensor_cache_storage": str(device_cache.get("storage", "off")),
            "tensor_cache_bytes": int(device_cache.get("bytes", 0)),
            "source_buffer_fields_released": int(
                device_cache.get("source_fields_released", 0)
            ),
            "group_cache_storage": str(device_cache.get("group_storage", "off")),
            "group_cache_bytes": int(device_cache.get("group_bytes", 0)),
        })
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

        stats_reporter = getattr(self, "_stats_reporter", None)
        if stats_reporter is not None:
            for stat, stat_list in batch_update_stats.items():
                if stat_list and hasattr(stat_list[0], "detach"):
                    from mlagents.torch_utils import torch

                    stat_value = float(
                        torch.stack([value.detach() for value in stat_list])
                        .mean()
                        .cpu()
                        .item()
                    )
                else:
                    stat_value = np.mean(stat_list)
                stats_reporter.add_stat(stat, stat_value)

        if self.optimizer.bc_module:
            update_stats = self.optimizer.bc_module.update()
            for stat, val in update_stats.items():
                self._stats_reporter.add_stat(stat, val)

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

        update_buffer.reset_agent()
        return True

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
        if tensor.ndim == 0:
            weighted = tensor * masks
            denominator = (torch.ones_like(tensor) * masks).float().sum()
        else:
            reverse_dims = tuple(range(tensor.ndim - 1, -1, -1))
            permuted = tensor.permute(*reverse_dims)
            weighted = permuted * masks
            denominator = (
                torch.ones_like(permuted) * masks
            ).float().sum()
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = denominator.detach()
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
        from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey

        if isinstance(batch, NativePocaBuffer):
            action_mask_key = NativePocaFieldKey.ACTION_MASK
            discrete_action_key = NativePocaFieldKey.DISCRETE_ACTION
        else:
            from mlagents.trainers.buffer import BufferKey

            action_mask_key = BufferKey.ACTION_MASK
            discrete_action_key = BufferKey.DISCRETE_ACTION
        if isinstance(batch, NativePocaBuffer):
            from bees_native_poca_optimizer import native_poca_tensor

            device = next(optimizer.policy.actor.parameters()).device
            tensorize = lambda field, dtype=None: native_poca_tensor(
                field, device=device, dtype=dtype,
            )
        else:
            tensorize = ModelUtils.list_to_tensor
        action_masks = tensorize(batch[action_mask_key])
        movement_activity = _bees_movement_activity(
            optimizer.policy,
            batch,
        )
        if movement_activity is not None:
            movement_activity = action_masks.new_tensor(movement_activity)
        discrete_actions = tensorize(batch[discrete_action_key])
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
            from mlagents.trainers.torch_entities.utils import (
                ModelUtils,
            )
            from bees_native_poca_optimizer import (
                native_poca_group_actions_from_buffer,
            )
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
                for obs in batch.observation_fields(n_obs)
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
            groupmate_actions = native_poca_group_actions_from_buffer(batch)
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

        from mlagents.torch_utils import torch
        from bees_native_poca_buffer import (
            NativePocaBuffer, NativePocaRewardKeyPrefix,
        )

        native_buffer = isinstance(batch, NativePocaBuffer)
        if native_buffer:
            from bees_native_poca_buffer import NativePocaFieldKey as FieldKey
            from bees_native_poca_optimizer import (
                native_poca_average_gradients,
                native_poca_global_loss_scales,
                native_poca_policy_loss,
                native_poca_tensor,
                native_poca_value_loss,
                native_poca_weighted_mean,
            )

            action_mask_key = FieldKey.ACTION_MASK
            memory_key = FieldKey.MEMORY
            critic_memory_key = FieldKey.CRITIC_MEMORY
            baseline_memory_key = FieldKey.BASELINE_MEMORY
            loss_mask_key = FieldKey.MASKS
            advantages_key = FieldKey.ADVANTAGES
            value_prefix = NativePocaRewardKeyPrefix.VALUE_ESTIMATES
            returns_prefix = NativePocaRewardKeyPrefix.RETURNS
            baselines_prefix = NativePocaRewardKeyPrefix.BASELINES
            tensor_device = next(self.policy.actor.parameters()).device
            tensorize = lambda field, dtype=None: native_poca_tensor(
                field, device=tensor_device, dtype=dtype,
            )
        else:
            from mlagents.trainers.buffer import BufferKey, RewardSignalUtil

            from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil

            action_mask_key = BufferKey.ACTION_MASK
            memory_key = BufferKey.MEMORY
            critic_memory_key = BufferKey.CRITIC_MEMORY
            baseline_memory_key = BufferKey.BASELINE_MEMORY
            loss_mask_key = BufferKey.MASKS
            advantages_key = BufferKey.ADVANTAGES
            tensorize = ModelUtils.list_to_tensor

        def value_loss(values, old_values, returns, epsilon, loss_masks):
            if not native_buffer:
                return ModelUtils.trust_region_value_loss(
                    values, old_values, returns, epsilon, loss_masks,
                )
            loss, denominator = native_poca_value_loss(
                values,
                old_values,
                returns,
                epsilon,
                loss_masks,
                sample_weights=getattr(
                    _POLICY_DIMENSION_MASK_STATE, "sample_weights", None,
                ),
            )
            _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = denominator
            return loss

        cached = getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None)
        actor_update = bool(
            getattr(_POCA_UPDATE_CACHE_STATE, "actor_update", True)
        )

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
                if native_buffer:
                    value_key = (value_prefix, name)
                    returns_key = (returns_prefix, name)
                    baseline_key = (baselines_prefix, name)
                else:
                    value_key = RewardSignalUtil.value_estimates_key(name)
                    returns_key = RewardSignalUtil.returns_key(name)
                    baseline_key = RewardSignalUtil.baseline_estimates_key(name)
                old_values[name] = tensorize(batch[value_key])
                returns[name] = tensorize(batch[returns_key])
                old_baseline_values[name] = tensorize(batch[baseline_key])
        else:
            returns = cached["returns"]
            old_values = cached["old_values"]
            old_baseline_values = cached["old_baselines"]
        _poca_record_timing("reward_tensors", time.perf_counter() - started)

        started = time.perf_counter()
        n_obs = len(self.policy.behavior_spec.observation_specs)
        if cached is None:
            current_obs = (
                batch.observation_fields(n_obs) if native_buffer else
                ObsUtil.from_buffer(batch, n_obs)
            )
            current_obs = [tensorize(obs) for obs in current_obs]
        else:
            current_obs = cached["current_obs"]
        _poca_record_timing("current_obs", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            groupmate_obs = (
                batch.group_observation_batches(n_obs) if native_buffer else
                GroupObsUtil.from_buffer(batch, n_obs)
            )
        else:
            groupmate_obs = cached["groupmate_obs"]
        _poca_record_timing("group_obs_padding", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            groupmate_obs = [
                [tensorize(obs) for obs in _groupmate_obs]
                for _groupmate_obs in groupmate_obs
            ]
        _poca_record_timing("group_obs_tensors", time.perf_counter() - started)

        started = time.perf_counter()
        act_masks = (
            tensorize(batch[action_mask_key])
            if cached is None
            else cached["action_masks"]
        )
        _poca_record_timing("action_masks", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            if native_buffer:
                from bees_native_poca_optimizer import (
                    native_poca_action_from_buffer,
                )

                actions = native_poca_action_from_buffer(batch)
            else:
                from mlagents.trainers.torch_entities.agent_action import AgentAction

                actions = AgentAction.from_buffer(batch)
        else:
            actions = cached["actions"]
        _poca_record_timing("current_actions", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            if native_buffer:
                from bees_native_poca_optimizer import (
                    native_poca_group_actions_from_buffer,
                )

                groupmate_actions = native_poca_group_actions_from_buffer(batch)
            else:
                from mlagents.trainers.torch_entities.agent_action import AgentAction

                groupmate_actions = AgentAction.group_from_buffer(batch)
        else:
            groupmate_actions = cached["groupmate_actions"]
        _poca_record_timing("group_actions", time.perf_counter() - started)

        started = time.perf_counter()
        if cached is None:
            memories = [
                tensorize(batch[memory_key][i])
                for i in range(
                    0,
                    len(batch[memory_key]),
                    self.policy.sequence_length,
                )
            ]
            if len(memories) > 0:
                memories = torch.stack(memories).unsqueeze(0)
            value_memories = [
                tensorize(batch[critic_memory_key][i])
                for i in range(
                    0,
                    len(batch[critic_memory_key]),
                    self.policy.sequence_length,
                )
            ]
            baseline_memories = [
                tensorize(batch[baseline_memory_key][i])
                for i in range(
                    0,
                    len(batch[baseline_memory_key]),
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
            if native_buffer:
                from bees_native_poca_optimizer import (
                    native_poca_log_probs_from_buffer,
                )

                old_log_probs = native_poca_log_probs_from_buffer(batch).flatten()
            else:
                from mlagents.trainers.torch_entities.action_log_probs import (
                    ActionLogProbs,
                )

                old_log_probs = ActionLogProbs.from_buffer(batch).flatten()
            loss_masks = tensorize(
                batch[loss_mask_key], dtype=torch.bool,
            )
            advantages = tensorize(batch[advantages_key])
        else:
            old_log_probs = cached["old_log_probs"]
            loss_masks = cached["loss_masks"]
            advantages = cached["advantages"]
        _poca_record_timing(
            "old_probs_masks",
            time.perf_counter() - started,
        )

        started = time.perf_counter()
        if native_buffer:
            for parameter_group in self.optimizer.param_groups:
                parameter_group["lr"] = decay_lr
        else:
            ModelUtils.update_learning_rate(self.optimizer, decay_lr)
        _poca_record_timing(
            "learning_rate",
            time.perf_counter() - started,
        )

        if (
            _native_poca_distributed_context()[1] == 1
            and actor_update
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
                _POCA_TIMING_STATE.parallel_streams = ()
                return graph_update

        parallel_forward = (
            _poca_parallel_forward(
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
            if actor_update
            else None
        )
        if parallel_forward is None:
            log_probs = None
            entropy = None
            if actor_update:
                started = time.perf_counter()
                cuda_timing = _poca_cuda_timing_begin("actor_get_stats")
                nvtx = _poca_nsight_begin("Bees:actor_forward")
                try:
                    run_out = self.policy.actor.get_stats(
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

        if log_probs is not None:
            log_probs = log_probs.flatten()

        started = time.perf_counter()
        distributed_update = _native_poca_distributed_context()[1] > 1
        if distributed_update:
            _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
        baseline_loss = value_loss(
            baselines,
            old_baseline_values,
            returns,
            decay_eps,
            loss_masks,
        )
        baseline_denominator = getattr(
            _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
        ) if distributed_update else None
        if distributed_update:
            _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
        value_loss_value = value_loss(
            values,
            old_values,
            returns,
            decay_eps,
            loss_masks,
        )
        value_denominator = getattr(
            _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
        ) if distributed_update else None
        if actor_update:
            if distributed_update:
                _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
            if native_buffer:
                dimension_mask = getattr(
                    _POLICY_DIMENSION_MASK_STATE, "mask", None,
                )
                sample_weights = getattr(
                    _POLICY_DIMENSION_MASK_STATE, "sample_weights", None,
                )
                policy_loss, policy_denominator = native_poca_policy_loss(
                    advantages,
                    log_probs,
                    old_log_probs,
                    loss_masks,
                    decay_eps,
                    dimension_mask=dimension_mask,
                    sample_weights=sample_weights,
                )
                _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = (
                    policy_denominator
                )
            else:
                policy_loss = ModelUtils.trust_region_policy_loss(
                    advantages,
                    log_probs,
                    old_log_probs,
                    loss_masks,
                    decay_eps,
                )
            policy_denominator = getattr(
                _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
            ) if distributed_update else None
            if distributed_update:
                _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
            if native_buffer:
                entropy_mean, entropy_denominator = native_poca_weighted_mean(
                    entropy,
                    loss_masks,
                    sample_weights=getattr(
                        _POLICY_DIMENSION_MASK_STATE, "sample_weights", None,
                    ),
                )
                _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = (
                    entropy_denominator
                )
            else:
                entropy_mean = ModelUtils.masked_mean(entropy, loss_masks)
            entropy_denominator = getattr(
                _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
            ) if distributed_update else None
        else:
            policy_loss = value_loss_value.detach().new_zeros(())
        if distributed_update:
            denominators = [baseline_denominator, value_denominator]
            if actor_update:
                denominators.extend([policy_denominator, entropy_denominator])
            factors = (
                native_poca_global_loss_scales(self, denominators)
                if native_buffer else
                _native_poca_global_loss_scales(self, denominators)
            )
            baseline_loss = baseline_loss * factors[0]
            value_loss_value = value_loss_value * factors[1]
            if actor_update:
                policy_loss = policy_loss * factors[2]
                entropy_mean = entropy_mean * factors[3]
        if actor_update:
            loss = (
                policy_loss
                + 0.5 * (value_loss_value + 0.5 * baseline_loss)
                - decay_bet * entropy_mean
            )
        else:
            loss = 0.5 * (value_loss_value + 0.5 * baseline_loss)
        _poca_record_timing("losses", time.perf_counter() - started)

        graph_eligible = bool(
            _native_poca_distributed_context()[1] == 1
            and actor_update
            and not getattr(self, "_bees_factorized_poca", False)
            and _poca_cuda_graph_minibatch_eligible(cached)
        )
        # Recompute participation for every eager minibatch. Reusing live
        # grad buffers here would turn formerly inactive parameters into
        # zero-gradient Adam updates when the computation graph changes.
        started = time.perf_counter()
        self.optimizer.zero_grad(set_to_none=True)
        _poca_record_timing("zero_grad", time.perf_counter() - started)

        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("backward")
        nvtx = _poca_nsight_begin("Bees:backward")
        try:
            loss.backward()
        finally:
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

        # Synchronous data-parallel MA-POCA: the shared actor and critic
        # backpropagate on each GPU's exclusive minibatch shard, then every
        # rank receives the same mean gradient before advancing Adam.
        if native_buffer:
            native_poca_average_gradients(self)
        else:
            _native_poca_average_gradients(self)

        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("optimizer_step")
        nvtx = _poca_nsight_begin("Bees:optimizer_step")
        try:
            _poca_optimizer_step(
                self.optimizer,
                graph_eligible=graph_eligible,
            )
        finally:
            _poca_nsight_end(nvtx)
        _poca_cuda_timing_end(cuda_timing)
        _poca_record_timing("optimizer_step", time.perf_counter() - started)
        _POCA_TIMING_STATE.parallel_streams = ()

        started = time.perf_counter()
        # These values are only reported after the PPO update. Keep the
        # detached scalars on-device so metric collection cannot synchronize
        # once per minibatch.
        policy_stat = torch.abs(policy_loss).detach()
        value_stat = value_loss_value.detach()
        baseline_stat = baseline_loss.detach()
        update_stats = {
            "Losses/Value Loss": value_stat,
            "Losses/Baseline Loss": baseline_stat,
            "Policy/Learning Rate": decay_lr,
            "Policy/Epsilon": decay_eps,
            "Policy/Beta": decay_bet,
        }
        if actor_update:
            update_stats["Losses/Policy Loss"] = policy_stat
        _poca_record_timing("stats", time.perf_counter() - started)
        return update_stats

    def masked_poca_update(self, batch, num_sequences):
        prepare_started = time.perf_counter()
        tensor_cache = getattr(_POCA_UPDATE_CACHE_STATE, "cache", None)
        indices = getattr(_POCA_UPDATE_CACHE_STATE, "indices", None)
        cached = getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None)

        if cached is None and tensor_cache is not None and indices is not None:
            transfer_started = time.perf_counter()
            cached = _select_poca_update_tensor_cache(
                tensor_cache,
                indices,
            )
            _POCA_UPDATE_CACHE_STATE.minibatch = cached
            _poca_record_timing(
                "cache_transfer",
                time.perf_counter() - transfer_started,
            )

        if cached is not None:
            groupmate_counts = cached["groupmate_counts"]
            communication_activity = _poca_communication_activity(
                groupmate_counts
            )
            action_masks = cached["action_masks"]
            communication_tensor = (
                None
                if communication_activity is None
                else action_masks.new_tensor(communication_activity)
            )
            dimension_mask = _build_bees_policy_dimension_mask(
                self.policy.behavior_spec.action_spec,
                action_masks,
                movement_activity=cached["movement_activity"],
                discrete_actions=cached["discrete_actions"],
                communication_activity=communication_tensor,
            )
            _POLICY_DIMENSION_MASK_STATE.mask = dimension_mask

            import numpy as np

            weights = 1.0 / np.maximum(
                np.asarray(groupmate_counts, dtype=np.float32) + 1.0,
                1.0,
            )
            _POLICY_DIMENSION_MASK_STATE.sample_weights = (
                action_masks.new_tensor(weights)
                * cached["loss_masks"].to(action_masks.dtype)
            )
            slot_limits = cached["slot_limits"]
        else:
            from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey

            loss_mask_key = (
                NativePocaFieldKey.MASKS
                if isinstance(batch, NativePocaBuffer) else BufferKey.MASKS
            )
            batch_size = len(batch[loss_mask_key])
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

        _POCA_GROUP_BATCH_STATE.valid_rows = (
            _poca_groupmate_valid_row_indices(groupmate_counts)
        )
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
        packed_entity_token = set_training_packed_entity_plan(
            None
            if cached is None
            else cached.get("packed_entity_plan")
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
    if trainer_hooks:
        TorchPPOOptimizer.update = masked_ppo_update
        TorchPOCAOptimizer.update = masked_poca_update
        TorchPOCAOptimizer.get_trajectory_and_baseline_value_estimates = (
            compact_poca_trajectory_values
        )
        POCATrainer._update_policy = weighted_poca_update_policy
    _NATIVE_POCA_UPDATE_POLICY = weighted_poca_update_policy

    from bees_native_poca_optimizer import (
        create_native_poca_critic_type,
        create_native_poca_optimizer_type,
    )

    native_critic_type = create_native_poca_critic_type(
        Critic, MultiAgentNetworkBody, ValueHeads,
    )
    _NATIVE_POCA_OPTIMIZER_TYPE = create_native_poca_optimizer_type(
        native_critic_type,
        masked_poca_update,
    )
    if trainer_hooks:
        POCATrainer.advance = batched_poca_advance
        POCATrainer.save_model = pipelined_poca_save_model
        POCATrainer._append_to_update_buffer = compact_poca_append_update_buffer
        POCATrainer._update_end_episode_stats = release_completed_poca_rewards
    MultiAgentNetworkBody.forward = optimized_multi_agent_forward
    if trainer_hooks:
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
    _ORIGINAL_POCA_UPDATE_END_EPISODE_STATS = original_poca_update_end_episode_stats
    _ORIGINAL_MULTI_AGENT_FORWARD = original_multi_agent_forward
    _ORIGINAL_TRUST_REGION_POLICY_LOSS = original_policy_loss
    _ORIGINAL_MASKED_MEAN = original_masked_mean
    _ORIGINAL_BC_UPDATE_BATCH = original_bc_update_batch
    _ORIGINAL_BC_LOSS = original_bc_loss
    _TRAINER_HOOKS_INSTALLED = trainer_hooks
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
    global _ORIGINAL_POCA_UPDATE_END_EPISODE_STATS
    global _ORIGINAL_MULTI_AGENT_FORWARD
    global _ORIGINAL_TRUST_REGION_POLICY_LOSS
    global _ORIGINAL_MASKED_MEAN
    global _ORIGINAL_BC_UPDATE_BATCH
    global _ORIGINAL_BC_LOSS
    global _NATIVE_POCA_UPDATE_POLICY
    global _NATIVE_POCA_OPTIMIZER_TYPE
    global _TRAINER_HOOKS_INSTALLED

    if _ORIGINAL_ACTION_MODEL_FORWARD is None:
        return

    from mlagents.trainers.torch_entities.action_model import ActionModel
    from mlagents.trainers.torch_entities.networks import MultiAgentNetworkBody
    if _TRAINER_HOOKS_INSTALLED:
        from mlagents.trainers.torch_entities.utils import ModelUtils
        from mlagents.trainers.poca.optimizer_torch import TorchPOCAOptimizer
        from mlagents.trainers.ppo.optimizer_torch import TorchPPOOptimizer
        from mlagents.trainers.poca.trainer import POCATrainer
        from mlagents.trainers.torch_entities.components.bc.module import BCModule

    ActionModel.forward = _ORIGINAL_ACTION_MODEL_FORWARD
    ActionModel.evaluate = _ORIGINAL_ACTION_MODEL_EVALUATE
    if _TRAINER_HOOKS_INSTALLED:
        TorchPPOOptimizer.update = _ORIGINAL_PPO_UPDATE
        TorchPOCAOptimizer.update = _ORIGINAL_POCA_UPDATE
        TorchPOCAOptimizer.get_trajectory_and_baseline_value_estimates = (
            _ORIGINAL_POCA_TRAJECTORY_VALUES
        )
    _NATIVE_POCA_UPDATE_POLICY = None
    _NATIVE_POCA_OPTIMIZER_TYPE = None
    if _TRAINER_HOOKS_INSTALLED:
        POCATrainer._update_policy = _ORIGINAL_POCA_UPDATE_POLICY
        POCATrainer.advance = _ORIGINAL_POCA_ADVANCE
        POCATrainer.save_model = _ORIGINAL_POCA_SAVE_MODEL
        POCATrainer._append_to_update_buffer = _ORIGINAL_POCA_APPEND_UPDATE_BUFFER
        POCATrainer._update_end_episode_stats = _ORIGINAL_POCA_UPDATE_END_EPISODE_STATS
    MultiAgentNetworkBody.forward = _ORIGINAL_MULTI_AGENT_FORWARD
    if _TRAINER_HOOKS_INSTALLED:
        ModelUtils.trust_region_policy_loss = staticmethod(
            _ORIGINAL_TRUST_REGION_POLICY_LOSS
        )
        ModelUtils.masked_mean = staticmethod(_ORIGINAL_MASKED_MEAN)
    if _TRAINER_HOOKS_INSTALLED:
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
    _ORIGINAL_POCA_UPDATE_END_EPISODE_STATS = None
    _ORIGINAL_MULTI_AGENT_FORWARD = None
    _ORIGINAL_TRUST_REGION_POLICY_LOSS = None
    _ORIGINAL_MASKED_MEAN = None
    _ORIGINAL_BC_UPDATE_BATCH = None
    _ORIGINAL_BC_LOSS = None
    _TRAINER_HOOKS_INSTALLED = False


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
    weapon-action masking. PPO beta is left entirely to ML-Agents' configured
    constant beta schedule so exploration pressure can be adjusted manually.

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
