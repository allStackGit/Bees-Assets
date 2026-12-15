"""WAN-friendly actor/learner transport for Bees ML-Agents 1.1.0 training.

The central ML-Agents process remains the sole PPO optimizer/checkpoint owner. Remote actor machines
run Unity and policy inference locally, assemble native ML-Agents ``Trajectory`` objects locally,
and upload only complete, policy-versioned trajectories through an authenticated loopback broker.
The broker is intended to be reached through SSH local forwarding; it never binds a public socket.

This deliberately preserves PPO's on-policy contract:

* every central policy change advances an immutable policy version and drops queued older batches;
* actors tag each batch with the exact policy-version map and control epoch used to generate it;
* the broker rejects stale batches instead of replaying them under a newer policy;
* actors discard partial local trajectories before switching policy versions;
* Exeter alone owns optimizer state, updates, checkpoints and candidate registration.

The existing direct gRPC distributed mode remains separate and unchanged. This module is an
alternative transport for high-latency/WAN workers.
"""

from __future__ import annotations

import hashlib
import hmac
import http.server
import ipaddress
import json
import os
import pickle
import queue
import secrets
import sys
import threading
import time
import urllib.parse
import zlib
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple


from bees_log_categories import log_category


EXPECTED_MLAGENTS_VERSION = "1.1.0"
WAN_ACTORS_FLAG = "--bees-wan-actors"
WAN_ENVS_PER_ACTOR_FLAG = "--bees-wan-envs-per-actor"
WAN_MIN_ACTORS_FLAG = "--bees-wan-min-actors"
WAN_BROKER_PORT_FLAG = "--bees-wan-broker-port"
WAN_AUTH_TOKEN_FILE_FLAG = "--bees-wan-auth-token-file"
WAN_MAX_QUEUED_BATCHES_FLAG = "--bees-wan-max-queued-batches"
WAN_PROTOCOL_VERSION = 1
DEFAULT_BROKER_PORT = 55051
DEFAULT_MIN_ACTORS = 1
DEFAULT_MAX_QUEUED_BATCHES = 32
MAX_COMPRESSED_PAYLOAD_BYTES = 512 * 1024 * 1024
# Bound compressed request bodies independently of the learner trajectory queue.
MAX_BUFFERED_UPLOAD_BODY_BYTES = 1024 * 1024 * 1024
MAX_DECOMPRESSED_PAYLOAD_BYTES = 1024 * 1024 * 1024
MIN_AUTH_TOKEN_CHARS = 32


def _send_http_response(
    handler: Any,
    *,
    status: int,
    content_type: str,
    body: bytes,
    headers: Optional[Mapping[str, str]] = None,
) -> None:
    """Send a broker response while treating peer disconnects as normal transport churn."""
    try:
        handler.send_response(status)
        handler.send_header("Content-Type", content_type)
        handler.send_header("Content-Length", str(len(body)))
        for key, value in (headers or {}).items():
            handler.send_header(key, value)
        handler.end_headers()
        if body:
            handler.wfile.write(body)
    except ConnectionError:
        # Remote actors may reconnect or cancel long-poll requests while a response is being
        # written. The request is already abandoned; do not turn normal peer disconnects into
        # noisy ThreadingHTTPServer tracebacks or learner failures.
        return


@dataclass(frozen=True)
class WanActorOptions:
    actor_count: int = 0
    envs_per_actor: int = 0
    min_actors: int = DEFAULT_MIN_ACTORS
    broker_port: int = DEFAULT_BROKER_PORT
    auth_token_file: Optional[str] = None
    max_queued_batches: int = DEFAULT_MAX_QUEUED_BATCHES

    @property
    def enabled(self) -> bool:
        return self.actor_count > 0

    @property
    def total_envs(self) -> int:
        return self.actor_count * self.envs_per_actor


def _read_value(argv: Sequence[str], index: int, flag: str) -> Tuple[Optional[str], int]:
    argument = argv[index]
    if argument == flag:
        if index + 1 >= len(argv) or argv[index + 1].startswith("--"):
            raise SystemExit(f"{flag} requires a value.")
        return argv[index + 1], index + 2
    prefix = flag + "="
    if argument.startswith(prefix):
        value = argument[len(prefix) :]
        if not value:
            raise SystemExit(f"{flag} requires a value.")
        return value, index + 1
    return None, index


def _positive_int(value: str, flag: str, *, maximum: Optional[int] = None) -> int:
    try:
        parsed = int(value)
    except ValueError as exc:
        raise SystemExit(f"{flag} requires a positive whole number; got {value!r}.") from exc
    if parsed <= 0 or (maximum is not None and parsed > maximum):
        suffix = f" up to {maximum}" if maximum is not None else ""
        raise SystemExit(f"{flag} requires a positive whole number{suffix}; got {value!r}.")
    return parsed


def extract_wan_actor_options(argv: Sequence[str]) -> Tuple[List[str], WanActorOptions]:
    """Strip Bees WAN options while leaving ordinary ML-Agents arguments untouched."""
    cleaned: List[str] = []
    values: Dict[str, Any] = {
        "actor_count": 0,
        "envs_per_actor": 0,
        "min_actors": DEFAULT_MIN_ACTORS,
        "broker_port": DEFAULT_BROKER_PORT,
        "auth_token_file": None,
        "max_queued_batches": DEFAULT_MAX_QUEUED_BATCHES,
    }
    seen = set()
    specs = (
        (WAN_ACTORS_FLAG, "actor_count", lambda value: _positive_int(value, WAN_ACTORS_FLAG)),
        (
            WAN_ENVS_PER_ACTOR_FLAG,
            "envs_per_actor",
            lambda value: _positive_int(value, WAN_ENVS_PER_ACTOR_FLAG),
        ),
        (
            WAN_MIN_ACTORS_FLAG,
            "min_actors",
            lambda value: _positive_int(value, WAN_MIN_ACTORS_FLAG),
        ),
        (
            WAN_BROKER_PORT_FLAG,
            "broker_port",
            lambda value: _positive_int(value, WAN_BROKER_PORT_FLAG, maximum=65535),
        ),
        (WAN_AUTH_TOKEN_FILE_FLAG, "auth_token_file", str),
        (
            WAN_MAX_QUEUED_BATCHES_FLAG,
            "max_queued_batches",
            lambda value: _positive_int(value, WAN_MAX_QUEUED_BATCHES_FLAG),
        ),
    )

    index = 0
    while index < len(argv):
        matched = False
        for flag, key, converter in specs:
            raw, next_index = _read_value(argv, index, flag)
            if raw is None:
                continue
            if flag in seen:
                raise SystemExit(f"{flag} may be specified only once.")
            seen.add(flag)
            values[key] = converter(raw)
            index = next_index
            matched = True
            break
        if matched:
            continue
        cleaned.append(argv[index])
        index += 1

    options = WanActorOptions(**values)
    if not options.enabled:
        if seen:
            raise SystemExit(
                f"{WAN_ACTORS_FLAG} is required when any other --bees-wan-* option is used."
            )
        return cleaned, options

    if options.envs_per_actor <= 0:
        raise SystemExit(f"{WAN_ENVS_PER_ACTOR_FLAG} is required when {WAN_ACTORS_FLAG} is enabled.")
    if not options.auth_token_file:
        raise SystemExit(f"{WAN_AUTH_TOKEN_FILE_FLAG} is required when {WAN_ACTORS_FLAG} is enabled.")
    if options.min_actors > options.actor_count:
        raise SystemExit(
            f"{WAN_MIN_ACTORS_FLAG}={options.min_actors} exceeds {WAN_ACTORS_FLAG}={options.actor_count}."
        )
    return cleaned, options


