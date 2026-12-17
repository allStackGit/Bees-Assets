"""Bees launcher for ML-Agents 1.1.0 training.

This launcher keeps the project's ML-Agents 1.1.0 training/checkpoint behavior
while applying Bees-specific performance and device fixes:

* CUDA-saved checkpoints are remapped to the selected --torch-device on load.
* --bees-torch-threads controls PyTorch intra-op CPU threads.
* --bees-batch-inference batches idle workers by exact behavior id, keeps full
  policy outputs in the trainer process, sends Unity only the environment action,
  and samples worker timer-tree IPC.
* --bees-cpu-inference keeps PPO/optimizer state on --torch-device while using a
  synchronized CPU actor replica for environment inference.
* Training results default to .results so Unity does not import checkpoints,
  logs, and exported networks; an explicit --results-dir still takes precedence.

All other arguments are passed unchanged to mlagents-learn.
"""

from __future__ import annotations

import _thread
import copy
import json
import logging
import os
import re
import shutil
from pathlib import Path
import signal
import sys
import threading
import time
import tempfile
import traceback
from typing import Dict, List, Optional, Sequence, Tuple


EXPECTED_MLAGENTS_VERSION = "1.1.0"
THREAD_FLAG = "--bees-torch-threads"
BATCH_INFERENCE_FLAG = "--bees-batch-inference"
CPU_INFERENCE_FLAG = "--bees-cpu-inference"
PPO_SYNC_CLEANUP_FLAG = "--bees-ppo-sync-cleanup"
PPO_STREAM_SHARDS_FLAG = "--bees-ppo-stream-shards"
PPO_PREFETCH_FLAG = "--bees-ppo-prefetch"
PPO_CRITIC_BASELINE_OVERLAP_FLAG = "--bees-ppo-critic-baseline-overlap"
PPO_CUDA_GRAPHS_FLAG = "--bees-ppo-cuda-graphs"
PPO_PROFILE_FLAG = "--bees-ppo-profile"
PPO_DIAGNOSTICS_FLAG = "--bees-ppo-diagnostics"
RESULTS_DIR_FLAG = "--results-dir"
DEFAULT_RESULTS_DIR = ".results"
WORKER_TIMER_SAMPLE_STEPS = 64
MANAGED_STOP_FILE_ENV = "BEES_TRAINING_STOP_FILE"
MODEL_SNAPSHOT_REQUEST_FILE_ENV = "BEES_TRAINING_MODEL_SNAPSHOT_REQUEST_FILE"
MODEL_SNAPSHOT_RESPONSE_FILE_ENV = "BEES_TRAINING_MODEL_SNAPSHOT_RESPONSE_FILE"
MANAGED_STOP_POLL_SECONDS = 0.25
MANAGED_LEARNER_PROGRESS_FILE_NAME = "learner-progress.json"
from bees_log_categories import LOG_CATEGORIES_ENV, LOG_CATEGORY_NAMES, parse_log_categories
MANAGED_LOG_DIR_ENV = "BEES_TRAINING_LOG_DIR"
LIVE_LEARNER_LOG_NAME = "learner-live.log"
LIVE_LEARNER_LOG_MAX_BYTES = 16 * 1024 * 1024
_ORIGINAL_MLAGENTS_WORKER = None

# Unity terminal marker values mirrored from RlOneVsOneAgent. They exist only to make stock
# ML-Agents GhostTrainer ELO follow the explicit battle outcome; the markers are removed before
# the wrapped PPO/POCA trainer receives each trajectory.
ELO_WIN_MARKER = 4096.0
ELO_DRAW_MARKER = 8192.0
ELO_LOSS_MARKER = -4096.0
ELO_MARKER_TOLERANCE = 512.0


def _decode_explicit_outcome_marker(reward: float):
    value = float(reward)
    for marker, result in (
        (ELO_DRAW_MARKER, 0.5),
        (ELO_WIN_MARKER, 1.0),
        (ELO_LOSS_MARKER, 0.0),
    ):
        if abs(value - marker) < ELO_MARKER_TOLERANCE:
            return result, value - marker
    return None, value


def _strip_explicit_outcome_marker(trajectory):
    """Remove a terminal rating marker before handing experience to POCA."""
    if not trajectory.steps:
        return None
    result, reward = _decode_explicit_outcome_marker(
        trajectory.steps[-1].group_reward
    )
    if result is not None:
        replace_terminal = getattr(trajectory, "replace_terminal_group_reward", None)
        if replace_terminal is not None:
            replace_terminal(reward)
        else:
            trajectory.steps[-1] = trajectory.steps[-1]._replace(group_reward=reward)
    return result


def _install_explicit_outcome_elo():
    from mlagents.trainers.ghost.trainer import GhostTrainer

    original = GhostTrainer._process_trajectory

    def process_trajectory_from_explicit_outcome(self, trajectory):
        explicit_result = _strip_explicit_outcome_marker(trajectory)
        if explicit_result is None:
            return original(self, trajectory)

        if (
            trajectory.done_reached
            and trajectory.all_group_dones_reached
            and not trajectory.interrupted
        ):
            change = self.controller.compute_elo_rating_changes(
                self.current_elo, explicit_result
            )
            self.change_current_elo(change)
            self._stats_reporter.add_stat("Self-play/ELO", self.current_elo)

    GhostTrainer._process_trajectory = process_trajectory_from_explicit_outcome
    return original


def _restore_explicit_outcome_elo(original) -> None:
    if original is None:
        return
    from mlagents.trainers.ghost.trainer import GhostTrainer

    GhostTrainer._process_trajectory = original



class _LiveLogSink:
    def __init__(self, path: Path) -> None:
        self.path = path
        self._lock = threading.Lock()
        self.restart_path = path.with_name("learner-restart.json")
        self.restart = {
            "schema_version": 1,
            "pid": os.getpid(),
            "run_id": os.environ.get("BEES_TRAINING_RUN_ID", "").strip(),
            "started_unix_seconds": time.time(),
            # Initial runs begin at zero. An actual checkpoint resume is
            # recorded from ML-Agents' authoritative resume log message.
            "resumed_step": 0,
        }
        try:
            _atomic_json(self.restart_path, self.restart)
        except OSError:
            pass

    def write(self, value: str) -> None:
        text = str(value)
        if not text:
            return
        encoded = text.encode("utf-8", errors="replace")
        resume_match = re.search(r"Resuming training from step\s+([\d,]+)", text)
        with self._lock:
            if resume_match is not None:
                step = int(resume_match.group(1).replace(",", ""))
                if step != self.restart["resumed_step"]:
                    self.restart["resumed_step"] = step
                    try:
                        _atomic_json(self.restart_path, self.restart)
                    except OSError:
                        pass
            try:
                self.path.parent.mkdir(parents=True, exist_ok=True)
                current = self.path.stat().st_size if self.path.is_file() else 0
                if current + len(encoded) > LIVE_LEARNER_LOG_MAX_BYTES:
                    self.path.write_text("", encoding="utf-8")
                with self.path.open("a", encoding="utf-8", errors="replace") as handle:
                    handle.write(text)
                    handle.flush()
            except OSError:
                pass



# Every learner console message belongs to a selectable output category.
# Unknown third-party/ML-Agents messages are placed in "other", not silently
# treated as always enabled. Errors, warnings and checkpoint resume identity
# remain visible even when their normal category is disabled.
def _classify_log_line(line: str) -> str:
    if line.startswith("[Bees learner sample]"):
        return "learner-samples"
    if line.startswith("[Bees learner stage]"):
        return "learner-stages"
    if line.startswith("[Bees WAN capacity]"):
        return "wan-capacity"
    if line.startswith("[Bees WAN pipeline]"):
        return "wan-pipeline"
    if line.startswith("[Bees WAN lag]"):
        return "wan-lag"
    if line.startswith((
        "[Bees WAN learner drain]", "[Bees WAN shared-memory drain]",
        "[Bees WAN IPC]",
    )):
        return "wan-pipeline"
    if line.startswith("[Bees WAN]"):
        return "wan-other"
    if line.startswith("[Bees continual]"):
        return "continual"
    if line.startswith(("[Bees PPO", "[Bees POCA", "[Bees ppo")):
        return "ppo"
    if line.startswith(("[Bees checkpoint]", "[Bees RL] Diagnostic model snapshot")):
        return "checkpoints"
    if line.startswith("[Bees distributed]"):
        return "distributed"
    if line.startswith(("[Bees RL]", "[INFO]", "[Bees training]", "[Bees continuous]")):
        return "training"
    return "other"


def _always_show_log_line(line: str, is_stderr: bool) -> bool:
    stripped = line.lstrip()
    # Preserve failure diagnostics regardless of logging preferences.
    if stripped.startswith(("[ERROR]", "[WARNING]", "[WARN]", "[CRITICAL]",
                            "[FATAL]", "Traceback ", "Error:", "Warning:", "error:")):
        return True
    if "Resuming training from step" in line:
        # _LiveLogSink uses this message to publish the authoritative restart step.
        return True
    if is_stderr and _classify_log_line(stripped) == "other":
        return True
    if stripped.startswith("[Bees ") and (
        " failed:" in stripped or " error:" in stripped or " warning:" in stripped
    ):
        return True
    return False


class _LiveLogTee:
    def __init__(self, primary, sink: Optional[_LiveLogSink], *, stderr: bool = False) -> None:
        self.primary = primary
        self.sink = sink
        self.stderr = stderr
        self.categories = parse_log_categories(os.environ.get(LOG_CATEGORIES_ENV, "all"))
        self._lock = threading.Lock()
        self._pending = ""
        self._previous_category = "other"

    def _emit_line(self, line: str) -> None:
        stripped = line.lstrip()
        # Indented lines inherit the preceding classification (for example an
        # ML-Agents multi-line status). Exceptions on stderr remain visible.
        category = (
            self._previous_category if line[:1].isspace() and stripped
            else _classify_log_line(stripped)
        )
        if stripped:
            self._previous_category = category
        if category in self.categories or _always_show_log_line(line, self.stderr):
            self.primary.write(line)
            if self.sink is not None:
                self.sink.write(line)

    def write(self, value):
        value = str(value)
        with self._lock:
            self._pending += value
            while "\n" in self._pending:
                line, self._pending = self._pending.split("\n", 1)
                self._emit_line(line + "\n")
        return len(value)

    def flush(self) -> None:
        with self._lock:
            if self._pending:
                self._emit_line(self._pending)
                self._pending = ""
            self.primary.flush()

    def __getattr__(self, name):
        return getattr(self.primary, name)


def _install_managed_live_log():
    root = os.environ.get(MANAGED_LOG_DIR_ENV, "").strip()
    selected = os.environ.get(LOG_CATEGORIES_ENV, "all").strip().lower()
    # Console categories must work without the optional managed learner log
    # destination; the log directory controls file persistence, not filtering.
    if not root and selected == "all":
        return None
    sink = (
        _LiveLogSink(Path(root).expanduser().resolve() / LIVE_LEARNER_LOG_NAME)
        if root else None
    )
    originals = (sys.stdout, sys.stderr)
    stdout_tee = _LiveLogTee(originals[0], sink)
    stderr_tee = _LiveLogTee(originals[1], sink, stderr=True)
    sys.stdout = stdout_tee
    sys.stderr = stderr_tee

    # Elastic-WAN wrappers import ML-Agents before this launcher runs, so some logging handlers
    # may already be bound to the original stderr/stdout objects. Rebind only those console
    # handlers; file handlers and other explicit destinations remain untouched.
    rebound = []
    seen_handlers = set()
    loggers = [logging.getLogger()]
    loggers.extend(
        value
        for value in logging.root.manager.loggerDict.values()
        if isinstance(value, logging.Logger)
    )
    for logger in loggers:
        for handler in logger.handlers:
            identity = id(handler)
            if identity in seen_handlers:
                continue
            seen_handlers.add(identity)
            stream = getattr(handler, "stream", None)
            replacement = None
            if stream is originals[0]:
                replacement = stdout_tee
            elif stream is originals[1]:
                replacement = stderr_tee
            if replacement is None or not hasattr(handler, "setStream"):
                continue
            try:
                handler.setStream(replacement)
                rebound.append((handler, stream))
            except (AttributeError, ValueError):
                continue
    return originals, rebound


