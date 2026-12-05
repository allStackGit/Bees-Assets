"""Effective resource capacity of the current worker/job, not its host model."""
from __future__ import annotations

import os
from pathlib import Path

# Native WAN worker slots and communicator blocks share this upper bound.
# It is an address-space limit, not a target population or CPU reservation.
MAX_NATIVE_REMOTE_ENVS = 512


def cgroup_memory_sample(cg):
    """Separate charged memory from conservatively reclaimable clean file cache."""
    current = int((cg / "memory.current").read_text())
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
                sample = cgroup_memory_sample(cg)
                maximum = sample["limit_bytes"]
                if maximum is not None:
                    headroom = max(0, maximum - sample["working_set_bytes"])
                    available = headroom if available is None else min(available, headroom)
            except (OSError, ValueError):
                pass
            if cg == base:
                break
            cg = cg.parent
    except (OSError, ValueError, StopIteration):
        pass
    return max(1, int(cpus)), available
