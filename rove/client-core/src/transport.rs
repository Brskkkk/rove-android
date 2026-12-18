//! Bounded RUPP routing and Quinn socket support for the Rust transport.
//!
//! Inputs are supplied by the allocation/join layer. This module does not
//! create credentials or tokens, emulate trust decisions, or synthesize game
//! replies. HTTP/3 and WebTransport sessions are implemented by a minimally
//! patched, pinned `wtransport` client over the allocation-scoped Quinn socket.

use crate::channels::{parse_rupp, ChannelError, RuppPacket};
use std::net::{Ipv4Addr, SocketAddr};

#[cfg(feature = "transport")]
pub use quinn::Endpoint as QuicEndpoint;
#[cfg(feature = "transport")]
pub use wtransport::Connection;

/// Close a Quinn endpoint cleanly without requiring downstream crates to depend
/// directly on `quinn`.
#[cfg(feature = "transport")]
pub fn close_endpoint(endpoint: &quinn::Endpoint, error_code: u32, reason: &[u8]) {
    endpoint.close(quinn::VarInt::from_u32(error_code), reason);
}

#[cfg(feature = "transport")]
pub mod delivery;

pub mod capture;

pub const MAX_UDP_DATAGRAM: usize = 65_535;
pub const DEFAULT_MAX_SESSION_BYTES: u64 = u64::MAX;
pub const DEFAULT_MAX_SESSION_DATAGRAMS: u64 = u64::MAX;

/// Native Roblox QUIC transport ALPN protocol identifier (`RBX::RbxTransport`).
pub const RBX_TRANSPORT_ALPN: &[u8] = b"rbx-rtcio";
/// Minimal `rove` capability bit requesting bytecode range `(13, 14)` (bit 20).
pub const CAPABILITY_BYTECODE_RANGE: u64 = 0x10_0000;
/// Extended `rove` capability bitmask accepted by WebTransport validation.
pub const CAPABILITY_ROVE_EXTENDED: u64 = 0x1_0000_0010_0000;
/// Player `RbxTransport` capability mask (`0x0220_0100_0040_1001` default ORed
/// with `CAPABILITY_BYTECODE_RANGE` so bytecode range `(13, 14)` is negotiated).
pub const CAPABILITY_RBX_TRANSPORT_PLAYER: u64 = 0x0220_0100_0050_1001;
/// Live-verified Studio 0.746 `RbxTransport` TLS `0xff00` capability mask
/// (matches `crates/rustudio-net/src/transport.rs`; includes bit 20).
pub const CAPABILITY_RBX_TRANSPORT_STUDIO: u64 = 0x000d_d3e7_50f3_0892;

/// Candidate client capability masks tried in order for native `rbx-rtcio`
/// live joins (minimal `rove` mask first, then Player and Studio masks).
pub const RBX_TRANSPORT_CAPABILITY_CANDIDATES: &[u64] = &[
    CAPABILITY_BYTECODE_RANGE,
    CAPABILITY_RBX_TRANSPORT_PLAYER,
    CAPABILITY_RBX_TRANSPORT_STUDIO,
];

/// Returns whether `mask` is one of the locally implemented/supported transport
/// capability offers.
pub const fn is_supported_capability_mask(mask: u64) -> bool {
    matches!(
        mask,
        0 | CAPABILITY_BYTECODE_RANGE
            | CAPABILITY_ROVE_EXTENDED
            | CAPABILITY_RBX_TRANSPORT_PLAYER
            | CAPABILITY_RBX_TRANSPORT_STUDIO
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    InvalidToken,
    InvalidEndpoint,
    InvalidCertificatePins,
    InvalidCertificateTime,
    InvalidCertificatePolicy,
    InvalidCapabilities,
    UnexpectedDestination,
    DatagramTooLarge,
    TrafficLimit,
    SessionRejected,
    InvalidServerCapabilities,
    StreamFailure,
    StreamReset { code: u64 },
    StreamNotConnected,
    StreamProtocolError,
    DatagramFailure,
    Routing(ChannelError),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StreamReset { code } => write!(f, "reliable stream reset (code: {code})"),
            Self::StreamNotConnected => f.write_str("reliable stream connection ended"),
            Self::StreamProtocolError => f.write_str("reliable stream protocol error"),
            Self::InvalidToken => f.write_str("expected a 16-byte issued routing token"),
            Self::InvalidEndpoint => f.write_str("invalid allocated IPv4 endpoint"),
            Self::InvalidCertificatePins => {
                f.write_str("missing or mismatched allocated certificate hashes")
            }
            Self::InvalidCertificateTime => {
                f.write_str("pinned certificate is outside its validity period")
            }
            Self::InvalidCertificatePolicy => {
                f.write_str("pinned certificate failed WebTransport certificate validation")
            }
            Self::InvalidCapabilities => {
                f.write_str("unimplemented transport capability requested")
            }
            Self::UnexpectedDestination => {
                f.write_str("refused an unallocated transport destination")
            }
            Self::DatagramTooLarge => f.write_str("UDP datagram exceeds configured bound"),
            Self::TrafficLimit => f.write_str("transport session traffic limit reached"),
            Self::SessionRejected => f.write_str("WebTransport session negotiation failed"),
            Self::InvalidServerCapabilities => {
                f.write_str("server capability response is missing or invalid")
            }
            Self::StreamFailure => f.write_str("WebTransport reliable stream failed"),
            Self::DatagramFailure => f.write_str("WebTransport datagram failed"),
            Self::Routing(error) => write!(f, "invalid routing envelope: {error}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<ChannelError> for TransportError {
    fn from(value: ChannelError) -> Self {
        Self::Routing(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Initial = 1,
    Rotated = 2,
}

/// Allocation inputs already validated by the HTTPS join path.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedAllocation {
    pub endpoint: SocketAddr,
    pub backend: Ipv4Addr,
    pub token: [u8; 16],
    pub certificate_sha256: Vec<[u8; 32]>,
    /// Implemented client features offered for intersection with the server.
    /// This is local configuration, not an assertion about server features.
    pub capabilities: u64,
}

impl std::fmt::Debug for IssuedAllocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedAllocation")
            .field("endpoint", &self.endpoint)
            .field("backend", &self.backend)
            .field("token", &"[REDACTED]")
            .field("certificate_pin_count", &self.certificate_sha256.len())
            .field("capabilities", &format_args!("{:016x}", self.capabilities))
            .finish()
    }
}

impl IssuedAllocation {
    pub fn validate(&self) -> Result<(), TransportError> {
        let endpoint_ipv4 = match self.endpoint {
            SocketAddr::V4(address) => *address.ip(),
            SocketAddr::V6(_) => return Err(TransportError::InvalidEndpoint),
        };
        // Servers without udmux fronting publish public host addresses, so a
        // private backend is no longer required; only unusable ones reject.
        if !self.endpoint.is_ipv4()
            || self.endpoint.port() == 0
            || endpoint_ipv4.is_unspecified()
            || endpoint_ipv4.is_multicast()
            || self.backend.is_unspecified()
            || self.backend.is_multicast()
            || !is_supported_capability_mask(self.capabilities)
        {
            return if !is_supported_capability_mask(self.capabilities) {
                Err(TransportError::InvalidCapabilities)
            } else {
                Err(TransportError::InvalidEndpoint)
            };
        }
        if self.certificate_sha256.is_empty() {
            return Err(TransportError::InvalidCertificatePins);
        }
        Ok(())
    }

    /// True when the dial endpoint is the backend itself and no non-zero
    /// UDMUX routing token was issued (direct-to-RCC candidate).
    pub fn is_direct_without_token(&self) -> bool {
        self.endpoint.ip() == std::net::IpAddr::V4(self.backend) && self.token == [0u8; 16]
    }
}

/// Transport counters. Send counters advance only after a successful UDP send;
/// receive counters advance after an accepted datagram is unwrapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransportStats {
    pub datagrams_sent: u64,
    pub datagrams_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub token_rotations: u64,
}

/// RUPP envelope state. The endpoint is pinned to the issued allocation even
/// when a direct peer reply arrives from a different UDP source address.
/// Keeping that mapping matches the existing QUIC input path and prevents an
/// unallocated socket send.
#[derive(Clone)]
pub struct RuppTransport {
    endpoint: SocketAddr,
    backend: Ipv4Addr,
    token: [u8; 16],
    header: Vec<u8>,
    token_kind: TokenKind,
    stats: TransportStats,
    max_datagrams: u64,
    max_bytes: u64,
}

impl std::fmt::Debug for RuppTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuppTransport")
            .field("endpoint", &self.endpoint)
            .field("backend", &self.backend)
            .field("token", &"[REDACTED]")
            .field("header", &"[REDACTED]")
            .field("token_kind", &self.token_kind)
            .field("stats", &self.stats)
            .field("max_datagrams", &self.max_datagrams)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

impl RuppTransport {
    pub fn new(allocation: &IssuedAllocation) -> Result<Self, TransportError> {
        allocation.validate()?;
        let header = encode_client_header(
            &allocation.token,
            allocation.backend,
            allocation.endpoint.port(),
            TokenKind::Initial,
        )?;
        Ok(Self {
            endpoint: allocation.endpoint,
            backend: allocation.backend,
            token: allocation.token,
            header,
            token_kind: TokenKind::Initial,
            stats: TransportStats::default(),
            max_datagrams: DEFAULT_MAX_SESSION_DATAGRAMS,
            max_bytes: DEFAULT_MAX_SESSION_BYTES,
        })
    }

    /// Configure a finite observation budget. Passing `None` removes that
    /// particular limit; a caller must make that opt-in explicit.
    pub fn with_limits(mut self, datagrams: Option<u64>, bytes: Option<u64>) -> Self {
        self.max_datagrams = datagrams.unwrap_or(u64::MAX);
        self.max_bytes = bytes.unwrap_or(u64::MAX);
        self
    }

