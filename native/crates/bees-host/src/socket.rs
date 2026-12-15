//! Authenticated BeesServer WebSocket transport for the native host.
//!
//! Shares the server's production WSS + "game" subprotocol, setup-level
//! authentication, one server Game across Levels and request-hash namespace.
//! Request/command outcome ownership remains in DurableHiveMindConnection.
//! Socket I/O is blocking: a rendered client must run this adapter on its
//! network thread, never on its frame/physics thread.
//!
//! Neither a socket write nor a 200-byte response is a durable outcome
//! acknowledgement. Forward every non-setup frame to the native host's
//! receive_frame, where the canonical StoreCommands ledger is persisted.

use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use bees_hivemind::protocol::{
    GetStrategyRequest, GetTargetingRequest, StoreCommandsRequest,
    GetUserDataRequest, GetUserSettingsRequest, StoreUserDataRequest,
    StoreUserDataConditionalRequest,
    MAX_SAFE_REQUEST_HASH,
};
use serde::{Deserialize, Serialize};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::{HeaderValue, SEC_WEBSOCKET_PROTOCOL};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::durable_connection::{
    DurableConnectionError, DurableHiveMindConnection,
};

const MAX_SERVER_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
// Return to the worker's command queue even if the peer continuously sends
// control frames. Application frames still return immediately.
const MAX_CONTROL_FRAMES_PER_POLL: usize = 32;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn underlying_tcp(stream: &MaybeTlsStream<TcpStream>) -> Result<&TcpStream, HiveMindSocketError> {
    match stream {
        MaybeTlsStream::Plain(stream) => Ok(stream),
        MaybeTlsStream::Rustls(stream) => Ok(&stream.sock),
        _ => Err(HiveMindSocketError::InvalidEndpoint),
    }
}
const SUBPROTOCOL: &str = "game";

/// O(1) connection-level counters; sampled between rollout/network windows,
/// never an extra per-agent or fixed-step telemetry event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct NativeSocketMeasurements {
    pub outgoing_frames: u64,
    pub outgoing_json_bytes: u64,
    pub incoming_frames: u64,
    pub incoming_json_bytes: u64,
    pub setup_accepted: u64,
    pub store_transmissions: u64,
    pub user_data_reads: u64,
    pub user_settings_reads: u64,
    pub user_data_writes: u64,
    pub user_data_responses: u64,
    pub user_data_correlation_rejections: u64,
    pub transport_errors: u64,
    pub protocol_rejections: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupKind { Initial, Reconnect }

impl SetupKind {
    fn message_type(self) -> &'static str {
        match self {
            Self::Initial => "setup-level",
            Self::Reconnect => "reconnect-level",
        }
    }
}

/// Source-compatible SetupLevel wire inputs. A caller owns its Steam auth
/// ticket and explicitly selects the server's LevelId and GameId. The
/// ticket is never checkpointed or included in diagnostic status snapshots.
pub struct SetupLevelIdentity<'a> {
    pub kind: SetupKind,
    pub level_id: i32,
    pub server_game_id: i64,
    pub user_id: u64,
    pub auth_ticket: Option<&'a str>,
    pub version: f32,
}

#[derive(Serialize)]
struct SetupLevelWire<'a> {
    #[serde(rename = "Type")]
    message_type: &'static str,
    #[serde(rename = "Hash")]
    hash: i64,
    #[serde(rename = "LevelId")]
    level_id: i32,
    #[serde(rename = "GameId")]
    server_game_id: i64,
    #[serde(rename = "UserId")]
    user_id: String,
    #[serde(rename = "AuthTicket")]
    auth_ticket: Option<&'a str>,
    #[serde(rename = "Version")]
    version: f32,
}

#[derive(Deserialize)]
struct ServerResponseIdentity {
    #[serde(rename = "Type")]
    message_type: String,
    #[serde(rename = "Hash")]
    hash: i64,
}

