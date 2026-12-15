"""Process CPU capacity used by the native learner's worker pools."""

import os
from pathlib import Path, PurePosixPath
import re
import sys


def _mount_path(value):
    return re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), value)


def _linux_cpu_limits(cgroup_text, mount_text, read):
    """Yield visible CPU quotas, including limits imposed by parent cgroups."""
    groups = []
    for line in cgroup_text.splitlines():
        parts = line.split(":", 2)
        if len(parts) != 3:
            continue
        _, controllers, path = parts
        if not controllers or "cpu" in controllers.split(","):
            groups.append((not controllers, PurePosixPath(path)))
    for line in mount_text.splitlines():
        before, separator, after = line.partition(" - ")
        fields, filesystem = before.split(), after.split()
        if not separator or len(fields) < 5 or len(filesystem) < 3:
            continue
        kind = filesystem[0]
        if kind != "cgroup2" and not (
            kind == "cgroup" and "cpu" in filesystem[2].split(",")
        ):
            continue
        root = PurePosixPath(_mount_path(fields[3]))
        mount = Path(_mount_path(fields[4]))
        for unified, group in groups:
            if unified != (kind == "cgroup2"):
                continue
            try:
                relative = group.relative_to(root)
            except ValueError:
                continue
            if ".." in relative.parts:
                continue
            directory = mount.joinpath(*relative.parts)
            while True:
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
                if directory == mount:
                    break
                directory = directory.parent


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