    /// Send raw QUIC datagrams without prepending a RUPP relay prefix (used
    /// when dialing an RCC server directly without a UDMUX relay).
    pub fn without_rupp_prefix(mut self) -> Self {
        self.header.clear();
        self
    }

    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    pub fn stats(&self) -> TransportStats {
        self.stats
    }

    pub fn issued_header(&self) -> &[u8] {
        &self.header
    }

    pub fn token_kind(&self) -> TokenKind {
        self.token_kind
    }

    /// Add the current routing envelope before Quinn passes a packet to UDP.
    pub fn wrap_outgoing(
        &mut self,
        destination: SocketAddr,
        quic_packet: &[u8],
    ) -> Result<Vec<u8>, TransportError> {
        if destination != self.endpoint {
            return Err(TransportError::UnexpectedDestination);
        }
        if self.stats.datagrams_sent >= self.max_datagrams
            || self
                .stats
                .bytes_sent
                .saturating_add(quic_packet.len() as u64)
                > self.max_bytes
        {
            return Err(TransportError::TrafficLimit);
        }
        let size = self.header.len().saturating_add(quic_packet.len());
        if size > MAX_UDP_DATAGRAM {
            return Err(TransportError::DatagramTooLarge);
        }
        let mut datagram = Vec::with_capacity(size);
        datagram.extend_from_slice(&self.header);
        datagram.extend_from_slice(quic_packet);
        Ok(datagram)
    }

    /// Record a successful socket send after `wrap_outgoing` has succeeded.
    pub fn record_send_success(&mut self, quic_payload_bytes: usize) {
        self.stats.datagrams_sent = self.stats.datagrams_sent.saturating_add(1);
        self.stats.bytes_sent = self
            .stats
            .bytes_sent
            .saturating_add(quic_payload_bytes as u64);
    }

    /// Strip a peer routing envelope and return only QUIC bytes. Rotation is
    /// accepted solely from the observed issued token TLV (field 1, kind 2,
    /// exactly 16 token bytes), and the replacement header retains the same
    /// backend and allocated port.
    pub fn unwrap_incoming<'a>(
        &mut self,
        datagram: &'a [u8],
    ) -> Result<InboundDatagram<'a>, TransportError> {
        if datagram.len() > MAX_UDP_DATAGRAM {
            return Err(TransportError::DatagramTooLarge);
        }
        let routing = parse_rupp(datagram)?;
        let mut payload = datagram;
        let mut token_rotation = false;
        if let Some(packet) = routing {
            payload = packet.payload;
            token_rotation = self.observe_routing(&packet)?;
        }
        if self.stats.datagrams_received >= self.max_datagrams
            || self
                .stats
                .bytes_received
                .saturating_add(payload.len() as u64)
                > self.max_bytes
        {
            return Err(TransportError::TrafficLimit);
        }
        self.stats.datagrams_received += 1;
        self.stats.bytes_received = self
            .stats
            .bytes_received
            .saturating_add(payload.len() as u64);
        Ok(InboundDatagram {
            quic_packet: payload,
            token_rotated: token_rotation,
        })
    }

    fn observe_routing(&mut self, routing: &RuppPacket<'_>) -> Result<bool, TransportError> {
        let mut rotated = false;
        for field in &routing.fields {
            if field.kind == 1 && field.value.len() == 17 && field.value[0] == 2 {
                let token: [u8; 16] = field.value[1..]
                    .try_into()
                    .map_err(|_| TransportError::InvalidToken)?;
                if token != self.token {
                    self.header = encode_client_header(
                        &token,
                        self.backend,
                        self.endpoint.port(),
                        TokenKind::Rotated,
                    )?;
                    self.token = token;
                    self.token_kind = TokenKind::Rotated;
                    self.stats.token_rotations += 1;
                    rotated = true;
                }
            }
        }
        Ok(rotated)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InboundDatagram<'a> {
    pub quic_packet: &'a [u8],
    pub token_rotated: bool,
}

impl std::fmt::Debug for InboundDatagram<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboundDatagram")
            .field("quic_packet_bytes", &self.quic_packet.len())
            .field("token_rotated", &self.token_rotated)
            .finish()
    }
}

pub fn encode_client_header(
    token: &[u8],
    backend: Ipv4Addr,
    port: u16,
    kind: TokenKind,
) -> Result<Vec<u8>, TransportError> {
    if token.len() != 16 {
        return Err(TransportError::InvalidToken);
    }
    if port == 0 || backend.is_unspecified() {
        return Err(TransportError::InvalidEndpoint);
    }
    let mut result = Vec::with_capacity(31);
    result.extend_from_slice(&[1, 0, 0, 31, 1, 17, kind as u8]);
    result.extend_from_slice(token);
    result.extend_from_slice(&[2, 6]);
    result.extend_from_slice(&backend.octets());
    result.extend_from_slice(&port.to_be_bytes());
    Ok(result)
}

/// Report the implemented WebTransport client stack used by this module.
pub const fn webtransport_client_support() -> WebTransportClientSupport {
    WebTransportClientSupport::SupportedByPinnedWtransport
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebTransportClientSupport {
    SupportedByPinnedWtransport,
}

#[cfg(feature = "transport")]
pub mod session;

/// Bounded, non-secret close metadata for user-facing transport diagnostics.
/// Peer-controlled reason bytes are deliberately not copied into logs.
#[cfg(feature = "transport")]
pub fn close_metadata(error: &wtransport::error::ConnectionError) -> (&'static str, Option<u64>) {
    use wtransport::error::ConnectionError;
    match error {
        ConnectionError::ConnectionClosed(_) => ("peer_transport_close", None),
        ConnectionError::ApplicationClosed(close) => {
            ("peer_application_close", Some(close.code().into_inner()))
        }
        ConnectionError::LocallyClosed => ("locally_closed", None),
        ConnectionError::LocalH3Error(_) => ("local_http3_error", None),
        ConnectionError::TimedOut => ("transport_timed_out", None),
        ConnectionError::QuicProto(_) => ("quic_protocol_error", None),
        ConnectionError::CidsExhausted => ("connection_ids_exhausted", None),
    }
}

/// The HTTP/3 driver's own record of why it ended the connection. Its
/// protocol errors and a CLOSE_WEBTRANSPORT_SESSION capsule both close the
/// QUIC connection locally, so `close_metadata` alone says `locally_closed`.
#[cfg(feature = "transport")]
pub fn take_driver_notes() -> Vec<String> {
    wtransport::diagnostics::take_notes()
}

/// Which underlying QUIC session framing is active on a [`SessionConnection`].
#[cfg(feature = "transport")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    /// Native Roblox QUIC transport (`ALPN = "rbx-rtcio"`, TLS extension `0xff00`).
    RbxTransport,
    /// HTTP/3 WebTransport (`ALPN = "h3"`, `CONNECT /wt?X-Rbx-Capabilities=...`).
    WebTransport,
}

#[cfg(feature = "transport")]
impl std::fmt::Display for TransportKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RbxTransport => f.write_str("rbx-rtcio"),
            Self::WebTransport => f.write_str("webtransport-h3"),
        }
    }
}

/// Client/server capability masks negotiated for a live session.
#[cfg(feature = "transport")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegotiatedCapabilities {
    pub client_offered: u64,
    /// `None` when a native `rbx-rtcio` server accepts `ClientHello` `0xff00`
    /// without echoing `0xff00` in TLS 1.3 `EncryptedExtensions`.
    pub server_advertised: Option<u64>,
    pub negotiated: u64,
}

/// A live transport connection supporting both native Roblox `RbxTransport`
/// (`ALPN = "rbx-rtcio"` over raw QUIC streams and datagrams) and HTTP/3
/// WebTransport (`wtransport::Connection`).
#[cfg(feature = "transport")]
#[derive(Clone, Debug)]
pub enum SessionConnection {
    RbxTransport {
        connection: quinn::Connection,
        capabilities: NegotiatedCapabilities,
    },
    WebTransport(wtransport::Connection),
}

#[cfg(feature = "transport")]
impl SessionConnection {
    pub fn kind(&self) -> TransportKind {
        match self {
            Self::RbxTransport { .. } => TransportKind::RbxTransport,
            Self::WebTransport(_) => TransportKind::WebTransport,
        }
    }

    pub fn quic_connection(&self) -> &quinn::Connection {
        match self {
            Self::RbxTransport { connection, .. } => connection,
            Self::WebTransport(connection) => connection.quic_connection(),
        }
    }

    pub fn negotiated_capabilities(&self) -> Option<NegotiatedCapabilities> {
        match self {
            Self::RbxTransport { capabilities, .. } => Some(*capabilities),
            Self::WebTransport(connection) => {
                connection.capability_negotiation().map(|caps| NegotiatedCapabilities {
                    client_offered: caps.client_offered(),
                    server_advertised: Some(caps.server_advertised()),
                    negotiated: caps.negotiated(),
                })
            }
        }
    }

    pub fn close(&self, error_code: u32, reason: &[u8]) {
        match self {
            Self::RbxTransport { connection, .. } => {
                connection.close(quinn::VarInt::from_u32(error_code), reason);
            }
            Self::WebTransport(connection) => {
                connection.close(error_code.into(), reason);
            }
        }
    }

    pub async fn closed(&self) {
        match self {
            Self::RbxTransport { connection, .. } => {
                let _ = connection.closed().await;
            }
            Self::WebTransport(connection) => {
                let _ = connection.closed().await;
            }
        }
    }

    pub fn current_close_metadata(&self) -> Option<(&'static str, Option<u64>)> {
        quic_close_metadata(self.quic_connection())
    }