#[derive(Deserialize)]
struct SetupServerResponse {
    #[serde(rename = "Type")]
    message_type: String,
    #[serde(rename = "Hash")]
    hash: i64,
    #[serde(rename = "Status")]
    status: i32,
    #[serde(rename = "GameId")]
    game_id: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
struct PendingSetup {
    hash: i64,
    kind: SetupKind,
    /// Reconnect must acknowledge exactly the previously authorized game.
    server_game_id: i64,
}

/// Setup traffic is separate from the strategy/targeting/StoreCommands
/// decoder, whose request correlation belongs to the Level driver.
#[derive(Debug)]
pub enum HiveMindSocketEvent {
    SetupAccepted {
        request_hash: i64,
        server_game_id: i64,
    },
    /// Always deliver to NativeHostRuntime::receive_frame or the other
    /// authenticated server-message owner. Never silently discard replies.
    ServerFrame { request_hash: i64, message_type: String, frame: Vec<u8> },
}

#[derive(Debug)]
pub enum HiveMindSocketError {
    Transport(tungstenite::Error),
    Json(serde_json::Error),
    Durability(DurableConnectionError),
    InvalidEndpoint,
    InsecureEndpointForbidden,
    WrongSubprotocol,
    AuthenticationRequired,
    InvalidSetup,
    SetupAlreadyPending,
    SetupRequired,
    InvalidRequestOwnership,
    InvalidServerFrame,
    UnexpectedSetupResponse,
    SetupRejected(i32),
    MismatchedServerGame,
    ServerFrameTooLarge,
    Disconnected,
    CloseHandshakeTimedOut,
}

impl From<tungstenite::Error> for HiveMindSocketError {
    fn from(error: tungstenite::Error) -> Self { Self::Transport(error) }
}
impl From<serde_json::Error> for HiveMindSocketError {
    fn from(error: serde_json::Error) -> Self { Self::Json(error) }
}
impl From<DurableConnectionError> for HiveMindSocketError {
    fn from(error: DurableConnectionError) -> Self { Self::Durability(error) }
}

// Created only after validation against the canonical connection owner.
// The I/O thread owns bytes, never a cloned correlation or outcome ledger.
pub(crate) enum PreparedSocketRequest {
    Setup { hash: i64, kind: SetupKind, level_id: i32, server_game_id: i64,
        user_id: u64, auth_ticket: Option<String>, version: f32 },
    Strategy(GetStrategyRequest),
    Targeting(GetTargetingRequest),
    Store(StoreCommandsRequest),
    UserDataGet(GetUserDataRequest),
    UserSettingsGet(GetUserSettingsRequest),
    UserDataStore(StoreUserDataRequest),
    UserDataConditionalStore(StoreUserDataConditionalRequest),
}

impl PreparedSocketRequest {
    pub(crate) fn setup(
        connection: &mut DurableHiveMindConnection,
        identity: SetupLevelIdentity<'_>, run_identity: &str,
    ) -> Result<Self, HiveMindSocketError> {
        validate_setup(&identity)?;
        // Reserve the setup's original Game identity together with its
        // canonical Hash before any I/O worker can transmit the request.
        let hash = connection.begin_setup(run_identity, identity.server_game_id)?;
        Ok(Self::Setup { hash, kind: identity.kind,
            level_id: identity.level_id, server_game_id: identity.server_game_id,
            user_id: identity.user_id, auth_ticket: identity.auth_ticket.map(str::to_owned),
            version: identity.version })
    }

    pub(crate) fn strategy(connection: &DurableHiveMindConnection, request: &GetStrategyRequest)
        -> Result<Self, HiveMindSocketError>
    {
        validate_strategy(connection, request)?;
        Ok(Self::Strategy(request.clone()))
    }

    pub(crate) fn targeting(connection: &DurableHiveMindConnection, request: &GetTargetingRequest)
        -> Result<Self, HiveMindSocketError>
    {
        validate_targeting(connection, request)?;
        Ok(Self::Targeting(request.clone()))
    }

    pub(crate) fn store(connection: &DurableHiveMindConnection, request: &StoreCommandsRequest)
        -> Result<Self, HiveMindSocketError>
    {
        validate_store(connection, request)?;
        Ok(Self::Store(request.clone()))
    }

    pub(crate) fn user_data_get(
        connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: String, auth_ticket: Option<&str>,
    ) -> Result<(i64, Self), HiveMindSocketError> {
        let hash = connection.next_hash()?;
        let request = GetUserDataRequest::new(
            hash, user_id, data_file, auth_ticket.map(str::to_owned),
        ).map_err(|_| HiveMindSocketError::InvalidRequestOwnership)?;
        if serde_json::to_vec(&request)?.len() > MAX_SERVER_MESSAGE_BYTES {
            return Err(HiveMindSocketError::ServerFrameTooLarge);
        }
        Ok((hash, Self::UserDataGet(request)))
    }

