#!/usr/bin/env python3
"""Forward-only capacity qualification using the actual frozen Bees player and policy.

This operator tool never constructs a trainer, optimizer, training job or checkpoint.
Run on one explicitly visible GPU, with the source checkout and frozen player mounted.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import multiprocessing as mp
import os
from pathlib import Path
import pickle
import subprocess
import sys
import tempfile
import time
import uuid


def limit_threads():
    os.environ.update({"OMP_NUM_THREADS": "1", "MKL_NUM_THREADS": "1",
                       "OPENBLAS_NUM_THREADS": "1", "BEES_HUB_EVAL_THREADS": "1"})


def initial_qualification_job(job):
    """Use a resolved initial scenario for fixed-policy disposable qualification.

    This deliberately does not emulate a curriculum transition or the hybrid
    learner. Adaptive qualification uses the unmodified frozen curriculum.
    """
    if "curriculum" not in job:
        return job
    from bees_wan_transport import validate_curriculum
    plan = validate_curriculum(job["curriculum"], job["max_steps"])
    stage = plan["stages"][0]
    return {**job, "environment_args": list(stage["environment_args"])}


def configure_torch(options, device, *, gpu_count=1):
    from mlagents.torch_utils import torch, set_torch_config
    torch.set_num_threads(1)
    if torch.get_num_interop_threads() != 1:
        torch.set_num_interop_threads(1)
    options.torch_settings.device = device
    set_torch_config(options.torch_settings)
    torch.set_default_device(None if device == "cpu" else device)
    if device == "cuda" and (not torch.cuda.is_available() or torch.cuda.device_count() != gpu_count):
        raise RuntimeError(f"Qualification needs exactly {gpu_count} visible GPU(s).")
    return torch


def sample_player(job, root):
    import numpy as np
    from mlagents_envs.base_env import ActionTuple
    from mlagents_envs.environment import UnityEnvironment
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel
    from bees_unity_worker_runtime import StagedUnityPlayer
    from bees_unity_port_reservation import reserve_base_port

    player = StagedUnityPlayer(Path(job["game_binary"]), root)
    port, lock = reserve_base_port(root, str(uuid.uuid4()), 1)
    env = None
    try:
        binary = player.start(job["game_payload_sha256"])
        engine = EngineConfigurationChannel()
        engine.set_configuration_parameters(time_scale=20.0)
        env = UnityEnvironment(file_name=str(binary), base_port=port, worker_id=0,
            seed=job["seed"], no_graphics=True, side_channels=[engine],
            additional_args=[*job["environment_args"], "-job-worker-count", "1"])
        env.reset()
        samples = {}
        random = np.random.default_rng(job["seed"])
        for step in range(3):
            for behavior,spec in env.behavior_specs.items():
                decisions,_ = env.get_steps(behavior)
                if not len(decisions):
                    continue
                if behavior not in samples:
                    samples[behavior] = (spec,[])
                samples[behavior][1].append(decisions)
                if step<2:
                    # Exercise different actual observations/masks, without
                    # constructing a trainer or writing any training state.
                    action_spec = spec.action_spec
                    continuous = random.uniform(-1,1,(len(decisions),action_spec.continuous_size)).astype(np.float32)
                    discrete = np.zeros((len(decisions),action_spec.discrete_size),dtype=np.int32)
                    for branch,size in enumerate(action_spec.discrete_branches):
                        scores = random.random((len(decisions),size))
                        if decisions.action_mask is not None:
                            scores[decisions.action_mask[branch]] = -1
                        discrete[:,branch] = scores.argmax(axis=1)
                    env.set_actions(behavior,ActionTuple(continuous,discrete))
            if step<2:
                env.step()
        if not samples:
            raise RuntimeError("No actual Bees decision observations were available from Unity.")
        return samples
    finally:
        try:
            if env is not None:
                env.close()
        finally:
            player.close()
            lock.close()


def resized_sample(source, count):
    import numpy as np
    from mlagents_envs.base_env import DecisionSteps
    indices = np.arange(count) % len(source)
    return DecisionSteps(
        obs=[np.asarray(item)[indices] for item in source.obs],
        reward=np.asarray(source.reward, dtype=np.float32)[indices],
        agent_id=np.arange(count, dtype=np.int32),
        action_mask=None if source.action_mask is None else [np.asarray(item)[indices] for item in source.action_mask],
        # ML-Agents RPC produces a Python list for group IDs.
        group_id=np.asarray(source.group_id, dtype=np.int32)[indices],
        group_reward=np.asarray(source.group_reward, dtype=np.float32)[indices],
    )


def client_run(fixture_file, mode, owner_directory, index, count, iterations, gate, output_file):
    limit_threads()
    if mode == "shared":
        os.environ.update({"HIP_VISIBLE_DEVICES":"","CUDA_VISIBLE_DEVICES":"",
                           "ROCR_VISIBLE_DEVICES":""})
    import traceback
    from bees_wan_actor_worker import LocalInferenceClient, _build_template_policy
    from mlagents.trainers.behavior_id_utils import get_global_agent_id

    connection = None
    try:
        fixture = pickle.loads(Path(fixture_file).read_bytes())
        options, behavior, spec, originals, weights, key = fixture
        decision_sets = [resized_sample(original,count) for original in originals]
        ids = [get_global_agent_id(index,int(agent)) for agent in decision_sets[0].agent_id]
        if mode == "shared":
            connection = LocalInferenceClient(Path(owner_directory))
            connection.request("register", key, spec, options, 42,
                               {"weights": weights, "step": 0})
            def evaluate(decisions):
                return connection.request("infer",key,decisions,ids)
        else:
            torch = configure_torch(options, "cuda")
            policy = _build_template_policy(behavior, spec, options, 42)
            policy.load_weights(weights)
            def evaluate(decisions):
                with torch.inference_mode():
                    return policy.evaluate(decisions,ids)
        for i in range(4):
            evaluate(decision_sets[i%len(decision_sets)])
        gate.wait(timeout=180)
        started = time.perf_counter()
        samples = []
        for i in range(iterations):
            output = evaluate(decision_sets[i%len(decision_sets)])
            # Keep the first full input cycle and one repeated input.
            # Deterministic parity must survive changes to captured buffers;
            # a stochastic repeated input must still draw fresh actions.
            if i<=len(decision_sets):
                samples.append(output)
        ended = time.perf_counter()
        Path(output_file).write_bytes(pickle.dumps({
            "samples": samples, "started": started, "ended": ended,
            "agents": iterations * count,
        }, protocol=5))
    except BaseException:
        traceback.print_exc()
        gate.abort()
        raise
    finally:
        if connection is not None:
            connection.close()


def group_run(root, fixture, mode, clients, count, iterations):
    context = mp.get_context("spawn")
    gate = context.Barrier(clients + 1)
    owner = None
    owner_dir = root / ("owner-" + uuid.uuid4().hex[:8])
    owner_dir.mkdir(mode=0o700)
    processes = []
    try:
        if mode == "shared":
            with (owner_dir / "key").open("xb") as handle:
                handle.write(os.urandom(32))
            owner_env = os.environ.copy()
            owner_env["BEES_LOCAL_INFERENCE_METRICS_PATH"] = str(owner_dir / "metrics.json")
            owner_env["BEES_HUB_WAN_JOB_ID"] = "qualification"
            owner = subprocess.Popen([
                sys.executable, "-B", str(Path(__file__).with_name("bees_wan_actor_worker.py")),
                "--local-inference-owner", str(owner_dir),
            ], env=owner_env)
            deadline = time.monotonic() + 90
            while not (owner_dir / "inference.sock").exists():
                if owner.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("Shared inference owner failed qualification startup.")
                time.sleep(0.1)
        for index in range(clients):
            output = owner_dir / ("client-" + str(index) + ".pickle")
            process = context.Process(target=client_run, args=(
                str(fixture), mode, str(owner_dir), index, count, iterations, gate, str(output)))
            process.start()
            processes.append((process, output))
        gate.wait(timeout=180)
        deadline = time.monotonic() + 300
        for process, output in processes:
            process.join(max(0, deadline - time.monotonic()))
            if process.exitcode != 0 or not output.is_file():
                raise RuntimeError("Inference qualification client failed or timed out.")
        records = [pickle.loads(output.read_bytes()) for _, output in processes]
        elapsed = max(row["ended"] for row in records) - min(row["started"] for row in records)
        counters = None
        if mode == "shared":
            from bees_wan_actor_worker import LocalInferenceClient
            connection = LocalInferenceClient(owner_dir)
            try:
                counters = connection.request("stats")
            finally:
                connection.close()
            if counters["requests"] != clients * (iterations + 4) or (
                    counters["agents"] != clients * (iterations + 4) * count):
                raise RuntimeError("Shared inference did not account for all benchmark requests.")
        result = {
            "mode": mode, "clients": clients, "agents_per_request": count,
            "requests_per_client": iterations, "seconds": elapsed,
            "agents_per_second": sum(row["agents"] for row in records) / elapsed,
            "shared_owner_counters": counters,
        }
        return result, [sample for row in records for sample in row["samples"]]
    finally:
        for process, _ in processes:
            if process.is_alive():
                process.terminate()
            process.join(timeout=10)
            if process.is_alive():
                process.kill()
                process.join()
        if owner is not None and owner.poll() is None:
            owner.terminate()
            try:
                owner.wait(timeout=10)
            except subprocess.TimeoutExpired:
                owner.kill()
                owner.wait()


def compare_outputs(direct, shared, deterministic):
    import numpy as np
    def arrays(value):
        if value is None:
            return []
        if hasattr(value, "continuous") and hasattr(value, "discrete"):
            return arrays(value.continuous) + arrays(value.discrete)
        if hasattr(value, "detach"):
            value = value.detach().cpu().numpy()
        return [np.asarray(value)]
    for one, other in zip(direct, shared):
        if set(one) != set(other):
            raise RuntimeError("Direct and shared policy outputs have different keys.")
        for name in one:
            left, right = arrays(one[name]), arrays(other[name])
            if len(left) != len(right):
                raise RuntimeError("Direct and shared policy output types differ.")
            for a, b in zip(left, right):
                if a.shape != b.shape or not np.isfinite(a).all() or not np.isfinite(b).all():
                    raise RuntimeError("Nonfinite or mismatched inference output: " + name)
                if deterministic:
                    if a.dtype.kind in "biu":
                        np.testing.assert_array_equal(a, b)
                    else:
                        np.testing.assert_allclose(a, b, rtol=5e-4, atol=5e-5)


def simulation_client(binary, port, worker_id, job, time_scale, duration, gate, output):
    """Exercise actual Unity stepping and communicator IPC without a network."""
    limit_threads()
    import numpy as np
    import traceback
    from mlagents_envs.base_env import ActionTuple
    from mlagents_envs.environment import UnityEnvironment
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel

    env = None
    try:
        engine = EngineConfigurationChannel()
        engine.set_configuration_parameters(time_scale=time_scale)
        env = UnityEnvironment(file_name=binary, base_port=port, worker_id=worker_id,
            seed=(job["seed"] + worker_id) % (2**31-1), no_graphics=True,
            additional_args=[*job["environment_args"], "-job-worker-count", "1"],
            side_channels=[engine], log_folder=str(Path(output).parent))
        env.reset()
        random = np.random.default_rng(job["seed"] + worker_id)
        steps = decisions = terminals = 0
        gate.wait(timeout=180)
        started = time.perf_counter()
        while time.perf_counter() - started < duration:
            for behavior, spec in env.behavior_specs.items():
                decision, terminal = env.get_steps(behavior)
                terminals += len(terminal)
                count = len(decision)
                if not count:
                    continue
                decisions += count
                action_spec = spec.action_spec
                continuous = random.uniform(-1, 1, (count, action_spec.continuous_size)).astype(np.float32)
                discrete = np.zeros((count, action_spec.discrete_size), dtype=np.int32)
                for branch, size in enumerate(action_spec.discrete_branches):
                    values = random.random((count, size))
                    if decision.action_mask is not None:
                        values[decision.action_mask[branch]] = -1
                    discrete[:, branch] = values.argmax(axis=1)
                env.set_actions(behavior, ActionTuple(continuous=continuous, discrete=discrete))
            env.step()
            steps += 1
        ended = time.perf_counter()
        Path(output).write_text(json.dumps({"steps": steps, "decisions": decisions,
            "terminal_agents": terminals, "started": started, "ended": ended}), encoding="utf-8")
    except BaseException:
        traceback.print_exc()
        gate.abort()
        raise
    finally:
        if env is not None:
            env.close()


def simulation_run(root, job, options, population, duration):
    if os.name != "posix":
        raise RuntimeError("Simulation population qualification currently requires Linux process cleanup.")
    import psutil
    from bees_unity_worker_runtime import StagedUnityPlayer
    from bees_unity_port_reservation import reserve_base_port
    from bees_wan_actor_worker import _terminate_detached_actor_unity

    work = root / ("simulation-" + uuid.uuid4().hex[:8])
    work.mkdir(mode=0o700)
    player = StagedUnityPlayer(Path(job["game_binary"]), work)
    port, lock = reserve_base_port(work, str(uuid.uuid4()), population)
    processes = []
    binary = None
    context = mp.get_context("spawn")
    gate = context.Barrier(population+1)
    peak_rss = peak_threads = peak_processes = 0
    try:
        binary = player.start(job["game_payload_sha256"])
        for index in range(population):
            output = work / ("worker-" + str(index) + ".json")
            process = context.Process(target=simulation_client, args=(
                str(binary), port, index, job, options.engine_settings.time_scale,
                duration, gate, str(output)))
            process.start()
            processes.append((process, output))
        gate.wait(timeout=180)
        deadline = time.monotonic() + duration + 90
        while any(process.is_alive() for process, _ in processes):
            if time.monotonic() >= deadline:
                raise RuntimeError("Unity population qualification timed out.")
            rss = threads = count = 0
            for process, _ in processes:
                try:
                    owner = psutil.Process(process.pid)
                    children = [owner, *owner.children(recursive=True)]
                except psutil.NoSuchProcess:
                    continue
                for child in children:
                    try:
                        rss += child.memory_info().rss
                        threads += child.num_threads()
                        count += 1
                    except psutil.NoSuchProcess:
                        continue
            peak_rss = max(peak_rss, rss)
            peak_threads = max(peak_threads, threads)
            peak_processes = max(peak_processes, count)
            time.sleep(0.5)
        records = []
        for process, output in processes:
            process.join()
            if process.exitcode != 0 or not output.is_file():
                raise RuntimeError("Unity simulation qualification worker failed.")
            records.append(json.loads(output.read_text(encoding="utf-8")))
        elapsed = max(row["ended"] for row in records)-min(row["started"] for row in records)
        return {"population": population, "seconds": elapsed,
            "unity_steps": sum(row["steps"] for row in records),
            "agent_decisions": sum(row["decisions"] for row in records),
            "agent_decisions_per_second": sum(row["decisions"] for row in records)/elapsed,
            "terminal_agents": sum(row["terminal_agents"] for row in records),
            "peak_sum_process_rss_bytes": peak_rss, "peak_threads": peak_threads,
            "peak_processes": peak_processes}
    finally:
        for process, _ in processes:
            if process.is_alive():
                process.terminate()
            process.join(timeout=5)
            if process.is_alive():
                process.kill()
                process.join()
        try:
            if binary is not None:
                _terminate_detached_actor_unity(binary, port, reason="simulation qualification",
                                                port_count=population)
        finally:
            player.close()
            lock.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--job", required=True, type=Path, help="Existing frozen job.json, read only")
    parser.add_argument("--clients", type=int, default=4)
    parser.add_argument("--batch-sizes", type=int, nargs="+", default=[1, 4, 8, 16])
    parser.add_argument("--iterations", type=int, default=200)
    parser.add_argument("--simulation-populations", type=int, nargs="+", default=[])
    parser.add_argument("--simulation-seconds", type=int, default=60)
    parser.add_argument("--simulation-only", action="store_true")
    args = parser.parse_args()
    if not all(1 <= n <= 64 for n in args.simulation_populations) or not 10 <= args.simulation_seconds <= 600:
        parser.error("Invalid simulation qualification population or duration.")
    if args.simulation_only and not args.simulation_populations:
        parser.error("--simulation-only requires --simulation-populations.")
    if not 1 <= args.clients <= 8 or not all(1 <= n <= 128 for n in args.batch_sizes) or not 1 <= args.iterations <= 10000:
        parser.error("Invalid qualification population.")
    limit_threads()
    for key in tuple(os.environ):
        if key.startswith(("BEES_HUB_", "BEES_TRAINING_", "BEES_LOCAL_INFERENCE_",
                           "BEES_LEARNER_GPU_", "BEES_INFERENCE_GPU_", "BEES_CAPACITY_TRIAL_")):
            os.environ.pop(key)
    import yaml
    from mlagents.trainers.settings import RunOptions
    from mlagents.plugins.trainer_type import register_trainer_plugins
    from bees_wan_actor_worker import _build_template_policy

    register_trainer_plugins()
    job = initial_qualification_job(json.loads(args.job.read_text(encoding="utf-8")))
    if "curriculum" in job:
        print(json.dumps({"component": "qualification_scenario",
                          "stage": 1, "environment_args": job["environment_args"],
                          "scope": "fixed initial curriculum scenario"}), flush=True)
    from experiment_hub_bees_native_train import freeze_trainer
    with tempfile.TemporaryDirectory(prefix="bees-qualification-") as temporary:
        root = Path(temporary).resolve() / "job"
        root.mkdir(mode=0o700)
        config = yaml.safe_load(freeze_trainer(job, root).read_text(encoding="utf-8"))
        options = RunOptions.from_dict(config)
        torch = configure_torch(options, "cpu")
        for population in args.simulation_populations:
            result = simulation_run(root, job, options, population, args.simulation_seconds)
            print(json.dumps({"component": "simulation", **result}), flush=True)
        if args.simulation_only:
            return 0
        samples = sample_player(job, root)
        for behavior, (spec, sample) in samples.items():
            # Deterministic parity first, then throughput with normal policy sampling.
            for deterministic in (True, False):
                model_options = copy.deepcopy(options)
                model_options.behaviors[behavior.split("?")[0]].network_settings.deterministic = deterministic
                torch.manual_seed(42)
                template = _build_template_policy(behavior, spec, model_options, 42)
                weights = {name: value.detach().cpu() for name, value in template.get_weights().items()}
                key = ("qualification", behavior, int(deterministic),
                       hashlib.sha256(pickle.dumps(weights, protocol=5)).hexdigest())
                fixture = root / "fixture.pickle"
                fixture.write_bytes(pickle.dumps(
                    (model_options, behavior, spec, sample, weights, key), protocol=5))
                for count in (args.batch_sizes[:1] if deterministic else args.batch_sizes):
                    iterations = min(10, args.iterations) if deterministic else args.iterations
                    direct, direct_outputs = group_run(root, fixture, "direct", args.clients, count, iterations)
                    shared, shared_outputs = group_run(root, fixture, "shared", args.clients, count, iterations)
                    compare_outputs(direct_outputs, shared_outputs, deterministic)
                    if not deterministic and iterations>len(sample):
                        import numpy as np
                        stride = len(sample)+1
                        for outputs in (direct_outputs,shared_outputs):
                            for i in range(0,len(outputs),stride):
                                first = outputs[i]["action"].continuous
                                repeated = outputs[i+len(sample)]["action"].continuous
                                if first.size and np.array_equal(first,repeated):
                                    raise RuntimeError("Repeated stochastic inference reused the same continuous action.")
                    print(json.dumps({"behavior": behavior, "deterministic": deterministic,
                        "distinct_player_samples": len(sample),
                        "output_parity": "passed" if deterministic else "finite_shapes_passed",
                        "direct": direct, "shared": shared,
                        "shared_speedup": shared["agents_per_second"]/direct["agents_per_second"]}),
                        flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
