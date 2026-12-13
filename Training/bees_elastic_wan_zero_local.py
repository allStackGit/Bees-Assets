"""Zero-local-environment support for the elastic Bees WAN learner.

ML-Agents normally discovers trainable behavior specifications from a locally launched Unity
process during the initial reset. In WAN-only mode Exeter deliberately launches no Unity training
environments, so the first authenticated remote actor becomes the behavior-specification source for
that trainer session. The central process still creates and exclusively owns the PPO trainer,
optimizer, checkpoints, candidate lineage, and policy versions.

When local environments are configured this wrapper preserves the existing hybrid elastic behavior.
When ``--num-envs=0`` it waits without failing for the first compatible remote actor, registers the
trainer from that actor's BehaviorSpec, and then blocks efficiently for policy-current remote
trajectory batches whenever no actor is producing data. Disconnecting every remote actor therefore
pauses learning rather than terminating or advancing a stale optimizer.
"""

from __future__ import annotations

from bees_log_categories import log_category

import hashlib
import json
import os
from pathlib import Path
import queue
import threading
import time
import weakref
from collections import deque
from typing import Any, Dict, List, Optional

import bees_elastic_wan_training as elastic
import bees_wan_actor_training as base
from bees_wan_broker_process import IsolatedElasticWanBroker
from bees_process_safety import write_managed_health


class _VersionedTrajectory:
    """Central-only trajectory wrapper retaining the remote policy generation."""

    __slots__ = (
        "trajectory",
        "broker",
        "actor_id",
        "actor_instance_id",
        "supply_group",
        "policy_versions",
        "collection_learner_update",
        "control_epoch",
        "learning_team_epoch",
        "step_count",
        "_consumed_accounted",
        "_ppo_delivered_accounted",
        "_pending_released",
        "_discarded_accounted",
        "_reservation_finalizer",
        "__weakref__",
    )

    def __init__(
        self,
        trajectory: Any,
        broker: elastic.ElasticWanBroker,
        actor_id: int,
        policy_versions: Dict[str, int],
        control_epoch: int,
        abandoned_reservations: queue.SimpleQueue,
        learning_team_epoch: Optional[int] = None,
        actor_instance_id: Optional[str] = None,
        supply_group: Optional[str] = None,
        collection_learner_update: Optional[int] = None,
    ) -> None:
        self.trajectory = trajectory
        self.broker = broker
        self.actor_id = int(actor_id)
        self.actor_instance_id = actor_instance_id
        self.supply_group = supply_group
        self.policy_versions = dict(policy_versions)
        self.collection_learner_update = collection_learner_update
        self.control_epoch = int(control_epoch)
        self.learning_team_epoch = learning_team_epoch
        self.step_count = len(trajectory.steps)
        self._consumed_accounted = False
        self._ppo_delivered_accounted = False
        self._pending_released = False
        self._discarded_accounted = False
        # A trajectory can be abandoned by a downstream queue without passing
        # through our dequeue hooks. Defer its fallback release to the learner
        # thread rather than performing a broker RPC during garbage collection.
        self._reservation_finalizer = weakref.finalize(
            self, abandoned_reservations.put, self.step_count
        )
        # At process shutdown the broker may already be closed; this fallback
        # only applies to trajectories abandoned during an active learner run.
        self._reservation_finalizer.atexit = False

    def __getattr__(self, name: str) -> Any:
        return getattr(self.trajectory, name)

    def current_lag(self) -> Optional[int]:
        return self.broker.validate_versioned_trajectory(
            self.policy_versions,
            self.control_epoch,
            self.learning_team_epoch,
        )

    def consumption_request(self, *, delivered: bool, ghost: bool):
        return (
            self.policy_versions, self.control_epoch, self.learning_team_epoch,
            self.actor_id, self.step_count, self._consumed_accounted,
            self._pending_released, delivered, ghost, self.actor_instance_id, self.supply_group,
            getattr(self.trajectory, 'battle_duration_seconds', None),
            getattr(self.trajectory, 'curriculum_battle_identity', None),
            getattr(self.trajectory, 'curriculum_battle_probability', None),
        )

    def consume(self, *, delivered: bool, ghost: bool) -> bool:
        lag = self.broker.consume_versioned_trajectory(
            *self.consumption_request(delivered=delivered, ghost=ghost)
        )
        return self.apply_consumption(lag, delivered=delivered, ghost=ghost)

    def apply_consumption(self, lag, *, delivered: bool, ghost: bool) -> bool:
        if lag is None:
            self._discarded_accounted = True
        else:
            self._consumed_accounted = True
            if delivered:
                self._ppo_delivered_accounted = True
        if lag is None or delivered or ghost:
            self._pending_released = True
            self._reservation_finalizer.detach()
        return lag is not None

    def mark_consumed(self, lag: int) -> None:
        if self._consumed_accounted:
            return
        self.broker.record_versioned_trajectory_consumed(
            self.actor_id,
            self.step_count,
            lag,
            self.actor_instance_id,
            self.supply_group,
        )
        self._consumed_accounted = True

    def mark_ppo_delivered(self) -> None:
        if self._ppo_delivered_accounted:
            return
        self.broker.record_ppo_trajectory_delivered(
            self.step_count, getattr(self.trajectory, "curriculum_battle_identity", None),
            getattr(self.trajectory, "curriculum_battle_probability", None),
            supply_group=self.supply_group)
        self._ppo_delivered_accounted = True
        self._pending_released = True
        self._reservation_finalizer.detach()

    def mark_ghost_discarded(self) -> None:
        if self._pending_released:
            return
        self.broker.release_trajectory_reservation(self.step_count)
        self._pending_released = True
        self._reservation_finalizer.detach()

    def mark_discarded(self) -> None:
        if self._discarded_accounted:
            return
        self.broker.record_versioned_trajectory_discarded(
            self.step_count, already_released=self._pending_released,
            policy_versions=self.policy_versions,
            battle_duration_seconds=getattr(self.trajectory, 'battle_duration_seconds', None),
        )
        self._discarded_accounted = True
        self._pending_released = True
        self._reservation_finalizer.detach()


