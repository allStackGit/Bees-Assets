"""One OS-portable reservation for a whole Unity communicator worker block.

A process-held advisory file lock protects inter-job allocations, while an
OS socket bind checks that no unmanaged Unity/ML-Agents instance already owns
one of the reserved ports.  Both Linux and Windows release the lock on close.
"""
from __future__ import annotations

import hashlib
import os
from pathlib import Path
import socket

from bees_runtime_capacity import MAX_NATIVE_REMOTE_ENVS

PORT_BASE = 22000
PORT_WIDTH = 128
PORT_LAST = 54000


def _try_lock(handle) -> None:
    if os.name == "nt":
        import msvcrt
        if handle.seek(0, os.SEEK_END) == 0:
            handle.write(b"\0")
            handle.flush()
        handle.seek(0)
        msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl
        fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)


class _PortReservation:
    """Keep every overlapping legacy-sized port lock until the job exits."""

    def __init__(self, handles):
        self.handles = handles

    def close(self):
        for handle in self.handles:
            handle.close()
        self.handles.clear()


def _ephemeral_port_range():
    # A successful initial probe does not reserve unused TCP ports against
    # later outbound connections. Never place a scalable worker block inside
    # the kernel's automatic source-port range.
    if os.name == "nt":
        return 49152, 65535
    try:
        first, last = map(int, Path("/proc/sys/net/ipv4/ip_local_port_range").read_text().split())
        if 0 < first <= last <= 65535:
            return first, last
    except (OSError, ValueError):
        pass
    return 32768, 60999


def reserve_base_port(root: Path, job_id: str, num_envs: int):
    if not root.is_absolute() or type(num_envs) is not int or not 1 <= num_envs <= MAX_NATIVE_REMOTE_ENVS:
        raise ValueError("Unity communicator allocation needs an absolute owner and a bounded environment count.")
    lockroot = root.parent / "_bees_native_ports"
    lockroot.mkdir(mode=0o700, exist_ok=True)
    if lockroot.is_symlink():
        raise RuntimeError("Unity communicator lock directory must not be redirected.")
    capacity = (PORT_LAST - PORT_BASE) // PORT_WIDTH
    blocks = (num_envs + 2 + PORT_WIDTH - 1) // PORT_WIDTH
    starts = capacity - blocks + 1
    start = int(hashlib.sha256(job_id.encode("ascii")).hexdigest()[:8], 16) % starts
    ephemeral_first, ephemeral_last = _ephemeral_port_range()
    for offset in range(starts):
        slot = (start + offset) % starts
        port = PORT_BASE + slot * PORT_WIDTH
        if port <= ephemeral_last and port + num_envs + 1 >= ephemeral_first:
            continue
        reservation = _PortReservation([])
        checks = []
        admitted = False
        try:
            # Use the original block locks, including when spanning several
            # blocks, so concurrent small jobs cannot enter the large range.
            for index in range(blocks):
                handle = (lockroot / f"{port + index * PORT_WIDTH}.lock").open("a+b")
                reservation.handles.append(handle)
                _try_lock(handle)
            for number in range(num_envs + 2):
                sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                checks.append(sock)
                sock.bind(("127.0.0.1", port + number))
            admitted = True
            return port, reservation
        except OSError:
            continue
        finally:
            for sock in checks:
                sock.close()
            if not admitted:
                reservation.close()
    raise RuntimeError("No isolated Unity communicator port block remains available.")