def _restore_managed_live_log(state) -> None:
    if state is None:
        return
    originals, rebound = state
    for handler, stream in rebound:
        try:
            handler.setStream(stream)
        except (AttributeError, ValueError):
            pass
    sys.stdout, sys.stderr = originals


def _parse_positive_int(value: str, flag: str) -> int:
    try:
        parsed = int(value)
    except ValueError as exc:
        raise SystemExit(f"{flag} requires a positive whole number; got {value!r}.") from exc
    if parsed <= 0:
        raise SystemExit(f"{flag} requires a positive whole number; got {value!r}.")
    return parsed


def _extract_bees_options(
    argv: Sequence[str],
):
    trainer_args: List[str] = []
    torch_threads: Optional[int] = None
    batch_inference = False
    cpu_inference = False
    optimization_options = {
        "sync_cleanup": False,
        "stream_shards": 1,
        "minibatch_prefetch": False,
        "critic_baseline_overlap": False,
        # Native disposable qualification can select graphs without
        # altering the frozen trainer YAML or the user's PPO settings.
        "cuda_graphs": os.environ.get("BEES_LEARNER_CUDA_GRAPHS") == "1",
        "profile_once": False,
        "detailed_diagnostics": os.environ.get("BEES_LEARNER_PPO_DIAGNOSTICS") == "1",
    }
    boolean_flags = {
        PPO_SYNC_CLEANUP_FLAG: "sync_cleanup",
        PPO_PREFETCH_FLAG: "minibatch_prefetch",
        PPO_CRITIC_BASELINE_OVERLAP_FLAG: "critic_baseline_overlap",
        PPO_CUDA_GRAPHS_FLAG: "cuda_graphs",
        PPO_PROFILE_FLAG: "profile_once",
        PPO_DIAGNOSTICS_FLAG: "detailed_diagnostics",
    }
    index = 0

    while index < len(argv):
        argument = argv[index]
        if argument == THREAD_FLAG:
            if index + 1 >= len(argv) or argv[index + 1].startswith("--"):
                raise SystemExit(f"{THREAD_FLAG} requires a value.")
            torch_threads = _parse_positive_int(argv[index + 1], THREAD_FLAG)
            index += 2
            continue

        prefix = THREAD_FLAG + "="
        if argument.startswith(prefix):
            value = argument[len(prefix) :]
            if not value:
                raise SystemExit(f"{THREAD_FLAG} requires a value.")
            torch_threads = _parse_positive_int(value, THREAD_FLAG)
            index += 1
            continue

        if argument == BATCH_INFERENCE_FLAG:
            batch_inference = True
            index += 1
            continue

        if argument == CPU_INFERENCE_FLAG:
            cpu_inference = True
            index += 1
            continue

        matched_boolean = False
        for flag, key in boolean_flags.items():
            if argument == flag:
                optimization_options[key] = True
                index += 1
                matched_boolean = True
                break
            prefix = flag + "="
            if argument.startswith(prefix):
                raw = argument[len(prefix) :].strip().lower()
                if raw in ("1", "true", "on", "yes"):
                    optimization_options[key] = True
                elif raw in ("0", "false", "off", "no"):
                    optimization_options[key] = False
                else:
                    raise SystemExit(
                        f"{flag} must be true/false or on/off; got {raw!r}."
                    )
                index += 1
                matched_boolean = True
                break
        if matched_boolean:
            continue

        if argument == PPO_STREAM_SHARDS_FLAG:
            if index + 1 >= len(argv) or argv[index + 1].startswith("--"):
                raise SystemExit(f"{PPO_STREAM_SHARDS_FLAG} requires 1, 2, or 4.")
            raw_shards = argv[index + 1]
            index += 2
        elif argument.startswith(PPO_STREAM_SHARDS_FLAG + "="):
            raw_shards = argument.split("=", 1)[1]
            index += 1
        else:
            raw_shards = None
        if raw_shards is not None:
            try:
                shards = int(raw_shards)
            except ValueError as exc:
                raise SystemExit(
                    f"{PPO_STREAM_SHARDS_FLAG} requires 1, 2, or 4."
                ) from exc
            if shards not in (1, 2, 4):
                raise SystemExit(
                    f"{PPO_STREAM_SHARDS_FLAG} requires 1, 2, or 4; got {shards}."
                )
            optimization_options["stream_shards"] = shards
            continue

        trainer_args.append(argument)
        index += 1

    return (
        trainer_args,
        torch_threads,
        batch_inference,
        cpu_inference,
        optimization_options,
    )


def _ensure_results_dir(argv: Sequence[str]) -> List[str]:
    """Use Unity-ignored .results unless the caller explicitly chooses a path."""

    trainer_args = list(argv)
    if any(
        argument == RESULTS_DIR_FLAG
        or argument.startswith(RESULTS_DIR_FLAG + "=")
        for argument in trainer_args
    ):
        return trainer_args
    return [*trainer_args, f"{RESULTS_DIR_FLAG}={DEFAULT_RESULTS_DIR}"]


class _CpuInferenceActorCache:
    """CPU replicas of trainer-owned actors, synchronized only when state changes."""

    def __init__(self) -> None:
        self._entries = {}

    @staticmethod
    def _parameter_signature(actor):
        return tuple(
            (name, id(parameter), parameter._version)
            for name, parameter in actor.named_parameters()
        )

    @staticmethod
    def _buffer_signature(actor):
        return tuple(
            (name, id(buffer), buffer._version)
            for name, buffer in actor.named_buffers()
        )

    @staticmethod
    def _copy_parameters(source_actor, target_actor) -> None:
        from mlagents.torch_utils import torch

        target_parameters = dict(target_actor.named_parameters())
        with torch.no_grad():
            for name, source in source_actor.named_parameters():
                target_parameters[name].copy_(source.detach(), non_blocking=False)

    @staticmethod
    def _copy_buffers(source_actor, target_actor) -> None:
        from mlagents.torch_utils import torch

        target_buffers = dict(target_actor.named_buffers())
        with torch.no_grad():
            for name, source in source_actor.named_buffers():
                target_buffers[name].copy_(source.detach(), non_blocking=False)

    def get(self, behavior_name: str, policy):
        from mlagents.torch_utils import torch
        from mlagents_envs.timers import hierarchical_timer

        source_actor = policy.actor
        parameter_signature = self._parameter_signature(source_actor)
        buffer_signature = self._buffer_signature(source_actor)
        entry = self._entries.get(behavior_name)

        if entry is None or entry["source_actor"] is not source_actor:
            with hierarchical_timer("BeesCpuInference.create_replica"):
                replica = copy.deepcopy(source_actor)
                replica.to(torch.device("cpu"))
                replica.train(source_actor.training)
            entry = {
                "source_actor": source_actor,
                "replica": replica,
                "parameter_signature": parameter_signature,
                "buffer_signature": buffer_signature,
            }
            self._entries[behavior_name] = entry
            return replica

        replica = entry["replica"]
        replica.train(source_actor.training)

        if parameter_signature != entry["parameter_signature"]:
            with hierarchical_timer("BeesCpuInference.sync_parameters"):
                self._copy_parameters(source_actor, replica)
                self._copy_buffers(source_actor, replica)
            entry["parameter_signature"] = parameter_signature
            entry["buffer_signature"] = buffer_signature
        elif buffer_signature != entry["buffer_signature"]:
            with hierarchical_timer("BeesCpuInference.sync_buffers"):
                self._copy_buffers(source_actor, replica)
            entry["buffer_signature"] = buffer_signature

        return replica


class _WorkerTimerSampler:
    """Accumulate worker timers and transfer one tree every N environment steps."""

    def __init__(self, get_timer_root, reset_timers, sample_steps: int) -> None:
        self._get_timer_root = get_timer_root
        self._reset_timers = reset_timers
        self._sample_steps = sample_steps
        self._step_count = 0
        self._sample_due = False

    def get_timer_root(self):
        self._step_count += 1
        self._sample_due = self._step_count % self._sample_steps == 0
        if self._sample_due:
            return self._get_timer_root()
        return None

    def reset_timers(self) -> None:
        # The upstream worker calls reset_timers immediately after get_timer_root.
        # Keep accumulating unsampled steps so the sampled tree still represents
        # all worker work instead of under-reporting by the sampling factor.
        if self._sample_due:
            self._reset_timers()


def _bees_sampled_worker(*args, **kwargs) -> None:
    """Process target that reduces timer-tree IPC without changing Unity steps."""

    import mlagents.trainers.subprocess_env_manager as subprocess_env_manager

    global _ORIGINAL_MLAGENTS_WORKER
    original_worker = _ORIGINAL_MLAGENTS_WORKER or subprocess_env_manager.worker
    if original_worker is _bees_sampled_worker:
        raise RuntimeError("Unable to resolve the original ML-Agents worker entry point.")

    original_get_timer_root = subprocess_env_manager.get_timer_root
    original_reset_timers = subprocess_env_manager.reset_timers
    sampler = _WorkerTimerSampler(
        original_get_timer_root,
        original_reset_timers,
        WORKER_TIMER_SAMPLE_STEPS,
    )
    subprocess_env_manager.get_timer_root = sampler.get_timer_root
    subprocess_env_manager.reset_timers = sampler.reset_timers
    try:
        original_worker(*args, **kwargs)
    finally:
        subprocess_env_manager.get_timer_root = original_get_timer_root
        subprocess_env_manager.reset_timers = original_reset_timers


def _install_sampled_worker_timers():
    """Make newly created subprocess workers use sampled timer-tree transfer."""

    import mlagents.trainers.subprocess_env_manager as subprocess_env_manager

    global _ORIGINAL_MLAGENTS_WORKER
    original_worker = subprocess_env_manager.worker
    if original_worker is _bees_sampled_worker:
        return None
    if _ORIGINAL_MLAGENTS_WORKER is None:
        _ORIGINAL_MLAGENTS_WORKER = original_worker
    subprocess_env_manager.worker = _bees_sampled_worker
    return original_worker


