"""Process CPU capacity used by the native learner's worker pools."""

import os
from pathlib import Path
import sys

from bees_cgroup import linux_cgroup_directories


def _linux_cpu_limits(cgroup_text, mount_text, read):
    """Yield visible CPU quotas, including limits imposed by parent cgroups."""
    for unified, directory in linux_cgroup_directories(cgroup_text, mount_text, "cpu"):
        try:
            if unified:
                quota, period = read(directory / "cpu.max").split()
                quota = -1 if quota == "max" else int(quota)
                period = int(period)
            else:
                quota = int(read(directory / "cpu.cfs_quota_us"))
                period = int(read(directory / "cpu.cfs_period_us"))
            if quota > 0 and period > 0:
                yield (quota + period - 1) // period
        except (OSError, ValueError):
            pass


def _windows_cpu_limits(kernel, logical_count):
    """Read the process affinity and visible Job Object hard CPU cap."""
    import ctypes
    from ctypes import wintypes

    get_process = kernel.GetCurrentProcess
    get_process.argtypes = []
    get_process.restype = wintypes.HANDLE
    affinity = kernel.GetProcessAffinityMask
    affinity.argtypes = [
        wintypes.HANDLE, ctypes.POINTER(ctypes.c_size_t),
        ctypes.POINTER(ctypes.c_size_t),
    ]
    affinity.restype = wintypes.BOOL
    process_mask, system_mask = ctypes.c_size_t(), ctypes.c_size_t()
    if affinity(get_process(), ctypes.byref(process_mask), ctypes.byref(system_mask)):
        if process_mask.value:
            yield process_mask.value.bit_count()

    class CpuRateControl(ctypes.Structure):
        _fields_ = [("flags", wintypes.DWORD), ("rate", wintypes.DWORD)]

    query = kernel.QueryInformationJobObject
    query.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
        ctypes.POINTER(wintypes.DWORD),
    ]
    query.restype = wintypes.BOOL
    control = CpuRateControl()
    # A null job handle queries the caller's current job, if there is one.
    if query(None, 15, ctypes.byref(control), ctypes.sizeof(control), None):
        enabled, hard_cap = 0x1, 0x4
        if ((control.flags & (enabled | hard_cap)) == (enabled | hard_cap)
                and not control.flags & (0x2 | 0x10) and 0 < control.rate <= 10000):
            yield max(1, (logical_count * control.rate + 9999) // 10000)


def process_cpu_capacity():
    """Return a conservative integer capacity for this process's worker pools."""
    capacity = os.cpu_count() or 1
    affinity = getattr(os, "sched_getaffinity", None)
    try:
        if affinity is not None:
            capacity = min(capacity, len(affinity(0)))
        elif hasattr(os, "process_cpu_count"):
            capacity = min(capacity, os.process_cpu_count() or capacity)
    except OSError:
        pass
    if sys.platform == "win32":
        try:
            import ctypes
            kernel = ctypes.WinDLL("kernel32", use_last_error=True)
            for limit in _windows_cpu_limits(kernel, os.cpu_count() or 1):
                capacity = min(capacity, limit)
        except (AttributeError, OSError):
            pass
    if sys.platform.startswith("linux"):
        try:
            groups = Path("/proc/self/cgroup").read_text()
            mounts = Path("/proc/self/mountinfo").read_text()
            for limit in _linux_cpu_limits(groups, mounts, Path.read_text):
                capacity = min(capacity, limit)
        except (OSError, ValueError, TypeError):
            pass
    return max(1, capacity)


def default_native_torch_threads(local_ranks=1):
    """Share the available CPU capacity across local learner ranks."""
    if type(local_ranks) is not int or local_ranks < 1:
        raise ValueError("local learner rank count must be positive")
    return max(1, min(4, process_cpu_capacity() // local_ranks))
