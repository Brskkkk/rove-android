//! A joined place that stays joined: the editor's half of a live session.
//!
//! M2 delivered a *bounded* join: sign in, allocate, dial, read for thirty
//! seconds, hand the world over. That is a good test of a protocol and a poor
//! substitute for playing — the world stops arriving the moment the session
//! does, and what a person joined for is the place as it is *now*.
//!
//! ## Why a delta stream, and not the document
//!
//! The session decodes on the join's own thread and the editor draws on the
//! render thread, so the world has to be in two places at once. There are three
//! ways to do that, and two of them are wrong:
//!
//! - **Copy the document each frame.** `Document` owns a `WeakDom`, a journal
//!   and undo history; a joined place is 180 000 instances. The copy would cost
//!   more than the drawing.
//! - **Move the document between the threads.** Tempting — a move is free — but
//!   it cannot be made correct: whoever is *not* holding the world cannot apply
//!   the next delta to it, so the session either blocks on the renderer (a
//!   stalled join) or carries on against a document the editor has already
//!   moved past (a diverged world). Handing a stale document back loses every
//!   instance in it.
//! - **Send what changed.** The session already has it: rove's journal actions
//!   (`crate::session`'s `drain`) are exactly the delta, in receipt order, and
//!   the editor can apply them to its own document with the same
//!   [`rustudio_live::live::Live`] the session uses.
//!
//! So: both sides start from an empty DataModel, both apply the same actions in
//! the same order, and both end up in the same world. What crosses the thread
//! boundary is a batch of actions — small, and proportional to what changed.
//!
//! ## The marks are the point
//!
//! `Scene::sync` learns about changes from `Document::marks_for(Reader::Scene)`
//! and nothing else. A write that issues no mark is a change nothing redraws,
//! which is why a world applied without marks is invisible until something
//! forces a full rebuild. [`rustudio_live::live::Live`] marks every instance it
//! writes, so the editor's half of the world redraws from the deltas alone —
//! and `mark_all()` is never called, because a full rebuild every frame is the
//! opposite of a live session.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value as J;
pub use rove_client_core::rpc::{ClientReply, ServerCall, ServerEvent};

/// A solver-observed transition; IDs are received instance IDs, not names.
#[derive(Debug, Clone)]
pub struct ContactTransition {
    pub part: String,
    pub other: String,
    pub listener: String,
    pub began: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction { HoldBegan, HoldEnded, Triggered, TriggerEnded }

#[derive(Debug, Clone)]
pub(crate) enum ClientRemote {
    Event(ServerEvent),
    Call(ServerCall),
    /// Client's answer to a server's `InvokeClient` (`OnClientInvoke`).
    Reply(ClientReply),
    /// Explicit menu confirmation; checked against the current local Player's
    /// Character on the session thread immediately before encoding.
    ResetCharacter(String),
    /// Ordered physics contacts, rechecked against the canonical session world.
    Contacts(Vec<ContactTransition>),
    PromptAction { prompt: String, action: PromptAction },
    NativeInteraction { target: String, action: String, coords: Vec<i32> },
    CharacterAnimation(Vec<CharacterAnimation>),
    ToolParent { tool: String, parent: String },
    RightGripCreate { guid: String, tool: String, hand: String, handle: String, c0: J, c1: J },
    RightGripChange { guid: String, property: String, value: J },
    RightGripRemove { guid: String },
    WorkspaceToolEquip { humanoid: String, tool: String },
    HumanoidState { humanoid: String, root: String, state: u32 },
}

/// One locally played character Animator update. The session rechecks the
/// target and schema against its canonical world immediately before writing.
#[derive(Debug, Clone)]
pub struct CharacterAnimation {
    pub animator: String,
    pub id: String,
    pub playing: bool,
    pub fade: f32,
    pub weight: f32,
    pub speed: f32,
    pub time: f32,
    pub priority: u32,
    pub looped: bool,
    pub mask: i64,
}

/// One batch of rove's journal actions, with the counters of the moment.
///
/// The actions are the same `{"kind": "create"|"set"|"remove"|"event", …}`
/// objects `rustudio_live::live::Live::apply` consumes, in the order the journal
/// gave them (which is receipt order, not tree order — `Live` handles a create
/// that arrives before its parent).
#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub actions: Vec<J>,
    pub counters: Counters,
    /// Tag 13 followed this batch's actions in the session journal. It marks
    /// the end of initial JoinData, not the end of later streaming updates.
    pub initial_world_tag: bool,
    /// Local monotonic publication time, for measuring handover queue age.
    pub published_at: Option<std::time::Instant>,
}

struct QueuedBatch {
    actions: std::collections::VecDeque<J>,
    counters: Counters,
    initial_world_tag: bool,
    /// True once `take_replication_step` / `take_replication_chunk` has drained
    /// a prefix of this batch. Coalescing and overflow shedding must never
    /// mutate or drop a partially applied batch.
    partial: bool,
    published_at: std::time::Instant,
}

/// A bounded, ordered prefix of one batch and its trailing metadata.
pub struct ReplicationChunk {
    pub actions: Vec<J>,
    pub published_at: std::time::Instant,
    pub completed: Option<(Counters, bool)>,
}

/// One action and, when it finishes its batch, that batch's trailing metadata.
/// A marker-only batch returns a step with no action.
pub struct ReplicationStep {
    pub action: Option<J>,
    pub published_at: std::time::Instant,
    pub completed: Option<(Counters, bool)>,
}

/// What the overlay shows about the session, as opposed to the world.
#[derive(Clone, Debug, Default)]
pub struct Counters {
    /// The stage the session reached, as a word.
    pub stage: String,
    pub packets: usize,
    pub schema: usize,
    pub globals: usize,
    pub replication: usize,
    pub refused: usize,
    pub held: usize,
    pub released: usize,
    pub dropped: usize,
    pub instances: usize,
    pub other_streams: usize,
    pub pings: usize,
    pub sync_requests: usize,
    pub sync_replies: usize,
    /// Journal rows the session has read.
    pub rows: usize,
    /// Marker requests received and replies moved to the outbound queue.
    /// Queued replies are not confirmation of a successful network write.
    pub markers: usize,
    pub marker_replies_queued: usize,
    /// The journal sequence acknowledged, and the retained record count. A
    /// session whose retained count climbs while `acked` stands still is one
    /// whose journal is about to refuse packets.
    pub acked: u64,
    /// Streaming: regions received, focus updates sent, and whether the spawn
    /// acknowledgment went. A streaming place sends half a world until that
    /// handshake happens, so these three say whether it did.
    pub regions: usize,
    pub focus_sent: usize,
    pub streaming_ready: bool,
    pub journal: usize,
    pub replies_sent: usize,
    pub replies_failed: usize,
    /// Reliable writes that timed out (`session::WRITE_STALL_MS`). This is the
    /// number that explains a session that stopped moving: every write in the
    /// session's loop shares one sender, so a peer that stopped reading used to
    /// stall the loop itself. Zero when nothing stalled; the line says so only
    /// when it is not.
    pub writes_stalled: usize,
    pub writes_refused: usize,
    pub seconds: u64,
    /// **This client's own network scope** — rove's `self.core.scope()`.
    ///
    /// The one id `NetworkOwnerV3` uses to say "this assembly is yours": the
    /// server writes the owner's session scope, and a client that compares
    /// against `1` (the server's) or against a `Player.NetworkId` it guessed at
    /// would conclude it owns nothing and simulate nothing. Zero until the
    /// globals have arrived, which is also the honest answer — before them there
    /// is no scope, so no grant can be recognised.
    pub self_peer: u64,
    /// **Datagram channels the server announced**, and how many datagrams were
    /// routed through them. A live server sends its motion over datagrams; a
    /// client with zero here is one whose world will not move, whatever its
    /// reliable stream says.
    pub datagram_channels: usize,
    /// Datagrams fed into the world (the clock's excluded).
    pub datagrams_fed: u64,
    /// Datagrams naming a `wire_id` no announcement described: the number that
    /// says the *client* was not told, rather than the server not sending.
    pub unknown_datagrams: u64,
    /// `CFrame` acknowledgments written back on `(4, 1)`.
    pub property_acks_sent: u64,
    /// **Character-root physics frames written**, and refused. A joined world
    /// that renders while the character stands still on the server has a zero
    /// here, and that is the number that names the disagreement.
    pub physics_frames_sent: u64,
    pub physics_frames_failed: u64,
    /// Signed-program challenges (`155`) received, and answered. The pair is
    /// the single most important number in a live report: a server that asks and
    /// is not answered holds the character and the map back, and a report with
    /// `12/0` here says why nothing else moved.
    pub program_challenges: u64,
    pub program_answered: u64,
    /// **Pings, as the queue sees them.** `pings_answered` is replies actually
    /// written; `pings_pending` is what is still queued. A session whose
    /// received count climbs while the answered count stands still is one the
    /// server has stopped hearing from, and the two numbers next to each other
    /// are how that is seen on a phone.
    pub pings_answered: u64,
    pub pings_pending: usize,
    /// Requests the responder refused to answer: an unsupported request, a full
    /// queue, or an observation it did not have. Named separately from the
    /// answered count because "no reply" and "a reply that was not sent" are
    /// different faults.
    pub pings_blocked: u64,
    /// **Records the delta normaliser refused.** Non-zero means some batches
    /// reached the bridge in rove's raw wire spelling, where a `Part.CFrame`
    /// is a `ReplicationPV` (type 57) and a `Part.Size` is a lowercase `size`
    /// (type 22) — instances that exist and cannot be placed. The number is on
    /// the overlay because "954 instances and nothing moving" has two causes,
    /// and this one is invisible everywhere else.
    pub normalize_refused: u64,
}

