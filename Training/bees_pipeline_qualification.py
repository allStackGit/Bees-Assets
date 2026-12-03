#!/usr/bin/env python3
"""Measure real Bees trajectory transport and MA-POCA capacity in disposable state.

No Hub job, source checkpoint, optimizer state or installed player is modified.
The PPO mode explicitly executes the real update on a freshly initialized
throwaway model, and does not save or promote its weights.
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
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from bees_inference_qualification import configure_torch, limit_threads


def capture(root, job, options, count):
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


def ppo(root, options, behavior, spec, policy, records):
    """Run one full frozen-config update on private, disposable weights."""
    from mlagents.trainers.poca.trainer import POCATrainer
    from mlagents.trainers.behavior_id_utils import BehaviorIdentifiers
    from mlagents.torch_utils import torch
    from bees_mlagents_ppo_compat import install_value_estimate_key_fix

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
    target = settings.hyperparameters.buffer_size
    distinct = sum(len(record.steps) for record in records)
    started = time.perf_counter()
    index = 0
    while trainer.update_buffer.num_experiences < target:
        trainer._process_trajectory(records[index % len(records)])
        index += 1
    torch.cuda.synchronize()
    preparation = time.perf_counter()-started
    actual = trainer.update_buffer.num_experiences
    before = torch.cuda.memory_allocated()
    torch.cuda.reset_peak_memory_stats()
    started = time.perf_counter()
    if not trainer._update_policy():
        raise RuntimeError("MA-POCA qualification update did not complete.")
    torch.cuda.synchronize()
    elapsed = time.perf_counter()-started
    if not all(torch.isfinite(value).all().item() for value in policy.get_weights().values()
               if torch.is_tensor(value)):
        raise RuntimeError("MA-POCA qualification generated nonfinite parameters.")
    return {"component": "disposable_poca_update", "experiences": actual,
            "distinct_fixture_experiences": distinct,
            "replayed_fixture": actual>distinct,
            "minibatch_size": settings.hyperparameters.batch_size,
            "epochs": settings.hyperparameters.num_epoch,
            "trajectory_preparation_seconds": preparation, "update_seconds": elapsed,
            "update_experiences_per_second": actual/elapsed,
            "allocated_before_bytes": before,
            "peak_allocator_bytes": torch.cuda.max_memory_allocated(),
            "weights_saved": False}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--job", type=Path, required=True)
    parser.add_argument("--capture-experiences", type=int, default=2048)
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--repeats", type=int, default=4)
    parser.add_argument("--disposable-ppo", action="store_true",
                        help="Execute one real update on throwaway weights, never save it.")
    args = parser.parse_args()
    if not 128<=args.capture_experiences<=65536 or not 1<=args.clients<=8 or not 1<=args.repeats<=32:
        parser.error("Invalid qualification sample size.")
    limit_threads()
    # Qualification must never publish into an inherited live job.
    for key in tuple(os.environ):
        if key.startswith(("BEES_HUB_", "BEES_TRAINING_", "BEES_LOCAL_INFERENCE_",
                           "BEES_LEARNER_GPU_", "BEES_INFERENCE_GPU_", "BEES_CAPACITY_TRIAL_")):
            os.environ.pop(key)
    import yaml
    from mlagents.trainers.settings import RunOptions
    from mlagents.plugins.trainer_type import register_trainer_plugins
    from experiment_hub_bees_native_train import freeze_trainer
    register_trainer_plugins()
    job = json.loads(args.job.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="bees-pipeline-qualification-") as directory:
        root = Path(directory).resolve()
        trainer_file = freeze_trainer(job, root)
        options = RunOptions.from_dict(yaml.safe_load(trainer_file.read_text(encoding="utf-8")))
        configure_torch(options, "cuda" if args.disposable_ppo else "cpu")
        os.environ["BEES_TRAINING_LOG_DIR"] = str(root)
        behavior, specs, policies, records = capture(root, job, options, args.capture_experiences)
        print(json.dumps(transport(options, behavior, specs[behavior], policies[behavior], records,
                                   args.clients, args.repeats)), flush=True)
        if args.disposable_ppo:
            print(json.dumps(ppo(root, options, behavior, specs[behavior], policies[behavior], records)), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