def _install_batched_inference(cpu_inference: bool = False, stage_profiler=None):
    """Batch exact-behavior policy inference across all currently idle workers."""

    import numpy as np

    from mlagents.torch_utils import torch
    from mlagents.trainers.action_info import ActionInfo
    from mlagents.trainers.behavior_id_utils import get_global_agent_id
    from mlagents.trainers.policy.torch_policy import TorchPolicy
    from mlagents.trainers.subprocess_env_manager import (
        EnvironmentCommand,
        EnvironmentResponse,
        SubprocessEnvManager,
    )
    from mlagents_envs.exception import UnityCommunicationException
    from mlagents.trainers.torch_entities.utils import ModelUtils
    from mlagents_envs.base_env import ActionTuple, DecisionSteps, _ActionTupleBase
    from mlagents_envs.timers import hierarchical_timer

    original_queue_steps = SubprocessEnvManager._queue_steps
    if getattr(original_queue_steps, "_bees_batched_inference", False):
        configured_cpu_inference = bool(
            getattr(original_queue_steps, "_bees_cpu_inference", False)
        )
        if configured_cpu_inference != bool(cpu_inference):
            raise RuntimeError(
                "Bees batched inference is already installed with a different device mode."
            )
        # Actors reconnect within the same process. Keep the existing patch but
        # point its observations at the new session's profiler.
        original_queue_steps._bees_stage_profiler = stage_profiler
        return None
    cpu_actor_cache = _CpuInferenceActorCache() if cpu_inference else None
    cpu_device = torch.device("cpu")

    def concatenate_decision_steps(entries, action_spec):
        # Single-worker batches do not need to copy all observation and ID arrays.
        if len(entries) == 1:
            steps=entries[0][1]
            # Only a legacy local actor needs the dense vendor interface.
            from bees_lightweight_unity_communicator import _RetainedObservationBatch
            for i,obs in enumerate(steps.obs):
                if isinstance(obs,_RetainedObservationBatch):
                    steps.obs[i]=np.asarray(obs)
            return steps
        first_steps = entries[0][1]
        obs = [
            np.concatenate([steps.obs[index] for _, steps in entries], axis=0)
            for index in range(len(first_steps.obs))
        ]
        reward = np.concatenate([steps.reward for _, steps in entries], axis=0)
        agent_id = np.concatenate([steps.agent_id for _, steps in entries], axis=0)
        group_id = np.concatenate([steps.group_id for _, steps in entries], axis=0)
        group_reward = np.concatenate(
            [steps.group_reward for _, steps in entries], axis=0
        )

        action_mask = None
        if action_spec.discrete_size > 0 and any(
            steps.action_mask is not None for _, steps in entries
        ):
            action_mask = []
            for branch_index, branch_size in enumerate(action_spec.discrete_branches):
                branch_masks = []
                for _, steps in entries:
                    if steps.action_mask is None:
                        branch_masks.append(
                            np.zeros((len(steps), branch_size), dtype=bool)
                        )
                    else:
                        branch_masks.append(steps.action_mask[branch_index])
                action_mask.append(np.concatenate(branch_masks, axis=0))

        return DecisionSteps(
            obs=obs,
            reward=reward,
            agent_id=agent_id,
            action_mask=action_mask,
            group_id=group_id,
            group_reward=group_reward,
        )

    def evaluate_on_cpu(policy, actor, decision_requests, global_agent_ids):
        with hierarchical_timer("BeesCpuInference.evaluate"):
            with torch.device(cpu_device):
                masks = None
                action_spec = policy.behavior_spec.action_spec
                if action_spec.discrete_size > 0:
                    num_discrete_flat = int(np.sum(action_spec.discrete_branches))
                    masks = torch.ones(
                        [len(decision_requests), num_discrete_flat],
                        device=cpu_device,
                    )
                    if decision_requests.action_mask is not None:
                        masks = torch.as_tensor(
                            1 - np.concatenate(decision_requests.action_mask, axis=1),
                            device=cpu_device,
                        )

                tensor_obs = [
                    torch.as_tensor(observation, device=cpu_device)
                    for observation in decision_requests.obs
                ]
                memories = None
                if policy.use_recurrent:
                    memories = torch.as_tensor(
                        policy.retrieve_memories(global_agent_ids),
                        device=cpu_device,
                    ).unsqueeze(0)

                # Inference mode skips autograd/version bookkeeping that is not
                # needed for environment action selection.
                with torch.inference_mode():
                    action, run_out, memories = actor.get_action_and_stats(
                        tensor_obs,
                        masks=masks,
                        memories=memories,
                    )

                run_out["action"] = action.to_action_tuple()
                if "log_probs" in run_out:
                    run_out["log_probs"] = run_out["log_probs"].to_log_probs_tuple()
                if "entropy" in run_out:
                    run_out["entropy"] = ModelUtils.to_numpy(run_out["entropy"])
                if policy.use_recurrent:
                    run_out["memory_out"] = ModelUtils.to_numpy(memories).squeeze(0)
                return run_out

    def slice_action_tuple(value, start: int, end: int):
        continuous = value.continuous
        discrete = value.discrete
        return type(value)(
            continuous=(continuous[start:end] if continuous is not None else None),
            discrete=(discrete[start:end] if discrete is not None else None),
        )

    def slice_output(value, start: int, end: int):
        if isinstance(value, _ActionTupleBase):
            return slice_action_tuple(value, start, end)
        if isinstance(value, np.ndarray):
            return value[start:end]
        if torch.is_tensor(value):
            return value[start:end]
        if isinstance(value, list):
            return value[start:end]
        return value

    def split_outputs(outputs, start: int, end: int):
        return {
            key: slice_output(value, start, end)
            for key, value in outputs.items()
        }

    def make_ipc_action_info(info: ActionInfo) -> ActionInfo:
        if not info.agent_ids:
            return ActionInfo.empty()
        # The Unity subprocess only reads agent_ids and env_action. Keep action,
        # log-probs, entropy and other training outputs in the main process where
        # AgentProcessor consumes them; do not pickle/send them across the pipe.
        return ActionInfo(
            action=[],
            env_action=info.env_action,
            outputs={},
            agent_ids=info.agent_ids,
        )

    def poll_inference(self, *, wait=False, dispatch=True):
        waves = getattr(self,"_bees_inference_waves",None)
        if not waves:
            return
        client = self._bees_inference_client
        for wave_id,index,output in client.poll_async(timeout=0.01 if wait else 0.0):
            wave = waves.get(wave_id)
            if (wave is None or not 0<=index<len(wave["cohorts"])
                    or index in wave["received"]):
                raise RuntimeError("Invalid collector inference wave response.")
            wave["received"].add(index)
            # At a control boundary only arenas that already received
            # early authorization must retain their old-policy actions.
            # Other arenas in the same GPU cohort may remain parked.
            early_workers = wave["early_workers"]
            if dispatch or early_workers:
                wave["finish"](wave["cohorts"][index][0],output,
                               only=None if dispatch else early_workers)
            if len(wave["received"])==len(wave["cohorts"]):
                if dispatch:
                    # A mixed wave may complete its GPU cohorts before
                    # the rollout thread finishes the local policies.
                    wave["send"](force=wave["local_complete"])
                else:
                    if early_workers:
                        wave["send"](only=early_workers)
                        if not early_workers.issubset(wave["sent"]):
                            raise RuntimeError("Early arena action record is incomplete.")
                    # Do not disturb a previously dispatched arena that
                    # may now belong to a newer wave.
                    self._bees_inference_workers.difference_update(
                        wave["workers"]-wave["sent"])
                profiler = batched_queue_steps._bees_stage_profiler
                if profiler is not None:
                    profiler.observe("policy_inference_async_latency",
                                     time.perf_counter()-wave["started"])
                del waves[wave_id]

    def finish_inference(self, *, dispatch=False):
        while getattr(self,"_bees_inference_waves",None):
            poll_inference(self,wait=True,dispatch=dispatch)

    def evaluate_remote_structured(manager, policy, decisions, ids):
        from bees_wan_actor_worker import _evaluate_structured_inference, _InferenceGraphCache

        device = next(policy.actor.parameters()).device
        if device.type != "cuda" or len(decisions) > 512:
            return _evaluate_structured_inference(policy, decisions, ids, allow_cpu=True)
        with torch.cuda.device(device):
            cache = getattr(manager, "_bees_remote_graph_cache", None)
            if cache is None:
                cache = manager._bees_remote_graph_cache = _InferenceGraphCache(
                    torch, remote=os.environ.get("BEES_HUB_REMOTE_LEASE") == "1")
            if not cache.enabled:
                return _evaluate_structured_inference(policy, decisions, ids)
            cache.stream.wait_stream(torch.cuda.current_stream(device))
            try:
                with torch.cuda.stream(cache.stream):
                    result = _evaluate_structured_inference(policy, decisions, ids, cache)
                cache.finish_timings()
                return result
            except torch.cuda.OutOfMemoryError:
                # Graph pools are optional; release their memory before
                # retrying the original eager route under the same snapshot.
                cache.stream.synchronize()
                cache.entries.clear()
                cache.candidates.clear()
                cache.replay_events.clear()
                cache.enabled = False
            torch.cuda.empty_cache()
            print("[Bees remote inference] Graph cache retired after GPU memory pressure.", flush=True)
            return _evaluate_structured_inference(policy, decisions, ids)

    def batched_queue_steps(self, *, submit_before_processing=False) -> None:
        interrupted = getattr(self, "_bees_rollout_interrupted", None)
        if interrupted is not None and interrupted():
            # Leave existing obligations to the session owner's explicit
            # control drain. Do not start another old-policy action wave.
            return
        profiler = batched_queue_steps._bees_stage_profiler
        allowed = getattr(self,"_bees_async_inference_allowed",None)
        async_enabled = callable(allowed) and allowed()
        if submit_before_processing and not async_enabled:
            return
        if not async_enabled:
            # At a control/resize boundary, do not issue any additional
            # actions from the old wave. Existing Unity steps drain normally.
            finish_inference(self,dispatch=False)
        else:
            poll_inference(self)
            waves = getattr(self,"_bees_inference_waves",{})
            if waves and len(waves)>=self._bees_inference_client.max_pending_waves:
                return
        pending = getattr(self,"_bees_inference_workers",set())
        retiring = getattr(self,"_bees_retiring_worker_id",None)
        blocked = getattr(self,"_bees_upload_blocked_workers",lambda: ())()
        slots = getattr(self, "_bees_scheduling_slots", None)
        ready_slots = getattr(self,"_bees_ready_scheduling_slots",None)
        scheduling_workers = (ready_slots() if ready_slots is not None else
                              self.env_workers if slots is None else slots())
        # Scheduling identity is distinct from the registered player ID
        # used by policy memories, trajectory IDs and broker admission.
        def slot_key(worker):
            return getattr(worker, "_bees_schedule_key", worker.worker_id)

        idle_workers = [worker for worker in scheduling_workers
                        if not worker.waiting and slot_key(worker) not in pending
                        and worker.worker_id != retiring and worker.worker_id not in blocked]
        admit_battles = getattr(self,"_bees_admit_battle_slots",None)
        if admit_battles is not None:
            idle_workers = admit_battles(idle_workers)
        if not idle_workers:
            return

        # Build the ready cohorts and their completion counts together.
        # Early submission parks unsupported arenas before allocating their
        # action dictionaries or adding them to any behavior cohort.
        shared_bindings = {}
        def shared_binding(name):
            if name not in shared_bindings:
                policy = self.policies[name]
                binding = getattr(policy,"_bees_shared_inference",None)
                shared_bindings[name] = (binding if cpu_actor_cache is None
                    and binding is not None and not policy.use_recurrent
                    and callable(getattr(binding[0],"request_many",None))
                    and (isinstance(policy,TorchPolicy)
                         or getattr(policy,"bees_batch_inference_safe",False)) else None)
            return shared_bindings[name]

        with hierarchical_timer("BeesBatch.collect"):
            worker_actions: Dict[int, Dict[str, ActionInfo]] = {}
            behavior_entries = {}
            remaining = {}
            selected = []
            for worker in idle_workers:
                entries = []
                actions = {}
                for name,pair in worker.previous_step.current_all_step_result.items():
                    if name not in self.policies:
                        continue
                    steps = pair[0]
                    if len(steps):
                        if submit_before_processing and shared_binding(name) is None:
                            break
                        entries.append((name,steps))
                    else:
                        actions[name] = ActionInfo.empty()
                else:
                    if submit_before_processing and not entries:
                        continue
                    key = slot_key(worker)
                    selected.append(worker)
                    worker_actions[key] = actions
                    remaining[key] = len(entries)
                    for name,steps in entries:
                        behavior_entries.setdefault(name,[]).append((worker,steps))
            idle_workers = selected
        if not idle_workers:
            return
        sent = set()
        streaming = False
        action_started = time.perf_counter() if profiler is not None else 0.0
        action_workers = {worker_id for worker_id, count in remaining.items() if count} if profiler is not None else set()
        ready_workers = [worker for worker in idle_workers if remaining[slot_key(worker)] == 0]

        def complete_worker(worker):
            key = slot_key(worker)
            count = remaining[key] - 1
            if count < 0:
                raise RuntimeError("Duplicate inference completion for a Unity boundary.")
            remaining[key] = count
            if count == 0:
                ready_workers.append(worker)

        def send_ready(force=False, only=None):
            if not force and not streaming:
                return
            # A wave can contain hundreds of independent arena slots.
            # Retire only the slots made runnable by this completion,
            # rather than scanning every original slot on every reply.
            if only is None:
                ready = ready_workers[:]
                if force and len(sent)+len(ready)!=len(idle_workers):
                    raise RuntimeError("Incomplete actions for a ready Unity worker.")
                ready_workers.clear()
            else:
                ready = [worker for worker in ready_workers if slot_key(worker) in only]
                ready_workers[:] = [worker for worker in ready_workers if slot_key(worker) not in only]
            if not ready:
                return
            sent.update(slot_key(worker) for worker in ready)
            pending.difference_update(slot_key(worker) for worker in ready)
            with hierarchical_timer("BeesBatch.send"):
                if slots is not None:
                    # Group only the actions that became ready in this
                    # callback. Each player receives its complete ready
                    # subset immediately; unrelated pending cohorts never
                    # delay these actions.
                    by_player = {}
                    for slot in ready:
                        info = worker_actions[slot_key(slot)]
                        slot.previous_all_action_info = info
                        if slot.early_pending:
                            # Authorization was sent before inference.
                            # Retaining the PPO record is the last collector
                            # obligation; never dispatch a second STEP.
                            slot.early_pending = False
                            continue
                        packet = slot.action_packet(info)
                        if getattr(slot.worker,"mapped_control",False):
                            # Commit already released Unity's mapped boundary.
                            slot.waiting = True
                            if slot_key(slot) in action_workers:
                                profiler.observe("action_prepare_dispatch_worker",
                                                 time.perf_counter()-action_started)
                        else:
                            packets, members = by_player.setdefault(slot.worker, ([], []))
                            packets.append(packet)
                            members.append(slot)
                    for player, (packets, members) in by_player.items():
                        try:
                            player.send_arena_actions(packets)
                            for slot in members:
                                slot.waiting = True
                                if slot_key(slot) in action_workers:
                                    profiler.observe("action_prepare_dispatch_worker",
                                                     time.perf_counter()-action_started)
                        except UnityCommunicationException as exc:
                            # A failed send may have delivered some bytes. Do not
                            # dispatch these boundaries again before recovery
                            # retires the entire player generation.
                            for slot in members:
                                slot.waiting = True
                            self.step_queue.put(EnvironmentResponse(
                                EnvironmentCommand.ENV_EXITED, player.worker_id, exc))
                    return
                for worker in ready:
                    all_action_info = worker_actions[slot_key(worker)]
                    # This full object never leaves the trainer process and remains
                    # the source of PPO trajectory action/log-prob/entropy data.
                    worker.previous_all_action_info = all_action_info
                    ipc_action_info = {
                        behavior_name: make_ipc_action_info(info)
                        for behavior_name, info in all_action_info.items()
                    }
                    try:
                        parameters = getattr(self, "_bees_policy_telemetry_parameters", None)
                        if (slots is None and parameters is not None and
                                getattr(worker, "_bees_policy_telemetry_parameters", None) is not parameters):
                            # The worker queues these side-channel values before
                            # the same STEP's actions. Unity processes them before
                            # applying the actions, not at the end of the battle.
                            worker.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS, parameters)
                            worker._bees_policy_telemetry_parameters = parameters
                        worker.send(EnvironmentCommand.STEP, ipc_action_info)
                        worker.waiting = True
                        if slot_key(worker) in action_workers:
                            profiler.observe("action_prepare_dispatch_worker",
                                             time.perf_counter()-action_started)
                    except UnityCommunicationException as exc:
                        # A Unity child can disappear after we selected it as idle but before the
                        # batched action send reaches its multiprocessing pipe. Route that race back
                        # through ML-Agents' normal ENV_EXITED recovery instead of letting a local
                        # broken pipe escape and recycle the entire WAN actor session.
                        self.step_queue.put(
                            EnvironmentResponse(
                                EnvironmentCommand.ENV_EXITED,
                                worker.worker_id,
                                exc,
                            )
                        )


        def finish_shared(name, run_out, *, only=None):
            policy = self.policies[name]
            shared_steps,global_agent_ids,ranges = shared_batches[name]
            frozen = not isinstance(policy,TorchPolicy)
            manager = self.agent_managers.get(name)
            inference_only = (getattr(manager,"_direct_prepared",False)
                              and not manager._retain_training)
            frozen_mapped = isinstance(run_out,tuple) and run_out[0]=="shared-frozen-action-rows"
            mapped = frozen_mapped or (isinstance(run_out,tuple) and run_out[0]=="shared-action-rows")
            if frozen_mapped and not (frozen and inference_only):
                raise RuntimeError("Frozen mapped completion requires an inference-only historical role.")
            direct = getattr(shared_steps, "_bees_shared_action_targets", ())
            direct_ranges = {(target[3], target[4]): target[:3] for target in direct}
            if mapped:
                _, c, d = run_out
                if c != 11 or d != 11 or len(direct_ranges) != len(ranges):
                    raise RuntimeError("Invalid shared packed inference completion.")
                from bees_wan_actor_worker import _decode_structured_action_rows
            else:
                policy.check_nan_action(run_out.get("action"))
            if not frozen and global_agent_ids:
                policy.save_memories(global_agent_ids,None if mapped else run_out.get("memory_out"))
            with hierarchical_timer("BeesBatch.split"):
                retention = []
                for worker,decisions,start,end in ranges:
                    if only is not None and slot_key(worker) not in only:
                        continue
                    if mapped:
                        filename, arena, first = direct_ranges[start,end]
                        memory = worker.worker.action_memory
                        if memory.path.name != filename or worker.arena != arena:
                            raise RuntimeError("Shared inference completion changed arena ownership.")
                        if inference_only:
                            # The CPU lane validates its exact environment
                            # columns before writing; it does not populate
                            # the packed Torch sampling/log-prob columns.
                            if not frozen_mapped and not worker.early_pending:
                                memory.check_packed_actions(arena,first,end-start)
                            # The arena already owns the environment actions.
                            # A frozen collector only counts genuine decisions.
                            worker_actions[slot_key(worker)][name] = ActionInfo(
                                action=ActionTuple(),env_action=ActionTuple(),
                                outputs={},agent_ids=list(decisions.agent_id))
                            worker.direct_behaviors.add(name)
                            complete_worker(worker)
                            continue
                        if not frozen and getattr(manager,"_direct_action_retention",False):
                            if not worker.early_pending:
                                memory.check_packed_actions(arena,first,end-start)
                            retention.append((worker,decisions,
                                memory.packed_action_view(arena,first,end-start)))
                            continue
                        local_outputs = _decode_structured_action_rows(
                            memory.retain_packed(arena, first, end-start), c, d)
                        policy.check_nan_action(local_outputs["action"])
                    else:
                        local_outputs = split_outputs(run_out,start,end)
                    worker_actions[slot_key(worker)][name] = ActionInfo(
                        action=local_outputs.get("action",ActionTuple()),
                        env_action=local_outputs.get("env_action",ActionTuple()),
                        outputs={"action":local_outputs["action"]} if frozen else local_outputs,
                        agent_ids=list(decisions.agent_id))
                    if (start,end) in direct_ranges:
                        worker.direct_behaviors.add(name)
                    complete_worker(worker)
                if retention:
                    refs_by_arena = manager.retain_mapped_actions([
                        (worker.worker_id,decisions.agent_id,packed)
                        for worker,decisions,packed in retention])
                    for (worker,decisions,_),refs in zip(retention,refs_by_arena):
                        worker_actions[slot_key(worker)][name] = ActionInfo(
                            action=ActionTuple(),env_action=ActionTuple(),
                            outputs={"_bees_action_refs":refs},agent_ids=list(decisions.agent_id))
                        worker.direct_behaviors.add(name)
                        complete_worker(worker)
            send_ready(only=only)

        # Shared GPU Torch policies have immutable per-behavior keys.
        # Prepare each ready cohort once and submit all of them before the
        # first blocking response. The owner can combine the same keys from
        # multiple collectors rather than serializing their behavior loops.
        shared_batches = {}
        shared_clients = {}
        shared_counts = {}
        if cpu_actor_cache is None:
            prepare_started = time.perf_counter()
            for behavior_name,entries in behavior_entries.items():
                policy = self.policies[behavior_name]
                binding = shared_binding(behavior_name)
                if binding is None:
                    continue
                client,key = binding
                prepare = getattr(client,"prepare_decisions",None)
                steps = prepare(entries,policy) if prepare is not None else None
                if steps is None:
                    steps = concatenate_decision_steps(entries,policy.behavior_spec.action_spec)
                from bees_arena_shared_actions import MappedLocalDecisions
                inputs_only=isinstance(steps,MappedLocalDecisions) and steps.inputs_only
                ids = []
                ranges = []
                start = 0
                local_frozen = getattr(policy,"_bees_local_frozen",False)
                for worker,decisions in entries:
                    end = start+len(decisions)
                    ranges.append((worker,decisions,start,end))
                    if not local_frozen and not inputs_only:
                        ids.extend(get_global_agent_id(worker.worker_id,int(agent))
                                   for agent in decisions.agent_id)
                    start = end
                targets = []
                local_frozen = getattr(policy,"_bees_local_frozen",False)
                manager = self.agent_managers.get(behavior_name)
                # Windows retains its explicit shared-file retirement
                # owner. On Linux the immutable CPU lane can publish
                # historical environment actions into disjoint arena rows.
                direct_allowed = not local_frozen or (
                    os.name!="nt" and getattr(manager,"_direct_prepared",False)
                    and not manager._retain_training)
                if direct_allowed:
                    for worker,decisions,start,end in ranges:
                        destination = getattr(worker,"action_destination",None)
                        target = destination(behavior_name,decisions) if destination else None
                        if target is not None:
                            targets.append((*target,start,end))
                            if async_enabled and slots is not None:
                                key_slot = slot_key(worker)
                                shared_counts[key_slot] = shared_counts.get(key_slot,0)+1
                if targets:
                    steps._bees_shared_action_targets = tuple(targets)
                elif hasattr(steps, "_bees_shared_action_targets"):
                    del steps._bees_shared_action_targets
                shared_batches[behavior_name] = (steps,ids,ranges)
                shared_clients.setdefault(client,[]).append((behavior_name,key,steps,ids))
            if shared_batches and profiler is not None:
                profiler.observe("policy_inference_prepare",time.perf_counter()-prepare_started)
        # A ready remote Unity worker need not wait for unrelated policy
        # cohorts on the same actor. Dispatch completed actions immediately.
        streaming = bool(shared_clients) or os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"
        # Local frozen opponents can run while the GPU owner processes
        # shared cohorts. Only the rollout thread dispatches actions; no
        # completion is applied until the local portion has been computed.
        async_possible = async_enabled and len(shared_clients)==1
        if async_possible:
            client,cohorts = next(iter(shared_clients.items()))
            async_possible = (callable(getattr(client,"submit_async",None))
                              and len(cohorts)<=16)
        if submit_before_processing and (not async_possible
                or len(shared_batches)!=len(behavior_entries)):
            return
        send_ready()
        if async_possible:
            waves = getattr(self,"_bees_inference_waves",None)
            if waves is None:
                self._bees_inference_waves = waves = {}
                self._bees_inference_workers = pending
                self._bees_inference_client = client
                self._bees_finish_inference = lambda: finish_inference(self,dispatch=False)
                self._bees_dispatch_ready_inference = lambda: (
                    poll_inference(self) if self._bees_async_inference_allowed() else None)
            if client is not self._bees_inference_client:
                raise RuntimeError("Collector inference owner changed without a session boundary.")
            # Early action authorization belongs to an arena, not the
            # entire submission wave. A CPU historical opponent in one
            # arena must not disable mapped release for independent
            # GPU-only arenas sharing that collector.
            from bees_arena_shared_actions import early_release_available
            early_slots = []
            if slots is not None and early_release_available():
                for slot in idle_workers:
                    key = slot_key(slot)
                    count = remaining[key]
                    if (key not in sent and count and shared_counts.get(key)==count
                            and getattr(slot.worker,"action_memory",None) is not None
                            and len(slot.action_layout()[0])==count):
                        early_slots.append(slot)
            early_workers = {slot_key(slot) for slot in early_slots}
            grants = {}
            boundaries = {(slot.worker.action_memory.path.name,slot.arena):slot.boundary
                          for slot in early_slots}
            for slot in early_slots:
                grant = slot.arm_actions()
                if not getattr(slot.worker,"mapped_control",False):
                    grants.setdefault(slot.worker, []).append(grant)
            for _,_,steps,_ in cohorts:
                steps._bees_early_action_targets = tuple(
                    (*target,boundaries[target[:2]].epoch,boundaries[target[:2]].sequence)
                    for target in getattr(steps,"_bees_shared_action_targets",())
                    if target[:2] in boundaries)
            requests = [(key,steps,ids) for _,key,steps,ids in cohorts]
            started = time.perf_counter()
            wave_id = client.submit_async(requests)
            workers = set(remaining)-sent
            pending.update(workers)
            waves[wave_id] = {"cohorts":cohorts,"received":set(),"finish":finish_shared,
                              "send":send_ready,"workers":workers,"sent":sent,"started":started,
                              "local_complete":len(shared_batches)==len(behavior_entries),
                              "early_workers":early_workers}
            for slot in early_slots:
                slot.early_pending = True
                slot.waiting = True
            for player,packets in grants.items():
                try:
                    player.send_arena_actions(packets)
                except UnityCommunicationException as exc:
                    self.step_queue.put(EnvironmentResponse(
                        EnvironmentCommand.ENV_EXITED,player.worker_id,exc))
            if profiler is not None:
                profiler.observe("policy_inference_prepare",time.perf_counter()-started)
                for name,_,steps,_ in cohorts:
                    if not getattr(self.policies[name], "_bees_local_frozen", False):
                        profiler.observe_inference_batch(len(steps))
            if submit_before_processing:
                # No local cohort, no zero-action worker, and no reply
                # processing here. The next normal poll applies actions
                # after AgentProcessor has consumed the previous transition.
                return
        elif shared_clients:
            # A genuinely unsupported shared cohort retains the synchronous
            # path. Drain older replies before using the same connection.
            finish_inference(self,dispatch=True)
        for client,cohorts in (() if async_possible else shared_clients.items()):
            started = time.perf_counter()
            requests = [(key,steps,ids) for _,key,steps,ids in cohorts]
            iterator = (client.iter_results(requests) if callable(getattr(client,"iter_results",None))
                        else enumerate(client.request_many(requests)))
            received = set()
            for index,output in iterator:
                if type(index) is not int or not 0<=index<len(cohorts) or index in received:
                    raise RuntimeError("Invalid shared inference cohort index.")
                received.add(index)
                finish_shared(cohorts[index][0],output)
            if len(received)!=len(cohorts):
                raise RuntimeError("Shared inference returned an incomplete policy cohort.")
            if profiler is not None:
                profiler.observe("policy_inference",time.perf_counter()-started)
                for _,_,steps,_ in cohorts:
                    profiler.observe_inference_batch(len(steps))

        # Independent CPU actors otherwise run two tiny copies of the
        # same self-play network on every ready wave. Coalesce exact wire
        # identities, preserving each role's agent IDs and action records.
        local_cohorts = []
        direct = {}
        if cpu_actor_cache is None and os.environ.get("BEES_HUB_REMOTE_LEASE") == "1":
            from bees_wan_actor_worker import _structured_graph_eligible
            from bees_wan_actor_training import _behavior_spec_signature
        for name, entries in behavior_entries.items():
            if name in shared_batches:
                continue
            policy = self.policies[name]
            identity = getattr(policy, "_bees_direct_wire_identity", None)
            frozen_identity = getattr(policy, "_bees_frozen_identity", None)
            key = None
            if (cpu_actor_cache is None and frozen_identity is not None
                    and getattr(policy, "bees_batch_inference_safe", False)
                    and not policy.use_recurrent):
                from bees_wan_actor_training import _behavior_spec_signature
                key = ("frozen", name.partition("?")[0], frozen_identity,
                       _behavior_spec_signature(policy.behavior_spec))
            elif (cpu_actor_cache is None and os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"
                    and identity and _structured_graph_eligible(policy)
                    and next(policy.actor.parameters()).device.type == "cpu"):
                key = ("torch", name.partition("?")[0], identity,
                       _behavior_spec_signature(policy.behavior_spec))
            cohort = direct.get(key) if key is not None else None
            if cohort is not None and self.policies[cohort[0]].network_settings == policy.network_settings:
                cohort[1].extend((name, worker, steps) for worker, steps in entries)
            else:
                cohort = (name, [(name, worker, steps) for worker, steps in entries])
                local_cohorts.append(cohort)
                if key is not None:
                    direct[key] = cohort

        for behavior_name, tagged_entries in local_cohorts:
            # Deliver completed shared actions between independent CPU
            # policy calls instead of holding them until all local
            # opponents have finished. The rollout thread remains the
            # only owner of Unity dispatch and trajectory bookkeeping.
            if async_possible:
                poll_inference(self)
            entries = [(worker, steps) for _, worker, steps in tagged_entries]
            policy = self.policies[behavior_name]
            if not isinstance(policy, TorchPolicy):
                historical = getattr(policy, "_bees_frozen_identity", None) is not None
                if getattr(policy, "bees_batch_inference_safe", False) and len(entries) > 1:
                    # Frozen feed-forward opponents explicitly authorize
                    # cross-worker batching; keep recurrent/unknown policies
                    # on their original per-worker action path.
                    batched_steps = concatenate_decision_steps(entries, policy.behavior_spec.action_spec)
                    started = time.perf_counter()
                    if profiler is not None:
                        profiler.observe_inference_batch(len(batched_steps))
                    info = policy.get_action(batched_steps, 0)
                    if profiler is not None:
                        elapsed = time.perf_counter() - started
                        profiler.observe("policy_inference", elapsed)
                        if historical:
                            profiler.observe("historical_policy_inference", elapsed)
                    start = 0
                    for role, worker, decision_steps in tagged_entries:
                        end = start + len(decision_steps)
                        worker_actions[slot_key(worker)][role] = ActionInfo(
                            action=slice_output(info.action, start, end),
                            env_action=slice_output(info.env_action, start, end),
                            outputs=split_outputs(info.outputs, start, end),
                            agent_ids=list(decision_steps.agent_id),
                        )
                        start = end
                else:
                    for role, worker, decision_steps in tagged_entries:
                        dense_steps=concatenate_decision_steps(
                            [(worker,decision_steps)],policy.behavior_spec.action_spec)
                        started = time.perf_counter() if profiler is not None and historical else 0.0
                        worker_actions[slot_key(worker)][role] = policy.get_action(
                            dense_steps, worker.worker_id
                        )
                        if profiler is not None and historical:
                            elapsed = time.perf_counter() - started
                            profiler.observe("historical_policy_inference", elapsed)
                            profiler.observe("policy_inference", elapsed)
                            profiler.observe_inference_batch(len(dense_steps))
                for worker,_ in entries:
                    complete_worker(worker)
                send_ready()
                continue

            prepare_started = time.perf_counter() if profiler is not None else 0.0
            with hierarchical_timer("BeesBatch.prepare"):
                cpu_plan = None
                if (cpu_actor_cache is None and os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"
                        and next(policy.actor.parameters()).device.type == "cpu"):
                    from bees_wan_actor_worker import prepare_cpu_inference_cohort
                    host_buffers = getattr(self, "_bees_cpu_host_buffers", None)
                    if host_buffers is None:
                        self._bees_cpu_host_buffers = host_buffers = {}
                    cpu_plan = prepare_cpu_inference_cohort(policy, entries, host_buffers)
                batched_steps = (cpu_plan[0] if cpu_plan is not None else concatenate_decision_steps(
                    entries, policy.behavior_spec.action_spec))
                global_agent_ids = []
                ranges = []
                start = 0
                for role, worker, decision_steps in tagged_entries:
                    end = start + len(decision_steps)
                    ranges.append((role, worker, decision_steps, start, end))
                    global_agent_ids.extend(
                        get_global_agent_id(worker.worker_id, int(agent_id))
                        for agent_id in decision_steps.agent_id
                    )
                    start = end

            if profiler is not None:
                profiler.observe(
                    "policy_inference_prepare", time.perf_counter() - prepare_started
                )
                profiler.observe_inference_batch(len(batched_steps))
            inference_started = time.perf_counter() if profiler is not None else 0.0
            try:
                if cpu_actor_cache is None:
                    # Action selection does not need autograd bookkeeping.
                    with torch.inference_mode():
                        if os.environ.get("BEES_HUB_REMOTE_LEASE") == "1":
                            # The compact structured path skips empty entity
                            # rows on both devices and retains the exact
                            # vendor ActionInfo contract for fallback policies.
                            from bees_wan_actor_worker import _structured_graph_eligible
                            if cpu_plan is not None:
                                from bees_wan_actor_worker import _evaluate_structured_inference
                                run_out = _evaluate_structured_inference(policy, batched_steps,
                                    global_agent_ids, allow_cpu=True, prepared=cpu_plan[1])
                            elif _structured_graph_eligible(policy):
                                run_out = evaluate_remote_structured(
                                    self, policy, batched_steps, global_agent_ids)
                            else:
                                run_out = policy.evaluate(batched_steps, global_agent_ids)
                        else:
                            run_out = policy.evaluate(batched_steps, global_agent_ids)
                else:
                    cpu_actor = cpu_actor_cache.get(behavior_name, policy)
                    run_out = evaluate_on_cpu(
                        policy,
                        cpu_actor,
                        batched_steps,
                        global_agent_ids,
                    )
            finally:
                if profiler is not None:
                    profiler.observe(
                        "policy_inference", time.perf_counter() - inference_started
                    )

            # Merged direct cohorts are feed-forward, so no recurrent
            # state is shared between roles. Keep vendor memory bookkeeping
            # on each original policy for the unmerged/recurrent path.
            if len({role for role, _, _ in tagged_entries}) == 1:
                policy.save_memories(global_agent_ids, run_out.get("memory_out"))
            policy.check_nan_action(run_out.get("action"))

            with hierarchical_timer("BeesBatch.split"):
                for role, worker, decision_steps, start, end in ranges:
                    local_outputs = split_outputs(run_out, start, end)
                    worker_actions[slot_key(worker)][role] = ActionInfo(
                        action=local_outputs.get("action", ActionTuple()),
                        env_action=local_outputs.get("env_action", ActionTuple()),
                        outputs=local_outputs,
                        agent_ids=list(decision_steps.agent_id),
                    )
                    complete_worker(worker)
            send_ready()

        # Shared replies will dispatch their workers on completion. For
        # mixed waves, local actions are now also ready for that callback.
        if async_possible:
            wave = waves.get(wave_id)
            if wave is not None:
                wave["local_complete"]=True
            poll_inference(self)
            send_ready(force=wave_id not in waves)
        else:
            send_ready(force=True)

    batched_queue_steps._bees_batched_inference = True
    batched_queue_steps._bees_cpu_inference = bool(cpu_inference)
    batched_queue_steps._bees_stage_profiler = stage_profiler
    SubprocessEnvManager._queue_steps = batched_queue_steps
    return original_queue_steps