class ZeroLocalElasticWanEnvManagerMixin(elastic.ElasticWanEnvManagerMixin):
    def _bees_elastic_initialize(
        self,
        options: elastic.ElasticWanOptions,
        run_options: Any,
        n_env: int,
        env_factory: Any,
        local_manager_class: Any,
        *,
        threaded_mode: bool = False,
        max_policy_lag: int = 0,
    ) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.__init__(self)
        if n_env < 0:
            raise RuntimeError("Elastic WAN local environment count may not be negative.")
        self._bees_local_manager = (
            local_manager_class(env_factory, run_options, n_env) if n_env > 0 else None
        )
        self._bees_local_envs = n_env
        self._bees_wan_options = options
        self._bees_wan_timeout = max(1.0, float(run_options.env_settings.timeout_wait))
        self._bees_wan_initial_reset = False
        self._bees_threaded_mode = bool(threaded_mode)
        from bees_wan_transport import hybrid_self_play_ratio
        self._bees_hybrid_ratio = hybrid_self_play_ratio(run_options)
        self._bees_historical_models = self._load_historical_model_paths()
        from bees_curriculum_opponents import ENV, CurriculumOpponentPool
        auto = os.environ.get(ENV)
        self._bees_curriculum_opponents = CurriculumOpponentPool(json.loads(auto)) if auto else None
        self._bees_auto_history = bool(self._bees_curriculum_opponents and
                                       self._bees_curriculum_opponents.limits["training"])
        if self._bees_auto_history:
            self._bees_historical_models = tuple(Path(row["path"]) for row in
                                                 self._bees_curriculum_opponents.active("training"))
        self._bees_historical_validated = False
        if self._bees_historical_models and (self._bees_hybrid_ratio is None or n_env or not threaded_mode):
            raise RuntimeError("Pinned historical opponents require the isolated hybrid learner.")
        self._bees_last_progress_report = 0.0
        self._bees_ingress_thread = None
        self._bees_ingress_stop = threading.Event()
        # One decoded cohort can be queued while the next is mapped and
        # decoded. The broker's experience/byte reservations still bound
        # the complete pipeline and the receiver preserves FIFO.
        self._bees_ingress_ready = queue.Queue(maxsize=2)
        self._bees_ingress_slot = threading.BoundedSemaphore(2)
        self._bees_ingress_error = None
        self._bees_abandoned_reservations = queue.SimpleQueue()
        self._bees_ghost_steps = queue.SimpleQueue()
        self._bees_wan_broker = IsolatedElasticWanBroker(
            options,
            run_options,
            base.load_auth_token(options.auth_token_file or ""),
            n_env,
            threaded_mode=threaded_mode,
            max_policy_lag=max_policy_lag,
        )
        write_managed_health(
            "ready",
            details={
                "component": "elastic-wan-learner",
                "local_envs": int(n_env),
                "broker_port": int(options.broker_port),
                "threaded_training": bool(threaded_mode),
                "max_policy_lag": int(max_policy_lag),
            },
        )
        if n_env == 0:
            log_category("wan-other",
                "[Bees WAN] Exeter local_envs=0: PPO learner-only mode enabled; "
                "waiting for remote rollout actors."
            )
        if threaded_mode:
            log_category("wan-other",
                "[Bees WAN] threaded PPO collection enabled with rolling "
                f"max_policy_lag={max_policy_lag}."
            )

    @property
    def _bees_has_local_envs(self) -> bool:
        return self._bees_local_manager is not None

    def set_agent_manager(self, brain_name: str, manager: Any) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.set_agent_manager(self, brain_name, manager)
        if self._bees_local_manager is None and self._bees_wan_broker.max_policy_lag > 0:
            # ML-Agents' threaded AgentManager uses a 20-entry trajectory
            # queue. Bulk WAN injection could block here for seconds while
            # PPO was busy, independently of broker throughput. The WAN
            # broker already caps all outstanding remote experiences at two
            # PPO buffers and releases the reservation on PPO dequeue, so
            # its limit is the authoritative backpressure for zero-local
            # threaded training.
            trajectory_queue = manager.trajectory_queue
            inner = trajectory_queue._queue
            if not isinstance(inner, queue.Queue):
                raise RuntimeError("Unexpected ML-Agents trajectory queue implementation")
            with inner.not_full:
                if inner.queue:
                    raise RuntimeError("Cannot resize a nonempty learner trajectory queue")
                inner.maxsize = 0
                trajectory_queue._maxlen = 0
                inner.not_full.notify_all()
        if self._bees_local_manager is not None:
            self._bees_local_manager.set_agent_manager(brain_name, manager)

    @staticmethod
    def _load_historical_model_paths():
        raw = json.loads(os.environ.get("BEES_HUB_HISTORICAL_MODELS", "[]"))
        models = []
        seen = set()
        for filename, digest in raw:
            path = Path(filename)
            if not path.is_absolute() or path.resolve() != path or not path.is_file():
                raise RuntimeError("Pinned historical model is missing or redirected.")
            with path.open("rb") as handle:
                actual = hashlib.sha256(handle.read()).hexdigest()
            if actual != digest or digest in seen:
                raise RuntimeError("Pinned historical model digest changed or is duplicated.")
            seen.add(digest)
            models.append(path)
        return tuple(models)

    def _historical_policy(self, template, path):
        from bees_continual_historical import _build_frozen_onnx_policy
        return _build_frozen_onnx_policy(template, path, "CPUExecutionProvider")

    def set_policy(self, brain_name: str, policy: Any) -> None:
        from mlagents.trainers.env_manager import EnvManager

        if (self._bees_historical_models and self._bees_hybrid_ratio < 1
                and not self._bees_historical_validated):
            # Check the full selected pool before collecting any training data,
            # rather than discovering an incompatible graph at a later swap.
            for model in self._bees_historical_models:
                self._historical_policy(policy, model)
            self._bees_historical_validated = True
        # At initial registration the rolling pool contains the initial
        # learner. Draw from that model and the permanent pins immediately.
        if (self._bees_historical_models and brain_name in ("BeesRL1v1?team=2", "BeesRL1v1?team=3")):
            import numpy as np
            if self._bees_auto_history:
                policy = self._historical_policy(policy, self._bees_historical_models[np.random.randint(len(self._bees_historical_models))])
            else:
                index = np.random.randint(len(self._bees_historical_models) + 1)
                if index:
                    policy = self._historical_policy(policy, self._bees_historical_models[index - 1])
        EnvManager.set_policy(self, brain_name, policy)
        if self._bees_local_manager is not None:
            self._bees_local_manager.set_policy(brain_name, policy)
        version = self._bees_wan_broker.publish_policy(brain_name, policy)
        log_category("wan-other", f"[Bees WAN] policy {brain_name} version={version}")

    def _wait_for_behavior_source(self) -> None:
        """Wait indefinitely for enough remote actors to define/train the zero-local session."""
        required = max(1, int(self._bees_wan_options.min_actors))
        last_report = 0.0
        stop_file = os.environ.get("BEES_TRAINING_STOP_FILE", "").strip()
        while True:
            # With no connected actor, ML-Agents cannot discover the behavior or
            # construct a trainer yet. Honor managed shutdown on this main thread:
            # _thread.interrupt_main() alone is not reliable on Windows.
            if stop_file and os.path.isfile(stop_file):
                print(
                    "[Bees checkpoint] zero-local WAN behavior discovery exiting "
                    "for managed stop before trainer initialization.",
                    flush=True,
                )
                raise KeyboardInterrupt
            active = self._bees_wan_broker.active_actor_snapshot()
            if len(active) >= required:
                return
            now = time.monotonic()
            if now - last_report >= 30.0:
                log_category("wan-other",
                    f"[Bees WAN] learner-only mode waiting for remote actors: "
                    f"{len(active)}/{required} connected."
                )
                self._bees_wan_broker.report_capacity()
                last_report = now
            self._bees_wan_broker.wait_for_change(1.0)

    def _behavior_discovery_step(self) -> Any:
        from mlagents.trainers.env_manager import EnvironmentStep

        specs = self._bees_wan_broker.merged_behavior_specs()
        # With no local Unity process, the first compatible actor defines this trainer session's ABI.
        # Pin it permanently before trainer creation so a later actor cannot redefine the BehaviorSpec
        # after every original actor has disconnected and its lease has expired.
        self._bees_wan_broker.set_reference_behavior_specs(specs)
        # TrainerController discovers behavior IDs from the EnvironmentStep keys. The None values are
        # a marker only and are filtered by _process_step_infos below; real experience arrives as
        # already assembled native Trajectory objects from remote actors.
        return EnvironmentStep(
            {name: (None, None) for name in specs},
            0,
            {},
            {},
        )

    def _reset_env(self, config: Optional[Dict] = None) -> List[Any]:
        if self._bees_local_manager is not None:
            local_steps = self._bees_local_manager._reset_env(config)
        else:
            local_steps = []

        if not self._bees_wan_initial_reset:
            self._bees_wan_broker.initialize_control(config)
            if self._bees_local_manager is None:
                # A behavior specification is required before TrainerController can instantiate PPO.
                # min_actors=0 still means zero actors may remain connected later; startup merely
                # waits for one actor long enough to establish the immutable session ABI.
                self._wait_for_behavior_source()
                local_steps = [self._behavior_discovery_step()]
            else:
                self._bees_wan_broker.wait_for_minimum_registrations(self._bees_wan_timeout)
            self._bees_wan_initial_reset = True
        else:
            self._bees_wan_broker.request_reset(config)
            if self._bees_local_manager is None:
                from mlagents.trainers.env_manager import EnvironmentStep

                local_steps = [EnvironmentStep.empty(0)]
        return local_steps

    def _process_step_infos(self, step_infos: List[Any]) -> int:
        """Process local Unity steps while ignoring the synthetic WAN behavior-discovery marker."""
        from mlagents.trainers.env_manager import EnvManager

        real_steps = []
        for step in step_infos:
            synthetic = bool(step.current_all_step_result) and all(
                pair[0] is None and pair[1] is None
                for pair in step.current_all_step_result.values()
            )
            if not synthetic:
                real_steps.append(step)
        if real_steps:
            return EnvManager._process_step_infos(self, real_steps)
        # Return the synthetic tick count so TrainerController continues curriculum/self-play checks.
        return len(step_infos)

    def _release_abandoned_reservations(self) -> None:
        """Release only trajectories that have actually lost their last owner.

        Do not guess from aggregate queue sizes: live queued trajectories retain
        their reservation, and only the finalizer of an unreachable wrapper
        produces a compensating release. If the RPC fails, retain the count for
        the next attempt instead of silently losing the release.
        """
        abandoned = self._bees_abandoned_reservations
        experiences = count = 0
        while True:
            try:
                experiences += abandoned.get_nowait()
                count += 1
            except queue.Empty:
                break
        if not experiences:
            return
        try:
            self._bees_wan_broker.release_trajectory_reservation(experiences)
        except Exception:
            abandoned.put(experiences)
            raise
        log_category(
            "training",
            f"[Bees WAN] released {experiences} stranded experiences "
            f"from {count} abandoned trajectories.",
            flush=True,
        )

    def _inject_batches(self, batches: List[Any] | tuple[Any, ...]) -> None:
        # Group by queue before insertion. AgentManagerQueue is backed by the
        # standard library's queue.Queue in pinned ML-Agents 1.1.0; filling an
        # unbounded queue under one condition lock avoids thousands of
        # individual lock acquisitions while preserving per-queue FIFO order.
        grouped = {}
        for batch in batches:
            # Ghost data was filtered at the remote worker. Preserve the
            # GhostTrainer snapshot schedule without shipping opponent observations.
            ghost_steps = int(batch.get("ghost_steps", 0))
            if ghost_steps:
                self._bees_ghost_steps.put(ghost_steps)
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
                # Raw worker IDs are slot-local. A replacement Unity process
                # can reuse a slot and its local agent IDs while old admitted
                # trajectories are still completing. Scope only learner-side
                # reward bookkeeping to the owning actor instance.
                instance = batch.get("actor_instance_id")
                if instance is not None:
                    scoped_id = f"{trajectory.agent_id}@{instance}"
                    from bees_wan_transport import PreparedPocaTrajectory
                    if isinstance(trajectory, PreparedPocaTrajectory):
                        trajectory.agent_id = scoped_id
                    else:
                        trajectory = trajectory._replace(agent_id=scoped_id)
                queued_trajectory = trajectory
                if self._bees_wan_broker.max_policy_lag > 0:
                    queued_trajectory = _VersionedTrajectory(
                        trajectory,
                        self._bees_wan_broker,
                        int(batch["actor_id"]),
                        dict(batch["policy_versions"]),
                        int(batch["control_epoch"]),
                        self._bees_abandoned_reservations,
                        learning_team_epoch=batch.get("learning_team_epoch"),
                        actor_instance_id=instance,
                        supply_group=batch.get("supply_group"),
                        collection_learner_update=batch.get("collection_learner_update"),
                    )
                grouped.setdefault(manager.trajectory_queue, []).append(queued_trajectory)

        for trajectory_queue, trajectories in grouped.items():
            inner = getattr(trajectory_queue, "_queue", None)
            if isinstance(inner, queue.Queue) and inner.maxsize == 0:
                with inner.not_full:
                    inner.queue.extend(trajectories)
                    inner.unfinished_tasks += len(trajectories)
                    inner.not_empty.notify_all()
            else:
                # Preserve regular blocking behavior for bounded or different
                # queue implementations.
                for trajectory in trajectories:
                    trajectory_queue.put(trajectory)

    def _wait_for_current_remote_batch(self) -> Any:
        """Pause a learner-only trainer when no remote rollout data is currently available."""
        last_report = 0.0
        stop_file = os.environ.get("BEES_TRAINING_STOP_FILE", "").strip()
        while True:
            # The supervisor must be able to stop a zero-local learner even
            # after every remote actor has disconnected. A background
            # _thread.interrupt_main() is not reliable on every Windows
            # process/signal configuration. Raise on the ML-Agents main
            # thread, allowing TrainerController.start_learning() to join
            # the updater and perform its normal final checkpoint save.
            if stop_file and os.path.isfile(stop_file):
                print(
                    "[Bees checkpoint] zero-local WAN wait exiting for "
                    "managed stop; entering ML-Agents final-save path.",
                    flush=True,
                )
                raise KeyboardInterrupt
            try:
                batch = self._bees_wan_broker.next_consumable_batch(1.0)
            except queue.Empty:
                # When the HTTP admission budget is exhausted by already-injected
                # data, do not wait indefinitely for another upload: let the
                # TrainerController advance and drain those ML-Agents queues.
                if self._bees_wan_broker.has_pending_remote_experiences():
                    return None
                now = time.monotonic()
                if now - last_report >= 30.0:
                    self._bees_wan_broker.report_capacity()
                    active = self._bees_wan_broker.active_actor_snapshot()
                    if not active:
                        log_category("wan-other",
                            "[Bees WAN] learner-only mode paused: no remote rollout actors connected."
                        )
                    last_report = now
                continue
            return batch

    def _prefetch_remote_batches(self):
        """Only the receiver thread maps and decodes remote shared memory.

        A slot covers the complete fetch/decode/ready lifecycle. At most
        two cohorts are queued or being decoded, with only one active
        shared-memory mapping at any time.
        """
        maximum = self._bees_wan_options.max_queued_batches
        while not self._bees_ingress_stop.is_set():
            if not self._bees_ingress_slot.acquire(timeout=0.1):
                continue
            handed_off = False
            try:
                if self._bees_ingress_stop.is_set():
                    return
                started = time.perf_counter()
                batches = self._bees_wan_broker.drain_current_batches(maximum, 0.1)
                elapsed = time.perf_counter() - started
                if batches and not self._bees_ingress_stop.is_set():
                    self._bees_ingress_ready.put_nowait((batches, elapsed))
                    handed_off = True
            except BaseException as error:
                if not self._bees_ingress_stop.is_set():
                    self._bees_ingress_error = error
                return
            finally:
                if not handed_off:
                    self._bees_ingress_slot.release()

    def _receive_prefetched_batches(self, wait_seconds):
        # Start lazily, after ML-Agents has created every behavior's manager.
        if self._bees_ingress_thread is None:
            self._bees_ingress_thread = threading.Thread(
                target=self._prefetch_remote_batches,
                name="bees-wan-learner-receive", daemon=True,
            )
            self._bees_ingress_thread.start()
        if self._bees_ingress_error is not None:
            raise RuntimeError("WAN learner receive failed.") from self._bees_ingress_error
        try:
            batches, elapsed = self._bees_ingress_ready.get(timeout=wait_seconds)
        except queue.Empty:
            return (), 0.0
        self._bees_ingress_slot.release()
        # Only generation/count metadata returns to the broker. The expanded
        # AgentBuffer graph stays in the learner process.
        keep = self._bees_wan_broker.validate_handoff_batches([
            (batch["policy_versions"], batch["control_epoch"],
             batch.get("learning_team_epoch"), batch["step_count"], batch.get("battle_duration_steps") or {"unknown": batch["step_count"]})
            for batch in batches
        ])
        if len(keep) != len(batches):
            raise RuntimeError("WAN broker returned incomplete handoff validation.")
        return tuple(batch for batch, current in zip(batches, keep) if current), elapsed

    def _inject_remote_batches(self, wait_seconds: float = 0.0) -> None:
        # Broker already bounds total experiences and serialized bytes.
        # No separate topology RPC is needed for each learner drain.
        maximum = self._bees_wan_options.max_queued_batches
        started = time.perf_counter()
        # Strict on-policy modes keep their synchronous admission boundary.
        if self._bees_threaded_mode and self._bees_wan_broker.max_policy_lag > 0:
            batches, transfer_seconds = self._receive_prefetched_batches(wait_seconds)
        else:
            batches = self._bees_wan_broker.drain_current_batches(maximum, wait_seconds)
            transfer_seconds = time.perf_counter() - started
        transferred = time.perf_counter()
        self._inject_batches(batches)
        if not self._bees_wan_options.worker_diagnostics:
            return
        injected = time.perf_counter()

        metrics = getattr(self, "_bees_ingest_metrics", None)
        if metrics is None:
            metrics = {
                "started": started, "calls": 0, "batches": 0,
                "trajectories": 0, "experiences": 0,
                "transfer_seconds": 0.0, "inject_seconds": 0.0,
            }
            self._bees_ingest_metrics = metrics
        metrics["calls"] += 1
        metrics["batches"] += len(batches)
        metrics["trajectories"] += sum(len(batch["trajectories"]) for batch in batches)
        metrics["experiences"] += sum(int(batch.get("step_count", 0)) for batch in batches)
        metrics["transfer_seconds"] += transfer_seconds
        metrics["inject_seconds"] += injected - transferred
        interval = injected - metrics["started"]
        if interval >= 30.0:
            log_category("wan-pipeline",
                "[Bees WAN learner drain] "
                f"calls={metrics['calls']} batches={metrics['batches']} "
                f"trajectories={metrics['trajectories']} "
                f"experiences={metrics['experiences']} "
                f"experiences_per_s={metrics['experiences'] / interval:.1f} "
                f"transfer_s={metrics['transfer_seconds']:.3f} "
                f"inject_s={metrics['inject_seconds']:.3f} "
                f"requested_max_batches={maximum}",
                flush=True,
            )
            self._bees_ingest_metrics = {
                "started": injected, "calls": 0, "batches": 0,
                "trajectories": 0, "experiences": 0,
                "transfer_seconds": 0.0, "inject_seconds": 0.0,
            }

    def _step(self) -> List[Any]:
        if self._bees_local_manager is not None:
            local_steps = self._bees_local_manager._step()
            self._inject_remote_batches()
            return local_steps

        if self._bees_threaded_mode:
            # Policy publication, curriculum resets and stop handling are owned
            # by the controller, not the remote collectors. An indefinite
            # data wait here can prevent publishing the policy those actors
            # need in order to resume. Bound the idle wait and perform the
            # same fair, batched drain whether data is already queued or arrives
            # during the wait. This creates no new training experiences.
            stop_file = os.environ.get("BEES_TRAINING_STOP_FILE", "").strip()
            if stop_file and os.path.isfile(stop_file):
                raise KeyboardInterrupt
            self._inject_remote_batches(wait_seconds=0.05)
        else:
            # Synchronous PPO must continue to wait for actual experience or
            # already injected data that the controller needs to process.
            first = self._wait_for_current_remote_batch()
            if first is not None:
                self._inject_batches((first,))
            self._inject_remote_batches()

        from mlagents.trainers.env_manager import EnvironmentStep

        return [EnvironmentStep.empty(0)]

    def set_env_parameters(self, config: Optional[Dict] = None) -> None:
        if self._bees_local_manager is not None:
            self._bees_local_manager.set_env_parameters(config)
        if self._bees_wan_initial_reset:
            self._bees_wan_broker.request_parameters(config)

    def on_training_started(self, behavior_name: str, trainer_settings: Any) -> None:
        if self._bees_local_manager is not None:
            self._bees_local_manager.on_training_started(behavior_name, trainer_settings)

    @property
    def training_behaviors(self) -> Dict[str, Any]:
        if self._bees_local_manager is not None:
            specs = dict(self._bees_local_manager.training_behaviors)
            self._bees_wan_broker.set_reference_behavior_specs(specs)
            return specs
        return dict(self._bees_wan_broker.merged_behavior_specs())

    def close(self) -> None:
        self._bees_ingress_stop.set()
        receiver = self._bees_ingress_thread
        if receiver is not None:
            # Drain waits are bounded; a failed IPC is still subject to the
            # existing broker deadline. Do not retain the controller forever
            # on shutdown if the receiver is inside a failed native decode.
            receiver.join(timeout=2.0)
        try:
            self._bees_wan_broker.close()
        finally:
            if receiver is not None and receiver.is_alive():
                receiver.join(timeout=1.0)
            if self._bees_local_manager is not None:
                self._bees_local_manager.close()


