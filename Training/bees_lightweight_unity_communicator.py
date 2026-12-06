"""Lightweight Unity communicator for local shared-inference collectors.

Only the collector imports ML-Agents trainers, policy/optimizer code and Torch.
The spawned communicator uses ML-Agents Env APIs, and exchanges plain command
names, action arrays, step results and pre-encoded side-channel messages. The
collector adapts this transport to the existing SubprocessEnvManager contract,
including live resize, restart, timer sampling and shutdown.
"""
from __future__ import annotations

import multiprocessing as mp
import os
import pickle
import secrets
import sys

import cloudpickle

# Each environment permits only one outstanding STEP. Its next command is
# dispatched by the collector after the previous step response is consumed.
# The collector owns independent copies of the arrays retained for PPO.
_STEP_SHARED_BYTES = 2 * 1024**2
_STEP_SHARED_MIN_BYTES = 16 * 1024


def _install_native_float_observations():
    """Decode native packed protobuf float vectors without boxing every scalar."""
    import math
    import numpy as np
    from google.protobuf.internal import api_implementation
    from mlagents_envs import rpc_utils
    from mlagents_envs.communicator_objects.observation_pb2 import ObservationProto
    from mlagents_envs.timers import hierarchical_timer

    if api_implementation.Type() not in ("upb", "cpp"):
        return
    field = ObservationProto.FloatData.DESCRIPTOR.fields_by_name.get("data")
    if field is None or field.number != 1 or field.type != field.TYPE_FLOAT or field.label != field.LABEL_REPEATED:
        return
    original = rpc_utils._process_rank_one_or_two_observation

    def decode(obs_index, observation_spec, agent_info_list):
        shape = tuple(observation_spec.shape)
        count = len(agent_info_list)
        width = math.prod(shape)
        # Small or empty fields have little to gain. Native serialization
        # of FloatData uses one packed little-endian fixed32 field (tag 0x0a).
        if not count or width < 256:
            return original(obs_index, observation_spec, agent_info_list)
        length = width * 4
        prefix = bytearray(b"\x0a")
        remaining = length
        while remaining >= 128:
            prefix.append((remaining & 127) | 128)
            remaining >>= 7
        prefix.append(remaining)
        prefix = bytes(prefix)
        with hierarchical_timer("_process_rank_one_or_two_observation"):
            output = np.empty((count, width), dtype=np.float32)
            for i, agent in enumerate(agent_info_list):
                data = agent.observations[obs_index].float_data.SerializeToString()
                if len(data) != len(prefix)+length or not data.startswith(prefix):
                    # Different schemas, unknown fields or malformed rows
                    # retain the original vendor shape/error handling.
                    return original(obs_index, observation_spec, agent_info_list)
                output[i] = np.frombuffer(data, dtype="<f4", count=width, offset=len(prefix))
            output = output.reshape((count,)+shape)
            rpc_utils._raise_on_nan_and_inf(output, "observations")
            return output

    rpc_utils._process_rank_one_or_two_observation = decode


