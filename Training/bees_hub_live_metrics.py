"""Bounded, observational learner and optimizer samples for the native Hub.

The learner publishes only when a native Hub supervisor provides its private
job root. Samples never authorize checkpoints, stopping or resource release.
"""
from __future__ import annotations

from contextlib import contextmanager
import json
import math
import os
from pathlib import Path
import re
import tempfile
import threading
import time

ROOT_ENV = "BEES_HUB_LIVE_METRICS_ROOT"
JOB_ENV = "BEES_HUB_LIVE_METRICS_JOB_ID"
UUID = re.compile(r"[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}")
_last_step_sample = 0.0
_update_count = 0
_update_seconds = 0.0
_minibatches = 0
_buffer_experiences = 0
_optimizer_work = {key: 0 for key in (
    "optimizer_rows", "first_epoch_rows",
    "graph_full_captures", "graph_full_replays", "graph_adam_captures",
    "graph_adam_replays", "graph_layout_skips", "graph_memory_skips",
    "dual_graph_captures", "dual_graph_replays",
)}
_secondary_work = {"secondary_minibatches": 0, "secondary_attempts": 0,
                   "secondary_rows": 0, "secondary_busy": 0,
                   "secondary_memory_rejections": 0, "secondary_forward_oom": 0,
                   "secondary_shrunk_minibatches": 0,
                   "secondary_optimizer_state_transfer_bytes": 0,
                   "secondary_optimizer_state_skipped_bytes": 0,
                   "secondary_optimizer_gradient_transfer_bytes": 0}
_secondary_values = (0, 0)
_update_phases = {"cpu_preparation_seconds": 0.0,
                  "gpu_wait_seconds": 0.0,
                  "gpu_phase_seconds": 0.0}
# One immutable snapshot for the controller thread and async optimizer.
_completed_ppo = (0, 0, 0, 0)
_failed = False
_kernel_dispatches = {}
_critic_reuse_rows = {}


def record_critic_reuse(name, saved_rows, *, training):
    # Distinguish work removed in PPO from no-grad trajectory evaluation.
    # Thread-local keys avoid a shared read/modify/write between owners.
    key = (("ppo_" if training else "trajectory_")+name,threading.get_ident())
    _critic_reuse_rows[key] = _critic_reuse_rows.get(key,0)+int(saved_rows)


def critic_reuse_counts():
    totals = {}
    for (name,_),count in tuple(_critic_reuse_rows.items()):
        totals[name] = totals.get(name,0)+count
    return totals


def record_kernel_dispatch(name, device):
    """Count actual opt-in Python dispatches, not graph replay launches."""
    key = (name, int(device.index or 0), threading.get_ident())
    _kernel_dispatches[key] = _kernel_dispatches.get(key, 0) + 1


def kernel_dispatch_counts():
    # Call at completed-update boundaries after submission threads have joined.
    totals = {}
    for (name, index, _), count in tuple(_kernel_dispatches.items()):
        key = f"{name}:cuda{index}"
        totals[key] = totals.get(key, 0) + count
    return totals


def configured() -> bool:
    return bool(os.environ.get(ROOT_ENV) and os.environ.get(JOB_ENV))


def learner_sample_due() -> bool:
    return configured() and time.monotonic() - _last_step_sample >= 2.0


def _publish(name: str, values: dict, now: float, *, history: bool = False) -> None:
    global _failed
    root = Path(os.environ.get(ROOT_ENV, ""))
    job = os.environ.get(JOB_ENV, "")
    if not root.is_absolute() or root.name != job or not UUID.fullmatch(job):
        return
    temporary = None
    try:
        if root.resolve() != root or not root.is_dir():
            return
        fd, filename = tempfile.mkstemp(prefix="." + name + "-", dir=root)
        temporary = Path(filename)
        sample = {"schema_version": 1, "job_id": job,
                  "sampled_monotonic": now, **values}
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            json.dump(sample, stream, separators=(",", ":"), allow_nan=False)
        # This is replaceable observational telemetry, not a durable receipt.
        os.replace(temporary, root / (name + ".json"))
        if history:
            # The native Hub polls snapshots less often than some updates
            # complete. Preserve every completed update for the job export.
            filename = root / "ppo-update-history.jsonl"
            flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | getattr(os, "O_NOFOLLOW", 0)
            with os.fdopen(os.open(filename, flags, 0o600), "a", encoding="utf-8") as stream:
                stream.write(json.dumps(sample, separators=(",", ":"), allow_nan=False) + "\n")
    except (OSError, ValueError) as error:
        if not _failed:
            print("[Bees Hub metrics] Sample unavailable: " + str(error),
                  flush=True)
        _failed = True
    else:
        _failed = False
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def policy_lag_buckets():
    return (*map(str, range(9)), '9_15', '16_31', '32_plus', 'unknown')


