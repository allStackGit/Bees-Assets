"""Isolate the WAN broker's HTTP ingestion from the CUDA/PPO learner interpreter.

The broker owns the actor leases, control epochs, policy snapshots, bounded trajectory queue
and WAN upload HTTP server in a spawned Python process. The trainer retains optimizer and
checkpoint ownership and receives only selected, current-policy trajectory batches at drain
boundaries. No WAN HTTP handler, zlib decoder, or incoming pickle.load runs in the learner.
"""
from __future__ import annotations

from bees_log_categories import log_category
from bees_process_safety import write_managed_health

import faulthandler
import multiprocessing
import mmap
import os
import pickle
import queue
import secrets
import sys
import threading
import time
from multiprocessing.managers import BaseManager, MakeProxyType, convert_to_error, dispatch
from multiprocessing.shared_memory import SharedMemory
from typing import Any

import bees_wan_actor_training as base
from bees_elastic_wan_training import ElasticWanBroker


# Only coherent broker operations are exposed. In particular, no raw queue or
# cross-process lock is shared with the trainer. Large trajectory objects cross
# the process boundary only when the trainer explicitly drains accepted batches.
_BROKER_METHODS = (
    "start",
    "close",
    "active_actor_snapshot",
    "registered_actor_ids",
    "merged_behavior_specs",
    "set_reference_behavior_specs",
    "initialize_control",
    "wait_for_minimum_registrations",
    "request_reset",
    "request_parameters",
    "wait_for_change",
    "next_consumable_batch",
    "next_trajectory_cohort",
    "drain_current_batches",
    "drain_to_shared_memory",
    "next_to_shared_memory",
    "release_shared_memory",
    "has_pending_remote_experiences",
    "release_queued_batch",
    "record_consumed_batch",
    "validate_handoff_batches",
    "validate_versioned_trajectory",
    "consume_versioned_trajectory",
    "consume_versioned_trajectories",
    "record_versioned_trajectory_consumed",
    "record_ppo_trajectory_delivered",
    "record_versioned_trajectory_discarded",
    "release_trajectory_reservation",
    "is_ghost_trajectory",
    "observe_learning_team",
    "publish_policy_wire",
    "publish_policy_cohort_wire",
    "policy_publication_epoch",
    "complete_policy_cycle",
    "observe_trainer_step",
    "activate_curriculum_stage",
    "observe_optimizer_busy_seconds",
    "observe_pipeline",
    "observe_learner_advance",
    "report_capacity",
)


def _exit_with_parent() -> None:
    # A forced learner termination must not leave an orphan WAN listener owning
    # the broker port. Python's spawn parent sentinel detects the actual parent
    # process lifetime rather than guessing from a possibly reused PID.
    parent = multiprocessing.parent_process()
    if parent is None:
        return
    while parent.is_alive():
        time.sleep(2.0)
    os._exit(1)