    pub fn driver_notes(&self) -> Vec<String> {
        match self {
            Self::RbxTransport { .. } => Vec::new(),
            Self::WebTransport(_) => take_driver_notes(),
        }
    }
}

#[cfg(feature = "transport")]
impl From<wtransport::Connection> for SessionConnection {
    fn from(connection: wtransport::Connection) -> Self {
        Self::WebTransport(connection)
    }
}

/// Adapter trait allowing [`session`] and [`delivery`] helpers to accept either
/// a [`SessionConnection`] or a legacy `&wtransport::Connection`.
#[cfg(feature = "transport")]
pub trait AsSessionConnection {
    fn to_session_connection(&self) -> SessionConnection;
}

#[cfg(feature = "transport")]
impl AsSessionConnection for SessionConnection {
    fn to_session_connection(&self) -> SessionConnection {
        self.clone()
    }
}

#[cfg(feature = "transport")]
impl AsSessionConnection for wtransport::Connection {
    fn to_session_connection(&self) -> SessionConnection {
        SessionConnection::WebTransport(self.clone())
    }
}

#[cfg(feature = "transport")]
fn quic_close_metadata(connection: &quinn::Connection) -> Option<(&'static str, Option<u64>)> {
    connection.close_reason().map(|error| match error {
        quinn::ConnectionError::ConnectionClosed(close) => {
            ("peer_transport_close", Some(close.error_code.into()))
        }
        quinn::ConnectionError::ApplicationClosed(close) => {
            ("peer_application_close", Some(close.error_code.into()))
        }
        quinn::ConnectionError::TransportError(error) => {
            ("quic_protocol_error", Some(error.code.into()))
        }
        quinn::ConnectionError::TimedOut => ("transport_timed_out", None),
        quinn::ConnectionError::LocallyClosed => ("locally_closed", None),
        quinn::ConnectionError::CidsExhausted => ("connection_ids_exhausted", None),
        quinn::ConnectionError::VersionMismatch => ("quic_version_mismatch", None),
        quinn::ConnectionError::Reset => ("peer_stateless_reset", None),
    })
}

/// Sample an already observed QUIC close before requesting local shutdown.
/// This preserves numeric peer transport codes without exposing reason text.
#[cfg(feature = "transport")]
pub fn current_close_metadata(connection: &wtransport::Connection) -> Option<(&'static str, Option<u64>)> {
    quic_close_metadata(connection.quic_connection())
}

#[cfg(feature = "transport")]
mod quinn_socket {
    use super::*;
    use quinn::{
        udp::{RecvMeta, Transmit},
        AsyncUdpSocket, UdpPoller,
    };
    use std::{
        fmt,
        io::{self, IoSliceMut},
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };
    use tokio::net::UdpSocket;

    /// A single-datagram socket adapter that inserts/removes the allocation's
    /// RUPP routing header. It binds only an ephemeral local UDP port and only
    /// sends to the fixed allocation endpoint.
    pub struct RuppUdpSocket {
        io: Arc<UdpSocket>,
        route: Mutex<RuppTransport>,
    }

    impl fmt::Debug for RuppUdpSocket {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RuppUdpSocket")
                .field("local_addr", &self.io.local_addr())
                .finish_non_exhaustive()
        }
    }

    /// RFC 4594 §4.3 Real-Time Interactive (online gaming): DSCP CS4 (`32 << 2 = 0x80`).
    /// Maps to Wi-Fi WMM `AC_VI` under RFC 8325 / Linux `cfg80211_classify8021d` while
    /// keeping the lower 2 ECN bits cleared (`0b00`) so QUIC ECN probing is unaffected.
    #[cfg_attr(not(unix), allow(dead_code))]
    const DEFAULT_GAMING_TOS: i32 = 0x80;

    /// Best-effort UDP kernel socket buffer target (1 MiB) so join / replication bursts
    /// do not drop datagrams in the default small mobile socket queue.
    #[cfg(unix)]
    const UDP_SOCKET_BUF_BYTES: i32 = 1024 * 1024;

    /// Parse `RUSTUDIO_NET_TOS` override (accepts named DSCP presets or decimal / `0x` hex).
    /// Always clears the lower 2 ECN bits so QUIC ECN signalling is preserved.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn parse_gaming_tos(raw: Option<&str>) -> Option<i32> {
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Some(DEFAULT_GAMING_TOS);
        };
        let lower = raw.to_ascii_lowercase();
        let val = match lower.as_str() {
            "off" | "none" | "default" | "cs0" => return None,
            "gaming" | "interactive" | "cs4" => 0x80,
            "af41" => 0x88,
            "cs5" => 0xA0,
            "ef" | "voice" => 0xB8,
            "lowdelay" => 0x10,
            s => {
                let parsed = if let Some(hex) = s.strip_prefix("0x") {
                    u8::from_str_radix(hex, 16).ok()
                } else {
                    s.parse::<u8>().ok()
                };
                match parsed {
                    Some(v) => i32::from(v),
                    None => DEFAULT_GAMING_TOS,
                }
            }
        };
        let masked = val & !0x03;
        if masked == 0 { None } else { Some(masked) }
    }

    /// Best-effort gaming QoS (IP_TOS / IPV6_TCLASS) and UDP buffer sizing on the RUPP socket.
    pub(super) fn configure_gaming_udp_socket(socket: &std::net::UdpSocket, is_ipv4: bool) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = socket.as_raw_fd();
            let env_val = std::env::var("RUSTUDIO_NET_TOS").ok();
            if let Some(tos) = parse_gaming_tos(env_val.as_deref()) {
                let val: libc::c_int = tos;
                let (level, opt) = if is_ipv4 {
                    (libc::IPPROTO_IP, libc::IP_TOS)
                } else {
                    (libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
                };
                // SAFETY: `fd` is a live UDP socket owned by `socket`, and `val` is a valid `c_int`.
                let _ = unsafe {
                    libc::setsockopt(
                        fd,
                        level,
                        opt,
                        (&val as *const libc::c_int).cast::<libc::c_void>(),
                        std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                    )
                };
            }
            let buf: libc::c_int = UDP_SOCKET_BUF_BYTES;
            for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
                // SAFETY: `fd` is a live UDP socket owned by `socket`, and `buf` is a valid `c_int`.
                let _ = unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        opt,
                        (&buf as *const libc::c_int).cast::<libc::c_void>(),
                        std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                    )
                };
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (socket, is_ipv4);
        }
    }

    impl RuppUdpSocket {
        pub async fn bind(allocation: &IssuedAllocation) -> Result<Arc<Self>, TransportError> {
            Self::bind_detailed(allocation).await.map_err(|(kind, _)| kind)
        }

        pub(crate) async fn bind_detailed(
            allocation: &IssuedAllocation,
        ) -> Result<Arc<Self>, (TransportError, Option<String>)> {
            Self::bind_detailed_with_rupp(allocation, true).await
        }

        pub(crate) async fn bind_detailed_with_rupp(
            allocation: &IssuedAllocation,
            use_rupp: bool,
        ) -> Result<Arc<Self>, (TransportError, Option<String>)> {
            let mut route = RuppTransport::new(allocation).map_err(|kind| (kind, None))?;
            if !use_rupp {
                route = route.without_rupp_prefix();
            }
            let is_ipv4 = allocation.endpoint.is_ipv4();
            let socket = std::net::UdpSocket::bind(if is_ipv4 {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            })
            .map_err(|e| {
                (
                    TransportError::InvalidEndpoint,
                    Some(format!("UDP socket bind failed: {e}")),
                )
            })?;
            configure_gaming_udp_socket(&socket, is_ipv4);
            socket.set_nonblocking(true).map_err(|e| {
                (
                    TransportError::InvalidEndpoint,
                    Some(format!("UDP nonblocking failed: {e}")),
                )
            })?;
            let io = UdpSocket::from_std(socket).map_err(|e| {
                (
                    TransportError::InvalidEndpoint,
                    Some(format!("UDP tokio attach failed: {e}")),
                )
            })?;
            Ok(Arc::new(Self {
                io: Arc::new(io),
                route: Mutex::new(route),
            }))
        }

        pub fn stats(&self) -> TransportStats {
            self.route.lock().expect("RUPP mutex poisoned").stats()
        }
    }

    struct SendPoller(Arc<UdpSocket>);

    impl fmt::Debug for SendPoller {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("RuppUdpSendPoller")
        }
    }

    impl UdpPoller for SendPoller {
        fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.0.poll_send_ready(cx)
        }
    }

    impl AsyncUdpSocket for RuppUdpSocket {
        fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
            Box::pin(SendPoller(self.io.clone()))
        }

        fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
            if transmit.segment_size.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "GSO is unsupported",
                ));
            }
            let mut route = self
                .route
                .lock()
                .map_err(|_| io::Error::other("RUPP state poisoned"))?;
            let datagram = route
                .wrap_outgoing(transmit.destination, transmit.contents)
                .map_err(to_io_error)?;
            match self.io.try_send_to(&datagram, transmit.destination) {
                Ok(written) if written == datagram.len() => {
                    route.record_send_success(transmit.contents.len());
                    Ok(())
                }
                Ok(_) => Err(io::Error::new(io::ErrorKind::WriteZero, "short UDP send")),
                Err(error) => Err(error),
            }
        }

        fn poll_recv(
            &self,
            cx: &mut Context<'_>,
            bufs: &mut [IoSliceMut<'_>],
            meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            let (Some(buffer), Some(metadata)) = (bufs.first_mut(), meta.first_mut()) else {
                return Poll::Ready(Ok(0));
            };
            loop {
                match self.io.poll_recv_ready(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) => {}
                }
                let mut packet = [0u8; MAX_UDP_DATAGRAM];
                let (length, source) = match self.io.try_recv_from(&mut packet) {
                    Ok(result) => result,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) => return Poll::Ready(Err(error)),
                };
                let inbound = match self
                    .route
                    .lock()
                    .map_err(|_| io::Error::other("RUPP state poisoned"))
                    .and_then(|mut route| {
                        route
                            .unwrap_incoming(&packet[..length])
                            .map_err(to_io_error)
                    }) {
                    Ok(packet) => packet,
                    // Malformed/oversized envelopes are dropped, as UDP loss,
                    // instead of turning one bad datagram into a connection error.
                    Err(_) => continue,
                };
                if inbound.quic_packet.len() > buffer.len() {
                    continue;
                }
                buffer[..inbound.quic_packet.len()].copy_from_slice(inbound.quic_packet);
                *metadata = RecvMeta {
                    // Quinn's peer tuple remains the issued allocation even if
                    // a backend replies from a different route address.
                    addr: self.route.lock().expect("RUPP mutex poisoned").endpoint(),
                    len: inbound.quic_packet.len(),
                    stride: inbound.quic_packet.len(),
                    ecn: None,
                    dst_ip: None,
                };
                let _ = source;
                return Poll::Ready(Ok(1));
            }
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            self.io.local_addr()
        }

        fn max_transmit_segments(&self) -> usize {
            1
        }

        fn max_receive_segments(&self) -> usize {
            1
        }

        fn may_fragment(&self) -> bool {
            true
        }
    }

    fn to_io_error(error: TransportError) -> io::Error {
        let kind = match error {
            TransportError::UnexpectedDestination => io::ErrorKind::PermissionDenied,
            TransportError::TrafficLimit | TransportError::DatagramTooLarge => io::ErrorKind::Other,
            _ => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, error)
    }

    pub use RuppUdpSocket as Socket;
}

