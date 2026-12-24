//! The session: a real WebTransport connection, rove's decoder, and the bridge.
//!
//! This is the skeleton the live join runs, and the same code the offline
//! evidence exercises through a channel instead of a socket:
//!
//! ```text
//!  dial ──► login packets (app 4, channel 1) ──► server
//!                     │
//!                     └── receives ──► SessionCore::ingest ──► journal ──► Live::apply
//! ```
//!
//! Two seams make that literal rather than aspirational:
//!
//! - [`Lane`] is one reliable channel: a real `wtransport` stream in a live
//!   session, a channel fed by a recording in a test. [`run`] is written against
//!   it and does not know which it has.
//! - [`Session`] owns the decoder, the journal reader and the bridge, and
//!   [`Session::feed`] is the one place bytes become world state. A live join
//!   and a replay of a recording therefore take the same path.
//!
//! What a live join adds on top of a replay is the five login packets and the
//! control channels the server expects opened first; both are here, and both
//! are in the log so a failed join says which stage it reached.

use std::fmt;

use rove_client_core::journal::ReaderId;
use rove_client_core::session::{IngestOutcome, SessionCore};
use rustudio_core::doc::Document;
use rustudio_live::live::{ApplyStats, Live};
use rustudio_live::snapshot::ValueConverter;

use crate::allocation::IssuedJoinAllocation;
use crate::login;

#[cfg(feature = "transport")]
use rove_client_core::timing::{SessionWireClock, TimeSyncProbe};
#[cfg(feature = "transport")]
use rove_client_core::transport::delivery::{self, DatagramDelivery, Delivery};
#[cfg(feature = "transport")]
use rove_client_core::transport::session::{
    receive_unreliable, ReliableReceiver, ReliableSender,
};
#[cfg(feature = "transport")]
use rove_client_core::transport::{
    close_endpoint, connect_rbx_transport_with_delivery_detailed,
    connect_webtransport_with_delivery_detailed, IssuedAllocation, QuicEndpoint,
    SessionConnection as Connection, TransportKind, RBX_TRANSPORT_CAPABILITY_CANDIDATES,
};

/// Parse an application-close packet (Phase E-2): rove's own reader
/// (`live_session.rs` `parse_application_close`). Layout: `1, len>=8,
/// reason_class u32be, reason_code u32be, reason bytes...`. Only the numeric
/// class/code are returned; any reason text is deliberately not carried.
pub(crate) fn parse_application_close(payload: &[u8], application: u8) -> Option<(u8, u32, u32)> {
    if payload.len() < 10 || payload[0] != 1 || payload[1] < 8 {
        return None;
    }
    Some((
        application,
        u32::from_be_bytes(payload[2..6].try_into().ok()?),
        u32::from_be_bytes(payload[6..10].try_into().ok()?),
    ))
}

/// The application and channel a join's login packets and replication stream
/// travel on. Verified against rove's own live session (`live_session.rs`):
/// control opens on applications 0, 4 and 6, and the five login packets go out
/// on application 4, channel 1 — the same channel the server answers on.
pub const REPLICATION_APPLICATION: u8 = 4;
pub const REPLICATION_CHANNEL: u32 = 1;

/// Replication pings, on the same application as the world. Upstream's
/// `ping_responder::PING_CHANNEL`; before globals, byte 131 here is a ping
/// rather than replication, which is why the dispatch has to look at both.
pub const PING_CHANNEL: u32 = 3;

/// Compact instance-state packets (161), where most of a real place's world
/// arrives. Upstream routes them on application 4 channel 5.
pub const INSTANCE_STATE_CHANNEL: u32 = 5;

/// The bytecode range `protocol_sync` offers, and the capability bit that says
/// this client asked for it. Upstream's `BYTECODE_RANGE_CAPABILITY`, and the
/// pair has to agree: offering the range without the capability (or the other
/// way round) asks the server for a feature the handshake says we cannot use.
pub const BYTECODE_RANGE: (u8, u8) = (13, 14);
pub const BYTECODE_RANGE_CAPABILITY: u64 = 0x10_0000;

/// World packets that may wait for globals. Crowded 40+ player servers can
/// burst several thousand packets before globals commit; 16384 absorbs those
/// bursts while keeping a broken server from growing memory without bound.
const HELD_PACKETS: usize = 16384;

/// The application and channel the clock's own datagrams ride, as this client
/// announces them (`(6, 2)` on wire 2 and `(6, 3)` on wire 4 upstream; the
/// time-sync replies answer on `6/3`).
pub const CLOCK_APPLICATION: u8 = 6;
pub const CLOCK_CHANNEL: u32 = 3;

/// How many datagram channels the server may announce. rove's own cap
/// (`MAX_CHANNELS`); a place opens a handful — the clock's two, physics, ISR —
/// and a server that announces dozens is one this client should not track
/// without bound.
pub const MAX_DATAGRAM_CHANNELS: usize = 16;

/// Focus radius and final u32 field used by upstream rove (`512.0`, `4000`).
/// The decoder calls the latter a timeout, while the new focus encoder calls it
/// a step ID; its server-side meaning and units still need wire/device evidence.
pub const FOCUS_RADIUS_STUDS: f32 = 512.0;
pub const FOCUS_TIMEOUT_MS: u32 = 4000;

/// How far the focus must move before the server is asked again.
pub const FOCUS_MOVE_STUDS: f32 = 64.0;

/// Local interval for re-sending a stationary focus. Whether this prevents a
/// server-side expiry is not yet established.
pub const FOCUS_REFRESH: std::time::Duration = std::time::Duration::from_secs(1);

/// How many journal rows one read takes. The journal is read in batches and
/// drained fully, so this is a page size and not a limit.
const DRAIN_BATCH: usize = 64;

/// How long one reliable write may take before the loop stops waiting on it.
///
/// Every reliable write in this loop goes through `ReliableSender`, whose
/// stream map is held across the `await` — so a write that never returns does
/// not just delay its own reply, it stops the `select!`. The tick stops with it,
/// and with the tick the counters, the flush and `progress`: the phone's report
/// was an overlay frozen at its last value over a session that had *not* closed.
///
/// Five seconds is far longer than a healthy write (which is microseconds on a
/// connection that is being read) and far shorter than a join is allowed to sit
/// there. What a timeout means is counted and said out loud, not guessed at.
#[cfg(feature = "transport")]
const WRITE_STALL_MS: u64 = 15_000;

/// **How long a live session may go without a packet before it says so.**
///
/// A world arrives in bursts and a streamed place goes quiet between them, so
/// this is not a failure threshold — nothing is closed at it. What it is: the
/// line that names a stall while it is happening, with the numbers that tell a
/// blocked loop from a silent server. Three seconds is long enough that a
/// healthy join never prints it (the initial patch is continuous) and short
/// enough that it appears inside the freeze a person is looking at.
#[cfg(feature = "transport")]
const STALL_REPORT_MS: u64 = 3_000;

/// Where a session got to. A `stage` is what a diagnostics overlay shows when a
/// join fails: the difference between "we never dialled" and "we dialled and the
/// server hung up" is the whole diagnosis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Nothing has happened yet.
    Idle,
    /// The allocation parsed and gave us somewhere to dial.
    Allocated,
    /// The WebTransport CONNECT was accepted.
    Connected,
    /// The five login packets were written.
    LoggedIn,
    /// The first packet from the server arrived and was fed to the decoder.
    Receiving,
    /// The connection ended, cleanly or not.
    Closed(&'static str),
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stage::Idle => f.write_str("idle"),
            Stage::Allocated => f.write_str("allocated"),
            Stage::Connected => f.write_str("connected"),
            Stage::LoggedIn => f.write_str("logged in"),
            Stage::Receiving => f.write_str("receiving"),
            Stage::Closed(reason) => write!(f, "closed: {reason}"),
        }
    }
}

/// One reliable channel: what a session sends and receives on.
///
/// Implemented for rove's `wtransport` streams (live) and for in-memory
/// channels (tests). `next` returning `None` is the peer finishing the stream,
/// which is a normal end, not an error.
#[cfg(feature = "transport")]
#[allow(async_fn_in_trait)]
pub trait Lane {
    async fn send(&mut self, payload: &[u8]) -> Result<(), &'static str>;
    async fn next(&mut self) -> Result<Option<Vec<u8>>, &'static str>;
}

/// What a session did with the bytes it was given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
    pub packets: usize,
    pub schema: usize,
    pub globals: usize,
    pub replication: usize,
    /// Packets the decoder refused. A live session keeps going: a refusal is
    /// data about the server, not a reason to drop the connection.
    pub refused: usize,
    /// Packets accepted but journaled nothing (a schema).
    pub without_actions: usize,
}

/// A packet a session owes the server, and what kind it is.
///
/// The kind is not decoration: a property acknowledgment is the one reply whose
/// *delivery* has to be reported back to its queue, and it is recognised by
/// being what it is rather than by its first byte. It could not be the byte:
/// `0x83` is also how `ReplicationFocus` (`[131, 26]`) and the streaming resume
/// (`[131, 3]`) begin, so a focus packet sent while a receipt was in flight
/// would have committed that receipt as delivered — a receipt the server then
/// never resends and cannot know was lost.
#[derive(Debug, Clone)]
pub enum Outbound {
    /// A marker reply, a ping reply, a focus, the streaming resume.
    Reply(u8, u32, Vec<u8>),
    /// A `CFrame` receipt acknowledgment: `[0x83, items…, 0]` on `(4, 1)`.
    PropertyAck(u8, u32, Vec<u8>),
}

impl Outbound {
    pub fn application(&self) -> u8 {
        match self {
            Outbound::Reply(application, _, _) | Outbound::PropertyAck(application, _, _) => {
                *application
            }
        }
    }
    pub fn channel(&self) -> u32 {
        match self {
            Outbound::Reply(_, channel, _) | Outbound::PropertyAck(_, channel, _) => *channel,
        }
    }
    pub fn payload(&self) -> &[u8] {
        match self {
            Outbound::Reply(_, _, payload) | Outbound::PropertyAck(_, _, payload) => payload,
        }
    }
    fn is_property_ack(&self) -> bool {
        matches!(self, Outbound::PropertyAck(..))
    }
}

/// Content-free wall timings on the network worker. Decode includes rove's
/// transactional world commit, not just parsing; stages are not CPU time.
struct WorkerTiming {
    start: std::time::Instant,
    decode: std::time::Duration,
    decode_max: std::time::Duration,
    sampled_decode_wall: std::time::Duration,
    sampled_decode_cpu_ms: f64,
    sampled_decode_count: u64,
    reliable_age: std::time::Duration,
    reliable_age_max: std::time::Duration,
    reliable_count: u64,
    reliable_backlog_max: usize,
    normalize: std::time::Duration,
    normalize_max: std::time::Duration,
    apply: std::time::Duration,
    apply_max: std::time::Duration,
    packets: u64,
    rows: u64,
    actions: u64,
    creates: u64,
    removes: u64,
}

impl WorkerTiming {
    fn new() -> Self {
        Self { start: std::time::Instant::now(), decode: Default::default(), decode_max: Default::default(),
            sampled_decode_wall: Default::default(), sampled_decode_cpu_ms: 0.0, sampled_decode_count: 0,
            reliable_age: Default::default(), reliable_age_max: Default::default(), reliable_count: 0, reliable_backlog_max: 0,
            normalize: Default::default(), normalize_max: Default::default(), apply: Default::default(), apply_max: Default::default(),
            packets: 0, rows: 0, actions: 0, creates: 0, removes: 0 }
    }
    // Sample one in sixteen ingests rather than two thread-clock syscalls per
    // packet. The interval has no await, so both readings are on this thread.
    fn decode_cpu_start(&self) -> Option<f64> {
        if self.packets % 16 != 0 { return None; }
        let cpu = rustudio_core::bench::thread_cpu_ms();
        (cpu.is_finite() && cpu > 0.0).then_some(cpu)
    }
    fn decode(&mut self, duration: std::time::Duration, cpu_start: Option<f64>) {
        self.decode += duration;
        self.decode_max = self.decode_max.max(duration);
        self.packets += 1;
        if let Some(start) = cpu_start {
            let end = rustudio_core::bench::thread_cpu_ms();
            if end.is_finite() && end >= start {
                self.sampled_decode_count += 1;
                self.sampled_decode_cpu_ms += end - start;
                self.sampled_decode_wall += duration;
            }
        }
    }
    #[cfg(feature = "transport")]
    fn reliable_received(&mut self, read_at: std::time::Instant, backlog: usize) {
        let age = read_at.elapsed();
        self.reliable_count += 1;
        self.reliable_age += age;
        self.reliable_age_max = self.reliable_age_max.max(age);
        self.reliable_backlog_max = self.reliable_backlog_max.max(backlog);
    }
    fn report_if_due(&mut self, now: std::time::Instant) {
        if now.saturating_duration_since(self.start) < std::time::Duration::from_secs(10) { return; }
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        log::info!("session: worker 10s wall: packets={} rows={} actions={} creates={} removes={} decode+commit={:.1}ms (max {:.1}ms/packet) normalize={:.1}ms (max {:.1}ms/row) worker-apply={:.1}ms (max {:.1}ms/row); excludes editor and GPU",
            self.packets, self.rows, self.actions, self.creates, self.removes, ms(self.decode), ms(self.decode_max),
            ms(self.normalize), ms(self.normalize_max), ms(self.apply), ms(self.apply_max));
        if self.sampled_decode_count > 0 {
            log::info!("session: sampled decode+commit: {} packets, wall {:.1}ms, thread CPU {:.1}ms (1 in 16; not total)",
                self.sampled_decode_count, ms(self.sampled_decode_wall), self.sampled_decode_cpu_ms);
        }
        if self.reliable_count > 0 {
            log::info!("session: reliable reader-to-feed: {} packets, mean {:.1}ms, max {:.1}ms, max queued {}; excludes time before stream read and datagrams",
                self.reliable_count, ms(self.reliable_age) / self.reliable_count as f64,
                ms(self.reliable_age_max), self.reliable_backlog_max);
        }
        *self = Self { start: now, ..Self::new() };
    }
}

/// The decoder, the journal reader and the bridge, together.
///
/// Created once per session and fed for its whole life. The journal is read
/// with a cursor rather than drained, so an acknowledgement can be added later
/// without changing this shape.
pub struct Session {
    worker_timing: WorkerTiming,
    core: SessionCore,
    document: Document,
    /// rustudio's bridge: rove's journal actions become `Document` instances.
    /// The same `Live` the offline replay uses, so a live join and a recording
    /// cannot diverge in how they read the decoder's output.
    live: Live,
    converter: ValueConverter,
    /// Opaque journal handle, as rove hands it out. The read cursor is the
    /// sequence number, which is a `u64`.
    reader: ReaderId,
    /// The last applied journal sequence: the read cursor, and what every
    /// acknowledgment names after its batch has been applied.
    pub cursor: u64,
    pub ingested: Ingested,
    pub applied: ApplyStats,
    pub stage: Stage,
    /// What arrived, by `(application, channel, first byte)`, counted: a
    /// session that received 900 packets the decoder does not want reads the
    /// same as a silent one without this.
    pub arrivals: std::collections::BTreeMap<(u8, u32, u8), usize>,
    /// Streams the server opened that were not the world's, read anyway.
    pub other_streams: usize,
    /// Replication pings the server asked for. Unanswered for now, and said so
    /// in the report rather than padded with an invented reply.
    pub pings: usize,
    /// Features the server's table offered, when one arrived.
    pub features: usize,
    /// Markers the server acknowledged.
    pub markers: usize,
    /// Application-close signals seen (Phase E-2): the server ending an
    /// application with a numeric reason class/code. The first one is kept
    /// verbatim for the report.
    pub application_closes: usize,
    pub application_close: Option<(u8, u32, u32)>,
    /// Marker requests that could not be answered (an unreadable one).
    pub marker_refused: usize,
    /// Marker replies held until the client has a scope **and** the initial
    /// world tag. rove's own queue, ported rather than reimplemented: the order
    /// and the gate are both part of the handshake.
    markers_queue: rove_client_core::replication_out::MarkerQueue,
    /// Marker replies moved into the outbound queue (not necessarily written).
    pub marker_replies: usize,
    /// The highest journal sequence acknowledged, and how many acknowledgments
    /// failed. The journal prunes behind the acknowledgment, so a session whose
    /// `acknowledged_through` is stuck at 0 is one the journal will fill.
    /// When this session was created. The overlay's `seconds` is read from it:
    /// a join is measured against wall time, not against packets.
    pub started: std::time::Instant,
    /// Time login packets finished, for a short metadata-only outbound trace.
    #[cfg(feature = "transport")]
    logged_in_at: Option<std::time::Instant>,
    pub acknowledged_through: u64,
    /// Rows applied over the session's life. Distinct from the journal's
    /// retained count, which prunes to zero as the session keeps up.
    pub rows_applied: u64,
    /// Remote replication events seen; the live RPC runtime bridge is not yet wired.
    pub remote_events_seen: u64,
    /// Only the count of a known animation event, never its arguments or ID.
    animation_events_seen: u64,
    sound_events_seen: u64,
    /// Correlation is bound to this allocation, received Player and schema.
    rpc: Option<rove_client_core::rpc::RpcSession>,
    announced_players: Option<rove_client_core::rpc::AnnouncedPlayers>,
    pub acknowledged_errors: usize,
    /// A region has arrived (`note_regions`). Focus also requires explicit opt-in.
    pub streamer_seen: bool,
    /// Diagnostic opt-in, captured once per session. Resume acknowledgments are
    /// independent of this experiment.
    focus_enabled: bool,
    /// When a packet last arrived (reliable or datagram).
    last_packet_at: Option<std::time::Instant>,
    /// Times the physics uplink had no pose to send (see `PhysicsWriter::tick`):
    /// `physics_frames_sent == 0, physics_skipped > 0` is a client that is
    /// running and has nothing to say about its own character.
    pub physics_skipped: u64,
    /// Heartbeats the loop actually served. A session whose `stall_ticks` stops
    /// rising while a stall is reported is a loop blocked inside a write.
    pub stall_ticks: u64,
    /// Stall lines printed, so a test can assert the report happened and the
    /// end-of-session summary can say whether the session ever went quiet.
    pub stalls_reported: u64,
    /// Reliable writes that took longer than [`WRITE_STALL_MS`] and were given
    /// up on. A non-zero value is the one explanation for a session whose
    /// counters froze: every write in this loop goes through one sender whose
    /// stream lock is held across the await, so a peer that stops reading
    /// stalls the loop itself — and a stalled loop is the tick, the counters and
    /// the flush together.
    pub writes_stalled: usize,
    /// Sends that failed outright (a closed or reset stream).
    pub writes_refused: usize,
    /// Streaming: the regions the server has sent, where we last asked it to
    /// focus, whether the spawn acknowledgment went, and whether our own Player
    /// has appeared yet. A streaming place sends half a world until the client
    /// acknowledges the spawn region, so these four numbers say whether that
    /// handshake happened at all.
    pub regions: usize,
    pub focus_id: u32,
    pub focus_sent: usize,
    pub streaming_ready_sent: bool,
    pub streaming_resume_refused: usize,
    /// Our account's user id, and whether a character of ours has resolved.
    pub account_user_id: Option<u64>,
    pub character_seen: bool,
    /// The ids of every `Player` in the world, for finding ours.
    pub player_ids: std::collections::BTreeSet<String>,
    /// Ping packets that carried no request (a pure reply packet) and those
    /// whose request this client cannot answer truthfully. Both counted so a
    /// session with pings and no replies names the reason.
    pub ping_unanswered: usize,
    pub ping_refused: usize,
    /// The integrity status word a ping reply carries. Zero until the session
    /// has something to say about its own integrity, which is honest: rove's
    /// responder refuses to invent it, and so does this.
    pub integrity_status: u32,
    /// Replies the session wrote back (markers, handshakes) and those the
    /// transport refused. A session with a rising `replies_failed` is one the
    /// server will throttle.
    pub replies_sent: usize,
    pub replies_failed: usize,
    /// Packets on a channel this client does not dispatch: counted so the
    /// report can name a stream the session saw and did nothing with.
    pub unhandled: usize,
    /// World packets held because globals had not arrived yet, and how many of
    /// those were later fed. A server sends replication on more than one
    /// stream, so arrival order is not protocol order: on a real join 793
    /// replication packets arrived before globals, and refusing them (which is
    /// what the decoder does without a world to apply them to) lost that part
    /// of the place.
    pub held: usize,
    pub released: usize,
    /// Held packets dropped because the bound was reached.
    pub dropped: usize,
    /// World packets waiting for globals, in arrival order.
    held_packets: std::collections::VecDeque<(u8, u32, Vec<u8>)>,
    /// Reliable streams the server opened and this session accepted. A report
    /// that says "no packet arrived" has to say how many streams it was
    /// reading, or it cannot tell silence from a stream that never opened.
    pub streams: usize,
    /// Unreliable datagrams read, and the time-sync probe's requests and
    /// replies. The probe is part of the pre-login handshake, so its silence is
    /// a diagnosis: a request with no reply is a server that is not answering.
    pub datagrams: usize,
    pub sync_requests: usize,
    pub sync_replies: usize,
    /// Where the world goes while the session runs (M3). `None` in the offline
    /// replay and the harness, which read the document when the session ends.
    ///
    /// The editor cannot be given `&Document` across threads and cannot be given
    /// a `Document` it must give back later, so the handover is a *swap*: this
    /// field is the editor's side of it (`live_world::LiveWorld`), and after
    /// every drain the world here changes hands with the one the renderer is
    /// drawing.
    pub handover: Option<crate::live_world::LiveWorld>,
    /// Packets this session must send back on `(application, channel)`.
    ///
    /// A join is not receive-only: the server asks the client things and waits
    /// for the answer before it sends the next thing. The marker handshake
    /// (`132` → `131, 4`) is answered here rather than in the network loop so
    /// the decision lives next to the packet that caused it, and the loop only
    /// writes what it finds.
    pub outbound: Vec<Outbound>,
    /// **Unreliable channels, as the server announces them.**
    ///
    /// A datagram names only a `wire_id`; which application and channel it
    /// belongs to arrives once, on the reliable `CONTROL_CHANNEL` stream, as an
    /// announcement (`parse_control_open`). Without this map every datagram but
    /// the clock's was thrown away — and a live server sends the *interesting*
    /// packets there: replication over unreliable transport, pings, instance
    /// state. The phone's log is what that looks like: 40 seconds of a world
    /// arriving with every part frozen, because every datagram was dropped.
    pub channels: std::collections::BTreeMap<u32, (u8, u32)>,
    /// Datagrams that named a `wire_id` no announcement had described.
    pub unknown_datagrams: u64,
    /// Datagrams fed through [`Session::feed_on`] (everything but the clock's).
    pub datagrams_fed: u64,
    /// Highest unreliable datagram sequence accepted per `wire_id`, used to
    /// drop out-of-order / duplicate world datagrams before they reach ISR.
    #[cfg_attr(not(feature = "transport"), allow(dead_code))]
    datagram_sequences: std::collections::BTreeMap<u32, u64>,
    /// Out-of-order or duplicate world datagrams dropped by sequence fencing.
    pub stale_datagrams: u64,
    /// Fragments that arrived incomplete (the transport splits large
    /// datagrams; an incomplete one is not a packet).
    pub fragmented_datagrams: u64,
    /// Datagrams the transport could not parse at all.
    pub unreadable_datagrams: u64,
    /// Signed-program challenges (`155`) the server sent, and how many this
    /// client could answer. Zero answered: there is no signature trust store
    /// in this build, and a fabricated reply would be rejected — but the
    /// number is what names the reason a server is holding state back.
    pub program_challenges: u64,
    pub program_answered: u64,
    /// **The world view before the receipt about to be drained.**
    ///
    /// `RuntimeDeltaNormalizer` refuses a record whose first action sequence is
    /// at or below the view's sequence — it needs the world as it stood *before*
    /// the delta, to know a `set`'s class and to prove a create is unambiguous.
    /// The committed world is read *after* the packet, so this is captured at
    /// ingest and consumed by the next drain.
    pre_view: Option<rove_client_core::world::WorldView>,
    /// rove's per-record normaliser. Built once the schema is installed: it
    /// holds the class → property → type index that turns a raw wire value
    /// (`ReplicationPV` type 57, `CFrame` type 27/51 without its tag, a
    /// lowercase `size` type 22) into the one the bridge can convert. Without
    /// it a live `Workspace` has every instance and **no `Part.CFrame` and no
    /// `Part.Size`** — the map exists and cannot be drawn or stood on.
    normalizer: Option<rove_client_core::runtime_delta::RuntimeDeltaNormalizer>,
    /// The world tag `13`: rove's "the initial world has arrived". Some packets
    /// (markers, streaming) must not be answered before it.
    initial_tag: bool,
    /// Records the normaliser refused, counted rather than swallowed: a refusal
    /// here means the bridge read that record's raw wire shape.
    normalize_refused: u64,
    /// The `155` handler for this allocation: one per session, with its own
    /// bounded duplicate cache and its own job id. Built on the first challenge.
    program_auth: Option<crate::program_check::ProgramAuth>,
    /// The allocation's `game.JobId`, which the challenge program reads.
    game_id: Option<String>,
    /// A test's scope, when there is no globals packet to commit one. Never set
    /// in a real session: `core.scope()` is the only honest answer there.
    marker_gate_open_for_test: bool,
    /// Challenges refused (a bad container, a failed signature, a VM that would
    /// not run it). Named separately from answered, because a server that holds
    /// a client back names no reason of its own.
    pub program_refused: u64,
    /// **Where this client is**, as `ReplicationFocus` asks the server to
    /// stream around: the last position fed in from the renderer (its camera
    /// or character). `None` until the first frame reports one.
    pub focus_position: Option<[f32; 3]>,
    /// The last focus position a packet was sent for, so an idle client does
    /// not ask the server to re-stream a region it already has every tick.
    pub focus_last_sent: Option<[f32; 3]>,
    /// When that packet went, for [`Session::refocus`].
    pub focus_at: Option<std::time::Instant>,
    /// `CFrame` acknowledgments (`0x83` on `(4, 1)`). The server holds a
    /// property's next version until the client confirms the one it sent, so a
    /// client that never acknowledges is a client the world stops moving for.
    property_acks: rove_client_core::property_acknowledgments::PropertyAcknowledgments,
    client_property_versions: rove_client_core::client_properties::ClientPropertyVersions,
    /// Property-change records delivered to the ack path, including any that
    /// arrived before its schema or world view were available.
    pub property_changes_received: u64,
    /// Bounded warning cadence for errors from the acknowledgment queue.
    property_ack_errors: u64,
    /// Property acknowledgments the transport accepted.
    pub property_acks_sent: u64,
    /// The property-acknowledgment payload in flight, until the transport says
    /// whether it was written.
    ack_in_flight: Option<u64>,
    /// **The monotonic clock a ping reply's first three words are read from.**
    ///
    /// Milliseconds since this session was created, modulo `u32`. Not counters:
    /// a reply whose "received / queued / written" words are packet and instance
    /// counts makes the server's queue-delay estimate read seconds of delay for
    /// a session with none, which is why a reply has to carry real clocks.
    ping_clock: crate::ping::PingClock,
    /// The ping request queue: bounded, one write in flight, telemetry-blocked
    /// rather than filled in. Every request on `(4, 3)` — before globals from the
    /// wire decoder, after globals from the committed record — goes here.
    ping_responder: crate::ping::PingResponder,
    /// What a ping reply's integrity word may say: only checks this session ran.
    integrity: crate::session_integrity::SessionIntegrity,
    /// `0xe3` on application 4: an extended packet family whose presence says
    /// the legacy replication statistics this client does not collect are being
    /// asked for, which blocks that part of a reply instead of sending zeros.
    extended_family_seen: bool,
    /// The capability bits the server negotiated at connect (`0x10_0000` is the
    /// QUIC profile `rove` reports statistics-zero on).
    negotiated: u64,
    /// Replies the responder would not prepare (a missing observation, an
    /// unsupported request). Counted so "requests with no replies" has a reason
    /// next to it on the overlay.
    pub ping_prepare_failures: u64,
    /// Character-root physics records written and refused. A session whose world
    /// renders and whose character is frozen on the server has a zero here, and
    /// that is the number that says why the two disagree.
    pub physics_frames_sent: u64,
    pub physics_frames_failed: u64,
    /// Outgoing ISR (`161`) owned-part packets written/failed on `(4, 5)` wire 10.
    pub isr_packets_sent: u64,
    pub isr_packets_failed: u64,
    /// Client-created `RightGrip` Welds currently active on the server, keyed
    /// by session-scoped wire GUID (`"{scope}:{index}"`).
    pub(crate) active_right_grips: std::collections::HashMap<String, ActiveRightGrip>,
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveRightGrip {
    pub tool_id: String,
    pub hand_id: String,
    pub handle_id: String,
}

impl Session {
    /// A session over an empty place. The document is a bare DataModel, which
    /// is what a join's globals packet fills with the place's roots.
    pub fn new() -> Self {
        // StreamReplicationFocusItem (0x1a / 26) is server-to-client only in
        // Roblox's streaming protocol (`Player.ReplicationFocus` and
        // `AddReplicationFocus` are server-side only). Sending `[131, 26]` from
        // client to server on stream 4/1 causes Roblox's ServerReplicator to
        // close stream 4/1 and silently stop replicating until QUIC times out.
        // Match upstream rove's opt-in semantics: `ROVE_SEND_FOCUS` enables it.
        Self::with_focus_enabled(std::env::var_os("ROVE_SEND_FOCUS").is_some())
    }