def _install_fast_env_manager(stage_profiler=None):
    """Block for the first result, then drain every worker already ready."""

    from queue import Empty as EmptyQueueException

    from mlagents.trainers.env_manager import EnvManager
    from mlagents.trainers.subprocess_env_manager import (
        EnvironmentCommand,
        SubprocessEnvManager,
    )
    from mlagents_envs.timers import hierarchical_timer

    original_step = SubprocessEnvManager._step
    original_process_step_infos = EnvManager._process_step_infos
    step_installed = bool(getattr(original_step, "_bees_fast_env_manager", False))
    process_installed = bool(
        getattr(
            original_process_step_infos,
            "_bees_fast_env_manager",
            False,
        )
    )
    if step_installed or process_installed:
        if step_installed and process_installed:
            original_step._bees_stage_profiler = stage_profiler
            return None, None
        raise RuntimeError("Bees fast environment-manager patch is only partially installed.")

    def fast_step(self):
        profiler = fast_step._bees_stage_profiler
        self._queue_steps()
        worker_steps = []
        step_workers = set()
        slot_provider = getattr(self, "_bees_scheduling_slots", None)
        response_slot = getattr(self, "_bees_response_slot", None)

        def scheduling_workers():
            return self.env_workers if slot_provider is None else slot_provider()

        def candidate_response(step):
            return (step.worker_id == getattr(self, "_bees_resize_candidate_id", None)
                    or step.worker_id in getattr(self,"_bees_resize_candidate_ids",()))

        def response_eligible(step):
            if step.cmd != EnvironmentCommand.STEP or candidate_response(step):
                return True
            slot = response_slot(step)
            if not getattr(slot,"early_pending",False):
                return True
            if not getattr(self,"_bees_inference_waves",None):
                raise RuntimeError("Early arena action lost its inference record.")
            return False

        # Ordinary control drains use the unfiltered queue after inference
        # drains; only normal owned-arena scheduling selects ready records.
        queue_options = {"eligible":response_eligible} if response_slot is not None else {}

        def accept_response(step) -> bool:
            """Return True when a worker failure caused a manager restart."""
            if candidate_response(step):
                # The pending Unity process is not an active environment.
                # Its private RESET/spec handshake and cleanup are owned
                # by the elastic actor, never normal manager restart logic.
                accept_candidate = getattr(self, "_bees_accept_candidate_response", None)
                if accept_candidate is not None:
                    accept_candidate(step)
                return False
            if step.cmd == EnvironmentCommand.ENV_EXITED:
                if response_slot is not None:
                    recover = getattr(self, "_bees_recover_tagged_player", None)
                    if recover is None:
                        # Session owner must reclaim the failed player;
                        # never run the legacy process-level drain here.
                        raise step.payload
                    recover(step, worker_steps)
                    step_workers.clear()
                    step_workers.update(response_slot(row)._bees_schedule_key
                                        for row in worker_steps)
                    return False
                finish = getattr(self,"_bees_finish_inference",None)
                if finish is not None:
                    finish()
                reconcile = getattr(self, "_bees_before_worker_restart", None)
                if reconcile is not None:
                    reconcile()
                self._restart_failed_workers(step)
                worker_steps.clear()
                step_workers.clear()
                self._queue_steps()
                return True
            if response_slot is not None:
                slot = response_slot(step)
                key = slot._bees_schedule_key
                if getattr(slot,"early_pending",False):
                    raise RuntimeError("Accepted arena observation before its action record.")
                if key in step_workers:
                    raise RuntimeError("Duplicate arena response in a collector batch.")
                # _postprocess_steps validates and releases this slot.
                worker_steps.append(step)
                step_workers.add(key)
            elif step.worker_id not in step_workers:
                self.env_workers[step.worker_id].waiting = False
                worker_steps.append(step)
                step_workers.add(step.worker_id)
            return False

        # The WAN session, not this manager, owns live resize and control
        # reconciliation. When all arenas are parked (e.g. supply throttling
        # during a resize), it must be able to retire/admit players even if
        # no existing player can produce another observation.
        interrupted = getattr(self, "_bees_rollout_interrupted", None)
        idle_deadline = time.monotonic()+0.25 if interrupted is not None else None
        while not worker_steps:
            if idle_deadline is not None and time.monotonic() >= idle_deadline:
                return []
            if interrupted is not None and interrupted():
                # A parked collector must return to its session owner even
                # if there are no Unity or inference responses to wake it.
                # The owner drains in-flight actions at the control boundary.
                return []
            wait_started = time.perf_counter() if profiler is not None else 0.0
            inference_pending = bool(getattr(self,"_bees_inference_waves",None))
            any_waiting = getattr(self,"_bees_any_waiting",None)
            inference_only = inference_pending and not (
                any_waiting() if any_waiting is not None else
                any(worker.waiting for worker in scheduling_workers()))
            # Sample mutually exclusive worker states at the start of each
            # collector wait. Upload wakeups terminate the interval early;
            # these weighted estimates are not exact per-worker lifetimes.
            blocked_ready = pending_workers = active_workers = 0
            if profiler is not None:
                blocked_snapshot = getattr(self, "_bees_upload_blocked_snapshot", None)
                blocked = blocked_snapshot() if blocked_snapshot is not None else ()
                pending = getattr(self, "_bees_inference_workers", ())
                retiring = getattr(self, "_bees_retiring_worker_id", None)
                ready_provider = getattr(self,"_bees_ready_scheduling_slots",None)
                active_count = getattr(self,"_bees_active_slot_count",None)
                if ready_provider is not None and active_count is not None:
                    active_workers = active_count(retiring)
                    sampled = ready_provider()
                else:
                    sampled = scheduling_workers()
                for worker in sampled:
                    if worker.worker_id == retiring:
                        continue
                    if active_count is None:
                        active_workers += 1
                    if worker.waiting:
                        continue
                    if getattr(worker, "_bees_schedule_key", worker.worker_id) in pending:
                        pending_workers += 1
                    elif worker.worker_id in blocked:
                        blocked_ready += 1
            try:
                with hierarchical_timer("BeesEnv.wait_first_worker"):
                    # Wait for either source of work, rather than repeatedly
                    # sleeping 1 ms before noticing a completed GPU reply.
                    # ML-Agents uses a multiprocessing queue with a reader
                    # connection; retain the timed fallback for other queues.
                    if inference_pending:
                        client = self._bees_inference_client
                        activity = client.wait_activity(self.step_queue,0.05,
                            getattr(self,"_bees_upload_wake_reader",None), **queue_options)
                        if activity is False:
                            # Leave the wait timer before dispatching newly
                            # ready GPU actions or submitting another wave.
                            raise EmptyQueueException
                        first_step = (self.step_queue.get_nowait(**queue_options)
                                      if queue_options else self.step_queue.get(timeout=0.001))
                    else:
                        wake = getattr(self,"_bees_upload_wake_reader",None)
                        if wake is not None:
                            from multiprocessing.connection import wait
                            readers = getattr(self.step_queue,"wait_readers",None)
                            if readers is None:
                                reader = getattr(self.step_queue,"_reader",None)
                                readers = (reader,) if reader is not None else ()
                            if wake.poll(0):
                                raise EmptyQueueException
                            if not getattr(self.step_queue,"has_buffered",False):
                                ready = wait([*readers,wake],timeout=0.05)
                                remember = getattr(self.step_queue,"remember_ready_readers",None)
                                if remember is not None:
                                    remember(conn for conn in ready if conn in readers)
                                if wake in ready or not ready:
                                    raise EmptyQueueException
                            first_step = self.step_queue.get(timeout=0.001, **queue_options)
                        else:
                            first_step = self.step_queue.get(**queue_options)
            except EmptyQueueException:
                first_step = None
            finally:
                if profiler is not None:
                    elapsed = time.perf_counter() - wait_started
                    profiler.observe(
                        "policy_inference" if inference_only else "unity_wait_first", elapsed)
                    if blocked_ready:
                        profiler.observe("sampled_upload_blocked_ready_worker_wait",
                                         elapsed * blocked_ready)
                        if blocked_ready == active_workers and not inference_pending:
                            profiler.observe("upload_only_collector_wait", elapsed)
                    if pending_workers:
                        profiler.observe("sampled_inference_pending_worker_wait",
                                         elapsed * pending_workers)
            if first_step is None:
                self._queue_steps()
                continue
            if accept_response(first_step):
                continue

            restarted = False
            # Optional bounded microbatch gathering. The adaptive actor
            # measures whether waiting for additional ready responses pays
            # for itself; inline/fixed jobs retain immediate draining.
            # Do not disable batching simply because a prior asynchronous
            # wave exists. Gather more ready Unity workers, but yield early
            # when another GPU result can unblock their next actions.
            gather_seconds=float(getattr(self,"_bees_ready_gather_seconds",0.0))
            gather_deadline=time.monotonic()+gather_seconds if gather_seconds>0 else 0.0
            # Return collected observations for inference before a busy
            # player population can monopolize the rollout thread. Shared
            # inference already coalesces requests across collectors.
            dispatch_deadline = time.monotonic()+0.001 if queue_options else None
            with hierarchical_timer("BeesEnv.drain_ready_workers"):
                while True:
                    if (dispatch_deadline is not None and worker_steps
                            and (len(worker_steps)>=16 or time.monotonic()>=dispatch_deadline)):
                        break
                    # Mapped drains are bounded; defer their socket poll
                    # until the end of this batch. Legacy unbounded drains
                    # retain immediate delivery of independent replies.
                    if (not queue_options and getattr(self,"_bees_inference_waves",None)
                            and self._bees_inference_client.has_ready_reply()):
                        dispatch = getattr(self,"_bees_dispatch_ready_inference",None)
                        if dispatch is not None:
                            dispatch()
                    try:
                        step = self.step_queue.get_nowait(**queue_options)
                    except EmptyQueueException:
                        remaining=gather_deadline-time.monotonic() if gather_deadline else 0
                        if remaining<=0 or not any(worker.waiting for worker in scheduling_workers()):
                            break
                        try:
                            if getattr(self,"_bees_inference_waves",None):
                                activity = self._bees_inference_client.wait_activity(
                                    self.step_queue,remaining,
                                    getattr(self,"_bees_upload_wake_reader",None), **queue_options)
                                if activity is False:
                                    dispatch = getattr(self,"_bees_dispatch_ready_inference",None)
                                    if (dispatch is not None
                                            and self._bees_inference_client.has_ready_reply()):
                                        dispatch()
                                        continue
                                    break
                                step = self.step_queue.get(timeout=max(0.0,gather_deadline-time.monotonic()), **queue_options)
                            else:
                                step=self.step_queue.get(timeout=remaining, **queue_options)
                        except EmptyQueueException:
                            break
                    if accept_response(step):
                        restarted = True
                        break
            if restarted:
                continue
            # A mapped drain is bounded by 16 responses or 1 ms. Retire
            # available inference replies once per batch, before returning
            # the new observations for processing and early submission.
            if (queue_options and getattr(self,"_bees_inference_waves",None)
                    and self._bees_inference_client.has_ready_reply()):
                dispatch = getattr(self,"_bees_dispatch_ready_inference",None)
                if dispatch is not None:
                    dispatch()

        with hierarchical_timer("BeesEnv.postprocess_steps"):
            return self._postprocess_steps(worker_steps)

    def timed_process_step_infos(self, step_infos):
        with hierarchical_timer("BeesEnv.process_step_infos"):
            return original_process_step_infos(self, step_infos)

    fast_step._bees_fast_env_manager = True
    fast_step._bees_stage_profiler = stage_profiler
    timed_process_step_infos._bees_fast_env_manager = True
    SubprocessEnvManager._step = fast_step
    EnvManager._process_step_infos = timed_process_step_infos
    return original_step, original_process_step_infos