#[cfg(feature = "transport")]
pub use quinn_socket::Socket as RuppUdpSocket;

/// Create a Quinn endpoint with the supplied allocation-scoped RUPP socket and
/// certificate pins. The caller can pass this endpoint to `wtransport` to
/// negotiate a real WebTransport session.
#[cfg(feature = "transport")]
pub async fn create_quinn_endpoint(
    allocation: &IssuedAllocation,
) -> Result<(quinn::Endpoint, std::sync::Arc<RuppUdpSocket>), TransportError> {
    let (endpoint, socket, _) = build_quinn_endpoint(allocation, None).await?;
    Ok((endpoint, socket))
}

/// A WebTransport connect failure with a non-secret diagnostic detail
/// (HTTP/3 status code, capability header diagnostic, QUIC close reason,
/// or UDP socket OS error).
#[cfg(feature = "transport")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectError {
    pub kind: TransportError,
    pub detail: Option<String>,
}

#[cfg(feature = "transport")]
impl ConnectError {
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            TransportError::SessionRejected | TransportError::InvalidServerCapabilities
        ) || (self.kind == TransportError::InvalidEndpoint && self.detail.is_some())
    }

    /// True when the peer explicitly rejected our offered TLS ALPN protocol
    /// (TLS alert 120 `no_application_protocol`), indicating this endpoint
    /// does not speak that transport framing.
    pub fn is_alpn_rejected(&self) -> bool {
        let Some(detail) = self.detail.as_deref() else {
            return false;
        };
        let lower = detail.to_ascii_lowercase();
        lower.contains("no application protocol")
            || lower.contains("no_application_protocol")
            || lower.contains("error 120")
            || lower.contains("doesn't support any known protocol")
    }
}

#[cfg(feature = "transport")]
impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(detail) => write!(f, "{} ({detail})", self.kind),
            None => write!(f, "{}", self.kind),
        }
    }
}

#[cfg(feature = "transport")]
impl std::error::Error for ConnectError {}

#[cfg(feature = "transport")]
async fn build_quinn_endpoint_detailed(
    allocation: &IssuedAllocation,
    delivery: Option<std::sync::Arc<delivery::DatagramDelivery>>,
) -> Result<
    (
        quinn::Endpoint,
        std::sync::Arc<RuppUdpSocket>,
        std::sync::Arc<std::sync::atomic::AtomicU8>,
    ),
    ConnectError,
> {
    allocation.validate().map_err(|kind| ConnectError {
        kind,
        detail: None,
    })?;
    let socket = RuppUdpSocket::bind_detailed(allocation)
        .await
        .map_err(|(kind, detail)| ConnectError { kind, detail })?;
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let certificate_failure = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let verifier = std::sync::Arc::new(PinnedServerVerifier {
        pins: allocation.certificate_sha256.clone(),
        policy: wtransport::tls::client::ServerHashVerification::new(
            allocation
                .certificate_sha256
                .iter()
                .copied()
                .map(wtransport::tls::Sha256Digest::new),
        ),
        provider: provider.clone(),
        certificate_failure: certificate_failure.clone(),
    });
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| ConnectError {
            kind: TransportError::InvalidCertificatePins,
            detail: None,
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|_| {
        ConnectError {
            kind: TransportError::InvalidCertificatePins,
            detail: None,
        }
    })?;
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_observer(delivery.map(|d| d as std::sync::Arc<dyn quinn_proto::DatagramObserver>));
    transport
        .receive_window(quinn::VarInt::from_u32(32 * 1024 * 1024))
        .stream_receive_window(quinn::VarInt::from_u32(4 * 1024 * 1024))
        // Real-time state must not sit behind seconds of obsolete datagrams
        // while the VM applies reliable world updates, yet crowded 40+ player
        // servers burst well past 64 KiB of ISR datagrams during heavy reliable
        // snapshot frames. 256 KiB absorbs bursts while keeping latency bounded.
        .datagram_receive_buffer_size(Some(256 * 1024))
        .max_concurrent_bidi_streams(quinn::VarInt::from_u32(128))
        .max_concurrent_uni_streams(quinn::VarInt::from_u32(512))
        .max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()))
        .keep_alive_interval(Some(std::time::Duration::from_secs(2)));
    let mut client_config = quinn::ClientConfig::new(std::sync::Arc::new(quic_crypto));
    client_config.transport_config(std::sync::Arc::new(transport));
    let mut endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        None,
        socket.clone(),
        std::sync::Arc::new(quinn::TokioRuntime),
    )
    .map_err(|e| ConnectError {
        kind: TransportError::InvalidEndpoint,
        detail: Some(format!("QUIC endpoint creation failed: {e}")),
    })?;
    endpoint.set_default_client_config(client_config);
    Ok((endpoint, socket, certificate_failure))
}

#[cfg(feature = "transport")]
async fn build_quinn_endpoint(
    allocation: &IssuedAllocation,
    delivery: Option<std::sync::Arc<delivery::DatagramDelivery>>,
) -> Result<
    (
        quinn::Endpoint,
        std::sync::Arc<RuppUdpSocket>,
        std::sync::Arc<std::sync::atomic::AtomicU8>,
    ),
    TransportError,
> {
    build_quinn_endpoint_detailed(allocation, delivery)
        .await
        .map_err(|error| error.kind)
}

/// Create and handshake one raw QUIC connection using the allocation's
/// endpoint, routing token, backend, and certificate pins.
#[cfg(feature = "transport")]
pub async fn connect_quic(
    allocation: &IssuedAllocation,
) -> Result<
    (
        quinn::Endpoint,
        quinn::Connection,
        std::sync::Arc<RuppUdpSocket>,
    ),
    TransportError,
> {
    let (endpoint, socket, certificate_failure) = build_quinn_endpoint(allocation, None).await?;
    let server_name = allocation.endpoint.ip().to_string();
    let connection = endpoint
        .connect(allocation.endpoint, &server_name)
        .map_err(|_| TransportError::InvalidEndpoint)?
        .await
        .map_err(|_| {
            certificate_failure_error(
                certificate_failure.load(std::sync::atomic::Ordering::Acquire),
            )
            .unwrap_or(TransportError::SessionRejected)
        })?;
    Ok((endpoint, connection, socket))
}

/// Establish the allocation's actual HTTP/3 WebTransport session. The endpoint,
/// TLS pins and routing token come from the fresh HTTPS allocation. Capabilities
/// advertise locally implemented features; only their intersection with the
/// parsed server mask is negotiated. This only reports a session after the WT
/// library accepts the CONNECT response.
#[cfg(feature = "transport")]
pub async fn connect_webtransport(
    allocation: &IssuedAllocation,
) -> Result<
    (
        quinn::Endpoint,
        wtransport::Connection,
        std::sync::Arc<RuppUdpSocket>,
    ),
    TransportError,
> {
    connect_webtransport_with_delivery(allocation, None).await
}

#[cfg(feature = "transport")]
pub async fn connect_webtransport_with_delivery(
    allocation: &IssuedAllocation,
    delivery: Option<std::sync::Arc<delivery::DatagramDelivery>>,
) -> Result<
    (
        quinn::Endpoint,
        wtransport::Connection,
        std::sync::Arc<RuppUdpSocket>,
    ),
    TransportError,
> {
    connect_webtransport_with_delivery_detailed(allocation, delivery)
        .await
        .map_err(|error| error.kind)
}

#[cfg(feature = "transport")]
pub async fn connect_webtransport_with_delivery_detailed(
    allocation: &IssuedAllocation,
    delivery: Option<std::sync::Arc<delivery::DatagramDelivery>>,
) -> Result<
    (
        quinn::Endpoint,
        wtransport::Connection,
        std::sync::Arc<RuppUdpSocket>,
    ),
    ConnectError,