impl Counters {
    /// The one line the overlay shows. Deliberately short: it is read over a 3D
    /// view on a phone, and a wide line is an unreadable one.
    pub fn line(&self) -> String {
        let line = format!(
            "{} · {} pkt ({} rep) · {} inst · {} held→{} · {} refused · {} rows · \
             acked {}/{} held · markers {} received/{} queued · stream {}/{} {} · \
             dgram {}/{} on {} ch · acks {} · ping {}/{} ({} blocked) · sync {}/{} · phys {} · \
             focus {} · {} s · {}{}",
            if self.stage.is_empty() { "join" } else { &self.stage },
            self.packets,
            self.replication,
            self.instances,
            self.held,
            self.released,
            self.refused,
            self.rows,
            self.acked,
            self.journal,
            self.markers,
            self.marker_replies_queued,
            self.regions,
            self.focus_sent,
            if self.streaming_ready { "acked" } else { "no-ack" },
            // Datagrams: fed into the world out of how many were routed at all.
            // A session whose world never moves is one where the first number
            // stands still — the packets the motion travels in were dropped
            // before the decoder.
            self.datagrams_fed,
            self.datagrams_fed + self.unknown_datagrams,
            self.datagram_channels,
            self.property_acks_sent,
            // Pings: the overlay used to print `markers sent/replies` here,
            // which is the ping pair a person reads a live session by.
            self.pings_answered,
            self.pings,
            self.pings_blocked,
            self.sync_replies,
            self.sync_requests,
            self.physics_frames_sent,
            // `focus` is the last thing before the clock, and the two
            // diagnostics after it: the format string had lost the second of
            // its two trailing holders, so the clock was printed as `focus {}`
            // and `s` came out blank with a diagnosis where the seconds go.
            self.focus_sent,
            self.seconds,
            // The first diagnosis, and only when there is one: a challenge the
            // server asked and this client did not answer is the reason a join
            // stops halfway, and it is invisible in every other number here.
            // The rest follow in the order a reader asks about them.
            if self.program_challenges > self.program_answered {
                format!(
                    " · 155 {}/{} answered",
                    self.program_answered, self.program_challenges
                )
            } else if self.normalize_refused > 0 {
                format!(" · {} record(s) unnormalized", self.normalize_refused)
            } else if self.pings_pending > 0 {
                format!(" · {} ping(s) queued", self.pings_pending)
            } else {
                String::new()
            },
            // ... and the second: an unannounced wire id means the client was
            // not told which channel a datagram belongs to, which is a different
            // fault from "the server sent nothing".
            if self.unknown_datagrams > 0 {
                format!(
                    " · {} datagram(s) on unannounced wire ids",
                    self.unknown_datagrams
                )
            } else if self.writes_stalled > 0 {
                // Ahead of the datagram note: a loop that could not write is
                // the one fault that freezes every other number on this line,
                // so it is named first when it has happened at all.
                format!(" · {} write(s) stalled", self.writes_stalled)
            } else {
                String::new()
            }
        );
        line
    }

    /// Records that bypassed normalization, for the same one-line diagnosis.
    pub fn unnormalized(&self) -> bool {
        self.normalize_refused > 0
    }

    /// The character-root uplink, for a report: frames written and refused.
    pub fn physics_sent(&self) -> u64 {
        self.physics_frames_sent
    }

    /// Packets arrived but built no instance: a session that is reading and not
    /// joining, which must never look like a working one.
    pub fn stalled(&self) -> bool {
        self.packets > 0 && self.instances == 0
    }
}

/// One character root, as the editor last saw it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterPose {
    /// `(scope << 32) | index`, the wire's instance key for the root.
    pub root: u64,
    pub position: [f32; 3],
    /// Row-major 3×3, rove's convention.
    pub rotation: [f64; 9],
    /// Studs per second, the solver's. A root frame's velocity is what the
    /// server propagates to everyone else's interpolation, so a zero here is a
    /// character everybody else sees standing still and then jumping to the next
    /// position — the reason this is carried and not omitted.
    pub velocity: [f64; 3],
    pub grounded: bool,
    /// Numeric `Enum.HumanoidStateType` byte (8 = Running, 5 = Freefall, 3 = Jumping, ...).
    pub humanoid_state: u8,
}

#[derive(Clone, Copy, Debug)]
struct PoseSlot {
    at: std::time::Instant,
    pose: CharacterPose,
    unsent: bool,
}

/// A server-initiated end/redirect signal (Phase E-2).
///
/// Published by the session worker when the server closes an application
/// (application-close packet) or the connection ends while a loaded world is
/// playing. Only numeric fields are carried today: the wire signals proven in
/// rove's own reader (`parse_application_close`) contain a reason
/// class/code, not a place id, and close metadata is `(kind, code)`. The
/// target fields stay `None` until a device capture proves a key for them;
/// the player falls back to the bounded same-place teleport rejoin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Redirect {
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    /// Reserved-server code if a future proven field carries one. Never
    /// log it: `summary()` deliberately excludes it.
    pub reserved_server_access_code: Option<String>,
    pub private_server_id: Option<String>,
    pub application: Option<u8>,
    pub reason_class: Option<u32>,
    pub reason_code: Option<u32>,
    pub close_kind: Option<String>,
    pub close_code: Option<u64>,
}

impl Redirect {
    pub fn application_close(application: u8, reason_class: u32, reason_code: u32) -> Self {
        Self {
            application: Some(application),
            reason_class: Some(reason_class),
            reason_code: Some(reason_code),
            ..Self::default()
        }
    }

    pub fn connection_closed(kind: &str, code: Option<u64>) -> Self {
        Self {
            close_kind: Some(kind.to_owned()),
            close_code: code,
            ..Self::default()
        }
    }

    /// One phone-reportable line, numeric fields only (never a code).
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(place) = self.place_id {
            parts.push(format!("place {place}"));
        }
        if let (Some(class), Some(code)) = (self.reason_class, self.reason_code) {
            parts.push(format!("app-close class {class} code {code}"));
        }
        if let Some(kind) = &self.close_kind {
            match self.close_code {
                Some(code) => parts.push(format!("{kind} {code}")),
                None => parts.push(kind.clone()),
            }
        }
        if parts.is_empty() { "redirect".to_owned() } else { parts.join(" · ") }
    }
}

/// The channel between the join's worker thread and the editor.
///
/// Cloneable and `Arc`-shared: the editor holds one, the worker holds one, and
/// neither can outlive the other's data.
#[derive(Clone, Default)]
pub struct LiveWorld {
    inner: Arc<LiveWorldInner>,
}

#[derive(Default)]
struct LiveWorldInner {
    /// Batches waiting for the editor. A queue, unlike a document: two batches
    /// are two *changes*, and dropping one loses an instance the editor will
    /// never be told about again. Bounded (see [`BATCH_BACKLOG`]) so a renderer
    /// that has stopped cannot grow it without limit — what is dropped is
    /// counted, and a non-zero count means the editor fell behind.
    pending: Mutex<std::collections::VecDeque<QueuedBatch>>,
    /// Calls and events share a FIFO so reliable calls do not overtake events.
    remote_outgoing: Mutex<std::collections::VecDeque<(ClientRemote, usize)>>,
    /// Active coroutine tokens belong only to this handover/session.
    active_invokes: Mutex<std::collections::HashSet<u64>>,
    counters: Mutex<Counters>,
    /// Set by the editor to end the session.
    stop: AtomicBool,
    dropped_batches: AtomicU64,
    /// Next queue length at which `coalesce_spatial_sets` should run (amortizes
    /// scans to O(N) on large non-spatial bursts instead of O(N^2) every 8 pushes).
    next_coalesce_at: AtomicUsize,
    /// Reused scratch allocations for `coalesce_spatial_sets` so sustained
    /// physics bursts do not allocate a fresh `HashMap` + `Vec<bool>` every pass.
    /// Value is `(seen_any, seen_authoritative)` bitmasks per instance id.
    coalesce_scratch: Mutex<(std::collections::HashMap<String, (u16, u16)>, Vec<bool>)>,
    /// How many stop requests were honoured, for the overlay.
    stopped: AtomicBool,
    /// Set only after the allocated server's certificate pin and bytecode
    /// capability have both been checked by the transport worker.
    pinned_session_code: AtomicBool,
    /// **Where the editor's view is**, in world studs, as the bits of three
    /// `f32`s. The session's thread reads it to send `ReplicationFocus` — the
    /// packet that tells a streaming server which region to keep sending.
    ///
    /// It lives here, on the shared handover, because the two halves are on
    /// different threads and neither may borrow the other: the renderer knows
    /// where the camera is and the session knows how to ask. `f32` has no atomic
    /// form, so the bits go through a `u64` slot each and a "written" flag says
    /// whether any of them is real (zero is a legitimate coordinate).
    focus: [AtomicU32; 3],
    focus_set: AtomicBool,
    /// **Where our character root is**, for the physics uplink.
    ///
    /// The editor owns the character — it is the one stepping it — and the
    /// session owns the socket. This is where the two meet without either
    /// borrowing the other. It is a lock and not the atomics `focus` uses
    /// because a pose is a *whole* thing (a root, nine rotation components, a
    /// floor state and the moment they were true) and half of one is a frame
    /// that describes nothing; the focus is a point, where any three numbers
    /// that were once real are still a usable answer. Written once a frame and
    /// read once per 20 ms tick, so the lock is not contended.
    ///
    /// The age is kept as an [`Instant`] rather than a number so that the
    /// staleness rule does not depend on two clocks with different origins
    /// agreeing about what "now" is.
    pose: Mutex<Option<PoseSlot>>,
    /// Latest server redirect/end signal (Phase E-2), consumed once.
    redirect: Mutex<Option<Redirect>>,
}

/// How old a character pose may be before the session stops sending it.
///
/// 250 ms, which is `rove`'s own bound (`live_session.rs`): a frame older than a
/// quarter second describes a character that has already moved, and sending it
/// makes the server's reconciliation fight the client's own simulation.
pub const POSE_STALE_MS: u64 = 250;

/// How many action batches may wait for the editor. Each is one journal read
/// (`DRAIN_BATCH` rows), so this is a quarter of a million rows of margin —
/// enough to ride out a stutter, and small enough that a wedged renderer is
/// noticed as a count rather than as memory.
///
/// **It was 64, and that lost world data on every join.** The session applies a
/// batch on its own thread and the editor takes them on its frame thread, but a
/// join does not start drawing at once: `JoinWindow::live_world_tick` is what
/// drains the queue, and it runs from the cover, which the editor is busy
/// leaving. The server sends the `DataModelPatch` for a place as hundreds of
/// small batches straight after login, so 64 was a few hundred milliseconds of
/// a stalled editor — and what it dropped was the *oldest* batch, a `Create`
/// whose id never comes round again. The report in the reviewer's hands said
/// `1 batch(es) dropped` over a world with instances missing from it, and that
/// is exactly what this number was.
///
/// The queue is bounded rather than unbounded because the alternative is a
/// renderer that has stopped growing it without limit. 16384 batches is a
/// crowded place's initial patch with room to spare, and the drop path still
/// counts (see `dropped()`), so a wedged editor is still visible as a number.
pub const BATCH_BACKLOG: usize = 16384;

