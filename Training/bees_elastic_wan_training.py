"""Elastic WAN actor/learner support for Bees ML-Agents 1.1.0.

Exeter keeps its ordinary local Unity environments while accepting zero to twelve WAN actor
machines. Each remote actor independently declares its local environment count.
Remote worker IDs live in fixed session-negotiated slots so actors may join, leave, or change local environment
counts without renumbering another machine's trajectories.

The central ML-Agents process remains the only optimizer/checkpoint owner. Remote actors still use
the authenticated loopback/SSH transport and policy-version checks implemented by
``bees_wan_actor_training``; this module adds elastic registration, local+remote hybrid rollout
collection, stale-actor leases, and capacity diagnostics.
"""

from __future__ import annotations

import collections
import json
import math
import os
from pathlib import Path
import secrets
import queue
import threading
import time
from dataclasses import dataclass
from typing import Any, Deque, Dict, List, Mapping, Optional, Sequence, Tuple

import bees_wan_actor_training as base
from bees_runtime_capacity import MAX_NATIVE_REMOTE_ENVS, WAN_STATUS_MAX_BYTES
from bees_process_safety import write_managed_health
from bees_log_categories import log_category


MAX_REMOTE_ACTORS = 64
MAX_BROKER_ACTORS = MAX_REMOTE_ACTORS + 8
MAX_ENVS_PER_ACTOR = 64
DEFAULT_MAX_REMOTE_ACTORS = 12
DEFAULT_MIN_REMOTE_ACTORS = 0
DEFAULT_ACTOR_LEASE_SECONDS = 120.0
DIAGNOSTIC_INTERVAL_SECONDS = 60.0
CAPACITY_SETTLE_SECONDS = 180.0
CAPACITY_BENEFICIAL_GAIN = 0.08
CAPACITY_SATURATION_GAIN = 0.03
TRAINING_RATE_WINDOW_SECONDS = 180.0
REMOTE_RATE_WINDOW_SECONDS = 60.0

WAN_ACTORS_FLAG = base.WAN_ACTORS_FLAG
WAN_MIN_ACTORS_FLAG = base.WAN_MIN_ACTORS_FLAG
WAN_BROKER_PORT_FLAG = base.WAN_BROKER_PORT_FLAG
WAN_AUTH_TOKEN_FILE_FLAG = base.WAN_AUTH_TOKEN_FILE_FLAG
WAN_MAX_QUEUED_BATCHES_FLAG = base.WAN_MAX_QUEUED_BATCHES_FLAG
WAN_LEASE_SECONDS_FLAG = "--bees-wan-actor-lease-seconds"
WAN_DIAGNOSTICS_FLAG = "--bees-wan-worker-diagnostics"
WAN_WORKER_STRIDE_FLAG = "--bees-wan-worker-stride"
THREADED_FLAG = "--bees-threaded"
POLICY_LAG_FLAG = "--bees-max-policy-lag"
MAX_THREADED_POLICY_LAG = 2147483647
DEFAULT_THREADED_MAX_POLICY_LAG = MAX_THREADED_POLICY_LAG
BUILD_ID_ENV = "BEES_TRAINING_BUILD_ID"
RUN_ID_ENV = "BEES_TRAINING_RUN_ID"
COMPATIBILITY_KEY_ENV = "BEES_TRAINING_COMPATIBILITY_KEY"
ENVIRONMENT_ID_ENV = "BEES_TRAINING_ENVIRONMENT_ID"


@dataclass(frozen=True)
class ElasticWanOptions:
    max_actors: int = 0
    min_actors: int = DEFAULT_MIN_REMOTE_ACTORS
    broker_port: int = base.DEFAULT_BROKER_PORT
    auth_token_file: Optional[str] = None
    max_queued_batches: int = base.DEFAULT_MAX_QUEUED_BATCHES
    actor_lease_seconds: float = DEFAULT_ACTOR_LEASE_SECONDS
    worker_diagnostics: bool = True
    worker_stride: int = MAX_ENVS_PER_ACTOR

    def __post_init__(self):
        if type(self.worker_stride) is not int or not MAX_ENVS_PER_ACTOR <= self.worker_stride <= MAX_NATIVE_REMOTE_ENVS:
            raise ValueError("Invalid elastic WAN worker slot width.")

    @property
    def enabled(self) -> bool:
        return self.max_actors > 0

    # Compatibility properties used by the shared authenticated broker implementation.
    @property
    def actor_count(self) -> int:
        return self.max_actors

    @property
    def envs_per_actor(self) -> int:
        return self.worker_stride

    @property
    def total_envs(self) -> int:
        return self.max_actors * self.worker_stride


def _read_value(argv: Sequence[str], index: int, flag: str) -> Tuple[Optional[str], int]:
    argument = argv[index]
    if argument == flag:
        if index + 1 >= len(argv) or argv[index + 1].startswith("--"):
            raise SystemExit(f"{flag} requires a value.")
        return argv[index + 1], index + 2
    prefix = flag + "="
    if argument.startswith(prefix):
        value = argument[len(prefix) :]
        if not value:
            raise SystemExit(f"{flag} requires a value.")
        return value, index + 1
    return None, index


def _whole_number(value: str, flag: str, *, minimum: int, maximum: Optional[int] = None) -> int:
    try:
        parsed = int(value)
    except ValueError as exc:
        raise SystemExit(f"{flag} requires a whole number; got {value!r}.") from exc
    if parsed < minimum or (maximum is not None and parsed > maximum):
        bounds = f">={minimum}" if maximum is None else f"between {minimum} and {maximum}"
        raise SystemExit(f"{flag} must be {bounds}; got {parsed}.")
    return parsed


def _boolean(value: str, flag: str) -> bool:
    lowered = value.lower()
    if lowered not in ("true", "false"):
        raise SystemExit(f"{flag} requires true or false.")
    return lowered == "true"


def _positive_float(value: str, flag: str) -> float:
    try:
        parsed = float(value)
    except ValueError as exc:
        raise SystemExit(f"{flag} requires a positive number; got {value!r}.") from exc
    if parsed <= 0:
        raise SystemExit(f"{flag} requires a positive number; got {value!r}.")
    return parsed


def extract_threaded_options(
    argv: Sequence[str],
) -> Tuple[List[str], bool, int]:
    """Strip Bees' threaded-training controls before ordinary ML-Agents parsing."""
    cleaned: List[str] = []
    enabled: Optional[bool] = None
    policy_lag: Optional[int] = None
    index = 0
    while index < len(argv):
        argument = argv[index]
        if argument == THREADED_FLAG:
            if enabled is not None:
                raise SystemExit(f"{THREADED_FLAG} may be specified only once.")
            enabled = True
            index += 1
            continue

        threaded_prefix = THREADED_FLAG + "="
        if argument.startswith(threaded_prefix):
            if enabled is not None:
                raise SystemExit(f"{THREADED_FLAG} may be specified only once.")
            raw = argument[len(threaded_prefix):].strip().lower()
            if raw in ("1", "true", "on", "yes"):
                enabled = True
            elif raw in ("0", "false", "off", "no"):
                enabled = False
            else:
                raise SystemExit(
                    f"{THREADED_FLAG} must be true/false or on/off; got {raw!r}."
                )
            index += 1
            continue

        raw_lag, next_index = _read_value(argv, index, POLICY_LAG_FLAG)
        if raw_lag is not None:
            if policy_lag is not None:
                raise SystemExit(f"{POLICY_LAG_FLAG} may be specified only once.")
            policy_lag = _whole_number(
                raw_lag,
                POLICY_LAG_FLAG,
                minimum=0,
                maximum=MAX_THREADED_POLICY_LAG,
            )
            index = next_index
            continue

        cleaned.append(argument)
        index += 1

    threaded = bool(enabled)
    if policy_lag is not None and not threaded:
        raise SystemExit(f"{POLICY_LAG_FLAG} requires {THREADED_FLAG}.")
    return (
        cleaned,
        threaded,
        DEFAULT_THREADED_MAX_POLICY_LAG if policy_lag is None else policy_lag,
    )


def extract_threaded_mode(argv: Sequence[str]) -> Tuple[List[str], bool]:
    """Compatibility wrapper for callers that only need the threaded toggle."""
    cleaned, enabled, _policy_lag = extract_threaded_options(argv)
    return cleaned, enabled


def extract_elastic_wan_options(argv: Sequence[str]) -> Tuple[List[str], ElasticWanOptions]:
    """Strip elastic WAN flags while preserving ordinary ML-Agents arguments.

    ``--bees-wan-actors`` is a slot ceiling, not the number of machines that must be online.
    Zero remote machines is therefore a normal runtime state while Exeter's local environments
    continue training.
    """
    cleaned: List[str] = []
    values: Dict[str, Any] = {
        "max_actors": 0,
        "min_actors": DEFAULT_MIN_REMOTE_ACTORS,
        "broker_port": base.DEFAULT_BROKER_PORT,
        "auth_token_file": None,
        "max_queued_batches": base.DEFAULT_MAX_QUEUED_BATCHES,
        "actor_lease_seconds": DEFAULT_ACTOR_LEASE_SECONDS,
        "worker_diagnostics": True,
    }
    seen = set()
    specs = (
        (
            WAN_ACTORS_FLAG,
            "max_actors",
            lambda value: _whole_number(
                value, WAN_ACTORS_FLAG, minimum=1, maximum=MAX_BROKER_ACTORS
            ),
        ),
        (
            WAN_MIN_ACTORS_FLAG,
            "min_actors",
            lambda value: _whole_number(
                value, WAN_MIN_ACTORS_FLAG, minimum=0, maximum=MAX_BROKER_ACTORS
            ),
        ),
        (
            WAN_BROKER_PORT_FLAG,
            "broker_port",
            lambda value: _whole_number(value, WAN_BROKER_PORT_FLAG, minimum=1, maximum=65535),
        ),
        (WAN_AUTH_TOKEN_FILE_FLAG, "auth_token_file", str),
        (
            WAN_MAX_QUEUED_BATCHES_FLAG,
            "max_queued_batches",
            lambda value: _whole_number(value, WAN_MAX_QUEUED_BATCHES_FLAG, minimum=1),
        ),
        (WAN_LEASE_SECONDS_FLAG, "actor_lease_seconds", lambda value: _positive_float(value, WAN_LEASE_SECONDS_FLAG)),
        (WAN_DIAGNOSTICS_FLAG, "worker_diagnostics", lambda value: _boolean(value, WAN_DIAGNOSTICS_FLAG)),
        (WAN_WORKER_STRIDE_FLAG, "worker_stride", lambda value: _whole_number(
            value, WAN_WORKER_STRIDE_FLAG, minimum=MAX_ENVS_PER_ACTOR, maximum=MAX_NATIVE_REMOTE_ENVS)),
    )

    index = 0
    while index < len(argv):
        matched = False
        for flag, key, converter in specs:
            raw, next_index = _read_value(argv, index, flag)
            if raw is None:
                continue
            if flag in seen:
                raise SystemExit(f"{flag} may be specified only once.")
            seen.add(flag)
            values[key] = converter(raw)
            index = next_index
            matched = True
            break
        if matched:
            continue
        if argv[index] == base.WAN_ENVS_PER_ACTOR_FLAG or argv[index].startswith(
            base.WAN_ENVS_PER_ACTOR_FLAG + "="
        ):
            raise SystemExit(
                f"{base.WAN_ENVS_PER_ACTOR_FLAG} is obsolete in elastic WAN mode; "
                "set --envs independently on each remote actor."
            )
        cleaned.append(argv[index])
        index += 1

    options = ElasticWanOptions(**values)
    if not options.enabled:
        if seen:
            raise SystemExit(
                f"{WAN_ACTORS_FLAG} is required when any other elastic WAN option is used."
            )
        return cleaned, options
    if not options.auth_token_file:
        raise SystemExit(f"{WAN_AUTH_TOKEN_FILE_FLAG} is required when {WAN_ACTORS_FLAG} is enabled.")
    if options.min_actors > options.max_actors:
        raise SystemExit(
            f"{WAN_MIN_ACTORS_FLAG}={options.min_actors} exceeds {WAN_ACTORS_FLAG}={options.max_actors}."
        )
    return cleaned, options


def actor_worker_ids(
    options: ElasticWanOptions,
    actor_id: int,
    env_count: int,
    remote_worker_base: int,
) -> Tuple[int, ...]:
    if not options.enabled:
        raise ValueError("elastic WAN actor topology is disabled")
    if not isinstance(actor_id, int) or isinstance(actor_id, bool) or not 0 <= actor_id < options.max_actors:
        raise ValueError(f"actor_id must be in [0,{options.max_actors - 1}]")
    if not isinstance(env_count, int) or isinstance(env_count, bool) or not 1 <= env_count <= options.worker_stride:
        raise ValueError(f"env_count must be in [1,{options.worker_stride}]")
    if not isinstance(remote_worker_base, int) or isinstance(remote_worker_base, bool) or remote_worker_base < 0:
        raise ValueError("remote_worker_base must be a non-negative integer")
    start = remote_worker_base + actor_id * options.worker_stride
    return tuple(range(start, start + env_count))


def classify_capacity(
    baseline_rate: Optional[float],
    current_rate: Optional[float],
    *,
    queue_ratio: float,
    backpressure_events: int,
) -> Tuple[str, Optional[float]]:
    if baseline_rate is None or current_rate is None or baseline_rate <= 0:
        return "warming-up", None
    gain = (current_rate - baseline_rate) / baseline_rate
    if gain >= CAPACITY_BENEFICIAL_GAIN:
        return "beneficial", gain
    if gain >= CAPACITY_SATURATION_GAIN:
        return "diminishing-returns", gain
    if queue_ratio >= 0.25 or backpressure_events > 0:
        return "exeter-saturated", gain
    return "no-measurable-gain", gain