def communicator(conn, steps, factory_bytes, worker_id, engine_config,
                 analytics_messages, log_level, timer_interval, shared, generation):
    # The pinned ROCm-next gRPC wheel honors this per-process reserve.
    # Set it before creating the sole server; other stock wheels ignore it.
    os.environ["BEES_GRPC_SMALL_EVENT_ENGINE"] = "1"
    from mlagents_envs import logging_util
    from mlagents_envs.side_channel import DefaultTrainingAnalyticsSideChannel
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfigurationChannel
    from mlagents_envs.side_channel.environment_parameters_channel import EnvironmentParametersChannel
    from mlagents_envs.side_channel.stats_side_channel import StatsSideChannel
    from mlagents_envs.timers import get_timer_root, reset_timers

    logging_util.set_log_level(log_level)
    _install_native_float_observations()
    logger = logging_util.get_logger(__name__)
    env = None
    try:
        factory = cloudpickle.loads(factory_bytes)
        parameters = EnvironmentParametersChannel()
        engine = EngineConfigurationChannel()
        engine.set_configuration(engine_config)
        stats = StatsSideChannel()
        channels = [parameters, engine, stats]
        analytics = DefaultTrainingAnalyticsSideChannel() if worker_id == 0 else None
        if analytics is not None:
            channels.append(analytics)
        env = factory(worker_id, channels)
        # Catch accidental dependency creep at the actual worker boundary,
        # after importing the environment factory and creating the player.
        if "torch" in sys.modules:
            raise RuntimeError("Lightweight Unity communicator unexpectedly imported Torch.")
        if not env.academy_capabilities or not env.academy_capabilities.trainingAnalytics:
            analytics = None
        if analytics is not None:
            analytics.message_queue.extend(analytics_messages)

        def observations():
            return {name: env.get_steps(name) for name in env.behavior_specs}

        count = 0
        while True:
            command, payload = conn.recv()
            if command == "STEP":
                for name, actions in payload.items():
                    env.set_actions(name, actions)
                env.step()
                result = observations()
                count += 1
                sampled = count % timer_interval == 0
                tree = get_timer_root() if sampled else None
                payload = (result, tree, stats.get_and_reset_stats())
                if sum(obs.nbytes for pair in result.values()
                       for state in pair for obs in state.obs) >= _STEP_SHARED_MIN_BYTES:
                    buffers = []
                    metadata = pickle.dumps(payload, protocol=5, buffer_callback=buffers.append)
                    views = [buffer.raw() for buffer in buffers]
                    sizes = tuple(view.nbytes for view in views)
                    if _STEP_SHARED_MIN_BYTES <= sum(sizes) <= _STEP_SHARED_BYTES:
                        cursor = 0
                        with memoryview(shared).cast("B") as destination:
                            for view, size in zip(views, sizes):
                                destination[cursor:cursor+size] = view
                                cursor += size
                        steps.put(("STEP_SHARED", worker_id, (generation, metadata, sizes)))
                    else:
                        steps.put(("STEP", worker_id, payload))
                else:
                    steps.put(("STEP", worker_id, payload))
                if sampled:
                    reset_timers()
            elif command == "BEHAVIOR_SPECS":
                conn.send((command, worker_id, env.behavior_specs))
            elif command == "ENVIRONMENT_PARAMETERS":
                parameters.message_queue.extend(payload)
            elif command == "TRAINING_STARTED":
                if analytics is not None:
                    analytics.message_queue.extend(payload)
            elif command == "RESET":
                env.reset()
                conn.send((command, worker_id, observations()))
            elif command == "CLOSE":
                break
            else:
                raise RuntimeError(f"Unknown Unity worker command: {command}")
    except (KeyboardInterrupt, Exception) as exc:
        logger.exception("Unity communicator %s stopping", worker_id)
        steps.put(("ENV_EXITED", worker_id, exc))
        try:
            conn.send(("ENV_EXITED", worker_id, exc))
        except (EOFError, OSError):
            pass
    finally:
        try:
            if env is not None:
                env.close()
        finally:
            conn.close()
            steps.put(("CLOSED", worker_id, generation))
            steps.close()


