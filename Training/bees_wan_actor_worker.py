"""Run one persistent Bees WAN rollout actor.

A WAN actor owns several local Unity environments and performs policy inference locally. It connects
to Exeter's loopback-only ``bees_wan_actor_training`` broker through the managed private forward, receives exact
policy snapshots, assembles native ML-Agents trajectories locally, and uploads complete batches.
No optimizer, PPO update, checkpoint, candidate registration, promotion, or release work occurs here.

The helper is intentionally persistent across central continual-learning generations. A central
trainer restart changes the broker session id; the actor tears down the old Unity session, waits for
the next broker session, and rejoins using the same actor id.
"""

from __future__ import annotations

import argparse
import collections
import copy
from functools import lru_cache
from contextlib import contextmanager
import hashlib
import hmac
import http.client
import ipaddress
import io
import json
import math
import mmap
import os
import pickle
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Tuple

import numpy as np

from bees_process_safety import atomic_write_text
import bees_wan_actor_training as wan


DEFAULT_RECONNECT_SECONDS = 5.0
DEFAULT_LOCAL_UPLOAD_QUEUE = 8
DEFAULT_UPLOAD_WORKERS = 1 if os.name == "nt" else 2
MAX_COALESCED_UPLOAD_BATCHES = 16
MAX_COALESCED_UPLOAD_STEPS = 2048
READY_GATHER_MICROSECONDS = (0,100,250,500,1000,2000,4000)
DEFAULT_STATE_WAIT_SECONDS = 20.0
MAX_TRAJECTORIES_PER_UPLOAD = 256
MAX_UNITY_SEED = (1 << 31) - 1
STEP_STALL_DIAGNOSTIC_SECONDS = 30.0
STEP_STALL_RECOVERY_SECONDS = 120.0
THROUGHPUT_METRICS_ENV = "BEES_TRAINING_THROUGHPUT_FILE"
TRAINING_RUN_ID_ENV = "BEES_TRAINING_RUN_ID"
NETWORK_TRAFFIC_STATE_FILE = "worker-network-traffic.json"
MIB_BYTES = 1024 * 1024
MAX_LOCAL_UNITY_ENVS = 64
DETACHED_UNITY_SHUTDOWN_SECONDS = 2.0
LOCAL_INFERENCE_ENV = "BEES_LOCAL_INFERENCE_DIRECTORY"



class _FrozenInferenceLane:
    """Bounded collector-local CPU owner for immutable feed-forward ONNX roles.

    The rollout thread retains boundary and action ownership. Only this lane
    calls the historical engines; the existing inference wave credits bound
    outstanding work and the same readiness wait observes CPU/GPU replies.
    """
    def __init__(self, directory, profiler=None):
        from multiprocessing import Pipe
        self.reply_ready, self._signal = Pipe(duplex=False)
        self.policies = {}
        self._jobs = queue.Queue()
        self._replies = collections.deque()
        self._reply_lock = threading.Lock()
        self._profiler = profiler
        self._directory = directory
        self._thread = threading.Thread(target=self._run, daemon=True,
                                        name="bees-frozen-inference")
        self._thread.start()

    def submit(self, command, *args):
        if command == "infer-async":
            wave, cohorts = args
        elif command == "infer-stream":
            wave, cohorts = None, tuple(enumerate(args[0]))
        else:
            raise RuntimeError("Unsupported frozen inference command.")
        # Resolve the authorized exact key before the worker takes ownership.
        # Bind/unbind is restricted to the drained control boundary.
        jobs = []
        for index, (key, steps, ids) in cohorts:
            policy = self.policies.get(key)
            if policy is None or not len(steps) or len(steps) != len(ids):
                raise RuntimeError("Invalid frozen inference request.")
            jobs.append((wave, index, policy, steps))
        self._jobs.put(tuple(jobs))

    def has_ready_reply(self):
        with self._reply_lock:
            return bool(self._replies)

    def receive(self):
        with self._reply_lock:
            value = self._replies.popleft()
            if not self._replies:
                self.reply_ready.recv_bytes()
            return value

    def _publish(self, replies):
        with self._reply_lock:
            was_empty = not self._replies
            self._replies.extend(
                (index, ok, value) if wave is None else (wave, index, ok, value)
                for wave, index, ok, value in replies)
            if was_empty and self._replies:
                self._signal.send_bytes(b"r")

    def _run(self):
        from bees_arena_shared_actions import ActionMappings, MappedLocalDecisions
        mappings = ActionMappings(self._directory)
        next_reap = 0.0
        queued = collections.deque()
        closing = False
        try:
            while queued or not closing:
                if not queued:
                    try:
                        frame = self._jobs.get(timeout=1.0)
                    except queue.Empty:
                        mappings.reap_retired()
                        continue
                    if frame is None:
                        break
                    queued.extend(frame)
                # Coalesce already queued same-model requests without waiting
                # for an arbitrary batching timeout. Bound each actual batch
                # even if the next frame would cross the request/row limit.
                jobs = []
                rows = 0
                while len(jobs) < 16:
                    if not queued:
                        if closing:
                            break
                        try:
                            frame = self._jobs.get_nowait()
                        except queue.Empty:
                            break
                        if frame is None:
                            closing = True
                            break
                        queued.extend(frame)
                    count = len(queued[0][3])
                    if jobs and rows+count > 128:
                        break
                    jobs.append(queued.popleft())
                    rows += count
                groups = {}
                for job in jobs:
                    groups.setdefault(id(job[2]), []).append(job)
                for group in groups.values():
                    policy = group[0][2]
                    try:
                        action_spec = policy.behavior_spec.action_spec
                        decisions = [steps for _, _, _, steps in group]
                        if all(isinstance(steps, MappedLocalDecisions) for steps in decisions):
                            # Combine the descriptors before decoding: avoid
                            # making and then concatenating per-request dense
                            # copies of the wide ONNX observation vectors.
                            combined = MappedLocalDecisions.merge(decisions, action_spec).resolve(
                                mappings, structured=False)
                        else:
                            inputs = [(steps.resolve(mappings, structured=False)
                                       if isinstance(steps, MappedLocalDecisions) else steps,
                                       (), None) for steps in decisions]
                            combined = _merge_local_decisions(inputs, action_spec)
                        started = time.perf_counter()
                        info = policy.get_action(combined, 0)
                        if self._profiler is not None:
                            elapsed = time.perf_counter() - started
                            self._profiler.observe("historical_policy_inference", elapsed)
                            self._profiler.observe_inference_batch(len(combined))
                        offset = 0
                        replies = []
                        changed_mappings = set()
                        # Historical actions never enter PPO. For mapped
                        # inference-only roles, publish environment rows
                        # directly and return just the completion record.
                        # The collector still owns trajectory accounting.
                        try:
                            for wave, index, _, steps in group:
                                end = offset + len(steps)
                                targets = getattr(steps,"_bees_shared_action_targets",())
                                if targets:
                                    continuous = info.env_action.continuous[offset:end]
                                    discrete = info.env_action.discrete[offset:end]
                                    if not (np.isfinite(continuous).all()
                                            and np.isfinite(discrete).all()):
                                        raise RuntimeError("Nonfinite frozen arena actions.")
                                    mappings.write(steps,continuous,discrete)
                                    mappings.publish_early(steps,packed=False,changed=changed_mappings)
                                complete = bool(targets) and sum(
                                    target[4]-target[3] for target in targets)==len(steps)
                                if complete:
                                    value = ("shared-frozen-action-rows",11,11)
                                else:
                                    action = _slice_local_inference(info.action, offset, end)
                                    env_action = (action if info.env_action is info.action else
                                                  _slice_local_inference(info.env_action, offset, end))
                                    value = {"action":action,"env_action":env_action}
                                replies.append((wave,index,True,value))
                                offset=end
                        finally:
                            for memory in changed_mappings:
                                memory.notify()
                    except Exception as exc:
                        # Never publish a partial successful group followed
                        # by duplicate failure replies for those same keys.
                        replies = [(wave, index, False, str(exc)[:1000])
                                   for wave, index, _, _ in group]
                    self._publish(replies)
                if time.monotonic() >= next_reap:
                    mappings.reap_retired()
                    next_reap = time.monotonic() + 1.0
        finally:
            mappings.close()

    def close(self):
        self._jobs.put(None)
        self._thread.join()
        self.reply_ready.close()
        self._signal.close()
        self.policies.clear()


class LocalInferencePool:
    """Keep the dedicated GPU ready; borrow learner GPU only when admitted.

    A collector owns a bounded set of in-flight cohort waves. An overflow
    refusal cannot cause two actions to be applied to the same Unity decision.
    """

    def __init__(self, directory: Path, profiler=None):
        self.primary = LocalInferenceClient(directory, async_receive=True)
        self.frozen = None
        self._frozen_directory = directory.parent
        self._profiler = profiler
        secondary = os.environ.get("BEES_LOCAL_INFERENCE_OVERFLOW")
        self.secondary = LocalInferenceClient(Path(secondary), async_receive=True) if secondary else None
        self._mapping_directories = (directory,Path(secondary)) if secondary else (directory,)
        control = os.environ.get("BEES_LOCAL_INFERENCE_ROUTE")
        self.control = Path(control) if control else None
        self.index = int(os.environ.get("BEES_LOCAL_INFERENCE_COLLECTOR_INDEX", "0"))
        self.collector_count = int(os.environ.get("BEES_LOCAL_INFERENCE_COLLECTOR_COUNT", "1"))
        if self.secondary is not None and not 0<=self.index<self.collector_count:
            raise RuntimeError("Invalid shared inference collector population.")
        self.route_credit = 0.0
        self.route_slots = 0
        self.overflow_fraction = 0.0
        self.owner_samples = {}
        self.owner_rates = {}
        self.owner_admission = {}
        self.owner_latencies = {}
        self.routed_agents = 0
        self.overflow_agents = 0
        self.routes = {}
        self.primary_only = set()
        self.secondary_keys = {}
        self.secondary_bind = None
        self.retry_secondary = {}
        self.overflow_priority_lock = os.environ.get("BEES_LOCAL_INFERENCE_PRIORITY_LOCK")
        self.overflow_retry_at = 0.0
        self.overflow_retry_delay = 0.025
        self.next_read = 0.0
        # One worker can own only one unsent action; the manager excludes
        # workers already awaiting inference. Permit independent ready
        # workers to submit while an older cohort is still outstanding.
        # Small per-worker waves must not exhaust the collector's credits
        # before its other independent Unity players can submit decisions.
        self.max_pending_waves = 8
        self._async_waves = {}
        self._async_next = 0
        self._async_failure = None

    @property
    def pending_waves(self):
        return len(self._async_waves)

    def _owners(self):
        return tuple(client for client in (self.primary, self.secondary, self.frozen)
                     if client is not None)

    def _is_frozen(self, key):
        return self.frozen is not None and key in self.frozen.policies

    def _remove_frozen(self, behavior):
        if self.frozen is not None:
            for key in tuple(self.frozen.policies):
                if key[1] == behavior:
                    del self.frozen.policies[key]

    def install_frozen(self, key, policy):
        if self._async_waves:
            raise RuntimeError("Frozen policy installation requires drained waves.")
        if self.frozen is None:
            self.frozen = _FrozenInferenceLane(self._frozen_directory, self._profiler)
        # The model digest, provider and compatible behavior ABI establish
        # deterministic equivalence, even when two roles have different keys.
        signature = wan._behavior_spec_signature(policy.behavior_spec)
        for existing in self.frozen.policies.values():
            if (existing._bees_frozen_identity == policy._bees_frozen_identity
                    and existing.network_settings == policy.network_settings
                    and wan._behavior_spec_signature(existing.behavior_spec) == signature):
                policy = existing
                break
        self._remove_frozen(key[1])
        self.frozen.policies[key] = policy

    def _owner_pending(self, client):
        return any(owner is client for wave in self._async_waves.values()
                   for owner in wave["owners"].values())

    def _refresh_route(self):
        if self.secondary is None or self.control is None:
            return
        self._poll_secondary_bind()
        now = time.monotonic()
        if now >= self.next_read:
            self.next_read = now + 0.25
            try:
                count = int(self.control.read_text().strip())
                self.route_slots = count if 0<=count<=self.collector_count else 0
            except (OSError, ValueError):
                self.route_slots = 0
            if not self.route_slots:
                self.route_credit = 0.0
                self.overflow_fraction = 0.0
                if (self.secondary_keys and self.secondary_bind is None
                        and not self._owner_pending(self.secondary)):
                    for behavior in list(self.secondary_keys):
                        self.secondary.request("unregister", behavior)
                    self.secondary_keys.clear()
                return
            # The supervisor's route is a ceiling, not a forced placement.
            # Compare actual service rates (agents, not behavior names).
            # A slow or repeatedly refused borrower cannot monopolize
            # the work merely because a noisy supply probe selected 4/4.
            cap = self.route_slots/self.collector_count
            rates = {}
            pressure = {}
            for name,file in (("primary","inference-live.json"),
                              ("secondary","overflow-inference-live.json")):
                try:
                    row = json.loads((self.control.parent/file).read_text())
                    stamp = float(row["sampled_monotonic"])
                    if not 0<=now-stamp<=15:
                        raise ValueError("stale inference owner")
                    sample = (stamp,int(row["agents"]),float(row["forward_seconds"]),
                              int(row["requests"]),int(row["refusals"]))
                    previous = self.owner_samples.get(name)
                    if previous is None or sample[0]>previous[0]:
                        self.owner_samples[name] = sample
                        base = previous if previous is not None else (0,0,0,0,0)
                        agents,seconds,requests,refusals = (sample[i]-base[i] for i in range(1,5))
                        if min(agents,seconds,requests,refusals)<0:
                            # Owner restarted: cumulative counters have a
                            # new origin. Discard the previous service estimate.
                            self.owner_rates.pop(name,None)
                            self.owner_admission.pop(name,None)
                            self.owner_latencies.pop(name,None)
                        else:
                            if requests+refusals>0:
                                admitted = requests/(requests+refusals)
                                old = self.owner_admission.get(name,admitted)
                                self.owner_admission[name] = 0.7*old+0.3*admitted
                            if agents>0 and seconds>0 and requests>0:
                                rate = agents/seconds
                                old = self.owner_rates.get(name,rate)
                                self.owner_rates[name] = 0.7*old+0.3*rate
                    if name in self.owner_rates:
                        rates[name] = self.owner_rates[name]*self.owner_admission.get(name,1.0)
                    pressure[name] = max(0,min(64,int(row.get("queue_depth",0))))
                except (OSError,ValueError,KeyError,TypeError,OverflowError):
                    pass
            if "primary" in rates and "secondary" in rates:
                # Modest pressure correction, based on a recent owner
                # sample. Never starve the faster dedicated owner.
                primary = rates["primary"]*(1+0.125*min(8,pressure.get("secondary",0)))
                secondary = rates["secondary"]*(1+0.125*min(8,pressure.get("primary",0)))
                target = secondary/max(1.0,primary+secondary)
                target = max(0.05,min(0.80,target))
            else:
                # Refusal-only windows still carry evidence before the
                # borrower has ever completed a cohort. Keep a small
                # exploration budget without routing at the cold-start rate.
                target = max(0.05,0.25*self.owner_admission.get("secondary",1.0))
            self.overflow_fraction = min(cap,target)

    def _overflow_priority_available(self):
        # The learner holds the intent lock during priority GPU work.
        # Read that admission signal before sending a full cohort to a
        # borrower that would immediately refuse it. This is advisory;
        # the actual owner's nonblocking lease remains authoritative.
        if self.overflow_priority_lock is None or os.name != "posix":
            return True
        import fcntl
        with open(self.overflow_priority_lock + ".intent", "a+b") as intent:
            try:
                fcntl.flock(intent, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
            return True

    def _overflow_refused(self):
        now = time.monotonic()
        if now >= self.overflow_retry_at:
            self.overflow_retry_at = now + self.overflow_retry_delay
            self.overflow_retry_delay = min(0.25, self.overflow_retry_delay * 2)
        # Refused requests have already used their overflow credit.
        # Do not repay them with another burst while the borrower is busy.

    def _overflow_indices(self, requests, start, stop):
        self._refresh_route()
        if (self.secondary is None or self.secondary_bind is not None
                or not self.overflow_fraction
                or time.monotonic() < self.overflow_retry_at):
            return []
        # Route in bounded bursts instead of fragmenting every small wave
        # across the two owners. Accumulate fractional credit across waves;
        # each admitted cohort still has one exact policy/version owner.
        eligible = [i for i in range(start,stop)
                    if not self._is_frozen(requests[i][0])
                    and requests[i][0][1] not in self.primary_only]
        count = sum(len(requests[i][1]) for i in eligible)
        if not count:
            return []
        self.routed_agents += count
        self.route_credit += self.overflow_fraction*count
        bound = max(16,count)
        self.route_credit = min(bound,self.route_credit)
        if self.route_credit <= 0:
            return []
        # A busy priority owner is already a definitive negative admission
        # signal. Apply the same backoff as a refused RPC, rather than
        # polling the lock on every ready Unity wave.
        if not self._overflow_priority_available():
            self._overflow_refused()
            return []
        # Bound speculative overflow waves while retaining cross-collector
        # batching. An outstanding refusal must not trigger a burst of
        # additional work for an unavailable device.
        pending = sum(any(owner is self.secondary for owner in wave["owners"].values())
                      for wave in self._async_waves.values())
        if pending >= 2:
            return []
        # Route each indivisible exact-policy cohort against the work
        # already outstanding on both devices, not an all-or-nothing wave.
        # The supervisor's measured route fraction remains a budget.
        primary_rows = secondary_rows = 0
        for wave in self._async_waves.values():
            for i,owner in wave["owners"].items():
                rows = len(wave["requests"][i][1])
                if owner is self.primary:
                    primary_rows += rows
                elif owner is self.secondary:
                    secondary_rows += rows
        primary_rate = max(1., self.owner_rates.get("primary", 1.)
                           *self.owner_admission.get("primary",1.0))
        secondary_rate = max(1., self.owner_rates.get("secondary", primary_rate)
                             *self.owner_admission.get("secondary",1.0))
        selected = []
        # Account for the other requests in this wave as primary work
        # until their individual routing decision proves otherwise.
        primary_rows += sum(len(requests[i][1]) for i in range(start,stop)
                            if not self._is_frozen(requests[i][0]))
        for i in eligible:
            key,steps,_ = requests[i]
            rows = len(steps)
            if self.route_credit < rows*0.5:
                continue
            p = self.owner_latencies.get("primary",0.) + primary_rows/primary_rate
            q = self.owner_latencies.get("secondary",0.) + (secondary_rows+rows)/secondary_rate
            # Retain occasional budgeted samples of an idle borrower;
            # otherwise a stale slow sample can permanently exclude it.
            probe = not secondary_rows and self.route_credit >= rows
            if not probe and q >= p:
                continue
            if not self._secondary_ready(key,allow_bind=not selected):
                continue
            selected.append(i)
            primary_rows -= rows
            secondary_rows += rows
            self.route_credit -= rows
            self.overflow_agents += rows
        self.route_credit = max(-bound,self.route_credit)
        return selected

    def request(self, *message):
        if self._async_waves:
            raise RuntimeError("Synchronous inference/control requires drained action waves.")
        command = message[0]
        if command == "bind":
            result = self.primary.request(*message)
            if result["status"] == "ready":
                key = result["key"]
                self._remove_frozen(key[1])
                # The owner fetched the snapshot once. Overflow owners can
                # fetch that same generation on demand, without CPU copies
                # in every collector. Include its exact digest in the request.
                self.routes[key[1]] = (*message[:-1], key[3])
                self.retry_secondary.pop(key[1], None)
                if result["kind"] == "frozen_onnx":
                    self.primary_only.add(key[1])
                    self._unregister_secondary(key[1])
                else:
                    self.primary_only.discard(key[1])
            return result
        if command == "register":
            result = self.primary.request(*message)
            key = message[1]
            self._remove_frozen(key[1])
            # The portable snapshot is immutable and only the newest version
            # for each behavior is retained by this CPU-only collector.
            self.routes[key[1]] = message
            self.retry_secondary.pop(key[1], None)
            if message[-1].get("kind") == "frozen_onnx":
                self.primary_only.add(key[1])
                self._unregister_secondary(key[1])
            else:
                self.primary_only.discard(key[1])
            return result
        if command == "unregister":
            behavior = message[1]
            self._remove_frozen(behavior)
            self.routes.pop(behavior, None)
            self.primary_only.discard(behavior)
            self._unregister_secondary(behavior)
            return self.primary.request(*message)
        if command == "infer":
            return self.request_many([message[1:]])[0]
        return self.primary.request(*message)

    def retire_mapping(self,name):
        # Only called after the retiring player's outstanding boundaries
        # drain. Use a separate control connection so unrelated async
        # waves on this collector's normal connection remain intact.
        for directory in self._mapping_directories:
            client=LocalInferenceClient(directory)
            try:
                client.request("retire-mapping",name)
            finally:
                client.close()

    def _poll_secondary_bind(self, *, wait=False):
        pending=self.secondary_bind
        if pending is None or (not wait and not self.secondary.has_ready_reply()):
            return
        key,bound=pending
        attached=self.secondary.receive()
        self.secondary_bind=None
        ready=(attached["status"]=="ready" and attached["key"]==key
               if bound else bool(attached))
        if ready:
            self.secondary_keys[key[1]]=key
        else:
            self.retry_secondary[key[1]]=time.monotonic()+0.25

    def _unregister_secondary(self, behavior):
        # Control boundaries may retire a just-submitted binding. Consume
        # its reply first, without ever confusing it with an action reply.
        if self.secondary_bind is not None:
            if behavior not in self.secondary_keys and self.secondary_bind[0][1]!=behavior:
                return
            self._poll_secondary_bind(wait=True)
        if behavior in self.secondary_keys:
            self.secondary.request("unregister",behavior)
            self.secondary_keys.pop(behavior,None)

    def _secondary_ready(self, key, *, allow_bind):
        if self.secondary_bind is not None:
            return False
        behavior = key[1]
        if behavior in self.primary_only:
            return False
        registration = self.routes.get(behavior)
        if registration is None:
            raise RuntimeError("Overflow inference lacks the exact policy snapshot.")
        bound = registration[0] == "bind"
        if (bound and (registration[1] != key[:3] or registration[-1] != key[3])) or (
            not bound and registration[1] != key
        ):
            raise RuntimeError("Overflow inference lacks the exact policy snapshot.")
        now = time.monotonic()
        if now < self.retry_secondary.get(behavior, 0):
            return False
        if self.secondary_keys.get(behavior) != key:
            # Do not stall the simulation on an optional snapshot load.
            # Use the existing asynchronous receiver and keep this entire
            # wave on the primary until the borrower's exact binding is
            # acknowledged. Never mix control replies with action replies.
            if allow_bind and not self._owner_pending(self.secondary):
                self.secondary.submit(*registration)
                self.secondary_bind=(key,bound)
            return False
        return True

    def prepare_decisions(self, entries, policy):
        from bees_arena_shared_actions import MappedLocalDecisions
        local_frozen = getattr(policy, "_bees_local_frozen", False)
        # Windows player mapping retirement has its existing explicit owner.
        # Keep local CPU requests self-contained there.
        mapped = (MappedLocalDecisions.from_entries(entries,policy.behavior_spec.action_spec)
                  if not local_frozen or os.name != "nt" else None)
        if mapped is not None:
            return mapped
        if local_frozen:
            from mlagents_envs.base_env import DecisionSteps
            steps = _merge_local_decisions([(steps, (), None) for _, steps in entries],
                                          policy.behavior_spec.action_spec)
            # The CPU lane may overlap processing of the previous transition.
            # Non-mapped inputs must own their observation storage.
            return DecisionSteps(obs=[np.array(obs, copy=True) for obs in steps.obs],
                reward=steps.reward.copy(), agent_id=steps.agent_id.copy(),
                action_mask=None if steps.action_mask is None else
                    [mask.copy() for mask in steps.action_mask],
                group_id=steps.group_id.copy(), group_reward=steps.group_reward.copy())
        # The collector already owns the original dense rows for PPO.
        # Build the wire directly from worker chunks, rather than first
        # concatenating a wide intermediate DecisionSteps matrix.
        if not _structured_graph_eligible(policy):
            return None
        from bees_mlagents_structured_policy import CompactLocalDecisions
        return CompactLocalDecisions.merge([steps for _,steps in entries],
            policy.behavior_spec.action_spec,require_savings=True)

    def submit_async(self, requests):
        """Queue another exact-policy wave without waiting for earlier replies."""
        if not 1<=len(requests)<=16 or self.pending_waves>=self.max_pending_waves:
            raise RuntimeError("Invalid outstanding inference wave.")
        requests = tuple(requests)
        selected = set(self._overflow_indices(requests,0,len(requests)))
        wave_id = self._async_next
        self._async_next += 1
        owners = {i:(self.frozen if self._is_frozen(requests[i][0]) else
                     self.secondary if i in selected else self.primary)
                  for i in range(len(requests))}
        now = time.monotonic()
        self._async_waves[wave_id] = {"requests":requests,"owners":owners,
                                     "started":now,"submitted":{i:now for i in owners}}
        for client in self._owners():
            cohorts = tuple((i,requests[i]) for i,owner in owners.items() if owner is client)
            if cohorts:
                client.submit("infer-async",wave_id,cohorts)
        return wave_id

    def wait_activity(self, step_queue, timeout, wake_reader=None, *, eligible=None):
        """Wait on Unity's multiprocessing queue and outstanding GPU sockets.

        No receiver thread touches manager state. Return False for an
        inference wakeup, True for a Unity response, None for an unsupported
        queue implementation (the manager retains its bounded fallback).
        """
        from multiprocessing.connection import wait
        readers = getattr(step_queue,"wait_readers",None)
        if readers is None:
            reader = getattr(step_queue,"_reader",None)
            if reader is None:
                return None
            readers = (reader,)
        clients = [client for client in self._owners() if self._owner_pending(client)]
        active = [client.reply_ready for client in clients]
        buffered = (step_queue.has_buffered_for(eligible) if eligible is not None
                    else bool(getattr(step_queue,"has_buffered",False)))
        wakes = [wake_reader] if wake_reader is not None else []
        # The receiver publishes its in-process queue before signaling the
        # pipe. No kernel readiness check is necessary to see a buffered reply.
        if any(client.has_ready_reply() for client in clients):
            return False
        if buffered:
            return not any(conn.poll(0) for conn in wakes)
        if not readers and not active and not wakes:
            return False
        ready = wait([*readers,*active,*wakes],timeout=max(0.0,timeout))
        unity_ready = [conn for conn in ready if conn in readers]
        remember = getattr(step_queue,"remember_ready_readers",None)
        if remember is not None:
            remember(unity_ready)
        # Retain the Unity readiness even if inference wins this wakeup.
        # Only the rollout thread consumes player responses.
        return bool(unity_ready) and not any(conn in ready for conn in (*active,*wakes))

    def has_ready_reply(self):
        return any(client.has_ready_reply()
                   for client in self._owners() if self._owner_pending(client))

    def poll_async(self, timeout=0.0):
        """Return any ready cohort, including replies from different waves.

        The rollout thread owns the sockets and retains the original decision
        order. A refused borrower is reissued exactly once on the primary.
        """
        from multiprocessing.connection import wait
        if self._async_failure is not None:
            raise RuntimeError(self._async_failure)
        delivered = False
        deadline = time.monotonic()+max(0.0,timeout)
        while self._async_waves:
            now = time.monotonic()
            if any(now-wave["started"]>120 for wave in self._async_waves.values()):
                raise TimeoutError("Local GPU inference wave stalled.")
            active = {client.reply_ready:client for client in self._owners()
                      if self._owner_pending(client)}
            if not active:
                raise RuntimeError("Outstanding inference wave has no owner.")
            remaining = max(0.0,deadline-now) if not delivered else 0.0
            # A receiver already has the frame in memory. Avoid building a
            # fresh selector on every nonblocking drain and for every reply
            # in a batched socket frame. Block on the pipe only if needed.
            ready = [conn for conn,client in active.items() if client.has_ready_reply()]
            if not ready and remaining > 0.0:
                ready = wait(list(active),timeout=remaining)
            if not ready:
                break
            for conn in ready:
                client = active[conn]
                wave_id,index,ok,output = client.receive()
                wave = self._async_waves.get(wave_id)
                if (wave is None or type(index) is not int
                        or wave["owners"].get(index) is not client):
                    raise RuntimeError("Invalid asynchronous inference reply.")
                if not ok:
                    # The error reply has been consumed. This session cannot
                    # drain that wave or safely apply its remaining actions.
                    self._async_failure = "Local GPU inference: "+str(output)
                    raise RuntimeError(self._async_failure)
                if output is None:
                    if client is not self.secondary:
                        raise RuntimeError("Incomplete primary inference cohort.")
                    request = wave["requests"][index]
                    self.retry_secondary[request[0][1]] = time.monotonic()+0.05
                    self._overflow_refused()
                    wave["owners"][index] = self.primary
                    wave["submitted"][index] = time.monotonic()
                    self.primary.submit("infer-async",wave_id,((index,request),))
                    continue
                elapsed = max(0.,time.monotonic()-wave["submitted"].pop(index))
                if client is not self.frozen:
                    name = "secondary" if client is self.secondary else "primary"
                    previous = self.owner_latencies.get(name,elapsed)
                    self.owner_latencies[name] = 0.85*previous+0.15*elapsed
                if client is self.secondary:
                    self.overflow_retry_delay = 0.025
                del wave["owners"][index]
                if not wave["owners"]:
                    del self._async_waves[wave_id]
                # Structured owners send one contiguous action/statistics
                # matrix. Construct the vendor objects on the collector
                # that consumes them, not on the shared GPU dispatcher.
                if isinstance(output,tuple) and output[0]=="action-rows":
                    _,c,d,array=output
                    output=_decode_structured_action_rows(array,c,d)
                # Dispatch this completed cohort immediately, before
                # consuming another socket frame. The caller owns manager
                # state, so no additional worker or synchronization is needed.
                delivered = True
                yield wave_id,index,output

    def iter_results(self, requests):
        """Stream ready cohorts independently, preserving exact request indices."""
        if self._async_waves:
            raise RuntimeError("Synchronous inference requires drained action waves.")
        from multiprocessing.connection import wait

        def exchange(assignments):
            outstanding = {}
            for client, indices in assignments:
                if not indices:
                    continue
                client.submit("infer-stream",tuple(requests[i] for i in indices))
                outstanding[client.reply_ready] = (client,indices,set(range(len(indices))))
            error = None
            while outstanding:
                ready = [conn for conn,(client,_,_) in outstanding.items()
                         if client.has_ready_reply()]
                if not ready:
                    ready = wait(list(outstanding),timeout=120)
                if not ready:
                    raise TimeoutError("Local GPU inference stream stalled.")
                for conn in ready:
                    client,indices,pending = outstanding[conn]
                    index,ok,value = client.receive()
                    if type(index) is not int or index not in pending:
                        raise RuntimeError("Invalid shared inference result index.")
                    pending.remove(index)
                    if not pending:
                        del outstanding[conn]
                    if not ok:
                        error = error or str(value)
                    elif error is None:
                        yield indices[index],value
            if error is not None:
                raise RuntimeError("Local GPU inference: "+error)

        for start in range(0,len(requests),16):
            stop = min(start+16,len(requests))
            secondary = self._overflow_indices(requests,start,stop)
            secondary_set = set(secondary)
            frozen = [i for i in range(start,stop) if self._is_frozen(requests[i][0])]
            frozen_set = set(frozen)
            primary = [i for i in range(start,stop) if i not in secondary_set and i not in frozen_set]
            refused = []
            for index,output in exchange(((self.primary,primary),(self.secondary,secondary),
                                          (self.frozen,frozen))):
                if output is None:
                    if index not in secondary_set:
                        raise RuntimeError("Incomplete primary inference cohort.")
                    self.retry_secondary[requests[index][0][1]] = time.monotonic()+0.05
                    self._overflow_refused()
                    # The borrower did not execute this cohort. Do not
                    # repay a refusal with more work on the same GPU.
                    refused.append(index)
                else:
                    if index in secondary_set:
                        self.overflow_retry_delay = 0.025
                    yield index,output
            # Overflow refusal precedes sampling. Reissue only those indices,
            # never a cohort whose actions have already reached Unity.
            for index,output in exchange(((self.primary,refused),)):
                if output is None:
                    raise RuntimeError("Incomplete primary inference cohort.")
                yield index,output

    def request_many(self, requests):
        outputs = [None]*len(requests)
        for index,output in self.iter_results(requests):
            outputs[index] = output
        if any(output is None for output in outputs):
            raise RuntimeError("Incomplete shared inference response.")
        return outputs

    def close(self):
        try:
            self.primary.close()
        finally:
            if self.secondary is not None:
                self.secondary.close()
            if self.frozen is not None:
                self.frozen.close()
                self.frozen = None
            self.routes.clear()
            self.primary_only.clear()


def local_inference_endpoint(directory: Path):
    """Private authenticated machine-local endpoint, on Linux or Windows."""
    key = (directory / "key").read_bytes()
    if len(key) != 32:
        raise RuntimeError("Invalid shared inference owner authentication key.")
    if os.name == "nt":
        return r"\\.\pipe\bees-inference-" + hashlib.sha256(key).hexdigest(), "AF_PIPE", key
    return str(directory / "inference.sock"), "AF_UNIX", key


# Keep one bounded file-backed shared mapping per local client. The socket
# carries control/shape metadata; protocol-5 array buffers travel through
# disjoint slots. A slot is reusable only after all of its cohort replies.
_INFERENCE_SLOT_BYTES = 2 * MIB_BYTES
_INFERENCE_SLOT_COUNT = 8
_INFERENCE_SHARED_MIN_BYTES = 16 * 1024

class LocalInferenceClient:
    """Private job-local IPC with bounded asynchronous shared observation slots."""

    def __init__(self, directory: Path, *, async_receive=False):
        from multiprocessing.connection import Client

        address, family, key = local_inference_endpoint(directory)
        self.connection = Client(address, family=family, authkey=key)
        self.reply_ready = self.connection
        self._receiver = None
        self._received = collections.deque()
        if async_receive:
            # Negotiate one connection-local capability before the receiver
            # starts. Synchronous clients continue to receive single replies.
            try:
                self.connection.send_bytes(pickle.dumps(("reply-batching",),protocol=5))
                if not self.connection.poll(120):
                    raise TimeoutError("Local GPU inference reply negotiation stalled.")
                ok,ready=pickle.loads(self.connection.recv_bytes(wan.MAX_DECOMPRESSED_PAYLOAD_BYTES))
                if not ok or ready is not True:
                    raise RuntimeError("Local GPU inference owner lacks batched reply support.")
            except BaseException:
                self.connection.close()
                raise
            # Unix sockets already integrate with the rollout's joint
            # Unity/inference wait. Mapped replies contain only completion
            # metadata; read them directly instead of waking a receiver
            # thread and then sending a second kernel notification.
            # Keep the established receiver for Windows named pipes.
            if family != "AF_UNIX":
                from multiprocessing import Pipe
                self.reply_ready, self._reply_signal = Pipe(duplex=False)
                self._reply_lock = threading.Lock()
                self._receive_stop = threading.Event()
                self._receiver = threading.Thread(target=self._receive_loop, daemon=True,
                                                  name="bees-inference-receiver")
                self._receiver.start()
        self._shared_path = None
        self._shared_mapping = None
        self._shared_waves = {}
        self._shared_directory = directory if family == "AF_UNIX" else None

    def _submit_shared(self, message):
        if self._shared_directory is None or message[0] != "infer-async":
            return False
        wave, cohorts = message[1:]
        from bees_arena_shared_actions import MappedLocalDecisions
        # Mapped decisions already borrow the actual Unity observation
        # rows. Sending the small reference/side-channel record inline
        # avoids a second complete protocol-5 serialization just to
        # discover that it is below the shared-array threshold.
        if all(isinstance(request[1],MappedLocalDecisions) for _,request in cohorts):
            return False
        used = {slot for slot, _ in self._shared_waves.values()}
        slot = next((i for i in range(_INFERENCE_SLOT_COUNT) if i not in used), None)
        if slot is None or wave in self._shared_waves:
            return False
        buffers = []
        metadata = pickle.dumps(message, protocol=5, buffer_callback=buffers.append)
        views = [buffer.raw() for buffer in buffers]
        sizes = tuple(view.nbytes for view in views)
        total = sum(sizes)
        if (total<_INFERENCE_SHARED_MIN_BYTES
                or sum((size+7)&~7 for size in sizes)>_INFERENCE_SLOT_BYTES):
            return False
        if self._shared_mapping is None:
            fd = None
            path = None
            try:
                fd, path = tempfile.mkstemp(prefix="infer-array-", dir=self._shared_directory)
                os.ftruncate(fd, _INFERENCE_SLOT_COUNT * _INFERENCE_SLOT_BYTES)
                self._shared_mapping = mmap.mmap(fd, 0, access=mmap.ACCESS_WRITE)
                self._shared_path = Path(path)
            except OSError:
                if path is not None:
                    Path(path).unlink(missing_ok=True)
                self._shared_directory = None
                return False
            finally:
                if fd is not None:
                    os.close(fd)
        cursor = slot * _INFERENCE_SLOT_BYTES
        for view, size in zip(views, sizes):
            self._shared_mapping[cursor:cursor+size] = view
            cursor += (size+7)&~7
        descriptor = ("infer-shared", self._shared_path.name, slot, sizes, metadata)
        self._shared_waves[wave] = (slot, {index for index, _ in cohorts})
        self.connection.send_bytes(pickle.dumps(descriptor, protocol=5))
        return True

    def submit(self, *message):
        if self._submit_shared(message):
            return
        # Small requests and nonlocal platforms keep the single socket frame.
        self.connection.send_bytes(pickle.dumps(message, protocol=5))

    @staticmethod
    def _decode_reply_frame(frame):
        if isinstance(frame,tuple) and len(frame)==2 and frame[0]=="reply-batch":
            replies=frame[1]
            if (not isinstance(replies,tuple) or not 2<=len(replies)<=16
                    or any(not isinstance(reply,tuple) or len(reply)!=2
                           or type(reply[0]) is not bool for reply in replies)):
                raise RuntimeError("Invalid local inference reply batch.")
            return replies
        return (frame,)

    def _receive_loop(self):
        # Drain socket frames even while the rollout thread handles Unity
        # steps or trajectories. Only that rollout thread applies replies
        # and releases the original shared observation slots. The existing
        # wave/cohort credits bound the number of outstanding replies.
        while not self._receive_stop.is_set():
            try:
                if not self.connection.poll(0.1):
                    continue
                frame = pickle.loads(self.connection.recv_bytes(wan.MAX_DECOMPRESSED_PAYLOAD_BYTES))
                replies=self._decode_reply_frame(frame)
                error = None
            except Exception as exc:
                replies, error = (None,), exc
            with self._reply_lock:
                if self._receive_stop.is_set():
                    return
                was_empty = not self._received
                self._received.extend((reply,error) for reply in replies)
                if was_empty:
                    # One readiness token per nonempty queue, not one per
                    # message. A busy rollout cannot fill the signal pipe.
                    self._reply_signal.send_bytes(b"r")
            if error is not None:
                return

    def has_ready_reply(self):
        if self._receiver is None:
            return bool(self._received) or self.reply_ready.poll(0)
        with self._reply_lock:
            return bool(self._received)

    def receive(self):
        # The rollout thread is the sole consumer, so a buffered frame
        # remains available until it takes it. Preserve the timed wait for
        # synchronous clients and for receivers that have no buffered data.
        if not self.has_ready_reply() and not self.reply_ready.poll(120):
            raise TimeoutError("Local GPU inference owner did not respond.")
        if self._receiver is None:
            if not self._received:
                frame=pickle.loads(self.connection.recv_bytes(wan.MAX_DECOMPRESSED_PAYLOAD_BYTES))
                self._received.extend(self._decode_reply_frame(frame))
            ok,result=self._received.popleft()
        else:
            with self._reply_lock:
                reply, error = self._received.popleft()
                if not self._received:
                    self.reply_ready.recv_bytes()
            if error is not None:
                raise error
            ok, result = reply
        if not ok:
            raise RuntimeError("Local GPU inference: " + result)
        if (isinstance(result, tuple) and len(result) == 4
                and type(result[0]) is int and type(result[1]) is int):
            pending = self._shared_waves.get(result[0])
            # The primary may receive a socket-only retry of a cohort
            # refused by the overflow owner while its original shared
            # cohorts for the same wave are still outstanding. Only replies
            # belonging to the shared submission release its slot.
            # LocalInferencePool independently validates every cohort's
            # exact wave, index and owner before accepting its actions.
            if pending is not None and result[1] in pending[1]:
                pending[1].remove(result[1])
                if not pending[1]:
                    del self._shared_waves[result[0]]
        return result

    def request(self, *message):
        self.submit(*message)
        return self.receive()

    def close(self):
        try:
            if self._receiver is not None:
                self._receive_stop.set()
                self._receiver.join(timeout=0.25)
            self.connection.close()
        finally:
            if self._receiver is not None:
                with self._reply_lock:
                    self.reply_ready.close()
                    self._reply_signal.close()
                    self._received.clear()
            else:
                self._received.clear()
            if self._shared_mapping is not None:
                self._shared_mapping.close()
                self._shared_mapping = None
            if self._shared_path is not None:
                self._shared_path.unlink(missing_ok=True)
                self._shared_path = None



def _shared_frozen_policy(template, client, key):
    from mlagents.trainers.action_info import ActionInfo
    from mlagents.trainers.behavior_id_utils import get_global_agent_id
    from mlagents.trainers.policy import Policy

    class SharedFrozenPolicy(Policy):
        bees_batch_inference_safe = True

        def __init__(self):
            super().__init__(int(getattr(template, "seed", 0)),
                             template.behavior_spec, template.network_settings)
            self._step = 0
            self._bees_shared_inference = (client,key)

        def get_action(self, decision_requests, worker_id=0):
            if not len(decision_requests):
                return ActionInfo.empty()
            ids = [get_global_agent_id(worker_id, int(agent))
                   for agent in decision_requests.agent_id]
            output = client.request("infer", key, decision_requests, ids)
            action = output["action"]
            self.check_nan_action(action)
            return ActionInfo(action=action, env_action=output["env_action"],
                              outputs={"action": action}, agent_ids=list(decision_requests.agent_id))

        def increment_step(self, n_steps):
            self._step += int(n_steps)
            return self._step

        def get_current_step(self):
            return self._step

        def load_weights(self, values):
            raise RuntimeError("Frozen shared policy cannot load Torch weights.")

        def get_weights(self):
            raise RuntimeError("Frozen shared policy has no Torch weights.")

        def init_load_weights(self):
            return None

    return SharedFrozenPolicy()

def _merge_local_decisions(requests, action_spec, *, scratch=None):
    from mlagents_envs.base_env import DecisionSteps

    steps = [request[0] for request in requests]
    if len(steps) == 1:
        return steps[0]
    from bees_mlagents_structured_policy import CompactLocalDecisions
    if any(isinstance(row,CompactLocalDecisions) for row in steps):
        compact=CompactLocalDecisions.merge(steps,action_spec,scratch=scratch)
        if compact is not None:
            return compact
        steps=[row.dense() if isinstance(row,CompactLocalDecisions) else row for row in steps]
    masks = None
    if action_spec.discrete_size and any(item.action_mask is not None for item in steps):
        masks = [
            np.concatenate([
                item.action_mask[index] if item.action_mask is not None
                else np.zeros((len(item), size), dtype=bool)
                for item in steps
            ])
            for index, size in enumerate(action_spec.discrete_branches)
        ]
    return DecisionSteps(
        obs=[np.concatenate([item.obs[index] for item in steps])
             for index in range(len(steps[0].obs))],
        reward=np.concatenate([item.reward for item in steps]),
        agent_id=np.concatenate([item.agent_id for item in steps]),
        action_mask=masks,
        group_id=np.concatenate([item.group_id for item in steps]),
        group_reward=np.concatenate([item.group_reward for item in steps]),
    )


def _slice_local_inference(value, start, end):
    from mlagents.torch_utils import torch
    from mlagents_envs.base_env import _ActionTupleBase

    if isinstance(value, _ActionTupleBase):
        return type(value)(
            continuous=None if value.continuous is None else _slice_local_inference(value.continuous, start, end),
            discrete=None if value.discrete is None else _slice_local_inference(value.discrete, start, end),
        )
    if torch.is_tensor(value):
        return value[start:end].detach().cpu()
    if isinstance(value, (np.ndarray, list)):
        return value[start:end]
    return value


def _wait_inference_event(event):
    # On ROCm, even a blocking HIP event can busy-spin in synchronize().
    # The asynchronous DMA completion is still mandatory; poll without
    # monopolizing a logical CPU. Completed events take the fast path.
    if os.name == "nt":
        # Python 3.10 short sleeps can round up to a Windows scheduler tick.
        # This event is blocking=True and records after the output DMA.
        event.synchronize()
        return
    delay = 0.000025
    while not event.query():
        time.sleep(delay)
        delay = min(0.0001,delay*2)


def _remote_inference_limits(total, free, compute_units, *, concurrent, cuda=False):
    """Budget captures against actual free VRAM and physical GPU size.

    Remote devices may also own the desktop. Do not extrapolate the
    four-lane, 32-GiB learner-host allocation to a small graphics card.
    """
    gib = 1024**3
    lanes = (min(4, max(1, free // (4*gib)), max(1, compute_units // 24))
             if concurrent else 1)
    # An otherwise idle 6-GiB CUDA worker can afford a second
    # independent lane. Existing capture/allocator limits still apply;
    # small or graphics-constrained devices retain one lane.
    if concurrent and cuda and free >= 4*gib and compute_units >= 16:
        lanes = max(2, lanes)
    min_free = max(512*1024**2, total//8)
    # Keep at least half of currently free VRAM for policy/workspace,
    # allocator slack and graphics; a graph cache never owns the whole GPU.
    budget = max(0, min(24*gib, total*3//4, free//2, free-min_free))
    if not concurrent:
        budget = min(budget, 4*gib, total//8)
    # Actual graph allocator reservations and free VRAM gate every capture.
    # Small remote networks need many shapes but their graph pools are much
    # smaller than the former 64 MiB-per-entry planning assumption.
    # Exeter measured roughly 4 MiB reserved per captured graph. Allow
    # additional recurring layouts before falling back to eager launches;
    # the actual allocator/free-memory gates still apply before capture.
    entries = min(384 if concurrent else 64, max(8, budget//(8*1024**2)))
    return lanes, budget, min_free, entries


class _InferenceGraphCache:
    """Bounded replay cache for immutable feed-forward actors on the inference GPU."""
    def __init__(self, torch, *, overflow=False, concurrent=False, remote=False):
        self.torch = torch
        self.overflow = overflow
        free,total = torch.cuda.mem_get_info()
        lanes = min(4,max(1,total//(4*1024**3))) if concurrent and not overflow else 1
        self.remote = remote and not overflow
        self.dedicated = concurrent and not overflow
        self.max_entries = 24 if overflow else 384 if self.dedicated else 64
        # Graph-private pools remain reserved even when almost no live
        # tensors are reported by memory_allocated(). Keep workspace and
        # other job GPU allocations outside the graph budget. A capture
        # is indivisible, so the last admission can exceed it by one graph.
        self.max_reserved = (min(total//2,free//2) if self.dedicated else
                             min(4096*1024**2,total//8))
        self.min_free = max(512*1024**2,total//8) if self.dedicated else (
            (1024 if overflow else 512)*1024**2)
        if self.remote:
            props = torch.cuda.get_device_properties(torch.cuda.current_device())
            lanes, self.max_reserved, self.min_free, self.max_entries = _remote_inference_limits(
                total, free, props.multi_processor_count, concurrent=self.dedicated,
                cuda=bool(torch.version.cuda and not torch.version.hip))
        if overflow:
            # Private graph pools consume reserved VRAM even when their
            # live tensor allocation is tiny. Use at most half of the
            # already capped overflow allocator, up to 1.25 GiB, leaving
            # the rest for model/input/workspace allocations.
            allocator_fraction = float(os.environ["BEES_INFERENCE_GPU_MEMORY_FRACTION"])
            self.max_reserved = min(1280*1024**2,int(total*allocator_fraction/2))
        # A graph owns its static addresses, not its capture stream.
        # PyTorch replay launches on the current stream. The dispatcher
        # orders each graph's input copies, replay and D2H on one stream
        # while outstanding. Direct actors and borrowers retain one lane.
        self.streams = tuple(torch.cuda.Stream() for _ in range(lanes))
        self.lane = 0
        self.stream = self.streams[0]
        self.next_lane = 0
        self.entries = collections.OrderedDict()
        self.candidates = collections.OrderedDict()
        # Independent pinned output destinations cover outstanding cohorts.
        # The shared owner holds its reusable input storage until D2H
        # completes; direct actor callers retain allocator-owned inputs.
        self.output_slots = queue.SimpleQueue()
        for _ in range(max(4, 4*len(self.streams))):
            self.output_slots.put({})
        self.enabled = not self.remote or self.max_reserved > 0
        self.captures = self.replays = self.eager = self.failures = 0
        self.snapshot_reuses = 0
        self.evictions = self.memory_skips = self.admission_skips = 0
        self.policy_discards = self.pressure_trims = 0
        # Ordinary misses never destroy a capture. A sustained admission
        # shortage in a later curriculum stage may renew cold entries once.
        self.admission_closed = False
        self.layout_choices = {}
        self.curriculum_stage = None
        self.curriculum_window = None
        self.curriculum_renewals = self.curriculum_discards = 0
        self.curriculum_renewal_seconds = 0.0
        # Remote unfused CUDA inference is launch-bound. Admit recurring
        # layouts earlier while retaining the existing hard VRAM gates.
        self.capture_visits = 32 if self.dedicated and not self.remote else 8
        self.h2d_cpu_seconds = self.replay_cpu_seconds = 0.0
        self.d2h_cpu_seconds = self.event_record_cpu_seconds = 0.0
        self.submission_samples = 0
        self.capture_seconds = 0.0
        self.capture_max_seconds = 0.0
        self.capture_permitted = True
        self.capture_busy_skips = 0
        self.replay_gpu_seconds = 0.0
        self.replay_samples = 0
        self.replay_events = []

    @staticmethod
    def storage_signature(policy):
        actor = policy.actor
        tensors = (*actor.named_parameters(),*actor.named_buffers())
        return (id(actor),id(actor.network_body),id(actor.action_model),
                tuple((name,t.data_ptr(),tuple(t.shape),tuple(t.stride()),t.dtype,t.device)
                      for name,t in tensors))

    def discard(self, policy):
        identity=id(policy)
        before=len(self.entries)
        for mapping in (self.entries, self.candidates):
            for key in tuple(mapping):
                if key[0] == identity:
                    self.policy_discards += int(mapping is self.entries)
                    del mapping[key]
        for key in tuple(self.layout_choices):
            if key[0]==identity:
                del self.layout_choices[key]
        if len(self.entries)<before:
            self.admission_closed=False

    def remember_layout(self, identity, layout):
        # Preparation lanes read immutable resolver snapshots. Only the
        # execution owner publishes a new one after a drained capture.
        if not self.dedicated:
            return
        from bees_mlagents_structured_policy import _INFERENCE_ENTITY_FAMILIES
        names=tuple(f[0] for f in _INFERENCE_ENTITY_FAMILIES)
        if tuple(name for name,_ in layout[1])!=names:
            return
        scope=dict(layout[0])
        batch=dict(scope[names[0]])["batch_size"]
        capacities=tuple(n for _,n in layout[1])
        singleton=tuple(dict(scope[name])["single_occupied"] for name in names)
        widths=tuple(f[3] for f in _INFERENCE_ENTITY_FAMILIES)
        key=(identity,batch)
        previous=self.layout_choices.get(key)
        layouts=(() if previous is None else previous[0])+((capacities,singleton),)
        exact=frozenset(layouts)
        choices=sorted((sum(n*w for n,w in zip(caps,widths)),caps,flags)
                       for caps,flags in layouts)

        @lru_cache(maxsize=256)
        def choose(required, single, admission_closed):
            # An exact graph avoids extra encoder and attention work.
            if (required,single) in exact:
                return required,single
            cost=sum(n*w for n,w in zip(required,widths))
            for candidate_cost,caps,flags in choices:
                # Once VRAM closes capture admission, a moderately larger
                # already captured graph is preferable to constructing an
                # entire eager forward from Python. Keep normal capture-time
                # shape selection tight; preserve the per-family and
                # singleton compatibility checks in both modes.
                if (2*candidate_cost>3*cost if admission_closed
                        else 4*candidate_cost>5*cost):
                    break
                # Empty families may use a nonempty graph: the native
                # packer supplies only inert sentinel rows and empty CSR
                # segments. A general graph may also accept a singleton,
                # but a singleton shortcut cannot accept a general row.
                if (all(a<=b and (not a or b<=3*a)
                        for a,b in zip(required,caps))
                        and all(not captured or actual
                                for captured,actual in zip(flags,single))):
                    return caps,flags
            return None

        self.layout_choices[key]=(layouts,choose)

    def compatible_layout(self, policy, batch, capacities, singleton):
        entry=self.layout_choices.get((id(policy),batch))
        return None if entry is None else entry[1](capacities,singleton,self.admission_closed)

    def curriculum_renewal_due(self, stage, now):
        """Observe actual rejected captures, not all eager evaluations."""
        if not self.dedicated or not self.enabled or stage<1:
            return False
        completed=self.replays+self.eager
        if self.curriculum_stage is None:
            # A fresh process warms the current stage normally.
            self.curriculum_stage=stage
        elif stage>self.curriculum_stage:
            self.curriculum_stage=stage
            self.curriculum_window=(now,completed,self.admission_skips)
        if stage!=self.curriculum_stage or self.curriculum_window is None:
            return False
        started,batches,skips=self.curriculum_window
        count=completed-batches
        # Let new-stage arenas and policy references settle. Examine
        # successive bounded windows until one renewal is justified.
        if now-started<60 or count<8192:
            return False
        self.curriculum_window=(now,completed,self.admission_skips)
        return (self.admission_closed and bool(self.entries)
                and 100*(self.admission_skips-skips)>=8*count)

    def renew_curriculum(self):
        """Once per later stage, replace only the least recently used half."""
        if self.curriculum_window is None or not self.admission_closed:
            return
        started=time.perf_counter()
        # The caller has retired all device events and host preparation.
        # Only host plans (not graph addresses) may remain queued.
        self.synchronize()
        self.finish_timings()
        removed=max(1,len(self.entries)//2)
        for _ in range(removed):
            self.entries.popitem(last=False)
        self.candidates.clear()
        self.layout_choices.clear()
        for identity,layout in self.entries:
            self.remember_layout(identity,layout)
        # Release retired private graph pools only here. Never flush the
        # allocator or replace entries in response to ordinary misses.
        self.torch.cuda.empty_cache()
        self.admission_closed=False
        self.curriculum_window=None
        self.curriculum_renewals+=1
        self.curriculum_discards+=removed
        elapsed=time.perf_counter()-started
        self.curriculum_renewal_seconds+=elapsed
        print(f"[Bees local inference] curriculum graph renewal "
              f"stage={self.curriculum_stage} discarded={removed} "
              f"retained={len(self.entries)} seconds={elapsed:.3f}",flush=True)

    def select_stream(self, available):
        order = [(self.next_lane+i)%len(self.streams) for i in range(len(self.streams))]
        self.lane = next(i for i in order if i in available)
        self.next_lane = (self.lane+1)%len(self.streams)
        self.stream = self.streams[self.lane]
        return self.stream

    def prepared_key(self, policy, prepared):
        if not self.enabled or prepared is None or not prepared[0]:
            return None
        plan=prepared[2]
        if plan is None:
            return None
        layout=plan.layout if hasattr(plan,"layout") else plan[-1]
        return None if layout is None else (id(policy),layout)

    def pressure(self):
        """Account for private graph pools, not just live tensor bytes."""
        cuda = self.torch.cuda
        free,_ = cuda.mem_get_info()
        reserved = cuda.memory_reserved()
        return len(self.entries)>=self.max_entries, reserved>=self.max_reserved, free<self.min_free

    def capture_due(self, policy, prepared):
        """Drain only for a frequently used layout that can be admitted."""
        key=self.prepared_key(policy,prepared)
        if (key is None or key in self.entries or self.admission_closed
                or self.candidates.get(key,0)+1<self.capture_visits):
            return False
        pressure=self.pressure()
        if self.dedicated and any(pressure):
            self.admission_closed=True
        return not any(pressure)

    def synchronize(self):
        for stream in self.streams:
            stream.synchronize()

    def stage(self, policy, layout, indices, features, device):
        torch = self.torch
        key = (id(policy),layout)
        entry = self.entries.get(key)
        sample=entry is not None and self.replays%128==0
        started=time.thread_time() if sample else 0.0
        targets = (entry[1] if entry is not None else
                   (torch.empty(indices.shape,dtype=torch.int64,device=device),
                    torch.empty(features.shape,dtype=torch.float32,device=device)))
        for name,host,target in zip(("indices","features"),(indices,features),targets):
            if host.shape!=target.shape or host.dtype!=target.dtype or host.device.type!="cpu":
                raise RuntimeError(f"Invalid inference graph {name}: "
                                   f"host={host.shape}/{host.dtype}/{host.device}, "
                                   f"target={target.shape}/{target.dtype}/{target.device}.")
            # All entity families can be empty. A zero-element index tensor
            # has no allocation to pin and no bytes to transfer; its empty
            # device views are nevertheless valid inputs to the sparse graph.
            if host.numel()==0:
                continue
            if not host.is_pinned():
                raise RuntimeError(f"Nonempty inference graph {name} is not pinned: "
                                   f"shape={host.shape}, dtype={host.dtype}.")
            target.copy_(host,non_blocking=True)
        if sample:
            self.h2d_cpu_seconds+=time.thread_time()-started
        return targets[0],targets[1],key

    def _replay_entry(self, key, entry):
        graph,static,output,host = entry
        if self.dedicated:
            # Recency is used only for the single stage-boundary renewal,
            # not as an ordinary replacement/admission policy.
            self.entries.move_to_end(key)
        # Input copies and replay are ordered on the same stream.
        if self.replays%128==0:
            begin,end = (self.torch.cuda.Event(enable_timing=True),
                         self.torch.cuda.Event(enable_timing=True))
            begin.record(self.stream)
            started=time.thread_time()
            graph.replay()
            self.replay_cpu_seconds+=time.thread_time()-started
            self.submission_samples+=1
            end.record(self.stream)
            self.replay_events.append((begin,end))
        else:
            graph.replay()
        self.replays += 1
        return output,host

    def replay_prepared(self, policy, host_plan):
        # A graph hit requires only two input copies and a replay. Do not
        # reconstruct device tensor views, entity dictionaries, contextvars
        # and Python forward closures whose values are already captured.
        if not self.enabled or host_plan is None:
            return None
        if hasattr(host_plan,"layout"):
            device,indices,features,layout=(host_plan.device,host_plan.indices,
                                           host_plan.flat,host_plan.layout)
            graph_buckets=True
        else:
            (device, _, _, _, _, graph_buckets, _, indices, features, layout) = host_plan
        if not graph_buckets or layout is None:
            return None
        key = (id(policy), layout)
        entry = self.entries.get(key)
        if entry is None:
            return None
        self.stage(policy, layout, indices, features, device)
        return self._replay_entry(key, entry)

    def execute(self, policy, packed, masks, forward, *, independent_output=False):
        from bees_mlagents_structured_policy import _training_packed_entity_plan
        torch = self.torch
        plan = _training_packed_entity_plan(packed)
        key = None if plan is None else plan.get("graph_key")
        if not self.enabled or key is None:
            self.eager += 1
            return forward(packed,masks),None
        inputs = plan["graph_inputs"]
        entry = self.entries.get(key)
        if entry is not None:
            return self._replay_entry(key, entry)
        # A full stable cache never replaces a graph for an ordinary miss.
        # The existing eager path preserves every observation and action.
        if self.admission_closed:
            self.admission_skips += 1
            self.eager += 1
            return forward(packed,masks),None
        visits = self.candidates.pop(key,0) + 1
        self.candidates[key] = visits
        while len(self.candidates)>max(128,self.max_entries*2):
            self.candidates.popitem(last=False)
        # Capture or reclaim only at an execution boundary with no other
        # in-flight graphs. First-use and rare shapes remain eager.
        if visits<self.capture_visits or not self.capture_permitted:
            self.capture_busy_skips += int(visits>=self.capture_visits)
            self.eager += 1
            return forward(packed,masks),None
        pressure=self.pressure()
        if any(pressure):
            if self.dedicated:
                self.admission_closed=True
            if pressure[0] or pressure[1]:
                self.admission_skips += 1
            if pressure[2]:
                self.memory_skips += 1
            self.eager += 1
            return forward(packed,masks),None
        graph = torch.cuda.CUDAGraph()
        capture_started = time.perf_counter()
        try:
            with torch.cuda.graph(graph,stream=self.stream,capture_error_mode="thread_local"):
                output = forward(packed,masks)
        except torch.cuda.OutOfMemoryError:
            if not self.remote or torch.cuda.is_current_stream_capturing():
                raise
            # Admission occurs only after all outstanding owner work has
            # retired. Discard optional graph pools, not policy weights.
            del graph
            self.failures += 1
            self.enabled = False
            self.synchronize()
            self.entries.clear()
            self.candidates.clear()
            self.layout_choices.clear()
            torch.cuda.empty_cache()
            print("[Bees remote inference] Graph capture exhausted VRAM; using eager inference.", flush=True)
            self.eager += 1
            return forward(packed,masks),None
        except RuntimeError as exc:
            message = str(exc).lower()
            if not any(word in message for word in ("captur","graph","not permitted")):
                raise
            if torch.cuda.is_current_stream_capturing():
                raise
            self.failures += 1
            self.enabled = False
            self.synchronize()
            self.entries.clear()
            self.candidates.clear()
            self.layout_choices.clear()
            print("[Bees local inference] Graph capture unavailable: "+str(exc)[:500],flush=True)
            self.eager += 1
            return forward(packed,masks),None
        graph.replay()
        self.captures += 1
        capture_elapsed=time.perf_counter()-capture_started
        self.capture_seconds += capture_elapsed
        self.capture_max_seconds=max(self.capture_max_seconds,capture_elapsed)
        # Shared-owner completions already lease independent pinned output
        # slots. Do not allocate an unused pinned output for each capture.
        host = (None if independent_output else
                torch.empty(output.shape,dtype=output.dtype,device="cpu",pin_memory=True))
        self.entries[key] = (graph,inputs,output,host)
        self.remember_layout(key[0],key[1])
        self.candidates.pop(key,None)
        return output,host

    def finish_timings(self):
        pending = []
        for begin,end in self.replay_events:
            if end.query():
                self.replay_gpu_seconds += begin.elapsed_time(end)/1000
                self.replay_samples += 1
            else:
                pending.append((begin,end))
        self.replay_events = pending


def _structured_graph_eligible(policy):
    from mlagents.trainers.policy.torch_policy import TorchPolicy
    from mlagents.trainers.torch_entities.networks import SimpleActor
    from bees_mlagents_structured_policy import BeesStructuredActionModel, BeesStructuredNetworkBody
    actor = getattr(policy,"actor",None)
    return (type(policy) is TorchPolicy and type(actor) is SimpleActor
            and not policy.use_recurrent
            and type(actor.network_body) is BeesStructuredNetworkBody
            and type(actor.action_model) is BeesStructuredActionModel
            and actor.action_model._bees)


class _CompactInferenceCohort:
    """Original compact requests; merge only if the native graph path fails."""
    def __init__(self,group,action_spec,scratch):
        self.group=group
        self.action_spec=action_spec
        self.scratch=scratch
        self.parts=tuple(steps for steps,_,_ in group)
        self.count=sum(map(len,self.parts))

    def __len__(self):
        return self.count

    def materialize(self):
        return _merge_local_decisions(self.group,self.action_spec,scratch=self.scratch)


class _MappedInferenceCohort:
    """Metadata only after preparation; never retain borrowed observation views."""
    def __init__(self,group):
        self.parts=tuple(steps for steps,_,_ in group)
        self.count=sum(map(len,self.parts))

    def __len__(self):
        return self.count


def prepare_cpu_inference_cohort(policy, entries, host_buffers):
    """Borrow retained observations; pack directly into unpadded CPU inputs."""
    from bees_native_observation_pack import available
    from bees_arena_shared_actions import IndexedObservationRow
    from bees_lightweight_unity_communicator import (
        _RetainedObservationBatch, _InferenceOnlyObservationBatch)
    from bees_wan_transport import CollectorBitmapObservation, CollectorBlockObservation
    if not _structured_graph_eligible(policy) or not available():
        return None
    parts = []
    for _, steps in entries:
        if len(steps.obs) != 1:
            return None
        matrix = steps.obs[0]
        if isinstance(matrix, _InferenceOnlyObservationBatch) and matrix.dense is None:
            refs = matrix.matrix.mapped_references()
            if refs is None:
                return None
            parts.extend(matrix.memory.observation_parts(matrix.boundary.arena, refs))
            continue
        if isinstance(matrix, _RetainedObservationBatch) and not isinstance(matrix, _InferenceOnlyObservationBatch):
            rows = matrix.rows
        elif isinstance(matrix, _InferenceOnlyObservationBatch):
            parts.append(matrix.dense)
            continue
        elif isinstance(matrix, np.ndarray):
            # Retained block backing avoids reading inactive dense slots.
            rows = getattr(steps, "_bees_received_blocks", {}).get(0)
            if rows is None:
                parts.append(matrix)
                continue
        else:
            return None
        for row in rows:
            if isinstance(row, CollectorBitmapObservation):
                parts.append(np.frombuffer(row.record, dtype=np.uint8))
            elif isinstance(row, CollectorBlockObservation):
                positions, values = row.block_arrays()
                parts.append(IndexedObservationRow(positions, values))
            else:
                return None
    if sum(len(part) if part.ndim == 2 else 1 for part in parts) != sum(len(steps) for _, steps in entries):
        return None
    cohort = _MappedInferenceCohort(tuple((steps, None, None) for _, steps in entries))
    prepared = _prepare_structured_inference(policy, cohort, allow_cpu=True,
                                             host_buffers=host_buffers, mapped_parts=tuple(parts))
    # The host plan owns only compact features. Borrowed Unity rows never
    # survive into action publication. Leave the vendor fallback untouched.
    return (cohort, prepared) if prepared is not None and prepared[2] is not None else None


def _prepare_structured_inference(policy, decisions, graph_cache=None, *, allow_cpu=False,
                                  host_buffers=None,mapped_parts=None):
    """Build the immutable host inputs before the inference-priority lock."""
    from bees_mlagents_structured_policy import prepare_packed_inference, CompactLocalDecisions
    if not _structured_graph_eligible(policy):
        return None
    mapped=isinstance(decisions,_MappedInferenceCohort)
    cohort=isinstance(decisions,_CompactInferenceCohort) or mapped
    if mapped and mapped_parts is None:
        raise ValueError("Mapped preparation requires borrowed observation spans.")
    compact_rows = isinstance(decisions,CompactLocalDecisions)
    # A bounded power-of-two batch dimension improves graph reuse across
    # fluctuating readiness. Padding adds independent, discarded rows only.
    count = len(decisions)
    width = sum(policy.behavior_spec.action_spec.discrete_branches)
    use_graph = graph_cache is not None and graph_cache.enabled
    observations = None if compact_rows or cohort else decisions.obs
    bucket=count
    if use_graph and (compact_rows or cohort or len(observations)==1) and count<=512:
        bucket = 1 << (count-1).bit_length()
    # Write branch masks into the final float32 matrix without an
    # intermediate concatenation, integer conversion, or np.pad.
    if host_buffers is None:
        allowed=np.empty((bucket,width),dtype=np.float32)
    else:
        storage=host_buffers.get("allowed")
        if storage is None or len(storage)<bucket or storage.shape[1]!=width:
            storage=np.empty((bucket,width),dtype=np.float32)
            host_buffers["allowed"]=storage
        allowed=storage[:bucket]
    allowed.fill(1)
    row=0
    for part in decisions.parts if cohort else (decisions,):
        stop=row+len(part)
        if part.action_mask is not None:
            offset=0
            for mask in part.action_mask:
                end=offset+mask.shape[1]
                np.subtract(1,mask,out=allowed[row:stop,offset:end],casting="unsafe")
                offset=end
            if offset!=width:
                raise ValueError("Invalid inference action mask width.")
        row=stop
    prepared = prepare_packed_inference(
        policy, observations, compact=True, graph_buckets=use_graph,
        action_mask=allowed,
        compact_observations=decisions.observations if compact_rows else None,
        padded_batch_size=bucket,
        allow_cpu=allow_cpu,host_buffers=host_buffers,
        compact_parts=tuple(part.observations for part in decisions.parts) if cohort and not mapped else None,
        mapped_parts=mapped_parts,
        layout_selector=(lambda batch,capacities,singleton:
                         graph_cache.compatible_layout(policy,batch,capacities,singleton))
                        if use_graph and graph_cache.dedicated else None)
    return (use_graph, allowed, prepared)


def _evaluate_structured_inference(policy, decisions, ids, graph_cache=None, *, defer=False,
                                   allow_cpu=False, prepared=None, independent_output=False,
                                   raw_rows=False, borrow_output=False, direct_transfer=None):
    """Keep the vendor action/statistics contract with one output transfer.

    This path is limited to the exact feed-forward Bees Torch actor. Other
    actors, including frozen ONNX opponents, retain their original evaluation.
    """
    from mlagents.torch_utils import torch
    from bees_mlagents_structured_policy import packed_gpu_inference, CompactLocalDecisions

    actor = getattr(policy,"actor",None)
    if isinstance(decisions,_CompactInferenceCohort) and (
            prepared is None or prepared[2] is None or graph_cache is None or not graph_cache.enabled):
        decisions=decisions.materialize()
        prepared=None
    compact_rows=isinstance(decisions,CompactLocalDecisions)
    if not _structured_graph_eligible(policy):
        if compact_rows:
            decisions=decisions.dense()
        with packed_gpu_inference(policy,decisions.obs):
            return policy.evaluate(decisions,ids)

    count = len(decisions)
    use_graph = graph_cache is not None and graph_cache.enabled
    # A capture failure in the first cohort can disable graphs before
    # a second already-prepared cohort enters the same execution wave.
    mapped=isinstance(decisions,_MappedInferenceCohort)
    if mapped:
        # A graph capture on a preceding cohort may disable graph replay
        # after this plan was prepared. The same padded inputs are valid
        # for eager execution; do not borrow Unity's rows a second time.
        if prepared is None or prepared[2] is None:
            raise RuntimeError("Missing prepared mapped inference input.")
    elif prepared is None or prepared[0] != use_graph:
        prepared = _prepare_structured_inference(
            policy, decisions, graph_cache, allow_cpu=allow_cpu)
    _, allowed, host_plan = prepared
    if use_graph:
        sample_submission=graph_cache.replays%128==0
        replay = graph_cache.replay_prepared(policy, host_plan)
        if replay is not None:
            output, host = replay
            return _finish_structured_inference(
                policy, count, output, host, defer=defer,
                independent_output=independent_output, graph_cache=graph_cache,
                raw_rows=raw_rows, borrow_output=borrow_output,
                direct_transfer=direct_transfer,sample_submission=sample_submission)
    with packed_gpu_inference(policy,None,compact=True,
                              graph_staging=graph_cache.stage if use_graph else None,
                              prepared=host_plan) as packed:
        if packed is None:
            if mapped:
                raise RuntimeError("Prepared mapped inference input could not be bound.")
            if isinstance(decisions,_CompactInferenceCohort):
                decisions=decisions.materialize()
                compact_rows=isinstance(decisions,CompactLocalDecisions)
            return policy.evaluate(decisions.dense() if compact_rows else decisions,ids)
        from bees_mlagents_structured_policy import _training_packed_entity_plan
        masks = _training_packed_entity_plan(packed)["full"]["features"]["action_mask"]
        def forward(obs, allow):
            encoded,_=actor.network_body([obs],memories=None,sequence_length=1)
            fused_output = actor.action_model.inference_packed_output(encoded,allow)
            if fused_output is not None:
                return fused_output
            action,log_probs,entropy=actor.action_model(encoded,allow)
            continuous=action.continuous_tensor
            discrete=action.discrete_tensor[:,0,:]
            clipped=(continuous.clamp(-3,3)/3 if actor.action_model.clip_action else continuous)
            fields=(continuous,clipped,discrete.float(),log_probs.continuous_tensor,
                    log_probs.discrete_tensor,entropy.reshape(obs.shape[0],1))
            return torch.cat(fields,dim=1)

        if graph_cache is None:
            output,host = forward(packed,masks),None
        else:
            output,host = graph_cache.execute(policy,packed,masks,forward,
                                              independent_output=independent_output)
        return _finish_structured_inference(policy, count, output, host,
                                            defer=defer, independent_output=independent_output,
                                            graph_cache=graph_cache,raw_rows=raw_rows,
                                            borrow_output=borrow_output,
                                            direct_transfer=direct_transfer)


def _decode_structured_action_rows(array,c,d):
    from mlagents.trainers.torch_entities.action_log_probs import LogProbsTuple
    from mlagents_envs.base_env import ActionTuple

    action=ActionTuple(continuous=array[:,:c],discrete=array[:,2*c:2*c+d])
    return {"action":action,
            "env_action":ActionTuple(continuous=array[:,c:2*c],discrete=action.discrete),
            "log_probs":LogProbsTuple(continuous=array[:,2*c+d:3*c+d],
                                     discrete=array[:,3*c+d:3*c+2*d]),
            "entropy":array[:,3*c+2*d]}


def _finish_structured_inference(policy, count, output, host, *, defer, independent_output,
                                 graph_cache=None,raw_rows=False,borrow_output=False,
                                 direct_transfer=None,sample_submission=False):
    from mlagents.torch_utils import torch

    if borrow_output and not (defer and raw_rows and independent_output):
        raise ValueError("Borrowed inference rows require deferred raw output.")
    spec = policy.behavior_spec.action_spec
    c,d = int(spec.continuous_size),int(spec.discrete_size)
    def decode(host_array):
        array=host_array[:count]
        # The local scheduler can split contiguous rows before constructing
        # vendor objects. No custom object crosses the existing IPC ABI.
        return ("action-rows",c,d,array) if raw_rows else _decode_structured_action_rows(array,c,d)
    if direct_transfer is not None:
        if not (defer and independent_output and raw_rows and c == 11 and d == 11):
            raise ValueError("Direct shared DMA requires the packed Bees action ABI.")
        stream = torch.cuda.current_stream(output.device)
        from bees_arena_shared_actions import HipActionCopyError
        started=time.thread_time() if sample_submission else 0.0
        try:
            direct_transfer.copy(output, stream)
        except HipActionCopyError as exc:
            if sample_submission:
                graph_cache.d2h_cpu_seconds+=time.thread_time()-started
            # If this driver rejects the registered destination, preserve
            # the exact sampled decisions. Finish any issued copies, then
            # use the ordinary pinned staging path without resampling.
            stream.synchronize()
            direct_transfer.disable()
            print(f"[Bees local inference] {exc}; failed DMA path disabled; using pinned staging.", flush=True)
        else:
            if sample_submission:
                graph_cache.d2h_cpu_seconds+=time.thread_time()-started
            # Direct DMA needs a completion event, not a new HIP event on
            # every replay. Borrow the same bounded completion-slot pool
            # as staged output; return the slot only after delivery.
            slot = None
            if graph_cache is not None:
                try:
                    slot = graph_cache.output_slots.get_nowait()
                except queue.Empty:
                    pass
            try:
                event = slot.get("event") if slot is not None else None
                if event is None:
                    event = torch.cuda.Event(blocking=True)
                    if slot is not None:
                        slot["event"] = event
                started=time.thread_time() if sample_submission else 0.0
                event.record(stream)
                if sample_submission:
                    graph_cache.event_record_cpu_seconds+=time.thread_time()-started
            except Exception:
                # Never recycle an event whose recording may have partially
                # succeeded until all work on its stream has completed.
                if slot is not None:
                    stream.synchronize()
                    graph_cache.output_slots.put(slot)
                raise

            completed=False
            def direct_ready():
                nonlocal completed
                if not completed:
                    completed=event.query()
                return completed

            def complete_direct():
                if not completed:
                    _wait_inference_event(event)
                # Retain eager source storage until the event completes.
                if output.shape[0] < count:
                    raise RuntimeError("Incomplete direct inference output.")
                return ("direct-shared-action-rows", c, d)

            def release_direct():
                nonlocal slot
                direct_transfer.release()
                if slot is not None:
                    graph_cache.output_slots.put(slot)
                    slot = None

            complete_direct.ready = direct_ready
            complete_direct.release = release_direct
            return complete_direct
    if defer or host is not None:
        slot = None
        if independent_output and graph_cache is not None:
            try:
                slot = graph_cache.output_slots.get_nowait()
            except queue.Empty:
                pass
        if slot is not None:
            storage = slot.get("host")
            if storage is None or storage.numel() < output.numel() or storage.dtype != output.dtype:
                capacity = 1 << max(0, (output.numel()-1).bit_length())
                storage = torch.empty(capacity,dtype=output.dtype,device="cpu",pin_memory=True)
                slot["host"] = storage
            host = storage[:output.numel()].view(output.shape)
            event = slot.get("event")
            if event is None:
                event = slot["event"] = torch.cuda.Event(blocking=True)
        else:
            if host is None or independent_output:
                host = torch.empty(output.shape,dtype=output.dtype,device="cpu",pin_memory=True)
            event = torch.cuda.Event(blocking=True)
        # The event follows D2H on the submission stream. Once complete,
        # copy only live action rows to ordinary memory and immediately
        # recycle the pinned destination, independent of reply serialization.
        started=time.thread_time() if sample_submission else 0.0
        host.copy_(output,non_blocking=True)
        if sample_submission:
            graph_cache.d2h_cpu_seconds+=time.thread_time()-started
            started=time.thread_time()
        event.record(torch.cuda.current_stream(output.device))
        if sample_submission:
            graph_cache.event_record_cpu_seconds+=time.thread_time()-started
        def release():
            nonlocal slot
            if slot is not None:
                graph_cache.output_slots.put(slot)
                slot = None

        completed=False
        def output_ready():
            nonlocal completed
            if not completed:
                completed=event.query()
            return completed

        def complete():
            if not completed:
                _wait_inference_event(event)
            array = host.numpy()
            if not borrow_output:
                if slot is not None:
                    array = array[:count].copy()
                    release()
                elif not independent_output:
                    array = array[:count].copy()
            return decode(array)
        if defer:
            complete.ready = output_ready
            if borrow_output:
                # The consumer copies straight from this pinned view into
                # the final arena mapping before returning the pool slot.
                complete.release = release
            return complete
        return complete()
    return decode(output.detach().cpu().numpy())


def _inference_broker_check(remote_group, *, managed):
    """Only the owner launcher, never an IPC message, selects its WAN peer."""
    loopback = ("127.0.0.1", "localhost", "::1")
    if remote_group:
        host = os.environ["BEES_REMOTE_INFERENCE_BROKER_HOST"]
        port = int(os.environ["BEES_REMOTE_INFERENCE_BROKER_PORT"])
        token = wan.load_auth_token(os.environ["BEES_REMOTE_INFERENCE_BROKER_KEY_FILE"])
        if not host or not 1 <= port <= 65535:
            raise RuntimeError("Missing trusted remote inference broker endpoint.")
        if managed and host not in loopback:
            address = ipaddress.ip_address(host)
            if str(address) != host or address not in ipaddress.ip_network("100.64.0.0/10"):
                raise RuntimeError("Managed inference broker must be a pinned tailnet IPv4 address.")

    def allowed(address):
        if (not isinstance(address, (tuple, list)) or len(address) != 3
                or not isinstance(address[0], str) or type(address[1]) is not int
                or not 1 <= address[1] <= 65535 or not isinstance(address[2], str)):
            return False
        if not remote_group:
            return address[0] in loopback
        return (address[0] == host and address[1] == port
                and hmac.compare_digest(address[2].encode("utf-8"), token.encode("utf-8")))

    return allowed


class _InferencePollTimer:
    """Short waits without Windows Python 3.10's scheduler-tick granularity."""
    def __init__(self):
        self.handle = None
        if os.name != "nt":
            return
        import ctypes
        from ctypes import wintypes
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        try:
            create = kernel.CreateWaitableTimerExW
        except AttributeError:
            return
        create.argtypes = (ctypes.c_void_p, wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD)
        create.restype = wintypes.HANDLE
        self.set_timer = kernel.SetWaitableTimer
        self.set_timer.argtypes = (wintypes.HANDLE, ctypes.POINTER(ctypes.c_longlong),
                                   wintypes.LONG, ctypes.c_void_p, ctypes.c_void_p, wintypes.BOOL)
        self.set_timer.restype = wintypes.BOOL
        self.wait_timer = kernel.WaitForSingleObject
        self.wait_timer.argtypes = (wintypes.HANDLE, wintypes.DWORD)
        self.wait_timer.restype = wintypes.DWORD
        self.close_handle = kernel.CloseHandle
        self.close_handle.argtypes = (wintypes.HANDLE,)
        self.close_handle.restype = wintypes.BOOL
        # CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_MODIFY_STATE | SYNCHRONIZE.
        self.handle = create(None, None, 2, 0x00100002)
        self.due = ctypes.c_longlong(-500)
        self.due_pointer = ctypes.byref(self.due)

    def pause(self):
        if self.handle and self.set_timer(self.handle, self.due_pointer, 0, None, None, False):
            if self.wait_timer(self.handle, 0xFFFFFFFF) == 0:
                return
        time.sleep(0.00005)

    def close(self):
        if self.handle:
            self.close_handle(self.handle)
            self.handle = None


def run_local_inference_owner(directory: Path) -> int:
    """One GPU model/cache/launch owner, batching only identical frozen policies.

    Independent collectors keep CPU Unity IPC and trajectory ownership. The
    service is private to the container and never accepts WAN traffic.
    """
    from multiprocessing.connection import Listener
    from mlagents.torch_utils import torch, set_torch_config
    from bees_hub_live_metrics import try_overflow_gpu, PrimaryInferenceLease
    torch.set_num_threads(1)
    if torch.get_num_interop_threads() != 1:
        torch.set_num_interop_threads(1)
    remote_group = os.environ.get("BEES_REMOTE_GROUP_INFERENCE") == "1"
    managed = os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"
    legacy_group = remote_group and not managed
    broker_allowed = _inference_broker_check(remote_group, managed=managed)
    if not torch.cuda.is_available() or (not legacy_group and torch.cuda.device_count() != 1):
        raise RuntimeError("Shared local GPU inference requires exactly one visible leased CUDA/ROCm device.")
    torch.set_default_device("cuda")
    overflow = bool(os.environ.get("BEES_INFERENCE_GPU_LOCK"))
    if overflow:
        # Cap this independent allocator before any model is constructed.
        fraction = float(os.environ["BEES_INFERENCE_GPU_MEMORY_FRACTION"])
        if not 0 < fraction <= 0.15:
            raise RuntimeError("Invalid learner GPU overflow allocation limit.")
        torch.cuda.set_per_process_memory_fraction(fraction, 0)
    pending = queue.Queue(maxsize=64)
    pending_cohorts = collections.deque()
    dispatch_wake = threading.Event()

    def wake_dispatch():
        # Producers publish their work before setting this level-triggered
        # event. The dispatcher clears it before rechecking all producers.
        if not dispatch_wake.is_set():
            dispatch_wake.set()

    def enqueue_pending(item):
        pending.put(item)
        wake_dispatch()
    from bees_arena_shared_actions import ActionMappings
    action_mappings = ActionMappings(directory.parent)

    def enqueue_cohorts(owner, cohorts):
        # A reader publishes a complete frame atomically. Otherwise the
        # dispatcher can take the first role before its siblings from the
        # very same frame have even been enqueued.
        enqueue_pending((owner, ("infer-frame", tuple(cohorts)), None))

    def take_pending(timeout=0.0):
        if not pending_cohorts:
            item = pending.get(timeout=timeout) if timeout>0 else pending.get_nowait()
            owner,message,result = item
            if message[0] != "infer-frame":
                return item
            pending_cohorts.extend((owner,("infer",*cohort),reply)
                                   for cohort,reply in message[1])
        return pending_cohorts.popleft()

    def pending_empty():
        return not pending_cohorts and pending.empty()

    # Snapshot retrieval is CPU/network work. Keep it off the single GPU
    # execution owner so existing policy versions remain available during
    # remote policy downloads, verification and deserialization.
    snapshot_jobs = queue.Queue(maxsize=8)
    snapshot_waiters = {}
    # Latest exact wire snapshots, shared by all remote sibling collectors.
    # Prefetch never creates a live policy reference or touches GPU storage.
    prefetched_snapshots = collections.OrderedDict()
    policies = {}
    metadata = {}
    # Recycle immutable Torch model storage across publications on both
    # owners. Overflow retains only graph-backed spares within its budget.
    spares = {}
    references = {}
    grouped_keys = set()
    configured = False
    window_start = time.monotonic()
    batches = agents = requests = 0
    inference_seconds = 0.0
    total_batches = total_agents = total_requests = total_loads = 0
    total_refusals = 0
    total_snapshot_fetches = 0
    total_snapshot_reuses = 0
    total_model_reuses = 0
    total_snapshot_fetch_seconds = 0.0
    total_inference_seconds = 0.0
    service_intervals = []
    # IPC threads and the GPU execution thread have different ownership.
    # Thread CPU clocks exclude socket blocking and GPU synchronization.
    stage_lock=threading.Lock()
    stage_totals=collections.Counter(direct_action_dma_rows=0, direct_action_dma_bytes=0,
                                    staged_shared_action_rows=0,native_action_publication_rows=0,
                                    native_action_publication_batches=0,work_coalesced_requests=0,
                                    work_coalesced_agents=0,preparation_start_wait_count=0,
                                    preparation_start_wait_wall_seconds=0.,
                                    direct_mapped_plan_batches=0,direct_mapped_plan_agents=0,
                                    direct_sparse_observation_rows=0,direct_mapped_source_bytes=0)
    stage_maxima={}
    stage_local=threading.local()
    stage_shards=[]

    def merge_maxima(destination,source):
        for name,elapsed in source.items():
            destination[name]=max(destination.get(name,0.0),elapsed)

    def add_stage(*, maximum=None, **values):
        shard=getattr(stage_local,"shard",None)
        if shard is None:
            shard=(threading.Lock(),collections.Counter(),{})
            with stage_lock:
                stage_shards.append(shard)
            stage_local.shard=shard
        lock,totals,maxima=shard
        # Hot counters no longer contend on a service-wide lock. The
        # sampler takes consistent snapshots of these independent shards.
        with lock:
            totals.update(values)
            if maximum is not None:
                name,elapsed=maximum
                maxima[name]=max(maxima.get(name,0.0),elapsed)

    def retire_stage_shard():
        shard=getattr(stage_local,"shard",None)
        if shard is None:
            return
        lock,totals,maxima=shard
        with stage_lock,lock:
            stage_totals.update(totals)
            merge_maxima(stage_maxima,maxima)
            stage_shards.remove(shard)
        del stage_local.shard
    metrics_path = os.environ.get("BEES_LOCAL_INFERENCE_METRICS_PATH")
    metrics_job = os.environ.get("BEES_HUB_WAN_JOB_ID")
    last_metric_at = 0.0
    last_memory_signature = None
    shared_primary = bool(os.environ.get("BEES_PRIMARY_INFERENCE_GPU_LOCK"))
    # Both owners can replay. The borrower retains smaller, admission-
    # bounded graph pools and never executes outside its learner-priority lock.
    graph_cache = _InferenceGraphCache(torch,overflow=overflow,concurrent=not overflow,
                                       remote=remote_group)
    if remote_group:
        print("[Bees remote inference] "
              f"streams={len(graph_cache.streams)} graph_entries={graph_cache.max_entries} "
              f"graph_budget_mib={graph_cache.max_reserved//(1024**2)} "
              f"min_free_mib={graph_cache.min_free//(1024**2)}", flush=True)
    address, family, key = local_inference_endpoint(directory)
    listener = Listener(address, family=family, backlog=16, authkey=key)

    def submit(owner, message):
        result = queue.Queue(maxsize=1)
        enqueue_pending((owner, message, result))
        return result.get()

    class IndexedReply:
        def __init__(self,done,index):
            self.done,self.index = done,index

        def put(self,outcome):
            self.done.put((self.index,*outcome))

    class AsyncReply:
        def __init__(self, replies, wave_id, index, batched=False):
            self.replies,self.wave_id,self.index = replies,wave_id,index
            self.batched = batched
            self.queued_at = time.perf_counter()

        def frame(self, outcome):
            return (True,(self.wave_id,self.index,*outcome))

        def put(self, outcome):
            self.replies.put(self.frame(outcome))

    class ReplyQueue:
        def __init__(self):
            self.queue=queue.Queue()

        def put(self, frame):
            self.queue.put((time.perf_counter(),frame))

        def get(self):
            return self.queue.get()

    def serve(connection, owner):
        # The socket reader never waits for a GPU result in asynchronous
        # mode. A single writer serializes all reply frames, so a slow
        # collector cannot stall the execution owner or other collectors.
        replies = ReplyQueue()
        batch_replies = False
        shared_mapping = None
        shared_name = None

        def read_shared(message):
            nonlocal shared_mapping, shared_name
            _, name, slot, sizes, metadata = message
            if (family != "AF_UNIX" or not isinstance(name, str)
                    or not name.startswith("infer-array-") or Path(name).name != name
                    or type(slot) is not int or not 0 <= slot < _INFERENCE_SLOT_COUNT
                    or not isinstance(sizes, tuple)
                    or not sizes or len(sizes) > 4096
                    or any(type(size) is not int or size < 0 for size in sizes)
                    or sum(sizes)<_INFERENCE_SHARED_MIN_BYTES
                    or sum((size+7)&~7 for size in sizes)>_INFERENCE_SLOT_BYTES
                    or not isinstance(metadata, bytes)):
                raise ValueError("Invalid shared inference descriptor.")
            if shared_mapping is None:
                import stat
                fd = os.open(directory / name, os.O_RDONLY | os.O_NOFOLLOW)
                try:
                    info = os.fstat(fd)
                    if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                            or info.st_size != _INFERENCE_SLOT_COUNT * _INFERENCE_SLOT_BYTES):
                        raise ValueError("Invalid shared inference mapping.")
                    shared_mapping = mmap.mmap(fd, 0, access=mmap.ACCESS_READ)
                    shared_name = name
                finally:
                    os.close(fd)
            if shared_name != name:
                raise ValueError("Shared inference mapping changed.")
            cursor = slot * _INFERENCE_SLOT_BYTES
            buffers = []
            # Borrow read-only array views. The client owns this slot until
            # all cohort replies arrive; the scheduler reads it only while
            # forming its independent, slot-owned host input plan. No reply
            # can be sent until the corresponding inference has completed.
            source=memoryview(shared_mapping)
            for size in sizes:
                buffers.append(source[cursor:cursor+size])
                cursor += (size+7)&~7
            decoded = pickle.loads(metadata, buffers=buffers)
            if not isinstance(decoded, tuple) or decoded[0] != "infer-async":
                raise ValueError("Invalid shared inference message.")
            add_stage(request_shared_bytes=sum(sizes), request_shared_messages=1)
            return decoded

        def send_replies():
            try:
                while True:
                    queued_at,reply = replies.get()
                    if reply is None:
                        return
                    logical_count=len(reply[1]) if reply[0]=="reply-batch" else 1
                    queue_wait=(time.perf_counter()-queued_at)*logical_count
                    start=time.thread_time()
                    payload=pickle.dumps(reply,protocol=5)
                    encode=time.thread_time()-start
                    wall=time.perf_counter()
                    connection.send_bytes(payload)
                    add_stage(reply_encode_cpu_seconds=encode,
                              reply_send_wall_seconds=time.perf_counter()-wall,
                              reply_queue_wait_wall_seconds=queue_wait,
                              reply_wire_bytes=len(payload),reply_messages=logical_count,
                              reply_wire_frames=1)
            except (EOFError,OSError):
                connection.close()
            finally:
                retire_stage_shard()
        writer = threading.Thread(target=send_replies,daemon=True,
                                  name="bees-local-inference-replies")
        writer.start()
        try:
            while True:
                payload=connection.recv_bytes(wan.MAX_DECOMPRESSED_PAYLOAD_BYTES)
                start=time.thread_time()
                message=pickle.loads(payload)
                if message[0] == "infer-shared":
                    message = read_shared(message)
                add_stage(request_decode_cpu_seconds=time.thread_time()-start,
                          request_wire_bytes=len(payload),request_messages=1)
                if message == ("reply-batching",):
                    batch_replies = True
                    replies.put((True,True))
                    continue
                if message[0] == "infer-async":
                    _,wave_id,cohorts = message
                    if (type(wave_id) is not int or not isinstance(cohorts,tuple)
                            or not 1<=len(cohorts)<=16
                            or any(type(index) is not int for index,_ in cohorts)
                            or len({index for index,_ in cohorts})!=len(cohorts)):
                        replies.put((False,"Invalid asynchronous inference wave."))
                        continue
                    enqueue_cohorts(owner, ((cohort,AsyncReply(replies,wave_id,index,batch_replies))
                                            for index,cohort in cohorts))
                    continue
                if message[0] == "infer-stream":
                    cohorts = message[1]
                    if not isinstance(cohorts,tuple) or not 1<=len(cohorts)<=16:
                        replies.put((False,"Invalid inference stream size."))
                        continue
                    done = queue.Queue()
                    enqueue_cohorts(owner, ((cohort,IndexedReply(done,index))
                                            for index,cohort in enumerate(cohorts)))
                    for _ in cohorts:
                        # Send completed cohorts in readiness order rather
                        # than holding them behind an unrelated policy.
                        replies.put((True,done.get()))
                    continue
                if message[0] == "infer-many":
                    cohorts = message[1]
                    # Enqueue every cohort from this collector before
                    # waiting for any result. The sole GPU owner still
                    # groups by the exact installed policy key.
                    if not isinstance(cohorts,tuple) or not 1<=len(cohorts)<=16:
                        reply = (False,"Invalid shared inference cohort count.")
                    else:
                        waiting = [queue.Queue(maxsize=1) for _ in cohorts]
                        enqueue_cohorts(owner,zip(cohorts,waiting))
                        outcomes = [result.get() for result in waiting]
                        error = next((value for ok,value in outcomes if not ok),None)
                        reply = ((False,error) if error is not None else
                                 (True,[value for _,value in outcomes]))
                else:
                    reply = submit(owner, message)
                replies.put(reply)
        except (EOFError, OSError):
            pass
        finally:
            retire_stage_shard()
            replies.put(None)
            connection.close()
            # Queued requests retain exported views even if their client
            # exits. Drop the reader's reference instead of forcibly closing
            # a mapping still owned by the dispatcher. Disconnect is ordered
            # behind its earlier requests and drains their execution.
            shared_mapping=None
            submit(owner, ("disconnect",))

    def accept():
        from multiprocessing import AuthenticationError

        while True:
            try:
                connection = listener.accept()
            except AuthenticationError:
                continue
            threading.Thread(
                target=serve, args=(connection, object()), daemon=True,
                name="bees-local-inference-client",
            ).start()

    def fetch_snapshots():
        while True:
            identity = snapshot_jobs.get()
            broker_address, session_id, behavior = identity
            started = time.perf_counter()
            broker = None
            payload = error = None
            status = "ready"
            try:
                broker = BrokerClient(*broker_address)
                payload = broker.policy(session_id, behavior, -1)
                if payload is not None and payload.get("kind")=="torch":
                    # Transport SHA includes serialization and the training
                    # step. Derive actual weight/normalizer identity on the
                    # CPU snapshot thread, not on the GPU execution owner.
                    payload = dict(payload)
                    payload["_bees_inference_identity"] = wan._policy_identity_digest(payload)
            except BrokerUnavailable:
                status = "unavailable"
            except BrokerSessionChanged:
                status = "session-changed"
            except Exception as exc:
                error = str(exc)[:1000]
            finally:
                if broker is not None:
                    broker.close()
            enqueue_pending((None, (
                "snapshot-ready", identity, status, payload, error,
                time.perf_counter() - started,
            ), None))

    deferred_collection = False

    def spare_storage_key(key, policy):
        # Identical structured roles may share one actor. Its graph storage
        # belongs to the compatible brain, not whichever role first built it.
        # Keep non-structured policies isolated by their exact behavior.
        return (key[0], key[1].partition("?")[0], "structured") if (
            _structured_graph_eligible(policy)) else (key[0], key[1], "exact")

    def take_spare(key, spec, options):
        from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers
        settings = options.behaviors[BehaviorIdentifiers.from_name_behavior_id(key[1]).brain_name]
        if not getattr(settings.hyperparameters, "shared_critic", False):
            identity = (key[0], key[1].partition("?")[0], "structured")
            policy = spares.get(identity)
            if (policy is not None and _structured_graph_eligible(policy)
                    and policy.network_settings == settings.network_settings
                    and wan._behavior_spec_signature(policy.behavior_spec)
                        == wan._behavior_spec_signature(spec)):
                return spares.pop(identity)
        return spares.pop((key[0], key[1], "exact"), None)

    def graph_count(policy):
        return sum(key[0] == id(policy) for key in graph_cache.entries)

    def collect_unused():
        nonlocal deferred_collection, identities_dirty
        # Reference-only binds can finish while other collectors still
        # use the old model. Keep storage alive until all outstanding GPU
        # events retire; never recycle weights or captures in flight.
        if active or delivering or work or preparing or ready:
            deferred_collection = True
            return
        deferred_collection = False
        used = {key for mapping in references.values() for key in mapping.values()}
        # A disconnect or bind can be gathered after an authorized infer
        # request. Its queued actions must retain their exact policy until
        # the execution owner completes the entire gathered group.
        used.update(grouped_keys)
        removed = False
        active_behaviors = {spare_storage_key(key, policies[key]) for key in used
                            if key in policies and metadata.get(key, {}).get("kind") == "torch"}
        for key in list(policies):
            if key not in used:
                policy = policies.pop(key)
                # Reference-only binds can retire a cached batching
                # representative even when another alias keeps its model.
                identities_dirty = True
                kind = metadata.pop(key, {}).get("kind")
                # Identical current roles can reference one immutable
                # actor. Its captured storage remains live until the
                # last alias (including queued action requests) retires.
                if any(other is policy for other in policies.values()):
                    continue
                # Preserve captured addresses across snapshot generations.
                # On the borrowed GPU retain at most two graph-backed spares,
                # only below the same graph memory budget used for capture.
                storage_key = spare_storage_key(key, policy)
                can_spare = (not overflow or
                    (graph_count(policy) > 0
                     and (len(spares)<2 or storage_key in spares)
                     and torch.cuda.memory_reserved()<graph_cache.max_reserved))
                if can_spare and kind == "torch" and storage_key in active_behaviors:
                    previous = spares.get(storage_key)
                    # Do not replace an already warmed spare with a model
                    # that has few or no captures merely because it retired
                    # later. Only one spare per compatible brain is retained.
                    if previous is None or graph_count(policy) > graph_count(previous):
                        if previous is not None:
                            graph_cache.discard(previous)
                        spares[storage_key] = policy
                    else:
                        graph_cache.discard(policy)
                elif graph_cache is not None:
                    graph_cache.discard(policy)
                removed = True
        for identity in list(spares):
            if identity not in active_behaviors:
                policy = spares.pop(identity)
                if graph_cache is not None:
                    graph_cache.discard(policy)
        if overflow and removed and (not used or torch.cuda.memory_reserved()>graph_cache.max_reserved):
            # Keep useful graph pools warm, but promptly release unused
            # allocator blocks when the bounded borrowing budget is reached.
            torch.cuda.empty_cache()

    def note_async_reply(result):
        if isinstance(result,AsyncReply):
            elapsed = time.perf_counter()-result.queued_at
            add_stage(async_reply_ready_wall_seconds=elapsed,async_reply_samples=1,
                      async_replies_over_100ms=int(elapsed>=0.1),
                      async_replies_over_1s=int(elapsed>=1.0))

    def respond(result, value=None, error=None):
        note_async_reply(result)
        result.put((error is None, value if error is None else str(error)[:1000]))

    def respond_completed(replies):
        # All these cohorts have already finished the same forward pass.
        # Deliver one bounded frame per client without waiting for future
        # GPU work. Each logical reply retains its exact wave/cohort index.
        by_client={}
        samples=over_100ms=over_1s=0
        seconds=0.0
        now=time.perf_counter()
        for result,value in replies:
            if isinstance(result,AsyncReply):
                elapsed=now-result.queued_at
                samples+=1
                seconds+=elapsed
                over_100ms+=int(elapsed>=0.1)
                over_1s+=int(elapsed>=1.0)
                if result.batched:
                    by_client.setdefault(result.replies,[]).append(result.frame((True,value)))
                else:
                    result.put((True,value))
            else:
                respond(result,value)
        if samples:
            add_stage(async_reply_ready_wall_seconds=seconds,async_reply_samples=samples,
                      async_replies_over_100ms=over_100ms,async_replies_over_1s=over_1s)
        for destination,frames in by_client.items():
            for start in range(0,len(frames),16):
                chunk=tuple(frames[start:start+16])
                destination.put(chunk[0] if len(chunk)==1 else ("reply-batch",chunk))

    def statistics(now):
        gpu_capacity = {}
        if remote_group:
            free, total = torch.cuda.mem_get_info(0)
            if not 0 <= free <= total or total <= 0:
                raise RuntimeError("Invalid remote inference GPU memory sample.")
            gpu_capacity["gpu_memory_used_fraction"] = (total-free)/total
        with stage_lock:
            totals=stage_totals.copy()
            maxima=stage_maxima.copy()
            for lock,shard_totals,shard_maxima in stage_shards:
                with lock:
                    totals.update(shard_totals)
                    merge_maxima(maxima,shard_maxima)
            stages=dict(totals)
            stages.update(maxima)
        return {
            **gpu_capacity,**stages,
            "schema_version": 1, "job_id": metrics_job, "sampled_monotonic": now,
            "batches": total_batches, "requests": total_requests, "agents": total_agents,
            "forward_seconds": total_inference_seconds, "policy_loads": total_loads,
            "active_policy_versions": len(policies), "clients": len(references),
            "refusals": total_refusals,
            "snapshot_fetches": total_snapshot_fetches,
            "snapshot_reuses": total_snapshot_reuses,
            "model_reuses": total_model_reuses,
            "snapshot_fetch_seconds": total_snapshot_fetch_seconds,
            "spare_models": len(spares),
            "graph_captures": graph_cache.captures if graph_cache else 0,
            "graph_replays": graph_cache.replays if graph_cache else 0,
            "graph_eager": graph_cache.eager if graph_cache else 0,
            "graph_failures": graph_cache.failures if graph_cache else 0,
            "graph_entries": len(graph_cache.entries) if graph_cache else 0,
            "graph_snapshot_reuses": graph_cache.snapshot_reuses if graph_cache else 0,
            "graph_evictions": graph_cache.evictions,
            "graph_policy_discards": graph_cache.policy_discards,
            "graph_pressure_trims": graph_cache.pressure_trims,
            "graph_admission_closed": int(graph_cache.admission_closed),
            "graph_curriculum_stage": graph_cache.curriculum_stage or 0,
            "graph_curriculum_renewals": graph_cache.curriculum_renewals,
            "graph_curriculum_discards": graph_cache.curriculum_discards,
            "graph_curriculum_renewal_seconds": graph_cache.curriculum_renewal_seconds,
            "graph_submission_samples": graph_cache.submission_samples,
            "graph_h2d_cpu_seconds_sampled": graph_cache.h2d_cpu_seconds,
            "graph_replay_cpu_seconds_sampled": graph_cache.replay_cpu_seconds,
            "graph_d2h_cpu_seconds_sampled": graph_cache.d2h_cpu_seconds,
            "graph_event_record_cpu_seconds_sampled": graph_cache.event_record_cpu_seconds,
            "graph_budget_bytes": graph_cache.max_reserved,
            "graph_min_free_bytes": graph_cache.min_free,
            "graph_entry_limit": graph_cache.max_entries,
            "inference_streams": len(graph_cache.streams),
            "fused_fp32_inference": os.environ.get("BEES_PACKED_ATTENTION_TRITON") == "1",
            "graph_candidate_entries": len(graph_cache.candidates),
            "graph_memory_skips": graph_cache.memory_skips,
            "dma_plan_rejections": action_mappings.dma_plan_rejections,
            "dma_unmapped_rejections": action_mappings.dma_unmapped_rejections,
            "dma_registration_rejections": action_mappings.dma_registration_rejections,
            "graph_admission_skips": graph_cache.admission_skips,
            "graph_capture_busy_skips": graph_cache.capture_busy_skips,
            "graph_capture_seconds": graph_cache.capture_seconds,
            "graph_capture_max_seconds": graph_cache.capture_max_seconds,
            "graph_replay_gpu_seconds_sampled": graph_cache.replay_gpu_seconds,
            "graph_replay_samples": graph_cache.replay_samples,
            # Include the dispatcher-owned queues, not just requests
            # that have not yet been read from IPC. Borrowing decisions
            # need to see work awaiting preparation or a GPU credit.
            "queue_depth": pending.qsize()+len(pending_cohorts)
                +sum(len(group) for _,group in work)
                +sum(len(group) for _,group,_ in preparing.values())
                +sum(len(item[1]) for item in ready)
                +sum(len(item[0]) for item in active.values())
                +sum(len(item[1]) for item in delivering.values()),
            "gpu_allocator_allocated_bytes": int(torch.cuda.memory_allocated(0)),
            "gpu_allocator_reserved_bytes": int(torch.cuda.memory_reserved(0)),
            "gpu_allocator_peak_bytes": int(torch.cuda.max_memory_allocated(0)),
            "unmanaged_gpu_provider": any(row["kind"]=="frozen_onnx" for row in metadata.values()),
        }

    def publish_statistics(now, memory_changed=False):
        nonlocal last_metric_at, last_memory_signature
        if not metrics_path or not metrics_job:
            return
        # Publish newly observed memory requirements before relinquishing
        # the inference-priority device. Idle owners still publish a heartbeat.
        if not memory_changed and now-last_metric_at<5:
            return
        signature = (int(torch.cuda.max_memory_allocated(0)),
                     int(torch.cuda.memory_reserved(0)), len(policies),
                     any(row["kind"]=="frozen_onnx" for row in metadata.values()))
        if now-last_metric_at<5 and signature==last_memory_signature:
            return
        record = statistics(now)
        try:
            atomic_write_text(Path(metrics_path), json.dumps(record,sort_keys=True)+"\n",encoding="utf-8")
        except OSError:
            return
        last_memory_signature = signature
        last_metric_at = now

    # Only the dispatcher touches GPU streams, models and graph entries.
    # Bounded CPU preparation lanes can assemble the next cohorts while
    # existing execution streams finish. Keep a separate ready-plan credit
    # so completed plans do not unnecessarily idle the preparation lanes.
    # Each input slot belongs to exactly one preparation, ready plan or DMA.
    from concurrent.futures import ThreadPoolExecutor
    active = {}
    active_depths=collections.Counter()
    active_graph_lanes={}
    active_graph_counts=collections.Counter()

    def register_active(slot,item):
        active[slot]=item
        graph_key,lane=item[7:9]
        active_depths[lane]+=1
        if graph_key is not None:
            active_graph_lanes[graph_key]=lane
            active_graph_counts[graph_key]+=1

    def remove_active(slot):
        item=active.pop(slot)
        graph_key,lane=item[7:9]
        active_depths[lane]-=1
        if not active_depths[lane]:
            del active_depths[lane]
        if graph_key is not None:
            active_graph_counts[graph_key]-=1
            if not active_graph_counts[graph_key]:
                del active_graph_counts[graph_key]
                del active_graph_lanes[graph_key]
        return item

    # Device submissions and CPU output delivery have separate credits.
    # Only the dispatcher owns GPU events, graph/model state and HIP
    # registration leases. CPU lanes handle completed contiguous D2H
    # buffers and publish disjoint arena rows through their own mappings.
    parallel_delivery = (os.name != "nt" and not remote_group
                         and not overflow and not shared_primary)
    delivery_width = 2 if parallel_delivery else 0
    delivery_credit = 2*delivery_width
    delivery_executor = (ThreadPoolExecutor(max_workers=delivery_width,
                        thread_name_prefix="bees-infer-deliver")
                         if parallel_delivery else None)
    delivering = {}
    delivery_local = threading.local()
    delivery_caches = []
    preparation_width = min(2 if overflow else 4,len(graph_cache.streams))
    ready_credit = 0 if overflow else preparation_width
    prepare_executor = ThreadPoolExecutor(max_workers=preparation_width,
                                         thread_name_prefix="bees-infer-prepare")
    # At most two ordered replays of one captured graph per primary
    # stream. Each submission keeps independent host input/output buffers.
    # Borrowers keep a single submission under their learner-priority lease.
    execution_width = len(graph_cache.streams)*(1 if overflow else 2)
    input_slots = [{} for _ in range(execution_width+preparation_width+ready_credit+delivery_credit)]
    free_slots=set(range(len(input_slots)))
    # Windows cannot unlink mapped files. Keep a single shared cache per
    # live player, with slot-owned borrows and an explicit retirement fence.
    # Linux keeps its preparation LRU and persistent HIP registrations.
    windows_slot_mappings = [None for _ in input_slots] if os.name=="nt" else None
    if windows_slot_mappings is not None:
        from bees_arena_shared_actions import WindowsActionMappingPool
        windows_mapping_pool = WindowsActionMappingPool(directory.parent)
    else:
        windows_mapping_pool = None
    mapping_owners = {}

    def slot_mappings(slot):
        if windows_slot_mappings is None:
            return action_mappings
        mappings = windows_slot_mappings[slot]
        if mappings is None:
            mappings = windows_slot_mappings[slot] = ActionMappings(
                directory.parent, borrow_pool=windows_mapping_pool)
        return mappings

    def close_slot_mappings(slot):
        if windows_slot_mappings is not None:
            mappings = windows_slot_mappings[slot]
            if mappings is not None:
                mappings.close()
                windows_slot_mappings[slot] = None

    streams_need_weight_fence = True
    primary_lease = PrimaryInferenceLease(cohorts_per_wave=execution_width)

    def close_primary_lease():
        primary_lease.close()

    def account(completed,count,rows,refused,started,finished):
        nonlocal batches, requests, agents, inference_seconds
        nonlocal total_batches, total_requests, total_agents, total_refusals
        nonlocal total_inference_seconds
        batches += completed
        requests += count
        agents += rows
        total_batches += completed
        total_requests += count
        total_agents += rows
        total_refusals += refused
        if completed:
            elapsed = max(0.,finished-started)
            merged = []
            left,right = started,finished
            for a,b in service_intervals:
                elapsed -= max(0.,min(b,finished)-max(a,started))
                if b<left or a>right:
                    merged.append((a,b))
                else:
                    left,right = min(left,a),max(right,b)
            merged.append((left,right))
            service_intervals[:] = sorted(merged)
            inference_seconds += max(0.,elapsed)
            total_inference_seconds += max(0.,elapsed)
        oldest = min((item[3] for item in (*active.values(),*delivering.values())),
                     default=time.perf_counter())
        service_intervals[:] = [(max(a,oldest),b) for a,b in service_intervals if b>oldest]

    def deliver(group,count,output,started,submitted,input_slot,*,mappings=None):
        on_cpu_lane = mappings is not None
        if mappings is None:
            mappings = slot_mappings(input_slot)
        release_output = getattr(output, "release", None)
        changed_mappings = set()
        try:
            if callable(output):
                stage_wall,stage_cpu=time.perf_counter(),time.thread_time()
                output=output()
                add_stage(output_wait_wall_seconds=time.perf_counter()-stage_wall,
                          output_wait_cpu_seconds=time.thread_time()-stage_cpu)
            stage_cpu=time.thread_time()
            offset=0
            replies=[]
            dma_rows=staged_rows=native_published_rows=0
            native_packed=(on_cpu_lane and isinstance(output,tuple)
                           and output[:3]==("action-rows",11,11)
                           and output[3].dtype==np.float32)
            if native_packed and mappings.publish_packed_cohort(
                    group,output[3][:count],input_slots[input_slot],
                    input_slots[input_slot]["action_target_count"],changed_mappings):
                shared_value=("shared-action-rows",11,11)
                replies=[(result,shared_value) for _,_,result in group]
                staged_rows=native_published_rows=count
            else:
                # Validate the contiguous output once, before publishing any
                # early marker. Per-arena publication still checks boundary
                # ownership; it need not re-scan the same numerical rows.
                validated = native_packed
                if validated and not np.isfinite(output[3][:count,:33]).all():
                    raise RuntimeError("Nonfinite packed arena actions.")
                for steps,_,result in group:
                    end=offset+len(steps)
                    if isinstance(output,tuple) and output[0]=="direct-shared-action-rows":
                        _,c,d=output
                        value=("shared-action-rows",c,d)
                        dma_rows+=len(steps)
                    elif isinstance(output,tuple) and output[0]=="action-rows":
                        _,c,d,array=output
                        rows=array[offset:end]
                        shared = False
                        if getattr(steps, "_bees_shared_action_targets", ()):
                            if c != 11 or d != 11:
                                raise ValueError("Shared arena action ABI differs.")
                            shared = mappings.write_packed(steps, rows)
                        if shared:
                            staged_rows+=len(steps)
                            # The numerical policy result is already in the
                            # arena's final mapping. Return completion only.
                            value = ("shared-action-rows", c, d)
                        else:
                            # Only a legacy/mixed reply must outlive the pinned
                            # destination. Mapped cohorts never copy to an
                            # intermediate ordinary host matrix.
                            if release_output is not None:
                                rows = rows.copy()
                            value=(("action-rows",c,d,rows) if isinstance(result,AsyncReply)
                                   else _decode_structured_action_rows(rows,c,d))
                    else:
                        value={name:_slice_local_inference(field,offset,end)
                               for name,field in output.items()}
                        if getattr(steps, "_bees_shared_action_targets", ()):
                            action = value["env_action"]
                            mappings.write(steps, action.continuous, action.discrete)
                    # All numeric rows are visible before publishing the
                    # per-behavior release marker. The collector's completion
                    # socket is now only needed for training ownership.
                    packed = isinstance(output,tuple) and output[0] in (
                        "action-rows","direct-shared-action-rows")
                    if not packed and getattr(steps,"_bees_early_action_targets",()):
                        action = value["action"]
                        if not (np.isfinite(action.continuous).all() and np.isfinite(action.discrete).all()):
                            raise RuntimeError("Nonfinite early arena policy output.")
                    mappings.publish_early(steps,packed=packed,changed=changed_mappings,
                                           validated=validated)
                    replies.append((result,value))
                    offset=end
            # A completed GPU cohort can contain many arenas from the same
            # player. Publish all release markers before waking that player
            # once, rather than issuing a futex wake for every logical reply.
            for memory in changed_mappings:
                memory.notify()
            changed_mappings.clear()
            # Release slot borrows before the collector sees completion.
            # Windows retains the idle mapping until explicit retirement.
            close_slot_mappings(input_slot)
            respond_completed(replies)
            add_stage(reply_split_cpu_seconds=time.thread_time()-stage_cpu,
                      direct_action_dma_rows=dma_rows,
                      direct_action_dma_bytes=dma_rows*56*4,
                      staged_shared_action_rows=staged_rows,
                      native_action_publication_rows=native_published_rows,
                      native_action_publication_batches=int(native_published_rows>0))
            if not on_cpu_lane:
                account(1,len(group),count,0,started,time.perf_counter())
            return True
        except Exception as exc:
            # Windows never has early futex notifications; release the
            # failed cohort's borrows before reporting its error.
            close_slot_mappings(input_slot)
            for _,_,result in group:
                respond(result,error=exc)
            return False
        finally:
            # Also wake any ranges published before a subsequent reply failed.
            try:
                for memory in changed_mappings:
                    memory.notify()
            finally:
                if release_output is not None:
                    release_output()

    def deliver_cpu(group,count,output,started,submitted,input_slot,queued_at):
        # Each completion worker owns a CPU-only mapping cache. Its
        # pinned staging buffer belongs exclusively to this completion
        # until deliver() has published all actions and queued all replies.
        mappings = getattr(delivery_local,"mappings",None)
        if mappings is None:
            mappings = ActionMappings(directory.parent)
            delivery_local.mappings = mappings
            delivery_caches.append(mappings)
        now = time.perf_counter()
        if now >= getattr(delivery_local,"next_reap",0.0):
            mappings.reap_retired()
            delivery_local.next_reap = now+1.0
        add_stage(completion_queue_wait_wall_seconds=now-queued_at,
                  completion_queue_wait_count=1)
        return deliver(group,count,output,started,submitted,input_slot,mappings=mappings)

    def retire_wave(*, wait=False):
        # Check CPU completions first so their slots and bounded pinned
        # buffers can be reused. A finished device event frees the GPU
        # credit immediately, without waiting for CPU scatter or replies.
        while active or delivering:
            completed = False
            for slot,(future,group,count,started,submitted) in tuple(delivering.items()):
                if not future.done():
                    continue
                del delivering[slot]
                try:
                    if future.result():
                        account(1,len(group),count,0,started,time.perf_counter())
                finally:
                    free_slots.add(slot)
                completed = True
            unready_lanes=set()
            for ticket,(group,count,output,started,submitted,retained,input_slot,graph_key,lane) in tuple(active.items()):
                if lane in unready_lanes:
                    continue
                if getattr(output,"cpu_delivery",False) and len(delivering)>=delivery_credit:
                    continue
                if not output.ready():
                    # Events on one stream are ordered. A later event
                    # cannot be ready before this earlier submission.
                    unready_lanes.add(lane)
                    continue
                remove_active(ticket)
                now=time.perf_counter()
                elapsed=now-submitted
                add_stage(device_completion_wall_seconds=elapsed,
                          device_completion_count=1,
                          maximum=("device_completion_max_seconds",elapsed))
                if getattr(output,"cpu_delivery",False):
                    future=delivery_executor.submit(deliver_cpu,group,count,output,
                        started,submitted,input_slot,now)
                    delivering[input_slot]=(future,group,count,started,submitted)
                    future.add_done_callback(lambda _: wake_dispatch())
                else:
                    add_stage(completion_queue_wait_wall_seconds=0.0,
                              completion_queue_wait_count=1)
                    try:
                        deliver(group,count,output,started,submitted,input_slot)
                    finally:
                        free_slots.add(input_slot)
                completed = True
            if completed:
                return True
            if not wait:
                break
            if not active and delivering:
                from concurrent.futures import wait as wait_futures, FIRST_COMPLETED
                wait_futures(tuple(item[0] for item in delivering.values()),
                             return_when=FIRST_COMPLETED)
            else:
                poll_timer.pause()
        return False

    def launch_cohort(key,group,combined,ids,host_plan,assembly_started,prepared_at,input_slot,lane):
        nonlocal streams_need_weight_fence
        lease_started=time.perf_counter()
        transfer = None
        try:
            with primary_lease.slot() as admitted:
                lease_entered=time.perf_counter()
                add_stage(device_lease_wait_wall_seconds=lease_entered-lease_started,
                          device_lease_wait_count=1,
                          device_submission_queue_wall_seconds=max(0.,lease_started-prepared_at),
                          device_submission_queue_count=1)
                if not admitted:
                    close_slot_mappings(input_slot)
                    for _,_,result in group:
                        respond(result,None)
                    account(0,0,0,len(group),assembly_started,time.perf_counter())
                    return
                policy=policies[key]
                stage_cpu=time.thread_time()
                # Weight publication occurs on the default stream. Fence
                # each execution stream once, under the actual device lease.
                if streams_need_weight_fence:
                    for stream in graph_cache.streams:
                        stream.wait_stream(torch.cuda.current_stream())
                    streams_need_weight_fence=False
                with torch.inference_mode():
                    if getattr(policy,"bees_batch_inference_safe",False):
                        info=policy.get_action(combined.dense() if isinstance(combined,CompactLocalDecisions) else combined,0)
                        output={**info.outputs,"action":info.action,"env_action":info.env_action}
                    else:
                        stream=graph_cache.select_stream({lane})
                        with torch.cuda.stream(stream):
                            if _structured_graph_eligible(policy):
                                # A large, fragmented cohort is only a few
                                # KiB of actions. One contiguous D2H and
                                # parallel CPU scatter avoids serial HIP
                                # submissions, registration and plan scans.
                                if (not parallel_delivery
                                        or input_slots[input_slot]["action_target_count"]==1):
                                    transfer = action_mappings.direct_transfer(torch,group)
                            output=_evaluate_structured_inference(
                                policy,combined,ids,graph_cache,defer=True,
                                prepared=host_plan,independent_output=True,raw_rows=True,
                                borrow_output=input_slots[input_slot]["fully_mapped_actions"],
                                direct_transfer=transfer)
                            if transfer is not None and not transfer.submitted:
                                transfer.release()
                                transfer = None
                add_stage(prepare_forward_cpu_seconds=time.thread_time()-stage_cpu)
                submitted=time.perf_counter()
                add_stage(device_launch_wall_seconds=submitted-lease_entered,
                          device_launch_count=1,
                          maximum=("device_launch_max_seconds",submitted-lease_entered))
                if callable(output) and hasattr(output,"ready"):
                    # Direct HIP completion releases registration leases
                    # on the dispatcher. Only staged mapped outputs are
                    # handed to the independent CPU delivery lanes.
                    output.cpu_delivery = (parallel_delivery and transfer is None
                        and input_slots[input_slot]["fully_mapped_actions"])
                    graph_key=graph_cache.prepared_key(policy,host_plan)
                    if graph_key not in graph_cache.entries:
                        graph_key=None
                    register_active(input_slot,(group,len(combined),output,
                                        assembly_started,submitted,host_plan,input_slot,graph_key,lane))
                else:
                    deliver(group,len(combined),output,assembly_started,submitted,input_slot)
                # Active completion (or deliver) owns the registration now.
                transfer = None
                release_started=time.perf_counter()
            add_stage(device_lease_release_wall_seconds=time.perf_counter()-release_started,
                      device_lease_release_count=1)
        except Exception as exc:
            # Do not release an input/output address while a partial GPU
            # operation may still be using it.
            graph_cache.synchronize()
            if transfer is not None:
                transfer.release()
            # If lease cleanup failed after registering a completion, that
            # cohort must not be delivered twice or retain its slot forever.
            for ticket,item in tuple(active.items()):
                if item[0] is group:
                    remove_active(ticket)
                    try:
                        item[2]()  # wait for completion before releasing storage
                    except Exception:
                        pass
                    finally:
                        release = getattr(item[2], "release", None)
                        if release is not None:
                            release()
            close_slot_mappings(input_slot)
            if isinstance(exc,torch.cuda.OutOfMemoryError) and overflow:
                torch.cuda.empty_cache()
                account(0,0,0,len(group),assembly_started,time.perf_counter())
                for _,_,result in group:
                    respond(result,None)
            else:
                for _,_,result in group:
                    respond(result,error=exc)

    # Preparation lanes borrow the existing player mappings. Keep their
    # read-side LRU separate from the execution owner's HIP registrations.
    observation_local = threading.local()
    observation_caches = []
    observation_cache_lock = threading.Lock()

    def prepare_cohort(key,group,input_slot):
        try:
            # Compute destination coverage once on the preparation lane,
            # not during GPU submission. The original request order and
            # disjoint row ranges are unchanged.
            target_count=0
            fully_mapped=True
            for steps,_,_ in group:
                targets=getattr(steps,"_bees_shared_action_targets",())
                target_count+=len(targets)
                cursor=0
                for _,_,_,start,end in targets:
                    if start!=cursor or not start<end<=len(steps):
                        fully_mapped=False
                    cursor=end
                fully_mapped=fully_mapped and cursor==len(steps)
            input_slots[input_slot]["action_target_count"]=target_count
            input_slots[input_slot]["fully_mapped_actions"]=fully_mapped
            return prepare_cohort_inputs(key,group,input_slot)
        except BaseException as exc:
            if windows_slot_mappings is not None:
                # Unwound preparation frames can still export mmap views
                # through their traceback. Drop locals, not the traceback
                # locations, before releasing the last mapping borrower.
                import traceback
                pending, seen = [exc], set()
                while pending:
                    error = pending.pop()
                    if id(error) in seen:
                        continue
                    seen.add(id(error))
                    traceback.clear_frames(error.__traceback__)
                    pending.extend(item for item in (error.__cause__,error.__context__)
                                   if item is not None)
                close_slot_mappings(input_slot)
            raise

    def prepare_cohort_inputs(key,group,input_slot):
        # No model mutation can run until every future in this wave has
        # retired. Host plans read immutable policy shape information and
        # use exclusively leased scratch and pinned buffers.
        assembly_started=time.perf_counter()
        # Admission-time queue metrics alone omit the work deque and
        # executor wait. Measure the full time before host preparation.
        queued=[result.queued_at for _,_,result in group if isinstance(result,AsyncReply)]
        if queued:
            add_stage(preparation_start_wait_wall_seconds=sum(
                assembly_started-at for at in queued),
                preparation_start_wait_count=len(queued),
                maximum=("preparation_start_wait_max_seconds",assembly_started-min(queued)))
        policy=policies[key]
        stage_cpu=time.thread_time()
        from bees_mlagents_structured_policy import CompactLocalDecisions, BEES_OBSERVATION_SIZE
        from bees_arena_shared_actions import MappedLocalDecisions
        from bees_native_observation_pack import MappedGraphSources,available
        if any(isinstance(steps,MappedLocalDecisions) for steps,_,_ in group):
            if windows_slot_mappings is not None:
                mappings = slot_mappings(input_slot)
            else:
                mappings = getattr(observation_local,"mappings",None)
                if mappings is None:
                    mappings = observation_local.mappings = ActionMappings(directory.parent)
                    with observation_cache_lock:
                        observation_caches.append(mappings)
            structured = _structured_graph_eligible(policy)
            if (structured and graph_cache.enabled and available() and all(
                    isinstance(steps,MappedLocalDecisions) for steps,_,_ in group)):
                combined=_MappedInferenceCohort(group)
                mapping_started=time.perf_counter()
                buffers=input_slots[input_slot]
                sources=buffers.get("mapped_sources")
                if sources is None or sources.capacity<len(combined):
                    sources=buffers["mapped_sources"]=MappedGraphSources(
                        1<<(len(combined)-1).bit_length())
                sources.reset()
                protected=set()
                try:
                    for steps in combined.parts:
                        steps.append_native_observations(mappings,protected,sources)
                    add_stage(merge_cpu_seconds=time.thread_time()-stage_cpu,
                              mapped_read_wall_seconds=time.perf_counter()-mapping_started)
                    plan_cpu=time.thread_time()
                    plan_wall=time.perf_counter()
                    host_plan=_prepare_structured_inference(policy,combined,graph_cache,
                        host_buffers=buffers,mapped_parts=sources)
                    sparse_rows=sources.sparse_rows
                    source_bytes=sources.source_bytes
                finally:
                    # Only the compact pinned plan survives preparation.
                    sources.release()
                add_stage(host_plan_cpu_seconds=time.thread_time()-plan_cpu,
                          mapped_plan_wall_seconds=time.perf_counter()-plan_wall,
                          mapped_plan_samples=1)
                if host_plan is not None and host_plan[2] is not None:
                    add_stage(mapped_observation_rows=len(combined),
                              mapped_observation_bytes=len(combined)*BEES_OBSERVATION_SIZE*4,
                              native_plan_batches=1,native_plan_agents=len(combined),
                              direct_mapped_plan_batches=1,direct_mapped_plan_agents=len(combined),
                              direct_sparse_observation_rows=sparse_rows,
                              direct_mapped_source_bytes=source_bytes,
                              batch_assembly_wall_seconds=time.perf_counter()-assembly_started,
                              batch_assembly_count=1)
                    # This exact feed-forward actor consumes observations
                    # and masks, never vendor agent IDs. The fallback below
                    # retains the original IDs and complete decision metadata.
                    return combined,(),host_plan,assembly_started,time.perf_counter()
                # Unavailable native compiler/unsupported layout: retain
                # the existing lossless compact preparation path.
                stage_cpu=time.thread_time()
            resolved = []
            mapped_rows = 0
            for steps,ids,result in group:
                if isinstance(steps,MappedLocalDecisions):
                    mapped_rows += len(steps)
                    steps = steps.resolve(mappings,structured=structured)
                resolved.append((steps,ids,result))
            # Keep the original group for action destinations and reply
            # ownership. Only host input assembly consumes these views.
            group = resolved
            add_stage(mapped_observation_rows=mapped_rows,
                      mapped_observation_bytes=mapped_rows*BEES_OBSERVATION_SIZE*4)
        compact_requests=[steps for steps,_,_ in group if isinstance(steps,CompactLocalDecisions)]
        if compact_requests:
            add_stage(compact_requests=len(compact_requests),
                      compact_agents=sum(len(steps) for steps in compact_requests),
                      compact_observation_bytes=sum(steps.observations.nbytes for steps in compact_requests),
                      compact_observation_dense_bytes=sum(len(steps)*BEES_OBSERVATION_SIZE*4 for steps in compact_requests))
        scratch=input_slots[input_slot].setdefault("merge",{})
        direct=(graph_cache.enabled and len(compact_requests)==len(group)
                and _structured_graph_eligible(policy))
        if direct:
            combined=_CompactInferenceCohort(group,policy.behavior_spec.action_spec,scratch)
        else:
            combined=_merge_local_decisions(group,policy.behavior_spec.action_spec,
                                            scratch=scratch)
        ids=[agent for _,local_ids,_ in group for agent in local_ids]
        add_stage(merge_cpu_seconds=time.thread_time()-stage_cpu)
        plan_cpu=time.thread_time()
        host_plan=(None if getattr(policy,"bees_batch_inference_safe",False)
                   else _prepare_structured_inference(policy,combined,graph_cache,
                         host_buffers=input_slots[input_slot]))
        if direct:
            if host_plan is not None and host_plan[2] is not None:
                add_stage(native_plan_batches=1,native_plan_agents=len(combined))
            else:
                combined=combined.materialize()
                host_plan=_prepare_structured_inference(policy,combined,graph_cache,
                             host_buffers=input_slots[input_slot])
                add_stage(native_plan_fallback_batches=1)
        add_stage(host_plan_cpu_seconds=time.thread_time()-plan_cpu)
        add_stage(batch_assembly_wall_seconds=time.perf_counter()-assembly_started,
                  batch_assembly_count=1)
        return combined,ids,host_plan,assembly_started,time.perf_counter()

    for index in range(2):
        threading.Thread(target=fetch_snapshots, daemon=True,
                         name=f"bees-inference-snapshot-{index}").start()
    threading.Thread(target=accept, daemon=True, name="bees-local-inference-listener").start()
    atomic_write_text(directory / "ready", "ready\n", encoding="ascii")
    print("[Bees local inference] Shared GPU owner ready.", flush=True)
    carried_item = None
    identities_dirty = True
    batch_identities = {}
    representatives = {}

    def refresh_batch_identities():
        # Only policy-control operations can change these immutable keys.
        # Do not rebuild behavior spec signatures and scan installed actors
        # on every inference request or graph replay.
        batch_identities.clear()
        representatives.clear()
        identical = {}
        for key in sorted(policies):
            policy = policies[key]
            identity = metadata[key].get("inference_identity")
            batch_key = key
            if identity and _structured_graph_eligible(policy):
                batch_key = (key[0], key[1].split("?")[0], identity,
                             wan._behavior_spec_signature(policy.behavior_spec))
            batch_identities[key] = batch_key
            candidates = identical.setdefault(batch_key, [])
            representative = next((other for other in candidates
                if policies[other].network_settings == policy.network_settings), None)
            if representative is None:
                representative = key
                candidates.append(key)
            representatives[key] = representative

    # Bound unprepared work separately from execution and preparation.
    # While preparation is occupied, new arrivals may fill compatible
    # unprepared cohorts instead of being trapped behind a frozen wave.
    # A control message still closes the admission window immediately.
    target_agents = 32 if overflow else 128
    wave_target = target_agents if overflow else target_agents*len(graph_cache.streams)
    work=collections.deque()
    work_tail={}
    work_requests=work_agents=0
    preparing={}
    ready=collections.deque()
    next_forced_capture=0.0

    def work_population():
        return work_requests,work_agents

    def queue_cohorts(execution):
        # Only not-yet-prepared work can grow. Never mutate an input
        # plan, a submitted graph, or the ordering of a policy's requests.
        # Independent keys retain their original round-robin ordering.
        nonlocal work_requests,work_agents
        chunks=[]
        appended_requests=appended_agents=0
        for key,group in execution.items():
            work_requests+=len(group)
            work_agents+=sum(len(steps) for steps,_,_ in group)
            parts=[]
            current=[]
            rows=0
            if not overflow:
                tail=work_tail.get(key)
                if tail is not None:
                    previous,used=tail
                    prefix=0
                    for item in group:
                        count=len(item[0])
                        if used+count>target_agents:
                            break
                        previous.append(item)
                        used+=count
                        prefix+=1
                        appended_requests+=1
                        appended_agents+=count
                    work_tail[key]=(previous,used)
                    group=group[prefix:]
            for item in group:
                count=len(item[0])
                if current and rows+count>target_agents:
                    parts.append((key,current))
                    current=[]
                    rows=0
                current.append(item)
                rows+=count
            if current:
                parts.append((key,current))
            if parts:
                chunks.append(collections.deque(parts))
        while chunks:
            for parts in chunks:
                key,members=parts.popleft()
                work.append((key,members))
                if not overflow:
                    work_tail[key]=(members,sum(len(steps) for steps,_,_ in members))
            chunks=[parts for parts in chunks if parts]
        if appended_requests:
            add_stage(work_coalesced_requests=appended_requests,
                      work_coalesced_agents=appended_agents)

    def preparation_available():
        return (len(preparing)<preparation_width and
                len(preparing)+len(ready)<preparation_width+ready_credit)

    def dispatch_once(*, prepare=True):
        nonlocal next_forced_capture,work_requests,work_agents
        retire_wave()
        graph_cache.finish_timings()
        for future,(key,group,slot) in tuple(preparing.items()):
            if not future.done():
                continue
            del preparing[future]
            try:
                plan=future.result()
                ready.append((key,group,slot,plan,graph_cache.prepared_key(policies[key],plan[2])))
            except Exception as exc:
                free_slots.add(slot)
                for _,_,result in group:
                    respond(result,error=exc)
        # Launch any ready plan instead of waiting for the oldest
        # preparation or a slow policy in the same dispatch wave.
        capture_waiting=False
        while ready and len(active)<execution_width:
            # A graph's static device addresses may be reused before
            # host completion only on the SAME stream: the preceding
            # D2H is ordered before the next H2D/replay. Never allow
            # simultaneous use of these addresses on different streams.
            depths=active_depths
            busy_graphs=active_graph_lanes
            free=set(range(len(graph_cache.streams)))-depths.keys()
            index=lane=None
            # Prefer independent work on idle streams.
            for i,(_,_,_,_,graph_key) in enumerate(ready):
                if graph_key not in busy_graphs and free:
                    index=i
                    lane=next(j for j in ((graph_cache.next_lane+k)%len(graph_cache.streams)
                                          for k in range(len(graph_cache.streams))) if j in free)
                    break
            # Use the second submission credit for any captured graph.
            # A graph already in flight must stay on its owning stream;
            # an independent graph can follow another graph on any lane.
            # Both H2D/replay/D2H sequences then have stream ordering.
            # Never queue eager work or extend learner GPU borrowing.
            if index is None and not overflow:
                spare={j for j,depth in depths.items() if depth==1}
                for i,(_,_,_,_,graph_key) in enumerate(ready):
                    if graph_key not in graph_cache.entries:
                        continue
                    owner=busy_graphs.get(graph_key)
                    if owner is not None:
                        if owner not in spare:
                            continue
                        index,lane=i,owner
                    elif spare:
                        index=i
                        lane=next(j for j in ((graph_cache.next_lane+k)%len(graph_cache.streams)
                                              for k in range(len(graph_cache.streams))) if j in spare)
                    if index is not None:
                        break
            if index is None:
                break
            key,group,slot,prepared,_=ready[index]
            combined,ids,host_plan,assembly_started,prepared_at=prepared
            capture_due=graph_cache.capture_due(policies[key],host_plan)
            forced_capture=False
            if capture_due and (active or preparing):
                # A cold graph is optional. Do not repeatedly stop all
                # streams for capture while other ready work can execute.
                # Bound forced drain frequency; naturally idle captures
                # still proceed without an artificial delay.
                now=time.monotonic()
                if now>=next_forced_capture:
                    if preparing:
                        capture_waiting=True
                        break
                    while retire_wave(wait=True):
                        pass
                    forced_capture=True
            del ready[index]
            graph_cache.capture_permitted=not active and not preparing
            launch_cohort(key,group,combined,ids,host_plan,assembly_started,prepared_at,slot,lane)
            if slot not in active:
                free_slots.add(slot)
            if forced_capture:
                next_forced_capture=time.monotonic()+1.0
            # A single pass checks all active lanes. The next scheduler
            # iteration will check newly completed events; don't repeatedly
            # rescan unfinished events after each successful retirement.
            retire_wave()
        if not prepare or not work or capture_waiting or not preparation_available():
            return capture_waiting
        while work and preparation_available() and free_slots:
            slot=min(free_slots)
            free_slots.remove(slot)
            key,group=work.popleft()
            tail=work_tail.get(key)
            if tail is not None and tail[0] is group:
                del work_tail[key]
            work_requests-=len(group)
            work_agents-=sum(len(steps) for steps,_,_ in group)
            if overflow and not active and not preparing and not ready and not work:
                # Keep the single-credit borrower inline. The primary
                # must remain available for arrivals and completion dispatch
                # while a host preparation lane builds the first plan.
                try:
                    plan=prepare_cohort(key,group,slot)
                    ready.append((key,group,slot,plan,graph_cache.prepared_key(policies[key],plan[2])))
                except Exception as exc:
                    free_slots.add(slot)
                    for _,_,result in group:
                        respond(result,error=exc)
            else:
                future=prepare_executor.submit(prepare_cohort,key,group,slot)
                preparing[future]=(key,group,slot)
                future.add_done_callback(lambda _: wake_dispatch())
        return capture_waiting

    def wait_dispatch(capture_waiting):
        if preparing and not active and (not ready or capture_waiting):
            if (not overflow and not capture_waiting and carried_item is None
                    and preparation_available() and not work):
                # Free preparation credit can serve a new IPC frame even
                # if the oldest host plan is still assembling. Clear before
                # checking both producers to avoid losing either wakeup.
                dispatch_wake.clear()
                if (pending_empty() and not any(f.done() for f in preparing)
                        and not any(item[0].done() for item in delivering.values())):
                    dispatch_wake.wait()
            else:
                from concurrent.futures import wait, FIRST_COMPLETED
                wait(preparing,return_when=FIRST_COMPLETED)
        elif not retire_wave() and (active or not ready):
            # A prepared plan is waiting for an execution credit. Count
            # actual blocked waits, not GPU execution or preparation time.
            blocked=bool(ready and active and not capture_waiting)
            started=time.perf_counter() if blocked else None
            poll_timer.pause()
            if blocked:
                add_stage(dispatch_capacity_wait_wall_seconds=time.perf_counter()-started,
                          dispatch_capacity_wait_count=1)

    def independent_control(item):
        # These operations do not mutate a policy, graph or mapping. A
        # prefetch-only connection cannot invalidate an outstanding action.
        owner,message,_=item
        command=message[0]
        if command in ("stats","prefetch"):
            return True
        if command=="bind":
            _,generation,_,_,_,broker_address,digest=message
            if any(key[:3]==generation and (digest is None or key[3]==digest)
                   for key in policies):
                return True
            session_id,behavior,version=generation
            prefetched=prefetched_snapshots.get((tuple(broker_address),session_id,behavior))
            # No actual load occurs until the exact snapshot is ready.
            return not overflow and (prefetched is None or prefetched.get("_bees_wire_version")!=version)
        if command=="snapshot-ready":
            return not (message[2]=="ready" and message[4] is None
                        and any(binding[0]!="prefetch"
                                for _,binding,_ in snapshot_waiters.get(message[1],())))
        return (command=="disconnect" and owner not in references
                and owner not in mapping_owners.values())

    next_mapping_reap = 0.0
    next_action_mapping_reap = 0.0
    # The existing supervisor and broker use this job-scoped atomic status
    # record. Standalone/remote owners without it retain the stable cache.
    curriculum_status = os.environ.get("BEES_HUB_WAN_STATUS_PATH")
    if not graph_cache.dedicated or not metrics_job:
        curriculum_status = None
    next_curriculum_poll = 0.0
    poll_timer = _InferencePollTimer()
    try:
        while True:
            # dispatch_once already retires completions when there is
            # staged work. Avoid a second complete HIP event scan on
            # every busy dispatcher iteration.
            if not (work or preparing or ready):
                retire_wave()
            if curriculum_status and time.monotonic()>=next_curriculum_poll:
                now=time.monotonic()
                next_curriculum_poll=now+5
                try:
                    status=json.loads(Path(curriculum_status).read_text())
                    stage=status.get("curriculum_stage")
                    fresh=(status.get("job_id")==metrics_job
                           and 0<=time.time()*1000-status["reported_at_unix_ms"]<=30000)
                except (OSError,ValueError,KeyError,TypeError,AttributeError):
                    fresh=False
                    stage=None
                if (fresh and type(stage) is int
                        and graph_cache.curriculum_renewal_due(stage,now)):
                    # No preparation lane may read layout snapshots while
                    # they are rebuilt. Already prepared host plans remain
                    # valid even if their graph is retired; the normal
                    # eager/capture path can consume them without repacking.
                    if preparing:
                        from concurrent.futures import wait
                        wait(tuple(preparing))
                    while retire_wave(wait=True):
                        pass
                    close_primary_lease()
                    with primary_lease.slot() as admitted:
                        if admitted:
                            graph_cache.renew_curriculum()
                    close_primary_lease()
                    publish_statistics(time.monotonic(),memory_changed=True)
            # Launch finished host plans first, then admit already waiting
            # requests before freezing more cohorts. This is not a timed
            # gather: an empty queue immediately starts preparation below.
            queued_requests,queued_agents=work_population()
            can_admit=(not overflow and carried_item is None and not pending_empty()
                       and preparation_available()
                       and queued_requests<64 and queued_agents<wave_target)
            capture_waiting=dispatch_once(prepare=not can_admit) if (work or preparing or ready) else False
            staged=bool(work or preparing or ready)
            # Prepared host plans own their packed storage, not observation
            # mmap views. Reap idle preparation lanes whenever no preparation
            # is in flight, even while GPU work is active. Keep the stricter
            # idle fence for action mappings and their DMA registrations.
            if not preparing and time.monotonic() >= next_mapping_reap:
                for mappings in observation_caches:
                    mappings.reap_retired()
                next_mapping_reap = time.monotonic() + 1.0
            # Observation cleanup may run during GPU execution. Do not
            # advance the action cleanup deadline until its own safe idle
            # boundary is actually reached.
            if not staged and not active and not delivering and time.monotonic() >= next_action_mapping_reap:
                action_mappings.reap_retired()
                for mappings in delivery_caches:
                    mappings.reap_retired()
                next_action_mapping_reap = time.monotonic() + 1.0
            if not staged:
                if grouped_keys:
                    used = {key for mapping in references.values() for key in mapping.values()}
                    retire = not grouped_keys.issubset(used)
                    grouped_keys.clear()
                    if retire:
                        while retire_wave(wait=True):
                            pass
                        close_primary_lease()
                        collect_unused()
                        identities_dirty = True
                        streams_need_weight_fence = True
                if deferred_collection and not active and not delivering:
                    collect_unused()
                    identities_dirty = True

            # Prepare the next compatible cohort while the previous GPU
            # work is still executing. Never wait for all execution lanes
            # to free before beginning host preparation.
            queued_requests,queued_agents=work_population()
            if staged and not (carried_item is not None and independent_control(carried_item)) and (
                           capture_waiting or carried_item is not None
                           or queued_requests>=64 or queued_agents>=wave_target
                           or (overflow and (work or
                               not preparation_available()))):
                if can_admit and not capture_waiting:
                    capture_waiting=dispatch_once()
                wait_dispatch(capture_waiting)
                continue
            try:
                if carried_item is None:
                    first = take_pending(timeout=0.0 if staged else
                                         (0.0 if os.name == "nt" else 0.0001) if active or delivering else
                                         0.002 if primary_lease.guard is not None else 5)
                else:
                    first,carried_item = carried_item,None
            except queue.Empty:
                if staged:
                    if can_admit and not capture_waiting:
                        capture_waiting=dispatch_once()
                    wait_dispatch(capture_waiting)
                    continue
                retire_wave()
                if active and os.name == "nt":
                    poll_timer.pause()
                if not active and primary_lease.guard is not None:
                    close_primary_lease()
                if not active and not delivering:
                    if deferred_collection:
                        collect_unused()
                        identities_dirty = True
                    graph_cache.finish_timings()
                    publish_statistics(time.monotonic())
                continue
            if staged and first[1][0]!="infer" and not independent_control(first):
                carried_item=first
                if can_admit:
                    dispatch_once()
                continue
            # A policy bind, retirement or snapshot replacement cannot
            # change model storage until all earlier actions are delivered.
            command=first[1][0]
            mutates=command!="infer" and not independent_control(first)
            if mutates:
                fence_started=time.perf_counter()
                while retire_wave(wait=True):
                    pass
                add_stage(policy_fence_wait_wall_seconds=time.perf_counter()-fence_started,
                          policy_fence_wait_count=1)
                close_primary_lease()
                graph_cache.finish_timings()
                identities_dirty = True
                streams_need_weight_fence = True
            elif command=="infer" and identities_dirty:
                refresh_batch_identities()
                identities_dirty = False
            items = [first]
            first_key = first[1][1] if first[1][0]=="infer" else None
            wave_agents = len(first[1][2]) if first_key is not None else 0
            # Only the single-credit borrower needs a per-policy stop
            # threshold. Dedicated owners admit a bounded population
            # across all keys and split it into batches in queue_cohorts.
            cohort_agents = ({batch_identities.get(first_key,first_key):wave_agents}
                             if overflow and first_key is not None else {})
            largest_cohort = wave_agents
            # Gather across independently identified policies. Do not stop
            # merely because the first policy is sparse. An idle GPU drains
            # the ready queue immediately; a busy GPU can gather during the
            # measured completion interval of prior work. Bound the total
            # wave and latency, not the number of agents in the simulation.
            # Do not delay a few agents just because one other lane has
            # work in flight. Only coalesce briefly while the device has
            # at least one outstanding wave per lane.
            # Gather only while previous work can overlap the wait. A
            # short batch arriving at an idle owner still launches promptly.
            # A full compatible cohort needs no additional gather delay.
            # There is a free execution credit here. Any explicit gather
            # sleep would leave that lane idle, even if a different lane
            # is executing. Consume only already-ready requests; when
            # all credits are busy their completion wait already batches.
            while (first_key is not None and queued_requests+len(items)<64
                    and queued_agents+wave_agents<wave_target
                    and (not overflow or largest_cohort<target_agents)):
                try:
                    item = take_pending()
                    if item[1][0]!="infer":
                        carried_item = item
                        break
                    items.append(item)
                    rows = len(item[1][2])
                    wave_agents += rows
                    if overflow:
                        identity = batch_identities.get(item[1][1],item[1][1])
                        cohort_agents[identity] = cohort_agents.get(identity,0)+rows
                        largest_cohort = max(largest_cohort,cohort_agents[identity])
                    # take_pending is nonblocking. Avoid a separate
                    # queue-lock acquisition for every admitted cohort.
                except queue.Empty:
                    break

            grouped = {}
            queue_wait_seconds=0.0
            queue_wait_samples=0
            for owner, message, result in items:
                command = message[0]
                control_started = time.perf_counter() if command!="infer" else None
                try:
                    if command=="infer" and isinstance(result,AsyncReply):
                        queue_wait_seconds+=time.perf_counter()-result.queued_at
                        queue_wait_samples+=1
                    if command == "infer":
                        _, key, steps, ids = message
                        if references.get(owner, {}).get(key[1]) != key or key not in policies:
                            raise RuntimeError("Inference request does not own that exact policy version.")
                        if len(steps) != len(ids) or not len(steps):
                            raise RuntimeError("Invalid shared inference batch.")
                        if windows_mapping_pool is not None:
                            from bees_arena_shared_actions import MappedLocalDecisions, NAME
                            names = {target[0] for target in getattr(steps,"_bees_shared_action_targets",())}
                            names.update(target[0] for target in getattr(steps,"_bees_early_action_targets",()))
                            if isinstance(steps,MappedLocalDecisions):
                                names.update(source[0] for source in steps.sources)
                            if any(not isinstance(name,str) or NAME.fullmatch(name) is None
                                   or mapping_owners.get(name,owner) is not owner for name in names):
                                raise RuntimeError("Invalid shared mapping owner.")
                            mapping_owners.update((name,owner) for name in names)
                        grouped.setdefault(key, []).append((steps, ids, result))
                        grouped_keys.add(key)
                    elif command == "snapshot-ready":
                        _, identity, status, payload, error, seconds = message
                        waiters = snapshot_waiters.pop(identity, ())
                        total_snapshot_fetch_seconds += seconds
                        if status == "ready" and error is None:
                            total_snapshot_fetches += 1
                        if not overflow and status == "ready" and error is None and payload is not None:
                            prefetched_snapshots[identity] = payload
                            prefetched_snapshots.move_to_end(identity)
                            while len(prefetched_snapshots) > 8:
                                prefetched_snapshots.popitem(last=False)
                        for waiting_owner, binding, waiting_result in waiters:
                            if binding[0] == "prefetch":
                                # A newer central snapshot can supersede the
                                # requested version. Activation still checks
                                # its exact generation before binding.
                                respond(waiting_result, {"status": (
                                    "ready" if status == "ready" and error is None
                                    and payload is not None
                                    and payload.get("_bees_wire_version") == binding[1][2]
                                    else "retry")})
                            elif error is not None:
                                respond(waiting_result, error=error)
                            elif status != "ready":
                                respond(waiting_result, {"status": status})
                            else:
                                # Only the GPU owner may instantiate/load a
                                # model. Every waiter still checks its exact
                                # version and optional transport digest.
                                items.append((waiting_owner, (
                                    "bind-ready", binding, payload,
                                ), waiting_result))
                        continue
                    if command == "prefetch":
                        _, generation, broker_address = message
                        session_id, behavior, version = generation
                        if overflow or not broker_allowed(broker_address):
                            raise RuntimeError("Policy prefetch requires the owner's pinned private broker.")
                        identity = (tuple(broker_address), session_id, behavior)
                        cached = prefetched_snapshots.get(identity)
                        if (any(key[:3] == generation for key in policies)
                                or (cached is not None and cached.get("_bees_wire_version") == version)):
                            respond(result, {"status": "ready"})
                            continue
                        if identity in snapshot_waiters:
                            snapshot_waiters[identity].append((owner, message, result))
                            continue
                        try:
                            snapshot_jobs.put_nowait(identity)
                        except queue.Full:
                            respond(result, {"status": "retry"})
                            continue
                        snapshot_waiters[identity] = [(owner, message, result)]
                        continue
                    if command == "stats":
                        respond(result, statistics(time.monotonic()))
                        continue
                    if command == "retire-mapping":
                        if windows_mapping_pool is None:
                            raise RuntimeError("Explicit mapping retirement is Windows-only.")
                        _,name = message
                        windows_mapping_pool.retire(name)
                        mapping_owners.pop(name,None)
                        respond(result)
                        continue
                    if command == "disconnect":
                        if windows_mapping_pool is not None:
                            for name,source in tuple(mapping_owners.items()):
                                if source is owner:
                                    windows_mapping_pool.retire(name)
                                    del mapping_owners[name]
                        if references.pop(owner, None) is not None:
                            collect_unused()
                        respond(result)
                        continue
                    if command in ("register", "bind", "bind-ready"):
                        binding = command != "register"
                        fetched = command == "bind-ready"
                        if fetched:
                            _, message, payload = message
                        if binding:
                            _, generation, spec, options, seed, broker_address, digest = message
                            session_id, behavior, version = generation
                            if not broker_allowed(broker_address):
                                raise RuntimeError("Shared inference rejected a broker outside its pinned endpoint.")
                            cached = next((key for key in policies
                                           if key[:3] == generation and
                                           (digest is None or digest == key[3])), None)
                            if cached is not None:
                                references.setdefault(owner, {})[behavior] = cached
                                collect_unused()
                                total_snapshot_reuses += 1
                                respond(result, {"status": "ready", "key": cached,
                                                 **metadata[cached]})
                                continue
                            # The secondary may be busy; avoid even fetching
                            # the snapshot when the learner has priority.
                            if overflow:
                                with try_overflow_gpu() as admitted:
                                    if not admitted:
                                        total_refusals += 1
                                        respond(result, {"status": "retry"})
                                        continue
                            if remote_group and digest is not None:
                                alias = next((key for key, policy in policies.items()
                                              if key[0] == session_id and key[3] == digest
                                              and key[1].partition("?")[0] == behavior.partition("?")[0]
                                              and _structured_graph_eligible(policy)
                                              and wan._behavior_spec_signature(policy.behavior_spec)
                                                  == wan._behavior_spec_signature(spec)), None)
                                if alias is not None:
                                    key = (*generation, digest)
                                    policies[key] = policies[alias]
                                    metadata[key] = dict(metadata[alias])
                                    identities_dirty=True
                                    references.setdefault(owner, {})[behavior] = key
                                    collect_unused()
                                    total_snapshot_reuses += 1
                                    respond(result, {"status": "ready", "key": key, **metadata[key]})
                                    continue
                            if not fetched and not overflow:
                                identity = (tuple(broker_address), session_id, behavior)
                                prefetched = prefetched_snapshots.get(identity)
                                if prefetched is not None and prefetched.get("_bees_wire_version") == version:
                                    payload = prefetched
                                    fetched = True
                                    prefetched_snapshots.move_to_end(identity)
                                    total_snapshot_reuses += 1
                            if not fetched:
                                identity = (tuple(broker_address), session_id, behavior)
                                if identity in snapshot_waiters:
                                    snapshot_waiters[identity].append((owner, message, result))
                                else:
                                    try:
                                        snapshot_jobs.put_nowait(identity)
                                    except queue.Full:
                                        respond(result, {"status": "retry"})
                                        continue
                                    snapshot_waiters[identity] = [(owner, message, result)]
                                # Do not answer until the result is processed.
                                # The caller stays at its normal policy boundary
                                # without repeated requests or holding the GPU.
                                continue
                            if (payload is None or payload.get("_bees_wire_version") != version or
                                    (digest is not None and payload.get("_bees_wire_sha256") != digest)):
                                respond(result, {"status": "retry"})
                                continue
                            key = (*generation, payload["_bees_wire_sha256"])
                            if payload.get("kind") == "frozen_onnx" and (
                                    overflow or payload.get("provider") in (None, "CPUExecutionProvider")):
                                respond(result, {"status": "cpu-only"})
                                continue
                            # Exact weight identity, spec and network settings
                            # already define a legal shared structured cohort.
                            # Retain one installed actor for matching roles;
                            # graph addresses need not change with role names.
                            identity=payload.get("_bees_inference_identity")
                            if payload.get("kind")=="torch" and identity and key not in policies:
                                from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers
                                settings=options.behaviors[BehaviorIdentifiers.from_name_behavior_id(behavior).brain_name]
                                alias=next((other for other,model in policies.items()
                                    if other[0]==session_id
                                    and other[1].partition("?")[0]==behavior.partition("?")[0]
                                    and metadata[other].get("inference_identity")==identity
                                    and metadata[other].get("step")==int(payload["step"])
                                    and not getattr(settings.hyperparameters,"shared_critic",False)
                                    and _structured_graph_eligible(model)
                                    and model.network_settings==settings.network_settings
                                    and wan._behavior_spec_signature(model.behavior_spec)==wan._behavior_spec_signature(spec)),None)
                                if alias is not None:
                                    policies[key]=policies[alias]
                                    metadata[key]=dict(metadata[alias])
                                    identities_dirty=True
                                    total_snapshot_reuses+=1
                        else:
                            _, key, spec, options, seed, payload = message
                        if key not in policies:
                            with try_overflow_gpu() as admitted:
                                if not admitted:
                                    total_refusals += 1
                                    respond(result, {"status": "retry"} if binding else False)
                                    continue
                                try:
                                    options.torch_settings.device = "cuda"
                                    if not configured:
                                        set_torch_config(options.torch_settings)
                                        torch.set_default_device("cuda")
                                        configured = True
                                    kind = payload.get("kind", "torch")
                                    if kind not in ("torch", "frozen_onnx"):
                                        raise RuntimeError("Unsupported inference policy kind.")
                                    policy = take_spare(key, spec, options) if kind == "torch" else None
                                    previous_storage = None
                                    if (graph_cache is not None and policy is not None
                                            and _structured_graph_eligible(policy)
                                            and any(k[0]==id(policy) for k in graph_cache.entries)):
                                        previous_storage = graph_cache.storage_signature(policy)
                                    if policy is None:
                                        policy = _build_template_policy(key[1], spec, options, seed)
                                    else:
                                        total_model_reuses += 1
                                    if policy.use_recurrent:
                                        raise RuntimeError("Shared local inference requires feed-forward policies.")
                                    if payload.get("kind") == "frozen_onnx":
                                        from bees_continual_historical import _build_frozen_onnx_policy
                                        model = payload["model_bytes"]
                                        sha = payload["model_sha256"]
                                        if hashlib.sha256(model).hexdigest() != sha:
                                            raise RuntimeError("Shared frozen opponent model identity differs.")
                                        model_path = directory / (sha + ".onnx")
                                        model_path.write_bytes(model)
                                        try:
                                            policy = _build_frozen_onnx_policy(policy, model_path, payload["provider"])
                                        finally:
                                            model_path.unlink(missing_ok=True)
                                    else:
                                        try:
                                            policy.load_weights(payload["weights"])
                                            policy.set_step(payload["step"])
                                        except Exception:
                                            if graph_cache is not None:
                                                graph_cache.discard(policy)
                                            raise
                                        if graph_cache is not None and previous_storage is not None:
                                            if previous_storage==graph_cache.storage_signature(policy):
                                                graph_cache.snapshot_reuses += 1
                                            else:
                                                graph_cache.discard(policy)
                                    policies[key] = policy
                                    metadata[key] = {"kind": payload.get("kind", "torch"),
                                                     "step": int(payload.get("step", 0)),
                                                     "inference_identity": payload.get("_bees_inference_identity") if binding else None}
                                    total_loads += 1
                                    if shared_primary:
                                        publish_statistics(time.monotonic(), memory_changed=True)
                                except torch.cuda.OutOfMemoryError:
                                    if not overflow:
                                        raise
                                    total_refusals += 1
                                    torch.cuda.empty_cache()
                                    respond(result, {"status": "retry"} if binding else False)
                                    continue
                        references.setdefault(owner, {})[key[1]] = key
                        collect_unused()
                        respond(result, {"status": "ready", "key": key, **metadata[key]}
                                if binding else True)
                    elif command == "unregister":
                        _, behavior = message
                        references.get(owner, {}).pop(behavior, None)
                        collect_unused()
                        respond(result)
                    else:
                        raise RuntimeError("Unknown local inference operation.")
                except Exception as exc:
                    respond(result, error=exc)
                finally:
                    if control_started is not None:
                        add_stage(control_dispatch_wall_seconds=time.perf_counter()-control_started,
                                  control_dispatch_calls=1)

            if queue_wait_samples:
                add_stage(request_queue_wait_wall_seconds=queue_wait_seconds,
                          async_request_samples=queue_wait_samples)
            # Keep exact per-role/version authorization. Use a stable
            # installed representative for identical weights, even when
            # request arrival order changes or only one role has decisions.
            # Otherwise each role captures the same graph shapes separately.
            execution = {}
            for key,group in grouped.items():
                execution.setdefault(representatives.get(key,key),[]).extend(group)

            # Retain execution representatives as well as the authorized
            # request keys until every associated device operation retires.
            grouped_keys.update(execution)
            queue_cohorts(execution)
            # The next dispatcher pass admits already queued compatible
            # requests before freezing host plans. Do not freeze this wave
            # here and then immediately repeat the dispatch scan. The
            # existing work bounds still force preparation at capacity;
            # when the input queue is empty, preparation starts at once.
            now = time.monotonic()
            publish_statistics(now,memory_changed=shared_primary or overflow)
            if now - window_start >= 30:
                print(f"[Bees local inference] window={now-window_start:.2f}s "
                      f"batches={batches} requests={requests} agents={agents} "
                      f"mean_batch={agents/max(1,batches):.2f} "
                      f"requests_per_batch={requests/max(1,batches):.2f} "
                      f"forward_seconds={inference_seconds:.3f} "
                      f"graph_captures={graph_cache.captures if graph_cache else 0} "
                      f"graph_replays={graph_cache.replays if graph_cache else 0} "
                      f"graph_eager={graph_cache.eager if graph_cache else 0} "
                      f"graph_failures={graph_cache.failures if graph_cache else 0}", flush=True)
                window_start = now
                batches = requests = agents = 0
                inference_seconds = 0.0
    finally:
        try:
            prepare_executor.shutdown(wait=True)
            while retire_wave(wait=True):
                pass
            close_primary_lease()
        finally:
            try:
                if delivery_executor is not None:
                    delivery_executor.shutdown(wait=True)
                for mappings in delivery_caches:
                    mappings.close()
                for mappings in observation_caches:
                    mappings.close()
                if windows_slot_mappings is not None:
                    for slot in range(len(windows_slot_mappings)):
                        close_slot_mappings(slot)
                    windows_mapping_pool.close()
                action_mappings.close()
            finally:
                poll_timer.close()
                listener.close()
    return 0


class _RolloutStageProfiler:
    """Optional, bounded per-stage diagnostics for WAN rollout actors."""

    REPORT_INTERVAL_SECONDS = 30.0
    STAGES = (
        "unity_get_steps", "unity_wait_first", "policy_inference",
        "policy_inference_prepare", "policy_forward", "policy_inference_async_latency",
        "historical_policy_inference",
        "action_prepare_dispatch_worker", "upload_only_collector_wait",
        "sampled_upload_blocked_ready_worker_wait", "sampled_inference_pending_worker_wait",
        "trajectory_processing", "trajectory_collection",
        "rollout_early_submission", "rollout_step_remap",
        "upload_queue_wait", "upload_encode", "upload_http",
        "upload_broker_body_read", "upload_broker_decode",
        "upload_broker_submit", "upload_broker_queue", "upload_http_remainder",
        "upload_connection_created",
    )

    def __init__(self, enabled: bool = True) -> None:
        self.enabled = bool(enabled)
        self._lock = threading.Lock()
        self._window_start = time.monotonic()
        self._window = {key: [0.0, 0, 0.0] for key in self.STAGES}
        self._latest: Dict[str, object] = {}
        self._batch_count = self._batch_agents = self._batch_max = 0
        self._upload_payloads = self._upload_bytes = self._upload_max_bytes = 0
        self._process = None
        self._psutil = None
        if self.enabled and os.environ.get("BEES_DIAGNOSTICS_CPU", "1") != "0":
            try:
                import psutil

                self._psutil = psutil
                self._process = psutil.Process(os.getpid())
                self._process.cpu_percent(interval=None)
                psutil.cpu_percent(interval=None)
                psutil.cpu_times_percent(interval=None)
            except (ImportError, OSError):
                pass

    def observe(self, stage: str, elapsed: float) -> None:
        if not self.enabled or stage not in self._window:
            return
        with self._lock:
            record = self._window[stage]
            duration = max(0.0, float(elapsed))
            record[0] += duration
            record[1] += 1
            record[2] = max(record[2], duration)

    def observe_inference_batch(self, agents: int) -> None:
        if not self.enabled:
            return
        with self._lock:
            self._batch_count += 1
            self._batch_agents += agents
            self._batch_max = max(self._batch_max, agents)

    def observe_upload_payload(self, compressed_bytes: int) -> None:
        if not self.enabled:
            return
        with self._lock:
            self._upload_payloads += 1
            self._upload_bytes += compressed_bytes
            self._upload_max_bytes = max(self._upload_max_bytes, compressed_bytes)

    def snapshot(self) -> Dict[str, object]:
        if not self.enabled:
            return {}
        with self._lock:
            return dict(self._latest)

    def maybe_report(self, *, force: bool = False) -> None:
        if not self.enabled:
            return
        now = time.monotonic()
        with self._lock:
            elapsed = now - self._window_start
            if not force and elapsed < self.REPORT_INTERVAL_SECONDS:
                return
            if elapsed <= 0:
                return
            window = self._window
            self._window = {key: [0.0, 0, 0.0] for key in self.STAGES}
            self._window_start = now
            count, agents, maximum = self._batch_count, self._batch_agents, self._batch_max
            self._batch_count = self._batch_agents = self._batch_max = 0
            payload_count, payload_bytes, payload_max = (
                self._upload_payloads, self._upload_bytes, self._upload_max_bytes
            )
            self._upload_payloads = self._upload_bytes = self._upload_max_bytes = 0
            details: Dict[str, object] = {
                "window_seconds": round(elapsed, 2),
                "inference_batches_count": count,
                "inference_agents_total": agents,
                "inference_batch_max_agents": maximum,
                "inference_batch_mean_agents": round(agents / count, 2) if count else 0.0,
                "upload_payloads_count": payload_count,
                "upload_compressed_bytes_total": payload_bytes,
                "upload_compressed_bytes_max": payload_max,
            }
            parts = [
                f"window={elapsed:.1f}s",
                f"inference_agents={agents}/{count} mean={agents / count if count else 0:.2f} max={maximum}",
                f"upload_compressed_bytes={payload_bytes}/{payload_count} max={payload_max}",
            ]
            for stage, (seconds, stage_count, stage_maximum) in window.items():
                details[stage + "_seconds"] = round(seconds, 4)
                details[stage + "_count"] = stage_count
                details[stage + "_max_ms"] = round(1000.0 * stage_maximum, 2)
                parts.append(
                    f"{stage}={seconds:.3f}s/{stage_count} "
                    f"max={stage_maximum * 1000.0:.1f}ms"
                )
        # These values are emitted by the actor as well as in its metrics file.
        # A supervisor still executing an older release cannot forward new keys.
        if self._psutil is not None and self._process is not None:
            try:
                memory = self._process.memory_info()
                details["actor_rss_mib"] = round(memory.rss / MIB_BYTES, 1)
                details["actor_threads"] = self._process.num_threads()
                details["actor_cpu_percent"] = round(self._process.cpu_percent(interval=None), 1)
                details["host_cpu_percent"] = round(self._psutil.cpu_percent(interval=None), 1)
                times = self._psutil.cpu_times_percent(interval=None)
                details["host_cpu_steal_percent"] = round(float(getattr(times, "steal", 0.0)), 2)
                details["host_cpu_iowait_percent"] = round(float(getattr(times, "iowait", 0.0)), 2)
                parts.extend(f"{key}={details[key]}" for key in (
                    "actor_rss_mib", "actor_threads", "actor_cpu_percent",
                    "host_cpu_percent", "host_cpu_steal_percent",
                    "host_cpu_iowait_percent",
                ))
            except (OSError, ValueError, AttributeError):
                pass
        if os.environ.get("BEES_DIAGNOSTICS_CPU", "1") != "0" and hasattr(os, "getloadavg"):
            try:
                details["host_load_1m"] = round(os.getloadavg()[0], 2)
                parts.append(f"host_load_1m={details['host_load_1m']}")
            except OSError:
                pass
        with self._lock:
            self._latest = details
        print("[Bees WAN profile] " + " ".join(parts), flush=True)


def _actor_builds_root(env_path: Path) -> Optional[Path]:
    """Return the managed build store that owns this Unity executable."""
    try:
        build_dir = env_path.expanduser().resolve().parent
        builds_root = build_dir.parent.resolve()
    except OSError:
        return None
    return builds_root if builds_root.name == "builds" else None


def _actor_unity_process_matches(
    pid: int,
    *,
    builds_root: Path,
    local_base_port: int,
    port_count: int = MAX_LOCAL_UNITY_ENVS,
) -> bool:
    """Identify only this worker's managed Unity environments by executable path and port."""
    if pid <= 0 or pid == os.getpid() or os.name == "nt":
        return False
    proc_root = Path("/proc") / str(pid)
    try:
        raw = (proc_root / "cmdline").read_bytes()
    except OSError:
        return False
    argv = [
        os.fsdecode(value)
        for value in raw.split(b"\0")
        if value
    ]
    if not argv:
        return False
    try:
        executable = Path(argv[0]).expanduser().resolve()
        executable.relative_to(builds_root)
    except (OSError, ValueError):
        return False

    try:
        port_index = argv.index("--mlagents-port") + 1
        port = int(argv[port_index])
    except (ValueError, IndexError):
        return False
    return local_base_port <= port < local_base_port + max(1, int(port_count))


def _matching_actor_unity_pids(
    env_path: Path,
    local_base_port: int,
    *,
    port_count: int = MAX_LOCAL_UNITY_ENVS,
) -> List[int]:
    """Find detached Unity players owned by this worker's reserved ML-Agents port range."""
    if os.name == "nt":
        return []
    builds_root = _actor_builds_root(env_path)
    proc_root = Path("/proc")
    if builds_root is None or not proc_root.is_dir():
        return []

    result: List[int] = []
    try:
        entries = tuple(proc_root.iterdir())
    except OSError:
        return []
    for entry in entries:
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if _actor_unity_process_matches(
            pid,
            builds_root=builds_root,
            local_base_port=local_base_port,
            port_count=port_count,
        ):
            result.append(pid)
    return result


def _terminate_detached_actor_unity(
    env_path: Path,
    local_base_port: int,
    *,
    reason: str,
    port_count: int = MAX_LOCAL_UNITY_ENVS,
) -> int:
    """Stop Unity players that escaped their ML-Agents Python environment worker.

    ML-Agents launches Unity with start_new_session=True on POSIX, so Unity is not in the
    actor's process group. If an environment-worker Python process dies before calling
    UnityEnvironment.close(), process-group cleanup cannot reach the detached Unity player.
    """
    if os.name == "nt":
        return 0
    builds_root = _actor_builds_root(env_path)
    if builds_root is None:
        return 0

    pids = _matching_actor_unity_pids(
        env_path,
        local_base_port,
        port_count=port_count,
    )
    if not pids:
        return 0

    for pid in pids:
        # Revalidate immediately before signalling to avoid acting on a reused PID.
        if not _actor_unity_process_matches(
            pid,
            builds_root=builds_root,
            local_base_port=local_base_port,
            port_count=port_count,
        ):
            continue
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except OSError:
            pass

    deadline = time.monotonic() + DETACHED_UNITY_SHUTDOWN_SECONDS
    remaining = set(pids)
    while remaining and time.monotonic() < deadline:
        for pid in tuple(remaining):
            if not _actor_unity_process_matches(
                pid,
                builds_root=builds_root,
                local_base_port=local_base_port,
                port_count=port_count,
            ):
                remaining.discard(pid)
        if remaining:
            time.sleep(0.05)

    for pid in tuple(remaining):
        if not _actor_unity_process_matches(
            pid,
            builds_root=builds_root,
            local_base_port=local_base_port,
            port_count=port_count,
        ):
            remaining.discard(pid)
            continue
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            remaining.discard(pid)
        except OSError:
            pass

    if pids:
        print(
            "[Bees WAN actor] cleaned up detached Unity environment process(es) "
            + ",".join(str(pid) for pid in pids)
            + f" ({reason}).",
            flush=True,
        )
    return len(pids)


def _resolve_actor_seed(
    base_seed: int,
    *,
    session_id: str,
    worker_offset: int,
    env_count: int,
) -> int:
    """Resolve ML-Agents' -1 seed sentinel and keep all Unity worker seeds int32-safe."""
    if env_count <= 0:
        raise ValueError("WAN actor environment count must be positive")
    if worker_offset < 0:
        raise ValueError("WAN actor worker offset must not be negative")
    if base_seed == -1:
        # ML-Agents normally replaces -1 with a random 0..9999 run seed in run_cli().
        # Remote actors receive the pre-resolution RunOptions instead, so derive a stable
        # per-session equivalent that survives actor reconnects.
        digest = hashlib.sha256(session_id.encode("utf-8")).digest()
        base_seed = int.from_bytes(digest[:4], "big") % 10_000
    elif base_seed < 0:
        raise ValueError(f"WAN actor received invalid ML-Agents seed {base_seed}")

    # create_environment_factory() adds each local worker_id to this value and serializes
    # the result through an int32 protobuf field. Preserve headroom for every local worker.
    max_actor_seed = MAX_UNITY_SEED - (env_count - 1)
    return (int(base_seed) + int(worker_offset)) % (max_actor_seed + 1)


def _trajectory_step_count(trajectories: Sequence[Any]) -> int:
    total = 0
    for trajectory in trajectories:
        steps = getattr(trajectory, "steps", None)
        if steps is None:
            continue
        try:
            total += len(steps)
        except TypeError:
            continue
    return total


class BrokerUnavailable(RuntimeError):
    pass


class BrokerSessionChanged(RuntimeError):
    pass


class BrokerStaleActor(RuntimeError):
    pass


class BrokerClaimRequired(RuntimeError):
    pass


class BrokerActorSlotChanged(RuntimeError):
    pass


class BrokerBackpressure(RuntimeError):
    pass


@contextmanager
def _policy_cache_lock(directory,timeout,*,poll_interval=0.025):
    """One downloader per job-local cache, released by the OS on process exit."""
    path = directory / "download.lock"
    with path.open("a+b") as handle:
        if handle.tell()==0:
            handle.write(b"\0")
            handle.flush()
        deadline = time.monotonic()+timeout
        if os.name=="nt":
            import msvcrt
            def acquire():
                handle.seek(0)
                msvcrt.locking(handle.fileno(),msvcrt.LK_NBLCK,1)
            def release():
                handle.seek(0)
                msvcrt.locking(handle.fileno(),msvcrt.LK_UNLCK,1)
        else:
            import fcntl
            def acquire():
                fcntl.flock(handle.fileno(),fcntl.LOCK_EX|fcntl.LOCK_NB)
            def release():
                fcntl.flock(handle.fileno(),fcntl.LOCK_UN)
        while True:
            try:
                acquire()
                break
            except OSError:
                remaining = deadline-time.monotonic()
                if remaining<=0:
                    raise BrokerUnavailable("Waiting for the machine's policy download.")
                time.sleep(min(poll_interval,remaining))
        try:
            yield
        finally:
            release()


class _PrivateBrokerRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        # The managed learner address is pinned, including its credentials.
        # Never forward an authenticated request to a different endpoint.
        return None


class BrokerClient:
    def __init__(self, host: str, port: int, token: str, timeout: float = 30.0):
        self.base = f"http://{host}:{port}"
        self._host = host
        self._port = port
        self._opener = None
        if os.environ.get("BEES_HUB_REMOTE_LEASE") == "1":
            self._opener = urllib.request.build_opener(
                urllib.request.ProxyHandler({}), _PrivateBrokerRedirect())
        # Every uploader thread owns its own persistent connection. State/control
        # long polls use their independent urllib connections.
        self._upload_connections = threading.local()
        self._raw_trajectory_upload = False
        self._local_shared_trajectory_upload = False
        self._local_shared_slab_upload = False
        self._collector_shared_storage = None
        self._local_scatter_mailbox = False
        self._local_numeric_publication = False
        self._network_numeric_publication = False
        self._network_direct_receive = False
        self._network_upload_credits = False
        self._network_codecs = ()
        cache = os.environ.get("BEES_REMOTE_POLICY_CACHE")
        self._policy_cache = Path(cache) if cache else None
        tuning = os.environ.get("BEES_REMOTE_UPLOAD_TUNING")
        self._upload_tuning = Path(tuning) if tuning else None
        self._local_segmented_group_actions = False
        self._adaptive_trajectory_upload = False
        self._upload_receipts_enabled = False
        self._prepared_poca_behaviors = frozenset()
        self._external_trajectory_buffers = False
        self._typed_trajectory_actions = False
        self._indexed_group_actions = False
        self._typed_trajectory_observations = False
        self._typed_trajectory_observation_fields = False
        self._native_block_trajectory_observations = False
        self._native_block_observation_metadata = False
        self._aligned_trajectory_buffers = False
        self._demand_admission = False
        self._admission_pressure = False
        self._admission_lock = threading.Lock()
        self._upload_sequence = 0
        self._encoding_session = None
        self._network_encoding = None
        self._encoding_lock = threading.Lock()
        self._encoding_totals = {"raw_upload_requests_total":0,
                                 "network_numeric_upload_requests_total":0,
                                 "network_pickle_upload_requests_total":0,
                                 **{"upload_codec_"+codec+"_"+field+"_total":0
                                    for codec in ("raw","zlib","lz4","zstd1","zstd5")
                                    for field in ("requests","wire_bytes")},
                                 "compressed_upload_requests_total":0,
                                 "local_shared_upload_requests_total":0,
                                 "local_shared_upload_bytes_total":0,
                                 "local_scatter_upload_requests_total":0,
                                 "local_mailbox_upload_requests_total":0,
                                 "local_numeric_upload_requests_total":0,
                                 "local_segmented_group_upload_requests_total":0,
                                 "local_slab_upload_requests_total":0,
                                 "upload_serialized_bytes_total":0,
                                 "upload_wire_bytes_total":0,
                                 "upload_admission_checks_total":0,
                                 "upload_admission_deferrals_total":0}
        self.token = token
        self.timeout = timeout
        self._traffic_enabled = os.environ.get("BEES_DIAGNOSTICS_NETWORK", "1") != "0"
        self._traffic_lock = threading.Lock()
        self._traffic_run_id = os.environ.get(TRAINING_RUN_ID_ENV, "").strip()
        throughput_path = os.environ.get(THROUGHPUT_METRICS_ENV, "").strip()
        self._traffic_state_path = None
        if throughput_path and self._traffic_run_id and self._traffic_enabled:
            metrics_path = Path(throughput_path).expanduser().resolve()
            # Local collector reports are siblings in the learner's artifact
            # root. A single shared counter file mixes their independent
            # HTTP clients, and restarting one collector inherits another's
            # traffic. Keep the original filename for isolated WAN actors.
            state_name = (metrics_path.stem + "-network-traffic.json"
                          if os.environ.get("BEES_LOCAL_TRAJECTORY_UPLOAD") == "1"
                          else NETWORK_TRAFFIC_STATE_FILE)
            self._traffic_state_path = metrics_path.with_name(state_name)
        self._traffic_sent_bytes = 0
        self._traffic_received_bytes = 0
        self._traffic_last_sample_time = time.monotonic()
        self._traffic_last_sample_bytes = 0
        self._traffic_mib_per_s = 0.0
        self._load_traffic_state()

    def _load_traffic_state(self) -> None:
        path = self._traffic_state_path
        if path is None or not path.is_file():
            return
        try:
            payload = json.loads(path.read_text(encoding="utf-8"))
            if not isinstance(payload, Mapping) or payload.get("run_id") != self._traffic_run_id:
                return
            sent = int(payload.get("sent_bytes_total", 0))
            received = int(payload.get("received_bytes_total", 0))
            if sent < 0 or received < 0:
                return
        except (OSError, ValueError, TypeError, json.JSONDecodeError):
            return
        self._traffic_sent_bytes = sent
        self._traffic_received_bytes = received
        self._traffic_last_sample_bytes = sent + received

    def _persist_traffic_state_locked(self) -> None:
        path = self._traffic_state_path
        if path is None:
            return
        try:
            atomic_write_text(
                path,
                json.dumps(
                    {
                        "run_id": self._traffic_run_id,
                        "sent_bytes_total": self._traffic_sent_bytes,
                        "received_bytes_total": self._traffic_received_bytes,
                    },
                    sort_keys=True,
                )
                + "\n",
                encoding="utf-8",
            )
        except OSError:
            return

    def _record_traffic(self, *, sent: int = 0, received: int = 0) -> None:
        if not self._traffic_enabled:
            return
        with self._traffic_lock:
            self._traffic_sent_bytes += max(0, int(sent))
            self._traffic_received_bytes += max(0, int(received))

    def traffic_snapshot(self) -> Mapping[str, object]:
        if not self._traffic_enabled:
            return {}
        now = time.monotonic()
        with self._traffic_lock:
            total = self._traffic_sent_bytes + self._traffic_received_bytes
            elapsed = now - self._traffic_last_sample_time
            if elapsed >= 0.5:
                delta = max(0, total - self._traffic_last_sample_bytes)
                self._traffic_mib_per_s = delta / elapsed / MIB_BYTES
                self._traffic_last_sample_time = now
                self._traffic_last_sample_bytes = total
            self._persist_traffic_state_locked()
            return {
                "network_sent_bytes_total": self._traffic_sent_bytes,
                "network_received_bytes_total": self._traffic_received_bytes,
                "network_mib_per_s": self._traffic_mib_per_s,
            }

    def _close_upload_connection(self) -> None:
        connection = getattr(self._upload_connections, "connection", None)
        self._upload_connections.connection = None
        if connection is not None:
            connection.close()
        mailbox = getattr(self._upload_connections,"experience_mailbox",None)
        self._upload_connections.experience_mailbox = None
        if mailbox is not None:
            mailbox.close()
        local = getattr(self._upload_connections,"local_socket",None)
        self._upload_connections.local_socket = None
        if local is not None:
            local.close()
        slab_fds = getattr(self._upload_connections,"slab_fds",{})
        self._upload_connections.slab_fds = {}
        for fd in slab_fds.values():
            os.close(fd)

    def close(self) -> None:
        self._upload_connections.encoded_cohort = None
        self._close_upload_connection()
        if self._collector_shared_storage is not None:
            self._collector_shared_storage.close()

    def _persistent_upload_request(
        self,
        method: str,
        path: str,
        body: Optional[bytes],
        headers: Mapping[str, str],
    ) -> Tuple[int, Mapping[str, str], bytes]:
        """Reuse one authenticated TCP stream per uploader thread.

        The tailnet forwarder is a byte-stream proxy, so persistent connections
        amortize tunnel setup. Each uploader retries only its own request.
        """
        connection = getattr(self._upload_connections, "connection", None)
        if connection is None:
            connection = http.client.HTTPConnection(
                self._host, self._port, timeout=self.timeout
            )
            self._upload_connections.connection = connection
            profiler = getattr(self, "_rollout_profiler", None)
            if profiler is not None:
                profiler.observe("upload_connection_created", 0.0)
        from bees_wan_transport import LocalTrajectoryParts
        headers = dict(headers)
        if isinstance(body,LocalTrajectoryParts):
            headers["Content-Length"] = str(len(body))
            body = body.network_chunks()
        connection.request(method, path, body=body, headers=headers)
        response = connection.getresponse()
        raw = response.read()
        status = int(response.status)
        response_headers = dict(response.getheaders())
        reason = response.reason
        will_close = response.will_close
        if will_close:
            self._close_upload_connection()
        if status >= 400:
            raise urllib.error.HTTPError(
                self.base + path, status, reason, response.headers, io.BytesIO(raw)
            )
        return status, response_headers, raw

    def _request(
        self,
        method: str,
        path: str,
        *,
        query: Optional[Mapping[str, object]] = None,
        payload: Any = None,
        encoded_upload: Optional[bytes] = None,
        raw_upload: bool = False,
        upload_codec: Optional[str] = None,
        upload_raw_size: int = 0,
        upload_steps: Optional[int] = None,
        request_timeout: Optional[float] = None,
    ) -> Tuple[int, Mapping[str, str], bytes]:
        if raw_upload and encoded_upload is None:
            raise ValueError("Raw upload requires an encoded trajectory body.")
        if encoded_upload is not None and (path != "/trajectories" or payload is not None):
            raise ValueError("Encoded body is only valid for trajectory uploads.")
        upload_stream = path in ("/trajectories", "/upload-ready")
        if query:
            encoded_query = urllib.parse.urlencode({key: str(value) for key, value in query.items()})
            path = path + ("&" if "?" in path else "?") + encoded_query
        profiler = getattr(self, "_rollout_profiler", None) if path == "/trajectories" else None
        encode_started = time.perf_counter() if profiler is not None else 0.0
        try:
            body = encoded_upload if encoded_upload is not None else (
                wan.encode_payload(payload) if payload is not None else None)
        finally:
            if profiler is not None and encoded_upload is None:
                profiler.observe("upload_encode", time.perf_counter() - encode_started)
        headers = {
            "Authorization": "Bearer " + self.token,
            "Content-Type": "application/octet-stream",
        }
        if upload_codec is not None:
            headers["X-Bees-Trajectory-Encoding"] = upload_codec
            headers["X-Bees-Trajectory-Raw-Bytes"] = str(upload_raw_size)
            headers["X-Bees-Upload-Diagnostics"] = "1"
        elif raw_upload:
            headers["X-Bees-Trajectory-Encoding"] = "raw"
        if upload_steps is not None:
            headers["X-Bees-Trajectory-Steps"] = str(upload_steps)
        if profiler is not None:
            headers["X-Bees-Upload-Diagnostics"] = "1"
            profiler.observe_upload_payload(len(body) if body is not None else 0)
        self._record_traffic(sent=len(body) if body is not None else 0)
        request_started = time.perf_counter() if profiler is not None else 0.0
        try:
            if upload_stream:
                # Admission waits use the same persistent lane as uploads.
                # No new socket/SSH channel is needed to wait for capacity.
                status, response_headers, raw = self._persistent_upload_request(
                    method, path, body, headers
                )
                self._record_traffic(received=len(raw))
                if profiler is not None:
                    # Durations from the remote broker do not require clock sync.
                    stage_headers = (
                        ("X-Bees-Upload-Body-Read-Ms", "upload_broker_body_read"),
                        ("X-Bees-Upload-Decode-Ms", "upload_broker_decode"),
                        ("X-Bees-Upload-Submit-Ms", "upload_broker_submit"),
                        ("X-Bees-Upload-Queue-Ms", "upload_broker_queue"),
                    )
                    values = {}
                    for header, stage in stage_headers:
                        raw_value = response_headers.get(header)
                        if raw_value is None:
                            break
                        try:
                            milliseconds = float(raw_value)
                        except (TypeError, ValueError):
                            break
                        if not math.isfinite(milliseconds) or milliseconds < 0:
                            break
                        values[stage] = milliseconds / 1000.0
                    if len(values) == len(stage_headers):
                        for stage, seconds in values.items():
                            profiler.observe(stage, seconds)
                        # Queue time is included in submit time; the remainder
                        # includes transport and HTTP response handling, not just
                        # raw network transfer.
                        broker_seconds = (
                            values["upload_broker_body_read"]
                            + values["upload_broker_decode"]
                            + values["upload_broker_submit"]
                        )
                        profiler.observe(
                            "upload_http_remainder",
                            max(0.0, time.perf_counter() - request_started - broker_seconds),
                        )
                return status, response_headers, raw
            request = urllib.request.Request(
                self.base + path,
                data=body,
                method=method,
                headers=headers,
            )
            open_request = (self._opener.open if self._opener is not None
                            else urllib.request.urlopen)
            with open_request(
                request, timeout=self.timeout if request_timeout is None else request_timeout,
            ) as response:
                length = response.headers.get("Content-Length")
                if length is not None and not 0<=int(length)<=wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                    raise RuntimeError("WAN broker response exceeds the protocol limit.")
                raw = response.read() if length is not None else response.read(wan.MAX_COMPRESSED_PAYLOAD_BYTES+1)
                if len(raw)>wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                    raise RuntimeError("WAN broker response exceeds the protocol limit.")
                self._record_traffic(received=len(raw))
                return int(response.status), dict(response.headers.items()), raw
        except urllib.error.HTTPError as exc:
            try:
                with exc:
                    length = exc.headers.get("Content-Length")
                    if length is not None and not 0<=int(length)<=65536:
                        raise RuntimeError("WAN broker error response exceeds the protocol limit.")
                    raw = exc.read() if length is not None else exc.read(65537)
                if len(raw)>65536:
                    raise RuntimeError("WAN broker error response exceeds the protocol limit.")
            except (TimeoutError, ConnectionError, http.client.HTTPException, OSError) as read_error:
                if upload_stream:
                    self._close_upload_connection()
                raise BrokerUnavailable(str(read_error)) from read_error
            self._record_traffic(received=len(raw))
            code = "http-error"
            message = raw.decode("utf-8", errors="replace")
            try:
                parsed = json.loads(message)
                if isinstance(parsed, Mapping):
                    code = str(parsed.get("error") or code)
                    message = str(parsed.get("message") or message)
            except json.JSONDecodeError:
                pass
            if exc.code == 409 and code == "session-changed":
                raise BrokerSessionChanged(message) from exc
            if exc.code == 409 and code == "stale-actor-state":
                raise BrokerStaleActor(message) from exc
            if exc.code == 409 and code == "actor-claim-required":
                raise BrokerClaimRequired(message) from exc
            if exc.code == 429 and code == "backpressure":
                raise BrokerBackpressure(message) from exc
            raise RuntimeError(f"WAN broker rejected {method} {path}: {exc.code} {code}: {message}") from exc
        except (urllib.error.URLError, TimeoutError, ConnectionError, http.client.HTTPException, OSError) as exc:
            if upload_stream:
                self._close_upload_connection()
            raise BrokerUnavailable(str(exc)) from exc
        finally:
            if profiler is not None:
                profiler.observe("upload_http", time.perf_counter() - request_started)

    def session(self) -> Mapping[str, Any]:
        status, _headers, body = self._request("GET", "/session")
        if status != 200:
            raise RuntimeError(f"Unexpected WAN broker session status {status}")
        value = wan.decode_payload(body)
        if not isinstance(value, Mapping):
            raise RuntimeError("WAN broker session payload is malformed")
        self._raw_trajectory_upload = (
            self._host in ("127.0.0.1", "localhost", "::1")
            and os.environ.get("BEES_LOCAL_TRAJECTORY_UPLOAD") == "1"
            and value.get("raw_trajectory_upload") is True
        )
        self._local_shared_trajectory_upload = (
            self._raw_trajectory_upload and value.get("local_shared_trajectory_upload") is True
            and bool(os.environ.get("BEES_LOCAL_UPLOAD_SOCKET"))
            and hasattr(os,"memfd_create")
        )
        with self._encoding_lock:
            if self._encoding_session != value.get("session_id"):
                self._encoding_session = value.get("session_id")
                self._network_encoding = None
        self._upload_receipts_enabled = value.get("idempotent_trajectory_upload") is True
        self._local_shared_slab_upload = (
            self._local_shared_trajectory_upload and value.get("local_shared_slab_upload") is True)
        scatter = self._local_shared_trajectory_upload and value.get("local_scatter_upload") is True
        if scatter and self._collector_shared_storage is None:
            from bees_wan_transport import CollectorSharedStorage
            self._collector_shared_storage = CollectorSharedStorage(
                reusable=value.get("local_reusable_scatter_storage") is True,
                numeric_rewards=value.get("local_numeric_rewards") is True,
                small_scatter_extents=value.get("local_small_scatter_extents") is True)
        elif not scatter and self._collector_shared_storage is not None:
            self._collector_shared_storage.close()
            self._collector_shared_storage = None
        from bees_wan_transport import LocalExperienceMailbox
        self._local_scatter_mailbox = (scatter and value.get("local_scatter_mailbox") is True
                                       and LocalExperienceMailbox.supported())
        self._local_numeric_publication = scatter and value.get("local_numeric_publication") is True
        remote = (os.environ.get("BEES_HUB_REMOTE_LEASE")=="1"
                  or self._host not in ("127.0.0.1","localhost","::1"))
        self._network_numeric_publication = remote and value.get("network_numeric_publication") is True
        self._network_direct_receive = remote and value.get("network_direct_receive") is True
        self._network_upload_credits = remote and value.get("network_upload_credits") is True
        from bees_wan_transport import available_trajectory_codecs
        local_codecs = available_trajectory_codecs()
        broker_codecs = value.get("network_trajectory_codecs",())
        self._network_codecs = tuple(c for c in local_codecs
            if c in broker_codecs) + (("raw",) if self._network_direct_receive else ())
        if remote:
            print("[Bees WAN transport] numeric=%s direct=%s credits=%s codecs=%s local_codecs=%s broker_codecs=%s" % (
                self._network_numeric_publication,self._network_direct_receive,
                self._network_upload_credits,",".join(self._network_codecs) or "legacy",
                ",".join(local_codecs),",".join(broker_codecs) or "legacy"),flush=True)
        self._local_segmented_group_actions = (self._local_numeric_publication
                                             and value.get("local_segmented_group_actions") is True)
        self._external_trajectory_buffers = value.get("external_trajectory_buffers") is True
        self._typed_trajectory_actions = value.get("typed_trajectory_actions") is True
        self._indexed_group_actions = (self._typed_trajectory_actions
                                       and value.get("indexed_group_action_fields") is True)
        self._typed_trajectory_observations = value.get("typed_trajectory_observations") is True
        self._typed_trajectory_observation_fields = value.get("typed_trajectory_observation_fields") is True
        self._native_block_trajectory_observations = (
            self._external_trajectory_buffers and self._typed_trajectory_observations
            and self._typed_trajectory_observation_fields
            and value.get("native_block_trajectory_observations") is True)
        self._native_block_observation_metadata = (
            self._native_block_trajectory_observations
            and value.get("native_block_observation_metadata") is True)
        self._aligned_trajectory_buffers = (
            self._external_trajectory_buffers and value.get("aligned_trajectory_buffers") is True)
        # Local uploaders face the same bounded broker queue as WAN actors.
        # Once congested, probe before retransmitting the multi-MiB body.
        # Healthy upload paths still incur no extra round trip.
        self._demand_admission = (value.get("demand_upload_admission") is True
                                  and (self._raw_trajectory_upload or self._network_upload_credits
                                       or os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"))
        self._admission_pressure = False
        self._adaptive_trajectory_upload = (
            not self._raw_trajectory_upload
            and value.get("adaptive_trajectory_upload") is True
            and value.get("raw_trajectory_upload") is True
        )
        return value

    def state(
        self,
        session_id: str,
        policy_epoch: int,
        control_epoch: int,
        wait_seconds: float,
    ) -> Mapping[str, Any]:
        status, _headers, body = self._request(
            "GET",
            "/state",
            query={
                "session": session_id,
                "policy_epoch": policy_epoch,
                "control_epoch": control_epoch,
                "wait": wait_seconds,
            },
        )
        if status != 200:
            raise RuntimeError(f"Unexpected WAN broker state status {status}")
        value = json.loads(body.decode("utf-8"))
        if not isinstance(value, Mapping):
            raise RuntimeError("WAN broker state response is malformed")
        if self._demand_admission:
            if value.get("experience_pool_memory_pressure") == 1:
                self._admission_pressure = True
            for depth, limit in (("trajectory_queue_depth", "trajectory_queue_capacity"),
                                 ("pending_remote_experiences", "pending_remote_experience_limit")):
                used, capacity = value.get(depth), value.get(limit)
                if type(used) is int and type(capacity) is int and capacity > 0 and used >= capacity * 0.75:
                    self._admission_pressure = True
        return value

    def policy(self, session_id: str, behavior: str, version: int, *,
               expected_digest=None, expected_version=None) -> Optional[Mapping[str, Any]]:
        directory = self._policy_cache
        snapshot = None
        if (directory is not None and type(expected_version) is int and expected_version>=0
                and isinstance(expected_digest,str) and len(expected_digest)==64
                and all(c in "0123456789abcdef" for c in expected_digest)):
            # Serialize only immutable wire acquisition/publication, not
            # decompression or model deserialization in each CPU actor.
            try:
                session_key = hashlib.sha256(session_id.encode("utf-8")).hexdigest()
                directory = directory / session_key
                directory.mkdir(mode=0o700,exist_ok=True)
                path = directory / (expected_digest+".wire")
                with _policy_cache_lock(directory,self.timeout):
                    if path.is_file() and path.stat().st_size<=wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                        body = path.read_bytes()
                        if hashlib.sha256(body).hexdigest()==expected_digest:
                            snapshot = body,expected_version,expected_digest
                            os.utime(path,None)
                        else:
                            path.unlink()
                    if snapshot is None:
                        snapshot = self._download_policy(session_id,behavior,version)
                        if snapshot is not None and snapshot[1:]==(expected_version,expected_digest):
                            fd,name = tempfile.mkstemp(prefix="download-",dir=directory)
                            try:
                                with os.fdopen(fd,"wb") as stream:
                                    stream.write(snapshot[0])
                                os.replace(name,path)
                            finally:
                                if os.path.exists(name):
                                    os.unlink(name)
                            entries = sorted(directory.glob("*.wire"),key=lambda p:p.stat().st_mtime_ns)
                            while len(entries)>4 or sum(p.stat().st_size for p in entries)>2*wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                                if len(entries)==1:
                                    break
                                entries.pop(0).unlink()
            except OSError:
                # A cache error cannot invalidate already verified wire
                # bytes or require their second download.
                if snapshot is None:
                    snapshot = self._download_policy(session_id,behavior,version)
        else:
            snapshot = self._download_policy(session_id,behavior,version)
        return None if snapshot is None else self._decode_policy(*snapshot)

    def _download_policy(self,session_id,behavior,version):
        status, headers, body = self._request(
            "GET",
            "/policy",
            query={"session": session_id, "behavior": behavior, "version": version},
        )
        if status == 204:
            return None
        if status != 200:
            raise RuntimeError(f"Unexpected WAN broker policy status {status}")
        expected_hash = headers.get("X-Bees-Policy-Sha256")
        actual_hash = hashlib.sha256(body).hexdigest()
        if expected_hash and actual_hash != expected_hash:
            raise RuntimeError("WAN policy payload failed transport SHA-256 verification")
        # Preserve the actual snapshot version to detect publication races.
        try:
            actual_version = int(headers["X-Bees-Policy-Version"])
        except (KeyError, ValueError) as exc:
            raise RuntimeError("WAN policy response lacks its version identity.") from exc
        return body,actual_version,actual_hash

    @staticmethod
    def _decode_policy(body,version,digest):
        value = wan.decode_payload(body)
        if not isinstance(value,Mapping):
            raise RuntimeError("WAN broker policy payload is malformed")
        return {**value,"_bees_wire_version":version,"_bees_wire_sha256":digest}

    def control(self, session_id: str, epoch: int) -> Optional[Mapping[str, Any]]:
        status, _headers, body = self._request(
            "GET", "/control", query={"session": session_id, "epoch": epoch}
        )
        if status == 204:
            return None
        if status != 200:
            raise RuntimeError(f"Unexpected WAN broker control status {status}")
        value = wan.decode_payload(body)
        if not isinstance(value, Mapping):
            raise RuntimeError("WAN broker control payload is malformed")
        return value

    def register(self, payload: Mapping[str, Any]) -> None:
        self._request("POST", "/register", payload=payload)

    def _trajectory_payload(self, payload: Mapping[str, Any]) -> Mapping[str, Any]:
        return payload

    def encoding_snapshot(self):
        with self._encoding_lock:
            result = dict(self._encoding_totals)
            encoding = self._network_encoding
            if (encoding is not None and encoding.machine_link is not None
                    and 0<=time.monotonic()-encoding.machine_sample_at<60):
                result["upload_capacity_sample"] = {
                    "sampled_monotonic":encoding.machine_sample_at,
                    "accepted_steps_per_sec":encoding.machine_sps,
                    "wire_mib_per_sec":1/encoding.machine_link/MIB_BYTES,
                    "occupied_lanes":encoding.machine_lanes,
                }
        storage = self._collector_shared_storage
        if storage is not None:
            with storage.lock:
                result.update(collector_storage_pool_slots=len(storage.fixed),
                              collector_storage_pool_reuses_total=storage.reuses,
                              collector_storage_spills_total=storage.spills,
                              collector_storage_large_spills_total=storage.large_spills,
                              collector_storage_quarantined_slots=len(storage.quarantined),
                              collector_numeric_fallback_reasons=dict(storage.numeric_fallbacks),
                              collector_observation_retained_rows_total=storage.observation_retained_rows,
                              collector_observation_segmented_rows_total=storage.observation_segmented_rows,
                              collector_observation_consolidated_rows_total=storage.observation_consolidated_rows,
                              collector_observation_segmented_bytes_total=storage.observation_segmented_bytes)
        return result

    def _check_upload_demand(self, payload):
        # Healthy uploads do not require an extra round trip. Exact credits
        # belong to individual TCP lanes, so only legacy advisory probes
        # share a lock. The broker already bounds aggregate reservations.
        local = self._upload_connections
        if not self._demand_admission or not (self._admission_pressure or
                getattr(local,"needs_credit",False)):
            return
        cached = getattr(local,"encoded_cohort",None)
        body_bytes = len(cached[1]) if cached is not None and cached[0] is payload else 0
        credit = self._network_upload_credits and body_bytes>0
        locked = False
        if not credit:
            locked = self._admission_lock.acquire(timeout=min(1.0,self.timeout/4))
            if not locked:
                with self._encoding_lock:
                    self._encoding_totals["upload_admission_deferrals_total"] += 1
                raise BrokerBackpressure("Awaiting learner experience capacity.")
        try:
            if not credit and not (self._admission_pressure or getattr(local,"needs_credit",False)):
                return
            with self._encoding_lock:
                self._encoding_totals["upload_admission_checks_total"] += 1
            decoded_bytes = (cached[3] if credit and cached[5] not in (None,"raw") else 0)
            self._request("GET", "/upload-ready", query={
                "session": payload["session_id"],
                "steps": _trajectory_step_count(payload["trajectories"]),
                "bytes": body_bytes,
                "wait": min(2.0, self.timeout / 4),
                **({"credit":1,"decoded_bytes":decoded_bytes} if credit else {}),
            })
            if not credit:
                self._admission_pressure = False
        except BrokerBackpressure:
            with self._encoding_lock:
                self._encoding_totals["upload_admission_deferrals_total"] += 1
            raise
        finally:
            if locked:
                self._admission_lock.release()

    def _submit_local_frame(self,payload,frame):
        from multiprocessing.connection import Client
        from multiprocessing.reduction import send_handle,recv_handle
        from bees_wan_transport import (LocalTrajectoryParts,LocalTrajectoryFrame,
                                        LocalScatterUpload,LocalExperienceMailbox)
        local=self._upload_connections
        started=time.perf_counter()
        route = "frame"
        try:
            steps = _trajectory_step_count(payload["trajectories"])
            storage = self._collector_shared_storage
            mailbox = getattr(local,"experience_mailbox",None)
            if mailbox is not None and (mailbox.storage is not storage
                    or (mailbox.pending is not None and mailbox.pending[0] is not frame)):
                mailbox.close()
                mailbox = local.experience_mailbox = None
            slots = (storage.mailbox_slots(frame)
                     if self._local_scatter_mailbox and storage is not None
                     and isinstance(frame,LocalScatterUpload) else None)
            if slots and mailbox is None and not getattr(local,"mailbox_unavailable",False):
                bootstrap = None
                try:
                    bootstrap = Client("\0"+os.environ["BEES_LOCAL_UPLOAD_SOCKET"],
                                       family="AF_UNIX",authkey=self.token.encode("utf-8"))
                    mailbox = local.experience_mailbox = LocalExperienceMailbox.connect(
                        bootstrap,storage,self.timeout)
                except (OSError,EOFError,ValueError):
                    if bootstrap is not None:
                        bootstrap.close()
                    local.mailbox_unavailable = True
            if slots and mailbox is not None and mailbox.fits(payload["session_id"],frame,slots):
                route = "mailbox"
                try:
                    status,detail = mailbox.submit(payload["session_id"],steps,frame,slots,self.timeout)
                except TimeoutError as exc:
                    # Retry this publication, not a fresh mailbox write.
                    # Its original source slots stay pinned until ack.
                    raise BrokerUnavailable(str(exc)) from exc
            else:
                conn=getattr(local,"local_socket",None)
                if conn is None:
                    conn=Client("\0"+os.environ["BEES_LOCAL_UPLOAD_SOCKET"],family="AF_UNIX",
                                authkey=self.token.encode("utf-8"))
                    local.local_socket=conn
            if route=="mailbox":
                pass
            elif isinstance(frame,LocalScatterUpload):
                route = "scatter"
                conn.send(("scatter",payload["session_id"],steps,len(frame),
                           frame.metadata,frame.descriptors,frame.files))
                for fd in frame.fds:
                    send_handle(conn,fd,0)
                if not conn.poll(self.timeout):
                    raise TimeoutError("Local scatter trajectory acknowledgment timed out.")
                status,detail = conn.recv()
            elif isinstance(frame,LocalTrajectoryParts):
                route = "slab"
                conn.send(("slab",payload["session_id"],steps,len(frame)))
                if not conn.poll(self.timeout):
                    raise TimeoutError("Local experience storage reservation timed out.")
                status,detail = conn.recv()
                if status=="slab-ready":
                    identity,offset,new = detail
                    fds = getattr(local,"slab_fds",None)
                    if fds is None:
                        fds = local.slab_fds = {}
                    if new:
                        fds[identity] = recv_handle(conn)
                    frame.write_to(fds[identity],offset)
                    conn.send(("publish",identity,offset))
                    if not conn.poll(self.timeout):
                        raise TimeoutError("Local experience publication timed out.")
                    status,detail = conn.recv()
                elif status=="slab-unavailable":
                    route = "frame"
                    # An allocation/resource failure retains the established
                    # sealed transfer; the canonical parts need not be encoded again.
                    fallback = LocalTrajectoryFrame.create(frame.parts)
                    try:
                        conn.send((payload["session_id"],steps,len(fallback)))
                        send_handle(conn,fallback.fd,0)
                        if not conn.poll(self.timeout):
                            raise TimeoutError("Local trajectory acknowledgment timed out.")
                        status,detail=conn.recv()
                    finally:
                        fallback.close()
            else:
                conn.send((payload["session_id"],steps,len(frame)))
                send_handle(conn,frame.fd,0)
                if not conn.poll(self.timeout):
                    raise TimeoutError("Local trajectory acknowledgment timed out.")
                status,detail=conn.recv()
        except (EOFError,OSError,ValueError) as exc:
            # A socket scatter request can fail after its descriptor
            # transfer but before the receiver has mapped every extent.
            # A subsequent successful retry cannot retire that earlier
            # uncertain publication. Never recycle its pooled slots.
            if route=="scatter" and storage is not None:
                storage.quarantine_frame(frame)
            self._close_upload_connection()
            raise BrokerUnavailable("Local trajectory broker unavailable.") from exc
        finally:
            profiler=getattr(self,"_rollout_profiler",None)
            if profiler is not None:
                profiler.observe("upload_http",time.perf_counter()-started)
        if status=="accepted":
            return route
        if status=="backpressure":
            raise BrokerBackpressure(str(detail))
        if status=="session-changed":
            raise BrokerSessionChanged(str(detail))
        if status=="actor-claim-required":
            raise BrokerActorSlotChanged(str(detail))
        if status=="stale-actor-state":
            raise BrokerStaleActor(str(detail))
        raise RuntimeError("Local trajectory upload rejected: "+str(detail))

    def _network_tuning(self, encoding, operation):
        """Exchange bounded statistics; never lock during compression or network I/O."""
        directory = self._upload_tuning
        if directory is None:
            return operation(encoding, True)
        executed = False
        result = None
        try:
            # Reuse the existing cross-platform, OS-released file lock in
            # a separate job-private directory, independent of policy I/O.
            # Optional tuning must not impose policy-download wait times
            # on every trajectory request or its acknowledgement.
            with _policy_cache_lock(directory, .005, poll_interval=.001):
                path = directory / "encoding.json"
                try:
                    if path.stat().st_size<=32768:
                        record = json.loads(path.read_text(encoding="utf-8"))
                        state = record.get("state")
                        if (record.get("session")==self._encoding_session
                                and isinstance(state,dict)
                                and state.keys()==vars(encoding).keys()):
                            vars(encoding).update(state)
                except (OSError,ValueError,AttributeError):
                    pass
                before = json.dumps(vars(encoding),sort_keys=True)
                result = operation(encoding, True)
                executed = True
                after = json.dumps(vars(encoding),sort_keys=True)
                if before!=after:
                    atomic_write_text(path,json.dumps({
                        "session":self._encoding_session,"state":vars(encoding)
                    }),encoding="utf-8",retry_delays=())
        except (OSError,BrokerUnavailable):
            # An unavailable optional cache must not interrupt an upload.
            # Do not start duplicate exploratory requests on lock contention.
            if not executed:
                return operation(encoding, False)
        return result

    def trajectories(self, payload: Mapping[str, Any]) -> None:
        if not self._local_shared_trajectory_upload and not self._network_upload_credits:
            self._check_upload_demand(payload)
        # Each uploader retains its immutable wire request across retries.
        from bees_wan_transport import (UploadEncoding,_LOCAL_NUMERIC_MAGIC,_NUMERIC_FRAME_MAGIC,
                                        LocalTrajectoryParts,compress_trajectory_parts)

        local = self._upload_connections
        # All direct WAN lanes on this actor traverse the same link. Share
        # learned codec/link estimates rather than starting a fresh series
        # of raw and compressed experiments whenever a lane is enabled.
        # Keep receipts, request bodies and sockets strictly lane-owned.
        with self._encoding_lock:
            if getattr(local,"encoding_session",None)!=self._encoding_session:
                local.encoding_session = self._encoding_session
                local.encoding = UploadEncoding()
                local.encoded_cohort = None
                local.needs_credit = False
            if self._network_direct_receive and not self._local_shared_trajectory_upload:
                if self._network_encoding is None:
                    self._network_encoding = UploadEncoding()
                local.encoding = self._network_encoding
            elif not hasattr(local,"encoding"):
                local.encoding = UploadEncoding()
        cached = getattr(local,"encoded_cohort",None)
        sample_codec = None
        if cached is not None and cached[0] is payload:
            body,raw,size,encode_seconds,codec,compress_seconds,numeric = cached[1:]
        else:
            local.encoded_cohort = None
            started = time.perf_counter()
            wire=self._trajectory_payload(payload)
            if self._prepared_poca_behaviors:
                from bees_wan_transport import PreparedPocaTrajectory

                # Materialize only on the uploader, once per immutable request.
                # Simulation continues concurrently and retries reuse encoded bytes.
                wire = dict(wire, trajectories=[
                    PreparedPocaTrajectory.from_trajectory(t)
                    if t.behavior_id in self._prepared_poca_behaviors
                       and not isinstance(t,PreparedPocaTrajectory) else t
                    for t in wire["trajectories"]
                ])
            if self._upload_receipts_enabled:
                # A lane is sequential: it never abandons an unacknowledged
                # cohort to start a new one. The same encoded identity survives
                # socket reconnects, timeouts and broker backpressure.
                with self._encoding_lock:
                    self._upload_sequence += 1
                    sequence=self._upload_sequence
                wire=dict(wire,upload_lane=int(getattr(local,"lane",0)),upload_sequence=sequence)
            native_blocks = self._native_block_trajectory_observations

            def serialize(blocks):
                if self._external_trajectory_buffers:
                    from bees_wan_transport import encode_trajectory_frame
                    return encode_trajectory_frame(
                        wire, typed_actions=self._typed_trajectory_actions,
                        typed_observations=self._typed_trajectory_observations,
                        typed_observation_fields=self._typed_trajectory_observation_fields,
                        local_frame=self._local_shared_trajectory_upload,native_blocks=blocks,
                        native_metadata=blocks and self._native_block_observation_metadata,
                        aligned_buffers=self._aligned_trajectory_buffers,
                        local_slab=self._local_shared_slab_upload,
                        shared_storage=self._collector_shared_storage,
                        indexed_group_actions=self._indexed_group_actions,
                        local_numeric=self._local_numeric_publication,
                        segmented_group_actions=self._local_segmented_group_actions,
                        network_numeric=self._network_numeric_publication,
                        network_parts=self._network_direct_receive and not self._local_shared_trajectory_upload)
                return pickle.dumps(wire,protocol=pickle.HIGHEST_PROTOCOL)

            # Both paths carry the same block ABI. Only a cohort that
            # exceeds the established wire limits needs scalar fallback.
            serialized = serialize(native_blocks)
            if native_blocks and len(serialized)>wan.MAX_DECOMPRESSED_PAYLOAD_BYTES:
                if self._local_shared_trajectory_upload:
                    serialized.close()
                del serialized
                native_blocks = False
                serialized = serialize(False)
            size = len(serialized)
            if not self._local_shared_trajectory_upload and size>wan.MAX_DECOMPRESSED_PAYLOAD_BYTES:
                raise ValueError("WAN trajectory exceeds decoded size limit.")
            numeric = (isinstance(serialized,LocalTrajectoryParts) and bool(serialized.parts)
                       and bytes(serialized.parts[0][:8])==_NUMERIC_FRAME_MAGIC)
            raw = self._local_shared_trajectory_upload
            if not self._network_direct_receive and not raw:
                raw = (size<=wan.MAX_COMPRESSED_PAYLOAD_BYTES and (
                    self._raw_trajectory_upload or (self._adaptive_trajectory_upload and
                        local.encoding.choose_raw(size,wan.MAX_COMPRESSED_PAYLOAD_BYTES,self.timeout))))
            codec = None
            compress_seconds = 0.0
            if self._network_direct_receive and not self._local_shared_trajectory_upload:
                local.tuning_probe_owner = f"{os.getpid()}:{threading.get_ident()}:{time.monotonic_ns()}"
                with self._encoding_lock:
                    codec = self._network_tuning(local.encoding,lambda encoding,probe:
                        encoding.choose_codec(self._network_codecs,size,
                            wan.MAX_COMPRESSED_PAYLOAD_BYTES,self.timeout,
                            backlogged=getattr(local,"transport_backlog",False),allow_probe=probe,
                            owner=local.tuning_probe_owner))
                sample_codec = codec
                compress_started = time.perf_counter()
                body = compress_trajectory_parts(serialized,codec)
                if len(body)>wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                    # Even a same-codec scalar fallback includes discarded
                    # compression work and cannot calibrate the codec.
                    sample_codec = None
                    if size<=wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                        codec,body = "raw",serialized
                    else:
                        if codec!="zlib":
                            codec = "zlib"
                            body = compress_trajectory_parts(serialized,codec)
                        if len(body)>wan.MAX_COMPRESSED_PAYLOAD_BYTES and native_blocks:
                            # Preserve the original block-to-scalar fallback
                            # for exceptional high-density large cohorts.
                            del body,serialized
                            serialized = serialize(False)
                            size = len(serialized)
                            if size>wan.MAX_DECOMPRESSED_PAYLOAD_BYTES:
                                raise ValueError("WAN trajectory exceeds decoded size limit.")
                            numeric = (isinstance(serialized,LocalTrajectoryParts)
                                       and bool(serialized.parts)
                                       and bytes(serialized.parts[0][:8])==_NUMERIC_FRAME_MAGIC)
                            body = compress_trajectory_parts(serialized,codec)
                        if len(body)>wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                            raise ValueError("WAN trajectory exceeds compressed size limit.")
                compress_seconds = time.perf_counter()-compress_started
                raw = codec=="raw"
            elif raw:
                body = serialized
            else:
                try:
                    body = wan._compress_payload(b"".join(serialized.parts) if hasattr(serialized,"parts") else serialized)
                except ValueError:
                    if not native_blocks:
                        raise
                    del serialized
                    serialized = serialize(False)
                    size = len(serialized)
                    body = wan._compress_payload(b"".join(serialized.parts) if hasattr(serialized,"parts") else serialized)
            # The immutable request is retained for retries, not the
            # prepared trajectory arrays or the uncompressed copy.
            del serialized,wire
            encode_seconds = time.perf_counter()-started
            profiler = getattr(self,"_rollout_profiler",None)
            if profiler is not None:
                profiler.observe("upload_encode",encode_seconds)
            local.encoded_cohort = (payload,body,raw,size,encode_seconds,codec,compress_seconds,numeric)
        started = time.perf_counter()
        try:
            if self._local_shared_trajectory_upload:
                local_route = self._submit_local_frame(payload,body)
            else:
                admission_wait = self._admission_pressure or getattr(local,"needs_credit",False)
                if self._network_upload_credits:
                    self._check_upload_demand(payload)
                started = time.perf_counter()
                _,upload_headers,_ = self._request("POST","/trajectories",encoded_upload=body,raw_upload=raw,
                              upload_codec=codec,upload_raw_size=size if codec is not None else 0,
                              upload_steps=(_trajectory_step_count(payload["trajectories"])
                                            if self._demand_admission else None))
        except BrokerBackpressure:
            if self._demand_admission:
                self._admission_pressure = True
                if self._network_upload_credits:
                    local.needs_credit = True
            raise
        except BrokerUnavailable:
            # A broker rejecting a body before reading it may close the
            # TCP stream while sendall is still active. That is a transport
            # exception rather than a readable HTTP 429 on the sender.
            # Reconnect and claim capacity before retransmitting the same
            # immutable cohort; do not re-encode or advance its receipt.
            if self._network_upload_credits and self._demand_admission:
                local.needs_credit = True
                if codec=="raw" and isinstance(body,LocalTrajectoryParts):
                    # The receipt identifies the decoded immutable cohort,
                    # not the compression format. A slow raw upload can time
                    # out repeatedly after link conditions change. Retry the
                    # exact same frame compressed, without a new receipt.
                    retry_codec = next((c for c in self._network_codecs if c!="raw"),"zlib")
                    retry_started = time.perf_counter()
                    try:
                        retry_body = compress_trajectory_parts(body,retry_codec)
                        if len(retry_body)<=wan.MAX_COMPRESSED_PAYLOAD_BYTES:
                            local.encoded_cohort = (payload,retry_body,False,size,encode_seconds,
                                retry_codec,time.perf_counter()-retry_started,numeric)
                    except Exception:
                        # This is an optional retry optimization. Preserve the
                        # original cohort if the alternate encoding fails.
                        pass
            if raw:
                with self._encoding_lock:
                    if codec is not None:
                        self._network_tuning(local.encoding,lambda encoding,_:encoding.raw_failed())
                    else:
                        local.encoding.raw_failed()
            raise
        except BaseException:
            local.encoded_cohort = None
            raise
        else:
            if not self._local_shared_trajectory_upload:
                if codec is not None:
                    request_seconds = time.perf_counter()-started
                    # Retries omit failed request time, and fallback encodings
                    # include another codec's work. Neither is a comparable
                    # tuning sample. Still release the exploration on ack.
                    sample_steps = (_trajectory_step_count(payload["trajectories"])
                                    if sample_codec == codec else 0)
                    # Admission is timed separately from the body request.
                    # An accepted body's codec timing is useful even when
                    # the next request needs credit; capacity measurements
                    # must instead represent uninterrupted useful supply.
                    uncongested = (not admission_wait
                                   and upload_headers.get("X-Bees-Upload-Pressure")!="1")
                    with self._encoding_lock:
                        def observe(encoding, _):
                            encoding.observe_codec(codec,size,len(body),compress_seconds,
                                request_seconds,upload_headers,steps=sample_steps,
                                backlogged=(uncongested and
                                            getattr(local,"transport_backlog",False)),
                                owner=local.tuning_probe_owner)
                            if uncongested and sample_steps:
                                encoding.observe_batch(sample_steps,request_seconds,upload_headers)
                        self._network_tuning(local.encoding,observe)
                    local.needs_credit = upload_headers.get("X-Bees-Upload-Pressure")=="1"
                    self._admission_pressure = local.needs_credit
                else:
                    local.encoding.observe(raw,size,len(body),encode_seconds,time.perf_counter()-started)
            with self._encoding_lock:
                if self._local_shared_trajectory_upload:
                    self._encoding_totals["local_shared_upload_requests_total"] += 1
                    self._encoding_totals["local_shared_upload_bytes_total"] += size
                    if local_route in ("mailbox","scatter"):
                        self._encoding_totals["local_scatter_upload_requests_total"] += 1
                    if local_route=="mailbox":
                        self._encoding_totals["local_mailbox_upload_requests_total"] += 1
                    if (getattr(body,"numeric_publication",False)
                            or getattr(body,"metadata",b"").startswith(_LOCAL_NUMERIC_MAGIC)):
                        self._encoding_totals["local_numeric_upload_requests_total"] += 1
                    if getattr(body,"segmented_group_actions",False):
                        self._encoding_totals["local_segmented_group_upload_requests_total"] += 1
                    if local_route=="slab":
                        self._encoding_totals["local_slab_upload_requests_total"] += 1
                else:
                    key = "raw_upload_requests_total" if raw else "compressed_upload_requests_total"
                    self._encoding_totals[key] += 1
                    self._encoding_totals["upload_wire_bytes_total"] += len(body)
                    if codec is not None:
                        self._encoding_totals["upload_codec_"+codec+"_requests_total"] += 1
                        self._encoding_totals["upload_codec_"+codec+"_wire_bytes_total"] += len(body)
                        self._encoding_totals["network_numeric_upload_requests_total" if numeric
                                              else "network_pickle_upload_requests_total"] += 1
                self._encoding_totals["upload_serialized_bytes_total"] += size
            local.encoded_cohort = None

    def reset_ack(self, payload: Mapping[str, Any]) -> None:
        self._request("POST", "/reset-ack", payload=payload)


def ssh_command(
    executable: str,
    target: str,
    *,
    local_port: int,
    broker_port: int,
    options: Sequence[str],
) -> List[str]:
    command = [
        executable,
        "-N",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=30",
        "-o",
        "ServerAliveCountMax=3",
    ]
    for option in options:
        command.extend(["-o", option])
    command.extend(
        ["-L", f"127.0.0.1:{local_port}:127.0.0.1:{broker_port}", target]
    )
    return command


def _terminate(process: Optional[subprocess.Popen]) -> None:
    if process is None or process.poll() is not None:
        return
    try:
        process.terminate()
        process.wait(timeout=10)
    except Exception:
        try:
            process.kill()
        except Exception:
            pass


def _wait_for_broker(client: BrokerClient, stop: threading.Event, delay: float) -> Mapping[str, Any]:
    last_error: Optional[str] = None
    while not stop.is_set():
        try:
            return client.session()
        except BrokerUnavailable as exc:
            text = str(exc)
            if text != last_error:
                print(f"[Bees WAN actor] waiting for central trainer: {text}")
                last_error = text
            stop.wait(delay)
    raise KeyboardInterrupt


def _validate_session(session: Mapping[str, Any], actor_id: int) -> Tuple[str, int, Any]:
    if session.get("protocol_version") != wan.WAN_PROTOCOL_VERSION:
        raise RuntimeError(
            f"WAN protocol mismatch: central={session.get('protocol_version')!r} "
            f"local={wan.WAN_PROTOCOL_VERSION}."
        )
    if session.get("mlagents_version") != wan.EXPECTED_MLAGENTS_VERSION:
        raise RuntimeError(
            f"ML-Agents mismatch: central={session.get('mlagents_version')!r} "
            f"local={wan.EXPECTED_MLAGENTS_VERSION}."
        )
    session_id = session.get("session_id")
    actor_count = session.get("actor_count")
    envs_per_actor = session.get("envs_per_actor")
    run_options = session.get("run_options")
    if not isinstance(session_id, str) or not session_id:
        raise RuntimeError("WAN broker session id is malformed")
    if not isinstance(actor_count, int) or not isinstance(envs_per_actor, int):
        raise RuntimeError("WAN broker actor topology is malformed")
    if not 0 <= actor_id < actor_count:
        raise RuntimeError(f"actor id {actor_id} is outside central actor count {actor_count}")
    if envs_per_actor <= 0 or run_options is None:
        raise RuntimeError("WAN broker session lacks a usable environment topology/run options")
    return session_id, envs_per_actor, run_options


def _build_template_policy(behavior_id: str, behavior_spec: Any, run_options: Any, seed: int):
    # WAN actors reconstruct the inference policy locally from the central state dict.
    # Install the same exact-shape Bees architecture before TorchPolicy is created or the
    # state dict would be loaded into ML-Agents' upstream flat MLP instead.
    from bees_mlagents_ppo_compat import (
        install_continuous_sigma_guard,
        install_inactive_continuous_action_masking,
    )
    from bees_mlagents_structured_policy import install_structured_policy

    install_structured_policy()
    install_inactive_continuous_action_masking()
    install_continuous_sigma_guard()

    from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers
    from mlagents.trainers.policy.torch_policy import TorchPolicy
    from mlagents.trainers.torch_entities.networks import SharedActorCritic, SimpleActor

    parsed = BehaviorIdentifiers.from_name_behavior_id(behavior_id)
    settings = run_options.behaviors[parsed.brain_name]
    hyperparameters = settings.hyperparameters
    shared_critic = bool(getattr(hyperparameters, "shared_critic", False))
    actor_cls = SharedActorCritic if shared_critic else SimpleActor
    actor_kwargs: Dict[str, Any] = {
        "conditional_sigma": False,
        "tanh_squash": False,
    }
    if shared_critic:
        actor_kwargs["stream_names"] = [key.value for key in settings.reward_signals]
    return TorchPolicy(
        seed,
        behavior_spec,
        settings.network_settings,
        actor_cls,
        actor_kwargs,
    )


def rollout_horizon(trainer_settings: Any, total_envs: int) -> int:
    """Choose short WAN segments so roughly one learning trajectory per env fills one PPO buffer."""
    if not isinstance(total_envs, int) or isinstance(total_envs, bool) or total_envs <= 0:
        raise ValueError("total_envs must be a positive integer")
    time_horizon = int(trainer_settings.time_horizon)
    buffer_size = int(getattr(trainer_settings.hyperparameters, "buffer_size", 0))
    if time_horizon <= 0 or buffer_size <= 0:
        raise ValueError("WAN actor trainer requires positive time_horizon and PPO buffer_size")
    target = int(math.ceil((buffer_size + 1) / total_envs))
    return max(1, min(time_horizon, target))


def _expand_hybrid_behavior_specs(specs, ratio):
    """All role slots share one action/observation ABI, including absent roles."""
    from bees_wan_transport import hybrid_self_play_behaviors, is_current_self_play_behavior

    expected = hybrid_self_play_behaviors(ratio)
    if (not specs or not set(specs).issubset(expected)
            or not any(is_current_self_play_behavior(name) for name in specs)):
        raise RuntimeError(f"Unexpected initial hybrid Unity behaviors: {sorted(specs)}")
    spec = next(iter(specs.values()))
    signature = wan._behavior_spec_signature(spec)
    if any(wan._behavior_spec_signature(value) != signature for value in specs.values()):
        raise RuntimeError("Hybrid Unity controller roles have incompatible policy specifications.")
    return {name: specs.get(name, spec) for name in sorted(expected)}


class _ThreadRpcEndpoint:
    """ML-Agents' gRPC handler and environment loop share one process.

    Transfer protobuf object ownership directly between those threads instead
    of pickling it through a multiprocessing Pipe and parsing it a second time.
    The communicator's synchronous request/reply contract is unchanged.
    """
    def __init__(self, incoming, outgoing, condition, closed):
        self._incoming = incoming
        self._outgoing = outgoing
        self._condition = condition
        self._closed = closed

    def send(self, message):
        with self._condition:
            if self._closed[0]:
                raise BrokenPipeError("Unity RPC channel closed")
            self._outgoing.append(message)
            self._condition.notify_all()

    def poll(self, timeout=0.0):
        with self._condition:
            return self._condition.wait_for(
                lambda: bool(self._incoming) or self._closed[0], timeout=timeout)

    def recv(self):
        with self._condition:
            self._condition.wait_for(lambda: bool(self._incoming) or self._closed[0])
            # Drain the shutdown response before reporting EOF.
            if self._incoming:
                return self._incoming.popleft()
            raise EOFError("Unity RPC channel closed")

    def close(self):
        with self._condition:
            self._closed[0] = True
            self._condition.notify_all()


def _install_thread_rpc_channel():
    from mlagents_envs.rpc_communicator import UnityToExternalServicerImplementation

    def initialize_channel(self):
        incoming, outgoing = collections.deque(), collections.deque()
        condition, closed = threading.Condition(), [False]
        self.parent_conn = _ThreadRpcEndpoint(incoming, outgoing, condition, closed)
        self.child_conn = _ThreadRpcEndpoint(outgoing, incoming, condition, closed)

    UnityToExternalServicerImplementation.__init__ = initialize_channel


def _install_local_player_priority():
    """Keep local GPU dispatch/learner work ahead of simulation CPU bursts."""
    if not sys.platform.startswith("linux") or not os.environ.get(LOCAL_INFERENCE_ENV):
        return
    import shutil
    from mlagents_envs import env_utils
    from mlagents_envs.exception import UnityEnvironmentException
    from mlagents_envs.logging_util import DEBUG

    nice = shutil.which("nice")
    if nice is None:
        print("[Bees WAN actor] nice unavailable; Unity uses normal CPU priority.", file=sys.stderr)
        return

    def launch(file_name, args):
        # Match the pinned ML-Agents launcher contract. nice execs the
        # player in the same PID/session; every Unity thread inherits its
        # priority without lowering that of the communicator.
        executable = env_utils.validate_environment_path(file_name)
        if executable is None:
            raise UnityEnvironmentException(
                f"Couldn't launch the {file_name} environment. Provided filename does not match any environments."
            )
        output = subprocess.DEVNULL if env_utils.logger.level > DEBUG else None
        try:
            return subprocess.Popen(
                [nice, "-n", "5", "--", executable, *args],
                start_new_session=True, stdout=output, stderr=output,
            )
        except PermissionError as exc:
            raise UnityEnvironmentException(
                f"Error when trying to launch environment {executable}; check executable permissions."
            ) from exc

    env_utils.launch_executable = launch


def _profile_environment_factory(factory):
    """Verify local arena count and measure communicator CPU versus wait."""
    directory=os.environ.get("BEES_RL_PROFILE_DIR")
    requested=os.environ.get("BEES_LOCAL_ARENAS_PER_PROCESS")
    def create(worker_id, side_channels):
        # The factory is executed inside the communicator subprocess, not
        # the collector. Patch only that process's same-process gRPC channel.
        _install_thread_rpc_channel()
        _install_local_player_priority()
        env=factory(worker_id,side_channels)
        if requested is not None:
            from mlagents_envs.side_channel.stats_side_channel import StatsSideChannel
            stats=next(channel for channel in side_channels if isinstance(channel,StatsSideChannel))
            original_reset=env.reset
            verified=False
            def verify_population(records, *, complete=False):
                nonlocal verified
                marker=records.pop("Bees/Runtime/ArenasPerProcess", ())
                if marker:
                    if verified or len(marker)!=1 or float(marker[0][0])!=int(requested):
                        raise RuntimeError("Unity player did not verify requested arena population.")
                    verified=True
                if complete and not verified:
                    raise RuntimeError("Unity player did not announce its arena population.")

            def reset():
                original_reset()
                verify_population(stats.stats, complete=True)
            env.reset=reset
            env._bees_verify_population=verify_population
        if not directory:
            return env
        path=Path(directory)/f"communicator-{os.getpid()}.json"
        counters={name+"_"+suffix:0 for name in (
                      "step","get_steps","arena_wait","arena_decode","arena_action_encode","arena_ipc_send")
                  for suffix in ("wall_seconds","cpu_seconds","calls")}
        next_write=time.monotonic()+15
        def observe(name,wall,cpu):
            nonlocal next_write
            counters[name+"_wall_seconds"]+=time.perf_counter()-wall
            counters[name+"_cpu_seconds"]+=time.process_time()-cpu
            counters[name+"_calls"]+=1
            now=time.monotonic()
            if now>=next_write:
                next_write=now+15
                try:
                    atomic_write_text(path,json.dumps({"pid":os.getpid(),
                        "unix_seconds":time.time(),"values":counters})+"\n",
                        encoding="utf-8")
                except OSError:
                    pass
        def instrument(name,original):
            def call(*args,**kwargs):
                wall,cpu=time.perf_counter(),time.process_time()
                try:
                    return original(*args,**kwargs)
                finally:
                    observe(name,wall,cpu)
            return call
        # Tagged frames bypass env.step/get_steps; report their real
        # independent wait/decode/encode costs under distinct names.
        env._bees_profile_communicator=instrument
        env.step=instrument("step",env.step)
        env.get_steps=instrument("get_steps",env.get_steps)
        return env
    return create


def _hybrid_environment_factory(factory, ratio, curriculum_self_play=False):
    """Verify each player build on reset, and any newly discovered real role."""
    def create(worker_id, side_channels):
        from mlagents_envs.side_channel.stats_side_channel import StatsSideChannel
        from bees_wan_transport import hybrid_self_play_behaviors

        stats = next(channel for channel in side_channels if isinstance(channel, StatsSideChannel))
        env = factory(worker_id, side_channels)
        original_reset, original_step = env.reset, env.step
        expected = hybrid_self_play_behaviors(ratio)
        verified = set()
        known = set()
        signature = None

        def validate_specs():
            nonlocal known, signature
            specs = env.behavior_specs
            names = set(specs)
            if not names or not names.issubset(expected):
                raise RuntimeError(f"Unexpected hybrid Unity behaviors: {sorted(names)}")
            for name in names - known:
                current = wan._behavior_spec_signature(specs[name])
                if signature is None:
                    signature = current
                elif current != signature:
                    raise RuntimeError("A newly discovered Unity role changed the policy ABI.")
            known.update(names)

        def verify_hybrid(records, *, complete=False):
            required = {"Bees/HybridSelfPlay/RoleABI": ratio}
            if curriculum_self_play:
                required["Bees/HybridSelfPlay/CurriculumABI"] = 1.0
            for name, value in required.items():
                marker = records.pop(name, ())
                if marker:
                    if (name in verified or len(marker) != 1
                            or not math.isclose(float(marker[0][0]), value, rel_tol=0, abs_tol=1e-6)):
                        raise RuntimeError("Unity player did not confirm hybrid ABI: " + name)
                    verified.add(name)
            if complete and verified != set(required):
                raise RuntimeError("Unity player lacks required hybrid ABI markers; rebuild the training player.")
            if env.behavior_specs or complete:
                validate_specs()

        def reset():
            original_reset()
            verify_hybrid(stats.stats, complete=True)

        def step():
            original_step()
            validate_specs()

        env.reset = reset
        env.step = step
        env._bees_verify_hybrid = verify_hybrid
        return env

    return create


def _remap_step(step: Any, worker_offset: int):
    from mlagents.trainers.env_manager import EnvironmentStep

    return EnvironmentStep(
        step.current_all_step_result,
        int(step.worker_id) + worker_offset,
        step.brain_name_to_action_info,
        step.environment_stats,
    )


def _remap_manager_initial_steps(manager: Any, worker_offset: int) -> None:
    manager.first_step_infos = [
        _remap_step(step, worker_offset) for step in manager.first_step_infos
    ]
    slots = getattr(manager, "_bees_scheduling_slots", None)
    for worker in manager.env_workers if slots is None else slots():
        worker.previous_step = _remap_step(worker.previous_step, worker_offset)


def _remap_completed_steps(manager: Any, steps: Sequence[Any], worker_offset: int) -> List[Any]:
    mapped = []
    arena_slot = getattr(manager, "_bees_step_slot", None)
    for step in steps:
        global_step = _remap_step(step, worker_offset)
        mapped.append(global_step)
        # Only the scheduling slot that produced this observation owns
        # its previous action. Broker and global agent IDs remain player IDs.
        slot = (manager.env_workers[int(step.worker_id)] if arena_slot is None
                else arena_slot(step))
        slot.previous_step = global_step
    return mapped


def _drain_inflight_without_training(manager: Any, worker_offset: int, timeout_seconds: float,
                                     *, retain_completed=False):
    """Drain old actions; optionally process them before changing policy identity."""
    from mlagents.trainers.subprocess_env_manager import EnvironmentCommand

    finish = getattr(manager,"_bees_finish_inference",None)
    if finish is not None:
        # Drain old-policy inference replies without applying unsent actions.
        # Already dispatched Unity actions retain their existing drain path.
        finish()
    deadline = time.monotonic() + timeout_seconds
    responses = []
    slots = getattr(manager, "_bees_scheduling_slots", None)
    if slots is not None:
        return manager._bees_drain_arena_steps(
            worker_offset, timeout_seconds, retain_completed=retain_completed)
    while any(worker.waiting for worker in manager.env_workers):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("Timed out draining in-flight WAN actor environment steps")
        try:
            response = manager.step_queue.get(timeout=min(1.0, remaining))
        except queue.Empty:
            continue
        if (response.worker_id == getattr(manager, "_bees_resize_candidate_id", None)
                or response.worker_id in getattr(manager,"_bees_resize_candidate_ids",())):
            continue
        if response.cmd == EnvironmentCommand.ENV_EXITED:
            raise RuntimeError(
                f"Unity worker {response.worker_id} exited while synchronizing policy: {response.payload}"
            )
        if response.cmd == EnvironmentCommand.STEP:
            manager.env_workers[response.worker_id].waiting = False
            responses.append(response)
    if responses:
        completed = manager._postprocess_steps(responses)
        mapped = _remap_completed_steps(manager, completed, worker_offset)
        if retain_completed:
            manager.process_steps(mapped)
            return len(mapped)
    return 0


def _policy_versions_within_lag(current, supplied, max_lag):
    if set(current) != set(supplied):
        return False
    for name, version in supplied.items():
        if type(version) is not int or version <= 0 or version > current[name]:
            return False
        if (max_lag != 2147483647 and not name.endswith(('?team=2', '?team=3'))
                and current[name] - version > max_lag):
            return False
    return True


def _compact_observation_manager_type(base):
    """Pack only the retained per-agent views, not live inference batches."""
    from bees_wan_transport import CollectorObservation,CollectorBlockObservation
    from mlagents_envs.base_env import DecisionStep, TerminalStep

    class CompactObservationManager(base):
        def __init__(self, *args, compact_observations=False, block_observations=None, **kwargs):
            super().__init__(*args, **kwargs)
            self._compact_observations = compact_observations
            self._block_observations = block_observations or (lambda: False)
            self._compact_step_rows = {}

        def _observation_packer(self):
            return CollectorBlockObservation if self._block_observations() else CollectorObservation

        def _compact_step(self, step):
            if not self._compact_observations:
                return step
            # AgentProcessor visits each row twice, for group and focal
            # state. Share exactly the same packed observations in both.
            key = (type(step), int(step.agent_id))
            cached = self._compact_step_rows.get(key)
            if isinstance(cached, type(step)):
                return cached
            if cached is None:
                pack = self._observation_packer().pack
                cached = [pack(row) for row in step.obs]
            # The group and focal passes consume the same immutable
            # step, after the full-team reward delta has been applied.
            compact = step._replace(obs=cached)
            self._compact_step_rows[key] = compact
            return compact

        def _add_group_status_and_obs(self, step, worker_id):
            return super()._add_group_status_and_obs(self._compact_step(step), worker_id)

        def _process_step(self, step, worker_id, index):
            return super()._process_step(self._compact_step(step), worker_id, index)

        def add_experiences(self, decision_steps, terminal_steps, worker_id, previous_action):
            if getattr(self, "_direct_prepared", False):
                return super().add_experiences(decision_steps, terminal_steps, worker_id, previous_action)
            try:
                if not self._compact_observations:
                    from bees_lightweight_unity_communicator import _RetainedObservationBatch
                    for steps in (decision_steps,terminal_steps):
                        for i,obs in enumerate(steps.obs):
                            if isinstance(obs,_RetainedObservationBatch):
                                steps.obs[i]=np.asarray(obs)
                if self._compact_observations:
                    packer = self._observation_packer()
                    pack_rows = packer.pack_rows
                    # Independent arenas commonly have two or three
                    # ships per behavior. The block packer can share
                    # backing storage even for these small frames.
                    minimum = 2 if packer is CollectorBlockObservation else 4
                    for step_type, steps in ((DecisionStep, decision_steps),
                                             (TerminalStep, terminal_steps)):
                        # These immutable rows also support the scalar wire
                        # reducer when the broker has no native block support.
                        received = getattr(steps, "_bees_received_blocks", {})
                        if not len(steps) or (len(steps) < minimum and not received):
                            continue
                        columns = [received[index] if index in received else pack_rows(matrix)
                                   for index, matrix in enumerate(steps.obs)]
                        self._compact_step_rows.update(
                            ((step_type, int(agent)), list(obs))
                            for agent, obs in zip(steps.agent_id, zip(*columns)))
                return super().add_experiences(decision_steps, terminal_steps, worker_id, previous_action)
            finally:
                self._compact_step_rows.clear()

    return CompactObservationManager


def _full_team_agent_manager_type():
    """Collector-side owner of incomplete team returns, before WAN admission."""
    from mlagents.trainers.agent_processor import AgentManager
    from mlagents.trainers.behavior_id_utils import get_global_agent_id, get_global_group_id
    from mlagents.trainers.trajectory import Trajectory
    from bees_mlagents_learn import _decode_explicit_outcome_marker
    from bees_wan_transport import (ObservedTeamTrajectory,PreparedPocaTrajectory,
                                    TrajectoryExtent,TerminalExperience,TypedActionField,
                                    TeamBoundaryRows,TeamGroupRow,TeamColumnField)
    from mlagents.trainers.buffer import AgentBuffer, BufferKey
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil
    from mlagents.trainers.torch_entities.action_log_probs import LogProbsTuple

    class GrowingColumn:
        """Legacy contiguous WAN column."""
        def __init__(self,dtype,storage):
            self.dtype = dtype
            self.empty = np.empty if storage is None else storage.empty
            self.array = None
            self.count = 0

        def append(self,value):
            if self.array is None:
                self.array = self.empty((16,*np.shape(value)),dtype=self.dtype)
            elif self.count==len(self.array):
                grown = self.empty((2*len(self.array),*self.array.shape[1:]),dtype=self.dtype)
                grown[:self.count] = self.array
                self.array = grown
            self.array[self.count] = value
            self.count += 1

        def seal(self,padding_value):
            return TypedActionField(self.array[:self.count],padding_value=padding_value)

    class FixedColumnBank:
        """All final-dtype columns in one aligned shared allocation per chunk."""
        CHUNK_ROWS = 128

        def __init__(self,dtypes,storage):
            self.dtypes = tuple(np.dtype(dtype) for dtype in dtypes)
            self.storage = storage
            self.banks = []
            self.current = ()
            self.layout = None
            self.native_addresses = None
            self.count = 0

        def reserve(self,values):
            index = self.count%self.CHUNK_ROWS
            if index==0:
                if self.layout is None:
                    layout = []
                    end = 0
                    for dtype,value in zip(self.dtypes,values):
                        shape = (self.CHUNK_ROWS,*np.shape(value))
                        start = (end+63)&~63
                        end = start+math.prod(shape)*dtype.itemsize
                        layout.append((start,end,shape,dtype))
                    self.layout = tuple(layout),end
                layout,size = self.layout
                backing = self.storage.empty(size,dtype=np.uint8)
                self.current = tuple(backing[start:end].view(dtype).reshape(shape)
                                     for start,end,shape,dtype in layout)
                self.banks.append(self.current)
                self.native_addresses = None
            self.count += 1
            return self.current,index

        def append(self,values):
            arrays,index = self.reserve(values)
            for column,value in zip(arrays,values):
                column[index] = value
            return arrays,index

        def action_addresses(self):
            # Validate the exact destination ABI once per allocation.
            # The native writer is never given pointers to other layouts.
            if self.native_addresses is None:
                dtypes = (np.float32,np.int64,np.float32,np.float32)
                valid = (len(self.current)==4 and all(
                    a.shape==(self.CHUNK_ROWS,11) and a.dtype==np.dtype(dtype)
                    and a.flags.c_contiguous and a.flags.aligned and a.flags.writeable
                    for a,dtype in zip(self.current,dtypes)))
                self.native_addresses = (tuple(a.ctypes.data for a in self.current)
                                         if valid else False)
            return self.native_addresses

        def seal(self,column,padding_value):
            result = TypedActionField(padding_value=padding_value)
            result.parts = [(bank[column][:min(self.CHUNK_ROWS,
                                self.count-index*self.CHUNK_ROWS)],None)
                            for index,bank in enumerate(self.banks)]
            result.count = self.count
            return result

    focal_keys = (BufferKey.CONTINUOUS_ACTION,BufferKey.DISCRETE_ACTION,
                  BufferKey.CONTINUOUS_LOG_PROBS,BufferKey.DISCRETE_LOG_PROBS,
                  BufferKey.ACTION_MASK)
    list_keys = (ObsUtil.get_name_at(0),GroupObsUtil.get_name_at(0),
                 BufferKey.GROUPMATE_REWARDS,BufferKey.GROUP_CONTINUOUS_ACTION,
                 BufferKey.GROUP_DISCRETE_ACTION,BufferKey.GROUP_DONES)
    scalar_keys = (BufferKey.GROUP_REWARD,BufferKey.ENVIRONMENT_REWARDS,BufferKey.DONE)

    class Columns:
        """Collector-owned, learner-ready columns, not AgentExperience objects."""
        def __init__(self, retain,storage=None,numeric_rewards=False):
            self.storage = storage
            self.numeric_rewards = numeric_rewards
            self.buffer = AgentBuffer() if retain else None
            self.count = 0
            self.terminal = None
            if retain:
                self.numeric = numeric_rewards or (storage is not None and storage.numeric_rewards)
                self.team_refs = ([] if self.numeric and storage is not None and storage.reusable else None)
                self.lists = tuple(self.buffer[key] for key in
                                   (list_keys[:1] if self.team_refs is not None else
                                    list_keys if self.numeric else list_keys+scalar_keys))
                self.fixed_keys = focal_keys+scalar_keys if self.numeric else focal_keys
                dtypes = (np.float32,np.int64,np.float32,np.float32,np.float32)
                if self.numeric:
                    dtypes += (np.float32,np.float32,np.bool_)
                self.action_spans = [] if storage is not None and storage.reusable else None
                self.bank = (FixedColumnBank(dtypes[4:],storage)
                             if self.action_spans is not None else None)
                self.fixed = (None if self.bank is not None else
                              tuple(GrowingColumn(dtype,storage) for dtype in dtypes))
                # Group columns reference a single team snapshot; only
                # focal actions need independently owned numerical arrays.

        def __len__(self):
            return self.count

        def clear(self):
            self.__init__(self.buffer is not None,self.storage,self.numeric_rewards)

        def append(self, obs, mask, status, probs, index, team, excluded, group_reward, interrupted,
                   action_ref=None):
            self.count += 1
            reward,done = status[1],status[4]
            if self.team_refs is not None:
                # One reference per transition, not five independently
                # allocated group objects and five list appends.
                self.lists[0].append(obs)
                self.team_refs.append((team,excluded))
            else:
                for column,value in zip(self.lists,(obs,*(TeamGroupRow(team,excluded,i)
                        for i in range(5)),group_reward,reward,done)):
                    column.append(value)
            if self.bank is not None:
                if action_ref is None:
                    raise RuntimeError("Pooled experience is missing its retained action row.")
                arrays,row = action_ref
                spans = self.action_spans
                if spans and spans[-1][0] is arrays and spans[-1][2]==row:
                    spans[-1][2] += 1
                else:
                    spans.append([arrays,row,row+1])
                self.bank.append((mask,group_reward,reward,done))
            else:
                values = (status[2],status[3],probs.continuous[index],probs.discrete[index],mask,
                          group_reward,reward,done)
                for column,value in zip(self.fixed,values):
                    column.append(value)
            self.terminal = TerminalExperience(reward,group_reward,done,interrupted)

        def seal(self, agent, behavior, next_obs, next_group_obs, loss_mask):
            # Seal views of the original chunks. No reallocation or
            # copying of previously collected numerical rows.
            for index,key in enumerate(self.fixed_keys):
                padding = 1 if key==BufferKey.ACTION_MASK else 0
                if self.bank is None:
                    self.buffer[key] = self.fixed[index].seal(padding)
                elif index<4:
                    field = TypedActionField(padding_value=padding)
                    field.parts = [(arrays[index][start:stop],None)
                                   for arrays,start,stop in self.action_spans]
                    field.count = self.count
                    self.buffer[key] = field
                else:
                    self.buffer[key] = self.bank.seal(index-4,padding)
            if self.team_refs is not None:
                for column,key in enumerate(list_keys[1:]):
                    self.buffer[key] = TeamColumnField(self.team_refs,column)
            self.buffer[BufferKey.MASKS] = TypedActionField(loss_mask[:self.count])
            return PreparedPocaTrajectory(
                agent,behavior,TrajectoryExtent(self.count,self.terminal),
                next_obs,next_group_obs,
                all(self.buffer[BufferKey.GROUP_DONES][-1]),self.buffer)

    end_prefix = "Bees/FullTeamReturns/End/"
    duration_prefix = "Bees/FullTeamReturns/Duration/"
    curriculum_prefix = "Bees/FullTeamReturns/Curriculum/"
    probability_prefix = "Bees/FullTeamReturns/CurriculumProbability/"

    class FullTeamAgentManager(AgentManager):
        def __init__(self, *args, versions, retain_training=True, record_discard=None,
                     direct_prepared=False, shared_storage=None, numeric_rewards=False, **kwargs):
            super().__init__(*args, **kwargs)
            self._versions = versions
            self._sealed_versions = None
            self._retain_training = retain_training
            self._direct_prepared = direct_prepared
            self._shared_storage = shared_storage
            self._numeric_rewards = numeric_rewards
            self._direct_action_retention = (direct_prepared and retain_training
                and shared_storage is not None and shared_storage.reusable)
            self._action_streams = {}
            self._direct_groups = {}
            self._direct_unmasked = None
            self._direct_loss_mask = (np.ones(self._max_trajectory_length,dtype=np.bool_)
                                      if direct_prepared and retain_training else None)
            self._record_discard = record_discard or (lambda *args: None)
            self._pruned_team_steps = collections.Counter()
            self._historical_steps = 0
            self._team_totals = {}
            self._pending_team_segments = {}
            self._expected_team_ends = set()
            self._segment_ends = {}
            # Legacy collectors intercept stock trajectory publication.
            # The direct path seals prepared columns instead.
            self._trajectory_queues = [self]

        def _hold(self, trajectory, endpoint):
            if not self._retain_training:
                self._historical_steps += len(trajectory.steps)
                return
            worker, group, total = endpoint
            current = self._versions()
            if self._sealed_versions != current:
                self._sealed_versions = dict(current)
            # All segments from the same policy cohort share one immutable
            # provenance snapshot instead of allocating a dictionary each.
            self._pending_team_segments.setdefault((worker, group), []).append(
                (trajectory, total, self._sealed_versions)
            )

        def take_historical_steps(self):
            steps, self._historical_steps = self._historical_steps, 0
            return steps

        def put(self, trajectory):
            self._hold(trajectory, self._segment_ends[trajectory.agent_id])

        def _action_bank(self,agent):
            bank = self._action_streams.get(agent)
            if bank is None or bank.count==bank.CHUNK_ROWS:
                bank = self._action_streams[agent] = FixedColumnBank(
                    (np.float32,np.int64,np.float32,np.float32),self._shared_storage)
            return bank

        def _retain_action(self,agent,values):
            return self._action_bank(agent).append(values)

        def retain_mapped_actions(self,worker_id,agent_ids,packed):
            # The mapped GPU output is borrowed only during this call.
            # Write the sampled training fields directly into final
            # per-agent columns. Do not retain the environment action or
            # entropy, which this feed-forward collector never consumes.
            if (not self._direct_action_retention or
                    packed.shape!=(len(agent_ids),56)):
                raise RuntimeError("Invalid mapped training action retention.")
            from bees_native_observation_pack import available,retain_packed_action_rows
            count = len(agent_ids)
            if (count<8 or packed.dtype!=np.float32
                    or not packed.flags.c_contiguous or not available()):
                return tuple(self._retain_action((worker_id,int(agent)),
                                (row[:11],row[22:33],row[33:44],row[44:55]))
                             for agent,row in zip(agent_ids,packed))
            # Keep the per-agent streams (and their contiguous trajectory
            # spans) unchanged. Reserve all destination rows, then copy
            # the four final columns in one native call with no temporary
            # action matrix or per-field Python slice/write.
            sample = (packed[0,:11],packed[0,22:33],
                      packed[0,33:44],packed[0,44:55])
            addresses = np.empty((count,4),dtype=np.uintp)
            indices = np.empty(count,dtype=np.int32)
            refs = []
            eligible = True
            for i,agent in enumerate(agent_ids):
                bank = self._action_bank((worker_id,int(agent)))
                arrays,row = bank.reserve(sample)
                refs.append((arrays,row))
                address = bank.action_addresses()
                if address is False:
                    eligible = False
                else:
                    addresses[i] = address
                indices[i] = row
            if not eligible or not retain_packed_action_rows(
                    packed,addresses,indices,FixedColumnBank.CHUNK_ROWS):
                # A native rejection may have written a prefix. Overwrite
                # every reserved row using the exact original semantics.
                for (arrays,index),row in zip(refs,packed):
                    for column,value in zip(arrays,
                            (row[:11],row[22:33],row[33:44],row[44:55])):
                        column[index] = value
            return tuple(refs)

        @staticmethod
        def _training_log_probs(take):
            probs = take.get("log_probs")
            if probs is None:
                raise RuntimeError("Prepared Bees experience lacks behavior log probabilities.")
            return probs if isinstance(probs,LogProbsTuple) else probs.to_log_probs_tuple()

        def _clean_agent_data(self, agent):
            if not self._direct_prepared:
                return super()._clean_agent_data(agent)
            self._action_streams.pop(agent,None)
            # Feed-forward direct collectors have no previous-action or
            # recurrent-memory state in the template policy.
            for table in (self._experience_buffers,self._last_take_action_outputs,
                          self._last_step_result,self._episode_steps,self._episode_rewards):
                table.pop(agent,None)

        def _clear_group_status_and_obs(self, agent):
            if not self._direct_prepared:
                return super()._clear_group_status_and_obs(agent)
            group = self._direct_groups.pop(agent,None)
            if group is None:
                return
            for groups in (self._group_status,self._current_group_obs):
                members = groups.get(group)
                if members is not None:
                    members.pop(agent,None)
                    if not members:
                        del groups[group]

        def _direct_finish_segment(self, agent, endpoint, next_obs=None, next_group_obs=()):
            columns = self._experience_buffers.pop(agent,None)
            if columns is None or not len(columns):
                return
            if not self._retain_training:
                self._historical_steps += len(columns)
                return
            global_agent = get_global_agent_id(*agent)
            self._hold(columns.seal(global_agent,self._behavior_id,[next_obs],
                                    [[row] for row in next_group_obs],
                                    self._direct_loss_mask),endpoint)

        def _direct_count_frozen(self, decision_steps, terminal_steps, worker_id, previous_action):
            # Historical roles never enter PPO. Preserve the existing
            # segment accounting and terminal statistics without building
            # focal/group row tuples or visiting every decision twice.
            outputs = previous_action.outputs
            for local in previous_action.agent_ids:
                agent = (worker_id,int(local))
                if agent in self._last_step_result:
                    self._last_take_action_outputs[agent] = outputs
            for steps,done in ((terminal_steps,True),(decision_steps,False)):
                for i,local in enumerate(steps.agent_id):
                    agent = (worker_id,int(local))
                    prior = self._last_step_result.get(agent)
                    take = self._last_take_action_outputs.get(agent)
                    if not done:
                        self._last_step_result[agent] = (None,None,i)
                    if prior is not None and take is not None:
                        columns = self._experience_buffers.get(agent)
                        if columns is None:
                            columns = self._experience_buffers[agent] = Columns(
                                False,self._shared_storage,self._numeric_rewards)
                        columns.count += 1
                        if not done:
                            self._episode_steps[agent] += 1
                        if done or len(columns)>=self._max_trajectory_length:
                            self._direct_finish_segment(agent,self._segment_ends[agent])
                        if done:
                            self._stats_reporter.add_stat("Environment/Episode Length",
                                                          self._episode_steps.get(agent,0))
                            self._clean_agent_data(agent)
                    if done:
                        self._clear_group_status_and_obs(agent)

        def _direct_add_experiences(self, decision_steps, terminal_steps, worker_id, previous_action):
            if not self._retain_training:
                self._direct_count_frozen(decision_steps,terminal_steps,worker_id,previous_action)
                return
            # This path is restricted to feed-forward extrinsic POCA with
            # full observed team returns. It writes the lean learner fields
            # at collection time. No stock AgentExperience, AgentStatus,
            # per-agent previous-action memory, or trajectory rewalk.
            outputs = previous_action.outputs
            for local in previous_action.agent_ids:
                agent = (worker_id,int(local))
                if agent in self._last_step_result:
                    self._last_take_action_outputs[agent] = outputs
            terminal_agents = []
            for steps,done in ((terminal_steps,True),(decision_steps,False)):
                if not len(steps):
                    continue
                retain = self._retain_training
                if retain:
                    received = getattr(steps,"_bees_received_blocks",{})
                    obs_rows = received.get(0)
                    if obs_rows is None:
                        obs_rows = self._observation_packer().pack_rows(steps.obs[0])
                    masks = None
                    if not done and steps.action_mask is not None:
                        # Build the final float32 allow mask in one allocation.
                        # The previous concatenate/subtract made an additional
                        # boolean matrix and promoted the result to int64.
                        branches=steps.action_mask
                        masks=np.empty((len(steps),sum(mask.shape[1] for mask in branches)),
                                       dtype=np.float32)
                        start=0
                        for branch in branches:
                            end=start+branch.shape[1]
                            np.logical_not(branch,out=masks[:,start:end])
                            start=end
                rows = []
                # Preserve the vendor's two-phase group semantics:
                # terminal statuses are collected before terminal focal
                # rows, then ongoing statuses before ongoing focal rows.
                for i,local in enumerate(steps.agent_id):
                    agent = (worker_id,int(local))
                    group = (worker_id,int(steps.group_id[i]))
                    prior = self._last_step_result.get(agent)
                    take = self._last_take_action_outputs.get(agent)
                    status = action_ref = None
                    obs = obs_rows[i] if retain else None
                    mask = None if not retain or masks is None else masks[i]
                    if prior is not None and take is not None:
                        if retain:
                            prior_obs,prior_mask,index = prior
                            if self._direct_action_retention:
                                refs = take.get("_bees_action_refs")
                                if refs is None:
                                    # CPU/overflow compatibility output:
                                    # use the same final action stream.
                                    action = take["action"]
                                    probs = self._training_log_probs(take)
                                    action_ref = self._retain_action(agent,(
                                        action.continuous[index],action.discrete[index],
                                        probs.continuous[index],probs.discrete[index]))
                                else:
                                    action_ref = refs[index]
                                arrays,row = action_ref
                                continuous,discrete = arrays[0][row],arrays[1][row]
                            else:
                                action = take["action"]
                                continuous,discrete = action.continuous[index],action.discrete[index]
                            # The same immutable sampled row is referenced
                            # by focal and groupmate fields. The local
                            # publisher can borrow its original columns.
                            status = (prior_obs,steps.reward[i],continuous,discrete,done,action_ref)
                            self._group_status[group][agent] = status
                            self._current_group_obs[group][agent] = obs
                            self._direct_groups[agent] = group
                        else:
                            status = True
                    rows.append((agent,group,obs,mask,prior,take,status,action_ref))
                # Snapshot each group's references once for this phase.
                # The existing learner ABI still exposes focal-excluded
                # group columns; no groupmate experience objects exist.
                groups = {}
                for i,(agent,group,obs,mask,prior,take,status,action_ref) in enumerate(rows):
                    if not done:
                        self._last_step_result[agent] = (obs,mask,i)
                    else:
                        terminal_agents.append(agent)
                    if status is None:
                        continue
                    columns = self._experience_buffers.get(agent)
                    if columns is None:
                        columns = self._experience_buffers[agent] = Columns(
                            retain,self._shared_storage,self._numeric_rewards)
                    if retain:
                        prior_obs,prior_mask,index = prior
                        probs = None if action_ref is not None else self._training_log_probs(take)
                        if prior_mask is None:
                            if self._direct_unmasked is None:
                                self._direct_unmasked = np.ones(status[3].shape,dtype=np.float32)
                            prior_mask = self._direct_unmasked
                        team = groups.get(group)
                        if team is None:
                            team = groups[group] = TeamBoundaryRows.from_mapping(self._group_status[group])
                        columns.append(prior_obs,prior_mask,status,probs,index,team,
                                       team.positions[agent],steps.group_reward[i],
                                       bool(steps.interrupted[i]) if done else False,action_ref)
                    else:
                        columns.count += 1
                    if not done:
                        self._episode_steps[agent] += 1
                    if done or len(columns)>=self._max_trajectory_length:
                        next_group = ([value for identity,value in self._current_group_obs[group].items()
                                       if identity!=agent] if retain else ())
                        self._direct_finish_segment(agent,self._segment_ends[agent],obs,next_group)
                    if done:
                        self._stats_reporter.add_stat("Environment/Episode Length",
                                                      self._episode_steps.get(agent,0))
                        self._clean_agent_data(agent)
            for agent in terminal_agents:
                self._clear_group_status_and_obs(agent)

        def add_experiences(self, decision_steps, terminal_steps, worker_id, previous_action):
            self._segment_ends = {}
            try:
                for steps, terminal in ((terminal_steps, True), (decision_steps, False)):
                    for index, local_agent in enumerate(steps.agent_id):
                        agent = ((worker_id,int(local_agent)) if self._direct_prepared
                                 else get_global_agent_id(worker_id, local_agent))
                        group = int(steps.group_id[index])
                        raw = float(steps.group_reward[index])
                        if group <= 0:
                            raise RuntimeError("Full team returns require a real Unity agent group.")
                        result, total = _decode_explicit_outcome_marker(raw) if terminal else (None, raw)
                        if not math.isfinite(total):
                            raise RuntimeError("Nonfinite Unity cumulative team reward.")
                        if result is not None:
                            self._expected_team_ends.add((worker_id, group))
                        previous = self._team_totals.get(agent)
                        has_previous = agent in self._last_step_result
                        if has_previous and (previous is None or previous[:2] != (worker_id, group)):
                            raise RuntimeError("Unity team reward identity changed within a ship trajectory.")
                        # The initial observation precedes the first action and
                        # does not itself contribute a reward to any transition.
                        delta = total - previous[2] if has_previous else 0.0
                        # Retain the original explicit outcome marker for stock GhostTrainer.
                        steps.group_reward[index] = delta + (raw - total if result is not None else 0.0)
                        endpoint = (worker_id, group, total)
                        self._segment_ends[agent] = endpoint
                        if terminal:
                            self._team_totals.pop(agent, None)
                        else:
                            self._team_totals[agent] = endpoint
                if self._direct_prepared:
                    self._direct_add_experiences(decision_steps,terminal_steps,worker_id,previous_action)
                else:
                    super().add_experiences(decision_steps, terminal_steps, worker_id, previous_action)
            finally:
                self._segment_ends.clear()

        def record_environment_stats(self, env_stats, worker_id):
            finished = set()
            ordinary = {}
            durations = {}
            curricula = {}
            probabilities = {}
            for key, values in env_stats.items():
                if key.startswith(probability_prefix):
                    group = int(key[len(probability_prefix):])
                    if len(values) != 1 or not 0 <= float(values[0][0]) < 1:
                        raise RuntimeError("Invalid Unity curriculum sampling probability.")
                    probabilities[(worker_id, group)] = float(values[0][0])
                if key.startswith(curriculum_prefix):
                    group = int(key[len(curriculum_prefix):])
                    if len(values) != 1:
                        raise RuntimeError("Duplicate Unity curriculum completion record.")
                    value = float(values[0][0])
                    if not math.isfinite(value) or value != int(value) or not 129 <= value <= 8256:
                        raise RuntimeError("Invalid Unity curriculum completion record.")
                    curricula[(worker_id, group)] = int(value)
                if key.startswith(duration_prefix):
                    group = int(key[len(duration_prefix):])
                    if len(values) != 1 or not math.isfinite(float(values[0][0])) or float(values[0][0]) < 0:
                        raise RuntimeError('Invalid Unity battle duration record.')
                    durations[(worker_id, group)] = float(values[0][0])
            for key, values in env_stats.items():
                if key.startswith((duration_prefix, curriculum_prefix, probability_prefix)):
                    continue
                if not key.startswith(end_prefix):
                    ordinary[key] = values
                    continue
                group = int(key[len(end_prefix):])
                identity = (worker_id, group)
                if len(values) != 1 or not math.isfinite(float(values[0][0])):
                    raise RuntimeError("Invalid or duplicate Unity team completion record.")
                final_total = float(values[0][0])
                finished.add(identity)
                pruned = self._pruned_team_steps.pop(identity, 0)
                if pruned:
                    self._record_discard('pending_expired', pruned, durations.get(identity))
                for trajectory, endpoint, versions in self._pending_team_segments.pop(identity, ()):
                    if isinstance(trajectory,PreparedPocaTrajectory):
                        trajectory.observed_team_tail = final_total - endpoint
                        trajectory.collection_policy_versions = versions
                        trajectory.battle_duration_seconds = durations.get(identity)
                        trajectory.curriculum_battle_identity = curricula.get(identity)
                        trajectory.curriculum_battle_probability = probabilities.get(identity)
                        self.trajectory_queue.put(trajectory)
                    else:
                        self.trajectory_queue.put(ObservedTeamTrajectory(
                            trajectory, final_total - endpoint, versions, durations.get(identity),
                            curricula.get(identity), probabilities.get(identity),
                        ))
            expected = {identity for identity in self._expected_team_ends if identity[0] == worker_id}
            if not expected.issubset(finished):
                raise RuntimeError(
                    "Full team returns require a matching Unity player with authoritative team completion records."
                )
            self._expected_team_ends.difference_update(expected)
            super().record_environment_stats(ordinary, worker_id)

        def seal_policy_segments(self):
            # Policy synchronization must not relabel the old partial segment
            # or discard its genuine decisions just because the horizon was not reached.
            for agent, experiences in list(self._experience_buffers.items()):
                if not experiences:
                    continue
                endpoint = self._team_totals.get(agent)
                stored = self._last_step_result.get(agent)
                if endpoint is None or stored is None:
                    raise RuntimeError("Incomplete full-return segment at policy synchronization.")
                worker, group, _ = endpoint
                if self._direct_prepared:
                    group_id = (worker,group)
                    next_group = [obs for mate,obs in self._current_group_obs.get(group_id,{}).items()
                                  if mate!=agent] if self._retain_training else ()
                    self._direct_finish_segment(agent,endpoint,stored[0],next_group)
                    continue
                next_obs = stored[0].obs
                group_id = get_global_group_id(worker, group)
                next_group_obs = [
                    obs for mate, obs in self._current_group_obs.get(group_id, {}).items()
                    if mate != agent
                ]
                self._hold(Trajectory(
                    steps=experiences, agent_id=agent, next_obs=next_obs,
                    next_group_obs=next_group_obs, behavior_id=self._behavior_id,
                ), endpoint)
                self._experience_buffers[agent] = []

        def prune_team_returns(self, versions, max_lag):
            for identity, records in list(self._pending_team_segments.items()):
                current = []
                for record in records:
                    if _policy_versions_within_lag(versions, record[2], max_lag):
                        current.append(record)
                    else:
                        self._pruned_team_steps[identity] += len(record[0].steps)
                if current:
                    self._pending_team_segments[identity] = current
                else:
                    del self._pending_team_segments[identity]

        def clear_team_returns(self, worker_id=None, *, preserve_pending=False):
            # Stream cursors are not required by sealed trajectories;
            # their array views hold the storage leases independently.
            for agent in tuple(self._action_streams):
                if worker_id is None or agent[0]==worker_id:
                    del self._action_streams[agent]
            for agent, endpoint in list(self._team_totals.items()):
                if worker_id is None or endpoint[0] == worker_id:
                    del self._team_totals[agent]
            if not preserve_pending:
                for identity in list(self._pending_team_segments):
                    if worker_id is None or identity[0] == worker_id:
                        records = self._pending_team_segments.pop(identity)
                        self._record_discard('unfinished_reset', sum(len(record[0].steps) for record in records), None)
                for identity in list(self._pruned_team_steps):
                    if worker_id is None or identity[0] == worker_id:
                        self._record_discard('pending_expired', self._pruned_team_steps.pop(identity), None)
                if self._retain_training:
                    for agent, experiences in self._experience_buffers.items():
                        belongs = (worker_id is None or
                                   (agent[0]==worker_id if self._direct_prepared
                                    else agent.startswith(f'agent_{worker_id}-')))
                        if experiences and belongs:
                            self._record_discard('unfinished_reset', len(experiences), None)
                            experiences.clear()
            self._expected_team_ends = {
                identity for identity in self._expected_team_ends
                if worker_id is not None and identity[0] != worker_id
            }

        def end_episode(self):
            self.clear_team_returns()
            if self._direct_prepared:
                for agent in tuple(self._last_step_result):
                    self._clean_agent_data(agent)
                self._group_status.clear()
                self._current_group_obs.clear()
                self._direct_groups.clear()
            super().end_episode()

    return FullTeamAgentManager


def _clear_partial_trajectories(manager: Any, *, preserve_team_returns=False) -> None:
    """Clear every per-agent state fragment before a new policy starts acting.

    ML-Agents' AgentManager.end_episode() only iterates agents that already have an
    experience-buffer entry. An agent can still have cached decision/action state before
    its first experience has been appended, so relying on end_episode() can leave an old
    policy action paired with a new policy decision after synchronization.
    """
    state_names = (
        "_experience_buffers",
        "_last_take_action_outputs",
        "_last_step_result",
        "_episode_steps",
        "_episode_rewards",
    )
    group_state_names = ("_current_group_obs", "_group_status")

    for agent_manager in manager.agent_managers.values():
        clear_returns = getattr(agent_manager, "clear_team_returns", None)
        if clear_returns is not None:
            clear_returns(preserve_pending=preserve_team_returns)
        agent_ids = set()
        for name in state_names:
            values = getattr(agent_manager, name, None)
            if isinstance(values, Mapping):
                agent_ids.update(values.keys())
        for name in group_state_names:
            groups = getattr(agent_manager, name, None)
            if not isinstance(groups, Mapping):
                continue
            for values in groups.values():
                if isinstance(values, Mapping):
                    agent_ids.update(values.keys())

        for agent_id in agent_ids:
            agent_manager._clean_agent_data(agent_id)
            agent_manager._clear_group_status_and_obs(agent_id)


def _drain_queue(q: queue.Queue) -> None:
    while True:
        try:
            q.get_nowait()
        except queue.Empty:
            return


class ActorSession:
    def __init__(
        self,
        client: BrokerClient,
        session: Mapping[str, Any],
        *,
        actor_id: int,
        env_path: Path,
        local_base_port: int,
        torch_device: str,
        graphics: bool,
        stop: threading.Event,
        upload_queue_size: int,
        upload_workers: int = DEFAULT_UPLOAD_WORKERS,
        torch_threads: Optional[int] = None,
        startup_health: Optional[Callable[[str], None]] = None,
        runtime_progress: Optional[Callable[[], None]] = None,
        env_count_changed: Optional[Callable[[int], None]] = None,
        max_envs: Optional[int] = None,
    ) -> None:
        self.client = client
        self.session = session
        self.actor_id = actor_id
        self.env_path = env_path
        self.local_base_port = local_base_port
        self.torch_device = torch_device
        self.torch_threads = torch_threads
        self.graphics = graphics
        self.stop = stop
        self.session_id, self.env_count, self.central_run_options = _validate_session(session, actor_id)
        self.arenas_per_process=int(os.environ.get("BEES_LOCAL_ARENAS_PER_PROCESS","1"))
        if not 1<=self.arenas_per_process<=16:
            raise ValueError("Invalid local Unity arena population.")
        self.max_envs = max(MAX_LOCAL_UNITY_ENVS, self.env_count) if max_envs is None else max_envs
        if type(self.max_envs) is not int or not self.env_count <= self.max_envs <= 65536 - local_base_port:
            raise ValueError("Actor environment capacity exceeds its communicator port range.")
        actor_count = int(session["actor_count"])
        self.total_envs = actor_count * self.env_count
        self.worker_offset = actor_id * self.env_count
        self.control_epoch = 0
        self.policy_epoch = -1
        self.policy_versions: Dict[str, int] = {}
        self._prefetched_policies = {}
        self._snapshot_payloads = collections.OrderedDict()
        self._prefetch_lock = threading.Lock()
        self._prefetched_policy_count = 0
        self.templates: Dict[str, Any] = {}
        self._behavior_specs: Dict[str, Any] = {}
        self.manager = None
        self._state_changed = threading.Event()
        self._session_changed = threading.Event()
        self._stale = threading.Event()
        self._thread_error: queue.Queue = queue.Queue()
        if not 1 <= upload_workers <= 4:
            raise ValueError("upload_workers must be between 1 and 4")
        self.upload_workers = upload_workers
        self._active_upload_workers = upload_workers
        self._actual_inference_threads = None
        self._requested_inference_threads = None
        self._effective_actor_cpus = None
        self._requested_gather_index = 0
        self._actual_gather_index = 0
        # A negotiated pool uses actual machine memory as the storage gate.
        # Upload workers continue consuming this FIFO even under pressure.
        self._experience_pool_memory = None
        if session.get("experience_pool") is True:
            from bees_runtime_capacity import ExperiencePoolMemory
            self._experience_pool_memory = ExperiencePoolMemory.create()
        self._pool_supply_quarters = 4
        self._pool_supply_sample_ns = -1
        self._pool_blocked_workers = frozenset()
        self._pool_blocked_worker_seconds = 0.0
        self._pool_blocked_sample_at = time.monotonic()
        self._upload_queue: queue.Queue = queue.Queue(
            maxsize=0 if self._experience_pool_memory is not None else upload_queue_size)
        # Deferred cohorts are bounded by the completed decisions of workers
        # that have not been allowed to issue another STEP. The uploader,
        # not the rollout thread, promotes them when queue space opens.
        self._deferred_uploads = collections.deque()
        self._deferred_uploads_total = 0
        self._upload_blocked_seconds = 0.0
        self._upload_blocked_since = {}
        from multiprocessing import Pipe
        self._upload_wake_read, self._upload_wake_write = Pipe(duplex=False)
        self._upload_wake_pending = False
        self._upload_stop = threading.Event()
        # Count queued AND in-flight requests. An empty queue alone does not
        # permit downscale registration while an old worker's upload is in flight.
        self._upload_pending_lock = threading.Lock()
        self._upload_pending = 0
        self._upload_pending_workers = {}
        self._upload_inflight = 0
        self._upload_idle = threading.Event()
        self._upload_idle.set()
        self._watcher: Optional[threading.Thread] = None
        self._uploaders: List[threading.Thread] = []
        self._onnx_temp = tempfile.TemporaryDirectory(prefix=f"bees-wan-actor-{actor_id}-")
        self._current_env_config = None
        self._local_inference = None
        self._rollout_horizons: Dict[str, int] = {}
        throughput_path = os.environ.get(THROUGHPUT_METRICS_ENV, "").strip()
        self._throughput_metrics_path = (
            Path(throughput_path).expanduser().resolve() if throughput_path else None
        )
        self._throughput_lock = threading.Lock()
        diagnostic_setting = session.get("worker_diagnostics", True)
        if not isinstance(diagnostic_setting, bool):
            raise RuntimeError("WAN session has invalid worker_diagnostics setting")
        self._rollout_profiler = _RolloutStageProfiler(
            enabled=diagnostic_setting and os.environ.get("BEES_WAN_DIAGNOSTICS", "1") != "0"
        )
        self.client._rollout_profiler = (
            self._rollout_profiler if self._rollout_profiler.enabled else None
        )
        self._accepted_steps_total = 0
        self._discard_metrics_lock = threading.Lock()
        self._discard_metrics = collections.Counter()
        self._completed_unity_steps_total = 0
        self._completed_episode_steps = 0
        self._completed_episodes = 0
        self._staged_steps_total = 0
        self._staged_steps_per_sec = None
        self._last_staged_rate_sample = None
        self._accepted_trajectories_total = 0
        self._accepted_upload_requests_total = 0
        self._coalesced_upload_batches_total = 0
        self._accepted_steps_per_sec = None
        self._last_accepted_rate_sample = None
        self._learner_consumed_steps_total = 0
        self._learner_consumed_steps_per_sec = None
        self._last_throughput_write = 0.0
        self._session_failure_telemetry = None
        self._startup_health = startup_health
        self._runtime_progress = runtime_progress
        self._env_count_changed = env_count_changed
        self._step_wait_lock = threading.Lock()
        self._step_wait_started_monotonic: Optional[float] = None
        self._step_wait_sequence = 0
        self._step_stall_reported_sequence = -1
        self._step_diagnostic_stop = threading.Event()
        self._step_diagnostic_thread: Optional[threading.Thread] = None

    def _report_startup_phase(self, phase: str) -> None:
        callback = self._startup_health
        if callback is not None:
            callback(str(phase))

    def _report_runtime_progress(self) -> None:
        callback = self._runtime_progress
        if callback is not None:
            callback()

    def _begin_step_wait(self) -> int:
        with self._step_wait_lock:
            self._step_wait_sequence += 1
            sequence = self._step_wait_sequence
            self._step_wait_started_monotonic = time.monotonic()
            return sequence

    def _end_step_wait(self, sequence: int) -> None:
        with self._step_wait_lock:
            if sequence == self._step_wait_sequence:
                self._step_wait_started_monotonic = None

    def _unity_worker_diagnostics(self) -> str:
        manager = self.manager
        if manager is None:
            return "manager=none"
        details = []
        for local_worker_id, env_worker in enumerate(getattr(manager, "env_workers", ())):
            process = getattr(env_worker, "process", None)
            pid = getattr(process, "pid", None)
            try:
                alive = bool(process is not None and process.is_alive())
            except Exception:
                alive = False
            waiting = bool(getattr(env_worker, "waiting", False))
            closed = bool(getattr(env_worker, "closed", False))
            details.append(
                f"worker={local_worker_id + self.worker_offset} local={local_worker_id} "
                f"pid={pid if pid is not None else '-'} alive={alive} "
                f"waiting={waiting} closed={closed}"
            )
        return "; ".join(details) if details else "workers=none"

    def _step_diagnostic_loop(self) -> None:
        while not self._step_diagnostic_stop.wait(5.0):
            with self._step_wait_lock:
                started = self._step_wait_started_monotonic
                sequence = self._step_wait_sequence
                already_reported = self._step_stall_reported_sequence == sequence
            if started is None or already_reported:
                continue
            age = time.monotonic() - started
            if age < STEP_STALL_DIAGNOSTIC_SECONDS:
                continue
            print(
                f"[Bees WAN actor] manager.get_steps blocked for {age:.1f}s; " +
                self._unity_worker_diagnostics(),
                file=sys.stderr,
                flush=True,
            )
            # Capture the blocked Python frame as well as worker flags.
            # The flags alone cannot distinguish a transport read, GPU
            # reply, queue lock or resize handshake.
            import faulthandler
            faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
            with self._step_wait_lock:
                if self._step_wait_sequence == sequence:
                    self._step_stall_reported_sequence = sequence

    def _report_env_count_changed(self) -> None:
        callback = self._env_count_changed
        if callback is not None:
            callback(int(self.env_count))

    def _reconcile_env_count(self) -> bool:
        """Return True when rollout should pause briefly while live capacity changes."""
        return False

    def _retry_broker_unavailable(
        self,
        operation: Callable[[], Any],
        *,
        label: str,
    ) -> Any:
        """Keep the live Unity session intact across transient broker transport loss."""
        reported = False
        while not self.stop.is_set():
            try:
                return operation()
            except BrokerUnavailable as exc:
                if not reported:
                    print(
                        f"[Bees WAN actor] {label} paused while central trainer is unavailable: "
                        f"{exc}; keeping local Unity environments alive.",
                        file=sys.stderr,
                        flush=True,
                    )
                    reported = True
                self._report_runtime_progress()
                self._write_throughput_metrics()
                self.stop.wait(1.0)
        raise KeyboardInterrupt

    def _throughput_extra_metrics(self) -> Mapping[str, object]:
        return {}

    def _write_throughput_metrics(self, *, force: bool = False) -> None:
        path = self._throughput_metrics_path
        if path is None:
            return
        now = time.monotonic()
        upload_lock = getattr(self, "_upload_pending_lock", None)
        if upload_lock is not None:
            with upload_lock:
                upload_pending = self._upload_pending
                upload_inflight = self._upload_inflight
                deferred = len(self._deferred_uploads)
                deferred_total = self._deferred_uploads_total
                blocked = len(self._upload_blocked_since)
                blocked_seconds = self._upload_blocked_seconds + sum(
                    max(0.,now-start) for start in self._upload_blocked_since.values())
                pool_memory = self._experience_pool_memory
                pool_metrics = ({
                    "experience_pool_headroom_bytes": pool_memory.available,
                    "experience_pool_reserve_bytes": pool_memory.reserve,
                    "experience_pool_blocked_workers": len(self._pool_blocked_workers),
                    "experience_pool_blocked_worker_seconds_total": self._pool_blocked_worker_seconds
                        + max(0.,now-self._pool_blocked_sample_at)*len(self._pool_blocked_workers),
                } if pool_memory is not None else {})
        else:
            upload_pending = upload_inflight = deferred = deferred_total = blocked = 0
            blocked_seconds = 0.0
            pool_metrics = {}
        with self._throughput_lock:
            if not force and now - self._last_throughput_write < 1.0:
                return
            staged_previous = self._last_staged_rate_sample
            if staged_previous is not None:
                elapsed = now - staged_previous[0]
                if elapsed >= 0.5:
                    delta = self._staged_steps_total - staged_previous[1]
                    if delta < 0:
                        self._staged_steps_per_sec = None
                    else:
                        sampled = delta / elapsed
                        self._staged_steps_per_sec = (
                            sampled if self._staged_steps_per_sec is None
                            else 0.25 * sampled + 0.75 * self._staged_steps_per_sec
                        )
            self._last_staged_rate_sample = (now, self._staged_steps_total)
            previous = self._last_accepted_rate_sample
            if previous is not None:
                elapsed = now - previous[0]
                if elapsed >= 0.5:
                    increment = self._accepted_steps_total - previous[1]
                    if increment < 0:
                        self._accepted_steps_per_sec = None
                    else:
                        rate = increment / elapsed
                        self._accepted_steps_per_sec = (
                            rate if self._accepted_steps_per_sec is None
                            else 0.25 * rate + 0.75 * self._accepted_steps_per_sec
                        )
            self._last_accepted_rate_sample = (now, self._accepted_steps_total)
            payload = {
                "pid": os.getpid(),
                "env_count": self.env_count,
                "staged_steps_total": self._staged_steps_total,
                "completed_unity_steps_total": self._completed_unity_steps_total,
                "completed_episode_steps_total": self._completed_episode_steps,
                "completed_agent_episodes_total": self._completed_episodes,
                "accepted_steps_total": self._accepted_steps_total,
                "accepted_trajectories_total": self._accepted_trajectories_total,
                "learner_consumed_steps_total": self._learner_consumed_steps_total,
                "upload_queue_depth": self._upload_queue.qsize(),
                "upload_pending_batches": upload_pending,
                "upload_inflight_requests": upload_inflight,
                "upload_deferred_batches": deferred,
                "upload_deferred_batches_total": deferred_total,
                "upload_blocked_workers": blocked,
                "upload_blocked_worker_seconds_total": blocked_seconds,
                **pool_metrics,
                "upload_workers": getattr(self, "upload_workers", 1),
                "active_upload_workers": self._active_upload_workers,
                "inference_threads": self._actual_inference_threads,
                "effective_actor_cpus": self._effective_actor_cpus,
                "inference_gather_microseconds": READY_GATHER_MICROSECONDS[self._actual_gather_index],
                "worker_diagnostics_enabled": self._rollout_profiler.enabled,
                "prefetched_policy_activations_total": self._prefetched_policy_count,
                "accepted_upload_requests_total": getattr(self, "_accepted_upload_requests_total", 0),
                "coalesced_upload_batches_total": getattr(self, "_coalesced_upload_batches_total", 0),
            }
            if self._staged_steps_per_sec is not None:
                payload["staged_steps_per_sec"] = self._staged_steps_per_sec
            if self._accepted_steps_per_sec is not None:
                payload["accepted_steps_per_sec"] = self._accepted_steps_per_sec
            if self._learner_consumed_steps_per_sec is not None:
                payload["learner_consumed_steps_per_sec"] = (
                    self._learner_consumed_steps_per_sec
                )
            failure_snapshot = getattr(self._session_failure_telemetry, "snapshot", None)
            if callable(failure_snapshot):
                payload.update(failure_snapshot())
            payload.update(self.client.traffic_snapshot())
            payload.update(self.client.encoding_snapshot())
            payload.update(self._throughput_extra_metrics())
            profile = self._rollout_profiler.snapshot()
            if profile:
                payload["rollout_profile"] = profile
            try:
                atomic_write_text(
                    path,
                    json.dumps(payload, sort_keys=True) + "\n",
                    encoding="utf-8",
                )
                self._last_throughput_write = now
            except OSError:
                # Metrics are advisory. Never stop training because status publication failed.
                return

    def _record_accepted_trajectories(
        self, trajectories: Sequence[Any], *, original_batches: int = 1
    ) -> None:
        step_count = _trajectory_step_count(trajectories)
        with self._throughput_lock:
            self._accepted_steps_total += step_count
            self._accepted_trajectories_total += len(trajectories)
            self._accepted_upload_requests_total = getattr(
                self, "_accepted_upload_requests_total", 0
            ) + 1
            self._coalesced_upload_batches_total = getattr(
                self, "_coalesced_upload_batches_total", 0
            ) + original_batches - 1
        self._write_throughput_metrics()

    def close(self) -> None:
        # On intentional elastic retirement the rollout producer has stopped,
        # but the registered actor still owns its already staged uploads.
        # Let those requests drain before the caller releases the broker slot.
        # Session failures and central generation changes cannot safely drain.
        if (self.stop.is_set() and self.session.get("explicit_actor_retirement") is True
                and not self._session_changed.is_set() and self._uploaders):
            if not self._upload_idle.wait(timeout=10.0):
                with self._upload_pending_lock:
                    pending = self._upload_pending
                print(f"[Bees WAN actor] retirement drain timed out with {pending} pending uploads; "
                      "closing the session", file=sys.stderr, flush=True)
        self._upload_stop.set()
        self._step_diagnostic_stop.set()
        if self.manager is not None:
            try:
                finish = getattr(self.manager,"_bees_finish_inference",None)
                if finish is not None:
                    try:
                        finish()
                    except Exception as exc:
                        # A failed inference session is already being
                        # retired. Still reclaim every Unity subprocess.
                        print(f"[Bees WAN actor] inference drain during shutdown: {exc}",
                              file=sys.stderr,flush=True)
                self.manager.close()
            except Exception as exc:
                print(
                    "[Bees WAN actor] ML-Agents manager shutdown failed; "
                    f"checking for detached Unity environments: {type(exc).__name__}: {exc}",
                    file=sys.stderr,
                    flush=True,
                )
            finally:
                self.manager = None
                _terminate_detached_actor_unity(
                    self.env_path,
                    self.local_base_port,
                    reason="session shutdown", port_count=self.max_envs,
                )
        if self._watcher is not None:
            self._watcher.join(timeout=2.0)
        for uploader in self._uploaders:
            uploader.join(timeout=2.0)
        # Uploaders close their thread-local connections before exit. Never
        # interrupt an in-flight request from this shutdown thread.
        if all(not uploader.is_alive() for uploader in self._uploaders):
            self.client.close()
            self._upload_wake_read.close()
            self._upload_wake_write.close()
        if self._step_diagnostic_thread is not None:
            self._step_diagnostic_thread.join(timeout=2.0)
        self._rollout_profiler.maybe_report(force=True)
        self._write_throughput_metrics(force=True)
        if self._local_inference is not None:
            self._local_inference.close()
            self._local_inference = None
        self._onnx_temp.cleanup()

    def _remote_run_options(self) -> Any:
        options = copy.deepcopy(self.central_run_options)
        from bees_wan_transport import curriculum_from_options, curriculum_actor_args
        if curriculum_from_options(options) is not None:
            options.env_settings.env_args = curriculum_actor_args(
                options, self.session.get("curriculum_stage"),
                self.session.get("curriculum_replay_probability"))
        if "BEES_LOCAL_ARENAS_PER_PROCESS" in os.environ:
            args=list(options.env_settings.env_args or [])
            if any(arg=="--bees-rl-arenas-per-env" or arg.startswith("--bees-rl-arenas-per-env=")
                   for arg in args):
                raise ValueError("Native local arena grouping must not conflict with frozen environment arguments.")
            args.append("--bees-rl-arenas-per-env="+str(self.arenas_per_process))
            options.env_settings.env_args=args
        options.env_settings.env_path = str(self.env_path)
        options.env_settings.base_port = self.local_base_port
        options.env_settings.num_envs = self.env_count
        # Remote actors are intentionally long-lived. Preserve ML-Agents' rolling restart-rate
        # guard, but do not let isolated Unity failures accumulate into a permanent lifetime cap.
        # Rapid repeated failures still exceed restarts_rate_limit_n/period and fail the actor.
        options.env_settings.max_lifetime_restarts = -1
        options.env_settings.seed = _resolve_actor_seed(
            int(options.env_settings.seed),
            session_id=self.session_id,
            worker_offset=self.worker_offset,
            # Future live growth must not overflow Unity's int32 seed field.
            env_count=self.max_envs,
        )
        options.engine_settings.no_graphics = not self.graphics
        from bees_wan_transport import supports_full_team_returns

        if (self.session.get("prepared_poca_trajectories") is True
                and options.behaviors
                and all(supports_full_team_returns(settings) for settings in options.behaviors.values())):
            options.env_settings.env_args = [
                *(options.env_settings.env_args or []), "--bees-full-team-returns",
            ]
        if not self.graphics:
            # A simulation population supplies parallelism across players;
            # do not create a host-sized Unity JobQueue in every process.
            options.env_settings.env_args = [
                *(options.env_settings.env_args or []), "-job-worker-count", "1",
                "--bees-grpc-single-poller",
            ]
        options.torch_settings.device = self.torch_device
        return options

    def _ensure_unity_timer_directory(self) -> Path:
        data_directory = self.env_path.parent / f"{self.env_path.stem}_Data"
        timer_directory = data_directory / "ML-Agents" / "Timers"
        timer_directory.mkdir(parents=True, exist_ok=True)
        return timer_directory

    def _run_logs_dir(self, options: Any) -> str:
        managed_log_dir = os.environ.get("BEES_TRAINING_LOG_DIR", "").strip()
        if managed_log_dir:
            run_root = Path(managed_log_dir).expanduser().resolve()
            session_key = hashlib.sha256(
                self.session_id.encode("utf-8")
            ).hexdigest()[:16]
            log_dir = run_root / (
                f"actor-{self.actor_id}-session-{session_key}"
            )
            log_dir.mkdir(parents=True, exist_ok=True)
            return str(log_dir)
        return str(options.checkpoint_settings.run_logs_dir)

    @staticmethod
    def _print_player_log_tails(run_logs_dir: str, *, lines: int = 80) -> None:
        root = Path(run_logs_dir)
        logs = sorted(root.glob("Player-*.log"))
        if not logs:
            print(
                f"[Bees WAN actor] no Unity Player-*.log files found in {root}.",
                file=sys.stderr,
            )
            return
        for log_path in logs:
            try:
                text = log_path.read_text(encoding="utf-8", errors="replace")
            except OSError as exc:
                print(
                    f"[Bees WAN actor] could not read {log_path}: {exc}",
                    file=sys.stderr,
                )
                continue
            tail = text.splitlines()[-lines:]
            print(
                f"[Bees WAN actor] Unity log tail {log_path}:",
                file=sys.stderr,
            )
            for line in tail:
                print(line, file=sys.stderr)

    def _initial_control(self) -> Mapping[str, Any]:
        deadline = time.monotonic() + max(30.0, float(self.central_run_options.env_settings.timeout_wait))
        while not self.stop.is_set() and time.monotonic() < deadline:
            record = self.client.control(self.session_id, self.control_epoch)
            if record is not None:
                if record.get("kind") != "reset" or int(record.get("epoch", 0)) <= 0:
                    raise RuntimeError("WAN actor initial central control record must be a reset")
                return record
            time.sleep(0.1)
        raise BrokerUnavailable(
            "WAN actor timed out waiting for initial central reset"
        )

    def start(self) -> None:
        import mlagents.trainers
        import mlagents.trainers.learn as learn
        from mlagents.torch_utils import torch, set_torch_config
        from mlagents.trainers.agent_processor import AgentManager
        from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers
        from mlagents.trainers.stats import StatsReporter
        from mlagents.trainers.subprocess_env_manager import SubprocessEnvManager
        from bees_mlagents_learn import (
            _install_batched_inference,
            _install_fast_env_manager,
            _install_sampled_worker_timers,
            WORKER_TIMER_SAMPLE_STEPS,
        )

        if mlagents.trainers.__version__ != wan.EXPECTED_MLAGENTS_VERSION:
            raise RuntimeError(
                f"WAN actor requires ML-Agents {wan.EXPECTED_MLAGENTS_VERSION}; "
                f"installed={mlagents.trainers.__version__}."
            )
        _install_sampled_worker_timers()
        _install_batched_inference(
            cpu_inference=False,
            stage_profiler=self._rollout_profiler if self._rollout_profiler.enabled else None,
        )
        _install_fast_env_manager(
            stage_profiler=self._rollout_profiler if self._rollout_profiler.enabled else None
        )
        self._report_startup_phase("preparing-session")
        # A previous ML-Agents session can leave Unity alive because Unity is deliberately
        # launched in its own POSIX session. Reclaim this worker's reserved ports before
        # constructing the next manager so stale players cannot consume CPU or block startup.
        _terminate_detached_actor_unity(
            self.env_path,
            self.local_base_port,
            reason="session startup", port_count=self.max_envs,
        )
        options = self._remote_run_options()
        run_logs_dir = self._run_logs_dir(options)
        # Configure CPU intra-op parallelism before constructing the actor.
        from bees_runtime_capacity import cpu_and_memory
        cpus, _ = cpu_and_memory()
        actor_budget=os.environ.get("BEES_ACTOR_CPU_BUDGET")
        if actor_budget is not None:
            cpus=min(cpus,max(1,int(actor_budget)))
        self._effective_actor_cpus=cpus
        self._active_upload_workers=min(self._active_upload_workers,cpus)
        # An actor with N Unity environments needs CPU for those workers as
        # well as its uploader and inference. Honor explicit caller sizing,
        # but never silently use a whole-host BLAS pool in a smaller lease.
        if self.torch_threads is None:
            inference_threads = (max(1, cpus - self.env_count - self._active_upload_workers)
                                 if self.torch_device == "cpu" else 1)
        else:
            inference_threads = min(cpus, self.torch_threads)
        torch.set_num_threads(inference_threads)
        if torch.get_num_interop_threads() != 1:
            torch.set_num_interop_threads(1)
        set_torch_config(options.torch_settings)
        self._actual_inference_threads=torch.get_num_threads()
        self._requested_inference_threads=self._actual_inference_threads
        print(
            f"[Bees WAN actor] PyTorch intra-op threads={torch.get_num_threads()}"
            f" ({'explicit' if self.torch_threads is not None else 'default'}).",
            flush=True,
        )
        # ML-Agents may have installed a global CUDA default-device hook.
        # CPU is already PyTorch's native default; removing the hook keeps
        # CPU allocations correct without paying its cost on every torch call.
        # CUDA actors still need their explicitly selected default device.
        actor_device = str(options.torch_settings.device or "cpu")
        if torch.device(actor_device).type == "cpu":
            torch.set_default_device(None)
        else:
            torch.set_default_device(actor_device)
        np.random.seed(int(options.env_settings.seed))
        torch.manual_seed(int(options.env_settings.seed))

        inference_directory = os.environ.get(LOCAL_INFERENCE_ENV)
        if inference_directory:
            if torch.device(actor_device).type != "cpu":
                raise RuntimeError("Shared local GPU collectors must not own CUDA contexts.")
            self._local_inference = LocalInferencePool(Path(inference_directory), self._rollout_profiler)
            # The shared GPU owner already batches across collectors.
            # Do not hold a ready Unity player for another player locally.
            self._requested_gather_index = 0
        self._ensure_unity_timer_directory()
        factory = learn.create_environment_factory(
            options.env_settings.env_path,
            options.engine_settings.no_graphics,
            options.engine_settings.no_graphics_monitor,
            options.env_settings.seed,
            options.env_settings.num_areas,
            options.env_settings.timeout_wait,
            options.env_settings.base_port,
            options.env_settings.env_args,
            run_logs_dir,
        )
        factory = _profile_environment_factory(factory)
        from bees_wan_transport import hybrid_self_play_ratio, curriculum_from_options
        hybrid_ratio = hybrid_self_play_ratio(options)
        if hybrid_ratio is not None:
            curriculum = curriculum_from_options(options)
            factory = _hybrid_environment_factory(factory, hybrid_ratio, bool(curriculum and any(
                "self_play" in stage for stage in curriculum["stages"])))
        lightweight = ((os.name == "posix" and self._local_inference is not None
                and os.environ.get("BEES_LOCAL_TRAJECTORY_UPLOAD") == "1")
                or (os.name in ("posix", "nt")
                    and os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"
                    and self.session.get("external_trajectory_buffers") is True))
        # Native headless lightweight collectors use independent arena
        # communication by default. Keep an explicit diagnostic override;
        # unsupported communicator modes retain their existing path.
        tagged = os.environ.get("BEES_TAGGED_ARENA_TRANSPORT",
                                "1" if lightweight and not self.graphics else "0")
        if tagged not in ("0", "1"):
            raise ValueError("Invalid BEES_TAGGED_ARENA_TRANSPORT setting.")
        if tagged == "1" and (not lightweight or self.graphics):
            raise RuntimeError("Tagged arena transport requires a headless lightweight communicator.")
        if lightweight:
            from bees_lightweight_unity_communicator import create_manager
            storage = self.client._collector_shared_storage
            observation_store = None
            if (tagged == "1" and self._local_inference is not None
                    and storage is not None and storage.reusable
                    and self.session.get("local_segmented_observations") is True
                    and self.client._native_block_trajectory_observations):
                from bees_wan_transport import CollectorObservationStore
                observation_store = CollectorObservationStore(storage)
            self.manager = create_manager(factory, options, self.env_count,
                                          WORKER_TIMER_SAMPLE_STEPS,
                                          arena_count=self.arenas_per_process if tagged == "1" else 0,
                                          observation_store=observation_store,
                                          retire_shared_mapping=(self._local_inference.retire_mapping
                                              if os.name=="nt" and self._local_inference is not None else None),
                                          local_cpu_mapping=(tagged == "1" and self.torch_device == "cpu"
                                              and self._local_inference is None
                                              and os.environ.get("BEES_HUB_REMOTE_LEASE") == "1"))
            print("[Bees WAN actor] Using " + ("tagged arena" if tagged == "1" else "lightweight")
                  + " spawned Unity communicators.", flush=True)
        else:
            self.manager = SubprocessEnvManager(factory, options, self.env_count)
        self.manager._bees_upload_blocked_workers = self._blocked_upload_workers
        self.manager._bees_upload_blocked_snapshot = self._upload_blocked_snapshot
        self.manager._bees_upload_wake_reader = self._upload_wake_read
        self.manager._bees_rollout_interrupted = self._rollout_interrupted
        if self._local_inference is not None:
            self.manager._bees_async_inference_allowed = lambda: (
                self._allow_early_dispatch() and not self._rollout_interrupted())

        self._report_startup_phase("waiting-initial-control")
        control = self._retry_broker_unavailable(
            self._initial_control,
            label="initial control",
        )
        self.control_epoch = int(control["epoch"])
        from bees_wan_transport import curriculum_env_config
        self._current_env_config = curriculum_env_config(
            self.central_run_options, control.get("config"), self.session)
        print(
            f"[Bees WAN actor] launching {self.env_count} Unity environments "
            f"base_port={options.env_settings.base_port} logs={run_logs_dir}.",
            flush=True,
        )
        self._report_startup_phase("starting-unity")
        try:
            self.manager.reset(config=self._current_env_config)
        except Exception:
            self._print_player_log_tails(run_logs_dir)
            raise
        _remap_manager_initial_steps(self.manager, self.worker_offset)

        behavior_specs = self.manager.training_behaviors
        if not behavior_specs:
            raise RuntimeError("WAN actor Unity environments expose no trainable behaviors")
        if hybrid_ratio is not None:
            behavior_specs = _expand_hybrid_behavior_specs(behavior_specs, hybrid_ratio)
        self._behavior_specs = dict(behavior_specs)

        actor = self
        class _DiscardingActorStatsReporter(StatsReporter):
            """Keep only bounded, additive episode-length counters in actors.

            StatsReporter.add_stat appends to process-global lists that only
            StatsReporter.write_stats clears. WAN actors have no trainer stats
            writer: Exeter receives trajectories and owns training summaries.
            Entropy and episode statistics would otherwise accumulate forever.
            """

            def add_stat(self, key: str, value: float, aggregation=None) -> None:
                if key == "Environment/Episode Length" and math.isfinite(value) and value >= 0:
                    with actor._throughput_lock:
                        actor._completed_episode_steps += int(value)
                        actor._completed_episodes += 1

            def set_stat(self, key: str, value: float) -> None:
                pass

        prepared_behaviors = set()
        from bees_wan_transport import supports_prepared_poca, supports_full_team_returns, is_current_self_play_behavior

        full_team_returns = "--bees-full-team-returns" in (options.env_settings.env_args or [])
        manager_type = _compact_observation_manager_type(
            _full_team_agent_manager_type() if full_team_returns else AgentManager)
        if full_team_returns:
            print("[Bees WAN actor] observed full-team Monte Carlo returns enabled.", flush=True)

        for behavior_id, spec in behavior_specs.items():
            parsed = BehaviorIdentifiers.from_name_behavior_id(behavior_id)
            trainer_settings = options.behaviors[parsed.brain_name]
            if (self.session.get("prepared_poca_trajectories") is True
                    and supports_prepared_poca(trainer_settings)):
                prepared_behaviors.add(behavior_id)
            template = _build_template_policy(
                behavior_id,
                spec,
                options,
                seed=(int(options.env_settings.seed) + parsed.team_id) & MAX_UNITY_SEED,
            )
            if self._rollout_profiler.enabled:
                # A thin delegate measures PyTorch forward without modifying actions.
                original_forward = template.actor.get_action_and_stats

                def profiled_forward(*args, _forward=original_forward, **kwargs):
                    started = time.perf_counter()
                    try:
                        return _forward(*args, **kwargs)
                    finally:
                        self._rollout_profiler.observe(
                            "policy_forward", time.perf_counter() - started
                        )

                template.actor.get_action_and_stats = profiled_forward
            horizon = rollout_horizon(trainer_settings, self.total_envs)
            manager = manager_type(
                template,
                behavior_id,
                _DiscardingActorStatsReporter(f"WANActor{self.actor_id}/{behavior_id}"),
                horizon,
                threaded=False,
                compact_observations=(
                    behavior_id in prepared_behaviors
                    and self.session.get("external_trajectory_buffers") is True
                    and len(spec.observation_specs) == 1
                    and len(spec.observation_specs[0].shape) == 1),
                block_observations=lambda: self.client._native_block_trajectory_observations,
                **({
                    "versions": lambda: self.policy_versions,
                    "retain_training": hybrid_ratio is None or is_current_self_play_behavior(behavior_id),
                    "direct_prepared": (behavior_id in prepared_behaviors
                        and self.client._typed_trajectory_actions
                        and self.session.get("external_trajectory_buffers") is True
                        and len(spec.observation_specs)==1
                        and tuple(spec.observation_specs[0].shape)==(7743,)
                        and spec.action_spec.continuous_size==11
                        and spec.action_spec.discrete_size==11
                        and supports_full_team_returns(trainer_settings)),
                    "shared_storage": self.client._collector_shared_storage,
                    "numeric_rewards": self.client._network_numeric_publication,
                    "record_discard": self._record_collector_discard,
                } if full_team_returns else {}),
            )
            self._rollout_horizons[behavior_id] = horizon
            self.templates[behavior_id] = template
            self.manager.set_agent_manager(behavior_id, manager)
            self.manager.set_policy(behavior_id, template)

        remote_cpu = (self._local_inference is None and self.torch_device == "cpu"
                      and os.environ.get("BEES_HUB_REMOTE_LEASE") == "1")
        if (self._local_inference is not None or remote_cpu) and hasattr(self.manager.step_queue,"inference_only_behaviors"):
            self.manager.step_queue.inference_only_behaviors = frozenset(
                behavior for behavior,manager in self.manager.agent_managers.items()
                if getattr(manager,"_direct_prepared",False) and not manager._retain_training)
        if remote_cpu and hasattr(self.manager.step_queue, "retained_behaviors"):
            self.manager.step_queue.retained_behaviors = frozenset(
                behavior for behavior,manager in self.manager.agent_managers.items()
                if getattr(manager, "_direct_prepared", False))
        if getattr(self.manager.step_queue,"observation_store",None) is not None:
            self.manager.step_queue.stored_behaviors = frozenset(
                behavior for behavior,manager in self.manager.agent_managers.items()
                if getattr(manager,"_direct_prepared",False) and manager._retain_training)
        self.client._prepared_poca_behaviors = frozenset(prepared_behaviors)
        self._report_startup_phase("registering-session")
        registration = {
            "session_id": self.session_id,
            "actor_id": self.actor_id,
            "control_epoch": self.control_epoch,
            "behavior_specs": dict(behavior_specs),
        }
        self._retry_broker_unavailable(
            lambda: self.client.register(registration),
            label="registration",
        )
        reset_ack = {
            "session_id": self.session_id,
            "actor_id": self.actor_id,
            "control_epoch": self.control_epoch,
        }
        self._retry_broker_unavailable(
            lambda: self.client.reset_ack(reset_ack),
            label="initial reset acknowledgement",
        )
        self._report_startup_phase("synchronizing-policy")
        while not self._retry_broker_unavailable(
            lambda: self._synchronize_state(require_policy=True),
            label="initial policy synchronization",
        ):
            if self.stop.wait(0.01):
                raise KeyboardInterrupt

        self._uploaders = [
            threading.Thread(
                target=self._upload_loop,
                args=(index,),
                name=f"bees-wan-upload-{index}",
                daemon=True,
            )
            for index in range(self.upload_workers)
        ]
        self._watcher = threading.Thread(target=self._watch_loop, name="bees-wan-watch", daemon=True)
        self._step_diagnostic_thread = threading.Thread(
            target=self._step_diagnostic_loop,
            name="bees-wan-step-diagnostic",
            daemon=True,
        )
        for uploader in self._uploaders:
            uploader.start()
        self._watcher.start()
        self._step_diagnostic_thread.start()
        print(
            f"[Bees WAN actor] joined session={self.session_id} actor={self.actor_id} "
            f"workers={self.worker_offset}-{self.worker_offset + self.env_count - 1} "
            f"local_envs={self.env_count} total_envs={self.total_envs} "
            f"rollout_horizons={self._rollout_horizons} device={self.torch_device}."
        )
        self._write_throughput_metrics(force=True)

    def _write_onnx(self, behavior: str, payload: Mapping[str, Any]) -> Path:
        model_bytes = payload.get("model_bytes")
        expected = payload.get("model_sha256")
        if not isinstance(model_bytes, bytes) or not isinstance(expected, str):
            raise RuntimeError("Frozen WAN policy payload is malformed")
        actual = hashlib.sha256(model_bytes).hexdigest()
        if actual != expected:
            raise RuntimeError("Frozen WAN policy failed model SHA-256 verification")
        safe = hashlib.sha256(behavior.encode("utf-8")).hexdigest()[:12]
        path = Path(self._onnx_temp.name) / f"{safe}-{actual[:24]}.onnx"
        if path.exists():
            if hashlib.sha256(path.read_bytes()).hexdigest() != actual:
                raise RuntimeError("Frozen WAN policy cache conflicts with immutable model identity")
        else:
            path.write_bytes(model_bytes)
        return path

    def _policy_snapshot(self, behavior, version, digest):
        # The broker's state pairs each role version with its verified
        # transport digest. Reuse immutable payloads across current roles,
        # but never substitute another role's numerical version blindly.
        if digest is not None:
            with self._prefetch_lock:
                cached = self._snapshot_payloads.get(digest)
                if cached is not None:
                    self._snapshot_payloads.move_to_end(digest)
                    return {**cached, "_bees_wire_version": version}
        if getattr(self.client,"_policy_cache",None) is not None:
            payload = self.client.policy(self.session_id,behavior,-1,
                                         expected_digest=digest,expected_version=version)
        else:
            payload = self.client.policy(self.session_id,behavior,-1)
        if payload is not None and payload.get("_bees_wire_version") == version:
            actual = payload.get("_bees_wire_sha256")
            if digest is not None and actual != digest:
                return None
            if actual is not None:
                with self._prefetch_lock:
                    self._snapshot_payloads[actual] = payload
                    self._snapshot_payloads.move_to_end(actual)
                    while len(self._snapshot_payloads) > 4:
                        self._snapshot_payloads.popitem(last=False)
        return payload

    def _prefetch_policy_cohort(self, state):
        """Watcher-owned network work; never mutate the live inference model."""
        if (self._stale.is_set()
                or self.session.get("max_policy_lag",0)<=0
                or state.get("control_epoch")!=self.control_epoch):
            return
        versions=state.get("policy_versions")
        if not isinstance(versions,Mapping) or set(versions)!=set(self.policy_versions):
            return
        if not _policy_versions_within_lag(versions, self.policy_versions, self.session["max_policy_lag"]):
            return
        # A watcher uses its own IPC connection. It must never read an
        # outstanding inference reply from the rollout thread's connection.
        if self._local_inference is not None:
            connection = None
            try:
                connection = LocalInferenceClient(Path(os.environ[LOCAL_INFERENCE_ENV]))
                digests = state.get("policy_digests", {})
                requested = set()
                for name, version in sorted(versions.items()):
                    if self.stop.is_set() or self._upload_stop.is_set() or self._stale.is_set():
                        return
                    if version != self.policy_versions.get(name):
                        identity = (name.partition("?")[0], digests.get(name) or name)
                        if identity in requested:
                            continue
                        reply = connection.request("prefetch", (self.session_id, name, version),
                                                   (self.client._host, self.client._port, self.client.token))
                        if reply.get("status") == "ready":
                            requested.add(identity)
            except (OSError, EOFError, RuntimeError):
                # Prefetch is advisory; the authoritative policy binding
                # handles owner/network failures at the activation boundary.
                pass
            finally:
                if connection is not None:
                    connection.close()
            return
        digests = state.get("policy_digests", {})
        for name,version in versions.items():
            if self.stop.is_set() or self._upload_stop.is_set() or self._stale.is_set():
                return
            if version==self.policy_versions.get(name):
                continue
            with self._prefetch_lock:
                cached=self._prefetched_policies.get(name)
            if cached is not None and cached.get("_bees_wire_version")==version:
                continue
            payload=self._policy_snapshot(name, version, digests.get(name))
            if payload is not None:
                with self._prefetch_lock:
                    self._prefetched_policies[name]=payload

    def _apply_policy(self, behavior: str, version: int, digest=None) -> bool:
        template = self.templates.get(behavior)
        if template is None:
            raise RuntimeError(f"Central WAN policy references unknown behavior {behavior!r}")
        if self._local_inference is not None:
            if template.use_recurrent:
                raise RuntimeError("Shared local inference requires feed-forward policies.")
            client = self._local_inference
            bound = client.request("bind", (self.session_id, behavior, version),
                template.behavior_spec, self._remote_run_options(),
                int(getattr(template, "seed", 0)),
                (self.client._host, self.client._port, self.client.token), digest)
            status = bound["status"]
            if status == "unavailable":
                raise BrokerUnavailable("Local inference owner could not retrieve the policy.")
            if status == "session-changed":
                raise BrokerSessionChanged("Local inference owner observed a new broker session.")
            if status == "retry":
                self._state_changed.set()
                return False
            if status == "ready":
                key = bound["key"]
                if bound["kind"] == "torch":
                    def shared_evaluate(decisions, global_ids, _key=key, _client=client):
                        return _client.request("infer", _key, decisions, global_ids)
                    template.evaluate = shared_evaluate
                    template._bees_shared_inference = (client,key)
                    template.set_step(bound["step"])
                    policy = template
                elif bound["kind"] == "frozen_onnx":
                    policy = _shared_frozen_policy(template, client, key)
                else:
                    raise RuntimeError("Unsupported bound policy kind.")
                self.manager.set_policy(behavior, policy)
                self.policy_versions[behavior] = version
                return True
            if status != "cpu-only":
                raise RuntimeError("Invalid local inference binding response.")
        with self._prefetch_lock:
            payload=self._prefetched_policies.pop(behavior,None)
        if (payload is None or payload.get("_bees_wire_version") != version
                or (digest is not None and payload.get("_bees_wire_sha256") != digest)):
            payload = self._policy_snapshot(behavior, version, digest)
        else:
            self._prefetched_policy_count += 1
        if payload is None:
            self._state_changed.set()
            return False
        if payload.get("_bees_wire_version") != version:
            # Never stamp actions from a newer snapshot with an older version.
            self._state_changed.set()
            return False
        kind = payload.get("kind")
        if kind == "torch":
            weights = payload.get("weights")
            step = payload.get("step")
            if not isinstance(weights, Mapping) or not isinstance(step, int):
                raise RuntimeError("Torch WAN policy payload is malformed")
            if self._local_inference is None:
                graph_cache = getattr(self.manager, "_bees_remote_graph_cache", None)
                previous_storage = (graph_cache.storage_signature(template)
                    if graph_cache is not None and any(
                        key[0] == id(template) for key in graph_cache.entries) else None)
                template.load_weights(weights)
                # Explicitly discard derived CPU weights even if a vendor
                # loader copies through .data without bumping a version.
                if self.torch_device == "cpu":
                    action_model = getattr(template.actor, "action_model", None)
                    if hasattr(action_model, "_bees_cpu_action_projection"):
                        action_model._bees_cpu_action_projection = None
                # A direct actor may batch current self-play roles only
                # after both templates have loaded the exact same wire.
                template._bees_direct_wire_identity = payload["_bees_wire_sha256"]
                if previous_storage is not None:
                    if previous_storage == graph_cache.storage_signature(template):
                        graph_cache.snapshot_reuses += 1
                    else:
                        graph_cache.discard(template)
            else:
                if template.use_recurrent:
                    raise RuntimeError("Shared local inference requires feed-forward policies.")
                key = (self.session_id, behavior, version, payload["_bees_wire_sha256"])
                self._local_inference.request(
                    "register", key, template.behavior_spec, self._remote_run_options(),
                    int(getattr(template, "seed", 0)), {"weights": weights, "step": step},
                )
                client = self._local_inference
                def shared_evaluate(decisions, global_ids, _key=key, _client=client):
                    return _client.request("infer", _key, decisions, global_ids)
                template.evaluate = shared_evaluate
                template._bees_shared_inference = (client,key)
            template.set_step(step)
            policy = template
        elif kind == "frozen_onnx":
            from bees_continual_historical import _build_frozen_onnx_policy

            graph_cache = getattr(self.manager, "_bees_remote_graph_cache", None)
            if graph_cache is not None:
                graph_cache.discard(template)
            path = self._write_onnx(behavior, payload)
            provider = payload.get("provider")
            if provider is not None and not isinstance(provider, str):
                raise RuntimeError("Frozen WAN policy provider is malformed")
            if self._local_inference is not None and provider not in (None, "CPUExecutionProvider"):
                key = (self.session_id, behavior, version, payload["_bees_wire_sha256"])
                self._local_inference.request("register", key, template.behavior_spec,
                    self._remote_run_options(), int(getattr(template, "seed", 0)), payload)
                policy = _shared_frozen_policy(template, self._local_inference, key)
            else:
                if self._local_inference is not None:
                    self._local_inference.request("unregister", behavior)
                identity = (payload["model_sha256"], provider or "CPUExecutionProvider")
                previous = self.manager.policies.get(behavior)
                if getattr(previous, "_bees_frozen_identity", None) == identity:
                    policy = previous
                else:
                    policy = _build_frozen_onnx_policy(template, path, provider)
                    # _write_onnx already verified the immutable model digest.
                    policy._bees_frozen_identity = identity
                if self._local_inference is not None:
                    key = (self.session_id, behavior, version, payload["_bees_wire_sha256"])
                    self._local_inference.install_frozen(key, policy)
                    policy._bees_shared_inference = (self._local_inference, key)
                    policy._bees_local_frozen = True
        else:
            raise RuntimeError(f"Unsupported WAN policy kind {kind!r}")
        self.manager.set_policy(behavior, policy)
        self.policy_versions[behavior] = version
        return True

    def _synchronize_state(self, *, require_policy: bool = False) -> bool:
        # Fetch authoritative state before discarding any outstanding
        # inference replies. A duplicate notification is not a policy
        # boundary. Actual policy/control/learning-team transitions still
        # drain through _drain_inflight_without_training.
        state = self.client.state(
            self.session_id,
            self.policy_epoch,
            self.control_epoch,
            0.0,
        )
        new_control = int(state.get("control_epoch", -1))
        remote_versions_raw = state.get("policy_versions")
        if not isinstance(remote_versions_raw, Mapping):
            raise RuntimeError("WAN central state has malformed policy_versions")
        remote_versions = {str(key): int(value) for key, value in remote_versions_raw.items()}
        expected_behaviors = set(self.templates)
        if require_policy and set(remote_versions) != expected_behaviors:
            deadline = time.monotonic() + max(30.0, float(self.central_run_options.env_settings.timeout_wait))
            while (
                not self.stop.is_set()
                and time.monotonic() < deadline
                and set(remote_versions) != expected_behaviors
            ):
                time.sleep(0.1)
                state = self.client.state(self.session_id, -1, self.control_epoch, 0.0)
                remote_versions_raw = state.get("policy_versions")
                if isinstance(remote_versions_raw, Mapping):
                    remote_versions = {str(key): int(value) for key, value in remote_versions_raw.items()}
                    new_control = int(state.get("control_epoch", -1))
            if set(remote_versions) != expected_behaviors:
                message = (
                    "WAN actor timed out waiting for the complete central policy set; "
                    f"expected={sorted(expected_behaviors)} got={sorted(remote_versions)}"
                )
                if not remote_versions:
                    # During learner startup/cutover the broker can be reachable before the
                    # first complete policy cohort is published. Treat that as central
                    # availability, not as a failed actor session.
                    raise BrokerUnavailable(message)
                raise RuntimeError(message)
        elif remote_versions and set(remote_versions) != expected_behaviors:
            raise RuntimeError(
                "Central WAN policy set does not match local behavior set: "
                f"expected={sorted(expected_behaviors)} got={sorted(remote_versions)}"
            )

        control_changed = new_control != self.control_epoch
        policy_changed = remote_versions != self.policy_versions
        if not control_changed and not policy_changed:
            self.policy_epoch = int(state.get("policy_epoch", self.policy_epoch))
            # A stale upload can race with a synchronization that already brought this
            # actor fully current. In that case there is nothing left to apply, so consume
            # the notification here instead of leaving the main loop permanently latched
            # in the synchronization branch.
            self._state_changed.clear()
            self._stale.clear()
            return True

        # Finish already-issued old-policy environment actions so local Unity state is current, but do
        # not add those transitions to a new trajectory. Then discard only unfinished trajectory pieces.
        retain_completed = (not control_changed and self.session.get("max_policy_lag",0)>0)
        completed = _drain_inflight_without_training(
            self.manager,
            self.worker_offset,
            max(1.0, float(self.central_run_options.env_settings.timeout_wait)),
            retain_completed=retain_completed,
        )
        if retain_completed:
            with self._throughput_lock:
                self._completed_unity_steps_total += completed
            self._queue_completed_trajectories()
            for manager in self.manager.agent_managers.values():
                seal = getattr(manager, "seal_policy_segments", None)
                if seal is not None:
                    seal()
                    manager.prune_team_returns(remote_versions, int(self.session["max_policy_lag"]))
        _clear_partial_trajectories(self.manager, preserve_team_returns=retain_completed)
        # Completed upload cohorts already carry immutable policy versions.
        # In elastic mode a policy-only publication does not invalidate a
        # cohort within the configured lag. The broker remains authoritative
        # for lag, learning-team epoch, worker range and control validation.
        # Legacy/strictly on-policy actors and control changes still discard.
        if control_changed or self.session.get("max_policy_lag", 0) <= 0:
            self._discard_queued_uploads()

        if control_changed:
            record = self.client.control(self.session_id, self.control_epoch)
            if record is None or int(record.get("epoch", -1)) != new_control:
                # Central control can advance again after the state snapshot but before this
                # control-record fetch. That is a normal freshness race, not a broken actor
                # session. Leave the old epoch unapplied and immediately synchronize again.
                self._state_changed.set()
                return False
            kind = record.get("kind")
            from bees_wan_transport import curriculum_env_config
            config = curriculum_env_config(self.central_run_options, record.get("config"), state)
            if kind == "reset":
                self._current_env_config = config
                self.manager.reset(config=config)
                _remap_manager_initial_steps(self.manager, self.worker_offset)
                try:
                    self.client.reset_ack(
                        {
                            "session_id": self.session_id,
                            "actor_id": self.actor_id,
                            "control_epoch": new_control,
                        }
                    )
                except BrokerStaleActor:
                    # Central control advanced again between the state/control fetch and this
                    # acknowledgement. That is an expected synchronization race, not a broken
                    # actor session. Keep rollout paused and immediately synchronize to the
                    # newest epoch instead of surfacing a false session failure.
                    self._stale.set()
                    self._state_changed.set()
                    return False
            elif kind == "parameters":
                self._current_env_config = config
                self.manager.set_env_parameters(config)
            else:
                raise RuntimeError(f"Unsupported WAN central control kind {kind!r}")
            self.control_epoch = new_control

        digests = state.get("policy_digests", {})
        if not isinstance(digests, Mapping):
            raise RuntimeError("Invalid central policy digest map.")
        for behavior, version in sorted(remote_versions.items()):
            if self.policy_versions.get(behavior) != version:
                digest = digests.get(behavior)
                if digest is not None and (not isinstance(digest, str)
                        or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest)):
                    raise RuntimeError("Invalid central policy digest.")
                if not self._apply_policy(behavior, version, digest):
                    return False
        missing = sorted(set(self.policy_versions) - set(remote_versions))
        if missing:
            raise RuntimeError(f"Central WAN policy set unexpectedly removed behaviors: {missing}")
        self.policy_versions = remote_versions
        if policy_changed or not hasattr(self.manager, "_bees_policy_telemetry_parameters"):
            from mlagents.trainers.settings import ConstantSettings
            parameters = {}
            for behavior, version in remote_versions.items():
                # The stock environment-parameter channel carries float32.
                # Two exact 24-bit words preserve the broker version without
                # rounding. Unknown/unrepresentable versions remain unknown.
                _, _, team = behavior.rpartition("?team=")
                if team not in ("0", "1", "2", "3"):
                    continue
                prefix = "bees_policy_version_" + team + "_"
                if 0 < version < (1 << 48):
                    low, high = version & ((1 << 24) - 1), version >> 24
                else:
                    low = high = -1
                parameters[prefix + "low"] = ConstantSettings(value=float(low))
                parameters[prefix + "high"] = ConstantSettings(value=float(high))
            # Publish only after the complete action policy cohort is installed.
            self.manager._bees_policy_telemetry_parameters = parameters
            # Tagged players have one parameter channel per process, not
            # per scheduling slot. Publish after all old actions drained.
            publish = getattr(self.manager, "_bees_publish_policy_telemetry", None)
            if publish is not None:
                publish(parameters)
        self.policy_epoch = int(state.get("policy_epoch", self.policy_epoch))
        self._state_changed.clear()
        self._stale.clear()
        print(
            f"[Bees WAN actor] synchronized policies={self.policy_versions} "
            f"control_epoch={self.control_epoch}."
        )
        return True

    def _watch_loop(self) -> None:
        while not self._upload_stop.is_set() and not self.stop.is_set():
            try:
                state = self.client.state(
                    self.session_id,
                    self.policy_epoch,
                    self.control_epoch,
                    DEFAULT_STATE_WAIT_SECONDS,
                )
                if (
                    int(state.get("policy_epoch", -1)) != self.policy_epoch
                    or int(state.get("control_epoch", -1)) != self.control_epoch
                ):
                    self._prefetch_policy_cohort(state)
                    self._state_changed.set()
                    while (
                        self._state_changed.is_set()
                        and not self._upload_stop.is_set()
                        and not self.stop.is_set()
                    ):
                        time.sleep(0.05)
            except BrokerSessionChanged:
                self._session_changed.set()
                return
            except BrokerUnavailable:
                time.sleep(1.0)
            except BaseException as exc:
                self._thread_error.put(exc)
                return

    def _has_pending_worker_uploads(self, first_removed_worker: int) -> bool:
        # New uploads from retained workers can continue while the finite
        # retired-worker cohort drains. No global upload-idle barrier is needed.
        with self._upload_pending_lock:
            return any(worker >= first_removed_worker
                       for worker in self._upload_pending_workers.values())

    def _record_collector_discard(self, reason, steps, duration):
        from bees_hub_live_metrics import battle_duration_bucket
        if steps <= 0:
            return
        with self._discard_metrics_lock:
            self._discard_metrics[reason] += steps
            self._discard_metrics['duration_' + battle_duration_bucket(duration)] += steps

    def _record_discarded_trajectories(self, reason, trajectories):
        from bees_hub_live_metrics import battle_duration_bucket
        counts = collections.Counter()
        for trajectory in trajectories:
            counts[battle_duration_bucket(getattr(trajectory, 'battle_duration_seconds', None))] += len(trajectory.steps)
        if counts:
            with self._discard_metrics_lock:
                self._discard_metrics[reason] += sum(counts.values())
                for bucket, steps in counts.items():
                    self._discard_metrics['duration_' + bucket] += steps

    def collector_discard_snapshot(self):
        with self._discard_metrics_lock:
            return dict(self._discard_metrics)

    def _discard_queued_uploads(self) -> None:
        upload_lock = getattr(self, "_upload_pending_lock", None)
        if upload_lock is None:
            _drain_queue(self._upload_queue)
            return
        with upload_lock:
            while self._deferred_uploads:
                removed,_ = self._deferred_uploads.popleft()
                self._record_discarded_trajectories('queue_flushed', removed.get('trajectories', ()))
                self._upload_pending_workers.pop(id(removed), None)
                self._upload_pending -= 1
            self._signal_upload_space_locked()
            while True:
                try:
                    removed = self._upload_queue.get_nowait()
                except queue.Empty:
                    break
                self._record_discarded_trajectories('queue_flushed', removed.get('trajectories', ()))
                self._upload_pending_workers.pop(id(removed), None)
                self._upload_pending -= 1
            if self._upload_pending == 0:
                self._upload_idle.set()

    @staticmethod
    def _same_upload_cohort(first: Mapping[str, Any], second: Mapping[str, Any]) -> bool:
        return all(
            first.get(key) == second.get(key)
            for key in ("session_id", "actor_id", "control_epoch", "policy_versions", "learning_team_epoch")
        )

    def _upload_loop(self, index=0) -> None:
        self.client._upload_connections.lane=index
        carried: Optional[Mapping[str, Any]] = None
        # Adapt the gather window to actual upload service time. Slow or
        # low-volume workers still flush within a bounded latency budget.
        recent_upload_seconds = 0.01
        try:
            # Only close() owns uploader cancellation. A producer stop can
            # precede an intentional drain of queued and in-flight requests.
            while not self._upload_stop.is_set():
                if carried is not None:
                    first, carried = carried, None
                else:
                    # A retiring uploader completes its own carried/in-flight
                    # cohort before becoming idle. No queue ownership moves.
                    if index>=self._active_upload_workers:
                        self._upload_stop.wait(0.1)
                        continue
                    try:
                        first = self._upload_queue.get(timeout=0.5)
                    except queue.Empty:
                        continue
                    self._promote_deferred_uploads()

                candidate = additional = batch = None
                batches = [first]
                trajectories = list(first["trajectories"])
                steps = _trajectory_step_count(trajectories)
                # Coalesce only queued cohorts of the exact same policy/control state.
                # The broker caps requests at 256 trajectories; cap experiences too,
                # keeping compression memory bounded and avoiding giant uploads.
                # Tiny completed battles can reach an idle uploader one
                # at a time. Give its exact cohort a short, bounded window
                # to amortize serialization, TCP and broker admission. Do
                # not delay an already substantial request or shutdown.
                # A local frame has a substantial fixed admission, mapping
                # and decode cost even though no payload traverses TCP.
                # Amortize that cost across completed battles. Keep the
                # same hard step/trajectory bounds and state fences.
                local_frames = self.client._local_shared_trajectory_upload
                coalesce_window = (min(0.15,max(0.075,recent_upload_seconds))
                                   if local_frames else
                                   min(0.05,max(0.005,recent_upload_seconds*0.5)))
                target_steps = 1024 if local_frames else 512
                network_batch = self.client._network_direct_receive and not local_frames
                backlogged = (network_batch and not self.client._admission_pressure and
                              self._upload_queue.qsize()>=max(1,self._active_upload_workers))
                if network_batch:
                    with self.client._encoding_lock:
                        measured = self.client._network_encoding
                        if measured is not None:
                            target_steps = measured.batch_steps
                            coalesce_window = min(0.05,max(0.005,measured.batch_rtt))
                if backlogged:
                    # Drain already queued compatible cohorts up to the
                    # existing hard bound; never wait to manufacture a backlog.
                    target_steps = MAX_COALESCED_UPLOAD_STEPS
                    coalesce_window = 0.0
                self.client._upload_connections.transport_backlog = backlogged
                batch_limit = 64 if local_frames else MAX_COALESCED_UPLOAD_BATCHES
                coalesce_deadline = time.monotonic() + coalesce_window
                while len(batches) < batch_limit:
                    if network_batch and steps>=target_steps:
                        break
                    try:
                        candidate = self._upload_queue.get_nowait()
                        self._promote_deferred_uploads()
                    except queue.Empty:
                        remaining = coalesce_deadline - time.monotonic()
                        if (steps >= target_steps or remaining <= 0 or self.stop.is_set()
                                or self._upload_stop.is_set() or self._state_changed.is_set()
                                or self._stale.is_set() or self._session_changed.is_set()):
                            break
                        try:
                            candidate = self._upload_queue.get(timeout=remaining)
                            self._promote_deferred_uploads()
                        except queue.Empty:
                            break
                    additional = candidate["trajectories"]
                    additional_steps = _trajectory_step_count(additional)
                    if (
                        not self._same_upload_cohort(first, candidate)
                        or len(trajectories) + len(additional) > MAX_TRAJECTORIES_PER_UPLOAD
                        or steps + additional_steps > MAX_COALESCED_UPLOAD_STEPS
                    ):
                        carried = candidate
                        break
                    batches.append(candidate)
                    trajectories.extend(additional)
                    steps += additional_steps

                payload = dict(first)
                payload["trajectories"] = trajectories
                payload["ghost_steps"] = sum(
                    int(batch.get("ghost_steps", 0)) for batch in batches
                )
                with self._upload_pending_lock:
                    self._upload_inflight += 1
                try:
                    while not self._upload_stop.is_set():
                        try:
                            upload_started = time.monotonic()
                            self.client.trajectories(payload)
                            recent_upload_seconds = (0.8*recent_upload_seconds+
                                                     0.2*(time.monotonic()-upload_started))
                            self._record_accepted_trajectories(
                                trajectories, original_batches=len(batches)
                            )
                            break
                        except BrokerBackpressure:
                            # The demand path blocks on the broker's actual
                            # capacity condition. Preserve the timer only
                            # for older protocols without admission waits.
                            if not self.client._demand_admission:
                                self._upload_stop.wait(0.025 if self.client._raw_trajectory_upload else 0.25)
                        except BrokerStaleActor:
                            self._record_discarded_trajectories('upload_rejected', trajectories)
                            self._stale.set()
                            break
                        except BrokerSessionChanged:
                            self._session_changed.set()
                            return
                        except BrokerUnavailable:
                            time.sleep(1.0)
                        except BaseException as exc:
                            self._thread_error.put(exc)
                            return
                finally:
                    with self._upload_pending_lock:
                        self._upload_inflight -= 1
                        self._upload_pending -= len(batches)
                        for batch in batches:
                            self._upload_pending_workers.pop(id(batch), None)
                        if self._upload_pending == 0:
                            self._upload_idle.set()
                            if self._pool_blocked_workers:
                                self._signal_upload_space_locked()
                    # Idle upload threads must not pin the last acknowledged
                    # trajectory cohort (potentially tens of MiB per lane).
                    first = batches = trajectories = payload = candidate = additional = batch = None
        except BaseException as exc:
            # An unexpected coalescing/queue failure must not silently kill an
            # uploader and leave rollout blocked on a permanently full queue.
            self._thread_error.put(exc)
        finally:
            # The thread owns its TCP connection; another thread must not close it.
            self.client._close_upload_connection()

    def _rollout_interrupted(self):
        return (self.stop.is_set() or self._state_changed.is_set()
                or self._stale.is_set() or self._session_changed.is_set()
                or not self._thread_error.empty())

    def _raise_thread_error(self) -> None:
        try:
            error = self._thread_error.get_nowait()
        except queue.Empty:
            return
        raise RuntimeError(f"WAN actor background task failed: {type(error).__name__}: {error}") from error

    def _refresh_blocked_upload_workers_locked(self):
        now=time.monotonic()
        blocked={worker for _,workers in self._deferred_uploads for worker in workers}
        for worker in tuple(self._upload_blocked_since):
            if worker not in blocked:
                self._upload_blocked_seconds += now-self._upload_blocked_since.pop(worker)
        for worker in blocked:
            self._upload_blocked_since.setdefault(worker,now)

    def _signal_upload_space_locked(self):
        self._refresh_blocked_upload_workers_locked()
        if not self._upload_wake_pending:
            self._upload_wake_write.send_bytes(b"r")
            self._upload_wake_pending = True

    def _upload_blocked_snapshot(self):
        # Read only: the normal dispatch path owns acknowledgement of the
        # upload wake pipe. Diagnostics must not consume it.
        with self._upload_pending_lock:
            return (self._pool_blocked_workers if self._experience_pool_memory is not None
                    else frozenset(self._upload_blocked_since))

    def _blocked_upload_workers(self):
        # The OS sample can involve filesystem reads. Never hold the
        # uploader's queue/accounting lock across them.
        memory = self._experience_pool_memory
        pressure = memory is not None and memory.sample() <= memory.reserve
        with self._upload_pending_lock:
            if self._upload_wake_pending:
                self._upload_wake_read.recv_bytes()
                self._upload_wake_pending = False
            if self._experience_pool_memory is not None:
                now = time.monotonic()
                self._pool_blocked_worker_seconds += (
                    max(0.,now-self._pool_blocked_sample_at)*len(self._pool_blocked_workers))
                self._pool_blocked_sample_at = now
                # Only withhold new decisions, never in-flight inference or
                # uploads. Rotate the allowed workers by policy cycle so
                # sustained partial throttling cannot strand an arena.
                quarters = self._pool_supply_quarters
                if pressure and self._upload_pending:
                    quarters = 0
                if quarters == 4:
                    self._pool_blocked_workers = frozenset()
                else:
                    ids = sorted(w.worker_id for w in self.manager.env_workers)
                    count = len(ids)
                    allowed = (count*quarters+3)//4
                    start = getattr(self,'policy_cycle',self.policy_epoch) % max(1,count)
                    self._pool_blocked_workers = frozenset(
                        worker for index,worker in enumerate(ids)
                        if (index-start)%count >= allowed)
                return self._pool_blocked_workers
            return frozenset(self._upload_blocked_since)

    def _promote_deferred_uploads(self):
        if self._experience_pool_memory is not None:
            # A RAM-gated FIFO never enters the legacy fixed-slot deferral path.
            return
        with self._upload_pending_lock:
            promoted = False
            while self._deferred_uploads:
                payload,_ = self._deferred_uploads[0]
                try:
                    self._upload_queue.put_nowait(payload)
                except queue.Full:
                    break
                self._deferred_uploads.popleft()
                promoted = True
            if promoted:
                self._signal_upload_space_locked()

    def _enqueue_upload(self, payload: Mapping[str, Any]) -> bool:
        if self.stop.is_set():
            return False
        workers = set() if self._experience_pool_memory is None else None
        maximum_worker = -1
        for trajectory in payload.get("trajectories", ()):
            agent_id = getattr(trajectory, "agent_id", "")
            prefix = agent_id.removeprefix("agent_").split("-", 1)[0] if isinstance(agent_id, str) else ""
            if not isinstance(agent_id, str) or not agent_id.startswith("agent_") or not prefix.isdigit():
                raise RuntimeError("Cannot track an upload with an invalid global worker identity.")
            worker = int(prefix)
            maximum_worker = max(maximum_worker, worker)
            if workers is not None:
                workers.add(worker-self.worker_offset)
        if workers is not None and not workers:
            # A ghost-only cohort has no per-worker identity. Bound it by
            # withholding new steps from the currently registered workers.
            workers.update(w.worker_id for w in self.manager.env_workers)
        with self._upload_pending_lock:
            self._upload_pending += 1
            self._upload_pending_workers[id(payload)] = maximum_worker
            self._upload_idle.clear()
            if workers is None:
                self._upload_queue.put_nowait(payload)
            elif self._deferred_uploads:
                self._deferred_uploads.append((payload, workers))
                self._deferred_uploads_total += 1
                self._refresh_blocked_upload_workers_locked()
            else:
                try:
                    self._upload_queue.put_nowait(payload)
                except queue.Full:
                    self._deferred_uploads.append((payload, workers))
                    self._deferred_uploads_total += 1
                    self._refresh_blocked_upload_workers_locked()
        with self._throughput_lock:
            self._staged_steps_total += _trajectory_step_count(payload.get("trajectories", ()))
        return True

    def _prepare_upload_trajectories(self, trajectories: List[Any]) -> tuple[List[Any], int, Optional[int]]:
        # Legacy actors send both teams; elastic actors override this method
        # only after receiving a versioned authoritative learning-team assignment.
        return trajectories, 0, None

    def _collect_trajectories(self) -> List[Any]:
        trajectories = []
        for manager in self.manager.agent_managers.values():
            while True:
                try:
                    trajectories.append(manager.trajectory_queue.get_nowait())
                except manager.trajectory_queue.Empty:
                    break
        return trajectories

    def _apply_inference_thread_target(self):
        """Only the rollout thread may change its Torch runtime configuration."""
        target=self._requested_inference_threads
        if target is not None and target!=self._actual_inference_threads:
            from mlagents.torch_utils import torch
            torch.set_num_threads(target)
            self._actual_inference_threads=torch.get_num_threads()
        # Shared inference has one device-side batching authority. Keep
        # the wire profile valid even if an older allocation requested a delay.
        if self._local_inference is not None:
            self._requested_gather_index=0
        gather=self._requested_gather_index
        if gather!=self._actual_gather_index:
            self.manager._bees_ready_gather_seconds=READY_GATHER_MICROSECONDS[gather]/1e6
            self._actual_gather_index=gather

    def _allow_early_dispatch(self):
        return True

    def _queue_completed_trajectories(self):
        collect_started = time.perf_counter()
        try:
            trajectories = self._collect_trajectories()
        finally:
            self._rollout_profiler.observe(
                "trajectory_collection", time.perf_counter() - collect_started
            )
        # A delayed return can finish under a newer policy. Upload only
        # under the actual behavior-policy cohort that generated its actions.
        cohorts = {}
        current_versions = dict(self.policy_versions)
        max_lag = int(self.session.get("max_policy_lag", 0))
        cohort_keys = {}
        expired = []
        for trajectory in trajectories:
            versions = getattr(trajectory, "collection_policy_versions", current_versions)
            identity = id(versions)
            if identity not in cohort_keys:
                cohort_keys[identity] = (tuple(sorted(versions.items()))
                    if _policy_versions_within_lag(current_versions,versions,max_lag) else None)
            key = cohort_keys[identity]
            if key is None:
                expired.append(trajectory)
                continue
            cohorts.setdefault(key, []).append(trajectory)
        if expired:
            self._record_discarded_trajectories('completed_expired',expired)
        # Frozen controllers discard observations at segmentation time, but
        # retain cheap opponent-decision accounting for the snapshot scheduler.
        historical_steps = 0
        for manager in self.manager.agent_managers.values():
            take = getattr(manager, "take_historical_steps", None)
            if take is not None:
                historical_steps += take()
        if historical_steps:
            cohorts.setdefault(tuple(sorted(current_versions.items())), [])
        for versions, cohort in cohorts.items():
            trajectories, ghost_steps, learning_team_epoch = self._prepare_upload_trajectories(cohort)
            if versions == tuple(sorted(current_versions.items())):
                ghost_steps += historical_steps
            if not trajectories and not ghost_steps:
                continue
            # One actor generally emits one compact cohort batch. The 256-trajectory ceiling can
            # represent 32 environments with up to eight policy agents each (e.g. 4v4) while the
            # bounded queue still provides backpressure when Exeter is saturated.
            # A ghost-only upload is a tiny accounting message: it never
            # carries the opponent's large observations or action buffers.
            for start in range(0, max(1, len(trajectories)), MAX_TRAJECTORIES_PER_UPLOAD):
                payload = {
                    "session_id": self.session_id,
                    "actor_id": self.actor_id,
                    "control_epoch": self.control_epoch,
                    "policy_versions": dict(versions),
                    "trajectories": trajectories[start : start + MAX_TRAJECTORIES_PER_UPLOAD],
                }
                if learning_team_epoch is not None:
                    payload["learning_team_epoch"] = learning_team_epoch
                if ghost_steps:
                    payload["ghost_steps"] = ghost_steps if start == 0 else 0
                if not self._enqueue_upload(payload):
                    self._record_discarded_trajectories('enqueue_aborted', trajectories[start:])
                    break

    def run(self) -> None:
        last_step_progress = time.monotonic()
        while not self.stop.is_set():
            self._raise_thread_error()
            if self._session_changed.is_set():
                raise BrokerSessionChanged("central WAN trainer session changed")
            if self._state_changed.is_set() or self._stale.is_set():
                self._retry_broker_unavailable(
                    self._synchronize_state,
                    label="policy/control synchronization",
                )
                # State synchronization is control activity, not rollout progress. If a
                # future synchronization bug leaves the actor spinning here, preserve the
                # last real Unity-step timestamp so the existing supervisor stall detector
                # can recycle the owned actor process tree.
                continue

            self._apply_inference_thread_target()
            if self._reconcile_env_count():
                self.stop.wait(0.05)
                continue
            step_wait_sequence = self._begin_step_wait()
            step_started = time.perf_counter()
            try:
                local_steps = self.manager.get_steps()
            finally:
                self._end_step_wait(step_wait_sequence)
                self._rollout_profiler.observe(
                    "unity_get_steps", time.perf_counter() - step_started
                )
            if not local_steps:
                # A bounded idle return also allows resize reconciliation
                # while all players are parked. Never publish synthetic
                # progress or submit another wave against unprocessed steps.
                # An intentionally parked experience producer is healthy.
                # If admitted workers can advance but never do, let the
                # existing session owner close/rebuild/reclaim them.
                if not self._rollout_interrupted():
                    now = time.monotonic()
                    blocked = self._upload_blocked_snapshot()
                    retiring = getattr(self.manager,"_bees_retiring_worker_id",None)
                    runnable = any(w.worker_id != retiring and w.worker_id not in blocked
                                   for w in self.manager.env_workers)
                    if not runnable or self._pool_supply_quarters == 0:
                        last_step_progress = now
                    elif now-last_step_progress >= max(
                            STEP_STALL_RECOVERY_SECONDS,
                            float(self.central_run_options.env_settings.timeout_wait)):
                        raise TimeoutError("WAN rollout made no Unity progress with "
                                           "admitted workers: "+self._unity_worker_diagnostics())
                continue
            remap_started = time.perf_counter()
            mapped_steps = _remap_completed_steps(self.manager,local_steps,self.worker_offset)
            self._rollout_profiler.observe("rollout_step_remap",time.perf_counter()-remap_started)
            # Launch independent inference while the rollout thread
            # consumes the previous transition. Do not charge this work
            # to trajectory processing as well as inference preparation.
            if self._local_inference is not None:
                submit_started = time.perf_counter()
                self.manager._queue_steps(submit_before_processing=True)
                self._rollout_profiler.observe("rollout_early_submission",
                                               time.perf_counter()-submit_started)
            process_started = time.perf_counter()
            try:
                self.manager.process_steps(mapped_steps)
                with self._throughput_lock:
                    self._completed_unity_steps_total += len(mapped_steps)
            finally:
                self._rollout_profiler.observe(
                    "trajectory_processing", time.perf_counter() - process_started
                )
            last_step_progress = time.monotonic()
            self._report_runtime_progress()
            # Publish completed cohorts before dispatching the next STEP.
            # This no longer waits for queue capacity: only workers owning
            # deferred experience are withheld, while other workers advance.
            self._queue_completed_trajectories()
            if self._allow_early_dispatch() and not (
                    self._state_changed.is_set() or self._stale.is_set() or self._session_changed.is_set()):
                self.manager._queue_steps()
            self._rollout_profiler.maybe_report()
            self._reconcile_env_count()


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Run a persistent WAN Bees rollout actor with local policy inference."
    )
    parser.add_argument("--actor-id", required=True, type=int)
    parser.add_argument("--ssh", required=True, help="SSH target for Exeter, e.g. user@exeter.")
    parser.add_argument("--env", required=True, help="Path to the matching Bees training build.")
    parser.add_argument("--auth-token-file", required=True)
    parser.add_argument("--broker-port", type=int, default=wan.DEFAULT_BROKER_PORT)
    parser.add_argument("--local-port", type=int, default=wan.DEFAULT_BROKER_PORT)
    parser.add_argument("--local-base-port", type=int, default=5005)
    parser.add_argument("--ssh-executable", default="ssh")
    parser.add_argument("--ssh-option", action="append", default=[])
    parser.add_argument("--torch-device", default="cpu")
    parser.add_argument("--torch-threads", type=int, default=None,
                        help="PyTorch intra-op CPU threads per actor (1-64).")
    parser.add_argument("--graphics", action="store_true")
    parser.add_argument("--reconnect-seconds", type=float, default=DEFAULT_RECONNECT_SECONDS)
    parser.add_argument("--upload-queue", type=int, default=DEFAULT_LOCAL_UPLOAD_QUEUE)
    parser.add_argument("--upload-workers", type=int, default=DEFAULT_UPLOAD_WORKERS)
    parser.add_argument("--tunnel-startup-seconds", type=float, default=1.0)
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = _parser().parse_args(argv)
    if args.actor_id < 0:
        print("error: --actor-id must be non-negative", file=sys.stderr)
        return 2
    if args.torch_threads is not None and not 1 <= args.torch_threads <= 64:
        print("error: --torch-threads must be in 1-64", file=sys.stderr)
        return 2
    if not 1 <= args.broker_port <= 65535 or not 1 <= args.local_port <= 65535:
        print("error: broker/local ports must be in 1-65535", file=sys.stderr)
        return 2
    if not 1 <= args.local_base_port <= 65535:
        print("error: --local-base-port must be in 1-65535", file=sys.stderr)
        return 2
    if (args.reconnect_seconds <= 0 or args.upload_queue <= 0
            or not 1 <= args.upload_workers <= 4 or args.tunnel_startup_seconds < 0):
        print("error: reconnect/upload/tunnel values are outside valid bounds", file=sys.stderr)
        return 2

    env_path = Path(args.env).expanduser().resolve()
    if not env_path.is_file():
        print(f"error: Unity training executable does not exist: {env_path}", file=sys.stderr)
        return 2
    try:
        token = wan.load_auth_token(args.auth_token_file)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    stop = threading.Event()

    def request_stop(_signum, _frame):
        stop.set()

    old_sigint = signal.signal(signal.SIGINT, request_stop)
    old_sigterm = signal.signal(signal.SIGTERM, request_stop)
    tunnel: Optional[subprocess.Popen] = None
    try:
        tunnel = subprocess.Popen(
            ssh_command(
                args.ssh_executable,
                args.ssh,
                local_port=args.local_port,
                broker_port=args.broker_port,
                options=args.ssh_option,
            ),
            stdin=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + args.tunnel_startup_seconds
        while time.monotonic() < deadline and tunnel.poll() is None and not stop.is_set():
            time.sleep(0.05)
        if tunnel.poll() is not None:
            print(f"error: SSH tunnel exited during startup ({tunnel.returncode}).", file=sys.stderr)
            return 3

        client = BrokerClient("127.0.0.1", args.local_port, token)
        while not stop.is_set():
            if tunnel.poll() is not None:
                print(f"error: SSH tunnel exited ({tunnel.returncode}).", file=sys.stderr)
                return 4
            try:
                session = _wait_for_broker(client, stop, args.reconnect_seconds)
                actor_session = ActorSession(
                    client,
                    session,
                    actor_id=args.actor_id,
                    env_path=env_path,
                    local_base_port=args.local_base_port,
                    torch_device=args.torch_device,
                    torch_threads=args.torch_threads,
                    graphics=args.graphics,
                    stop=stop,
                    upload_queue_size=args.upload_queue,
                    upload_workers=args.upload_workers,
                )
                try:
                    actor_session.start()
                    actor_session.run()
                finally:
                    actor_session.close()
            except BrokerSessionChanged:
                print("[Bees WAN actor] central generation changed; reconnecting to the next trainer session.")
                stop.wait(0.25)
            except BrokerUnavailable as exc:
                print(f"[Bees WAN actor] central trainer unavailable: {exc}")
                stop.wait(args.reconnect_seconds)
            except KeyboardInterrupt:
                stop.set()
            except Exception as exc:
                print(
                    f"[Bees WAN actor] session failed: {type(exc).__name__}: {exc}; reconnecting.",
                    file=sys.stderr,
                )
                stop.wait(args.reconnect_seconds)
        return 0
    finally:
        _terminate(tunnel)
        signal.signal(signal.SIGINT, old_sigint)
        signal.signal(signal.SIGTERM, old_sigterm)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--local-inference-owner":
        raise SystemExit(run_local_inference_owner(Path(sys.argv[2])))
    raise SystemExit(main())