    /// Construct a session with an explicit focus policy. Useful for controlled
    /// comparisons without mutating the process environment in parallel tests.
    pub fn with_focus_enabled(focus_enabled: bool) -> Self {
        // `with_limits_live`: a join's packets come from a real server, and a
        // record this client cannot fully decode must cost that record, not
        // the packet (upstream's lenient ISR policy; see rove's session.rs).
        let mut core = SessionCore::with_limits_live(16384, 32 << 20)
            .expect("a session with sane limits");
        let reader = core.retain(0).expect("a journal reader");
        Self {
            worker_timing: WorkerTiming::new(),
            core,
            document: Document::empty(),
            live: Live::new(),
            converter: ValueConverter::default(),
            reader,
            cursor: 0,
            ingested: Ingested::default(),
            applied: ApplyStats::default(),
            stage: Stage::Idle,
            arrivals: std::collections::BTreeMap::new(),
            other_streams: 0,
            pings: 0,
            features: 0,
            markers: 0,
            application_closes: 0,
            application_close: None,
            marker_refused: 0,
            markers_queue: rove_client_core::replication_out::MarkerQueue::new(),
            marker_replies: 0,
            started: std::time::Instant::now(),
            #[cfg(feature = "transport")]
            logged_in_at: None,
            rows_applied: 0,
            remote_events_seen: 0,
            animation_events_seen: 0,
            sound_events_seen: 0,
            rpc: None,
            announced_players: None,
            streamer_seen: false,
            focus_enabled,
            last_packet_at: None,
            physics_skipped: 0,
            stall_ticks: 0,
            stalls_reported: 0,
            acknowledged_through: 0,
            acknowledged_errors: 0,
            writes_stalled: 0,
            writes_refused: 0,
            regions: 0,
            focus_id: 0,
            focus_sent: 0,
            streaming_ready_sent: false,
            streaming_resume_refused: 0,
            account_user_id: None,
            character_seen: false,
            player_ids: std::collections::BTreeSet::new(),
            ping_unanswered: 0,
            ping_refused: 0,
            integrity_status: 0,
            replies_sent: 0,
            replies_failed: 0,
            unhandled: 0,
            streams: 0,
            held: 0,
            released: 0,
            dropped: 0,
            held_packets: std::collections::VecDeque::new(),
            datagrams: 0,
            sync_requests: 0,
            sync_replies: 0,
            handover: None,
            outbound: Vec::new(),
            channels: std::collections::BTreeMap::new(),
            unknown_datagrams: 0,
            datagrams_fed: 0,
            datagram_sequences: std::collections::BTreeMap::new(),
            stale_datagrams: 0,
            fragmented_datagrams: 0,
            unreadable_datagrams: 0,
            program_challenges: 0,
            program_answered: 0,
            pre_view: None,
            normalizer: None,
            initial_tag: false,
            normalize_refused: 0,
            program_auth: None,
            game_id: None,
            marker_gate_open_for_test: false,
            program_refused: 0,
            focus_position: None,
            focus_last_sent: None,
            focus_at: None,
            property_acks: rove_client_core::property_acknowledgments::PropertyAcknowledgments::new(),
            client_property_versions: Default::default(),
            property_changes_received: 0,
            property_ack_errors: 0,
            property_acks_sent: 0,
            ack_in_flight: None,
            ping_clock: crate::ping::PingClock::new(std::time::Instant::now()),
            ping_responder: crate::ping::PingResponder::new(64)
                .expect("a ping queue bound of 64 is inside the protocol's 1..=128"),
            integrity: crate::session_integrity::SessionIntegrity::new(),
            extended_family_seen: false,
            negotiated: 0,
            ping_prepare_failures: 0,
            physics_frames_sent: 0,
            physics_frames_failed: 0,
            isr_packets_sent: 0,
            isr_packets_failed: 0,
            active_right_grips: std::collections::HashMap::new(),
        }
    }

    pub(crate) fn prune_right_grip_on_remove(&mut self, id: &str) {
        self.active_right_grips.retain(|gid, g| {
            gid != id && g.hand_id != id && g.handle_id != id && g.tool_id != id
        });
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    /// The world, moved out and replaced with an empty one.
    ///
    /// For the end of a session, when a caller on another thread (the join
    /// worker) hands the place it built to the editor. A `Document` is not
    /// `Clone` and is not made so here: it owns a DOM and a journal, and two
    /// copies of a live place would be two different worlds.
    pub fn take_document(&mut self) -> Document {
        std::mem::replace(&mut self.document, Document::empty())
    }

    pub fn document_mut(&mut self) -> &mut Document {
        &mut self.document
    }

    /// Feed one packet. Bytes are handed to the decoder as they are: rove's
    /// readers know their own framing (the schema carries a zstd envelope, the
    /// globals packet does not), so a session must not re-frame anything.
    ///
    /// A refusal is counted and returned as `false`; it never aborts the
    /// session.
    /// Record an application-close signal and publish it as a redirect
    /// (Phase E-2). Numeric fields only are ever logged.
    fn note_application_close(&mut self, close: (u8, u32, u32)) {
        let (application, class, code) = close;
        self.application_closes += 1;
        if self.application_close.is_none() {
            self.application_close = Some(close);
        }
        log::warn!(
            "session: application close on {application} (class {class}, code {code}); server redirect/end signal"
        );
        if let Some(handover) = &self.handover {
            handover.publish_redirect(crate::live_world::Redirect::application_close(
                application, class, code,
            ));
        }
    }

    pub fn feed(&mut self, payload: &[u8]) -> bool {
        // A replay has no channel of its own; the world's is the one it stands
        // for. Routed through the dispatch so a recording takes the same path
        // a live join does, holding included.
        self.feed_on(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload)
    }

    /// Feed a packet and report how many handshake replies it left behind.
    ///
    /// The network loop writes `outbound` after every packet and does not care
    /// which packet asked; a test does, and this is the count it can assert
    /// without reaching into the queue.
    #[doc(hidden)]
    pub fn outbound_len(&self) -> usize {
        self.outbound.len()
    }

    /// A packet that arrived on a known channel: dispatch on where it came
    /// from, then feed the world's packets to the decoder.
    ///
    /// The dispatch is not decoration. Upstream routes on
    /// `(application, channel, first byte)` because a server sends several
    /// kinds of packet on the same reliable stream, and two of them collide
    /// with the world's ids:
    ///
    /// - a **replication ping** is `0x83` — the same first byte as replication
    ///   (131) — but arrives on application 4 channel 3, and decoding it as
    ///   replication would corrupt the world;
    /// - the **feature table** is `0x93` (147) and the **marker** reply is
    ///   `0x84` (132), both on channel 1, and both are handshake steps rather
    ///   than world state.
    ///
    /// Returns whether the packet was world state the decoder accepted.
    pub fn feed_on(&mut self, application: u8, channel: u32, payload: &[u8]) -> bool {
        let fed = self.dispatch(application, channel, payload);
        // After the packet, not inside it: see `settle`.
        self.settle();
        fed
    }

    /// The dispatch itself, without the handshakes a packet can unblock.
    fn dispatch(&mut self, application: u8, channel: u32, payload: &[u8]) -> bool {
        self.note_arrival(application, channel, payload);
        // **A channel announcement**, before anything else looks at the packet:
        // it is how a datagram's bare `wire_id` becomes `(application,
        // channel)`, and it travels on the reliable control channel rather than
        // on the world's. (`parse_control_open` is rove's own reader: a
        // ten-byte `2, app, channel u32 be, wire u32 be`.)
        if channel == rove_client_core::channels::CONTROL_CHANNEL {
            // The one `settle` for every outcome is at the end of this function:
            // calling it here as well drained the marker queue twice for a
            // control packet and made "markers sent" double-count.
            return self.control_channel(application, payload);
        }
        // Application 0 carries close signals (rove routes them there);
        // an application-close here ends the old server session.
        if application == 0 {
            if let Some(close) = parse_application_close(payload, application) {
                self.note_application_close(close);
                return false;
            }
        }
        let kind = payload.first().copied().unwrap_or(0);
        match (application, channel, kind) {
            // The schema and the globals: these are what make a world, and
            // they are fed in whichever order they arrive.
            (REPLICATION_APPLICATION, REPLICATION_CHANNEL, 129 | 151) => {
                let globals = kind == 129;
                let fed = self.feed_inner_on(application, channel, payload);
                // Globals are what the held packets were waiting for.
                if globals && fed {
                    self.release_held();
                }
                fed
            }
            // Replication needs globals. They arrive on a *different* stream
            // (4/2) from the replication stream, so a server's packets are in
            // protocol order on the wire and not in arrival order here: on a
            // real join 793 replication packets arrived before globals, and the
            // decoder refuses each of them without a world. Holding them and
            // feeding them once globals commit is what makes the whole place
            // arrive instead of most of it.
            (REPLICATION_APPLICATION, REPLICATION_CHANNEL, 131) => {
                if self.core.scope().is_none() {
                    self.hold(application, channel, payload);
                    false
                } else {
                    self.feed_inner_on(application, channel, payload)
                }
            }
            // Instance state (161) rides application 4 channel 5, and is the
            // packet most of a real place's world arrives in. It needs a world
            // for the same reason replication does.
            (REPLICATION_APPLICATION, INSTANCE_STATE_CHANNEL, 161) => {
                if self.core.scope().is_none() {
                    self.hold(application, channel, payload);
                    false
                } else {
                    self.feed_instance_state(payload)
                }
            }
            // Replication on channel 3 is the world *after* globals; before
            // them the same kind is a ping (upstream's `if scope.is_none()`).
            (REPLICATION_APPLICATION, PING_CHANNEL, 131) => {
                if self.core.scope().is_none() {
                    self.ping_requested(payload)
                } else {
                    self.feed_inner_on(application, channel, payload)
                }
            }
            // **A signed-program challenge (`155`).** The server asks the
            // client to run a program it signed and answer with the result; a
            // client that ignores it is one the server does not trust, and it
            // answers by holding the character and the map back. rove's
            // `ProgramAuth` does the verification and the reply
            // (`program_check.rs`), including a duplicate cache, and this
            // session has no signature trust store yet — so the packet is
            // *named* rather than silently counted as unhandled, and the
            // report says how many went unanswered.
            (REPLICATION_APPLICATION, REPLICATION_CHANNEL, 155) => {
                self.program_challenges += 1;
                match self.program_challenge(payload) {
                    Some(reply) => {
                        self.program_answered += 1;
                        self.outbound
                            .push(Outbound::Reply(application, channel, reply));
                        true
                    }
                    None => false,
                }
            }
            // The server's feature-name/value table: the one packet that says
            // which encoding the server will use for the session.
            (REPLICATION_APPLICATION, REPLICATION_CHANNEL, 147) => self.features_offered(payload),
            // A marker round-trip. The server sends `132` and waits for the
            // reply before it streams: rove's client answers with
            // `replication_out::marker_reply` (kind 131, sub 4, the marker
            // echoed, a zero trailer), and a client that only *counted* the
            // request left the handshake open — the world arrived slowly or not
            // at all. Answered here, where the request is understood.
            //
            // The echo waits until the client scope and initial world tag
            // are present; the readiness gate preserves their ordering.
            (REPLICATION_APPLICATION, REPLICATION_CHANNEL, 132) => {
                self.markers += 1;
                match self.markers_queue.add(payload) {
                    Ok(()) => true,
                    Err(error) => {
                        // A marker we cannot read is the server's, not a reason
                        // to drop the session; counted so the report says so.
                        self.marker_refused += 1;
                        log::warn!("session: marker request refused: {error}");
                        false
                    }
                }
            }
            _ => {
                self.unhandled += 1;
                false
            }
        }
    }

    /// Finish the packet: release any marker the gate now allows, and answer any
    /// ping a committed record carried.
    ///
    /// Both happen here rather than inside the arms because both depend on what
    /// this packet changed: a marker's gate is opened by a *record* in an earlier
    /// packet, and a ping is a record's own field. Calling this after the packet
    /// has been fed is what makes the order right in one place instead of three.
    fn settle(&mut self) {
        self.drain_markers();
    }

    /// A packet on the reliable control channel: a datagram channel's
    /// announcement, a close, or the empty open the client itself sends.
    ///
    /// The announcement is the whole point: `(2, application, channel, wire)`
    /// is the only thing that says what a datagram's `wire_id` means, and a
    /// client that does not keep the map reads every datagram but the clock's
    /// as unknown. rove's own session does exactly this
    /// (`live_session.rs:2117`), with a cap and a re-assignment check; both are
    /// kept, because a server that reassigns a wire id mid-session is telling
    /// this client something it must not silently accept.
    fn control_channel(&mut self, application: u8, payload: &[u8]) -> bool {
        match payload.first().copied() {
            // An announcement: `2, app, channel u32, wire u32`.
            Some(2) => match rove_client_core::channels::parse_control_open(payload) {
                Ok((app, channel, wire)) => {
                    if self.channels.len() >= MAX_DATAGRAM_CHANNELS
                        && !self.channels.contains_key(&wire)
                    {
                        log::warn!(
                            "session: the server announced more than {MAX_DATAGRAM_CHANNELS} \
                             datagram channels; {wire} is not tracked"
                        );
                        return false;
                    }
                    let wanted = (app, u32::from(channel));
                    if self
                        .channels
                        .get(&wire)
                        .is_some_and(|existing| *existing != wanted)
                    {
                        log::warn!(
                            "session: wire id {wire} was re-announced as {app}/{channel}, \
                             it was {:?}",
                            self.channels.get(&wire)
                        );
                        return false;
                    }
                    self.channels.insert(wire, wanted);
                    log::debug!("session: datagram channel {app}/{channel} is wire {wire}");
                    true
                }
                Err(error) => {
                    log::warn!("session: a control-channel announcement was refused: {error}");
                    false
                }
            },
            // An application-close on the control channel: the server is
            // ending this application (rove's session ends on it too).
            _ if parse_application_close(payload, application).is_some() => {
                let close = parse_application_close(payload, application).expect("checked above");
                self.note_application_close(close);
                false
            }
            // The empty open (`[0, 0]`) a client sends, or anything else: not
            // world state either way.
            _ => {
                self.unhandled += 1;
                let _ = application;
                false
            }
        }
    }

    /// **One unreliable datagram, routed.** The clock's channel goes to the
    /// time-sync probe; everything else is a game packet that arrived over
    /// datagrams instead of a stream, and goes through the same
    /// [`Session::feed_on`] dispatch a reliable one takes.
    ///
    /// Upstream does this per datagram (`live_session.rs:2138`: look the wire id
    /// up, then `(6, 3)` to the clock and everything else into the world). This
    /// join used to keep only the clock's and drop the rest, which is why a
    /// live world arrived with its instances and none of its motion.
    ///
    /// Returns whether the packet was world state this session accepted.
    #[cfg(feature = "transport")]
    pub fn datagram(
        &mut self,
        wire_id: u32,
        sequence: u64,
        payload: &[u8],
        clock: &SessionWireClock,
        sync: &mut TimeSyncProbe,
    ) -> bool {
        self.last_packet_at = Some(std::time::Instant::now());
        let Some(&(application, channel)) = self.channels.get(&wire_id) else {
            self.unknown_datagrams += 1;
            if self.unknown_datagrams == 1 {
                // Said once, with the wire id: the first unannounced datagram is
                // the answer to "is the server sending at all", and a repeated
                // line would be 40 seconds of the same sentence.
                log::warn!(
                    "session: a datagram named wire id {wire_id}, which no control-channel \
                     announcement described; it cannot be routed"
                );
            }
            return false;
        };
        // The clock's own two datagram channels (6/2 and 6/3 upstream): the
        // probe reads them, and they are not world state.
        if application == CLOCK_APPLICATION && channel == CLOCK_CHANNEL {
            match sync.receive(payload, clock, true) {
                Ok(true) => self.sync_replies += 1,
                Ok(false) => {}
                Err(error) => log::warn!("session: time-sync reply refused: {error}"),
            }
            return false;
        }
        // Reject out-of-order and duplicate unreliable world datagrams per
        // `wire_id` before they reach ISR decoding (an unsequenced channel
        // that always emits 0 is still allowed through).
        match self.datagram_sequences.entry(wire_id) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(sequence);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let prev = *entry.get();
                if prev > 0 && sequence <= prev {
                    self.stale_datagrams = self.stale_datagrams.saturating_add(1);
                    return false;
                }
                if sequence > prev {
                    entry.insert(sequence);
                }
            }
        }
        self.datagrams_fed += 1;
        self.feed_on(application, channel, payload)
    }

    /// **Ask the streaming server to keep the region around us.**
    ///
    /// Called on the same tick as the clock probe, not by the renderer: the join
    /// is a thread of its own and the editor's camera is on the other side of
    /// the handover. When enabled, reuse the last position to refresh the focus
    /// before `FOCUS_TIMEOUT_MS` expires.
    ///
    /// Returns whether a packet was queued (the caller flushes).
    ///
    /// Not behind `transport`: nothing here touches a socket. Its one caller
    /// sits in the receive loop, and the rule it holds — *no region, no focus* —
    /// is exactly the kind of thing that has to be checkable without one.
    pub fn refocus(&mut self, from_editor: Option<[f32; 3]>) -> bool {
        // Where the view is, if the editor has said: the camera moves with the
        // character, so this is the region the player is actually in. Before the
        // first frame that says, the spawn region's own focus (`note_regions`)
        // is the only candidate, if this experiment is enabled.
        // The editor asks every frame (`LiveWorld::focus`); on a place with no
        // streamer there is nobody to ask, and `request_focus` is where that is
        // decided.
        if let Some(position) = from_editor {
            if self.request_focus(position, false) {
                return true;
            }
        }
        // An editor position that has not moved far enough still needs the
        // periodic refresh. `request_focus` retained that latest position above;
        // returning early on every stationary frame suppressed the keep-alive.
        // Refresh before `FOCUS_TIMEOUT_MS`, even while standing still.
        let Some(sent_at) = self.focus_at else {
            return false;
        };
        if sent_at.elapsed() < FOCUS_REFRESH {
            return false;
        }
        let Some(position) = self.focus_position else {
            return false;
        };
        self.request_focus(position, true)
    }

    /// Whether a wire id is the clock's `(6, 3)`, by the map and nothing else.
    ///
    /// Deliberately *not* behind `transport`: it is a map lookup, it is what
    /// decides which channel's bytes a reader sees, and a test that cannot ask
    /// the question without a socket is a test that does not ask it. (The
    /// `datagram` that uses it needs the probe and the clock, and stays gated.)
    pub fn datagram_is_clock(&self, wire_id: u32) -> bool {
        self.channels
            .get(&wire_id)
            .is_some_and(|&(application, channel)| {
                application == CLOCK_APPLICATION && channel == CLOCK_CHANNEL
            })
    }

    /// **Where we are, for the server's streamer.** Focus is enabled by default,
    /// but only sent after a region confirms the server uses streaming.
    ///
    /// Sent when the position has moved meaningfully since the last one, not
    /// every frame: a focus packet names a radius, and re-sending the same
    /// region is asking for parts that already arrived. `force` sends once
    /// regardless, for the first frame after the character binds.
    pub fn request_focus(&mut self, position: [f32; 3], force: bool) -> bool {
        // This gate covers region, editor, and refresh requests and does not
        // gate the separately prepared streaming-ready acknowledgment.
        if !self.focus_enabled || !self.streamer_seen {
            self.focus_position = Some(position);
            return false;
        }
        self.focus_position = Some(position);
        let moved = match self.focus_last_sent {
            None => true,
            Some(last) => {
                let d = |a: usize| position[a] - last[a];
                d(0) * d(0) + d(1) * d(1) + d(2) * d(2) >= FOCUS_MOVE_STUDS * FOCUS_MOVE_STUDS
            }
        };
        if !moved && !force {
            return false;
        }
        self.focus_id = self.focus_id.wrapping_add(1);
        if let Ok(packet) = rove_client_core::replication_out::replication_focus(
            self.focus_id,
            position,
            FOCUS_RADIUS_STUDS,
            FOCUS_TIMEOUT_MS,
        ) {
            self.outbound
                .push(Outbound::Reply(REPLICATION_APPLICATION, REPLICATION_CHANNEL, packet));
            self.focus_sent += 1;
            self.focus_last_sent = Some(position);
            self.focus_at = Some(std::time::Instant::now());
            true
        } else {
            false
        }
    }

    /// The feature table: names and values, in wire order.
    fn features_offered(&mut self, payload: &[u8]) -> bool {
        match crate::login::feature_configuration(payload) {
            Ok(entries) => {
                // The same switch rove's client makes from this packet: the
                // adaptive property compressor decides the property encoding.
                let legacy_pv = entries
                    .iter()
                    .find(|(name, _)| name == "DebugAdaptivePVCompressor")
                    .is_some_and(|(_, value)| value == "false");
                self.core.set_instance_state_legacy_pv(legacy_pv);
                self.features = entries.len();
                true
            }
            Err(error) => {
                log::warn!("session: feature table refused: {error}");
                self.ingested.refused += 1;
                false
            }
        }
    }

    /// A replication ping. Counted, not answered.
    ///
    /// A reply must carry measured telemetry — this session's replication
    /// statistics and integrity inventory — and upstream blocks a reply rather
    /// than invent one (`PingTelemetryProvider` has no defaults for exactly
    /// this reason). Until that measurement is ported, a fabricated reply would
    /// be a lie told to the server in its own protocol, so the count is what
    /// the report carries and the answer is left out.
    /// Tell a streaming server we have the spawn region, so it will send the
    /// character and the parts around it.
    ///
    /// This is rove's `prepare_streaming_resume`, and it exists because of a
    /// chicken-and-egg a streaming place creates: the server holds the
    /// character until the client acknowledges the spawn region, and a client
    /// waiting for the character before acknowledging waits forever. Half a
    /// DataModel — Models with no parts in them, no character — is what that
    /// deadlock looks like from the outside.
    ///
    /// What "we have it" means is evidence, not a timer: a region received, or
    /// a `Player` of ours in the world, or a resolved character. rove's own
    /// comment records that some servers never publish regions before the ack,
    /// so the character resolves first there — and at least one of the three
    /// must hold before anything is sent.
    ///
    /// Sent once per session on `(4, 1)`, the reliable world stream.
    fn prepare_streaming_resume(&mut self) -> bool {
        if self.streaming_ready_sent {
            return false;
        }
        let Some(view) = self.core.world_view() else {
            return false;
        };
        // Our own Player: the one whose `UserId` is the account's.
        let me = self.local_player_in(&view);
        // The evidence: a Player of ours exists, or a character has resolved.
        let character = self.character_seen;
        let Some(player) = me else {
            // No Player of ours yet. Not a failure — this is asked again after
            // the next packet — but a character with no Player is not evidence
            // enough to spend the one acknowledgment on.
            return false;
        };
        if !character && self.regions == 0 {
            // Nothing proves the region arrived, and a `131, 3` sent on a guess
            // tells the server we have a world we do not have.
            return false;
        }
        let Some((property, property_type)) = self.gameplay_paused() else {
            return false;
        };
        let Ok(guid) = parse_instance_guid(player) else {
            return false;
        };
        let evidence = rove_client_core::replication_out::StreamingEvidence {
            player_spawned: character,
            spawn_region_received: true,
        };
        match rove_client_core::replication_out::streaming_ready(
            guid,
            property,
            property_type,
            evidence,
        ) {
            Ok(payload) => {
                self.outbound
                    .push(Outbound::Reply(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload));
                self.streaming_ready_sent = true;
                true
            }
            Err(error) => {
                // Counted, not fatal: the next packet asks again.
                log::debug!("session: streaming resume not encoded: {error}");
                false
            }
        }
    }

    /// **Our own** `Player`, the one whose `UserId` is the account's.
    ///
    /// Ours specifically: a server sends every player in the place, and a
    /// session that names the first `Player` it sees as "me" spawns, focuses
    /// and simulates somebody else's character. `None` until the account id is
    /// known and a `Player` carries it.
    fn local_player_in(&self, view: &rove_client_core::world::WorldView) -> Option<&String> {
        let uid = self.account_user_id?;
        self.player_ids.iter().find(|id| {
            view.class_name(id) == Some("Player")
                && view
                    .get_property(id, "UserId")
                    .and_then(|v| v.as_f64())
                    .is_some_and(|v| v as u64 == uid)
        })
    }

    /// The same lookup against the committed world.
    fn local_player(&self) -> Option<String> {
        let view = self.core.world_view()?;
        self.local_player_in(&view).cloned()
    }

    /// Retain the received top-level Players provenance before subsequent
    /// updates can replace its transport-only metadata.
    fn note_rpc_ingest(&mut self, outcome: IngestOutcome) {
        match outcome {
            IngestOutcome::SchemaInstalled { .. } => self.core.set_remote_success_variants_preserved(true),
            IngestOutcome::GlobalsCommitted { .. } => {
                if let (Some(scope), Some(view)) = (self.core.scope(), self.core.world_view()) {
                    match rove_client_core::rpc::AnnouncedPlayers::from_globals(scope, &view) {
                        Ok(proof) => self.announced_players = proof,
                        Err(_) => log::warn!("session: invalid Players provenance for live RPC"),
                    }
                }
            }
            _ => {}
        }
    }