> {
    let (endpoint, socket, certificate_failure) =
        build_quinn_endpoint_detailed(allocation, delivery).await?;
    let client = wtransport::Endpoint::from_quinn_endpoint(endpoint.clone());
    let capabilities = format!("{:016x}", allocation.capabilities);
    let url = format!(
        "https://{}:{}/wt?X-Rbx-Capabilities={}",
        allocation.endpoint.ip(),
        allocation.endpoint.port(),
        capabilities
    );
    let options = wtransport::endpoint::ConnectOptions::builder(url)
        .protocol(wtransport::endpoint::ConnectProtocol::WebTransportH3)
        .add_header("x-rbx-capabilities", capabilities.clone())
        .negotiate_capabilities(allocation.capabilities)
        .build();
    let connection = client.connect(options).await.map_err(|error| {
        if let Some(failure) = certificate_failure_error(
            certificate_failure.load(std::sync::atomic::Ordering::Acquire),
        ) {
            ConnectError {
                kind: failure,
                detail: None,
            }
        } else {
            match error {
                wtransport::error::ConnectingError::ServerCapabilitiesMismatch => ConnectError {
                    kind: TransportError::InvalidServerCapabilities,
                    detail: None,
                },
                wtransport::error::ConnectingError::ServerCapabilitiesInvalid {
                    status,
                    reason,
                } => ConnectError {
                    kind: TransportError::InvalidServerCapabilities,
                    detail: Some(format!("HTTP {status}: {reason}")),
                },
                wtransport::error::ConnectingError::SessionRejectedStatus(status) => ConnectError {
                    kind: TransportError::SessionRejected,
                    detail: Some(format!("HTTP {status}")),
                },
                other => ConnectError {
                    kind: TransportError::SessionRejected,
                    detail: Some(other.to_string()),
                },
            }
        }
    })?;
    Ok((endpoint, connection, socket))
}

/// Establish one native Roblox `RbxTransport` (`ALPN = "rbx-rtcio"`) session
/// over QUIC v1 with TLS 1.3 private capability extension `0xff00` and pinned
/// SHA-256 certificate verification.
///
/// When `timeout` is `Some(dur)`, the QUIC handshake is bounded to `dur`. On
/// failure, returns `(ConnectError, datagrams_received)` so callers can tell
/// an unreachable UDP blackhole (`0` received datagrams) from an active peer
/// rejection (`> 0` received datagrams).
#[cfg(feature = "transport")]
pub async fn connect_rbx_transport_with_delivery_detailed(
    allocation: &IssuedAllocation,
    delivery: Option<std::sync::Arc<delivery::DatagramDelivery>>,
    use_rupp: bool,
    timeout: Option<std::time::Duration>,
) -> Result<
    (
        quinn::Endpoint,
        SessionConnection,
        std::sync::Arc<RuppUdpSocket>,
    ),
    (ConnectError, u64),
> {
    allocation.validate().map_err(|kind| {
        (
            ConnectError {
                kind,
                detail: None,
            },
            0,
        )
    })?;
    let socket = RuppUdpSocket::bind_detailed_with_rupp(allocation, use_rupp)
        .await
        .map_err(|(kind, detail)| (ConnectError { kind, detail }, 0))?;
    let mut provider = rustls::crypto::ring::default_provider();
    provider.cipher_suites = vec![
        rustls::crypto::ring::cipher_suite::TLS13_AES_256_GCM_SHA384,
        rustls::crypto::ring::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256,
    ];
    let provider = std::sync::Arc::new(provider);
    let certificate_failure = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let verifier = std::sync::Arc::new(RbxPinnedServerVerifier {
        pins: allocation.certificate_sha256.clone(),
        provider: provider.clone(),
        certificate_failure: certificate_failure.clone(),
    });
    let server_caps_slot = std::sync::Arc::new(rustls::RbxServerCapabilitiesSlot::new());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| {
            (
                ConnectError {
                    kind: TransportError::InvalidCertificatePins,
                    detail: None,
                },
                0,
            )
        })?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![RBX_TRANSPORT_ALPN.to_vec()];
    tls.rbx_transport_capabilities = Some(allocation.capabilities);
    tls.rbx_transport_server_capabilities = Some(server_caps_slot.clone());
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|_| {
        (
            ConnectError {
                kind: TransportError::InvalidCertificatePins,
                detail: None,
            },
            0,
        )
    })?;
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_observer(
        delivery.map(|d| d as std::sync::Arc<dyn quinn_proto::DatagramObserver>),
    );
    // Keep QUIC MTU at the 1200-byte minimum so the 31-byte RUPP relay prefix
    // never pushes datagrams past constrained mobile / Wi-Fi path MTUs.
    transport.initial_mtu(1200);
    transport.min_mtu(1200);
    transport.mtu_discovery_config(None);
    transport
        .receive_window(quinn::VarInt::from_u32(32 * 1024 * 1024))
        .stream_receive_window(quinn::VarInt::from_u32(4 * 1024 * 1024))
        .datagram_receive_buffer_size(Some(256 * 1024))
        .max_concurrent_bidi_streams(quinn::VarInt::from_u32(128))
        .max_concurrent_uni_streams(quinn::VarInt::from_u32(512))
        .max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()))
        .keep_alive_interval(Some(std::time::Duration::from_secs(2)));
    let mut client_config = quinn::ClientConfig::new(std::sync::Arc::new(quic_crypto));
    client_config.transport_config(std::sync::Arc::new(transport));
    let mut endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        None,
        socket.clone(),
        std::sync::Arc::new(quinn::TokioRuntime),
    )
    .map_err(|e| {
        (
            ConnectError {
                kind: TransportError::InvalidEndpoint,
                detail: Some(format!("rbx-rtcio QUIC endpoint creation failed: {e}")),
            },
            0,
        )
    })?;
    endpoint.set_default_client_config(client_config);

    let server_name = allocation.backend.to_string();
    let connecting = endpoint
        .connect(allocation.endpoint, &server_name)
        .map_err(|e| {
            (
                ConnectError {
                    kind: TransportError::InvalidEndpoint,
                    detail: Some(format!("rbx-rtcio connect init failed: {e}")),
                },
                0,
            )
        })?;
    let handshake = match timeout {
        Some(dur) => match tokio::time::timeout(dur, connecting).await {
            Ok(result) => result,
            Err(_) => {
                let rx = socket.stats().datagrams_received;
                endpoint.close(quinn::VarInt::from_u32(0), b"timeout");
                return Err((
                    ConnectError {
                        kind: TransportError::SessionRejected,
                        detail: Some(format!(
                            "rbx-rtcio (caps={:016x}, rupp={use_rupp}) timed out after {}ms (rx_dgrams={rx})",
                            allocation.capabilities,
                            dur.as_millis()
                        )),
                    },
                    rx,
                ));
            }
        },
        None => connecting.await,
    };
    let connection = handshake.map_err(|error| {
        let rx = socket.stats().datagrams_received;
        let kind = certificate_failure_error(
            certificate_failure.load(std::sync::atomic::Ordering::Acquire),
        )
        .unwrap_or(TransportError::SessionRejected);
        (
            ConnectError {
                kind,
                detail: Some(format!(
                    "rbx-rtcio (caps={:016x}, rupp={use_rupp}): {error}",
                    allocation.capabilities
                )),
            },
            rx,
        )
    })?;

    let server_advertised = server_caps_slot.get();
    let negotiated = match server_advertised {
        Some(server_mask) => allocation.capabilities & server_mask,
        None => allocation.capabilities,
    };
    let capabilities = NegotiatedCapabilities {
        client_offered: allocation.capabilities,
        server_advertised,
        negotiated,
    };
    Ok((
        endpoint,
        SessionConnection::RbxTransport {
            connection,
            capabilities,
        },
        socket,
    ))
}

#[cfg(feature = "transport")]
fn certificate_failure_error(kind: u8) -> Option<TransportError> {
    match kind {
        1 => Some(TransportError::InvalidCertificatePins),
        3 => Some(TransportError::InvalidCertificateTime),
        4 => Some(TransportError::InvalidCertificatePolicy),
        _ => None,
    }
}

#[cfg(feature = "transport")]
#[derive(Debug)]
struct PinnedServerVerifier {
    pins: Vec<[u8; 32]>,
    policy: wtransport::tls::client::ServerHashVerification,
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
    certificate_failure: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

#[cfg(feature = "transport")]
impl rustls::client::danger::ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use sha2::Digest;
        let digest: [u8; 32] = sha2::Sha256::digest(end_entity.as_ref()).into();
        if !self.pins.iter().any(|pin| pin == &digest) {
            self.certificate_failure
                .store(1, std::sync::atomic::Ordering::Release);
            return Err(rustls::Error::General(
                "server certificate does not match the issued allocation pins".into(),
            ));
        }