def actor_worker_ids(options: WanActorOptions, actor_id: int) -> Tuple[int, ...]:
    if not options.enabled:
        raise ValueError("WAN actor topology is disabled")
    if not isinstance(actor_id, int) or isinstance(actor_id, bool) or not 0 <= actor_id < options.actor_count:
        raise ValueError(f"actor_id must be in [0,{options.actor_count - 1}]")
    start = actor_id * options.envs_per_actor
    return tuple(range(start, start + options.envs_per_actor))


def load_auth_token(path: str | Path) -> str:
    source = Path(path).expanduser().resolve()
    try:
        token = source.read_text(encoding="utf-8").strip()
    except OSError as exc:
        raise ValueError(f"WAN actor authentication token file is unreadable: {source}: {exc}") from exc
    if len(token) < MIN_AUTH_TOKEN_CHARS or len(token) > 1024 or any(ch.isspace() for ch in token):
        raise ValueError(
            f"WAN actor authentication token must be {MIN_AUTH_TOKEN_CHARS}-1024 non-whitespace characters."
        )
    return token


def _compress_payload(raw: bytes) -> bytes:
    if len(raw) > MAX_DECOMPRESSED_PAYLOAD_BYTES:
        raise ValueError("WAN actor payload exceeds decompressed size limit")
    encoded = zlib.compress(raw, level=1)
    if len(encoded) > MAX_COMPRESSED_PAYLOAD_BYTES:
        raise ValueError("WAN actor payload exceeds compressed size limit")
    return encoded


def encode_payload(value: Any) -> bytes:
    return _compress_payload(pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL))


def encode_trajectory_upload(value: Any, *, allow_raw: bool) -> Tuple[bytes, bool]:
    raw = pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)
    # Keep the same HTTP body and buffered admission limit. If a large
    # local cohort does not fit, use the normal compressed wire format.
    if allow_raw and len(raw) <= MAX_COMPRESSED_PAYLOAD_BYTES:
        return raw, True
    return _compress_payload(raw), False


def decode_payload(data: bytes, *, return_serialized: bool = False,
                   preserve_compact: bool = False, admission_only: bool = False,
                   direct_storage=None) -> Any:
    if not isinstance(data, (bytes, bytearray)) or len(data) > MAX_COMPRESSED_PAYLOAD_BYTES:
        raise ValueError("WAN actor payload exceeds compressed size limit")
    decompressor = zlib.decompressobj()
    try:
        raw = decompressor.decompress(data, MAX_DECOMPRESSED_PAYLOAD_BYTES + 1)
    except zlib.error as exc:
        raise ValueError("Invalid compressed WAN actor payload") from exc
    if len(raw) > MAX_DECOMPRESSED_PAYLOAD_BYTES or decompressor.unconsumed_tail:
        raise ValueError("WAN actor payload exceeds decompressed size limit")
    if not decompressor.eof or decompressor.unused_data:
        raise ValueError("Truncated or trailing compressed WAN actor payload")
    if return_serialized:
        from bees_wan_transport import decode_trajectory_frame
        if direct_storage is not None:
            raw = direct_storage(raw)
        return decode_trajectory_frame(raw, preserve_compact=preserve_compact,
                                       admission_only=admission_only,
                                       borrow_local=direct_storage is not None), raw
    return pickle.loads(raw)


def _behavior_spec_signature(spec: Any) -> Tuple[Any, ...]:
    observations = []
    for observation in spec.observation_specs:
        observations.append(
            (
                tuple(int(value) for value in observation.shape),
                tuple(int(value) for value in getattr(observation, "dimension_property", ())),
                str(getattr(observation, "observation_type", "")),
            )
        )
    action_spec = spec.action_spec
    return (
        tuple(observations),
        int(action_spec.continuous_size),
        tuple(int(value) for value in action_spec.discrete_branches),
    )


def _policy_wire_payload(policy: Any) -> Mapping[str, Any]:
    """Produce a portable inference snapshot without serializing optimizer/checkpoint ownership."""
    from mlagents.trainers.policy.torch_policy import TorchPolicy

    if isinstance(policy, TorchPolicy):
        # Policy snapshots cross machine/device boundaries. Never pickle CUDA-resident tensors:
        # CPU rollout actors must be able to load a central CUDA learner snapshot directly.
        raw_weights = policy.get_weights()
        weights = {
            name: value.detach().cpu() if hasattr(value, "detach") else value
            for name, value in raw_weights.items()
        }
        return {
            "kind": "torch",
            "weights": weights,
            "step": int(policy.get_current_step()),
        }

    engine = getattr(policy, "_engine", None)
    model_path = getattr(engine, "path", None)
    if model_path is not None:
        source = Path(model_path)
        if source.is_file():
            model_bytes = source.read_bytes()
            provider = None
            session = getattr(engine, "session", None)
            if session is not None:
                try:
                    providers = session.get_providers()
                    if providers:
                        provider = str(providers[0])
                except Exception:
                    provider = None
            return {
                "kind": "frozen_onnx",
                "model_bytes": model_bytes,
                "model_sha256": hashlib.sha256(model_bytes).hexdigest(),
                "provider": provider,
            }

    raise RuntimeError(
        "WAN actor mode encountered an unsupported policy type "
        f"{type(policy).__module__}.{type(policy).__qualname__}; refusing to generate unverified actions."
    )


def _policy_identity_digest(wire: Mapping[str, Any]) -> str:
    """Hash inference semantics, not Python pickle bookkeeping, for policy versioning."""
    kind = wire.get("kind")
    digest = hashlib.sha256(str(kind).encode("utf-8"))
    if kind == "frozen_onnx":
        model_hash = wire.get("model_sha256")
        if not isinstance(model_hash, str):
            raise RuntimeError("Frozen ONNX policy is missing its model SHA-256")
        digest.update(model_hash.encode("ascii"))
        digest.update(str(wire.get("provider") or "").encode("utf-8"))
        return digest.hexdigest()
    if kind != "torch":
        raise RuntimeError(f"Unsupported policy wire kind {kind!r}")
    weights = wire.get("weights")
    if not isinstance(weights, Mapping):
        raise RuntimeError("Torch policy snapshot is missing its state dictionary")
    for name in sorted(weights):
        value = weights[name]
        digest.update(str(name).encode("utf-8"))
        if hasattr(value, "detach"):
            array = value.detach().cpu().contiguous().numpy()
            digest.update(str(array.dtype).encode("ascii"))
            digest.update(repr(tuple(array.shape)).encode("ascii"))
            digest.update(array.tobytes(order="C"))
        else:
            digest.update(pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL))
    return digest.hexdigest()


@dataclass(frozen=True)
class _PolicySnapshot:
    version: int
    digest: str
    encoded: bytes