    /// Initialise RPC only for this pinned allocation's uniquely received Player.
    fn ensure_rpc(&mut self) -> Result<(), &'static str> {
        if self.rpc.is_some() { return Ok(()); }
        if self.negotiated & BYTECODE_RANGE_CAPABILITY == 0 { return Err("session capabilities unavailable"); }
        let scope = self.core.scope().ok_or("session scope unavailable")?;
        let uid = self.account_user_id.ok_or("session user unavailable")?;
        let view = self.core.world_view().ok_or("session world unavailable")?;
        let mut matches = self.player_ids.iter().filter(|id| {
            view.class_name(id) == Some("Player")
                && view.get_property(id, "UserId").and_then(|v| v.as_f64()) == Some(uid as f64)
        });
        let player = matches.next().ok_or("local Player unavailable")?;
        if matches.next().is_some() { return Err("ambiguous local Player"); }
        let guid = parse_instance_guid(player).map_err(|_| "invalid local Player id")?;
        let mut rpc = rove_client_core::rpc::RpcSession::new(scope, uid, guid, BYTECODE_RANGE_CAPABILITY as u32)
            .map_err(|_| "invalid RPC session")?;
        if let Some(proof) = self.announced_players.clone() {
            rpc.retain_announced_players(proof).map_err(|_| "invalid Players provenance")?;
        }
        self.rpc = Some(rpc);
        Ok(())
    }

    /// Whether **our** Player has a `Character` that is in the world.
    ///
    /// Any `Player` with a character is not the same question: the server sends
    /// the whole `Players` service, so every other player in the place has one
    /// long before ours exists. Answering with "somebody has a character" is
    /// how a session decides it has spawned, tells the server it has the spawn
    /// region, and then stands at the origin looking at its own overlay.
    fn character_present(&self) -> bool {
        let Some(me) = self.local_player() else {
            return false;
        };
        if self.handover.is_some() {
            // In handover mode the worker thread does not mirror `Document`,
            // so read `Player.Character` directly from `SessionCore`'s live view.
            let Some(view) = self.core.world_view() else {
                return false;
            };
            let Some(character_value) = view.get_property(&me, "Character") else {
                return false;
            };
            let Some(character_id) = character_value.get("$ref").and_then(|v| v.as_str()) else {
                return false;
            };
            return view.read_only_node(character_id).is_some_and(|node| {
                node.record_field("destroyed") != Some(serde_json::Value::Bool(true))
            });
        }
        self.live
            .referent(&me)
            .is_some_and(|r| match self.document.prop(r, "Character") {
                // `rustudio-core` re-exports the DOM crate as `__rbx`, which
                // is how a crate that only holds a `Document` names its
                // values without depending on `rbx_dom_weak` itself.
                Some(rustudio_core::__rbx::types::Variant::Ref(c)) => self.document.exists(c),
                _ => false,
            })
    }

    /// `Player.GameplayPaused`'s schema id **and type**, which the resume packet
    /// names.
    ///
    /// Both, from the schema, rather than an id from one lookup and a hardcoded
    /// `9` beside it: `streaming_ready` refuses a type that is not the boolean
    /// the server expects, so a schema that spelled it differently would fail
    /// silently with a number nobody could check. Read from one place and the
    /// mismatch becomes this session's own refusal.
    fn gameplay_paused(&self) -> Option<(u16, u8)> {
        let schema = self.core.schema()?;
        let class = schema.classes.iter().find(|c| c.name == "Player")?;
        let property = schema
            .properties
            .iter()
            .find(|p| p.name == "GameplayPaused" && class.properties.contains(&p.id))?;
        Some((u16::try_from(property.id).ok()?, property.type_id))
    }

    /// Where to ask the streamer to focus: the last region the server sent.
    ///
    /// Converts received 64-stud region cell indices to world-space centers,
    /// matching current rove upstream. Once the editor has a camera or
    /// character, `refocus` supplies its actual world position instead.
    /// Sent on `(4, 1)`, cycling the id the server echoes back.
    /// `note_regions` for a test: the region arithmetic and the focus gate are
    /// what the tests in `tests/focus_only_when_streaming.rs` are about, and
    /// driving them through a whole recorded stream would test the recording
    /// instead. The body is identical — this is not a second path.
    pub fn note_regions_for_test(&mut self, regions: &[serde_json::Value]) {
        self.note_regions(regions);
    }

    fn note_regions(&mut self, regions: &[serde_json::Value]) {
        self.regions += regions.len();
        let Some(center) = regions
            .last()
            .and_then(|region| region.get("coordinate"))
            .and_then(|c| c.as_array())
            .filter(|values| values.len() == 3)
        else {
            return;
        };
        let to_stud = |index: usize| (center[index].as_f64().unwrap_or(0.0) * 64.0 + 32.0) as f32;
        // All focus requests, including this region and later keep-alives,
        // go through the same policy and region gate in request_focus.
        self.streamer_seen = true;
        self.request_focus(
            [to_stud(0), to_stud(1), to_stud(2)],
            self.focus_last_sent.is_none(),
        );
    }

    /// A ping on `(4, 3)`, **before globals**: a request on the wire, not in a
    /// committed record.
    ///
    /// Queued, not answered inline. A reply is built from observations taken at
    /// three different moments — the packet's arrival, the queue's, and the
    /// socket write's — and it is the transport that knows the last one. So this
    /// only enqueues (with the arrival clock word), and `run` flushes the queue
    /// before the next read.
    ///
    /// A request this client cannot answer truthfully is *blocked*: rove's
    /// responder refuses a flagged request, a queue overflow, or a missing
    /// observation, and a fabricated reply is worse than a missing one because
    /// the server accepts it and then trusts the numbers.
    fn ping_requested(&mut self, payload: &[u8]) -> bool {
        self.pings += 1;
        // The arrival clock word, stamped here: the one moment this session can
        // honestly call "received".
        let received = self.ping_clock.word();
        let mut telemetry = self.ping_telemetry();
        match self
            .ping_responder
            .receive_packet(payload, received, &mut telemetry)
        {
            Ok(0) => {
                // Replies, or requests the client does not support: counted by
                // the responder, and nothing to write.
                self.ping_unanswered += 1;
                false
            }
            Ok(_) => true,
            Err(error) => {
                self.ping_refused += 1;
                log::warn!("session: a ping packet was refused: {error:?}");
                false
            }
        }
    }

    /// Move queued marker replies to outbound once scope and initial tag exist.
    fn drain_markers(&mut self) {
        if self.markers_queue.is_empty() {
            return;
        }
        let readiness = rove_client_core::replication_out::MarkerReadiness {
            client_scope_received: self.core.scope().is_some() || self.marker_gate_open_for_test,
            initial_world_tag_received: self.initial_tag,
        };
        for reply in self.markers_queue.drain(readiness) {
            self.outbound.push(Outbound::Reply(
                REPLICATION_APPLICATION,
                REPLICATION_CHANNEL,
                reply,
            ));
            self.marker_replies += 1;
        }
    }

    /// **Post-globals pings, which live in the record.**
    ///
    /// Once globals commit, `(4, 3, 131)` is world state to the decoder: the
    /// packet is committed as a receipt and its ping items land in
    /// `SessionRecord.pings`. This is where they are read. It is the whole of
    /// gap 3A — a session that fed those packets to the decoder and never looked
    /// at `record.pings` answered nothing at all after globals, so the server
    /// stopped trusting the client's liveness a second into the join.
    fn pings_for_record(&mut self, pings: &[serde_json::Value]) -> usize {
        if pings.is_empty() {
            return 0;
        }
        self.pings += pings.len();
        let received = self.ping_clock.word();
        let mut telemetry = self.ping_telemetry();
        match self
            .ping_responder
            .receive_records(pings, received, &mut telemetry)
        {
            Ok(enqueued) => {
                if enqueued == 0 {
                    self.ping_unanswered += 1;
                }
                enqueued
            }
            Err(error) => {
                self.ping_refused += 1;
                log::warn!("session: committed ping records were refused: {error:?}");
                0
            }
        }
    }

    /// This session's observations, as the responder asks for them.
    ///
    /// The statistics provider is deliberately strict about the profile: on
    /// anything but the QUIC profile (or once an `0xe3` extended-family packet
    /// has been seen) the legacy replication statistics are *not* collected, and
    /// zero is not a reading. It blocks the reply, as upstream blocks it.
    fn ping_telemetry(&self) -> SessionPingTelemetry {
        SessionPingTelemetry {
            clock: self.ping_clock,
            supported_profile: self.negotiated == 0
                || (self.negotiated & BYTECODE_RANGE_CAPABILITY) != 0,
            extended_family_seen: self.extended_family_seen,
            integrity: self.integrity.clone(),
        }
    }

    /// Whether a reply is waiting and which route it takes: the transport owner
    /// asks before each flush so an unreliable reply goes out as a datagram.
    pub fn ping_pending_route(&self) -> Option<crate::ping::DeliveryRoute> {
        self.ping_responder.front_route()
    }

    /// Prepare the next reply. Called by the transport owner immediately before
    /// the write, and only then: the write clock word is sampled inside.
    pub fn prepare_ping_reply(
        &mut self,
    ) -> Option<crate::ping::PreparedPing> {
        let mut telemetry = self.ping_telemetry();
        match self.ping_responder.prepare(&mut telemetry) {
            Ok(prepared) => prepared,
            Err(error) => {
                // Blocked or dropped, never sent with invented content. The
                // responder's diagnostics say which provider was missing; the
                // log names it so a report can be read without guessing.
                if self.ping_prepare_failures < 3 {
                    log::warn!("session: a ping reply was not prepared: {error:?}");
                }
                self.ping_prepare_failures += 1;
                None
            }
        }
    }

    /// Report an in-flight reply's write, which is what advances the queue.
    pub fn ping_reply_written(&mut self, token: u128, written: bool) {
        match self.ping_responder.commit(token, written) {
            Ok(true) => {}
            Ok(false) => {}
            Err(error) => log::warn!("session: ping write accounting failed: {error}"),
        }
    }

    /// The observations a reply is built from, at the moment of the write.
    pub fn ping_counts(&self) -> crate::ping::PingDiagnostics {
        self.ping_responder.diagnostics()
    }

    /// Replies still queued: a rising number with a flat sent count is a client
    /// whose writes are failing, which the overlay must show.
    pub fn ping_pending(&self) -> usize {
        self.ping_responder.pending()
    }

    /// The negotiated capability bits, recorded by `run` at connect.
    pub fn set_negotiated(&mut self, negotiated: u64) {
        self.negotiated = negotiated;
    }

    /// An `0xe3` packet on application 4 was seen: the session is on an extended
    /// family whose statistics this client does not collect.
    pub fn note_extended_family(&mut self) {
        self.extended_family_seen = true;
    }

    /// **A signed-program challenge (`155`), answered by running it.**
    ///
    /// The reply is `[155, second, answer]` with the answer the signed program
    /// itself returned: the trust table verifies the program, the program's own
    /// arithmetic produces the number, and nothing here knows what it will be.
    /// A challenge this session cannot verify or run is refused and counted —
    /// the server then holds back whatever it was gating, and the report names
    /// the reason rather than showing an answer that was invented.
    fn program_challenge(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if self.program_auth.is_none() {
            // Built once, from the embedded table and this allocation's job id.
            match crate::program_check::PublicTrust::embedded() {
                Ok(trust) => {
                    match crate::program_check::ProgramAuth::for_allocation(
                        self.game_id.as_deref(),
                        trust,
                    ) {
                        Ok(mut auth) => {
                            auth.set_integrity(self.integrity.clone());
                            self.program_auth = Some(auth);
                        }
                        Err(error) => {
                            self.program_refused += 1;
                            log::warn!("session: no program challenge can be answered: {error}");
                            return None;
                        }
                    }
                }
                Err(error) => {
                    self.program_refused += 1;
                    log::warn!("session: the embedded signature table was refused: {error}");
                    return None;
                }
            }
        }
        match self.program_auth.as_mut().expect("built above").handle(payload) {
            Ok(reply) => {
                log::info!(
                    "session: answered a signed-program challenge (155) with the program's \
                     own result"
                );
                Some(reply)
            }
            Err(error) => {
                self.program_refused += 1;
                log::warn!("session: a signed-program challenge was refused: {}", error.reason());
                None
            }
        }
    }

    /// Open the marker gate without a server, for a test.
    ///
    /// The gate is two facts — a scope and the initial world tag — and a unit
    /// test has no globals packet and no tag to give it. This says the two
    /// things the gate asks about, and nothing about the world: it is
    /// `#[doc(hidden)]` and exists so the *queue* can be tested (held before,
    /// answered after) without a recording of a real join.
    #[doc(hidden)]
    pub fn open_marker_gate_for_test(&mut self) {
        self.initial_tag = true;
        self.marker_gate_open_for_test = true;
    }

    /// The programme-challenge counts, for the report: what arrived, what was
    /// answered, and what was refused with which reason.
    pub fn program_summary(&self) -> serde_json::Value {
        let mut summary = self
            .program_auth
            .as_ref()
            .map(|auth| auth.summary())
            .unwrap_or_else(|| serde_json::json!({}));
        summary["challenges_received"] = serde_json::json!(self.program_challenges);
        summary["challenges_answered"] = serde_json::json!(self.program_answered);
        summary["challenges_refused_here"] = serde_json::json!(self.program_refused);
        summary
    }

    /// A compact instance-state packet (161), which upstream reads through
    /// `ingest_instance_state` rather than `ingest`.
    fn feed_instance_state(&mut self, payload: &[u8]) -> bool {
        self.ingested.packets += 1;
        // Drop any lingering pre_view BEFORE ingest_instance_state so `WorldData`
        // stays uniquely owned (`Arc::strong_count == 1`) and `WorldStore` can
        // apply pure-set ISR 161 updates in place with zero WorldData/shard CoW
        // clones. `drain_batch` normalizes ISR 161 via `normalize_worker_post_set`.
        self.pre_view = None;
        let cpu_start = self.worker_timing.decode_cpu_start();
        let started = std::time::Instant::now();
        let result = self.core.ingest_instance_state(payload);
        self.worker_timing.decode(started.elapsed(), cpu_start);
        // Rejections inside the ISR receiver return Ok(None), not an ingest
        // error. Without these counters a log can say "0 refused" while every
        // movement packet was rejected by the PV decoder.
        if self.ingested.packets % 512 == 0 {
            log::info!("session: instance-state diagnostics {}", self.core.instance_state_report());
        }
        match result {
            Ok(Some(outcome)) => {
                match outcome {
                    IngestOutcome::SchemaInstalled { .. } => self.ingested.schema += 1,
                    IngestOutcome::GlobalsCommitted { .. } => self.ingested.globals += 1,
                    IngestOutcome::ReplicationCommitted { .. } => self.ingested.replication += 1,
                }
                self.note_rpc_ingest(outcome);
                self.drain();
                if self.stage == Stage::LoggedIn {
                    self.stage = Stage::Receiving;
                }
                true
            }
            Ok(None) => {
                // Every record in it was dropped, or the decoder is not ready
                // yet. Not an error: upstream returns an empty packet list.
                self.ingested.without_actions += 1;
                false
            }
            Err(error) => {
                self.ingested.refused += 1;
                log::warn!("session: instance-state packet refused: {error}");
                false
            }
        }
    }

    fn note_arrival(&mut self, application: u8, channel: u32, payload: &[u8]) {
        self.last_packet_at = Some(std::time::Instant::now());
        let kind = payload.first().copied().unwrap_or(0);
        *self.arrivals.entry((application, channel, kind)).or_default() += 1;
    }

    /// Hold a world packet until the session has a world to apply it to.
    ///
    /// Bounded: a server that never sends globals must not turn a join into an
    /// unbounded buffer, and the count is reported either way.
    fn hold(&mut self, application: u8, channel: u32, payload: &[u8]) {
        self.held_packets
            .push_back((application, channel, payload.to_vec()));
        self.held += 1;
        while self.held_packets.len() > HELD_PACKETS {
            // Oldest first: the world's own order matters more than any single
            // packet, and the report says how many were dropped this way.
            self.held_packets.pop_front();
            self.dropped += 1;
        }
    }

    /// Feed what was held, in arrival order, once globals have committed.
    ///
    /// Each held packet keeps the channel it arrived on, so it goes back
    /// through the same choice it would have taken had globals been first:
    /// instance state (161) to `ingest_instance_state`, everything else to the
    /// replication decoder. Feeding a 161 as replication is a corrupt world.
    fn release_held(&mut self) {
        while let Some((application, channel, payload)) = self.held_packets.pop_front() {
            self.released += 1;
            match (application, channel, payload.first().copied().unwrap_or(0)) {
                (REPLICATION_APPLICATION, INSTANCE_STATE_CHANNEL, 161) => {
                    self.feed_instance_state(&payload);
                }
                _ => {
                    self.feed_inner_on(application, channel, &payload);
                }
            }
        }
    }

    fn feed_inner(&mut self, payload: &[u8]) -> bool {
        self.feed_inner_on(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload)
    }

    /// The decoder, on a packet already dispatched. Channel and size are
    /// included in refusals, without logging packet bytes or user content.
    fn feed_inner_on(&mut self, application: u8, channel: u32, payload: &[u8]) -> bool {
        self.ingested.packets += 1;
        self.pre_view = self.core.world_view();
        let cpu_start = self.worker_timing.decode_cpu_start();
        let started = std::time::Instant::now();
        let result = self.core.ingest(payload);
        self.worker_timing.decode(started.elapsed(), cpu_start);
        match result {
            Ok(outcome) => {
                match outcome {
                    IngestOutcome::SchemaInstalled { .. } => self.ingested.schema += 1,
                    IngestOutcome::GlobalsCommitted { .. } => self.ingested.globals += 1,
                    IngestOutcome::ReplicationCommitted { .. } => self.ingested.replication += 1,
                }
                self.note_rpc_ingest(outcome);
                if matches!(outcome, IngestOutcome::SchemaInstalled { .. }) {
                    // A schema installs the decoder and journals no world delta.
                    self.pre_view = None;
                    self.ingested.without_actions += 1;
                } else {
                    self.drain();
                }
                if self.stage == Stage::LoggedIn {
                    self.stage = Stage::Receiving;
                }
                true
            }
            Err(error) => {
                self.pre_view = None;
                self.ingested.refused += 1;
                log::warn!(
                    "session: packet refused: {error}; application {application}, channel {channel}, packet kind {:?}, bytes {}",
                    payload.first(), payload.len()
                );
                false
            }
        }
    }

    /// Apply every record committed since the last drain.
    ///
    /// Loops until the journal hands back a short batch: a real server commits
    /// more than [`DRAIN_BATCH`] rows per packet often enough that a single
    /// read per packet would fall behind and never catch up, leaving a world
    /// that is always a few hundred instances short of what arrived.
    fn drain(&mut self) {
        while self.drain_batch() == DRAIN_BATCH {}
        // Release the pre-receipt `WorldView` as soon as the drain finishes so
        // `WorldStore`'s `Arc<WorldData>` drops back to strong_count == 1
        // before the next datagram arrives.
        self.pre_view = None;
        // The overlay's numbers, whether or not anything was applied: a second
        // in which the world did not change is not a stuck session, and the
        // only way to tell those apart is for the counters to keep moving.
        if let Some(handover) = &self.handover {
            handover.set_counters(self.overlay_counters());
            self.worker_timing.report_if_due(std::time::Instant::now());
        }
    }

    /// True when the editor asked for the session to end (M3).
    ///
    /// Without a handover there is nobody to ask, and a session with a deadline
    /// ends at its deadline exactly as before.
    pub fn stop_requested(&self) -> bool {
        self.handover
            .as_ref()
            .is_some_and(|handover| handover.stop_requested())
    }

    /// The counters the overlay draws. Cheap: struct copies, no document reads.
    pub fn overlay_counters(&self) -> crate::live_world::Counters {
        crate::live_world::Counters {
            stage: match self.stage {
                Stage::Idle => "idle",
                Stage::Allocated => "allocate",
                Stage::Connected => "connect",
                Stage::LoggedIn => "log in",
                Stage::Receiving => "receive",
                Stage::Closed(_) => "closed",
            }
            .to_string(),
            packets: self.ingested.packets,
            schema: self.ingested.schema,
            globals: self.ingested.globals,
            replication: self.ingested.replication,
            refused: self.ingested.refused,
            held: self.held,
            released: self.released,
            dropped: self.dropped,
            instances: if self.handover.is_some() {
                self.core.world_view().map_or(0, |v| v.node_count())
            } else {
                self.live.len()
            },
            other_streams: self.other_streams,
            pings: self.pings,
            sync_requests: self.sync_requests,
            sync_replies: self.sync_replies,
            // Cumulative, not retained: the journal now prunes what was read, so
            // `journal_rows()` is almost always 0. The overlay's "rows" is what
            // the session has *applied*, which is the number that tells a
            // person the world is moving.
            rows: self.rows_applied as usize,
            markers: self.markers,
            marker_replies_queued: self.marker_replies,
            acked: self.acknowledged_through,
            regions: self.regions,
            focus_sent: self.focus_sent,
            streaming_ready: self.streaming_ready_sent,
            journal: self.journal_rows(),
            replies_sent: self.replies_sent,
            replies_failed: self.replies_failed,
            // The session's own elapsed time. It was hardcoded to 0, so every
            // overlay line read "0 s" for a session that had been joined for
            // forty seconds — the one number a person uses to tell "still
            // joining" from "stuck" was the one number that never moved.
            seconds: self.started.elapsed().as_secs(),
            // `self.core.scope()` **is this client's peer id** — rove's own
            // `Globals.scope`, committed from the globals packet, and the word
            // the server writes into `NetworkOwnerV3` when it hands an assembly
            // to this client (`GetNetworkOwner` returns this player because of
            // it). Without it the client cannot recognise its own ownership and
            // simulates nothing, which is a game where nothing moves.
            self_peer: self.core.scope().unwrap_or(0),
            datagram_channels: self.channels.len(),
            datagrams_fed: self.datagrams_fed,
            unknown_datagrams: self.unknown_datagrams,
            property_acks_sent: self.property_acks_sent,
            program_challenges: self.program_challenges,
            program_answered: self.program_answered,
            normalize_refused: self.normalize_refused,
            physics_frames_sent: self.physics_frames_sent,
            physics_frames_failed: self.physics_frames_failed,
            pings_answered: self.ping_counts().replies_sent,
            pings_pending: self.ping_pending(),
            pings_blocked: {
                let counts = self.ping_counts();
                counts.unsupported_requests
                    + counts.queue_overflows
                    + counts.telemetry_failed_requests
                    + self.ping_prepare_failures
            },
            writes_stalled: self.writes_stalled,
            writes_refused: self.writes_refused,
        }
    }

    /// Publish correlated completions at their event boundary in the same FIFO
    /// as world changes. No remote arguments or results are written to logs.
    fn observe_rpc_record(&mut self, record: &rove_client_core::session::SessionRecord, actions: &mut Vec<serde_json::Value>) {
        let (Some(scope), Some(view), Some(schema), Some(rpc), Some(handover)) = (
            self.core.scope(), self.core.world_view(), self.core.schema(), self.rpc.as_mut(), self.handover.as_ref(),
        ) else { return };
        let active = handover.active_invokes();
        let mut events = record.events.iter();
        let mut ordered = Vec::with_capacity(actions.len());
        for action in std::mem::take(actions) {
            let is_event = action.get("kind").and_then(serde_json::Value::as_str) == Some("event");
            let name = action.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
            let is_result = is_event && matches!(name, "RemoteOnInvokeSuccess" | "RemoteOnInvokeError");
            // Server → client InvokeClient requests must also register their
            // (receiver, request_id) in RpcBridge so the client's reply can be
            // correlated instead of being dropped as "no outstanding request".
            let is_callback = is_event && name == "RemoteOnInvokeClient";
            let received = if is_event { events.next() } else { None };
            let seq = action.get("sequence").and_then(serde_json::Value::as_u64);
            let matches_received = received.is_some_and(|event| {
                event.get("name") == action.get("name") && event.get("key") == action.get("id")
            });
            ordered.push(action);
            if !is_result && !is_callback { continue; }
            let Some((event, seq)) = received.zip(seq).filter(|_| matches_received) else {
                if is_result {
                    if let Ok(failed) = rpc.fail_all_prepared_calls(scope, "Live RPC event ordering was lost") {
                        ordered.extend(failed.into_iter().map(rpc_result_action));
                    }
                }
                continue;
            };
            let mut event = event.clone();
            event["sequence"] = serde_json::json!(seq);
            let observation = rpc_record(seq, vec![event]);
            match rpc.observe_record(scope, schema, &view, &observation, &active) {
                Ok(results) => ordered.extend(results.into_iter().map(rpc_result_action)),
                Err(error) => {
                    log_rpc_error(if is_callback { "client callback observation" } else { "RPC reply observation" }, &error);
                    if is_result {
                        if let Ok(failed) = rpc.fail_all_prepared_calls(scope, "Live RPC reply could not be processed") {
                            ordered.extend(failed.into_iter().map(rpc_result_action));
                        }
                    }
                }
            }
        }
        // Even a record without a reply can remove a receiver or cancel a
        // script. This also advances the cursor to the receipt's boundary.
        let observation = rpc_record(record.world_sequence, Vec::new());
        match rpc.observe_record(scope, schema, &view, &observation, &active) {
            Ok(results) => ordered.extend(results.into_iter().map(rpc_result_action)),
            Err(error) => {
                log_rpc_error("RPC record observation", &error);
                if let Ok(failed) = rpc.fail_all_prepared_calls(scope, "Live RPC session is no longer valid") {
                    ordered.extend(failed.into_iter().map(rpc_result_action));
                }
            }
        }
        *actions = ordered;
    }

    /// One read of up to [`DRAIN_BATCH`] rows; returns how many were read.
    fn drain_batch(&mut self) -> usize {
        let rows = match self.core.read_after(self.reader, self.cursor, DRAIN_BATCH) {
            Ok(rows) => rows,
            Err(error) => {
                log::warn!("session: journal read failed: {error}");
                return 0;
            }
        };
        let read = rows.len();
        // The highest sequence this batch got through, applied or not: the
        // journal prunes behind a reader's *acknowledgment*, and this session
        // never made one. So every record retained since the join stayed
        // retained, and at 1277 records / 8.4 MB the journal refused the next
        // packet — "journal is full while a reader needs retained data" — and
        // after that refused every packet, which is exactly what a stuck join
        // looks like from the outside: packets arriving, rows counted, the world
        // frozen at 2039 instances.
        //
        // Acknowledging `self.cursor` *after* the row it names has been applied
        // is the contract the journal documents; acknowledging before applying
        // would let it prune data this loop still has to read.
        let mut through = self.cursor;
        // The normaliser is the schema's, built once. It is the one thing
        // between rove's wire spelling and the bridge's: `ReplicationPV`
        // (type 57) copied into `CFrame`, a `CFrame` (27/51) given its
        // `"$cframe"` tag and an explicit identity rotation, a lowercase `size`
        // (22) copied into `Size`. Every one of those is a property the report
        // used to count as "written" while the DOM stayed at its default.
        if self.normalizer.is_none() {
            // Built into a local first: the schema borrow of `core` must end
            // before the normaliser is stored next to it.
            let built = self
                .core
                .schema()
                .map(rove_client_core::runtime_delta::RuntimeDeltaNormalizer::new);
            match built {
                Some(Ok(normalizer)) => {
                    if let Some(schema) = self.core.schema() {
                        log_native_input_schema(schema);
                    }
                    self.normalizer = Some(normalizer);
                },
                Some(Err(error)) => {
                    log::warn!("session: rove refused this schema's normalizer: {error}");
                }
                None => {}
            }
        }
        // The world as it stood before this packet, read once for the batch.
        //
        // The globals packet is the one receipt with no world before it, and it
        // is also the record that creates the `DataModel`, the services and our
        // own `Player`. So an absent view means the empty one — not "skip
        // normalization", which is how the globals record would arrive raw.
        //
        // Captured before the drain, not inside it: this is one `WorldView`
        // clone for the batch rather than one per record, and every record in
        // the batch is entitled to the same "before the packet" answer.
        let mut fallback_pre_view: Option<rove_client_core::world::WorldView> = None;
        let mut post_view: Option<rove_client_core::world::WorldView> = None;
        for row in rows {
            // Tag 13 is rove's "the initial world has arrived". It is read from
            // the record, as upstream reads it, before the record is given to
            // the normaliser — records after it may emit compact creates.
            let initial_world_tag = !self.initial_tag && row.value.tags.contains(&13);
            self.initial_tag |= initial_world_tag;
            let normalization_started = std::time::Instant::now();
            let normalized = match &mut self.normalizer {
                Some(normalizer) => {
                    let result = if row.value.packet_kind == 161 && self.pre_view.is_none() {
                        let view = post_view.get_or_insert_with(|| {
                            self.core.world_view().unwrap_or_else(empty_world_view)
                        });
                        normalizer.normalize_worker_post_set(view, &row.value, self.initial_tag)
                    } else {
                        let view = match self.pre_view.as_ref() {
                            Some(view) => view,
                            None => fallback_pre_view.get_or_insert_with(empty_world_view),
                        };
                        normalizer.normalize_worker(view, &row.value, self.initial_tag)
                    };
                    match result {
                        Ok(normalized) => Some(normalized.worker_delta),
                        Err(error) => {
                            self.normalize_refused += 1;
                            if self.normalize_refused <= 3 {
                                log::warn!(
                                    "session: record {} was not normalized ({error}); its raw \
                                     wire values are being read instead",
                                    row.sequence
                                );
                            }
                            None
                        }
                    }
                }
                None => None,
            };
            // The normalized actions, not the raw ones. The raw shape is what
            // left a live `Workspace` with 954 instances and zero `CFrame`s.
            // The worker delta is already ours: take its action array instead
            // of cloning every nested property a second time.
            let mut actions = normalized
                .and_then(|mut delta| delta.get_mut("actions").map(std::mem::take))
                .and_then(|actions| match actions { serde_json::Value::Array(actions) => Some(actions), _ => None })
                .or_else(|| {
                    // No normaliser yet (no schema, or a view it could not
                    // use): the raw actions still build instances, and a world
                    // that is half right beats a world that stops.
                    row.value.world_delta["actions"].as_array().cloned()
                })
                .unwrap_or_default();
            // Raw actions (and any normalized record that retained the wire
            // blob) still carry `AttributesReplicate`; convert it to the
            // normalized keys the Live applies so GetAttribute sees initial
            // attributes on either path. Never overwrites a snapshot the
            // normaliser already produced.
            inject_raw_attribute_blobs(&mut actions);
            let normalization_time = normalization_started.elapsed();
            self.worker_timing.normalize += normalization_time;
            self.worker_timing.normalize_max = self.worker_timing.normalize_max.max(normalization_time);
            self.worker_timing.rows += 1;
            self.worker_timing.actions += actions.len() as u64;
            self.cursor = row.sequence;
            through = row.sequence;
            self.rows_applied += 1;
            // Count protocol events, not arguments, names of game remotes, or instance IDs.
            for event in &row.value.events {
                let name = event.get("name").and_then(serde_json::Value::as_str).unwrap_or("unknown");
                if matches!(name, "PlayingUpdatedFromServer" | "TimePositionUpdatedFromServer" | "playbackActionSync")
                    && event.get("event").and_then(|v| v.as_u64())
                        .and_then(|id| self.core.schema().and_then(|schema| schema.events.get(id as usize)
                            .and_then(|desc| schema.classes.get(desc.class))))
                        .is_some_and(|class| class.name == "Sound") {
                    self.sound_events_seen = self.sound_events_seen.saturating_add(1);
                    let n = self.sound_events_seen;
                    // Only protocol event names and playback control values: no
                    // instance identifiers, asset IDs, or game remote payloads.
                    if n <= 16 || n.is_power_of_two() {
                        let args = event.get("arguments").and_then(|v| v.as_array());
                        let detail = match (name, args) {
                            ("PlayingUpdatedFromServer", Some(a)) if a.len() == 1 =>
                                a[0].as_bool().map(|v| format!("playing={v}")),
                            ("playbackActionSync", Some(a)) if a.len() == 1 =>
                                a[0].as_i64().map(|v| format!("action={v}")),
                            // Values, not names: the seek itself has to be
                            // confirmed on-device (which argument is seconds).
                            ("TimePositionUpdatedFromServer", Some(a)) => Some(format!(
                                "arguments={} [{}]",
                                a.len(),
                                a.iter().take(3).map(|v| match v {
                                    serde_json::Value::Number(n) => format!("num:{n}"),
                                    serde_json::Value::Bool(b) => format!("bool:{b}"),
                                    serde_json::Value::Null => "null".to_owned(),
                                    serde_json::Value::String(_) => "string".to_owned(),
                                    serde_json::Value::Array(_) => "array".to_owned(),
                                    serde_json::Value::Object(_) => "object".to_owned(),
                                }).collect::<Vec<_>>().join(",")
                            )),
                            _ => None,
                        }.unwrap_or_else(|| "invalid arguments".into());
                        log::info!("session: sound protocol event {name} #{n} {detail}");
                    }
                }
                if matches!(name, "OnCombinedUpdate" | "OnCombinedUpdate2") {
                    self.animation_events_seen = self.animation_events_seen.saturating_add(1);
                    let n = self.animation_events_seen;
                    if n <= 3 {
                        // Types only: never log animation asset IDs, names,
                        // object references, or values from a game session.
                        let shape = event.get("arguments").and_then(|v| v.as_array()).map(|values| {
                            values.iter().take(12).map(|v| match v {
                                serde_json::Value::Null => "null",
                                serde_json::Value::Bool(_) => "bool",
                                serde_json::Value::Number(_) => "number",
                                serde_json::Value::String(_) => "string",
                                serde_json::Value::Array(_) => "array",
                                serde_json::Value::Object(_) => "object",
                            }).collect::<Vec<_>>().join(",")
                        }).unwrap_or_else(|| "missing".into());
                        let wire_types = event.get("event").and_then(|v| v.as_u64())
                            .and_then(|id| self.core.schema().and_then(|schema| schema.events.get(id as usize)))
                            .map(|desc| desc.arguments.iter().map(|a| a.type_id.to_string()).collect::<Vec<_>>().join(","))
                            .unwrap_or_else(|| "unavailable".into());
                        log::info!("session: {name} argument types [{shape}] wire types [{wire_types}]; forwarding to live runtime");
                    }
                    if n.is_power_of_two() {
                        log::info!("session: received {n} combined-animation event(s); playback depends on runtime and asset readiness");
                    }
                }
                if matches!(name, "RemoteOnInvokeClient" | "OnClientEvent" | "RemoteOnInvokeSuccess" | "RemoteOnInvokeError") {
                    self.remote_events_seen = self.remote_events_seen.saturating_add(1);
                    if self.remote_events_seen <= 3 || self.remote_events_seen.is_power_of_two() {
                        log::info!("session: received {} server-to-client remote protocol event(s); latest kind={name}", self.remote_events_seen);
                    }
                }
            }
            // Streaming, and the spawn handshake: both read from the record
            // that carried them. A streaming place sends the region set before
            // the parts, and holds the character until this client says the
            // spawn region arrived — so these are answered from here, where the
            // records are, rather than guessed at from the packet count.
            //
            // `regions` is a field of the **record** (`SessionRecord.regions`,
            // rove's `session.rs:160`), not of `world_delta`: that object is
            // `{"version","delta","sequence","actions"}` and never carries a
            // region. Reading it out of the delta is why the overlay said
            // `stream 0/0` for a whole session — no region was ever seen, so no
            // focus was ever sent, so the character never came and the cover
            // never came down.
            self.note_regions(&row.value.regions);
            // Our own Player — the one the account's id names — and whether a
            // character has been replicated for it. Both are read from the
            // ids this batch made, which is the only place the wire's names
            // become refs.
            for action in &actions {
                match action.get("kind").and_then(|k| k.as_str()) {
                    Some("create") => self.worker_timing.creates += 1,
                    Some("remove") => {
                        self.worker_timing.removes += 1;
                        if let Some(id) = action.get("id").and_then(|v| v.as_str()) {
                            self.prune_right_grip_on_remove(id);
                        }
                        continue;
                    }
                    _ => continue,
                }
                let (Some(id), Some(class)) = (
                    action.get("id").and_then(|v| v.as_str()),
                    action
                        .get("node")
                        .and_then(|n| n.get("class_name"))
                        .and_then(|c| c.as_str()),
                ) else {
                    continue;
                };
                if class == "Player" {
                    self.player_ids.insert(id.to_string());
                }
            }
            // A character is a Model with a Humanoid, parented to our Player:
            // the cheapest sound evidence is a `Character` property that
            // resolves, which the `Live` already holds.
            if !self.character_seen && self.character_present() {
                self.character_seen = true;
            }
            // **The pings this record carried.** After globals, a `(4, 3, 131)`
            // packet is world state to the decoder and its requests land in
            // `record.pings`; nothing else reads them, which is why a session
            // that had joined successfully answered no ping at all a second in.
            self.pings_for_record(&row.value.pings);
            // **Markers, once the gate is open.** Both facts are required: a
            // scope (globals committed) and the initial world tag (this record's
            // own `13`). The drain is in receive order, so the answers the server
            // is waiting on go out in the order it asked.
            self.drain_markers();
            // **Acknowledge the `CFrame`s this record changed.** The server
            // keeps a property's next version queued until the client confirms
            // the one it sent; a client that only reads is a client the world
            // stops moving for, one property at a time. rove's
            // `PropertyAcknowledgments` is the accounting (coalescing versions,
            // one write in flight, no retry after an ambiguous send), and the
            // payload it prepares is rove's own `0x83` packet.
            self.acknowledge_properties(&row.value.property_changes);
            if self.prepare_streaming_resume() {
                log::info!("session: spawn region acknowledged; the server will stream the character");
            }
            if actions.is_empty() { self.ingested.without_actions += 1; }
            let stats = if self.handover.is_none() {
                let apply_started = std::time::Instant::now();
                let stats = self.live.apply(&mut self.document, &actions, &mut self.converter);
                let apply_time = apply_started.elapsed();
                self.worker_timing.apply += apply_time;
                self.worker_timing.apply_max = self.worker_timing.apply_max.max(apply_time);
                self.applied.add(&stats);
                Some(stats)
            } else {
                // In handover mode the editor/UI thread owns the live Document
                // and applies these exact actions; maintaining a second full
                // WeakDom copy on the worker thread doubles CPU and RAM in
                // crowded places with zero readers.
                None
            };
            self.observe_rpc_record(&row.value, &mut actions);
            if actions.is_empty() {
                if initial_world_tag {
                    if let Some(handover) = &self.handover {
                        handover.publish_with_initial_tag(Vec::new(), self.overlay_counters(), true);
                    }
                }
                continue;
            }
            // The editor draws its own document, and this is what keeps the two
            // in step: the same actions, in the same order, applied by the same
            // `Live` on the other side of the thread boundary (M3).
            //
            // Published *after* applying, so a batch this side could not use is
            // never sent as if it had been, and with the counters of the moment
            // so the overlay describes the world the batch is about to move.
            if let Some(stats) = stats {
                log::debug!(
                    "session: applied {} action(s) at sequence {}: {:?}",
                    actions.len(),
                    row.sequence,
                    stats
                );
            }
            if let Some(handover) = &self.handover {
                handover.publish_with_initial_tag(actions, self.overlay_counters(), initial_world_tag);
            }
        }
        if read > 0 {
            if let Err(error) = self.core.acknowledge(self.reader, through) {
                // Acknowledgment that fails is not fatal — the world it named is
                // already applied — but it is the one error that makes the
                // journal grow without bound, so it is counted and said out loud.
                self.acknowledged_errors += 1;
                log::warn!("session: journal acknowledgment failed: {error}");
            } else {
                self.acknowledged_through = through;
            }
        }
        read
    }

    /// Observe one record's property changes and queue the acknowledgment they
    /// are owed, if there is one to send.
    ///
    /// Only `CFrame`s are acknowledged: rove's own rule
    /// (`property_acknowledgments::eligible`), because a frame is the one
    /// property the server will not send again until it knows the client has
    /// this one. Observing more would acknowledge state this client reads but
    /// the server never had to wait for.
    fn acknowledge_properties(&mut self, changes: &[serde_json::Value]) {
        self.property_changes_received = self.property_changes_received.saturating_add(changes.len() as u64);
        if changes.is_empty() {
            return;
        }
        let (Some(schema), Some(view)) = (self.core.schema(), self.core.world_view()) else {
            return;
        };
        self.client_property_versions.observe(schema, &view, changes);
        if let Err(error) = self
            .property_acks
            .observe(schema, &view, changes, self.rows_applied as u32)
        {
            self.property_ack_errors = self.property_ack_errors.saturating_add(1);
            if self.property_ack_errors.is_power_of_two() {
                log::warn!("session: property acknowledgment observe errors={}: {error}", self.property_ack_errors);
            }
            return;
        }
        self.prepare_property_ack();
    }

    /// Queue the next batch after observation or successful write completion.
    fn prepare_property_ack(&mut self) {
        let Some(view) = self.core.world_view() else { return };
        // One payload in flight at a time (`prepare` says `None` while one is),
        // and its id is kept: the transport is what says whether the write went,
        // and an ambiguous one must not be retried.
        match self.property_acks.prepare(&view) {
            Ok(Some(prepared)) => {
                self.ack_in_flight = Some(prepared.id());
                self.outbound.push(Outbound::PropertyAck(
                    REPLICATION_APPLICATION,
                    REPLICATION_CHANNEL,
                    prepared.payload().to_vec(),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                self.property_ack_errors = self.property_ack_errors.saturating_add(1);
                if self.property_ack_errors.is_power_of_two() {
                    log::warn!("session: property acknowledgment errors={} while preparing: {error}", self.property_ack_errors);
                }
            }
        }
    }

    /// **The send the queue was waiting on has happened** (or provably has not).
    ///
    /// `written == false` is not a retry: rove's queue marks itself
    /// `transport_submission_ambiguous_no_retry` and stops, because a receipt
    /// that may or may not have arrived cannot be safely repeated.
    pub fn property_ack_written(&mut self, written: bool) {
        let Some(id) = self.ack_in_flight.take() else {
            return;
        };
        if let Err(error) = self.property_acks.commit(id, written) {
            self.property_ack_errors = self.property_ack_errors.saturating_add(1);
            if self.property_ack_errors.is_power_of_two() {
                log::warn!("session: property acknowledgment errors={} while committing: {error}", self.property_ack_errors);
            }
        } else if written {
            self.prepare_property_ack();
        }
    }

    /// How many property acknowledgments have gone out, and how many are queued.
    pub fn property_ack_report(&self) -> (u64, u64) {
        let report = self.property_acks.report();
        let sent = report
            .get("packets_sent")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let pending = report
            .get("pending")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        (sent, pending)
    }

    /// **Names a stall while it is happening.** See [`STALL_REPORT_MS`].
    ///
    /// Everything here is a counter or a map length — no document reads, no
    /// allocation beyond the line itself — because it runs on the session's own
    /// loop and the loop is the thing being measured.
    #[cfg(feature = "transport")]
    fn report_stall(&mut self, silent_for: std::time::Duration, ticks: u64) {
        self.stalls_reported += 1;
        let (frames, ack_packets, ack_pending) = self.property_ack_counts();
        let held = self.held_packets.len();
        // The most recent arrivals, by `(application, channel, kind)`: the one
        // line that says what a server is still sending when the world is not
        // moving (a keep-alive only? pings only? the world, refused?).
        let mut arrivals: Vec<_> = self.arrivals.iter().collect();
        arrivals.sort_by_key(|(_, &n)| std::cmp::Reverse(n));
        let top: String = arrivals
            .iter()
            .take(4)
            .map(|((application, channel, kind), n)| format!("{application}/{channel}:{kind}x{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        log::warn!(
            "session: quiet for {} ms after {} s — {} pkt ({} rep, {} refused, {} rows), \
             held {}, frames {} (acks {} out, {} pending), physics {}/{} ({} skipped), isr {}/{}, focus {} ({} ready), \
             datagrams {}/{}, remote events {}, writes {} stalled {} refused, {} tick(s) served since the last \
             line, top arrivals: {}",
            silent_for.as_millis(),
            self.started.elapsed().as_secs(),
            self.ingested.packets,
            self.ingested.replication,
            self.ingested.refused,
            self.rows_applied,
            held,
            frames,
            ack_packets,
            ack_pending,
            self.physics_frames_sent,
            self.physics_frames_failed,
            self.physics_skipped,
            self.isr_packets_sent,
            self.isr_packets_failed,
            self.focus_sent,
            self.streaming_ready_sent,
            self.datagrams_fed,
            self.unknown_datagrams,
            self.remote_events_seen,
            self.writes_stalled,
            self.writes_refused,
            ticks,
            if top.is_empty() { "(none)".to_string() } else { top },
        );
        let ack = self.property_acks.report();
        log::warn!(
            "session: property ack diagnostics: received={} handed_to_queue={} ineligible={} eligible={} eligibility_errors={} queue_errors={} state={}",
            self.property_changes_received,
            ack["changes_received"], ack["changes_skipped_ineligible"],
            ack["received_cframe_changes"], ack["observe_errors"], self.property_ack_errors, ack["error"],
        );
        // And the editor's own counters, so its overlay is not the last word:
        if let Some(handover) = &self.handover {
            handover.set_counters(self.overlay_counters());
        }
    }

    /// **The `CFrame` ledger, for a stall's log line.** rove's queue counts what
    /// accepted as eligible — `received_cframe_changes` — separately from
    /// what it could send. A zero count alone does not tell us whether the
    /// server sent other changes or the schema selected none for a receipt;
    /// the aggregate diagnostics distinguish those cases.
    pub fn property_ack_counts(&self) -> (u64, u64, u64) {
        let report = self.property_acks.report();
        let n = |k: &str| report.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
        (n("received_cframe_changes"), n("packets_sent"), n("pending"))
    }

    /// Rows the journal holds. A counter, not a scan: this is polled by a
    /// progress callback while the session runs, and `read_after(.., 4096)`
    /// walks the whole journal every time it is asked.
    pub fn journal_rows(&self) -> usize {
        self.core.journal_stats().records
    }

    /// Alias kept for the tests and the `Debug` impl, which ask by this name.
    pub fn journal_records(&self) -> usize {
        self.journal_rows()
    }

    pub fn rejected(&self) -> u64 {
        self.core.rejected_packets()
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // A reader lease holds journal entries alive; releasing it here keeps a
        // long-lived session from pinning rows it has already applied.
        let _ = self.core.release(self.reader);
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("stage", &self.stage)
            .field("ingested", &self.ingested)
            .field("journal_records", &self.journal_records())
            .finish()
    }
}

/// Everything a live dial needs, derived from an allocation that parsed.
#[cfg(feature = "transport")]
pub fn transport_allocation(issued: &IssuedJoinAllocation) -> Result<IssuedAllocation, &'static str> {
    if !issued.is_transport_ready() {
        return Err("allocation is missing an endpoint, backend, token or certificate pin");
    }
    Ok(IssuedAllocation {
        endpoint: issued.endpoint.expect("checked"),
        backend: issued.backend.expect("checked"),
        token: *issued.token().expect("checked"),
        certificate_sha256: issued.certificate_sha256.clone(),
        // The offer is a statement about what *this client* implements, not
        // about the server, and the server intersects it. `protocol_sync` now
        // sends the 13..14 bytecode range, so the range has to be offered:
        // rove's live session sets exactly this bit for exactly this reason,
        // and logs in with `Some((13, 14))` to match.
        capabilities: BYTECODE_RANGE_CAPABILITY,
    })
}

/// All candidate transport allocations for an issued join: primary endpoint
/// first, followed by any alternate `UdmuxEndpoints` / `MachineAddress`.
#[cfg(feature = "transport")]
fn transport_allocations(issued: &IssuedJoinAllocation) -> Result<Vec<IssuedAllocation>, &'static str> {
    let primary = transport_allocation(issued)?;
    let mut out = Vec::with_capacity(1 + issued.alternate_endpoints.len());
    out.push(primary.clone());
    for &alt in &issued.alternate_endpoints {
        if alt != primary.endpoint {
            let mut next = primary.clone();
            next.endpoint = alt;
            out.push(next);
        }
    }
    Ok(out)
}