        // The fresh HTTPS allocation authenticates the exact certificate hash.
        // WebTransport's serverCertificateHashes policy authenticates that
        // certificate rather than a DNS name. The vendored verifier also checks
        // current validity, a <=14-day lifetime, and an ECDSA P-256 public key.
        // TLS CertificateVerify signatures are independently checked below.
        // https://www.w3.org/TR/webtransport/#dom-webtransportoptions-servercertificatehashes
        let result = self.policy.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        if let Err(error) = &result {
            use rustls::CertificateError;
            let kind = match error {
                rustls::Error::InvalidCertificate(
                    CertificateError::Expired
                    | CertificateError::ExpiredContext { .. }
                    | CertificateError::NotValidYet
                    | CertificateError::NotValidYetContext { .. },
                ) => 3,
                _ => 4,
            };
            self.certificate_failure
                .store(kind, std::sync::atomic::Ordering::Release);
        }
        result
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// SHA-256 certificate pin verifier for native `RbxTransport` (`rbx-rtcio`).
///
/// Authenticates the peer certificate directly against the fresh HTTPS
/// allocation's `NetStackConfig.certHashes` and verifies the TLS 1.3 handshake
/// signature without enforcing browser-only WebTransport 14-day/ECDSA limits.
#[cfg(feature = "transport")]
#[derive(Debug)]
struct RbxPinnedServerVerifier {
    pins: Vec<[u8; 32]>,
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
    certificate_failure: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

#[cfg(feature = "transport")]
impl rustls::client::danger::ServerCertVerifier for RbxPinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use sha2::Digest;
        let digest: [u8; 32] = sha2::Sha256::digest(end_entity.as_ref()).into();
        if !self.pins.iter().any(|pin| pin == &digest) {
            self.certificate_failure
                .store(1, std::sync::atomic::Ordering::Release);
            return Err(rustls::Error::General(
                "server certificate does not match the issued allocation pins".into(),
            ));
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "TLS 1.2 is not used by QUIC".into(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allocation() -> IssuedAllocation {
        IssuedAllocation {
            endpoint: "8.8.8.8:53640".parse().unwrap(),
            backend: Ipv4Addr::new(10, 1, 2, 3),
            token: [0x12; 16],
            certificate_sha256: vec![[0x77; 32]],
            capabilities: 0x10_0000,
        }
    }

    fn server_header() -> Vec<u8> {
        let next = [0x93; 16];
        let mut bytes = vec![3, 0, 0, 23, 1, 17, 2];
        bytes.extend_from_slice(&next);
        bytes
    }

    #[test]
    fn client_header_matches_existing_python_vector() {
        assert_eq!(
            encode_client_header(
                &[0x12; 16],
                Ipv4Addr::new(10, 1, 2, 3),
                53640,
                TokenKind::Initial
            )
            .unwrap(),
            [
                &[1, 0, 0, 31, 1, 17, 1][..],
                &[0x12; 16][..],
                &[2, 6, 10, 1, 2, 3, 0xd1, 0x88][..]
            ]
            .concat()
        );
    }

    #[test]
    fn unwrapped_quic_datagram_is_borrowed_without_copy() {
        let mut transport = RuppTransport::new(&allocation()).unwrap();
        let incoming = [0x40, 1, 2, 3];
        let result = transport.unwrap_incoming(&incoming).unwrap();
        assert_eq!(result.quic_packet, incoming);
        assert_eq!(result.quic_packet.as_ptr(), incoming.as_ptr());
        assert!(!result.token_rotated);
    }

    #[test]
    fn server_issued_token_rotation_changes_only_the_token_and_kind() {
        let mut transport = RuppTransport::new(&allocation()).unwrap();
        let before = transport.issued_header().to_vec();
        let mut datagram = server_header();
        datagram.extend_from_slice(&[0xaa, 0xbb]);
        let result = transport.unwrap_incoming(&datagram).unwrap();
        assert_eq!(result.quic_packet, &[0xaa, 0xbb]);
        assert!(result.token_rotated);
        assert_eq!(transport.token_kind(), TokenKind::Rotated);
        assert_eq!(transport.stats().token_rotations, 1);
        assert_ne!(before, transport.issued_header());
        assert!(transport
            .issued_header()
            .ends_with(&[10, 1, 2, 3, 0xd1, 0x88]));
    }

    #[test]
    fn malformed_rupp_and_unallocated_send_are_rejected() {
        let mut transport = RuppTransport::new(&allocation()).unwrap();
        assert!(transport.unwrap_incoming(&[1, 0]).is_err());
        assert_eq!(
            transport.wrap_outgoing("1.1.1.1:443".parse().unwrap(), b"x"),
            Err(TransportError::UnexpectedDestination)
        );
    }

    #[test]
    fn debug_output_redacts_issued_route_tokens_and_header_bytes() {
        let allocation = allocation();
        let debug_allocation = format!("{allocation:?}");
        let route = RuppTransport::new(&allocation).unwrap();
        let debug_route = format!("{route:?}");
        let token_hex = "12".repeat(16);
        assert!(!debug_allocation.contains(&token_hex));
        assert!(!debug_route.contains(&token_hex));
        assert!(debug_allocation.contains("[REDACTED]"));
        assert!(debug_route.contains("[REDACTED]"));
    }

    #[test]
    fn capability_endpoint_and_traffic_limits_fail_closed() {
        let mut config = allocation();
        config.capabilities = 0x200000;
        assert_eq!(
            RuppTransport::new(&config).unwrap_err(),
            TransportError::InvalidCapabilities
        );
        let limited = RuppTransport::new(&allocation())
            .unwrap()
            .with_limits(Some(1), Some(2));
        let mut transport = limited;
        transport
            .wrap_outgoing(transport.endpoint(), b"ab")
            .unwrap();
        transport.record_send_success(2);
        assert_eq!(
            transport.wrap_outgoing(transport.endpoint(), b""),
            Err(TransportError::TrafficLimit)
        );
    }

    #[cfg(feature = "transport-test")]
    fn verify_test_certificate(certificate: &[u8], pin: [u8; 32]) -> Result<(), TransportError> {
        use rustls::client::danger::ServerCertVerifier;
        use std::sync::{atomic::AtomicU8, Arc};

        let failure = Arc::new(AtomicU8::new(0));
        let verifier = PinnedServerVerifier {
            pins: vec![pin],
            policy: wtransport::tls::client::ServerHashVerification::new([
                wtransport::tls::Sha256Digest::new(pin),
            ]),
            provider: Arc::new(rustls::crypto::ring::default_provider()),
            certificate_failure: failure.clone(),
        };
        verifier
            .verify_server_cert(
                &rustls::pki_types::CertificateDer::from(certificate),
                &[],
                &"127.0.0.1".try_into().unwrap(),
                &[],
                rustls::pki_types::UnixTime::since_unix_epoch(std::time::Duration::from_secs(
                    1_700_000_000,
                )),
            )
            .map(|_| ())
            .map_err(|_| {
                certificate_failure_error(failure.load(std::sync::atomic::Ordering::Acquire))
                    .expect("certificate rejection must retain a safe diagnostic")
            })
    }

    #[cfg(feature = "transport-test")]
    fn certificate_fixture(before_days: i64, after_days: i64) -> Vec<u8> {
        use wtransport::tls::self_signed::time::{Duration, OffsetDateTime};
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        wtransport::Identity::self_signed_builder()
            .subject_alt_names(["allocation-pinned.invalid"])
            .validity_period(
                now + Duration::days(before_days),
                now + Duration::days(after_days),
            )
            .build()
            .unwrap()
            .certificate_chain()
            .as_ref()[0]
            .der()
            .to_vec()
    }

    #[cfg(feature = "transport-test")]
    #[test]
    fn pinned_certificate_accepts_exact_hash_without_hostname_trust() {
        use sha2::Digest;
        let certificate = certificate_fixture(-1, 13);
        let pin = sha2::Sha256::digest(&certificate).into();
        assert_eq!(verify_test_certificate(&certificate, pin), Ok(()));
        assert_eq!(
            verify_test_certificate(&certificate, [0; 32]),
            Err(TransportError::InvalidCertificatePins)
        );
    }

    #[cfg(feature = "transport-test")]
    #[test]
    fn pinned_certificate_rejects_expired_and_future_even_with_matching_hash() {
        use sha2::Digest;
        for (before, after) in [(-2, -1), (1, 2)] {
            let certificate = certificate_fixture(before, after);
            let pin = sha2::Sha256::digest(&certificate).into();
            assert_eq!(
                verify_test_certificate(&certificate, pin),
                Err(TransportError::InvalidCertificateTime)
            );
        }
    }

    #[cfg(feature = "transport-test")]
    #[test]
    fn pinned_certificate_rejects_long_lifetime_and_malformed_der() {
        use sha2::Digest;
        for certificate in [certificate_fixture(-1, 14), vec![0x30, 0x00]] {
            let pin = sha2::Sha256::digest(&certificate).into();
            assert_eq!(
                verify_test_certificate(&certificate, pin),
                Err(TransportError::InvalidCertificatePolicy)
            );
        }
    }

    #[cfg(feature = "transport")]
    #[test]
    fn gaming_tos_parsing_and_socket_option() {
        assert_eq!(quinn_socket::parse_gaming_tos(None), Some(0x80));
        assert_eq!(quinn_socket::parse_gaming_tos(Some("")), Some(0x80));
        assert_eq!(quinn_socket::parse_gaming_tos(Some("gaming")), Some(0x80));
        assert_eq!(quinn_socket::parse_gaming_tos(Some("CS4")), Some(0x80));
        assert_eq!(quinn_socket::parse_gaming_tos(Some("ef")), Some(0xB8));
        assert_eq!(quinn_socket::parse_gaming_tos(Some("0xb9")), Some(0xB8));
        assert_eq!(quinn_socket::parse_gaming_tos(Some("off")), None);
        assert_eq!(quinn_socket::parse_gaming_tos(Some("0")), None);

        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        quinn_socket::configure_gaming_udp_socket(&socket, true);
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `socket` is a live IPv4 UDP socket and `val` has size `len`.
            let rc = unsafe {
                libc::getsockopt(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_TOS,
                    (&mut val as *mut libc::c_int).cast::<libc::c_void>(),
                    &mut len,
                )
            };
            if rc == 0 && std::env::var_os("RUSTUDIO_NET_TOS").is_none() {
                assert_eq!(val & !0x03, 0x80);
            }
        }
    }

    #[cfg(feature = "transport")]
    #[tokio::test]
    async fn loopback_webtransport_uses_issued_certificate_pin_and_real_session() {
        use crate::channels::{frame, reliable_header};
        use crate::transport::session::{
            receive_unreliable, send_unreliable, ReliableReceiver, ReliableSender,
        };
        use sha2::Digest;
        use std::net::Ipv4Addr;
        use tokio::{net::UdpSocket, sync::oneshot, task::JoinHandle};
        use wtransport::{endpoint::Endpoint as WebTransportEndpoint, Identity, ServerConfig};

        // A hash-authenticated endpoint does not need an IP/DNS SAN match.
        let identity = Identity::self_signed(["allocation-pinned.invalid"]).unwrap();
        let certificate = identity.certificate_chain().as_ref()[0].der();
        let cert_pin: [u8; 32] = sha2::Sha256::digest(certificate).into();
        let server = WebTransportEndpoint::server(
            ServerConfig::builder()
                .with_bind_address("127.0.0.1:0".parse().unwrap())
                .with_identity(identity)
                .build(),
        )
        .unwrap();
        let server_addr = server.local_addr().unwrap();

        // A tiny local relay removes the allocation RUPP wrapper on the way to
        // the test server and forwards raw server QUIC packets back to the
        // same client address. No remote host or account is contacted.
        let relay = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let relay_addr = relay.local_addr().unwrap();
        let relay_task: JoinHandle<()> = {
            let relay = relay.clone();
            tokio::spawn(async move {
                let mut client_addr = None;
                let mut buffer = vec![0u8; MAX_UDP_DATAGRAM];
                loop {
                    let Ok((length, source)) = relay.recv_from(&mut buffer).await else {
                        return;
                    };
                    if source == server_addr {
                        if let Some(client_addr) = client_addr {
                            if relay.send_to(&buffer[..length], client_addr).await.is_err() {
                                return;
                            }
                        }
                    } else if let Ok(Some(routing)) = parse_rupp(&buffer[..length]) {
                        client_addr = Some(source);
                        if relay.send_to(routing.payload, server_addr).await.is_err() {
                            return;
                        }
                    }
                }
            })
        };

        let capabilities = 0x10_0000u64;
        let (release_tx, release_rx) = oneshot::channel();
        let server_task: JoinHandle<()> = tokio::spawn(async move {
            let Ok(request) = server.accept().await.await else {
                return;
            };
            assert_eq!(request.path(), "/wt?X-Rbx-Capabilities=0000000000100000");
            assert_eq!(
                request
                    .headers()
                    .get("x-rbx-capabilities")
                    .map(String::as_str),
                Some("0000000000100000")
            );
            if let Ok(connection) = request
                .accept_with_headers([("x-rbx-capabilities", "0000000000100001")])
                .await
            {
                let mut reliable = ReliableReceiver::accept(&connection).await.unwrap();
                assert_eq!((reliable.application(), reliable.channel()), (4, 7));
                assert_eq!(
                    reliable.next().await.unwrap().as_deref(),
                    Some(&b"client-reliable"[..])
                );

                let datagram = receive_unreliable(&connection).await.unwrap();
                assert_eq!(datagram.wire_id, 14);
                assert_eq!(datagram.sequence, 3);
                assert!(datagram.complete);
                assert_eq!(datagram.payload, b"client-datagram");
                send_unreliable(&connection, 16, 4, b"server-datagram").unwrap();

                let opening = connection.open_uni().await.unwrap();
                let mut server_stream = opening.await.unwrap();
                server_stream
                    .write_all(&reliable_header(4, 8).unwrap())
                    .await
                    .unwrap();
                server_stream
                    .write_all(&frame(b"server-reliable").unwrap())
                    .await
                    .unwrap();
                server_stream.finish().await.unwrap();

                let (mut bidi_send, mut bidi_receive) = connection.accept_bi().await.unwrap();
                let mut client_bidi = [0u8; 12];
                bidi_receive.read_exact(&mut client_bidi).await.unwrap();
                assert_eq!(&client_bidi, b"client-bidi!");
                bidi_send.write_all(b"server-bidi!").await.unwrap();
                bidi_send.finish().await.unwrap();

                let _ = release_rx.await;
            }
        });

        let allocation = IssuedAllocation {
            endpoint: relay_addr,
            backend: Ipv4Addr::new(10, 0, 0, 1),
            token: [0x45; 16],
            certificate_sha256: vec![cert_pin],
            capabilities,
        };
        let delivery=std::sync::Arc::new(delivery::DatagramDelivery::default());
        let (endpoint, connection, socket) = match connect_webtransport_with_delivery(&allocation,Some(delivery.clone())).await {
            Ok(connected) => connected,
            Err(error) => {
                let server_outcome =
                    tokio::time::timeout(std::time::Duration::from_millis(100), server_task).await;
                panic!("loopback WT failed ({error:?}); fixture task: {server_outcome:?}");
            }
        };
        assert!(socket.stats().datagrams_sent > 0);
        assert!(socket.stats().datagrams_received > 0);
        let negotiated = connection.capability_negotiation().unwrap();
        assert_eq!(negotiated.client_offered(), 0x10_0000);
        assert_eq!(negotiated.server_advertised(), 0x10_0001);
        assert_eq!(negotiated.negotiated(), 0x10_0000);
        assert_eq!(
            connection.clone().capability_negotiation(),
            Some(negotiated)
        );

        let sender = ReliableSender::new(&connection);
        // Header-only open is idempotent and must not emit an empty frame.
        sender.open(4, 7).await.unwrap();
        sender.open(4, 7).await.unwrap();
        // An unavailable live provider must not emit an empty application
        // frame. The peer's next frame must still be the generated payload.
        assert!(!sender.send_generated(4, 7, || None::<Vec<u8>>).await.unwrap());
        let mut prepared = false;
        assert!(sender.send_generated(4, 7, || {
            prepared = true;
            Some(b"client-reliable")
        }).await.unwrap());
        assert!(prepared);
        delivery::send_tracked(&connection, &delivery, 14, 3, b"client-datagram", 123).unwrap();

        let datagram = receive_unreliable(&connection).await.unwrap();
        assert_eq!(datagram.wire_id, 16);
        assert_eq!(datagram.sequence, 4);
        assert_eq!(datagram.payload, b"server-datagram");

        let mut reliable = ReliableReceiver::accept(&connection).await.unwrap();
        assert_eq!((reliable.application(), reliable.channel()), (4, 8));
        assert_eq!(
            reliable.next().await.unwrap().as_deref(),
            Some(&b"server-reliable"[..])
        );
        assert_eq!(reliable.next().await.unwrap(), None);

        let opening = connection.open_bi().await.unwrap();
        let (mut bidi_send, mut bidi_receive) = opening.await.unwrap();
        bidi_send.write_all(b"client-bidi!").await.unwrap();
        bidi_send.finish().await.unwrap();
        let mut server_bidi = [0u8; 12];
        bidi_receive.read_exact(&mut server_bidi).await.unwrap();
        assert_eq!(&server_bidi, b"server-bidi!");

        sender.finish(4, 7).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let outcomes=delivery.drain();
                if !outcomes.is_empty() {
                    assert_eq!(outcomes,vec![delivery::Delivery::Acknowledged(123)]);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("real loopback datagram ACK");
        assert_eq!(delivery.report()["acknowledged"],1);
        assert_eq!(delivery.report()["lost"],0);
        let _ = release_tx.send(());
        connection.close(wtransport::VarInt::from_u32(0), b"test complete");
        endpoint.close(quinn::VarInt::from_u32(0), b"test complete");

        relay_task.abort();
        server_task.await.unwrap();
    }

    async fn rejection_fixture(bad_pin: bool) -> Result<(), TransportError> {
        use sha2::Digest;
        use std::net::Ipv4Addr;
        use tokio::net::UdpSocket;
        use wtransport::{endpoint::Endpoint as WebTransportEndpoint, Identity, ServerConfig};

        let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
        let cert = identity.certificate_chain().as_ref()[0].der();
        let pin: [u8; 32] = sha2::Sha256::digest(cert).into();
        let server = WebTransportEndpoint::server(
            ServerConfig::builder()
                .with_bind_address("127.0.0.1:0".parse().unwrap())
                .with_identity(identity)
                .build(),
        )
        .unwrap();
        let server_addr = server.local_addr().unwrap();
        let relay = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let relay_addr = relay.local_addr().unwrap();
        let relay_task = {
            let relay = relay.clone();
            tokio::spawn(async move {
                let mut client_addr = None;
                let mut buffer = vec![0u8; MAX_UDP_DATAGRAM];
                loop {
                    let Ok((length, source)) = relay.recv_from(&mut buffer).await else {
                        return;
                    };
                    if source == server_addr {
                        if let Some(client_addr) = client_addr {
                            if relay.send_to(&buffer[..length], client_addr).await.is_err() {
                                return;
                            }
                        }
                    } else if let Ok(Some(routing)) = parse_rupp(&buffer[..length]) {
                        client_addr = Some(source);
                        if relay.send_to(routing.payload, server_addr).await.is_err() {
                            return;
                        }
                    }
                }
            })
        };
        let server_task = tokio::spawn(async move {
            let incoming = server.accept().await;
            match incoming.await {
                Err(_) => assert!(bad_pin),
                Ok(request) => {
                    assert!(!bad_pin);
                    let connection = request
                        .accept_with_headers([("x-rbx-capabilities", "000000000010000g")])
                        .await
                        .unwrap();
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    drop(connection);
                }
            }
        });
        let allocation = IssuedAllocation {
            endpoint: relay_addr,
            backend: Ipv4Addr::new(10, 0, 0, 1),
            token: [0x67; 16],
            certificate_sha256: vec![if bad_pin { [0; 32] } else { pin }],
            capabilities: 0x10_0000,
        };
        let result = connect_webtransport(&allocation).await.map(|_| ());
        relay_task.abort();
        server_task.abort();
        result
    }

    #[tokio::test]
    async fn loopback_rejects_malformed_server_capabilities() {
        assert!(matches!(
            rejection_fixture(false).await,
            Err(TransportError::InvalidServerCapabilities)
        ));
    }

    #[tokio::test]
    async fn loopback_non_200_http3_status_is_not_mislabelled_as_capabilities_mismatch() {
        use sha2::Digest;
        use std::net::Ipv4Addr;
        use tokio::net::UdpSocket;
        use wtransport::{endpoint::Endpoint as WebTransportEndpoint, Identity, ServerConfig};

        let identity = Identity::self_signed(["127.0.0.1"]).unwrap();
        let cert = identity.certificate_chain().as_ref()[0].der();
        let pin: [u8; 32] = sha2::Sha256::digest(cert).into();
        let server = WebTransportEndpoint::server(
            ServerConfig::builder()
                .with_bind_address("127.0.0.1:0".parse().unwrap())
                .with_identity(identity)
                .build(),
        )
        .unwrap();
        let server_addr = server.local_addr().unwrap();
        let relay = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let relay_addr = relay.local_addr().unwrap();
        let relay_task = {
            let relay = relay.clone();
            tokio::spawn(async move {
                let mut client_addr = None;
                let mut buffer = vec![0u8; MAX_UDP_DATAGRAM];
                loop {
                    let Ok((length, source)) = relay.recv_from(&mut buffer).await else {
                        return;
                    };
                    if source == server_addr {
                        if let Some(client_addr) = client_addr {
                            if relay.send_to(&buffer[..length], client_addr).await.is_err() {
                                return;
                            }
                        }
                    } else if let Ok(Some(routing)) = parse_rupp(&buffer[..length]) {
                        client_addr = Some(source);
                        if relay.send_to(routing.payload, server_addr).await.is_err() {
                            return;
                        }
                    }
                }
            })
        };
        let server_task = tokio::spawn(async move {
            let incoming = server.accept().await;
            if let Ok(request) = incoming.await {
                request.forbidden().await;
            }
        });
        let allocation = IssuedAllocation {
            endpoint: relay_addr,
            backend: Ipv4Addr::new(10, 0, 0, 1),
            token: [0x68; 16],
            certificate_sha256: vec![pin],
            capabilities: 0x10_0000,
        };
        let err = connect_webtransport_with_delivery_detailed(&allocation, None)
            .await
            .err()
            .expect("HTTP 403 must fail connect");
        relay_task.abort();
        server_task.abort();
        assert_eq!(err.kind, TransportError::SessionRejected);
        assert_eq!(err.detail.as_deref(), Some("HTTP 403"));
        assert!(err.is_retryable());
    }

    #[tokio::test]
    async fn loopback_rejects_bad_certificate_pin() {
        assert!(matches!(
            rejection_fixture(true).await,
            Err(TransportError::InvalidCertificatePins)
        ));
    }

    #[test]
    fn rbx_transport_capability_candidates_validate_and_preserve_fail_closed() {
        for &mask in RBX_TRANSPORT_CAPABILITY_CANDIDATES {
            let mut config = allocation();
            config.capabilities = mask;
            assert!(
                config.validate().is_ok(),
                "candidate mask {mask:016x} must validate"
            );
            assert_ne!(
                mask & CAPABILITY_BYTECODE_RANGE,
                0,
                "candidate mask {mask:016x} must include bytecode range bit"
            );
        }
        let mut unsupported = allocation();
        unsupported.capabilities = 0x20_0000;
        assert_eq!(
            unsupported.validate(),
            Err(TransportError::InvalidCapabilities)
        );
    }

    #[test]
    fn rupp_without_prefix_passes_raw_quic_datagrams() {
        let mut direct = allocation();
        direct.endpoint = SocketAddr::from((direct.backend, 53640));
        direct.token = [0u8; 16];
        assert!(direct.is_direct_without_token());

        let mut transport = RuppTransport::new(&direct).unwrap().without_rupp_prefix();
        assert!(transport.issued_header().is_empty());
        let wrapped = transport.wrap_outgoing(direct.endpoint, b"\xc0raw").unwrap();
        assert_eq!(wrapped, b"\xc0raw");
    }

    #[cfg(feature = "transport-test")]
    #[tokio::test]
    async fn loopback_rbx_transport_uses_rtcio_alpn_pins_and_session_framing() {
        use crate::channels::{frame, reliable_header};
        use crate::transport::session::{
            receive_unreliable, send_unreliable, ReliableReceiver, ReliableSender,
        };
        use sha2::Digest;
        use std::net::Ipv4Addr;
        use std::sync::Arc;
        use tokio::{net::UdpSocket, sync::oneshot, task::JoinHandle};
        use wtransport::Identity;

        let identity = Identity::self_signed(["allocation-pinned.invalid"]).unwrap();
        let cert_der = identity.certificate_chain().as_ref()[0].der().to_vec();
        let key_der = identity.private_key().secret_der().to_vec();
        let cert_pin: [u8; 32] = sha2::Sha256::digest(&cert_der).into();

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server_tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der)],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key_der),
                ),
            )
            .unwrap();
        server_tls.alpn_protocols = vec![RBX_TRANSPORT_ALPN.to_vec()];
        let quic_server = quinn::crypto::rustls::QuicServerConfig::try_from(server_tls).unwrap();
        let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_server));
        let mut server_transport = quinn::TransportConfig::default();
        server_transport.datagram_receive_buffer_size(Some(256 * 1024));
        server_cfg.transport_config(Arc::new(server_transport));
        let server = quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server.local_addr().unwrap();

        let relay = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let relay_addr = relay.local_addr().unwrap();
        let relay_task: JoinHandle<()> = {
            let relay = relay.clone();
            tokio::spawn(async move {
                let mut client_addr = None;
                let mut buffer = vec![0u8; MAX_UDP_DATAGRAM];
                loop {
                    let Ok((length, source)) = relay.recv_from(&mut buffer).await else {
                        return;
                    };
                    if source == server_addr {
                        if let Some(client_addr) = client_addr {
                            if relay.send_to(&buffer[..length], client_addr).await.is_err() {
                                return;
                            }
                        }
                    } else if let Ok(Some(routing)) = parse_rupp(&buffer[..length]) {
                        client_addr = Some(source);
                        if relay.send_to(routing.payload, server_addr).await.is_err() {
                            return;
                        }
                    }
                }
            })
        };

        let (release_tx, release_rx) = oneshot::channel();
        let server_task: JoinHandle<()> = tokio::spawn(async move {
            let Some(incoming) = server.accept().await else {
                return;
            };
            let quic_conn = incoming.await.unwrap();
            let server_session = SessionConnection::RbxTransport {
                connection: quic_conn.clone(),
                capabilities: NegotiatedCapabilities {
                    client_offered: CAPABILITY_RBX_TRANSPORT_PLAYER,
                    server_advertised: None,
                    negotiated: CAPABILITY_RBX_TRANSPORT_PLAYER,
                },
            };
            let mut reliable = ReliableReceiver::accept(&server_session).await.unwrap();
            assert_eq!((reliable.application(), reliable.channel()), (4, 7));
            assert_eq!(
                reliable.next().await.unwrap().as_deref(),
                Some(&b"client-rtcio"[..])
            );

            let datagram = receive_unreliable(&server_session).await.unwrap();
            assert_eq!(datagram.wire_id, 14);
            assert_eq!(datagram.sequence, 3);
            assert_eq!(datagram.payload, b"client-dgram");
            send_unreliable(&server_session, 16, 4, b"server-dgram").unwrap();

            let mut server_stream = quic_conn.open_uni().await.unwrap();
            server_stream
                .write_all(&reliable_header(4, 8).unwrap())
                .await
                .unwrap();
            server_stream
                .write_all(&frame(b"server-rtcio").unwrap())
                .await
                .unwrap();
            server_stream.finish().unwrap();

            let _ = release_rx.await;
        });

        let allocation = IssuedAllocation {
            endpoint: relay_addr,
            backend: Ipv4Addr::new(10, 0, 0, 1),
            token: [0x45; 16],
            certificate_sha256: vec![cert_pin],
            capabilities: CAPABILITY_RBX_TRANSPORT_PLAYER,
        };
        let delivery = Arc::new(delivery::DatagramDelivery::default());
        let (endpoint, connection, socket) = connect_rbx_transport_with_delivery_detailed(
            &allocation,
            Some(delivery.clone()),
            true,
            Some(std::time::Duration::from_secs(5)),
        )
        .await
        .expect("loopback rbx-rtcio connect must succeed");
        assert_eq!(connection.kind(), TransportKind::RbxTransport);
        assert!(socket.stats().datagrams_sent > 0);
        assert!(socket.stats().datagrams_received > 0);
        let negotiated = connection.negotiated_capabilities().unwrap();
        assert_eq!(negotiated.client_offered, CAPABILITY_RBX_TRANSPORT_PLAYER);
        assert_eq!(negotiated.negotiated, CAPABILITY_RBX_TRANSPORT_PLAYER);

        let sender = ReliableSender::new(&connection);
        sender.open(4, 7).await.unwrap();
        sender.send(4, 7, b"client-rtcio").await.unwrap();
        delivery::send_tracked(&connection, &delivery, 14, 3, b"client-dgram", 77).unwrap();

        let datagram = receive_unreliable(&connection).await.unwrap();
        assert_eq!(datagram.wire_id, 16);
        assert_eq!(datagram.sequence, 4);
        assert_eq!(datagram.payload, b"server-dgram");

        let mut reliable = ReliableReceiver::accept(&connection).await.unwrap();
        assert_eq!((reliable.application(), reliable.channel()), (4, 8));
        assert_eq!(
            reliable.next().await.unwrap().as_deref(),
            Some(&b"server-rtcio"[..])
        );
        assert_eq!(reliable.next().await.unwrap(), None);

        sender.finish(4, 7).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let outcomes = delivery.drain();
                if !outcomes.is_empty() {
                    assert_eq!(outcomes, vec![delivery::Delivery::Acknowledged(77)]);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("loopback rbx-rtcio datagram ACK");

        let _ = release_tx.send(());
        connection.close(0, b"done");
        endpoint.close(quinn::VarInt::from_u32(0), b"done");
        relay_task.abort();
        server_task.await.unwrap();
    }
}