def policy_lag_bucket(lag):
    if lag is None or lag < 0:
        return 'unknown'
    if lag <= 8:
        return str(lag)
    if lag <= 15:
        return '9_15'
    if lag <= 31:
        return '16_31'
    return '32_plus'


def battle_duration_buckets():
    return ('0_5','5_15','15_30','30_60','60_120','120_240','240_plus','unknown')


def battle_duration_bucket(duration):
    if type(duration) not in (int, float) or not math.isfinite(duration) or duration < 0:
        return 'unknown'
    for limit, bucket in zip((5,15,30,60,120,240), battle_duration_buckets()):
        if duration < limit:
            return bucket
    return '240_plus'


def collector_discard_keys():
    return ('pending_expired','unfinished_reset','queue_flushed','upload_rejected',
            'completed_expired','enqueue_aborted',
            *('duration_' + bucket for bucket in battle_duration_buckets()))


def publish_policy_lag(name, values):
    if configured():
        _publish(name, values, time.monotonic())


def publish_gradient_noise(metrics: dict) -> None:
    """Publish the latest fixed-weight probe, without averaging it into PPO stats."""
    if configured():
        _publish("gradient-noise-live", metrics, time.monotonic())


def publish_learner_step(step: int) -> None:
    global _last_step_sample
    if type(step) is not int or step < 0:
        return
    now = time.monotonic()
    if now - _last_step_sample < 2.0:
        return
    _last_step_sample = now
    _publish("learner-live", {"step": step}, now)


def completed_ppo_work() -> dict:
    updates, minibatches, completed_ns, experiences = _completed_ppo
    return {"completed_ppo_updates": updates,
            "completed_ppo_minibatches": minibatches,
            "completed_ppo_monotonic_ns": completed_ns,
            "completed_ppo_experiences": experiences}


def record_secondary_value_batch(rows: int) -> None:
    # Only the main trainer's value-processing path writes this snapshot.
    global _secondary_values
    if type(rows) is int and rows > 0:
        batches, previous_rows = _secondary_values
        _secondary_values = (batches + 1, previous_rows + rows)


def native_heap_sample():
    """Sample glibc's entire arena heap, not just the calling thread's arena."""
    import sys
    if not sys.platform.startswith("linux"):
        return {}
    import ctypes as c
    import xml.etree.ElementTree as ET
    try:
        libc = c.CDLL(None)
        buf = c.c_void_p()
        size = c.c_size_t()
        stream_open = libc.open_memstream
        stream_open.argtypes = [c.POINTER(c.c_void_p),c.POINTER(c.c_size_t)]
        stream_open.restype = c.c_void_p
        info = libc.malloc_info
        info.argtypes = [c.c_int,c.c_void_p]
        info.restype = c.c_int
        close = libc.fclose
        close.argtypes = [c.c_void_p]
        close.restype = c.c_int
        free = libc.free
        free.argtypes = [c.c_void_p]
        free.restype = None
        stream = stream_open(c.byref(buf),c.byref(size))
        if not stream:
            return {}
        try:
            try:
                status = info(0,stream)
            finally:
                close(stream)
            if status or not buf.value:
                return {}
            root = ET.fromstring(c.string_at(buf,size.value))
            arena = int(root.find("./system[@type='current']").attrib["size"])
            cached = sum(int(root.find("./total[@type='%s']" % kind).attrib["size"])
                         for kind in ("fast","rest"))
            mapped = int(root.find("./total[@type='mmap']").attrib["size"])
            # A preloaded non-glibc allocator can leave these counters
            # empty. Do not publish a misleading zero heap measurement.
            if not arena and not mapped:
                return {}
            sample = {"host_heap_arena_bytes":arena,"host_heap_free_bytes":cached,
                      "host_heap_mmap_bytes":mapped,"host_heap_in_use_bytes":max(0,arena-cached)+mapped,
                      "host_heap_arena_count":len(root.findall("./heap"))}
            if hasattr(sys,"getallocatedblocks"):
                sample["host_python_allocated_blocks"] = sys.getallocatedblocks()
            # Distinguish allocator activity from Python object growth.
            # These optional counters must not invalidate the heap sample.
            try:
                from mlagents.torch_utils import torch, default_device
                if default_device().type == "cuda" and torch.cuda.is_available():
                    stats = torch.cuda.memory_stats()
                    for key, metric in (
                        ("num_device_alloc","host_gpu_device_allocations"),
                        ("num_device_free","host_gpu_device_frees"),
                        ("num_alloc_retries","host_gpu_allocation_retries"),
                        ("segment.all.current","host_gpu_allocator_segments"),
                        ("inactive_split_bytes.all.current","host_gpu_inactive_split_bytes"),
                    ):
                        if key in stats:
                            sample[metric] = int(stats[key])
            except (ImportError,AttributeError,RuntimeError,NotImplementedError):
                pass
            return sample
        finally:
            if buf.value:
                free(buf)
    except (AttributeError,OSError,ValueError,KeyError,ET.ParseError):
        return {}