def _install_windows_break_interrupt():
    """Map a targeted Windows CTRL_BREAK to the same graceful path as Ctrl+C."""
    if os.name != "nt" or not hasattr(signal, "SIGBREAK"):
        return None
    return signal.signal(signal.SIGBREAK, signal.default_int_handler)


def _atomic_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary_name = tempfile.mkstemp(
        prefix=path.name + ".",
        suffix=".tmp",
        dir=str(path.parent),
    )
    temporary = Path(temporary_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(json.dumps(value, indent=2, sort_keys=True) + "\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, path)
    finally:
        try:
            temporary.unlink()
        except FileNotFoundError:
            pass


def _managed_learner_progress_path() -> Optional[Path]:
    stop_value = os.environ.get(MANAGED_STOP_FILE_ENV, "").strip()
    if not stop_value:
        return None
    return (
        Path(stop_value)
        .expanduser()
        .resolve()
        .with_name(MANAGED_LEARNER_PROGRESS_FILE_NAME)
    )


def _install_managed_learner_progress_marker():
    """Persist one proof that this run has advanced beyond learner step zero.

    The continual-service shutdown path may safely retire a trainer that hangs while
    shutting down before any optimizer progress exists. Once a positive trainer step
    has ever been observed for this run, the marker remains durable across supervisor
    restarts so shutdown stays fail-closed and preserves that optimizer lineage.
    """

    from bees_hub_live_metrics import configured, learner_sample_due, publish_learner_step

    path = _managed_learner_progress_path()
    live_enabled = configured()
    if path is None and not live_enabled:
        return None

    from mlagents.trainers.trainer_controller import TrainerController

    original = TrainerController.advance
    run_id = os.environ.get("BEES_TRAINING_RUN_ID", "").strip()
    marker_written = path is None
    try:
        existing = json.loads(path.read_text(encoding="utf-8")) if path is not None else {}
        marker_written = path is None or (
            isinstance(existing, dict)
            and str(existing.get("run_id", "")).strip() == run_id
            and isinstance(existing.get("step"), int)
            and not isinstance(existing.get("step"), bool)
            and int(existing["step"]) > 0
        )
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        pass

    def advance_with_progress(controller, env_manager):
        nonlocal marker_written
        result = original(controller, env_manager)
        live_due = live_enabled and learner_sample_due()
        if marker_written and not live_due:
            return result

        steps = []
        for trainer in controller.trainers.values():
            try:
                step = int(trainer.get_step)
            except Exception:
                continue
            if step > 0:
                steps.append(step)
        if live_due:
            publish_learner_step(max(steps, default=0))
        if steps and not marker_written:
            try:
                _atomic_json(
                    path,
                    {
                        "schema_version": 1,
                        "run_id": run_id,
                        "step": max(steps),
                        "updated_unix_seconds": time.time(),
                    },
                )
            except OSError as exc:
                print(
                    "[Bees RL] learner progress marker write deferred: "
                    f"{type(exc).__name__}: {exc}",
                    file=sys.stderr,
                    flush=True,
                )
            else:
                marker_written = True
        return result

    TrainerController.advance = advance_with_progress
    return original


def _handle_model_snapshot_request(trainer, request_path: Path, response_path: Path) -> bool:
    """Export the current in-memory policy at a trainer-thread trajectory boundary."""

    if not request_path.is_file():
        return False
    # Observe and diagnostic exports must see one completed, published model.
    # Do not stall PPO to serve a snapshot; leave the request for the next
    # trainer-thread boundary after the asynchronous update is finalized.
    if getattr(trainer, "_bees_poca_update_future", None) is not None:
        return False
    try:
        request = json.loads(request_path.read_text(encoding="utf-8-sig"))
        if not isinstance(request, dict):
            raise ValueError("snapshot request must be a JSON object")
        request_id = str(request.get("request_id", "")).strip()
        if not request_id or any(ch not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_" for ch in request_id):
            raise ValueError("snapshot request_id is invalid")
        requested_run = str(request.get("run_id", "") or "").strip()
        active_run = os.environ.get("BEES_TRAINING_RUN_ID", "").strip()
        if requested_run and active_run and requested_run != active_run:
            raise ValueError(
                f"snapshot request belongs to run {requested_run}, active run is {active_run}"
            )

        step = int(trainer.get_step)
        if request.get("purpose") == "observe":
            # Keep a single replaceable observation artifact outside recovery
            # checkpoints and evaluation queues. Publish only a complete export.
            from hashlib import sha256
            model_path = response_path.parent / "model.onnx"
            with tempfile.TemporaryDirectory(prefix=".observe-", dir=model_path.parent) as scratch:
                staged = Path(scratch) / "model.onnx"
                trainer.model_saver.export(str(staged.with_suffix("")), trainer.brain_name)
                if not staged.is_file() or staged.stat().st_size == 0:
                    raise RuntimeError("Observation exporter did not create a model")
                digest = sha256(staged.read_bytes()).hexdigest()
                os.replace(staged, model_path)
            observation_identity = {"model_sha256": digest}
        else:
            model_root = Path(str(trainer.model_saver.model_path)).expanduser().resolve()
            model_root.mkdir(parents=True, exist_ok=True)
            output_base = model_root / (
                f"diagnostic-{trainer.brain_name}-{step}-{request_id[:12]}"
            )
            trainer.model_saver.export(str(output_base), trainer.brain_name)
            model_path = output_base.with_suffix(".onnx")
            if not model_path.is_file():
                raise RuntimeError(f"model exporter did not create {model_path}")
            observation_identity = {}

        _atomic_json(
            response_path,
            {
                "schema_version": 1,
                "status": "succeeded",
                "request_id": request_id,
                "run_id": os.environ.get("BEES_TRAINING_RUN_ID", ""),
                "step": step,
                "model_path": str(model_path),
                **observation_identity,
                "completed_unix_seconds": time.time(),
            },
        )
        print(
            f"[Bees RL] Diagnostic model snapshot exported at step {step}: {model_path}",
            flush=True,
        )
    except Exception as exc:
        request_id = ""
        try:
            raw = json.loads(request_path.read_text(encoding="utf-8-sig"))
            if isinstance(raw, dict):
                request_id = str(raw.get("request_id", ""))
        except Exception:
            pass
        try:
            _atomic_json(
                response_path,
                {
                    "schema_version": 1,
                    "status": "failed",
                    "request_id": request_id,
                    "run_id": os.environ.get("BEES_TRAINING_RUN_ID", ""),
                    "error": f"{type(exc).__name__}: {exc}",
                    "completed_unix_seconds": time.time(),
                },
            )
        except OSError:
            pass
        print(
            f"[Bees RL] Diagnostic model snapshot failed: {type(exc).__name__}: {exc}",
            file=sys.stderr,
            flush=True,
        )
    finally:
        try:
            request_path.unlink()
        except FileNotFoundError:
            pass
        except OSError:
            pass
    return True


def _install_native_checkpoint_storage():
    """Write one optimizer archive; keep recovery and policy history separate.

    Only the Hub's private native learner opts in. Versioned files are
    published by rename, never modified in place, so queued evaluations and
    sealed job archives can safely share their immutable inode.
    """
    if os.environ.get("BEES_NATIVE_CHECKPOINT_STORAGE") != "1":
        return None
    from mlagents.trainers.model_saver.torch_model_saver import TorchModelSaver
    from mlagents.trainers.policy.checkpoint_manager import ModelCheckpointManager
    from mlagents.torch_utils import torch

    original_save = TorchModelSaver.save_checkpoint
    original_final = TorchModelSaver.copy_final_model
    numbered = re.compile(r"BeesRL1v1-([0-9]+)\.pt")
    from hashlib import sha256

    def file_digest(path):
        with path.open("rb") as stream:
            value = sha256()
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                value.update(block)
            return value.hexdigest()

    def link_or_copy(source, destination):
        try:
            os.link(source, destination)
        except OSError:
            # Filesystems without hard links retain the ordinary copy path.
            shutil.copyfile(source, destination)

    def save(self, behavior_name, step):
        if behavior_name != "BeesRL1v1":
            return original_save(self, behavior_name, step)
        root = Path(self.model_path)
        root.mkdir(parents=True, exist_ok=True)
        name = f"{behavior_name}-{step}"
        optimizer = root / (name + ".pt")
        policy = root / (name + ".onnx")
        with tempfile.TemporaryDirectory(prefix=".checkpoint-", dir=root) as scratch:
            scratch = Path(scratch)
            staged_optimizer = scratch / optimizer.name
            staged_policy = scratch / policy.name
            state = {name: module.state_dict() for name, module in self.modules.items()}
            torch.save(state, str(staged_optimizer))
            self.export(str(scratch / name), behavior_name)
            if not staged_policy.is_file() or staged_policy.stat().st_size == 0:
                raise RuntimeError("Bees checkpoint export is missing")
            canonical = scratch / "checkpoint.pt"
            link_or_copy(staged_optimizer, canonical)
            # A numbered filename alone cannot prove a matching ONNX and
            # optimizer after an interrupted same-step replacement.
            proof = scratch / (name + ".pair.json")
            proof.write_text(json.dumps({
                "schema_version": 1, "step": int(step),
                "checkpoint_sha256": file_digest(staged_optimizer),
                "model_sha256": file_digest(staged_policy),
            }, separators=(",", ":")) + "\n", encoding="utf-8")
            # Publish the pair's evidence before committing checkpoint.pt.
            # Recovery rejects partially replaced pairs by their digests.
            os.replace(staged_policy, policy)
            os.replace(staged_optimizer, optimizer)
            os.replace(proof, root / proof.name)
            os.replace(canonical, root / "checkpoint.pt")

        # ML-Agents can save twice at one step (interval and final). Its
        # retention queue must not later unlink the replacement at that path.
        rows = ModelCheckpointManager.get_checkpoints(behavior_name)
        rows[:] = [row for row in rows if
                   int(row["steps"]) != int(step)]

        # Keep the newest two complete optimizer checkpoints for local
        # recovery. The separate ONNX policy history retains its configured
        # ML-Agents cadence/window, and evaluation snapshots own their paths.
        candidates = []
        for p in root.iterdir():
            match = numbered.fullmatch(p.name)
            if match and p.is_file() and not p.is_symlink():
                candidates.append((int(match.group(1)), p))
        for _, p in sorted(candidates, reverse=True)[2:]:
            p.unlink()
        for proof in root.glob("BeesRL1v1-*.pair.json"):
            if not proof.with_name(proof.name.removesuffix(".pair.json") + ".pt").is_file():
                proof.unlink(missing_ok=True)
        return str(policy), [str(optimizer)]

    def final(self, source_nn_path):
        source = Path(source_nn_path)
        if source.parent != Path(self.model_path) or not re.fullmatch(
                r"BeesRL1v1-[0-9]+\.onnx", source.name):
            return original_final(self, source_nn_path)
        target = Path(str(self.model_path) + ".onnx")
        with tempfile.TemporaryDirectory(prefix=".final-model-", dir=target.parent) as scratch:
            staged = Path(scratch) / target.name
            link_or_copy(source, staged)
            os.replace(staged, target)

    TorchModelSaver.save_checkpoint = save
    TorchModelSaver.copy_final_model = final

    def restore():
        TorchModelSaver.save_checkpoint = original_save
        TorchModelSaver.copy_final_model = original_final

    return restore


def _install_model_snapshot_requests():
    """Service bundle snapshot requests from the trainer thread without stopping training."""

    request_value = os.environ.get(MODEL_SNAPSHOT_REQUEST_FILE_ENV, "").strip()
    response_value = os.environ.get(MODEL_SNAPSHOT_RESPONSE_FILE_ENV, "").strip()
    if not request_value or not response_value:
        return None

    from mlagents.trainers.trainer.rl_trainer import RLTrainer

    request_path = Path(request_value).expanduser().resolve()
    response_path = Path(response_value).expanduser().resolve()
    original = RLTrainer._maybe_save_model

    def maybe_save_model_with_snapshot(self, step_after_process: int) -> None:
        original(self, step_after_process)
        _handle_model_snapshot_request(self, request_path, response_path)

    RLTrainer._maybe_save_model = maybe_save_model_with_snapshot
    return original


def _install_threaded_trainer_failure_propagation(managed_stop_event=None, managed_stop_watcher=None):
    """Fail the learner process when ML-Agents' daemon trainer thread crashes.

    ML-Agents 1.1.0 otherwise prints an exception from trainer_update_func and leaves the
    environment/main thread running indefinitely. On a trainer-thread failure, interrupt the
    main thread, suppress final model/checkpoint writes from the failed in-memory state, and
    re-raise the original exception after learn.main() unwinds.
    """
    from mlagents.trainers.trainer_controller import TrainerController

    original_update = TrainerController.trainer_update_func
    original_save = TrainerController._save_models
    failure = {"exc_info": None}

    def guarded_trainer_update(controller, trainer):
        from mlagents import torch_utils

        try:
            # PyTorch's global default-device state is not safely transferable across
            # threads in 2.1.x. Establish a device context that is entered and exited
            # entirely on this trainer thread so all tensor factories used by ML-Agents
            # inherit the configured learner device without touching global mode state.
            with torch_utils.torch.device(torch_utils.default_device()):
                return original_update(controller, trainer)
        except BaseException:
            if failure["exc_info"] is None:
                failure["exc_info"] = sys.exc_info()
                print(
                    "[Bees RL] threaded trainer failed; aborting learner without writing "
                    "a checkpoint from the failed in-memory state.",
                    file=sys.stderr,
                    flush=True,
                )
                traceback.print_exception(*failure["exc_info"], file=sys.stderr)
                controller.kill_trainers = True
                _thread.interrupt_main()
            return None

    def guarded_save_models(controller):
        # Zero-local WAN waits can observe the stop file before the background
        # watcher. Retire that interrupt source before entering finalization so
        # a second KeyboardInterrupt cannot truncate checkpoint serialization.
        if managed_stop_event is not None:
            managed_stop_event.set()
        if managed_stop_watcher is not None:
            managed_stop_watcher.join()
        # ML-Agents 1.1.0 join_threads() joins each updater for only one second
        # before start_learning() calls _save_models() in its finally block.
        # A Bees PPO update can run much longer. Never serialize mutable policy
        # and optimizer state while that thread is still updating them.
        active_threads = [
            thread for thread in controller.trainer_threads if thread.is_alive()
        ]
        if active_threads:
            if not controller.kill_trainers:
                raise RuntimeError(
                    "refusing final checkpoint while trainer updates are still enabled"
                )
            started_waiting = time.perf_counter()
            next_report = started_waiting + 10.0
            print(
                "[Bees checkpoint] waiting for in-flight threaded PPO update "
                "to finish before saving optimizer state.",
                flush=True,
            )
            while active_threads:
                for thread in active_threads:
                    thread.join(timeout=1.0)
                active_threads = [
                    thread for thread in active_threads if thread.is_alive()
                ]
                now = time.perf_counter()
                if active_threads and now >= next_report:
                    print(
                        "[Bees checkpoint] still waiting for "
                        f"{len(active_threads)} trainer thread(s) after "
                        f"{now - started_waiting:.1f}s.",
                        flush=True,
                    )
                    next_report = now + 10.0
            print(
                "[Bees checkpoint] threaded PPO update stopped after "
                f"{time.perf_counter() - started_waiting:.3f}s.",
                flush=True,
            )
        if failure["exc_info"] is not None:
            print(
                "[Bees RL] skipping final model/checkpoint save because the threaded trainer "
                "failed; the last durable checkpoint remains authoritative.",
                file=sys.stderr,
                flush=True,
            )
            return None
        # ML-Agents writes checkpoint.pt directly. A second managed-stop or
        # console interrupt during serialization can leave an unreadable file.
        # Only defer interrupts while the final save owns the checkpoint; prior
        # trainer/worker shutdown remains fully interruptible.
        saved_handlers = {}
        signals_to_defer = [signal.SIGINT]
        if os.name == "nt" and hasattr(signal, "SIGBREAK"):
            signals_to_defer.append(signal.SIGBREAK)
        started = time.perf_counter()
        try:
            for sig in signals_to_defer:
                saved_handlers[sig] = signal.getsignal(sig)
                signal.signal(sig, signal.SIG_IGN)
            print("[Bees checkpoint] ML-Agents final save started.", flush=True)
            return original_save(controller)
        finally:
            for sig, handler in saved_handlers.items():
                signal.signal(sig, handler)
            print(
                f"[Bees checkpoint] ML-Agents final save returned after "
                f"{time.perf_counter() - started:.3f}s.",
                flush=True,
            )

    TrainerController.trainer_update_func = guarded_trainer_update
    TrainerController._save_models = guarded_save_models
    return original_update, original_save, failure


def _restore_threaded_trainer_failure_propagation(state) -> None:
    if state is None:
        return
    from mlagents.trainers.trainer_controller import TrainerController

    original_update, original_save, _failure = state
    TrainerController.trainer_update_func = original_update
    TrainerController._save_models = original_save


def _start_managed_stop_watcher():
    """Interrupt the trainer main thread when its supervisor requests a final checkpoint."""
    path = os.environ.get(MANAGED_STOP_FILE_ENV, "").strip()
    if not path:
        return None, None
    stop_event = threading.Event()

    def watch() -> None:
        while not stop_event.wait(MANAGED_STOP_POLL_SECONDS):
            if os.path.isfile(path):
                print(
                    "[Bees checkpoint] managed stop request observed by learner; "
                    "interrupting for graceful final checkpoint.",
                    flush=True,
                )
                _thread.interrupt_main()
                return

    watcher = threading.Thread(
        target=watch,
        name="bees-managed-stop-watcher",
        daemon=True,
    )
    watcher.start()
    return stop_event, watcher


def main() -> None:
    (
        trainer_args,
        torch_threads,
        batch_inference,
        cpu_inference,
        optimization_options,
    ) = _extract_bees_options(sys.argv[1:])
    trainer_args = _ensure_results_dir(trainer_args)

    if cpu_inference and not batch_inference:
        raise SystemExit(
            f"{CPU_INFERENCE_FLAG} requires {BATCH_INFERENCE_FLAG}; "
            "hybrid CPU inference is implemented by the cross-worker batching path."
        )

    # Install the managed tee before ML-Agents configures logging. Python logging handlers bind
    # their output stream when they are created; installing this later leaves ML-Agents summaries
    # pointed at the original stderr and learner-live.log sees only ordinary Bees print() calls.
    live_log_streams = _install_managed_live_log()

    import mlagents.trainers
    import mlagents.trainers.subprocess_env_manager as subprocess_env_manager_module
    from mlagents import torch_utils
    from mlagents.trainers import learn
    from mlagents.trainers.env_manager import EnvManager
    from mlagents.trainers.subprocess_env_manager import SubprocessEnvManager
    from bees_mlagents_ppo_compat import (
        configure_poca_learner_optimizations,
        install_continuous_sigma_guard,
        install_inactive_continuous_action_masking,
        install_value_estimate_key_fix,
        restore_continuous_sigma_guard,
        restore_inactive_continuous_action_masking,
        restore_value_estimate_key,
    )
    from bees_mlagents_structured_policy import (
        install_structured_policy,
        restore_structured_policy,
    )

    actual_version = mlagents.trainers.__version__
    if actual_version != EXPECTED_MLAGENTS_VERSION:
        raise RuntimeError(
            "Training/bees_mlagents_learn.py patches ML-Agents checkpoint loading "
            f"and optional batching for version {EXPECTED_MLAGENTS_VERSION}, but version "
            f"{actual_version} is installed. Verify the newer internals before changing "
            "this version guard."
        )

    configured_optimizations = configure_poca_learner_optimizations(
        **optimization_options
    )
    structured_policy_state = install_structured_policy()
    original_explicit_outcome_elo = _install_explicit_outcome_elo()
    original_value_estimate_key = None
    original_sigma_forward = None
    try:
        original_value_estimate_key = install_value_estimate_key_fix()
        install_inactive_continuous_action_masking()
        original_sigma_forward = install_continuous_sigma_guard()
    except Exception:
        restore_continuous_sigma_guard(original_sigma_forward)
        restore_inactive_continuous_action_masking()
        restore_value_estimate_key(original_value_estimate_key)
        _restore_explicit_outcome_elo(original_explicit_outcome_elo)
        restore_structured_policy(structured_policy_state)
        raise
    print("[Bees RL] Structured shared-faction entity/weapon policy: enabled")
    print("[Bees RL] Critic: standard ML-Agents MA-POCA (NOT factorized)")
    print("[Bees RL] PPO: actor and critic update every minibatch of every epoch; "
          "effective minibatch count is logged at PPO update begin")
    print("[Bees RL] MA-POCA inverse-group-size gradient balancing: enabled")
    print("[Bees RL] Inactive weapon-action masking: enabled")
    print("[Bees RL] Continuous sigma guard: enabled")
    print("[Bees RL] PPO/POCA value-estimate/return buffer key separation: enabled")
    print("[Bees RL] Self-play ELO explicit battle-outcome classification: enabled")
    print(
        "[Bees RL] PPO execution optimizations: "
        f"sync_cleanup={'on' if configured_optimizations.effective_sync_cleanup else 'off'} "
        f"stream_shards={configured_optimizations.stream_shards} "
        f"prefetch={'on' if configured_optimizations.minibatch_prefetch else 'off'} "
        f"critic_baseline_overlap={'on' if configured_optimizations.critic_baseline_overlap else 'off'} "
        f"cuda_graphs={'on' if configured_optimizations.cuda_graphs else 'off'} "
        f"learner_bf16={'requested' if os.environ.get('BEES_LEARNER_BF16') == '1' else 'off'} "
        f"fused_losses={'requested' if os.environ.get('BEES_LEARNER_FUSED_LOSSES') == '1' else 'off'} "
        f"sdpa={'requested' if os.environ.get('BEES_LEARNER_SDPA') == '1' else 'off'} "
        f"profile_once={'on' if configured_optimizations.profile_once else 'off'} "
        f"detailed_diagnostics={'on' if configured_optimizations.diagnostics_enabled else 'off'}"
    )

    if torch_threads is not None:
        torch_utils.torch.set_num_threads(torch_threads)
        if torch_utils.torch.get_num_interop_threads() != 1:
            torch_utils.torch.set_num_interop_threads(1)
        print(f"[Bees RL] PyTorch intra-op threads: {torch_threads}; inter-op: 1")

    original_queue_steps = None
    original_env_step = None
    original_process_step_infos = None
    original_worker = None
    if batch_inference:
        original_worker = _install_sampled_worker_timers()
        original_queue_steps = _install_batched_inference(
            cpu_inference=cpu_inference
        )
        original_env_step, original_process_step_infos = _install_fast_env_manager()
        print("[Bees RL] Cross-worker policy inference batching: enabled")
        print("[Bees RL] Slim subprocess action IPC: enabled")
        print(
            f"[Bees RL] Worker timer transfer: every "
            f"{WORKER_TIMER_SAMPLE_STEPS} steps"
        )
        print("[Bees RL] Blocking Unity-worker wait: enabled")
        if cpu_inference:
            print(
                "[Bees RL] Hybrid devices: trainer/optimizer uses --torch-device; "
                "environment inference uses synchronized CPU actor replicas"
            )

    original_torch_load = torch_utils.torch.load

    def device_safe_torch_load(*args, **kwargs):
        kwargs.setdefault("map_location", torch_utils.default_device())
        return original_torch_load(*args, **kwargs)

    previous_argv = sys.argv
    previous_sigbreak_handler = _install_windows_break_interrupt()
    managed_stop_event, managed_stop_watcher = _start_managed_stop_watcher()
    threaded_failure_state = _install_threaded_trainer_failure_propagation(
        managed_stop_event, managed_stop_watcher
    )
    original_maybe_save_model = _install_model_snapshot_requests()
    from bees_hub_checkpoint_evaluation import install_checkpoint_publisher
    checkpoint_storage = _install_native_checkpoint_storage()
    checkpoint_publisher = install_checkpoint_publisher()
    original_trainer_advance = _install_managed_learner_progress_marker()
    torch_utils.torch.load = device_safe_torch_load
    sys.argv = [previous_argv[0], *trainer_args]
    threaded_failure = None
    try:
        learn.main()
        if threaded_failure_state is not None:
            threaded_failure = threaded_failure_state[2]["exc_info"]
    finally:
        sys.argv = previous_argv
        _restore_managed_live_log(live_log_streams)
        if managed_stop_event is not None:
            managed_stop_event.set()
        if managed_stop_watcher is not None:
            managed_stop_watcher.join(timeout=1.0)
        if previous_sigbreak_handler is not None:
            signal.signal(signal.SIGBREAK, previous_sigbreak_handler)
        if checkpoint_publisher is not None:
            checkpoint_publisher()
        if checkpoint_storage is not None:
            checkpoint_storage()
        if original_maybe_save_model is not None:
            from mlagents.trainers.trainer.rl_trainer import RLTrainer
            RLTrainer._maybe_save_model = original_maybe_save_model
        if original_trainer_advance is not None:
            from mlagents.trainers.trainer_controller import TrainerController
            TrainerController.advance = original_trainer_advance
        _restore_threaded_trainer_failure_propagation(threaded_failure_state)
        torch_utils.torch.load = original_torch_load
        restore_continuous_sigma_guard(original_sigma_forward)
        restore_inactive_continuous_action_masking()
        restore_value_estimate_key(original_value_estimate_key)
        _restore_explicit_outcome_elo(original_explicit_outcome_elo)
        restore_structured_policy(structured_policy_state)
        if original_queue_steps is not None:
            SubprocessEnvManager._queue_steps = original_queue_steps
        if original_env_step is not None:
            SubprocessEnvManager._step = original_env_step
        if original_process_step_infos is not None:
            EnvManager._process_step_infos = original_process_step_infos
        if original_worker is not None:
            subprocess_env_manager_module.worker = original_worker

    if threaded_failure is not None:
        _exc_type, exc, tb = threaded_failure
        raise exc.with_traceback(tb)


if __name__ == "__main__":
    main()