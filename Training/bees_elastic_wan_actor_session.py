"""Actor-session behavior that adapts WAN trajectory segmentation to the live elastic topology."""

from __future__ import annotations

import json
import math
import os
import queue
import subprocess
import time
from pathlib import Path
from typing import Any, Mapping, Optional

import bees_wan_actor_worker as worker
from bees_runtime_capacity import MAX_REMOTE_ACTOR_PROCESSES
from bees_capacity_search import fresh_experience_delta


WORKER_ENVS_TARGET_ENV = "BEES_TRAINING_WORKER_ENVS_FILE"
MANAGED_ALLOCATION_ENV = "BEES_REMOTE_ALLOCATION_FILE"
MAX_DYNAMIC_ENVS = 64
WORKER_CLOSE_SECONDS = 10.0


def read_managed_allocation(path, max_envs):
    try:
        value = json.loads(path.read_text(encoding="ascii"))
    except OSError:
        return None
    if (not isinstance(value, dict)
            or set(value) != {"revision", "env_limit", "cpus", "group_size", "paused", "process_probe", "profile"}
            or type(value["revision"]) is not int or value["revision"] < 0
            or type(value["env_limit"]) is not int or not 1 <= value["env_limit"] <= max_envs
            or type(value["cpus"]) is not int or value["cpus"] < 1
            or type(value["group_size"]) is not int or not 1 <= value["group_size"] <= MAX_REMOTE_ACTOR_PROCESSES
            or type(value["paused"]) is not bool
            or (type(value["process_probe"]) is not bool and value["process_probe"] != "supply")
            or (value["process_probe"] and not value["paused"])):
        raise ValueError("Invalid managed actor allocation.")
    profile = value["profile"]
    if profile is not None and (not isinstance(profile, list) or len(profile) != 4
            or any(type(n) is not int for n in profile)
            or not 1 <= profile[0] <= value["env_limit"]
            or not 1 <= profile[1] <= value["cpus"]
            or not 1 <= profile[2] <= min(4, value["cpus"])
            or not 0 <= profile[3] < len(worker.READY_GATHER_MICROSECONDS)):
        raise ValueError("Invalid managed actor execution profile.")
    return value