/// Effective queue cap adapted to Android device memory tier. Desktop/CI keeps
/// the full `BATCH_BACKLOG` (16384), while low-RAM Android tiers cap queued
/// JSON batches earlier to prevent Scudo/32-bit VA exhaustion under stalled frames.
fn effective_batch_backlog() -> usize {
    #[cfg(target_os = "android")]
    {
        use rustudio_core::heap::MemoryTier;
        return match rustudio_core::heap::memory_tier() {
            MemoryTier::UltraLow => 4096,
            MemoryTier::Low => 8192,
            _ => BATCH_BACKLOG,
        };
    }
    #[cfg(not(target_os = "android"))]
    {
        BATCH_BACKLOG
    }
}

/// Backlog size at which `publish_with_initial_tag` starts coalescing
/// superseded continuous spatial `"set"` updates. Coalescing these under
/// backlog prevents sustained physics replication from piling up millions of
/// duplicate `serde_json::Map`s and triggering Android Scudo OOM.
fn coalesce_backlog_threshold() -> usize {
    if rustudio_core::heap::memory_tier() == rustudio_core::heap::MemoryTier::UltraLow {
        4
    } else {
        6
    }
}

/// Continuous spatial/kinematic fields whose older queued `"set"` values are
/// completely superseded by a newer `"set"` for the same `(id, field)` when no
/// causal barrier (`"event"`, `"create"`, `"remove"`, `initial_world_tag`)
/// intervenes. Mapped to a single `u16` bitmask so coalescing performs zero
/// field-name allocations under backlog.
///
/// Includes `ReplicationPV` (emitted on every ISR 161 physics record alongside
/// its derived `CFrame` and velocities) as well as Roblox 0.735 ISR kinematic
/// `Motor6D`/`Motor` fields (`ReplicateCurrentOffset6D`,
/// `ReplicateCurrentAngle6D`, `ReplicateCurrentAngle`). Previously
/// `ReplicationPV` returned `0`, which forced every ISR 161 movement packet to
/// look non-spatial and disabled coalescing completely.
fn continuous_spatial_bit(key: &str) -> u16 {
    match key {
        "CFrame" => 1 << 0,
        "AssemblyLinearVelocity" => 1 << 1,
        "AssemblyAngularVelocity" => 1 << 2,
        "Velocity" => 1 << 3,
        "RotVelocity" => 1 << 4,
        "Transform" => 1 << 5,
        "Position" => 1 << 6,
        "Orientation" => 1 << 7,
        "ReplicationPV" => 1 << 8,
        "ReplicateCurrentOffset6D" => 1 << 9,
        "ReplicateCurrentAngle6D" => 1 << 10,
        "ReplicateCurrentAngle" => 1 << 11,
        _ => 0,
    }
}

/// Whether a property key is a structural or lifecycle field that should act as
/// a global ordering barrier for coalescing and be preserved during overflow shedding.
fn is_structural_field(key: &str) -> bool {
    matches!(
        key,
        "Parent"
            | "Character"
            | "PrimaryPart"
            | "NetworkOwnerV3"
            | "PhysicsRepRootPart"
            | "Part0"
            | "Part1"
            | "HumanoidRootPart"
            | "RigType"
            | "HipHeight"
            | "Anchored"
            | "CanCollide"
            | "Value"
            | "Playing"
            | "SoundId"
    )
}

/// Bitmask of continuous spatial fields explicitly tagged as datagram physics
/// writes in `_physics_fields`.
fn physics_spatial_mask(obj: &serde_json::Map<String, J>) -> u16 {
    let Some(arr) = obj.get("_physics_fields").and_then(J::as_array) else {
        return 0;
    };
    let mut mask = 0u16;
    for item in arr {
        if let Some(name) = item.as_str() {
            mask |= continuous_spatial_bit(name);
        }
    }
    mask
}

/// Clears reliable authoritative (`0x83`) coalescing state across a causal
/// barrier while allowing unreliable unordered `_physics_fields` datagrams for
/// unrelated instances to keep coalescing. Any barrier targeting `id` also
/// clears unreliable state for that exact instance.
fn clear_authoritative_barriers(
    seen: &mut std::collections::HashMap<String, (u16, u16)>,
    id: Option<&str>,
) {
    if let Some(id) = id {
        seen.remove(id);
    }
    seen.retain(|_, (any, auth)| {
        *auth = 0;
        *any != 0
    });
}

/// Drops superseded continuous spatial `"set"` fields across queued batches
/// while strictly preserving causal ordering for reliable authoritative `0x83`
/// writes across `"event"`, `"create"`, `"remove"`, `initial_world_tag`,
/// partially consumed batches (`partial`), and non-spatial edge-triggered
/// fields (such as `Playing` or `Value`).
///
/// Uses a per-instance `(seen_any, seen_authoritative)` `u16` bitmask pair so
/// coalescing under sustained live backlog performs zero field-name allocations:
/// - a newer datagram physics write (`_physics_fields`) may supersede an older
///   datagram physics write even across unrelated `"event"` / `"create"` /
///   `"remove"` batches (mirroring Roblox's unreliable physics channel), but
///   never drops an older authoritative `0x83` write or crosses a same-instance
///   structural/lifecycle barrier;
/// - a newer authoritative `0x83` write supersedes both older datagram and older
///   authoritative writes for the same field within the same causal segment.
fn coalesce_spatial_sets(
    queue: &mut std::collections::VecDeque<QueuedBatch>,
    seen: &mut std::collections::HashMap<String, (u16, u16)>,
    keep: &mut Vec<bool>,
) {
    seen.clear();
    let mut removed_any_batch = false;

    for batch in queue.iter_mut().rev() {
        if batch.partial {
            // Never mutate a batch the editor has already started draining.
            seen.clear();
            continue;
        }
        if batch.initial_world_tag {
            seen.clear();
        }
        let batch_len = batch.actions.len();
        keep.clear();
        for (idx, action) in batch.actions.iter_mut().enumerate().rev() {
            let Some(obj) = action.as_object_mut() else {
                continue;
            };
            let kind = obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "event" | "create" | "remove" => {
                    // Reliable remote/server events, creates, and removes keep
                    // strict causal boundaries for authoritative `0x83` writes
                    // and for the target instance itself, while unreliable
                    // `_physics_fields` datagrams on unrelated parts continue
                    // coalescing so frequent VFX/sound events do not stall the
                    // physics queue.
                    let barrier_id = obj.get("id").and_then(|v| v.as_str());
                    clear_authoritative_barriers(seen, barrier_id);
                }
                "set" => {
                    let Some(id_str) = obj.get("id").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let has_extra_keys = obj.keys().any(|k| {
                        !matches!(k.as_str(), "kind" | "id" | "fields" | "_physics_fields")
                    });
                    let mut has_non_spatial = has_extra_keys;
                    let mut has_structural = has_extra_keys;
                    if let Some(fields) = obj.get("fields").and_then(|v| v.as_object()) {
                        for k in fields.keys() {
                            if continuous_spatial_bit(k) == 0 {
                                has_non_spatial = true;
                                if is_structural_field(k) {
                                    has_structural = true;
                                }
                            }
                        }
                    } else {
                        continue;
                    }
                    // A `"set"` carrying any non-spatial field or extra key
                    // (e.g. `attribute_snapshot`) is a causal barrier: scripts
                    // observing its property change must see the exact spatial
                    // state at that point, so never strip its fields or
                    // coalesce older spatial writes across it.
                    if has_non_spatial {
                        if has_structural {
                            clear_authoritative_barriers(seen, Some(id_str));
                        } else {
                            seen.remove(id_str);
                        }
                        continue;
                    }

                    let phys_mask = physics_spatial_mask(obj);
                    let (existing_any, existing_auth) = seen.get(id_str).copied().unwrap_or((0, 0));
                    let mut kept_any: u16 = 0;
                    let mut kept_auth: u16 = 0;
                    let mut dropped_bits: u16 = 0;

                    let Some(fields) = obj.get_mut("fields").and_then(|v| v.as_object_mut()) else {
                        continue;
                    };
                    fields.retain(|k, _| {
                        let bit = continuous_spatial_bit(k);
                        if bit == 0 {
                            return true;
                        }
                        let is_phys = (phys_mask & bit) != 0;
                        let superseded = if is_phys {
                            ((existing_any | kept_any) & bit) != 0
                        } else {
                            ((existing_auth | kept_auth) & bit) != 0
                        };
                        if superseded {
                            dropped_bits |= bit;
                            false
                        } else {
                            kept_any |= bit;
                            if !is_phys {
                                kept_auth |= bit;
                            }
                            true
                        }
                    });
                    let fields_empty = fields.is_empty();

                    // Strip coalesced spatial keys from `_physics_fields` (and
                    // remove the array entirely if empty or no fields remain)
                    // so empty datagram skeletons collapse cleanly.
                    if fields_empty {
                        obj.remove("_physics_fields");
                    } else if dropped_bits != 0 {
                        if let Some(arr) = obj.get_mut("_physics_fields").and_then(J::as_array_mut) {
                            arr.retain(|entry| {
                                entry
                                    .as_str()
                                    .map(|name| (continuous_spatial_bit(name) & dropped_bits) == 0)
                                    .unwrap_or(true)
                            });
                            if arr.is_empty() {
                                obj.remove("_physics_fields");
                            }
                        }
                    }

                    if kept_any != 0 || kept_auth != 0 {
                        let id_owned_needed = existing_any == 0 && existing_auth == 0;
                        let id_ref = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        if id_owned_needed {
                            seen.insert(id_ref.to_owned(), (kept_any, kept_auth));
                        } else if let Some(entry) = seen.get_mut(id_ref) {
                            entry.0 |= kept_any;
                            entry.1 |= kept_auth;
                        }
                    }
                    if fields_empty && !has_extra_keys {
                        if keep.is_empty() {
                            keep.resize(batch_len, true);
                        }
                        keep[idx] = false;
                    }
                }
                _ => {
                    seen.clear();
                }
            }
        }
        if !keep.is_empty() {
            let mut i = 0usize;
            batch.actions.retain(|_| {
                let k = keep[i];
                i += 1;
                k
            });
            if batch.actions.is_empty() && !batch.initial_world_tag && !batch.partial {
                removed_any_batch = true;
            }
        }
        if batch.initial_world_tag {
            seen.clear();
        }
    }

    if removed_any_batch {
        queue.retain(|b| !b.actions.is_empty() || b.initial_world_tag || b.partial);
    }
}