/// Why [`run`] failed before completing a session, plus whether a fresh
/// allocation/connect retry is safe to attempt.
#[cfg(feature = "transport")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunError {
    pub message: String,
    pub retryable: bool,
}

#[cfg(feature = "transport")]
impl From<&'static str> for RunError {
    fn from(message: &'static str) -> Self {
        Self {
            message: message.to_owned(),
            retryable: false,
        }
    }
}

#[cfg(feature = "transport")]
impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Streams the server may open before this client stops accepting.
///
/// Upstream's `MAX_STREAMS` is 256, and the number is not decorative: place
/// 1818 opened **fourteen** streams in the first millisecond of a real session
/// (applications 0, 4 and 6 across a dozen channels), so a cap of 16 — what
/// this file asked for when it was written — was one busy place away from
/// failing the join for a reason that had nothing to do with the join.
#[cfg(feature = "transport")]
const MAX_STREAMS: usize = 512;

/// How many read packets may wait for the feed loop. Bounded so a server that
/// floods a stream cannot grow the queue without limit; a reader that finds it
/// full waits, which is back-pressure rather than a loss.
#[cfg(feature = "transport")]
const READER_QUEUE: usize = 8192;

/// Which live transport(s) [`run`] attempts for each candidate endpoint.
///
/// Controlled optionally by `RUSTUDIO_TRANSPORT`:
/// - `auto` (default): try native `RbxTransport` (`ALPN = "rbx-rtcio"`) across
///   the candidate client capability masks first, falling back to HTTP/3
///   WebTransport (`h3`) if the endpoint rejects `rbx-rtcio`.
/// - `rbx-rtcio` / `rtcio` / `native` / `quic`: native `RbxTransport` only.
/// - `webtransport` / `wt` / `h3`: HTTP/3 WebTransport only.
#[cfg_attr(not(feature = "transport"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransportMode {
    Auto,
    RbxTransportOnly,
    WebTransportOnly,
}

#[cfg_attr(not(feature = "transport"), allow(dead_code))]
impl TransportMode {
    fn from_env_str(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Auto;
        };
        match raw.to_ascii_lowercase().as_str() {
            "rbx-rtcio" | "rtcio" | "native" | "quic" | "rbxtransport" => Self::RbxTransportOnly,
            "webtransport" | "wt" | "h3" => Self::WebTransportOnly,
            _ => Self::Auto,
        }
    }

    #[cfg(feature = "transport")]
    fn from_env() -> Self {
        let val = std::env::var("RUSTUDIO_TRANSPORT").ok();
        Self::from_env_str(val.as_deref())
    }
}

#[cfg(feature = "transport")]
const RBX_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// Try connecting to one candidate endpoint using the active [`TransportMode`].
///
/// For native `RbxTransport` (`rbx-rtcio`), this tries each candidate client
/// capability mask in [`RBX_TRANSPORT_CAPABILITY_CANDIDATES`] and verifies that
/// the negotiated mask includes [`BYTECODE_RANGE_CAPABILITY`]. Unreachable UDP
/// endpoints (`rx_dgrams == 0` on timeout) fail fast so alternate endpoints are
/// tried without wasting multiple timeouts; explicit ALPN rejections jump
/// straight to the WebTransport (`h3`) fallback in `Auto` mode.
#[cfg(feature = "transport")]
async fn connect_endpoint_candidate(
    candidate: &IssuedAllocation,
    delivery: &std::sync::Arc<DatagramDelivery>,
    mode: TransportMode,
    budget: std::time::Duration,
    handover: Option<&crate::live_world::LiveWorld>,
) -> Result<
    (
        QuicEndpoint,
        Connection,
        std::sync::Arc<rove_client_core::transport::RuppUdpSocket>,
    ),
    RunError,
> {
    let stop_requested = || handover.is_some_and(|h| h.stop_requested());
    let deadline = std::time::Instant::now() + budget;
    let mut rbx_had_reply = false;
    let mut last_err = RunError {
        message: format!("connect to {} did not start", candidate.endpoint),
        retryable: true,
    };

    if matches!(mode, TransportMode::Auto | TransportMode::RbxTransportOnly) {
        let rupp_modes: &[bool] = if candidate.is_direct_without_token() {
            &[true, false]
        } else {
            &[true]
        };
        'rupp: for &use_rupp in rupp_modes {
            for (mask_idx, &mask) in RBX_TRANSPORT_CAPABILITY_CANDIDATES.iter().enumerate() {
                if stop_requested() {
                    return Err(RunError {
                        message: "cancelled".to_owned(),
                        retryable: false,
                    });
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    last_err = RunError {
                        message: format!("connect to {} timed out", candidate.endpoint),
                        retryable: true,
                    };
                    break 'rupp;
                }
                let attempt_timeout = remaining.min(RBX_ATTEMPT_TIMEOUT);
                let mut attempt_alloc = candidate.clone();
                attempt_alloc.capabilities = mask;
                log::info!(
                    "session: trying native rbx-rtcio to {} (mask {}/{}: {:016x}, rupp={})",
                    candidate.endpoint,
                    mask_idx + 1,
                    RBX_TRANSPORT_CAPABILITY_CANDIDATES.len(),
                    mask,
                    use_rupp
                );
                match connect_rbx_transport_with_delivery_detailed(
                    &attempt_alloc,
                    Some(delivery.clone()),
                    use_rupp,
                    Some(attempt_timeout),
                )
                .await
                {
                    Ok((ep, conn, sock)) => {
                        let negotiated = conn
                            .negotiated_capabilities()
                            .map(|c| c.negotiated)
                            .unwrap_or(0);
                        if negotiated & BYTECODE_RANGE_CAPABILITY != 0 {
                            return Ok((ep, conn, sock));
                        }
                        let server_hex = conn
                            .negotiated_capabilities()
                            .and_then(|c| c.server_advertised)
                            .map(|m| format!("{m:016x}"))
                            .unwrap_or_else(|| "none".to_owned());
                        log::warn!(
                            "session: native rbx-rtcio to {} negotiated {:016x} without bytecode range (offered={:016x}, server={server_hex}); trying next mask",
                            candidate.endpoint,
                            negotiated,
                            mask
                        );
                        conn.close(0, b"bytecode range unsupported");
                        close_endpoint(&ep, 0, b"bytecode range unsupported");
                        last_err = RunError {
                            message: format!(
                                "rbx-rtcio server did not negotiate bytecode range (offered={mask:016x}, server={server_hex}, negotiated={negotiated:016x})"
                            ),
                            retryable: true,
                        };
                    }
                    Err((error, rx_dgrams)) => {
                        log::warn!(
                            "session: native rbx-rtcio to {} failed (mask={:016x}, rupp={}, rx_dgrams={}): {error}",
                            candidate.endpoint,
                            mask,
                            use_rupp,
                            rx_dgrams
                        );
                        let retryable = error.is_retryable();
                        let alpn_rejected = error.is_alpn_rejected();
                        last_err = RunError {
                            message: error.to_string(),
                            retryable,
                        };
                        if !retryable {
                            return Err(last_err);
                        }
                        if alpn_rejected {
                            log::info!(
                                "session: {} rejected ALPN rbx-rtcio; skipping remaining native masks",
                                candidate.endpoint
                            );
                            break 'rupp;
                        }
                        if rx_dgrams > 0 {
                            rbx_had_reply = true;
                        }
                        if rx_dgrams == 0 {
                            if use_rupp && rupp_modes.len() > 1 {
                                log::info!(
                                    "session: no UDP reply from direct endpoint {} with RUPP; retrying raw QUIC",
                                    candidate.endpoint
                                );
                                continue 'rupp;
                            }
                            // No UDP packets returned for rbx-rtcio: skip the remaining
                            // native masks and allow one bounded WebTransport fallback
                            // (in case this edge silently drops non-h3 ALPNs).
                            break 'rupp;
                        }
                    }
                }
            }
        }
    }

    if matches!(mode, TransportMode::Auto | TransportMode::WebTransportOnly) {
        if stop_requested() {
            return Err(RunError {
                message: "cancelled".to_owned(),
                retryable: false,
            });
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(last_err);
        }
        let wt_timeout = if mode == TransportMode::Auto && !rbx_had_reply {
            remaining.min(RBX_ATTEMPT_TIMEOUT)
        } else {
            remaining
        };
        if mode == TransportMode::Auto {
            log::info!(
                "session: falling back to WebTransport (h3) for {}",
                candidate.endpoint
            );
        }
        match tokio::time::timeout(
            wt_timeout,
            connect_webtransport_with_delivery_detailed(candidate, Some(delivery.clone())),
        )
        .await
        {
            Ok(Ok((ep, conn, sock))) => return Ok((ep, Connection::WebTransport(conn), sock)),
            Ok(Err(error)) => {
                log::warn!(
                    "session: WebTransport connect to {} failed: {error}",
                    candidate.endpoint
                );
                let retryable = error.is_retryable();
                last_err = RunError {
                    message: error.to_string(),
                    retryable,
                };
            }
            Err(_) => {
                log::warn!(
                    "session: WebTransport connect to {} timed out",
                    candidate.endpoint
                );
                last_err = RunError {
                    message: format!("connect to {} timed out", candidate.endpoint),
                    retryable: true,
                };
            }
        }
    }

    Err(last_err)
}

