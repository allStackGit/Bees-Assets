"""Effective resource capacity of the current worker/job, not its host model."""
from __future__ import annotations

import os
from pathlib import Path

# Native WAN worker slots and communicator blocks share this upper bound.
# It is an address-space limit, not a target population or CPU reservation.
MAX_NATIVE_REMOTE_ENVS = 512
# Protocol bound; live process expansion is limited by CPU, memory, and broker slots.
MAX_REMOTE_ACTOR_PROCESSES = 64
# One bounded observation includes all broker actors, their profiles and group counters.
WAN_STATUS_MAX_BYTES = 1024 * 1024


def cgroup_memory_sample(cg, *, maximum=None):
    """Separate charged memory from conservatively reclaimable clean file cache."""
    current = int((cg / "memory.current").read_text())
    if maximum is None:
        maximum = (cg / "memory.max").read_text().strip()
    sample = {"current_bytes": current,
              "limit_bytes": None if maximum == "max" else int(maximum)}
    try:
        stats = {key: int(value) for key, value in
                 (line.split() for line in (cg / "memory.stat").read_text().splitlines())}
    except (OSError, ValueError):
        stats = {}
    # Inactive file pages are on the reclaimable file LRU, not the anonymous
    # or tmpfs LRU. Keep dirty/writeback bytes charged conservatively.
    reclaimable = min(current, max(0, stats.get("inactive_file", 0)
                                      - stats.get("file_dirty", 0)
                                      - stats.get("file_writeback", 0)))
    sample.update(working_set_bytes=current-reclaimable,
                  reclaimable_file_bytes=reclaimable)
    for key in ("anon", "file", "shmem", "kernel", "slab", "file_dirty",
                "file_writeback", "inactive_file", "active_file"):
        if key in stats:
            sample[key+"_bytes"] = stats[key]
    return sample


def cpu_and_memory():
    """Return usable logical CPU capacity and available memory in bytes.

    CPU quotas and memory ceilings can live at any visible cgroup ancestor.
    On other platforms, use the process affinity where it is available.
    """
    cpus = float(os.cpu_count() or 1)
    available = None
    try:
        import psutil
        available = int(psutil.virtual_memory().available)
        try:
            cpus = min(cpus, len(psutil.Process().cpu_affinity()))
        except (AttributeError, NotImplementedError, OSError, psutil.Error):
            pass
    except (ImportError, AttributeError, OSError):
        pass
    if hasattr(os, "sched_getaffinity"):
        try:
            cpus = min(cpus, len(os.sched_getaffinity(0)))
        except OSError:
            pass
    try:
        base = Path("/sys/fs/cgroup")
        relative = next(line.split(":", 2)[2]
                        for line in Path("/proc/self/cgroup").read_text().splitlines()
                        if line.startswith("0::"))
        candidate = (base / relative.lstrip("/")).resolve()
        if candidate != base and base not in candidate.parents:
            candidate = base
        cg = candidate if (candidate / "cpu.max").is_file() else base
        while True:
            try:
                quota, period = (cg / "cpu.max").read_text().split()
                if quota != "max":
                    cpus = min(cpus, int(quota) / int(period))
            except (OSError, ValueError, ZeroDivisionError):
                pass
            try:
                maximum = (cg / "memory.max").read_text().strip()
                # Unlimited ancestors cannot constrain this allocation.
                # Do not parse their large memory.stat files on the hot path.
                if maximum != "max":
                    sample = cgroup_memory_sample(cg, maximum=maximum)
                    headroom = max(0, sample["limit_bytes"] - sample["working_set_bytes"])
                    available = headroom if available is None else min(available, headroom)
            except (OSError, ValueError):
                pass
            if cg == base:
                break
            cg = cg.parent
    except (OSError, ValueError, StopIteration):
        pass
    return max(1, int(cpus)), available