/// Overflow shedding priority for a queued batch when the FIFO exceeds
/// `effective_batch_backlog()`. Lower tier numbers are shed first.
///
/// Never classifies a `partial` or `initial_world_tag` batch into tiers 1–4.
fn shed_victim_index(queue: &std::collections::VecDeque<QueuedBatch>) -> usize {
    let is_pure_spatial_action = |a: &J, require_physics: bool| -> bool {
        let Some(obj) = a.as_object() else { return false };
        if obj.get("kind").and_then(J::as_str) != Some("set") {
            return false;
        }
        if obj.keys().any(|k| !matches!(k.as_str(), "kind" | "id" | "fields" | "_physics_fields")) {
            return false;
        }
        if require_physics && obj.get("_physics_fields").and_then(J::as_array).is_none_or(|v| v.is_empty()) {
            return false;
        }
        let Some(fields) = obj.get("fields").and_then(J::as_object) else {
            return false;
        };
        !fields.is_empty() && fields.keys().all(|k| continuous_spatial_bit(k) != 0)
    };
    let is_non_structural_set_action = |a: &J| -> bool {
        let Some(obj) = a.as_object() else { return false };
        if obj.get("kind").and_then(J::as_str) != Some("set") {
            return false;
        }
        if obj.contains_key("attribute_snapshot") {
            return false;
        }
        let Some(fields) = obj.get("fields").and_then(J::as_object) else {
            return false;
        };
        !fields.keys().any(|k| is_structural_field(k))
    };

    let mut tier2 = None;
    let mut tier3 = None;
    let mut tier4 = None;
    let mut tier5_non_initial = None;
    let mut tier5_non_partial = None;

    for (idx, b) in queue.iter().enumerate() {
        if b.partial {
            continue;
        }
        if tier5_non_partial.is_none() {
            tier5_non_partial = Some(idx);
        }
        if b.initial_world_tag {
            continue;
        }
        if tier5_non_initial.is_none() {
            tier5_non_initial = Some(idx);
        }
        if b.actions.is_empty() {
            continue;
        }
        // Tier 1: pure datagram `_physics_fields` spatial set batch (cheapest to drop).
        if b.actions.iter().all(|a| is_pure_spatial_action(a, true)) {
            return idx;
        }
        // Tier 2: pure continuous spatial set batch.
        if tier2.is_none() && b.actions.iter().all(|a| is_pure_spatial_action(a, false)) {
            tier2 = Some(idx);
            continue;
        }
        // Tier 3: non-structural `"set"` batch (e.g. Transparency, Color).
        if tier3.is_none() && b.actions.iter().all(is_non_structural_set_action) {
            tier3 = Some(idx);
            continue;
        }
        // Tier 4: any `"set"`-only batch.
        if tier4.is_none()
            && b.actions
                .iter()
                .all(|a| a.get("kind").and_then(J::as_str) == Some("set"))
        {
            tier4 = Some(idx);
        }
    }

    tier2
        .or(tier3)
        .or(tier4)
        .or(tier5_non_initial)
        .or(tier5_non_partial)
        .unwrap_or(0)
}

impl LiveWorld {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this handover came from the allocation-pinned transport with
    /// the supported bytecode range negotiated. Not a bytecode signature.
    pub fn pinned_session_code(&self) -> bool {
        self.inner.pinned_session_code.load(Ordering::Acquire)
    }

    pub(crate) fn authorize_pinned_session_code(&self) {
        self.inner.pinned_session_code.store(true, Ordering::Release);
    }

    /// This client's own session scope (`Counters::self_peer`), published with
    /// every batch: the document needs it to tell a `NetworkOwnerV3` that names
    /// *us* from one that names the server or another player.
    pub fn self_peer(&self) -> Option<u64> {
        Some(self.counters().self_peer).filter(|v| *v != 0)
    }

    /// Publish a server redirect/end signal (Phase E-2). Latest wins: an
    /// exact target, when a future proven field provides one, replaces a
    /// bare close signal; a bare signal never erases a known target.
    pub fn publish_redirect(&self, redirect: Redirect) {
        if let Ok(mut slot) = self.inner.redirect.lock() {
            let replaces = match &*slot {
                None => true,
                Some(old) => {
                    redirect.place_id.is_some()
                        || redirect.job_id.is_some()
                        || redirect.reserved_server_access_code.is_some()
                        || (old.place_id.is_none() && old.job_id.is_none())
                }
            };
            if replaces {
                *slot = Some(redirect);
            }
        }
    }

    /// Consume the pending redirect signal, if any.
    pub fn take_redirect(&self) -> Option<Redirect> {
        self.inner
            .redirect
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// Publish a batch of actions for the editor to apply.
    ///
    /// Called from the session's thread after each drain. Cheap: a `Vec` moves
    /// and the queue takes a lock for the length of a push.
    pub fn publish(&self, actions: Vec<J>, counters: Counters) {
        self.publish_with_initial_tag(actions, counters, false);
    }

    /// Publish a journal boundary in the same ordered queue as its actions.
    /// A marker-only record must not be reduced to asynchronous counters:
    /// those can be observed before earlier batches reach the editor.
    pub fn publish_with_initial_tag(&self, actions: Vec<J>, counters: Counters, initial_world_tag: bool) {
        if actions.is_empty() && !initial_world_tag {
            // Still republish the counters: the overlay must move even during a
            // second in which the world did not change, or a healthy session
            // looks stuck.
            self.set_counters(counters);
            return;
        }
        if let Ok(mut queue) = self.inner.pending.lock() {
            queue.push_back(QueuedBatch {
                actions: actions.into(),
                counters: counters.clone(),
                initial_world_tag,
                partial: false,
                published_at: std::time::Instant::now(),
            });
            let backlog_cap = effective_batch_backlog();
            let next_at = self
                .inner
                .next_coalesce_at
                .load(Ordering::Relaxed)
                .max(coalesce_backlog_threshold());
            if queue.len() >= next_at || queue.len() > backlog_cap {
                if let Ok(mut scratch) = self.inner.coalesce_scratch.lock() {
                    let (seen, keep) = &mut *scratch;
                    coalesce_spatial_sets(&mut queue, seen, keep);
                }
                let stride = (queue.len() / 4).max(4);
                self.inner
                    .next_coalesce_at
                    .store(queue.len().saturating_add(stride), Ordering::Relaxed);
            }
            while queue.len() > backlog_cap {
                // Five-tier shedding: datagram physics spatial -> pure spatial ->
                // non-structural set -> any set -> oldest non-partial batch.
                let idx = shed_victim_index(&queue);
                queue.remove(idx);
                self.inner.dropped_batches.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.set_counters(counters);
    }

    /// Take every batch waiting, oldest first, so the editor applies them in the
    /// order the journal gave them.
    ///
    /// **Never an empty vector because something was full.** The one caller
    /// holds its resource for the length of one apply, and a second join started
    /// from the Start Page while the cover of the first is still being torn down
    /// would find this locked at the wrong moment — and would then draw a world
    /// with no instances in it, because the batches it skipped are not sent
    /// again. A contended lock means the other thread was mid-take; the queue is
    /// still there and the next frame reads it, so waiting is right and an empty
    /// answer is not.
    pub fn take(&self) -> Vec<Batch> {
        let mut queue = match self.inner.pending.lock() {
            Ok(queue) => queue,
            Err(poisoned) => poisoned.into_inner(),
        };
        let out = queue.drain(..).map(|batch| Batch {
            actions: batch.actions.into(),
            counters: batch.counters,
            initial_world_tag: batch.initial_world_tag,
            published_at: Some(batch.published_at),
        }).collect();
        let threshold = coalesce_backlog_threshold();
        self.inner
            .next_coalesce_at
            .store(threshold, Ordering::Relaxed);
        if queue.capacity() > 64 {
            queue.shrink_to(64);
        }
        if let Ok(mut scratch) = self.inner.coalesce_scratch.try_lock() {
            if scratch.0.capacity() > 256 {
                scratch.0.clear();
                scratch.0.shrink_to(64);
            }
            if scratch.1.capacity() > 256 {
                scratch.1.clear();
                scratch.1.shrink_to(64);
            }
        }
        out
    }

    /// Take at most one action. Leave the unconsumed tail in the bounded FIFO
    /// and deliver the batch boundary only with its last action (or by itself).
    pub fn take_replication_step(&self, deadline: std::time::Instant) -> Option<ReplicationStep> {
        let mut queue = self.inner.pending.lock().unwrap_or_else(|err| err.into_inner());
        // Lock contention counts against the deadline. **A drop is a counted
        // loss, not an off switch**: gating here on `dropped() != 0` froze the
        // drain for the rest of any session that overflowed once (capture
        // 2026-12-08: 4096 batches waiting, minutes-old data, and no local
        // character), because the producer had already discarded the oldest
        // batches and nothing here would ever see zero again.
        if std::time::Instant::now() >= deadline {
            return None;
        }
        let batch = queue.front_mut()?;
        let action = batch.actions.pop_front();
        let published_at = batch.published_at;
        let completed = if batch.actions.is_empty() {
            queue.pop_front().map(|batch| (batch.counters, batch.initial_world_tag))
        } else {
            batch.partial = true;
            None
        };
        let threshold = coalesce_backlog_threshold();
        if queue.len() < threshold {
            self.inner
                .next_coalesce_at
                .store(threshold, Ordering::Relaxed);
        }
        if queue.is_empty() && queue.capacity() > 64 {
            queue.shrink_to(64);
        }
        Some(ReplicationStep { action, published_at, completed })
    }

    /// Take a bounded prefix from one batch. A partially consumed batch retains
    /// its timestamp and marker; no action or batch boundary is reordered.
    pub fn take_replication_chunk(&self, deadline: std::time::Instant, limit: usize) -> Option<ReplicationChunk> {
        if limit == 0 { return None; }
        let mut queue = self.inner.pending.lock().unwrap_or_else(|err| err.into_inner());
        if std::time::Instant::now() >= deadline { return None; }
        let batch = queue.front_mut()?;
        let count = limit.min(batch.actions.len());
        let actions = batch.actions.drain(..count).collect();
        let published_at = batch.published_at;
        let completed = if batch.actions.is_empty() {
            queue.pop_front().map(|batch| (batch.counters, batch.initial_world_tag))
        } else {
            batch.partial = true;
            None
        };
        let threshold = coalesce_backlog_threshold();
        if queue.len() < threshold {
            self.inner
                .next_coalesce_at
                .store(threshold, Ordering::Relaxed);
        }
        if queue.is_empty() && queue.capacity() > 64 {
            queue.shrink_to(64);
        }
        Some(ReplicationChunk { actions, published_at, completed })
    }

    /// How many batches are waiting, including any partially consumed batch.
    pub fn pending(&self) -> usize {
        self.inner
            .pending
            .lock()
            .map(|queue| queue.len())
            .unwrap_or(0)
    }

    /// Age of the oldest waiting batch in the queue, mirroring Roblox 0.735
    /// `ProcessPacketsJob` head-wait-time catch-up escalation.
    pub fn oldest_batch_age(&self) -> Option<std::time::Duration> {
        self.inner
            .pending
            .lock()
            .ok()
            .and_then(|queue| queue.front().map(|b| b.published_at.elapsed()))
    }

    /// Queue a remote message for this handover only. The worker validates the
    /// target and arguments against the received world and schema before send.
    fn queue_remote(&self, message: ClientRemote) -> Result<(), &'static str> {
        if self.stop_requested() { return Err("session stopped"); }
        let bytes = match &message {
            ClientRemote::Event(event) => serde_json::to_vec(&event.arguments).map_err(|_| "invalid remote arguments")?.len(),
            ClientRemote::Call(call) => serde_json::to_vec(&call.arguments).map_err(|_| "invalid remote arguments")?.len(),
            ClientRemote::Reply(reply) => {
                let values = serde_json::to_vec(&reply.values).map_err(|_| "invalid remote arguments")?.len();
                values + reply.error.as_ref().map_or(0, |e| e.chars().take(4096).count())
            }
            ClientRemote::HumanoidState { humanoid, root, .. } => {
                if humanoid.len() > 32 || root.len() > 32 { return Err("invalid humanoid state reference"); }
                humanoid.len() + root.len() + 4
            }
            ClientRemote::WorkspaceToolEquip { humanoid, tool } => {
                if humanoid.is_empty() || humanoid.len() > 32 || tool.is_empty() || tool.len() > 32 {
                    return Err("invalid workspace tool equip");
                }
                humanoid.len() + tool.len()
            }
            ClientRemote::ToolParent { tool, parent } => {
                if tool.len() > 32 || parent.len() > 32 { return Err("invalid tool reference"); }
                tool.len() + parent.len()
            }
            ClientRemote::RightGripCreate { guid, tool, hand, handle, c0, c1 } => {
                if guid.is_empty() || guid.len() > 32
                    || tool.is_empty() || tool.len() > 32
                    || hand.is_empty() || hand.len() > 32
                    || handle.is_empty() || handle.len() > 32
                {
                    return Err("invalid right grip reference");
                }
                let c0_len = serde_json::to_vec(c0).map_err(|_| "invalid right grip c0")?.len();
                let c1_len = serde_json::to_vec(c1).map_err(|_| "invalid right grip c1")?.len();
                guid.len() + tool.len() + hand.len() + handle.len() + c0_len + c1_len
            }
            ClientRemote::RightGripChange { guid, property, value } => {
                if guid.is_empty() || guid.len() > 32
                    || !matches!(property.as_str(), "C0" | "C1" | "Part0" | "Part1" | "Enabled")
                {
                    return Err("invalid right grip change");
                }
                let val_len = serde_json::to_vec(value).map_err(|_| "invalid right grip value")?.len();
                guid.len() + property.len() + val_len
            }
            ClientRemote::RightGripRemove { guid } => {
                if guid.is_empty() || guid.len() > 32 { return Err("invalid right grip reference"); }
                guid.len()
            }
            ClientRemote::ResetCharacter(character) => {
                if character.len() > 32 { return Err("invalid character reference"); }
                character.len()
            }
            ClientRemote::NativeInteraction { target, action, coords } => {
                if target.is_empty() || target.len() > 32 || coords.len() > 2 || !matches!(action.as_str(),
                    "DetectorClick" | "ToolActivated" | "ToolDeactivated" | "MouseButton1Down" | "MouseButton1Up" | "MouseButton1Click" |
                    "MouseButton2Down" | "MouseButton2Up" | "MouseButton2Click") {
                    return Err("invalid native interaction");
                }
                target.len() + action.len() + coords.len() * 4
            }
            ClientRemote::PromptAction { prompt, .. } => {
                if prompt.is_empty() || prompt.len() > 32 { return Err("invalid prompt reference"); }
                prompt.len() + 1
            }
            ClientRemote::Contacts(contacts) => {
                if contacts.is_empty() || contacts.len() > 64 || contacts.iter().any(|c| {
                    c.part.len() > 32 || c.other.len() > 32 || c.listener.len() > 32
                }) { return Err("invalid contact batch"); }
                contacts.iter().map(|c| c.part.len() + c.other.len() + c.listener.len() + 1).sum()
            }
            ClientRemote::CharacterAnimation(updates) => {
                if updates.is_empty() || updates.len() > 64 || updates.iter().any(|u| {
                    u.animator.len() > 32 || u.id.is_empty() || u.id.len() > 1024
                        || ![u.fade, u.weight, u.speed, u.time].iter().all(|x| x.is_finite())
                        || u.mask <= 0 || u.mask & !0x5f != 0
                }) { return Err("invalid animation batch"); }
                updates.iter().map(|u| u.animator.len() + u.id.len() + 64).sum()
            }
        };
        if bytes > 65_536 { return Err("remote arguments too large"); }
        let mut queue = self.inner.remote_outgoing.lock().map_err(|_| "remote queue unavailable")?;
        if queue.len() >= 256 || queue.iter().map(|(_, size)| *size).sum::<usize>() + bytes > 1_048_576 {
            return Err("remote queue full");
        }
        queue.push_back((message, bytes));
        Ok(())
    }

    /// A state transition observed while stepping our owned character.
    pub fn queue_humanoid_state(&self, humanoid: String, root: String, state: u32) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::HumanoidState { humanoid, root, state })
    }