    pub(crate) fn user_data_store(
        connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: String, contents: String, auth_ticket: Option<&str>,
    ) -> Result<(i64, Self), HiveMindSocketError> {
        let hash = connection.next_hash()?;
        let request = StoreUserDataRequest::new(
            hash, user_id, data_file, contents, auth_ticket.map(str::to_owned),
        ).map_err(|_| HiveMindSocketError::InvalidRequestOwnership)?;
        if serde_json::to_vec(&request)?.len() > MAX_SERVER_MESSAGE_BYTES {
            return Err(HiveMindSocketError::ServerFrameTooLarge);
        }
        Ok((hash, Self::UserDataStore(request)))
    }

    pub(crate) fn user_data_store_conditional(
        connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: String, contents: String, expected_contents_sha256: Option<String>,
        auth_ticket: Option<&str>,
    ) -> Result<(i64, Self), HiveMindSocketError> {
        let hash = connection.next_hash()?;
        let request = StoreUserDataConditionalRequest::new(
            hash, user_id, data_file, contents, expected_contents_sha256,
            auth_ticket.map(str::to_owned),
        ).map_err(|_| HiveMindSocketError::InvalidRequestOwnership)?;
        if serde_json::to_vec(&request)?.len() > MAX_SERVER_MESSAGE_BYTES {
            return Err(HiveMindSocketError::ServerFrameTooLarge);
        }
        Ok((hash, Self::UserDataConditionalStore(request)))
    }

