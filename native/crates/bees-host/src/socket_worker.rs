//! Bounded socket I/O for the shared game/headless runtime. The simulation
//! thread retains its one durable connection; the transport holds only wire
//! messages and ephemeral in-flight hashes, never a second outcome ledger.
use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError}},
    thread,
    time::Duration,
};
use bees_hivemind::protocol::{GetStrategyRequest, GetTargetingRequest,
    GET_USER_DATA_TYPE, STORE_USER_DATA_TYPE, STORE_USER_DATA_CONDITIONAL_TYPE,
    GET_SETTINGS_TYPE};
use crate::{durable_connection::DurableHiveMindConnection,
    socket::{HiveMindSocketError, HiveMindSocketEvent, NativeHiveMindSocket,
        NativeSocketMeasurements, PreparedSocketRequest, SetupLevelIdentity}};

const QUEUE_CAPACITY: usize = 16;
const MAX_PENDING_USER_DATA_REQUESTS: usize = 128;

struct PendingUserDataRequest {
    message_type: &'static str,
    user_id: String,
    data_file: String,
}

#[derive(Debug)]
pub enum NativeSocketWorkerError {
    Socket(HiveMindSocketError),
    Spawn(io::Error),
    Backpressure,
    Closed,
}
impl From<HiveMindSocketError> for NativeSocketWorkerError {
    fn from(error: HiveMindSocketError) -> Self { Self::Socket(error) }
}

struct WorkerEvent {
    result: Result<Option<HiveMindSocketEvent>, HiveMindSocketError>,
    measurements: NativeSocketMeasurements,
}
pub struct NativeSocketWorker {
    outgoing: SyncSender<PreparedSocketRequest>,
    queued_commands: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
    incoming: Receiver<WorkerEvent>,
    ready: bool,
    closed: bool,
    // Flow control only. Actual requests/retries remain in the connection.
    queued_stores: HashSet<i64>,
    // One bounded retransmission for a transient StoreCommands rejection
    // on this authenticated socket. The durable ledger remains the ONLY
    // owner of the original payload and Hash; terminal 409 never retries.
    retried_stores: HashSet<i64>,
    transient_store_retries: u64,
    // Socket-local flow control only; all pending request identity and
    // outcome correlation stays inside DurableHiveMindConnection.session.
    queued_requests: HashSet<i64>,
    // User-data messages have no gameplay-session entry. Track bounded
    // hash/type/user/file correlation until the authenticated response arrives.
    pending_user_data: HashMap<i64, PendingUserDataRequest>,
    user_data_responses: u64,
    user_data_correlation_rejections: u64,
    // Source-hash ordering scratch reused across ticks; the durable
    // request objects and retry ownership stay inside the connection.
    pending_hivemind_order: Vec<(i64, bool)>,
    measurements: NativeSocketMeasurements,
    queue_backpressure: u64,
}