# A single bounded allocation-site capture, at comparable completed-update
# boundaries after startup. The trainer thread owns the tracker; Memray also
# observes allocations on the optimizer and preparation threads.
_native_heap_capture = None
_native_heap_capture_attempted = False
_native_heap_first = None
_native_heap_latest = None


def native_heap_profile_boundary():
    """Attribute surviving native allocations, not merely arena residency."""
    global _native_heap_capture, _native_heap_capture_attempted
    import sys
    import heapq
    if not configured() or not sys.platform.startswith("linux"):
        return
    updates = completed_ppo_work()["completed_ppo_updates"]
    if _native_heap_capture is None:
        if _native_heap_capture_attempted:
            return
        first, latest = _native_heap_first, _native_heap_latest
        if (first is None or latest is None or latest[0]-first[0]<10
                or latest[1]-first[1]<512*1024**2):
            return
        _native_heap_capture_attempted = True
        directory = None
        try:
            import memray
            directory = tempfile.TemporaryDirectory(prefix="bees-native-heap-")
            path = Path(directory.name) / "allocations.bin"
            before = native_heap_sample().get("host_heap_in_use_bytes", 0)
            tracker = memray.Tracker(
                str(path), native_traces=True,
                file_format=memray.FileFormat.AGGREGATED_ALLOCATIONS,
                follow_fork=False,
            )
            tracker.__enter__()
            _native_heap_capture = (tracker, directory, path, updates, before)
            print(f"[Bees native heap] allocation capture started after update {updates}", flush=True)
        except Exception as exc:
            if directory is not None:
                directory.cleanup()
            print(f"[Bees native heap] capture unavailable: {type(exc).__name__}: {exc}", flush=True)
        return
    tracker, directory, path, start, before = _native_heap_capture
    if updates < start + 2:
        return
    _native_heap_capture = None
    try:
        tracker.__exit__(None, None, None)
        after = native_heap_sample().get("host_heap_in_use_bytes", 0)
        reader = memray_reader(path)
        total = 0
        def records():
            nonlocal total
            for record in reader.get_leaked_allocation_records(merge_threads=True):
                total += record.size
                yield record
        largest = heapq.nlargest(25, records(), key=lambda record: record.size)
        print(f"[Bees native heap] updates={start}..{updates} glibc_before={before} "
              f"glibc_after={after} tracked_surviving_bytes={total}", flush=True)
        for record in largest:
            frames = record.hybrid_stack_trace()[:12]
            stack = " <- ".join(f"{name} ({filename}:{line})" for name, filename, line in frames)
            print(f"[Bees native heap] bytes={record.size} allocations={record.n_allocations} {stack}", flush=True)
        print("[Bees native heap] capture complete; surviving allocations are not necessarily leaks", flush=True)
    except Exception as exc:
        print(f"[Bees native heap] report unavailable: {type(exc).__name__}: {exc}", flush=True)
    finally:
        directory.cleanup()


def memray_reader(path):
    import memray
    return memray.FileReader(str(path))