class CapacityDiagnostics:
    def __init__(self, local_envs: int):
        self.local_envs = int(local_envs)
        self._sample_lock = threading.RLock()
        self._trainer_samples: Deque[Tuple[float, int]] = collections.deque()
        # Coalesce uploads by monotonic second: the reporting window has
        # at most 61 buckets, regardless of actors or upload frequency.
        self._remote_samples: Deque[Tuple[int, int]] = collections.deque()
        self._last_report = 0.0
        self._remote_actors = 0
        self._remote_envs = 0
        self._backpressure_total = 0
        self._backpressure_samples: Deque[Tuple[int, int]] = collections.deque()
        self._backpressure_at_topology = 0
        self._pending: Optional[Dict[str, Any]] = None

    @staticmethod
    def _prune(samples: Deque[Tuple[float, int]], now: float, horizon: float) -> None:
        while len(samples) > 2 and samples[1][0] < now - horizon:
            samples.popleft()

    def trainer_rate(self, now: Optional[float] = None) -> Optional[float]:
        with self._sample_lock:
            current = time.monotonic() if now is None else now
            self._prune(self._trainer_samples, current, TRAINING_RATE_WINDOW_SECONDS)
            if len(self._trainer_samples) < 2:
                return None
            first_time, first_step = self._trainer_samples[0]
            last_time, last_step = self._trainer_samples[-1]
            if current - last_time >= TRAINING_RATE_WINDOW_SECONDS:
                return 0.0
            elapsed = max(current, last_time) - first_time
            if elapsed <= 1.0 or last_step < first_step:
                return None
            return (last_step - first_step) / elapsed

    @staticmethod
    def _prune_counts(samples, now):
        cutoff = int(now - REMOTE_RATE_WINDOW_SECONDS)
        while samples and samples[0][0] < cutoff:
            samples.popleft()

    @staticmethod
    def _add_count(samples, now, count):
        second = int(now)
        if samples and samples[-1][0] == second:
            _, previous = samples[-1]
            samples[-1] = (second, previous + count)
        else:
            samples.append((second, count))
        CapacityDiagnostics._prune_counts(samples, now)

    def remote_rate(self, now: Optional[float] = None) -> float:
        with self._sample_lock:
            current = time.monotonic() if now is None else now
            self._prune_counts(self._remote_samples, current)
            if not self._remote_samples:
                return 0.0
            elapsed = max(1.0, current - self._remote_samples[0][0])
            return sum(value for _, value in self._remote_samples) / elapsed

    def observe_trainer_step(self, step: int) -> None:
        if not isinstance(step, int) or isinstance(step, bool) or step < 0:
            return
        with self._sample_lock:
            now = time.monotonic()
            if self._trainer_samples and step < self._trainer_samples[-1][1]:
                self._trainer_samples.clear()
            if not self._trainer_samples or step != self._trainer_samples[-1][1]:
                # Keep the latest step per second, while retaining the
                # first observation of a freshly started/reset trainer.
                if (len(self._trainer_samples) > 1
                        and int(self._trainer_samples[-1][0]) == int(now)):
                    self._trainer_samples[-1] = (now, step)
                else:
                    self._trainer_samples.append((now, step))
            self._prune(self._trainer_samples, now, TRAINING_RATE_WINDOW_SECONDS)

    def observe_remote_batch(self, step_count: int) -> None:
        if step_count <= 0:
            return
        with self._sample_lock:
            self._add_count(self._remote_samples, time.monotonic(), int(step_count))

    def observe_backpressure(self, now: Optional[float] = None) -> None:
        with self._sample_lock:
            current = time.monotonic() if now is None else float(now)
            self._backpressure_total += 1
            self._add_count(self._backpressure_samples, current, 1)

    def backpressure_recent(
        self,
        now: Optional[float] = None,
    ) -> Tuple[int, float]:
        with self._sample_lock:
            current = time.monotonic() if now is None else float(now)
            self._prune_counts(self._backpressure_samples, current)
            count = sum(value for _, value in self._backpressure_samples)
            per_minute = count * 60.0 / max(1.0, REMOTE_RATE_WINDOW_SECONDS)
            return count, per_minute

    def topology_changed(self, actor_count: int, remote_envs: int) -> None:
        now = time.monotonic()
        previous_envs = self._remote_envs
        baseline = self.trainer_rate(now)
        self._remote_actors = actor_count
        self._remote_envs = remote_envs
        if remote_envs > previous_envs:
            self._pending = {
                "at": now,
                "from_envs": previous_envs,
                "to_envs": remote_envs,
                "baseline": baseline,
                "backpressure": self._backpressure_total,
                "reported": False,
            }
        elif remote_envs < previous_envs:
            self._pending = None
        log_category("wan-capacity",
            f"[Bees WAN capacity] topology local_envs={self.local_envs} "
            f"remote_actors={actor_count} remote_envs={remote_envs} "
            f"total_envs={self.local_envs + remote_envs}."
        )

    def maybe_report(self, queue_size: int, queue_capacity: int) -> None:
        now = time.monotonic()
        if self._last_report and now - self._last_report < DIAGNOSTIC_INTERVAL_SECONDS:
            return
        self._last_report = now
        trainer_rate = self.trainer_rate(now)
        remote_rate = self.remote_rate(now)
        queue_ratio = queue_size / max(1, queue_capacity)
        backpressure_recent, backpressure_per_minute = self.backpressure_recent(now)
        log_category("wan-capacity",
            "[Bees WAN capacity] "
            f"remote_actors={self._remote_actors} remote_envs={self._remote_envs} "
            f"trainer_steps_per_sec={(f'{trainer_rate:.1f}' if trainer_rate is not None else 'warming')} "
            f"remote_rollout_steps_per_sec={remote_rate:.1f} "
            f"queue={queue_size}/{queue_capacity} "
            f"backpressure_total={self._backpressure_total} "
            f"backpressure_60s={backpressure_recent} "
            f"backpressure_per_min={backpressure_per_minute:.1f}."
        )

        pending = self._pending
        if pending is None or pending["reported"] or now - pending["at"] < CAPACITY_SETTLE_SECONDS:
            return
        backpressure = self._backpressure_total - int(pending["backpressure"])
        status, gain = classify_capacity(
            pending["baseline"],
            trainer_rate,
            queue_ratio=queue_ratio,
            backpressure_events=backpressure,
        )
        gain_text = "unknown" if gain is None else f"{gain * 100.0:+.1f}%"
        log_category("wan-capacity",
            "[Bees WAN capacity] marginal-test "
            f"remote_envs={pending['from_envs']}->{pending['to_envs']} "
            f"gain={gain_text} status={status}."
        )
        if status == "exeter-saturated":
            log_category("wan-capacity",
                "[Bees WAN capacity] CAPACITY LIMIT LIKELY: the newest remote capacity did not "
                "materially increase trainer steps/sec while Exeter showed queued/backpressured "
                "rollouts. Additional workers are unlikely to improve training speed."
            )
        elif status == "no-measurable-gain":
            log_category("wan-capacity",
                "[Bees WAN capacity] No measurable trainer-speed gain from the newest remote "
                "capacity, but Exeter is not showing sustained queue pressure; the added actor may "
                "be slow or the sample may be noisy rather than centrally saturated."
            )
        pending["reported"] = True


class _ExperienceFrameQueue(queue.Queue):
    """Compact reservoir; account stored frames under the queue's own mutex."""
    def __init__(self):
        super().__init__(maxsize=0)
        self.bytes = self.steps = self.local_frames = 0

    def _account(self, item, sign):
        self.bytes += sign * int(item.get("estimated_bytes", 1024))
        self.steps += sign * int(item.get("step_count", 0))
        self.local_frames += sign * int(item.get("_local_mapping",0)
                                        or hasattr(item.get("serialized_payload"), "fd"))

    def _put(self, item):
        super()._put(item)
        self._account(item, 1)

    def _get(self):
        item = super()._get()
        self._account(item, -1)
        return item

    def restore_prefix_locked(self, items):
        for item in reversed(items):
            self.queue.appendleft(item)
            self._account(item, 1)

    def usage(self):
        with self.mutex:
            return self.bytes, self.steps, self.local_frames