/// Run one live join against the issued allocation, feeding `session` until the
/// peer finishes or the deadline passes.
///
/// The order here is the protocol, and the log says which step was reached:
/// connect, open the control channels, write the five login packets, then read.
///
/// ## Why the loop is shaped like this
///
/// A device showed two faults in the earlier shape of this function, and each
/// one is visible in the log:
///
/// 1. **Packets were fed after the loop.** They were collected into a `Vec` and
///    handed to the decoder once the loop ended. A server keeps its reliable
///    streams open for the life of the session, so "after the loop" was the
///    deadline: for thirty seconds the overlay said *logged in* and the counters
///    stayed at zero. Now every reader task hands what it reads to this loop
///    through a channel, and the loop feeds it at once — the same shape as
///    rove's client (`enqueue` → world owner), which is what makes the counters
///    move while the join is still running.
/// 2. **The final drain joined without a bound.** `readers.join_next().await`
///    on a stream the peer has not closed waits forever, so a join could sit
///    past its own deadline with the runtime blocked — the log stopped at the
///    last accepted stream and never reached the summary line below it. Every
///    wait here is bounded now, and the drain aborts what is left.
///
/// A real server also opens streams that are not the world's, and their packets
/// are not inert: application 4 channel 3 carries replication pings, which a
/// client must answer or the server throttles it; channel 1 carries the feature
/// table (`0x93`), which selects the property encoding. Upstream dispatches on
/// `(application, channel, first byte)`; so does this loop.
#[cfg(feature = "transport")]
pub async fn run(
    issued: &IssuedJoinAllocation,
    // `mut` on the *binding*, not only on the type: a `&mut Session` that is not
    // a mutable binding cannot be re-borrowed, so `feed_on(&mut session)` —
    // which `flush_outbound` takes — is E0596.
    mut session: &mut Session,
    seconds: u64,
    mut progress: impl FnMut(&Session),
) -> Result<Stage, RunError> {
    let candidates = transport_allocations(issued)?;
    // **Whose character to look for.** The join allocation names the user; every
    // "our Player", "our character" and "our control" decision in this session
    // is a comparison against it. It was never assigned, so `local_player()`
    // answered `None` for a whole session and no character was ever recognised
    // as ours even when the server sent it.
    session.account_user_id = Some(issued.user_id);
    // The job id a `155` challenge program reads as `game.JobId`. Set from the
    // allocation here, once, so the first challenge has it.
    if session.game_id.is_none() {
        session.game_id = issued.game_id.clone();
    }
    session.stage = Stage::Allocated;
    let delivery = std::sync::Arc::new(DatagramDelivery::default());
    let mut connected = None;
    let mut last_connect_err = RunError {
        message: "connect did not start".to_owned(),
        retryable: true,
    };
    let transport_mode = TransportMode::from_env();
    let per_endpoint_timeout = if candidates.len() > 1 {
        std::time::Duration::from_secs(18)
    } else {
        std::time::Duration::from_secs(30)
    };
    for (idx, candidate) in candidates.iter().enumerate() {
        if session.stop_requested() {
            return Err(RunError {
                message: "cancelled".to_owned(),
                retryable: false,
            });
        }
        if idx > 0 {
            log::info!(
                "session: trying alternate endpoint {}/{} ({})",
                idx + 1,
                candidates.len(),
                candidate.endpoint
            );
        }
        match connect_endpoint_candidate(
            candidate,
            &delivery,
            transport_mode,
            per_endpoint_timeout,
            session.handover.as_ref(),
        )
        .await
        {
            Ok((ep, conn, sock)) => {
                connected = Some((candidate.endpoint, ep, conn, sock));
                break;
            }
            Err(error) => {
                let retryable = error.retryable;
                last_connect_err = error;
                if !retryable {
                    return Err(last_connect_err);
                }
            }
        }
    }
    let (connected_addr, endpoint, connection, _socket) = match connected {
        Some(parts) => parts,
        None => return Err(last_connect_err),
    };
    session.stage = Stage::Connected;
    log::info!(
        "session: connected to {connected_addr} via {}",
        connection.kind()
    );
    // A caller polls a join from a render loop; `progress` is what makes those
    // polls say "connected" rather than "idle" while the session runs.
    progress(session);

    // The capability the login packets ask for has to be the one the handshake
    // negotiated. Before this check a server that did not advertise it was sent
    // a range it had refused, and rove's live session closes the connection at
    // exactly this point rather than continue into a mismatched login.
    let cap_info = connection
        .negotiated_capabilities()
        .ok_or("the server negotiated no capabilities")?;
    let negotiated = cap_info.negotiated;
    if negotiated & BYTECODE_RANGE_CAPABILITY == 0 {
        connection.close(0, b"bytecode range unsupported");
        return Err("the server did not negotiate the bytecode range".into());
    }
    log::info!(
        "session: capabilities negotiated via {} (offered={:016x}, server={}, negotiated={:016x})",
        connection.kind(),
        cap_info.client_offered,
        cap_info
            .server_advertised
            .map(|m| format!("{m:016x}"))
            .unwrap_or_else(|| "implicit".to_owned()),
        negotiated
    );

    // The server expects the control applications announced before a login is
    // read. rove's live session sends one empty control-open on each of 0, 4
    // and 6 and keeps using them; the same here.
    let sender = ReliableSender::new(&connection);
    for application in [0, 4, 6] {
        sender
            .send(application, rove_client_core::channels::CONTROL_CHANNEL, &[0, 0])
            .await
            .map_err(|_| "control channel could not be opened")?;
    }
    // Native `rbx-rtcio` opens its reliable replication lanes up front
    // (matching `rustudio-net/src/live.rs` and `RBX::RbxTransportConnection`).
    // `ReliableSender` retains each open stream so subsequent writes to `(4, 1)`
    // or `(4, 7)` reuse the same stream without duplicating headers.
    if connection.kind() == TransportKind::RbxTransport {
        for channel in [0u32, 1, 2, 4, 7, 8, 9, 10, 12, 13] {
            sender
                .open(REPLICATION_APPLICATION, channel)
                .await
                .map_err(|_| "replication channel could not be opened")?;
        }
    }
    // The ping responder reads the profile from these bits: on the QUIC profile
    // the legacy replication statistics are not collected, and the reply says so
    // by blocking that provider rather than sending a zero it never measured.
    session.set_negotiated(negotiated);
    // Match rove's narrow session-code policy: this point is reachable only
    // after the issued certificate pin and bytecode-range capability succeeded.
    if let Some(handover) = &session.handover {
        handover.authorize_pinned_session_code();
    }

    // --- Before the login packets: the clock and time-sync the server expects
    // a client to have set up. rove's live session does exactly this, in this
    // order, and the omitted steps are not decoration: the replicator register
    // (6/1) and the two announced clock datagram channels (6/2 on wire 2, 6/3
    // on wire 4) are what the server's timing probe answers on, and it waits.
    let mut clock = SessionWireClock::new();
    clock.initialize_replicator().map_err(|_| "the wire clock could not be initialized")?;
    sender
        .open(6, 1)
        .await
        .map_err(|_| "the clock register could not be opened")?;
    for (channel, wire) in [(2u8, 2u32), (3, 4)] {
        let announcement =
            rove_client_core::channels::control_open(6, channel, wire)
                .map_err(|_| "a clock channel could not be announced")?;
        sender
            .send(6, rove_client_core::channels::CONTROL_CHANNEL, &announcement)
            .await
            .map_err(|_| "a clock channel could not be announced")?;
    }
    // The map is seeded with the same announcements, in the same place they are
    // built: a datagram naming wire 2 or 4 is the clock's, and until the server
    // announces its own channels that is the only way to know. The server's
    // announcements replace nothing — `parse_control_open` of its own names more
    // wires — so this is the client's half of the contract, not a guess.
    for (channel, wire) in [(2u8, 2u32), (3, 4)] {
        session.channels.insert(wire, (6, u32::from(channel)));
    }
    // Unreliable replies (a ping request whose route byte asked for one) get
    // their own announced wire id, `rove`'s `PING_WIRE_ID = 6`. One writer for
    // the session: the announcement is once, and the sequence is per connection.
    let mut unreliable_writer = UnreliableWriter::default();
    // The physics uplink's own writer and clock: the timestamp a root frame
    // carries is this session's monotonic milliseconds, the same clock a ping
    // reply's words are read from.
    let mut physics = PhysicsWriter {
        announced: false,
        sequence: 0,
    };
    let mut isr = IsrWriter::default();
    let mut sync = TimeSyncProbe::default();
    sync.start(&clock).map_err(|_| "the time-sync probe could not be started")?;
    log::info!("session: wire clock initialized, clock channels 6/1, 6/2, 6/3 announced; streaming focus enabled={}", session.focus_enabled);

    // The five login packets, in the order the server reads them.
    let packets = login_packets(issued).map_err(|_| "login packets could not be encoded")?;
    for (index, packet) in packets.iter().enumerate() {
        // **Bounded, and retried while the peer is merely slow.** Five packets
        // in a row are the first writes of the connection, so a stall here is
        // the whole join; a stall that repeats is the server not reading, and
        // that is a connection failure to report rather than to wait out.
        let mut attempt = 0;
        loop {
            match send_bounded(
                &mut session,
                &sender,
                REPLICATION_APPLICATION,
                REPLICATION_CHANNEL,
                packet,
            )
            .await
            {
                Ok(()) => break,
                Err(error) if attempt >= 2 => {
                    log::warn!("session: login packet {} was refused: {error}", index + 1);
                    return Err("a login packet could not be sent".into());
                }
                // A torn-down stream from a cancelled write: the next attempt
                // opens a new one. Anything else has already been logged.
                Err(_) => attempt += 1,
            }
        }
        log::info!("session: login packet {} ({} bytes) sent", index + 1, packet.len());
    }
    session.stage = Stage::LoggedIn;
    session.logged_in_at = Some(std::time::Instant::now());
    progress(session);

    // Every stream the server opens, as rove's client does — not only the
    // first. A real server opens several (login replies, pings, the world), and
    // reading one of them is how a session sits at "logged in" while the world
    // it asked for arrives on another. Each has its own header, which is where
    // its application and channel come from.
    // `seconds` is a **bound**, not a session length: `0` means "until the
    // connection ends or the caller stops it", which is what a live session is
    // for. A non-zero value is a harness's or a test's timeout, and the report
    // says which one ended the session so the difference is never guessed at.
    let deadline = if seconds == 0 {
        None
    } else {
        Some(std::time::Instant::now() + std::time::Duration::from_secs(seconds))
    };
    let (packets_tx, mut packets_rx) = tokio::sync::mpsc::channel::<(u8, u32, Vec<u8>, std::time::Instant)>(READER_QUEUE);
    let mut readers = tokio::task::JoinSet::new();
    let mut fed = 0usize;
    // Why the loop stopped; `None` means the peer finished every stream.
    let end: Option<&'static str>;
    let mut accepting = Box::pin(ReliableReceiver::accept(&connection));
    // The deadline as a future, not a duration recomputed per turn: a
    // `sleep(remaining)` arm would be ready immediately on every loop and
    // would compete with arriving packets for turns.
    // A future that never resolves, for a session with no deadline: the select
    // needs an arm, and "no deadline" must not become "a deadline in the year
    // 2255" that a `sleep` still has to be polled for every turn.
    let mut sleep_until_deadline: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        match deadline {
            Some(at) => Box::pin(tokio::time::sleep_until(tokio::time::Instant::from_std(at))),
            None => Box::pin(std::future::pending()),
        };
    // A dropped connection ends the join now, not at the deadline: before this
    // arm existed, a server that hung up was indistinguishable from one that
    // had gone quiet, and both were reported as the deadline passing.
    let mut connection_closed = Box::pin(connection.closed());
    // The probe emits a request on an interval and is quiet otherwise, so it is
    // polled on a coarse tick rather than on every turn. Its replies arrive as
    // datagrams, never on a reliable stream, which is why the loop reads them.
    let mut sync_tick = tokio::time::interval(std::time::Duration::from_millis(20));
    sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // **A stall is named while it is happening, not after the session ends.**
    // A join that freezes is reported from a phone as a screenshot of an
    // overlay reading `236 pkt / 216 rep / acks 0 / phys 0`, and every number
    // in that line is consistent with three different faults: the loop is
    // wedged on a write, the server has stopped sending, and the loop is
    // turning but nothing is being fed. The heartbeat below fires only when
    // nothing has arrived for [`STALL_REPORT`] — so a healthy session logs
    // nothing at all — and it prints what tells them apart, including what the
    // loop did during the silence.
    let mut stall_tick = tokio::time::interval(std::time::Duration::from_millis(STALL_REPORT_MS));
    stall_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_stall_report: Option<std::time::Instant> = None;
    let mut ticks_since_report = 0u64;
    loop {
        if deadline.is_some_and(|at| std::time::Instant::now() >= at) {
            end = Some("the session's deadline passed");
            break;
        }
        // The editor's Stop: the session ends the way a person asked it to.
        if session.stop_requested() {
            end = Some("stopped");
            break;
        }
        tokio::select! {
            accepted = &mut accepting => {
                let application = match &accepted {
                    Ok(receiver) => receiver.application(),
                    Err(error) => {
                        // A real server opens its streams at once, so this is
                        // either the connection ending or a server that never
                        // opened one; the first packet path can still work.
                        log::warn!(
                            "session: no further reliable stream: {error} (close={:?}, driver_notes={:?})",
                            connection.current_close_metadata(),
                            connection.driver_notes(),
                        );
                        // Still read what is already queued: a server that
                        // opened its streams and then closed the connection
                        // leaves its packets behind.
                        if let Some(handover) = &session.handover {
                            let (kind, code) = connection
                                .current_close_metadata()
                                .unwrap_or(("connection_closed", None));
                            handover.publish_redirect(
                                crate::live_world::Redirect::connection_closed(kind, code),
                            );
                        }
                        end = Some("no further stream could be accepted");
                        break;
                    }
                };
                let mut receiver = accepted.expect("checked");
                let channel = receiver.channel();
                log::info!("session: the server opened application {application} channel {channel}");
                session.streams += 1;
                if session.streams > MAX_STREAMS {
                    end = Some("the server opened too many streams");
                    break;
                }
                if application != REPLICATION_APPLICATION || channel != REPLICATION_CHANNEL {
                    // Read it anyway: this is where a ping request or a login
                    // reply arrives, and a refused one is data. The counters
                    // keep the two apart.
                    session.other_streams += 1;
                }
                accepting = Box::pin(ReliableReceiver::accept(&connection));
                let packets = packets_tx.clone();
                readers.spawn(async move {
                    // Constants of this stream, read once: `receiver.next()`
                    // borrows it mutably, so reading them inside a `match` on
                    // its result would hold that borrow across the arms.
                    loop {
                        let read = receiver.next().await;
                        match read {
                            Ok(Some(payload)) => {
                                if packets.send((application, channel, payload, std::time::Instant::now())).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {
                                log::warn!(
                                    "session: stream {application}/{channel} closed cleanly by peer (EOF)"
                                );
                                break;
                            }
                            Err(error) => {
                                log::warn!(
                                    "session: stream {application}/{channel} read failed: {error}"
                                );
                                break;
                            }
                        }
                    }
                });
            }
            // A packet as it arrives: this arm is the point. `feed_on` applies
            // it to the world before the next packet is read, so the counters
            // and the document both move while the streams are open.
            packet = packets_rx.recv() => {
                let Some((application, channel, payload, read_at)) = packet else {
                    end = Some("every stream reader finished");
                    break;
                };
                session.worker_timing.reliable_received(read_at, packets_rx.len());
                // An `0xe3` on application 4 is the extended packet family: once
                // one is seen the legacy statistics are not this session's to
                // report, and its ping replies stop carrying them.
                if application == REPLICATION_APPLICATION && payload.first() == Some(&0xe3) {
                    session.note_extended_family();
                }
                session.feed_on(application, channel, &payload);
                // Anything the packet asked for, written before the next one is
                // read: a handshake the server is waiting on must not queue
                // behind the world it is holding back.
                flush_outbound(&mut session, &sender).await;
                // Pings last, and every time: a record's requests were queued by
                // the feed above, and a reply is only timely if it is written
                // before the next read.
                flush_pings(&mut session, &sender, &connection, &mut unreliable_writer).await;
                // Republished for the first packets as well as every 16 after:
                // a join that stopped at three packets never reached a sixteen,
                // so the report still said "log in: waiting" while the world was
                // arriving. The first sixteen are the ones a person watches.
                fed += 1;
                if fed <= 16 || fed % 16 == 0 {
                    // The handover's counters too, not only the join report's:
                    // `publish` (progress) and the overlay are two different
                    // consumers, and a session whose world has stopped arriving
                    // still has to keep saying where it is — the `join live:`
                    // line and the focus are read from these.
                    if let Some(handover) = session.handover.as_ref() {
                        handover.set_counters(session.overlay_counters());
                    }
                    progress(session);
                }
            }
            Some(joined) = readers.join_next(), if !readers.is_empty() => {
                if let Err(error) = joined {
                    // A reader that failed is not the session's end: the other
                    // streams are still readable, and its packets are counted.
                    log::warn!("session: a stream reader failed: {error}");
                }
            }
            // A time-sync request due now. Unreliable on purpose: it is a
            // probe, and a lost one is retried on the next interval.
            _ = stall_tick.tick() => {
                // A tick that keeps being served is a loop that is turning; one
                // that is not served is a loop blocked in a write, and the
                // difference is the whole diagnosis. (Only a *silent* session is
                // reported, and only once per silence.)
                ticks_since_report += 1;
                session.stall_ticks += 1;
                let silent_for = session
                    .last_packet_at
                    .map(|at| at.elapsed())
                    .unwrap_or_else(|| session.started.elapsed());
                if silent_for >= std::time::Duration::from_millis(STALL_REPORT_MS) {
                    let repeat = last_stall_report
                        .is_none_or(|at| at.elapsed() >= std::time::Duration::from_millis(STALL_REPORT_MS));
                    if repeat {
                        last_stall_report = Some(std::time::Instant::now());
                        session.report_stall(silent_for, ticks_since_report);
                        ticks_since_report = 0;
                    }
                }
            }
            _ = sync_tick.tick() => {
                // **The replicator wire clock, not a local one.** A root frame's
                // timestamp is read by the server against the same clock the
                // time-sync probe measures, so it has to come from that clock and
                // not from "milliseconds since this process started". No reading
                // means no frame: a zero timestamp is a claim about an instant in
                // 1970 and the server would place the character by it.
                let physics_now_ms = match clock.physics_milliseconds() {
                    Ok(ms) => Some(ms),
                    Err(error) => {
                        log::warn!("session: the physics clock has no reading: {error}");
                        None
                    }
                };
                match sync.due(&clock) {
                    Ok(Some(packet)) => {
                        session.sync_requests += 1;
                        if let Err(error) =
                            rove_client_core::transport::session::send_unreliable(
                                &connection,
                                4,
                                session.sync_requests as u64,
                                &packet,
                            )
                        {
                            log::warn!("session: time-sync request could not be sent: {error}");
                        }
                    }
                    Ok(None) => {}
                    Err(error) => log::warn!("session: time-sync clock error: {error}"),
                }
                // And the streamer's own keep-alive, on the same tick: a
                // streaming place only sends the parts around this client's
                // focus, and a focus lapses. It cannot be `None` here — the
                // `if` is the answer — but `refocus` re-checks, because it is
                // also called from a path where no region has arrived.
                let from_editor = session
                    .handover
                    .as_ref()
                    .and_then(|live_world| live_world.focus());
                session.refocus(from_editor);
                // A completed acknowledgment may have queued another batch;
                // drain it even when no new packets or focus updates arrive.
                flush_outbound(&mut session, &sender).await;
                // Game RemoteEvents use the same received-schema encoder as
                // rove. Reliable events go on 4/1, unreliable on the existing
                // 4/3 datagram writer. Socket acceptance is not server receipt.
                flush_remote_events(&mut session, &sender, &connection, &mut unreliable_writer).await;
                // The 20 ms tick is the other place replies go out: a request
                // queued by a record is answered here when the read loop is
                // quiet, which is most of a joined session.
                flush_pings(&mut session, &sender, &connection, &mut unreliable_writer).await;
                // And the character's own motion, at the same rate the tick
                // runs: the server reconciles a client by the root frames it
                // receives, and a client that sends none is one whose character
                // stands still for everyone but itself.
                if let Some(now_ms) = physics_now_ms {
                    physics.tick(&mut session, &sender, &connection, &clock).await;
                    isr.tick(&mut session, &sender, &connection, &delivery, now_ms).await;
                }
                // **The counters, every second, whatever else moved.** The
                // handover's numbers were only refreshed by `drain` (a packet
                // with world actions) and by the 16-packet beat, so a session
                // whose remaining traffic was pings and datagrams published
                // nothing: the overlay stood at its last value while the session
                // was alive and the loop was turning. One assignment a second is
                // the cheapest possible answer to "is this stuck?".
                if let Some(handover) = session.handover.as_ref() {
                    handover.set_counters(session.overlay_counters());
                }
            }
            // **A datagram, routed by its announcement.** This used to keep
            // only the clock's and throw the rest away, which is exactly the
            // bug that arrived reported from a phone: a live world with every
            // instance in it and every part frozen, because `(6, 3)` was the
            // only wire id this loop would read a payload from.
            //
            // Now the wire id is looked up in the map the control channel
            // filled: the clock's channel goes to the probe, and everything
            // else is world state and takes the same `feed_on` path a reliable
            // packet takes. A datagram naming an unannounced wire id is
            // *counted*, not dropped silently — the difference between "the
            // server never announced it" and "the client ignored it" is the
            // whole diagnosis.
            datagram = receive_unreliable(&connection) => {
                session.datagrams += 1;
                match datagram {
                    Ok(packet) => {
                        if !packet.complete {
                            session.fragmented_datagrams += 1;
                            continue;
                        }
                        // **The clock's replies, then world state.** The clock's
                        // wire id is not hard-coded: the map is seeded with the
                        // ids this client announces at login (`(6, 2)` on wire 2,
                        // `(6, 3)` on wire 4), and `sync.receive` is the reader
                        // that knows what a reply means. Every other datagram is
                        // a game packet and takes `feed_on`'s path.
                        let fed_world = session.datagram(
                            packet.wire_id,
                            packet.sequence,
                            &packet.payload,
                            &clock,
                            &mut sync,
                        );
                        if fed_world {
                            // Republished every 16 accepted packets, reliable or
                            // not: a session moving only on datagrams still
                            // moves the overlay.
                            fed += 1;
                            if fed % 16 == 0 {
                                progress(session);
                            }
                        }
                        // Whatever a datagram asked for goes out now: a ping
                        // that arrives unreliably is a ping the server is
                        // timing, and a reply queued behind the next read is a
                        // reply the server has already given up on.
                        flush_outbound(&mut session, &sender).await;
                        flush_pings(&mut session, &sender, &connection, &mut unreliable_writer)
                            .await;
                    }
                    // A datagram that will not parse is not the end of the
                    // connection: count it and read the next one.
                    Err(error) => {
                        session.unreadable_datagrams += 1;
                        log::debug!("session: a datagram was unreadable: {error}");
                    }
                }
            }
            _ = &mut connection_closed => {
                log::warn!(
                    "session: the connection ended (close={:?}, driver_notes={:?})",
                    connection.current_close_metadata(),
                    connection.driver_notes(),
                );
                if let Some(handover) = &session.handover {
                    let (kind, code) = connection
                        .current_close_metadata()
                        .unwrap_or(("connection_closed", None));
                    handover.publish_redirect(crate::live_world::Redirect::connection_closed(
                        kind, code,
                    ));
                }
                end = Some("the connection ended");
                break;
            }
            _ = &mut sleep_until_deadline => {
                end = Some("the session's deadline passed");
                break;
            }
        }
    }
    // Nothing below may wait unbounded: a peer that keeps a stream open is the
    // normal case, not an error, and it is what stalled a join past its own
    // deadline before. Take what is already queued, then abort the readers.
    drop(packets_tx);
    while let Ok((application, channel, payload, read_at)) = packets_rx.try_recv() {
        session.worker_timing.reliable_received(read_at, packets_rx.len());
        session.feed_on(application, channel, &payload);
    }
    readers.abort_all();
    while readers.join_next().await.is_some() {}
    log::info!(
        "session: {} stream(s) accepted, {} packet(s) fed, {} refusal(s), \
         {} other stream(s), {} datagram(s), time-sync {}/{}",
        session.streams,
        session.ingested.packets,
        session.ingested.refused,
        session.other_streams,
        session.datagrams,
        session.sync_replies,
        session.sync_requests
    );
    if let Some(reason) = end {
        session.stage = Stage::Closed(reason);
    }
    // **Why it ended, and what was waiting when it did.** The report a phone
    // gets is this log, and a session that stops has one of a few reasons; a
    // line that names it is the difference between "the join failed" and "the
    // join ended because the server opened no further stream". The write
    // counters are here for the same reason: a loop that gave up on a write is
    // a session that looked alive and was not.
    // A session that was quiet at any point says so in its last line too: the
    // stall reports above are `warn`s a log may have rotated past, and the
    // summary is what a phone's "copy the log" hands over.
    if session.stalls_reported > 0 {
        log::warn!(
            "session: {} stall report(s) during this session; {} heartbeat(s) served",
            session.stalls_reported,
            session.stall_ticks,
        );
    }
    log::info!(
        "session: ended ({}) after {} s; {} stalled write(s), {} refused, {} \
         batch(es) still waiting for the editor",
        end.unwrap_or("the caller stopped it"),
        session.started.elapsed().as_secs(),
        session.writes_stalled,
        session.writes_refused,
        session
            .handover
            .as_ref()
            .map(|handover| handover.pending())
            .unwrap_or(0)
    );
    progress(session);
    // A join's own shutdown must not outlive its deadline either.
    connection.close(0, b"done");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), endpoint.wait_idle()).await;
    Ok(session.stage.clone())
}

/// One reliable write, bounded, so a peer that stops reading cannot stop the loop.
///
/// The reason this exists rather than `sender.send(..).await` inline: the
/// sender's stream map is held across its await, so an unbounded write is not
/// one stalled reply but a stalled `select!` — no tick, no counters, no flush,
/// and a session that looks frozen while it is in fact waiting on somebody
/// else. A timeout here leaves the stream alone (wtransport drops a stream whose
/// write was cancelled, and the next write opens another), counts the stall,
/// and lets the loop turn.
///
/// Takes `&mut Session` only for the counters; nothing else about the session is
/// touched, so it is safe to call from every arm.
/// Why a bounded write did not go out.
#[cfg(feature = "transport")]
#[derive(Debug)]
enum WriteError {
    /// The transport refused it (a closed or reset stream).
    Refused(rove_client_core::transport::TransportError),
    /// It did not return inside [`WRITE_STALL_MS`], and waiting longer would
    /// have stopped the loop for a peer that is not reading.
    Stalled,
}

#[cfg(feature = "transport")]
impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Refused(error) => write!(f, "{error}"),
            WriteError::Stalled => write!(f, "stalled for {WRITE_STALL_MS} ms"),
        }
    }
}

/// Metadata only: never print packet contents, login credentials, or IDs.
#[cfg(feature = "transport")]
fn trace_early_outbound(session: &Session, route: &str, application: u8, channel: u32, payload: &[u8]) {
    if application == REPLICATION_APPLICATION
        && matches!(channel, 1 | 3 | 6)
        && session.logged_in_at.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(3))
    {
        log::info!("session: early outbound {route} {application}/{channel} type={:?} bytes={}",
            payload.first(), payload.len());
    }
}

#[cfg(feature = "transport")]
async fn send_bounded(
    session: &mut Session,
    sender: &ReliableSender,
    application: u8,
    channel: u32,
    payload: &[u8],
) -> Result<(), WriteError> {
    trace_early_outbound(session, "reliable", application, channel, payload);
    match tokio::time::timeout(
        std::time::Duration::from_millis(WRITE_STALL_MS),
        sender.send(application, channel, payload),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            session.writes_refused += 1;
            log::warn!("session: a reliable write was refused: {error}");
            Err(WriteError::Refused(error))
        }
        Err(_) => {
            session.writes_stalled += 1;
            log::warn!(
                "session: a reliable write to {application}/{channel} did not return in {WRITE_STALL_MS} ms; \
                 the loop went on without it ({} stalled so far)",
                session.writes_stalled
            );
            Err(WriteError::Stalled)
        }
    }
}


/// One unreliable reply channel: announce it once, then send datagrams.
///
/// `rove`'s `PingWriter`, reduced to what a join needs. An unreliable reply
/// must not be written on the reliable stream: the server's timing reads the
/// *route* the request asked for, and a datagram's sequence is part of the
/// measurement. The announcement is `control_open(4, 3, 6)` on the control
/// channel, once, before the first datagram — a bare `wire_id` with no
/// announcement is a datagram the server cannot attribute.
#[cfg(feature = "transport")]
#[derive(Default)]
struct UnreliableWriter {
    announced: bool,
    sequence: u64,
}

#[cfg(feature = "transport")]
impl UnreliableWriter {
    async fn send(
        &mut self,
        session: &mut Session,
        sender: &ReliableSender,
        connection: &Connection,
        application: u8,
        channel: u32,
        wire_id: u32,
        payload: &[u8],
    ) -> Result<(), &'static str> {
        if !self.announced {
            let announcement = rove_client_core::channels::control_open(
                application,
                u8::try_from(channel).map_err(|_| "the channel number is too large")?,
                wire_id,
            )
            .map_err(|_| "the datagram channel could not be announced")?;
            send_bounded(
                session,
                sender,
                application,
                rove_client_core::channels::CONTROL_CHANNEL,
                &announcement,
            )
            .await
            .map_err(|error| {
                log::warn!("session: a datagram channel was not announced: {error}");
                "the datagram channel announcement was not written"
            })?;
            self.announced = true;
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("the datagram sequence is exhausted")?;
        trace_early_outbound(session, "datagram", application, channel, payload);
        rove_client_core::transport::session::send_unreliable(
            connection,
            wire_id,
            self.sequence,
            payload,
        )
        .map_err(|_| "the datagram was not written")
    }
}

/// Bounded, content-free RPC diagnostics. `RpcError::Invalid` carries only
/// static codec/validation descriptions (never instance names or argument
/// values); transport strings are kept out of logs. Power-of-two throttling
/// keeps a misbehaving script from flooding logcat.
fn log_rpc_error(context: &str, error: &rove_client_core::rpc::RpcError) {
    use rove_client_core::rpc::RpcError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static INVALID: AtomicUsize = AtomicUsize::new(0);
    static OTHER: AtomicUsize = AtomicUsize::new(0);
    let slot = if matches!(error, RpcError::Invalid(_)) { &INVALID } else { &OTHER };
    let n = slot.fetch_add(1, Ordering::Relaxed).saturating_add(1);
    if n > 8 && !n.is_power_of_two() { return; }
    match error {
        RpcError::Invalid(reason) => log::warn!("session: {context} refused: {reason}"),
        other => {
            let kind = match other {
                RpcError::WrongSession => "wrong session",
                RpcError::QueueFull => "queue full",
                RpcError::PendingLimit => "pending limit",
                RpcError::JournalOverrun => "journal overrun",
                RpcError::Transport(_) => "transport failure",
                RpcError::Invalid(_) => unreachable!(),
            };
            log::warn!("session: {context} refused ({kind})");
        }
    }
}