impl NativeSocketWorker {
    /// DNS, TLS, handshake and all blocking reads/writes happen off the
    /// simulation/render thread. No automatic reconnect or retry loop.
    pub fn start(url: String, allow_insecure_loopback: bool) -> Result<Self, NativeSocketWorkerError> {
        let (outgoing, commands) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (events, incoming) = mpsc::sync_channel(QUEUE_CAPACITY);
        let queued_commands = Arc::new(AtomicUsize::new(0));
        let worker_queue = Arc::clone(&queued_commands);
        let closing = Arc::new(AtomicBool::new(false));
        let worker_closing = Arc::clone(&closing);
        thread::Builder::new().name("bees-hivemind-io".into()).spawn(move || {
            let mut socket = match NativeHiveMindSocket::connect(&url, allow_insecure_loopback) {
                Ok(socket) => socket,
                Err(error) => { let _ = events.send(WorkerEvent { result: Err(error),
                    measurements: NativeSocketMeasurements::default() }); return; }
            };
            let run = |socket: &mut NativeHiveMindSocket| -> Result<(), HiveMindSocketError> {
                socket.set_io_timeout(Duration::from_millis(20), Duration::from_secs(5))?;
                loop {
                    // A bounded send pass preserves receive/ack progress even
                    // under sustained strategy traffic or full output queues.
                    for _ in 0..QUEUE_CAPACITY {
                        match commands.try_recv() {
                            Ok(request) => {
                                worker_queue.fetch_sub(1, Ordering::AcqRel);
                                socket.send_prepared(request)?;
                            }
                            Err(TryRecvError::Disconnected) => {
                                let _ = socket.close();
                                return Ok(());
                            }
                            Err(TryRecvError::Empty) => {
                                // Close after all previously queued messages,
                                // even when the channel was full at request time.
                                if worker_closing.load(Ordering::Acquire) {
                                    // The first empty check may precede the
                                    // producer's final send and close store.
                                    if let Ok(request) = commands.try_recv() {
                                        worker_queue.fetch_sub(1, Ordering::AcqRel);
                                        socket.send_prepared(request)?;
                                        continue;
                                    }
                                    socket.close_and_wait(Duration::from_secs(1))?;
                                    let _ = events.send(WorkerEvent {
                                        result: Ok(None), measurements: socket.measurements(),
                                    });
                                    return Ok(());
                                }
                                break;
                            }
                        }
                    }
                    if let Some(event) = socket.poll_event()? {
                        if events.send(WorkerEvent { result: Ok(Some(event)), measurements: socket.measurements() }).is_err() {
                            let _ = socket.close();
                            return Ok(());
                        }
                    }
                }
            };
            if let Err(error) = run(&mut socket) {
                let _ = events.send(WorkerEvent { result: Err(error), measurements: socket.measurements() });
            }
        }).map_err(NativeSocketWorkerError::Spawn)?;
        Ok(Self { outgoing, queued_commands, closing, incoming, ready: false, closed: false, queued_stores: HashSet::new(),
            retried_stores: HashSet::new(), transient_store_retries: 0,
            queued_requests: HashSet::new(), pending_user_data: HashMap::new(),
            user_data_responses: 0, user_data_correlation_rejections: 0,
            pending_hivemind_order: Vec::new(),
            measurements: NativeSocketMeasurements::default(), queue_backpressure: 0 })
    }

    pub fn ready(&self) -> bool { self.ready }
    pub fn closed(&self) -> bool { self.closed }
    /// Snapshot at the most recently delivered socket event.
    pub fn measurements(&self) -> NativeSocketMeasurements {
        let mut measurements = self.measurements;
        measurements.user_data_responses = self.user_data_responses;
        measurements.user_data_correlation_rejections = self.user_data_correlation_rejections;
        measurements
    }
    pub fn queue_backpressure(&self) -> u64 { self.queue_backpressure }
    pub fn transient_store_retries(&self) -> u64 { self.transient_store_retries }