def publish_ppo_update(seconds: float, materialize_seconds: float,
                       minibatches: int, experiences: int, *,
                       cpu_preparation_seconds=None, gpu_wait_seconds=None,
                       gpu_phase_seconds=None, cache_metrics=None) -> None:
    global _update_count, _update_seconds, _minibatches, _buffer_experiences, _completed_ppo
    global _native_heap_first, _native_heap_latest
    if (not math.isfinite(seconds) or seconds <= 0 or
            not math.isfinite(materialize_seconds) or materialize_seconds < 0 or
            type(minibatches) is not int or minibatches < 1 or
            type(experiences) is not int or experiences < 1):
        return
    phases = {"cpu_preparation_seconds": cpu_preparation_seconds,
              "gpu_wait_seconds": gpu_wait_seconds,
              "gpu_phase_seconds": gpu_phase_seconds}
    phases = {key: value for key, value in phases.items()
              if value is not None and math.isfinite(value) and value >= 0}
    for key, value in phases.items():
        _update_phases[key] += value
    cache = {}
    if cache_metrics is not None:
        for key in ("fixed_cache_bytes", "gpu_fixed_cache_bytes", "group_cache_bytes",
                    "gpu_group_cache_bytes", "peak_workspace_bytes", "gpu_cache_reserve_bytes",
                    "device_cache_copy_seconds", "group_cache_copy_seconds",
                    "secondary_share", "secondary_minibatches", "secondary_attempts", "secondary_rows",
                    "secondary_resident_rows", "secondary_resident_bytes",
                    "secondary_plan_prefetch_hits", "secondary_plan_prefetch_misses",
                    "secondary_plan_prefetch_wait_seconds", "secondary_plan_prefetch_staged_bytes",
                    "primary_plan_prefetch_ready", "primary_prefetch_workspace_rejected",
                    "primary_prefetch_headroom_rejected", "primary_prefetch_input_rejected",
                    "primary_prefetch_oom", "primary_prefetch_submit_seconds",
                    "primary_prefetch_submit_max_seconds", "primary_prefetch_resource_seconds",
                    "primary_prefetch_device_wait_seconds", "host_heap_arena_bytes", "host_heap_free_bytes",
                    "host_heap_mmap_bytes", "host_heap_in_use_bytes",
                    "host_heap_arena_count", "host_python_allocated_blocks",
                    "host_gpu_device_allocations", "host_gpu_device_frees",
                    "host_gpu_allocation_retries", "host_gpu_allocator_segments",
                    "host_gpu_inactive_split_bytes",
                    "host_episode_reward_entries", "host_timing_event_pairs",
                    "host_pinned_allocated_bytes",
                    "host_pinned_reserved_bytes", "host_pinned_allocations", "host_pinned_frees",
                    "compact_observation_dense_bytes",
                    "compact_observation_packed_bytes", "compact_observation_unique_rows",
                    "compact_observations_staged",
                    *_optimizer_work,
                    "secondary_busy", "secondary_memory_rejections", "secondary_forward_oom",
                    "secondary_shrunk_minibatches", "secondary_admission_budget_bytes",
                    "secondary_inference_growth_reserve_bytes",
                    "secondary_optimizer_state_transfer_bytes","secondary_optimizer_state_skipped_bytes",
                    "secondary_optimizer_gradient_transfer_bytes"):
            value = cache_metrics.get(key)
            if type(value) in (int, float) and math.isfinite(value) and value >= 0:
                cache[key] = value
    for key in _secondary_work:
        value = cache.get(key)
        if type(value) is int and value >= 0:
            _secondary_work[key] += value
    for key in _optimizer_work:
        value = cache.get(key)
        if type(value) is int and value >= 0:
            _optimizer_work[key] += value
    _buffer_experiences += experiences
    _update_count += 1
    heap_bytes = cache.get("host_heap_in_use_bytes")
    if heap_bytes is not None and heap_bytes > 0:
        _native_heap_latest = (_update_count, int(heap_bytes))
        if _native_heap_first is None:
            _native_heap_first = _native_heap_latest
    _update_seconds += seconds
    _minibatches += minibatches
    completed_ns = time.monotonic_ns()
    _completed_ppo = (_update_count, _minibatches, completed_ns, _buffer_experiences)
    if not configured():
        return
    value_batches, value_rows = _secondary_values
    _publish("ppo-live", {
        "total_secondary_value_batches": value_batches,
        "total_secondary_value_rows": value_rows,
        "updates": _update_count, "total_seconds": _update_seconds,
        "total_minibatches": _minibatches, "update_seconds": seconds,
        "materialize_seconds": materialize_seconds,
        "minibatches": minibatches, "experiences": experiences,
        "total_buffer_experiences": _buffer_experiences,
        "learning_stats": {
            name: float(value)
            for name, value in (cache_metrics or {}).get("learning_stats", {}).items()
            if (name in ("Losses/Policy Loss", "Losses/Value Loss",
                         "Losses/Baseline Loss", "Policy/Entropy") or
                name in ("Policy/Entropy/" + group for group in
                         ("movement", "aiming", "firing", "special_abilities", "communication")))
            and type(value) in (int, float) and math.isfinite(value)
        },
        "kernel_python_dispatches": kernel_dispatch_counts(),
        "critic_reuse_saved_rows": critic_reuse_counts(),
        **{"total_" + key: value for key, value in _optimizer_work.items() if key in cache},
        **phases, **{"total_" + key: _update_phases[key] for key in phases}, **cache,
        **{"total_" + key: value for key, value in _secondary_work.items()},
    }, completed_ns / 1e9, history=True)