class _SharedMemoryWanBroker(ElasticWanBroker):
    """Own shared-memory buffers until the learner acknowledges consumption."""

    preserve_compact_admission = True
    numeric_ingress = False

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self._shared_memory_transfers = {}
        self._shared_memory_lock = threading.Lock()
        self._idle_shared_memory = None
        self._shutdown_ingestion = False
        self._local_listener = None

    def start(self):
        name = os.environ.get("BEES_LOCAL_UPLOAD_SOCKET")
        if name and self.threaded_mode and self._local_listener is None:
            from multiprocessing.connection import Listener
            self._local_listener = Listener("\0"+name, family="AF_UNIX",
                                            authkey=self.auth_token.encode("utf-8"),
                                            backlog=32)
            threading.Thread(target=self._accept_local_uploads,
                             name="bees-local-upload-listener",daemon=True).start()
        if self.numeric_ingress:
            from bees_wan_transport import available_trajectory_codecs
            codecs = available_trajectory_codecs()
            print("[Bees WAN broker] codecs="+",".join(codecs)+
                  " interpreter="+sys.executable,flush=True)
            if not {"zstd1","lz4"}.issubset(codecs):
                print("[Bees WAN broker] Optional native compression unavailable in the learner Python; "
                      "remote codec negotiation is limited to the installed common codecs.",flush=True)
        super().start()

    def session_payload(self):
        from bees_wan_transport import LocalExperienceMailbox,available_trajectory_codecs
        scatter = self._local_listener is not None and self.numeric_ingress
        return dict(super().session_payload(),
                    local_shared_trajectory_upload=self._local_listener is not None,
                    local_shared_slab_upload=(self._local_listener is not None
                        and getattr(self,"_experience_slabs",None) is not None),
                    local_scatter_upload=scatter,
                    local_reusable_scatter_storage=scatter,
                    local_segmented_observations=scatter,
                    local_numeric_rewards=scatter,
                    local_small_scatter_extents=scatter,
                    local_numeric_publication=scatter,
                    local_segmented_group_actions=scatter,
                    local_scatter_mailbox=scatter and LocalExperienceMailbox.supported(),
                    network_numeric_publication=self.numeric_ingress,
                    network_direct_receive=self.numeric_ingress,
                    network_upload_credits=self.numeric_ingress,
                    network_trajectory_codecs=available_trajectory_codecs() if self.numeric_ingress else ())

    def _accept_local_uploads(self):
        from multiprocessing import AuthenticationError
        listener = self._local_listener
        while not self._closed:
            try:
                conn = listener.accept()
            except AuthenticationError:
                continue
            except (EOFError,OSError):
                return
            threading.Thread(target=self._serve_local_uploads,args=(conn,),
                             name="bees-local-upload",daemon=True).start()

    def _serve_local_uploads(self, conn):
        from multiprocessing.reduction import recv_handle,send_handle
        from bees_wan_transport import (LocalTrajectoryFrame,LocalScatterFrame,
                                        LocalExperienceMailbox,decode_trajectory_frame)
        announced = set()
        try:
            while not self._closed:
                request = conn.recv()
                if (isinstance(request,tuple) and len(request)==2
                        and request[0]=="mailbox-v1"):
                    if (not self.session_payload().get("local_scatter_mailbox")
                            or isinstance(conn,LocalExperienceMailbox)):
                        raise ValueError("Local mailbox is not supported.")
                    conn = LocalExperienceMailbox.accept(conn,request[1],
                                                         lambda: self._closed)
                    continue
                scatter_request = (isinstance(request,tuple) and len(request)==7
                                   and request[0]=="scatter")
                slab_request = (isinstance(request,tuple) and len(request)==4
                                and request[0]=="slab")
                scatter_parts = None
                if scatter_request:
                    if not self.numeric_ingress:
                        raise ValueError("Scatter upload requires numerical experience ingress.")
                    scatter_parts = request[4:]
                    request = request[1:4]
                elif slab_request:
                    request = request[1:]
                if (not isinstance(request,tuple) or len(request)!=3
                        or type(request[1]) is not int or not 0<=request[1]<=100000000
                        or type(request[2]) is not int
                        or not 0<request[2]<=base.MAX_DECOMPRESSED_PAYLOAD_BYTES):
                    raise ValueError("Invalid local trajectory request.")
                session,steps,size = request
                if scatter_request:
                    frame = LocalScatterFrame.receive(conn,*scatter_parts,size,
                                                     base.MAX_DECOMPRESSED_PAYLOAD_BYTES)
                elif slab_request:
                    if session!=self.session_id:
                        conn.send(("session-changed","Local trajectory session changed."))
                        continue
                    pool = getattr(self,"_experience_slabs",None)
                    if pool is None:
                        conn.send(("slab-unavailable","Shared slab storage unavailable."))
                        continue
                    try:
                        frame = pool.reserve(size)
                    except (OSError,ValueError):
                        conn.send(("slab-unavailable","Shared slab allocation refused."))
                        continue
                    try:
                        identity = frame.slab.identity
                        new = identity not in announced
                        conn.send(("slab-ready",(identity,frame.offset,new)))
                        if new:
                            send_handle(conn,frame.slab.fd,0)
                            announced.add(identity)
                        # Only the publisher's completed write or closed
                        # connection retires its write lease. A wall-clock
                        # timeout cannot prove that pwritev has stopped.
                        if conn.recv()!=("publish",identity,frame.offset):
                            raise ValueError("Invalid experience slab publication.")
                    except BaseException:
                        frame.cancel()
                        raise
                else:
                    frame = LocalTrajectoryFrame.receive(recv_handle(conn),size)
                admission = None
                decoder = False
                mapping = payload = None
                try:
                    if session!=self.session_id:
                        outcome=("session-changed","Local trajectory session changed.")
                    else:
                        deadline=time.monotonic()+2.0
                        while True:
                            reason=self.wait_upload_admission(steps,max(0.,deadline-time.monotonic()))
                            if reason is not None:
                                break
                            decoder=self._upload_decode_slots.acquire(blocking=False)
                            if not decoder:
                                self.observe_upload_decoder_wait()
                                decoder=self._upload_decode_slots.acquire(timeout=max(0.,deadline-time.monotonic()))
                            if not decoder:
                                reason="broker_queue"
                                break
                            admission,reason=self.reserve_decode_admission(steps)
                            if reason is None:
                                break
                            self._upload_decode_slots.release()
                            decoder=False
                            if time.monotonic()>=deadline:
                                break
                        if reason is not None:
                            self.observe_upload_rejection(reason)
                            outcome=("backpressure",reason)
                        else:
                            direct = self.numeric_ingress
                            decode_started = time.perf_counter()
                            mapping = (frame if scatter_request else frame.borrow()
                                       if slab_request else frame.map(private=direct))
                            payload=decode_trajectory_frame(
                                mapping,preserve_compact=True,
                                admission_only=not getattr(self,"retain_decoded_trajectories",False),
                                borrow_local=direct)
                            if direct:
                                self.observe_direct_ingress(time.perf_counter()-decode_started,
                                                            local=True)
                            if not isinstance(payload,dict) or payload.get("session_id")!=session:
                                raise ValueError("Local trajectory session identity differs.")
                            count=self.submit_trajectory_batch(payload,serialized_payload=frame,
                                                               decode_admission=admission)
                            outcome=("accepted",count)
                except base.ActorClaimRequiredError as exc:
                    outcome=("actor-claim-required",str(exc))
                except base.StaleActorStateError as exc:
                    outcome=("stale-actor-state",str(exc))
                except queue.Full:
                    outcome=("backpressure","Local trajectory queue is full.")
                except (ValueError,RuntimeError) as exc:
                    outcome=("invalid-request",str(exc))
                finally:
                    # Unpublished or rejected slab leases can return now.
                    # Published storage follows the decoded array lifetime.
                    if slab_request:
                        frame.cancel()
                    payload=mapping=frame=None
                    if admission is not None:
                        self.release_decode_admission(admission)
                    if decoder:
                        self._upload_decode_slots.release()
                conn.send(outcome)
        except (EOFError,OSError,ValueError):
            pass
        finally:
            conn.close()

    def begin_graceful_shutdown(self):
        """Stop admitting trajectories while keeping checkpoint/control RPC available."""
        with self._condition:
            if self._shutdown_ingestion:
                return
            self._shutdown_ingestion = True
            self._condition.notify_all()
        log_category("checkpoints",
            "[Bees WAN] managed learner stop detected; quiescing remote trajectory "
            "ingestion before PPO checkpoint finalization.",
            flush=True,
        )

    def upload_admission_failure(self, incoming_steps=0):
        with self._condition:
            if self._shutdown_ingestion:
                return "broker_closed"
        return super().upload_admission_failure(incoming_steps)

    def submit_trajectory_batch(self, payload, *, timings=None, serialized_payload=None,
                                decode_admission=None):
        with self._condition:
            if self._shutdown_ingestion:
                # The HTTP handler maps queue.Full to transient backpressure.
                # Remote workers retain their current payload until the new
                # broker session becomes available; no learner data is lost.
                raise queue.Full
        return super().submit_trajectory_batch(
            payload, timings=timings, serialized_payload=serialized_payload,
            decode_admission=decode_admission,
        )

    def _export_to_shared_memory(self, batches):
        if not batches:
            return {"empty": True, "batches": 0, "bytes": 0}

        # The incoming HTTP upload was already pickled on the actor and
        # validated after decoding in this broker. Transfer those exact pickle
        # bytes rather than repickling the expanded NumPy trajectory graph.
        # A small descriptor records metadata and offsets into one bounded
        # shared-memory segment, so only one large byte copy is needed.
        started = time.perf_counter()
        multiple = isinstance(batches, (list, tuple))
        records = batches if multiple else (batches,)
        from bees_wan_transport import (
            LocalTrajectoryFrame,LocalScatterFrame,NumericIngressMapping,ReceivedExperienceExtent)
        fragments = []
        retained = []
        frames = []
        total_payload_bytes = 0
        local_payload_bytes = 0
        for batch in records:
            serialized = batch.get("serialized_payload")
            if serialized is None:
                # In-process callers retain the original batch format.
                serialized = pickle.dumps(batch, protocol=pickle.HIGHEST_PROTOCOL)
                metadata = None
                is_worker_payload = False
            else:
                metadata = {
                    key: value for key, value in batch.items()
                    if key not in ("serialized_payload", "_generation_key")
                }
                is_worker_payload = True
            if (is_worker_payload and isinstance(serialized, (bytes,bytearray))
                    and self._pool_memory is not None
                    and self._pool_fd_capacity >= 8192
                    and hasattr(os, "memfd_create")):
                # Remote frames already passed admission. Write once to
                # immutable local storage instead of copying into a reusable
                # segment and copying all external arrays out again.
                try:
                    serialized = LocalTrajectoryFrame.create((serialized,))
                except OSError:
                    # Keep the existing copied transport on resource failure.
                    pass
            if isinstance(serialized,ReceivedExperienceExtent):
                frames.append((True,metadata,("extent",serialized.reader_extent()),
                               len(serialized)))
                retained.append(serialized)
                local_payload_bytes += len(serialized)
            elif isinstance(serialized,LocalScatterFrame):
                frames.append((True,metadata,("scatter",serialized.export_descriptor()),
                               len(serialized)))
                retained.append(serialized)
                local_payload_bytes += len(serialized)
            elif isinstance(serialized,(LocalTrajectoryFrame,NumericIngressMapping)):
                # Keep the backing file alive until the learner maps it.
                path = serialized.reader_path()
                location = ("numeric",path) if self.numeric_ingress else path
                frames.append((True,metadata,location,len(serialized)))
                retained.append(serialized)
                local_payload_bytes += len(serialized)
            else:
                location = (("numeric",total_payload_bytes)
                            if is_worker_payload and self.numeric_ingress else total_payload_bytes)
                frames.append((is_worker_payload,metadata,location,len(serialized)))
                fragments.append(serialized)
                total_payload_bytes += len(serialized)

        if not fragments:
            # All payloads are already immutable memfds. The manager reply
            # can carry the small descriptors directly; a second shared
            # segment, pickle envelope and mmap buy nothing in this case.
            token = secrets.token_hex(16)
            with self._shared_memory_lock:
                self._shared_memory_transfers[token] = (None,retained)
            return {"token":token, "inline_frames":(multiple,frames),
                    "bytes":0, "local_payload_bytes":local_payload_bytes,
                    "batches":len(records),
                    "serialization_seconds":time.perf_counter()-started}
        header = pickle.dumps((multiple, frames), protocol=pickle.HIGHEST_PROTOCOL)
        serialized_seconds = time.perf_counter() - started
        header_end = 8 + len(header)
        required = header_end + total_payload_bytes
        # Acknowledgment means the learner copied reusable shared-memory
        # fields or independently mapped the immutable local FD.
        # Reuse at most one idle segment
        # rather than creating and unlinking a POSIX object for every drain.
        # Exceptional oversized cohorts remain one-use allocations.
        with self._shared_memory_lock:
            shared = self._idle_shared_memory
            self._idle_shared_memory = None
        if shared is not None and shared.size < required:
            shared.close()
            shared.unlink()
            shared = None
        if shared is None:
            capacity = required
            if required <= 64 * 1024**2:
                capacity = max(1024**2, 1 << (required-1).bit_length())
            shared = SharedMemory(create=True, size=capacity)
        try:
            shared.buf[:8] = len(header).to_bytes(8, "big")
            shared.buf[8:header_end] = header
            offset = header_end
            for fragment in fragments:
                next_offset = offset + len(fragment)
                shared.buf[offset:next_offset] = fragment
                offset = next_offset
            token = secrets.token_hex(16)
            with self._shared_memory_lock:
                self._shared_memory_transfers[token] = (shared,retained)
        except BaseException:
            shared.close()
            shared.unlink()
            raise
        return {
            "token": token,
            "name": shared.name,
            "bytes": header_end + total_payload_bytes,
            "local_payload_bytes": local_payload_bytes,
            "batches": len(records),
            "serialization_seconds": serialized_seconds,
        }

    def drain_to_shared_memory(self, maximum: int, wait_seconds: float = 0.0,
                               release_token=None):
        # The preceding drain has finished copying or privately mapping its
        # buffers. Acknowledge it on this RPC instead of making a second
        # round trip for every cohort. At most one token per receiver remains.
        release_started = time.perf_counter()
        if release_token is not None:
            self.release_shared_memory(release_token)
        released = time.perf_counter()
        if self._pool_memory is not None:
            # Work-window capacity is a receiver-side constraint only. Keep
            # accepting compact experience into the reservoir while the
            # trainer drains or updates. Sleep on the same release condition
            # rather than repeatedly fetching an empty descriptor.
            with self._condition:
                def ready():
                    if self._closed:
                        return True
                    _,queued,_ = self._trajectory_batches.usage()
                    if not queued:
                        return False
                    room = self._pool_handoff_room_locked()
                    if room <= 0:
                        return False
                    if wait_seconds <= 0:
                        return True
                    # Refill a meaningful cohort when there is a reservoir.
                    # Waking on every trajectory retirement fragmented the
                    # already-full handoff into small RPC/decode operations.
                    # At least seven eighths of the window remains admitted
                    # until the next refill. Unbacklogged arrivals can
                    # still be dispatched immediately.
                    refill = min(4096,max(1,self._pool_handoff_target_steps//8))
                    return queued < refill or room >= refill

                available = self._condition.wait_for(
                    ready, timeout=max(0.0,wait_seconds))
                if not available or self._closed:
                    return {"empty":True,"batches":0,"bytes":0}
        elif wait_seconds > 0:
            # Wait for data without holding the broker's policy/control lock.
            # Release the queue mutex before the fair drain takes that lock.
            incoming = self._trajectory_batches
            with incoming.not_empty:
                incoming.not_empty.wait_for(
                    lambda: bool(incoming.queue), timeout=min(1.0, wait_seconds),
                )
                if self.threaded_mode and self.max_policy_lag > 0 and incoming.queue:
                    # Amortize the shared-memory allocation, manager RPC,
                    # decode and handoff validation across a useful cohort.
                    # Flush immediately under queue/byte pressure; otherwise
                    # allow at most 50 ms after the first available batch.
                    deadline = time.monotonic() + min(0.05, wait_seconds)
                    batch_target = max(1, min(int(maximum), incoming.maxsize, 16))
                    while True:
                        pending = len(incoming.queue)
                        if pending >= batch_target:
                            break
                        # This loop is only reached below the 16-batch
                        # target. Count both thresholds in one bounded scan.
                        experiences = volume = 0
                        for batch in incoming.queue:
                            experiences += int(batch.get("step_count", 0))
                            volume += int(batch.get("estimated_bytes", 1024))
                            if experiences >= 512 or volume >= 16 * 1024**2:
                                break
                        if experiences >= 512 or volume >= 16 * 1024**2:
                            break
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            break
                        incoming.not_empty.wait(remaining)
        waited = time.perf_counter()
        batches = self.drain_current_batches(maximum)
        selected = time.perf_counter()
        descriptor = self._export_to_shared_memory(batches)
        descriptor.update(
            release_seconds=released-release_started,
            queue_wait_seconds=waited-released,
            selection_seconds=selected-waited,
        )
        return descriptor

    def next_to_shared_memory(self, timeout_seconds: float):
        return self._export_to_shared_memory(
            self.next_consumable_batch(timeout_seconds)
        )

    def release_shared_memory(self, token: str):
        with self._shared_memory_lock:
            shared,retained = self._shared_memory_transfers.pop(token)
            if shared is None:
                return
            if (self._idle_shared_memory is None and not self._closed
                    and shared.size <= 64 * 1024**2):
                self._idle_shared_memory = shared
                return
        try:
            shared.close()
        finally:
            shared.unlink()

    def close(self):
        try:
            super().close()
        finally:
            if self._local_listener is not None:
                self._local_listener.close()
                self._local_listener = None
            with self._shared_memory_lock:
                remaining = [shared for shared,_ in self._shared_memory_transfers.values()
                             if shared is not None]
                self._shared_memory_transfers.clear()
                if self._idle_shared_memory is not None:
                    remaining.append(self._idle_shared_memory)
                    self._idle_shared_memory = None
            for shared in remaining:
                try:
                    shared.close()
                finally:
                    shared.unlink()


def _quiesce_when_learner_stops(broker):
    # This lives outside the learner interpreter, so it still reacts if the
    # main learner thread is blocked in an IPC call or model update.
    path = os.environ.get("BEES_TRAINING_STOP_FILE", "").strip()
    if not path:
        return
    while not os.path.isfile(path):
        with broker._condition:
            if broker._closed:
                return
        time.sleep(0.1)
    broker.begin_graceful_shutdown()


def _new_broker(options, run_options, auth_token, local_envs, threaded_mode, policy_lag,
                numeric_ingress=False):
    broker_type = _NumericExperienceWanBroker if numeric_ingress else _SharedMemoryWanBroker
    broker = broker_type(
        options,
        run_options,
        auth_token,
        local_envs,
        threaded_mode=threaded_mode,
        max_policy_lag=policy_lag,
    )
    threading.Thread(
        target=_exit_with_parent,
        name="bees-wan-ingest-parent-owner",
        daemon=True,
    ).start()
    threading.Thread(
        target=_quiesce_when_learner_stops,
        args=(broker,),
        name="bees-wan-ingest-shutdown",
        daemon=True,
    ).start()
    return broker


class _BrokerManager(BaseManager):
    pass


# Manager proxies normally block indefinitely on a server response. Every learner-side
# broker method uses this reply deadline, not just the high-volume trajectory drain.
# A broker which cannot reply cannot safely be used to complete the current PPO cycle;
# the existing managed supervisor can restore the last completed checkpoint.
BROKER_RPC_REPLY_DEADLINE_SECONDS = 300.0


class _DeadlineBrokerProxy(MakeProxyType("BeesDeadlineBrokerProxy", _BROKER_METHODS)):
    def _callmethod(self, methodname, args=(), kwds=None):
        if kwds is None:
            kwds = {}
        try:
            conn = self._tls.connection
        except AttributeError:
            self._connect()
            conn = self._tls.connection

        conn.send((self._id, methodname, args, kwds))
        if not conn.poll(BROKER_RPC_REPLY_DEADLINE_SECONDS):
            error = (
                f"WAN broker RPC {methodname} received no reply for "
                f"{BROKER_RPC_REPLY_DEADLINE_SECONDS:.0f}s; "
                "abandoning this learner and restoring the last completed checkpoint"
            )
            write_managed_health("error", error=error)
            print(f"[Bees liveness] {error}", file=sys.stderr, flush=True)
            try:
                faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
            finally:
                # A broker RPC can be holding a Python or native lock. Neither a
                # normal exception nor final-save can safely unwind an unresponsive
                # optimizer/broker; let the supervisor restart the entire process.
                os._exit(75)

        kind, result = conn.recv()
        if kind == "#RETURN":
            return result
        if kind == "#PROXY":
            exposed, token = result
            proxytype = self._manager._registry[token.typeid][-1]
            token.address = self._token.address
            proxy = proxytype(
                token, self._serializer, manager=self._manager,
                authkey=self._authkey, exposed=exposed,
            )
            other = self._Client(token.address, authkey=self._authkey)
            dispatch(other, None, "decref", (token.id,))
            return proxy
        try:
            raise convert_to_error(kind, result)
        finally:
            del result


_BrokerManager.register(
    "create_broker", callable=_new_broker, exposed=_BROKER_METHODS,
    proxytype=_DeadlineBrokerProxy,
)


class _NumericExperienceWanBroker(_SharedMemoryWanBroker):
    """Broker-owned admission, original numerical extents handed off by lease."""

    def __init__(self,*args,**kwargs):
        super().__init__(*args,**kwargs)
        self.numeric_ingress = self._pool_memory is not None
        from bees_wan_transport import CollectorSharedStorage
        # Reuse the same fixed backing-slot and independent read-lease
        # protocol as local collectors. No new region ownership protocol.
        self._receive_storage = CollectorSharedStorage(reusable=True) if self.numeric_ingress else None
        self._direct_ingress_lock = threading.Lock()
        self._direct_ingress = {"local_calls":0,"remote_calls":0,"decode_seconds":0.0}
        self._direct_ingress_started = time.perf_counter()

    def allocate_direct_experience(self,size):
        from bees_wan_transport import NumericIngressMapping
        storage = self._receive_storage
        if storage is not None and 0<size<=storage.SLAB_BYTES:
            import numpy as np
            array = storage.empty((size,),np.uint8)
            if storage.describe(memoryview(array)) is not None:
                return array
        try:
            return NumericIngressMapping.allocate(size)
        except OSError:
            # Resource pressure retains the bounded shared-frame fallback.
            return bytearray(size)

    def store_direct_experience(self,raw):
        destination = self.allocate_direct_experience(len(raw))
        memoryview(destination).cast("B")[:] = raw
        return destination

    def submit_trajectory_batch(self,payload,*,timings=None,serialized_payload=None,
                                decode_admission=None):
        # The decoder receives a normal writable array. Only admission
        # wraps it as a lease-bearing descriptor for the existing queue.
        import numpy as np
        from bees_wan_transport import ReceivedExperienceExtent
        storage = self._receive_storage
        if storage is not None and isinstance(serialized_payload,np.ndarray):
            record = storage.describe(memoryview(serialized_payload))
            if record is None:
                raise RuntimeError("Numerical receive storage lost its backing lease.")
            serialized_payload = ReceivedExperienceExtent(serialized_payload,record)
        return super().submit_trajectory_batch(
            payload,timings=timings,serialized_payload=serialized_payload,
            decode_admission=decode_admission)

    def close(self):
        try:
            super().close()
        finally:
            if self._receive_storage is not None:
                self._receive_storage.close()

    def observe_direct_ingress(self,seconds,*,local):
        with self._direct_ingress_lock:
            metrics = self._direct_ingress
            metrics["local_calls" if local else "remote_calls"] += 1
            metrics["decode_seconds"] += seconds
            now = time.perf_counter()
            if now-self._direct_ingress_started>=30:
                log_category("wan-pipeline",
                    "[Bees isolated numerical ingress] "
                    f"window={now-self._direct_ingress_started:.3f}s "
                    f"local_calls={metrics['local_calls']} remote_calls={metrics['remote_calls']} "
                    f"decode_worker_seconds={metrics['decode_seconds']:.3f} "
                    f"receive_slot_reuses={self._receive_storage.reuses if self._receive_storage is not None else 0} "
                    f"receive_slot_spills={self._receive_storage.spills if self._receive_storage is not None else 0}",
                    flush=True)
                self._direct_ingress = {"local_calls":0,"remote_calls":0,"decode_seconds":0.0}
                self._direct_ingress_started = now


class IsolatedElasticWanBroker:
    """Learner-side handle. Method calls act on the broker process's single state owner."""

    def __init__(
        self,
        options,
        run_options,
        auth_token: str,
        local_envs: int,
        *,
        threaded_mode: bool,
        max_policy_lag: int,
    ) -> None:
        self.max_policy_lag = int(max_policy_lag)
        from bees_wan_transport import supports_full_team_returns
        # Only the prepared full-team POCA contract can consume immutable
        # sparse rows directly. All other trainers retain stock ndarrays.
        self._compact_learner_rows = bool(threaded_mode and run_options.behaviors
            and all(supports_full_team_returns(settings)
                    for settings in run_options.behaviors.values()))
        from bees_runtime_capacity import experience_pool_fd_limit
        fd_limit = experience_pool_fd_limit()
        # Older Python mmap duplicates its FD; if the hard limit is small,
        # use the copied path rather than pinning descriptors through PPO.
        self._retain_local_mappings = fd_limit is None or fd_limit >= 8192
        self._local_mapping_fd_limit = fd_limit
        self._local_mapping_fd_sample = 0.0
        self._local_mapping_fd_room = True
        self._worker_diagnostics = bool(options.worker_diagnostics)
        self._drain_ack = threading.local()
        self._drain_metrics = self._new_drain_metrics(time.perf_counter())
        # The fast full-team path retains the collector's existing numerical
        # extents across the process boundary. Never host upload workers in
        # the PPO interpreter merely to avoid copying their arrays.
        numeric_ingress = bool(self._compact_learner_rows and int(local_envs)==0
                and sys.platform.startswith("linux")
                and (os.environ.get("BEES_LOCAL_UPLOAD_SOCKET")
                     or os.environ.get("BEES_WAN_TAILNET_BIND"))
                and self._retain_local_mappings)
        manager = _BrokerManager(
            address=None,
            authkey=secrets.token_bytes(32),
            ctx=multiprocessing.get_context("spawn"),
        )
        manager.start()
        self._manager = manager
        try:
            self._broker = manager.create_broker(
                options, run_options, auth_token, int(local_envs),
                bool(threaded_mode), self.max_policy_lag, numeric_ingress,
            )
            self._broker.start()
        except BaseException:
            manager.shutdown()
            raise
        log_category("wan-other",
            f"[Bees WAN] isolated trajectory-ingestion broker process "
            f"pid={manager._process.pid} learner_pid={os.getpid()}.",
            flush=True,
        )

    def __getattr__(self, name: str) -> Any:
        return getattr(self._broker, name)

    def publish_policy(self, behavior_name: str, policy: Any) -> int:
        # Transfer the already serialized inference weights, not a CUDA-bearing
        # TorchPolicy or the learner's optimizer state.
        wire = dict(base._policy_wire_payload(policy))
        from bees_hub_live_metrics import completed_ppo_work
        return self._broker.publish_policy_wire(
            behavior_name,
            base.encode_payload(wire),
            base._policy_identity_digest(wire),
            completed_ppo_work()['completed_ppo_updates'],
        )

    def publish_policy_cohort(self, policies):
        # Encode the shared current policy only once, even though two Unity
        # behaviors refer to it. No live CUDA-bearing policy crosses IPC.
        from bees_hub_live_metrics import completed_ppo_work
        learner_update = completed_ppo_work()['completed_ppo_updates']
        by_object = {}
        cohort = {}
        for name, policy in policies.items():
            key = id(policy)
            if key not in by_object:
                wire = dict(base._policy_wire_payload(policy))
                by_object[key] = (base.encode_payload(wire), base._policy_identity_digest(wire))
            cohort[name] = by_object[key]
        return self._broker.publish_policy_cohort_wire(cohort, learner_update)

    def _can_retain_local_mapping(self):
        if not self._retain_local_mappings:
            return False
        if self._local_mapping_fd_limit is None or not os.path.isdir("/proc/self/fd"):
            return True
        now = time.monotonic()
        if now-self._local_mapping_fd_sample >= 0.5:
            self._local_mapping_fd_sample = now
            try:
                self._local_mapping_fd_room = len(os.listdir("/proc/self/fd")) < self._local_mapping_fd_limit//2
            except OSError:
                self._local_mapping_fd_room = False
        return self._local_mapping_fd_room

    @staticmethod
    def _new_drain_metrics(started):
        return dict(started=started, calls=0, batches=0, bytes=0,
                    rpc_seconds=0.0, serialize_seconds=0.0, decode_seconds=0.0,
                    frame_decode_seconds=0.0, frame_decode_worker_seconds=0.0,
                    mapping_seconds=0.0, queue_wait_seconds=0.0,
                    selection_seconds=0.0, release_seconds=0.0)

    @staticmethod
    def _covered_seconds(intervals):
        # Concurrent frame work overlaps. Keep wall-time measurements
        # comparable with sequential runs, not the sum of worker durations.
        covered = 0.0
        end = 0.0
        for first,last in sorted(intervals):
            covered += max(0.0,last-max(first,end))
            end = max(end,last)
        return covered

    def _transfer(self, method: str, *args) -> Any:
        started = time.perf_counter()
        draining = method == "drain_to_shared_memory"
        if draining:
            previous = getattr(self._drain_ack, "token", None)
            self._drain_ack.token = None
            descriptor = self._broker.drain_to_shared_memory(*args, previous)
        else:
            descriptor = getattr(self._broker, method)(*args)
        rpc_elapsed = time.perf_counter() - started
        if descriptor.get("empty"):
            return ()
        token = descriptor["token"]
        shared = None
        view = None
        mapping = None
        decode_started = time.perf_counter()
        completed = False
        frame_decode_seconds = frame_decode_worker_seconds = mapping_seconds = 0.0
        try:
            inline = descriptor.get("inline_frames")
            if inline is not None:
                multiple, frames = inline
                size = header_end = 0
            else:
                size = int(descriptor["bytes"])
                if os.name == "posix" and os.path.isdir("/dev/shm"):
                    # Broker owns resource tracking and unlinks the segment. The
                    # learner opens a read-only view without claiming ownership.
                    fd = os.open(
                        os.path.join("/dev/shm", descriptor["name"]), os.O_RDONLY
                    )
                    try:
                        mapping = mmap.mmap(fd, size, access=mmap.ACCESS_READ)
                    finally:
                        os.close(fd)
                    view = memoryview(mapping)
                else:
                    shared = SharedMemory(name=descriptor["name"], create=False)
                    view = shared.buf[:size]
    
                if size < 8:
                    raise ValueError("WAN shared-memory frame is truncated")
                header_length = int.from_bytes(view[:8], "big")
                header_end = 8 + header_length
                if header_length <= 0 or header_end > size:
                    raise ValueError("WAN shared-memory header is invalid")
                multiple, frames = pickle.loads(view[8:header_end])
            retain_local = self._compact_learner_rows and self._can_retain_local_mapping()
            def decode_frame(frame):
                is_worker_payload, metadata, offset, length = frame
                frame_started = time.perf_counter()
                local_mapping = None
                verified_local = False
                numeric = scatter = False
                kind = None
                if isinstance(offset,tuple):
                    kind,offset = offset
                    if not is_worker_payload or kind not in ("numeric","scatter","extent"):
                        raise ValueError("Invalid numerical trajectory descriptor.")
                    numeric = True
                    scatter = kind=="scatter"
                if scatter:
                    from bees_wan_transport import LocalScatterFrame
                    fragment = LocalScatterFrame.from_descriptor(offset,length)
                    verified_local = True
                elif kind=="extent":
                    from bees_wan_transport import ReceivedExperienceExtent
                    fragment = ReceivedExperienceExtent.map_descriptor(offset,length)
                    verified_local = True
                elif isinstance(offset,str):
                    # This path is generated by the trusted broker, never
                    # supplied by the remote actor. Its retained memfd is
                    # immutable and remains open through our acknowledgment.
                    if not is_worker_payload or length<=0:
                        raise ValueError("Invalid local trajectory frame.")
                    fd=os.open(offset,os.O_RDONLY|os.O_CLOEXEC)
                    try:
                        if os.fstat(fd).st_size!=length:
                            raise ValueError("Local trajectory frame changed size.")
                        # A private mapping of the sealed memfd provides
                        # writable NumPy storage without eager copies.
                        verified_local = numeric or retain_local
                        local_mapping=mmap.mmap(
                            fd,length,access=mmap.ACCESS_COPY if verified_local else mmap.ACCESS_READ)
                    finally:
                        os.close(fd)
                    fragment=memoryview(local_mapping)
                else:
                    first = header_end + offset
                    last = first + length
                    if view is None or length <= 0 or offset < 0 or last > size:
                        raise ValueError("WAN shared-memory trajectory frame is invalid")
                    # The rare numeric allocation fallback must own its
                    # writable bytes before the reusable segment is released.
                    fragment = (memoryview(bytearray(view[first:last])) if numeric
                                else view[first:last])
                mapped = time.perf_counter()
                try:
                    if is_worker_payload:
                        from bees_wan_transport import decode_trajectory_frame
                        decoded = decode_trajectory_frame(
                            fragment, own_buffers=not verified_local and not numeric,
                            preserve_compact=self._compact_learner_rows,
                            verified_local=verified_local,borrow_local=numeric)
                    else:
                        decoded = pickle.loads(fragment)
                finally:
                    decoded_at = time.perf_counter()
                    if not scatter:
                        fragment.release()
                    if local_mapping is not None and not verified_local:
                        local_mapping.close()
                    # NumPy owns the exported mapping through its buffer
                    # references; release it naturally after the last use.
                    local_mapping = None
                if is_worker_payload:
                    # The broker already validated this exact serialized upload,
                    # and only retained policy-current batches for handoff.
                    metadata["trajectories"] = decoded["trajectories"]
                    decoded = metadata
                return decoded, frame_started, mapped, decoded_at
            # Decode independent admitted frames concurrently. Preserve
            # descriptor order and keep the parent mapping/token alive until
            # every task has finished, including on a decode failure.
            if draining and self._compact_learner_rows and len(frames)>1:
                from bees_runtime_capacity import PocaExecutor
                with PocaExecutor("ingress") as executor:
                    futures = [executor.submit(decode_frame, frame) for frame in frames]
                    decoded_frames = [future.result() for future in futures]
            else:
                decoded_frames = [decode_frame(frame) for frame in frames]
            restored = [item[0] for item in decoded_frames]
            mapping_seconds = self._covered_seconds(
                (item[1],item[2]) for item in decoded_frames)
            frame_decode_seconds = self._covered_seconds(
                (item[2],item[3]) for item in decoded_frames)
            frame_decode_worker_seconds = sum(item[3]-item[2] for item in decoded_frames)
            result = tuple(restored) if multiple else restored[0]
            completed = True
        finally:
            if view is not None:
                view.release()
            if mapping is not None:
                mapping.close()
            if shared is not None:
                shared.close()
            if draining and completed:
                self._drain_ack.token = token
            else:
                self._broker.release_shared_memory(token)

        finished = time.perf_counter()
        elapsed = finished - started
        if self._worker_diagnostics and method == "drain_to_shared_memory":
            metrics = self._drain_metrics
            metrics["calls"] += 1
            metrics["batches"] += int(descriptor["batches"])
            metrics["bytes"] += int(descriptor["bytes"])+int(descriptor.get("local_payload_bytes",0))
            metrics["rpc_seconds"] += rpc_elapsed
            metrics["serialize_seconds"] += float(descriptor["serialization_seconds"])
            metrics["decode_seconds"] += finished - decode_started
            metrics["frame_decode_seconds"] += frame_decode_seconds
            metrics["frame_decode_worker_seconds"] += frame_decode_worker_seconds
            metrics["mapping_seconds"] += mapping_seconds
            for key in ("queue_wait_seconds", "selection_seconds", "release_seconds"):
                metrics[key] += float(descriptor.get(key, 0.0))
            interval = finished - metrics["started"]
            if interval >= 30.0:
                log_category("wan-pipeline",
                    "[Bees WAN shared-memory drain] "
                    f"calls={metrics['calls']} batches={metrics['batches']} "
                    f"bytes={metrics['bytes']} "
                    f"rpc_s={metrics['rpc_seconds']:.3f} "
                    f"broker_serialize_s={metrics['serialize_seconds']:.3f} "
                    f"mapping_unpickle_release_s={metrics['decode_seconds']:.3f} "
                    f"frame_mapping_s={metrics['mapping_seconds']:.3f} "
                    f"frame_decode_s={metrics['frame_decode_seconds']:.3f} "
                    f"frame_decode_worker_s={metrics['frame_decode_worker_seconds']:.3f} "
                    f"broker_queue_wait_s={metrics['queue_wait_seconds']:.3f} "
                    f"broker_selection_s={metrics['selection_seconds']:.3f} "
                    f"broker_release_s={metrics['release_seconds']:.3f}",
                    flush=True,
                )
                self._drain_metrics = self._new_drain_metrics(finished)
        if self._worker_diagnostics and elapsed >= 0.5:
            log_category("wan-pipeline",
                f"[Bees WAN IPC] operation={method} seconds={elapsed:.3f} "
                f"serialize={descriptor['serialization_seconds']:.3f} "
                f"bytes={descriptor['bytes']} batches={descriptor['batches']}",
                flush=True,
            )
        return result

    def drain_current_batches(self, maximum: int, wait_seconds: float = 0.0) -> Any:
        return self._transfer("drain_to_shared_memory", maximum, wait_seconds)

    def next_consumable_batch(self, timeout_seconds: float) -> Any:
        return self._transfer("next_to_shared_memory", timeout_seconds)

    def close(self) -> None:
        try:
            self._broker.close()
        finally:
            self._manager.shutdown()