def experience_memory_reserve(limit, *, learner=False):
    # Reserve active working memory, not just current resident allocations.
    # The learner may materialize a new PPO buffer while an older one remains
    # frozen; its compact optimizer also reserves up to 6 GiB of host headroom.
    # Keep the existing smaller allowance for independent collectors and
    # proportionally bound the learner reserve on small leases.
    ordinary = max(512*1024**2, int(limit)//20)
    if learner:
        return max(ordinary, min(6*1024**3, int(limit)//5))
    return ordinary


def _current_cgroup():
    base = Path("/sys/fs/cgroup")
    relative = next(line.split(":", 2)[2]
                    for line in Path("/proc/self/cgroup").read_text().splitlines()
                    if line.startswith("0::"))
    cg = (base / relative.lstrip("/")).resolve()
    return cg if cg == base or base in cg.parents else base


def experience_memory_limit():
    """Find the tightest assigned ceiling (not free RAM at startup)."""
    import psutil
    limit = int(psutil.virtual_memory().total)
    lease = os.environ.get("BEES_REMOTE_ADAPT_RAM_MB")
    if lease:
        limit = min(limit, int(lease)*1024**2)
    if os.name == "posix":
        try:
            base = Path("/sys/fs/cgroup")
            cg = _current_cgroup()
            while True:
                try:
                    maximum = (cg / "memory.max").read_text().strip()
                    if maximum != "max":
                        limit = min(limit, int(maximum))
                except OSError:
                    pass
                if cg == base:
                    break
                cg = cg.parent
        except (OSError, ValueError, StopIteration):
            pass
    return limit


def experience_memory_headroom(limit):
    _, available = cpu_and_memory()
    if available is None:
        return None
    # An explicit remote lease may be smaller than its OS ceiling.
    # Account for the same job working set as the capacity supervisor.
    if os.name == "posix" and os.environ.get("BEES_REMOTE_ADAPT_RAM_MB"):
        try:
            used = cgroup_memory_sample(_current_cgroup())["working_set_bytes"]
            available = min(available, max(0, limit-used))
        except (OSError, ValueError, StopIteration):
            return None
    # Windows leases are enforced at the job/process-tree boundary, not by
    # Linux cgroup counters.
    if os.name == "nt" and os.environ.get("BEES_REMOTE_ADAPT_ROOT_PID"):
        import psutil
        try:
            root = psutil.Process(int(os.environ["BEES_REMOTE_ADAPT_ROOT_PID"]))
            used = 0
            for proc in [root, *root.children(recursive=True)]:
                try:
                    used += int(proc.memory_info().private)
                except psutil.NoSuchProcess:
                    continue
            available = min(available, max(0, limit-used))
        except (psutil.Error, OSError, ValueError):
            return None
    return min(limit, available)


class ExperiencePoolMemory:
    """Sample actual host/cgroup headroom, including other job processes.

    Leave a working reserve for active battles, decoders and PPO rather than
    treating every free byte as experience storage. The producer gate is
    sampled, so already-issued decisions and uploads must be allowed to finish.
    """
    def __init__(self, limit, available):
        import time
        self.limit = int(limit)
        self.available = int(available)
        self.reserve = experience_memory_reserve(limit, learner=True)
        self.sampled_at = time.monotonic()
        import threading
        self._sample_lock = threading.Lock()
        self._sampling = False
        self._retained_during_sample = 0

    @classmethod
    def create(cls):
        try:
            limit = experience_memory_limit()
            available = experience_memory_headroom(limit)
        except (ImportError, OSError, ValueError):
            return None
        if available is None or limit <= 0:
            return None
        return cls(limit, available)

    def account_retained(self, size):
        # The caller holds the broker admission lock. A receipt must not
        # create new apparent headroom before the cached OS measurement
        # catches up. A later sample replaces (rather than compounds) this
        # conservative debit, including any already-drained experience.
        with self._sample_lock:
            self.available = max(0, self.available-int(size))
            if self._sampling:
                self._retained_during_sample += int(size)

    def cached(self):
        with self._sample_lock:
            return self.available

    def refresh(self):
        """Read the OS outside admission locks; preserve debits racing the sample."""
        import time
        with self._sample_lock:
            now = time.monotonic()
            if self._sampling or now-self.sampled_at < 0.25:
                return
            self._sampling = True
            self._retained_during_sample = 0
        available = None
        try:
            available = experience_memory_headroom(self.limit)
        except (ImportError, OSError, ValueError):
            # Missing resource evidence cannot grant new memory, but must
            # not terminate an otherwise valid learner or upload session.
            pass
        finally:
            with self._sample_lock:
                # The OS read and receipt can overlap. Conservatively charge
                # those receipts until the next complete observation.
                self.available = max(0, (available or 0)-self._retained_during_sample)
                self.sampled_at = time.monotonic()
                self._sampling = False

    def sample(self):
        self.refresh()
        return self.cached()


def experience_pool_fd_limit():
    """Reserve descriptor headroom for sealed local frames on Linux."""
    if not hasattr(os, "memfd_create"):
        return None
    import resource
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    target = 65536 if hard == resource.RLIM_INFINITY else min(hard, 65536)
    if soft != resource.RLIM_INFINITY and soft < target:
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
            soft = target
        except (OSError, ValueError):
            pass
    return 65536 if soft == resource.RLIM_INFINITY else soft


def broker_supply_has_capacity(state):
    """Storage headroom is distinct from the learner's decoded work window."""
    if state.get("experience_pool_enabled") == 1:
        pressure = state.get("experience_pool_memory_pressure")
        paused = state.get("experience_pool_supply_paused", 0)
        if type(pressure) is not int or pressure not in (0, 1) or type(paused) is not int or paused not in (0, 1):
            return None
        return not (pressure or paused)
    pending = state.get("pending_remote_experiences")
    pending_limit = state.get("pending_remote_experience_limit")
    queued = state.get("trajectory_queue_depth")
    queue_limit = state.get("trajectory_queue_capacity")
    if (any(type(value) is not int or value < 0 for value in
            (pending, pending_limit, queued, queue_limit)) or not pending_limit or not queue_limit):
        return None
    return pending < 0.8*pending_limit and queued < 0.8*queue_limit



def broker_supply_is_uncongested(state):
    """Require a small learner backlog as well as available pool storage."""
    if state.get("experience_pool_enabled") != 1 or broker_supply_has_capacity(state) is not True:
        return False
    target = state.get("experience_pool_handoff_target_steps")
    pending = state.get("pending_remote_experiences")
    queued = state.get("experience_pool_queued_steps")
    return (type(target) is int and target > 0
            and all(type(n) is int and 0 <= n < 4*target for n in (pending, queued)))


# A learner process owns one reusable native CPU work pool. Independent
# device submissions retain their own single-thread lanes, so preparation
# cannot serialize the two GPU streams. Scope shutdown joins that scope's
# work, not the underlying reusable threads.
import threading as _threading
_poca_executor_lock = _threading.Lock()
_poca_executor_lanes = {}
_poca_executor_thread = _threading.local()


def _mark_poca_executor_lane(lane):
    _poca_executor_thread.lane = lane


def poca_stage_workers(cpus):
    # Native NumPy preparation can run concurrently with the optimizer's
    # input workers. Keep separate budgets so a queued preparation cohort
    # cannot prevent the active optimizer from obtaining its input.
    return min(8, max(1, int(cpus)//3))


class PocaExecutor:
    """Bounded shared execution with explicit per-operation lifetime.

    The caller still bounds in-flight work by its measured CPU/memory
    width. Nested CPU work executes inline to avoid pool self-deadlock.
    """
    def __init__(self, lane="cpu"):
        from concurrent.futures import ThreadPoolExecutor
        self.lane = lane
        self._pending = set()
        self._lock = _threading.Lock()
        self._closed = False
        with _poca_executor_lock:
            executor = _poca_executor_lanes.get(lane)
            if executor is None:
                cpus = cpu_and_memory()[0]
                if lane == "cpu":
                    workers = min(4, max(1, cpus//4))
                elif lane == "stage":
                    workers = poca_stage_workers(cpus)
                elif lane == "ingress":
                    workers = min(4,max(1,cpus//4))
                else:
                    workers = 1
                executor = _poca_executor_lanes[lane] = ThreadPoolExecutor(
                    max_workers=workers, thread_name_prefix="bees-poca-"+lane,
                    initializer=_mark_poca_executor_lane, initargs=(lane,))
            self._executor = executor

    def _finished(self, future):
        with self._lock:
            self._pending.discard(future)

    def submit(self, fn, *args, **kwargs):
        if getattr(_poca_executor_thread, "lane", None) == self.lane:
            from concurrent.futures import Future
            with self._lock:
                if self._closed:
                    raise RuntimeError("PPO execution scope is closed.")
            future = Future()
            try:
                future.set_result(fn(*args, **kwargs))
            except BaseException as exc:
                future.set_exception(exc)
            return future
        with self._lock:
            if self._closed:
                raise RuntimeError("PPO execution scope is closed.")
            future = self._executor.submit(fn, *args, **kwargs)
            self._pending.add(future)
        # Registration can invoke the callback immediately. Never hold
        # the scope lock across it, and don't retain completed tensors.
        future.add_done_callback(self._finished)
        return future

    def shutdown(self, wait=True):
        from concurrent.futures import wait as join
        with self._lock:
            self._closed = True
            pending = tuple(self._pending)
        if wait and pending:
            join(pending)

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, traceback):
        self.shutdown()
        return False
