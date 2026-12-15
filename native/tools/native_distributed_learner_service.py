"""Keep local distributed learner ranks resident between committed rounds."""

import argparse
import json
import os
from pathlib import Path
import secrets
import socket
import sys
import threading
import time
import traceback


MAX_REQUEST = 1_048_576


def _read_message(stream):
    raw = stream.readline(MAX_REQUEST + 1)
    if not raw.endswith(b"\n") or len(raw) > MAX_REQUEST:
        raise ValueError("incomplete or oversized native learner control message")
    return json.loads(raw)


def _send_message(connection, message):
    raw = json.dumps(message, separators=(",", ":")).encode("utf-8") + b"\n"
    if len(raw) > MAX_REQUEST:
        raise ValueError("native learner control message exceeds its limit")
    connection.sendall(raw)


def _fatal():
    traceback.print_exc()
    sys.stderr.flush()
    # A failed rank cannot safely retain its optimizer or process group.
    # torchrun observes the exit and retires the other ranks.
    os._exit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ready-file", type=Path, required=True)
    parser.add_argument("--learner-gpus", type=int, required=True)
    parser.add_argument("--torch-threads", type=int)
    args = parser.parse_args()
    rank = int(os.environ["RANK"])
    local_rank = int(os.environ["LOCAL_RANK"])
    world = int(os.environ["WORLD_SIZE"])
    if not 2 <= world <= 8 or world != args.learner_gpus or rank != local_rank:
        raise ValueError("resident native learner requires one local GPU group")

    if rank == 0:
        # The session owns the write end. Retire the entire torchrun group
        # if its controller disappears, including while a round is active.
        def watch_controller():
            try:
                os.read(0, 1)
            finally:
                os._exit(1)

        threading.Thread(target=watch_controller, daemon=True).start()

    import torch
    from native_learner_service import _LearnerHandler, _LearnerServer, release_unused_device_memory
    from native_training_artifacts import atomic_json, load_unique_json
    from train_policy_capture import (
        commit_resident_distributed_checkpoint, configure_native_learner_threads,
        enable_resident_distributed_learner, resident_distributed_checkpoint_sha256,
        main as train_capture,
    )
    from bees_cpu_budget import default_native_torch_threads

    threads = (default_native_torch_threads(world)
               if args.torch_threads is None else args.torch_threads)
    if not 1 <= threads <= 256:
        raise ValueError("invalid resident native learner thread count")
    configure_native_learner_threads(torch, threads)
    def ensure_process_group():
        if torch.distributed.is_initialized():
            return
        if torch.cuda.device_count() < world:
            raise ValueError("resident native learner requires every requested GPU")
        torch.cuda.set_device(local_rank)
        backend = ("nccl" if os.name != "nt" and torch.distributed.is_nccl_available()
                   else "gloo")
        torch.distributed.init_process_group(backend, init_method="env://")
        enable_resident_distributed_learner()

    token = os.environ.pop("BEES_NATIVE_LEARNER_SERVICE_TOKEN", None)
    if not isinstance(token, str) or len(token) != 64:
        raise ValueError("resident native learner has no session token")

    # Establish local control channels without initializing CUDA. Collection
    # can use every GPU until the first optimizer request arrives.
    worker_address = args.ready_file.with_suffix(".workers.json")
    listener = None
    peers = {}
    if rank == 0:
        args.ready_file.parent.mkdir(parents=True, exist_ok=True)
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(world - 1)
        listener.settimeout(120)
        atomic_json(worker_address, {
            "port": listener.getsockname()[1], "token": token,
        }, create_only=True, private=True)
    if rank != 0:
        deadline = time.monotonic() + 120
        while True:
            try:
                address = load_unique_json(worker_address.read_bytes())
                break
            except FileNotFoundError:
                if time.monotonic() >= deadline:
                    raise TimeoutError("resident native learner control address unavailable")
                time.sleep(0.05)
        if (not isinstance(address, dict) or address.get("token") != token or
                type(address.get("port")) is not int or not 1 <= address["port"] <= 65535):
            raise ValueError("invalid resident native learner control address")
        connection = socket.create_connection(("127.0.0.1", address["port"]), timeout=120)
        connection.settimeout(None)
        _send_message(connection, {"rank": rank, "token": token})
        with connection, connection.makefile("rb") as stream:
            while True:
                request = _read_message(stream)
                if (not isinstance(request, dict) or
                        not isinstance(request.get("argv"), list) or
                        any(not isinstance(arg, str) for arg in request["argv"])):
                    raise ValueError("invalid resident native learner command")
                try:
                    ensure_process_group()
                    train_capture(request["argv"])
                    committed = _read_message(stream)
                    if not isinstance(committed, dict):
                        raise ValueError("invalid native checkpoint acknowledgement")
                    commit_resident_distributed_checkpoint(committed.get("checkpoint_sha256"))
                    release_unused_device_memory()
                except BaseException:
                    _fatal()
        return

    try:
        while len(peers) < world - 1:
            connection, _ = listener.accept()
            connection.settimeout(120)
            try:
                with connection.makefile("rb") as stream:
                    hello = _read_message(stream)
                peer_rank = hello.get("rank") if isinstance(hello, dict) else None
                supplied = hello.get("token") if isinstance(hello, dict) else None
                if (type(peer_rank) is not int or not 1 <= peer_rank < world or
                        peer_rank in peers or not isinstance(supplied, str) or
                        not secrets.compare_digest(supplied, token)):
                    raise ValueError("invalid resident native learner rank")
                connection.settimeout(None)
                peers[peer_rank] = connection
            except BaseException:
                connection.close()
                raise
        listener.close()
        worker_address.unlink(missing_ok=True)

        def dispatch(argv):
            try:
                for connection in peers.values():
                    _send_message(connection, {"argv": argv})
                ensure_process_group()
                train_capture(argv)
                checkpoint_sha = resident_distributed_checkpoint_sha256()
                release_unused_device_memory()
                for connection in peers.values():
                    _send_message(connection, {"checkpoint_sha256": checkpoint_sha})
            except BaseException:
                _fatal()

        if args.ready_file.exists():
            raise FileExistsError(args.ready_file)
        args.ready_file.parent.mkdir(parents=True, exist_ok=True)
        with _LearnerServer(("127.0.0.1", 0), _LearnerHandler) as server:
            server.session_token = token
            server.train_capture = dispatch
            atomic_json(args.ready_file, {
                "host": "127.0.0.1", "port": server.server_address[1],
                "token": token, "learner_gpus": world,
            }, create_only=True, private=True)
            try:
                server.serve_forever(poll_interval=0.25)
            finally:
                args.ready_file.unlink(missing_ok=True)
    finally:
        if listener is not None:
            listener.close()
        worker_address.unlink(missing_ok=True)
        for connection in peers.values():
            connection.close()
        if torch.distributed.is_initialized():
            torch.distributed.destroy_process_group()


if __name__ == "__main__":
    try:
        main()
    except BaseException:
        _fatal()