def install_elastic_wan_env_manager(
    options: elastic.ElasticWanOptions,
    *,
    force_zero_local: bool = False,
    threaded_mode: bool = False,
    max_policy_lag: int = 0,
) -> Optional[elastic.ElasticWanPatch]:
    """Install the elastic EnvManager with optional zero local Unity processes."""
    if not options.enabled:
        return None

    import mlagents.trainers
    import mlagents.trainers.learn as learn
    from mlagents.trainers.agent_processor import AgentManagerQueue
    from mlagents.trainers.env_manager import EnvManager
    from mlagents.trainers.ghost.trainer import GhostTrainer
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
    original_queue_get_nowait = AgentManagerQueue.get_nowait
    original_queue_qsize = AgentManagerQueue.qsize
    original_ghost_advance = GhostTrainer.advance
    # This installation owns one learner environment manager. GhostTrainer
    # runs on its own thread when threaded=True, so only that thread may
    # decide which team receives data and mutate ghost_step.
    manager = None
    ghost_context = threading.local()
    published_team = None

    def apply_ghost_steps(trainer, env_manager):
        while True:
            try:
                trainer.ghost_step += env_manager._bees_ghost_steps.get_nowait()
            except queue.Empty:
                break

    def advance_current_self_play(trainer, hybrid_ratio):
        # Only immutable current-role IDs may reach the single wrapped trainer.
        # Historical slots are separate Unity behaviors, not alternating factions.
        from bees_mlagents_learn import _strip_explicit_outcome_marker
        from mlagents.trainers.behavior_id_utils import create_name_behavior_id
        import numpy as np

        apply_ghost_steps(trainer, manager)
        ghost_context.queues = {id(q): None for q in trainer.trajectory_queues}
        ghost_context.cohorts = {}
        try:
            # Interleave queues rather than filling the next PPO buffer from
            # one faction before reading any available opposing experience.
            ready = deque(
                (q, q.qsize()) for q in trainer.trajectory_queues
            )
            forwarded = {}
            while ready:
                source, remaining = ready.popleft()
                if not remaining:
                    continue
                parsed = trainer._name_to_parsed_behavior_id[source.behavior_id]
                if parsed.team_id not in (0, 1):
                    # A historical queue must remain empty: the actor and broker
                    # both exclude it. Do not silently admit misrouted experience.
                    raise RuntimeError("Historical-role trajectory reached the learner.")
                try:
                    trajectory = source.get_nowait()
                except AgentManagerQueue.Empty:
                    continue
                _strip_explicit_outcome_marker(trajectory)
                target = trainer._internal_trajectory_queues[parsed.brain_name]
                forwarded.setdefault(target, []).append(trajectory)
                if remaining > 1:
                    ready.append((source, remaining - 1))
            # Preserve the interleaved FIFO order with one queue insertion
            # per brain rather than a lock and notification per trajectory.
            for target, trajectories in forwarded.items():
                inner = getattr(target, "_queue", None)
                if isinstance(inner, queue.Queue) and inner.maxsize == 0:
                    with inner.not_full:
                        inner.queue.extend(trajectories)
                        inner.unfinished_tasks += len(trajectories)
                        inner.not_empty.notify_all()
                else:
                    for trajectory in trajectories:
                        target.put(trajectory)
        finally:
            ghost_context.queues = {}
            ghost_context.cohorts = {}

        trainer._next_summary_step = trainer.trainer._next_summary_step
        pool = manager._bees_curriculum_opponents
        if pool is not None and not getattr(trainer.trainer, "_bees_curriculum_pool_attached", False):
            pool.capture_initial(trainer.trainer)
            trainer.trainer._bees_curriculum_completed_update = pool.completed_update
            trainer.trainer._bees_curriculum_pool_attached = True
        trainer.trainer.advance()
        published = False
        cohort = {}
        for brain_name, source in trainer._internal_policy_queues.items():
            try:
                policy = source.get_nowait()
            except AgentManagerQueue.Empty:
                continue
            weights = policy.get_weights()
            trainer.current_policy_snapshot[brain_name] = weights
            published = True
            current_policy = None
            for team_id, queues in trainer._team_to_name_to_policy_queue.items():
                if brain_name not in queues:
                    continue
                if team_id in (2, 3) and hybrid_ratio is not None and hybrid_ratio < 1:
                    continue
                if team_id not in (0, 1):
                    raise RuntimeError("Unexpected Bees self-play policy role.")
                behavior_id = create_name_behavior_id(brain_name, team_id)
                target = trainer.get_policy(behavior_id)
                target.load_weights(weights)
                if hybrid_ratio is None:
                    queues[brain_name].put(target)
                else:
                    if current_policy is None:
                        current_policy = target
                    cohort[behavior_id] = current_policy
        if trainer.get_step - trainer.last_save > trainer.steps_between_save:
            trainer._save_snapshot()
            trainer.last_save = trainer.get_step
        # The historical pool is shared by the two opposing roles. Refresh on
        # a learner publication boundary, not by dropping or changing eligibility
        # for already collected current-role experiences. As with the original
        # snapshot pool, the first historical model is the initialization checkpoint.
        pool_changed = False
        if pool is not None and published:
            pool.refresh()
            if manager._bees_auto_history:
                active = tuple(Path(row["path"]) for row in pool.active("training"))
                pool_changed = active != manager._bees_historical_models
                manager._bees_historical_models = active
        if (hybrid_ratio is not None and hybrid_ratio < 1 and published and
                (pool_changed or (pool is not None and pool.pending_stage is not None) or
                 trainer.ghost_step - trainer.last_swap >= trainer.steps_between_swap)):
            for team_id in (2, 3):
                queues = trainer._team_to_name_to_policy_queue.get(team_id, {})
                if not queues:
                    continue
                rolling = [] if manager._bees_auto_history else trainer.policy_snapshots
                permanent = manager._bees_historical_models
                total = len(rolling) + len(permanent)
                index = np.random.randint(total) if total else -1
                for brain_name, target_queue in queues.items():
                    behavior_id = create_name_behavior_id(brain_name, team_id)
                    target = trainer.get_policy(behavior_id)
                    if index < 0:
                        # The administrator may trim the whole frozen pool.
                        # Keep historical roles functional using current weights
                        # until the next boundary adds a new legal opponent.
                        target.load_weights(trainer.current_policy_snapshot[brain_name])
                    elif index < len(rolling):
                        target.load_weights(rolling[index][brain_name])
                    else:
                        target = manager._historical_policy(target, permanent[index - len(rolling)])
                    cohort[behavior_id] = target
            trainer.last_swap = trainer.ghost_step
        if cohort:
            # No in-process Unity inference exists in this mode. Publish once
            # from the trainer thread instead of racing independent role
            # queues drained by the controller thread.
            manager._bees_wan_broker.publish_policy_cohort(cohort)
        if pool is not None and pool.pending_stage is not None and published:
            manager._bees_wan_broker.activate_curriculum_stage(*pool.pending_stage)
            pool.pending_stage = None
        # The global stock Elo is not attributable to one opponent in mixed
        # matches. Preserve its stored value without misleading rating updates.

    def ghost_advance(trainer):
        nonlocal published_team
        if manager is None:
            return original_ghost_advance(trainer)
        hybrid_ratio = manager._bees_hybrid_ratio
        external_history = getattr(GhostTrainer, "_bees_historical_opponent_patch", None)
        if hybrid_ratio is not None:
            if external_history or not force_zero_local:
                raise RuntimeError("Hybrid self-play requires the native isolated collector league.")
            if hybrid_ratio != float(trainer.play_against_latest_model_ratio):
                raise RuntimeError("Unity role probability and trainer self-play probability differ.")
            return advance_current_self_play(trainer, hybrid_ratio)
        if (force_zero_local and trainer.play_against_latest_model_ratio == 1.0
                and not external_history):
            return advance_current_self_play(trainer, None)
        team = trainer._learning_team
        broker = manager._bees_wan_broker
        if team in (0, 1) and team != published_team:
            broker.observe_learning_team(team)
            published_team = team
        apply_ghost_steps(trainer, manager)
        ghost_context.queues = {id(q): team for q in trainer.trajectory_queues}
        ghost_context.cohorts = {}
        try:
            return original_ghost_advance(trainer)
        finally:
            ghost_context.queues = {}
            ghost_context.cohorts = {}
            team = trainer._learning_team
            if team in (0, 1) and team != published_team:
                broker.observe_learning_team(team)
                published_team = team

    if threaded_mode:
        def disposition(queue_self, item):
            # The outer self-play queue contains both teams. Only the
            # inner unsuffixed PPO queue represents useful learning data.
            delivered = queue_self.behavior_id != item.trajectory.behavior_id
            ghost = False
            queues = getattr(ghost_context, "queues", {})
            if not delivered and id(queue_self) in queues:
                team = item.trajectory.behavior_id.partition("?team=")[2]
                learning_team = queues[id(queue_self)]
                ghost = learning_team in (0, 1) and team in ("0", "1") and int(team) != learning_team
            return delivered, ghost

        def version_checked_get_nowait(queue_self: Any) -> Any:
            cohort = getattr(ghost_context, "cohorts", {}).get(id(queue_self))
            if cohort is not None:
                # Stock GhostTrainer iterates exactly the qsize snapshot taken
                # on this thread. Never prefetch beyond that snapshot.
                while not cohort["ready"]:
                    if cohort["remaining"] <= 0:
                        raise AgentManagerQueue.Empty("Ghost trajectory snapshot exhausted.")
                    items, removed = version_checked_drain(
                        queue_self, cohort["remaining"], float("inf"), outer=True,
                    )
                    cohort["remaining"] -= removed
                    if not removed:
                        raise AgentManagerQueue.Empty("Ghost trajectory snapshot exhausted.")
                    cohort["ready"].extend(items)
                return cohort["ready"].popleft()
            while True:
                item = original_queue_get_nowait(queue_self)
                if not isinstance(item, _VersionedTrajectory):
                    return item
                delivered, ghost = disposition(queue_self, item)
                if item.consume(delivered=delivered, ghost=ghost):
                    return item

        def version_checked_drain(queue_self, maximum, experience_budget, *, outer=False):
            # Remove only the bounded cohort this consumer will actually stage.
            # The broker remains the sole authority for freshness and accounting.
            candidates = []
            experience_count = 0
            count = min(256, maximum)
            inner = getattr(queue_self, "_queue", None)
            if isinstance(inner, queue.Queue):
                # Match Queue.get_nowait semantics with a single lock.
                with inner.not_full:
                    while inner.queue and len(candidates) < count and experience_count < experience_budget:
                        item = inner._get()
                        candidates.append(item)
                        experience_count += len(item.steps)
                    if candidates:
                        inner.not_full.notify_all()
            else:
                for _ in range(count):
                    if experience_count >= experience_budget:
                        break
                    try:
                        item = original_queue_get_nowait(queue_self)
                    except AgentManagerQueue.Empty:
                        break
                    candidates.append(item)
                    experience_count += len(item.steps)
            accepted = [True] * len(candidates)
            grouped = {}
            for index, item in enumerate(candidates):
                if isinstance(item, _VersionedTrajectory):
                    delivered, ghost = disposition(queue_self, item) if outer else (True, False)
                    grouped.setdefault(item.broker, []).append((index, item, delivered, ghost))
            for owner, records in grouped.items():
                lags = owner.consume_versioned_trajectories([
                    item.consumption_request(delivered=delivered, ghost=ghost)
                    for _, item, delivered, ghost in records
                ])
                if len(lags) != len(records):
                    raise RuntimeError("Broker returned incomplete trajectory consumption results.")
                for (index, item, delivered, ghost), lag in zip(records, lags):
                    accepted[index] = item.apply_consumption(lag, delivered=delivered, ghost=ghost)
            return [item for item, keep in zip(candidates, accepted) if keep], len(candidates)

        def version_checked_qsize(queue_self):
            size = original_queue_qsize(queue_self)
            if id(queue_self) in getattr(ghost_context, "queues", {}):
                ghost_context.cohorts[id(queue_self)] = {
                    "remaining": size, "ready": deque(),
                }
            return size

        AgentManagerQueue.get_nowait = version_checked_get_nowait
        AgentManagerQueue.qsize = version_checked_qsize
        AgentManagerQueue._bees_drain_trajectories = version_checked_drain
        GhostTrainer.advance = ghost_advance

    class ZeroLocalElasticWanEnvManager(ZeroLocalElasticWanEnvManagerMixin, EnvManager):
        def __init__(self, env_factory: Any, run_options: Any, n_env: int = 1):
            nonlocal manager
            effective_n_env = 0 if force_zero_local else n_env
            self._bees_elastic_initialize(
                options,
                run_options,
                effective_n_env,
                env_factory,
                original_manager,
                threaded_mode=threaded_mode,
                max_policy_lag=max_policy_lag,
            )
            manager = self

    def monitored_advance(controller: Any, env_manager: Any) -> int:
        from bees_mlagents_ppo_compat import poca_update_busy_seconds_total
        from bees_hub_live_metrics import completed_ppo_work

        broker = getattr(env_manager, "_bees_wan_broker", None)
        if broker is not None and threaded_mode:
            env_manager._release_abandoned_reservations()
        # Threaded policy publications are counted by their broker owner.
        # The controller only needs a starting epoch in synchronous mode.
        starting_policy_epoch = (
            broker.policy_publication_epoch() if broker is not None and not threaded_mode else 0
        )
        if not threaded_mode:
            ghost_trainers = [
                trainer for trainer in controller.trainers.values()
                if hasattr(trainer, "ghost_step")
            ]
            if len(ghost_trainers) == 1:
                apply_ghost_steps(ghost_trainers[0], env_manager)
        result = original_advance(controller, env_manager)
        if broker is not None and threaded_mode:
            env_manager._release_abandoned_reservations()
        # These counters are observational. Threaded publication and
        # freshness do not depend on reporting every controller tick.
        # Avoid making a second broker RPC for every small trajectory cohort.
        now = time.monotonic()
        if broker is not None and (not threaded_mode or
                now - env_manager._bees_last_progress_report >= 0.25):
            env_manager._bees_last_progress_report = now
            steps = []
            ghost_discarded = 0
            ghost_queue = 0
            learning_queue = 0
            poca_staged = 0
            poca_preparing = 0
            poca_value_ready = 0
            poca_buffer = 0
            updates_in_flight = 0
            for trainer in controller.trainers.values():
                try:
                    steps.append(int(trainer.get_step))
                except Exception:
                    continue
                # GhostTrainer counts deliberately discarded non-learning steps.
                # Its outer queues contain both teams; its wrapped PPO trainer
                # owns the inner queue and the subsequent update buffers.
                ghost_discarded += int(getattr(trainer, "ghost_step", 0))
                ghost_queue += sum(
                    pending.qsize() for pending in getattr(trainer, "trajectory_queues", ())
                )
                wrapped = getattr(trainer, "trainer", trainer)
                learning_queue += sum(
                    pending.qsize() for pending in getattr(wrapped, "trajectory_queues", ())
                )
                poca_staged += int(getattr(wrapped, "_bees_poca_staged_experiences", 0))
                poca_preparing += int(getattr(wrapped, "_bees_poca_preparing_experiences", 0))
                value_inputs = getattr(wrapped, "_bees_poca_value_input", None)
                # The trainer owns this FIFO and can retire plans concurrently.
                # Snapshot the deque before inspecting futures; telemetry must
                # never index or iterate over a changing live queue.
                if value_inputs is not None:
                    poca_value_ready += sum(
                        future.done() and not future.cancelled()
                        for _, future in value_inputs.copy()
                    )
                buffer = getattr(wrapped, "update_buffer", None)
                poca_buffer += int(getattr(buffer, "num_experiences", 0))
                updates_in_flight += int(
                    getattr(wrapped, "_bees_poca_update_future", None) is not None
                )
            broker.observe_learner_advance(
                starting_policy_epoch,max(steps) if steps else None,
                poca_update_busy_seconds_total(),{
                **completed_ppo_work(),
                "ghost_discarded_steps_total": ghost_discarded,
                "ghost_input_queue_depth": ghost_queue,
                "learning_queue_depth": learning_queue,
                "poca_staged_experiences": poca_staged,
                "poca_preparing_experiences": poca_preparing,
                "poca_value_input_ready": poca_value_ready,
                "poca_update_buffer_experiences": poca_buffer,
                "ppo_updates_in_flight": updates_in_flight,
            })
        return result

    learn.SubprocessEnvManager = ZeroLocalElasticWanEnvManager
    TrainerController.advance = monitored_advance
    return elastic.ElasticWanPatch(
        original_manager,
        original_advance,
        original_queue_get_nowait if threaded_mode else None,
        original_queue_qsize if threaded_mode else None,
        original_ghost_advance if threaded_mode else None,
    )


def restore_elastic_wan_env_manager(patch: Optional[elastic.ElasticWanPatch]) -> None:
    if patch is not None and patch.agent_queue_get_nowait is not None:
        from mlagents.trainers.agent_processor import AgentManagerQueue
        from mlagents.trainers.ghost.trainer import GhostTrainer
        del AgentManagerQueue._bees_drain_trajectories
        if patch.agent_queue_qsize is not None:
            AgentManagerQueue.qsize = patch.agent_queue_qsize
        if patch.ghost_trainer_advance is not None:
            GhostTrainer.advance = patch.ghost_trainer_advance
    elastic.restore_elastic_wan_env_manager(patch)
