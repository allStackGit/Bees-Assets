"""Visible Linux cgroup directories for process resource budgets."""

from pathlib import Path, PurePosixPath
import re


def _mount_path(value):
    return re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), value)


def linux_cgroup_directories(cgroup_text, mount_text, controller):
    """Yield (unified, directory) from each process cgroup to its mount root."""
    groups = []
    for line in cgroup_text.splitlines():
        parts = line.split(":", 2)
        if len(parts) != 3:
            continue
        _, controllers, path = parts
        if not controllers or controller in controllers.split(","):
            groups.append((not controllers, PurePosixPath(path)))
    seen = set()
    for line in mount_text.splitlines():
        before, separator, after = line.partition(" - ")
        fields, filesystem = before.split(), after.split()
        if not separator or len(fields) < 5 or len(filesystem) < 3:
            continue
        kind = filesystem[0]
        if kind != "cgroup2" and not (
            kind == "cgroup" and controller in filesystem[2].split(",")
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
                entry = (unified, directory)
                if entry not in seen:
                    seen.add(entry)
                    yield entry
                if directory == mount:
                    break
                directory = directory.parent
