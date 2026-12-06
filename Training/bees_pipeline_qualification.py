#!/usr/bin/env python3
"""Measure real Bees trajectory transport and MA-POCA capacity in disposable state.

No Hub job, source checkpoint, optimizer state or installed player is modified.
PPO qualification uses disposable weights. Adaptive qualification executes the
production supervisor in a private scratch lineage; temporary checkpoint files
are destroyed and never registered with the Hub or promoted.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import copy
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from bees_inference_qualification import configure_torch, limit_threads, initial_qualification_job


# Only explicit execution-mode flags may cross the disposable supervisor
# boundary. Never pass inherited Hub control paths or credentials through.
LEARNER_KERNEL_FLAGS = (
    "BEES_LEARNER_CUDA_GRAPHS", "BEES_PACKED_ATTENTION_TRITON",
    "BEES_LEARNER_FUSED_LOSSES", "BEES_LEARNER_BF16", "BEES_LEARNER_SDPA",
)


def learner_kernel_requests():
    return {key: "1" for key in LEARNER_KERNEL_FLAGS if os.environ.get(key) == "1"}


def capture(root, job, options, count, *, inference_sample=None):
    from mlagents_envs.environment import UnityEnvironment
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel
    from mlagents.trainers.action_info import ActionInfo
    from mlagents.trainers.agent_processor import AgentProcessor, AgentManagerQueue
    from mlagents.trainers.stats import StatsReporter
    from bees_wan_actor_worker import _build_template_policy, _terminate_detached_actor_unity
    from bees_unity_worker_runtime import StagedUnityPlayer
    from bees_unity_port_reservation import reserve_base_port

    stage = root / "capture"
    stage.mkdir(mode=0o700)
    player = StagedUnityPlayer(Path(job["game_binary"]), stage)
    port, lock = reserve_base_port(stage, str(uuid.uuid4()), 1)
    env = binary = None
    try:
        binary = player.start(job["game_payload_sha256"])
        engine = EngineConfigurationChannel()
        engine.set_configuration_parameters(time_scale=options.engine_settings.time_scale)
        env = UnityEnvironment(file_name=str(binary), base_port=port,
            seed=job["seed"], no_graphics=True, side_channels=[engine],
            additional_args=[*job["environment_args"], "-job-worker-count", "1"],
            log_folder=str(stage))
        env.reset()
        specs = dict(env.behavior_specs)
        policies = {name: _build_template_policy(name, spec, options, job["seed"])
                    for name, spec in specs.items()}
        selected = sorted(specs)[0]
        settings = options.behaviors[selected.split("?")[0]]
        class DiscardStats(StatsReporter):
            def add_stat(self, *args, **kwargs):
                pass
            def set_stat(self, *args, **kwargs):
                pass

        processor = AgentProcessor(policies[selected], selected, DiscardStats("qualification"),
                                   max_trajectory_length=settings.time_horizon)
        trajectories = AgentManagerQueue(selected)
        processor.publish_trajectory_queue(trajectories)
        previous = ActionInfo.empty()
        records = []
        steps = 0
        deadline = time.monotonic() + 600
        started = time.perf_counter()
        while steps < count:
            if time.monotonic() >= deadline:
                raise RuntimeError("Unity trajectory capture did not produce enough experiences.")
            for name, policy in policies.items():
                decisions, terminals = env.get_steps(name)
                if name == selected:
                    if inference_sample is not None and len(decisions) and not inference_sample:
                        inference_sample.append(copy.deepcopy(decisions))
                    processor.add_experiences(decisions, terminals, 0, previous)
                action = policy.get_action(decisions, 0)
                if len(decisions):
                    env.set_actions(name, action.env_action)
                if name == selected:
                    previous = action
            while not trajectories.empty():
                record = trajectories.get_nowait()
                records.append(record)
                steps += len(record.steps)
            if steps < count:
                env.step()
        print(json.dumps({"component": "fixture", "behavior": selected,
                          "trajectories": len(records), "experiences": steps,
                          "seconds": time.perf_counter()-started}), flush=True)
        return selected, specs, policies, records
    finally:
        try:
            if env is not None:
                env.close()
        finally:
            try:
                if binary is not None:
                    _terminate_detached_actor_unity(binary, port, reason="qualification", port_count=1)
            finally:
                player.close()
                lock.close()


def transport(options, behavior, spec, policy, records, clients, repeats):
    """Exercise the existing authenticated HTTP, decode, queue and SHM path."""
    from bees_elastic_wan_training import ElasticWanOptions, MAX_ENVS_PER_ACTOR
    from bees_elastic_wan_actor_worker import ElasticBrokerClient
    from bees_wan_actor_worker import BrokerBackpressure
    from bees_wan_broker_process import IsolatedElasticWanBroker

    run = str(uuid.uuid4())
    digest = hashlib.sha256(run.encode()).hexdigest()
    os.environ.update({"BEES_TRAINING_BUILD_ID": digest,
                       "BEES_TRAINING_RUN_ID": run,
                       "BEES_TRAINING_COMPATIBILITY_KEY": digest,
                       "BEES_TRAINING_ENVIRONMENT_ID": digest})
    options = copy.deepcopy(options)
    options.checkpoint_settings.run_id = run
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    secret = secrets.token_hex(32)
    broker = IsolatedElasticWanBroker(
        ElasticWanOptions(max_actors=clients, min_actors=0, broker_port=port,
                          worker_diagnostics=False),
        options, secret, 0, threaded_mode=True, max_policy_lag=1)
    connections = []
    stop = threading.Event()
    try:
        control = broker.initialize_control({})
        version = broker.publish_policy(behavior, policy)
        for index in range(clients):
            client = ElasticBrokerClient("127.0.0.1", port, secret, actor_id=None,
                actor_key="qualification-" + str(index), env_count=1, build_id=digest,
                run_id=run, compatibility_key=digest, environment_id=digest)
            session = client.session()["session_id"]
            actor = client.claim(session)
            client.register({"session_id": session, "control_epoch": control,
                             "behavior_specs": {behavior: spec}})
            client.reset_ack({"session_id": session, "control_epoch": control})
            connections.append((client, session, actor))
        # Keep upload size representative and below the normal drain limit.
        chunks = []
        chunk = []
        size = 0
        for record in records:
            if chunk and (size+len(record.steps)>512 or len(chunk)>=32):
                chunks.append(chunk)
                chunk, size = [], 0
            chunk.append(record)
            size += len(record.steps)
        if chunk:
            chunks.append(chunk)
        total = sum(len(record.steps) for record in records)*clients*repeats
        expected_batches = len(chunks)*clients*repeats

        def upload(connection):
            client, session, actor = connection
            retries = 0
            for _ in range(repeats):
                for chunk in chunks:
                    if stop.is_set():
                        return retries
                    trajectories = [record._replace(agent_id=(
                        "agent_" + str(actor*MAX_ENVS_PER_ACTOR) + "-" +
                        record.agent_id.split("-", 1)[1])) for record in chunk]
                    payload = {"session_id": session, "control_epoch": control,
                               "policy_versions": {behavior: version},
                               "trajectories": trajectories}
                    while not stop.is_set():
                        try:
                            client.trajectories(payload)
                            break
                        except BrokerBackpressure:
                            retries += 1
                            stop.wait(0.02)
            return retries

        received = batches = 0
        started = time.perf_counter()
        deadline = started + 600
        with concurrent.futures.ThreadPoolExecutor(max_workers=clients) as pool:
            futures = [pool.submit(upload, item) for item in connections]
            try:
                while batches < expected_batches:
                    for future in futures:
                        if future.done():
                            future.result()
                    if time.perf_counter() >= deadline:
                        raise RuntimeError("Trajectory transport qualification exceeded its deadline.")
                    incoming = broker.drain_current_batches(16)
                    if not incoming:
                        stop.wait(0.001)
                        continue
                    for batch in incoming:
                        actual = sum(len(t.steps) for t in batch["trajectories"])
                        if actual != batch["step_count"] or batch["policy_versions"] != {behavior:version}:
                            raise RuntimeError("Trajectory transfer changed experience accounting or policy version.")
                        if not broker.record_consumed_batch(batch):
                            raise RuntimeError("Frozen qualification trajectory was rejected.")
                        broker.release_queued_batch(batch)
                        received += actual
                        batches += 1
                retries = sum(f.result(timeout=30) for f in futures)
            finally:
                stop.set()
        elapsed = time.perf_counter() - started
        if received != total or broker.has_pending_remote_experiences():
            raise RuntimeError("Trajectory transfer lost or retained experience.")
        return {"component": "loopback_transport", "clients": clients,
                "batches": batches, "experiences": received, "seconds": elapsed,
                "experiences_per_second": received/elapsed, "backpressure_retries": retries,
                "traffic": [client.traffic_snapshot() for client, _, _ in connections]}
    finally:
        stop.set()
        for client, _, _ in connections:
            client.close()
        broker.close()


def ppo(root, options, behavior, spec, policy, records, *, updates=1, snapshot=None,
        numerical=False, after_update=None, graph_eager=False, trace_gradients=False):
    """Run full frozen-config updates on private, disposable weights."""
    from mlagents.trainers.poca.trainer import POCATrainer
    from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers
    from mlagents.torch_utils import torch
    from bees_mlagents_ppo_compat import (install_value_estimate_key_fix,
        configure_poca_learner_optimizations,
        _process_poca_trajectory_batch, POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES)

    configure_poca_learner_optimizations(
        cuda_graphs=os.environ.get("BEES_LEARNER_CUDA_GRAPHS") == "1",
        graph_eager_diagnostic=graph_eager,
    )
    install_value_estimate_key_fix()
    parsed = BehaviorIdentifiers.from_name_behavior_id(behavior)
    settings = copy.deepcopy(options.behaviors[parsed.brain_name])
    settings.threaded = False
    settings.init_path = None
    artifact = root / "discarded-optimizer"
    artifact.mkdir(mode=0o700)
    trainer = POCATrainer(parsed.brain_name, 1, settings, True, False,
                          42, str(artifact))
    trainer.add_policy(parsed, policy)
    # Prevent all publication/checkpoint/summary operations during qualification.
    trainer._maybe_save_model = lambda *_: None
    trainer._maybe_write_summary = lambda *_: None
    def parameter_state():
        return {
            role: {name: value.detach().cpu().clone()
                   for name, value in module.named_parameters() if value.requires_grad}
            for role, module in (("actor", trainer.optimizer.policy.actor),
                                 ("critic", trainer.optimizer.critic))
        }

    def adam_state():
        return {
            key: {name:(value.detach().cpu().clone() if torch.is_tensor(value) else value)
                  for name,value in state.items()}
            for key,state in trainer.optimizer.optimizer.state_dict()["state"].items()
        }

    if snapshot is not None:
        snapshot["initial"] = parameter_state()
    gradient_samples = []
    step_trace = []
    if numerical:
        # The native fused Adam step is eager even with a captured backward.
        # Sample the first two actual reduced gradients, without changing
        # the backward, optimizer or RNG. Never copy to host during capture.
        named = [(role+"."+name, parameter)
                 for role, module in (("actor", trainer.optimizer.policy.actor),
                                      ("critic", trainer.optimizer.critic))
                 for name, parameter in module.named_parameters() if parameter.requires_grad]
        def maxima(pairs):
            if not pairs:
                return (), None
            names, tensors = zip(*pairs)
            # Keep these detached scalar results on-device until the update
            # boundary; no extra synchronization in the graph replay loop.
            return names, torch.stack(torch._foreach_norm(list(tensors),float("inf")))
        def sample_gradient(adam, args, kwargs):
            if torch.cuda.is_current_stream_capturing():
                return
            if len(gradient_samples)<2:
                gradient_samples.append({
                    role: {name: parameter.grad.detach().cpu().clone()
                           for name, parameter in module.named_parameters()
                           if parameter.requires_grad and parameter.grad is not None}
                    for role, module in (("actor", trainer.optimizer.policy.actor),
                                         ("critic", trainer.optimizer.critic))
                })
            if trace_gradients:
                step_trace.append({"gradient":maxima([
                    (name, parameter.grad.detach()) for name,parameter in named
                    if parameter.grad is not None])})
        def sample_moments(adam, args, kwargs):
            if not trace_gradients or torch.cuda.is_current_stream_capturing():
                return
            if not step_trace:
                return
            step_trace[-1]["adam_second_moment"] = maxima([
                (name, adam.state[parameter]["exp_avg_sq"].detach())
                for name,parameter in named
                if "exp_avg_sq" in adam.state.get(parameter,{})])
        trainer.optimizer.optimizer.register_step_pre_hook(sample_gradient)
        if trace_gradients:
            trainer.optimizer.optimizer.register_step_post_hook(sample_moments)
        snapshot["updates"] = []
    target = settings.hyperparameters.buffer_size
    distinct = sum(len(record.steps) for record in records)
    if not distinct:
        raise RuntimeError("Empty disposable PPO fixture.")
    from bees_hub_live_metrics import kernel_dispatch_counts
    dispatch_start = kernel_dispatch_counts()
    measured = []
    for update in range(updates):
        started = time.perf_counter()
        index = 0
        while trainer.update_buffer.num_experiences < target:
            cohort = []
            experiences = 0
            remaining = target-trainer.update_buffer.num_experiences
            limit = min(remaining, POCA_TRAJECTORY_BATCH_MAX_EXPERIENCES)
            while experiences < limit:
                record = records[index % len(records)]
                if cohort and experiences+len(record.steps)>limit:
                    break
                cohort.append(record)
                experiences += len(record.steps)
                index += 1
            _process_poca_trajectory_batch(trainer, cohort)
        torch.cuda.synchronize()
        preparation = time.perf_counter()-started
        actual = trainer.update_buffer.num_experiences
        before = torch.cuda.memory_allocated()
        torch.cuda.reset_peak_memory_stats()
        started = time.perf_counter()
        try:
            if not trainer._update_policy():
                raise RuntimeError("MA-POCA qualification update did not complete.")
        finally:
            if trace_gradients:
                try:
                    import math
                    def serialize(pair):
                        names, values = pair
                        return {} if values is None else {
                            name: value if math.isfinite(value) else str(value)
                            for name,value in zip(names,values.cpu().tolist())}
                    with (root/"optimizer-trace.jsonl").open("a",encoding="utf-8") as stream:
                        for index,row in enumerate(step_trace,1):
                            stream.write(json.dumps({"update":update+1,"minibatch":index,
                                **{key:serialize(pair) for key,pair in row.items()}},
                                allow_nan=False)+"\n")
                except (RuntimeError,OSError) as exc:
                    print("[Bees numerical trace] "+str(exc),flush=True)
                finally:
                    step_trace.clear()
        torch.cuda.synchronize()
        elapsed = time.perf_counter()-started
        from bees_mlagents_ppo_compat import _POCA_TIMING_STATE
        measured.append({
            "experiences":actual, "trajectory_preparation_seconds":preparation,
            "update_seconds":elapsed, "update_experiences_per_second":actual/elapsed,
            "allocated_before_bytes":before,
            "peak_allocator_bytes":torch.cuda.max_memory_allocated(),
            **{key:int(getattr(_POCA_TIMING_STATE,key,0)) for key in (
                "graph_full_captures","graph_full_replays","graph_adam_captures",
                "graph_adam_replays","dual_graph_captures","dual_graph_replays",
                "graph_layout_skips","graph_memory_skips")},
        })
        if trainer.update_buffer.num_experiences:
            raise RuntimeError("Disposable PPO update did not consume its buffer.")
        if numerical:
            from bees_hub_live_metrics import ROOT_ENV
            sample = json.loads((Path(os.environ[ROOT_ENV])/"ppo-live.json").read_text())
            expected = {"Losses/Policy Loss", "Losses/Value Loss", "Losses/Baseline Loss",
                        "Policy/Entropy", *("Policy/Entropy/"+group for group in
                        ("movement","aiming","firing","special_abilities","communication"))}
            stats = sample["learning_stats"]
            if sample["updates"] != update+1 or set(stats) != expected:
                raise RuntimeError("Incomplete PPO learning telemetry: "+str(sorted(expected-set(stats))))
            measured[-1].update(learning_stats=stats,
                                secondary_minibatches=sample.get("secondary_minibatches",0),
                                secondary_rows=sample.get("secondary_rows",0))
            snapshot["updates"].append({"initial":snapshot["initial"],
                                        "final":parameter_state(), "adam":adam_state()})
            print(json.dumps({"component":"numerical_update","update":update+1,
                              **measured[-1]},allow_nan=False),flush=True)
            if after_update is not None:
                after_update(trainer.optimizer.policy, update+1)
    if numerical:
        if len(gradient_samples)!=2:
            raise RuntimeError("Qualification did not sample two actual optimizer gradients.")
        snapshot["gradients"] = gradient_samples
    if not all(torch.isfinite(value).all().item() for module in (
                   trainer.optimizer.policy.actor, trainer.optimizer.critic)
               for value in module.state_dict().values() if torch.is_tensor(value)):
        raise RuntimeError("MA-POCA qualification generated nonfinite parameters.")
    if snapshot is not None:
        snapshot["final"] = parameter_state()
        snapshot["adam"] = {
            key: {name:(value.detach().cpu().clone() if torch.is_tensor(value) else value)
                  for name,value in state.items()}
            for key,state in trainer.optimizer.optimizer.state_dict()["state"].items()
        }
        for state in snapshot["adam"].values():
            if not all(torch.isfinite(value).all().item() for value in state.values()
                       if torch.is_tensor(value)):
                raise RuntimeError("MA-POCA qualification generated nonfinite optimizer state.")
    dispatches = {key:value-dispatch_start.get(key,0)
                  for key,value in kernel_dispatch_counts().items()
                  if value>dispatch_start.get(key,0)}
    return {"component":"disposable_poca_update",
            **measured[-1], "learner_kernel_requests":learner_kernel_requests(),
            "kernel_python_dispatches":dispatches,
            "distinct_fixture_experiences":distinct,
            "replayed_fixture":updates>1 or any(row["experiences"]>distinct for row in measured),
            "minibatch_size":settings.hyperparameters.batch_size,
            "epochs":settings.hyperparameters.num_epoch,
            "update_measurements":measured, "weights_saved":False,
            "temporary_comparison_state":snapshot is not None}


def _learner_comparison_worker(fixture, destination, selector, requests, updates,
                               numerical=None):
    """Fresh process: import-time kernel flags cannot leak between modes."""
    import pickle
    import random
    limit_threads()
    if numerical:
        # Keep the private inference subprocess in this mode's process
        # group, so a fatal native learner exit cannot orphan GPU work.
        os.setsid()
    for key in LEARNER_KERNEL_FLAGS:
        os.environ.pop(key, None)
    os.environ.update(requests)
    if selector:
        os.environ.pop("CUDA_VISIBLE_DEVICES", None)
        os.environ.update(selector)
    # The fixture was captured by this tool in private local storage.
    # Never load an untrusted pickle or modify a source checkpoint.
    fixture_data = pickle.loads(Path(fixture).read_bytes())
    options, behavior, spec, weights, records = fixture_data[:5]
    import numpy as np
    from bees_wan_actor_worker import _build_template_policy
    from mlagents.plugins.trainer_type import register_trainer_plugins
    register_trainer_plugins()
    torch = configure_torch(options, "cuda",gpu_count=2 if numerical and numerical["dual"] else 1)
    torch.cuda.set_device(0)
    random.seed(42)
    np.random.seed(42)
    torch.manual_seed(42)
    policy = _build_template_policy(behavior, spec, options, 42)
    policy.load_weights(weights)
    random.seed(42)
    np.random.seed(42)
    torch.manual_seed(42)
    output = Path(destination)
    work = output.parent / (output.stem + "-work")
    work.mkdir(mode=0o700)
    os.environ["BEES_TRAINING_LOG_DIR"] = str(work)
    state = {}
    if numerical:
        settings = options.behaviors[behavior.split("?")[0]].hyperparameters
        settings.buffer_size = min(settings.buffer_size,
                                   settings.batch_size*numerical["buffer_minibatches"])
        # The real publisher writes only to this private qualification UUID.
        from bees_hub_live_metrics import ROOT_ENV, JOB_ENV
        job_id = str(uuid.uuid4())
        telemetry = work/job_id
        telemetry.mkdir(mode=0o700)
        os.environ.update({ROOT_ENV:str(telemetry), JOB_ENV:job_id})
        with qualification_inference(work, telemetry, job_id, options, behavior,
                                     spec, fixture_data[5], policy, numerical) as check:
            metrics = ppo(work, options, behavior, spec, policy, records,
                          updates=updates, snapshot=state, numerical=True,
                          after_update=check,
                          graph_eager=numerical.get("graph_eager",False),
                          trace_gradients=numerical.get("trace_gradients",False))
    else:
        metrics = ppo(work, options, behavior, spec, policy, records,
                      updates=updates, snapshot=state)
    torch.save({"state":state, "metrics":metrics}, output)


from contextlib import contextmanager


@contextmanager
def qualification_inference(work, telemetry, job_id, options, behavior, spec,
                            sample, policy, numerical):
    """Real shared inference owner; publish successive disposable policy cohorts.

    The dual mode uses its measured memory heartbeat and the production
    secondary-device lease. No fake memory admission or live Hub paths.
    """
    import pickle
    from mlagents.torch_utils import torch
    from mlagents.trainers.behavior_id_utils import get_global_agent_id
    from bees_wan_actor_worker import LocalInferenceClient
    from bees_inference_qualification import resized_sample, compare_outputs

    with tempfile.TemporaryDirectory(prefix="bees-q-owner-",dir="/tmp") as temporary:
        directory = Path(temporary)
        (directory/"key").write_bytes(secrets.token_bytes(32))
        (directory/"key").chmod(0o600)
        env = os.environ.copy()
        env.pop("CUDA_VISIBLE_DEVICES",None)
        env.update(numerical["owner_selector"])
        env.update({"BEES_HUB_WAN_JOB_ID":job_id,
                    "BEES_LOCAL_INFERENCE_METRICS_PATH":str(telemetry/"inference-live.json"),
                    "PYTHONFAULTHANDLER":"1"})
        if numerical["dual"]:
            lock = str(work/"secondary-gpu")
            route = work/"secondary-share"
            route.write_text("50\n",encoding="ascii")
            os.environ.update({"BEES_SECONDARY_LEARNER_GPU_LOCK":lock,
                               "BEES_SECONDARY_LEARNER_SHARE":str(route)})
            env["BEES_PRIMARY_INFERENCE_GPU_LOCK"] = lock
        owner = subprocess.Popen([sys.executable,"-B",str(Path(__file__).with_name(
            "bees_wan_actor_worker.py")),"--local-inference-owner",str(directory)],env=env)
        client = None
        try:
            deadline = time.monotonic()+90
            while not (directory/"ready").exists():
                if owner.poll() is not None or time.monotonic()>=deadline:
                    raise RuntimeError(f"Qualification inference startup failed: {owner.poll()}")
                time.sleep(0.1)
            client = LocalInferenceClient(directory)
            def check(updated, version):
                weights = {name:value.detach().cpu().clone() if torch.is_tensor(value) else value
                           for name,value in updated.get_weights().items()}
                key = (job_id,behavior,version,hashlib.sha256(pickle.dumps(weights,protocol=5)).hexdigest())
                if client.request("register",key,spec,copy.deepcopy(options),42,
                                  {"weights":weights,"step":updated.get_current_step()}) is not True:
                    raise RuntimeError("Inference owner did not install qualification policy.")
                for count in (1,8,64):
                    steps = resized_sample(sample,count)
                    ids = [get_global_agent_id(0,int(agent)) for agent in steps.agent_id]
                    for _ in range(4):
                        result = client.request("infer",key,steps,ids)
                        compare_outputs([result],[result],False)
                stats = client.request("stats")
                print(json.dumps({"component":"qualification_inference","version":version,
                                  "requests":stats["requests"],"policy_loads":stats["policy_loads"],
                                  "model_reuses":stats["model_reuses"]},allow_nan=False),flush=True)
            check(policy,0)
            yield check
        finally:
            if client is not None:
                client.close()
            status = owner.poll()
            if status is None:
                owner.terminate()
                try:
                    owner.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    owner.kill()
                    owner.wait()
            else:
                print(f"[Bees numerical qualification] inference owner exited {status}",flush=True)


def _compare_parameter_updates(reference, candidate):
    """Compare actual actor/critic parameter changes, not full-weight norms."""
    from mlagents.torch_utils import torch
    result = {}
    for role in ("actor", "critic"):
        before = reference["initial"][role]
        other_before = candidate["initial"][role]
        after = reference["final"][role]
        other_after = candidate["final"][role]
        if not before.keys()==other_before.keys()==after.keys()==other_after.keys():
            raise RuntimeError("Learner comparison parameter schema differs: "+role)
        squared_reference = squared_difference = maximum = 0.0
        for name, value in before.items():
            if not torch.equal(value, other_before[name]):
                raise RuntimeError("Learner comparison initial parameter differs: "+role+"."+name)
            baseline = after[name].double()-value.double()
            alternative = other_after[name].double()-value.double()
            difference = alternative-baseline
            squared_reference += float(baseline.square().sum())
            squared_difference += float(difference.square().sum())
            if difference.numel():
                maximum = max(maximum, float(difference.abs().max()))
        norm = squared_reference**0.5
        error = squared_difference**0.5
        result[role] = {
            "reference_update_l2":norm, "difference_l2":error,
            "relative_update_error":error/norm if norm else (0.0 if not error else None),
            "max_absolute_update_error":maximum,
        }
    reference_adam, candidate_adam = reference["adam"], candidate["adam"]
    if reference_adam.keys()!=candidate_adam.keys():
        raise RuntimeError("Learner comparison Adam participation differs.")
    moments = {}
    for key, state in reference_adam.items():
        alternative = candidate_adam[key]
        if state.keys()!=alternative.keys():
            raise RuntimeError("Learner comparison Adam state schema differs.")
        for name, value in state.items():
            other = alternative[name]
            if name=="step":
                if float(value)!=float(other):
                    raise RuntimeError("Learner comparison Adam step counts differ.")
            elif torch.is_tensor(value) and torch.is_tensor(other):
                if value.shape!=other.shape:
                    raise RuntimeError("Learner comparison Adam moment shape differs.")
                a,b = value.double(),other.double()
                if not torch.isfinite(a).all() or not torch.isfinite(b).all():
                    raise RuntimeError("Nonfinite learner comparison Adam moment: "+name)
                mass,delta = moments.get(name,(0.0,0.0))
                moments[name] = (mass+float(a.square().sum()),
                                 delta+float((b-a).square().sum()))
            elif value!=other:
                raise RuntimeError("Learner comparison Adam scalar state differs.")
    result["adam_steps_match"] = True
    result["adam_participating_parameters"] = len(reference_adam)
    result["adam_moments"] = {
        name: {"reference_l2":mass**0.5, "difference_l2":delta**0.5,
               "relative_error":(delta/mass)**0.5 if mass else (0.0 if not delta else None)}
        for name,(mass,delta) in moments.items()
    }
    return result


def compare_learner_kernels(root, job, options, behavior, spec, policy, records,
                            updates, max_relative_update_error):
    import multiprocessing as mp
    import pickle
    from mlagents.torch_utils import torch
    requests = learner_kernel_requests()
    selectors = gpu_selectors(job)
    ids = job["expected_gpu_pci"]
    ids = ids if isinstance(ids,list) else [ids]
    fixture = root/"learner-comparison-fixture.pickle"
    weights = {name:value.detach().cpu().clone() if torch.is_tensor(value) else value
               for name,value in policy.get_weights().items()}
    fixture.write_bytes(pickle.dumps((options,behavior,spec,weights,records), protocol=5))
    fixture.chmod(0o600)
    context = mp.get_context("spawn")
    reports = []
    for index,(pci,selector) in enumerate(zip(ids,selectors)):
        outputs = {}
        for label,flags in (("reference",{}),("candidate",requests)):
            destination = root/f"learner-{index}-{label}.pt"
            process = context.Process(target=_learner_comparison_worker,
                args=(str(fixture),str(destination),selector,flags,updates))
            process.start()
            try:
                process.join()
            finally:
                if process.is_alive():
                    process.terminate()
                    process.join()
            if process.exitcode!=0 or not destination.is_file():
                raise RuntimeError("Disposable learner comparison failed: "+pci+" "+label)
            outputs[label] = torch.load(destination,map_location="cpu",weights_only=True)
            destination.unlink()
        reference,candidate = outputs["reference"],outputs["candidate"]
        numerical = _compare_parameter_updates(reference["state"],candidate["state"])
        def steady_rate(metrics):
            # The first update establishes workspace and compiles kernels.
            rows = metrics["update_measurements"][1:]
            return sum(row["experiences"] for row in rows)/sum(row["update_seconds"] for row in rows)
        before,after = steady_rate(reference["metrics"]),steady_rate(candidate["metrics"])
        dispatches = candidate["metrics"]["kernel_python_dispatches"]
        def used(*names):
            return any(count>0 and key.split(":")[0] in names
                       for key,count in dispatches.items())
        observed = {
            "BEES_LEARNER_FUSED_LOSSES":(
                all(used(name) for name in ("fused_policy","fused_value","fused_categorical"))
                and used("fused_gaussian","fused_mixed_continuous")),
            "BEES_PACKED_ATTENTION_TRITON":used("packed_attention","paired_packed_attention"),
            "BEES_LEARNER_BF16":used("bf16_linear","bf16_batched_linear","bf16_mlp",
                                    "bf16_fused_small_mlp","bf16_fused_grouped_mlp",
                                    "bf16_split_weight_gradient"),
            "BEES_LEARNER_SDPA":used("sdpa_api"),
            "BEES_LEARNER_CUDA_GRAPHS":any(
                row.get("graph_full_replays",0)>0 or row.get("graph_adam_replays",0)>0
                for row in candidate["metrics"]["update_measurements"]),
        }
        missing = sorted(key for key in requests if not observed[key])
        within_tolerance = None if max_relative_update_error is None else all(
            numerical[role]["relative_update_error"] is not None
            and numerical[role]["relative_update_error"]<=max_relative_update_error
            for role in ("actor","critic"))
        report = {"component":"learner_kernel_comparison","pci":pci,
            "reference":reference["metrics"],"candidate":candidate["metrics"],
            "reference_steady_update_sps":before,"candidate_steady_update_sps":after,
            "steady_speedup":after/before,"numerical":numerical,
            "requested_modes_not_exercised":missing,
            "all_requested_modes_exercised":not missing,
            "max_relative_update_error":max_relative_update_error,
            "within_tolerance":within_tolerance,
            "scope":"single-device disposable repeated fixture; not live SPS or policy-quality equivalence"}
        reports.append(report)
        print(json.dumps(report,allow_nan=False),flush=True)
    if any(not report["all_requested_modes_exercised"] for report in reports):
        raise RuntimeError("The fixture did not exercise every requested kernel mode; inspect dispatch and graph replay counts.")
    if max_relative_update_error is not None and any(
            report["within_tolerance"] is not True for report in reports):
        raise RuntimeError("Candidate exceeded the requested parameter-update divergence bound.")
    return reports


def numerical_modes():
    all_flags = dict.fromkeys(LEARNER_KERNEL_FLAGS,"1")
    eager_flags = {key:value for key,value in all_flags.items()
                   if key!="BEES_LEARNER_CUDA_GRAPHS"}
    graph_flags = {"BEES_LEARNER_CUDA_GRAPHS":"1"}
    fp32_graph_flags = {**graph_flags,"BEES_PACKED_ATTENTION_TRITON":"1",
                       "BEES_LEARNER_FUSED_LOSSES":"1"}
    modes = [("reference",{},False,0,False)]
    modes.extend((flag.removeprefix("BEES_").lower(),{flag:"1"},False,0,False)
                 for flag in LEARNER_KERNEL_FLAGS)
    modes.extend([
        ("dual_fp32",{},True,0,False),
        ("combined_gpu0",all_flags,False,0,False),
        ("combined_gpu1",all_flags,False,1,False),
        ("combined_dual",all_flags,True,0,False),
        ("graph_shaped_eager",graph_flags,False,0,True),
        ("dual_graphs_fp32",graph_flags,True,0,False),
        ("combined_eager_gpu0",eager_flags,False,0,False),
        ("combined_eager_gpu1",eager_flags,False,1,False),
        ("combined_eager_dual",eager_flags,True,0,False),
        ("combined_graph_shaped_eager",all_flags,True,0,True),
        ("fused_fp32_gpu0",{"BEES_PACKED_ATTENTION_TRITON":"1",
                            "BEES_LEARNER_FUSED_LOSSES":"1"},False,0,False),
        ("fused_fp32_gpu1",{"BEES_PACKED_ATTENTION_TRITON":"1",
                            "BEES_LEARNER_FUSED_LOSSES":"1"},False,1,False),
        ("fused_fp32_dual",{"BEES_PACKED_ATTENTION_TRITON":"1",
                            "BEES_LEARNER_FUSED_LOSSES":"1"},True,0,False),
        ("fused_fp32_graphs_gpu0",fp32_graph_flags,False,0,False),
        ("fused_fp32_graphs_gpu1",fp32_graph_flags,False,1,False),
        ("fused_fp32_graphs_dual",fp32_graph_flags,True,0,False),
    ])
    return modes


def report_optimizer_trace(root, label, reference):
    """Locate the first gross gradient/moment anomaly even if a worker failed."""
    path = root/(label+"-work")/"optimizer-trace.jsonl"
    if not path.is_file():
        return reference, None, False
    rows = [json.loads(line) for line in path.read_text().splitlines()]
    if label=="reference":
        return {(row["update"],row["minibatch"]):row for row in rows}, None, bool(rows)
    first = None
    maxima = {}
    for row in rows:
        baseline = reference.get((row["update"],row["minibatch"]),{}) if reference else {}
        for kind in ("gradient","adam_second_moment"):
            for name,value in row.get(kind,{}).items():
                ref = baseline.get(kind,{}).get(name)
                ratio = value/max(1.0,ref) if isinstance(value,(int,float)) and isinstance(ref,(int,float)) else None
                anomaly = isinstance(value,str) or (ratio is not None and ratio>1000)
                detail = {"update":row["update"],"minibatch":row["minibatch"],
                          "kind":kind,"parameter":name,"maximum_absolute":value,
                          "reference_maximum_absolute":ref,
                          "ratio_with_unit_floor":ratio}
                prior = maxima.get(kind)
                if ratio is not None and (prior is None or ratio>prior["ratio_with_unit_floor"]):
                    maxima[kind] = detail
                if anomaly and first is None:
                    first = detail
    print(json.dumps({"component":"numerical_optimizer_trace","mode":label,
                      "steps_observed":len(rows),"first_gross_anomaly":first,
                      "largest_relative_maxima":maxima},allow_nan=False),flush=True)
    complete = bool(rows) and reference is not None and {(row["update"],row["minibatch"]) for row in rows} == set(reference)
    return reference, first, complete


def compare_numerical_modes(root, job, fixture, updates, buffer_minibatches, tolerance,
                            selected_modes=None, trace_gradients=False):
    """Run the actual PPO path in fresh processes, with isolated mode flags."""
    import multiprocessing as mp
    from mlagents.torch_utils import torch

    selectors = gpu_selectors(job)
    if len(selectors)!=2:
        raise RuntimeError("Numerical lifecycle qualification requires both leased GPUs.")
    dual_selector = {"HIP_VISIBLE_DEVICES":",".join(
        selector["HIP_VISIBLE_DEVICES"] for selector in selectors)}
    modes = numerical_modes()
    # Preserve the original default comparison suite; additional modes are
    # targeted controls for diagnosing the graph-specific divergence.
    modes = modes[:10] if selected_modes is None else [
        row for row in modes if row[0]=="reference" or row[0] in selected_modes]
    context = mp.get_context("spawn")
    reference = None
    reference_trace = None
    failures = []
    inconclusive = []
    for label,flags,dual,index,graph_eager in modes:
        destination = root/(label+".pt")
        selector = dual_selector if dual else selectors[index]
        numerical = {"dual":dual,"owner_selector":selectors[1-index],
                     "buffer_minibatches":buffer_minibatches,
                     "graph_eager":graph_eager,"trace_gradients":trace_gradients}
        print(json.dumps({"component":"numerical_mode_start","mode":label,
                          "flags":flags,"dual":dual,"graph_shaped_eager":graph_eager},
                         allow_nan=False),flush=True)
        process = context.Process(target=_learner_comparison_worker,args=(
            str(fixture),str(destination),selector,flags,updates,numerical))
        process.start()
        try:
            process.join(1800)
        finally:
            if process.is_alive():
                process.terminate()
                process.join(10)
                if process.is_alive():
                    process.kill()
                    process.join()
            # The worker created this private session before importing
            # Torch. A native crash can bypass its inference-owner finally.
            try:
                os.killpg(process.pid,signal.SIGKILL)
            except ProcessLookupError:
                pass
        if trace_gradients:
            reference_trace, anomaly, complete = report_optimizer_trace(root,label,reference_trace)
            if anomaly is not None and label not in failures:
                failures.append(label)
            if not complete and process.exitcode == 0:
                inconclusive.append(label)
        if process.exitcode!=0 or not destination.is_file():
            failures.append(label)
            print(json.dumps({"component":"numerical_mode_failed","mode":label,
                              "returncode":process.exitcode}),flush=True)
            if label=="reference":
                break
            continue
        candidate = torch.load(destination,map_location="cpu",weights_only=True)
        destination.unlink()
        if label=="reference":
            reference = candidate
        try:
            state = candidate["state"]
            metrics = candidate["metrics"]
            checks = []
            for ref, alt in zip(reference["state"]["updates"],state["updates"]):
                checks.append(_compare_parameter_updates(ref,alt))
            gradients = []
            for ref,alt in zip(reference["state"]["gradients"],state["gradients"]):
                check = {}
                for role in ("actor","critic"):
                    if ref[role].keys()!=alt[role].keys() or not ref[role]:
                        raise RuntimeError("Qualification gradient participation differs: "+role)
                    mass = delta = 0.0
                    for name,g in ref[role].items():
                        a,b = g.double(),alt[role][name].double()
                        if not torch.isfinite(a).all() or not torch.isfinite(b).all():
                            raise RuntimeError("Nonfinite qualification gradient: "+role+"."+name)
                        mass += float(a.square().sum())
                        delta += float((b-a).square().sum())
                    check[role] = {"relative_l2":(delta/mass)**0.5 if mass else (0.0 if not delta else None)}
                gradients.append(check)
            dispatches = metrics["kernel_python_dispatches"]
            def used(*names):
                return any(count>0 and key.split(":")[0] in names for key,count in dispatches.items())
            rows = metrics["update_measurements"]
            observed = {
                "BEES_LEARNER_FUSED_LOSSES":used("fused_policy") and used("fused_value")
                    and used("fused_categorical") and used("fused_gaussian","fused_mixed_continuous"),
                "BEES_PACKED_ATTENTION_TRITON":used("packed_attention","paired_packed_attention",
                    "fused_dense_attention","fixed_masked_pool"),
                "BEES_LEARNER_BF16":used("bf16_linear","bf16_batched_linear","bf16_mlp",
                    "bf16_fused_small_mlp","bf16_fused_grouped_mlp","bf16_split_weight_gradient"),
                "BEES_LEARNER_SDPA":used("sdpa_api"),
                "BEES_LEARNER_CUDA_GRAPHS":used("graph_shaped_eager") if graph_eager else any(
                    row.get("dual_graph_replays" if dual else "graph_full_replays",0)>0 for row in rows),
            }
            missing = [flag for flag in flags if not observed[flag]]
            if dual and not any(row["secondary_minibatches"]>0 for row in rows):
                missing.append("dual_gpu_minibatches")
            if missing:
                inconclusive.append(label)
            loss_differences = [
                {name: row["learning_stats"][name]-baseline["learning_stats"][name]
                 for name in row["learning_stats"]}
                for baseline,row in zip(reference["metrics"]["update_measurements"],rows)
            ]
            errors = [check[role]["relative_update_error"] for check in checks for role in ("actor","critic")]
            errors.extend(check[role]["relative_l2"] for check in gradients for role in ("actor","critic"))
            # A finite Adam moment can already be catastrophically corrupted.
            # Reject gross divergence independently of an optional precision bound.
            moments = [moment for check in checks for moment in check["adam_moments"].values()]
            gross_adam = any(moment["difference_l2"] > 1000 * max(1.0, moment["reference_l2"])
                             for moment in moments)
            errors.extend(moment["relative_error"] for moment in moments)
            if gross_adam or (tolerance is not None and any(value is None or value>tolerance for value in errors)):
                if label not in failures:
                    failures.append(label)
            print(json.dumps({"component":"numerical_mode_result","mode":label,
                              "parameter_and_adam_comparison_by_update":checks,
                              "first_two_gradient_comparisons":gradients,
                              "learning_stat_differences_by_update":loss_differences,
                              "metrics":metrics,"missing_execution_modes":missing,
                              "max_relative_error_bound":tolerance},allow_nan=False),flush=True)
        except (RuntimeError,ValueError,KeyError,TypeError) as exc:
            failures.append(label)
            print(json.dumps({"component":"numerical_comparison_failed","mode":label,
                              "error":str(exc)},allow_nan=False),flush=True)
            if label=="reference":
                break
    print(json.dumps({"component":"numerical_qualification_summary","failed":failures,
                      "inconclusive":inconclusive,"scope":"disposable repeated trajectory fixture"}),
          flush=True)
    if failures or inconclusive:
        raise RuntimeError("Numerical qualification failed or left execution modes unexercised.")


def prepare_numerical_fixture(root, job, options, trainer_file, count, fixture_dir):
    """Retain only locally captured disposable data in an optional private directory.

    Pickles are executable input: use only a directory created by this operator,
    never downloaded fixtures or files from an untrusted source.
    """
    import pickle
    import stat
    from mlagents.torch_utils import torch

    if fixture_dir is None:
        fixture = root/"numerical-fixture.pickle"
    else:
        fixture_dir = fixture_dir.absolute()
        fixture_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        info = fixture_dir.lstat()
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid!=os.getuid()
                or info.st_mode & 0o077):
            raise RuntimeError("Numerical fixture directory must be private and owned by the operator.")
        identity = hashlib.sha256(
            json.dumps(job,sort_keys=True).encode()+b"\0"+
            trainer_file.read_bytes()+b"\0"+str(count).encode()
        ).hexdigest()
        fixture = fixture_dir/(identity+".pickle")
        if fixture.exists() or fixture.is_symlink():
            info = fixture.lstat()
            if (not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid()
                    or info.st_mode & 0o077):
                raise RuntimeError("Numerical fixture must be a private locally generated file.")
            print(json.dumps({"component":"numerical_fixture_reused","path":str(fixture)}),
                  flush=True)
            return fixture

    samples = []
    behavior, specs, policies, records = capture(root,job,options,count,inference_sample=samples)
    policy = policies[behavior]
    weights = {name:value.detach().cpu().clone() if torch.is_tensor(value) else value
               for name,value in policy.get_weights().items()}
    fd, temporary = tempfile.mkstemp(prefix=".capture-",dir=fixture.parent)
    try:
        with os.fdopen(fd,"wb") as stream:
            pickle.dump((options,behavior,specs[behavior],weights,records,samples[0]),
                        stream,protocol=5)
        os.replace(temporary,fixture)
    finally:
        Path(temporary).unlink(missing_ok=True)
    print(json.dumps({"component":"numerical_fixture_saved","path":str(fixture)}),flush=True)
    return fixture


def gpu_selectors(job):
    """Use the same physical ROCm identity verification as the native launcher."""
    ids = job["expected_gpu_pci"]
    ids = ids if isinstance(ids, list) else [ids]
    if len(ids) not in (1, 2) or any(not isinstance(item, str) for item in ids):
        raise ValueError("Live GPU qualification requires the frozen GPU PCI identity.")
    verifier = Path(__file__).with_name("experiment_hub_tinybrains_rocm_verify.py")
    env = os.environ.copy()

    def probe(pcis, selector=None):
        child_env = env.copy()
        if selector:
            child_env.pop("CUDA_VISIBLE_DEVICES", None)
            child_env.update(selector)
        result = subprocess.check_output([sys.executable, "-B", str(verifier), *pcis],
                                         env=child_env, text=True, timeout=90)
        record = json.loads(result.strip().splitlines()[-1])
        observed = record.get("runtime_pci_ordinals", [])
        if record.get("pci_addresses") != pcis or set(observed) != set(pcis):
            raise RuntimeError("Qualification GPU visibility differs from the frozen PCI devices.")
        return observed
    observed = probe(ids)
    selectors = []
    for pci in ids:
        selector = {"HIP_VISIBLE_DEVICES": str(observed.index(pci))}
        if len(ids) == 1:
            # The containing runtime may already restrict physical visibility.
            selector = {}
        probe([pci], selector)
        selectors.append(selector)
    return selectors



def resource_sample(job):
    """Read whole qualification cgroup counters, not summed process RSS."""
    result = {"monotonic": time.monotonic(), "gpus": {}}
    try:
        relative = next(line.split(":", 2)[2]
                        for line in Path("/proc/self/cgroup").read_text().splitlines()
                        if line.startswith("0::"))
        base = Path("/sys/fs/cgroup")
        candidate = base / relative.lstrip("/")
        cg = candidate if (candidate/"cpu.stat").is_file() else base
        cpu = dict(line.split() for line in (cg/"cpu.stat").read_text().splitlines())
        result["cpu_usec"] = int(cpu["usage_usec"])
        result["throttled_usec"] = int(cpu.get("throttled_usec",0))
        result["memory_bytes"] = int((cg/"memory.current").read_text())
        maximum = (cg/"memory.max").read_text().strip()
        result["memory_limit_bytes"] = None if maximum=="max" else int(maximum)
        result["tasks"] = int((cg/"pids.current").read_text())
        quota,period=(cg/"cpu.max").read_text().split()
        affinity=len(os.sched_getaffinity(0))
        result["effective_cpu_capacity"]=min(affinity,int(quota)/int(period)) if quota!="max" else affinity
        maximum=(cg/"pids.max").read_text().strip()
        result["tasks_limit"]=None if maximum=="max" else int(maximum)
        memory_events=dict(line.split() for line in (cg/"memory.events").read_text().splitlines())
        result["oom_kills"]=int(memory_events.get("oom_kill",0))
    except (OSError, ValueError, KeyError, StopIteration):
        pass
    ids = job.get("expected_gpu_pci") if job["device"]=="cuda" else []
    ids = ids if isinstance(ids,list) else [ids]
    for pci in ids:
        if not pci:
            continue
        device = Path("/sys/bus/pci/devices")/pci
        try:
            result["gpus"][pci] = {
                "busy_pct": int((device/"gpu_busy_percent").read_text()),
                "vram_used_bytes": int((device/"mem_info_vram_used").read_text()),
                "vram_total_bytes": int((device/"mem_info_vram_total").read_text()),
            }
        except (OSError,ValueError):
            pass
    return result


def summarize_resources(samples):
    if not samples:
        return {}
    a,b=samples[0],samples[-1]
    elapsed=b["monotonic"]-a["monotonic"]
    result={"samples":len(samples),
            "max_sampler_gap_seconds":max((y["monotonic"]-x["monotonic"]
                for x,y in zip(samples,samples[1:])),default=0)}
    if elapsed>0 and "cpu_usec" in a and "cpu_usec" in b:
        result.update(mean_cpu_cores=(b["cpu_usec"]-a["cpu_usec"])/(elapsed*1e6),
                      throttled_seconds=(b["throttled_usec"]-a["throttled_usec"])/1e6)
    for field in ("memory_bytes","tasks"):
        values=[sample[field] for sample in samples if field in sample]
        if values:
            result["peak_"+field]=max(values)
    result["gpus"]={}
    for pci in sorted({pci for row in samples for pci in row["gpus"]}):
        rows=[row["gpus"][pci] for row in samples if pci in row["gpus"]]
        result["gpus"][pci]={"mean_busy_pct":sum(row["busy_pct"] for row in rows)/len(rows),
            "peak_vram_used_bytes":max(row["vram_used_bytes"] for row in rows),
            "vram_total_bytes":rows[0]["vram_total_bytes"]}
    return result


def live_pipeline(root, job, options, behavior, specs, policies, records,
                  populations, clients, seconds, selectors, disposable_ppo):
    """Drive the actual actor/broker pipeline with fixed, untrained snapshots.

    This measures real simulation and upload continuity without publishing an
    optimizer update. Optional PPO uses a separate disposable policy instance.
    """
    from bees_elastic_wan_training import ElasticWanOptions
    from bees_wan_actor_worker import BrokerClient, LocalInferenceClient, _build_template_policy
    from bees_wan_actor_worker import _terminate_detached_actor_unity
    from bees_wan_broker_process import IsolatedElasticWanBroker
    from bees_unity_worker_runtime import StagedUnityPlayer
    from bees_unity_port_reservation import reserve_base_port
    from bees_process_safety import atomic_write_text
    from mlagents.torch_utils import torch

    if os.name != "posix":
        raise RuntimeError("Live multi-collector qualification currently requires Linux.")
    root = root / "live"
    root.mkdir(mode=0o700)
    run = str(uuid.uuid4())
    digest = hashlib.sha256(run.encode()).hexdigest()
    identity = {"BEES_TRAINING_BUILD_ID": digest, "BEES_TRAINING_RUN_ID": run,
                "BEES_TRAINING_COMPATIBILITY_KEY": digest,
                "BEES_TRAINING_ENVIRONMENT_ID": digest}
    os.environ.update(identity)
    options = copy.deepcopy(options)
    options.checkpoint_settings.run_id = run
    options.env_settings.seed = job["seed"]
    options.env_settings.env_args = list(job["environment_args"])
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    secret = secrets.token_hex(32)
    key = root / "token"
    with key.open("x", encoding="ascii") as handle:
        os.chmod(key, 0o600)
        handle.write(secret + "\n")
    broker = IsolatedElasticWanBroker(
        ElasticWanOptions(max_actors=clients, min_actors=0, broker_port=port,
                          worker_diagnostics=True),
        options, secret, 0, threaded_mode=True, max_policy_lag=1)
    processes = []
    players = []
    owners = []
    targets = []
    metrics = []
    binaries = []
    stop_file = root / "stop"
    gpu_lock = root / "learner-gpu"
    route = root / "route"
    route.write_text("0\n", encoding="ascii")
    drained = {}
    drain_lock = threading.Lock()
    drain_stop = threading.Event()
    drain_error = []
    drainer = None
    resource_stop = threading.Event()
    resource_rows = []
    resource_thread = None
    monitor = BrokerClient("127.0.0.1", port, secret)
    session = monitor.session()["session_id"]
    control = broker.initialize_control({})
    versions = {name: broker.publish_policy(name, policy)
                for name, policy in policies.items()}
    team = behavior.partition("?team=")[2]
    if team in ("0", "1"):
        broker.observe_learning_team(int(team))

    def drain():
        try:
            while not drain_stop.is_set():
                batches = broker.drain_current_batches(16)
                if not batches:
                    drain_stop.wait(0.002)
                    continue
                for batch in batches:
                    if batch["policy_versions"] != versions or batch["control_epoch"] != control:
                        raise RuntimeError("Fixed qualification cohort changed identity.")
                    steps = sum(len(t.steps) for t in batch["trajectories"])
                    if steps != batch["step_count"] or not broker.record_consumed_batch(batch):
                        raise RuntimeError("Live qualification rejected an otherwise current batch.")
                    broker.record_versioned_trajectory_consumed(batch["actor_id"], steps, 0)
                    broker.record_ppo_trajectory_delivered(steps)
                    with drain_lock:
                        drained[batch["actor_id"]] = drained.get(batch["actor_id"], 0) + steps
        except BaseException as exc:
            drain_error.append(exc)

    def sample_resources():
        while not resource_stop.is_set():
            resource_rows.append(resource_sample(job))
            resource_stop.wait(1.0)

    def health():
        if resource_rows:
            sample = resource_rows[-1]
            limit = sample.get("memory_limit_bytes")
            if limit and sample.get("memory_bytes",0)>=0.90*limit:
                raise RuntimeError("Qualification stopped at 90% of its cgroup memory limit.")
        if drain_error:
            raise RuntimeError("Live qualification drain failed") from drain_error[0]
        if any(p.poll() is not None for p in processes + owners):
            raise RuntimeError("A qualification actor or inference owner exited unexpectedly.")

    def samples():
        result = []
        for filename in metrics:
            try:
                value = json.loads(filename.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                return None
            if value.get("env_resize_failed_target") is not None:
                raise RuntimeError("Qualification actor rejected a resize: " +
                                   str(value.get("env_resize_error")))
            if type(value.get("completed_unity_steps_total")) is not int:
                return None
            result.append(value)
        return result

    def snapshot():
        health()
        rows = samples()
        state = monitor.state(session, -1, -1, 0)
        with drain_lock:
            consumed = dict(drained)
        return rows, state, consumed

    def settled(expected, timeout=180):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            rows, state, _ = snapshot()
            if rows and all(row["env_count"] == target and
                            row["local_env_count"] == target and not row["resize_in_progress"] and
                            row["completed_unity_steps_total"] > 0
                            for row, target in zip(rows, expected)):
                if state["remote_envs"] == sum(expected):
                    return rows
            time.sleep(0.1)
        raise RuntimeError("Live qualification topology did not settle.")

    def infer_stats():
        values = []
        for directory in owner_directories:
            client = LocalInferenceClient(directory)
            try:
                values.append(client.request("stats"))
            finally:
                client.close()
        return values

    def phase(name, duration, work=None):
        before, state_before, consumed_before = snapshot()
        if before is None:
            raise RuntimeError("Qualification actor telemetry unavailable.")
        started = time.monotonic()
        resource_start = max(0,len(resource_rows)-1)
        old_stats = infer_stats()
        if work is not None:
            result = work()
        else:
            result = None
            deadline = started + duration
            while time.monotonic() < deadline:
                health()
                time.sleep(min(0.25, max(0, deadline-time.monotonic())))
        elapsed = time.monotonic()-started
        after, state_after, consumed_after = snapshot()
        new_stats = infer_stats()
        if after is None or any(a["pid"] != b["pid"] or
                a["completed_unity_steps_total"] < b["completed_unity_steps_total"]
                for a,b in zip(after,before)):
            raise RuntimeError("Qualification actor restarted during a measurement.")
        steps = sum(consumed_after.values())-sum(consumed_before.values())
        deltas = [a["completed_unity_steps_total"]-b["completed_unity_steps_total"]
                  for a,b in zip(after,before)]
        if work is None and (steps <= 0 or min(deltas) <= 0):
            raise RuntimeError("No sustained useful progress in qualification phase " + name)
        report = {"component": "live_pipeline", "phase": name,
                  "seconds": elapsed, "environments": state_after["remote_envs"],
                  "consumed_experiences": steps, "experiences_per_second": steps/elapsed,
                  "unity_completions_by_collector": deltas,
                  "resources":summarize_resources(resource_rows[resource_start:]),
                  "broker_backpressure": state_after["broker_backpressure_total"]-
                                         state_before["broker_backpressure_total"],
                  "inference": [{field: new[field]-old[field]
                    for field in ("batches","requests","agents","forward_seconds","refusals","policy_loads")}
                    for old,new in zip(old_stats,new_stats)]}
        if result is not None:
            report["disposable_ppo"] = result
        print(json.dumps(report), flush=True)
        return report

    def resize(expected, desired):
        # One collector at a time: prove another collector kept stepping while
        # this one performed its real admission/retirement handshake.
        for index, count in enumerate(desired):
            if expected[index] == count:
                continue
            before = settled(expected)
            started = time.monotonic()
            atomic_write_text(targets[index], str(count)+"\n", encoding="ascii")
            expected[index] = count
            after = settled(expected)
            deltas = [a["completed_unity_steps_total"]-b["completed_unity_steps_total"]
                      for a,b in zip(after,before)]
            if any(a["pid"] != b["pid"] or delta<0
                   for a,b,delta in zip(after,before,deltas)):
                raise RuntimeError("An actor restarted while resizing.")
            print(json.dumps({"component":"live_resize", "collector":index,
                "new_population":sum(expected),"seconds":time.monotonic()-started,
                "unity_completions_by_collector":deltas,
                "unaffected_progress_observed":any(delta>0 for i,delta in enumerate(deltas) if i!=index)}),
                flush=True)

    owner_directories = []
    inherited = os.environ.copy()
    inherited.pop("BEES_LEARNER_GPU_LOCK", None)

    def start_owner(selector, borrowed=False):
        directory = Path(tempfile.mkdtemp(prefix="bees-qual-gpu-", dir="/tmp"))
        owner_directories.append(directory)
        with (directory/"key").open("xb") as handle:
            os.chmod(handle.name, 0o600)
            handle.write(os.urandom(32))
        child_env = inherited.copy()
        if selector:
            child_env.pop("CUDA_VISIBLE_DEVICES", None)
        # Parent may have selected the learner. Select the intended GPU
        # explicitly using the ordinals verified before importing Torch.
        child_env.update(selector)
        if borrowed:
            child_env.update({"BEES_INFERENCE_GPU_LOCK":str(gpu_lock),
                              "BEES_INFERENCE_GPU_MEMORY_FRACTION":"0.10"})
        process = subprocess.Popen([sys.executable,"-B",
            str(Path(__file__).with_name("bees_wan_actor_worker.py")),
            "--local-inference-owner",str(directory)],env=child_env,start_new_session=True)
        owners.append(process)
        deadline = time.monotonic()+90
        while not (directory/"inference.sock").exists():
            health()
            if time.monotonic()>=deadline:
                raise RuntimeError("Qualification inference owner did not start.")
            time.sleep(0.1)
        return directory

    try:
        resource_thread=threading.Thread(target=sample_resources,daemon=True,
                                         name="qualification-resource-sampler")
        resource_thread.start()
        if selectors:
            primary = start_owner(selectors[-1])
            overflow = start_owner(selectors[0], borrowed=True) if len(selectors)==2 else None
        else:
            primary = overflow = None
        per, extra = divmod(populations[0], clients)
        expected = [per+int(i<extra) for i in range(clients)]
        for index, count in enumerate(expected):
            actor_root = root / ("actor-"+str(index))
            actor_root.mkdir(mode=0o700)
            actor_port, lock = reserve_base_port(root, run+"-"+str(index),64)
            player = StagedUnityPlayer(Path(job["game_binary"]), actor_root)
            players.append((player,lock))
            binary = player.start(job["game_payload_sha256"])
            binaries.append((binary,actor_port))
            target = actor_root/"target"
            target.write_text(str(count)+"\n",encoding="ascii")
            targets.append(target)
            metric = actor_root/"throughput.json"
            metrics.append(metric)
            child_env = inherited.copy()
            child_env.update({"BEES_TRAINING_LOG_DIR":str(actor_root),
                "BEES_TRAINING_STOP_FILE":str(stop_file),
                "BEES_TRAINING_THROUGHPUT_FILE":str(metric),
                "BEES_TRAINING_WORKER_ENVS_FILE":str(target),
                "BEES_LOCAL_TRAJECTORY_UPLOAD":"1",
                "HIP_VISIBLE_DEVICES":"","ROCR_VISIBLE_DEVICES":"","CUDA_VISIBLE_DEVICES":""})
            if primary:
                child_env["BEES_LOCAL_INFERENCE_DIRECTORY"]=str(primary)
            if overflow:
                child_env.update({"BEES_LOCAL_INFERENCE_OVERFLOW":str(overflow),
                    "BEES_LOCAL_INFERENCE_ROUTE":str(route),
                    "BEES_LOCAL_INFERENCE_COLLECTOR_INDEX":str(index),
                    "BEES_LOCAL_INFERENCE_COLLECTOR_COUNT":str(clients)})
            processes.append(subprocess.Popen([sys.executable,"-B",
                str(Path(__file__).with_name("bees_elastic_wan_actor_worker.py")),
                "--actor-key",run+"-"+str(index),"--envs",str(count),
                "--broker-host","127.0.0.1","--broker-port",str(port),
                "--auth-token-file",str(key),"--env",str(binary),
                "--local-base-port",str(actor_port),"--torch-device","cpu",
                "--torch-threads","1"],env=child_env,start_new_session=True))
        drainer=threading.Thread(target=drain,daemon=True,name="qualification-consumer")
        drainer.start()
        settled(expected)
        for population in populations:
            per, extra = divmod(population,clients)
            desired = [per+int(i<extra) for i in range(clients)]
            resize(expected,desired)
            phase("primary-only",seconds)
            if overflow:
                def update(label):
                    import gc
                    import numpy as np
                    np.random.seed(42)
                    torch.manual_seed(42)
                    policy=_build_template_policy(behavior,specs[behavior],options,42)
                    policy.load_weights(policies[behavior].get_weights())
                    work=root/(label+"-"+str(population)+"-"+uuid.uuid4().hex[:8])
                    work.mkdir(mode=0o700)
                    os.environ["BEES_LEARNER_GPU_LOCK"]=str(gpu_lock)
                    try:
                        return ppo(work,options,behavior,specs[behavior],policy,records)
                    finally:
                        os.environ.pop("BEES_LEARNER_GPU_LOCK",None)
                        del policy
                        gc.collect()
                        torch.cuda.empty_cache()

                if disposable_ppo:
                    baseline=phase("primary-only-with-disposable-ppo",0,
                                   work=lambda:update("primary-ppo"))
                # Trial both device owners without changing the simulation topology.
                atomic_write_text(route,str(max(1,clients//2))+"\n",encoding="ascii")
                time.sleep(5)
                phase("dual-inference",seconds)
                if disposable_ppo:
                    overlap=phase("dual-inference-with-disposable-ppo",0,
                                  work=lambda:update("dual-ppo"))
                    print(json.dumps({"component":"ppo_coexistence_comparison",
                        "environments":population,
                        "optimizer_time_ratio":overlap["disposable_ppo"]["update_seconds"]/
                                               baseline["disposable_ppo"]["update_seconds"],
                        "preparation_time_ratio":overlap["disposable_ppo"]["trajectory_preparation_seconds"]/
                                                baseline["disposable_ppo"]["trajectory_preparation_seconds"],
                        "collector_experiences_per_second_primary":baseline["experiences_per_second"],
                        "collector_experiences_per_second_dual":overlap["experiences_per_second"],
                        "same_disposable_fixture":True}),flush=True)
                atomic_write_text(route,"0\n",encoding="ascii")
                time.sleep(5)
        # Exercise retirement even when the requested sweep was increasing.
        per,extra=divmod(populations[0],clients)
        resize(expected,[per+int(i<extra) for i in range(clients)])
        phase("returned-to-initial-population",seconds)
    finally:
        resource_stop.set()
        if resource_thread is not None:
            resource_thread.join(timeout=5)
        stop_file.touch()
        for process in processes:
            try:
                process.wait(timeout=30)
            except subprocess.TimeoutExpired:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
        drain_stop.set()
        if drainer is not None:
            drainer.join(timeout=10)
        monitor.close()
        try:
            broker.close()
        finally:
            for process in owners:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
            for binary,actor_port in binaries:
                _terminate_detached_actor_unity(binary,actor_port,reason="live qualification",port_count=64)
            for player,lock in players:
                try:
                    player.close()
                finally:
                    lock.close()
            import shutil
            for directory in owner_directories:
                shutil.rmtree(directory,ignore_errors=True)


def adaptive_lifecycle(job, seconds, target_sps=None, *, arenas_per_process=None):
    """Exercise actual learner, policy publication and capacity control together.

    Run inside an exclusive, disposable training container/cgroup with the
    frozen runtime and GPU/CPU lease mounted. No Hub enrollment or checkpoint
    ancestry is inherited; the only output retained is observational stdout.
    """
    import psutil
    from bees_release_runtime import _entries_from_files, _runtime_source_files, _runtime_version
    from bees_unity_worker_runtime import clone_or_copy
    from experiment_hub_bees_native_train import inspect_job, require_file, native_gpu_kernel_environment

    if os.name != "posix" or not job.get("local_collectors"):
        raise ValueError("Adaptive qualification requires Linux and isolated local collectors.")
    initial = resource_sample(job)
    if not initial.get("memory_limit_bytes") or "cpu_usec" not in initial:
        raise RuntimeError("Adaptive qualification requires a finite, exclusive training cgroup.")
    if initial.get("effective_cpu_capacity")!=job.get("cpu_quota"):
        raise RuntimeError("Qualification CPU capacity differs from the frozen job lease.")
    runtime = Path(job["training_script"]).parent
    source = Path(__file__).resolve().parent
    # Match the complete package inventory, including newly introduced policy
    # modules and configuration. inspect_job separately verifies installed bytes.
    source_version = _runtime_version(_entries_from_files(_runtime_source_files(source)))
    if source_version != job["runtime_version"]:
        raise RuntimeError("Qualification requires a current immutable Bees runtime: "
                           f"source={source_version}, job={job['runtime_version']}.")

    with tempfile.TemporaryDirectory(prefix="bees-adaptive-qualification-") as folder:
        identity = str(uuid.uuid4())
        root = Path(folder).resolve()/identity
        root.mkdir(mode=0o700)
        scratch = copy.deepcopy(job)
        for key in (
            "wan_actors", "wan_actor_slots", "wan_actor_capacity", "wan_broker_port",
            "wan_key_file", "wan_key_fingerprint", "wan_release_sha256",
            "evaluation_schedule", "evaluation_definition",
        ):
            scratch.pop(key, None)
        scratch.update(schema_version=2, job_id=identity, output_root=str(root),
                       lineage_root_id=identity, continuation_of_job_id=None,
                       expected_parent_model_sha256=None,
                       expected_parent_checkpoint_sha256=None,
                       evaluation_profile="off", auto_envs=True)
        # Preserve the frozen opponent recipe without sharing writable files
        # or importing the source job's checkpoint ancestry.
        historical = scratch.get("historical_opponents", [])
        if not isinstance(historical, list) or len(historical) > 64:
            raise ValueError("Invalid frozen historical checkpoint pool.")
        if historical:
            source_pool = Path(job["output_root"])/"historical-opponents"
            staged_pool = root/"historical-opponents"
            staged_pool.mkdir(mode=0o700)
            for opponent in historical:
                sha = opponent.get("model_sha256") if isinstance(opponent, dict) else None
                if (not isinstance(sha, str) or len(sha) != 64 or
                        any(char not in "0123456789abcdef" for char in sha)):
                    raise ValueError("Invalid frozen historical opponent digest.")
                name = sha + ".onnx"
                original = require_file(source_pool/name, sha)
                clone_or_copy(str(original), str(staged_pool/name))
        definition = root/"job.json"
        definition.write_text(json.dumps(scratch), encoding="utf-8")
        definition.chmod(0o600)
        inspect_job(definition)
        # Strip managed-control variables rather than risk notifying a real Hub
        # or importing its stop marker, runtime override or credentials.
        env = {key:value for key,value in os.environ.items()
               if not key.startswith("BEES_")}
        # Match native defaults; explicit zero overrides remain meaningful
        # so a reference run can disable individual or all accelerated paths.
        kernel_environment = native_gpu_kernel_environment(scratch["device"],os.environ)
        env.update(kernel_environment)
        if arenas_per_process is not None:
            if type(arenas_per_process) is not int or not 1<=arenas_per_process<=16:
                raise ValueError("Arena density must be between 1 and 16.")
            env["BEES_LOCAL_ARENAS_PER_PROCESS"] = str(arenas_per_process)
        adaptive_requests = {key:value for key,value in kernel_environment.items() if value=="1"}
        command = [sys.executable, "-B", str(runtime/"experiment_hub_bees_native_train.py"),
                   "--job", str(definition)]
        print(json.dumps({"component":"adaptive_lifecycle_start",
            "runtime_version":scratch["runtime_version"], "device":scratch["device"],
            "initial_environments":scratch["num_envs"], "collectors":scratch["local_collectors"],
            "requested_arenas_per_process":arenas_per_process,
            "cpu_quota":scratch["cpu_quota"], "expected_gpu_pci":scratch["expected_gpu_pci"],
            "scope":"local disposable production supervisor",
            "learner_kernel_requests": adaptive_requests,
            "learner_kernel_environment": kernel_environment,
            "target_first_epoch_sps": target_sps,
            "remote_actors":0, "evaluation_enabled":False}), flush=True)
        process = subprocess.Popen(command, env=env, start_new_session=True)
        owner = psutil.Process(process.pid)
        descendants = {}
        samples = []
        stable_populations = set()
        routes = set()
        learner_shares = set()
        actor_pids = {}
        actor_restarts = False
        last_ppo = None
        first_ppo = None
        last_observed_update = 0
        observed_cache_updates = 0
        gpu_group_cache_observations = 0
        peak_optimizer_workspace = 0
        peak_gpu_group_cache = 0
        first_update_at = None
        last_report = 0.0
        launched = time.monotonic()
        failure = None
        window_complete = False
        first_broker = last_broker = None
        first_inference = {}
        last_inference = {}
        capacity_state = None
        confirmation = None
        confirmation_key = None
        confirmation_started = None
        confirmation_baseline = None
        latest_confirmation = None

        def read(name):
            try:
                path = root/name
                if path.is_symlink() or path.stat().st_size>262144:
                    return None
                value = json.loads(path.read_text(encoding="utf-8"))
                return value if isinstance(value,dict) else None
            except (OSError, ValueError):
                return None

        def remember_children():
            try:
                for child in owner.children(recursive=True):
                    descendants[child.pid] = child
            except psutil.Error:
                pass

        def stop_and_reap():
            # Use the ordinary supervisor's cooperative checkpoint/cleanup
            # path first. If it fails, terminate only identified descendants.
            remember_children()
            if process.poll() is None:
                (root/"stop.request").touch()
                try:
                    process.wait(timeout=180)
                except subprocess.TimeoutExpired:
                    remember_children()
                    process.send_signal(signal.SIGINT)
                    try:
                        process.wait(timeout=90)
                    except subprocess.TimeoutExpired:
                        remember_children()
                        process.kill()
                        process.wait(timeout=10)
            survivors = []
            for child in descendants.values():
                try:
                    if child.is_running() and child.status()!=psutil.STATUS_ZOMBIE:
                        child.terminate()
                        survivors.append(child)
                except psutil.NoSuchProcess:
                    pass
            if survivors:
                _, alive = psutil.wait_procs(survivors, timeout=10)
                for child in alive:
                    try:
                        child.kill()
                    except psutil.NoSuchProcess:
                        pass
                _, alive = psutil.wait_procs(alive, timeout=10)
                if alive:
                    raise RuntimeError("Qualification descendants did not terminate; dispose of the container.")
            return bool(survivors)

        try:
            while process.poll() is None:
                now = time.monotonic()
                remember_children()
                sample = resource_sample(scratch)
                samples.append(sample)
                limit = sample.get("memory_limit_bytes")
                if not limit or sample.get("memory_bytes",limit)>=0.90*limit:
                    raise RuntimeError("Adaptive qualification exceeded its RAM headroom or lost telemetry.")
                ppo = read("ppo-live.json")
                if ppo and ppo.get("job_id")==identity and ppo.get("updates",0)>0:
                    if first_ppo is None:
                        first_ppo = ppo
                        first_update_at = now
                        samples = [sample]
                    last_ppo = ppo
                    if ppo["updates"] > last_observed_update:
                        last_observed_update = ppo["updates"]
                        if "gpu_group_cache_bytes" in ppo:
                            observed_cache_updates += 1
                            gpu_group_cache_observations += int(ppo["gpu_group_cache_bytes"] > 0)
                            peak_gpu_group_cache = max(peak_gpu_group_cache, ppo["gpu_group_cache_bytes"])
                        peak_optimizer_workspace = max(peak_optimizer_workspace, ppo.get("peak_workspace_bytes",0))
                actors = [read(f"collector-{index}-throughput.json")
                          for index in range(scratch["local_collectors"])]
                if all(row and type(row.get("pid")) is int for row in actors):
                    for index,row in enumerate(actors):
                        previous = actor_pids.setdefault(index,row["pid"])
                        if previous!=row["pid"]:
                            actor_restarts = True
                    if all(row.get("resize_in_progress") is False and
                           row.get("env_count")==row.get("local_env_count") and
                           type(row.get("env_count")) is int for row in actors):
                        stable_populations.add(sum(row["env_count"] for row in actors))
                try:
                    route = int((root/"inference-route").read_text())
                    routes.add(route)
                except (OSError, ValueError):
                    pass
                try:
                    learner_shares.add(int((root/"secondary-learner-share").read_text()))
                except (OSError, ValueError):
                    pass
                if first_update_at is not None:
                    capacity = read("capacity-live.json")
                    if (capacity and capacity.get("job_id")==identity and
                            0<=now-capacity.get("sampled_monotonic",0)<=15):
                        capacity_state=capacity
                    else:
                        capacity_state=None
                    if (capacity_state and capacity_state.get("search_complete") and
                            all(row and row.get("resize_in_progress") is False and
                                row.get("env_count")==row.get("local_env_count") for row in actors)):
                        population=sum(row["env_count"] for row in actors)
                        environment=capacity_state["environment"]
                        gpu=capacity_state["gpu"]
                        if population==environment["target"]==environment["best"]:
                            expected_rate=environment["rates"][str(population)]
                            if gpu["enabled"]:
                                expected_rate=max(expected_rate,gpu["rates"][str(gpu["route"])]["rate"])
                            key=(population,gpu["route"],expected_rate)
                            if last_ppo.get("secondary_share",0)!=gpu.get("secondary_share",0):
                                key=None
                            if key!=confirmation_key:
                                confirmation_key=key
                                confirmation_started=now
                                confirmation_baseline=None
                                confirmation=None
                            if key is not None and last_ppo["sampled_monotonic"]>confirmation_started:
                                if confirmation_baseline is None:
                                    confirmation_baseline=last_ppo
                                else:
                                    span=last_ppo["sampled_monotonic"]-confirmation_baseline["sampled_monotonic"]
                                    delta=last_ppo["total_minibatches"]-confirmation_baseline["total_minibatches"]
                                    update_delta=last_ppo["updates"]-confirmation_baseline["updates"]
                                    if span>=120 and update_delta>=2:
                                        confirmation={"population":population,"gpu_route":gpu["route"],
                                            "arenas_per_process":environment.get("arenas_per_process"),
                                            "secondary_share":gpu.get("secondary_share",0),
                                            "overflow_request_slots":gpu.get("overflow_request_slots",0),
                                            "overflow_request_slots_total":gpu.get("overflow_request_slots_total",1),
                                            "secondary_minibatches":last_ppo.get("total_secondary_minibatches",0)-
                                                confirmation_baseline.get("total_secondary_minibatches",0),
                                            "seconds":span,"updates":update_delta,
                                            "measured_rate":delta/span,"search_rate":expected_rate,
                                            "rate_ratio":delta/span/expected_rate}
                                        # Use the same completion window for row throughput
                                        # and the chosen production operating point.
                                        for field in ("buffer_experiences", "first_epoch_rows",
                                                      "optimizer_rows"):
                                            name = "total_" + field
                                            if name in last_ppo and name in confirmation_baseline:
                                                confirmation[field+"_per_second"] = (
                                                    last_ppo[name]-confirmation_baseline[name])/span
                                        old_dispatches = confirmation_baseline.get("kernel_python_dispatches", {})
                                        confirmation["kernel_python_dispatch_deltas"] = {
                                            name: count-old_dispatches.get(name, 0)
                                            for name, count in last_ppo.get("kernel_python_dispatches", {}).items()
                                            if count>old_dispatches.get(name, 0)}
                                        confirmation["graph_replay_deltas"] = {
                                            name: last_ppo["total_"+name]-confirmation_baseline["total_"+name]
                                            for name in ("graph_full_replays", "graph_adam_replays", "dual_graph_replays")
                                            if "total_"+name in last_ppo and "total_"+name in confirmation_baseline}
                                        latest_confirmation=confirmation
                        else:
                            confirmation_key=confirmation_baseline=confirmation=None
                    else:
                        confirmation_key=confirmation_baseline=confirmation=None
                    broker = read("wan-status.json")
                    if broker and broker.get("job_id")==identity and "policy_epoch" in broker:
                        if first_broker is None:
                            first_broker = broker
                        last_broker = broker
                    for name in ("inference-live.json","overflow-inference-live.json"):
                        inference = read(name)
                        if inference and inference.get("job_id")==identity:
                            first_inference.setdefault(name,inference)
                            last_inference[name] = inference
                if first_update_at is not None and now-last_report>=30:
                    print(json.dumps({"component":"adaptive_lifecycle_sample",
                        "seconds_since_first_update":now-first_update_at,
                        "ppo_updates":last_ppo["updates"],
                        "ppo_minibatches":last_ppo["total_minibatches"],
                        "ppo_last_update":{key:last_ppo[key] for key in (
                            "update_seconds","cpu_preparation_seconds","gpu_wait_seconds",
                            "gpu_phase_seconds","gpu_fixed_cache_bytes","gpu_group_cache_bytes",
                            "peak_workspace_bytes","group_cache_copy_seconds",
                            "secondary_share","secondary_minibatches","secondary_attempts",
                            "secondary_rows","secondary_busy","secondary_memory_rejections",
                            "secondary_forward_oom","secondary_shrunk_minibatches",
                            "secondary_admission_budget_bytes","secondary_inference_growth_reserve_bytes",
                            "secondary_optimizer_state_transfer_bytes","secondary_optimizer_state_skipped_bytes",
                            "secondary_optimizer_gradient_transfer_bytes",
                        ) if key in last_ppo},
                        "stable_populations":sorted(stable_populations),
                        "gpu_routes_seen":sorted(routes),
                        "secondary_learner_shares_seen":sorted(learner_shares),
                        "capacity":capacity_state,"confirmation":confirmation,
                        "resources":sample}), flush=True)
                    last_report=now
                if first_update_at is None and now-launched>900:
                    raise RuntimeError("No completed PPO update within the qualification startup window.")
                if first_update_at is not None and now-first_update_at>=seconds:
                    window_complete = True
                    break
                time.sleep(1)
        except BaseException as exc:
            failure = exc
        finally:
            forced_cleanup = stop_and_reap()

        if failure is not None:
            raise failure
        if forced_cleanup or process.returncode!=0:
            raise RuntimeError("Production supervisor failed or required forced descendant cleanup.")
        if first_ppo is None or last_ppo is None:
            raise RuntimeError("Adaptive qualification observed no completed optimizer work.")
        updates = last_ppo["updates"]-first_ppo["updates"]
        minibatches = last_ppo["total_minibatches"]-first_ppo["total_minibatches"]
        elapsed = last_ppo["sampled_monotonic"]-first_ppo["sampled_monotonic"]
        resources = summarize_resources(samples)
        observed_seconds = samples[-1]["monotonic"]-samples[0]["monotonic"]
        phase_fields=("total_seconds","total_cpu_preparation_seconds",
                      "total_gpu_wait_seconds","total_gpu_phase_seconds")
        phase_deltas={key:last_ppo[key]-first_ppo[key] for key in phase_fields
                      if key in first_ppo and key in last_ppo}
        # These are wall-clock phase durations, not GPU kernel utilization.
        # The elapsed denominator includes collection and all inter-update gaps.
        phase_fractions={key:phase_deltas[key]/elapsed for key in phase_deltas if elapsed>0}
        secondary_work={key:last_ppo.get("total_"+key,0)-first_ppo.get("total_"+key,0)
                        for key in ("secondary_minibatches","secondary_attempts","secondary_rows",
                                    "secondary_busy","secondary_memory_rejections","secondary_forward_oom",
                                    "secondary_value_batches","secondary_value_rows",
                                    "secondary_shrunk_minibatches",
                                    "secondary_optimizer_state_transfer_bytes","secondary_optimizer_state_skipped_bytes",
                                    "secondary_optimizer_gradient_transfer_bytes")}
        broker_deltas = {}
        if first_broker is not None and last_broker is not None:
            broker_deltas = {key:last_broker[key]-first_broker[key] for key in (
                "policy_epoch","policy_cycle","topology_epoch",
                "accepted_learning_and_other_steps_total","accepted_stale_steps_total",
                "consumed_stale_steps_total","discarded_stale_steps_total",
                "ppo_delivered_steps_total","broker_backpressure_total",
            )}
        inference_deltas = {}
        for name,first in first_inference.items():
            last = last_inference[name]
            delta = {key:last[key]-first[key] for key in (
                "batches","agents","requests","forward_seconds","policy_loads","refusals",
                "snapshot_fetches","snapshot_reuses","model_reuses","snapshot_fetch_seconds",
            ) if key in last and key in first}
            delta["agents_per_batch"] = delta["agents"]/delta["batches"] if delta["batches"] else None
            delta["requests_per_batch"] = delta["requests"]/delta["batches"] if delta["batches"] else None
            inference_deltas[name] = delta
        optimizer_deltas = {key:last_ppo["total_"+key]-first_ppo["total_"+key]
                            for key in ("buffer_experiences","first_epoch_rows","optimizer_rows",
                                        "graph_full_captures","graph_full_replays",
                                        "graph_adam_captures","graph_adam_replays",
                                        "graph_layout_skips","graph_memory_skips",
                                        "dual_graph_captures","dual_graph_replays")
                            if "total_"+key in first_ppo and "total_"+key in last_ppo}
        optimizer_rates = {key:optimizer_deltas[key]/elapsed
                           for key in ("buffer_experiences","first_epoch_rows","optimizer_rows")
                           if elapsed>0 and key in optimizer_deltas}
        # Broker and inference samples have independent clocks/windows.
        # Do not divide these counters by the learner completion span.
        broker_rates = {}
        if first_broker is not None and last_broker is not None:
            span = (last_broker["reported_at_unix_ms"]-
                    first_broker["reported_at_unix_ms"])/1000
            if span>0:
                broker_rates = {key:value/span for key,value in broker_deltas.items()
                                if key.endswith("_steps_total")}
        for name,delta in inference_deltas.items():
            first,last = first_inference[name],last_inference[name]
            span = last["sampled_monotonic"]-first["sampled_monotonic"]
            if span>0 and "agents" in delta:
                delta["agents_per_second"] = delta["agents"]/span
                delta["observed_seconds"] = span
        target_rate = (confirmation or {}).get("first_epoch_rows_per_second")
        target_met = None if target_sps is None or target_rate is None else target_rate>=target_sps
        expected = scratch["expected_gpu_pci"] if scratch["device"]=="cuda" else []
        expected = expected if isinstance(expected,list) else [expected]
        gpu_telemetry_complete = all(set(expected)==set(sample["gpus"]) for sample in samples)
        oom_kills= samples[-1].get("oom_kills",0)-initial.get("oom_kills",0)
        cpu_capacity_complete=all(row.get("effective_cpu_capacity")==scratch["cpu_quota"] for row in samples)
        report = {"component":"adaptive_lifecycle_result",
            "runtime_version":scratch["runtime_version"],
            "observed_seconds":observed_seconds,
            "completed_update_delta":updates,
            "completed_minibatch_delta":minibatches,
            "completed_minibatches_per_second":minibatches/elapsed if elapsed>0 else None,
            "optimizer_counter_deltas":optimizer_deltas,
            "optimizer_rows_per_second":optimizer_rates,
            "learner_kernel_requests":adaptive_requests,
            "learner_kernel_environment":kernel_environment,
            # Python dispatches include capture-time submissions. Replay
            # counters separately identify work executed from cached graphs.
            "kernel_python_dispatches_since_launch":last_ppo.get("kernel_python_dispatches", {}),
            "broker_steps_per_second":broker_rates,
            "target_first_epoch_sps":target_sps,
            "target_measured_first_epoch_sps":target_rate,
            "target_met":target_met,
            "target_gap_sps":None if target_rate is None or target_sps is None else max(0,target_sps-target_rate),
            "stable_populations":sorted(stable_populations),
            "gpu_routes_seen":sorted(routes),
            "secondary_learner_shares_seen":sorted(learner_shares),
            "secondary_optimizer_work":secondary_work,
            "dual_gpu_optimizer_observed":secondary_work["secondary_minibatches"]>0,
            "actor_restarts":actor_restarts, "resources":resources,
            "disposable_lineage":True, "policy_promoted":False,
            "full_requested_window":window_complete,
            "sufficient_completed_work":updates>=2 and minibatches>0 and elapsed>=120,
            "policy_publication_observed":broker_deltas.get("policy_epoch",0)>0,
            "broker_deltas":broker_deltas, "inference_deltas":inference_deltas,
            "ppo_phase_seconds":phase_deltas,"ppo_phase_wall_fractions":phase_fractions,
            "ppo_cache_observations":{"sampled_updates":observed_cache_updates,
                "with_gpu_group_cache":gpu_group_cache_observations,
                "peak_gpu_group_cache_bytes":peak_gpu_group_cache,
                "peak_optimizer_workspace_bytes":peak_optimizer_workspace},
            "gpu_telemetry_complete":gpu_telemetry_complete,
            "cpu_capacity_complete":cpu_capacity_complete,"oom_kills":oom_kills,
            "capacity_state":capacity_state,
            "last_confirmed_operating_point":latest_confirmation,
            "final_operating_point_confirmed":bool(confirmation and confirmation["rate_ratio"]>=0.90
                and (not confirmation["secondary_share"] or confirmation["secondary_minibatches"]>0)),
            "population_change_observed":len(stable_populations)>1,
            "gpu_route_change_observed":len(routes)>1}
        report["requested_arenas_per_process"] = arenas_per_process
        if arenas_per_process is not None and (
                not confirmation or confirmation.get("arenas_per_process") != arenas_per_process):
            report["final_operating_point_confirmed"] = False
        print(json.dumps(report), flush=True)
        if (actor_restarts or not report["sufficient_completed_work"] or
                not report["full_requested_window"] or not report["policy_publication_observed"]
                or not gpu_telemetry_complete or not cpu_capacity_complete or oom_kills>0
                or not report["final_operating_point_confirmed"]
                or (len(expected)==2 and not report["dual_gpu_optimizer_observed"])):
            raise RuntimeError("Adaptive qualification lacks sustained optimizer, publication, resource or final operating-point evidence.")
        if target_sps is not None and target_met is not True:
            raise RuntimeError("Confirmed operating point did not reach the requested first-epoch experience SPS.")
        # A successful run is evidence, not proof of a global throughput maximum.
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--job", type=Path, required=True)
    parser.add_argument("--capture-experiences", type=int, default=2048)
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--repeats", type=int, default=4)
    parser.add_argument("--live-populations", type=int, nargs="+", default=[],
                        help="Total environments per live fixed-policy qualification phase.")
    parser.add_argument("--live-seconds", type=int, default=60)
    parser.add_argument("--disposable-ppo", action="store_true",
                        help="Execute one real update on throwaway weights, never save it.")
    parser.add_argument("--adaptive-seconds", type=int, default=0,
                        help="Run the actual adaptive supervisor in a disposable local lineage for this many seconds after the first completed PPO update.")
    parser.add_argument("--arena-densities", type=int, nargs="+",
                        help="Sequentially qualify these arenas-per-player values (1–16) on the same frozen job and lease; rank confirmed first-epoch SPS.")
    parser.add_argument("--compare-learner-kernels", action="store_true",
                        help="Compare the requested kernel modes against FP32 eager on identical disposable trajectory fixtures, on each leased GPU.")
    parser.add_argument("--numerical-qualification", action="store_true",
                        help="Isolate each native acceleration, compare repeated PPO updates and run updated policies through real shared inference.")
    parser.add_argument("--numerical-modes",nargs="+",
                        choices=[row[0] for row in numerical_modes()],
                        help="Run selected diagnostic modes plus the FP32 reference.")
    parser.add_argument("--trace-optimizer",action="store_true",
                        help="Record named per-minibatch gradient and Adam second-moment maxima.")
    parser.add_argument("--numerical-fixture-dir",type=Path,
                        help="Private operator-owned directory for reusing locally captured numerical fixtures; never use untrusted pickle files.")
    parser.add_argument("--comparison-buffer-minibatches",type=int,default=8,
                        help="Cap disposable numerical PPO buffer at this many original-size minibatches.")
    parser.add_argument("--comparison-updates", type=int, default=3)
    parser.add_argument("--max-relative-update-error", type=float,
                        help="Optional explicit actor/critic relative parameter-update divergence bound for the kernel comparison.")
    parser.add_argument("--target-sps", type=int,
                        help="Require this sustained first-epoch experience rate at the final confirmed adaptive operating point (not repeated PPO row visits).")
    args = parser.parse_args()
    if args.compare_learner_kernels and (
            args.adaptive_seconds or args.live_populations or args.disposable_ppo
            or not 2<=args.comparison_updates<=8 or not learner_kernel_requests()):
        parser.error("Kernel comparison is a separate mode, requires a requested kernel flag and 2–8 updates.")
    if (args.numerical_fixture_dir is not None or args.numerical_modes or args.trace_optimizer) and not args.numerical_qualification:
        parser.error("Numerical fixture, mode selection and optimizer tracing require numerical qualification.")
    if args.numerical_qualification and (
            os.name!="posix" or args.compare_learner_kernels or args.adaptive_seconds or args.live_populations
            or args.disposable_ppo or not 2<=args.comparison_updates<=8
            or not 4<=args.comparison_buffer_minibatches<=32):
        parser.error("Numerical qualification is separate; requires 2–8 updates and 4–32 buffer minibatches.")
    if args.max_relative_update_error is not None and (
            not (args.compare_learner_kernels or args.numerical_qualification)
            or not 0<=args.max_relative_update_error<1):
        parser.error("--max-relative-update-error requires comparison mode and a finite bound in [0,1).")
    if args.arena_densities is not None and (
            not args.adaptive_seconds
            or len(set(args.arena_densities)) != len(args.arena_densities)
            or not all(1<=density<=16 for density in args.arena_densities)):
        parser.error("--arena-densities requires adaptive qualification and distinct densities in 1–16.")
    if args.target_sps is not None and (args.target_sps<=0 or not args.adaptive_seconds):
        parser.error("--target-sps requires a positive rate and adaptive qualification.")
    if args.adaptive_seconds and (not 300<=args.adaptive_seconds<=14400 or
                                 args.live_populations or args.disposable_ppo):
        parser.error("Adaptive qualification requires 300–14400 seconds and is a separate mode.")
    if not 128<=args.capture_experiences<=65536 or not 1<=args.clients<=8 or not 1<=args.repeats<=32:
        parser.error("Invalid qualification sample size.")
    if args.live_populations and (args.clients<2 or not all(args.clients<=n<=64*args.clients for n in args.live_populations)
                                 or not 10<=args.live_seconds<=600):
        parser.error("Invalid live qualification population or duration.")
    limit_threads()
    # Qualification must never publish into an inherited live job.
    for key in tuple(os.environ):
        if key.startswith(("BEES_HUB_", "BEES_TRAINING_", "BEES_LOCAL_INFERENCE_",
                           "BEES_LEARNER_GPU_", "BEES_INFERENCE_GPU_", "BEES_CAPACITY_TRIAL_",
                           "BEES_SECONDARY_LEARNER_", "BEES_PRIMARY_INFERENCE_GPU_")):
            os.environ.pop(key)
    os.environ.pop("BEES_ACTION_GROUP_ENTROPY", None)
    job = json.loads(args.job.read_text(encoding="utf-8"))
    if args.adaptive_seconds:
        if args.arena_densities is None:
            adaptive_lifecycle(job,args.adaptive_seconds,args.target_sps)
        else:
            # Each candidate has an independent disposable lineage, fully
            # reaped before the next run; the resource lease stays identical.
            candidates = []
            for density in args.arena_densities:
                report = adaptive_lifecycle(job,args.adaptive_seconds,
                                            arenas_per_process=density)
                point = report["last_confirmed_operating_point"]
                rate = point.get("first_epoch_rows_per_second")
                if rate is None or rate<=0:
                    raise RuntimeError("Arena density qualification lacks first-epoch SPS.")
                candidates.append({
                    "arenas_per_process":density, "first_epoch_sps":rate,
                    "player_processes":point["population"],
                    "total_arenas":density*point["population"],
                    "gpu_route":point["gpu_route"],
                    "secondary_share":point["secondary_share"],
                })
            ranked = sorted(candidates,key=lambda row:(-row["first_epoch_sps"],
                                                        row["arenas_per_process"]))
            best = ranked[0]
            target_met = None if args.target_sps is None else best["first_epoch_sps"]>=args.target_sps
            print(json.dumps({"component":"arena_density_qualification_result",
                "ranked_candidates":ranked, "best_measured":best,
                "scope":"same frozen curriculum and lease; independent training lineages",
                "target_first_epoch_sps":args.target_sps, "target_met":target_met,
                "applied_to_live_job":False}),flush=True)
            if target_met is False:
                raise RuntimeError("No qualified arena density reached the requested first-epoch SPS.")
        return 0
    job = initial_qualification_job(job)
    if "curriculum" in job:
        print(json.dumps({"component": "qualification_scenario",
                          "stage": 1, "environment_args": job["environment_args"],
                          "scope": "fixed initial curriculum scenario; not a transition test"}), flush=True)
    selectors = gpu_selectors(job) if args.live_populations and job["device"]=="cuda" else []
    if (args.disposable_ppo or args.compare_learner_kernels or args.numerical_qualification) and job["device"]!="cuda":
        parser.error("Disposable PPO qualification requires a GPU job.")
    if selectors and args.disposable_ppo and selectors[0]:
        os.environ.pop("CUDA_VISIBLE_DEVICES",None)
        os.environ.update(selectors[0])
    import yaml
    from experiment_hub_bees_native_train import freeze_trainer, action_group_entropy_json
    with tempfile.TemporaryDirectory(prefix="bees-pipeline-qualification-") as directory:
        root = Path(directory).resolve()
        trainer_file = freeze_trainer(job, root)
        config = yaml.safe_load(trainer_file.read_text(encoding="utf-8"))
        fallback_beta = config["behaviors"]["BeesRL1v1"]["hyperparameters"]["beta"]
        group_entropy = action_group_entropy_json(job, fallback_beta)
        if group_entropy is not None:
            os.environ["BEES_ACTION_GROUP_ENTROPY"] = group_entropy
        print(json.dumps({"component": "qualification_entropy",
                          "coefficients": json.loads(group_entropy) if group_entropy else fallback_beta}), flush=True)
        # Install the learner only after the frozen entropy environment exists.
        from mlagents.trainers.settings import RunOptions
        from mlagents.plugins.trainer_type import register_trainer_plugins
        register_trainer_plugins()
        options = RunOptions.from_dict(config)
        configure_torch(options, "cuda" if args.disposable_ppo else "cpu")
        os.environ["BEES_TRAINING_LOG_DIR"] = str(root)
        if args.numerical_qualification:
            # Compiled HIP helper libraries need an executable cache. The
            # caller may provide one; otherwise use private scratch storage.
            os.environ.setdefault("TRITON_CACHE_DIR",str(root/"triton-cache"))
        if args.numerical_qualification:
            fixture = prepare_numerical_fixture(root,job,options,trainer_file,
                        args.capture_experiences,args.numerical_fixture_dir)
            compare_numerical_modes(root,job,fixture,args.comparison_updates,
                                    args.comparison_buffer_minibatches,args.max_relative_update_error,
                                    args.numerical_modes,args.trace_optimizer)
            return 0
        behavior, specs, policies, records = capture(root, job, options, args.capture_experiences)
        if args.compare_learner_kernels:
            compare_learner_kernels(root,job,options,behavior,specs[behavior],
                                    policies[behavior],records,args.comparison_updates,
                                    args.max_relative_update_error)
            return 0
        print(json.dumps(transport(options, behavior, specs[behavior], policies[behavior], records,
                                   args.clients, args.repeats)), flush=True)
        if args.live_populations:
            live_pipeline(root,job,options,behavior,specs,policies,records,
                          args.live_populations,args.clients,args.live_seconds,selectors,args.disposable_ppo)
        if args.disposable_ppo and len(selectors)!=2:
            print(json.dumps(ppo(root, options, behavior, specs[behavior], policies[behavior], records)), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