class ElasticActorSession(worker.ActorSession):
    """Legacy WAN actor session plus topology-aware rollout-horizon adjustment.

    Policy/control changes retain the base class' strict behavior: in-flight old-policy actions are
    drained, partial local trajectories are discarded, and the new central policy/control state is
    applied before more rollouts are accepted. A topology-only change is different: it changes only
    trajectory segmentation, so no environment reset or policy swap is needed.
    """

    max_envs = MAX_DYNAMIC_ENVS

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self.topology_epoch = -1
        self._pending_topology_state = None
        self._learning_team_id = None
        self._learning_team_epoch = -1
        from bees_wan_transport import curriculum_from_options
        self._curriculum = curriculum_from_options(self.central_run_options)
        self._curriculum_stage = None
        self._curriculum_replay_probability = None
        self.policy_cycle = -1
        self.learner_step = -1
        self.optimizer_busy_seconds_total = None
        self._broker_pipeline_metrics: dict[str, object] = {}
        self._pipeline_counter_samples: dict[str, tuple[float, int]] = {}
        self._pipeline_rates: dict[str, float] = {}
        self._last_consumed_sample = None
        self._group_sample = None
        self._group_rate = None
        self._process_probe_granted = False
        self._process_probe_granted_at = None
        self._process_measurement = None
        target_path = os.environ.get(WORKER_ENVS_TARGET_ENV, "").strip()
        self._env_target_path = (
            Path(target_path).expanduser().resolve() if target_path else None
        )
        self._capacity_registration_pending = False
        self._resize_failed_target = None
        self._resize_failure = None
        self._registered_env_count = int(self.env_count)
        self._downscale_registration_pending = False
        self._pending_scale_up = None
        self._pending_retirement = None
        ram = os.environ.get("BEES_REMOTE_ADAPT_RAM_MB")
        self._remote_capacity = None
        self._fixed_upload_sample = None
        self._fixed_upload_trial = None
        self._fixed_upload_retry = 0.0
        self._group_capacity = os.environ.get("BEES_REMOTE_GROUP_ADAPT") == "1"
        self._parallel_supply = self.session.get("parallel_supply_discovery") is True
        self._supply_group = os.environ.get("BEES_REMOTE_SUPPLY_GROUP")
        self._supply_group_size = int(os.environ.get("BEES_REMOTE_GROUP_SIZE", "1"))
        allocation_path = os.environ.get(MANAGED_ALLOCATION_ENV, "").strip()
        self._allocation_path = Path(allocation_path) if allocation_path else None
        self._allocation = self._read_managed_allocation() if self._allocation_path else None
        if self._allocation_path is not None and self._allocation is None:
            raise RuntimeError("Managed actor allocation is unavailable at startup.")
        if self._allocation is not None:
            self._supply_group_size = self._allocation["group_size"]
            if self.env_count > self._allocation["env_limit"]:
                raise ValueError("Initial actor population exceeds its managed allocation.")
        if ram and self._env_target_path is not None:
            limit = int(ram) * 1048576
            if limit <= 0:
                raise ValueError("Invalid remote adaptive RAM lease.")
            self._remote_capacity = self._new_remote_capacity(limit)
        if (os.environ.get("BEES_HUB_REMOTE_LEASE")=="1"
                and self.client._network_direct_receive and not self.client._local_shared_trajectory_upload):
            # Two bounded persistent connections overlap transmission,
            # compression and acknowledgement. Start within the actual
            # per-process CPU allocation; no additional queue capacity.
            cpu_budget = self._allocation["cpus"] if self._allocation else self._effective_actor_cpus
            self._active_upload_workers=min(self.upload_workers, cpu_budget or self.upload_workers, 2)
        elif self._remote_capacity is not None:
            self._active_upload_workers=1


    def _new_remote_capacity(self, limit):
        return {
            "limit": limit, "next_poll": 0.0, "retry_at": 0.0,
            "granted": False, "sample": None, "best_rate": None,
            "best_count": int(self.env_count), "direction": 1,
            "deadline": 0.0,
            "memory": {}, "memory_bytes": None, "peak_memory": 0,
            "other_topology": None, "completion_seen": None,"rates":{},
            "local_discovery": self._parallel_supply or not self._group_capacity,
            "supply_granted": False, "supply_started": None,
            "local_sample": None, "local_rates": {},
            "local_deadline": time.monotonic()+15,
            "local_pressure": None, "local_reason": "initial worker calibration",
            "local_pressure_retry": "available",
            "local_recheck_at": time.monotonic()+1800,
            "local_selected_rate": None, "local_selected_count": None,
            "local_axis": None, "local_choices": {},
            "global_axis_index":0,"global_best":None,
            "axis_trials":{},
        }

    def _remote_capacity_axes(self):
        # Discover network supply first; a transport-limited simulation
        # benchmark cannot distinguish CPU, inference and player capacity.
        network = self.client._network_direct_receive and not self.client._local_shared_trajectory_upload
        axes=[]
        if network and self._allocation_upload_limit>1:
            axes.append("upload_lanes")
        # Direct CPU actors should establish a useful simulation population
        # after transport calibration, before fine-tuning inference width.
        cpu_network = network and self.torch_device=="cpu" and self._local_inference is None
        if cpu_network:
            axes.append("environments")
        if (self.torch_device=="cpu" and self.torch_threads is None
                and self._local_inference is None and (self._effective_actor_cpus or 1)>1):
            axes.append("inference_threads")
        if not cpu_network:
            axes.append("environments")
        if not network and self._allocation_upload_limit>1:
            axes.append("upload_lanes")
        if self._local_inference is None:
            axes.append("gather_window")
        return axes

    @property
    def _allocation_env_limit(self):
        return self.max_envs if self._allocation is None else self._allocation["env_limit"]

    @property
    def _allocation_upload_limit(self):
        return min(self.upload_workers, self._effective_actor_cpus or self.upload_workers)

    def _read_managed_allocation(self):
        return read_managed_allocation(self._allocation_path, self.max_envs)

    def _refresh_managed_allocation(self):
        """Watcher owns allocation changes and resets incompatible trial evidence.

        The physical port reservation is immutable; only the logical ceiling,
        Torch budget and upload-lane budget change. The rollout thread applies
        its inference target and retires excess Unity workers normally.
        """
        if self._allocation_path is None:
            return
        value = self._read_managed_allocation()
        if value is None or value == self._allocation:
            return
        if value["revision"] <= self._allocation["revision"]:
            raise ValueError("Managed actor allocation revision did not advance.")
        previous = self._remote_capacity
        if self._process_probe_granted and value["process_probe"] != self._allocation["process_probe"]:
            operation="supply-release" if self._allocation["process_probe"]=="supply" else "release"
            self.client.capacity_trial(self.session_id, operation)
            self._process_probe_granted = False
            self._process_probe_granted_at = None
        if previous is not None:
            if previous["supply_granted"]:
                self.client.capacity_trial(self.session_id, "supply-release")
            if previous["granted"]:
                self.client.capacity_trial(self.session_id, "release")
        # Preserve the actor's current target where possible; never restore
        # an earlier, larger target just because its ceiling later grows.
        desired = self._desired_env_count()
        worker.atomic_write_text(
            self._env_target_path, str(min(desired, value["env_limit"])) + "\n", encoding="ascii")
        self._effective_actor_cpus = value["cpus"]
        self._active_upload_workers = min(self._active_upload_workers, self._allocation_upload_limit)
        if self._requested_inference_threads is not None:
            self._requested_inference_threads = min(self._requested_inference_threads, value["cpus"])
        self._supply_group_size = value["group_size"]
        changed_budget = any(value[key] != self._allocation[key] for key in ("cpus", "env_limit", "group_size"))
        self._allocation = value
        profile = value["profile"]
        if profile is not None:
            envs, threads, lanes, gather = profile
            worker.atomic_write_text(self._env_target_path, str(envs)+"\n", encoding="ascii")
            self._requested_inference_threads = min(threads, value["cpus"])
            self._active_upload_workers = min(lanes, self._allocation_upload_limit)
            self._requested_gather_index = gather
        if previous is not None:
            # Discard incompatible coordinate evidence; pausing a stable layout
            # alone does not require repeating its full local discovery.
            self._remote_capacity = self._new_remote_capacity(previous["limit"])
            layout_changed = changed_budget or previous.get("layout_changed", False)
            if not changed_budget and not previous["local_discovery"]:
                self._remote_capacity.update(local_discovery=False, retry_at=time.monotonic()+60)
            if value["paused"]:
                self._remote_capacity["layout_changed"] = layout_changed
            elif layout_changed:
                self._remote_capacity["local_discovery"] = True
                self._remote_capacity["retry_at"] = time.monotonic()+60
        self._process_measurement = None
        self._write_throughput_metrics(force=True)

    def start(self) -> None:
        if self._allocation is not None:
            os.environ["BEES_ACTOR_CPU_BUDGET"] = str(self._allocation["cpus"])
        super().start()
        if self._allocation is not None and self._allocation["profile"] is not None:
            envs, threads, lanes, gather = self._allocation["profile"]
            worker.atomic_write_text(self._env_target_path, str(envs)+"\n", encoding="ascii")
            self._requested_inference_threads = threads
            self._active_upload_workers = min(lanes, self._allocation_upload_limit)
            self._requested_gather_index = gather
        self.manager._bees_before_worker_restart = self._before_worker_restart
        if getattr(self.manager, "_bees_scheduling_slots", None) is not None:
            self.manager._bees_recover_tagged_player = self._recover_tagged_player

    def _recover_tagged_player(self, failure, gathered):
        """Replace only the failed player generation; keep healthy responses."""
        import datetime
        from mlagents.trainers.subprocess_env_manager import EnvironmentCommand

        manager = self.manager
        identifier = int(failure.worker_id)
        manager._assert_worker_can_restart(identifier, failure.payload)
        finish = getattr(manager, "_bees_finish_inference", None)
        if finish is not None:
            finish()
        self._before_worker_restart()
        self._cleanup_worker_agent_state(self.worker_offset + identifier)
        old = manager.env_workers[identifier]
        self._retire_unmanaged_scale_up_worker(old, identifier, reason="failed player recovery")
        gathered[:] = [response for response in gathered if response.worker_id != identifier]
        candidate = None
        buffered = []
        initial = []
        try:
            manager.recent_restart_timestamps[identifier].append(datetime.datetime.now())
            manager.restart_counts[identifier] += 1
            deadline = time.monotonic() + self._live_resize_startup_timeout_seconds()
            candidate = manager.create_worker(identifier, manager.step_queue,
                                              manager.env_factory, manager.run_options)
            if manager.env_parameters is not None:
                candidate.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS, manager.env_parameters)
            candidate.start_tagged()
            candidate.confirm_tagged(max(0., deadline-time.monotonic()))
            seen = set()
            while len(seen) < len(candidate.arena_slots):
                remaining = deadline-time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("Replacement Unity player did not publish its initial arenas.")
                response = manager.step_queue.get(timeout=remaining)
                if response.worker_id != identifier:
                    buffered.append(response)
                    continue
                if response.cmd == EnvironmentCommand.ENV_EXITED:
                    raise response.payload
                if (response.cmd != EnvironmentCommand.STEP
                        or getattr(response, "generation", None) != candidate.generation
                        or response.boundary.arena in seen):
                    raise RuntimeError("Invalid replacement arena frame.")
                initial.append(response)
                seen.add(response.boundary.arena)
            candidate.send(EnvironmentCommand.BEHAVIOR_SPECS)
            if not candidate.conn.poll(max(0., deadline-time.monotonic())):
                raise TimeoutError("Replacement Unity player did not confirm its policy ABI.")
            specs = candidate.recv()
            if specs.cmd != EnvironmentCommand.BEHAVIOR_SPECS or not self._behavior_specs_match(specs.payload):
                raise RuntimeError("Replacement Unity player changed behavior specifications.")
            parameters = getattr(manager, "_bees_policy_telemetry_parameters", None)
            if parameters is not None:
                candidate.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS, parameters)
            manager.env_workers[identifier] = candidate
            gathered.extend(initial)
            print(f"[Bees WAN actor] recovered tagged Unity player {identifier}; "
                  "healthy player generations retained.", flush=True)
        except BaseException:
            if candidate is not None:
                self._retire_unmanaged_scale_up_worker(candidate, identifier, reason="failed replacement startup")
            raise
        finally:
            for response in buffered:
                manager.step_queue.put(response)

    def _before_worker_restart(self) -> None:
        # The upstream restart routine drains the shared response queue and
        # assumes every worker ID is currently admitted. Reclaim any private
        # resize process before handing control to that exceptional path.
        self._cancel_pending_scale_up()
        self._poll_retirement(force=True)

    def _throughput_extra_metrics(self) -> Mapping[str, object]:
        failure = self._resize_failure
        payload: dict[str, object] = {
            # Optimizer-visible capacity must not move until Exeter has accepted the
            # corresponding worker range. Local downscale can lead this value while
            # pre-downscale trajectory uploads finish.
            "actor_id": int(self.actor_id),
            "actor_count": 1,
            "env_count": int(self._registered_env_count),
            "local_env_count": int(self.env_count),
            "arenas_per_process": int(self.arenas_per_process),
            "active_arenas": int(self.env_count*self.arenas_per_process),
            "resize_in_progress": bool(self._pending_scale_up is not None or
                self._pending_retirement is not None or self._downscale_registration_pending),
        }
        if self._group_sample is not None:
            payload["group_consumption_sample"] = dict(self._group_sample)
            if self._group_rate is not None:
                payload["group_consumed_steps_per_sec"] = self._group_rate
        if self._allocation is not None:
            payload["process_probe_granted"] = self._process_probe_granted
            payload["process_probe_granted_at"] = self._process_probe_granted_at
            if self._process_measurement is not None:
                payload["process_measurement"] = self._process_measurement
            payload["allocation_revision"] = self._allocation["revision"]
            payload["allocation_env_limit"] = self._allocation["env_limit"]
            payload["allocation_paused"] = self._allocation["paused"]
        if self.policy_cycle >= 0:
            payload["policy_cycle"] = int(self.policy_cycle)
        if self.learner_step >= 0:
            payload["learner_step_total"] = int(self.learner_step)
        optimizer_busy = getattr(
            self,
            "optimizer_busy_seconds_total",
            None,
        )
        if (
            isinstance(optimizer_busy, (int, float))
            and not isinstance(optimizer_busy, bool)
            and math.isfinite(float(optimizer_busy))
            and float(optimizer_busy) >= 0.0
        ):
            payload["optimizer_busy_seconds_total"] = float(optimizer_busy)
        payload.update(getattr(self, "_broker_pipeline_metrics", {}))
        capacity = self._remote_capacity
        if capacity is not None:
            payload["adaptive_target"] = self._desired_env_count()
            payload["adaptive_local_discovery"] = capacity["local_discovery"]
            payload["adaptive_local_reason"] = capacity["local_reason"]
            payload["adaptive_local_axis"] = capacity["local_axis"]
            if capacity.get("global_axis") is not None:
                payload["adaptive_global_axis"]=capacity["global_axis"]
            if capacity["local_selected_rate"] is not None:
                payload["adaptive_local_accepted_steps_per_sec"] = capacity["local_selected_rate"]
                payload["adaptive_local_selected_envs"] = capacity["local_selected_count"]
            payload["adaptive_retry_seconds"] = max(0.,capacity["retry_at"]-time.monotonic())
            payload["adaptive_trial_active"] = bool(capacity["granted"] or capacity["supply_granted"])
            payload["adaptive_trial_best"] = capacity.get("global_best")
            payload["adaptive_trial_reason"] = capacity.get("trial_reason")
            if capacity["memory_bytes"] is not None:
                payload["adaptive_memory_bytes"] = capacity["memory_bytes"]
            for key in ("memory_limit_bytes","available_memory_bytes","vram_fraction"):
                if key in capacity:
                    payload["adaptive_"+key] = capacity[key]
            if capacity.get("resource_sample_at") is not None:
                payload["adaptive_resource_sample_age_seconds"] = max(
                    0.,time.monotonic()-capacity["resource_sample_at"])
            if capacity.get("measured_supply_profile") is not None:
                payload["measured_supply_profile"] = capacity["measured_supply_profile"]
        if isinstance(failure, Mapping):
            payload.update(
                {
                    "env_resize_failed_target": int(failure["target_envs"]),
                    "env_resize_error": str(failure["error"]),
                    "env_resize_failure_unix_seconds": float(failure["unix_seconds"]),
                }
            )
        return payload

    def _record_resize_failure(self, target_envs: int, exc: Exception) -> None:
        self._resize_failed_target = int(target_envs)
        self._resize_failure = {
            "target_envs": int(target_envs),
            "error": f"{type(exc).__name__}: {' '.join(str(exc).split())[:240]}",
            "unix_seconds": time.time(),
        }
        self._write_throughput_metrics(force=True)
        print(
            f"[Bees WAN actor] live resize to {target_envs} envs rejected; "
            f"continuing with {self.env_count}: {self._resize_failure['error']}",
            flush=True,
        )

    def _clear_resize_failure(self) -> None:
        if self._resize_failure is None and self._resize_failed_target is None:
            return
        self._resize_failure = None
        self._resize_failed_target = None
        self._write_throughput_metrics(force=True)

    def _desired_env_count(self) -> int:
        path = self._env_target_path
        if path is None:
            return int(self.env_count)
        try:
            raw = path.read_text(encoding="ascii").strip()
        except OSError:
            # The supervisor rewrites this live-control file atomically. On Windows a
            # replacement can briefly lose a race with a reader because of filesystem,
            # antivirus, or indexing handles. Missing/unreadable for one reconciliation
            # tick therefore means "keep the current capacity and retry", not "kill the
            # WAN actor session". Malformed content below remains a hard error.
            return min(int(self.env_count), self._allocation_env_limit)
        try:
            value = int(raw)
        except ValueError as exc:
            raise RuntimeError(f"live worker env target is not an integer: {raw!r}") from exc
        if not 1 <= value <= self.max_envs:
            raise RuntimeError(
                f"live worker env target must be in 1-{self.max_envs}, got {value}"
            )
        return min(value, self._allocation_env_limit)

    def _register_current_capacity(self) -> bool:
        if not self._behavior_specs:
            return False
        self.client.env_count = int(self.env_count)
        registration = {
            "session_id": self.session_id,
            "actor_id": self.actor_id,
            "control_epoch": self.control_epoch,
            "behavior_specs": dict(self._behavior_specs),
        }

        def register() -> None:
            try:
                self.client.register(registration)
            except worker.BrokerClaimRequired:
                reclaimed_actor_id = self.client.claim(self.session_id)
                if int(reclaimed_actor_id) != int(self.actor_id):
                    raise worker.BrokerActorSlotChanged(
                        "expired actor claim moved from slot "
                        f"{self.actor_id} to {reclaimed_actor_id}"
                    )
                self.client.register(registration)

        try:
            self._retry_broker_unavailable(
                register,
                label="environment-capacity registration",
            )
        except worker.BrokerStaleActor:
            self._capacity_registration_pending = True
            self._state_changed.set()
            return False
        self._capacity_registration_pending = False
        self._registered_env_count = int(self.env_count)
        return True

    def _behavior_specs_match(self, candidate: Mapping[str, Any]) -> bool:
        from bees_wan_transport import hybrid_self_play_ratio
        ratio = hybrid_self_play_ratio(self.central_run_options)
        if ratio is not None:
            try:
                candidate = worker._expand_hybrid_behavior_specs(candidate, ratio)
            except RuntimeError:
                return False
        if set(candidate) != set(self._behavior_specs):
            return False
        return all(
            worker.wan._behavior_spec_signature(candidate[name])
            == worker.wan._behavior_spec_signature(self._behavior_specs[name])
            for name in candidate
        )

    def _cleanup_worker_agent_state(self, global_worker_id: int) -> None:
        prefix = f"agent_{int(global_worker_id)}-"
        for agent_manager in self.manager.agent_managers.values():
            clear_returns = getattr(agent_manager, "clear_team_returns", None)
            if clear_returns is not None:
                clear_returns(global_worker_id)
            direct = getattr(agent_manager,"_direct_prepared",False)
            def owns_agent(key):
                return ((isinstance(key,tuple) and len(key)==2 and key[0]==global_worker_id)
                        if direct else isinstance(key,str) and key.startswith(prefix))
            agent_ids = set()
            for name in (
                "_experience_buffers",
                "_last_take_action_outputs",
                "_last_step_result",
                "_episode_steps",
                "_episode_rewards",
            ):
                values = getattr(agent_manager, name, None)
                if isinstance(values, Mapping):
                    agent_ids.update(
                        key for key in values if owns_agent(key)
                    )
            for name in ("_current_group_obs", "_group_status"):
                groups = getattr(agent_manager, name, None)
                if isinstance(groups, Mapping):
                    for values in groups.values():
                        if isinstance(values, Mapping):
                            agent_ids.update(
                                key
                                for key in values
                                if owns_agent(key)
                            )
            for agent_id in agent_ids:
                agent_manager._clean_agent_data(agent_id)
                agent_manager._clear_group_status_and_obs(agent_id)

    def _close_tail_worker(self) -> None:
        from mlagents.trainers.subprocess_env_manager import EnvironmentCommand

        manager = self.manager
        local_worker_id = len(manager.env_workers) - 1
        target = manager.env_workers[local_worker_id]
        parked = getattr(manager, "player_parked", None)
        if (target.waiting if parked is None or target.arena_slots is None
                else not parked(target)):
            raise RuntimeError("cannot retire a Unity worker with an in-flight step")

        target.request_close()
        buffered = []
        closed = False
        deadline = time.monotonic() + WORKER_CLOSE_SECONDS
        while time.monotonic() < deadline:
            try:
                response = manager.step_queue.get(
                    timeout=min(0.25, max(0.01, deadline - time.monotonic()))
                )
            except queue.Empty:
                if not target.process.is_alive():
                    break
                continue
            if int(response.worker_id) == local_worker_id:
                if response.cmd == EnvironmentCommand.CLOSED:
                    closed = True
                    break
                # No step is in flight for an intentionally retired worker. Discard only its
                # terminal shutdown/error notifications; its unfinished trajectory state was
                # removed explicitly before this method was called.
                continue
            buffered.append(response)

        if target.process.is_alive():
            target.process.join(timeout=0.5)
        if target.process.is_alive():
            target.process.terminate()
            target.process.join(timeout=2.0)
        if target.process.is_alive():
            for response in buffered:
                manager.step_queue.put(response)
            raise RuntimeError(f"Unity worker {local_worker_id} did not stop during live resize")

        # Remove any late shutdown notification from the retired worker while preserving every
        # response belonging to the workers that stay alive.
        while True:
            try:
                response = manager.step_queue.get_nowait()
            except queue.Empty:
                break
            if int(response.worker_id) != local_worker_id:
                buffered.append(response)
            elif response.cmd == EnvironmentCommand.CLOSED:
                closed = True
        for response in buffered:
            manager.step_queue.put(response)

        target.closed = True
        drop = getattr(manager.step_queue, "drop_worker", None)
        if drop is not None:
            drop(local_worker_id)
        manager.workers_alive = max(0, int(manager.workers_alive) - 1)
        manager.env_workers.pop()
        manager.recent_restart_timestamps.pop()
        manager.restart_counts.pop()

        # ML-Agents launches Unity with start_new_session=True. If the Python environment
        # worker had to be terminated while UnityEnvironment.close() was still waiting,
        # the detached Unity player survives unless we reclaim this exact retired port.
        worker._terminate_detached_actor_unity(
            self.env_path,
            self.local_base_port + local_worker_id,
            reason=f"live resize worker {local_worker_id}",
            port_count=1,
        )
        if not closed:
            # Forced termination is still a successful retirement as long as the process is gone;
            # there is no remaining worker that can emit stale steps for this worker id.
            pass

    def _live_resize_startup_timeout_seconds(self) -> float:
        settings = getattr(
            getattr(self, "central_run_options", None),
            "env_settings",
            None,
        )
        if settings is None:
            settings = getattr(
                getattr(self.manager, "run_options", None),
                "env_settings",
                None,
            )
        try:
            timeout_wait = float(getattr(settings, "timeout_wait", 60.0))
        except (TypeError, ValueError):
            timeout_wait = 60.0
        # ML-Agents' Unity communicator gets timeout_wait seconds to establish the
        # player connection. Give the subsequent RESET/spec handshake a small margin,
        # but never allow a live capacity probe to block rollout indefinitely.
        return max(15.0, timeout_wait + 10.0)

    def _retire_unmanaged_scale_up_worker(self, candidate, local_worker_id: int, *, reason="failed live resize") -> None:
        """Reclaim a detached worker generation after removal, rejection or failure."""

        manager = self.manager
        try:
            candidate.request_close()
        except Exception:
            pass
        try:
            candidate.process.join(timeout=0.5)
        except Exception:
            pass
        if candidate.process.is_alive():
            candidate.process.terminate()
            candidate.process.join(timeout=2.0)
        if candidate.process.is_alive():
            raise RuntimeError(
                f"Unity worker {local_worker_id} did not stop during {reason}"
            )

        # A failed ML-Agents subprocess publishes ENV_EXITED/CLOSED on the shared
        # manager queue even though this candidate was never admitted to env_workers.
        # Remove only that candidate's notifications before ordinary manager stepping
        # resumes; preserve every response from the existing live environments.
        discard = getattr(manager, "discard_candidate_steps", None)
        if discard is not None:
            discard(local_worker_id)
        drop = getattr(manager.step_queue,"drop_worker",None)
        if drop is not None:
            drop(local_worker_id)
        else:
            buffered = []
            quiet_until = time.monotonic() + 0.25
            while time.monotonic() < quiet_until:
                try:
                    response = manager.step_queue.get(timeout=0.05)
                except queue.Empty:
                    continue
                if int(response.worker_id) != int(local_worker_id):
                    buffered.append(response)
            for response in buffered:
                manager.step_queue.put(response)

        try:
            candidate.conn.close()
        except Exception:
            pass
        env_path = getattr(self, "env_path", None)
        local_base_port = getattr(self, "local_base_port", None)
        if env_path is not None and isinstance(local_base_port, int):
            worker._terminate_detached_actor_unity(
                env_path,
                local_base_port + local_worker_id,
                reason=f"{reason} worker {local_worker_id}",
                port_count=1,
            )

    def _cancel_pending_scale_up(self) -> None:
        pending = self._pending_scale_up
        if pending is None:
            return
        # The candidate was never admitted to rollout. Its shutdown messages
        # are ignored by the fast manager until verified cleanup completes.
        for candidate in pending["candidates"]:
            try:
                candidate["worker"].request_close()
            except Exception:
                pass
        for candidate in pending["candidates"]:
            self._retire_unmanaged_scale_up_worker(candidate["worker"],candidate["id"])
        self.manager._bees_resize_candidate_ids = set()
        self._pending_scale_up = None

    def close(self) -> None:
        try:
            self._cancel_pending_scale_up()
        finally:
            try:
                self._poll_retirement(force=True)
            finally:
                super().close()

    def _scale_up_one(self, requested_target: int) -> bool:
        """Launch a bounded cohort of candidates while existing workers run."""
        from mlagents.trainers.env_manager import EnvironmentStep
        from mlagents.trainers.subprocess_env_manager import EnvironmentCommand

        manager = self.manager
        local_worker_id = len(manager.env_workers)
        target = min(int(requested_target), self._allocation_env_limit)
        if local_worker_id >= target:
            return False

        previous_count = int(self.env_count)
        tagged = getattr(manager, "_bees_scheduling_slots", None) is not None
        try:
            pending = self._pending_scale_up
            if pending is not None and (
                    pending["epoch"] != self.control_epoch
                    or local_worker_id+len(pending["candidates"]) > target):
                self._cancel_pending_scale_up()
                pending = None
            if pending is None:
                # Unity launch/RESET dominates the previous serial resize.
                # Respect small actor leases and the supervisor's requested
                # population; start no more than four independent players.
                width = min(target-local_worker_id,
                            max(1,min(4,(self._effective_actor_cpus or 1)//2)))
                pending = {"epoch":self.control_epoch, "candidates":[]}
                self._pending_scale_up = pending
                manager._bees_resize_candidate_ids = set(range(
                    local_worker_id,local_worker_id+width))
                for identifier in range(local_worker_id,local_worker_id+width):
                    candidate = manager.create_worker(
                        identifier,manager.step_queue,manager.env_factory,manager.run_options)
                    pending["candidates"].append({
                        "worker":candidate, "id":identifier,
                        "phase":"START_TAGGED" if tagged else EnvironmentCommand.RESET, "initial":None,
                        "deadline":time.monotonic()+self._live_resize_startup_timeout_seconds(),
                    })
                    if manager.env_parameters is not None:
                        candidate.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS,manager.env_parameters)
                    if tagged:
                        candidate.start_tagged()
                    else:
                        candidate.send(EnvironmentCommand.RESET,self._current_env_config)
                return False

            # Poll every candidate independently. A slow first RESET must
            # not postpone the other candidates' behavior-spec handshakes.
            for candidate in pending["candidates"]:
                identifier = candidate["id"]
                process = candidate["worker"]
                if not process.process.is_alive():
                    raise RuntimeError(f"new Unity worker {identifier} exited during startup")
                if candidate["phase"] is None:
                    continue
                if time.monotonic() >= candidate["deadline"]:
                    raise TimeoutError(f"new Unity worker {identifier} startup timed out")
                if candidate["phase"] == "START_TAGGED":
                    if process.conn.poll(0):
                        process.confirm_tagged(0)
                        candidate["phase"] = "ARENA_FRAMES"
                    continue
                if candidate["phase"] == "ARENA_FRAMES":
                    initial = manager.candidate_steps(process)
                    if initial is not None:
                        candidate["initial"] = initial
                        candidate["phase"] = EnvironmentCommand.BEHAVIOR_SPECS
                        process.send(EnvironmentCommand.BEHAVIOR_SPECS)
                    continue
                if not process.conn.poll(0):
                    continue
                response = process.recv()
                if response.cmd != candidate["phase"]:
                    raise RuntimeError(f"new Unity worker {identifier} returned unexpected startup response")
                if candidate["phase"] == EnvironmentCommand.RESET:
                    candidate["initial"] = response.payload
                    candidate["phase"] = EnvironmentCommand.BEHAVIOR_SPECS
                    process.send(EnvironmentCommand.BEHAVIOR_SPECS)
                else:
                    specs = response.payload
                    if not isinstance(specs,Mapping) or not self._behavior_specs_match(specs):
                        raise RuntimeError(f"new Unity worker {identifier} behavior specifications differ after reset")
                    candidate["phase"] = None
            if pending["candidates"][0]["phase"] is not None:
                return False

            # Publish the verified contiguous prefix immediately. A slow
            # later candidate must not hold back already productive players.
            initial_steps = []
            while pending["candidates"] and pending["candidates"][0]["phase"] is None:
                candidate = pending["candidates"][0]
                process = candidate["worker"]
                identifier = candidate["id"]
                if self._curriculum is not None:
                    process.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS,manager.env_parameters)
                if tagged:
                    # Candidate slots are parked until admission. Publish
                    # the current policy telemetry before their first action.
                    parameters = getattr(manager, "_bees_policy_telemetry_parameters", None)
                    if parameters is not None:
                        process.send(EnvironmentCommand.ENVIRONMENT_PARAMETERS, parameters)
                    for slot, initial in zip(process.arena_slots, candidate["initial"]):
                        mapped = worker._remap_step(initial, self.worker_offset)
                        slot.previous_step = mapped
                        initial_steps.append(mapped)
                else:
                    initial = EnvironmentStep(candidate["initial"],identifier,{}, {})
                    mapped = worker._remap_step(initial,self.worker_offset)
                    process.previous_step = mapped
                    initial_steps.append(mapped)
                manager.env_workers.append(process)
                manager.recent_restart_timestamps.append([])
                manager.restart_counts.append(0)
                manager.workers_alive += 1
                pending["candidates"].pop(0)
                manager._bees_resize_candidate_ids.discard(identifier)
            if not pending["candidates"]:
                self._pending_scale_up = None
                manager._bees_resize_candidate_ids = set()
            manager.process_steps(initial_steps)
            self.env_count = len(manager.env_workers)
            if not self._register_current_capacity():
                self._cancel_pending_scale_up()
                while len(manager.env_workers)>previous_count:
                    self._cleanup_worker_agent_state(self.worker_offset+len(manager.env_workers)-1)
                    self._close_tail_worker()
                self.env_count = self.client.env_count = previous_count
                return False
            self._clear_resize_failure()
            self._report_env_count_changed()
            self._write_throughput_metrics(force=True)
            print(f"[Bees WAN actor] scaled Unity environments {previous_count}->{self.env_count}; "
                  "rollout continued during parallel candidate startup.", flush=True)
            return True
        except Exception as exc:
            try:
                if self._pending_scale_up is not None:
                    self._cancel_pending_scale_up()
                while len(manager.env_workers)>previous_count:
                    self._cleanup_worker_agent_state(self.worker_offset+len(manager.env_workers)-1)
                    self._close_tail_worker()
                manager._bees_resize_candidate_ids = set()
            except Exception as cleanup_exc:
                raise RuntimeError("live resize candidates could not be retired cleanly") from cleanup_exc
            self.env_count = self.client.env_count = previous_count
            self._record_resize_failure(int(requested_target),exc)
            return False

    def _poll_retirement(self, *, force=False) -> bool:
        pending = self._pending_retirement
        if pending is None:
            return True
        target = pending["worker"]
        if (not force and target.process.is_alive() and
                time.monotonic() < pending["deadline"]):
            return False
        # The removed worker no longer receives steps. Reclaim its process,
        # detached player and queued notifications before reusing its port.
        self._retire_unmanaged_scale_up_worker(target, pending["id"], reason="live resize retirement")
        self.manager._bees_resize_candidate_id = None
        self._pending_retirement = None
        return True

    def _scale_down_one(self) -> bool:
        if self.env_count <= 1 or self._pending_retirement is not None:
            return False
        manager = self.manager
        local_worker_id = len(manager.env_workers) - 1
        target = manager.env_workers[local_worker_id]
        if getattr(manager, "_bees_scheduling_slots", None) is not None:
            if not manager.player_parked(target):
                return False
        elif target.waiting or local_worker_id in getattr(manager,"_bees_inference_workers",()):
            return False

        previous_count = int(self.env_count)
        target.request_close()
        self._cleanup_worker_agent_state(self.worker_offset + local_worker_id)
        # Remove the inactive tail from scheduling immediately. Its old
        # broker range stays valid until every already queued trajectory
        # referencing it has completed its upload.
        manager._bees_resize_candidate_id = local_worker_id
        manager.env_workers.pop()
        manager.recent_restart_timestamps.pop()
        manager.restart_counts.pop()
        manager.workers_alive = max(0, int(manager.workers_alive) - 1)
        self._pending_retirement = {
            "worker": target, "id": local_worker_id,
            "deadline": time.monotonic() + WORKER_CLOSE_SECONDS,
        }
        self.env_count = previous_count - 1
        self._downscale_registration_pending = True
        self._write_throughput_metrics(force=True)
        print(
            f"[Bees WAN actor] retiring Unity environment {previous_count}->{self.env_count}; "
            "remaining environments continue collecting.",
            flush=True,
        )
        return True

    def _finish_pending_downscale_registration(self) -> bool:
        if not self._downscale_registration_pending:
            return True
        if self._pending_retirement is not None or self._has_pending_worker_uploads(
                self.worker_offset + self.env_count):
            # Only uploads referencing the retired range delay registration.
            # Retained workers are free to continue simulation and uploads.
            return False
        if not self._register_current_capacity():
            return False
        self._downscale_registration_pending = False
        self._report_env_count_changed()
        self._write_throughput_metrics(force=True)
        print(
            f"[Bees WAN actor] registered reduced capacity at {self.env_count} envs "
            "after retired-worker uploads drained.",
            flush=True,
        )
        return True

    def _allow_early_dispatch(self):
        # Existing workers are already registered and remain valid while
        # a new candidate starts or an inactive tail is being reclaimed.
        # A retiring tail is excluded from new dispatch separately.
        return not self._capacity_registration_pending

    def _reconcile_env_count(self) -> bool:
        # A topology-only notification changes segmentation, not the live
        # policy/control/learning-team identity. Apply on the rollout thread
        # without entering a synchronous policy/control RPC round trip.
        topology=self._pending_topology_state
        if (topology is not None and topology["topology_epoch"]>self.topology_epoch
                and topology["policy_epoch"]==self.policy_epoch
                and topology["control_epoch"]==self.control_epoch
                and topology["learning_team_epoch"]==self._learning_team_epoch):
            self._apply_live_rollout_horizons(topology)
        if self.manager is None or self._env_target_path is None:
            return False
        desired = self._desired_env_count()
        # Quiesce only the tail being retired. It remains in the active
        # manager until its outstanding inference/step has completed and
        # its completed trajectories have been queued. Appending a new
        # worker does not invalidate existing workers' immutable waves.
        self.manager._bees_retiring_worker_id = (
            self.env_count-1 if desired<self.env_count and self.env_count>1 else None
        )
        if self._pending_scale_up is not None and desired <= self.env_count:
            self._cancel_pending_scale_up()
        if not self._poll_retirement():
            return False
        if self._resize_failed_target is not None:
            if desired != self._resize_failed_target:
                self._clear_resize_failure()
            else:
                self._finish_pending_downscale_registration()
                return False

        if desired < self.env_count:
            try:
                self._scale_down_one()
            except Exception as exc:
                self._record_resize_failure(desired, exc)
            return False
        if not self._finish_pending_downscale_registration():
            return False
        if desired > self.env_count:
            self._scale_up_one(desired)
        return False

    def _heartbeat(self) -> bool:
        try:
            self.client.reset_ack(
                {
                    "session_id": self.session_id,
                    "actor_id": self.actor_id,
                    "control_epoch": self.control_epoch,
                    "collector_discards": self.collector_discard_snapshot(),
                    "execution_profile":[self._actual_inference_threads or 1,
                                         self._active_upload_workers,
                                         worker.READY_GATHER_MICROSECONDS[self._actual_gather_index]],
                }
            )
            return True
        except worker.BrokerStaleActor:
            # Central advanced while this acknowledgement was in flight. This is a normal
            # freshness race; keep rollout paused and let the main session synchronize again.
            self._state_changed.set()
            return False

    def _apply_central_throughput(self, state: Mapping[str, Any]) -> None:
        if self._experience_pool_memory is not None:
            paused=state.get("experience_pool_supply_paused",0)
            quarters=state.get("experience_pool_supply_quarters",0 if paused else 4)
            stamp=state.get("sampled_monotonic_ns")
            if type(quarters) is int and 0<=quarters<=4 and type(stamp) is int:
                with self._upload_pending_lock:
                    # Synchronization and the watcher may overlap. Never let
                    # an older broker snapshot reassert a cleared pause.
                    if stamp>self._pool_supply_sample_ns:
                        self._pool_supply_sample_ns=stamp
                        if quarters!=self._pool_supply_quarters:
                            self._pool_supply_quarters=quarters
                            self._signal_upload_space_locked()
        cycle = state.get("policy_cycle")
        if (
            not isinstance(cycle, int)
            or isinstance(cycle, bool)
            or cycle < 0
        ):
            raise RuntimeError("Elastic WAN central state has malformed policy-cycle metadata")
        self.policy_cycle = int(cycle)

        trainer_step = state.get("trainer_step")
        if trainer_step is not None:
            if (
                not isinstance(trainer_step, int)
                or isinstance(trainer_step, bool)
                or trainer_step < 0
            ):
                raise RuntimeError("Elastic WAN central state has malformed learner-step metadata")
            self.learner_step = int(trainer_step)

        optimizer_busy = state.get("optimizer_busy_seconds_total")
        if optimizer_busy is not None:
            if (
                not isinstance(optimizer_busy, (int, float))
                or isinstance(optimizer_busy, bool)
                or not math.isfinite(float(optimizer_busy))
                or float(optimizer_busy) < 0.0
            ):
                raise RuntimeError(
                    "Elastic WAN central state has malformed optimizer-busy metadata"
                )
            self.optimizer_busy_seconds_total = float(optimizer_busy)

        broker_metrics = {}
        for remote_key, local_key in (
            ("trajectory_queue_depth", "broker_queue_depth"),
            ("trajectory_queue_capacity", "broker_queue_capacity"),
            ("broker_backpressure_total", "broker_backpressure_total"),
            ("upload_rejected_queue_full_total", "broker_upload_rejected_queue_full_total"),
            ("upload_rejected_pending_full_total", "broker_upload_rejected_pending_full_total"),
            ("upload_rejected_body_budget_total", "broker_upload_rejected_body_budget_total"),
            ("upload_rejected_closed_total", "broker_upload_rejected_closed_total"),
            ("upload_decoder_waits_total", "broker_upload_decoder_waits_total"),
            ("upload_decoder_capacity", "broker_upload_decoder_capacity"),
            ("duplicate_uploads_total", "broker_duplicate_uploads_total"),
            ("upload_buffered_body_bytes", "broker_upload_buffered_body_bytes"),
            ("upload_buffered_body_limit_bytes", "broker_upload_buffered_body_limit_bytes"),
            ("accepted_stale_steps_total", "broker_accepted_stale_steps_total"),
            ("consumed_stale_steps_total", "broker_consumed_stale_steps_total"),
            ("discarded_stale_steps_total", "broker_discarded_stale_steps_total"),
            ("accepted_team_0_steps_total", "broker_accepted_team_0_steps_total"),
            ("accepted_team_1_steps_total", "broker_accepted_team_1_steps_total"),
            ("accepted_other_steps_total", "broker_accepted_other_steps_total"),
            ("ppo_delivered_steps_total", "broker_ppo_delivered_steps_total"),
            ("ghost_discarded_steps_total", "broker_ghost_discarded_steps_total"),
            ("ghost_input_queue_depth", "broker_ghost_input_queue_depth"),
            ("learning_queue_depth", "broker_learning_queue_depth"),
            ("poca_staged_experiences", "broker_poca_staged_experiences"),
            ("poca_update_buffer_experiences", "broker_poca_update_buffer_experiences"),
            ("ppo_updates_in_flight", "broker_ppo_updates_in_flight"),
            ("pending_remote_experiences", "broker_pending_remote_experiences"),
            ("pending_remote_experience_limit", "broker_pending_remote_experience_limit"),
            ("experience_pool_enabled", "broker_experience_pool_enabled"),
            ("experience_pool_queued_bytes", "broker_experience_pool_queued_bytes"),
            ("experience_pool_capacity_bytes", "broker_experience_pool_capacity_bytes"),
            ("experience_pool_memory_pressure", "broker_experience_pool_memory_pressure"),
            ("experience_pool_supply_paused", "broker_experience_pool_supply_paused"),
            ("experience_pool_supply_quarters", "broker_experience_pool_supply_quarters"),
            ("experience_pool_supply_target_steps", "broker_experience_pool_supply_target_steps"),
            ("experience_pool_handoff_target_steps", "broker_experience_pool_handoff_target_steps"),
            ("upload_rejected_pool_full_total", "broker_upload_rejected_pool_full_total"),
        ):
            value = state.get(remote_key)
            if value is not None:
                if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                    raise RuntimeError(
                        f"Elastic WAN central state has invalid {remote_key}"
                    )
                broker_metrics[local_key] = value
        now = time.monotonic()
        for total_key, rate_key in (
            ("broker_ppo_delivered_steps_total", "broker_ppo_delivered_steps_per_sec"),
            ("broker_ghost_discarded_steps_total", "broker_ghost_discarded_steps_per_sec"),
        ):
            value = broker_metrics.get(total_key)
            if value is None:
                continue
            previous = self._pipeline_counter_samples.get(total_key)
            if previous is None or now - previous[0] >= 0.5:
                if previous is not None:
                    if value < previous[1]:
                        self._pipeline_rates.pop(rate_key, None)
                    else:
                        self._pipeline_rates[rate_key] = (
                            value - previous[1]
                        ) / (now - previous[0])
                self._pipeline_counter_samples[total_key] = (now, value)
            if rate_key in self._pipeline_rates:
                broker_metrics[rate_key] = self._pipeline_rates[rate_key]
        self._broker_pipeline_metrics = broker_metrics

        if self._supply_group is not None:
            groups = state.get("consumed_steps_by_group", {})
            group_steps = groups.get(self._supply_group, 0)
            clock = state.get("sampled_monotonic_ns")
            if type(group_steps) is int and group_steps >= 0 and type(clock) is int and clock > 0:
                sample = self._group_sample
                if sample is None:
                    self._group_sample = {"session": self.session_id, "clock": clock, "steps": group_steps}
                elif clock-sample["clock"] >= 5*10**8:
                    elapsed = (clock-sample["clock"])/1e9
                    self._group_rate = ((group_steps-sample["steps"])/elapsed
                                        if group_steps >= sample["steps"] else None)
                    self._group_sample = {"session": self.session_id, "clock": clock, "steps": group_steps}

        consumed = state.get("consumed_steps_by_actor")
        if not isinstance(consumed, Mapping):
            raise RuntimeError("Elastic WAN central state is missing consumed-step metrics")
        value = consumed.get(str(self.actor_id), consumed.get(self.actor_id, 0))
        if not isinstance(value, int) or isinstance(value, bool) or value < 0:
            raise RuntimeError("Elastic WAN central state has malformed consumed-step metrics")
        now = time.monotonic()
        with self._throughput_lock:
            previous = self._last_consumed_sample
            if previous is not None:
                previous_time, previous_value = previous
                elapsed = now - previous_time
                if value < previous_value:
                    self._learner_consumed_steps_per_sec = None
                elif elapsed >= 0.5:
                    self._learner_consumed_steps_per_sec = (
                        value - previous_value
                    ) / elapsed
            self._learner_consumed_steps_total = value
            self._last_consumed_sample = (now, value)
        self._write_throughput_metrics()

    def _apply_live_rollout_horizons(self, state: Mapping[str, Any]) -> None:
        if self.manager is None:
            return
        local_envs = state.get("local_envs")
        remote_envs = state.get("remote_envs")
        topology_epoch = state.get("topology_epoch")
        if (
            not isinstance(local_envs, int)
            or isinstance(local_envs, bool)
            or local_envs < 0
            or not isinstance(remote_envs, int)
            or isinstance(remote_envs, bool)
            or remote_envs < 0
            or not isinstance(topology_epoch, int)
            or isinstance(topology_epoch, bool)
            or topology_epoch < 0
        ):
            raise RuntimeError("Elastic WAN central state has malformed topology metadata")

        remote_arenas = state.get("remote_arenas", remote_envs)
        if type(remote_arenas) is not int or not remote_envs <= remote_arenas <= 16 * remote_envs:
            raise RuntimeError("Elastic WAN actor received invalid arena population.")
        total_envs = local_envs + remote_arenas
        if total_envs <= 0:
            raise RuntimeError("Elastic WAN actor received a topology with no rollout environments")
        from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers

        horizons = {}
        for behavior_id, manager in self.manager.agent_managers.items():
            parsed = BehaviorIdentifiers.from_name_behavior_id(behavior_id)
            trainer_settings = self.central_run_options.behaviors[parsed.brain_name]
            horizon = worker.rollout_horizon(trainer_settings, total_envs)
            manager._max_trajectory_length = horizon
            horizons[behavior_id] = horizon

        changed = horizons != self._rollout_horizons or total_envs != self.total_envs
        self.total_envs = total_envs
        self.topology_epoch = topology_epoch
        self._rollout_horizons = horizons
        if changed:
            print(
                f"[Bees WAN actor] topology local_envs={local_envs} remote_envs={remote_envs} "
                f"total_envs={total_envs} rollout_horizons={horizons}."
            )

    def _prepare_upload_trajectories(
        self, trajectories: list[Any]
    ) -> tuple[list[Any], int, Optional[int]]:
        from bees_wan_transport import hybrid_self_play_ratio, is_current_self_play_behavior
        if hybrid_self_play_ratio(self.central_run_options) is not None:
            retained = []
            ghost_steps = 0
            for trajectory in trajectories:
                if is_current_self_play_behavior(trajectory.behavior_id):
                    retained.append(trajectory)
                else:
                    ghost_steps += len(trajectory.steps)
            return retained, ghost_steps, None
        learning_team = self._learning_team_id
        epoch = self._learning_team_epoch
        if learning_team not in (0, 1) or epoch < 0:
            return trajectories, 0, None

        retained = []
        ghost_steps = 0
        for trajectory in trajectories:
            team = str(trajectory.behavior_id).partition("?team=")[2]
            if team in ("0", "1") and int(team) != learning_team:
                ghost_steps += len(trajectory.steps)
            else:
                retained.append(trajectory)
        return retained, ghost_steps, epoch

    def _synchronize_state(self, *, require_policy: bool = False) -> bool:
        # Never clear a stale-policy notification from a failed base sync.
        # The next iteration fetches the now-current exact version cohort.
        if not super()._synchronize_state(require_policy=require_policy):
            return False
        if self._downscale_registration_pending:
            # Synchronization can race a retiring worker's last upload.
            # Use the same range-drain gate as ordinary reconciliation.
            self._finish_pending_downscale_registration()
        elif self._capacity_registration_pending:
            self._register_current_capacity()
        state = self.client.state(
            self.session_id,
            self.policy_epoch,
            self.control_epoch,
            0.0,
        )
        self._apply_live_rollout_horizons(state)
        self._apply_central_throughput(state)
        if self._curriculum is not None:
            from bees_wan_transport import curriculum_env_config
            stage = state.get("curriculum_stage")
            probability = state.get("curriculum_replay_probability")
            existing = self.manager.env_parameters
            updated = curriculum_env_config(self.central_run_options, existing, state)
            if self._curriculum_stage is not None and stage < self._curriculum_stage:
                raise RuntimeError("Learner-owned Bees curriculum stage moved backward.")
            if updated != existing:
                # A new stage or replay probability only affects new battles.
                # In-flight team returns and candidate workers are preserved.
                self.manager.set_env_parameters(updated)
                self._current_env_config = updated
            if (stage, probability) != (self._curriculum_stage, self._curriculum_replay_probability):
                print(f"[Bees WAN actor] curriculum stage={stage} replay_battle_probability={probability:.4f}; applies to new battles.", flush=True)
            self._curriculum_stage = stage
            self._curriculum_replay_probability = probability
        learning_team = state.get("learning_team")
        learning_epoch = state.get("learning_team_epoch")
        if (
            not isinstance(learning_epoch, int)
            or isinstance(learning_epoch, bool)
            or learning_epoch < 0
            or learning_team not in (None, 0, 1)
        ):
            raise RuntimeError("WAN central state has invalid learning team assignment")
        from bees_wan_transport import hybrid_self_play_ratio
        hybrid = hybrid_self_play_ratio(self.central_run_options) is not None
        if hybrid and learning_team is not None:
            raise RuntimeError("Hybrid self-play received a legacy learning-team assignment.")
        if not hybrid and self._learning_team_epoch != learning_epoch:
            # Preserve no unfinished trajectories across the learning-team
            # boundary. Already uploaded batches have their own epoch and
            # are rejected if the trainer has switched sides.
            worker._drain_inflight_without_training(
                self.manager,
                self.worker_offset,
                max(1.0, float(self.central_run_options.env_settings.timeout_wait)),
            )
            worker._clear_partial_trajectories(self.manager)
            # Completed ghost-policy trajectories must also be discarded:
            # after a team swap their side becomes the learner, but these
            # observations were generated before the new assignment.
            self._collect_trajectories()
            self._discard_queued_uploads()
            print(
                f"[Bees WAN actor] learning team={learning_team} epoch={learning_epoch}.",
                flush=True,
            )
        self._learning_team_id = learning_team
        self._learning_team_epoch = learning_epoch
        if not self._heartbeat():
            return False
        if (state.get("policy_epoch") != self.policy_epoch or
                state.get("control_epoch") != self.control_epoch):
            self._state_changed.set()
            return False
        self._state_changed.clear()
        return True


    def _remote_resource_sample(self):
        """Conservative whole-job memory and physical-device headroom."""
        import psutil

        capacity = self._remote_capacity
        if os.name == "nt":
            root = psutil.Process(int(os.environ["BEES_REMOTE_ADAPT_ROOT_PID"]))
            used = 0
            for process in [root, *root.children(recursive=True)]:
                try:
                    used += int(process.memory_info().private)
                except psutil.NoSuchProcess:
                    continue
                except psutil.Error as exc:
                    raise RuntimeError("Remote process memory cannot be verified.") from exc
            limit = capacity["limit"]
        else:
            relative = next(
                line.split(":", 2)[2]
                for line in Path("/proc/self/cgroup").read_text().splitlines()
                if line.startswith("0::")
            )
            cgroup = Path("/sys/fs/cgroup") / relative.lstrip("/")
            from bees_runtime_capacity import cgroup_memory_sample
            memory = cgroup_memory_sample(cgroup)
            used = memory["working_set_bytes"]
            maximum = memory["limit_bytes"]
            limit = min(capacity["limit"], maximum) if maximum is not None else capacity["limit"]
        from bees_runtime_capacity import cpu_and_memory
        _,available=cpu_and_memory()
        if available is None:
            raise ValueError("Remote memory headroom unavailable.")
        if self._group_capacity:
            # Estimate marginal cost from this actor's process tree while
            # enforcing the actual shared job limit using the sample above.
            root = psutil.Process()
            actor_bytes = 0
            for process in [root, *root.children(recursive=True)]:
                try:
                    memory = process.memory_info()
                    actor_bytes += int(memory.private if os.name == "nt" else memory.rss)
                except psutil.NoSuchProcess:
                    continue
                except psutil.Error:
                    # Fall back to the conservative job-wide estimate; RAM
                    # safety must not depend on per-child diagnostic access.
                    actor_bytes = used
                    break
            capacity["actor_memory_bytes"] = actor_bytes
        vram = 0.0
        shared_metrics = os.environ.get("BEES_REMOTE_SHARED_INFERENCE_METRICS")
        if shared_metrics:
            import json
            try:
                record = json.loads(Path(shared_metrics).read_text(encoding="utf-8"))
                vram = float(record["gpu_memory_used_fraction"])
                if not (0 <= vram <= 1 and 0 <= time.monotonic()-record["sampled_monotonic"] <= 20):
                    raise ValueError("Shared inference GPU capacity telemetry is stale or invalid.")
            except (OSError, ValueError, KeyError, TypeError):
                # Missing device telemetry forbids growth, but must not
                # suppress an independently measured RAM safety contraction.
                vram = 1.0
        elif self.torch_device != "cpu":
            # Query the exact device used by the actor, through PyTorch's
            # CUDA/ROCm interface. No assumption about GPU manufacturer or
            # external command availability on a particular OS.
            from mlagents.torch_utils import torch
            device=torch.device(self.torch_device)
            if device.type!="cuda":
                raise ValueError("Unsupported accelerator for adaptive VRAM admission.")
            free,total=torch.cuda.mem_get_info(device.index if device.index is not None else 0)
            if not 0<=free<=total or total<=0:
                raise ValueError("Remote GPU capacity telemetry unavailable.")
            vram=(total-free)/total
        if limit <= 0 or used < 0 or available < 0:
            raise ValueError("Invalid remote RAM capacity sample.")
        return used, limit, available, vram

    def _record_measured_supply_profile(self, state, capacity, stable, used, limit, vram):
        """Retain one coherent, uncongested machine-wide supply measurement.

        This is startup placement evidence, not a PPO performance guarantee.
        Broker clock/counters and execution revisions define the interval;
        memory samples are taken from the same job-wide lease during it.
        """
        groups = state.get("registered_supply_groups", {})
        group = groups.get(str(self.actor_id))
        siblings = sorted(key for key, value in groups.items() if value == group)
        counts = state.get("registered_env_counts", {})
        revisions = state.get("registered_execution_revisions", {})
        profiles = state.get("registered_execution_profiles", {})
        accepted = state.get("accepted_steps_by_actor", {})
        consumed = state.get("consumed_steps_by_actor", {})
        clock = state.get("sampled_monotonic_ns")
        pressure_fields = (("upload_rejected_pool_full_total",) if state.get("experience_pool_enabled")==1
                           else ("broker_backpressure_total", "upload_rejected_body_budget_total",
                                 "upload_decoder_waits_total"))
        pressure = tuple(state.get(key) for key in pressure_fields)
        from bees_runtime_capacity import broker_supply_has_capacity
        supply_has_capacity = broker_supply_has_capacity(state)
        valid = (
            stable and group is not None and len(siblings) == self._supply_group_size
            and str(self.actor_id) in siblings and type(clock) is int and clock > 0
            and all(type(mapping.get(key)) is int and mapping[key] >= 0
                    for mapping in (counts, revisions, accepted, consumed) for key in siblings)
            and all(profiles.get(key) for key in siblings)
            and all(type(value) is int and value >= 0 for value in pressure)
            and supply_has_capacity is True
            and used < limit - self._ram_reserve(limit) and vram < 0.95
            and not state.get("capacity_trial_active")
            and state.get("supply_trial_count") == 0
        )
        if not valid:
            capacity.pop("supply_profile_baseline", None)
            return
        # Remote topology revisions also detect an intervening change on
        # another machine, even when its final population returns to the
        # original count. A missing observation interval cannot be treated
        # as a continuous, uncongested sample.
        signature = (state.get("control_epoch"), state.get("topology_epoch"),
                     tuple(sorted(revisions.items())), tuple(
            (key, counts[key], revisions[key], tuple(profiles[key])) for key in siblings
        ))
        totals = (sum(accepted[key] for key in siblings), sum(consumed[key] for key in siblings))
        sample = capacity.get("supply_profile_baseline")
        if (sample is None or sample["signature"] != signature
                or sample["pressure"] != pressure
                or not 0 <= clock - sample["last_clock"] <= 35 * 10**9
                or any(value < previous for value, previous in zip(totals, sample["totals"]))):
            capacity["supply_profile_baseline"] = {
                "signature": signature, "clock": clock, "last_clock": clock,
                "totals": totals, "pressure": pressure, "peak_memory": used,
            }
            return
        sample["last_clock"] = clock
        sample["peak_memory"] = max(sample["peak_memory"], used)
        elapsed = (clock - sample["clock"]) / 1e9
        if elapsed < 120:
            return
        supplied = (totals[0] - sample["totals"][0]) / elapsed
        consumed_rate = (totals[1] - sample["totals"][1]) / elapsed
        if supplied > 0 and consumed_rate > 0:
            measured = {
                "processes": len(siblings), "environments": sum(counts[key] for key in siblings),
                "seconds": elapsed, "accepted_steps_per_second": supplied,
                "consumed_steps_per_second": consumed_rate,
                "peak_memory_bytes": sample["peak_memory"],
            }
            previous = capacity.get("measured_supply_profile")
            if previous is None or consumed_rate > previous["consumed_steps_per_second"]:
                capacity["measured_supply_profile"] = measured
        # Nonoverlapping measurements, never mix incompatible layouts.
        capacity.pop("supply_profile_baseline", None)

    def _ram_reserve(self, limit):
        from bees_runtime_capacity import experience_memory_reserve
        return experience_memory_reserve(limit)

    def _discover_remote_population(self, state, capacity, desired, stable,
                                    used, limit, available, vram, now, target):
        """Independent coordinate search over simulation, inference and transport.

        Accepted experience throughput is comparable only without downstream
        congestion. Hold other local controls fixed during each coordinate
        measurement. Once the central pipeline is constrained, the existing
        exclusive marginal-throughput search becomes authoritative.
        """
        from bees_capacity_search import qualified_population, next_supply_probe, population_step

        axes=self._remote_capacity_axes()
        if capacity["local_axis"] is None:
            capacity["local_axis"]=axes[0]
        axis=capacity["local_axis"]
        rates=capacity["local_rates"]
        choices=capacity["local_choices"]
        current=(desired if axis=="environments" else
                 self._requested_inference_threads if axis=="inference_threads" else
                 self._requested_gather_index if axis=="gather_window" else
                 self._active_upload_workers)

        def set_axis(value):
            if axis=="environments":
                if value!=desired:
                    target(value,"retain measured worker capacity")
            elif axis=="inference_threads":
                self._requested_inference_threads=value
            elif axis=="gather_window":
                self._requested_gather_index=value
            else:
                self._active_upload_workers=value
            capacity.update(local_sample=None,local_deadline=now+15,peak_memory=0)

        def complete(reason, *, next_axis=True):
            best=qualified_population(rates) if rates else (
                self.env_count if axis=="environments" else current)
            if best is not None:
                set_axis(best)
                choices[axis]={"value":best,"rate":rates.get(best)}
            if axis=="environments":
                capacity["local_selected_count"]=best
                capacity["local_selected_rate"]=rates.get(best)
            following=axes.index(axis)+1
            if next_axis and following<len(axes):
                capacity.update(local_axis=axes[following],local_rates={},
                                local_pressure=None,local_reason=reason)
                return
            retained=choices.get("environments",{}).get("value",self.env_count)
            capacity.update(local_discovery=False,local_reason=reason,
                            global_axis_index=axes.index(axis) if not next_axis else 0,
                            local_sample=None,local_pressure=None,
                            best_count=retained,best_rate=None,rates={},
                            direction=1,sample=None,completion_seen=None,
                            other_topology=None,trial_started=None)
            # Keep independent calibration between probes. Coupled trials
            # can resume promptly if the learner actually becomes congested.
            capacity["local_recheck_at"]=now+1800
            capacity["retry_at"]=now+60+(self.actor_id%16)*5
            print(f"[Bees remote capacity] local discovery finished: {reason}; "
                  f"choices={choices}",flush=True)

        # Replay feedback probability changes continuously within a stage
        # to maintain its configured mixture; it is not a stage transition.
        context=(state.get("control_epoch"),state.get("curriculum_stage"))
        previous_context=capacity.get("local_context")
        capacity["local_context"]=context
        if previous_context is not None and previous_context!=context:
            if rates:
                set_axis(qualified_population(rates))
            rates.clear()
            capacity.update(local_sample=None,local_pressure=None,local_deadline=now+15,
                            local_reason="remeasure after workload change",peak_memory=0)
            capacity["memory"].clear()
            return
        if self._resize_failed_target==desired:
            complete("Unity rejected local population",next_axis=False)
            return
        if capacity.get("supply_started") is not None and now-capacity["supply_started"]>=900:
            complete("bounded supply discovery window exhausted",next_axis=False)
            return
        if (not stable or current is None
                or self._requested_inference_threads!=self._actual_inference_threads
                or self._requested_gather_index!=self._actual_gather_index
                or self._upload_inflight>self._active_upload_workers):
            capacity.update(local_sample=None,local_deadline=now+15)
            return
        if now<capacity["local_deadline"]:
            return

        from bees_runtime_capacity import broker_supply_has_capacity, broker_supply_is_uncongested
        supply_has_capacity = broker_supply_has_capacity(state)
        if (self._parallel_supply and state.get("experience_pool_enabled")==1
                and supply_has_capacity is True):
            supply_has_capacity=broker_supply_is_uncongested(state)
        fields=(("upload_rejected_pool_full_total",) if state.get("experience_pool_enabled")==1
                else ("broker_backpressure_total","upload_rejected_body_budget_total","upload_decoder_waits_total"))
        pressure=tuple(state.get(key) for key in fields)
        if supply_has_capacity is None or any(type(value) is not int or value<0 for value in pressure):
            complete("broker supply telemetry unavailable",next_axis=False)
            return
        previous_pressure=capacity["local_pressure"]
        capacity["local_pressure"]=pressure
        if (not supply_has_capacity or
                (previous_pressure is not None and
                 any(value>previous for value,previous in zip(pressure,previous_pressure)))):
            # Pressure during startup is not evidence that the actor reached
            # its own capacity. Allow one fresh local comparison when the
            # broker has headroom again, without an indefinite probe loop.
            if self._parallel_supply and capacity["local_pressure_retry"]=="available":
                capacity["local_pressure_retry"]="pending"
            complete("central supply pressure; switch to coupled throughput tuning",next_axis=False)
            return

        capacity["peak_memory"]=max(capacity["peak_memory"],used)
        with self._throughput_lock:
            accepted=self._accepted_steps_total
            staged=self._staged_steps_total
        if self._group_capacity:
            # Siblings share CPUs/GPU/link. Optimize total machine supply,
            # not the chosen actor's rate at the expense of another actor.
            groups=state.get("registered_supply_groups",{})
            counts=state.get("accepted_steps_by_actor",{})
            revisions=state.get("registered_execution_revisions",{})
            siblings=tuple(sorted(str(key) for key,value in groups.items()
                                  if value==self._supply_group))
            if (str(self.actor_id) not in siblings or
                    any(type(counts.get(key)) is not int or type(revisions.get(key)) is not int
                        for key in siblings)):
                capacity["local_sample"]=None
                return
            other_topology=tuple((key,revisions[key]) for key in siblings if key!=str(self.actor_id))
            if capacity.get("supply_siblings")!=other_topology:
                if rates:
                    set_axis(qualified_population(rates))
                capacity.update(supply_siblings=other_topology,local_sample=None,
                                local_rates={},memory={},local_deadline=now+15,
                                local_reason="remeasure after sibling allocation change")
                return
            accepted=sum(counts[key] for key in siblings)
        sample=(now,accepted,staged,current)
        previous=capacity["local_sample"]
        if previous is None or previous[3]!=current:
            capacity["local_sample"]=sample
            return
        elapsed=now-previous[0]
        if elapsed<30:
            return
        if accepted<previous[1]:
            capacity["local_sample"]=sample
            return
        if accepted==previous[1] and elapsed<120:
            return
        rate=(accepted-previous[1])/elapsed
        if rate==0 and not rates:
            complete("no completed uploads during local measurement",next_axis=False)
            return
        capacity["local_sample"]=None
        peak=capacity["peak_memory"]
        memory=capacity["memory"]
        memory[desired]=max(memory.get(desired,0),peak)
        slopes=[(memory[desired]-value)/(desired-count)
                for count,value in memory.items()
                if count<desired and value<memory[desired]]
        marginal=max(slopes,default=capacity.get("actor_memory_bytes",memory[desired])/desired)
        room=int(max(0,min(limit-peak,available)-self._ram_reserve(limit))/max(1,marginal))
        rates[current]=rate
        if axis=="environments":
            upper=min(self._allocation_env_limit,desired+room)
            if vram>=0.90:
                upper=desired
        elif axis=="inference_threads":
            upper=self._effective_actor_cpus
        elif axis=="gather_window":
            upper=len(worker.READY_GATHER_MICROSECONDS)-1 if self.env_count>1 else 0
        else:
            upper=self._allocation_upload_limit
        minimum=0 if axis=="gather_window" else 1
        candidate=next_supply_probe(rates,current,minimum,upper,
            step_floor=population_step(current) if axis=="environments" else 1)
        print(f"[Bees remote capacity] axis={axis} value={current} "
              f"{'machine_' if self._group_capacity else ''}accepted_steps_per_sec={rate:.2f} actor_staged_steps_per_sec="
              f"{(staged-previous[2])/elapsed:.2f} ram={peak/limit:.1%}",flush=True)
        if candidate is None:
            complete("independent neighboring allocations exhausted")
        else:
            set_axis(candidate)
            capacity["local_reason"]="measuring worker supply"

    def _adapt_fixed_upload_lanes(self,state):
        """Fixed simulation allocations still tune transport within their CPU lease."""
        if (os.environ.get("BEES_HUB_REMOTE_LEASE")!="1"
                or not self.client._network_direct_receive
                or self.client._local_shared_trajectory_upload
                or self._allocation is not None or self._group_capacity):
            return
        from bees_runtime_capacity import broker_supply_has_capacity
        from bees_capacity_search import MIN_GAIN, trial_retry_delay
        now = time.monotonic()
        upper = self._allocation_upload_limit
        active = self._active_upload_workers
        if upper<=1:
            return
        trial = self._fixed_upload_trial
        revisions = state.get("registered_execution_revisions", {})
        fields = (("upload_rejected_pool_full_total",) if state.get("experience_pool_enabled")==1
                  else ("broker_backpressure_total","upload_rejected_body_budget_total",
                        "upload_decoder_waits_total"))
        pressure = tuple(state.get(key) for key in fields)
        context = (state.get("control_epoch"),state.get("learning_team_epoch"),
                   state.get("curriculum_stage"),state.get("topology_epoch"),pressure,
                   tuple(sorted((key,value) for key,value in revisions.items()
                                if key!=str(self.actor_id))))
        previous = self._fixed_upload_sample
        if (broker_supply_has_capacity(state) is not True
                or any(type(value) is not int or value<0 for value in pressure)
                or (trial is not None and (context!=trial[2] or now-trial[3]>240))):
            if trial is not None:
                self._active_upload_workers = trial[0]
            self._fixed_upload_trial = self._fixed_upload_sample = None
            self._fixed_upload_retry = max(self._fixed_upload_retry,now+60)
            return
        if self._upload_inflight>active:
            self._fixed_upload_sample = None
            return
        with self._throughput_lock:
            accepted = self._accepted_steps_total
        with self._upload_pending_lock:
            backlog = self._upload_pending>active
        signature = (context,active)
        if previous is None or previous[0]!=signature or now-previous[1]>90 or accepted<previous[2]:
            self._fixed_upload_sample = (signature,now,accepted,backlog)
            return
        elapsed = now-previous[1]
        if elapsed<30:
            return
        rate = (accepted-previous[2])/elapsed
        self._fixed_upload_sample = (signature,now,accepted,backlog)
        if trial is not None:
            previous_lanes,baseline,_,started = trial
            self._fixed_upload_trial = None
            if rate<baseline*(1+MIN_GAIN):
                self._active_upload_workers = previous_lanes
            self._fixed_upload_retry = now+trial_retry_delay(
                baseline,rate,elapsed,overhead=max(60,now-started-elapsed))
            self._fixed_upload_sample = None
        elif now>=self._fixed_upload_retry and rate>0 and backlog==previous[3]:
            candidate = active+1 if backlog else active-1
            if 1<=candidate<=upper:
                # Measure both directions. An empty queue alone is not
                # evidence that reducing overlap improves useful throughput.
                self._fixed_upload_trial = (active,rate,context,now)
                self._active_upload_workers = candidate
                self._fixed_upload_sample = None

    def _adapt_remote_capacity(self, state: Mapping[str, Any]) -> None:
        """Independent supply discovery, then exclusive coupled throughput tuning."""
        self._refresh_managed_allocation()
        capacity = self._remote_capacity
        if capacity is None:
            self._adapt_fixed_upload_lanes(state)
            return
        paused = self._allocation is not None and self._allocation["paused"]
        now = time.monotonic()
        if now < capacity["next_poll"]:
            return
        capacity["next_poll"] = now + 10
        if self._allocation is not None:
            if self._allocation["process_probe"]:
                # The permanent first actor owns the machine trial. While
                # the learner is uncongested, share the global lease but
                # exclude competing supply probes in this machine group.
                operation="supply-acquire" if self._allocation["process_probe"]=="supply" else "acquire"
                self._process_probe_granted = self.client.capacity_trial(self.session_id, operation)
                self._process_probe_granted_at = time.monotonic() if self._process_probe_granted else None
            else:
                self._process_probe_granted = False
                self._process_probe_granted_at = None
        desired = self._desired_env_count()
        axes=self._remote_capacity_axes()
        index=capacity["global_axis_index"]%len(axes)
        axis_trials=capacity["axis_trials"]
        if not capacity["granted"] and not capacity.get("releasing") and not capacity["local_discovery"] and now>=capacity["retry_at"]:
            # A rejected transport candidate must not suspend an otherwise
            # profitable population or inference search for the same hour.
            ready=next((i for i in ((index+offset)%len(axes) for offset in range(len(axes)))
                        if now>=axis_trials.get(axes[i],(0.,1))[0]),None)
            if ready is None:
                capacity["retry_at"]=min(axis_trials.get(a,(0.,1))[0] for a in axes)
            else:
                index=ready
                capacity["global_axis_index"]=index
        axis=axes[index]
        capacity["global_axis"]=axis
        allocation=(desired if axis=="environments" else
                    self._requested_inference_threads if axis=="inference_threads" else
                    self._requested_gather_index if axis=="gather_window" else
                    self._active_upload_workers)

        def target(count, reason):
            count = max(1, min(self._allocation_env_limit, int(count)))
            worker.atomic_write_text(self._env_target_path, str(count) + "\n", encoding="ascii")
            capacity.update(sample=None, completion_seen=None, peak_memory=0, deadline=now+30)
            print(f"[Bees remote capacity] envs={desired}->{count}: {reason}", flush=True)

        def set_allocation(value,reason):
            if value is None or value==allocation:
                return
            if axis=="environments":
                target(value,reason)
            else:
                if axis=="inference_threads":
                    self._requested_inference_threads=value
                elif axis=="gather_window":
                    self._requested_gather_index=value
                else:
                    self._active_upload_workers=value
                capacity.update(sample=None,completion_seen=None,peak_memory=0,deadline=now+30)
                print(f"[Bees remote capacity] {axis}={allocation}->{value}: {reason}",flush=True)

        def settle(value, reason, *, advance=False):
            capacity["trial_reason"]=reason
            set_allocation(value,reason)
            if axis=="environments" and value is not None:
                capacity["best_count"]=value
            next_index=(index+1)%len(axes) if advance else index
            # Release the global lock after each coordinate. Other workers
            # can refine their allocation before this machine's next axis.
            # Keep the incumbent serving training between coordinate probes.
            # The measured deficit and resize/warmup time set the cooldown.
            capacity.pop("probe_started",None)
            delay=capacity.pop("probe_retry_delay",None)
            if delay is None:
                # An interrupted comparison is not a measured zero-SPS
                # candidate. Restore and retry a fresh baseline soon.
                delay=60
            axis_trials[axis]=(now+delay,capacity.pop("next_direction",capacity["direction"]))
            # A transport comparison belongs to the producer profile that
            # supplied it. A successful change to that profile can saturate
            # lanes which previously had enough capacity. Requalify once
            # after a measured change, rather than waiting on its old retry.
            rates = capacity["rates"]
            if (advance and axis != "upload_lanes" and "upload_lanes" in axes
                    and len(rates)>1 and value in rates and value!=next(iter(rates))
                    and self._active_upload_workers<self._allocation_upload_limit):
                with self._upload_pending_lock:
                    queued = self._upload_pending>self._active_upload_workers
                if queued:
                    axis_trials["upload_lanes"]=(now+60,1)
                    next_index=axes.index("upload_lanes")
            capacity.update(retry_at=max(now+60,min(axis_trials.get(a,(0.,1))[0] for a in axes)),
                            sample=None,peak_memory=0,global_axis_index=next_index,
                            global_best=None,best_rate=None,other_topology=None,completion_seen=None,rates={})
            capacity["releasing"]=True

        registered = state.get("registered_env_counts", {})
        if not isinstance(registered, Mapping) or str(self.actor_id) not in registered:
            return
        actual = registered[str(self.actor_id)]
        # A rejected scale-up can also occur while restoring a previously
        # measured allocation. Such a target will never become stable until
        # it is rewritten: the rollout loop deliberately stops retrying it.
        # Recover before the stability gate (including lease release), so
        # retained environments regain early dispatch and tuning can resume.
        if (self._resize_failed_target == desired and desired > self.env_count
                and (capacity.get("releasing") or
                     (not capacity["local_discovery"] and not capacity["granted"]))):
            target(self.env_count, "restore live capacity after rejected scale-up")
            capacity.update(best_count=self.env_count, best_rate=None,
                            global_best=None, rates={}, other_topology=None,
                            retry_at=now+60+(self.actor_id%16)*5)
            return
        stable = (actual == desired == self._registered_env_count == self.env_count
                  and self._requested_inference_threads==self._actual_inference_threads
                  and self._requested_gather_index==self._actual_gather_index
                  and self._upload_inflight<=self._active_upload_workers)
        # Supply ownership continues through rollback/settling, so an
        # exclusive trial cannot unknowingly measure a moving population.
        if capacity["supply_granted"] and not capacity["local_discovery"]:
            if stable:
                self.client.capacity_trial(self.session_id, "supply-release")
                capacity["supply_granted"]=False
            else:
                capacity["supply_granted"]=self.client.capacity_trial(
                    self.session_id, "supply-acquire")
            return
        # Release/rollback must remain possible when the resource probe itself
        # is unavailable (including nvidia-smi timeout or driver loss).
        if capacity.get("releasing"):
            if stable:
                if capacity["granted"]:
                    self.client.capacity_trial(self.session_id, "release")
                capacity.update(granted=False,releasing=False,trial_started=None)
            elif capacity["granted"]:
                capacity["granted"] = self.client.capacity_trial(self.session_id, "acquire")
            return
        try:
            used, limit, available, vram = self._remote_resource_sample()
        except (OSError, ValueError, KeyError, AttributeError, ImportError, StopIteration,
                RuntimeError, subprocess.SubprocessError):
            if capacity["granted"]:
                settle(capacity["global_best"], "resource telemetry unavailable")
            elif capacity["local_discovery"]:
                capacity.update(local_sample=None,local_reason="waiting for resource telemetry")
                if capacity["supply_granted"]:
                    capacity.update(local_discovery=False,local_reason="resource telemetry unavailable",
                                    retry_at=now+30)
            return
        capacity.update(memory_bytes=used,memory_limit_bytes=limit,
                        available_memory_bytes=available,vram_fraction=vram,
                        resource_sample_at=time.monotonic())
        if self._allocation is not None:
            groups = state.get("registered_supply_groups", {})
            revisions = state.get("registered_execution_revisions", {})
            profiles = state.get("registered_execution_profiles", {})
            counts = state.get("registered_env_counts", {})
            from bees_runtime_capacity import broker_supply_is_uncongested
            # Capture one broker-clock observation of the complete topology.
            # Supply probes compare machine-local profiles; coupled probes
            # additionally require all other actors to retain their profiles.
            members=[k for k in sorted(groups) if groups[k]==self._supply_group]
            others=[k for k in sorted(groups) if groups[k]!=self._supply_group]
            def known(keys):
                return all(k in revisions and k in profiles and profiles[k] and k in counts for k in keys)
            supply_open=self._parallel_supply and broker_supply_is_uncongested(state)
            supply_probe=self._allocation["process_probe"]=="supply"
            if known(members) and (known(others) or supply_probe or supply_open):
                self._process_measurement = {
                    "session": self.session_id, "clock": state.get("sampled_monotonic_ns"),
                    "free_actor_slots": state.get("free_actor_slots"),
                    "observed": now, "allocation_revision": self._allocation["revision"],
                    "control": state.get("control_epoch"), "topology": state.get("topology_epoch"),
                    "stage": state.get("curriculum_stage"),
                    "experiences": state.get("completed_ppo_experiences"),
                    "accepted_global": sum(state.get(key,0) for key in (
                        "accepted_team_0_steps_total","accepted_team_1_steps_total","accepted_other_steps_total")),
                    "delivered_global": state.get("ppo_delivered_steps_total"),
                    "other": [[k, counts[k], revisions[k], profiles[k]] for k in others]
                             if known(others) else None,
                    "members": [[k, counts[k], revisions[k], profiles[k]] for k in members],
                    "exclusive": state.get("capacity_trial_actor") == self.actor_id and self._process_probe_granted,
                    "supply_granted": self._allocation["process_probe"]=="supply" and self._process_probe_granted,
                    "supply_open": supply_open,
                    "coupled_active": bool(state.get("capacity_trial_active")),
                    "idle": not state.get("capacity_trial_active") and state.get("supply_trial_count")==0,
                    "completed": state.get("completed_ppo_monotonic_ns"),
                    "updates": state.get("completed_ppo_updates"),
                    "minibatches": state.get("completed_ppo_minibatches"),
                    "consumed": state.get("consumed_steps_by_group", {}).get(self._supply_group, 0),
                    "accepted": state.get("accepted_steps_by_group", {}).get(self._supply_group, 0),
                    "ppo_delivered": state.get("ppo_delivered_steps_by_group", {}).get(self._supply_group, 0),
                    "ram": used/limit, "vram": vram, "stable": stable,
                }
            else:
                self._process_measurement = None
        if self._parallel_supply and not paused:
            self._record_measured_supply_profile(state, capacity, stable, used, limit, vram)
        # Lease pressure always wins over trial ownership. A safety shrink
        # invalidates any other actor's measurement via the topology epoch.
        if (min(limit-used,available) <= self._ram_reserve(limit) and desired > 1
                and not (self._experience_pool_memory is not None and self._upload_pending)):
            count = max(1, desired*3//4)
            if axis!="environments" and capacity["granted"]:
                set_allocation(capacity["global_best"],"RAM safety rollback")
            target(count, "RAM headroom")
            capacity.pop("probe_started",None)
            capacity.pop("probe_retry_delay",None)
            capacity.update(best_count=count,best_rate=None,sample=None,
                            retry_at=now+1800,releasing=True,rates={},
                            local_discovery=False,local_reason="RAM safety contraction",
                            local_sample=None,global_best=None)
            return
        if paused:
            return
        if (self._parallel_supply and not capacity["local_discovery"]
                and not capacity["granted"] and stable and vram<0.90
                and not (self._allocation and self._allocation["process_probe"])):
            from bees_runtime_capacity import broker_supply_has_capacity, broker_supply_is_uncongested
            interrupted=capacity["local_pressure_retry"]=="pending"
            pool_open=broker_supply_is_uncongested(state)
            legacy_retry=(interrupted and state.get("experience_pool_enabled")!=1
                          and broker_supply_has_capacity(state) is True)
            if pool_open or legacy_retry:
                if (not state.get("capacity_trial_active") and now>=capacity["retry_at"]
                        and (interrupted or now>=capacity["local_recheck_at"])):
                    # A new independent measurement never reuses samples
                    # taken under pressure or a different workload.
                    capacity.update(local_discovery=True, local_pressure_retry="used",
                                    supply_started=None,local_sample=None,local_rates={},
                                    local_pressure=None,local_deadline=now+15,peak_memory=0,
                                    local_recheck_at=now+1800,
                                    local_reason="requalify independent worker supply")
                    if not interrupted:
                        capacity.update(local_axis=None,local_choices={})
                    print("[Bees remote capacity] requalifying independent supply",flush=True)
                elif pool_open:
                    # Uncongested production is not a reason to take the
                    # exclusive learner-wide optimizer lease.
                    return
        if capacity["local_discovery"]:
            if self._parallel_supply:
                granted=self.client.capacity_trial(self.session_id, "supply-acquire")
                if not granted:
                    if capacity["supply_granted"]:
                        # A lost lease invalidates all measurements. Retain the
                        # live allocation, then use coupled tuning.
                        capacity.update(local_discovery=False,supply_granted=False,
                                        local_reason="supply lease expired",retry_at=now+30,
                                        local_sample=None,local_rates={})
                    else:
                        capacity.update(local_sample=None,local_deadline=now+15)
                    return
                if not capacity["supply_granted"]:
                    capacity.update(supply_granted=True,supply_started=now,local_sample=None)
            elif state.get("capacity_trial_active") is True:
                capacity.update(local_sample=None,local_deadline=now+15)
                return
            # Never hold a supply lease forever waiting for a failed resize.
            if (capacity.get("supply_started") is not None and
                    now-capacity["supply_started"]>=900 and not stable):
                target(self.env_count,"supply discovery timed out during resize")
                self._requested_inference_threads=self._actual_inference_threads
                self._requested_gather_index=self._actual_gather_index
                capacity.update(local_discovery=False,local_reason="supply transition timed out",
                                retry_at=now+30)
                return
            self._discover_remote_population(state,capacity,desired,stable,
                                             used,limit,available,vram,now,target)
            return
        if now < capacity["retry_at"]:
            return
        if not capacity["granted"] and (not stable or allocation is None):
            return
        granted = self.client.capacity_trial(self.session_id, "acquire")
        if not granted:
            if capacity["granted"]:
                # A lost grant cannot authorize further growth.
                settle(capacity["global_best"], "capacity trial expired")
            capacity["granted"] = False
            return
        if not capacity["granted"]:
            capacity["trial_started"] = now
            capacity["trial_reason"]="measuring incumbent and neighboring allocation"
            capacity["global_best"]=allocation
            capacity["direction"]=axis_trials.get(axis,(0.,1))[1]
            capacity["deadline"]=now+30
        capacity["granted"] = True
        if capacity.get("trial_started") is None:
            capacity["trial_started"] = now
        if (now-capacity["trial_started"]>900 or
                capacity.get("probe_started") is not None and now-capacity["probe_started"]>240):
            settle(capacity["global_best"], "capacity comparison exceeded its measurement window",advance=True)
            return
        if self._resize_failed_target == desired:
            if axis=="environments":
                settle(self.env_count,"Unity rejected the requested environment count",advance=True)
            else:
                settle(capacity["global_best"],"Unity environment capacity is unstable")
            return
        if not stable or now < capacity["deadline"]:
            capacity.update(sample=None, completion_seen=None)
            return

        profiles=state.get("registered_execution_profiles",{})
        revisions=state.get("registered_execution_revisions",{})
        other_ids=[str(key) for key in registered if str(key)!=str(self.actor_id)]
        if (not isinstance(profiles,Mapping) or not isinstance(revisions,Mapping)
                or any(not profiles.get(key) or type(revisions.get(key)) is not int
                       for key in other_ids)):
            # A newly registered actor has not yet reported its actual profile.
            # Do not mix its startup throughput with a stable allocation.
            capacity.update(sample=None,completion_seen=None)
            return
        others=tuple(sorted((str(key),value,tuple(profiles[str(key)]),revisions[str(key)])
                            for key,value in registered.items() if str(key)!=str(self.actor_id)))
        context=(state.get("control_epoch"),state.get("curriculum_stage"),others)
        if capacity["other_topology"] is None:
            if self._group_capacity and capacity.get("memory_topology") != others:
                capacity["memory"].clear()
                capacity["memory_topology"] = others
            capacity["other_topology"] = context
        elif capacity["other_topology"] != context:
            capacity["memory"].clear()
            settle(capacity["global_best"], "curriculum, control or another actor's topology changed")
            return
        capacity["peak_memory"] = max(capacity["peak_memory"], used)
        # Compare only completed learner work, on the learner's clock.
        # Never use a cached completion from before this topology settled.
        completed = state.get("completed_ppo_monotonic_ns")
        updates = state.get("completed_ppo_updates")
        minibatches = state.get("completed_ppo_minibatches")
        experiences = state.get("completed_ppo_experiences")
        clock = state.get("sampled_monotonic_ns")
        accepted = [state.get(key) for key in (
            "accepted_team_0_steps_total","accepted_team_1_steps_total","accepted_other_steps_total")]
        if (any(type(value) is not int or value <= 0
                for value in (completed, updates, minibatches, experiences, clock))
                or any(type(value) is not int or value < 0 for value in accepted)):
            return
        current = (completed, updates, minibatches, int(state["topology_epoch"]),
                   experiences, clock, (sum(accepted),state.get("ppo_delivered_steps_total")))
        baseline = capacity["sample"]
        seen = capacity["completion_seen"]
        if seen is None:
            capacity["completion_seen"] = completed
            return
        if completed <= seen:
            return
        if baseline is None or current[3] != baseline[3]:
            capacity["sample"] = current
            return
        elapsed = (current[0] - baseline[0]) / 1e9
        from bees_capacity_search import (qualified_population, next_population_probe,
                                          population_step, trial_retry_delay, EARLY_LOSS,
                                          sustainable_minibatch_rate)
        rates = capacity["rates"]
        candidate=bool(rates) and allocation not in rates
        if elapsed < (45 if candidate else 120) or current[1] - baseline[1] < 2:
            return
        rate = sustainable_minibatch_rate(current[2]-baseline[2],elapsed,
                    current[4]-baseline[4],fresh_experience_delta(current[6],baseline[6]),
                    (current[5]-baseline[5])/1e9)
        if rate is None or (rate == 0 and not candidate):
            capacity["sample"] = current
            return
        if candidate and rate>=rates[qualified_population(rates)]*(1-EARLY_LOSS) and elapsed<120:
            return
        peak = capacity["peak_memory"]
        memory = capacity["memory"]
        memory[desired] = max(memory.get(desired, 0), peak)
        slopes = [(memory[desired]-value)/(desired-count)
                  for count,value in memory.items()
                  if count<desired and value<memory[desired]]
        marginal = max(slopes, default=capacity.get("actor_memory_bytes", memory[desired])/desired)
        room = int(max(0, min(limit-peak,available)-self._ram_reserve(limit))/max(1,marginal))
        print(f"[Bees remote capacity] measured {axis}={allocation} sustainable_minibatches_per_second={rate:.2f} "
              f"ram={peak/limit:.1%} vram={vram:.1%}",flush=True)
        reference=capacity["best_rate"]
        if vram>=0.95 and rates:
            settle(capacity["global_best"],"GPU memory headroom",advance=True)
            return
        rates[allocation]=rate
        best=qualified_population(rates)
        capacity.update(best_rate=rates[best],global_best=best)
        if candidate:
            duration=max(elapsed,now-capacity.get("probe_started",now))
            capacity["probe_retry_delay"]=trial_retry_delay(
                reference,rate,elapsed,overhead=max(60,duration-elapsed+30))
            capacity["next_direction"]=capacity["direction"] if best==allocation else -capacity["direction"]
        if axis=="environments":
            capacity["best_count"]=best
            upper=min(self._allocation_env_limit,desired+room)
            if vram>=0.90:
                upper=desired
        elif axis=="inference_threads":
            upper=self._effective_actor_cpus
        elif axis=="gather_window":
            upper=len(worker.READY_GATHER_MICROSECONDS)-1 if desired>1 else 0
        else:
            upper=self._allocation_upload_limit
        minimum=0 if axis=="gather_window" else 1
        candidate,direction=next_population_probe(
            rates,allocation,minimum,upper,capacity["direction"],
            step_floor=population_step(allocation) if axis=="environments" else 1)
        capacity["direction"]=direction
        if candidate is None:
            settle(best,"measured neighboring allocations exhausted",advance=True)
        else:
            capacity["probe_started"]=now
            set_allocation(candidate,"measure one neighboring allocation")

    def _watch_loop(self) -> None:
        while not self._upload_stop.is_set() and not self.stop.is_set():
            try:
                state = self.client.state(
                    self.session_id,
                    self.policy_epoch,
                    self.control_epoch,
                    2.0 if self._pool_supply_quarters<4 else worker.DEFAULT_STATE_WAIT_SECONDS,
                )
                remote_control_epoch = int(state.get("control_epoch", -1))
                self._apply_central_throughput(state)
                changed = (
                    int(state.get("policy_epoch", -1)) != self.policy_epoch
                    or remote_control_epoch != self.control_epoch
                    or int(state.get("learning_team_epoch", -1)) != self._learning_team_epoch
                    or (self._curriculum is not None and (
                        state.get("curriculum_stage") != self._curriculum_stage or
                        state.get("curriculum_replay_probability") != self._curriculum_replay_probability))
                )
                if not changed and int(state.get("topology_epoch",-1))>self.topology_epoch:
                    self._pending_topology_state=state
                # Repeated authenticated acknowledgements are also the liveness heartbeat. Do not
                # acknowledge an epoch the main actor loop has not applied yet.
                if remote_control_epoch == self.control_epoch:
                    acknowledged=self._heartbeat()
                    if acknowledged:
                        # Policy updates and other workers joining are normal
                        # during supply discovery. Do not require a quiet
                        # global epoch to sample the current registered worker.
                        try:
                            self._adapt_remote_capacity(state)
                        except (worker.BrokerUnavailable, worker.BrokerStaleActor):
                            # No new growth is authorized without a live broker.
                            pass
                if changed:
                    if (remote_control_epoch==self.control_epoch
                            and state.get("learning_team_epoch")==self._learning_team_epoch):
                        self._prefetch_policy_cohort(state)
                    self._state_changed.set()
                    while (
                        self._state_changed.is_set()
                        and not self._upload_stop.is_set()
                        and not self.stop.is_set()
                    ):
                        time.sleep(0.05)
            except worker.BrokerSessionChanged:
                self._session_changed.set()
                return
            except worker.BrokerStaleActor:
                self._state_changed.set()
                time.sleep(0.05)
            except worker.BrokerUnavailable:
                time.sleep(1.0)
            except BaseException as exc:
                self._thread_error.put(exc)
                return