@contextmanager
def gpu_priority(path, device_index=None):
    """Blocking priority owner of one physical GPU, identified by a job-local lock."""
    if not path:
        yield
        return
    import fcntl
    from mlagents.torch_utils import torch

    with open(path + ".intent", "a+b") as intent, open(path, "a+b") as device:
        fcntl.flock(intent, fcntl.LOCK_EX)
        fcntl.flock(device, fcntl.LOCK_EX)
        try:
            yield
        finally:
            torch.cuda.synchronize(device_index)


@contextmanager
def try_gpu_slot(path, device_index=None):
    """Borrow one GPU without overtaking its priority owner."""
    if not path:
        yield False
        return
    import fcntl
    from mlagents.torch_utils import torch

    with open(path + ".intent", "a+b") as intent, open(path, "a+b") as device:
        admitted = False
        try:
            fcntl.flock(intent, fcntl.LOCK_SH | fcntl.LOCK_NB)
            fcntl.flock(device, fcntl.LOCK_EX | fcntl.LOCK_NB)
            admitted = True
        except BlockingIOError:
            pass
        finally:
            fcntl.flock(intent, fcntl.LOCK_UN)
        try:
            yield admitted
        finally:
            if admitted:
                torch.cuda.synchronize(device_index)


class SecondaryLearnerLease:
    """Nonblocking inference-aware GPU borrow for consecutive PPO minibatches.

    GPU 0 is authoritative: the learner never waits for GPU 1 while holding
    GPU 0. Borrowed work stays bounded, and inference demand forces handoff.
    """
    MAX_MINIBATCHES = 4
    # A 50 ms cap can force a full GPU synchronization after almost every
    # minibatch even with no competing inference. Demand is still checked
    # at both boundaries, so an actual inference waiter gets the next
    # handoff regardless of the longer idle-only burst cap.
    MAX_SUBMISSION_SECONDS = 0.20

    def __init__(self):
        self.path = os.environ.get("BEES_SECONDARY_LEARNER_GPU_LOCK")
        self.guard = None
        self.count = 0
        self.started = 0.0
        self.memory_admission = None
        self._demand = None

    def _request_handoff(self):
        # Persist the request until the next minibatch's nonblocking borrow.
        # Inference observes it at its existing wave boundary and yields.
        if self._demand is None:
            import fcntl
            demand = open(self.path + ".learner-demand", "a+b")
            try:
                fcntl.flock(demand, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                demand.close()
                return
            except BaseException:
                demand.close()
                raise
            self._demand = demand

    def _clear_handoff(self):
        if self._demand is not None:
            demand, self._demand = self._demand, None
            demand.close()

    def finish(self):
        self.close()
        self._clear_handoff()

    def _inference_waiting(self):
        import fcntl
        with open(self.path + ".demand", "a+b") as demand:
            try:
                fcntl.flock(demand, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            return False

    def close(self):
        if self.guard is not None:
            guard, self.guard = self.guard, None
            self.count = 0
            self.memory_admission = None
            guard.__exit__(None, None, None)

    @contextmanager
    def slot(self):
        if not self.path:
            yield False
            return
        if self.guard is not None and self._inference_waiting():
            self.close()
        if self.guard is None:
            # Inference has priority on an unrequested device. Announce the
            # learner's pending turn rather than dropping it. Once announced,
            # retry the nonblocking GPU lock even while inference is waiting:
            # the inference owner has yielded at its cohort boundary and
            # waits for this request to clear before starting another cohort.
            if self._demand is None and self._inference_waiting():
                self._request_handoff()
                yield False
                return
            guard = try_gpu_slot(self.path, 1)
            admitted = guard.__enter__()
            if not admitted:
                guard.__exit__(None, None, None)
                self._request_handoff()
                yield False
                return
            self._clear_handoff()
            self.guard = guard
            self.started = time.monotonic()
            self.count = 0
            self.memory_admission = None
        try:
            yield True
        except BaseException:
            self.close()
            raise
        finally:
            if self.guard is not None:
                self.count += 1
                if (self.count >= self.MAX_MINIBATCHES
                        or time.monotonic()-self.started >= self.MAX_SUBMISSION_SECONDS
                        or self._inference_waiting()):
                    self.close()


@contextmanager
def secondary_learner_slot(lease=None):
    """Borrow GPU 1 without blocking the primary learner on inference."""
    if lease is not None:
        with lease.slot() as admitted:
            yield admitted
        return
    with try_gpu_slot(os.environ.get("BEES_SECONDARY_LEARNER_GPU_LOCK"), 1) as admitted:
        yield admitted


@contextmanager
def learner_gpu_priority():
    with gpu_priority(os.environ.get("BEES_LEARNER_GPU_LOCK"), 0):
        yield


@contextmanager
def try_overflow_gpu():
    path = os.environ.get("BEES_INFERENCE_GPU_LOCK")
    if path:
        with try_gpu_slot(path, 0) as admitted:
            yield admitted
    else:
        # Signal a pending inference request before waiting on the device
        # lock so a learner's bounded minibatch burst yields promptly.
        path = os.environ.get("BEES_PRIMARY_INFERENCE_GPU_LOCK")
        if not path:
            yield True
        else:
            import fcntl
            with open(path + ".demand", "a+b") as demand:
                fcntl.flock(demand, fcntl.LOCK_SH)
                with gpu_priority(path, 0):
                    yield True


class PrimaryInferenceLease:
    """Keep consecutive inference waves ordered on one retained device lease.

    Only the GPU submission lane may enter/exit it. Release before policy
    control, on idle, or at the next wave boundary when PPO requests access.
    The bounded idle-demand burst also leaves opportunities for nonblocking
    value-only borrowers, without a device-wide fence for every graph replay.
    """
    MAX_WAVES = 8
    MAX_SECONDS = 0.05

    def __init__(self, *, cohorts_per_wave=1):
        # Preserve the former multi-cohort lease budget after replacing
        # waves with individually scheduled cohorts. The time ceiling and
        # explicit learner-demand checks still bound actual handoff delay.
        self.max_cohorts = self.MAX_WAVES * max(1,int(cohorts_per_wave))
        self.path = os.environ.get("BEES_PRIMARY_INFERENCE_GPU_LOCK")
        self.guard = None
        self.count = 0
        self.started = 0.0

    def _learner_waiting(self):
        import fcntl
        with open(self.path + ".learner-demand", "a+b") as demand:
            try:
                fcntl.flock(demand, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            return False

    def close(self):
        if self.guard is not None:
            guard, self.guard = self.guard, None
            self.count = 0
            guard.__exit__(None, None, None)

    @contextmanager
    def slot(self):
        if not self.path:
            with try_overflow_gpu() as admitted:
                yield admitted
            return
        if self.guard is not None and self._learner_waiting():
            self.close()
        if self.guard is None:
            # An in-flight primary cohort must never be refused: the collector
            # treats that as an error, unlike optional overflow inference.
            # Yield GPU 1 until the nonblocking learner takes its requested
            # slot, then resume the same cohort under the normal device lock.
            if self.path and self._learner_waiting():
                import fcntl
                with open(self.path + ".learner-demand", "a+b") as demand:
                    fcntl.flock(demand, fcntl.LOCK_EX)
            guard = try_overflow_gpu()
            admitted = guard.__enter__()
            if not admitted:
                guard.__exit__(None, None, None)
                yield False
                return
            self.guard = guard
            self.started = time.monotonic()
            self.count = 0
        try:
            yield True
        except BaseException:
            self.close()
            raise
        finally:
            if self.guard is not None:
                self.count += 1
                if (self.count >= self.max_cohorts
                        or time.monotonic()-self.started >= self.MAX_SECONDS
                        or self._learner_waiting()):
                    self.close()


def secondary_learner_share():
    """Fraction of the logical minibatch eligible for a borrowed second GPU."""
    path = os.environ.get("BEES_SECONDARY_LEARNER_SHARE")
    if not path or not os.environ.get("BEES_SECONDARY_LEARNER_GPU_LOCK"):
        return 0
    try:
        value = int(Path(path).read_text().strip())
    except (OSError, ValueError):
        return 0
    return value if value in (0, 25, 50, 75) else 0