    pub fn queue_workspace_tool_equip(&self, humanoid: String, tool: String) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::WorkspaceToolEquip { humanoid, tool })
    }

    pub fn queue_tool_parent(&self, tool: String, parent: String) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::ToolParent { tool, parent })
    }

    pub fn queue_right_grip_create(
        &self,
        guid: String,
        tool: String,
        hand: String,
        handle: String,
        c0: J,
        c1: J,
    ) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::RightGripCreate { guid, tool, hand, handle, c0, c1 })
    }

    pub fn queue_right_grip_change(
        &self,
        guid: String,
        property: String,
        value: J,
    ) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::RightGripChange { guid, property, value })
    }

    pub fn queue_right_grip_remove(&self, guid: String) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::RightGripRemove { guid })
    }

    pub fn queue_remote_event(&self, event: ServerEvent) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::Event(event))
    }

    /// Enqueue a whole frame atomically: a full queue must not mark only some
    /// tracks as sent and silently lose the rest.
    pub fn queue_character_animations(&self, updates: Vec<CharacterAnimation>) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::CharacterAnimation(updates))
    }

    pub fn queue_server_call(&self, call: ServerCall) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::Call(call))
    }

    pub fn queue_client_reply(&self, reply: ClientReply) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::Reply(reply))
    }

    /// Queue only on an explicit menu confirmation, not on ordinary deaths or
    /// character streaming. This is an experimental server request, not proof
    /// that the server will reset the character.
    pub fn queue_character_reset(&self, character: String) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::ResetCharacter(character))
    }

    /// Queue only observed physical transitions; the receiver validates them
    /// against the current session's player, character, and listener.
    /// Only local prompt input causes this; the session checks the received
    /// target, local player and negotiated descriptor before encoding.
    pub fn queue_native_interaction(&self, target: String, action: String, coords: Vec<i32>) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::NativeInteraction { target, action, coords })
    }

    pub fn queue_prompt_action(&self, prompt: String, action: PromptAction) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::PromptAction { prompt, action })
    }

    pub fn queue_contacts(&self, contacts: Vec<ContactTransition>) -> Result<(), &'static str> {
        self.queue_remote(ClientRemote::Contacts(contacts))
    }

    pub fn set_active_invokes(&self, active: std::collections::HashSet<u64>) {
        if let Ok(mut slot) = self.inner.active_invokes.lock() { *slot = active; }
    }

    pub(crate) fn active_invokes(&self) -> std::collections::HashSet<u64> {
        self.inner.active_invokes.lock().map(|slot| slot.clone()).unwrap_or_default()
    }

    pub fn pending_remote_events(&self) -> usize {
        self.inner.remote_outgoing.lock().map(|q| q.iter().filter(|(m, _)| matches!(m, ClientRemote::Event(_))).count()).unwrap_or(0)
    }

    pub fn pending_server_calls(&self) -> usize {
        self.inner.remote_outgoing.lock().map(|q| q.iter().filter(|(m, _)| matches!(m, ClientRemote::Call(_))).count()).unwrap_or(0)
    }

    pub fn pending_client_replies(&self) -> usize {
        self.inner.remote_outgoing.lock().map(|q| q.iter().filter(|(m, _)| matches!(m, ClientRemote::Reply(_))).count()).unwrap_or(0)
    }

    pub fn pending_right_grip_ops(&self) -> (usize, usize, usize) {
        self.inner.remote_outgoing.lock().map(|q| {
            let mut creates = 0;
            let mut changes = 0;
            let mut removes = 0;
            for (m, _) in q.iter() {
                match m {
                    ClientRemote::RightGripCreate { .. } => creates += 1,
                    ClientRemote::RightGripChange { .. } => changes += 1,
                    ClientRemote::RightGripRemove { .. } => removes += 1,
                    _ => {}
                }
            }
            (creates, changes, removes)
        }).unwrap_or((0, 0, 0))
    }

    pub(crate) fn take_client_remotes(&self) -> Vec<ClientRemote> {
        let Ok(mut queue) = self.inner.remote_outgoing.lock() else { return Vec::new() };
        let count = queue.len().min(64);
        queue.drain(..count).map(|(message, _)| message).collect()
    }

    pub fn counters(&self) -> Counters {
        self.inner
            .counters
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    pub fn set_counters(&self, counters: Counters) {
        if let Ok(mut slot) = self.inner.counters.lock() {
            *slot = counters;
        }
    }

    /// Batches dropped because the editor fell `BATCH_BACKLOG` behind.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped_batches.load(Ordering::Relaxed)
    }

    /// **Tell the session where the view is.** Called by the editor each frame
    /// with the camera's (or the character's) position in studs; the session's
    /// thread turns it into `ReplicationFocus`, which is the packet a streaming
    /// server needs before it will send anything but the spawn region.
    pub fn set_focus(&self, position: [f32; 3]) {
        for (slot, value) in self.inner.focus.iter().zip(position) {
            slot.store(value.to_bits(), Ordering::Relaxed);
        }
        self.inner.focus_set.store(true, Ordering::Relaxed);
    }

    /// The last focus the editor gave, or `None` before the first one.
    pub fn focus(&self) -> Option<[f32; 3]> {
        if !self.inner.focus_set.load(Ordering::Relaxed) {
            return None;
        }
        let mut out = [0f32; 3];
        for (o, slot) in out.iter_mut().zip(&self.inner.focus) {
            *o = f32::from_bits(slot.load(Ordering::Relaxed));
        }
        out.iter().all(|v| v.is_finite()).then_some(out)
    }

    /// **Tell the session where our character root is.**
    ///
    /// Written by the editor every frame the local character exists; read by the
    /// session's 20 ms tick and encoded into a `(4, 6)` root frame.
    ///
    /// `rotation` is rove's row-major 3×3, the same convention `Xform::from_cframe`
    /// reads. `root` is `(scope << 32) | index` because that is how the wire names
    /// an instance. A pose with a zero root or a non-finite number is refused
    /// here and never reaches the encoder: a frame the server cannot place is
    /// worse than no frame, because it moves a character to a nonsense position
    /// instead of leaving it where it was.
    pub fn set_character_pose(
        &self,
        root: u64,
        position: [f32; 3],
        rotation: [f64; 9],
        velocity: [f64; 3],
        grounded: bool,
    ) -> bool {
        self.set_character_pose_with_state_at(
            root,
            position,
            rotation,
            velocity,
            grounded,
            if grounded { 8 } else { 5 },
            std::time::Instant::now(),
        )
    }

    /// Publish a stepped character pose with its exact `Enum.HumanoidStateType`
    /// byte and the instant the physics step produced it.
    ///
    /// Re-publishing the exact same `produced_at` instant (for example on a UI
    /// frame that reused the previous play presentation while the worker is
    /// still stepping) does NOT re-arm the uplink, preventing duplicate frozen
    /// poses from being sent to the server with advancing wire timestamps.
    #[allow(clippy::too_many_arguments)]
    pub fn set_character_pose_with_state_at(
        &self,
        root: u64,
        position: [f32; 3],
        rotation: [f64; 9],
        velocity: [f64; 3],
        grounded: bool,
        humanoid_state: u8,
        produced_at: std::time::Instant,
    ) -> bool {
        if root == 0
            || humanoid_state > 18
            || !position.iter().all(|v| v.is_finite())
            || !rotation.iter().all(|v| v.is_finite())
            || !velocity.iter().all(|v| v.is_finite())
        {
            return false;
        }
        let pose = CharacterPose {
            root,
            position,
            rotation,
            velocity,
            grounded,
            humanoid_state,
        };
        match self.inner.pose.lock() {
            Ok(mut slot) => {
                if let Some(existing) = slot.as_ref() {
                    if existing.at == produced_at && existing.pose == pose {
                        return true;
                    }
                }
                *slot = Some(PoseSlot {
                    at: produced_at,
                    pose,
                    unsent: true,
                });
                true
            }
            Err(_) => false,
        }
    }

    /// Revoke an earlier pose immediately when the editor no longer owns the
    /// character; do not wait for the stale timeout before stopping sends.
    pub fn clear_character_pose(&self) {
        if let Ok(mut slot) = self.inner.pose.lock() {
            *slot = None;
        }
    }

    /// The last pose, if one is younger than [`POSE_STALE_MS`].
    ///
    /// Non-consuming peek used by contact/event helpers and ownership checks.
    pub fn character_pose(&self) -> Option<CharacterPose> {
        let slot = self.inner.pose.lock().ok()?;
        let entry = (*slot)?;
        (entry.at.elapsed() <= std::time::Duration::from_millis(POSE_STALE_MS)).then_some(entry.pose)
    }

    /// Consume the latest unsent character pose for the physics uplink,
    /// returning `(produced_at, pose)` so the sender stamps the frame with its
    /// true simulation time and never resends the same frozen pose across
    /// multiple 50 Hz ticks when frame rate is below 50 FPS.
    pub fn take_unsent_character_pose(&self) -> Option<(std::time::Instant, CharacterPose)> {
        let mut slot = self.inner.pose.lock().ok()?;
        let entry = slot.as_mut()?;
        if !entry.unsent || entry.at.elapsed() > std::time::Duration::from_millis(POSE_STALE_MS) {
            return None;
        }
        entry.unsent = false;
        Some((entry.at, entry.pose))
    }

    pub fn request_stop(&self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        self.inner.stopped.store(true, Ordering::Relaxed);
    }

    pub fn stop_requested(&self) -> bool {
        self.inner.stop.load(Ordering::Relaxed)
    }
}