/// Send events queued by the live VM. Schema and the session's canonical
/// received world are the authority, not the editor's possibly stale copy.
#[cfg(feature = "transport")]
async fn flush_remote_events(
    session: &mut Session,
    sender: &ReliableSender,
    connection: &Connection,
    unreliable: &mut UnreliableWriter,
) {
    let Some(handover) = session.handover.clone() else { return };
    let messages = handover.take_client_remotes();
    if messages.is_empty() { return; }
    let mut sent = 0usize;
    let mut refused = 0usize;
    for message in messages {
        match message {
            crate::live_world::ClientRemote::Event(event) => {
                let encoded = session.core.schema().zip(session.core.world_view())
                    .ok_or(rove_client_core::rpc::RpcError::Invalid("session world unavailable".into()))
                    .and_then(|(schema, view)| rove_client_core::rpc::encode_server_event(schema, &view, &event));
                let (channel, payload) = match encoded {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        log_rpc_error("RemoteEvent send", &error);
                        refused += 1;
                        continue;
                    }
                };
                let ok = match channel {
                    1 => send_bounded(session, sender, 4, 1, &payload).await.is_ok(),
                    3 => unreliable.send(session, sender, connection, 4, 3, 6, &payload).await.is_ok(),
                    _ => false,
                };
                if ok { sent += 1; } else { refused += 1; }
            }
            crate::live_world::ClientRemote::HumanoidState { humanoid, root, state } => {
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player") && view.get_property(id, "UserId")
                            .and_then(|v| v.as_f64()).is_some_and(|v| v as u64 == uid)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    validate_character_state(&view, player, &humanoid, &root, state)?;
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let version = session.client_property_versions.pending(&humanoid, "NetworkHumanoidState");
                    rove_client_core::client_properties::encode_change(
                        schema, &view, &humanoid, "NetworkHumanoidState", &serde_json::json!(state), version,
                    ).map(|payload| (payload, version)).map_err(|_| "humanoid state encoding failed")
                })();
                match encoded {
                    Ok((payload, version)) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            session.client_property_versions.mark_written(&humanoid, "NetworkHumanoidState", version);
                            sent += 1;
                            log::info!("session: humanoid state {state} written; server acceptance unconfirmed");
                        } else { refused += 1; log::warn!("session: humanoid state write failed"); }
                    }
                    Err(reason) => { refused += 1; log::warn!("session: humanoid state not sent: {reason}"); }
                }
            }
            crate::live_world::ClientRemote::WorkspaceToolEquip { humanoid, tool } => {
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player") && view.get_property(id, "UserId")
                            .and_then(|v| v.as_f64()) == Some(uid as f64)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    encode_workspace_tool_equip(schema, &view, player, &humanoid, &tool)
                })();
                match encoded {
                    Ok(payload) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            log::info!("session: Workspace ServerEquipTool written; server acceptance unconfirmed");
                        } else { log::warn!("session: Workspace ServerEquipTool write failed"); }
                    }
                    Err(reason) => log::warn!("session: Workspace ServerEquipTool refused: {reason}"),
                }
            }
            crate::live_world::ClientRemote::ToolParent { tool, parent } => {
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player") && view.get_property(id, "UserId")
                            .and_then(|v| v.as_f64()).is_some_and(|v| v as u64 == uid)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    validate_tool_parent(&view, player, &tool, &parent)?;
                    // A local Workspace default is not evidence of server mode.
                    let authority = received_tool_authority(&view, player);
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let version = session.client_property_versions.pending(&tool, "Parent");
                    rove_client_core::client_properties::encode_change(
                        schema, &view, &tool, "Parent", &serde_json::json!({"$ref": parent}), version,
                    ).map(|payload| (payload, version, authority)).map_err(|_| "tool parent encoding failed")
                })();
                match encoded {
                    Ok((payload, version, authority)) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            session.client_property_versions.mark_written(&tool, "Parent", version);
                            sent += 1;
                            log::info!("session: tool parent change written; received authority={authority}; server acceptance unconfirmed");
                        } else { refused += 1; log::warn!("session: tool parent write failed"); }
                    }
                    Err(reason) => { refused += 1; log::warn!("session: tool parent change refused: {reason}"); },
                }
            }
            crate::live_world::ClientRemote::RightGripCreate { guid, tool, hand, handle, c0, c1 } => {
                let prepared = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    if session.active_right_grips.contains_key(&guid) {
                        return Ok(RightGripCreatePlan::Skip);
                    }
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player") && view.get_property(id, "UserId")
                            .and_then(|v| v.as_f64()).is_some_and(|v| v as u64 == uid)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    let scope = session.core.scope().ok_or("session scope unavailable")?;
                    if !validate_right_grip_create(&view, player, scope, &guid, &tool, &hand, &handle)? {
                        return Ok(RightGripCreatePlan::Skip);
                    }
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let payload = rove_client_core::client_properties::encode_right_grip_new(
                        schema, &view, &guid, &hand, &handle, &c0, &c1,
                    ).map_err(|_| "right grip create encoding failed")?;
                    let stale: Vec<(String, Vec<u8>)> = session.active_right_grips.iter()
                        .filter(|(_, g)| g.hand_id == hand || g.tool_id == tool)
                        .filter_map(|(old_id, _)| {
                            rove_client_core::client_properties::encode_removal(old_id)
                                .ok()
                                .map(|bytes| (old_id.clone(), bytes))
                        })
                        .collect();
                    Ok(RightGripCreatePlan::Send { stale, payload })
                })();
                match prepared {
                    Ok(RightGripCreatePlan::Skip) => {}
                    Ok(RightGripCreatePlan::Send { stale, payload }) => {
                        for (old_id, remove_bytes) in stale {
                            if send_bounded(session, sender, 4, 1, &remove_bytes).await.is_ok() {
                                session.active_right_grips.remove(&old_id);
                                sent += 1;
                            } else {
                                refused += 1;
                                log::warn!("session: stale RightGrip removal write failed");
                            }
                        }
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            session.active_right_grips.insert(
                                guid,
                                ActiveRightGrip { tool_id: tool, hand_id: hand, handle_id: handle },
                            );
                            sent += 1;
                            log::info!("session: RightGrip NewInstance written; server acceptance unconfirmed");
                        } else {
                            refused += 1;
                            log::warn!("session: RightGrip NewInstance write failed");
                        }
                    }
                    Err(reason) => {
                        refused += 1;
                        log::warn!("session: RightGrip NewInstance refused: {reason}");
                    }
                }
            }
            crate::live_world::ClientRemote::RightGripChange { guid, property, value } => {
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let active = session.active_right_grips.get(&guid).cloned()
                        .ok_or("right grip not active")?;
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player") && view.get_property(id, "UserId")
                            .and_then(|v| v.as_f64()).is_some_and(|v| v as u64 == uid)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    validate_right_grip_change(&view, player, &active, &property, &value)?;
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let version = session.client_property_versions.pending(&guid, &property);
                    rove_client_core::client_properties::encode_right_grip_change(
                        schema, &view, &guid, &property, &value, version,
                    ).map(|payload| (payload, version)).map_err(|_| "right grip change encoding failed")
                })();
                match encoded {
                    Ok((payload, version)) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            session.client_property_versions.mark_written(&guid, &property, version);
                            sent += 1;
                        } else {
                            refused += 1;
                            log::warn!("session: RightGrip property write failed");
                        }
                    }
                    Err(reason) => {
                        refused += 1;
                        log::warn!("session: RightGrip property change refused: {reason}");
                    }
                }
            }
            crate::live_world::ClientRemote::RightGripRemove { guid } => {
                if !handover.pinned_session_code() {
                    refused += 1;
                    log::warn!("session: RightGrip removal refused: session not authorized");
                } else if session.active_right_grips.contains_key(&guid) {
                    match rove_client_core::client_properties::encode_removal(&guid) {
                        Ok(payload) => {
                            if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                                session.active_right_grips.remove(&guid);
                                sent += 1;
                                log::info!("session: RightGrip removal written");
                            } else {
                                refused += 1;
                                log::warn!("session: RightGrip removal write failed");
                            }
                        }
                        Err(_) => {
                            refused += 1;
                            log::warn!("session: RightGrip removal encoding failed");
                        }
                    }
                }
            }
            crate::live_world::ClientRemote::CharacterAnimation(updates) => {
                for update in updates {
                    let encoded = (|| {
                        if !handover.pinned_session_code() { return Err("session not authorized"); }
                        let pose = handover.character_pose().ok_or("owned character pose unavailable")?;
                        let view = session.core.world_view().ok_or("world unavailable")?;
                        let uid = session.account_user_id.ok_or("account unavailable")?;
                        let mut players = session.player_ids.iter().filter(|id| {
                            view.class_name(id) == Some("Player")
                                && view.get_property(id, "UserId").and_then(|v| v.as_f64()) == Some(uid as f64)
                        });
                        let player = players.next().ok_or("local player unavailable")?;
                        if players.next().is_some() { return Err("ambiguous local player"); }
                        let root = format!("{}:{}", pose.root >> 32, pose.root as u32);
                        let schema = session.core.schema().ok_or("schema unavailable")?;
                        encode_character_animation(schema, &view, player, &root, &update)
                    })();
                    match encoded {
                        Ok(payload) => {
                            if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                                sent += 1;
                                static WRITTEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                                let n = WRITTEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                                if n.is_power_of_two() { log::info!("session: {n} character animation update(s) written; server acceptance unconfirmed"); }
                            } else { refused += 1; log::warn!("session: character animation write failed"); }
                        }
                        Err(reason) => { refused += 1; log::warn!("session: character animation not sent: {reason}"); }
                    }
                }
            }
            crate::live_world::ClientRemote::NativeInteraction { target, action, coords } => {
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player") && view.get_property(id, "UserId")
                            .and_then(|v| v.as_f64()) == Some(uid as f64)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    encode_native_interaction(schema, &view, player, &target, &action, &coords)
                })();
                match encoded {
                    Ok(payload) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            log::info!("session: native interaction {action} written; server acceptance unconfirmed");
                        } else { log::warn!("session: native interaction write failed"); }
                    }
                    Err(reason) => {
                        // Actions are a fixed internal allowlist; do not log target IDs or coordinates.
                        static REFUSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                        let n = REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if n < 64 { log::info!("session: native interaction {action} not sent: {reason}"); }
                    },
                }
            }
            crate::live_world::ClientRemote::PromptAction { prompt, action } => {
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let schema = session.core.schema().ok_or("schema unavailable")?;
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player")
                            && view.get_property(id, "UserId").and_then(|v| v.as_f64()) == Some(uid as f64)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    encode_prompt_action(schema, &view, player, &prompt, action)
                })();
                match encoded {
                    Ok(payload) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            log::info!("session: native prompt action written; server acceptance unconfirmed");
                        } else { log::warn!("session: native prompt action write failed"); }
                    }
                    Err(reason) => log::warn!("session: native prompt action refused: {reason}"),
                }
            }
            crate::live_world::ClientRemote::Contacts(contacts) => {
                let payload = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let pose = handover.character_pose().ok_or("owned character pose unavailable")?;
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player")
                            && view.get_property(id, "UserId").and_then(|v| v.as_f64())
                                .is_some_and(|v| v as u64 == uid)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    let root = format!("{}:{}", pose.root >> 32, pose.root as u32);
                    encode_character_contacts(&view, player, &root, &contacts)
                })();
                match payload {
                    Ok((payload, count)) => {
                        if send_bounded(session, sender, 4, 7, &payload).await.is_ok() {
                            static WRITTEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                            let before = WRITTEN.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                            let total = before.saturating_add(count);
                            if before == 0 || total.checked_next_power_of_two() != before.checked_next_power_of_two() {
                                log::info!("session: {total} observed character contact transition(s) written; server acceptance unconfirmed");
                            }
                        } else { log::warn!("session: character contact batch write failed"); }
                    }
                    Err(reason) => {
                        // Bound the log while keeping the first refusal visible
                        // on Android, where debug messages are usually absent.
                        static REFUSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                        let n = REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        if n.is_power_of_two() {
                            log::warn!("session: contact batch refused ({n} batches): {reason}");
                        }
                    }
                }
            }
            crate::live_world::ClientRemote::ResetCharacter(character) => {
                // Only the explicitly confirmed, still-current local character
                // may produce a reset request. Prefer Humanoid's reflected
                // `ServerResetCharacter()` / `ServerBreakJoints()` plus
                // `NetworkHumanoidState = Dead` (15), falling back to legacy
                // `request_character` only when no Humanoid event is available.
                let encoded = (|| {
                    if !handover.pinned_session_code() { return Err("session not authorized"); }
                    let view = session.core.world_view().ok_or("world unavailable")?;
                    let uid = session.account_user_id.ok_or("account unavailable")?;
                    let mut players = session.player_ids.iter().filter(|id| {
                        view.class_name(id) == Some("Player")
                            && view.get_property(id, "UserId").and_then(|v| v.as_f64())
                                .is_some_and(|v| v as u64 == uid)
                    });
                    let player = players.next().ok_or("local player unavailable")?;
                    if players.next().is_some() { return Err("ambiguous local player"); }
                    encode_menu_reset(
                        session.core.schema(),
                        &view,
                        &session.client_property_versions,
                        player,
                        &character,
                    )
                })();
                match encoded {
                    Ok(reset) => {
                        let primary_ok = send_bounded(session, sender, 4, 1, &reset.primary).await.is_ok();
                        let mut state_ok = true;
                        if let Some((hum_id, state_payload, version)) = reset.dead_state {
                            if state_payload.is_empty() {
                                if primary_ok {
                                    session.client_property_versions.mark_written(
                                        &hum_id,
                                        "NetworkHumanoidState",
                                        version,
                                    );
                                }
                            } else if send_bounded(session, sender, 4, 1, &state_payload).await.is_ok() {
                                session.client_property_versions.mark_written(
                                    &hum_id,
                                    "NetworkHumanoidState",
                                    version,
                                );
                            } else {
                                state_ok = false;
                            }
                        }
                        if primary_ok && state_ok {
                            sent += 1;
                            log::info!(
                                "session: menu character reset written ({}); server acceptance unconfirmed",
                                reset.kind
                            );
                        } else {
                            refused += 1;
                            log::warn!("session: menu character reset write failed ({})", reset.kind);
                        }
                    }
                    Err(reason) => {
                        refused += 1;
                        log::warn!("session: menu character request refused: {reason}");
                    }
                }
            }
            crate::live_world::ClientRemote::Reply(reply) => {
                let encoded = session.ensure_rpc().and_then(|()| {
                    let scope = session.core.scope().ok_or("session scope unavailable")?;
                    let schema = session.core.schema().ok_or("session schema unavailable")?;
                    let view = session.core.world_view().ok_or("session world unavailable")?;
                    session.rpc.as_mut().ok_or("RPC unavailable")?
                        .encode_client_reply_once(scope, schema, &view, &reply)
                        .map_err(|error| {
                            log_rpc_error("OnClientInvoke reply", &error);
                            "RPC reply rejected"
                        })
                });
                match encoded {
                    Ok(payload) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            sent += 1;
                        } else {
                            log::warn!("session: OnClientInvoke reply write failed");
                            refused += 1;
                        }
                    }
                    Err(_) => { refused += 1; }
                }
            }
            crate::live_world::ClientRemote::Call(call) => {
                // A cancelled script must never cause a network call later.
                if !handover.active_invokes().contains(&call.request_id) { continue; }
                let prepared = session.ensure_rpc().and_then(|()| {
                    let scope = session.core.scope().ok_or("session scope unavailable")?;
                    let schema = session.core.schema().ok_or("session schema unavailable")?;
                    let view = session.core.world_view().ok_or("session world unavailable")?;
                    let sequence = session.core.world_sequence().ok_or("session sequence unavailable")?;
                    session.rpc.as_mut().ok_or("RPC unavailable")?
                        .prepare_server_call(scope, schema, &view, sequence, &call)
                        .map_err(|error| {
                            log_rpc_error("InvokeServer prepare", &error);
                            "RPC call rejected"
                        })
                });
                match prepared {
                    Err(reason) => {
                        publish_rpc_failure(session, &call, reason);
                        refused += 1;
                    }
                    Ok(payload) => {
                        if send_bounded(session, sender, 4, 1, &payload).await.is_ok() {
                            sent += 1;
                        } else {
                            // The write may have reached the peer: fail locally,
                            // but never retry or reuse its reserved wire counter.
                            let failure = session.core.scope().and_then(|scope| session.rpc.as_mut()
                                .and_then(|rpc| rpc.fail_prepared_server_call(scope, call.request_id, "Live RPC write failed").ok().flatten()));
                            if let Some(failure) = failure { publish_rpc_result(session, failure); }
                            refused += 1;
                        }
                    }
                }
            }
        }
    }
    // Bounded, content-free counters: never log remote names or arguments.
    static SENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static REFUSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let old_sent = SENT.fetch_add(sent, std::sync::atomic::Ordering::Relaxed);
    let old_refused = REFUSED.fetch_add(refused, std::sync::atomic::Ordering::Relaxed);
    let total_sent = old_sent.saturating_add(sent);
    let total_refused = old_refused.saturating_add(refused);
    if (sent != 0 && (old_sent == 0 || total_sent.checked_next_power_of_two() != old_sent.checked_next_power_of_two()))
        || (refused != 0 && (old_refused == 0 || total_refused.checked_next_power_of_two() != old_refused.checked_next_power_of_two()))
    {
        log::info!("session: client remote messages: {total_sent} written, {total_refused} refused");
    }
}

/// Convert rove's raw attribute blobs into the normalized keys the Live
/// applies: `properties.AttributesReplicate` on a create becomes
/// `attributes`/`attributes_known`, `fields.AttributesReplicate` on a set
/// becomes `attribute_snapshot`. Runs only where the wire still carries the
/// blob (the no-normalizer fallback, or a record that retained it) and never
/// over a snapshot the normaliser already produced.
fn inject_raw_attribute_blobs(actions: &mut [serde_json::Value]) {
    for action in actions.iter_mut() {
        let Some(obj) = action.as_object_mut() else { continue };
        match obj.get("kind").and_then(serde_json::Value::as_str) {
            Some("create") => {
                if obj.get("node").and_then(|n| n.get("attributes_known")).is_some() {
                    continue;
                }
                let Some(blob) = obj.get("node")
                    .and_then(|n| n.get("properties"))
                    .and_then(|p| p.get("AttributesReplicate"))
                    .map(|b| b.clone())
                else { continue };
                let decoded = rove_client_core::received_attributes::snapshot(&blob);
                if let Some(node) = obj.get_mut("node").and_then(|n| n.as_object_mut()) {
                    node.extend(decoded);
                }
            }
            Some("set") => {
                if obj.contains_key("attribute_snapshot") {
                    continue;
                }
                let Some(blob) = obj.get("fields")
                    .and_then(|f| f.get("AttributesReplicate"))
                    .map(|b| b.clone())
                else { continue };
                let decoded = rove_client_core::received_attributes::snapshot(&blob);
                obj.insert("attribute_snapshot".into(), serde_json::Value::Object(decoded));
            }
            _ => {}
        }
    }
}

#[cfg(feature = "transport")]
fn publish_rpc_result(session: &Session, result: rove_client_core::rpc::RemoteResult) {
    if let Some(handover) = &session.handover {
        handover.publish(vec![rpc_result_action(result)], session.overlay_counters());
    }
}

#[cfg(feature = "transport")]
fn publish_rpc_failure(session: &Session, call: &rove_client_core::rpc::ServerCall, reason: &str) {
    publish_rpc_result(session, rove_client_core::rpc::RemoteResult {
        node: call.node.clone(), request_id: call.request_id, ok: false,
        values: None, error: Some(reason.to_owned()),
    });
}

/// **Write every reply the session is waiting to answer, on the route asked.**
///
/// A ping reply is the reason this exists as a separate step from
/// [`flush_outbound`]: its three clock words are *received, queued, written*, so
/// the last one can only be sampled here, at the write. An unreliable request is
/// answered with a datagram on its own announced wire id; a reliable one goes out
/// on the replicator stream `(4, 1)`, not the datagram channel `(4, 3)`.
///
/// Nothing is sent with an observation missing: the responder blocks the reply,
/// counts why, and drops it. A reply the server accepts and then trusts is worse
/// than one it never got.
#[cfg(feature = "transport")]
async fn flush_pings(
    session: &mut Session,
    sender: &ReliableSender,
    connection: &Connection,
    unreliable: &mut UnreliableWriter,
) {
    // Bounded, as upstream's flush is: a server that floods requests must not
    // hold the read loop here.
    for _ in 0..crate::ping::MAX_FLUSH_BATCH {
        let Some(route) = session.ping_pending_route() else {
            return;
        };
        let Some(prepared) = session.prepare_ping_reply() else {
            // Blocked at prepare: the responder already dropped it and counted
            // which observation was missing, so this moves to the next.
            continue;
        };
        let token = prepared.token();
        let written = match route {
            crate::ping::DeliveryRoute::Reliable => send_bounded(
                session,
                sender,
                crate::ping::PING_APPLICATION,
                crate::ping::reply_channel(route),
                prepared.payload(),
            )
            .await
            .is_ok(),
            crate::ping::DeliveryRoute::Unreliable => unreliable
                .send(
                    session,
                    sender,
                    connection,
                    crate::ping::PING_APPLICATION,
                    crate::ping::reply_channel(route),
                    crate::ping::PING_WIRE_ID,
                    prepared.payload(),
                )
                .await
                .is_ok(),
        };
        if written {
            session.replies_sent += 1;
        } else {
            session.replies_failed += 1;
            log::warn!("session: a ping reply could not be written");
        }
        session.ping_reply_written(token, written);
    }
}

/// **The character-root physics uplink** (`(4, 6)` on wire id 8).
///
/// Ported from `rove`'s `live_session.rs` tick: the editor's latest character
/// pose, if it is still fresh, encoded as one own-root client-current record and
/// sent as a datagram. The channel is announced once (`control_open(4, 6, 8)`),
/// because a bare wire id is a datagram the server cannot attribute.
///
/// What this is not: a claim of authority. The record says "my root is here" for
/// the one assembly the server already granted this client; every other assembly
/// in the place stays the server's, and this encoder cannot express one.
#[cfg(feature = "transport")]
struct PhysicsWriter {
    announced: bool,
    sequence: u64,
}

#[cfg(feature = "transport")]
impl PhysicsWriter {
    /// Send the pose, if there is a fresh unsent one. Returns whether a datagram went.
    async fn tick(
        &mut self,
        session: &mut Session,
        sender: &ReliableSender,
        connection: &Connection,
        clock: &SessionWireClock,
    ) -> bool {
        let Some(live) = session.handover.as_ref() else {
            session.physics_skipped = session.physics_skipped.saturating_add(1);
            return false;
        };
        let Some((produced_at, pose)) = live.take_unsent_character_pose() else {
            // Only count a skip when no owned character pose is active at all;
            // waiting between simulation steps (e.g. 16–30 FPS vs the 50 Hz
            // tick) is normal and must NOT resend a frozen duplicate pose with
            // an advancing wire timestamp.
            if live.character_pose().is_none() {
                session.physics_skipped = session.physics_skipped.saturating_add(1);
            }
            return false;
        };
        // Stamp with the frame's own simulation time, as Roblox/rove does, so
        // 50 Hz tick jitter does not shift the pose in time.
        let age_ns = u64::try_from(produced_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let frame_ms = match clock.physics_milliseconds_ago(age_ns) {
            Ok(ms) => ms,
            Err(error) => {
                log::warn!("session: physics frame timestamp unavailable: {error}");
                return false;
            }
        };
        if !self.announced {
            let Ok(announcement) = rove_client_core::channels::control_open(
                crate::physics_sender::APPLICATION,
                crate::physics_sender::CHANNEL,
                crate::physics_sender::WIRE_ID,
            ) else {
                return false;
            };
            if send_bounded(
                session,
                sender,
                crate::physics_sender::APPLICATION,
                rove_client_core::channels::CONTROL_CHANNEL,
                &announcement,
            )
            .await
            .is_err()
            {
                return false;
            }
            self.announced = true;
        }
        let Some(next) = self.sequence.checked_add(1) else {
            return false;
        };
        self.sequence = next;
        let payload = match crate::physics_sender::encode_root_frame_with_state(
            pose.root,
            frame_ms,
            self.sequence,
            pose.position.map(f64::from),
            pose.rotation,
            pose.velocity,
            pose.humanoid_state,
        ) {
            Ok(payload) => payload,
            Err(error) => {
                log::debug!("session: a physics frame was not encodable: {error}");
                return false;
            }
        };
        trace_early_outbound(session, "datagram", crate::physics_sender::APPLICATION, u32::from(crate::physics_sender::CHANNEL), &payload);
        match rove_client_core::transport::session::send_unreliable(
            connection,
            crate::physics_sender::WIRE_ID,
            self.sequence,
            &payload,
        ) {
            Ok(()) => {
                session.physics_frames_sent += 1;
                true
            }
            Err(error) => {
                session.physics_frames_failed += 1;
                log::debug!("session: a physics frame was not written: {error}");
                false
            }
        }
    }
}

/// **The ISR owned-part physics uplink** (`(4, 5)` on wire id 10, packet 161).
///
/// Ported from `rove`'s `live_session.rs` + `isr_sender.rs` + `isr_clock.rs`:
/// tracks QUIC datagram acknowledgments via `DatagramDelivery` alongside the
/// latest received remote ISR step (`SessionCore::last_remote_step`) so
/// non-character owned parts can be sent with real `IsrClock`-estimated
/// offsets.
///
/// **Do not send the local character's `HumanoidRootPart` here**: the character
/// root is already sent by `PhysicsWriter` (`0x85` on `(4, 6)` wire id 8).
/// Double-sending `HumanoidRootPart` as both `0x85` and ISR `161` causes live
/// servers (such as Prison Life) to echo `HumanoidRootPart` back on every tick
/// and snap the character into a void/death loop.
#[cfg(feature = "transport")]
#[derive(Default)]
struct IsrWriter {
    #[allow(dead_code)]
    announced: bool,
    sequence: u64,
    last_step: u32,
    clock: crate::isr_clock::IsrClock,
    #[allow(dead_code)]
    record_buf: Vec<u8>,
    #[allow(dead_code)]
    packet_buf: Vec<u8>,
}

#[cfg(feature = "transport")]
impl IsrWriter {
    async fn tick(
        &mut self,
        session: &mut Session,
        _sender: &ReliableSender,
        _connection: &Connection,
        delivery: &DatagramDelivery,
        now_ms: u64,
    ) -> bool {
        for outcome in delivery.drain() {
            match outcome {
                Delivery::Acknowledged(step) => self.clock.acknowledged(step),
                Delivery::Lost(_) => self.clock.lost(),
            }
        }
        if let Some(remote_step) = session.core.last_remote_step() {
            self.clock.observe_remote(remote_step);
        }
        let target_step = ((now_ms.saturating_mul(240)) / 1000) as u32;
        let step = if self.sequence == 0 {
            target_step
        } else if (target_step.wrapping_sub(self.last_step) as i32) > 0 {
            target_step
        } else {
            self.last_step.wrapping_add(1)
        };
        let _offset = match self.clock.update(step) {
            Ok(off) => off,
            Err(_) => self.clock.offset,
        };
        self.last_step = step;
        // Character poses go exclusively through `PhysicsWriter` (`0x85` on
        // `(4, 6)` wire 8). ISR `161` is reserved for non-character owned parts.
        false
    }

    #[allow(dead_code)]
    async fn send_part(
        &mut self,
        session: &mut Session,
        sender: &ReliableSender,
        connection: &Connection,
        delivery: &DatagramDelivery,
        frame: &crate::isr_sender::IsrPartFrame,
        step: u32,
        offset: i32,
    ) -> bool {
        if !session.core.instance_state_legacy_pv_sendable() {
            return false;
        }
        let (Some(schema), Some(view)) = (session.core.schema(), session.core.world_view()) else {
            return false;
        };
        if let Err(error) =
            crate::isr_sender::record_into(&mut self.record_buf, schema, &view, frame)
        {
            log::debug!("session: ISR owned-part record skipped: {error}");
            return false;
        }
        if let Err(error) = crate::isr_sender::packet_with_offset_into(
            &mut self.packet_buf,
            step,
            std::slice::from_ref(&self.record_buf),
            Some(offset),
        ) {
            log::debug!("session: ISR packet batch skipped: {error}");
            return false;
        }
        if !self.announced {
            let Ok(announcement) = rove_client_core::channels::control_open(
                crate::isr_sender::APPLICATION,
                crate::isr_sender::CHANNEL,
                crate::isr_sender::WIRE_ID,
            ) else {
                return false;
            };
            if send_bounded(
                session,
                sender,
                crate::isr_sender::APPLICATION,
                rove_client_core::channels::CONTROL_CHANNEL,
                &announcement,
            )
            .await
            .is_err()
            {
                return false;
            }
            self.announced = true;
        }
        let Some(next) = self.sequence.checked_add(1) else {
            return false;
        };
        self.sequence = next;
        self.last_step = step;
        trace_early_outbound(
            session,
            "datagram",
            crate::isr_sender::APPLICATION,
            u32::from(crate::isr_sender::CHANNEL),
            &self.packet_buf,
        );
        match delivery::send_tracked(
            connection,
            delivery,
            crate::isr_sender::WIRE_ID,
            self.sequence,
            &self.packet_buf,
            step,
        ) {
            Ok(()) => {
                session.isr_packets_sent += 1;
                true
            }
            Err(error) => {
                session.isr_packets_failed += 1;
                log::debug!("session: an ISR physics packet was not written: {error}");
                false
            }
        }
    }
}

/// Write everything a session has queued, in order, and account for it.
///
/// The session's replies are all `(application, channel, payload)` — marker
/// handshakes, ping replies, property acknowledgments, replication focus — and
/// the accounting is *per kind* only where a caller asks; here what matters is
/// that a failed write is counted rather than being fatal (the session keeps
/// reading) and that a property acknowledgment the transport refused is
/// reported to its queue, which must never retry an ambiguous receipt.
#[cfg(feature = "transport")]
async fn flush_outbound(session: &mut Session, sender: &ReliableSender) {
    if session.outbound.is_empty() {
        return;
    }
    // `take`, not `drain` while awaiting: a reply queued by an await point
    // would otherwise be appended to the vector being drained and sent twice.
    let queued = std::mem::take(&mut session.outbound);
    let mut ack_written = None;
    for reply in queued {
        let (application, channel) = (reply.application(), reply.channel());
        // A property acknowledgment is the one reply whose success the session
        // has to record: its queue holds the next version until this one is
        // confirmed. (By kind, never by first byte — `[131, 26]` is a focus.)
        let is_ack = reply.is_property_ack();
        match send_bounded(session, sender, application, channel, reply.payload()).await {
            Ok(()) => {
                session.replies_sent += 1;
                if is_ack {
                    ack_written = Some(true);
                    session.property_acks_sent += 1;
                }
            }
            Err(error) => {
                session.replies_failed += 1;
                if is_ack {
                    ack_written = Some(false);
                }
                log::warn!(
                    "session: a reply on {application}/{channel} could not be sent: {error}"
                );
            }
        }
    }
    if let Some(written) = ack_written {
        session.property_ack_written(written);
    }
}

/// This session's ping observations.
///
/// A provider, not a snapshot: the responder calls it at the moment each word is
/// needed, and every method may refuse. Refusing is the point — the alternative
/// is a reply with a zero in a field the server reads as a measurement.
struct SessionPingTelemetry {
    clock: crate::ping::PingClock,
    supported_profile: bool,
    extended_family_seen: bool,
    integrity: crate::session_integrity::SessionIntegrity,
}

impl crate::ping::PingTelemetryProvider for SessionPingTelemetry {
    fn enqueue_clock_word(&mut self) -> Result<u32, &'static str> {
        Ok(self.clock.word())
    }

    fn write_clock_word(&mut self) -> Result<u32, &'static str> {
        // Sampled at the write, which is why `prepare` is called there and
        // nowhere earlier.
        Ok(self.clock.word())
    }

    fn replication_stats(&mut self) -> Result<crate::ping::ReplicationPingStats, &'static str> {
        if !self.supported_profile || self.extended_family_seen {
            // Upstream's exact refusal: the legacy statistics belong to a packet
            // family this session is not on, and zero is not a reading of them.
            return Err("the server's replication-statistics profile is not collected here");
        }
        Ok(crate::ping::ReplicationPingStats {
            replication_word: 0,
            tail_words: [0, 0],
        })
    }

    fn integrity_status(
        &mut self,
    ) -> Result<crate::ping::IntegrityStatusEvidence, &'static str> {
        self.integrity.wire_evidence()
    }
}

/// The login packets for an allocation, in send order.
///
/// Exposed so a caller can inspect or record them without a socket, and so the
/// order is asserted in a test rather than buried in [`run`].
///
/// | # | packet | id |
/// |---|---|---|
/// | 1 | early auth, from the issued ticket | `0xa8` |
/// | 2 | protocol sync, the player object | `0x90` |
/// | 3 | a fresh verification nonce | `0x92` |
/// | 4 | the client ticket and its checksum | `0x8a` |
/// | 5 | no preferred spawn name | `0x8f` |
pub fn login_packets(issued: &IssuedJoinAllocation) -> Result<Vec<Vec<u8>>, &'static str> {
    let client_ticket = issued
        .tickets
        .client_ticket()
        .ok_or("the allocation has no client ticket")?;
    let early_auth = login::issued_early_auth(client_ticket)
        .map_err(|_| "the client ticket is not a join ticket")?;
    // The range, not `None`: the server reads this to decide which bytecode the
    // client will accept, and rove's live session sends `Some((13, 14))`.
    let sync = login::protocol_sync(
        &issued.join_fields,
        issued.join_ticket_value.as_ref(),
        Some(BYTECODE_RANGE),
    )
    .map_err(|_| "the player object could not be encoded")?;
    let verification = login::verification_packet().map_err(|_| "no verification nonce")?;
    let ticket = login::ticket_packet(&issued.join_fields)
        .map_err(|_| "the ticket packet could not be encoded")?;
    Ok(vec![
        early_auth,
        sync,
        verification,
        ticket,
        login::server_id_packet(),
    ])
}