class WanActorBroker:
    """Authenticated loopback broker shared by one central trainer process."""

    def __init__(self, options: WanActorOptions, run_options: Any, auth_token: str):
        self.options = options
        self.run_options = run_options
        self.auth_token = auth_token
        self.session_id = secrets.token_hex(24)
        self._condition = threading.Condition()
        self._closed = False
        self._registrations: Dict[int, Mapping[str, Any]] = {}
        self._policy_snapshots: Dict[str, _PolicySnapshot] = {}
        self._policy_identities: Dict[str, str] = {}
        self._policy_epoch = 0
        self._control_epoch = 0
        self._control_record: Mapping[str, Any] = {
            "epoch": 0,
            "kind": "none",
            "config": None,
        }
        self._trajectory_batches: queue.Queue = queue.Queue(maxsize=options.max_queued_batches)
        # Only decoding holds these permits; WAN body transfer must not.
        # Keep CPU-intensive decompression bounded independently of buffered bytes.
        from bees_runtime_capacity import cpu_and_memory
        cpus, memory = cpu_and_memory()
        # The decoder also validates complete expanded trajectories. Size
        # the pool from the leased CPU capacity and worst-case decoded body
        # memory, not from the number of host logical processors.
        memory_slots = max(1, memory // (3 * MAX_DECOMPRESSED_PAYLOAD_BYTES)) if memory is not None else 1
        self._upload_decoder_capacity = max(1, min(cpus // 2, memory_slots, options.actor_count or 1))
        self._upload_decode_slots = threading.BoundedSemaphore(self._upload_decoder_capacity)
        self._upload_buffered_body_bytes = 0
        self._upload_decoder_waits_total = 0
        self._upload_rejections = {
            "broker_queue": 0,
            "pending_experiences": 0,
            "body_budget": 0,
            "broker_closed": 0,
        }
        self._cohort_blocked_actors = set()
        self._server: Optional[http.server.ThreadingHTTPServer] = None
        self._server_thread: Optional[threading.Thread] = None
        self._server_started_once = False
        self._tailnet_server = None
        self._tailnet_thread = None
        self._tailnet_host = os.environ.get('BEES_WAN_TAILNET_BIND') or None
        if self._tailnet_host is not None:
            address = ipaddress.ip_address(self._tailnet_host)
            if str(address) != self._tailnet_host or address not in ipaddress.ip_network('100.64.0.0/10'):
                raise ValueError('Bees broker may bind only a literal private tailnet IPv4 address.')

    def observe_upload_rejection(self, reason: str) -> None:
        with self._condition:
            self._upload_rejections[reason] += 1

    def observe_upload_decoder_wait(self) -> None:
        with self._condition:
            self._upload_decoder_waits_total += 1

    def upload_admission_snapshot(self) -> Dict[str, int]:
        with self._condition:
            return {
                "upload_rejected_queue_full_total": self._upload_rejections["broker_queue"],
                "upload_rejected_pending_full_total": self._upload_rejections["pending_experiences"],
                "upload_rejected_body_budget_total": self._upload_rejections["body_budget"],
                "upload_rejected_closed_total": self._upload_rejections["broker_closed"],
                "upload_decoder_waits_total": self._upload_decoder_waits_total,
                "upload_decoder_capacity": self._upload_decoder_capacity,
                "upload_buffered_body_bytes": self._upload_buffered_body_bytes,
                "upload_buffered_body_limit_bytes": MAX_BUFFERED_UPLOAD_BODY_BYTES,
            }

    def reserve_upload_body(self, length: int) -> bool:
        # Reserve Content-Length before receiving it. Slow WAN senders do not
        # occupy decoder slots, and compressed request memory remains bounded.
        deadline = time.monotonic() + 2.0
        with self._condition:
            while not self._closed and (
                self._upload_buffered_body_bytes + length > MAX_BUFFERED_UPLOAD_BODY_BYTES
            ):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._condition.wait(remaining)
            if self._closed:
                return False
            self._upload_buffered_body_bytes += length
            return True

    def release_upload_body(self, length: int, *, retained_bytes: int = 0) -> None:
        with self._condition:
            self._upload_buffered_body_bytes -= length
            self._condition.notify_all()

    def session_payload(self) -> Mapping[str, Any]:
        return {
            "protocol_version": WAN_PROTOCOL_VERSION,
            "raw_trajectory_upload": True,
            "mlagents_version": EXPECTED_MLAGENTS_VERSION,
            "session_id": self.session_id,
            "actor_count": self.options.actor_count,
            "envs_per_actor": self.options.envs_per_actor,
            "min_actors": self.options.min_actors,
            "run_id": str(self.run_options.checkpoint_settings.run_id),
            "run_options": self.run_options,
        }

    def _expected_behaviors_locked(self) -> set[str]:
        if not self._registrations:
            return set()
        first = next(iter(self._registrations.values()))
        return set(first["behavior_specs"])

    def _policy_versions_locked(self) -> Dict[str, int]:
        versions = {name: snapshot.version for name, snapshot in self._policy_snapshots.items()}
        expected = self._expected_behaviors_locked()
        # During initial trainer creation policies are published one behavior at a time. Never tell
        # actors that a partial policy set is usable; otherwise an unpublished team could run random
        # initialization for a few decisions.
        if expected and set(versions) != expected:
            return {}
        return versions

    @property
    def policy_versions(self) -> Dict[str, int]:
        with self._condition:
            return self._policy_versions_locked()

    @property
    def control_epoch(self) -> int:
        with self._condition:
            return self._control_epoch

    def start(self) -> None:
        if self._listeners_alive():
            return
        self._close_listeners()
        broker = self

        class Handler(http.server.BaseHTTPRequestHandler):
            server_version = "BeesWanActor/1"
            # Every response is framed with Content-Length, so the dedicated
            # actor upload connection can remain open across trajectory batches.
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True
            timeout = 120

            def setup(self):
                self._upload_credit = None
                super().setup()

            def _release_upload_credit(self):
                credit,self._upload_credit = self._upload_credit,None
                if credit is not None:
                    broker.release_upload_body(credit[1])
                    try:
                        self.connection.settimeout(credit[3])
                    except OSError:
                        pass

            def _consume_upload_credit(self,steps,reservation):
                credit = self._upload_credit
                if credit is None:
                    return False
                if credit[:2] != (steps,reservation) or time.monotonic()>credit[2]:
                    self._release_upload_credit()
                    return False
                self.connection.settimeout(credit[3])
                self._upload_credit = None
                return True

            def finish(self):
                try:
                    self._release_upload_credit()
                finally:
                    super().finish()

            def log_message(self, _format: str, *_args: Any) -> None:
                return

            def _authorized(self) -> bool:
                supplied = self.headers.get("Authorization", "")
                expected = "Bearer " + broker.auth_token
                return hmac.compare_digest(supplied, expected)

            def _error(
                self, status: int, code: str, message: str, *, close: bool = False
            ) -> None:
                body = json.dumps({"error": code, "message": message}).encode("utf-8")
                if close:
                    # Reject before reading a potentially huge request body. The
                    # unread bytes must not be parsed as a subsequent HTTP request.
                    self.close_connection = True
                _send_http_response(
                    self,
                    status=status,
                    content_type="application/json",
                    body=body,
                    headers={"Connection": "close"} if close else None,
                )

            def _binary(
                self,
                body: bytes,
                *,
                status: int = 200,
                headers: Optional[Mapping[str, str]] = None,
            ) -> None:
                _send_http_response(
                    self,
                    status=status,
                    content_type="application/octet-stream",
                    body=body,
                    headers=headers,
                )

            def _json(
                self, value: Mapping[str, Any], *, status: int = 200,
                headers: Optional[Mapping[str, str]] = None,
            ) -> None:
                body = json.dumps(value, sort_keys=True).encode("utf-8")
                _send_http_response(
                    self,
                    status=status,
                    content_type="application/json",
                    body=body,
                    headers=headers,
                )

            def _session_guard(self, query: Mapping[str, List[str]]) -> bool:
                session = query.get("session", [""])[0]
                if session != broker.session_id:
                    self._error(409, "session-changed", "WAN actor trainer session changed.")
                    return False
                return True

            def _payload_length(self) -> int:
                try:
                    length = int(self.headers.get("Content-Length", "0"))
                except ValueError as exc:
                    raise ValueError("invalid Content-Length") from exc
                if length <= 0 or length > MAX_COMPRESSED_PAYLOAD_BYTES:
                    raise ValueError("payload length is outside WAN actor bounds")
                return length

            def _read_into(self, destination, timings=None):
                started = time.perf_counter()
                view = memoryview(destination)
                offset = 0
                while offset < len(view):
                    received = self.rfile.readinto(view[offset:])
                    if not received:
                        raise ValueError("request body ended before Content-Length")
                    offset += received
                if timings is not None:
                    timings["body_read"] = time.perf_counter()-started
                return destination

            def _read_body(self, length: int, timings: Optional[Dict[str, float]] = None) -> bytes:
                read_started = time.perf_counter() if timings is not None else 0.0
                data = self.rfile.read(length)
                if timings is not None:
                    timings["body_read"] = time.perf_counter() - read_started
                if len(data) != length:
                    raise ValueError("request body ended before Content-Length")
                return data

            def _decode_body(
                self, data: bytes, timings: Optional[Dict[str, float]] = None,
                *, return_serialized: bool = False, raw_trajectory: bool = False,
                owned_direct: bool = False, decompress_seconds: float = 0.0,
            ) -> Any:
                # Numerical frames and the legacy pickle fallback share
                # authentication, bounded Content-Length and decoder admission.
                decode_started = time.perf_counter()
                compact_admission = (return_serialized
                    and getattr(broker, "preserve_compact_admission", False)
                    and getattr(broker, "threaded_mode", False))
                direct = compact_admission and getattr(broker,"numeric_ingress",getattr(broker,"retain_decoded_trajectories",False))
                storage = broker.store_direct_experience if direct else None
                admission_only = compact_admission and not getattr(broker,"retain_decoded_trajectories",False)
                if raw_trajectory:
                    from bees_wan_transport import decode_trajectory_frame
                    if storage is not None and not owned_direct:
                        data = storage(data)
                    value = decode_trajectory_frame(
                        data, preserve_compact=compact_admission,
                        admission_only=admission_only,borrow_local=direct)
                    payload = (value, data) if return_serialized else value
                else:
                    payload = decode_payload(data, return_serialized=return_serialized,
                                             preserve_compact=compact_admission,
                                             admission_only=admission_only,
                                             direct_storage=storage)
                if direct:
                    broker.observe_direct_ingress(time.perf_counter()-decode_started+decompress_seconds,local=False)
                if timings is not None:
                    timings["decode"] = time.perf_counter() - decode_started
                return payload

            def _read_payload(self, timings: Optional[Dict[str, float]] = None) -> Any:
                return self._decode_body(
                    self._read_body(self._payload_length(), timings), timings
                )

            def do_GET(self) -> None:
                self._release_upload_credit()
                if not self._authorized():
                    self._error(401, "unauthorized", "WAN actor authentication failed.")
                    return
                parsed = urllib.parse.urlparse(self.path)
                query = urllib.parse.parse_qs(parsed.query)
                try:
                    if parsed.path == "/session":
                        self._binary(encode_payload(broker.session_payload()))
                        return
                    if not self._session_guard(query):
                        return
                    if parsed.path == "/upload-ready":
                        steps = int(query.get("steps", ["0"])[0])
                        if not 0 <= steps <= 100000000:
                            raise ValueError("Invalid requested experience count.")
                        wait_seconds = min(2.0, max(0.0, float(query.get("wait", ["0"])[0])))
                        body_bytes = int(query.get("bytes", ["0"])[0])
                        if not 0 <= body_bytes <= MAX_COMPRESSED_PAYLOAD_BYTES:
                            raise ValueError("Invalid requested upload size.")
                        credit = query.get("credit",["0"])[0]=="1"
                        decoded_bytes = int(query.get("decoded_bytes",["0"])[0])
                        if not 0<=decoded_bytes<=MAX_DECOMPRESSED_PAYLOAD_BYTES or (
                                credit and (not body_bytes or not getattr(broker,"numeric_ingress",getattr(broker,"retain_decoded_trajectories",False)))):
                            raise ValueError("Invalid upload credit request.")
                        reservation = body_bytes+decoded_bytes
                        rejection = broker.wait_upload_admission(steps, wait_seconds, reservation)
                        if rejection is None and credit:
                            if broker.reserve_upload_body(reservation):
                                # One exact credit belongs to this persistent
                                # lane, consumed by its next POST or released
                                # on idle timeout, disconnect or another GET.
                                self._upload_credit = (steps,reservation,time.monotonic()+10,
                                                       self.connection.gettimeout())
                                self.connection.settimeout(10)
                            else:
                                rejection = "body_budget"
                        if rejection is not None:
                            self._error(429, "backpressure", f"Broker upload admission: {rejection}.")
                        else:
                            self._binary(b"", status=204,
                                         headers={"X-Bees-Upload-Credit":"1"} if credit else None)
                        return
                    if parsed.path == "/state":
                        policy_epoch = int(query.get("policy_epoch", ["-1"])[0])
                        control_epoch = int(query.get("control_epoch", ["-1"])[0])
                        wait_seconds = min(30.0, max(0.0, float(query.get("wait", ["0"])[0])))
                        state = broker.wait_state(policy_epoch, control_epoch, wait_seconds)
                        self._json(state)
                        return
                    if parsed.path == "/policy":
                        behavior = query.get("behavior", [""])[0]
                        version = int(query.get("version", ["-1"])[0])
                        snapshot = broker.policy_snapshot(behavior)
                        if snapshot is None:
                            self._error(425, "policy-not-ready", "Central policy is not available yet.")
                            return
                        if version == snapshot.version:
                            self._binary(b"", status=204)
                            return
                        self._binary(
                            snapshot.encoded,
                            headers={
                                "X-Bees-Policy-Version": str(snapshot.version),
                                "X-Bees-Policy-Sha256": snapshot.digest,
                            },
                        )
                        return
                    if parsed.path == "/control":
                        epoch = int(query.get("epoch", ["-1"])[0])
                        record = broker.control_record()
                        if epoch == int(record["epoch"]):
                            self._binary(b"", status=204)
                        else:
                            self._binary(encode_payload(record))
                        return
                    self._error(404, "not-found", "Unknown WAN actor endpoint.")
                except (ValueError, RuntimeError) as exc:
                    self._error(400, "invalid-request", str(exc))

            def do_POST(self) -> None:
                request_started = time.perf_counter()
                if not self._authorized():
                    self._release_upload_credit()
                    self._error(401, "unauthorized", "WAN actor authentication failed.",close=True)
                    return
                parsed = urllib.parse.urlparse(self.path)
                if parsed.path!="/trajectories":
                    self._release_upload_credit()
                timings = (
                    {} if parsed.path == "/trajectories"
                    and self.headers.get("X-Bees-Upload-Diagnostics") == "1"
                    else None
                )
                body_reservation = 0
                body_consumed = False
                decoder_reserved = False
                decode_admission = None
                try:
                    if parsed.path == "/trajectories":
                        incoming_steps = int(self.headers.get("X-Bees-Trajectory-Steps", "0"))
                        if not 0 <= incoming_steps <= 100000000:
                            raise ValueError("Invalid incoming experience count.")
                        body_length = self._payload_length()
                        encoding = self.headers.get("X-Bees-Trajectory-Encoding","zlib")
                        raw_size = int(self.headers.get("X-Bees-Trajectory-Raw-Bytes","0"))
                        direct = bool(getattr(broker,"numeric_ingress",getattr(broker,"retain_decoded_trajectories",False)))
                        if encoding not in ("raw","zlib"):
                            from bees_wan_transport import available_trajectory_codecs
                            if not direct or encoding not in available_trajectory_codecs() or not raw_size:
                                self.close_connection = True
                                raise ValueError("Unknown trajectory upload encoding")
                        if raw_size and (not direct or not 0<raw_size<=MAX_DECOMPRESSED_PAYLOAD_BYTES
                                         or encoding=="raw" and raw_size!=body_length):
                            self.close_connection = True
                            raise ValueError("Invalid reserved experience size.")
                        reservation = body_length + (raw_size if encoding!="raw" else 0)
                        # Healthy lanes keep the single-RTT upload. Under
                        # pressure, consume the already-reserved exact credit
                        # rather than racing every other sender for memory.
                        if not self._consume_upload_credit(incoming_steps,reservation):
                            rejection = broker.wait_upload_admission(
                                incoming_steps,
                                2.0 if incoming_steps and getattr(broker,"threaded_mode",False) else 0.0,
                                reservation)
                            if rejection is not None:
                                broker.observe_upload_rejection(rejection)
                                self._error(429, "backpressure", f"Broker upload admission: {rejection}.", close=True)
                                return
                            if not broker.reserve_upload_body(reservation):
                                broker.observe_upload_rejection("body_budget")
                                self._error(429, "backpressure", "Broker upload body memory is full.", close=True)
                                return
                        body_reservation = reservation
                        owned_direct = encoding=="raw" and direct
                        compressed = (self._read_into(broker.allocate_direct_experience(body_length),timings)
                                      if owned_direct else self._read_body(body_length,timings))
                        body_consumed = True
                        # A fully arrived body already owns a bounded byte
                        # reservation. Briefly retain those bytes when
                        # experience capacity changes during arrival, instead
                        # of forcing the actor to transmit them again.
                        # Never hold a decoder while awaiting queue capacity.
                        deadline = time.monotonic() + (
                            2.0 if incoming_steps and getattr(broker,"threaded_mode",False) else 0.0)
                        while True:
                            rejection = broker.wait_upload_admission(
                                incoming_steps,max(0.0,deadline-time.monotonic()))
                            if rejection is not None:
                                break
                            decoder_reserved = broker._upload_decode_slots.acquire(blocking=False)
                            if not decoder_reserved:
                                broker.observe_upload_decoder_wait()
                                broker._upload_decode_slots.acquire()
                                decoder_reserved = True
                            decode_admission, rejection = broker.reserve_decode_admission(incoming_steps)
                            if rejection is None:
                                break
                            broker._upload_decode_slots.release()
                            decoder_reserved = False
                            if time.monotonic()>=deadline:
                                break
                        if rejection is not None:
                            broker.observe_upload_rejection(rejection)
                            self._error(429, "backpressure", f"Broker upload admission: {rejection}.")
                            return
                        # Keep both reservations until validation/admission finishes.
                        # Releasing a decoder immediately after unpickling permits
                        # arbitrarily many expanded Python graphs to wait for the
                        # broker lock while new HTTP bodies consume more memory.
                        decompress_seconds = 0.0
                        if raw_size and encoding!="raw":
                            from bees_wan_transport import decompress_trajectory_into
                            decompress_started = time.perf_counter()
                            destination = broker.allocate_direct_experience(raw_size)
                            decompress_trajectory_into(compressed,encoding,destination)
                            compressed = destination
                            del destination
                            owned_direct = True
                            decompress_seconds = time.perf_counter()-decompress_started
                        payload, serialized_payload = self._decode_body(
                            compressed, timings, return_serialized=True,
                            raw_trajectory=encoding == "raw" or owned_direct,owned_direct=owned_direct,
                            decompress_seconds=decompress_seconds,
                        )
                        if timings is not None:
                            timings["decode"] += decompress_seconds
                        del compressed
                    else:
                        payload = self._read_payload(timings)
                        body_consumed = True
                    if not isinstance(payload, Mapping):
                        raise ValueError("WAN actor request payload must be a mapping")
                    if payload.get("session_id") != broker.session_id:
                        self._error(409, "session-changed", "WAN actor trainer session changed.")
                        return
                    if parsed.path == "/claim":
                        claim_actor = getattr(broker, "claim_actor", None)
                        if claim_actor is None:
                            self._error(404, "not-found", "Dynamic actor allocation is not enabled.")
                            return
                        actor_id = claim_actor(payload)
                        self._json({"status": "claimed", "actor_id": actor_id})
                        return
                    if parsed.path == "/retire":
                        retire = getattr(broker, "retire_actor", None)
                        if retire is None:
                            self._error(404, "not-found", "Explicit actor retirement is not enabled.")
                            return
                        self._json({"retired": retire(payload)})
                        return
                    if parsed.path == "/capacity-trial":
                        operation = getattr(broker, "capacity_trial", None)
                        if operation is None:
                            self._error(404, "not-found", "Capacity tuning is not enabled.")
                            return
                        self._json({"granted": operation(payload)})
                        return
                    if parsed.path == "/register":
                        broker.register_actor(payload)
                        self._json({"status": "registered"})
                        return
                    if parsed.path == "/trajectories":
                        submit_started = time.perf_counter() if timings is not None else 0.0
                        accepted = broker.submit_trajectory_batch(
                            payload, timings=timings,
                            serialized_payload=serialized_payload,
                            decode_admission=decode_admission,
                        )
                        # Accepted trajectories now own their storage. Drop
                        # this request's temporary reservation and decoder
                        # before writing the response or testing the next
                        # upload's headroom. Otherwise the pressure hint
                        # counts the just-accepted reservation twice.
                        retained_bytes = len(serialized_payload) if serialized_payload is not None else 0
                        del payload,serialized_payload
                        if decode_admission is not None:
                            broker.release_decode_admission(decode_admission)
                            decode_admission = None
                        if decoder_reserved:
                            broker._upload_decode_slots.release()
                            decoder_reserved = False
                        if body_reservation:
                            broker.release_upload_body(body_reservation,retained_bytes=retained_bytes)
                            body_reservation = 0
                        if timings is None:
                            self._json({"status": "accepted", "trajectories": accepted})
                        else:
                            timings["submit"] = time.perf_counter() - submit_started
                            self._json(
                                {"status": "accepted", "trajectories": accepted},
                                headers={
                                    "X-Bees-Upload-Body-Read-Ms": f"{timings['body_read'] * 1000:.3f}",
                                    "X-Bees-Upload-Decode-Ms": f"{timings['decode'] * 1000:.3f}",
                                    "X-Bees-Upload-Submit-Ms": f"{timings['submit'] * 1000:.3f}",
                                    "X-Bees-Upload-Queue-Ms": f"{timings['queue'] * 1000:.3f}",
                                    "X-Bees-Upload-Server-Ms": f"{(time.perf_counter()-request_started)*1000:.3f}",
                                    "X-Bees-Upload-Pressure": "1" if broker.wait_upload_admission(
                                        incoming_steps,0.0,reservation) is not None else "0",
                                },
                            )
                        return
                    if parsed.path == "/reset-ack":
                        broker.acknowledge_reset(payload)
                        self._json({"status": "acknowledged"})
                        return
                    self._error(404, "not-found", "Unknown WAN actor endpoint.")
                except ActorClaimRequiredError as exc:
                    self._error(409, "actor-claim-required", str(exc))
                except StaleActorStateError as exc:
                    self._error(409, "stale-actor-state", str(exc))
                except queue.Full:
                    self._error(429, "backpressure", "Central learner trajectory queue is full.")
                except (ValueError, RuntimeError) as exc:
                    self._error(400, "invalid-request", str(exc),close=not body_consumed)
                finally:
                    self._release_upload_credit()
                    if decode_admission is not None:
                        broker.release_decode_admission(decode_admission)
                    if decoder_reserved:
                        broker._upload_decode_slots.release()
                    if body_reservation:
                        broker.release_upload_body(body_reservation)
        class Server(http.server.ThreadingHTTPServer):
            daemon_threads = True
            allow_reuse_address = True

        # Same authenticated Handler, queue and policy state on both sockets.
        # Bind before starting either thread so a failed tailnet bind cannot
        # silently leave a supposedly distributed learner running locally.
        try:
            self._server = Server(("127.0.0.1", self.options.broker_port), Handler)
            if self._tailnet_host:
                self._tailnet_server = Server((self._tailnet_host, self.options.broker_port), Handler)
            self._server_thread = threading.Thread(
                target=self._server.serve_forever, name="bees-wan-actor-broker", daemon=True)
            self._server_thread.start()
            if self._tailnet_server is not None:
                self._tailnet_thread = threading.Thread(
                    target=self._tailnet_server.serve_forever, name="bees-wan-tailnet-broker", daemon=True)
                self._tailnet_thread.start()
        except BaseException:
            self._close_listeners()
            raise
        self._server_started_once = True
        log_category("wan-other",
            f"[Bees WAN] authenticated broker on 127.0.0.1"
            f"{' and ' + self._tailnet_host if self._tailnet_host else ''}:{self.options.broker_port}")

    def _listeners_alive(self):
        return (self._server is not None and self._server_thread is not None
                and self._server_thread.is_alive() and
                (not self._tailnet_host or (self._tailnet_server is not None
                 and self._tailnet_thread is not None and self._tailnet_thread.is_alive())))

    def _close_listeners(self):
        for server, thread in ((self._server, self._server_thread),
                               (self._tailnet_server, self._tailnet_thread)):
            if server is not None:
                if thread is not None and thread.is_alive():
                    server.shutdown()
                    thread.join(timeout=5.0)
                server.server_close()
        self._server = self._server_thread = None
        self._tailnet_server = self._tailnet_thread = None

    def ensure_server_alive(self) -> None:
        if self._closed:
            raise RuntimeError("WAN actor broker is closed")
        # Direct broker/unit use may intentionally never bind the HTTP endpoint. Only heal
        # a server that this broker instance previously started.
        if not self._server_started_once:
            return
        if self._listeners_alive():
            return
        print(
            "[Bees WAN] broker server thread stopped unexpectedly; restarting authenticated broker listeners.",
            file=sys.stderr,
            flush=True,
        )
        self.start()

    def close(self) -> None:
        with self._condition:
            self._closed = True
            self._condition.notify_all()
        self._close_listeners()

    def _validate_actor_id(self, value: Any) -> int:
        if not isinstance(value, int) or isinstance(value, bool) or not 0 <= value < self.options.actor_count:
            raise ValueError(f"actor_id must be in [0,{self.options.actor_count - 1}]")
        return value

    def register_actor(self, payload: Mapping[str, Any]) -> None:
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        control_epoch = payload.get("control_epoch")
        if control_epoch != self.control_epoch:
            raise StaleActorStateError(
                f"actor control epoch {control_epoch!r} != central epoch {self.control_epoch}"
            )
        behavior_specs = payload.get("behavior_specs")
        if not isinstance(behavior_specs, Mapping) or not behavior_specs:
            raise ValueError("actor registration requires non-empty behavior_specs")
        signatures = {str(name): _behavior_spec_signature(spec) for name, spec in behavior_specs.items()}

        with self._condition:
            if self._registrations:
                reference = next(iter(self._registrations.values()))["signatures"]
                if signatures != reference:
                    raise ValueError("actor behavior specifications differ from already registered workers")
            self._registrations[actor_id] = {
                "behavior_specs": dict(behavior_specs),
                "signatures": signatures,
                "registered_at": time.monotonic(),
            }
            self._condition.notify_all()

    def wait_for_minimum_registrations(self, timeout_seconds: float) -> None:
        self.ensure_server_alive()
        deadline = time.monotonic() + timeout_seconds
        with self._condition:
            while len(self._registrations) < self.options.min_actors and not self._closed:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        f"WAN actor startup timed out with {len(self._registrations)}/"
                        f"{self.options.min_actors} required actors registered."
                    )
                self._condition.wait(min(remaining, 1.0))
            if self._closed:
                raise RuntimeError("WAN actor broker closed while waiting for registrations")

    def merged_behavior_specs(self) -> Mapping[str, Any]:
        with self._condition:
            if not self._registrations:
                raise RuntimeError("No WAN actors are registered")
            first = next(iter(self._registrations.values()))
            return dict(first["behavior_specs"])

    def registered_actor_ids(self) -> Tuple[int, ...]:
        with self._condition:
            return tuple(sorted(self._registrations))

    def publish_policy(self, behavior_name: str, policy: Any) -> int:
        wire = dict(_policy_wire_payload(policy))
        return self.publish_policy_wire(
            behavior_name, encode_payload(wire), _policy_identity_digest(wire)
        )

    def publish_policy_wire(self, behavior_name: str, encoded: bytes, identity: str) -> int:
        """Publish a pre-encoded policy when the trainer lives in another process."""
        self.ensure_server_alive()
        transport_digest = hashlib.sha256(encoded).hexdigest()
        with self._condition:
            previous = self._policy_snapshots.get(behavior_name)
            if previous is not None and self._policy_identities.get(behavior_name) == identity:
                return previous.version
            version = 1 if previous is None else previous.version + 1
            self._policy_snapshots[behavior_name] = _PolicySnapshot(
                version,
                transport_digest,
                encoded,
            )
            self._policy_identities[behavior_name] = identity
            self._policy_epoch += 1
            self._discard_queued_batches_locked()
            self._condition.notify_all()
            return version

    def policy_snapshot(self, behavior_name: str) -> Optional[_PolicySnapshot]:
        with self._condition:
            return self._policy_snapshots.get(behavior_name)

    def _discard_queued_batches_locked(self) -> None:
        self._cohort_blocked_actors.clear()
        while True:
            try:
                self._trajectory_batches.get_nowait()
            except queue.Empty:
                return

    def initialize_control(self, config: Any) -> int:
        with self._condition:
            if self._control_epoch != 0:
                return self._control_epoch
            self._control_epoch = 1
            self._control_record = {"epoch": 1, "kind": "reset", "config": config}
            self._condition.notify_all()
            return self._control_epoch

    def request_reset(self, config: Any) -> int:
        with self._condition:
            self._control_epoch += 1
            self._control_record = {
                "epoch": self._control_epoch,
                "kind": "reset",
                "config": config,
            }
            self._discard_queued_batches_locked()
            self._condition.notify_all()
            return self._control_epoch

    def request_parameters(self, config: Any) -> int:
        with self._condition:
            self._control_epoch += 1
            self._control_record = {
                "epoch": self._control_epoch,
                "kind": "parameters",
                "config": config,
            }
            self._discard_queued_batches_locked()
            self._condition.notify_all()
            return self._control_epoch

    def control_record(self) -> Mapping[str, Any]:
        with self._condition:
            return dict(self._control_record)

    def wait_state(self, policy_epoch: int, control_epoch: int, wait_seconds: float) -> Mapping[str, Any]:
        self.ensure_server_alive()
        deadline = time.monotonic() + wait_seconds
        with self._condition:
            while (
                not self._closed
                and policy_epoch == self._policy_epoch
                and control_epoch == self._control_epoch
                and wait_seconds > 0
            ):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._condition.wait(remaining)
            return {
                "session_id": self.session_id,
                "policy_epoch": self._policy_epoch,
                "control_epoch": self._control_epoch,
                "policy_versions": self._policy_versions_locked(),
                "registered_actors": sorted(self._registrations),
            }

    def acknowledge_reset(self, payload: Mapping[str, Any]) -> None:
        self._validate_actor_id(payload.get("actor_id"))
        if payload.get("control_epoch") != self.control_epoch:
            raise StaleActorStateError("reset acknowledgement is for a stale control epoch")
        # The current implementation does not block the learner on every actor acknowledgement.
        # Exact control epochs on trajectory uploads ensure stale actors cannot contribute until reset.

    def _validate_policy_versions(self, supplied: Any) -> None:
        expected = self.policy_versions
        if not expected:
            raise StaleActorStateError("central policy is not ready")
        if not isinstance(supplied, Mapping):
            raise StaleActorStateError("trajectory batch is missing policy_versions")
        normalized = {str(key): int(value) for key, value in supplied.items()}
        if normalized != expected:
            raise StaleActorStateError(
                f"trajectory policy versions {normalized} != current versions {expected}"
            )

    def submit_trajectory_batch(
        self, payload: Mapping[str, Any], *,
        timings: Optional[Dict[str, float]] = None,
        serialized_payload: Optional[bytes] = None,
        decode_admission=None,
    ) -> int:
        actor_id = self._validate_actor_id(payload.get("actor_id"))
        if actor_id not in self.registered_actor_ids():
            raise ValueError("actor must register behavior specs before uploading trajectories")
        if payload.get("control_epoch") != self.control_epoch:
            raise StaleActorStateError(
                f"trajectory control epoch {payload.get('control_epoch')!r} != {self.control_epoch}"
            )
        self._validate_policy_versions(payload.get("policy_versions"))
        trajectories = payload.get("trajectories")
        if not isinstance(trajectories, list) or not trajectories:
            raise ValueError("trajectory batch must contain at least one trajectory")
        if len(trajectories) > 256:
            raise ValueError("trajectory batch may contain at most 256 trajectories")

        allowed_workers = set(actor_worker_ids(self.options, actor_id))
        allowed_behaviors = set(self.merged_behavior_specs())
        for trajectory in trajectories:
            behavior_id = getattr(trajectory, "behavior_id", None)
            agent_id = getattr(trajectory, "agent_id", None)
            steps = getattr(trajectory, "steps", None)
            if behavior_id not in allowed_behaviors:
                raise ValueError(f"trajectory uses unregistered behavior {behavior_id!r}")
            if not isinstance(agent_id, str) or not agent_id.startswith("agent_"):
                raise ValueError("trajectory has malformed global agent identity")
            prefix = agent_id[len("agent_") :].split("-", 1)[0]
            if not prefix.isdigit() or int(prefix) not in allowed_workers:
                raise ValueError(
                    f"trajectory agent {agent_id!r} is outside actor {actor_id}'s worker assignment"
                )
            if not isinstance(steps, list) or not steps:
                raise ValueError("trajectory must contain at least one experience step")

        item = {
            "actor_id": actor_id,
            "policy_versions": dict(payload["policy_versions"]),
            "control_epoch": int(payload["control_epoch"]),
            "trajectories": trajectories,
        }
        with self._condition:
            if actor_id in self._cohort_blocked_actors:
                raise queue.Full
        queue_started = time.perf_counter() if timings is not None else 0.0
        self._trajectory_batches.put(item, timeout=10.0)
        if timings is not None:
            timings["queue"] = time.perf_counter() - queue_started
        return len(trajectories)

    def _batch_is_current(self, batch: Mapping[str, Any]) -> bool:
        return (
            batch.get("control_epoch") == self.control_epoch
            and batch.get("policy_versions") == self.policy_versions
        )

    def wait_for_change(self, timeout_seconds: float) -> None:
        """Block in the broker's process without exposing its thread Condition."""
        with self._condition:
            if self._closed:
                raise RuntimeError("WAN actor broker closed")
            self._condition.wait(timeout=max(0.0, float(timeout_seconds)))
            if self._closed:
                raise RuntimeError("WAN actor broker closed")

    def upload_admission_failure(self, incoming_steps=0) -> Optional[str]:
        """Return a queue/closed admission reason before unpickling."""
        with self._condition:
            if self._closed:
                return "broker_closed"
            if self._trajectory_batches.full():
                return "broker_queue"
            return None

    def wait_upload_admission(self, incoming_steps, wait_seconds, body_bytes=0):
        """Wait on real capacity changes without reserving bytes or a decoder."""
        deadline = time.monotonic() + wait_seconds
        with self._condition:
            while True:
                reason = self.upload_admission_failure(incoming_steps)
                if reason is None and self._upload_buffered_body_bytes + body_bytes > MAX_BUFFERED_UPLOAD_BODY_BYTES:
                    reason = "body_budget"
                remaining = deadline - time.monotonic()
                if reason is None or reason == "broker_closed" or remaining <= 0:
                    return reason
                # Strict/legacy consumers do not all notify this condition.
                # Bound the fallback poll, while elastic consumers wake it
                # immediately after actually freeing a reservation.
                self._condition.wait(remaining if getattr(self,"threaded_mode",False)
                                     else min(remaining,0.05))

    def reserve_decode_admission(self, incoming_steps):
        return None, self.upload_admission_failure(incoming_steps)

    def release_decode_admission(self, token):
        pass

    def can_accept_upload_without_decoding(self) -> bool:
        return self.upload_admission_failure() is None

    def next_trajectory_batch(self, timeout_seconds: float) -> Mapping[str, Any]:
        try:
            while True:
                batch = self._trajectory_batches.get(timeout=timeout_seconds)
                if self._batch_is_current(batch):
                    return batch
        except queue.Empty as exc:
            raise TimeoutError(
                f"No WAN actor trajectories arrived within {timeout_seconds:g} seconds."
            ) from exc

    def next_trajectory_cohort(self, timeout_seconds: float) -> Tuple[Mapping[str, Any], ...]:
        """Return current-policy batches from at least min_actors distinct actor machines.

        Actors already selected for a cohort receive HTTP backpressure until the learner consumes the
        cohort. This prevents one low-latency machine from filling the entire central queue while the
        configured minimum set of remote machines is still producing its first batch.
        """
        self.ensure_server_alive()
        deadline = time.monotonic() + timeout_seconds
        with self._condition:
            self._cohort_blocked_actors.clear()
            required = min(self.options.min_actors, len(self._registrations))
        if required <= 0:
            raise RuntimeError("WAN actor cohort requested before any actor registered")

        selected: List[Mapping[str, Any]] = []
        actors = set()
        while len(actors) < required:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                with self._condition:
                    self._cohort_blocked_actors.clear()
                raise TimeoutError(
                    f"WAN actor cohort timed out with {len(actors)}/{required} distinct actors."
                )
            try:
                batch = self._trajectory_batches.get(timeout=remaining)
            except queue.Empty as exc:
                with self._condition:
                    self._cohort_blocked_actors.clear()
                raise TimeoutError(
                    f"WAN actor cohort timed out with {len(actors)}/{required} distinct actors."
                ) from exc
            if not self._batch_is_current(batch):
                continue
            actor_id = int(batch["actor_id"])
            if actor_id in actors:
                # This should be uncommon because selected actors are backpressured. If a second
                # request raced the block, include it only after the distinct-actor requirement has
                # been satisfied by a later batch rather than silently replacing another machine.
                continue
            selected.append(batch)
            actors.add(actor_id)
            with self._condition:
                self._cohort_blocked_actors.add(actor_id)
        return tuple(selected)


class StaleActorStateError(RuntimeError):
    pass


class ActorClaimRequiredError(RuntimeError):
    pass


class WanActorEnvManagerMixin:
    """EnvManager implementation that injects remote native trajectories into trainer queues."""

    def _bees_wan_initialize(self, options: WanActorOptions, run_options: Any, n_env: int) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.__init__(self)
        if n_env != options.total_envs:
            raise RuntimeError(
                f"WAN actor topology requires --num-envs={options.total_envs} "
                f"({options.actor_count}x{options.envs_per_actor}), got {n_env}."
            )
        self._bees_wan_options = options
        self._bees_wan_run_options = run_options
        self._bees_wan_timeout = max(1.0, float(run_options.env_settings.timeout_wait))
        self._bees_wan_initial_reset = False
        self._bees_wan_broker = WanActorBroker(
            options,
            run_options,
            load_auth_token(options.auth_token_file or ""),
        )
        self._bees_wan_broker.start()

    def _process_step_infos(self, step_infos: List[Any]) -> int:
        # Remote actors already assembled these experiences into native Trajectory objects.
        # Synthetic EnvironmentSteps exist only so TrainerController discovers behavior IDs and
        # continues to run reset/curriculum/self-play checks.
        return len(step_infos)

    def _synthetic_steps(self) -> List[Any]:
        from mlagents.trainers.env_manager import EnvironmentStep

        behavior_names = tuple(self._bees_wan_broker.merged_behavior_specs())
        result = {name: (None, None) for name in behavior_names}
        actors = self._bees_wan_broker.registered_actor_ids()
        worker_id = actor_worker_ids(self._bees_wan_options, actors[0])[0]
        return [EnvironmentStep(result, worker_id, {}, {})]

    def _reset_env(self, config: Optional[Dict] = None) -> List[Any]:
        if not self._bees_wan_initial_reset:
            self._bees_wan_broker.initialize_control(config)
            self._bees_wan_broker.wait_for_minimum_registrations(self._bees_wan_timeout)
            self._bees_wan_initial_reset = True
        else:
            self._bees_wan_broker.request_reset(config)
        return self._synthetic_steps()

    def _step(self) -> List[Any]:
        from mlagents.trainers.env_manager import EnvironmentStep

        cohort = self._bees_wan_broker.next_trajectory_cohort(self._bees_wan_timeout)
        for batch in cohort:
            for trajectory in batch["trajectories"]:
                behavior_id = trajectory.behavior_id
                manager = self.agent_managers.get(behavior_id)
                if manager is None:
                    raise RuntimeError(
                        f"WAN actor uploaded trajectory for behavior {behavior_id!r} before trainer registration."
                    )
                if len(trajectory.steps) > manager._max_trajectory_length:
                    raise RuntimeError(
                        f"WAN actor trajectory length {len(trajectory.steps)} exceeds "
                        f"time_horizon {manager._max_trajectory_length} for {behavior_id}."
                    )
                manager.trajectory_queue.put(trajectory)
        # One synthetic environment tick is sufficient to make TrainerController advance the
        # trainer and check curriculum/self-play resets after this uploaded cohort.
        return [EnvironmentStep.empty(0)]

    def set_policy(self, brain_name: str, policy: Any) -> None:
        from mlagents.trainers.env_manager import EnvManager

        EnvManager.set_policy(self, brain_name, policy)
        version = self._bees_wan_broker.publish_policy(brain_name, policy)
        log_category("wan-other", f"[Bees WAN] policy {brain_name} version={version}")

    def set_env_parameters(self, config: Optional[Dict] = None) -> None:
        if self._bees_wan_initial_reset:
            self._bees_wan_broker.request_parameters(config)

    def on_training_started(self, behavior_name: str, trainer_settings: Any) -> None:
        return None

    @property
    def training_behaviors(self) -> Dict[str, Any]:
        return dict(self._bees_wan_broker.merged_behavior_specs())

    def close(self) -> None:
        self._bees_wan_broker.close()


def install_wan_actor_env_manager(options: WanActorOptions):
    """Patch ML-Agents' manager construction for one WAN actor learner invocation."""
    if not options.enabled:
        return None

    import mlagents.trainers
    import mlagents.trainers.learn as learn
    from mlagents.trainers.env_manager import EnvManager

    actual = mlagents.trainers.__version__
    if actual != EXPECTED_MLAGENTS_VERSION:
        raise RuntimeError(
            f"WAN actor mode targets ML-Agents {EXPECTED_MLAGENTS_VERSION}, but {actual} is installed."
        )
    # Validate before the trainer binds ports or creates checkpoints.
    load_auth_token(options.auth_token_file or "")
    original = learn.SubprocessEnvManager

    class WanActorEnvManager(WanActorEnvManagerMixin, EnvManager):
        def __init__(self, _env_factory: Any, run_options: Any, n_env: int = 1):
            self._bees_wan_initialize(options, run_options, n_env)

    learn.SubprocessEnvManager = WanActorEnvManager
    return original


def restore_wan_actor_env_manager(original: Any) -> None:
    if original is None:
        return
    import mlagents.trainers.learn as learn

    learn.SubprocessEnvManager = original