    pub(crate) fn user_settings_get(
        connection: &mut DurableHiveMindConnection, user_id: u64,
        data_file: String, auth_ticket: Option<&str>, version: f32,
    ) -> Result<(i64, Self), HiveMindSocketError> {
        let hash = connection.next_hash()?;
        let request = GetUserSettingsRequest::new(
            hash, user_id, data_file, auth_ticket.map(str::to_owned), version,
        ).map_err(|_| HiveMindSocketError::InvalidRequestOwnership)?;
        if serde_json::to_vec(&request)?.len() > MAX_SERVER_MESSAGE_BYTES {
            return Err(HiveMindSocketError::ServerFrameTooLarge);
        }
        Ok((hash, Self::UserSettingsGet(request)))
    }
}

fn validate_setup(identity: &SetupLevelIdentity<'_>) -> Result<(), HiveMindSocketError> {
    if identity.user_id == 0 || !identity.version.is_finite() ||
        identity.server_game_id < 0 || identity.server_game_id > MAX_SAFE_REQUEST_HASH ||
        (identity.kind == SetupKind::Reconnect && identity.server_game_id == 0) ||
        (identity.kind == SetupKind::Initial && identity.server_game_id != 0) {
        return Err(HiveMindSocketError::InvalidSetup);
    }
    Ok(())
}

fn validate_strategy(connection: &DurableHiveMindConnection, request: &GetStrategyRequest)
    -> Result<(), HiveMindSocketError>
{
    if !connection.is_available() { return Err(DurableConnectionError::Unavailable.into()); }
    if !connection.connection().matches_live_strategy_request(request) {
        return Err(HiveMindSocketError::InvalidRequestOwnership);
    }
    Ok(())
}

fn validate_targeting(connection: &DurableHiveMindConnection, request: &GetTargetingRequest)
    -> Result<(), HiveMindSocketError>
{
    if !connection.is_available() { return Err(DurableConnectionError::Unavailable.into()); }
    if !connection.connection().matches_live_targeting_request(request) {
        return Err(HiveMindSocketError::InvalidRequestOwnership);
    }
    Ok(())
}

fn validate_store(connection: &DurableHiveMindConnection, request: &StoreCommandsRequest)
    -> Result<(), HiveMindSocketError>
{
    if connection.retry_payload(request.hash)? != Some(request) {
        return Err(HiveMindSocketError::InvalidRequestOwnership);
    }
    Ok(())
}

pub struct NativeHiveMindSocket {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    /// True ONLY for a caller-opted-in local development ws:// endpoint.
    secure: bool,
    game_id: Option<i64>,
    pending_setup: Option<PendingSetup>,
    failed: bool,
    measurements: NativeSocketMeasurements,
}

impl NativeHiveMindSocket {
    /// Production always uses certificate-verified WSS. Plaintext WS is
    /// allowed ONLY when explicitly enabled AND the endpoint is localhost
    /// or an IP loopback address; authentication is not bypassed on WSS.
    ///
    /// This is blocking dial/handshake I/O, not suitable for render thread.
    pub fn connect(
        url: &str,
        allow_insecure_loopback: bool,
    ) -> Result<Self, HiveMindSocketError> {
        let mut request = url.into_client_request()?;
        let uri = request.uri();
        let host = uri.host().ok_or(HiveMindSocketError::InvalidEndpoint)?;
        let secure = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") if allow_insecure_loopback &&
                matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") => false,
            Some("ws") => return Err(HiveMindSocketError::InsecureEndpointForbidden),
            _ => return Err(HiveMindSocketError::InvalidEndpoint),
        };
        // Never follow an HTTP redirect to a different origin or to
        // plaintext ws:// after initially demanding authenticated WSS.
        // WebSocketConfig is non-exhaustive: initialize from Default and
        // explicitly tighten the two receive limits without constructing
        // fields that may change across tungstenite versions.
        let mut config = tungstenite::protocol::WebSocketConfig::default();
        config.max_frame_size = Some(MAX_SERVER_MESSAGE_BYTES);
        config.max_message_size = Some(MAX_SERVER_MESSAGE_BYTES);
        // Resolve once, then share a bounded connection budget across the
        // returned addresses. Socket timeouts also cover TLS/HTTP handshake
        // I/O before the worker installs its normal polling timeouts.
        let host = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let addresses: Vec<_> = (host, port).to_socket_addrs()
            .map_err(tungstenite::Error::Io)?.collect();
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(SUBPROTOCOL),
        );
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut last_error = None;
        let mut stream = None;
        let address_count = addresses.len();
        for (index, address) in addresses.into_iter().enumerate() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else { break; };
            // Leave time for later addresses when the first route is down.
            let attempts_left = u32::try_from(address_count - index).unwrap_or(u32::MAX);
            let attempt_timeout = remaining / attempts_left;
            if attempt_timeout.is_zero() { break; }
            match TcpStream::connect_timeout(&address, attempt_timeout) {
                Ok(connected) => { stream = Some(connected); break; }
                Err(error) => last_error = Some(error),
            }
        }
        let stream = stream.ok_or_else(|| HiveMindSocketError::Transport(tungstenite::Error::Io(
            last_error.unwrap_or_else(|| std::io::Error::new(
                std::io::ErrorKind::TimedOut, "no address connected before the deadline",
            )),
        )))?;
        stream.set_nodelay(true).map_err(tungstenite::Error::Io)?;
        stream.set_read_timeout(Some(CONNECT_TIMEOUT)).map_err(tungstenite::Error::Io)?;
        stream.set_write_timeout(Some(CONNECT_TIMEOUT)).map_err(tungstenite::Error::Io)?;
        let (socket, response) = tungstenite::client_tls_with_config(
            request, stream, Some(config), None,
        ).map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => error,
            tungstenite::HandshakeError::Interrupted(_) => tungstenite::Error::Io(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "WebSocket handshake timed out"),
            ),
        })?;
        let tcp = underlying_tcp(socket.get_ref())?;
        tcp.set_read_timeout(None).map_err(tungstenite::Error::Io)?;
        tcp.set_write_timeout(None).map_err(tungstenite::Error::Io)?;
        let confirmed = response.headers().get(SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok());
        if confirmed != Some(SUBPROTOCOL) {
            return Err(HiveMindSocketError::WrongSubprotocol);
        }
        Ok(Self {
            socket, secure, game_id: None,
            pending_setup: None, failed: false,
            measurements: NativeSocketMeasurements::default(),
        })
    }

    pub fn game_id(&self) -> Option<i64> { self.game_id }
    pub fn measurements(&self) -> NativeSocketMeasurements { self.measurements }

    fn reject_protocol<T>(
        &mut self, error: HiveMindSocketError,
    ) -> Result<T, HiveMindSocketError> {
        self.failed = true;
        self.measurements.protocol_rejections += 1;
        Err(error)
    }

    pub fn is_failed(&self) -> bool { self.failed }

    pub fn ready(&self) -> bool {
        !self.failed && self.game_id.is_some() && self.pending_setup.is_none()
    }

    fn check_available(&self) -> Result<(), HiveMindSocketError> {
        if self.failed {
            Err(HiveMindSocketError::Disconnected)
        } else {
            Ok(())
        }
    }

    fn send<T: Serialize>(&mut self, request: &T)
        -> Result<(), HiveMindSocketError>
    {
        self.check_available()?;
        let json = serde_json::to_string(request)?;
        if json.len() > MAX_SERVER_MESSAGE_BYTES {
            return Err(HiveMindSocketError::ServerFrameTooLarge);
        }
        let bytes = json.len();
        if let Err(error) = self.socket.send(Message::Text(json.into())) {
            self.failed = true;
            self.measurements.transport_errors += 1;
            return Err(HiveMindSocketError::Transport(error));
        }
        self.measurements.outgoing_frames += 1;
        self.measurements.outgoing_json_bytes += bytes as u64;
        Ok(())
    }

    /// Request setup-level or reconnect-level on the ONE server connection.
    /// Save the shared hash sequence BEFORE handing the setup JSON to the
    /// socket, just as with ordinary HiveMind requests. Repeat setup-level
    /// on the same open socket for additional Levels, reusing the server Game.
    pub fn send_setup(
        &mut self,
        connection: &mut DurableHiveMindConnection,
        identity: SetupLevelIdentity<'_>,
    ) -> Result<i64, HiveMindSocketError> {
        self.check_available()?;
        if self.pending_setup.is_some() {
            return Err(HiveMindSocketError::SetupAlreadyPending);
        }
        validate_setup(&identity)?;
        if self.secure && identity.auth_ticket.map_or(true, str::is_empty) {
            return Err(HiveMindSocketError::AuthenticationRequired);
        }
        let hash = connection.next_hash()?;
        let payload = SetupLevelWire {
            message_type: identity.kind.message_type(),
            hash,
            level_id: identity.level_id,
            server_game_id: identity.server_game_id,
            user_id: identity.user_id.to_string(),
            auth_ticket: identity.auth_ticket,
            version: identity.version,
        };
        self.send(&payload)?;
        self.pending_setup = Some(PendingSetup {
            hash, kind: identity.kind, server_game_id: identity.server_game_id,
        });
        Ok(hash)
    }

    fn require_ready(&self) -> Result<(), HiveMindSocketError> {
        self.check_available()?;
        if !self.ready() {
            return Err(HiveMindSocketError::SetupRequired);
        }
        Ok(())
    }

    /// Verify this request belongs to the shared connection's original
    /// strategy session before writing. No independent transport hash map.
    pub fn send_strategy(
        &mut self,
        connection: &DurableHiveMindConnection,
        request: &GetStrategyRequest,
    ) -> Result<(), HiveMindSocketError> {
        self.require_ready()?;
        validate_strategy(connection, request)?;
        self.send(request)
    }

    pub fn send_targeting(
        &mut self,
        connection: &DurableHiveMindConnection,
        request: &GetTargetingRequest,
    ) -> Result<(), HiveMindSocketError> {
        self.require_ready()?;
        validate_targeting(connection, request)?;
        self.send(request)
    }

    /// A StoreCommands payload must be precisely the persisted original,
    /// including its original Hash. Never regenerate or retry 409 batches.
    pub fn send_store(
        &mut self,
        connection: &DurableHiveMindConnection,
        request: &StoreCommandsRequest,
    ) -> Result<(), HiveMindSocketError> {
        self.require_ready()?;
        validate_store(connection, request)?;
        self.send(request)?;
        self.measurements.store_transmissions += 1;
        Ok(())
    }

    /// After an authenticated reconnect, resend only the exact original
    /// StoreCommands hashes retained on disk. Terminal 409 reconciliation
    /// records are intentionally excluded: their successful sibling writes
    /// have already committed, so replaying the batch would double-credit.
    pub fn replay_pending_stores(
        &mut self,
        connection: &DurableHiveMindConnection,
    ) -> Result<usize, HiveMindSocketError> {
        self.require_ready()?;
        let hashes = connection.pending_store_hashes()?;
        for &hash in &hashes {
            let original = connection.retry_payload(hash)?
                .ok_or(HiveMindSocketError::InvalidRequestOwnership)?;
            self.send_store(connection, original)?;
        }
        Ok(hashes.len())
    }

    /// Bound worker read/write waits; timeout preserves tungstenite's partial
    /// receive state. The caller must still treat failed writes as ambiguous.
    pub(crate) fn set_io_timeout(&self, read: Duration, write: Duration) -> Result<(), HiveMindSocketError> {
        let tcp = underlying_tcp(self.socket.get_ref())?;
        tcp.set_read_timeout(Some(read)).map_err(tungstenite::Error::Io)?;
        tcp.set_write_timeout(Some(write)).map_err(tungstenite::Error::Io)?;
        Ok(())
    }

    pub(crate) fn send_prepared(&mut self, request: PreparedSocketRequest)
        -> Result<(), HiveMindSocketError>
    {
        match request {
            PreparedSocketRequest::Setup { hash, kind, level_id, server_game_id,
                user_id, auth_ticket, version } => {
                self.check_available()?;
                if self.pending_setup.is_some() { return Err(HiveMindSocketError::SetupAlreadyPending); }
                if self.secure && auth_ticket.as_deref().map_or(true, str::is_empty) {
                    return Err(HiveMindSocketError::AuthenticationRequired);
                }
                self.send(&SetupLevelWire { message_type: kind.message_type(), hash,
                    level_id, server_game_id, user_id: user_id.to_string(),
                    auth_ticket: auth_ticket.as_deref(), version })?;
                self.pending_setup = Some(PendingSetup {
                    hash, kind, server_game_id,
                });
                Ok(())
            }
            PreparedSocketRequest::Strategy(request) => { self.require_ready()?; self.send(&request) }
            PreparedSocketRequest::Targeting(request) => { self.require_ready()?; self.send(&request) }
            PreparedSocketRequest::Store(request) => {
                self.require_ready()?; self.send(&request)?;
                self.measurements.store_transmissions += 1; Ok(())
            }
            PreparedSocketRequest::UserDataGet(request) => {
                self.check_available()?;
                if self.secure && request.auth_ticket.as_deref().map_or(true, str::is_empty) {
                    return Err(HiveMindSocketError::AuthenticationRequired);
                }
                self.send(&request)?;
                self.measurements.user_data_reads += 1;
                Ok(())
            }
            PreparedSocketRequest::UserSettingsGet(request) => {
                self.check_available()?;
                if self.secure && request.auth_ticket.as_deref().map_or(true, str::is_empty) {
                    return Err(HiveMindSocketError::AuthenticationRequired);
                }
                self.send(&request)?;
                self.measurements.user_settings_reads += 1;
                Ok(())
            }
            PreparedSocketRequest::UserDataStore(request) => {
                self.check_available()?;
                if self.secure && request.auth_ticket.as_deref().map_or(true, str::is_empty) {
                    return Err(HiveMindSocketError::AuthenticationRequired);
                }
                self.send(&request)?;
                self.measurements.user_data_writes += 1;
                Ok(())
            }
            PreparedSocketRequest::UserDataConditionalStore(request) => {
                self.check_available()?;
                if self.secure && request.auth_ticket.as_deref().map_or(true, str::is_empty) {
                    return Err(HiveMindSocketError::AuthenticationRequired);
                }
                self.send(&request)?;
                self.measurements.user_data_writes += 1;
                Ok(())
            }
        }
    }

    /// Read one non-control message. Ping/pong servicing does not create
    /// application events. Setup responses are validated before unlocking
    /// the ordinary request stream. All other messages must be handed to
    /// NativeHostRuntime::receive_frame and/or their separate feature owner.
    pub fn read_event(&mut self) -> Result<HiveMindSocketEvent, HiveMindSocketError> {
        loop { if let Some(event) = self.poll_event()? { return Ok(event); } }
    }

    /// None is an idle read timeout, not a disconnect or a retry trigger.
    pub(crate) fn poll_event(&mut self) -> Result<Option<HiveMindSocketEvent>, HiveMindSocketError> {
        self.check_available()?;
        for _ in 0..MAX_CONTROL_FRAMES_PER_POLL {
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(ref error)) if matches!(error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Ok(None),
                Err(error) => {
                    self.failed = true;
                    self.measurements.transport_errors += 1;
                    return Err(HiveMindSocketError::Transport(error));
                }
            };
            let frame = match message {
                Message::Text(text) => text.into_bytes(),
                Message::Ping(_) | Message::Pong(_) => {
                    if let Err(error) = self.socket.flush() {
                        self.failed = true;
                        self.measurements.transport_errors += 1;
                        return Err(HiveMindSocketError::Transport(error));
                    }
                    continue;
                }
                Message::Close(_) => {
                    self.failed = true;
                    return Err(HiveMindSocketError::Disconnected);
                }
                Message::Binary(_) | Message::Frame(_) =>
                    return self.reject_protocol(
                        HiveMindSocketError::InvalidServerFrame,
                    ),
            };
            if frame.len() > MAX_SERVER_MESSAGE_BYTES {
                return self.reject_protocol(HiveMindSocketError::ServerFrameTooLarge);
            }
            self.measurements.incoming_frames += 1;
            self.measurements.incoming_json_bytes += frame.len() as u64;
            let response: ServerResponseIdentity = match serde_json::from_slice(&frame) {
                Ok(value) => value,
                Err(error) => return self.reject_protocol(HiveMindSocketError::Json(error)),
            };
            if self.pending_setup.is_some_and(|pending| pending.hash == response.hash) &&
                !matches!(response.message_type.as_str(), "setup-level" | "reconnect-level")
            {
                return self.reject_protocol(HiveMindSocketError::UnexpectedSetupResponse);
            }
            let is_setup = matches!(
                response.message_type.as_str(),
                "setup-level" | "reconnect-level",
            );
            if is_setup {
                let Some(pending) = self.pending_setup else {
                    return self.reject_protocol(HiveMindSocketError::UnexpectedSetupResponse);
                };
                if response.hash != pending.hash ||
                    response.message_type != pending.kind.message_type()
                {
                    return self.reject_protocol(HiveMindSocketError::UnexpectedSetupResponse);
                }
                let ack: SetupServerResponse = match serde_json::from_slice(&frame) {
                    Ok(value) => value,
                    Err(error) => return self.reject_protocol(HiveMindSocketError::Json(error)),
                };
                if ack.hash != pending.hash ||
                    ack.message_type != pending.kind.message_type()
                {
                    self.failed = true;
                    return Err(HiveMindSocketError::UnexpectedSetupResponse);
                }
                if ack.status != 200 {
                    return self.reject_protocol(HiveMindSocketError::SetupRejected(ack.status));
                }
                let Some(id) = ack.game_id
                    .filter(|&id| id > 0 && id <= MAX_SAFE_REQUEST_HASH) else {
                    return self.reject_protocol(HiveMindSocketError::InvalidServerFrame);
                };
                // The first reconnect response must identify precisely
                // the saved server Game, not merely any authenticated
                // positive ID. Later setup-levels on this same socket
                // must remain bound to that identical Game as well.
                if (pending.kind == SetupKind::Reconnect &&
                    pending.server_game_id != id) ||
                    self.game_id.is_some_and(|original| original != id)
                {
                    return self.reject_protocol(HiveMindSocketError::MismatchedServerGame);
                }
                self.pending_setup = None;
                self.game_id = Some(id);
                self.measurements.setup_accepted += 1;
                return Ok(Some(HiveMindSocketEvent::SetupAccepted {
                    request_hash: pending.hash, server_game_id: id,
                }));
            }
            return Ok(Some(HiveMindSocketEvent::ServerFrame {
                request_hash: response.hash, message_type: response.message_type, frame,
            }));
        }
        Ok(None)
    }

    /// Call DurableHiveMindConnection::retire_socket after loss, retaining
    /// StoreCommands pending outcomes for their next authenticated socket.
    /// Used only after the owner drains outstanding application requests.
    pub(crate) fn close_and_wait(&mut self, timeout: Duration) -> Result<(), HiveMindSocketError> {
        let deadline = std::time::Instant::now() + timeout;
        self.close()?;
        loop {
            if std::time::Instant::now() >= deadline {
                return Err(HiveMindSocketError::CloseHandshakeTimedOut);
            }
            match self.socket.read() {
                Ok(Message::Close(_)) => return Ok(()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref error)) if matches!(error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(error) => return Err(HiveMindSocketError::Transport(error)),
            }
        }
    }

    pub fn close(&mut self) -> Result<(), HiveMindSocketError> {
        self.failed = true;
        self.socket.close(None)?;
        Ok(())
    }
}