    fn enqueue(&mut self, request: PreparedSocketRequest) -> Result<(), NativeSocketWorkerError> {
        if self.closing.load(Ordering::Acquire) { return Err(NativeSocketWorkerError::Closed); }
        // Increment before sending so the receiver can never decrement first.
        self.queued_commands.fetch_add(1, Ordering::AcqRel);
        match self.outgoing.try_send(request) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.queued_commands.fetch_sub(1, Ordering::AcqRel);
                self.queue_backpressure += 1;
                Err(NativeSocketWorkerError::Backpressure)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.queued_commands.fetch_sub(1, Ordering::AcqRel);
                self.ready = false;
                Err(NativeSocketWorkerError::Closed)
            }
        }
    }

    fn ensure_user_data_capacity(&mut self) -> Result<(), NativeSocketWorkerError> {
        if self.closed || self.closing.load(Ordering::Acquire) { return Err(NativeSocketWorkerError::Closed); }
        // This worker has one producer. Between this check and enqueue only
        // the receiver can change the count, and it can only decrease it.
        if self.pending_user_data.len() >= MAX_PENDING_USER_DATA_REQUESTS ||
            self.queued_commands.load(Ordering::Acquire) >= QUEUE_CAPACITY
        {
            self.queue_backpressure += 1;
            return Err(NativeSocketWorkerError::Backpressure);
        }
        Ok(())
    }

    pub fn send_setup(
        &mut self, connection: &mut DurableHiveMindConnection,
        identity: SetupLevelIdentity<'_>, run_identity: &str,
    ) -> Result<(), NativeSocketWorkerError> {
        if self.closing.load(Ordering::Acquire) { return Err(NativeSocketWorkerError::Closed); }
        let request = PreparedSocketRequest::setup(connection, identity, run_identity)?;
        self.enqueue(request)?;
        self.ready = false;
        Ok(())
    }

    fn enqueue_hivemind(&mut self, hash: i64, prepared: PreparedSocketRequest)
        -> Result<(), NativeSocketWorkerError>
    {
        if self.queued_requests.contains(&hash) { return Ok(()); }
        self.enqueue(prepared)?;
        self.queued_requests.insert(hash);
        Ok(())
    }

    pub fn send_strategy(&mut self, connection: &DurableHiveMindConnection, request: &GetStrategyRequest)
        -> Result<(), NativeSocketWorkerError>
    {
        if !self.ready { return Err(HiveMindSocketError::SetupRequired.into()); }
        let prepared = PreparedSocketRequest::strategy(connection, request)?;
        self.enqueue_hivemind(request.hash, prepared)
    }

    pub fn send_targeting(&mut self, connection: &DurableHiveMindConnection, request: &GetTargetingRequest)
        -> Result<(), NativeSocketWorkerError>
    {
        if !self.ready { return Err(HiveMindSocketError::SetupRequired.into()); }
        let prepared = PreparedSocketRequest::targeting(connection, request)?;
        self.enqueue_hivemind(request.hash, prepared)
    }

    /// Request an original BeesServer user-data file on this authenticated
    /// socket. The canonical connection persists the shared Hash allocation
    /// before the bounded I/O queue can transmit it. The response returns
    /// through poll_event as a typed UserData delivery. Its hash and response
    /// type are checked against this worker's bounded outstanding requests.
    pub fn get_user_data(
        &mut self, connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: &str, auth_ticket: Option<&str>,
    ) -> Result<i64, NativeSocketWorkerError> {
        self.ensure_user_data_capacity()?;
        let (hash, prepared) = PreparedSocketRequest::user_data_get(
            connection, user_id, data_file.to_owned(), auth_ticket,
        )?;
        self.enqueue(prepared)?;
        self.pending_user_data.insert(hash, PendingUserDataRequest {
            message_type: GET_USER_DATA_TYPE,
            user_id: user_id.to_string(),
            data_file: data_file.to_owned(),
        });
        Ok(hash)
    }

    /// Store a complete original DataFile payload. Reissuing identical
    /// contents is idempotent; each attempted send reserves a fresh durable
    /// Hash through the same allocator used by setup and gameplay requests.
    pub fn store_user_data(
        &mut self, connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: &str, contents: String, auth_ticket: Option<&str>,
    ) -> Result<i64, NativeSocketWorkerError> {
        self.ensure_user_data_capacity()?;
        let (hash, prepared) = PreparedSocketRequest::user_data_store(
            connection, user_id, data_file.to_owned(), contents, auth_ticket,
        )?;
        self.enqueue(prepared)?;
        self.pending_user_data.insert(hash, PendingUserDataRequest {
            message_type: STORE_USER_DATA_TYPE,
            user_id: user_id.to_string(),
            data_file: data_file.to_owned(),
        });
        Ok(hash)
    }

    /// Compare the current native profile backup hash and write atomically.
    /// The server's 409 response means another writer changed the profile
    /// after the caller's read; it must be surfaced as a conflict.
    pub fn store_user_data_conditionally(
        &mut self, connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: &str, contents: String, expected_contents_sha256: Option<String>,
        auth_ticket: Option<&str>,
    ) -> Result<i64, NativeSocketWorkerError> {
        self.ensure_user_data_capacity()?;
        let (hash, prepared) = PreparedSocketRequest::user_data_store_conditional(
            connection, user_id, data_file.to_owned(), contents,
            expected_contents_sha256, auth_ticket,
        )?;
        self.enqueue(prepared)?;
        self.pending_user_data.insert(hash, PendingUserDataRequest {
            message_type: STORE_USER_DATA_CONDITIONAL_TYPE,
            user_id: user_id.to_string(),
            data_file: data_file.to_owned(),
        });
        Ok(hash)
    }

    /// Read the original versioned user-settings DataFile. It shares the
    /// durable account-data Hash namespace but retains its distinct
    /// get-settings wire type and version contract.
    pub fn get_user_settings(
        &mut self, connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: &str, auth_ticket: Option<&str>, version: f32,
    ) -> Result<i64, NativeSocketWorkerError> {
        self.ensure_user_data_capacity()?;
        let (hash, prepared) = PreparedSocketRequest::user_settings_get(
            connection, user_id, data_file.to_owned(), auth_ticket, version,
        )?;
        self.enqueue(prepared)?;
        self.pending_user_data.insert(hash, PendingUserDataRequest {
            message_type: GET_SETTINGS_TYPE,
            user_id: user_id.to_string(),
            data_file: data_file.to_owned(),
        });
        Ok(hash)
    }

    /// Drain eligible pending requests without allocating NEW request hashes.
    /// A full I/O channel stops this bounded pass; the original session
    /// retains unqueued requests for the next pump. This is not a game
    /// command queue, retry authority or additional outcome registry.
    pub fn queue_pending_hivemind_requests(
        &mut self, connection: &DurableHiveMindConnection,
    ) -> Result<usize, NativeSocketWorkerError> {
        if !self.ready { return Ok(0); }
        let session = connection.connection().session();
        self.queued_requests.retain(|hash| session.is_live_request_hash(*hash));
        // Unity allocates every request hash on ONE WebSocket in
        // enqueue order. Do not send all targetings before strategies
        // merely because they use separate session maps: that can starve
        // the strategy following a prior targeting response. A temporary
        // sorted set of keys changes no durable state and keeps lookup,
        // owner validity and the original payload inside the session.
        let mut due = std::mem::take(&mut self.pending_hivemind_order);
        due.clear();
        due.extend(session.live_targeting_requests()
            .map(|request| (request.hash, true)));
        due.extend(session.live_strategy_requests()
            .map(|request| (request.hash, false)));
        due.sort_unstable_by_key(|&(hash, _)| hash);
        // Keep the reserved allocation even on a transient full channel
        // or malformed source request. Nothing in this buffer is durable.
        let result = (|| {
            let mut queued = 0;
            for &(hash, is_targeting) in &due {
                if self.queued_requests.contains(&hash) { continue; }
                let prepared = if is_targeting {
                    let request = session.resend_targeting_request(hash)
                        .ok_or(HiveMindSocketError::InvalidRequestOwnership)?;
                    PreparedSocketRequest::targeting(connection, request)?
                } else {
                    let request = session.resend_request(hash)
                        .ok_or(HiveMindSocketError::InvalidRequestOwnership)?;
                    PreparedSocketRequest::strategy(connection, request)?
                };
                match self.enqueue_hivemind(hash, prepared) {
                    Ok(()) => queued += 1,
                    Err(NativeSocketWorkerError::Backpressure) => break,
                    Err(error) => return Err(error),
                }
            }
            Ok(queued)
        })();
        due.clear();
        self.pending_hivemind_order = due;
        result
    }

    /// Deliberate retry of the exact pending hash after a nonterminal
    /// server failure. Do not create a new learning reservation.
    pub fn retry_hivemind(&mut self, hash: i64) {
        self.queued_requests.remove(&hash);
    }

    /// Queue original durable requests once on this socket. Backpressure
    /// leaves unqueued hashes in the canonical owner for the next pump.
    pub fn queue_pending_stores(&mut self, connection: &DurableHiveMindConnection)
        -> Result<usize, NativeSocketWorkerError>
    {
        if !self.ready { return Ok(0); }
        let mut queued = 0;
        for hash in connection.pending_store_hashes().map_err(HiveMindSocketError::from)? {
            if self.queued_stores.contains(&hash) { continue; }
            let request = connection.retry_payload(hash).map_err(HiveMindSocketError::from)?
                .ok_or(HiveMindSocketError::InvalidRequestOwnership)?;
            match self.enqueue(PreparedSocketRequest::store(connection, request)?) {
                Ok(()) => { self.queued_stores.insert(hash); queued += 1; }
                Err(NativeSocketWorkerError::Backpressure) => break,
                Err(error) => return Err(error),
            }
        }
        // Acknowledged hashes need no further transport flow-control state.
        self.queued_stores.retain(|&hash| connection.connection().retry_store(hash).is_some());
        self.retried_stores.retain(|&hash| connection.connection().retry_store(hash).is_some());
        Ok(queued)
    }

    /// Explicit retry after a nonterminal server failure. It remains the
    /// original persisted payload/hash; no per-frame resend timer is invented.
    pub fn retry_store(&mut self, hash: i64) { self.queued_stores.remove(&hash); }

    /// A transient rejection may leave the server commit uncertain. Admit
    /// at most one identical-Hash retry per socket session; a repeated
    /// rejection remains in the durable checkpoint for later review or
    /// reconnect rather than starting an unbounded network retry loop.
    pub fn retry_transient_store_once(&mut self, hash: i64) -> bool {
        if !self.queued_stores.contains(&hash) || !self.retried_stores.insert(hash) {
            return false;
        }
        self.queued_stores.remove(&hash);
        self.transient_store_retries += 1;
        true
    }

    /// A fresh worker replays pending stores after authenticated setup.
    /// Closing/dropping a worker never alters the connection's durable queue.
    pub fn request_close(&mut self) {
        if self.closed { return; }
        self.closing.store(true, Ordering::Release);
        self.ready = false;
    }

    pub fn poll_event(&mut self) -> Result<Option<HiveMindSocketEvent>, NativeSocketWorkerError> {
        if self.closed { return Ok(None); }
        match self.incoming.try_recv() {
            Ok(event) => {
                self.measurements = event.measurements;
                match event.result {
                    Ok(Some(event)) => {
                        if let HiveMindSocketEvent::ServerFrame {
                            request_hash, message_type, frame,
                        } = &event
                        {
                            if matches!(
                                message_type.as_str(),
                                GET_USER_DATA_TYPE | STORE_USER_DATA_TYPE |
                                    STORE_USER_DATA_CONDITIONAL_TYPE | GET_SETTINGS_TYPE,
                            ) {
                                let Some(expected) = self.pending_user_data.remove(request_hash) else {
                                    self.user_data_correlation_rejections += 1;
                                    self.ready = false;
                                    return Err(HiveMindSocketError::InvalidRequestOwnership.into());
                                };
                                let response = match bees_hivemind::wire::decode_user_data_response_frame(
                                    frame, *request_hash,
                                ) {
                                    Ok(response) => response,
                                    Err(_) => {
                                        self.user_data_correlation_rejections += 1;
                                        self.ready = false;
                                        return Err(HiveMindSocketError::InvalidServerFrame.into());
                                    }
                                };
                                if expected.message_type != message_type.as_str() ||
                                    response.message_type != expected.message_type ||
                                    response.user_id.as_deref().is_some_and(|user_id|
                                        user_id != expected.user_id.as_str()) ||
                                    response.filename.as_deref().is_some_and(|filename|
                                        filename != expected.data_file.as_str())
                                {
                                    self.user_data_correlation_rejections += 1;
                                    self.ready = false;
                                    return Err(HiveMindSocketError::InvalidRequestOwnership.into());
                                }
                                self.user_data_responses += 1;
                            }
                        }
                        if matches!(event, HiveMindSocketEvent::SetupAccepted { .. }) { self.ready = true; }
                        Ok(Some(event))
                    }
                    Ok(None) => {
                        self.ready = false;
                        self.closed = true;
                        Ok(None)
                    }
                    Err(error) => { self.ready = false; Err(error.into()) }
                }
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => { self.ready = false; Err(NativeSocketWorkerError::Closed) }
        }
    }
}