class ElasticWanBroker(base.WanActorBroker):
    def __init__(
        self,
        options: ElasticWanOptions,
        run_options: Any,
        auth_token: str,
        local_envs: int,
        *,
        threaded_mode: bool = False,
        max_policy_lag: int = 0,
    ):
        super().__init__(options, run_options, auth_token)
        if (
            not isinstance(max_policy_lag, int)
            or isinstance(max_policy_lag, bool)
            or max_policy_lag < 0
        ):
            raise ValueError("max_policy_lag must be a non-negative integer")
        self.options = options
        self.local_envs = int(local_envs)
        self.remote_worker_base = self.local_envs
        self.threaded_mode = bool(threaded_mode)
        self.max_policy_lag = int(max_policy_lag)
        from bees_wan_transport import hybrid_self_play_ratio
        self._hybrid_self_play_ratio = hybrid_self_play_ratio(run_options)
        from bees_wan_transport import curriculum_from_options, supports_full_team_returns
        self._curriculum = curriculum_from_options(run_options)
        self._curriculum_stage = self._curriculum["initial_stage"] if self._curriculum else None
        from bees_curriculum_opponents import ENV as CURRICULUM_OPPONENT_ENV
        self._curriculum_boundary_managed = bool(os.environ.get(CURRICULUM_OPPONENT_ENV))
        if self._curriculum and (not self.threaded_mode or self.local_envs or
                self._hybrid_self_play_ratio is None or not all(
                    supports_full_team_returns(settings) for settings in run_options.behaviors.values())):
            raise ValueError("Bees curriculum requires isolated hybrid self-play with observed full-team returns (gamma=lambda=1).")
        self._curriculum_steps = collections.Counter()
        self._curriculum_window = collections.Counter()
        self._curriculum_weighted_window = collections.Counter()
        self._curriculum_replay_probability = (
            float(self._curriculum["stages"][self._curriculum_stage - 1]["replay_fraction"])
            if self._curriculum else None
        )
        if self._curriculum_replay_probability:
            self._curriculum_replay_probability = min(0.999, max(0.001, self._curriculum_replay_probability))
        if self._hybrid_self_play_ratio is not None and (not self.threaded_mode or self.local_envs):
            raise ValueError("Hybrid self-play requires the isolated threaded collector pipeline.")
        self._policy_cycle = 0
        self._learner_updates_by_version = {}
        self._published_learner_update = 0
        self._policy_lag_steps = collections.Counter()
        self._battle_duration_steps = collections.Counter()
        self._collector_discard_steps = collections.Counter()
        self._collector_discard_by_actor = {}
        self._accepted_stale_batches = 0
        self._accepted_stale_steps = 0
        self._consumed_stale_trajectories = 0
        self._consumed_stale_steps = 0
        self._discarded_stale_batches = 0
        self._discarded_stale_steps = 0
        self._discarded_stale_trajectories = 0
        self._discarded_stale_trajectory_steps = 0
        self._last_lag_report = 0.0
        build_id = os.environ.get(BUILD_ID_ENV, "").strip()
        compatibility_key = os.environ.get(COMPATIBILITY_KEY_ENV, "").strip().lower()
        environment_id = os.environ.get(ENVIRONMENT_ID_ENV, "").strip().lower()
        run_id = str(run_options.checkpoint_settings.run_id).strip()
        environment_run_id = os.environ.get(RUN_ID_ENV, "").strip()
        if not build_id:
            raise RuntimeError("Elastic WAN learner requires managed build identity")
        if len(compatibility_key) != 64 or any(
            ch not in "0123456789abcdef" for ch in compatibility_key
        ):
            raise RuntimeError("Elastic WAN learner requires a 64-hex compatibility identity")
        if len(environment_id) != 64 or any(
            ch not in "0123456789abcdef" for ch in environment_id
        ):
            raise RuntimeError("Elastic WAN learner requires a 64-hex environment identity")
        if not run_id:
            raise RuntimeError("Elastic WAN learner requires a non-empty run identity")
        if environment_run_id and environment_run_id != run_id:
            raise RuntimeError(
                f"Elastic WAN learner run identity mismatch: env={environment_run_id!r} "
                f"trainer={run_id!r}"
            )
        self.release_identity = {
            "build_id": build_id,
            "run_id": run_id,
            "compatibility_key": compatibility_key,
            "environment_id": environment_id,
        }
        hub_job_id = os.environ.get("BEES_HUB_WAN_JOB_ID", "").strip()
        if hub_job_id:
            self.release_identity["learner_job_id"] = hub_job_id
        self._reference_behavior_specs: Optional[Dict[str, Any]] = None
        self._reference_signatures: Optional[Dict[str, Any]] = None
        self._claims: Dict[str, Dict[str, Any]] = {}
        self._consumed_steps_by_actor: Dict[int, int] = collections.defaultdict(int)
        # Group identity travels with the admitted trajectory, not the reusable slot.
        self._consumed_steps_by_group: Dict[str, int] = collections.defaultdict(int)
        self._accepted_steps_by_group: Dict[str, int] = collections.defaultdict(int)
        self._ppo_delivered_steps_by_group: Dict[str, int] = collections.defaultdict(int)
        self._accepted_steps_by_team: Dict[str, int] = collections.defaultdict(int)
        self._accepted_ghost_steps_total = 0
        self._ppo_delivered_steps_total = 0
        # One receipt per sequential upload lane, bounded by actor slots.
        # Preserve the last acknowledgement over capacity re-registration.
        self._upload_receipts = {}
        self._duplicate_uploads_total = 0
        # Include all admitted, not-yet-dequeued remote experiences, including
        # batches already transferred to ML-Agents' unbounded trajectory queues.
        # Limiting only the HTTP broker queue left gigabytes queued downstream.
        behaviors = getattr(run_options, "behaviors", {})
        buffer_sizes = [
            int(settings.hyperparameters.buffer_size)
            for settings in behaviors.values()
            if getattr(getattr(settings, "hyperparameters", None), "buffer_size", 0) > 0
        ]
        self._pending_experience_limit = 2 * max(buffer_sizes, default=16384)
        self._curriculum_window_size = max(buffer_sizes, default=16384)
        # Keep a bounded working reservoir. Do not park producers across
        # an entire PPO buffer of useful headroom. Apply gradual regulation
        # only in the final quarter-buffer before the existing high-water
        # mark, without a latched all-machine pause. Memory/FD admission
        # and the decoded handoff window remain independently bounded.
        self._pool_supply_target_steps = 2 * self._curriculum_window_size
        self._pool_supply_resume_steps = (self._pool_supply_target_steps
                                          - max(1, self._curriculum_window_size//4))
        self._pool_memory = None
        self._pool_fd_capacity = 0
        self._pool_handoff_target_steps = max(8192, min(65536, self._curriculum_window_size//4))
        if (self.threaded_mode and self.max_policy_lag == MAX_THREADED_POLICY_LAG
                and self.local_envs == 0 and self._hybrid_self_play_ratio is not None
                and getattr(self, "preserve_compact_admission", False) and behaviors
                and all(supports_full_team_returns(settings) for settings in behaviors.values())):
            from bees_runtime_capacity import ExperiencePoolMemory, experience_pool_fd_limit
            self._pool_memory = ExperiencePoolMemory.create()
            if self._pool_memory is not None:
                fd_limit = experience_pool_fd_limit()
                self._pool_fd_capacity = max(1, fd_limit//2) if fd_limit is not None else 0
                self._trajectory_batches = _ExperienceFrameQueue()
                self._upload_rejections["experience_pool"] = 0
        self._pending_experiences = 0
        self._decoding_experiences = 0
        self._decode_admissions = {}
        self._learning_team_id: Optional[int] = None
        self._learning_team_epoch = 0
        self._pipeline_snapshot: Dict[str, int] = {}
        self._last_pipeline_report = 0.0
        self._last_hub_wan_report = 0.0
        self._trainer_step = 0
        self._optimizer_busy_seconds_total = 0.0
        self._fair_drain_cursor = 0
        self._topology_epoch = 0
        self._execution_revision = 0
        self._capacity_trial = None
        self._supply_trials = {}
        self._accepted_steps_by_actor = collections.defaultdict(int)
        self._counter_owners = {}
        self.diagnostics = CapacityDiagnostics(self.local_envs)

    def session_payload(self) -> Mapping[str, Any]:
        return {
            "protocol_version": base.WAN_PROTOCOL_VERSION,
            "raw_trajectory_upload": True,
            "adaptive_trajectory_upload": True,
            "idempotent_trajectory_upload": True,
            "parallel_supply_discovery": True,
            "demand_upload_admission": True,
            "explicit_actor_retirement": True,
            "prepared_poca_trajectories": self.threaded_mode,
            "external_trajectory_buffers": self.threaded_mode,
            "typed_trajectory_actions": self.threaded_mode,
            "indexed_group_action_fields": self.threaded_mode,
            "typed_trajectory_observations": self.threaded_mode,
            "typed_trajectory_observation_fields": self.threaded_mode,
            "native_block_trajectory_observations": self.threaded_mode,
            "native_block_observation_metadata": self.threaded_mode,
            "aligned_trajectory_buffers": self.threaded_mode,
            "experience_pool": self._pool_memory is not None,
            "experience_pool_reserve_bytes": self._pool_memory.reserve if self._pool_memory is not None else 0,
            "mlagents_version": base.EXPECTED_MLAGENTS_VERSION,
            "session_id": self.session_id,
            "max_actors": self.options.max_actors,
            "max_envs_per_actor": self.options.worker_stride,
            "remote_worker_base": self.remote_worker_base,
            "worker_stride": self.options.worker_stride,
            "capacity_envs": self.local_envs + self.options.total_envs,
            # Legacy compatibility keys for shared actor-side helpers.
            "actor_count": self.options.max_actors,
            "envs_per_actor": self.options.worker_stride,
            "min_actors": self.options.min_actors,
            "run_id": str(self.run_options.checkpoint_settings.run_id),
            "release_identity": dict(self.release_identity),
            "run_options": self.run_options,
            "curriculum_stage": self._curriculum_stage,
            "curriculum_replay_probability": self._curriculum_replay_probability,
            "threaded_training": self.threaded_mode,
            "max_policy_lag": self.max_policy_lag,
            "worker_diagnostics": self.options.worker_diagnostics,
        }

    def _validate_release_identity(self, payload: Mapping[str, Any]) -> None:
        actual_run_id = str(payload.get("run_id", "")).strip()
        actual_compatibility_key = str(payload.get("compatibility_key", "")).strip().lower()
        actual_environment_id = str(payload.get("environment_id", "")).strip().lower()
        if (
            actual_run_id != self.release_identity["run_id"]
            or actual_compatibility_key != self.release_identity["compatibility_key"]
            or actual_environment_id != self.release_identity["environment_id"]
            or ("learner_job_id" in self.release_identity and
                payload.get("learner_job_id") != self.release_identity["learner_job_id"])
        ):
            raise ValueError(
                "actor semantic release identity does not match the authoritative learner session"
            )

    def _validate_actor_id(self, value: Any) -> int:
        if not isinstance(value, int) or isinstance(value, bool) or not 0 <= value < self.options.max_actors:
            raise ValueError(f"actor_id must be in [0,{self.options.max_actors - 1}]")
        return value

    def _active_snapshot_locked(self, *, now: Optional[float] = None) -> Dict[int, int]:
        current = time.monotonic() if now is None else now
        expired = [
            actor_id
            for actor_id, record in self._registrations.items()
            if current - float(record.get("last_seen", record.get("registered_at", current)))
            > self.options.actor_lease_seconds
        ]
        if expired:
            for actor_id in expired:
                self._registrations.pop(actor_id, None)
            self._topology_epoch += 1
            snapshot = {
                int(actor_id): int(record["env_count"])
                for actor_id, record in self._registrations.items()
            }
            self.diagnostics.topology_changed(len(snapshot), sum(snapshot.values()))
        return {
            int(actor_id): int(record["env_count"])
            for actor_id, record in self._registrations.items()
        }

    def active_actor_snapshot(self) -> Dict[int, int]:
        self.ensure_server_alive()
        with self._condition:
            return self._active_snapshot_locked()

    def registered_actor_ids(self) -> Tuple[int, ...]:
        return tuple(sorted(self.active_actor_snapshot()))

    def set_reference_behavior_specs(self, behavior_specs: Mapping[str, Any]) -> None:
        if not behavior_specs:
            raise RuntimeError("Local Exeter environments expose no trainable behaviors")
        signatures = {
            str(name): base._behavior_spec_signature(spec)
            for name, spec in behavior_specs.items()
        }
        with self._condition:
            if self._reference_signatures is not None and signatures != self._reference_signatures:
                raise RuntimeError("Local behavior specifications changed during one WAN trainer session")
            self._reference_behavior_specs = dict(behavior_specs)
            self._reference_signatures = signatures

    def merged_behavior_specs(self) -> Mapping[str, Any]:
        with self._condition:
            if self._reference_behavior_specs is not None:
                return dict(self._reference_behavior_specs)
            snapshot = self._active_snapshot_locked()
            if not snapshot:
                raise RuntimeError("No local or remote behavior specifications are available")
            first = self._registrations[next(iter(snapshot))]
            return dict(first["behavior_specs"])

    def _expire_claims_locked(self, now: float) -> None:
        stale = [
            actor_key
            for actor_key, claim in self._claims.items()
            if now - float(claim.get("last_seen", now)) > self.options.actor_lease_seconds
        ]
        for actor_key in stale:
            self._claims.pop(actor_key, None)

    def claim_actor(self, payload: Mapping[str, Any]) -> int:
        self._validate_release_identity(payload)
        actor_key = payload.get("actor_key")
        if not isinstance(actor_key, str) or not actor_key or len(actor_key) > 128:
            raise ValueError("actor_key must be a non-empty string up to 128 characters")
        env_count = payload.get("env_count")
        if not isinstance(env_count, int) or isinstance(env_count, bool) or not 1 <= env_count <= self.options.worker_stride:
            raise ValueError(f"actor env_count must be in [1,{self.options.worker_stride}]")
        actor_instance_id = payload.get("actor_instance_id")
        if not isinstance(actor_instance_id, str) or not actor_instance_id or len(actor_instance_id) > 128:
            raise ValueError("actor_instance_id must be a non-empty string up to 128 characters")

        now = time.monotonic()
        with self._condition:
            self._active_snapshot_locked(now=now)
            self._expire_claims_locked(now)

            existing = self._claims.get(actor_key)
            if existing is not None:
                existing["last_seen"] = now
                existing["env_count"] = env_count
                existing["actor_instance_id"] = actor_instance_id
                return int(existing["actor_id"])

            for actor_id, record in self._registrations.items():
                if record.get("actor_key") == actor_key:
                    self._claims[actor_key] = {
                        "actor_id": int(actor_id),
                        "env_count": env_count,
                        "actor_instance_id": actor_instance_id,
                        "last_seen": now,
                    }
                    return int(actor_id)

            occupied = set(self._registrations)
            occupied.update(int(claim["actor_id"]) for claim in self._claims.values())
            actor_id = next(
                (candidate for candidate in range(self.options.max_actors) if candidate not in occupied),
                None,
            )
            if actor_id is None:
                raise RuntimeError(
                    f"all {self.options.max_actors} remote actor slots are currently in use"
                )
            self._claims[actor_key] = {
                "actor_id": actor_id,
                "env_count": env_count,
                "actor_instance_id": actor_instance_id,
                "last_seen": now,
            }
            return actor_id

    def register_actor(self, payload: Mapping[str, Any]) -> None:
        self._validate_release_identity(payload)
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        env_count = payload.get("env_count")
        if not isinstance(env_count, int) or isinstance(env_count, bool) or not 1 <= env_count <= self.options.worker_stride:
            raise ValueError(f"actor env_count must be in [1,{self.options.worker_stride}]")
        if payload.get("control_epoch") != self.control_epoch:
            raise base.StaleActorStateError(
                f"actor control epoch {payload.get('control_epoch')!r} != central epoch {self.control_epoch}"
            )
        density = payload.get("arenas_per_process", 1)
        if type(density) is not int or not 1 <= density <= 16:
            raise ValueError("Invalid arena density.")
        behavior_specs = payload.get("behavior_specs")
        if not isinstance(behavior_specs, Mapping) or not behavior_specs:
            raise ValueError("actor registration requires non-empty behavior_specs")
        if self._hybrid_self_play_ratio is not None:
            from bees_wan_transport import hybrid_self_play_behaviors
            expected = hybrid_self_play_behaviors(self._hybrid_self_play_ratio)
            if set(behavior_specs) != expected:
                raise ValueError(f"Hybrid self-play requires Unity roles {sorted(expected)}; rebuild the player and collectors.")
        signatures = {
            str(name): base._behavior_spec_signature(spec)
            for name, spec in behavior_specs.items()
        }
        actor_key = payload.get("actor_key")
        actor_instance_id = payload.get("actor_instance_id")
        supply_group = payload.get("supply_group", actor_key)
        if supply_group is not None and (
            not isinstance(supply_group, str) or not supply_group or len(supply_group) > 128
        ):
            raise ValueError("Invalid actor supply group.")
        if actor_key is not None and (
            not isinstance(actor_key, str) or not actor_key or len(actor_key) > 128
        ):
            raise ValueError("actor_key must be a non-empty string up to 128 characters")
        if actor_key is not None and (
            not isinstance(actor_instance_id, str)
            or not actor_instance_id
            or len(actor_instance_id) > 128
        ):
            raise ValueError("actor_instance_id must identify automatically assigned actors")

        now = time.monotonic()
        with self._condition:
            self._active_snapshot_locked(now=now)
            self._expire_claims_locked(now)
            previous = self._registrations.get(actor_id)
            if actor_key is not None:
                claim = self._claims.get(actor_key)
                owns_previous = (
                    previous is not None
                    and previous.get("actor_key") == actor_key
                    and previous.get("actor_instance_id") == actor_instance_id
                )
                if claim is None and not owns_previous:
                    raise base.ActorClaimRequiredError(
                        "actor has no active claim for the requested slot"
                    )
                if claim is not None and (
                    int(claim["actor_id"]) != actor_id
                    or claim.get("actor_instance_id") != actor_instance_id
                ):
                    raise ValueError("actor claim does not match requested slot or process")
                if previous is not None and previous.get("actor_key") not in (None, actor_key):
                    raise ValueError("actor slot is owned by another remote machine")
            elif previous is not None and previous.get("actor_key") is not None:
                raise ValueError("actor slot is owned by an automatically assigned remote machine")
            reference = self._reference_signatures
            if reference is None and self._registrations:
                reference = next(iter(self._registrations.values()))["signatures"]
            if reference is not None and signatures != reference:
                raise ValueError("actor behavior specifications differ from Exeter training environments")
            previous = self._registrations.get(actor_id)
            same_owner = previous is not None and (
                previous.get("actor_key") == actor_key
                and previous.get("actor_instance_id") == actor_instance_id
            )
            if same_owner and previous.get("supply_group") != supply_group:
                raise ValueError("A live actor cannot change its machine supply group.")
            if same_owner and previous.get("arenas_per_process", 1) != density:
                raise ValueError("A live actor cannot change its Unity arena density.")
            changed = not same_owner or int(previous["env_count"]) != env_count
            owner = (actor_key, actor_instance_id)
            if self._counter_owners.get(actor_id) != owner:
                self._counter_owners[actor_id] = owner
                self._accepted_steps_by_actor[actor_id] = 0
                self._consumed_steps_by_actor[actor_id] = 0
                self._collector_discard_by_actor.pop(actor_id, None)
                for lane in range(4):
                    self._upload_receipts.pop((actor_id, lane), None)
            if changed:
                self._execution_revision += 1
            revision = self._execution_revision if changed else previous["execution_revision"]
            self._registrations[actor_id] = {
                "behavior_specs": dict(behavior_specs),
                "signatures": signatures,
                "env_count": env_count,
                "arenas_per_process": density,
                "actor_key": actor_key,
                "actor_instance_id": actor_instance_id,
                "supply_group": supply_group,
                "registered_at": now,
                "last_seen": now,
                "execution_profile": previous.get("execution_profile") if same_owner else None,
                "execution_revision": revision,
            }
            if actor_key is not None:
                self._claims.pop(actor_key, None)
            if changed:
                self._topology_epoch += 1
                snapshot = self._active_snapshot_locked(now=now)
                self.diagnostics.topology_changed(len(snapshot), sum(snapshot.values()))
            self._condition.notify_all()

    def retire_actor(self, payload: Mapping[str, Any]) -> bool:
        """Release only the exact departing process's claim and registration.

        Already admitted trajectories retain their original policy identity
        and reservations; retirement neither discards them nor transfers
        ownership of an outstanding request to a replacement process.
        """
        self._validate_release_identity(payload)
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        key = payload.get("actor_key")
        instance = payload.get("actor_instance_id")
        if not isinstance(key, str) or not key or not isinstance(instance, str) or not instance:
            raise ValueError("Actor retirement requires its automatic slot ownership identity.")
        with self._condition:
            active = self._active_snapshot_locked()
            self._expire_claims_locked(time.monotonic())
            record = self._registrations.get(actor_id)
            claim = self._claims.get(key)
            if (claim is not None and claim["actor_id"] == actor_id
                    and claim.get("actor_instance_id") == instance):
                self._claims.pop(key)
            if (record is None or record.get("actor_key") != key
                    or record.get("actor_instance_id") != instance):
                return False
            del self._registrations[actor_id]
            self._expire_capacity_trial_locked()
            self._topology_epoch += 1
            active.pop(actor_id, None)
            self.diagnostics.topology_changed(len(active), sum(active.values()))
            self._condition.notify_all()
            return True

    def _current_counter_owner(self, actor_id, instance):
        owner = self._counter_owners.get(actor_id)
        # Legacy callers without automatically allocated identities retain
        # their original accounting. Real worker payloads carry the instance.
        return instance is None or (owner is not None and owner[1] == instance)

    def wait_for_minimum_registrations(self, timeout_seconds: float) -> None:
        self.ensure_server_alive()
        if self.options.min_actors <= 0:
            return
        deadline = time.monotonic() + timeout_seconds
        with self._condition:
            while not self._closed:
                active = self._active_snapshot_locked()
                if len(active) >= self.options.min_actors:
                    return
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        f"WAN actor startup timed out with {len(active)}/{self.options.min_actors} "
                        "required remote actors registered."
                    )
                self._condition.wait(min(remaining, 1.0))
        raise RuntimeError("WAN actor broker closed while waiting for registrations")

    def wait_state(self, policy_epoch: int, control_epoch: int, wait_seconds: float) -> Mapping[str, Any]:
        self.ensure_server_alive()
        deadline = time.monotonic() + wait_seconds
        with self._condition:
            initial_topology = self._topology_epoch
            initial_optimizer_busy = self._optimizer_busy_seconds_total
            initial_learning_team_epoch = self._learning_team_epoch
            initial_curriculum_stage = self._curriculum_stage
            initial_curriculum_probability = self._curriculum_replay_probability
            initial_supply = self._pool_supply_quarters_locked()
            # A throttled client must refresh even without another epoch.
            if initial_supply < 4:
                deadline = min(deadline, time.monotonic()+2.0)
            while (
                not self._closed
                and policy_epoch == self._policy_epoch
                and control_epoch == self._control_epoch
                and initial_topology == self._topology_epoch
                and initial_optimizer_busy == self._optimizer_busy_seconds_total
                and initial_learning_team_epoch == self._learning_team_epoch
                and initial_curriculum_stage == self._curriculum_stage
                and initial_curriculum_probability == self._curriculum_replay_probability
                and initial_supply == self._pool_supply_quarters_locked()
                and wait_seconds > 0
            ):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._condition.wait(remaining)
            active = self._active_snapshot_locked()
            self._expire_capacity_trial_locked()
            self._expire_claims_locked(time.monotonic())
            occupied=set(self._registrations)
            occupied.update(claim["actor_id"] for claim in self._claims.values())
            return {
                "session_id": self.session_id,
                "free_actor_slots": max(0,self.options.max_actors-len(occupied)),
                "policy_epoch": self._policy_epoch,
                "capacity_trial_active": self._capacity_trial is not None,
                "capacity_trial_actor": self._capacity_trial[0] if self._capacity_trial is not None else None,
                "supply_trial_count": len(self._supply_trials),
                "sampled_monotonic_ns": time.monotonic_ns(),
                "registered_supply_groups": {
                    str(actor): self._registrations[actor].get("supply_group")
                    for actor in active
                },
                "accepted_steps_by_actor": {
                    str(actor): self._accepted_steps_by_actor[actor] for actor in active
                },
                "consumed_steps_by_group": dict(self._consumed_steps_by_group),
                "accepted_steps_by_group": dict(self._accepted_steps_by_group),
                "ppo_delivered_steps_by_group": dict(self._ppo_delivered_steps_by_group),
                "policy_cycle": self._policy_cycle,
                "learning_team": self._learning_team_id,
                "learning_team_epoch": self._learning_team_epoch,
                "curriculum_stage": self._curriculum_stage,
                "curriculum_replay_probability": self._curriculum_replay_probability,
                "control_epoch": self._control_epoch,
                "topology_epoch": self._topology_epoch,
                "policy_versions": self._policy_versions_locked(),
                "policy_digests": {name: snapshot.digest
                                   for name, snapshot in self._policy_snapshots.items()},
                "registered_actors": sorted(active),
                "registered_env_counts": {str(actor): count for actor,count in active.items()},
                "registered_execution_profiles": {str(actor):self._registrations[actor].get("execution_profile")
                                                  for actor in active},
                "registered_execution_revisions": {str(actor):self._registrations[actor]["execution_revision"]
                                                   for actor in active},
                "remote_envs": sum(active.values()),
                "remote_arenas": sum(count * self._registrations[actor].get("arenas_per_process", 1)
                                     for actor, count in active.items()),
                "local_envs": self.local_envs,
                "trainer_step": int(self._trainer_step),
                "optimizer_busy_seconds_total": float(
                    self._optimizer_busy_seconds_total
                ),
                "consumed_steps_by_actor": {
                    str(actor_id): int(self._consumed_steps_by_actor.get(actor_id, 0))
                    for actor_id in active
                },
                "accepted_team_0_steps_total": self._accepted_steps_by_team.get("0", 0),
                "accepted_team_1_steps_total": self._accepted_steps_by_team.get("1", 0),
                "accepted_other_steps_total": self._accepted_steps_by_team.get("other", 0),
                "accepted_ghost_steps_total": self._accepted_ghost_steps_total,
                "ppo_delivered_steps_total": (
                    self._ppo_delivered_steps_total
                    if self.threaded_mode and self.max_policy_lag > 0 else None
                ),
                **self._pipeline_snapshot,
                "pending_remote_experiences": self._pending_experiences + self._decoding_experiences,
                "pending_remote_experience_limit": self._pending_experience_limit if self._pool_memory is None else 0,
                "trajectory_queue_depth": self._trajectory_batches.qsize(),
                "trajectory_queue_capacity": self._trajectory_batches.maxsize,
                **self._pool_metrics_locked(),
                "broker_backpressure_total": self.diagnostics._backpressure_total,
                "duplicate_uploads_total": self._duplicate_uploads_total,
                **self.upload_admission_snapshot(),
                "accepted_stale_steps_total": self._accepted_stale_steps,
                "consumed_stale_steps_total": self._consumed_stale_steps,
                "discarded_stale_steps_total": (
                    self._discarded_stale_steps +
                    self._discarded_stale_trajectory_steps
                ),
            }

    def _validate_dynamic_owner_locked(self, actor_id: int, payload: Mapping[str, Any]) -> None:
        record = self._registrations.get(actor_id)
        if record is None:
            raise ValueError("actor is not registered")
        actor_key = record.get("actor_key")
        if actor_key is None:
            return
        if (
            payload.get("actor_key") != actor_key
            or payload.get("actor_instance_id") != record.get("actor_instance_id")
        ):
            raise ValueError("actor slot is owned by another remote process")

    def _expire_capacity_trial_locked(self):
        now = time.monotonic()

        def expired(trial):
            actor_id, instance, expires, _ = trial
            record = self._registrations.get(actor_id)
            return (now >= expires or record is None or
                    record.get("actor_instance_id") != instance)

        trial = self._capacity_trial
        if trial is not None and expired(trial):
            self._capacity_trial = None
            if trial[3] is not None:
                trial[3].close()
        for group, trial in list(self._supply_trials.items()):
            if expired(trial):
                del self._supply_trials[group]
                if trial[3] is not None:
                    trial[3].close()

    @staticmethod
    def _capacity_lock_handle(shared):
        lock = os.environ.get("BEES_CAPACITY_TRIAL_LOCK")
        if not lock:
            return True, None
        import fcntl
        handle = open(lock, "a+b")
        try:
            mode = fcntl.LOCK_SH if shared else fcntl.LOCK_EX
            fcntl.flock(handle, mode | fcntl.LOCK_NB)
        except BlockingIOError:
            handle.close()
            return False, None
        except BaseException:
            handle.close()
            raise
        return True, handle

    def capacity_trial(self, payload: Mapping[str, Any]) -> bool:
        """Independent machine supply probes or one coupled end-to-end trial.

        Supply probes share the learner-host lock, exclude coupled trials,
        and have at most one active owner per registered machine group.
        """
        self._validate_release_identity(payload)
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        operation = payload.get("operation")
        if operation not in ("acquire", "release", "supply-acquire", "supply-release"):
            raise ValueError("Invalid capacity trial operation.")
        supply = operation.startswith("supply-")
        release = operation.endswith("release")
        instance = payload.get("actor_instance_id")
        if not isinstance(instance, str) or not instance:
            raise ValueError("Capacity trial requires a live actor instance.")
        with self._condition:
            self._active_snapshot_locked()
            self._validate_dynamic_owner_locked(actor_id, payload)
            record = self._registrations[actor_id]
            if record.get("actor_instance_id") != instance:
                raise ValueError("Capacity trial instance is not current.")
            self._expire_capacity_trial_locked()
            group = record.get("supply_group") or f"actor:{actor_id}"
            trial = self._supply_trials.get(group) if supply else self._capacity_trial

            def store(value):
                if supply:
                    if value is None:
                        self._supply_trials.pop(group, None)
                    else:
                        self._supply_trials[group] = value
                else:
                    self._capacity_trial = value

            if trial is not None:
                if trial[:2] != (actor_id, instance):
                    return False
                if release:
                    store(None)
                    if trial[3] is not None:
                        trial[3].close()
                else:
                    store((actor_id, instance, time.monotonic()+45, trial[3]))
                return True
            if release or (supply and self._capacity_trial is not None) or (
                not supply and self._supply_trials
            ):
                return False
            acquired, handle = self._capacity_lock_handle(shared=supply)
            if not acquired:
                return False
            store((actor_id, instance, time.monotonic()+45, handle))
            return True

    def acknowledge_reset(self, payload: Mapping[str, Any]) -> None:
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        with self._condition:
            self._active_snapshot_locked()
            self._validate_dynamic_owner_locked(actor_id, payload)
            super().acknowledge_reset(payload)
            discards = payload.get('collector_discards')
            if discards is not None:
                from bees_hub_live_metrics import collector_discard_keys
                if (not isinstance(discards, dict) or not set(discards).issubset(collector_discard_keys())
                        or any(type(value) is not int or not 0 <= value <= 10**12 for value in discards.values())):
                    raise ValueError('Invalid collector discard counters')
                previous = self._collector_discard_by_actor.setdefault(actor_id, {})
                for key, value in discards.items():
                    delta = value - previous.get(key, 0)
                    if delta > 0:
                        self._collector_discard_steps[key] += delta
                        previous[key] = value
            profile=payload.get("execution_profile")
            if profile is not None:
                if (not isinstance(profile,list) or len(profile)!=3
                        or any(type(value) is not int for value in profile)
                        or not 1<=profile[0]<=65536 or not 1<=profile[1]<=4
                        or not 0<=profile[2]<=4000):
                    raise ValueError("Invalid actor execution profile")
                record = self._registrations[actor_id]
                profile = tuple(profile)
                if record.get("execution_profile") != profile:
                    self._execution_revision += 1
                    record.update(execution_profile=profile, execution_revision=self._execution_revision)
            self._registrations[actor_id]["last_seen"] = time.monotonic()

    def _collection_learner_update_locked(self, versions):
        # Hybrid current roles share a single actor. Historical policy swaps
        # are not learner updates.
        if self._hybrid_self_play_ratio is None or not isinstance(versions, Mapping):
            return None
        names = ('BeesRL1v1?team=0', 'BeesRL1v1?team=1')
        if any(type(versions.get(name)) is not int for name in names):
            return None
        updates = [self._learner_updates_by_version.get((name, versions[name])) for name in names]
        return updates[0] if updates[0] is not None and updates[0] == updates[1] else None

    def _record_policy_lag_locked(self, kind, versions, steps):
        from bees_hub_live_metrics import policy_lag_bucket
        collected = self._collection_learner_update_locked(versions)
        lag = None if collected is None else self._published_learner_update - collected
        self._policy_lag_steps[(kind, policy_lag_bucket(lag))] += steps

    def _record_duration_steps_locked(self, kind, counts):
        for bucket, steps in counts.items():
            self._battle_duration_steps[(kind, bucket)] += steps

    def _record_duration_batch_locked(self, kind, batch):
        self._record_duration_steps_locked(kind, batch.get('battle_duration_steps') or
                                          {'unknown': int(batch.get('step_count', 0) or 0)})

    def _policy_lag_locked(self, supplied: Any) -> int:
        expected = self._policy_versions_locked()
        if not expected:
            raise base.StaleActorStateError("central policy is not ready")
        if not isinstance(supplied, Mapping):
            raise base.StaleActorStateError("trajectory batch is missing policy_versions")
        if any(type(key) is not str or type(value) is not int or value <= 0
               for key, value in supplied.items()):
            raise base.StaleActorStateError("trajectory policy_versions are malformed")
        normalized = dict(supplied)
        if set(normalized) != set(expected):
            raise base.StaleActorStateError(
                f"trajectory policy behaviors {sorted(normalized)} != current behaviors {sorted(expected)}"
            )
        lag = 0
        for behavior_name, current_version in expected.items():
            supplied_version = normalized[behavior_name]
            difference = int(current_version) - int(supplied_version)
            if difference < 0:
                raise base.StaleActorStateError(
                    f"trajectory policy {behavior_name} version {supplied_version} is newer than "
                    f"central version {current_version}"
                )
            if self._hybrid_self_play_ratio is None or not behavior_name.endswith(('?team=2', '?team=3')):
                lag = max(lag, difference)
        if self.max_policy_lag != MAX_THREADED_POLICY_LAG and lag > self.max_policy_lag:
            raise base.StaleActorStateError(
                f"trajectory policy lag {lag} exceeds allowed lag {self.max_policy_lag}"
            )
        return lag

    def _validate_policy_versions(self, supplied: Any) -> int:
        if self.max_policy_lag <= 0:
            super()._validate_policy_versions(supplied)
            return 0
        with self._condition:
            return self._policy_lag_locked(supplied)

    def _batch_is_current(self, batch: Mapping[str, Any]) -> bool:
        with self._condition:
            assigned_epoch = batch.get("learning_team_epoch")
            if assigned_epoch is not None and assigned_epoch != self._learning_team_epoch:
                return False
        if self.max_policy_lag <= 0:
            return super()._batch_is_current(batch)
        with self._condition:
            if batch.get("control_epoch") != self._control_epoch:
                return False
            try:
                self._policy_lag_locked(batch.get("policy_versions"))
            except base.StaleActorStateError:
                return False
            return True

    def _prune_policy_queue_locked(self) -> None:
        # In this negotiated mode all admitted versions remain eligible when
        # an immutable role's version increases. Control resets still discard
        # the queue and every drain revalidates its selected generations.
        if self._pool_memory is not None:
            return
        scan_count = self._trajectory_batches.qsize()
        retained: List[Mapping[str, Any]] = []
        for _ in range(scan_count):
            try:
                batch = self._trajectory_batches.get_nowait()
            except queue.Empty:
                break
            try:
                if batch.get("control_epoch") != self._control_epoch:
                    raise base.StaleActorStateError("stale control epoch")
                self._policy_lag_locked(batch.get("policy_versions"))
            except base.StaleActorStateError:
                self._discarded_stale_batches += 1
                discarded_steps = int(batch.get("step_count", 0) or 0)
                self._discarded_stale_steps += discarded_steps
                self._record_policy_lag_locked('discarded', batch.get('policy_versions'), discarded_steps)
                self._record_duration_batch_locked('discarded', batch)
                self._release_pending_experiences_locked(discarded_steps)
            else:
                retained.append(batch)
        for batch in retained:
            self._trajectory_batches.put_nowait(batch)

    def _release_pending_experiences_locked(self, step_count: int) -> None:
        if not (self.threaded_mode and self.max_policy_lag > 0):
            return
        if step_count < 0 or step_count > self._pending_experiences:
            raise RuntimeError(
                f"WAN inflight accounting mismatch: releasing {step_count} "
                f"from {self._pending_experiences}"
            )
        self._pending_experiences -= step_count
        if step_count:
            self._condition.notify_all()

    def _discard_queued_batches_locked(self) -> None:
        # Control resets remove batches before injection; they must also release
        # their memory-budget reservation, while outstanding ML-Agents queues
        # remain reserved until dequeued or rejected as stale.
        self._cohort_blocked_actors.clear()
        while True:
            try:
                batch = self._trajectory_batches.get_nowait()
            except queue.Empty:
                break
            steps = int(batch.get("step_count", 0) or 0)
            self._release_pending_experiences_locked(steps)
            self._discarded_stale_batches += 1
            self._discarded_stale_steps += steps
            self._record_policy_lag_locked('discarded', batch.get('policy_versions'), steps)
            self._record_duration_batch_locked('discarded', batch)

    def observe_learning_team(self, team_id: int) -> None:
        if self._hybrid_self_play_ratio is not None:
            raise RuntimeError("Hybrid self-play has no global learning-team assignment.")
        team = int(team_id)
        if team not in (0, 1):
            raise ValueError("self-play learning team must be 0 or 1")
        with self._condition:
            if self._learning_team_id != team:
                self._learning_team_id = team
                self._learning_team_epoch += 1
                self._condition.notify_all()

    def is_ghost_trajectory(self, behavior_id: str) -> bool:
        if self._hybrid_self_play_ratio is not None:
            from bees_wan_transport import is_current_self_play_behavior
            return not is_current_self_play_behavior(behavior_id)
        team = str(behavior_id).partition("?team=")[2]
        with self._condition:
            return (
                self._learning_team_id is not None
                and team in ("0", "1")
                and int(team) != self._learning_team_id
            )

    def release_trajectory_reservation(self, step_count: int) -> None:
        with self._condition:
            self._release_pending_experiences_locked(step_count)

    def has_pending_remote_experiences(self) -> bool:
        with self._condition:
            return self._pending_experiences > 0

    def release_queued_batch(self, batch: Mapping[str, Any]) -> None:
        with self._condition:
            self._release_pending_experiences_locked(
                int(batch.get("step_count", 0) or 0)
            )

    def _pool_fd_full_locked(self, incoming=1):
        _, _, frames = self._trajectory_batches.usage()
        return self._pool_fd_capacity > 0 and frames+incoming > self._pool_fd_capacity

    def _pool_handoff_room_locked(self):
        _, queued_steps, _ = self._trajectory_batches.usage()
        handed_off = max(0, self._pending_experiences-queued_steps)
        return max(0, self._pool_handoff_target_steps-handed_off)

    def _pool_supply_quarters_locked(self):
        if self._pool_memory is None:
            return 4
        _, queued, _ = self._trajectory_batches.usage()
        remaining = self._pool_supply_target_steps-queued
        span = self._pool_supply_target_steps-self._pool_supply_resume_steps
        return max(0,min(4,(4*remaining+span-1)//span))

    def _pool_metrics_locked(self):
        if self._pool_memory is None:
            return {}
        used, queued, frames = self._trajectory_batches.usage()
        headroom = self._pool_memory.cached()
        capacity = used + max(0, headroom-self._pool_memory.reserve)
        pressure = headroom <= self._pool_memory.reserve
        supply = self._pool_supply_quarters_locked()
        return {
            "experience_pool_enabled": 1,
            "experience_pool_queued_bytes": used,
            "experience_pool_capacity_bytes": capacity,
            "experience_pool_headroom_bytes": headroom,
            "experience_pool_reserve_bytes": self._pool_memory.reserve,
            "experience_pool_queued_steps": queued,
            "experience_pool_supply_paused": int(supply == 0),
            "experience_pool_supply_quarters": supply,
            "experience_pool_supply_target_steps": self._pool_supply_target_steps,
            "experience_pool_supply_resume_steps": self._pool_supply_resume_steps,
            "experience_pool_handoff_steps": max(0, self._pending_experiences-queued),
            "experience_pool_handoff_target_steps": self._pool_handoff_target_steps,
            "experience_pool_local_frames": frames,
            "experience_pool_local_frame_capacity": self._pool_fd_capacity,
            "experience_pool_memory_pressure": int(pressure),
            "upload_rejected_pool_full_total": self._upload_rejections["experience_pool"],
        }

    def _pool_body_reason_locked(self, body_bytes):
        if not body_bytes:
            return None
        headroom = self._pool_memory.cached()
        # Reserve outstanding HTTP bodies against the same live job
        # headroom. Retaining the reservation through decode is conservative
        # but prevents concurrent arrivals from all spending the same RAM.
        requested = body_bytes + self._upload_buffered_body_bytes
        return "experience_pool" if headroom < self._pool_memory.reserve + requested else None

    def upload_admission_snapshot(self):
        with self._condition:
            result = super().upload_admission_snapshot()
            if self._pool_memory is not None:
                result["upload_buffered_body_limit_bytes"] = max(
                    self._upload_buffered_body_bytes,
                    self._pool_memory.cached()-self._pool_memory.reserve)
            return result

    def wait_upload_admission(self, incoming_steps, wait_seconds, body_bytes=0):
        if self._pool_memory is None:
            return super().wait_upload_admission(incoming_steps, wait_seconds, body_bytes)
        deadline = time.monotonic()+wait_seconds
        while True:
            # Only a new HTTP body requires memory admission. Local frames
            # and already-reserved bodies must not wait on an OS sample.
            if body_bytes:
                self._pool_memory.refresh()
            with self._condition:
                reason = self.upload_admission_failure(incoming_steps)
                if reason is None:
                    reason = self._pool_body_reason_locked(body_bytes)
                remaining = deadline-time.monotonic()
                if reason is None or reason == "broker_closed" or remaining <= 0:
                    return reason
                # Refresh outside the lock on the next iteration, even if
                # no producer or learner notified us of a headroom change.
                self._condition.wait(min(0.25, remaining))

    def reserve_upload_body(self, length):
        if self._pool_memory is None:
            return super().reserve_upload_body(length)
        deadline = time.monotonic()+2.0
        while True:
            self._pool_memory.refresh()
            with self._condition:
                if self._closed:
                    return False
                if self._pool_body_reason_locked(length) is None:
                    self._upload_buffered_body_bytes += length
                    return True
                remaining = deadline-time.monotonic()
                if remaining <= 0:
                    return False
                self._condition.wait(min(0.25, remaining))

    def release_upload_body(self, length, *, retained_bytes=0):
        with self._condition:
            if self._pool_memory is not None and retained_bytes:
                # Transfer the outstanding reservation into conservatively
                # accounted resident experience until the next OS sample.
                self._pool_memory.account_retained(retained_bytes)
            super().release_upload_body(length,retained_bytes=retained_bytes)

    def upload_admission_failure(self, incoming_steps=0) -> Optional[str]:
        with self._condition:
            if self._closed:
                return "broker_closed"
            if self._pool_memory is not None:
                # These uploads already own their memory. Blocking transfer
                # would strand experience on the producer side of the drain.
                # Gate new production and new HTTP bodies, not ownership.
                return None
            if self._trajectory_batches.qsize() + len(self._decode_admissions) >= self.options.max_queued_batches:
                return "broker_queue"
            pending = self._pending_experiences + self._decoding_experiences
            if (self.threaded_mode and self.max_policy_lag > 0 and pending > 0
                    and (pending >= self._pending_experience_limit
                         or pending + incoming_steps > self._pending_experience_limit)):
                return "pending_experiences"
            return None

    def reserve_decode_admission(self, incoming_steps):
        # Claim only after the body arrived and a decoder is available.
        # Slow network senders never hold a learner experience reservation.
        with self._condition:
            reason = self.upload_admission_failure(incoming_steps)
            if reason is not None:
                return None, reason
            # Every decoder claims a queue slot, even when an older
            # sender omits the step-count header or policy lag is strict.
            # Otherwise concurrent decoders can all pass admission and
            # spend CPU validating payloads that cannot enter the queue.
            token = object()
            self._decode_admissions[token] = incoming_steps
            self._decoding_experiences += incoming_steps
            return token, None

    def release_decode_admission(self, token):
        with self._condition:
            self._decoding_experiences -= self._decode_admissions.pop(token, 0)
            self._condition.notify_all()

    def _upload_receipt_locked(self, actor_id, payload):
        lane=payload.get("upload_lane")
        sequence=payload.get("upload_sequence")
        if lane is None and sequence is None:
            return None,None
        if (type(lane) is not int or not 0<=lane<4
                or type(sequence) is not int or not 0<sequence<2**63):
            raise ValueError("Invalid upload receipt identity")
        instance=payload.get("actor_instance_id")
        registered=self._registrations[actor_id].get("actor_instance_id")
        if not isinstance(instance,str) or not instance or instance!=registered:
            raise base.StaleActorStateError("Upload receipt is outside its registered actor instance")
        key=(actor_id,lane)
        receipt=self._upload_receipts.get(key)
        if receipt is not None and receipt[0]==instance:
            if sequence<receipt[1]:
                raise base.StaleActorStateError("Upload sequence preceded its acknowledged lane")
            if sequence==receipt[1]:
                self._duplicate_uploads_total += 1
                return key,receipt[2]
        return key,None

    def submit_trajectory_batch(
        self, payload: Mapping[str, Any], *,
        timings: Optional[Dict[str, float]] = None,
        serialized_payload: Optional[bytes] = None,
        decode_admission=None,
    ) -> int:
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        with self._condition:
            active = self._active_snapshot_locked()
            if actor_id not in active:
                raise ValueError("actor lease expired; re-register before uploading trajectories")
            self._validate_dynamic_owner_locked(actor_id, payload)
            self._registrations[actor_id]["last_seen"] = time.monotonic()
            receipt_key,ack=self._upload_receipt_locked(actor_id,payload)
            if ack is not None:
                if timings is not None:
                    timings["queue"]=0.0
                return ack
            env_count = int(self._registrations[actor_id]["env_count"])
        if payload.get("control_epoch") != self.control_epoch:
            raise base.StaleActorStateError(
                f"trajectory control epoch {payload.get('control_epoch')!r} != {self.control_epoch}"
            )
        policy_lag = self._validate_policy_versions(payload.get("policy_versions"))
        ghost_steps = payload.get("ghost_steps", 0)
        if not isinstance(ghost_steps, int) or isinstance(ghost_steps, bool) or ghost_steps < 0:
            raise ValueError("ghost_steps must be a non-negative integer")
        supplied_team_epoch = payload.get("learning_team_epoch")
        if self._hybrid_self_play_ratio is not None and supplied_team_epoch is not None:
            raise ValueError("Hybrid self-play uploads must not specify a legacy learning-team epoch.")
        if self._hybrid_self_play_ratio == 1 and ghost_steps:
            raise ValueError("All-current self-play cannot produce historical-policy steps.")
        with self._condition:
            if supplied_team_epoch is not None and (
                self._learning_team_id is None
                or supplied_team_epoch != self._learning_team_epoch
            ):
                raise base.StaleActorStateError("learning team assignment has changed")
            if ghost_steps and supplied_team_epoch is None and self._hybrid_self_play_ratio is None:
                raise ValueError("ghost-step summaries require a learning-team epoch")
        trajectories = payload.get("trajectories")
        if not isinstance(trajectories, list) or (not trajectories and not ghost_steps):
            raise ValueError("trajectory batch must contain at least one trajectory")
        if len(trajectories) > 256:
            raise ValueError("trajectory batch may contain at most 256 trajectories")

        allowed_workers = set(
            actor_worker_ids(self.options, actor_id, env_count, self.remote_worker_base)
        )
        allowed_behaviors = set(self.merged_behavior_specs())
        step_count = 0
        estimated_bytes = 1024
        team_steps: Dict[str, int] = collections.defaultdict(int)
        from bees_hub_live_metrics import battle_duration_bucket
        duration_steps = collections.Counter()
        from bees_wan_transport import (
            PreparedPocaTrajectory, supports_prepared_poca, supports_full_team_returns,
        )
        require_observed_returns = self.threaded_mode and all(
            supports_full_team_returns(settings)
            for settings in self.run_options.behaviors.values()
        )

        for trajectory in trajectories:
            behavior_id = getattr(trajectory, "behavior_id", None)
            if self._hybrid_self_play_ratio is not None and self.is_ghost_trajectory(behavior_id):
                raise ValueError("Historical-role experience is never eligible for PPO.")
            if supplied_team_epoch is not None:
                team = str(behavior_id).partition("?team=")[2]
                if team in ("0", "1") and int(team) != self._learning_team_id:
                    raise base.StaleActorStateError(
                        "filtered upload contains a non-learning team trajectory"
                    )
            agent_id = getattr(trajectory, "agent_id", None)
            steps = getattr(trajectory, "steps", None)
            if behavior_id not in allowed_behaviors:
                raise ValueError(f"trajectory uses unregistered behavior {behavior_id!r}")
            if not isinstance(agent_id, str) or not agent_id.startswith("agent_"):
                raise ValueError("trajectory has malformed global agent identity")
            prefix = agent_id[len("agent_") :].split("-", 1)[0]
            if not prefix.isdigit() or int(prefix) not in allowed_workers:
                raise ValueError(
                    f"trajectory agent {agent_id!r} is outside actor {actor_id}'s worker assignment"
                )
            if require_observed_returns and (
                    type(trajectory) is not PreparedPocaTrajectory
                    or getattr(trajectory, "observed_team_tail", None) is None):
                raise ValueError("This full-team return session requires observed team reward suffixes.")
            if type(trajectory) is PreparedPocaTrajectory:
                if (not self.threaded_mode or serialized_payload is None
                        or not supports_prepared_poca(self.run_options.behaviors[behavior_id.partition("?")[0]])):
                    raise ValueError("Prepared trajectories require a negotiated feed-forward POCA wire session.")
                trajectory.validate()
            elif not isinstance(steps, list) or not steps:
                raise ValueError("trajectory must contain at least one experience step")
            if self._curriculum:
                from bees_wan_transport import curriculum_battle_weight
                stage, _, _ = curriculum_battle_weight(self._curriculum,
                    getattr(trajectory, "curriculum_battle_identity", None),
                    getattr(trajectory, "curriculum_battle_probability", None))
                if stage > self._curriculum_stage:
                    raise ValueError("Trajectory belongs to a future curriculum stage.")
            step_count += len(steps)
            duration_steps[battle_duration_bucket(getattr(trajectory, 'battle_duration_seconds', None))] += len(steps)
            # Approximate transfer volume without serializing the trajectory
            # a second time on admission. The NumPy observation buffers dominate.
            if serialized_payload is None:
                for step in steps:
                    estimated_bytes += 1024 + sum(
                        int(getattr(obs, "nbytes", 0))
                        for obs in getattr(step, "obs", ())
                    )
            team_id = behavior_id.partition("?team=")[2]
            team_steps[team_id if team_id in ("0", "1") else "other"] += len(steps)

        item = {
            "actor_id": actor_id,
            "actor_instance_id": payload.get("actor_instance_id"),
            "policy_versions": dict(payload["policy_versions"]),
            "control_epoch": int(payload["control_epoch"]),
            "step_count": step_count,
            "estimated_bytes": estimated_bytes,
            "policy_lag_at_submit": int(policy_lag),
            "battle_duration_steps": dict(duration_steps),
            "ghost_steps": ghost_steps,
            "learning_team_epoch": supplied_team_epoch,
        }
        # Keep the worker's validated pickle stream instead of materializing it
        # again during cross-process export. The learner reconstructs trajectories
        # after the broker has selected this policy-current batch. Manual callers
        # without a serialized stream keep the original in-process behavior.
        if serialized_payload is not None:
            # The wire pickle includes every real groupmate, action and
            # trajectory field, unlike the focal-observation estimate.
            item["estimated_bytes"] = max(estimated_bytes,len(serialized_payload))
            # A scatter publication may hold several independent file leases.
            # Budget those, not just the number of upload envelopes.
            item["_local_mapping"] = getattr(serialized_payload,"mapping_count",
                                               int(hasattr(serialized_payload,"fd")))
            if getattr(self,"retain_decoded_trajectories",False):
                # Admission and PPO ingress share an address space. The
                # actual canonical arrays, not their serialized stream,
                # are authoritative from this point onward.
                item["trajectories"] = trajectories
            else:
                item["serialized_payload"] = serialized_payload
        else:
            item["trajectories"] = trajectories
        queue_started = time.perf_counter() if timings is not None else 0.0
        pending_experience_limited = pool_limited = False
        try:
            # Coordinate queue admission with the learner's fair snapshot drain. This keeps
            # requeueing of unselected batches lossless while producers continue concurrently.
            with self._condition:
                # Validation traverses the full trajectory graph outside the
                # broker lock. Recheck identity at the actual admission point:
                # policy/control/team or slot ownership may have changed.
                active = self._active_snapshot_locked()
                if actor_id not in active:
                    raise base.StaleActorStateError("actor lease expired during upload validation")
                self._validate_dynamic_owner_locked(actor_id, payload)
                # A retransmission may have raced the original request's
                # admission after our first receipt lookup.
                receipt_key,ack=self._upload_receipt_locked(actor_id,payload)
                if ack is not None:
                    if timings is not None:
                        timings["queue"]=time.perf_counter()-queue_started
                    return ack
                if active[actor_id] != env_count or item["control_epoch"] != self._control_epoch:
                    raise base.StaleActorStateError("actor capacity or control changed during upload validation")
                if supplied_team_epoch is not None and supplied_team_epoch != self._learning_team_epoch:
                    raise base.StaleActorStateError("learning team changed during upload validation")
                policy_lag = self._validate_policy_versions(item["policy_versions"])
                item["policy_lag_at_submit"] = int(policy_lag)
                item["collection_learner_update"] = self._collection_learner_update_locked(item["policy_versions"])
                if self.max_policy_lag > 0:
                    item["_generation_key"] = (item["control_epoch"], item["learning_team_epoch"],
                                               frozenset(item["policy_versions"].items()))
                if decode_admission is not None:
                    claimed_steps = self._decode_admissions.get(decode_admission)
                    if claimed_steps is None or (claimed_steps and claimed_steps != step_count):
                        raise ValueError("Upload experience count differs from decode admission.")
                    # Transfer the claim atomically into the accepted queue.
                    # The HTTP finally block safely releases unused claims.
                    self.release_decode_admission(decode_admission)
                if self._pool_memory is not None:
                    if (item.get("_local_mapping",0)
                            and self._pool_fd_full_locked(item["_local_mapping"])):
                        pool_limited = True
                        raise queue.Full
                else:
                    if self._trajectory_batches.qsize() + len(self._decode_admissions) >= self.options.max_queued_batches:
                        raise queue.Full
                    if self.threaded_mode and self.max_policy_lag > 0:
                        pending = self._pending_experiences + self._decoding_experiences
                        if (pending > 0 and pending + step_count > self._pending_experience_limit):
                            pending_experience_limited = True
                            raise queue.Full
                group = self._registrations[actor_id].get("supply_group")
                item["supply_group"] = group
                self._trajectory_batches.put_nowait(item)
                if group is not None:
                    self._accepted_steps_by_group[group] += step_count
                if receipt_key is not None:
                    self._upload_receipts[receipt_key]=(payload["actor_instance_id"],
                                                       payload["upload_sequence"],len(trajectories))
                if self.threaded_mode and self.max_policy_lag > 0:
                    self._pending_experiences += step_count
                for team_id, accepted_steps in team_steps.items():
                    self._accepted_steps_by_team[team_id] += accepted_steps
                self._accepted_ghost_steps_total += ghost_steps
                self._accepted_steps_by_actor[actor_id] += step_count
                self._record_policy_lag_locked('accepted', item['policy_versions'], step_count)
                self._record_duration_batch_locked('accepted', item)
                if self._pool_memory is not None:
                    self._condition.notify_all()
                if policy_lag > 0:
                    self._accepted_stale_batches += 1
                    self._accepted_stale_steps += step_count
        except queue.Full:
            self.observe_upload_rejection(
                "experience_pool" if pool_limited else
                "pending_experiences" if pending_experience_limited else "broker_queue"
            )
            self.diagnostics.observe_backpressure()
            raise
        if timings is not None:
            timings["queue"] = time.perf_counter() - queue_started
        self.diagnostics.observe_remote_batch(step_count)
        return len(trajectories)

    def record_consumed_batch(self, batch: Mapping[str, Any]) -> bool:
        """Validate a broker batch immediately before injection into AgentManager queues.

        Strict mode retains the historic accounting behavior. Threaded mode defers consumed-step
        accounting until the version-tagged trajectory is actually dequeued by ML-Agents, because
        a queued trajectory can age while an optimizer update is running.
        """
        actor_id = self._validate_actor_id(batch.get("actor_id"))
        step_count = batch.get("step_count")
        if not isinstance(step_count, int) or isinstance(step_count, bool) or step_count < 0:
            raise ValueError("consumed WAN batch has invalid step_count")
        with self._condition:
            if batch.get("control_epoch") != self._control_epoch:
                return False
            assigned_epoch = batch.get("learning_team_epoch")
            if assigned_epoch is not None and assigned_epoch != self._learning_team_epoch:
                return False
            try:
                lag = (
                    self._policy_lag_locked(batch.get("policy_versions"))
                    if self.max_policy_lag > 0
                    else 0
                )
                if self.max_policy_lag <= 0:
                    super()._validate_policy_versions(batch.get("policy_versions"))
            except base.StaleActorStateError:
                return False
            if self.max_policy_lag <= 0:
                if self._current_counter_owner(actor_id, batch.get("actor_instance_id")):
                    self._consumed_steps_by_actor[actor_id] += step_count
                group = batch.get("supply_group")
                if group is not None:
                    self._consumed_steps_by_group[group] += step_count
            return True

    def validate_versioned_trajectory(
        self,
        policy_versions: Mapping[str, int],
        control_epoch: int,
        learning_team_epoch: Optional[int] = None,
    ) -> Optional[int]:
        """Return current lag for queued threaded data, or None once it has expired."""
        with self._condition:
            if int(control_epoch) != self._control_epoch or (
                learning_team_epoch is not None and learning_team_epoch != self._learning_team_epoch
            ):
                return None
            try:
                return self._policy_lag_locked(policy_versions)
            except base.StaleActorStateError:
                return None

    def consume_versioned_trajectory(
        self, policy_versions, control_epoch, learning_team_epoch,
        actor_id, step_count, consumed, released, delivered, ghost, actor_instance_id=None,
        supply_group=None, battle_duration_seconds=None, curriculum_battle_identity=None,
        curriculum_battle_probability=None,
    ) -> Optional[int]:
        """Validate and account one dequeue using the cohort implementation."""
        return self.consume_versioned_trajectories([(
            policy_versions, control_epoch, learning_team_epoch,
            actor_id, step_count, consumed, released, delivered, ghost, actor_instance_id, supply_group, battle_duration_seconds, curriculum_battle_identity,
            curriculum_battle_probability,
        )])[0]

    def consume_versioned_trajectories(self, requests):
        """Validate each generation once and commit all accounting atomically.

        The whole cohort sees one policy/control/team snapshot. Aggregate
        reservation release and counters before changing broker state, rather
        than reacquiring the condition and normalizing versions per trajectory.
        """
        if not isinstance(requests, (list, tuple)) or not 1 <= len(requests) <= 256:
            raise ValueError("Invalid bounded trajectory consumption cohort.")
        with self._condition:
            generations = {}
            lags = []
            actor_steps = collections.defaultdict(int)
            group_steps = collections.defaultdict(int)
            delivered_group_steps = collections.Counter()
            consumed_stale_count = consumed_stale_steps = 0
            discarded_count = discarded_steps = 0
            delivered_steps = release_steps = 0
            lag_observations = []
            curriculum_cache = {}
            curriculum_steps = collections.Counter()
            curriculum_weighted_steps = collections.Counter()
            for request in requests:
                (versions, control, team, actor_id, steps,
                 consumed, released, delivered, ghost, *owner) = request
                if len(owner) > 5:
                    raise ValueError("Invalid trajectory owner identity.")
                instance = owner[0] if owner else None
                group = owner[1] if len(owner) > 1 else None
                duration = owner[2] if len(owner) > 2 else None
                curriculum_identity = owner[3] if len(owner) > 3 else None
                curriculum_probability = owner[4] if len(owner) > 4 else None
                if group is not None and not isinstance(group, str):
                    raise ValueError("Invalid trajectory supply group.")
                if type(steps) is not int or steps < 0:
                    raise ValueError("Invalid trajectory experience count.")
                actor_id = self._validate_actor_id(actor_id)
                # Queue wrappers carry broker-validated string/int maps.
                # Still permit the legacy malformed-version rejection path
                # without using an unhashable payload as a cache key.
                identity = None
                if isinstance(versions, Mapping) and all(
                    isinstance(name, str) and type(version) is int
                    for name, version in versions.items()
                ):
                    identity = (control, team, frozenset(versions.items()))
                if identity is None:
                    lag = self.validate_versioned_trajectory(versions, control, team)
                else:
                    if identity not in generations:
                        generations[identity] = self.validate_versioned_trajectory(
                            versions, control, team
                        )
                    lag = generations[identity]
                lags.append(lag)
                if lag is None:
                    discarded_count += 1
                    discarded_steps += steps
                    lag_observations.append(('discarded', versions, steps, duration))
                    if not released:
                        release_steps += steps
                    continue
                if not consumed:
                    if self._current_counter_owner(actor_id, instance):
                        actor_steps[actor_id] += steps
                    if group is not None:
                        group_steps[group] += steps
                    if lag > 0:
                        consumed_stale_count += 1
                        consumed_stale_steps += steps
                if not released and (delivered or ghost):
                    release_steps += steps
                    if delivered:
                        delivered_steps += steps
                        if group is not None:
                            delivered_group_steps[group] += steps
                        if self._curriculum:
                            from bees_wan_transport import curriculum_battle_weight
                            provenance = (curriculum_identity,curriculum_probability)
                            if provenance not in curriculum_cache:
                                curriculum_cache[provenance] = curriculum_battle_weight(
                                    self._curriculum, curriculum_identity, curriculum_probability)
                            stage, replay, weight = curriculum_cache[provenance]
                            if stage > self._curriculum_stage:
                                raise ValueError("Future curriculum trajectory reached PPO.")
                            curriculum_steps[(stage, replay)] += steps
                            curriculum_weighted_steps[(stage, replay)] += weight * steps
                        lag_observations.append(('delivered', versions, steps, duration))

            # The only operation that may reject accounting happens before
            # any counters are updated. A bad cohort cannot partially commit.
            self._release_pending_experiences_locked(release_steps)
            from bees_hub_live_metrics import battle_duration_bucket, policy_lag_bucket
            lag_buckets = {}
            lag_totals = collections.Counter()
            duration_totals = collections.Counter()
            for kind, versions, steps, duration in lag_observations:
                identity = (frozenset(versions.items()) if isinstance(versions,Mapping)
                            and all(type(k) is str and type(v) is int for k,v in versions.items())
                            else None)
                if identity not in lag_buckets:
                    collected = self._collection_learner_update_locked(versions)
                    lag = None if collected is None else self._published_learner_update-collected
                    lag_buckets[identity] = policy_lag_bucket(lag)
                lag_totals[kind,lag_buckets[identity]] += steps
                duration_totals[kind,battle_duration_bucket(duration)] += steps
            self._policy_lag_steps.update(lag_totals)
            self._battle_duration_steps.update(duration_totals)
            for actor_id, steps in actor_steps.items():
                self._consumed_steps_by_actor[actor_id] += steps
            for group, steps in group_steps.items():
                self._consumed_steps_by_group[group] += steps
            self._consumed_stale_trajectories += consumed_stale_count
            self._consumed_stale_steps += consumed_stale_steps
            self._discarded_stale_trajectories += discarded_count
            self._discarded_stale_trajectory_steps += discarded_steps
            self._ppo_delivered_steps_total += delivered_steps
            for group, steps in delivered_group_steps.items():
                self._ppo_delivered_steps_by_group[group] += steps
            self._record_curriculum_steps_locked(curriculum_steps, curriculum_weighted_steps)
            return lags

    def record_versioned_trajectory_consumed(
        self,
        actor_id: int,
        step_count: int,
        lag: int,
        actor_instance_id=None,
        supply_group=None,
    ) -> None:
        actor_id = self._validate_actor_id(actor_id)
        if step_count < 0:
            raise ValueError("versioned trajectory step count may not be negative")
        with self._condition:
            # Outer GhostTrainer dequeue isn't the end of learning-team retention:
            # that same trajectory is put into an inner PPO queue. Its reservation
            # remains until that inner queue actually consumes it.
            if self._current_counter_owner(actor_id, actor_instance_id):
                self._consumed_steps_by_actor[actor_id] += int(step_count)
            if supply_group is not None:
                self._consumed_steps_by_group[supply_group] += int(step_count)
            if lag > 0:
                self._consumed_stale_trajectories += 1
                self._consumed_stale_steps += int(step_count)

    def record_ppo_trajectory_delivered(self, step_count: int, curriculum_battle_identity=None,
                                        curriculum_battle_probability=None, *, supply_group=None) -> None:
        """Count remote experiences dequeued by the learning team's PPO trainer."""
        if supply_group is not None and not isinstance(supply_group,str):
            raise ValueError("Invalid trajectory supply group.")
        if step_count < 0:
            raise ValueError("PPO delivered trajectory step count may not be negative")
        with self._condition:
            counts, weighted = {}, {}
            if self._curriculum:
                from bees_wan_transport import curriculum_battle_weight
                stage, replay, weight = curriculum_battle_weight(
                    self._curriculum, curriculum_battle_identity, curriculum_battle_probability)
                if stage > self._curriculum_stage:
                    raise ValueError("Future curriculum trajectory reached PPO.")
                counts[(stage, replay)] = int(step_count)
                weighted[(stage, replay)] = weight * int(step_count)
            self._release_pending_experiences_locked(step_count)
            self._ppo_delivered_steps_total += int(step_count)
            if supply_group is not None:
                self._ppo_delivered_steps_by_group[supply_group] += int(step_count)
            self._record_curriculum_steps_locked(counts, weighted)

    def _record_curriculum_steps_locked(self, counts, weighted):
        if not self._curriculum:
            return
        self._curriculum_steps.update(counts)
        stage = self._curriculum_stage
        for replay in (False, True):
            self._curriculum_window[replay] += counts.get((stage, replay), 0)
            self._curriculum_weighted_window[replay] += weighted.get((stage, replay), 0)
        if sum(self._curriculum_window.values()) < self._curriculum_window_size:
            return
        from bees_wan_transport import curriculum_replay_probability
        target = self._curriculum["stages"][stage - 1]["replay_fraction"]
        probability = curriculum_replay_probability(
            target, self._curriculum_replay_probability,
            self._curriculum_weighted_window[False], self._curriculum_weighted_window[True],
        )
        self._curriculum_window.clear()
        self._curriculum_weighted_window.clear()
        if probability != self._curriculum_replay_probability:
            self._curriculum_replay_probability = probability
            self._condition.notify_all()

    def _curriculum_metrics_locked(self):
        if not self._curriculum:
            return {}
        stage = self._curriculum_stage
        current = self._curriculum_steps[(stage, False)]
        replay = self._curriculum_steps[(stage, True)]
        result = {
            "curriculum_stage": stage,
            "curriculum_current_steps": current,
            "curriculum_replay_steps": replay,
            "curriculum_previous_stage_steps": sum(
                count for (source, _), count in self._curriculum_steps.items() if source < stage),
            "curriculum_replay_target_fraction": self._curriculum["stages"][stage - 1]["replay_fraction"],
            "curriculum_replay_probability": self._curriculum_replay_probability,
        }
        if current + replay:
            result["curriculum_actual_replay_fraction"] = replay / (current + replay)
        return result

    def observe_pipeline(self, snapshot: Mapping[str, int]) -> None:
        """Publish learner-owned queue depths and self-play disposal totals."""
        with self._condition:
            self._pipeline_snapshot = {key: int(value) for key, value in snapshot.items()}

    def record_versioned_trajectory_discarded(
        self, step_count: int, *, already_released: bool = False, policy_versions=None, battle_duration_seconds=None
    ) -> None:
        if step_count < 0:
            raise ValueError("versioned trajectory step count may not be negative")
        with self._condition:
            if not already_released:
                self._release_pending_experiences_locked(step_count)
            self._discarded_stale_trajectories += 1
            self._discarded_stale_trajectory_steps += int(step_count)
            from bees_hub_live_metrics import battle_duration_bucket
            self._record_policy_lag_locked('discarded', policy_versions, int(step_count))
            self._record_duration_steps_locked('discarded', {battle_duration_bucket(battle_duration_seconds): int(step_count)})

    def drain_current_batches(self, limit: int) -> Tuple[Mapping[str, Any], ...]:
        """Drain current-policy batches fairly across actors without sacrificing capacity.

        Fast actors may contribute multiple batches when slower actors have nothing queued, but
        when several actors are ready each receives one batch per round before any actor receives
        another. Rotating the starting actor prevents a consistently busy producer from always
        winning the first slot. Stale-policy batches are discarded during the same bounded scan.
        """
        maximum = max(0, int(limit))
        if maximum <= 0:
            return ()

        with self._condition:
            room = None if self._pool_memory is None else self._pool_handoff_room_locked()
            if room is not None and room <= 0:
                return ()
            # Fair scheduling needs a bounded lookahead, not a full O(queue)
            # scan of hundreds of pending batches on every learner tick.
            incoming = self._trajectory_batches
            with incoming.not_full:
                scan_count = min(len(incoming.queue), max(32, maximum * 4))
                if not scan_count:
                    return ()
                prefix = [incoming._get() for _ in range(scan_count)]
                incoming.not_full.notify_all()

            candidates: List[Tuple[int, Mapping[str, Any]]] = []
            by_actor: Dict[int, Deque[Tuple[int, Mapping[str, Any]]]] = (
                collections.defaultdict(collections.deque)
            )
            generations = {}
            for ordinal, batch in enumerate(prefix):
                # All policy/control changes take the same outer condition.
                # Validate a shared generation once for the whole fair scan.
                versions = batch.get("policy_versions")
                identity = batch.get("_generation_key")
                if identity is not None:
                    if identity not in generations:
                        generations[identity] = self._batch_is_current(batch)
                    current = generations[identity]
                elif (self.max_policy_lag > 0 and isinstance(versions, dict)
                        and all(type(k) is str and type(v) is int for k,v in versions.items())
                        and type(batch.get("control_epoch")) is int
                        and (batch.get("learning_team_epoch") is None
                             or type(batch.get("learning_team_epoch")) is int)):
                    identity = (batch["control_epoch"], batch.get("learning_team_epoch"),
                                frozenset(versions.items()))
                    if identity not in generations:
                        generations[identity] = self._batch_is_current(batch)
                    current = generations[identity]
                else:
                    current = self._batch_is_current(batch)
                if current:
                    entry = (ordinal, batch)
                    candidates.append(entry)
                    actor_id = (batch["actor_id"] if batch.get("_generation_key") is not None
                                else self._validate_actor_id(batch.get("actor_id")))
                    by_actor[actor_id].append(entry)
                else:
                    self._discarded_stale_batches += 1
                    discarded = int(batch.get("step_count", 0) or 0)
                    self._discarded_stale_steps += discarded
                    self._record_policy_lag_locked('discarded', batch.get('policy_versions'), discarded)
                    self._record_duration_batch_locked('discarded', batch)
                    self._release_pending_experiences_locked(discarded)

            if not candidates:
                self._condition.notify_all()
                return ()

            actor_ids = sorted(by_actor)
            start = self._fair_drain_cursor % len(actor_ids)
            actor_order = actor_ids[start:] + actor_ids[:start]
            chosen: List[Tuple[int, Mapping[str, Any]]] = []
            drained_steps = 0
            drained_bytes = 0
            # Bounds are per synchronous IPC drain. An individual large batch
            # must still be delivered; it cannot be split across trajectories
            # without violating MA-POCA sequence semantics.
            # A 512-step/16-MiB limit forced a separate learner pass for
            # tiny incoming WAN batches even when hundreds were queued.
            # Bound each shared-memory transfer to one existing POCA critic
            # batch (2048 experiences) and its estimated observation memory.
            # Under backlog amortize Python handoff overhead across up to
            # four critic batches, keeping the existing byte cap.
            max_steps = 8192 if self.threaded_mode and self.max_policy_lag > 0 and len(candidates)>=8 else 2048
            if room is not None:
                max_steps = min(max_steps, room)
            max_bytes = 64 * 1024 * 1024
            while len(chosen) < maximum:
                progressed = False
                for actor_id in actor_order:
                    bucket = by_actor[actor_id]
                    if not bucket:
                        continue
                    ordinal, batch = bucket[0]
                    batch_steps = int(batch.get("step_count", 0))
                    batch_bytes = int(batch.get("estimated_bytes", 1024))
                    if chosen and (
                        drained_steps + batch_steps > max_steps
                        or drained_bytes + batch_bytes > max_bytes
                    ):
                        continue
                    chosen.append(bucket.popleft())
                    drained_steps += batch_steps
                    drained_bytes += batch_bytes
                    progressed = True
                    if len(chosen) >= maximum:
                        break
                if not progressed:
                    break

            remaining = []
            if len(chosen) != len(candidates):
                chosen_ordinals = {ordinal for ordinal, _batch in chosen}
                remaining = [batch for ordinal,batch in candidates
                             if ordinal not in chosen_ordinals]
            if remaining:
                # Return the unselected prefix ahead of unscanned arrivals,
                # preserving per-actor order and avoiding repeated queue locks.
                # Elastic producers hold the same outer condition.
                incoming = self._trajectory_batches
                with incoming.not_empty:
                    if self._pool_memory is not None:
                        incoming.restore_prefix_locked(remaining)
                    else:
                        incoming.queue.extendleft(reversed(remaining))
                    incoming.not_empty.notify_all()

            if chosen:
                last_actor_id = int(chosen[-1][1]["actor_id"])
                self._fair_drain_cursor = (actor_ids.index(last_actor_id) + 1) % len(actor_ids)

            selected = [batch for _ordinal, batch in chosen]
            retained = []
            for batch in selected:
                # Threaded accounting happens at trainer dequeue. No
                # policy/control state can have changed during this scan,
                # so repeating generation validation adds no protection.
                if self.max_policy_lag > 0:
                    steps = batch.get("step_count")
                    if type(steps) is not int or steps < 0:
                        raise ValueError("consumed WAN batch has invalid step_count")
                    retained.append(batch)
                elif self.record_consumed_batch(batch):
                    retained.append(batch)
                else:
                    self._discarded_stale_batches += 1
                    discarded = int(batch.get("step_count", 0) or 0)
                    self._discarded_stale_steps += discarded
                    self._record_policy_lag_locked('discarded', batch.get('policy_versions'), discarded)
                    self._record_duration_batch_locked('discarded', batch)
                    self._release_pending_experiences_locked(discarded)
            # Publish capacity only after restoring the unselected prefix;
            # waiters must not observe transient free slots during the scan.
            self._condition.notify_all()
            return tuple(retained)

    def validate_handoff_batches(self, records):
        """Recheck metadata after the bounded learner-side asynchronous receive.

        Draining has already selected these batches and accounted them once.
        Only stale batches lose reservations here; surviving trajectories
        continue to be checked at actual trainer dequeue.
        """
        with self._condition:
            accepted = []
            dropped_batches = dropped_steps = 0
            generations = {}
            for versions, control, team, steps, *duration_hist in records:
                if type(steps) is not int or steps < 0:
                    raise ValueError("Invalid asynchronous WAN batch size.")
                identity = (control, team, frozenset(versions.items()))
                if identity not in generations:
                    generations[identity] = self.validate_versioned_trajectory(
                        versions, control, team
                    ) is not None
                current = generations[identity]
                accepted.append(current)
                if not current:
                    dropped_batches += 1
                    dropped_steps += steps
                    self._record_policy_lag_locked('discarded', versions, steps)
                    self._record_duration_steps_locked('discarded', duration_hist[0] if duration_hist else {'unknown': steps})
            self._release_pending_experiences_locked(dropped_steps)
            self._discarded_stale_batches += dropped_batches
            self._discarded_stale_steps += dropped_steps
            return accepted

    def next_consumable_batch(self, timeout_seconds: float) -> Mapping[str, Any]:
        """Apply current-policy and accounting checks before crossing the process boundary.

        A discarded or stale upload must never be materialized in the learner process.
        """
        deadline = time.monotonic() + max(0.0, float(timeout_seconds))
        while True:
            remaining = max(0.0, deadline - time.monotonic())
            try:
                batch = self._trajectory_batches.get(timeout=remaining)
            except queue.Empty:
                raise
            # Dequeuing releases a broker queue slot even when experience
            # accounting remains reserved until PPO consumes the trajectory.
            with self._condition:
                self._condition.notify_all()
            if self._batch_is_current(batch) and self.record_consumed_batch(batch):
                return batch
            with self._condition:
                self._discarded_stale_batches += 1
                self._discarded_stale_steps += int(batch.get("step_count", 0) or 0)
                self._record_policy_lag_locked("discarded", batch.get("policy_versions"), int(batch.get("step_count", 0) or 0))
                self._record_duration_batch_locked("discarded", batch)
                self.release_queued_batch(batch)
            if time.monotonic() >= deadline:
                raise queue.Empty

    def publish_policy(self, behavior_name: str, policy: Any) -> int:
        wire = dict(base._policy_wire_payload(policy))
        return self.publish_policy_wire(
            behavior_name, base.encode_payload(wire), base._policy_identity_digest(wire)
        )

    def publish_policy_wire(self, behavior_name: str, encoded: bytes, identity: str, learner_update=0) -> int:
        if self.max_policy_lag <= 0:
            starting_policy_epoch = self.policy_publication_epoch()
            version = super().publish_policy_wire(behavior_name, encoded, identity)
            if self.threaded_mode:
                with self._condition:
                    if self._policy_epoch > starting_policy_epoch:
                        self._policy_cycle += 1
                        self._condition.notify_all()
            return version

        self.ensure_server_alive()
        transport_digest = base.hashlib.sha256(encoded).hexdigest()
        with self._condition:
            previous = self._policy_snapshots.get(behavior_name)
            if previous is not None and self._policy_identities.get(behavior_name) == identity:
                return previous.version
            version = 1 if previous is None else previous.version + 1
            self._policy_snapshots[behavior_name] = base._PolicySnapshot(
                version,
                transport_digest,
                encoded,
            )
            self._policy_identities[behavior_name] = identity
            if self._hybrid_self_play_ratio is not None and behavior_name in ('BeesRL1v1?team=0', 'BeesRL1v1?team=1'):
                self._learner_updates_by_version[(behavior_name, version)] = int(learner_update)
                self._published_learner_update = max(self._published_learner_update, int(learner_update))
            self._policy_epoch += 1
            if self.threaded_mode:
                self._policy_cycle += 1
            self._prune_policy_queue_locked()
            self._condition.notify_all()
            return version

    def publish_policy_cohort_wire(self, cohort, learner_update=None):
        """Publish both current roles and optional frozen roles as one generation."""
        from bees_wan_transport import hybrid_self_play_behaviors

        if self._hybrid_self_play_ratio is None:
            raise RuntimeError("Atomic hybrid policy publication requires a hybrid session.")
        expected = hybrid_self_play_behaviors(self._hybrid_self_play_ratio)
        current = hybrid_self_play_behaviors(1)
        names = set(cohort)
        if not current.issubset(names) or names not in (current, expected):
            raise ValueError("Incomplete hybrid policy publication.")
        current_wires = [cohort[name] for name in sorted(current)]
        if current_wires[0] != current_wires[1]:
            raise ValueError("Current self-play roles must use identical policy weights.")
        self.ensure_server_alive()
        # The two learning roles own one immutable wire snapshot. Reuse
        # its bytes and transport digest even for separately encoded but
        # identical role inputs. Frozen roles may also share an object.
        prepared = {}
        digests = {}
        for name, wire in cohort.items():
            encoded, identity = current_wires[0] if name in current else wire
            key = id(encoded)
            if key not in digests:
                digests[key] = base.hashlib.sha256(encoded).hexdigest()
            prepared[name] = (encoded, identity, digests[key])
        with self._condition:
            if set(self._policy_snapshots) != expected:
                raise RuntimeError("Hybrid policy roles have not completed initial registration.")
            changed = False
            for name, (encoded, identity, transport_digest) in prepared.items():
                previous = self._policy_snapshots[name]
                if self._policy_identities.get(name) == identity:
                    continue
                self._policy_snapshots[name] = base._PolicySnapshot(
                    previous.version + 1, transport_digest, encoded,
                )
                self._policy_identities[name] = identity
                if name in current and learner_update is not None:
                    self._learner_updates_by_version[(name, previous.version + 1)] = int(learner_update)
                changed = True
            if learner_update is not None:
                self._published_learner_update = max(self._published_learner_update, int(learner_update))
            if changed:
                self._policy_epoch += 1
                self._policy_cycle += 1
                if self.max_policy_lag > 0:
                    self._prune_policy_queue_locked()
                else:
                    self._discard_queued_batches_locked()
                self._condition.notify_all()
            return self._policy_versions_locked()

    def policy_publication_epoch(self) -> int:
        with self._condition:
            return int(self._policy_epoch)

    def complete_policy_cycle(self, starting_policy_epoch: int) -> None:
        if self.threaded_mode:
            return
        with self._condition:
            if self._policy_epoch > int(starting_policy_epoch):
                # TrainerController.advance() is synchronous. Any one or many behavior policy
                # publications made inside that call belong to one completed learner update.
                self._policy_cycle += 1
                self._condition.notify_all()

    def observe_trainer_step(self, step: int) -> None:
        if not isinstance(step, int) or isinstance(step, bool) or step < 0:
            return
        with self._condition:
            if step >= self._trainer_step:
                self._trainer_step = int(step)
                if self._curriculum and not self._curriculum_boundary_managed:
                    from bees_wan_transport import curriculum_stage_at
                    self._activate_curriculum_stage_locked(curriculum_stage_at(self._curriculum, step))
        self.diagnostics.observe_trainer_step(step)

    def _activate_curriculum_stage_locked(self, stage):
        if stage <= self._curriculum_stage:
            return
        self._curriculum_stage = stage
        target = self._curriculum["stages"][stage - 1]["replay_fraction"]
        self._curriculum_replay_probability = min(0.999, max(0.001, target)) if target else 0.0
        self._curriculum_window.clear()
        self._curriculum_weighted_window.clear()
        self._condition.notify_all()

    def activate_curriculum_stage(self, stage, step):
        from bees_wan_transport import curriculum_stage_at
        with self._condition:
            if (not self._curriculum_boundary_managed or not self._curriculum or
                    type(stage) is not int or type(step) is not int or step < 0 or
                    stage != curriculum_stage_at(self._curriculum, step)):
                raise ValueError("Invalid learner-owned curriculum boundary.")
            self._activate_curriculum_stage_locked(stage)

    def observe_learner_advance(self, starting_policy_epoch, step, busy_seconds,
                                pipeline, learning_team=None):
        """One coherent, learner-owned progress report per controller advance."""
        with self._condition:
            if learning_team is not None:
                self.observe_learning_team(learning_team)
            self.complete_policy_cycle(starting_policy_epoch)
            if step is not None:
                self.observe_trainer_step(step)
            self.observe_optimizer_busy_seconds(busy_seconds)
            self.observe_pipeline(pipeline)
        self.report_capacity()

    def observe_optimizer_busy_seconds(self, seconds: float) -> None:
        try:
            value = float(seconds)
        except (TypeError, ValueError):
            return
        if not math.isfinite(value) or value < 0.0:
            return
        with self._condition:
            if value >= self._optimizer_busy_seconds_total:
                changed = value != self._optimizer_busy_seconds_total
                self._optimizer_busy_seconds_total = value
                if changed:
                    self._condition.notify_all()

    def _write_hub_wan_snapshot(self, active: Mapping[int, int]) -> None:
        """Publish bounded observational broker evidence for the native Hub.

        The broker owns this data and a private job directory; it never
        accepts a checkpoint, session authority or command from the reader.
        Non-Hub trainer sessions are unchanged unless explicitly configured.
        """
        raw_path = os.environ.get("BEES_HUB_WAN_STATUS_PATH", "")
        job_id = os.environ.get("BEES_HUB_WAN_JOB_ID", "")
        if not raw_path or not job_id:
            return
        current = time.monotonic()
        if current - self._last_hub_wan_report < 10:
            return
        self._last_hub_wan_report = current
        target = Path(raw_path)
        if not target.is_absolute() or target.name != "wan-status.json" or (
            target.parent.is_symlink() or not target.parent.is_dir() or
            target.parent.stat().st_mode & 0o077
        ):
            raise RuntimeError("Managed Bees WAN telemetry needs a private real job directory.")
        remote_sps = self.diagnostics.remote_rate(current)
        trainer_sps = self.diagnostics.trainer_rate(current)
        backpressure_recent, _ = self.diagnostics.backpressure_recent(current)
        value = {
            "schema_version": 1,
            "job_id": job_id,
            "reported_at_unix_ms": int(time.time() * 1000),
            "active_actors": len(active),
            "active_environments": sum(active.values()),
            "remote_steps_per_second": remote_sps,
            "trainer_steps_per_second": trainer_sps or 0.0,
            "trajectory_queue_batches": self._trajectory_batches.qsize(),
            "trajectory_queue_capacity": self._trajectory_batches.maxsize,
            "backpressure_last_minute": backpressure_recent,
        }
        with self._condition:
            active = self._active_snapshot_locked(now=current)
            value.update(
                active_actors=len(active),
                active_environments=sum(active.values()),
                policy_epoch=self._policy_epoch,
                policy_cycle=self._policy_cycle,
                topology_epoch=self._topology_epoch,
                registered_env_counts={str(actor):count for actor,count in active.items()},
                registered_execution_profiles={str(actor):self._registrations[actor].get("execution_profile")
                                               for actor in active},
                registered_execution_revisions={str(actor):self._registrations[actor]["execution_revision"]
                                                for actor in active},
                registered_supply_groups={str(actor):self._registrations[actor].get("supply_group")
                                          for actor in active},
                accepted_steps_by_group=dict(self._accepted_steps_by_group),
                consumed_steps_by_group=dict(self._consumed_steps_by_group),
                ppo_delivered_steps_by_group=dict(self._ppo_delivered_steps_by_group),
                accepted_learning_and_other_steps_total=sum(self._accepted_steps_by_team.values()),
                accepted_stale_steps_total=self._accepted_stale_steps,
                consumed_stale_steps_total=self._consumed_stale_steps,
                discarded_stale_steps_total=(self._discarded_stale_steps +
                                             self._discarded_stale_trajectory_steps),
                ppo_delivered_steps_total=(self._ppo_delivered_steps_total
                    if self.threaded_mode and self.max_policy_lag > 0 else None),
                pending_remote_experiences=self._pending_experiences,
                pending_remote_experience_limit=self._pending_experience_limit if self._pool_memory is None else 0,
                **self._pool_metrics_locked(),
                broker_backpressure_total=self.diagnostics._backpressure_total,
                duplicate_uploads_total=self._duplicate_uploads_total,
                **self.upload_admission_snapshot(),
                **self._curriculum_metrics_locked(),
            )
            from bees_hub_live_metrics import policy_lag_buckets, battle_duration_buckets, collector_discard_keys, publish_policy_lag
            lag_counts = {f'policy_lag_{bucket}_{kind}_total': self._policy_lag_steps[(kind, bucket)]
                          for bucket in policy_lag_buckets() for kind in ('accepted', 'delivered', 'discarded')}
            lag_counts["policy_lag_unlimited"] = int(self.max_policy_lag == MAX_THREADED_POLICY_LAG)
            lag_counts["policy_lag_limit_updates"] = (
                0 if self.max_policy_lag == MAX_THREADED_POLICY_LAG else self.max_policy_lag)
            lag_counts.update({f'policy_lag_duration_{bucket}_{kind}_total': self._battle_duration_steps[(kind, bucket)]
                               for bucket in battle_duration_buckets() for kind in ('accepted', 'delivered', 'discarded')})
            lag_counts.update({f'policy_lag_collector_{key}_total': self._collector_discard_steps[key]
                               for key in collector_discard_keys()})
        publish_policy_lag('policy-lag-broker-live', lag_counts)
        raw = json.dumps(value, separators=(",", ":"), allow_nan=False)
        if len(raw.encode("utf-8"))+1 > WAN_STATUS_MAX_BYTES:
            raise RuntimeError("Bees WAN broker status record exceeded its bound.")
        pending = target.parent / ("wan-status." + secrets.token_hex(8) + ".tmp")
        try:
            with pending.open("x", encoding="utf-8") as stream:
                os.chmod(pending, 0o600)
                stream.write(raw + "\n")
            os.replace(pending, target)
        finally:
            pending.unlink(missing_ok=True)

    def report_capacity(self) -> None:
        if self._pool_memory is not None:
            self._pool_memory.refresh()
        with self._condition:
            active = self._active_snapshot_locked()
            self._expire_capacity_trial_locked()
        # Keep diagnostics topology state in sync after lease expiry even if no new registration occurs.
        if len(active) != self.diagnostics._remote_actors or sum(active.values()) != self.diagnostics._remote_envs:
            self.diagnostics.topology_changed(len(active), sum(active.values()))
        if self._pool_memory is not None:
            with self._condition:
                pool = self._pool_metrics_locked()
            self.diagnostics.maybe_report(pool["experience_pool_queued_bytes"],
                                          pool["experience_pool_capacity_bytes"])
        else:
            self.diagnostics.maybe_report(
                self._trajectory_batches.qsize(), self.options.max_queued_batches)
        try:
            self._write_hub_wan_snapshot(active)
        except (OSError, ValueError, RuntimeError) as exc:
            # Observational Hub chart delivery is not optimizer authority.
            # Keep the authenticated trajectory broker running if the
            # local status file becomes temporarily unwritable.
            log_category("wan-capacity",
                         f"[Bees WAN] Hub observation unavailable: {exc}")
        now = time.monotonic()
        if now - self._last_pipeline_report >= DIAGNOSTIC_INTERVAL_SECONDS:
            self._last_pipeline_report = now
            with self._condition:
                accepted = dict(self._accepted_steps_by_team)
                ppo_delivered = (
                    str(self._ppo_delivered_steps_total)
                    if self.threaded_mode and self.max_policy_lag > 0 else "-"
                )
                pipeline = dict(self._pipeline_snapshot)
                pool_metrics = self._pool_metrics_locked()
            log_category("wan-pipeline",
                "[Bees WAN pipeline] "
                f"accepted_team0={accepted.get('0', 0)} "
                f"accepted_team1={accepted.get('1', 0)} "
                f"accepted_other={accepted.get('other', 0)} "
                f"ppo_delivered={ppo_delivered} "
                f"pending_experiences={self._pending_experiences} "
                f"pending_step_limit={self._pending_experience_limit if self._pool_memory is None else 0} "
                f"pool={pool_metrics} "
                f"ghost_discarded={pipeline.get('ghost_discarded_steps_total', 0)} "
                f"ghost_input_queue={pipeline.get('ghost_input_queue_depth', 0)} "
                f"learning_queue={pipeline.get('learning_queue_depth', 0)} "
                f"poca_staged={pipeline.get('poca_staged_experiences', 0)} "
                f"poca_preparing={pipeline.get('poca_preparing_experiences', 0)} "
                f"poca_value_ready={pipeline.get('poca_value_input_ready', 0)} "
                f"poca_buffer={pipeline.get('poca_update_buffer_experiences', 0)} "
                f"updates_in_flight={pipeline.get('ppo_updates_in_flight', 0)}.",
                flush=True,
            )
        if self.max_policy_lag > 0:
            now = time.monotonic()
            if now - self._last_lag_report >= DIAGNOSTIC_INTERVAL_SECONDS:
                self._last_lag_report = now
                log_category("wan-lag",
                    "[Bees WAN lag] "
                    f"threaded={self.threaded_mode} max_policy_lag={self.max_policy_lag} "
                    f"accepted_stale_batches={self._accepted_stale_batches} "
                    f"accepted_stale_steps={self._accepted_stale_steps} "
                    f"consumed_stale_trajectories={self._consumed_stale_trajectories} "
                    f"consumed_stale_steps={self._consumed_stale_steps} "
                    f"discarded_stale_batches={self._discarded_stale_batches} "
                    f"discarded_stale_batch_steps={self._discarded_stale_steps} "
                    f"discarded_stale_trajectories={self._discarded_stale_trajectories} "
                    f"discarded_stale_trajectory_steps={self._discarded_stale_trajectory_steps}."
                )


@dataclass(frozen=True)
class ElasticWanPatch:
    env_manager_class: Any
    trainer_controller_advance: Any
    agent_queue_get_nowait: Any = None
    agent_queue_qsize: Any = None
    ghost_trainer_advance: Any = None


class ElasticWanEnvManagerMixin:
    def _bees_elastic_initialize(
        self,
        options: ElasticWanOptions,
        run_options: Any,
        n_env: int,
        env_factory: Any,
        local_manager_class: Any,
    ) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.__init__(self)
        if n_env <= 0:
            raise RuntimeError(
                "Elastic WAN training requires at least one local Exeter environment so training "
                "continues normally when zero remote actors are online."
            )
        self._bees_local_manager = local_manager_class(env_factory, run_options, n_env)
        self._bees_local_envs = n_env
        self._bees_wan_options = options
        self._bees_wan_timeout = max(1.0, float(run_options.env_settings.timeout_wait))
        self._bees_wan_initial_reset = False
        from bees_wan_broker_process import IsolatedElasticWanBroker

        self._bees_wan_broker = IsolatedElasticWanBroker(
            options,
            run_options,
            base.load_auth_token(options.auth_token_file or ""),
            n_env,
            threaded_mode=False,
            max_policy_lag=0,
        )
        write_managed_health(
            "ready",
            details={
                "component": "elastic-wan-learner",
                "local_envs": int(n_env),
                "broker_port": int(options.broker_port),
            },
        )

    def set_agent_manager(self, brain_name: str, manager: Any) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.set_agent_manager(self, brain_name, manager)
        self._bees_local_manager.set_agent_manager(brain_name, manager)

    def set_policy(self, brain_name: str, policy: Any) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.set_policy(self, brain_name, policy)
        self._bees_local_manager.set_policy(brain_name, policy)
        version = self._bees_wan_broker.publish_policy(brain_name, policy)
        log_category("wan-other", f"[Bees WAN] policy {brain_name} version={version}")

    def _reset_env(self, config: Optional[Dict] = None) -> List[Any]:
        local_steps = self._bees_local_manager._reset_env(config)
        if not self._bees_wan_initial_reset:
            self._bees_wan_broker.initialize_control(config)
            self._bees_wan_broker.wait_for_minimum_registrations(self._bees_wan_timeout)
            self._bees_wan_initial_reset = True
        else:
            self._bees_wan_broker.request_reset(config)
        return local_steps

    def _inject_remote_batches(self) -> None:
        active = self._bees_wan_broker.active_actor_snapshot()
        # At most two batches per live actor per Exeter environment advance. If producers exceed
        # this rate the bounded queue/backpressure metric correctly exposes Exeter saturation.
        batches = self._bees_wan_broker.drain_current_batches(max(1, len(active) * 2))
        for batch in batches:
            for trajectory in batch["trajectories"]:
                manager = self.agent_managers.get(trajectory.behavior_id)
                if manager is None:
                    raise RuntimeError(
                        f"WAN actor uploaded trajectory for behavior {trajectory.behavior_id!r} "
                        "before trainer registration."
                    )
                if len(trajectory.steps) > manager._max_trajectory_length:
                    raise RuntimeError(
                        f"WAN actor trajectory length {len(trajectory.steps)} exceeds "
                        f"time_horizon {manager._max_trajectory_length} for {trajectory.behavior_id}."
                    )
                manager.trajectory_queue.put(trajectory)

    def _step(self) -> List[Any]:
        local_steps = self._bees_local_manager._step()
        self._inject_remote_batches()
        self._bees_wan_broker.report_capacity()
        return local_steps

    def set_env_parameters(self, config: Optional[Dict] = None) -> None:
        self._bees_local_manager.set_env_parameters(config)
        if self._bees_wan_initial_reset:
            self._bees_wan_broker.request_parameters(config)

    def on_training_started(self, behavior_name: str, trainer_settings: Any) -> None:
        self._bees_local_manager.on_training_started(behavior_name, trainer_settings)

    @property
    def training_behaviors(self) -> Dict[str, Any]:
        specs = dict(self._bees_local_manager.training_behaviors)
        self._bees_wan_broker.set_reference_behavior_specs(specs)
        return specs

    def close(self) -> None:
        try:
            self._bees_wan_broker.close()
        finally:
            self._bees_local_manager.close()


def install_elastic_wan_env_manager(options: ElasticWanOptions) -> Optional[ElasticWanPatch]:
    if not options.enabled:
        return None

    import mlagents.trainers
    import mlagents.trainers.learn as learn
    from mlagents.trainers.env_manager import EnvManager
    from mlagents.trainers.trainer_controller import TrainerController

    actual = mlagents.trainers.__version__
    if actual != base.EXPECTED_MLAGENTS_VERSION:
        raise RuntimeError(
            f"Elastic WAN actor mode targets ML-Agents {base.EXPECTED_MLAGENTS_VERSION}, "
            f"but {actual} is installed."
        )
    base.load_auth_token(options.auth_token_file or "")
    original_manager = learn.SubprocessEnvManager
    original_advance = TrainerController.advance

    class ElasticWanEnvManager(ElasticWanEnvManagerMixin, EnvManager):
        def __init__(self, env_factory: Any, run_options: Any, n_env: int = 1):
            self._bees_elastic_initialize(
                options,
                run_options,
                n_env,
                env_factory,
                original_manager,
            )

    def monitored_advance(controller: Any, env_manager: Any) -> int:
        from bees_mlagents_ppo_compat import poca_update_busy_seconds_total

        broker = getattr(env_manager, "_bees_wan_broker", None)
        starting_policy_epoch = (
            broker.policy_publication_epoch() if broker is not None else 0
        )
        result = original_advance(controller, env_manager)
        if broker is not None:
            broker.complete_policy_cycle(starting_policy_epoch)
            steps = []
            for trainer in controller.trainers.values():
                try:
                    steps.append(int(trainer.get_step))
                except Exception:
                    continue
            if steps:
                broker.observe_trainer_step(max(steps))
            broker.observe_optimizer_busy_seconds(
                poca_update_busy_seconds_total()
            )
        return result

    learn.SubprocessEnvManager = ElasticWanEnvManager
    TrainerController.advance = monitored_advance
    return ElasticWanPatch(original_manager, original_advance)


def restore_elastic_wan_env_manager(patch: Optional[ElasticWanPatch]) -> None:
    if patch is None:
        return
    import mlagents.trainers.learn as learn
    from mlagents.trainers.agent_processor import AgentManagerQueue
    from mlagents.trainers.trainer_controller import TrainerController

    learn.SubprocessEnvManager = patch.env_manager_class
    TrainerController.advance = patch.trainer_controller_advance
    if patch.agent_queue_get_nowait is not None:
        AgentManagerQueue.get_nowait = patch.agent_queue_get_nowait