def create_manager(factory, options, count, timer_interval):
    # This function runs only in the collector. Do not move these imports
    # to module scope: spawn imports this module in the communicator too.
    from mlagents.trainers.env_manager import EnvManager
    from mlagents.trainers.subprocess_env_manager import (
        EnvironmentCommand, EnvironmentResponse, StepResponse,
        SubprocessEnvManager, UnityEnvWorker, logger,
    )
    from mlagents.trainers.settings import ParameterRandomizationSettings
    from mlagents.trainers.training_analytics_side_channel import TrainingAnalyticsSideChannel
    from mlagents_envs.exception import UnityCommunicationException
    from mlagents_envs.side_channel.engine_configuration_channel import EngineConfig
    from mlagents_envs.side_channel.environment_parameters_channel import EnvironmentParametersChannel

    # Forking an already initialized collector inherits policy/trajectory
    # heaps and native-library state. Every communicator starts clean.
    ctx = mp.get_context("spawn")

    def decode(response):
        name, worker_id, payload = response
        command = EnvironmentCommand[name]
        if command == EnvironmentCommand.STEP:
            payload = StepResponse(*payload)
        return EnvironmentResponse(command, worker_id, payload)

    class StepQueue:
        def __init__(self):
            self.raw = ctx.Queue()
            self.shared = {}

        def allocate(self, worker_id):
            generation = secrets.token_hex(8)
            shared = ctx.RawArray("B", _STEP_SHARED_BYTES)
            self.shared[worker_id] = (generation, shared)
            return generation, shared

        def release(self, worker_id, generation):
            current = self.shared.get(worker_id)
            if current is not None and current[0] == generation:
                del self.shared[worker_id]

        @property
        def _reader(self):
            return self.raw._reader

        def get(self, *args, **kwargs):
            response = self.raw.get(*args, **kwargs)
            name, worker_id, payload = response
            if name == "STEP_SHARED":
                generation, metadata, sizes = payload
                current = self.shared.get(worker_id)
                if (current is None or generation != current[0]
                        or not _STEP_SHARED_MIN_BYTES <= sum(sizes) <= _STEP_SHARED_BYTES):
                    raise UnityCommunicationException("Stale shared Unity step response.")
                cursor = 0
                buffers = []
                # The shared slot is writable again as soon as the next
                # STEP command reaches the child. Preserve the actual
                # trajectory's lifetime using collector-owned bytearrays.
                with memoryview(current[1]).cast("B") as source:
                    for size in sizes:
                        buffers.append(bytearray(source[cursor:cursor+size]))
                        cursor += size
                response = ("STEP", worker_id, pickle.loads(metadata, buffers=buffers))
            elif name == "CLOSED" and payload is not None:
                self.release(worker_id, payload)
                response = ("CLOSED", worker_id, None)
            return decode(response)

        def get_nowait(self):
            return self.get(False)

        def put(self, response):
            # Resize/restart paths can put already-decoded responses back.
            payload = response.payload
            if response.cmd == EnvironmentCommand.STEP:
                payload = tuple(payload)
            self.raw.put((response.cmd.name, response.worker_id, payload))

        def empty(self):
            return self.raw.empty()

        def close(self):
            self.raw.close()

        def join_thread(self):
            self.raw.join_thread()
            self.shared.clear()

    class Worker(UnityEnvWorker):
        def __init__(self, process, worker_id, conn, analytics):
            super().__init__(process, worker_id, conn)
            self.analytics = analytics

        def send(self, cmd, payload=None):
            if cmd == EnvironmentCommand.STEP:
                payload = {name: info.env_action for name, info in payload.items()
                           if len(info.agent_ids)}
            elif cmd == EnvironmentCommand.ENVIRONMENT_PARAMETERS:
                channel = EnvironmentParametersChannel()
                for name, settings in (payload or {}).items():
                    if isinstance(settings, ParameterRandomizationSettings):
                        settings.apply(name, channel)
                payload = channel.message_queue
            elif cmd == EnvironmentCommand.TRAINING_STARTED:
                if self.analytics is not None:
                    self.analytics.training_started(*payload)
                    payload = self.analytics.message_queue[:]
                    self.analytics.message_queue.clear()
                else:
                    payload = []
            elif cmd == EnvironmentCommand.RESET:
                # Upstream RESET ignores its payload; parameters are sent
                # separately by set_env_parameters before every reset.
                payload = None
            try:
                self.conn.send((cmd.name, payload))
            except (BrokenPipeError, EOFError) as exc:
                raise UnityCommunicationException("UnityEnvironment worker: send failed.") from exc

        def recv(self):
            try:
                response = decode(self.conn.recv())
            except (BrokenPipeError, EOFError) as exc:
                raise UnityCommunicationException("UnityEnvironment worker: recv failed.") from exc
            if response.cmd == EnvironmentCommand.ENV_EXITED:
                raise response.payload
            return response

        def request_close(self):
            try:
                self.send(EnvironmentCommand.CLOSE)
            except UnityCommunicationException:
                pass

    class Manager(SubprocessEnvManager):
        def __init__(self):
            EnvManager.__init__(self)
            self.env_workers = []
            self.step_queue = StepQueue()
            self.workers_alive = 0
            self.env_factory = factory
            self.run_options = options
            self.env_parameters = None
            self.recent_restart_timestamps = [[] for _ in range(count)]
            self.restart_counts = [0] * count
            try:
                for worker_id in range(count):
                    self.env_workers.append(self.create_worker(
                        worker_id, self.step_queue, factory, options))
                    self.workers_alive += 1
            except BaseException:
                self.close()
                raise

        @staticmethod
        def create_worker(worker_id, step_queue, env_factory, run_options):
            parent, child = ctx.Pipe()
            process = None
            generation = None
            try:
                generation, shared = step_queue.allocate(worker_id)
                settings = run_options.engine_settings
                engine = EngineConfig(*(getattr(settings, name) for name in EngineConfig._fields))
                analytics = TrainingAnalyticsSideChannel() if worker_id == 0 else None
                messages = []
                if analytics is not None:
                    analytics.environment_initialized(run_options)
                    messages = analytics.message_queue[:]
                    analytics.message_queue.clear()
                process = ctx.Process(
                    target=communicator,
                    name=f"bees-unity-communicator-{worker_id}",
                    args=(child, step_queue.raw, cloudpickle.dumps(env_factory),
                          worker_id, engine, messages, logger.level, timer_interval,
                          shared, generation),
                )
                process.start()
                return Worker(process, worker_id, parent, analytics)
            except BaseException:
                parent.close()
                if generation is not None:
                    step_queue.release(worker_id, generation)
                if process is not None and process.pid is not None and process.is_alive():
                    process.terminate()
                    process.join()
                raise
            finally:
                child.close()

    return Manager()