/// An explicit reset can target only the current character of the selected
/// local player. Never turn a stale confirmation into a request for a newer
/// character, and never infer a player or a character from a name.
/// Validate queued physical observations against the current received world.
/// A fresh owned root pose must still belong to the account's current character.
/// No contacts are generated here: absent, stale or invalid observations are
/// simply dropped. The write is not proof that the game accepted a touch.
fn encode_character_contacts(
    view: &rove_client_core::world::WorldView,
    player: &str,
    root: &str,
    contacts: &[crate::live_world::ContactTransition],
) -> Result<(Vec<u8>, usize), &'static str> {
    if view.class_name(player) != Some("Player") { return Err("local player unavailable"); }
    let character_value = view.get_property(player, "Character").ok_or("character unavailable")?;
    let character = character_value.get("$ref").and_then(|v| v.as_str()).ok_or("character unavailable")?;
    if view.class_name(character) != Some("Model") || !received_descendant(view, root, character) {
        return Err("character changed before contact send");
    }
    let is_part = |id: &str| view.class_name(id).is_some_and(|class| rustudio_core::doc::is_a(class, "BasePart"));
    let valid_part = |id: &str| is_part(id)
        && view.get_property(id, "CanTouch").and_then(|v| v.as_bool()) != Some(false);
    if !is_part(root) { return Err("character root unavailable"); }
    let mut valid = Vec::with_capacity(contacts.len().min(64));
    for c in contacts.iter().take(64) {
        let listener_parent = view.parent(&c.listener);
        if c.part == c.other || !valid_part(&c.part) || !valid_part(&c.other)
            || !received_descendant(view, &c.part, character)
            || view.class_name(&c.listener) != Some("TouchTransmitter")
            || (listener_parent != Some(c.other.as_str()) && listener_parent != Some(c.part.as_str()))
        { continue; }
        let (Ok(a), Ok(b)) = (parse_instance_guid(&c.part), parse_instance_guid(&c.other)) else { continue };
        valid.push((a, b, c.began));
    }
    if valid.is_empty() { return Err("no valid contacts"); }
    let payload = rove_client_core::replication_out::contact_step_batch(&valid)
        .map_err(|_| "contact encoding failed")?;
    Ok((payload, valid.len()))
}

fn received_descendant(view: &rove_client_core::world::WorldView, id: &str, ancestor: &str) -> bool {
    let mut current = id;
    // A corrupt/cyclic tree must not make the transport loop hang.
    for _ in 0..128 {
        let Some(parent) = view.parent(current) else { return false };
        if parent == ancestor { return true; }
        current = parent;
    }
    false
}

/// Use only the received Animator descriptor and the account's current
/// character. A successful encoding/write does not prove server acceptance.
fn encode_character_animation(
    schema: &rove_client_core::schema::Schema,
    view: &rove_client_core::world::WorldView,
    player: &str,
    root: &str,
    update: &crate::live_world::CharacterAnimation,
) -> Result<Vec<u8>, &'static str> {
    let character_value = view.get_property(player, "Character").ok_or("character unavailable")?;
    let character = character_value.get("$ref").and_then(|v| v.as_str()).ok_or("character unavailable")?;
    if view.class_name(player) != Some("Player") || view.class_name(character) != Some("Model")
        || view.class_name(&update.animator) != Some("Animator")
        || !received_descendant(view, root, character)
        || !received_descendant(view, &update.animator, character) {
        return Err("animation target is not the current character");
    }
    let descriptors: Vec<_> = schema.events.iter().filter(|event| {
        event.name == "OnCombinedUpdate" && schema.classes.get(event.class).is_some_and(|class|
            class.name == "Animator" && class.events.contains(&event.id))
    }).collect();
    let [descriptor] = descriptors.as_slice() else { return Err("animation signature unavailable") };
    let types: Vec<u8> = descriptor.arguments.iter().map(|a| a.type_id).collect();
    // Validate the semantic shape, not just the count: an incompatible schema
    // must never turn an ordinary track into an unrelated internal signal.
    if types.len() != 9 || !matches!(types[0], 2 | 8 | 33 | 61) || types[1] != 9
        || !types[2..6].iter().all(|t| matches!(t, 11 | 12))
        || !matches!(types[6], 7 | 10 | 34) || types[7] != 9
        || !matches!(types[8], 10 | 34 | 44) {
        return Err("animation signature incompatible");
    }
    if matches!(types[0], 8 | 33 | 61) && !schema.strings.iter().take(128).any(|p| update.id.starts_with(p)) {
        return Err("animation content prefix unavailable");
    }
    let args = vec![serde_json::json!(update.id), serde_json::json!(update.playing),
        serde_json::json!(update.fade), serde_json::json!(update.weight), serde_json::json!(update.speed),
        serde_json::json!(update.time), serde_json::json!(update.priority), serde_json::json!(update.looped),
        serde_json::json!(update.mask)];
    let signal = rove_client_core::rpc::ReflectedSignal {
        node: update.animator.clone(), name: "OnCombinedUpdate".into(), argument_types: types, arguments: args,
    };
    rove_client_core::rpc::encode_reflected_signal(schema, view, &signal, &Default::default())
        .map_err(|_| "animation signal encoding failed")
}

/// Studio's native Workspace-only Humanoid.ServerEquipTool request. No
/// Backpack item takes this path, and a write is not server acceptance.
fn encode_workspace_tool_equip(
    schema: &rove_client_core::schema::Schema,
    view: &rove_client_core::world::WorldView,
    player: &str, humanoid: &str, tool: &str,
) -> Result<Vec<u8>, &'static str> {
    if view.class_name(player) != Some("Player") || view.class_name(humanoid) != Some("Humanoid")
        || view.class_name(tool) != Some("Tool") { return Err("received player, humanoid or tool unavailable"); }
    let character = view.get_property(player, "Character")
        .and_then(|v| v.get("$ref").and_then(|id| id.as_str()).map(str::to_owned))
        .ok_or("character unavailable")?;
    if view.class_name(&character) != Some("Model") || view.parent(humanoid) != Some(character.as_str()) {
        return Err("humanoid not in local character");
    }
    let mut current = tool;
    let mut in_workspace = false;
    for _ in 0..128 {
        let Some(parent) = view.parent(current) else { break };
        if parent == character { return Err("tool already in local character"); }
        if view.class_name(parent) == Some("Workspace") { in_workspace = true; break; }
        current = parent;
    }
    if !in_workspace { return Err("tool not in Workspace"); }
    let events: Vec<_> = schema.events.iter().filter(|e| e.name == "ServerEquipTool"
        && e.arguments.len() == 1 && e.arguments[0].type_id == 28
        && schema.classes.get(e.class).is_some_and(|c| c.name == "Humanoid" && c.events.contains(&e.id))).collect();
    if events.len() != 1 { return Err("ServerEquipTool signature unavailable or ambiguous"); }
    let signal = rove_client_core::rpc::ReflectedSignal {
        node: humanoid.to_owned(), name: "ServerEquipTool".into(), argument_types: vec![28],
        arguments: vec![serde_json::json!({"$ref":tool})],
    };
    rove_client_core::rpc::encode_reflected_signal(schema, view, &signal, &Default::default())
        .map_err(|_| "ServerEquipTool encoding failed")
}

/// Bounded native input: only server-created targets and the uniquely selected
/// local player, with schema and ancestry rechecked on the session thread.
fn encode_native_interaction(
    schema: &rove_client_core::schema::Schema,
    view: &rove_client_core::world::WorldView,
    player: &str, target: &str, action: &str, coords: &[i32],
) -> Result<Vec<u8>, &'static str> {
    if view.class_name(player) != Some("Player") { return Err("local player unavailable"); }
    let class = view.class_name(target).ok_or("target not received")?;
    let (owner, name, types, arguments, parents) = if action == "DetectorClick" {
        if class != "ClickDetector" || !coords.is_empty() { return Err("invalid detector action"); }
        let mut current = target;
        let mut in_workspace = false;
        for _ in 0..128 {
            let Some(parent) = view.parent(current) else { break };
            if view.class_name(parent) == Some("Workspace") { in_workspace = true; break; }
            current = parent;
        }
        if !in_workspace { return Err("detector not in Workspace"); }
        ("ClickDetector", "MouseActionReplicated", vec![28, 10],
            vec![serde_json::json!({"$ref":player}), serde_json::json!(0)], std::collections::HashMap::new())
    } else if matches!(action, "ToolActivated" | "ToolDeactivated") {
        if class != "Tool" || !coords.is_empty() { return Err("invalid tool action"); }
        // Canonical replication may still show Backpack during a just-sent
        // equip. The server enforces its own current-character ownership.
        let parent = view.parent(target).ok_or("tool parent unavailable")?;
        validate_tool_parent(view, player, target, parent)?;
        ("Tool", if action == "ToolActivated" { "Activated" } else { "Deactivated" },
            Vec::new(), Vec::new(), std::collections::HashMap::new())
    } else {
        if !matches!(class, "TextButton" | "ImageButton" | "GuiButton") { return Err("not a GUI button"); }
        let (count, expected) = match action {
            "MouseButton1Click" => ("MouseButton1ClickConnectionCount", 0),
            "MouseButton1Down" => ("MouseButton1DownConnectionCount", 2),
            "MouseButton1Up" => ("MouseButton1UpConnectionCount", 2),
            "MouseButton2Click" => ("MouseButton2ClickConnectionCount", 0),
            "MouseButton2Down" => ("MouseButton2DownConnectionCount", 2),
            "MouseButton2Up" => ("MouseButton2UpConnectionCount", 2),
            _ => return Err("unknown GUI action"),
        };
        if coords.len() != expected || view.get_property(target, count).and_then(|v| v.as_i64()).unwrap_or(0) <= 0 {
            return Err("GUI listener not received");
        }
        let mut current = target;
        let mut local_gui = false;
        for _ in 0..128 {
            let Some(parent) = view.parent(current) else { break };
            if view.class_name(parent) == Some("PlayerGui") && view.parent(parent) == Some(player) {
                local_gui = true; break;
            }
            current = parent;
        }
        if !local_gui { return Err("button not under local PlayerGui"); }
        let mut parents = std::collections::HashMap::new();
        if class != "GuiButton" { parents.insert(class.to_owned(), "GuiButton".to_owned()); }
        ("GuiButton", action, vec![10; expected], coords.iter().map(|n| serde_json::json!(n)).collect(), parents)
    };
    let matching = schema.events.iter().filter(|event| event.name == name
        && event.arguments.iter().map(|a| a.type_id).eq(types.iter().copied())
        && schema.classes.get(event.class).is_some_and(|c| (c.name == owner || (owner == "GuiButton" && c.name == class)) && c.events.contains(&event.id))).count();
    if matching != 1 { return Err("native interaction signature unavailable or ambiguous"); }
    let signal = rove_client_core::rpc::ReflectedSignal {
        node: target.to_owned(), name: name.to_owned(), argument_types: types, arguments,
    };
    rove_client_core::rpc::encode_reflected_signal(schema, view, &signal, &parents)
        .map_err(|_| "native interaction encoding failed")
}

/// Send only the exact received native prompt event and current local Player.
/// A schema match is not proof of server acceptance or full Studio parity.
fn encode_prompt_action(
    schema: &rove_client_core::schema::Schema,
    view: &rove_client_core::world::WorldView,
    player: &str,
    prompt: &str,
    action: crate::live_world::PromptAction,
) -> Result<Vec<u8>, &'static str> {
    if view.class_name(player) != Some("Player") || view.class_name(prompt) != Some("ProximityPrompt") {
        return Err("prompt or player is not received");
    }
    let mut current = prompt;
    let mut in_workspace = false;
    for _ in 0..128 {
        let Some(parent) = view.parent(current) else { break };
        if view.class_name(parent) == Some("Workspace") { in_workspace = true; break; }
        current = parent;
    }
    if !in_workspace { return Err("prompt is not in Workspace"); }
    use crate::live_world::PromptAction;
    let name = match action {
        PromptAction::HoldBegan => "ButtonHoldBeganActionReplicated",
        PromptAction::HoldEnded => "ButtonHoldEndedActionReplicated",
        PromptAction::Triggered => "TriggeredActionReplicated",
        PromptAction::TriggerEnded => "TriggerEndedActionReplicated",
    };
    let descriptors: Vec<_> = schema.events.iter().filter(|event| {
        event.name == name && event.arguments.len() == 1 && event.arguments[0].type_id == 28
            && schema.classes.get(event.class).is_some_and(|class| class.name == "ProximityPrompt" && class.events.contains(&event.id))
    }).collect();
    if descriptors.len() != 1 { return Err("prompt signature unavailable or ambiguous"); }
    let signal = rove_client_core::rpc::ReflectedSignal {
        node: prompt.to_owned(), name: name.to_owned(), argument_types: vec![28],
        arguments: vec![serde_json::json!({"$ref": player})],
    };
    rove_client_core::rpc::encode_reflected_signal(schema, view, &signal, &Default::default())
        .map_err(|_| "prompt encoding failed")
}

/// Schema metadata only: native GUI and world-interaction descriptors differ
/// between server versions. No event payload or game-provided value is logged.
fn log_native_input_schema(schema: &rove_client_core::schema::Schema) {
    for name in ["GuiButton", "GuiObject", "TextButton", "ImageButton", "Tool", "ClickDetector", "ProximityPrompt", "Player", "Humanoid"] {
        let Some(class) = schema.classes.iter().find(|class| class.name == name) else {
            log::info!("session: native input schema class={name} unavailable");
            continue;
        };
        let events: Vec<_> = class.events.iter().filter_map(|&id| schema.events.get(id))
            .take(64).map(|event| {
                let types: Vec<_> = event.arguments.iter().map(|a| a.type_id.to_string()).collect();
                format!("{}({})", event.name, types.join(","))
            }).collect();
        let properties: Vec<_> = class.properties.iter().copied()
            .chain(class.isr_properties.iter().map(|&id| id as usize))
            .filter_map(|id| schema.properties.get(id))
            .filter(|p| p.name.contains("ConnectionCount") || p.name == "PendingRequestedTool")
            .take(32).map(|p| format!("{}:{}:isr={}", p.name, p.type_id,
                class.isr_properties.contains(&(p.id as u32)))).collect();
        log::info!("session: native input schema class={name} events=[{}] listener-properties=[{}]", events.join(";"), properties.join(";"));
    }
}

/// The worker's canonical view, not the editor's older character, decides
/// whether a locally observed transition still belongs to this player.
fn validate_character_state(view: &rove_client_core::world::WorldView, player: &str, humanoid: &str, root: &str, state: u32) -> Result<(), &'static str> {
    if state > 16 || view.class_name(player) != Some("Player") || view.class_name(humanoid) != Some("Humanoid") {
        return Err("invalid humanoid state target");
    }
    let character = view.get_property(player, "Character")
        .and_then(|v| v.get("$ref").and_then(|v| v.as_str()).map(str::to_owned))
        .ok_or("character unavailable")?;
    if view.class_name(&character) != Some("Model") || view.parent(humanoid) != Some(character.as_str())
        || !view.class_name(root).is_some_and(|c| rustudio_core::doc::is_a(c, "BasePart"))
        || !received_descendant(view, root, &character) {
        return Err("humanoid or root is not the current character");
    }
    // Do not echo a death already received from the authoritative server.
    if state == 15 && view.get_property(humanoid, "Health").and_then(|v| v.as_f64()).is_some_and(|h| h <= 0.0) {
        return Err("server already reported zero health");
    }
    Ok(())
}

/// Classify only the received mode; absent or unknown values remain unknown.
fn received_tool_authority(view: &rove_client_core::world::WorldView, player: &str) -> &'static str {
    let Some(character) = view.get_property(player, "Character")
        .and_then(|v| v.get("$ref").and_then(|id| id.as_str()).map(str::to_owned)) else { return "unknown" };
    let mut current = Some(character.as_str());
    for _ in 0..128 {
        let Some(id) = current else { break };
        if view.class_name(id) == Some("Workspace") {
            let Some(value) = view.get_property(id, "AuthorityMode") else { return "unknown" };
            let number = value.as_i64().or_else(|| value.get("$enum")?.get("value")?.as_i64());
            let name = value.as_str().or_else(|| value.get("$enum")?.get("name")?.as_str());
            return match (number, name) {
                (Some(0), _) | (None, Some("Server")) => "server",
                (Some(1), _) | (None, Some("Automatic")) => "automatic",
                _ => "unknown",
            };
        }
        current = view.parent(id);
    }
    "unknown"
}

fn validate_tool_parent(view: &rove_client_core::world::WorldView, player: &str, tool: &str, parent: &str) -> Result<(), &'static str> {
    if view.class_name(player) != Some("Player") || view.class_name(tool) != Some("Tool") {
        return Err("player or received Tool unavailable");
    }
    let character = view.get_property(player, "Character")
        .and_then(|v| v.get("$ref").and_then(|v| v.as_str()).map(str::to_owned))
        .ok_or("character unavailable")?;
    if view.class_name(&character) != Some("Model") { return Err("character unavailable"); }
    let allowed = |id: &str| id == character ||
        (view.class_name(id) == Some("Backpack") && view.parent(id) == Some(player));
    if !allowed(parent) || !view.parent(tool).is_some_and(allowed) {
        return Err("tool is not in local character or Backpack");
    }
    Ok(())
}

#[cfg(feature = "transport")]
enum RightGripCreatePlan {
    Skip,
    Send { stale: Vec<(String, Vec<u8>)>, payload: Vec<u8> },
}

#[allow(dead_code)]
fn view_node_name(view: &rove_client_core::world::WorldView, id: &str) -> Option<String> {
    if let Some(name) = view.name(id) {
        return Some(name.to_owned());
    }
    view.get_property(id, "Name")
        .and_then(|v| v.as_str().map(str::to_owned))
}

#[allow(dead_code)]
fn view_is_descendant(view: &rove_client_core::world::WorldView, ancestor: &str, id: &str) -> bool {
    let mut cur = Some(id);
    for _ in 0..128 {
        let Some(node) = cur else { return false; };
        if node == ancestor {
            return true;
        }
        cur = view.parent(node);
    }
    false
}

#[allow(dead_code)]
fn guid_scope_matches(guid: &str, expected_scope: u64) -> bool {
    let Ok(expected) = u32::try_from(expected_scope) else { return false; };
    if expected == 0 {
        return false;
    }
    let mut parts = guid.split(':');
    let scope = parts.next().and_then(|s| s.parse::<u32>().ok());
    let index = parts.next().and_then(|s| s.parse::<u32>().ok());
    parts.next().is_none() && scope == Some(expected) && index.is_some_and(|i| i > 0)
}

/// Validates a client-created `RightGrip` against the canonical server world.
/// Returns `Ok(false)` when the server already replicated a `RightGrip` weld
/// holding `handle` on `hand` so the caller skips sending a duplicate.
#[allow(dead_code)]
fn validate_right_grip_create(
    view: &rove_client_core::world::WorldView,
    player: &str,
    scope: u64,
    guid: &str,
    tool: &str,
    hand: &str,
    handle: &str,
) -> Result<bool, &'static str> {
    if !guid_scope_matches(guid, scope) || view.contains(guid) {
        return Err("invalid or colliding RightGrip GUID");
    }
    if view.class_name(player) != Some("Player") || view.class_name(tool) != Some("Tool") {
        return Err("player or received Tool unavailable");
    }
    let character = view.get_property(player, "Character")
        .and_then(|v| v.get("$ref").and_then(|v| v.as_str()).map(str::to_owned))
        .ok_or("character unavailable")?;
    if view.class_name(&character) != Some("Model") {
        return Err("character unavailable");
    }
    // Note: when client equips a tool from Backpack, `ToolParent` was just
    // sent on the same frame and the server has not echoed it back into `view`
    // yet, so `tool` may still reside in Backpack or already be in Character.
    let tool_owned = view.parent(tool).is_some_and(|p| {
        p == character || (view.class_name(p) == Some("Backpack") && view.parent(p) == Some(player))
    });
    if !tool_owned {
        return Err("tool is not in local character or Backpack");
    }
    if view.parent(hand) != Some(character.as_str())
        || !view.class_name(hand).is_some_and(|c| rustudio_core::doc::is_a(c, "BasePart"))
    {
        return Err("hand is not a local character limb");
    }
    if view.parent(handle) != Some(tool)
        || view_node_name(view, handle).as_deref() != Some("Handle")
        || !view.class_name(handle).is_some_and(|c| rustudio_core::doc::is_a(c, "BasePart"))
    {
        return Err("handle is not a received Tool Handle");
    }
    let server_has_grip = view.children_of(hand).iter().any(|child| {
        rustudio_core::doc::is_a(child.class_name(), "Weld")
            && view_node_name(view, child.id()).as_deref() == Some("RightGrip")
            && view.get_property(child.id(), "Part1")
                .and_then(|v| v.get("$ref").and_then(|r| r.as_str()).map(str::to_owned))
                .as_deref() == Some(handle)
    });
    if server_has_grip {
        return Ok(false);
    }
    Ok(true)
}

#[allow(dead_code)]
fn validate_right_grip_change(
    view: &rove_client_core::world::WorldView,
    player: &str,
    active: &ActiveRightGrip,
    property: &str,
    value: &serde_json::Value,
) -> Result<(), &'static str> {
    let character = view.get_property(player, "Character")
        .and_then(|v| v.get("$ref").and_then(|v| v.as_str()).map(str::to_owned))
        .ok_or("character unavailable")?;
    if view.class_name(&character) != Some("Model") {
        return Err("character unavailable");
    }
    match property {
        "C0" | "C1" => {
            if value.get("$cframe").is_none() {
                return Err("RightGrip C0/C1 requires a CFrame");
            }
        }
        "Enabled" => {
            if !value.is_boolean() {
                return Err("RightGrip Enabled requires a bool");
            }
        }
        "Part0" | "Part1" => {
            if !value.is_null() {
                let target = value.get("$ref").and_then(|v| v.as_str())
                    .ok_or("RightGrip endpoint requires a $ref")?;
                if !view.class_name(target).is_some_and(|c| rustudio_core::doc::is_a(c, "BasePart")) {
                    return Err("RightGrip endpoint is not a BasePart");
                }
                if !view_is_descendant(view, &character, target)
                    && !view_is_descendant(view, &active.tool_id, target)
                {
                    return Err("RightGrip endpoint is outside local character and tool");
                }
            }
        }
        _ => return Err("unsupported RightGrip property"),
    }
    Ok(())
}

#[allow(dead_code)]
struct MenuResetPayloads {
    primary: Vec<u8>,
    dead_state: Option<(String, Vec<u8>, Option<u32>)>,
    kind: &'static str,
}

#[allow(dead_code)]
fn encode_menu_reset(
    schema: Option<&rove_client_core::schema::Schema>,
    view: &rove_client_core::world::WorldView,
    versions: &rove_client_core::client_properties::ClientPropertyVersions,
    player: &str,
    character: &str,
) -> Result<MenuResetPayloads, &'static str> {
    if view.class_name(player) != Some("Player") || view.class_name(character) != Some("Model") {
        return Err("player or character unavailable");
    }
    let current = view.get_property(player, "Character");
    if current.as_ref().and_then(|v| v.get("$ref")).and_then(|v| v.as_str()) != Some(character) {
        return Err("character changed before reset");
    }
    // Live Roblox servers reset an alive character via Humanoid's native
    // reflected events (`ServerResetCharacter`, or `ServerBreakJoints`) paired
    // with `Humanoid.NetworkHumanoidState = 15` (Dead). The legacy `ID_DATA`
    // item 8 `request_character` opcode is ignored while a character is alive.
    let humanoid = view
        .children_of(character)
        .into_iter()
        .find(|node| view.class_name(node.id()) == Some("Humanoid"))
        .map(|node| node.id().to_owned());
    if let (Some(schema), Some(humanoid)) = (schema, humanoid) {
        let dead_state = {
            let version = versions.pending(&humanoid, "NetworkHumanoidState");
            rove_client_core::client_properties::encode_change(
                schema,
                view,
                &humanoid,
                "NetworkHumanoidState",
                &serde_json::json!(15u32),
                version,
            )
            .ok()
            .map(|payload| (humanoid.clone(), payload, version))
        };
        for event_name in ["ServerResetCharacter", "ServerBreakJoints"] {
            let matching = schema
                .events
                .iter()
                .filter(|e| {
                    e.name == event_name
                        && e.arguments.is_empty()
                        && schema
                            .classes
                            .get(e.class)
                            .is_some_and(|c| c.name == "Humanoid" && c.events.contains(&e.id))
                })
                .count();
            if matching == 1 {
                let signal = rove_client_core::rpc::ReflectedSignal {
                    node: humanoid.clone(),
                    name: event_name.into(),
                    argument_types: Vec::new(),
                    arguments: Vec::new(),
                };
                if let Ok(primary) = rove_client_core::rpc::encode_reflected_signal(
                    schema,
                    view,
                    &signal,
                    &Default::default(),
                ) {
                    return Ok(MenuResetPayloads {
                        primary,
                        dead_state,
                        kind: event_name,
                    });
                }
            }
        }
        if let Some((hum_id, payload, version)) = dead_state {
            return Ok(MenuResetPayloads {
                primary: payload,
                dead_state: Some((hum_id, Vec::new(), version)),
                kind: "NetworkHumanoidState(Dead)",
            });
        }
    }
    let guid = parse_instance_guid(player).map_err(|_| "invalid local player reference")?;
    let primary = rove_client_core::replication_out::request_character(guid)
        .map_err(|_| "character request encoding failed")?;
    Ok(MenuResetPayloads {
        primary,
        dead_state: None,
        kind: "request_character",
    })
}

/// `"scope:index"` as the wire's two-number instance key.
///
/// The stream names instances this way and `replication_out` wants the pair;
/// scope 0 is not a real scope and the encoder refuses it, so it is refused
/// here too rather than at the encoder, where the reason is less clear.
fn parse_instance_guid(id: &str) -> Result<(u32, u32), ()> {
    let (scope, index) = id.split_once(':').ok_or(())?;
    let scope: u32 = scope.parse().map_err(|_| ())?;
    let index: u32 = index.parse().map_err(|_| ())?;
    if scope == 0 {
        return Err(());
    }
    Ok((scope, index))
}

/// A minimal journal observation for a single ordered remote event.
fn rpc_record(sequence: u64, events: Vec<serde_json::Value>) -> rove_client_core::session::SessionRecord {
    rove_client_core::session::SessionRecord {
        packet_kind: 131,
        world_sequence: sequence,
        world_delta: serde_json::json!({}).into(),
        events,
        pings: Vec::new(),
        tags: Vec::new(),
        regions: Vec::new(),
        metadata: Vec::new(),
        property_changes: Vec::new(),
    }
}

/// Internal handover marker; never originated by an untrusted wire action.
fn rpc_result_action(result: rove_client_core::rpc::RemoteResult) -> serde_json::Value {
    serde_json::json!({"kind":"live_invoke_result", "request_id":result.request_id,
        "ok":result.ok, "values":result.values, "error":result.error})
}

/// The world before the first packet: no nodes, sequence zero.
///
/// The globals receipt is the only one that has no world before it, and the
/// normaliser needs *a* view to check its base sequence against. rove's own
/// session builds the same empty store internally (`session.rs`, `empty_world`),
/// so this is the same starting point, not a second opinion about one.
fn empty_world_view() -> rove_client_core::world::WorldView {
    rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
        "version": 1,
        "sequence": 0,
        "nodes": []
    }))
    .expect("the built-in empty world snapshot is valid")
    .view()
}

#[cfg(test)]
mod worker_timing_tests {

    #[test]
    fn application_close_parses_numeric_reason_only() {
        let mut payload = vec![1, 8];
        payload.extend(12u32.to_be_bytes());
        payload.extend(34u32.to_be_bytes());
        payload.extend(b"private peer reason");
        assert_eq!(super::parse_application_close(&payload, 4), Some((4, 12, 34)));
        for end in 0..10 {
            assert!(super::parse_application_close(&payload[..end], 4).is_none());
        }
        assert!(super::parse_application_close(&[2, 8, 0, 0, 0, 0, 0, 0, 0, 0], 4).is_none());
    }
    use super::WorkerTiming;
    use super::{Session, TransportMode, BYTECODE_RANGE_CAPABILITY};
    use std::time::Duration;