impl std::fmt::Debug for LiveWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWorld")
            .field("pending", &self.pending())
            .field("dropped", &self.dropped())
            .field("stopped", &self.stop_requested())
            .finish()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn redirect_publish_take_once_and_summary_is_numeric_only() {
        let live = LiveWorld::new();
        assert!(live.take_redirect().is_none());
        let mut r = Redirect::application_close(4, 12, 34);
        r.reserved_server_access_code = Some("secret-code".into());
        live.publish_redirect(r);
        let taken = live.take_redirect().expect("redirect stored");
        assert_eq!(taken.reason_class, Some(12));
        assert_eq!(taken.reason_code, Some(34));
        assert_eq!(taken.summary(), "app-close class 12 code 34");
        assert!(live.take_redirect().is_none(), "consumed once");
        let closed = Redirect::connection_closed("peer_application_close", Some(7));
        assert_eq!(closed.summary(), "peer_application_close 7");
    }
    use super::*;

    fn create(id: &str) -> J {
        serde_json::json!({
            "kind": "create",
            "id": id,
            "node": {"class_name": "Part", "properties": {"Name": id}}
        })
    }

    fn counters(instances: usize) -> Counters {
        Counters {
            stage: "receive".into(),
            packets: 10,
            instances,
            ..Default::default()
        }
    }

    #[test]
    fn clearing_character_pose_revokes_it_immediately() {
        let live = LiveWorld::new();
        assert!(live.set_character_pose(
            7, [1.0, 2.0, 3.0],
            [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            [0.0; 3], true,
        ));
        assert!(live.character_pose().is_some());
        live.clear_character_pose();
        assert!(live.character_pose().is_none());
    }

    #[test]
    fn batches_come_back_in_the_order_they_went_in() {
        let live = LiveWorld::new();
        live.publish(vec![create("a")], counters(1));
        live.publish(vec![create("b")], counters(2));
        let taken = live.take();
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].actions[0]["id"], "a");
        assert_eq!(taken[1].actions[0]["id"], "b");
        assert!(taken[0].published_at.unwrap() <= taken[1].published_at.unwrap());
    }

    #[test]
    fn initial_world_tag_is_queued_after_prior_actions_even_without_its_own_actions() {
        let live = LiveWorld::new();
        live.publish(vec![create("a")], counters(1));
        live.publish_with_initial_tag(Vec::new(), counters(1), true);
        live.publish(vec![create("b")], counters(2));
        let batches = live.take();
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].actions[0]["id"], "a");
        assert!(!batches[0].initial_world_tag);
        assert!(batches[1].actions.is_empty());
        assert!(batches[1].initial_world_tag);
        assert_eq!(batches[2].actions[0]["id"], "b");
        assert!(!batches[2].initial_world_tag);
    }

    #[test]
    fn replication_deadline_preserves_a_partial_batch_and_its_marker() {
        use std::time::{Duration, Instant};

        let live = LiveWorld::new();
        let expired = Instant::now();
        let next = || live.take_replication_step(Instant::now() + Duration::from_secs(1));
        live.publish_with_initial_tag(vec![create("a"), create("b")], counters(2), true);
        assert!(live.take_replication_step(expired).is_none());

        let first = next().unwrap();
        assert_eq!(first.action.unwrap()["id"], "a");
        assert!(first.completed.is_none());
        assert_eq!(live.pending(), 1);
        assert!(live.take_replication_step(expired).is_none());

        live.publish_with_initial_tag(Vec::new(), counters(2), true);
        live.publish(vec![create("c")], counters(3));
        let last = next().unwrap();
        assert_eq!(last.action.unwrap()["id"], "b");
        assert_eq!(last.published_at, first.published_at);
        let (counters, marker) = last.completed.unwrap();
        assert_eq!(counters.instances, 2);
        assert!(marker);

        let marker_only = next().unwrap();
        assert!(marker_only.action.is_none());
        assert!(marker_only.completed.unwrap().1);
        assert_eq!(next().unwrap().action.unwrap()["id"], "c");
        assert!(next().is_none());
    }

    #[test]
    fn bounded_chunks_preserve_order_partial_batches_and_markers() {
        use std::time::{Duration, Instant};
        let live = LiveWorld::new();
        live.publish_with_initial_tag(vec![create("a"), create("b"), create("c")], counters(3), true);
        live.publish_with_initial_tag(Vec::new(), counters(3), true);
        let deadline = || Instant::now() + Duration::from_secs(1);
        assert!(live.take_replication_chunk(deadline(), 0).is_none());
        assert!(live.take_replication_chunk(Instant::now(), 2).is_none());
        let a = live.take_replication_chunk(deadline(), 2).unwrap();
        assert_eq!(a.actions.iter().map(|v| v["id"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(a.completed.is_none());
        let b = live.take_replication_chunk(deadline(), 2).unwrap();
        assert_eq!(b.actions[0]["id"], "c");
        assert_eq!(a.published_at, b.published_at);
        assert!(b.completed.unwrap().1);
        let marker = live.take_replication_chunk(deadline(), 2).unwrap();
        assert!(marker.actions.is_empty() && marker.completed.unwrap().1);
        assert!(live.take_replication_chunk(deadline(), 2).is_none());
    }

    #[test]
    fn taking_empties_the_queue_and_the_second_take_is_empty() {
        let live = LiveWorld::new();
        live.publish(vec![create("a")], counters(1));
        assert_eq!(live.pending(), 1);
        assert_eq!(live.take().len(), 1);
        assert_eq!(live.pending(), 0);
        assert!(live.take().is_empty());
    }

    #[test]
    fn a_batch_with_no_actions_still_moves_the_counters() {
        let live = LiveWorld::new();
        live.publish(Vec::new(), counters(7));
        assert_eq!(live.pending(), 0, "nothing to apply");
        assert_eq!(live.counters().instances, 7, "but the overlay moved");
    }

    #[test]
    fn a_renderer_that_falls_behind_is_counted_not_grown() {
        let live = LiveWorld::new();
        for i in 0..(BATCH_BACKLOG + 3) {
            live.publish(vec![create(&format!("p{i}"))], counters(i));
        }
        assert_eq!(live.pending(), BATCH_BACKLOG, "the queue is bounded");
        assert_eq!(live.dropped(), 3, "and the loss is counted");
        // The newest survived: dropping the oldest keeps what is on screen.
        let taken = live.take();
        let last = taken.last().expect("a batch");
        assert_eq!(last.actions[0]["id"], format!("p{}", BATCH_BACKLOG + 2));
    }

    #[test]
    fn backlog_sheds_pure_set_batches_before_dropping_creates() {
        let live = LiveWorld::new();
        live.publish(vec![create("hero")], counters(0));
        // Use a non-spatial field so `coalesce_spatial_sets` does not drop
        // empty/superseded spatial batches before the backlog cap is reached.
        let set_action = serde_json::json!({"kind": "set", "id": "hero", "fields": {"Transparency": 0.5}});
        for i in 1..BATCH_BACKLOG {
            live.publish(vec![set_action.clone()], counters(i));
        }
        // Queue is now full: 1 create + (BATCH_BACKLOG - 1) set-only batches.
        // Publishing one more create must evict an old set batch, keeping "hero".
        live.publish(vec![create("newest")], counters(BATCH_BACKLOG));
        assert_eq!(live.pending(), BATCH_BACKLOG);
        assert_eq!(live.dropped(), 1);
        let taken = live.take();
        assert_eq!(taken.first().unwrap().actions[0]["id"], "hero");
        assert_eq!(taken.last().unwrap().actions[0]["id"], "newest");
    }

    #[test]
    fn pinned_session_code_is_per_handover_and_disabled_initially() {
        let first = LiveWorld::new();
        let other_thread = first.clone();
        let second = LiveWorld::new();
        assert!(!first.pinned_session_code());
        assert!(!second.pinned_session_code());
        other_thread.authorize_pinned_session_code();
        assert!(first.pinned_session_code());
        assert!(!second.pinned_session_code());
    }

    #[test]
    fn character_animation_batch_is_bounded_and_session_scoped() {
        let live = LiveWorld::new();
        let other = LiveWorld::new();
        let make = |id: &str| CharacterAnimation { animator: "1:5".into(), id: id.into(), playing: true,
            fade: 0.1, weight: 1.0, speed: 1.0, time: 0.0, priority: 2, looped: true, mask: 81 };
        assert!(live.queue_character_animations(vec![make("rbxassetid://123"), make("rbxassetid://456")]).is_ok());
        assert!(other.take_client_remotes().is_empty());
        let queued = live.take_client_remotes();
        assert!(matches!(&queued[0], ClientRemote::CharacterAnimation(v) if v.len() == 2 && v[0].id == "rbxassetid://123"));
        assert!(live.queue_character_animations(vec![make("")]).is_err());
        assert!(live.queue_character_animations(vec![make("x"); 65]).is_err());
        let mut invalid = make("x"); invalid.speed = f32::NAN;
        assert!(live.queue_character_animations(vec![invalid]).is_err());
        assert!(live.take_client_remotes().is_empty(), "invalid batches are never partially queued");
    }

    #[test]
    fn remote_event_queue_is_session_scoped_bounded_and_fifo() {
        let first = LiveWorld::new();
        let second = LiveWorld::new();
        let event = |n| ServerEvent { node: "1:2".into(), arguments: vec![serde_json::json!(n)], unreliable: false };
        for n in 0..256 { first.queue_remote_event(event(n)).unwrap(); }
        assert!(first.queue_remote_event(event(256)).is_err());
        assert_eq!(second.pending_remote_events(), 0);
        let batch = first.take_client_remotes();
        assert_eq!(batch.len(), 64);
        assert!(matches!(&batch[0], ClientRemote::Event(e) if e.arguments == vec![serde_json::json!(0)]));
        assert!(matches!(&batch[63], ClientRemote::Event(e) if e.arguments == vec![serde_json::json!(63)]));
        first.request_stop();
        assert!(first.queue_remote_event(event(999)).is_err());
    }

    #[test]
    fn observed_contacts_are_bounded_and_session_scoped() {
        let live = LiveWorld::new();
        let other = LiveWorld::new();
        let c = ContactTransition { part: "1:2".into(), other: "1:3".into(), listener: "1:4".into(), began: true };
        assert!(live.queue_contacts(vec![]).is_err());
        assert!(live.queue_contacts(vec![c.clone(); 65]).is_err());
        live.queue_contacts(vec![c]).unwrap();
        assert!(other.take_client_remotes().is_empty());
        assert!(matches!(&live.take_client_remotes()[0], ClientRemote::Contacts(c) if c.len() == 1 && c[0].began));
        live.request_stop();
        assert!(live.queue_contacts(vec![ContactTransition { part: "1:2".into(), other: "1:3".into(), listener: "1:4".into(), began: false }]).is_err());
    }

    #[test]
    fn humanoid_state_queue_is_session_local_and_ordered() {
        let first = LiveWorld::new();
        let other = LiveWorld::new();
        first.queue_humanoid_state("1:3".into(), "1:4".into(), 8).unwrap();
        first.queue_humanoid_state("1:3".into(), "1:4".into(), 15).unwrap();
        assert!(first.queue_humanoid_state("x".repeat(33), "1:4".into(), 15).is_err());
        assert!(other.take_client_remotes().is_empty());
        let batch = first.take_client_remotes();
        assert!(matches!(&batch[0], ClientRemote::HumanoidState { state: 8, .. }));
        assert!(matches!(&batch[1], ClientRemote::HumanoidState { state: 15, .. }));
        first.request_stop();
        assert!(first.queue_humanoid_state("1:3".into(), "1:4".into(), 8).is_err());
    }

    #[test]
    fn confirmed_reset_is_bounded_session_local_and_ordered() {
        let first = LiveWorld::new();
        let other = LiveWorld::new();
        first.queue_remote_event(ServerEvent { node: "1:4".into(), arguments: vec![], unreliable: false }).unwrap();
        first.queue_character_reset("1:12".into()).unwrap();
        assert!(first.queue_character_reset("x".repeat(33)).is_err());
        assert!(other.take_client_remotes().is_empty());
        let batch = first.take_client_remotes();
        assert!(matches!(&batch[0], ClientRemote::Event(_)));
        assert!(matches!(&batch[1], ClientRemote::ResetCharacter(id) if id == "1:12"));
        assert!(first.take_client_remotes().is_empty());
        first.request_stop();
        assert!(first.queue_character_reset("1:12".into()).is_err());
    }

    #[test]
    fn calls_and_events_keep_fifo_and_have_session_local_active_tokens() {
        let first = LiveWorld::new();
        let second = LiveWorld::new();
        first.set_active_invokes(std::collections::HashSet::from([12]));
        assert!(first.active_invokes().contains(&12));
        assert!(second.active_invokes().is_empty());
        first.queue_server_call(ServerCall { node: "1:3".into(), request_id: 12, arguments: vec![] }).unwrap();
        first.queue_remote_event(ServerEvent { node: "1:4".into(), arguments: vec![], unreliable: false }).unwrap();
        let batch = first.take_client_remotes();
        assert!(matches!(&batch[0], ClientRemote::Call(call) if call.request_id == 12));
        assert!(matches!(&batch[1], ClientRemote::Event(_)));
        assert!(second.take_client_remotes().is_empty());
    }

    #[test]
    fn stop_is_asked_and_answered_across_threads() {
        let live = LiveWorld::new();
        let worker_side = live.clone();
        assert!(!worker_side.stop_requested());
        live.request_stop();
        assert!(worker_side.stop_requested());
    }

    #[test]
    fn overlay_includes_time_sync_replies_and_requests() {
        let counters = Counters { sync_replies: 3, sync_requests: 5, ..Default::default() };
        assert!(counters.line().contains("sync 3/5"), "{}", counters.line());
    }

    #[test]
    fn a_stalled_write_is_named_on_the_line() {
        // The freeze the reviewer saw was a loop waiting on one write, so this
        // is that fault's only visible form: the overlay's own words. A healthy
        // session must say nothing about it.
        let mut counters = Counters {
            stage: "receive".into(),
            packets: 9,
            instances: 3,
            ..Default::default()
        };
        assert_eq!(counters.writes_stalled, 0);
        assert!(!counters.line().contains("stalled"), "{}", counters.line());
        counters.writes_stalled = 2;
        let line = counters.line();
        assert!(line.contains("2 write(s) stalled"), "{line}");
        // And the argument count of the format string still matches: a lost
        // placeholder prints the next value in the wrong place, which is how
        // the seconds once went missing from this line.
        assert!(line.contains(" · 0 s · "), "the seconds are still where they go: {line}");
    }

    #[test]
    fn a_stalled_session_is_named_as_one() {
        let stalled = Counters {
            stage: "receive".into(),
            packets: 1353,
            instances: 0,
            ..Default::default()
        };
        assert!(stalled.stalled());
        assert!(stalled.line().contains("1353"), "{}", stalled.line());
        assert!(!counters(1).stalled(), "a world with instances is not stalled");
    }

    #[test]
    fn coalesces_superseded_spatial_sets_under_backlog_without_crossing_barriers() {
        let live = LiveWorld::new();
        // Publish 24 batches of continuous spatial updates with an event barrier
        // and an edge-triggered non-spatial property (`Playing`) in the middle.
        for i in 0..10u32 {
            live.publish(
                vec![serde_json::json!({
                    "kind": "set",
                    "id": "1:5",
                    "fields": {"CFrame": i, "AssemblyLinearVelocity": [i, 0, 0]}
                })],
                counters(i as usize),
            );
        }
        // Edge-triggered sound toggle must never be dropped.
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:9", "fields": {"Playing": false}})],
            counters(10),
        );
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:9", "fields": {"Playing": true}})],
            counters(11),
        );
        // Causal event barrier: spatial state before the event must stay intact.
        live.publish(
            vec![serde_json::json!({"kind": "event", "id": "1:2", "name": "Fire", "arguments": []})],
            counters(12),
        );
        for i in 13..32u32 {
            live.publish(
                vec![serde_json::json!({
                    "kind": "set",
                    "id": "1:5",
                    "fields": {"CFrame": i, "AssemblyLinearVelocity": [i, 0, 0]}
                })],
                counters(i as usize),
            );
        }
        // Coalescing triggered at >= 16 batches: dropped older CFrame duplicates,
        // kept the pre-event CFrame (9), both Playing toggles, the event, and
        // the latest post-event CFrame (31).
        assert_eq!(live.dropped(), 0, "coalescing must not count as dropped batches");
        let actions: Vec<J> = live.take().into_iter().flat_map(|b| b.actions).collect();
        let cframes: Vec<u64> = actions
            .iter()
            .filter_map(|a| a.get("fields")?.get("CFrame")?.as_u64())
            .collect();
        assert_eq!(cframes.first().copied(), Some(9), "pre-event latest CFrame preserved: {cframes:?}");
        assert_eq!(cframes.last().copied(), Some(31), "post-event latest CFrame preserved: {cframes:?}");
        assert!(cframes.len() <= 8, "duplicate spatial updates should be collapsed: {cframes:?}");
        let playings: Vec<bool> = actions
            .iter()
            .filter_map(|a| a.get("fields")?.get("Playing")?.as_bool())
            .collect();
        assert_eq!(playings, vec![false, true], "edge-triggered Playing writes must never coalesce");
        assert!(actions.iter().any(|a| a["kind"] == "event"), "event barrier preserved");
    }

    #[test]
    fn coalesces_physics_fields_without_dropping_authoritative_cframe_or_partial_batch() {
        let live = LiveWorld::new();
        // Front batch has two actions; partially consume the first so `partial = true`.
        live.publish(
            vec![
                serde_json::json!({"kind": "set", "id": "1:5", "fields": {"CFrame": 100}}),
                serde_json::json!({"kind": "set", "id": "1:5", "fields": {"CFrame": 101}}),
            ],
            counters(0),
        );
        let step = live
            .take_replication_step(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .expect("first step");
        assert_eq!(step.action.unwrap()["fields"]["CFrame"], 100);
        assert!(step.completed.is_none(), "front batch should now be partial");

        // Publish an authoritative reliable 0x83 CFrame (no _physics_fields),
        // followed by 20 datagram physics CFrames tagged with _physics_fields.
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:5", "fields": {"CFrame": 200}})],
            counters(1),
        );
        for i in 1..=28u32 {
            live.publish(
                vec![serde_json::json!({
                    "kind": "set",
                    "id": "1:5",
                    "_physics_fields": ["ReplicationPV", "CFrame"],
                    "fields": {"CFrame": 300 + i}
                })],
                counters(1 + i as usize),
            );
        }

        let actions: Vec<J> = live.take().into_iter().flat_map(|b| b.actions).collect();
        let cframes: Vec<u64> = actions
            .iter()
            .filter_map(|a| a.get("fields")?.get("CFrame")?.as_u64())
            .collect();
        assert_eq!(cframes.first().copied(), Some(101), "partial front batch preserved: {cframes:?}");
        assert!(cframes.contains(&200), "authoritative non-physics CFrame never dropped by _physics_fields: {cframes:?}");
        assert_eq!(cframes.last().copied(), Some(328), "latest datagram CFrame kept: {cframes:?}");
        assert!(
            actions.iter().all(|a| !a["fields"].as_object().unwrap().is_empty()),
            "empty _physics_fields skeletons must be removed: {actions:?}"
        );
        assert!(cframes.len() <= 8, "duplicate _physics_fields batches must collapse: {cframes:?}");
    }

    #[test]
    fn non_spatial_set_is_barrier_and_shedding_prefers_physics_sets() {
        let live = LiveWorld::new();
        // Pre-anchor CFrame (1) -> CFrame (2) -> Anchored=true -> CFrame (3..22)
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:7", "fields": {"CFrame": 1}})],
            counters(0),
        );
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:7", "fields": {"CFrame": 2}})],
            counters(1),
        );
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:7", "fields": {"Anchored": true}})],
            counters(2),
        );
        for i in 3..25u32 {
            live.publish(
                vec![serde_json::json!({"kind": "set", "id": "1:7", "fields": {"CFrame": i}})],
                counters(i as usize),
            );
        }
        let actions: Vec<J> = live.take().into_iter().flat_map(|b| b.actions).collect();
        let cframes: Vec<u64> = actions
            .iter()
            .filter_map(|a| a.get("fields")?.get("CFrame")?.as_u64())
            .collect();
        assert_eq!(cframes.first().copied(), Some(2), "pre-Anchored CFrame preserved: {cframes:?}");
        assert_eq!(cframes.last().copied(), Some(24), "post-Anchored latest CFrame preserved: {cframes:?}");

        // Shedding tier order: _physics_fields spatial < pure spatial < non-structural set < structural set < create.
        let mut q = std::collections::VecDeque::new();
        let push = |q: &mut std::collections::VecDeque<QueuedBatch>, action: J, partial: bool| {
            q.push_back(QueuedBatch {
                actions: vec![action].into(),
                counters: counters(0),
                initial_world_tag: false,
                partial,
                published_at: std::time::Instant::now(),
            });
        };
        push(&mut q, serde_json::json!({"kind": "set", "id": "1:1", "_physics_fields": ["CFrame"], "fields": {"CFrame": 0}}), true);
        push(&mut q, create("hero"), false);
        push(&mut q, serde_json::json!({"kind": "set", "id": "1:1", "fields": {"Parent": "1:0"}}), false);
        push(&mut q, serde_json::json!({"kind": "set", "id": "1:1", "fields": {"Transparency": 0.5}}), false);
        push(&mut q, serde_json::json!({"kind": "set", "id": "1:1", "fields": {"CFrame": 1}}), false);
        push(&mut q, serde_json::json!({"kind": "set", "id": "1:1", "_physics_fields": ["CFrame"], "fields": {"CFrame": 2}}), false);

        // Tier 1 picks index 5 (non-partial _physics_fields), never partial index 0.
        assert_eq!(shed_victim_index(&q), 5);
        q.remove(5);
        // Tier 2 picks index 4 (pure spatial).
        assert_eq!(shed_victim_index(&q), 4);
        q.remove(4);
        // Tier 3 picks index 3 (non-structural Transparency).
        assert_eq!(shed_victim_index(&q), 3);
        q.remove(3);
        // Tier 4 picks index 2 (structural Parent set).
        assert_eq!(shed_victim_index(&q), 2);
        q.remove(2);
        // Tier 5 picks index 1 (create), still skipping partial index 0.
        assert_eq!(shed_victim_index(&q), 1);
    }

    #[test]
    fn datagram_physics_coalesces_across_unrelated_events_while_preserving_reliable_barriers() {
        let live = LiveWorld::new();
        // Reliable 0x83 CFrame on 1:6 before an event must stay intact across
        // the event barrier, while interleaved unreliable _physics_fields on
        // 1:5 collapse across unrelated events/creates.
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:6", "fields": {"CFrame": 10}})],
            counters(0),
        );
        for i in 1..=12u32 {
            live.publish(
                vec![serde_json::json!({
                    "kind": "set",
                    "id": "1:5",
                    "_physics_fields": ["ReplicationPV", "CFrame"],
                    "fields": {"CFrame": i}
                })],
                counters(i as usize * 2 - 1),
            );
            live.publish(
                vec![serde_json::json!({
                    "kind": "event",
                    "id": format!("1:{}", 20 + i),
                    "name": "SoundSync",
                    "arguments": []
                })],
                counters(i as usize * 2),
            );
        }
        live.publish(
            vec![serde_json::json!({"kind": "set", "id": "1:6", "fields": {"CFrame": 99}})],
            counters(25),
        );
        let actions: Vec<J> = live.take().into_iter().flat_map(|b| b.actions).collect();
        let phys_cframes: Vec<u64> = actions
            .iter()
            .filter(|a| a.get("id").and_then(J::as_str) == Some("1:5"))
            .filter_map(|a| a.get("fields")?.get("CFrame")?.as_u64())
            .collect();
        let reliable_cframes: Vec<u64> = actions
            .iter()
            .filter(|a| a.get("id").and_then(J::as_str) == Some("1:6"))
            .filter_map(|a| a.get("fields")?.get("CFrame")?.as_u64())
            .collect();
        let events = actions.iter().filter(|a| a["kind"] == "event").count();
        assert_eq!(events, 12, "all reliable events must be preserved");
        assert_eq!(reliable_cframes, vec![10, 99], "reliable 0x83 CFrames must not cross event barriers");
        assert_eq!(phys_cframes.last().copied(), Some(12), "latest datagram physics CFrame preserved: {phys_cframes:?}");
        assert!(
            phys_cframes.len() <= 5,
            "unreliable _physics_fields should coalesce across unrelated events: {phys_cframes:?}"
        );
    }

    #[test]
    fn isr_replication_pv_and_motor6d_kinematics_coalesce_under_backlog() {
        let live = LiveWorld::new();
        assert!(live.oldest_batch_age().is_none());
        for i in 1..=14u32 {
            live.publish(
                vec![
                    serde_json::json!({
                        "kind": "set",
                        "id": "1:50",
                        "_physics_fields": ["ReplicationPV", "CFrame", "AssemblyLinearVelocity"],
                        "fields": {
                            "ReplicationPV": {"position": [i, 0, 0]},
                            "CFrame": i,
                            "AssemblyLinearVelocity": {"$vector3": [1.0, 0.0, 0.0]}
                        }
                    }),
                    serde_json::json!({
                        "kind": "set",
                        "id": "1:51",
                        "_physics_fields": ["ReplicateCurrentOffset6D", "ReplicateCurrentAngle6D"],
                        "fields": {
                            "ReplicateCurrentOffset6D": {"$vector3": [0.0, i as f64, 0.0]},
                            "ReplicateCurrentAngle6D": {"$vector3": [0.0, 0.1 * i as f64, 0.0]}
                        }
                    }),
                ],
                counters(i as usize),
            );
        }
        assert!(live.oldest_batch_age().is_some());
        let actions: Vec<J> = live.take().into_iter().flat_map(|b| b.actions).collect();
        let pv_writes: Vec<u64> = actions
            .iter()
            .filter(|a| a.get("id").and_then(J::as_str) == Some("1:50"))
            .filter_map(|a| a.get("fields")?.get("CFrame")?.as_u64())
            .collect();
        let motor_writes: usize = actions
            .iter()
            .filter(|a| a.get("id").and_then(J::as_str) == Some("1:51"))
            .count();
        assert_eq!(pv_writes.last().copied(), Some(14));
        assert!(
            pv_writes.len() <= 5,
            "ISR ReplicationPV+CFrame sets must coalesce instead of acting as barriers: {pv_writes:?}"
        );
        assert!(
            motor_writes <= 5,
            "ISR Motor6D ReplicateCurrent* sets must coalesce under backlog: {motor_writes}"
        );
    }
}