    #[test]
    fn committed_ack_queues_newer_pending_receipt_without_another_packet() {
        use rove_client_core::schema::{ClassDesc, PropertyDesc, Schema};
        let schema = Schema {
            version: 3, flags: 0, enums: vec![],
            classes: vec![ClassDesc { id: 0, name: "Part".into(), properties: vec![0],
                events: vec![], isr_properties: vec![], unknown_u16: 0 }],
            properties: vec![PropertyDesc { id: 0, class: 0, name: "CFrame".into(),
                type_id: 27, enum_id: None, lr_type: None }],
            events: vec![], strings: vec![], names: vec![], lr_types: vec![],
            parent_property_id: 1, decoded_bytes: 0,
        };
        let mut session = super::Session::new();
        session.core = rove_client_core::session::SessionCore::with_schema(schema, 32, 65536).unwrap();
        session.core.ingest(&[129, 0, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        session.core.ingest(&[131, 2, 1, 7, 0, 0, 0, 0, 0, 255, 255, 0, 0]).unwrap();
        let change = serde_json::json!({"id":"1:7", "property_index":0, "reset_version":false});
        session.acknowledge_properties(std::slice::from_ref(&change));
        assert_eq!(session.outbound.len(), 1);
        session.outbound.clear(); // The first batch was handed to the transport.
        session.acknowledge_properties(&[change]);
        assert!(session.outbound.is_empty()); // A write is still in flight.
        session.property_ack_written(true);
        assert_eq!(session.outbound.len(), 1); // No new inbound packet required.
        assert_eq!(session.outbound[0].payload(),
            rove_client_core::replication_out::cframe_ack((1, 7), 0, Some(2), 0).unwrap());
        session.outbound.clear();
        session.property_ack_written(false);
        assert!(session.outbound.is_empty()); // Ambiguous writes are never retried.
    }

    #[test]
    fn raw_attribute_blobs_are_converted_to_normalized_keys() {
        use super::inject_raw_attribute_blobs;
        // One attribute: name "a" (UTF-8 text "hey"), as the journal carries
        // byte properties: a `$bytes_hex` object.
        let blob = serde_json::json!({"$bytes_hex":"0100000001000000610203000000686579"});
        let mut actions = vec![
            serde_json::json!({"kind":"create","id":"1:10","node":{"class_name":"Workspace","id":"1:10",
                "properties":{"AttributesReplicate":blob.clone()}}}),
            serde_json::json!({"kind":"set","id":"1:11","fields":{"AttributesReplicate":blob.clone()}}),
            serde_json::json!({"kind":"create","id":"1:12","node":{"class_name":"Folder","id":"1:12",
                "attributes_known":true,"attributes":{}}}),
        ];
        inject_raw_attribute_blobs(&mut actions);
        let node = actions[0].get("node").expect("node");
        assert_eq!(node.get("attributes_known"), Some(&serde_json::json!(true)));
        assert_eq!(node.pointer("/attributes/a"), Some(&serde_json::json!("hey")));
        assert_eq!(actions[1].pointer("/attribute_snapshot/attributes_known"), Some(&serde_json::json!(true)));
        assert_eq!(actions[1].pointer("/attribute_snapshot/attributes/a"), Some(&serde_json::json!("hey")));
        // A record the normaliser already completed is left alone.
        assert!(actions[2].get("attribute_snapshot").is_none());
        assert_eq!(actions[2].pointer("/node/attributes_known"), Some(&serde_json::json!(true)));
        assert_eq!(actions[2].pointer("/node/attributes"), Some(&serde_json::json!({})));
    }

    #[test]
    fn observed_character_contacts_validate_current_player_and_listener() {
        use super::encode_character_contacts;
        use crate::live_world::ContactTransition;
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version": 1, "sequence": 0, "nodes": [
                {"id":"1:1", "class_name":"Player", "name":"Me", "parent":null, "properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2", "class_name":"Model", "name":"Current", "parent":null, "properties":{}},
                {"id":"1:3", "class_name":"Part", "name":"Root", "parent":"1:2", "properties":{}},
                {"id":"1:4", "class_name":"Part", "name":"Coin", "parent":null, "properties":{}},
                {"id":"1:5", "class_name":"TouchTransmitter", "name":"TouchInterest", "parent":"1:4", "properties":{}},
                {"id":"1:6", "class_name":"Part", "name":"Other", "parent":null, "properties":{"CanTouch":false}},
                {"id":"1:7", "class_name":"TouchTransmitter", "name":"TouchInterest", "parent":"1:6", "properties":{}},
                {"id":"1:8", "class_name":"TouchTransmitter", "name":"TouchInterest", "parent":"1:3", "properties":{}},
                {"id":"1:9", "class_name":"Part", "name":"Target", "parent":null, "properties":{}}
            ]
        })).unwrap();
        let view = store.view();
        let contact = |part: &str, other: &str, listener: &str, began| ContactTransition {
            part: part.into(), other: other.into(), listener: listener.into(), began,
        };
        let begin = contact("1:3", "1:4", "1:5", true);
        let end = contact("1:3", "1:4", "1:5", false);
        let (payload, count) = encode_character_contacts(&view, "1:1", "1:3", &[begin.clone(), end]).unwrap();
        assert_eq!(count, 2);
        assert_eq!(payload, rove_client_core::replication_out::contact_step_batch(&[((1,3), (1,4), true), ((1,3), (1,4), false)]).unwrap());
        let (weapon_payload, weapon_count) = encode_character_contacts(&view, "1:1", "1:3", &[contact("1:3", "1:9", "1:8", true)]).unwrap();
        assert_eq!(weapon_count, 1);
        assert_eq!(weapon_payload, rove_client_core::replication_out::contact_step_batch(&[((1,3), (1,9), true)]).unwrap());
        assert!(encode_character_contacts(&view, "1:1", "1:4", &[begin]).is_err(), "stale root");
        assert!(encode_character_contacts(&view, "1:1", "1:3", &[contact("1:4", "1:3", "1:5", true)]).is_err(), "not local character");
        assert!(encode_character_contacts(&view, "1:1", "1:3", &[contact("1:3", "1:4", "1:7", true)]).is_err(), "wrong listener parent");
        assert!(encode_character_contacts(&view, "1:1", "1:3", &[contact("1:3", "1:6", "1:7", true)]).is_err(), "CanTouch false");
    }

    #[test]
    fn native_interactions_validate_listeners_targets_and_signatures() {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, Schema};
        use super::encode_native_interaction;
        let mut schema = Schema { version: 3, flags: 0, enums: vec![], properties: vec![],
            classes: vec![
                ClassDesc { id:0, name:"GuiButton".into(), properties:vec![], events:vec![0], isr_properties:vec![], unknown_u16:0 },
                ClassDesc { id:1, name:"ClickDetector".into(), properties:vec![], events:vec![1], isr_properties:vec![], unknown_u16:0 }],
            events: vec![
                EventDesc { id:0, class:0, name:"MouseButton1Click".into(), arguments:vec![] },
                EventDesc { id:1, class:1, name:"MouseActionReplicated".into(), arguments:vec![EventArgument { type_id:28, enum_id:0 }, EventArgument { type_id:10, enum_id:0 }] }],
            strings:vec![], names:vec![], lr_types:vec![], parent_property_id:0, decoded_bytes:0 };
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Player","parent":null,"properties":{}},
            {"id":"1:2","class_name":"PlayerGui","parent":"1:1","properties":{}},
            {"id":"1:3","class_name":"TextButton","parent":"1:2","properties":{"MouseButton1ClickConnectionCount":1}},
            {"id":"1:4","class_name":"TextButton","parent":"1:2","properties":{}},
            {"id":"1:5","class_name":"Workspace","parent":null,"properties":{}},
            {"id":"1:6","class_name":"Part","parent":"1:5","properties":{}},
            {"id":"1:7","class_name":"ClickDetector","parent":"1:6","properties":{}},
            {"id":"1:8","class_name":"Player","parent":null,"properties":{}}
        ]})).unwrap();
        let view = store.view();
        assert_eq!(encode_native_interaction(&schema,&view,"1:1","1:3","MouseButton1Click",&[]).unwrap(),
            vec![131,7,1,3,0,0,0,0,0,0]);
        // Some schema versions may attach the inherited descriptor directly
        // to the concrete button class instead of listing abstract GuiButton.
        schema.classes[0].name = "TextButton".into();
        assert_eq!(encode_native_interaction(&schema,&view,"1:1","1:3","MouseButton1Click",&[]).unwrap(),
            vec![131,7,1,3,0,0,0,0,0,0]);
        schema.classes[0].name = "GuiButton".into();
        assert!(encode_native_interaction(&schema,&view,"1:1","1:4","MouseButton1Click",&[]).is_err());
        assert!(encode_native_interaction(&schema,&view,"1:8","1:3","MouseButton1Click",&[]).is_err());
        assert!(encode_native_interaction(&schema,&view,"1:1","1:3","MouseButton1Click",&[1]).is_err());
        assert_eq!(encode_native_interaction(&schema,&view,"1:1","1:7","DetectorClick",&[]).unwrap(),
            vec![131,7,1,7,0,0,0,1,0,1,1,0,0,0,0,0]);
        schema.events[1].arguments[1].type_id = 11;
        assert!(encode_native_interaction(&schema,&view,"1:1","1:7","DetectorClick",&[]).is_err());
    }

    #[test]
    fn tool_activation_uses_owned_tool_and_received_descriptor() {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, Schema};
        let mut schema = Schema { version: 3, flags: 0, enums: vec![], properties: vec![],
            classes: vec![ClassDesc { id: 0, name: "Tool".into(), properties: vec![], events: vec![0, 1], isr_properties: vec![], unknown_u16: 0 }],
            events: vec![EventDesc { id: 0, class: 0, name: "Activated".into(), arguments: vec![] },
                EventDesc { id: 1, class: 0, name: "Deactivated".into(), arguments: vec![] }],
            strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Player","parent":null,"properties":{"Character":{"$ref":"1:2"}}},
            {"id":"1:2","class_name":"Model","parent":null,"properties":{}},
            {"id":"1:3","class_name":"Backpack","parent":"1:1","properties":{}},
            {"id":"1:4","class_name":"Tool","parent":"1:2","properties":{}},
            {"id":"1:5","class_name":"Tool","parent":"1:3","properties":{}},
            {"id":"1:6","class_name":"Model","parent":null,"properties":{}},
            {"id":"1:7","class_name":"Tool","parent":"1:6","properties":{}}
        ]})).unwrap();
        let view = store.view();
        assert_eq!(super::encode_native_interaction(&schema, &view, "1:1", "1:4", "ToolActivated", &[]).unwrap(),
            vec![131,7,1,4,0,0,0,0,0,0]);
        assert_eq!(super::encode_native_interaction(&schema, &view, "1:1", "1:5", "ToolDeactivated", &[]).unwrap(),
            vec![131,7,1,5,0,0,0,1,0,0]);
        assert!(super::encode_native_interaction(&schema, &view, "1:1", "1:7", "ToolActivated", &[]).is_err());
        assert!(super::encode_native_interaction(&schema, &view, "1:1", "1:4", "ToolActivated", &[1]).is_err());
        schema.events[0].arguments.push(EventArgument { type_id: 10, enum_id: 0 });
        assert!(super::encode_native_interaction(&schema, &view, "1:1", "1:4", "ToolActivated", &[]).is_err());
    }

    #[test]
    fn workspace_tool_equip_uses_received_native_descriptor() {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, Schema};
        let mut schema = Schema { version:3, flags:0, enums:vec![], properties:vec![],
            classes:vec![ClassDesc { id:0, name:"Humanoid".into(), properties:vec![], events:vec![0], isr_properties:vec![], unknown_u16:0 }],
            events:vec![EventDesc { id:0, class:0, name:"ServerEquipTool".into(), arguments:vec![EventArgument { type_id:28, enum_id:0 }] }],
            strings:vec![], names:vec![], lr_types:vec![], parent_property_id:0, decoded_bytes:0 };
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Player","parent":null,"properties":{"Character":{"$ref":"1:2"}}},
            {"id":"1:2","class_name":"Model","parent":null,"properties":{}},
            {"id":"1:3","class_name":"Humanoid","parent":"1:2","properties":{}},
            {"id":"1:4","class_name":"Workspace","parent":null,"properties":{}},
            {"id":"1:5","class_name":"Tool","parent":"1:4","properties":{}},
            {"id":"1:6","class_name":"Backpack","parent":"1:1","properties":{}},
            {"id":"1:7","class_name":"Tool","parent":"1:6","properties":{}},
            {"id":"1:8","class_name":"Humanoid","parent":null,"properties":{}}
        ]})).unwrap();
        let view = store.view();
        assert_eq!(super::encode_workspace_tool_equip(&schema, &view, "1:1", "1:3", "1:5").unwrap(),
            vec![131,7,1,3,0,0,0,0,0,1,5,0,0,0,0]);
        assert!(super::encode_workspace_tool_equip(&schema, &view, "1:1", "1:3", "1:7").is_err());
        assert!(super::encode_workspace_tool_equip(&schema, &view, "1:1", "1:8", "1:5").is_err());
        schema.events[0].arguments[0].type_id = 10;
        assert!(super::encode_workspace_tool_equip(&schema, &view, "1:1", "1:3", "1:5").is_err());
    }

    #[test]
    fn prompt_action_requires_received_target_and_matching_schema() {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, Schema};
        use super::encode_prompt_action;
        use crate::live_world::PromptAction;
        let mut schema = Schema { version: 3, flags: 0, enums: vec![], properties: vec![],
            classes: vec![ClassDesc { id: 0, name: "ProximityPrompt".into(), properties: vec![], events: vec![0], isr_properties: vec![], unknown_u16: 0 }],
            events: vec![EventDesc { id: 0, class: 0, name: "TriggeredActionReplicated".into(),
                arguments: vec![EventArgument { type_id: 28, enum_id: 0 }] }],
            strings: vec![], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version":1, "sequence":0, "nodes":[
                {"id":"1:1","class_name":"Player","parent":null,"properties":{}},
                {"id":"1:2","class_name":"Workspace","parent":null,"properties":{}},
                {"id":"1:3","class_name":"Part","parent":"1:2","properties":{}},
                {"id":"1:4","class_name":"ProximityPrompt","parent":"1:3","properties":{}},
                {"id":"1:5","class_name":"ProximityPrompt","parent":null,"properties":{}}
            ]})).unwrap();
        let view = store.view();
        assert_eq!(encode_prompt_action(&schema, &view, "1:1", "1:4", PromptAction::Triggered).unwrap(),
            vec![131,7,1,4,0,0,0,0,0,1,1,0,0,0,0]);
        assert!(encode_prompt_action(&schema, &view, "1:1", "1:5", PromptAction::Triggered).is_err());
        assert!(encode_prompt_action(&schema, &view, "1:3", "1:4", PromptAction::Triggered).is_err());
        assert!(encode_prompt_action(&schema, &view, "1:1", "1:4", PromptAction::HoldBegan).is_err());
        schema.events[0].arguments[0].type_id = 10;
        assert!(encode_prompt_action(&schema, &view, "1:1", "1:4", PromptAction::Triggered).is_err());
    }

    #[test]
    fn character_animation_uses_received_signature_and_rejects_stale_targets() {
        use rove_client_core::schema::{ClassDesc, EventArgument, EventDesc, Schema};
        let types = [8, 9, 11, 11, 11, 11, 7, 9, 10];
        let mut schema = Schema { version: 3, flags: 0, enums: vec![], properties: vec![],
            classes: vec![ClassDesc { id: 0, name: "Animator".into(), properties: vec![], events: vec![0], isr_properties: vec![], unknown_u16: 0 }],
            events: vec![EventDesc { id: 0, class: 0, name: "OnCombinedUpdate".into(),
                arguments: types.iter().map(|&type_id| EventArgument { type_id, enum_id: 0 }).collect() }],
            strings: vec![String::new()], names: vec![], lr_types: vec![], parent_property_id: 0, decoded_bytes: 0 };
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version": 1, "sequence": 0, "nodes": [
                {"id":"1:1", "class_name":"Player", "parent":null, "properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2", "class_name":"Model", "parent":null, "properties":{}},
                {"id":"1:3", "class_name":"Part", "parent":"1:2", "properties":{}},
                {"id":"1:4", "class_name":"Animator", "parent":"1:2", "properties":{}},
                {"id":"1:5", "class_name":"Animator", "parent":null, "properties":{}}
            ]
        })).unwrap();
        let view = store.view();
        let mut update = crate::live_world::CharacterAnimation { animator:"1:4".into(), id:"rbxassetid://123".into(), playing:true,
            fade:0.2, weight:1.0, speed:1.0, time:0.0, priority:2, looped:true, mask:81 };
        let packet = super::encode_character_animation(&schema, &view, "1:1", "1:3", &update).unwrap();
        let decoded = rove_client_core::replication::ReplicationDecoder::new(schema.clone()).packet(&packet).unwrap();
        let args = decoded.events[0]["arguments"].as_array().unwrap();
        assert_eq!(args[0], "rbxassetid://123");
        assert_eq!(args[1], true);
        assert_eq!(args[6], 2);
        assert_eq!(args[8], 81);
        schema.events[0].arguments[0].type_id = 61;
        let content_packet = super::encode_character_animation(&schema, &view, "1:1", "1:3", &update).unwrap();
        let decoded = rove_client_core::replication::ReplicationDecoder::new(schema.clone()).packet(&content_packet).unwrap();
        assert_eq!(decoded.events[0]["arguments"][0], "rbxassetid://123");
        update.animator = "1:5".into();
        assert!(super::encode_character_animation(&schema, &view, "1:1", "1:3", &update).is_err());
        update.animator = "1:4".into();
        assert!(super::encode_character_animation(&schema, &view, "1:1", "1:5", &update).is_err());
        schema.events[0].arguments[1].type_id = 10;
        assert!(super::encode_character_animation(&schema, &view, "1:1", "1:3", &update).is_err());
    }

    #[test]
    fn tool_parent_accepts_only_current_local_inventory() {
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version": 1, "sequence": 0, "nodes": [
                {"id":"1:1", "class_name":"Player", "parent":null, "properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2", "class_name":"Model", "parent":null, "properties":{}},
                {"id":"1:3", "class_name":"Backpack", "parent":"1:1", "properties":{}},
                {"id":"1:4", "class_name":"Tool", "parent":"1:3", "properties":{}},
                {"id":"1:5", "class_name":"Player", "parent":null, "properties":{}},
                {"id":"1:6", "class_name":"Backpack", "parent":"1:5", "properties":{}},
                {"id":"1:7", "class_name":"Tool", "parent":"1:6", "properties":{}},
                {"id":"1:8", "class_name":"Part", "parent":"1:3", "properties":{}},
                {"id":"1:9", "class_name":"Model", "parent":null, "properties":{}},
                {"id":"1:10", "class_name":"Tool", "parent":"1:2", "properties":{}}
            ]
        })).unwrap();
        let view = store.view();
        assert!(super::validate_tool_parent(&view, "1:1", "1:4", "1:2").is_ok());
        assert!(super::validate_tool_parent(&view, "1:1", "1:10", "1:3").is_ok());
        assert!(super::validate_tool_parent(&view, "1:1", "1:7", "1:2").is_err());
        assert!(super::validate_tool_parent(&view, "1:1", "1:4", "1:6").is_err());
        assert!(super::validate_tool_parent(&view, "1:1", "1:4", "1:9").is_err());
        assert!(super::validate_tool_parent(&view, "1:1", "1:8", "1:2").is_err());
    }

    #[test]
    fn tool_authority_diagnostics_only_use_received_workspace_mode() {
        fn check(mode: Option<serde_json::Value>, expected: &str) {
            let mut properties = serde_json::Map::new();
            if let Some(mode) = mode { properties.insert("AuthorityMode".into(), mode); }
            let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":[
                {"id":"1:1","class_name":"Player","parent":null,"properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2","class_name":"Model","parent":"1:3","properties":{}},
                {"id":"1:3","class_name":"Workspace","parent":null,"properties":properties}
            ]})).unwrap();
            assert_eq!(super::received_tool_authority(&store.view(), "1:1"), expected);
        }
        check(None, "unknown");
        check(Some(serde_json::json!(0)), "server");
        check(Some(serde_json::json!({"$enum":{"value":1,"name":"Automatic"}})), "automatic");
        check(Some(serde_json::json!(17)), "unknown");
    }

    #[test]
    fn character_state_targets_only_current_character_and_does_not_echo_server_death() {
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Player","parent":null,"properties":{"Character":{"$ref":"1:2"}}},
            {"id":"1:2","class_name":"Model","parent":null,"properties":{}},
            {"id":"1:3","class_name":"Humanoid","parent":"1:2","properties":{"Health":100}},
            {"id":"1:4","class_name":"Part","parent":"1:2","properties":{}},
            {"id":"1:5","class_name":"Model","parent":null,"properties":{}},
            {"id":"1:6","class_name":"Humanoid","parent":"1:5","properties":{}},
            {"id":"1:7","class_name":"Humanoid","parent":"1:2","properties":{"Health":0}}
        ]})).unwrap();
        let view = store.view();
        assert!(super::validate_character_state(&view, "1:1", "1:3", "1:4", 15).is_ok());
        assert!(super::validate_character_state(&view, "1:1", "1:6", "1:4", 15).is_err());
        assert!(super::validate_character_state(&view, "1:1", "1:3", "1:5", 15).is_err());
        assert!(super::validate_character_state(&view, "1:1", "1:7", "1:4", 15).is_err());
        assert!(super::validate_character_state(&view, "1:1", "1:3", "1:4", 99).is_err());
    }

    #[test]
    fn menu_reset_only_encodes_the_current_character() {
        use super::encode_menu_reset;
        let versions = rove_client_core::client_properties::ClientPropertyVersions::default();
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version": 1, "sequence": 0, "nodes": [
                {"id":"1:1", "class_name":"Player", "name":"Me", "parent":null,
                    "properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2", "class_name":"Model", "name":"Current", "parent":null, "properties":{}},
                {"id":"1:3", "class_name":"Model", "name":"Old", "parent":null, "properties":{}}
            ]
        })).unwrap();
        let view = store.view();
        let fallback = encode_menu_reset(None, &view, &versions, "1:1", "1:2").unwrap();
        assert_eq!(fallback.primary,
            rove_client_core::replication_out::request_character((1, 1)).unwrap());
        assert_eq!(fallback.kind, "request_character");
        assert!(fallback.dead_state.is_none());
        assert!(encode_menu_reset(None, &view, &versions, "1:1", "1:3").is_err());
        assert!(encode_menu_reset(None, &view, &versions, "1:2", "1:2").is_err());
        assert!(encode_menu_reset(None, &view, &versions, "1:1", "1:99").is_err());
    }

    #[test]
    fn menu_reset_prefers_humanoid_server_reset_and_dead_state() {
        use super::encode_menu_reset;
        use rove_client_core::schema::{ClassDesc, EventDesc, PropertyDesc, Schema};
        let versions = rove_client_core::client_properties::ClientPropertyVersions::default();
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version": 1, "sequence": 0, "nodes": [
                {"id":"1:1", "class_name":"Player", "name":"Me", "parent":null,
                    "properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2", "class_name":"Model", "name":"Current", "parent":null, "properties":{}},
                {"id":"1:4", "class_name":"Humanoid", "name":"Humanoid", "parent":"1:2", "properties":{}}
            ]
        })).unwrap();
        let schema = Schema {
            version: 3,
            flags: 0,
            enums: Vec::new(),
            classes: vec![ClassDesc {
                id: 0,
                name: "Humanoid".into(),
                properties: vec![0],
                events: vec![0],
                isr_properties: Vec::new(),
                unknown_u16: 0,
            }],
            properties: vec![PropertyDesc {
                id: 0,
                class: 0,
                name: "NetworkHumanoidState".into(),
                type_id: 7,
                enum_id: None,
                lr_type: None,
            }],
            events: vec![EventDesc {
                id: 0,
                class: 0,
                name: "ServerResetCharacter".into(),
                arguments: Vec::new(),
            }],
            strings: Vec::new(),
            names: Vec::new(),
            lr_types: Vec::new(),
            parent_property_id: 1,
            decoded_bytes: 0,
        };
        let view = store.view();
        let reset = encode_menu_reset(Some(&schema), &view, &versions, "1:1", "1:2").unwrap();
        assert_eq!(reset.kind, "ServerResetCharacter");
        assert_eq!(&reset.primary[..2], &[0x83, 0x07]);
        let (hum_id, dead_payload, _) = reset.dead_state.expect("dead state payload expected");
        assert_eq!(hum_id, "1:4");
        assert_eq!(&dead_payload[..2], &[0x83, 0x03]);
    }

    #[test]
    fn unsampled_ingests_keep_wall_totals_without_claiming_cpu() {
        let mut timing = WorkerTiming::new();
        timing.decode(Duration::from_millis(4), None);
        timing.decode(Duration::from_millis(9), None);
        assert_eq!(timing.packets, 2);
        assert_eq!(timing.decode, Duration::from_millis(13));
        assert_eq!(timing.decode_max, Duration::from_millis(9));
        assert_eq!(timing.sampled_decode_count, 0);
    }

    #[cfg(feature = "transport")]
    #[test]
    fn reliable_reader_backlog_and_age_are_recorded() {
        let mut timing = WorkerTiming::new();
        let now = std::time::Instant::now();
        timing.reliable_received(now, 7);
        timing.reliable_received(now, 2);
        assert_eq!(timing.reliable_count, 2);
        assert_eq!(timing.reliable_backlog_max, 7);
        assert!(timing.reliable_age >= timing.reliable_age_max);
    }

    #[test]
    fn right_grip_validation_and_pruning_enforce_ownership_and_dedup() {
        use super::{
            validate_right_grip_change, validate_right_grip_create, ActiveRightGrip, Session,
        };
        let store = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version": 1, "sequence": 0, "nodes": [
                {"id":"1:1", "class_name":"Player", "name":"Me", "parent":null, "properties":{"Character":{"$ref":"1:2"}}},
                {"id":"1:2", "class_name":"Model", "name":"Char", "parent":null, "properties":{}},
                {"id":"1:3", "class_name":"Part", "name":"Right Arm", "parent":"1:2", "properties":{}},
                {"id":"1:4", "class_name":"Backpack", "name":"Backpack", "parent":"1:1", "properties":{}},
                {"id":"1:5", "class_name":"Tool", "name":"Gun", "parent":"1:4", "properties":{}},
                {"id":"1:6", "class_name":"Part", "name":"Handle", "parent":"1:5", "properties":{}},
                {"id":"1:7", "class_name":"Part", "name":"OtherPart", "parent":null, "properties":{}},
                {"id":"1:8", "class_name":"Tool", "name":"ForeignTool", "parent":null, "properties":{}},
                {"id":"1:9", "class_name":"Part", "name":"Handle", "parent":"1:8", "properties":{}}
            ]
        })).unwrap();
        let view = store.view();

        // Pre-echo: Tool is still in Backpack in canonical server view.
        assert_eq!(validate_right_grip_create(&view, "1:1", 7, "7:1", "1:5", "1:3", "1:6"), Ok(true));
        // Wrong scope or colliding GUID rejected.
        assert!(validate_right_grip_create(&view, "1:1", 7, "8:1", "1:5", "1:3", "1:6").is_err());
        assert!(validate_right_grip_create(&view, "1:1", 7, "1:3", "1:5", "1:3", "1:6").is_err());
        // Foreign tool rejected.
        assert!(validate_right_grip_create(&view, "1:1", 7, "7:1", "1:8", "1:3", "1:9").is_err());

        let active = ActiveRightGrip {
            tool_id: "1:5".into(),
            hand_id: "1:3".into(),
            handle_id: "1:6".into(),
        };
        let cf = serde_json::json!({"$cframe":{"position":[0.0,0.0,0.0],"rotation":[1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0]}});
        assert!(validate_right_grip_change(&view, "1:1", &active, "C1", &cf).is_ok());
        assert!(validate_right_grip_change(&view, "1:1", &active, "Enabled", &serde_json::json!(false)).is_ok());
        assert!(validate_right_grip_change(&view, "1:1", &active, "Part0", &serde_json::json!({"$ref":"1:3"})).is_ok());
        assert!(validate_right_grip_change(&view, "1:1", &active, "Part0", &serde_json::Value::Null).is_ok());
        assert!(validate_right_grip_change(&view, "1:1", &active, "Part0", &serde_json::json!({"$ref":"1:7"})).is_err());
        assert!(validate_right_grip_change(&view, "1:1", &active, "Name", &serde_json::json!("X")).is_err());

        // Server already has a RightGrip holding the same handle -> Ok(false) (skip).
        let mut with_server_grip = store.clone();
        with_server_grip.apply_delta(&serde_json::json!({
            "version": 1, "delta": true, "sequence": 1, "actions": [
                {"sequence": 1, "kind": "create", "id": "1:10", "node": {
                    "id": "1:10", "class_name": "Weld", "name": "RightGrip", "parent": "1:3",
                    "properties": {"Part0": {"$ref": "1:3"}, "Part1": {"$ref": "1:6"}}
                }}
            ]
        })).unwrap();
        assert_eq!(
            validate_right_grip_create(&with_server_grip.view(), "1:1", 7, "7:1", "1:5", "1:3", "1:6"),
            Ok(false)
        );

        let mut session = Session::with_focus_enabled(false);
        session.active_right_grips.insert("7:1".into(), active.clone());
        session.prune_right_grip_on_remove("1:6");
        assert!(session.active_right_grips.is_empty());
        session.active_right_grips.insert("7:2".into(), active);
        session.prune_right_grip_on_remove("1:3");
        assert!(session.active_right_grips.is_empty());
    }

    #[test]
    fn transport_mode_and_rbx_rtcio_ping_profile() {
        assert_eq!(TransportMode::from_env_str(None), TransportMode::Auto);
        assert_eq!(TransportMode::from_env_str(Some("")), TransportMode::Auto);
        assert_eq!(TransportMode::from_env_str(Some("auto")), TransportMode::Auto);
        assert_eq!(
            TransportMode::from_env_str(Some("rbx-rtcio")),
            TransportMode::RbxTransportOnly
        );
        assert_eq!(
            TransportMode::from_env_str(Some("RTCIO")),
            TransportMode::RbxTransportOnly
        );
        assert_eq!(
            TransportMode::from_env_str(Some("webtransport")),
            TransportMode::WebTransportOnly
        );
        assert_eq!(
            TransportMode::from_env_str(Some("h3")),
            TransportMode::WebTransportOnly
        );

        let mut session = Session::with_focus_enabled(false);
        assert!(session.ping_telemetry().supported_profile);
        session.set_negotiated(BYTECODE_RANGE_CAPABILITY);
        assert!(session.ping_telemetry().supported_profile);
        session.set_negotiated(0x0220_0100_0050_1001);
        assert!(session.ping_telemetry().supported_profile);
        session.set_negotiated(0x000d_d3e7_50f3_0892);
        assert!(session.ping_telemetry().supported_profile);
        session.set_negotiated(0x0000_0000_0000_0001);
        assert!(!session.ping_telemetry().supported_profile);
    }
}
