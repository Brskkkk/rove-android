//! Joining an official Roblox server: the button, the report, and the world.
//!
//! This is the app's end of [`rustudio_join::join`]. It is deliberately small,
//! because the join itself is not here: the crate owns sign in, allocation, the
//! WebTransport dial, the five login packets and feeding the decoder. What this
//! module adds is the three things a person on a phone needs —
//!
//! 1. **A way to start one.** Start Page → *Play a place*, or `RUSTUDIO_JOIN`.
//! 2. **A report they can read.** Every stage, the one that failed, and the
//!    session's counters, drawn over the editor while it runs. The build's
//!    annotations can only carry what CI can compile; this is what a phone
//!    reports, and the reason the overlay is on.
//! 3. **The place itself.** When a session ends with a world in it, that world
//!    is installed into the editor — the same `Document` a place opened from a
//!    file becomes — so the three hundred things replication created are
//!    Explorer rows rather than a number in a log.
//!
//! Nothing here keeps or prints a credential: the cookie is read from the
//! account, handed to the crate's worker as a closure, and dropped there.

#![cfg(feature = "live")]

use std::time::{Duration, Instant};

use rbx_dom_weak::types::Variant;

use crate::app::Editor;

/// Place 1818 (*Baseplate*): a public place, so a join needs no special access,
/// and the one M2's acceptance names.
pub const DEFAULT_PLACE: u64 = 1818;

/// How long a session keeps reading after it logs in. Long enough to see a
/// world, short enough that a test run ends by itself.
const SESSION_SECONDS: u64 = 30;

/// Whether a finished session's world is worth installing by itself.
///
/// An auto-install of an empty world would replace whatever the person had
/// open with nothing, so this asks for instances; a session that only read a
/// schema and ended is reported, not installed.
fn world_worth_opening(stats: &rustudio_join::join::Stats) -> bool {
    stats.created > 0
}

/// The cookie as the app's own session holds it, for the join's worker.
///
/// Read inside the closure, on the worker thread, so the value exists only for
/// the sign-in step: `rustudio_account` keeps the store (the keyring), and this
/// crate keeps no copy.
fn cookie_source() -> impl FnOnce() -> Option<String> + Send + 'static {
    move || {
        let client = rustudio_core::assets::session_client()?;
        let client = client.lock().ok()?;
        let client = client.as_ref()?;
        Some(client.session.cookie().header())
    }
}

/// Public experience information is fetched off the frame thread. A receiver
/// belongs to exactly one join, so a late response cannot decorate a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JoinCreator {
    id: i64,
    kind: rustudio_account::cloud::CreatorKind,
}

enum JoinMetadataReply {
    Universe(u64),
    Details { name: String, creator: String, identity: Option<JoinCreator> },
    Icon(egui::ColorImage),
    Error(String),
}

fn public_json(url: &str) -> Result<serde_json::Value, String> {
    let mut response = rustudio_account::api::agent().get(url).call().map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("metadata HTTP {}", response.status().as_u16()));
    }
    let bytes = response.body_mut().with_config().limit(1024 * 1024).read_to_vec().map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn parse_join_details(data: &serde_json::Value, universe: u64) -> Option<(String, String, Option<JoinCreator>)> {
    let game = data.get("data")?.as_array()?.iter()
        .find(|v| v.get("id").and_then(|id| id.as_u64()) == Some(universe))?;
    let name = game.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let creator = game.pointer("/creator/name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let identity = (|| {
        let creator = game.get("creator")?;
        let id = creator.get("id")?.as_u64().and_then(|v| i64::try_from(v).ok()).filter(|v| *v > 0)?;
        let kind = match creator.get("type")?.as_str()? {
            "User" => rustudio_account::cloud::CreatorKind::User,
            "Group" => rustudio_account::cloud::CreatorKind::Group,
            _ => return None,
        };
        Some(JoinCreator { id, kind })
    })();
    Some((name, creator, identity))
}

fn join_metadata_worker(place: u64, tx: std::sync::mpsc::Sender<JoinMetadataReply>) {
    let result = (|| -> Result<(), String> {
        let mapping = public_json(&format!("https://apis.roblox.com/universes/v1/places/{place}/universe"))?;
        let universe = mapping.get("universeId").and_then(|v| v.as_u64()).filter(|n| *n > 0 && *n <= i64::MAX as u64)
            .ok_or_else(|| "no universe for place".to_string())?;
        if tx.send(JoinMetadataReply::Universe(universe)).is_err() { return Ok(()); }
        // Fetch the icon independently of game details: one failure must not
        // prevent the other result, and no authentication is sent to the CDN.
        let icon_tx = tx.clone();
        std::thread::spawn(move || {
            let icon = (|| -> Result<egui::ColorImage, String> {
                let url = rustudio_account::thumbs::url(&("GameIcon".into(), universe, 150))?;
                let mut response = rustudio_account::api::agent().get(&url).call().map_err(|e| e.to_string())?;
                if !response.status().is_success() { return Err(format!("icon HTTP {}", response.status().as_u16())); }
                let bytes = response.body_mut().with_config().limit(2 * 1024 * 1024).read_to_vec().map_err(|e| e.to_string())?;
                let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
                    .with_guessed_format().map_err(|e| e.to_string())?;
                let mut limits = image::Limits::default();
                limits.max_image_width = Some(2048);
                limits.max_image_height = Some(2048);
                limits.max_alloc = Some(16 * 1024 * 1024);
                reader.limits(limits);
                let img = reader.decode().map_err(|e| e.to_string())?.thumbnail(150, 150).to_rgba8();
                Ok(egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw()))
            })();
            if let Ok(icon) = icon { let _ = icon_tx.send(JoinMetadataReply::Icon(icon)); }
        });
        let data = public_json(&format!("https://games.roblox.com/v1/games?universeIds={universe}"))?;
        let (name, creator, identity) = parse_join_details(&data, universe)
            .ok_or_else(|| "experience details unavailable".to_string())?;
        let _ = tx.send(JoinMetadataReply::Details { name, creator, identity });
        Ok(())
    })();
    if let Err(error) = result { let _ = tx.send(JoinMetadataReply::Error(error)); }
}

/// A join the person started, and how it is going.
/// One line of the joining cover, and whether it is done, happening, or waiting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CoverStep {
    Done,
    Now,
    Waiting,
}

/// How long replication must be quiet before Play starts on the world.
///
/// `start_play_live` is seconds of synchronous work (`install_client_core`,
/// `Physics::new`, `start_core_scripts`) on the frame thread. Doing it *during*
/// the initial patch is what made a join look frozen and what let batches pile
/// up behind it; doing it in a gap between bursts is free. Half a second is
/// longer than the gap between a place's own patches and shorter than a person
/// would call a pause.
const LIVE_SETTLE_QUIET: Duration = Duration::from_millis(500);

/// Bound the quiet-period wait for a busy streaming server. This does not
/// bypass the initial JoinData marker or the authenticated local Player.
const LIVE_SETTLE_BOUND: Duration = Duration::from_secs(8);

/// The bootstrap cover fully obscures the editor viewport until live Play
/// starts. Defer building/drawing that hidden scene, but never suppress the
/// first live frame that hands the cover to CoreGui.
pub(crate) fn hide_live_bootstrap_scene(cover: bool, playing: bool, report_open: bool) -> bool {
    cover && !playing && !report_open
}

/// Stop starting replication actions after this much wall time in one frame.
const LIVE_DRAIN_BUDGET: Duration = Duration::from_micros(rustudio_core::mech::LIVE_DRAIN_BUDGET_US);

/// Under sustained replication, a fixed per-frame budget loses throughput as
/// frame rate falls. Give the ordered FIFO more time when it is backing up,
/// with a cap so replication cannot take an entire frame. A started action is
/// still allowed to finish after the deadline.
fn live_drain_budget(playing: bool, pending_batches: usize) -> Duration {
    // During the bootstrap the cover hides the world, so spend more of each
    // frame on the ordered FIFO when it is behind. Otherwise a large JoinData
    // can sit in memory for minutes while the network worker keeps producing.
    // Keep a finite cap and preserve every action and marker; this is not a
    // license to skip batches or declare the world loaded early.
    let multiplier = if !playing {
        match pending_batches {
            0..=63 => 4,
            64..=255 => 8,
            256..=511 => 12,
            _ => 16,
        }
    } else {
        // At 15–30 FPS on mobile, 3–6 replication batches arrive every frame
        // when RbxTransport is active. Starting at 2x (4 ms cap; unused time
        // returns immediately when the queue empties) and ramping smoothly
        // keeps inbound replication latency well below 100 ms instead of
        // starving behind a 2 ms floor.
        match pending_batches {
            0..=3 => 2,
            4..=11 => 3,
            12..=31 => 5,
            32..=127 => 7,
            128..=511 => 10,
            _ => 14,
        }
    };
    LIVE_DRAIN_BUDGET * multiplier
}

/// Escalates `live_drain_budget` when the oldest queued batch has waited past
/// Roblox 0.735's `ProcessPacketsJob` head-wait-time thresholds (40–120 ms),
/// preventing mobile frames at 15–25 FPS from hovering indefinitely at
/// 150–380 ms worker-to-editor queue lag while still keeping a strict wall cap.
fn live_drain_budget_for_age(
    playing: bool,
    pending_batches: usize,
    oldest_age: Option<Duration>,
) -> Duration {
    let base = live_drain_budget(playing, pending_batches);
    let Some(age) = oldest_age else { return base };
    let age_ms = age.as_millis();
    let age_multiplier = if !playing {
        if age_ms >= 500 {
            20
        } else if age_ms >= 200 {
            14
        } else {
            0
        }
    } else if age_ms >= 250 {
        12
    } else if age_ms >= 120 {
        8
    } else if age_ms >= 50 {
        4
    } else {
        0
    };
    base.max(LIVE_DRAIN_BUDGET * age_multiplier)
}

/// Give the default loading script time to animate away before the fallback.
const LOADING_SCREEN_GRACE: Duration = Duration::from_secs(3);

fn loading_guard_due(age: Option<Duration>) -> bool {
    age.is_some_and(|age| age >= LOADING_SCREEN_GRACE)
}

/// Decide using elapsed time, including on a frame where no batch arrived.
fn live_settled(
    first_age: Option<Duration>,
    last_age: Option<Duration>,
    initial_tag: bool,
    has_player: bool,
    has_character: bool,
    has_parts: bool,
) -> bool {
    let Some(first_age) = first_age else { return false };
    initial_tag && has_player && (first_age >= LIVE_SETTLE_BOUND
        || ((has_character || has_parts)
            && last_age.is_some_and(|age| age >= LIVE_SETTLE_QUIET)))
}

#[derive(Debug, PartialEq, Eq)]
enum LiveHandover {
    Wait,
    StartPlay,
    FinishLoading,
}

fn live_handover(settled: bool, playing: bool, loaded: bool, viewport_presented: bool) -> LiveHandover {
    if !settled || loaded {
        LiveHandover::Wait
    } else if !playing {
        LiveHandover::StartPlay
    } else if viewport_presented {
        LiveHandover::FinishLoading
    } else {
        // Let the first full-screen frame show CoreGui before Loaded can make
        // its loading script dismiss itself. This is a frame boundary, not an
        // extra timer or a wait for the character/streaming assets.
        LiveHandover::Wait
    }
}

/// Find this account's replicated Player before Play has set LocalPlayer.
fn replicated_local_player(
    doc: &rustudio_core::doc::Document,
    account_uid: Option<u64>,
) -> Option<rbx_dom_weak::types::Ref> {
    let players = doc.find_child(doc.dom.root_ref(), "Players")?;
    if let Some(Variant::Ref(player)) = doc.prop(players, "LocalPlayer") {
        if doc.exists(player) {
            return Some(player);
        }
    }
    let uid = account_uid?;
    doc.dom.get_by_ref(players)?.children().iter().copied().find(|&r| {
        doc.dom.get_by_ref(r).is_some_and(|instance| {
            if instance.class != "Player" {
                return false;
            }
            match instance.properties.get(&rbx_dom_weak::ustr("UserId")) {
                Some(Variant::Int64(n)) => u64::try_from(*n).ok() == Some(uid),
                Some(Variant::Int32(n)) => u64::try_from(*n).ok() == Some(uid),
                _ => false,
            }
        })
    })
}

/// The safety gates on a live handover are not interchangeable with a
/// timeout: make the actual missing prerequisite visible on the cover.
fn handover_wait_reason(initial_tag: bool, local_player: bool) -> Option<&'static str> {
    if !initial_tag { Some("waiting for the initial world marker") }
    else if !local_player { Some("waiting for your replicated player") }
    else { None }
}

/// What the cover draws this frame.
struct CoverPhase {
    steps: Vec<(String, CoverStep)>,
    note: Option<String>,
}

/// One line about `Workspace`: how many parts it has, and how many of them a
/// renderer and a physics solver can actually use.
///
/// The counts are the three ways a streamed part is useless without an error
/// anywhere: no `CFrame` (it is at the origin), no `Size` (it is a point), and
/// `Transparency >= 1` (it is there and invisible). `waiting_for_parent` is the
/// fourth: instances whose create named a parent that has not arrived, which is
/// a model that will never be in the tree.
fn workspace_summary(doc: &rustudio_core::doc::Document) -> String {
    let Some(ws) = doc.workspace() else {
        return "join world: no Workspace in the replicated document".to_string();
    };
    let (mut parts, mut framed, mut no_cframe, mut no_size, mut invisible) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for i in doc.dom.descendants_of(ws) {
        if !rustudio_core::doc::is_a(&i.class, "BasePart") || i.class == "Terrain" {
            continue;
        }
        parts += 1;
        let has = |name: &str| i.properties.contains_key(&rbx_dom_weak::ustr(name));
        if has("CFrame") {
            framed += 1;
        } else {
            no_cframe += 1;
        }
        if !has("Size") {
            no_size += 1;
        }
        if matches!(
            i.properties.get(&rbx_dom_weak::ustr("Transparency")),
            Some(rbx_dom_weak::types::Variant::Float32(t)) if *t >= 1.0
        ) {
            invisible += 1;
        }
    }
    format!(
        "join world: Workspace has {parts} BasePart(s): {framed} with a CFrame, \
         {no_cframe} without, {no_size} without Size, {invisible} fully transparent"
    )
}

/// The `Place` field's egui id: named so the focus can be given and taken
/// deliberately, which is the difference between a report a phone can read and
/// one with a soft keyboard over it.
const PLACE_FIELD_ID: &str = "join_place_field";

/// Bound the extra time spent waiting for experience identity when the world is
/// otherwise ready. A failed or slow metadata service must not block the join.
const UNIVERSE_LOOKUP_GRACE: Duration = Duration::from_secs(5);

fn wait_for_universe(pending: bool, elapsed: Duration) -> bool {
    pending && elapsed < UNIVERSE_LOOKUP_GRACE
}

/// Wall-clock frame spacing, not GPU time or server/network latency. A small
/// periodic summary helps distinguish device jank from sparse replicated poses.
#[derive(Default)]
struct LiveFrameTiming {
    start: Option<Instant>,
    previous: Option<Instant>,
    intervals: u32,
    slow: u32,
    worst: Duration,
    sections: Option<Vec<(&'static str, f64)>>,
    client_sample: Option<(f64, u64, f64)>,
    clipped_sample: Option<(f64, u64)>,
    gpu_sample: Option<(f64, u64)>,
    prompt_sample: Option<(f64, u64, u64)>,
    batch_count: u64,
    batch_age: Duration,
    batch_age_max: Duration,
    drain_batches_max: usize,
    drain_actions_max: usize,
    drain_wall_max: Duration,
}

impl LiveFrameTiming {
    fn observe_batch(&mut self, published: Instant, applied: Instant) {
        let age = applied.saturating_duration_since(published);
        self.batch_count += 1;
        self.batch_age += age;
        self.batch_age_max = self.batch_age_max.max(age);
    }

    fn observe_drain(&mut self, batches: usize, actions: usize, wall: Duration) {
        self.drain_batches_max = self.drain_batches_max.max(batches);
        self.drain_actions_max = self.drain_actions_max.max(actions);
        self.drain_wall_max = self.drain_wall_max.max(wall);
    }

    fn observe(&mut self, now: Instant) -> Option<(f64, f64, u32, u32)> {
        let Some(previous) = self.previous.replace(now) else {
            self.start = Some(now);
            return None;
        };
        let gap = now.saturating_duration_since(previous);
        self.intervals = self.intervals.saturating_add(1);
        self.slow += u32::from(gap > Duration::from_millis(50));
        self.worst = self.worst.max(gap);
        let elapsed = now.saturating_duration_since(self.start.unwrap_or(now));
        if elapsed < Duration::from_secs(10) { return None; }
        let result = (self.intervals as f64 / elapsed.as_secs_f64(), self.worst.as_secs_f64() * 1000.0, self.slow, self.intervals);
        self.start = Some(now);
        self.intervals = 0;
        self.slow = 0;
        self.worst = Duration::ZERO;
        Some(result)
    }
}

pub struct JoinWindow {
    pub open: bool,
    pub place_text: String,
    join: Option<rustudio_join::join::Join>,
    /// When the join was started.
    started: Option<Instant>,
    direct_place: Option<u64>,
    metadata_rx: Option<std::sync::mpsc::Receiver<JoinMetadataReply>>,
    metadata_universe: Option<u64>,
    /// Wait only briefly for the place-to-universe lookup before starting scripts.
    metadata_universe_pending: bool,
    metadata_wait_started: Option<Instant>,
    metadata_name: String,
    metadata_creator: String,
    creator_identity: Option<JoinCreator>,
    metadata_icon: Option<egui::TextureHandle>,
    /// A world already installed: the overlay then only shows the report, and
    /// closing it leaves the place open.
    pub installed: bool,
    /// The report shown as selectable text (the copy's fallback).
    pub show_text: bool,
    /// The cover is up from the tap until the live client is in.
    pub cover_until_played: bool,
    /// Whether the `Place` field should take focus this frame. `false` while a
    /// join's report is read on a touch device (the soft keyboard would cover
    /// it); set by the field itself being asked for, on a desk.
    pub place_focus: bool,
    /// A Cancel/Stop asked for on the cover, taken on the next frame so the
    /// click handler does not stop a join from inside its own draw.
    pub cancel_requested: bool,
    /// When the report was last copied, for the "copied" note.
    pub copied_at: Option<Instant>,
    /// The places this device has joined, newest first — the home page's cards
    /// (`crate::start_page::home`). Not persisted yet: a device's own record of
    /// what it played is enough for the card to be one tap.
    pub recent: Vec<crate::start_page::home::RecentJoin>,
    /// The session's counters as of the last handover (M3): the overlay draws
    /// these while the place keeps arriving, so a working session and a stalled
    /// one never look the same.
    pub live: Option<rustudio_join::live_world::Counters>,
    live_frame_timing: LiveFrameTiming,
    /// Main-thread work before Loaded; counts only local apply/replay time,
    /// not server streaming, rendering, or work on the join worker.
    live_apply_time: Duration,
    live_start_play_time: Duration,
    /// When `live` was last written to the console: one line a second, not one
    /// a frame.
    live_logged_at: Option<Instant>,
    /// When the world was last seen to change, and whether the load report has
    /// been written yet: the report describes a world that has stopped
    /// arriving, so it waits for a quiet moment rather than counting half a
    /// place.
    live_report_at: Option<Instant>,
    live_reported: bool,
    debug_live_dom: bool,
    /// The live handover, kept here (and not on `Join`) so the editor can hold
    /// it after the join object is dropped: a stopped join still has a world.
    pub(crate) live_world: Option<rustudio_join::live_world::LiveWorld>,
    /// The editor's own half of a live session's world (M3): the same `Live`
    /// the session applies with, so a delta means the same thing on both sides.
    /// `None` until a live join starts, and dropped when one stops.
    pub live_local: Option<rustudio_live::live::Live>,
    /// The one reader of rove's tagged values, for the editor's half.
    pub live_converter: rustudio_live::snapshot::ValueConverter,
    /// How many instance writes the editor's half has made: the number that
    /// says the two documents are in step, and that a session is *drawing*
    /// rather than merely receiving.
    pub live_applied: usize,
    /// The ordered initial JoinData marker reached the editor. Later
    /// replication may still arrive; this is not a final template snapshot.
    live_initial_tag: bool,
    /// Reliable remote events received before the client runtime exists.
    live_remote_pending: crate::live_remote::Pending,
    /// Local character Animator state last enqueued in this live session.
    live_animation_sent: rustudio_engine::anim_replicate::OwnerSent,
    /// The editor's own "Show Core UI" setting when a join turned it on, so it
    /// comes back afterwards (a Roblox client always draws CoreGui, but the
    /// editor's own setting is the person's). `None` = the join left it alone.
    pub core_gui_was: Option<bool>,
    /// A world was installed and the session it came from should be *played*:
    /// F5 is pressed on the tick after `set_document`, because Play reads the
    /// document and the join window must not hold the editor mutably while it
    /// asks for it.
    pub play_next_tick: bool,
    /// When client Play started, for the bounded pre-character cover.
    play_started_at: Option<Instant>,
    /// `DataModel.Loaded` has fired on the joined client (group 4).
    pub loaded: bool,
    /// Next periodic check after Loaded, including for a late CoreGui patch.
    loading_guard_at: Option<Instant>,
    /// The last time a replication batch was applied, for the settle rule: Play
    /// must start *between* bursts of the initial world, not in the middle of
    /// them (`LIVE_SETTLE_QUIET`).
    pub live_last_batch: Option<Instant>,
    /// When the first batch arrived at all, so a place that never goes quiet —
    /// or never sends a part — still enters Play (`LIVE_SETTLE_BOUND`).
    pub live_first_batch: Option<Instant>,
}

impl Default for JoinWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl JoinWindow {
    pub fn new() -> Self {
        Self {
            open: false,
            place_text: DEFAULT_PLACE.to_string(),
            join: None,
            started: None,
            direct_place: None,
            metadata_rx: None,
            metadata_universe: None,
            metadata_universe_pending: false,
            metadata_wait_started: None,
            metadata_name: String::new(),
            metadata_creator: String::new(),
            creator_identity: None,
            metadata_icon: None,
            installed: false,
            show_text: false,
            cover_until_played: false,
            place_focus: !cfg!(target_os = "android"),
            cancel_requested: false,
            copied_at: None,
            recent: Vec::new(),
            live: None,
            live_frame_timing: LiveFrameTiming::default(),
            live_apply_time: Duration::ZERO,
            live_start_play_time: Duration::ZERO,
            live_logged_at: None,
            live_report_at: None,
            live_reported: false,
            debug_live_dom: false,
            live_world: None,
            live_local: None,
            live_converter: Default::default(),
            live_applied: 0,
            live_initial_tag: false,
            live_remote_pending: Default::default(),
            live_animation_sent: Default::default(),
            core_gui_was: None,
            play_next_tick: false,
            play_started_at: None,
            loaded: false,
            loading_guard_at: None,
            live_last_batch: None,
            live_first_batch: None,
        }
    }

    pub fn running(&self) -> bool {
        self.join.as_ref().is_some_and(|join| join.running())
    }

    /// Direct joins must not inherit a Team Create identity. The place is
    /// known immediately; universe resolution is asynchronous.
    pub(crate) fn direct_join_ids(&self) -> Option<(u64, u64)> {
        Some((self.metadata_universe.unwrap_or(0), self.direct_place?))
    }

    /// Wait from the first otherwise-ready frame, not from the join tap.
    fn waiting_for_universe(&mut self, now: Instant) -> bool {
        if !self.metadata_universe_pending { return false; }
        let started = *self.metadata_wait_started.get_or_insert(now);
        wait_for_universe(true, now.saturating_duration_since(started))
    }

    /// The place id typed into the window.
    fn place(&self) -> Option<u64> {
        self.place_text.trim().parse().ok()
    }
}

impl Editor {
    /// Populate the real experience owner's identity, not the joining user.
    /// Before client startup write the replicated document; afterwards go
    /// through the runtime so property-change listeners are notified.
    pub(crate) fn apply_direct_join_creator(&mut self) {
        if self.join_win.direct_place.is_none() || !self.join_win.running() { return; }
        let Some(creator) = self.join_win.creator_identity else { return };
        let root = self.game.doc.dom.root_ref();
        let kind = Variant::Enum(rbx_dom_weak::types::Enum::from_u32(creator.kind.enum_value()));
        if self.game.play.is_some() {
            self.game.with_live_client(|rt| {
                rt.apply_prop(root, "CreatorId", Variant::Int64(creator.id));
                rt.apply_prop(root, "CreatorType", kind);
            });
        } else if let Some(instance) = self.game.doc.dom.get_by_ref_mut(root) {
            instance.properties.insert(rbx_dom_weak::ustr("CreatorId"), Variant::Int64(creator.id));
            instance.properties.insert(rbx_dom_weak::ustr("CreatorType"), kind);
        }
    }

    /// **Where this client stands**, for `ReplicationFocus`.
    ///
    /// The local character's root part, if a character has resolved: a
    /// streaming server sends the parts around this point, so following the
    /// character is what keeps a walked-away client from being streamed the
    /// region it left. `None` before there is one, and the camera answers then.
    ///
    /// Read from the live document rather than the gameplay state because this
    /// is the same `Document` the session's deltas are applied to: the root's
    /// `CFrame` is exactly what the server last said, or what the local
    /// simulation last wrote.
    fn character_focus(&self) -> Option<glam::Vec3> {
        character_focus_in(&self.game.doc)
    }

    /// Keep a live session's world in front of the person who joined (M3).
    ///
    /// Discard frame pacing history when the viewport is not visible.
    pub(crate) fn reset_live_frame_timing(&mut self) {
        self.join_win.live_frame_timing = LiveFrameTiming::default();
    }

    /// Called every frame from the editor's own frame, whether or not the join
    /// window is open — closing the window must not stop the place arriving, and
    /// a world that only moved while a window was drawn would freeze the moment
    /// someone started playing.
    ///
    /// What arrives is a batch of rove's journal actions, and it is applied here
    /// with the same `Live` the session applies to its own copy. That is the
    /// whole design: two documents, one delta stream, one implementation of what
    /// a delta means. The instances written here are **marked**, so `Scene::sync`
    /// redraws them and nothing else. `mark_all()` is never called on this path:
    /// a full rebuild every frame is the opposite of a live session.
    pub fn live_join_frame(&mut self) {
        // The channel is cloned out in its own statement, so the borrow of
        // `join_win` ends here: everything below writes to the editor, and a
        // live borrow of the window would forbid it.
        let Some(live) = self
            .join_win
            .join
            .as_ref()
            .and_then(|join| join.live())
        else {
            return;
        };
        // Stop can restore the editor's document before the network worker has
        // finished shutting down. Never apply that worker's queued world to the
        // restored document or restart the handover after the user left.
        if live.stop_requested() {
            return;
        }
        // The handover is an ordered delta stream, not a snapshot. Once a
        // batch is lost, a create or the JoinData marker may never arrive
        // again: waiting for Play can hang forever, and proceeding with an
        // incomplete world would be unsafe. Stop and expose the report instead.
        let dropped = live.dropped();
        if dropped != 0 {
            live.request_stop();
            crate::live_remote::fail_active_invokes(&mut self.game, "Live world updates were lost");
            self.join_win.cover_until_played = false;
            self.join_win.play_next_tick = false;
            self.join_win.open = true;
            self.join_win.show_text = true;
            self.error(format!("join: lost {dropped} world update batch(es); the live world is incomplete. Stop and retry the join."));
            return;
        }
        if !cfg!(feature = "public-release") && !self.join_win.cover_until_played
            && self.game.play.as_ref().is_some_and(|p| p.mode == rustudio_engine::runtime::RunMode::Client)
        {
            // Keep our own snapshots rather than draining benchmark totals.
            // The display thread can also receive gameplay-worker scopes.
            // Wall durations include waits and overlap when nested; they are
            // not GPU timings or additive CPU costs.
            const SECTIONS: &[&str] = &[
                "frame", "live_apply_ordered", "live_replay", "live_buffer_record", "live_buffer_draw", "play_tick",
                "p1_streamed_scan", "p1_streamed_incremental", "p1_streamed_claim", "p1_physics_sync", "ps_marks", "ps_build",
                "p2_character", "p3_physics_step", "p3_physics_publish", "physics_solve", "physics_join_wall", "physics_solve_worker",
                "ph_joints", "ph_movers", "ph_ropes_springs", "ph_humanoid_forces", "ph_world_step",
                // ph_joints' three parts: applying the joints, pruning ropes and the
                // solver's connector sync (physics_joints.rs). Without them a
                // streaming map's 14 ms ph_joints says nothing about which.
                "pj_apply_joints", "pj_prune_ropes", "pj_studio_constraints",
                // What is left of pj_studio_constraints once the full read is
                // gone: the descriptions a frame did re-read (pj_refresh) and
                // the per-connector hand-over to the solver (pj_keep).
                "pj_refresh", "pj_keep",
                // Why pj_studio_constraints re-read every constraint this window
                // (a streaming client adds bodies, and that alone used to be a
                // full read), and how many joints and dirty reads it took.
                // Counts, not ms. sj_add_only counts the frames that added
                // bodies without removing any and so re-read only the
                // descriptions still without a live body
                // (sj_add_only_reads); with sj_full_bodies at zero and
                // sj_add_only moving, no frame re-reads the whole graph.
                "sj_full_reads", "sj_full_new", "sj_full_bodies", "sj_full_refs", "sj_joints", "sj_dirty",
                "sj_add_only", "sj_add_only_reads",
                "sv_collide", "sv_gather", "sv_islands", "sv_solve", "sv_integrate", "sv_body_gather", "sv_sleep_pre", "sv_contact_gather", "sv_sleep_post",
                // The joint gather inside a tick (per tick, unlike the per-frame
                // pj_studio_constraints): the part of ph_joints the report could not see.
                "sv_joints",
                "physics_frame_ticks", "p6_client_lua", "p6a_prep", "p6b_lua", "p6b_mirror", "p6b_layout_changes",
                "p6b_input_events", "p6b_touch_humanoid", "p6b_gamepad_keys", "p6b_heartbeat_fire", "p6b_render_fire", "p6b_render_dispatch",
                "p6b_rt_step", "rt_domains_step", "rt_dispatch1", "rt_timers", "rt_dispatch2",
                // rt_dispatch1's and rt_dispatch2's rounds: starting threads,
                // running deferred ones, firing signals (runtime.rs `dispatch`).
                "dis_start", "dis_immediate", "dis_deferred", "dis_events",
                // Every `dispatch` call in the frame and their total: a frame makes
                // three (inside the step, after the render events, and at its end),
                // so the `dis_*` accumulates are shared and belong to none of them.
                "dis_all", "dis_calls",
                // Handlers other threads made run at once, inside a step (not
                // only inside dispatch): a live frame's Changed/attribute fires.
                // sig_fires: how many fires the flush queued (a count; the ms
                // over it is the per-fire cost of the loop).
                "sig_flush", "sig_fires",
                // sig_flush's own guest work: the `\0` frame hooks the runtime
                // queues (domains::anim::run_hook) run inside the flush, are not
                // fires, and so are not in sig_fires. A 20-34 ms sig_flush with
                // sig_fires=0 is one of these, and without the names the report
                // could only say "the flush" — the largest single item in a live
                // frame was unattributed.
                "animate_step", "tween_step",
                // animate_step's parts, and the track stepper's: how much of the
                // 20-34 ms flush is the collector's bookkeeping, how much is
                // posing (and whether any of the posing even reached the worker
                // pool — anim_keyframes_parallel only opens when it does).
                "animator", "anim_tracks_advance", "anim_tracks_pose", "anim_keyframes_parallel",
                "dstep_pages", "dstep_web_social", "dstep_avatar", "dstep_data", "dstep_anim", "dstep_world",
                // (every domain `domains::step` runs, and what the chat step spends
                // its time on: a second capture's fastest frames lost 18-19 ms of
                // rt_domains_step to dstep_gui_input's StyleRules/prompts and 11-17 ms
                // to dstep_players_chat, which without these names is invisible.)
                "dstep_geometry", "dstep_gui_input", "dstep_media", "dstep_services", "dstep_players_chat",
                "pc_ensure_ui", "pc_core_active", "pc_tcs_enabled", "pc_service_validate", "pc_service_rescan",
                "pc_version_validate", "pc_other_chat", "pc_suppress", "pc_default_enum", "pc_ui_step", "pc_chat_scan",
                "dstep_assets_cloud", "dstep_testing",
                // These are sums of KiB and decline indicators, not durations.
                "pc_heap_before_kib", "pc_heap_after_kib", "pc_heap_decrease",
                // Sums of per-sync candidate counts, not milliseconds.
                "ss_full_parts", "ss_moved_parts", "ss_restyled_parts", "sd_resolve_parts", "ss_dep_physics_skipped", "ss_dep_pose_skipped", "skin_rig_full_scans",
                // What the journal marks were, and so why those counts are what
                // they are: typed marks by result, tree marks, and how many parts
                // each kind re-read (scene.rs `apply`).
                "ss_marks_typed", "ss_marks_trees", "ss_marks_moved", "ss_marks_styled", "ss_marks_full", "ss_marks_other",
                "input_step_client", "input_prune", "input_styles", "input_styles_rules",
                "input_styles_index", "input_styles_match", "input_styles_apply", "input_style_watch_reset",
                "input_prompts", "input_prompt_start", "input_prompt_holds", "input_prompt_context",
                "input_prompt_select", "input_prompt_publish", "input_prompt_service", "input_prompt_enabled",
                // prompt_context's three lookups (phases 32/34), so a costly
                // context phase names which lookup pays.
                "input_prompt_player", "input_prompt_char", "input_prompt_camera",
                // The cell grid behind `select_prompts`, split from the loop
                // that filters its candidates: a 19 ms input_prompt_select over
                // forty tracked prompts (no candidates in range) is
                // input_prompt_candidates, and the counters say whether the
                // grid rebuilt over the whole Workspace (prompt_grid_rebuilds /
                // prompt_grid_scanned) or walked the frame's marks
                // (prompt_grid_marks / prompt_grid_dirty), and how many
                // candidates the loop then looked at (prompt_grid_candidates).
                "input_prompt_candidates", "prompt_grid_sync", "prompt_grid_rebuild", "prompt_grid_nearby",
                "prompt_grid_marks", "prompt_grid_dirty", "prompt_grid_candidates",
                "prompt_grid_rebuilds", "prompt_grid_scanned", "prompt_grid_found",
                // Frames whose prompt query was skipped outright because the
                // grid saw no prompt-relevant mark and the character stayed in
                // the same cell (the Lua side reuses its last candidate set).
                "prompt_grid_skips",
                "input_mouse", "input_focus", "input_topbar",
                "input_roots", "input_state", "input_fx", "input_inspect", "input_tracking",
                "input_tools", "input_tools_watch", "input_tools_player", "input_tools_character", "input_tools_find", "input_tools_events",
                "input_pages", "input_drags", "input_adorns", "input_touch_buttons",
                "p6c_requests", "p6d_client_joints", "p6e_client_physics",
                "scene_sync", "ss_marks", "ss_part_draw", "gui_draw", "viewport", "vp_input", "vp_scene_sync",
                "vp_pick", "vp_prepare", "vp_sync_draws", "sd_live_mesh", "sd_restyle", "sd_mesh_get", "sd_skin", "skin_lookup", "sd_texture", "sd_rest", "lighting", "env_probe", "vp_render",
                "render_static_rebuild", "r_occlusion", "r_static_cull", "r_per_frame_cull", "r_sort_upload",
                "r_scene_encode", "r_submit",
                // `r_finish` was scoped but never listed, so the frame report
                // could not say what `CommandEncoder::finish` costs here — the
                // half upstream's render thread exists to take off the main
                // thread. `render_thread_perform` is that thread's own time once
                // the hand-over is wired: without both names a split that does
                // nothing and a split that works look the same.
                "r_finish", "render_thread_perform", "render_thread_wait",
                // Weld replication evidence: which WeldConstraint properties
                // landed (state_int32: State decoded as the Int32 the offset's
                // active bit reads), how often a local re-derivation discarded a
                // received offset, and whether the property-set pose walk wrote
                // anything for a weld.
                "weld_set_state", "weld_state_int32", "weld_set_cframe0", "weld_set_endpoints",
                "weld_set_enabled", "weld_rejoin_clobber", "weld_pose_writes",
                // A streamed subtree's pose walk (the live create path; welds
                // arrive only in creation records, so the set counters stay 0
                // for them), and the server-emit pipeline: seen = the event
                // arrived, applied = it reached the effects queue, dropped =
                // `server_fx_request` refused it, split by reason (the id is
                // not an instance here / the instance is not an emitter /
                // the name is not modelled), each with a bounded log line.
                // Then the half after the queue: `fx_emit_lost` counts
                // requests the next frame could not simulate (the emitter was
                // gone, farther than FX_MAX_DIST, or had no host transform);
                // `fx_request_dropped` counts requests refused because this
                // document already had a full queue.
                "weld_entered_writes", "weld_snaps_activated",
                "fx_emit_seen", "fx_emit_applied", "fx_emit_dropped",
                "fx_emit_unresolved", "fx_emit_not_emitter", "fx_emit_unknown_name",
                "fx_emit_lost", "fx_request_dropped",
            ];
            let timing = &mut self.join_win.live_frame_timing;
            if timing.sections.is_none() {
                timing.sections = Some(SECTIONS.iter().map(|&name| (name, rustudio_core::bench::section_total(name).0)).collect());
            }
            let (cpu, samples) = rustudio_core::bench::section_total("p6_client_sample_cpu");
            let wall = rustudio_core::bench::section_total("p6_client_sample_wall").0;
            if timing.client_sample.is_none() {
                timing.client_sample = Some((cpu, samples, wall));
            }
            let clipped = rustudio_core::bench::section_total("physics_elapsed_clipped");
            if timing.clipped_sample.is_none() {
                timing.clipped_sample = Some(clipped);
            }
            let gpu = rustudio_core::bench::section_total("live_gpu_scene_sample");
            if timing.gpu_sample.is_none() {
                timing.gpu_sample = Some(gpu);
            }
            let (prompt_sum, prompt_steps) = rustudio_core::bench::section_total("input_prompt_tracked_count");
            let idle_steps = rustudio_core::bench::section_total("input_prompt_idle_steps").1;
            let prompt_count = (prompt_sum, prompt_steps, idle_steps);
            if timing.prompt_sample.is_none() {
                timing.prompt_sample = Some(prompt_count);
            }
            if let Some((fps, worst_ms, slow, frames)) = timing.observe(Instant::now()) {
                log::info!("Live: frame pacing: {fps:.1} frames/s, worst gap {worst_ms:.1} ms, {slow} gaps over 50 ms (10 s window)");
                if let Some((old_ms, old_count)) = timing.clipped_sample.replace(clipped) {
                    if clipped.0 >= old_ms && clipped.1 >= old_count {
                        log::info!("Live: simulation delta clipped: {:.1} ms over {} occurrences (10 s window; not network latency)",
                            clipped.0 - old_ms, clipped.1 - old_count);
                    }
                }
                if let Some((old_ms, old_count)) = timing.gpu_sample.replace(gpu) {
                    if gpu.0 >= old_ms && gpu.1 > old_count {
                        let n = gpu.1 - old_count;
                        log::info!("Live: GPU scene timestamp: {n} consumed results, mean {:.1} ms (async results may be skipped; scene encoder only, excludes UI and present)",
                            (gpu.0 - old_ms) / n as f64);
                    }
                }
                if timing.batch_count != 0 {
                    log::info!("Live: worker-to-editor queue: {} batches, mean {:.1} ms, max {:.1} ms (not network latency)",
                        timing.batch_count, timing.batch_age.as_secs_f64() * 1000.0 / timing.batch_count as f64,
                        timing.batch_age_max.as_secs_f64() * 1000.0);
                    timing.batch_count = 0;
                    timing.batch_age = Duration::ZERO;
                    timing.batch_age_max = Duration::ZERO;
                }
                if timing.drain_batches_max != 0 || timing.drain_actions_max != 0 {
                    log::info!("Live: worker-to-editor drain: peak {} completed batches/frame, {} actions/frame, {:.1} ms/frame (independent maxima, includes dequeue and replay)",
                        timing.drain_batches_max, timing.drain_actions_max, timing.drain_wall_max.as_secs_f64() * 1000.0);
                }
                timing.drain_batches_max = 0;
                timing.drain_actions_max = 0;
                timing.drain_wall_max = Duration::ZERO;
                if let Some((old_sum, old_count, old_idle)) = timing.prompt_sample.replace(prompt_count) {
                    if prompt_count.1 > old_count && prompt_count.0 >= old_sum && prompt_count.2 >= old_idle {
                        let n = prompt_count.1 - old_count;
                        let idle = prompt_count.2 - old_idle;
                        log::info!("Live: prompt tracking: mean {:.1} tracked instances per step, {idle}/{n} idle (tracked and shown empty; includes prompts outside Workspace)",
                            (prompt_count.0 - old_sum) / n as f64);
                    }
                }
                if let Some((old_cpu, old_samples, old_wall)) = timing.client_sample.replace((cpu, samples, wall)) {
                    if samples > old_samples && cpu >= old_cpu && wall >= old_wall {
                        let n = samples - old_samples;
                        log::info!("Live: sampled client update: {} frames, mean wall {:.1}ms, thread CPU {:.1}ms (1 in 16; not GPU)",
                            n, (wall - old_wall) / n as f64, (cpu - old_cpu) / n as f64);
                    }
                }
                if std::env::var_os("RUSTUDIO_BENCH_INSTR").is_none() {
                    let previous = timing.sections.take().unwrap_or_default();
                    let mut now = Vec::with_capacity(SECTIONS.len());
                    let mut report = Vec::new();
                    let mut heap = Vec::new();
                    let mut parts = Vec::new();
                    let mut counts = Vec::new();
                    // This window's per-frame ms, by scope: the coverage line
                    // below is about the same interval as the list above.
                    let mut window: Vec<(&'static str, f64)> = Vec::with_capacity(previous.len());
                    for (name, old) in previous {
                        let total = rustudio_core::bench::section_total(name).0;
                        // A benchmark may have drained the shared totals. Heap
                        // sums are samples, not timings, so report separately.
                        if total >= old && frames != 0 {
                            let per = (total - old) / frames as f64;
                            window.push((name, per));
                            let entry = format!("{name}={per:.1}");
                            if name.starts_with("pc_heap_") {
                                heap.push(entry);
                            } else if name == "physics_frame_ticks"
                                || name.starts_with("sj_")
                                || name == "sig_fires"
                                || name == "dis_calls"
                                || name == "physics_clip_streak"
                                // Fire-path counts: whether a world's per-frame
                                // fires are landing on instances nobody listens
                                // to, or on events nobody listens to.
                                || name == "fire_unlistened"
                                || name == "fire_listened_instance"
                                || name == "p1_streamed_roots"
                                // Weld replication evidence: counts, not ms.
                                || name.starts_with("weld_")
                                // Server-emit pipeline: counts, not ms.
                                || name.starts_with("fx_")
                                // The prompt grid's marks and instances walked,
                                // and the candidates the selection loop then
                                // looked at: counts, not ms (its three timing
                                // scopes stay in the list above).
                                || (name.starts_with("prompt_grid_")
                                    && !matches!(name, "prompt_grid_sync" | "prompt_grid_rebuild" | "prompt_grid_nearby"))
                            {
                                counts.push(entry);
                            } else if matches!(name, "ss_full_parts" | "ss_moved_parts" | "ss_restyled_parts" | "sd_resolve_parts" | "ss_dep_physics_skipped" | "ss_dep_pose_skipped" | "skin_rig_full_scans")
                                || name.starts_with("ss_marks_")
                                // dstep_players_chat's parts: the chat step's own ms and
                                // its heap samples read as parts otherwise.
                                || name.starts_with("pc_") && name != "physics_frame_ticks"
                            {
                                parts.push(entry);
                            } else {
                                report.push(entry);
                            }
                        }
                        now.push((name, total));
                    }
                    timing.sections = Some(now);
                    log::info!("Live: section wall ms/frame (nested, may include worker, not GPU): {}", report.join(" "));
                    // **Where a frame's time actually is.** These scopes nest, so
                    // the same milliseconds show up under one name and then
                    // another: a bigger number appearing in the list above is
                    // usually a parent being split, not a cost from nowhere.
                    // A parent's share of the frame, and how much of it its
                    // parts explain (over 115% means nested or overlapping
                    // scopes: the parts are a split, not a subtraction).
                    let share = |name: &str, children: &[&str]| -> String {
                        let per = |n: &str| window.iter().find(|(s, _)| *s == n).map_or(0.0, |(_, ms)| *ms);
                        let p = per(name);
                        if p <= 0.0 {
                            return format!("{name}=0%");
                        }
                        let c: f64 = children.iter().map(|n| per(n)).sum();
                        format!("{name}={:.0}% of frame, parts {:.0}%", p / per("frame").max(1e-9) * 100.0, c / p * 100.0)
                    };
                    log::info!(
                        "Live: scope coverage (nested: a part over 115% of its parent is that parent split by instrumentation, not new work): {} | {} | {}",
                        share("p6b_rt_step", &["rt_domains_step", "rt_dispatch1", "rt_timers", "rt_dispatch2"]),
                        // (dis_immediate / sig_flush are accumulated under every
                        // dispatch call in the frame, not only this one, so they are
                        // not listed here: against one caller they read over 100%.
                        // dis_all is the frame-wide total they nest inside.)
                        share("rt_dispatch1", &["dis_start", "dis_deferred", "dis_events"]),
                        share("rt_domains_step", &["dstep_pages", "dstep_web_social", "dstep_avatar", "dstep_data", "dstep_anim", "dstep_world", "dstep_geometry", "dstep_gui_input", "dstep_media", "dstep_services", "dstep_players_chat", "dstep_assets_cloud", "dstep_testing"]),
                    );
                    log::info!(
                        "Live: scope coverage (guest code runs inside these; above 100% of the parent means it nests in the caller): {} | {} | {}",
                        share("p6b_lua", &["p6b_rt_step", "p6b_input_events", "p6b_layout_changes"]),
                        share("play_tick", &["p3_physics_step", "p6_client_lua", "p3_physics_publish"]),
                        // The player's half of play_tick, and its two real children
                        // (physics is the other half, on the worker).
                        share("p6_client_lua", &["p6b_lua"]),
                    );
                    log::info!(
                        "Live: dispatch/coverage (dis_* accumulate under every dispatch call; sig_flush nests inside dis_immediate inside dis_all): {} | {} | {}",
                        format_args!("{:.1} dispatches/frame", window.iter().find(|(s, _)| *s == "dis_calls").map_or(0.0, |(_, ms)| *ms)),
                        share("dis_all", &["dis_immediate", "sig_flush", "dis_start", "dis_deferred", "dis_events"]),
                        share("frame", &["play_tick", "viewport", "scene_sync"]),
                    );
                    // Where the proximity-prompt step's 19 ms is: the query
                    // (input_prompt_candidates, the only piece that walks the
                    // document) or the per-candidate loop after it, and whether
                    // the grid rebuilt or walked this frame's marks.
                    log::info!(
                        "Live: prompt coverage (the proximity-prompt step's parts; a part over 100% nests): {} | {} | {}",
                        share("dstep_gui_input", &["input_prompts"]),
                        share("input_prompts", &["input_prompt_start", "input_prompt_holds", "input_prompt_context", "input_prompt_select", "input_prompt_publish"]),
                        share("input_prompt_select", &["input_prompt_candidates"]),
                    );
                    log::info!("Live: chat heap samples per frame (KiB before/after, decrease fraction; not proof of GC time): {}", heap.join(" "));
                    log::info!("Live: scene candidate parts/frame (incremental scene sets overlap; includes viewport frames; resolve includes rebuilds): {}", parts.join(" "));
                    log::info!("Live: per-frame counts (not milliseconds: world ticks excluding environment catch-up; sj_* = the joint sync's full re-reads, joints and dirty descriptions; sig_fires = immediate fires the flush queued; prompt_grid_* = what the proximity-prompt cell grid walked): {}", counts.join(" "));
                }
            }
        } else {
            self.reset_live_frame_timing();
        }
        // **Whose simulation is whose.** The join's own session scope — rove's
        // `self.core.scope()`, published with every batch — is the id the server
        // writes into a part's `NetworkOwnerV3` when it hands that assembly to
        // this client. The physics reads it from the document, so it is taken
        // here, before the world: a document with the peer and no world, or the
        // world and no peer, cannot answer "do I simulate this?" in either
        // direction.
        // Only this specific allocation-pinned, range-negotiated handover
        // authorizes rove's short unsigned session-bytecode policy.
        self.game.doc.pinned_session_code = live.pinned_session_code();
        let self_peer = live.self_peer();
        let staged = match (self_peer, self.game.doc.self_peer) {
            (Some(peer), seen) if seen != Some(peer) => Some(peer),
            _ => None,
        };
        if let Some(peer) = staged {
            self.game.doc.self_peer = Some(peer);
        }
        // **Every frame, not once a second.** The character's pose is read here
        // because this is the function a joined session runs every frame, and
        // the uplink's staleness rule is a quarter of a second: a pose published
        // on the overlay's one-second beat would be stale before it was read.
        self.publish_character_pose(&live);
        // A runtime can be created on a quiet frame after earlier events were
        // received. Drain the reliable startup buffer before any newer packet.
        self.join_win.live_remote_pending.flush(&mut self.game);
        let rpc_unavailable = !self.join_win.running() || live.dropped() != 0;
        let contacts = self.game.play.as_mut().map(|s| std::mem::take(&mut s.game.live_contacts)).unwrap_or_default();
        if !contacts.is_empty() && !rpc_unavailable {
            if let Some(local) = self.join_win.live_local.as_ref() {
                let mut batch = Vec::new();
                for (part, other, listener, began) in contacts {
                    let ids = local.id_of(part).zip(local.id_of(other)).zip(local.id_of(listener));
                    if let Some(((part, other), listener)) = ids {
                        batch.push(rustudio_join::live_world::ContactTransition {
                            part: part.to_owned(), other: other.to_owned(), listener: listener.to_owned(), began,
                        });
                        if batch.len() == 64 {
                            if let Err(e) = live.queue_contacts(std::mem::take(&mut batch)) {
                                log::warn!("Live: contact batch not queued: {e}");
                            }
                        }
                    }
                }
                if !batch.is_empty() {
                    if let Err(e) = live.queue_contacts(batch) {
                        log::warn!("Live: contact batch not queued: {e}");
                    }
                }
            }
        }
        let interactions = self.game.play.as_mut().map(|s| std::mem::take(&mut s.game.live_interactions)).unwrap_or_default();
        for (target, action, coords) in interactions {
            let queued = if rpc_unavailable { Err("live session unavailable") } else {
                self.join_win.live_local.as_ref().and_then(|local| local.id_of(target))
                    .ok_or("interaction target is not replicated")
                    .and_then(|id| live.queue_native_interaction(id.to_owned(), action.to_owned(), coords))
            };
            if let Err(reason) = queued { log::warn!("Live: native interaction not queued: {reason}"); }
        }
        let states = self.game.play.as_mut().map(|s| std::mem::take(&mut s.game.live_humanoid_states)).unwrap_or_default();
        for (humanoid, root, state) in states {
            let queued = if rpc_unavailable { Err("live session unavailable") } else {
                self.join_win.live_local.as_ref()
                    .and_then(|local| local.id_of(humanoid).zip(local.id_of(root)))
                    .ok_or("character state references are not replicated")
                    .and_then(|(h, r)| live.queue_humanoid_state(h.to_owned(), r.to_owned(), state))
            };
            if let Err(reason) = queued { log::warn!("Live: humanoid state not queued: {reason}"); }
        }
        let reset = self.game.play.as_mut().and_then(|s| s.game.live_reset_character.take());
        if let Some(character) = reset {
            let queued = if rpc_unavailable {
                Err("live session unavailable")
            } else {
                self.join_win.live_local.as_ref()
                    .and_then(|local| local.id_of(character))
                    .ok_or("character is not replicated")
                    .and_then(|id| live.queue_character_reset(id.to_owned()))
            };
            match queued {
                Ok(()) => log::info!("Live: confirmed menu reset queued for server"),
                Err(reason) => log::warn!("Live: confirmed menu reset not queued: {reason}"),
            }
        }
        if !rpc_unavailable {
            if let Some(local) = self.join_win.live_local.as_mut() {
                crate::live_remote::flush_outgoing_events(&mut self.game, local, &live);
                crate::live_remote::flush_character_animations(&mut self.game, local, &live, &mut self.join_win.live_animation_sent);
            }
        }
        // Nothing waiting: the common case, and the reason this is cheap enough
        // to ask every frame.
        if live.pending() == 0 {
            if rpc_unavailable {
                crate::live_remote::fail_active_invokes(&mut self.game, "Live RPC session ended or lost world updates");
            }
            self.join_win.live = Some(live.counters());
            // **The overlay still runs.** This used to return here, and the
            // overlay — the once-a-second `join live:` line, the `Replication
            // Focus` a streaming server needs to keep sending, and the report —
            // only ran on a frame that had a batch to apply. So a session whose
            // packets had stopped, or had not started, stopped saying anything
            // about itself: exactly when a person most needs the line.
            // A quiet interval (or the timeout) can only elapse on a frame
            // without new batches. Check the handoff here as well as after
            // applying a batch, otherwise neither Play nor Loaded can advance.
            self.advance_live_handover();
            self.live_join_overlay();
            return;
        }
        let apply_started = Instant::now();
        // Loading must catch up with the server before the bounded FIFO fills.
        // Keep frames responsive, but give the initial document more CPU than
        // the steady-state play budget and escalate when head-wait age crosses
        // Roblox 0.735's catch-up thresholds; a started chunk always finishes.
        let playing = self.game.play.is_some();
        let budget = live_drain_budget_for_age(playing, live.pending(), live.oldest_batch_age());
        let deadline = apply_started + budget;
        let chunk_limit = if playing { 128 } else { 2048 };
        let new_world = !self.join_win.installed;
        let mut drained_batches = 0usize;
        let mut drained_actions = 0usize;
        // The editor's own `Live`, made once per session: it holds the id map
        // between rove's `scope:index` names and this document's refs, and a
        // fresh one per batch would lose every id it has already seen.
        //
        // Taken out of the window for the length of the loop and put back, so
        // the borrow checker sees one mutable borrow of the editor at a time:
        // `game.doc` is written while the `Live` that writes into it is in hand.
        let mut live_local = self.join_win.live_local.take().unwrap_or_default();
        let mut converter = std::mem::take(&mut self.join_win.live_converter);
        let mut written = 0usize;
        let mut changes = Vec::new();
        let mut physics_parts: Vec<rbx_types::Ref> = Vec::new();
        let mut physics_parts_seen: std::collections::HashSet<rbx_types::Ref> =
            std::collections::HashSet::new();
        let mut initial_marker = false;
        loop {
            // Drain bounded chunks from one queued batch at a time both during
            // initial load (256) and during live play (128). `Live::apply`
            // resolves waiting parents/refs once per chunk instead of once per
            // action, while `apply_ordered` flushes at every event/attribute/
            // sound/value/character barrier and all actions in a chunk share
            // the same `published_at` batch timestamp.
            let Some(chunk) = live.take_replication_chunk(deadline, chunk_limit) else { break };
            drained_actions += chunk.actions.len();
            let before = if self.game.play.is_some() {
                physics_parts.clear();
                physics_parts_seen.clear();
                for action in &chunk.actions {
                    if action.get("kind").and_then(|v| v.as_str()) == Some("set")
                        && action.get("fields").and_then(|f| f.get("CFrame")).is_some()
                    {
                        if let Some(id) = action.get("id").and_then(|v| v.as_str()) {
                            if let Some(part) = live_local.referent(id) {
                                if physics_parts_seen.insert(part) {
                                    physics_parts.push(part);
                                }
                            }
                        }
                    }
                }
                if physics_parts.is_empty() {
                    None
                } else {
                    Some(self.game.live_physics_before(&physics_parts))
                }
            } else {
                None
            };
            written += crate::live_remote::apply_ordered(
                &mut self.game, &mut live_local, &mut converter,
                &mut self.join_win.live_remote_pending, &mut changes, &chunk.actions,
            );
            if !changes.is_empty() && self.game.play.is_some() {
                crate::live_bridge::replay(&mut self.game, &changes);
            }
            changes.clear();
            if let Some(before) = before {
                self.game.live_physics_after(&before, chunk.published_at);
            }
            if let Some((counters, marker)) = chunk.completed {
                drained_batches += 1;
                if !cfg!(feature = "public-release") {
                    self.join_win.live_frame_timing.observe_batch(chunk.published_at, Instant::now());
                }
                if marker {
                    self.join_win.live_initial_tag = true;
                    initial_marker = true;
                    log::info!("join: initial JoinData tag applied; dropped editor batches={} (later updates may still arrive)", live.dropped());
                }
                self.join_win.live = Some(counters);
            }
        }
        let drain_wall = apply_started.elapsed();
        if !self.join_win.loaded {
            self.join_win.live_apply_time += drain_wall;
            if initial_marker {
                log::info!("Live load: initial marker at {} ms; editor drain including replay {} ms ({} writes)",
                    self.join_win.started.map_or(0, |t| t.elapsed().as_millis()),
                    self.join_win.live_apply_time.as_millis(), self.join_win.live_applied + written);
            }
        }
        self.join_win.live_local = Some(live_local);
        self.join_win.live_converter = converter;
        if drained_actions > 0 && self.game.play.is_some() {
            // Re-pose locally held Tools after applying server deltas so an
            // incoming Handle CFrame never flickers for a frame before the next
            // play_tick(), and flush any RightGrip/remote messages triggered by
            // replayed changes (e.g. server-initiated equip or Handle arrival)
            // on the same frame.
            self.game.place_live_held_tools_now();
            if !rpc_unavailable {
                if let Some(local) = self.join_win.live_local.as_mut() {
                    crate::live_remote::flush_outgoing_events(&mut self.game, local, &live);
                }
            }
        }
        // A disconnected worker can leave ordered RPC results in the queue.
        // Deliver them before failing any remaining waiters.
        if !self.join_win.running() && live.pending() == 0 {
            crate::live_remote::fail_active_invokes(&mut self.game, "Live RPC session ended or lost world updates");
        }
        self.join_win.live_applied += written;
        if !cfg!(feature = "public-release") {
            self.join_win.live_frame_timing.observe_drain(drained_batches, drained_actions, drain_wall);
        }
        // A marker-only step is a boundary, not an arriving world. It must
        // not install an empty document or restart the quiet-period timer.
        if drained_actions == 0 {
            self.advance_live_handover();
            self.live_join_overlay();
            return;
        }
        // The two clocks the settle rule reads (`live_world_settled`): the last
        // burst, and the first one. Counted here rather than in `publish`,
        // because this is the frame the *editor* applied them on — the thing
        // Play starting would interrupt.
        let now = Instant::now();
        self.join_win.live_last_batch = Some(now);
        self.join_win.live_first_batch.get_or_insert(now);
        // The report is written once the world has stopped changing, not as it
        // arrives: a per-service count taken mid-stream is a count of half a
        // place, and the refusal list is not sorted until there is something to
        // sort. `live_world_report_at` is the point after which it is printed.
        if !self.join_win.live_reported {
            let settled = self
                .join_win
                .live_report_at
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(3));
            if settled || new_world {
                // A quiet three seconds with the batches drained *now*, or the
                // first world arriving at all: either way this is the world as
                // it stands, not half of one.
                self.join_win.live_reported = true;
                self.join_win.live_report_at = None;
                self.live_datamodel_report();
            } else if self.join_win.live_report_at.is_none() {
                // The clock starts at the first batch and is *not* restarted by
                // later ones: a stream that never pauses must still be reported.
                self.join_win.live_report_at = Some(Instant::now());
            }
        }
        if self.join_win.live_reported {
            // The first report fires within seconds, when the world is half
            // arrived: a class the server names later — a rig's Motor6Ds, a
            // tool's welds — is not in it. Re-reporting every twenty seconds
            // keeps the same numbers available for a session that keeps
            // arriving, which is what a live join does.
            let due = self
                .join_win
                .live_report_at
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(20));
            if due {
                self.join_win.live_report_at = Some(Instant::now());
                self.live_datamodel_report();
            } else if self.join_win.live_report_at.is_none() {
                self.join_win.live_report_at = Some(Instant::now());
            }
        }
        if !self.join_win.installed {
            // The first instances are in the editor: from here on this is a
            // place being played, not a join being watched.
            self.join_win.installed = true;
            if let Some(place) = self.join_win.place() {
                self.remember_join(place, true);
            }
            self.info(format!(
                "join: the world is here ({} instance(s)); it keeps arriving while you play",
                self.game.doc.dom.len()
            ));
        }
        self.advance_live_handover();
        self.live_join_overlay();
    }

    /// Advance even on frames with no incoming batches: the quiet period and
    /// timeout are measured from the last batch, not from a subsequent one.
    fn advance_live_handover(&mut self) {
        // A drop can race the beginning of the frame; don't start or mark a
        // lossy stream loaded before the next frame reports it and stops it.
        if self.join_win.live_world.as_ref().is_some_and(|live| live.dropped() != 0) {
            return;
        }
        // **And enter it — once the world has stopped arriving in bursts.**
        // Installing the world is not playing it: the document sits in the
        // editor looking like an opened `.rbxl`, with the explorer, the tabs and
        // no camera bound to a character, which is exactly what a person who
        // joined someone's place must not see.
        //
        // This used to fire on the *first* batch. `start_play_live` then runs
        // `install_client_core` + `Physics::new` + `start_core_scripts` on the
        // frame thread, which is seconds of work — and it did it while the
        // server was still streaming the place, so the batches that arrived
        // during those seconds queued behind a frozen editor (the reason
        // `BATCH_BACKLOG` had to grow) and the map arrived in the wrong order
        // for whatever Play had already snapshotted. The report was "Play
        // startup freezes the main thread in the middle of replication".
        //
        // The right moment is a gap: the initial patch arrives as bursts, and
        // the quiet between two of them is the cheapest place to do seconds of
        // synchronous work. See `live_world_settled`.
        if loading_guard_due(self.join_win.loading_guard_at.map(|at| at.elapsed())) {
            if let Some(hidden) = self.game.with_live_client(|rt| rt.dismiss_stuck_loading_screen()) {
                // CoreScripts/GUI can arrive *after* the first check. Keep a
                // low-frequency guard for this loaded session, but only ever
                // hide RobloxLoadingGui itself, not a game's loading UI.
                self.join_win.loading_guard_at = Some(Instant::now());
                if hidden {
                    self.warn("join: default loading screen was still enabled after Loaded; hid it");
                }
            }
        }
        let settled = !self.join_win.loaded && self.live_world_settled();
        // Full-screen starts on the frame after Play is created. In editor/dock
        // mode there is no full-screen handoff, so do not hold Loaded for it.
        let presented = !self.join_win.cover_until_played || !self.ui.play_full || self.play_full_exit;
        match live_handover(settled, self.game.play.is_some(), self.join_win.loaded, presented) {
            LiveHandover::Wait => {}
            LiveHandover::StartPlay => self.join_win.play_next_tick = true,
            LiveHandover::FinishLoading => {
                // Loaded must fire with the live runtime's document entered.
                // A normal Play test is not a live client and returns None.
                if self.game.with_live_client(|rt| rt.finish_loading()).is_some() {
                    self.join_win.loaded = true;
                    self.join_win.loading_guard_at = Some(Instant::now());
                    log::info!("Live load: Loaded at {} ms; editor drain including replay {} ms, client startup {} ms (times can overlap other work)",
                        self.join_win.started.map_or(0, |t| t.elapsed().as_millis()),
                        self.join_win.live_apply_time.as_millis(),
                        self.join_win.live_start_play_time.as_millis());
                    self.info("join: the world is loaded (DataModel.Loaded fired)");
                }
            }
        }
    }

    /// Whether the initial world has arrived well enough to start Play on it.
    ///
    /// The initial JoinData marker and the account's Player are mandatory.
    /// A quiet interval or a bound then selects a convenient handover time:
    ///
    /// * a batch has arrived and JoinDataCompleted has been applied;
    /// * the account's replicated `Player` exists; `LocalPlayer` itself is set
    ///   only when Play starts;
    /// * `Workspace` has a replicated `BasePart` — the map, not just the
    ///   services. A `Workspace` with nothing in it is the state a join sits in
    ///   while `CoreGui`/`Players` arrive first, and starting Play there is what
    ///   froze the editor mid-replication;
    /// * replication has been quiet for [`LIVE_SETTLE_QUIET`] — the bursts are
    ///   over, so the seconds Play spends synchronously do not hold up the
    ///   batches that were about to arrive.
    ///
    /// A character arriving counts as arrived: the server sending one means it
    /// considers the join complete, whatever the map looks like.
    ///
    /// [`LIVE_SETTLE_BOUND`] bounds only the wait for quiet/map readiness, not
    /// the marker or local Player. The rest of a place may stream in later.
    fn live_world_settled(&self) -> bool {
        let Some(first) = self.join_win.live_first_batch else {
            return false;
        };
        // Rove starts scripts only after JoinDataCompleted and the local Player.
        // A timeout or a quiet network cannot substitute for either fact.
        let doc = &self.game.doc;
        let local_player = replicated_local_player(doc, self.game.account.user_id());
        let initial_tag = self.join_win.live_initial_tag;
        if !initial_tag || local_player.is_none() {
            return false;
        }
        let first_age = Some(first.elapsed());
        // A quiet frame is not a quiet stream if replication is still queued.
        let last_age = self.join_win.live_last_batch
            .filter(|_| self.join_win.live_world.as_ref().is_none_or(|live| live.pending() == 0))
            .map(|at| at.elapsed());
        if first_age.is_some_and(|age| age >= LIVE_SETTLE_BOUND)
            || !last_age.is_some_and(|age| age >= LIVE_SETTLE_QUIET)
        {
            return live_settled(first_age, last_age, initial_tag, true, false, false);
        }
        // A character anywhere under our Player is the server's own "you are in".
        let character = local_player
            .and_then(|player| match doc.prop(player, "Character") {
                Some(Variant::Ref(c)) if doc.exists(c) => Some(c),
                _ => None,
            })
            .is_some();
        let has_parts = doc.workspace().is_some_and(|ws| {
            doc.dom.descendants_of(ws).any(|i| {
                i.class != "Terrain" && rustudio_core::doc::is_a(&i.class, "BasePart")
            })
        });
        live_settled(
            first_age,
            last_age,
            initial_tag,
            local_player.is_some(),
            character,
            has_parts,
        )
    }

    /// What the world is made of, and what was refused building it (M3).
    ///
    /// Printed once a live session has settled, and on demand: a joined world
    /// that is missing pieces needs to say *which* pieces, and "{} instances"
    /// does not. The per-service counts say whether the place arrived whole
    /// (Workspace, Players, Lighting, ReplicatedStorage); the refusal list says
    /// which `Class.Property` the converter could not read, most frequent
    /// first, because a DataModel with holes in it is almost always one
    /// property in one class.
    fn live_datamodel_report(&mut self) {
        if !self.join_win.debug_live_dom {
            return;
        }
        // Everything is gathered into owned strings first, then printed: the
        // ledger lives inside `self.join_win` and `self.info` takes `&mut self`,
        // so a `&str` borrowed from the ledger would hold `self` immutably for
        // the whole body. Nothing here needs to borrow across a print.
        let lines: Vec<String> = {
            let Some(live) = self.join_win.live_local.as_ref() else {
                return;
            };
            let doc = &self.game.doc;
            let root = doc.dom.root_ref();
            let mut lines: Vec<String> = Vec::with_capacity(5);
            // The services a place is made of, as they stand now.
            let mut services: Vec<(String, usize)> = Vec::new();
            let children = doc
                .dom
                .get_by_ref(root)
                .map(|i| i.children().to_vec())
                .unwrap_or_default();
            for child in children {
                // `children()` was taken before this loop and the loop does not
                // write, so every ref is still present — but `descendants_of`
                // panics rather than returning empty if that ever stops being
                // true, and a report must not be able to kill the editor.
                let Some(instance) = doc.dom.get_by_ref(child) else {
                    continue;
                };
                let count = doc.dom.descendants_of(child).count();
                services.push((instance.class.to_string(), count));
            }
            services.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let made: Vec<String> = services
                .iter()
                .take(8)
                .map(|(class, count)| format!("{class} {count}"))
                .collect();
            lines.push(format!(
                "join world: {} instance(s) in {} service(s) — {}",
                doc.dom.len(),
                services.len(),
                made.join(", ")
            ));
            // **Whether the map is a map.** Instances and properties written
            // say the stream is alive; they do not say whether anything in
            // `Workspace` can be drawn or stood on. A part with no `CFrame` is
            // at the origin, one with no `Size` is a point, and one with
            // `Transparency >= 1` is invisible — three different reasons a
            // phone shows "the world arrived and I cannot see it", which the
            // top-ten lists below cannot tell apart.
            lines.push(workspace_summary(doc));
            // Count the actual local subtree, rather than inferring its shape
            // from the cached rig. A missing root, a misparented root and an
            // unresolved joint have very different causes on a live server.
            let local_player = doc.find_child(root, "Players")
                .and_then(|p| match doc.prop(p, "LocalPlayer") {
                    Some(Variant::Ref(r)) if doc.exists(r) => Some(r), _ => None,
                });
            let character = local_player.and_then(|p| match doc.prop(p, "Character") {
                Some(Variant::Ref(r)) if doc.exists(r) => Some(r), _ => None,
            });
            if let Some(model) = character {
                let (mut parts, mut roots, mut humanoids, mut joints, mut endpoints) = (0, 0, 0, 0, 0);
                for i in doc.dom.descendants_of(model) {
                    if rustudio_core::doc::is_a(&i.class, "BasePart") {
                        parts += 1;
                        if i.name == "HumanoidRootPart" { roots += 1; }
                    }
                    if i.class == "Humanoid" { humanoids += 1; }
                    if rustudio_core::body::is_rigid_joint(&i.class) || i.class == "AnimationConstraint" {
                        joints += 1;
                        // AnimationConstraints use attachments rather than
                        // Part0/Part1; count their resolved endpoints too.
                        if rustudio_core::body::joint_frames(doc, i.referent()).is_some() { endpoints += 1; }
                    }
                }
                let in_workspace = doc.workspace().is_some_and(|ws| doc.is_ancestor(ws, model));
                lines.push(format!("join local character: in_workspace={in_workspace} parts={parts} named_roots={roots} humanoids={humanoids} joints={joints} joint_endpoints={endpoints}"));
            }
            if let Some(player) = local_player {
                let scripts = doc.find_child(player, "PlayerScripts");
                let (module, loader) = scripts.map(|s| (
                    rustudio_core::default_scripts::child_named(doc, s, "PlayerModule").is_some(),
                    rustudio_core::default_scripts::child_named(doc, s, "PlayerScriptsLoader").is_some(),
                )).unwrap_or_default();
                lines.push(format!("join local controls: player_scripts={} player_module={module} loader={loader}", scripts.is_some()));
            }
            // Distinguish missing wire slots from tracks that received data but
            // could not bind or load. Count only; never log asset IDs.
            let (mut animators, mut id_slots, mut playing_slots) = (0usize, 0usize, 0usize);
            if let Some(ws) = doc.workspace() {
                for animator in doc.dom.descendants_of(ws).filter(|i| i.class == "Animator" && doc.replicated_peer.contains_key(&i.referent())) {
                    animators += 1;
                    for (name, value) in &animator.properties {
                        use rustudio_core::live_animation::{field, Field};
                        match (field(name.as_str()), value) {
                            (Some((Field::Id, _)), Variant::String(id)) if !id.is_empty() => id_slots += 1,
                            (Some((Field::PlayState, _)), Variant::BinaryString(state))
                                if AsRef::<[u8]>::as_ref(state).first() == Some(&1) => playing_slots += 1,
                            _ => {}
                        }
                    }
                }
            }
            lines.push(format!("join animation: replicated_animators={animators} id_slots={id_slots} playing_slots={playing_slots}"));
            // Counts only: do not log game source, bytecode, or account data.
            // A received script instance is not necessarily executable code.
            let (mut scripts, mut text, mut binary, mut missing, mut player_modules, mut screens) = (0, 0, 0, 0, 0, 0);
            for instance in doc.dom.descendants_of(root) {
                if instance.class == "ScreenGui" { screens += 1; }
                if instance.name == "PlayerModule" && instance.class == "ModuleScript" { player_modules += 1; }
                if !matches!(instance.class.as_str(), "LocalScript" | "ModuleScript") { continue; }
                scripts += 1;
                let source = instance.properties.get(&rbx_dom_weak::ustr("Source"));
                let source_text = match source {
                    Some(rbx_dom_weak::types::Variant::String(s)) => !s.is_empty(),
                    Some(rbx_dom_weak::types::Variant::BinaryString(b)) => {
                        let bytes: &[u8] = b.as_ref();
                        std::str::from_utf8(bytes).ok().is_some_and(|s| !s.is_empty() && s.chars().all(|c| c >= ' ' || matches!(c, '\n' | '\r' | '\t')))
                    }
                    _ => false,
                };
                let other_code = ["Source", "Bytecode", "ScriptBytecode"].iter().any(|name| {
                    match instance.properties.get(&rbx_dom_weak::ustr(name)) {
                        Some(rbx_dom_weak::types::Variant::BinaryString(b)) => !AsRef::<[u8]>::as_ref(b).is_empty(),
                        Some(rbx_dom_weak::types::Variant::String(s)) if *name != "Source" => !s.is_empty(),
                        _ => false,
                    }
                });
                if source_text { text += 1; } else if other_code { binary += 1; } else { missing += 1; }
            }
            lines.push(format!("join scripts: {scripts} LocalScript/ModuleScript instance(s), {text} with text Source, {binary} with non-text code, {missing} awaiting/without code; PlayerModule {player_modules}; ScreenGui {screens}"));
            // Counts only: distinguish missing server leaderstats from a UI
            // that received them but failed to render. Never print player names,
            // team names, stat names or stat values.
            let mut player_count = 0usize;
            let mut non_neutral = 0usize;
            let mut linked_teams = 0usize;
            let mut leader_folders = 0usize;
            let mut leader_values = 0usize;
            if let Some(players) = doc.find_child(root, "Players").and_then(|r| doc.dom.get_by_ref(r)) {
                for p in players.children().iter().filter_map(|r| doc.dom.get_by_ref(*r)).filter(|p| p.class == "Player") {
                    player_count += 1;
                    let r = p.referent();
                    if matches!(doc.prop(r, "Neutral"), Some(rbx_dom_weak::types::Variant::Bool(false))) { non_neutral += 1; }
                    if matches!(doc.prop(r, "Team"), Some(rbx_dom_weak::types::Variant::Ref(t)) if t.is_some() && doc.exists(t)) { linked_teams += 1; }
                    for folder in p.children().iter().filter_map(|r| doc.dom.get_by_ref(*r)).filter(|i| i.name == "leaderstats") {
                        leader_folders += 1;
                        leader_values += folder.children().len();
                    }
                }
            }
            let team_count = doc.find_child(root, "Teams").and_then(|r| doc.dom.get_by_ref(r))
                .map(|service| service.children().iter().filter(|r| doc.class_of(**r).is_some_and(|c| c == "Team")).count()).unwrap_or(0);
            lines.push(format!("join teams: players={player_count} non_neutral={non_neutral} linked={linked_teams} teams={team_count} leader_folders={leader_folders} leader_children={leader_values}"));
            lines.push(format!(
                "join handover: initial_tag={} local_player={} play={} loaded={}",
                self.join_win.live_initial_tag,
                replicated_local_player(doc, self.game.account.user_id()).is_some(),
                self.game.play.is_some(), self.join_win.loaded,
            ));
            // What *is* arriving, not only what is not. A report that lists
            // refusals and nothing else cannot tell "properties are being
            // written" from "nothing has been written since the world came".
            let written = live.written_properties();
            if written.is_empty() {
                lines.push(
                    "join world: no property has been written — the world arrived and stopped"
                        .to_string(),
                );
            } else {
                let top: Vec<String> = written
                    .iter()
                    .take(10)
                    .map(|(name, count)| format!("{name} ×{count}"))
                    .collect();
                lines.push(format!(
                    "join world: {} propert{} written — {}",
                    written.len(),
                    if written.len() == 1 { "y" } else { "ies" },
                    top.join(", ")
                ));
            }
            let refused = live.refused_properties();
            if refused.is_empty() {
                lines.push("join world: no property was refused".to_string());
            } else {
                let top: Vec<String> = refused
                    .iter()
                    .take(10)
                    .map(|(name, count)| format!("{name} ×{count}"))
                    .collect();
                lines.push(format!(
                    "join world: {} refused propert{} — {}",
                    refused.len(),
                    if refused.len() == 1 { "y" } else { "ies" },
                    top.join(", ")
                ));
            }
            // **By class**, when there is more than one property in one: the
            // difference between "`Part.Shape` is not converted" and "nothing
            // about `Model` converts" is a different bug and a different fix,
            // and the top-ten list above cannot tell them apart.
            let by_class = live.refused_properties_by_class();
            if by_class.len() > 1 || by_class.first().is_some_and(|(_, n)| *n > 2) {
                let top: Vec<String> = by_class
                    .iter()
                    .take(8)
                    .map(|(name, count)| format!("{name} ×{count}"))
                    .collect();
                lines.push(format!(
                    "join world: refusals by class — {}",
                    top.join(", ")
                ));
            }
            // References: bound late (the target arrived after the property),
            // and still waiting. Both are normal in a live stream — a
            // `Model.PrimaryPart` is set in the delta that creates the part —
            // so a join with a hundred of them is a healthy one, and the
            // number to worry about is `dangling`, the ones nothing can bind.
            if live.refs_bound() > 0 || live.refs_pending() > 0 {
                lines.push(format!(
                    "join world: {} ref(s) bound late, {} still waiting for their target",
                    live.refs_bound(),
                    live.refs_pending()
                ));
            }
            let dangling = live.dangling_refs();
            if !dangling.is_empty() {
                let top: Vec<String> = dangling
                    .iter()
                    .take(6)
                    .map(|(name, count)| format!("{name} ×{count}"))
                    .collect();
                lines.push(format!(
                    "join world: {} dangling ref(s) — {}",
                    dangling.iter().map(|(_, c)| c).sum::<usize>(),
                    top.join(", ")
                ));
            }
            // **The handshake numbers**, which are a different question from
            // what the world is made of: `155` answered out of received, pings
            // answered out of received, markers drained, and `CFrame` acks
            // written. A live report used to list the world and stop there, so a
            // join held back by an unanswered challenge looked exactly like a
            // join whose map was arriving slowly.
            // The counters the handover last published, not a fresh read: the
            // report describes the same moment the overlay line does.
            let counters = self.join_win.live.clone();
            if let Some(counters) = counters.as_ref() {
                lines.push(format!(
                    "join live: 155 {}/{} answered · ping {}/{} ({} blocked) · \
                     markers {} · acks {} · regions {} · focus {} · physics {} sent/{} refused",
                    counters.program_answered,
                    counters.program_challenges,
                    counters.pings_answered,
                    counters.pings,
                    counters.pings_blocked,
                    counters.markers,
                    counters.property_acks_sent,
                    counters.regions,
                    counters.focus_sent,
                    counters.physics_frames_sent,
                    counters.physics_frames_failed,
                ));
                if counters.physics_frames_sent == 0 && self.game.play.is_some() {
                    // A joined game whose character is not being reported is a
                    // session where everybody else watches the avatar stand at
                    // spawn, and nothing else in the report says so: the world
                    // arrives, the pings are answered, the counters all move.
                    lines.push(
                        "join live: no character root frame has been sent — the server is \
                         not being told where this client's character is (the character is \
                         not bound, or the server has not handed it over)"
                            .to_string(),
                    );
                }
                if counters.program_challenges > counters.program_answered {
                    lines.push(format!(
                        "join live: the server asked {} signed-program challenge(s) this \
                         client did not answer — it holds the character and the map back \
                         until one is",
                        counters.program_challenges - counters.program_answered
                    ));
                }
            }
            let classes = live.refused_classes();
            if !classes.is_empty() {
                // Sorted, because the point is the top of the list: a world of
                // Models with no parts in it is usually one class repeated.
                let mut classes = classes;
                classes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let top: Vec<String> = classes
                    .iter()
                    .take(12)
                    .map(|(name, count)| format!("{name} ×{count}"))
                    .collect();
                lines.push(format!(
                    "join world: {} class(es) the database does not know, or a create with none — {}",
                    classes.len(),
                    top.join(", ")
                ));
            }
            lines
        };
        for line in lines {
            self.info(line);
        }
        if let Some((pending, slots, active, ready)) = self.game.with_live_client(|rt| {
            rustudio_engine::anim_replicate::live_animation_counts(&rt.lua)
        }) {
            self.info(format!("join animation: pending_slots={pending} mirrored_slots={slots} active_tracks={active} decoded_tracks={ready}"));
        }
        if let Some(s) = self.game.play.as_ref() {
            let (tracks, pending, unavailable, fetch_attempts, starts) = s.game.sound_diagnostics();
            self.info(format!("join sound: tracks={tracks} pending={pending} unavailable_ids={unavailable} fetch_attempts={fetch_attempts} playback_starts={starts}"));
        }
    }

    /// **Tell the session's thread where our character root is.**
    ///
    /// The editor owns the character — it is the side that steps it and the side
    /// that holds the document the deltas are written into — and the session owns
    /// the socket. [`LiveWorld::set_character_pose`] is where the two meet, and
    /// this is the only caller: it publishes the root's `CFrame` and the
    /// `Humanoid`'s floor state, both read from the world the server is being
    /// reconciled against.
    ///
    /// The root's `Ref` is translated back to the wire's `scope:index` through
    /// the editor's own half of the world ([`rustudio_live::live::Live::id_of`]),
    /// because that map is the one thing that knows what the server calls each
    /// instance. A root with no id yet is a root the server has not admitted,
    /// and publishing a made-up id would be a physics frame about nothing.
    fn publish_character_pose(&self, live: &rustudio_join::live_world::LiveWorld) {
        // Only publish a fresh pose after the client runtime has established
        // ownership and stepped the authoritative character. Clear old poses
        // immediately when ownership is lost or play ends.
        let Some(owned) = self.game.play_owned_root() else {
            live.clear_character_pose();
            return;
        };
        let (root, position, rotation, velocity, grounded, humanoid_state, produced_at) = (
            owned.root,
            owned.position,
            owned.rotation,
            owned.velocity,
            owned.grounded,
            owned.humanoid_state,
            owned.produced_at,
        );
        let Some(applied) = self.join_win.live_local.as_ref() else {
            live.clear_character_pose();
            return;
        };
        let Some(id) = applied.id_of(root) else {
            live.clear_character_pose();
            return;
        };
        let Ok((scope, index)) = parse_wire_id(id) else {
            live.clear_character_pose();
            return;
        };
        if !live.set_character_pose_with_state_at(
            (u64::from(scope) << 32) | u64::from(index),
            position,
            rotation,
            velocity,
            grounded,
            humanoid_state,
            produced_at,
        ) {
            live.clear_character_pose();
        }
    }

    /// The overlay's line while a session runs: packets, instances, rows.
    ///
    /// Drawn into the console so it is in the log a person copies, once a second
    /// — the console is a scrolling log, not a progress bar.
    fn live_join_overlay(&mut self) {
        let Some(counters) = self.join_win.live.clone() else {
            return;
        };
        // Only while a join is in flight. A session that has ended leaves its
        // last counters behind (the window keeps them for the report), and a
        // line a second about a session that is over is noise in the log a
        // person is asked to copy.
        if !self.join_win.join.as_ref().is_some_and(|j| j.running()) {
            return;
        }
        let due = self
            .join_win
            .live_logged_at
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if !due {
            return;
        }
        self.join_win.live_logged_at = Some(Instant::now());
        // **Where the view is, for the streamer.** A streaming server sends the
        // parts around this client's `ReplicationFocus` and nothing else, so the
        // camera's position is the one thing the session's thread cannot know by
        // itself: it is on this side of the handover, and it is what decides
        // which region the map arrives from. Sent once a second with the overlay
        // (the session only sends when the focus moved or lapsed).
        if let Some(live) = self.join_win.live_world.as_ref() {
            // **The character's root while it exists, the camera before it
            // does.** A streaming server sends the parts around this client's
            // `ReplicationFocus`; the camera's position is the one thing the
            // session's thread cannot know by itself. Where the character stands
            // is the better answer once there is one — a person who walked two
            // hundred studs should be streamed the parts around *them*, not
            // around a camera that is still in its default place — and the
            // camera is what there is until then.
            let at = self
                .character_focus()
                .unwrap_or(self.game.cam.focus);
            live.set_focus([at.x, at.y, at.z]);
        }
        let dropped = self
            .join_win
            .live_world
            .as_ref()
            .map(|live| live.dropped())
            .unwrap_or(0);
        self.info(format!(
            "join live: {} · {} written here{}{}",
            counters.line(),
            self.join_win.live_applied,
            if self.join_win.live_initial_tag { " · initial tag applied" } else { "" },
            if dropped > 0 {
                format!(" · {dropped} batch(es) dropped")
            } else {
                String::new()
            }
        ));
    }

    /// The temporary native bootstrap cover only exists before the first
    /// full-screen live frame. CoreGui and game GUIs take over after that;
    /// neither a character nor complete streaming is a prerequisite.
    pub fn join_cover(&mut self, ctx: &egui::Context) {
        // And gone if the join died under it. A cover with nothing behind it is
        // worse than the editor: the takeover that made it is over, and what is
        // on screen now is a place that will never arrive. It comes down and
        // says so, and the session's own "closed" reason is left in Output.
        // **A session that has stopped is over, whether or not Play started.**
        // The old condition also required `game.play.is_none()`, so a join that
        // closed *after* `start_play` began (which is the normal order: Play
        // starts on the first world, the session closes later) kept an opaque
        // wall over a game that no longer had a server behind it. The only way
        // out was tapping Report, which is exactly what was reported.
        let session_over = self
            .join_win
            .join
            .as_ref()
            .is_some_and(|join| !join.running());
        if self.join_win.cover_until_played && session_over {
            self.join_win.cover_until_played = false;
            if self.game.play.is_none() {
                let verdict = self
                    .join_win
                    .join
                    .as_ref()
                    .and_then(|j| j.report())
                    .and_then(|r| r.verdict());
                if let Some(why) = verdict {
                    self.error(format!("join: {why}"));
                    // Keep the failure report and Retry button in front of the
                    // user instead of dropping them onto an empty baseplate.
                    self.join_win.open = true;
                } else {
                    self.info("join: the session ended before the world arrived");
                }
            } else {
                self.info("join: the session ended; the world it built is still here");
            }
        }
        // The cover is cleared by `live_join_presented`, after the full-screen
        // viewport has actually been drawn (not in the editor frame in which
        // start_play created the runtime). Never cover game/CoreGui after that.
        if !self.join_win.cover_until_played {
            return;
        }
        let Some(phase) = self.join_cover_phase() else {
            return;
        };
        // The report window is drawn from the editor's frame (`join_window`),
        // which runs *before* this and is an `egui::Window`. A cover painted
        // over it hid the numbers a person had just asked for, so while the
        // report is open the cover steps out of its way entirely: it is the
        // same join underneath, and the window's own Close puts the cover back
        // (the window is *only* reachable from this cover — `start_join` closes
        // it on the tap — so "the window is open" always means "the person is
        // reading the report of the join the cover belongs to").
        if self.join_win.open {
            return;
        }
        // Not `screen.min`-sized with the painter: the buttons below are real
        // widgets (`ui.allocate_rect(…, Sense::click())`), which is what makes a
        // *touch* tap a tap. The old version read
        // `ctx.input(|i| i.pointer.any_click())` and compared it with the press
        // position, and a finger on Android produces a click egui only
        // synthesises at the end of a gesture — so Report and Cancel did
        // nothing at all on the phone.
        let screen = ctx.content_rect();
        let mut open_report = false;
        let mut cancel = false;
        egui::Area::new(egui::Id::new("join_cover"))
            .fixed_pos(screen.min)
            .order(egui::Order::Middle)
            .interactable(true)
            .show(ctx, |ui| {
                // The whole screen is the cover: everything under it stays
                // drawn (the world is arriving behind this), but no tap in it
                // reaches the editor.
                let (rect, response) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                let painter = ui.painter_at(rect).with_clip_rect(rect);
                painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(18, 20, 26));
                let _ = response;
                // The three steps, as a list with the current one lit. Drawn
                // rather than laid out with widgets so it cannot scroll.
                let centre = rect.center();
                let has_identity = !self.join_win.metadata_name.is_empty() || self.join_win.metadata_icon.is_some();
                let compact = rect.height() < 420.0;
                let columns = has_identity && compact && rect.width() > 480.0;
                let identity_x = if columns { rect.min.x + rect.width() * 0.25 } else { centre.x };
                let steps_x = if columns { rect.min.x + rect.width() * 0.68 } else { centre.x };
                if has_identity {
                    let icon_size = if compact { 62.0 } else { 100.0 };
                    let top = if columns { (centre.y - 94.0).max(rect.min.y + 8.0) } else { rect.min.y + if compact { 16.0 } else { 32.0 } };
                    if let Some(icon) = &self.join_win.metadata_icon {
                        let image_rect = egui::Rect::from_center_size(egui::pos2(identity_x, top + icon_size / 2.0), egui::vec2(icon_size, icon_size));
                        painter.image(icon.id(), image_rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
                    }
                    let text_y = top + icon_size + 14.0;
                    let max_width = if columns { rect.width() * 0.43 } else { rect.width() - 32.0 };
                    let title = painter.layout(self.join_win.metadata_name.clone(), egui::FontId::proportional(if compact { 18.0 } else { 22.0 }), egui::Color32::WHITE, max_width.max(1.0));
                    let title_height = title.size().y;
                    painter.galley(egui::pos2(identity_x - title.size().x / 2.0, text_y), title, egui::Color32::WHITE);
                    if !self.join_win.metadata_creator.is_empty() {
                        painter.text(egui::pos2(identity_x, text_y + title_height + 10.0), egui::Align2::CENTER_CENTER, format!("By {}", self.join_win.metadata_creator), egui::FontId::proportional(14.0), egui::Color32::from_rgb(180, 185, 195));
                    }
                }
                let mut y = if has_identity && !columns { rect.max.y - if compact { 185.0 } else { 205.0 } } else { centre.y - 46.0 };
                for (label, state) in phase.steps.iter() {
                    let colour = match state {
                        CoverStep::Done => egui::Color32::from_rgb(120, 190, 140),
                        CoverStep::Now => egui::Color32::WHITE,
                        CoverStep::Waiting => egui::Color32::from_rgb(110, 116, 130),
                    };
                    // A done step's tick is the bundled icon font, not U+2713
                    // in the proportional face: neither of egui's two families
                    // has that codepoint — `tests/ui_glyphs.rs` fails the tree
                    // for a literal that no bundled font can draw, and the tick
                    // was drawing as egui's replacement box.
                    let icon = match state {
                        CoverStep::Done => rustudio_engine::ti::glyph("check"),
                        CoverStep::Now => rustudio_engine::ti::glyph("point"),
                        CoverStep::Waiting => None,
                    };
                    let size = if *state == CoverStep::Now { 21.0 } else { 18.0 };
                    // One match, taking `icon` once: the mark and the family it
                    // must be asked for together, in the font that has it.
                    let (mark, family) = match (state, icon) {
                        (CoverStep::Waiting, _) => ("\u{00b7}".to_string(), egui::FontFamily::Proportional),
                        (_, Some((ch, family))) => (ch.to_string(), family),
                        // The icon set is bundled, so these are not reachable,
                        // and both codepoints are in Ubuntu Light's cmap — the
                        // rule `tests/ui_glyphs.rs` holds the rest of the tree to.
                        (CoverStep::Done, None) => ("\u{2714}".to_string(), egui::FontFamily::Proportional),
                        (CoverStep::Now, None) => ("\u{2022}".to_string(), egui::FontFamily::Proportional),
                    };
                    let galley =
                        painter.layout_no_wrap(mark, egui::FontId::new(size, family), colour);
                    // Centred as a whole: the mark and the label are different
                    // fonts, so they are two galleys laid side by side rather
                    // than one `format!`.
                    let gap = 8.0;
                    let mark_size = galley.size();
                    let left = steps_x - (mark_size.x + gap) / 2.0;
                    painter.galley(egui::Pos2::new(left, y - mark_size.y / 2.0), galley, colour);
                    painter.text(
                        egui::Pos2::new(left + mark_size.x + gap, y),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(size),
                        colour,
                    );
                    y += 30.0;
                }
                if let Some(note) = &phase.note {
                    painter.text(
                        egui::Pos2::new(steps_x, y + 12.0),
                        egui::Align2::CENTER_CENTER,
                        note,
                        egui::FontId::proportional(13.0),
                        egui::Color32::from_rgb(140, 146, 160),
                    );
                }
                // The way out of a stall: the numbers, and a cancel. Sized for
                // a finger (Roblox's own controls are 44 points) and laid out
                // with `allocate_ui_at_rect` so egui's own click detection runs
                // for them, which is the difference between a button and a
                // picture of one on a touchscreen.
                let button_y = rect.max.y - 64.0;
                let report = egui::Rect::from_center_size(
                    egui::Pos2::new(centre.x - 76.0, button_y),
                    egui::vec2(140.0, 44.0),
                );
                let leave = egui::Rect::from_center_size(
                    egui::Pos2::new(centre.x + 76.0, button_y),
                    egui::vec2(140.0, 44.0),
                );
                for (button, text) in [(report, "Report"), (leave, "Cancel")] {
                    let response = ui.allocate_rect(button, egui::Sense::click());
                    ui.painter().rect_filled(
                        button,
                        8.0,
                        if response.is_pointer_button_down_on() {
                            egui::Color32::from_rgb(64, 70, 84)
                        } else if response.hovered() {
                            egui::Color32::from_rgb(48, 53, 66)
                        } else {
                            egui::Color32::from_rgb(36, 40, 50)
                        },
                    );
                    ui.painter().text(
                        button.center(),
                        egui::Align2::CENTER_CENTER,
                        text,
                        egui::FontId::proportional(16.0),
                        egui::Color32::from_rgb(220, 224, 232),
                    );
                    if response.clicked() {
                        if text == "Report" {
                            open_report = true;
                        } else {
                            cancel = true;
                        }
                    }
                }
                // Whatever is under the cover must keep being drawn: the world
                // is arriving while this is up.
                ctx.request_repaint();
            });
        if open_report {
            self.join_win.open = true;
            self.join_win.show_text = true;
            // The window is opened after the editor's frame has already drawn
            // it this frame, so ask for another: otherwise the tap opens
            // nothing until the world sends another packet.
            ctx.request_repaint();
        }
        if cancel {
            // Same path as the window's own Stop: a join the person gave up on
            // must leave nothing half-made.
            self.join_win.cancel_requested = true;
        }
        if std::mem::take(&mut self.join_win.cancel_requested) {
            self.abandon_join();
        }
    }

    /// Called after a full-screen client viewport has been drawn. Before this
    /// point there is no CoreGui surface to show, so a bootstrap cover is still
    /// needed; afterwards it must not obscure CoreGui or a game's own GUI.
    pub fn live_join_presented(&mut self) {
        if self.join_win.cover_until_played
            && self.game.play.as_ref().is_some_and(|play| play.mode == rustudio_engine::runtime::RunMode::Client)
        {
            self.join_win.cover_until_played = false;
            log::info!("join: handed the bootstrap cover to the live game and CoreGui");
        }
    }

    /// Put the editor's own Show Core UI setting back after a join turned it on
    /// (`start_play` for `RunMode::Client`), once per session.
    pub fn restore_core_gui(&mut self) {
        // (`Some(false)`: the join turned it on over a saved "off"; `Some(true)`
        // is what a person already had, and restoring is a no-op then.)
        if let Some(was) = self.join_win.core_gui_was.take() {
            self.ui.show_core_gui = was;
            self.game.show_core_gui = was;
        }
    }

    /// Give up on a join: drop the session and put the editor back.
    ///
    /// A join the person cancelled must leave nothing half-made — no cover, no
    /// session, and Stop taken so the world it had started building is gone.
    pub fn abandon_join(&mut self) {
        if let Some(live) = self.join_win.live_world.as_ref() {
            live.request_stop();
        }
        self.join_win.join = None;
        self.join_win.metadata_rx = None;
        self.join_win.metadata_universe_pending = false;
        self.join_win.metadata_wait_started = None;
        self.join_win.direct_place = None;
        self.join_win.creator_identity = None;
        self.join_win.live_world = None;
        self.join_win.live = None;
        self.join_win.live_initial_tag = false;
        self.join_win.live_remote_pending = Default::default();
        self.join_win.live_animation_sent = Default::default();
        self.join_win.cover_until_played = false;
        self.join_win.installed = false;
        self.join_win.play_next_tick = false;
        self.join_win.play_started_at = None;
        self.join_win.loaded = false;
        self.join_win.loading_guard_at = None;
        self.join_win.live_reported = false;
        self.join_win.live_report_at = None;
        if self.game.play.is_some() {
            self.request_stop();
        }
        self.restore_core_gui();
        self.restore_place_context();
        self.info("join: cancelled");
    }

    /// What the cover should say, or `None` when no join is in flight.
    ///
    /// The three steps are the three waits, in order, and each is *observed*
    /// rather than timed: a cover that guesses its phase is a cover that lies
    /// about a stall.
    fn join_cover_phase(&self) -> Option<CoverPhase> {
        // A join the person started and the editor has not finished installing.
        let joining = self.join_win.join.as_ref().is_some_and(|j| j.running());
        let playing = self.game.play.is_some();
        if !joining && !playing && !self.join_win.cover_until_played {
            return None;
        }
        let has_world = self.join_win.installed || self.game.doc.dom.len() > 8;
        let stats = self.join_win.join.as_ref().map(|j| j.stats());
        let stage = stats
            .as_ref()
            .map(|s| s.stage_name())
            .unwrap_or("starting");
        let bound = self
            .game
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .is_some();
        // A session whose world is playing is past the handshake whatever its
        // stage name still says: the stage is the *session's*, and the session
        // keeps streaming long after Play started. (Before this, the cover went
        // on saying "Joining" with a world on screen behind it.)
        let signed_in = playing || !matches!(stage, "idle" | "allocated");
        let mut steps = Vec::with_capacity(3);
        steps.push((
            "Joining".to_string(),
            if signed_in { CoverStep::Done } else { CoverStep::Now },
        ));
        steps.push((
            "Loading world".to_string(),
            match (signed_in, has_world) {
                (true, true) => CoverStep::Done,
                (true, false) => CoverStep::Now,
                _ => CoverStep::Waiting,
            },
        ));
        steps.push((
            "Waiting for your character".to_string(),
            match (has_world, bound) {
                (true, true) => CoverStep::Done,
                (true, false) => CoverStep::Now,
                _ => CoverStep::Waiting,
            },
        ));
        // The note says whether the handshake went, because it is the one
        // number that explains a join that has instances and no character:
        // `stream` is what tells a streaming server the spawn region arrived.
        let note = self.join_win.live.as_ref().map(|c| {
            let mut line = format!(
                "{} instances · {} packets · stream {} · {} s",
                c.instances,
                c.packets,
                if c.streaming_ready { "acked" } else { "no-ack" },
                c.seconds
            );
            if playing {
                line.push_str(" · the rest of the place streams in as you play");
            } else if let Some(reason) = handover_wait_reason(
                self.join_win.live_initial_tag,
                replicated_local_player(&self.game.doc, self.game.account.user_id()).is_some(),
            ) {
                line.push_str(" · ");
                line.push_str(reason);
            }
            line
        });
        Some(CoverPhase { steps, note })
    }

    /// The join window, drawn over the editor while it is open.
    pub fn join_window(&mut self, ctx: &egui::Context) {
        while let Some(reply) = self.join_win.metadata_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match reply {
                JoinMetadataReply::Universe(universe) => {
                    self.join_win.metadata_universe = Some(universe);
                    self.join_win.metadata_universe_pending = false;
                    self.join_win.metadata_wait_started = None;
                    // If Play started before the HTTP response, publish the
                    // identity through the runtime so property waiters wake.
                    let root = self.game.doc.dom.root_ref();
                    if !matches!(self.game.doc.prop(root, "GameId"), Some(Variant::Int64(n)) if n != 0) {
                        self.game.with_live_client(|rt| rt.apply_prop(root, "GameId", Variant::Int64(universe as i64)));
                    }
                }
                JoinMetadataReply::Details { name, creator, identity } => {
                    self.join_win.metadata_name = name;
                    self.join_win.metadata_creator = creator;
                    self.join_win.creator_identity = identity;
                    if self.game.play.is_some() {
                        self.apply_direct_join_creator();
                    }
                }
                JoinMetadataReply::Icon(image) => {
                    self.join_win.metadata_icon = Some(ctx.load_texture("join_experience_icon", image, egui::TextureOptions::LINEAR));
                }
                JoinMetadataReply::Error(error) => {
                    self.join_win.metadata_universe_pending = false;
                    self.join_win.metadata_wait_started = None;
                    self.info(format!("join: experience details unavailable: {error}"));
                }
            }
        }
        // A joined world is installed on one frame and played on the next: F5
        // reads the document, and `set_document` has to have finished with it
        // before Play copies it as its server DataModel.
        if std::mem::take(&mut self.join_win.play_next_tick) {
            if self.game.play.is_some() {
                self.info("join: a session is already running (Shift+F5 stops it)");
            } else if self.place_loading() {
                // A place still loading would defer the Play and lose it.
                self.join_win.play_next_tick = true;
            } else if !self.join_win.live_initial_tag
                || replicated_local_player(&self.game.doc, self.game.account.user_id()).is_none()
            {
                // The scheduled handover runs a frame later; the Player may
                // have disappeared in between. Recheck before starting scripts.
                self.join_win.play_next_tick = true;
            } else if rustudio_core::rustudio_settings::core_scripts()
                && matches!(rustudio_engine::player_experience::status(), rustudio_engine::player_experience::Status::Preparing)
                && self.join_win.started.is_some_and(|started| started.elapsed() < Duration::from_secs(90))
            {
                // Keep applying replication while Player content downloads and
                // validates. Bound the wait so a broken CDN cannot trap a join.
                self.join_win.play_next_tick = true;
                ctx.request_repaint_after(Duration::from_millis(150));
            } else if self.join_win.waiting_for_universe(Instant::now()) {
                // Early scripts may read game.GameId once and never retry.
                // Give the independent lookup a bounded chance to finish.
                self.join_win.play_next_tick = true;
                ctx.request_repaint_after(Duration::from_millis(150));
            } else {
                if self.join_win.metadata_universe.is_none() {
                    self.warn("join: universe ID unavailable at client startup; game.GameId may be 0 until resolved");
                }
                // `RunMode::Client`, not `RunMode::Play`. `Play` is Play *Solo*:
                // it clones the edit DataModel into a local server, runs that
                // server's `Script`s and spawns a character from the place's own
                // SpawnLocation. A person who joined someone else's place is not
                // running that place — a server somewhere else is — and a local
                // copy of it is a second world that nothing replicates to. The
                // native client has no local server at all; it draws the
                // replicated DataModel and binds to the character the server
                // makes.
                //
                // (`rustudio_engine::runtime::RunMode`, not `crate::runtime`'s:
                // `start_play` and `play_when_loaded` use the engine's enum, and
                // the two are separate types with the same variant names.)
                let start_play_started = Instant::now();
                self.start_play(rustudio_engine::runtime::RunMode::Client);
                self.join_win.live_start_play_time += start_play_started.elapsed();
                if !self.game.play.as_ref().is_some_and(|p| p.mode == rustudio_engine::runtime::RunMode::Client) {
                    // start_play already logged the underlying error. Do not
                    // print a success or retry it every frame: a broken Luau
                    // module otherwise looks like an endless joining screen.
                    if let Some(live) = &self.join_win.live_world { live.request_stop(); }
                    self.join_win.cover_until_played = false;
                    self.join_win.play_next_tick = false;
                    self.join_win.open = true;
                    self.join_win.show_text = true;
                    self.restore_core_gui();
                    self.error("join: client runtime did not start; see the preceding error in Output");
                    return;
                }
                self.join_win.play_started_at = Some(Instant::now());
                // **The check the reviewer asked for**: after Play has had the
                // document, does the join's own id map still name this
                // document's instances? If it does not, every later delta is
                // written into refs that belong to nothing — the world arrives
                // once and then stands still while packets keep coming. That is
                // what `entered the placed live` followed by a frozen game was,
                // so it is counted and said out loud rather than assumed.
                let matched = self
                    .join_win
                    .live_local
                    .as_ref()
                    .map(|live| live.matches(&self.game.doc));
                let mapped = self.join_win.live_local.as_ref().map_or(0, |l| l.len());
                match matched {
                    Some(true) => self.info(format!(
                        "join: playing the replicated place — {} instance id(s) still bound to this document; streaming continues",
                        mapped
                    )),
                    Some(false) => self.error(format!(
                        "join: the live id map does not name this document ({} id(s)): later deltas would be lost. Stop and join again.",
                        mapped
                    )),
                    None => {}
                }
                self.info("join: entered the placed live (Shift+F5 leaves)");
            }
        }
        let mut open = self.join_win.open;
        let mut start = false;
        let mut install = false;
        let mut play = false;
        let mut close = false;
        let mut copy_report: Option<String> = None;
        let mut show_text = self.join_win.show_text;
        if !open {
            return;
        }
        let running = self.join_win.running();
        let lines = self
            .join_win
            .join
            .as_ref()
            .map(|join| join.lines())
            .unwrap_or_else(|| vec!["join: not started".to_owned()]);
        let stats = self
            .join_win
            .join
            .as_ref()
            .map(|join| join.stats())
            .unwrap_or_default();
        let verdict = self
            .join_win
            .join
            .as_ref()
            .and_then(|join| join.report())
            .and_then(|report| report.verdict());
        let finished = self.join_win.join.is_some() && !running;
        let installed = self.join_win.installed;
        // A world exists as soon as the session created an instance; it is
        // handed over by `take_document` (once), after which `installed` is
        // true and this stops mattering.
        let has_world = stats.created > 0 || stats.packets > 0;
        let waited = self
            .join_win
            .started
            .map(|at| at.elapsed().as_secs())
            .unwrap_or(0);
        let started = self.join_win.join.is_some();
        let mut place_text = std::mem::take(&mut self.join_win.place_text);
        // (taken out for the same reason: the window's closure holds `self`
        // immutably, and this is written by it.)
        let mut place_focus = std::mem::take(&mut self.join_win.place_focus);

        // `self.join_win` is not touched inside the closure: everything the
        // window draws was taken above, and what it asks for is applied below.
        egui::Window::new("Join a place")
            .open(&mut open)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Place");
                    // **Focus is given, not taken.** On Android a focused text
                    // field *is* the soft keyboard: opening the report from the
                    // join cover put a keyboard over the report, and the taps
                    // meant for its buttons went to the keyboard. So the field
                    // holds the focus only after a tap on it (`place_focus`,
                    // which the window clears when it closes), and a focus it
                    // acquired without one is released here on the frame it
                    // appeared. A desk keeps the old behaviour: the field is
                    // ready to type into as soon as the window opens.
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut place_text)
                            .id(egui::Id::new(PLACE_FIELD_ID))
                            .desired_width(120.0)
                            .hint_text("1818"),
                    );
                    if response.clicked() {
                        place_focus = true;
                    }
                    if !place_focus
                        && ui.memory(|m| m.has_focus(egui::Id::new(PLACE_FIELD_ID)))
                    {
                        ui.memory_mut(|m| m.surrender_focus(egui::Id::new(PLACE_FIELD_ID)));
                    }
                    if ui
                        .add_enabled(!running, egui::Button::new("Join"))
                        .on_hover_text("Sign in, allocate a server, dial it and play")
                        .clicked()
                    {
                        start = true;
                    }
                    if running {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new(format!("joining… {waited}s"))
                                .color(rustudio_engine::theme::TEXT_DIM),
                        );
                    }
                });
                ui.add_space(6.0);
                // The report: one line per stage, the failure named, the stage
                // it reached and the total. This is what a phone cannot
                // otherwise hand back.
                for line in &lines {
                    ui.monospace(line);
                }
                if finished {
                    ui.add_space(6.0);
                    ui.separator();
                    match verdict.clone() {
                        Some(why) => {
                            ui.colored_label(rustudio_engine::theme::ERROR, &why);
                            ui.label(
                                egui::RichText::new(
                                    "Send this window's text back: each named stage is a different \
                                     bug (docs/JOIN-M2.md).",
                                )
                                .color(rustudio_engine::theme::TEXT_DIM),
                            );
                        }
                        None => {
                            ui.colored_label(
                                rustudio_engine::theme::SELECT,
                                "the session ran: the world was replicated",
                            );
                        }
                    }
                    if let Some(at) = self.join_win.copied_at {
                        if at.elapsed().as_secs() < 4 {
                            ui.label(
                                egui::RichText::new("copied — paste it back (a chat, a note)")
                                    .color(rustudio_engine::theme::SELECT),
                            );
                        }
                    }
                    ui.horizontal(|ui| {
                        if verdict.is_some()
                            && ui
                                .button(egui::RichText::new("Retry").strong())
                                .on_hover_text("Reset network connections and try joining this place again")
                                .clicked()
                        {
                            rustudio_account::api::reset_agent_pool();
                            start = true;
                        }
                        if ui
                            .button("Copy the report")
                            .on_hover_text("Puts the report on the system clipboard")
                            .clicked()
                        {
                            copy_report = Some(lines.join("\n"));
                        }
                        if ui
                            .button("Show as text")
                            .on_hover_text("If a copy does not reach the clipboard, select this by hand")
                            .clicked()
                        {
                            show_text = !show_text;
                        }
                        // Offered whenever the session built *any* world — a
                        // join that replicated a handful of instances and then
                        // ended is still a join, and the world it built is
                        // what says so. (Before this, only a session with
                        // packets *and* a finished report offered it, so a
                        // session still finishing showed nothing at all.)
                        if has_world && !installed {
                            if ui
                                .button("Open the place")
                                .on_hover_text("Install the world the session built into the editor")
                                .clicked()
                            {
                                install = true;
                            }
                            // The difference is what a joined place is for:
                            // opening installs it as an editable document,
                            // playing runs it with a character, which is what
                            // a person who pressed Join on someone else's
                            // place expects to get.
                            if ui
                                .button("Play the place")
                                .on_hover_text(
                                    "Install the world and start it: server and client, with your character",
                                )
                                .clicked()
                            {
                                install = true;
                                play = true;
                            }
                        }
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                }
                if show_text {
                    ui.add_space(6.0);
                    // Not wrapped, not truncated: a plain box whose text can be
                    // selected, for the case where the clipboard does not take
                    // the copy. Scrolls sideways, as a terminal would.
                    let mut text = lines.join("\n");
                    ui.add(
                        egui::TextEdit::multiline(&mut text)
                            .desired_rows(8)
                            .code_editor()
                            .desired_width(f32::INFINITY),
                    );
                }
                if started {
                    ui.add_space(4.0);
                    // The counters move as packets arrive, so a join that is
                    // working looks different from one that is not; the
                    // deadline says how much longer it will try.
                    let left = SESSION_SECONDS.saturating_sub(waited);
                    let mut line = format!(
                        "stage {} · {} stream(s) · {} packet(s) · {} created · sync {}/{} · {} unhandled",
                        stats.stage_name(),
                        stats.streams,
                        stats.packets,
                        stats.created,
                        stats.sync_replies,
                        stats.sync_requests,
                        stats.unhandled
                    );
                    if running {
                        line.push_str(&format!(" · {} s left", left));
                    }
                    ui.label(
                        egui::RichText::new(line).color(rustudio_engine::theme::TEXT_DIM),
                    );
                }
            });

        // The field's text goes back, and the window's own ✕ is honoured.
        self.join_win.place_text = place_text;
        self.join_win.place_focus = place_focus;
        // Close goes back to the cover while the join is still loading — it
        // opened the window from the cover, and the window closing must not put
        // the editor back. Once nothing is loading it closes for good.
        if close {
            // The window steps aside; the cover (still up, because the join is
            // still loading) takes the screen back on this same frame.
            self.join_win.open = false;
            self.join_win.show_text = false;
        } else {
            self.join_win.open = open && (running || !close);
        }
        if start {
            match self.join_win.place() {
                Some(place) => self.start_join(place),
                None => self.join_win.open = true,
            }
        }
        if install {
            // A button press on a session that is *live* means "show me the
            // world now", and the world is already in the editor: the swap in
            // `live_join_frame` put it there the moment the session had one.
            if !self.join_win.installed {
                self.install_join_world();
            }
        }
        if play {
            // Deferred for the same reason the automatic path is: the install
            // below calls `set_document`, and Play copies the document.
            self.join_win.play_next_tick = true;
        }
        self.join_win.show_text = show_text;
        if let Some(report) = copy_report.clone() {
            // Straight to the system clipboard, not through egui's output
            // commands: the window that runs this is drawn after the frame's
            // copy hook, and the report is the one thing on this page that a
            // person has to be able to get out of the app.
            #[cfg(target_os = "android")]
            crate::android::clipboard::set(report.clone());
            ctx.copy_text(report.clone());
            self.join_win.copied_at = Some(Instant::now());
            self.info(format!(
                "join report copied ({} characters)",
                report.chars().count()
            ));
        }
        // A running join repaints itself; a finished one stops asking.
        if self.join_win.running() {
            ctx.request_repaint_after(Duration::from_millis(150));
            return;
        }
        if !finished || installed {
            return;
        }
        // A finished session that built instances **installs them by itself**:
        // the world is the evidence that the join worked, and before this the
        // only sign of a successful session was a number in a report — the
        // place stayed empty until a button was found. The report still says
        // what happened, and the window stays up over the world.
        // A live session has been showing the place since its first instance:
        // there is nothing to install, and `installed` is already true.
        if !self.join_win.installed && has_world && world_worth_opening(stats.as_ref()) {
            self.install_join_world();
        }
        // A *bounded* join (M2) is played when it finishes: the place arrived in
        // one piece and the session is over, so F5 on the result is what shows
        // it working. A live session is not played that way — the world it draws
        // is the server's, still changing under it, and pressing F5 would copy
        // it into a *local* server DataModel that the server knows nothing
        // about. A live join keeps the world in the editor and keeps it live.
        if let Some(place) = self.join_win.place() {
            if !self.join_win.recent.iter().any(|r| r.place_id == place) {
                self.remember_join(place, self.join_win.installed);
            }
        }
    }

    /// Press Join for `place` (Start Page, the ribbon, `RUSTUDIO_JOIN`).
    pub fn join_place(&mut self, place: u64) {
        // From the start page (UniversalApp or the native home): the
        // session's end returns here instead of to the editor.
        self.join_home = true;
        self.join_home_played = false;
        self.start_join(place);
    }

    /// Per-frame (app.rs ui): a start-page join whose session has ended —
    /// it played, then stopped — returns to the start page (UniversalApp)
    /// instead of the editor, discarding the joined world for a blank
    /// place. A join that never played (failed/cancelled) stays in the
    /// editor with its report, as before.
    pub fn home_join_tick(&mut self) {
        if !self.join_home {
            return;
        }
        if self.game.is_playing() {
            self.join_home_played = true;
            return;
        }
        if self.join_home_played && !self.join_win.running() {
            self.join_home = false;
            self.join_home_played = false;
            self.set_document(crate::start_page::templates::baseplate());
            self.show_start_page();
        }
    }

    /// Start the join the window's own **Join** button asks for.
    fn start_join(&mut self, place: u64) {
        // Don't replace the document while a play session or another join is
        // still using it. Otherwise the live handover sees an existing Play,
        // never starts its client, and the running VM loses its document.
        if self.game.is_playing() || self.join_win.running() {
            self.warn("join: stop the current play session or cancel the current join before starting another");
            self.join_win.open = true;
            return;
        }
        if rustudio_core::rustudio_settings::core_scripts() {
            // Download, authenticate and normalize Player CoreGui off-thread
            // while the network session and initial world are being prepared.
            rustudio_engine::player_experience::start();
        }
        self.join_win.place_text = place.to_string();
        self.join_win.direct_place = Some(place);
        self.join_win.metadata_universe = None;
        self.join_win.metadata_universe_pending = true;
        self.join_win.metadata_wait_started = None;
        self.join_win.metadata_name.clear();
        self.join_win.metadata_creator.clear();
        self.join_win.creator_identity = None;
        self.join_win.metadata_icon = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.join_win.metadata_rx = Some(rx);
        std::thread::spawn(move || join_metadata_worker(place, tx));
        // **The window closes on the tap, and the cover takes its place.** The
        // window is the *editor's* chrome: leaving it up meant the tap on Join
        // put a window over a Studio 3D view, which is the "it opened the
        // editor's loading chrome" report. A person who joins a game gets a
        // loading screen and then the game; the window with the numbers comes
        // back only if they ask for it (the cover's Report button, below).
        self.join_win.open = false;
        self.join_win.show_text = false;
        // A live session: no deadline (`0`), and a world handover so the place
        // is drawn from the first instance the server sends rather than after a
        // session has ended. M2's bounded join — thirty seconds, then the world
        // — is still reachable for a harness (`RUSTUDIO_JOIN_SECONDS`), and is
        // what a report is taken from.
        let seconds = std::env::var("RUSTUDIO_JOIN_SECONDS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let live = rustudio_join::live_world::LiveWorld::new();
        self.join_win.live_world = Some(live.clone());
        self.join_win.live = None;
        self.join_win.live_frame_timing = LiveFrameTiming::default();
        self.join_win.live_apply_time = Duration::ZERO;
        self.join_win.live_start_play_time = Duration::ZERO;
        self.join_win.debug_live_dom = std::env::var("RUSTUDIO_JOIN_DEBUG_DOM").as_deref() == Ok("1");
        self.join_win.live_logged_at = None;
        self.join_win.live_report_at = None;
        self.join_win.live_reported = false;
        // A second join does not inherit the first one's clocks: with them,
        // `LIVE_SETTLE_BOUND` would already have elapsed on the first batch and
        // Play would start mid-patch — the thing the settle rule exists to stop.
        self.join_win.live_first_batch = None;
        self.join_win.live_last_batch = None;
        self.join_win.loaded = false;
        self.join_win.loading_guard_at = None;
        self.join_win.play_next_tick = false;
        self.join_win.play_started_at = None;
        // A joined place fills the screen, as it does on Roblox: the game is
        // the whole window, not the dock's 3D view with Studio around it. That
        // is also what makes the joining cover a cover — and it is what
        // `play_full_frame` draws with a Stop escape hatch for a live client.
        self.ui.play_full = true;
        self.play_full_exit = false;
        // The cover goes up now, on the tap, not when the first packet lands:
        // what it is hiding is the *editor*, and the editor is what is on
        // screen between those two moments.
        self.join_win.cover_until_played = true;
        // A new session's deltas describe a world built from nothing, so the
        // editor's half starts from nothing too. Carrying the id map across
        // would bind this session's `scope:index` to the previous one's refs.
        self.join_win.live_local = Some(Default::default());
        self.join_win.live_converter = Default::default();
        self.join_win.live_applied = 0;
        self.join_win.live_initial_tag = false;
        self.join_win.live_remote_pending = Default::default();
        self.join_win.live_animation_sent = Default::default();
        // The world the deltas are applied to has to be the one they were built
        // against: a session starts from an empty DataModel, so the editor's
        // document is emptied the same way. `Document::empty()` and not
        // `set_document`, which also tears down the project, the tabs and the
        // selection — a join is not a file being opened, and the place it
        // replaces is a scratch one until the server's arrives.
        self.game.doc = rustudio_core::doc::Document::empty();
        // Set this before the live world can request assets. Resolution is
        // batched and keys requests by this context.
        rustudio_account::session::set_place_context(place);
        rustudio_core::assets::forget_refusals();
        self.game.assets.retry_failed();
        self.join_win.join = Some(rustudio_join::join::start_live(
            place,
            seconds,
            cookie_source(),
            Some(live),
        ));
        self.join_win.started = Some(Instant::now());
        self.join_win.installed = false;
        self.info(format!(
            "join {place}: signing in (the place arrives while it runs{})",
            if seconds == 0 {
                String::new()
            } else {
                format!(", for at most {seconds} s")
            }
        ));
    }

    /// Remember a place this device joined, newest first, one entry per place.
    fn remember_join(&mut self, place: u64, world_installed: bool) {
        let _ = world_installed;
        let entries = &mut self.join_win.recent;
        entries.retain(|r| r.place_id != place);
        entries.insert(
            0,
            crate::start_page::home::RecentJoin {
                place_id: place,
                label: format!("Place {place}"),
                ago_s: 0,
            },
        );
        entries.truncate(8);
    }

    /// Install the world a finished session built into the editor.
    ///
    /// The end of a *bounded* join (M2): the session collected the place and
    /// hands it over once. A live session's world is already being drawn — its
    /// handover has been swapping it in every frame — so this is only reached
    /// when there is nothing to swap and the session has ended, which is the
    /// one case where `take_document` still has a place in it.
    fn install_join_world(&mut self) {
        // Both taken before anything else touches `self`: `join` borrows the
        // window, and `set_document` needs the editor mutably.
        let Some((world, stats)) = self
            .join_win
            .join
            .as_ref()
            .map(|join| (join.take_document(), join.stats()))
        else {
            return;
        };
        let Some(world) = world else {
            self.info("join: the session built no world to open");
            return;
        };
        self.set_document(world);
        self.join_win.installed = true;
        if let Some(place) = self.join_win.place() {
            self.remember_join(place, true);
        }
        self.info(format!(
            "join: {} instance(s) created, {} removed, {} propert{} written",
            stats.created,
            stats.removed,
            stats.properties,
            if stats.properties == 1 { "y" } else { "ies" }
        ));
    }
}

/// The local character's root position in one document, or `None`.
///
/// Free rather than a method so it can be tested against a document with no
/// editor around it: the lookup is four properties and a geometry read, and the
/// only thing that can go wrong is doing it against the wrong player.
fn character_focus_in(doc: &rustudio_core::doc::Document) -> Option<glam::Vec3> {
    let (_, frame) = character_root_frame(doc)?;
    let p = frame.position;
    (p.x.is_finite() && p.y.is_finite() && p.z.is_finite())
        .then(|| glam::Vec3::new(p.x, p.y, p.z))
}

/// The local character's root part and its `CFrame`, in one document.
///
/// The `Ref` is what the physics uplink needs (the wire names an instance by
/// `scope:index`, not by position) and the frame is what the camera and the
/// streamer need. Both sides must resolve the root the *same* way, or a client
/// would stand in one place and tell the server it is in another.
fn character_root_frame(
    doc: &rustudio_core::doc::Document,
) -> Option<(rbx_dom_weak::types::Ref, rbx_dom_weak::types::CFrame)> {
    // `Players.LocalPlayer` names our Player, and `Player.Character` names
    // the model: the same pair `run`'s character binding uses, so this can
    // never point at somebody else's character.
    let players = doc.dom.get_by_ref(doc.dom.root_ref()).and_then(|root| {
        root.children()
            .iter()
            .find(|r| {
                doc.dom
                    .get_by_ref(**r)
                    .is_some_and(|i| i.class.as_str() == "Players")
            })
            .copied()
    })?;
    let local = match doc.prop(players, "LocalPlayer") {
        Some(Variant::Ref(r)) if !r.is_none() => r,
        _ => return None,
    };
    let character = match doc.prop(local, "Character") {
        Some(Variant::Ref(r)) if !r.is_none() => r,
        _ => return None,
    };
    // The root: `PrimaryPart` when it is named, else `character_root` /
    // `rig_nominal_root` (supporting `Humanoid.RootPart`, `HumanoidRootPart`,
    // `Torso`, and custom rigs), else the character's own `CFrame`.
    let root = match doc.prop(character, "PrimaryPart") {
        Some(Variant::Ref(r)) if !r.is_none() && doc.exists(r) => Some(r),
        _ => doc
            .character_root(character)
            .or_else(|| doc.rig_nominal_root(character)),
    };
    let target = root.unwrap_or(character);
    let frame_of = |r| match doc.prop(r, "CFrame") {
        Some(Variant::CFrame(frame)) => Some(frame),
        _ => None,
    };
    let frame = match frame_of(target) {
        Some(frame) => frame,
        // A `Model` has no `CFrame`; take the first child that has one, as
        // the scene does when it has to place a model.
        _ => {
            let child = doc
                .dom
                .get_by_ref(target)?
                .children()
                .iter()
                .copied()
                .find(|c| frame_of(*c).is_some())?;
            frame_of(child)?
        }
    };
    Some((target, frame))
}

/// `"scope:index"` as the wire's two-number instance key.
///
/// The same split the session makes of the ids it sends (`parse_instance_guid`
/// there), and the same refusal: scope zero is not a scope, and a frame that
/// names one cannot be placed.
fn parse_wire_id(id: &str) -> Result<(u32, u32), ()> {
    let (scope, index) = id.split_once(':').ok_or(())?;
    let scope: u32 = scope.parse().map_err(|_| ())?;
    let index: u32 = index.parse().map_err(|_| ())?;
    if scope == 0 {
        return Err(());
    }
    Ok((scope, index))
}

#[cfg(test)]
mod live_handover_tests {
    #[test]
    fn bootstrap_scene_is_hidden_only_before_play() {
        use super::hide_live_bootstrap_scene;
        assert!(hide_live_bootstrap_scene(true, false, false));
        assert!(!hide_live_bootstrap_scene(true, false, true));
        assert!(!hide_live_bootstrap_scene(true, true, false));
        assert!(!hide_live_bootstrap_scene(false, false, false));
        assert!(!hide_live_bootstrap_scene(false, true, false));
    }

    #[test]
    fn replication_budget_grows_with_backlog_and_is_bounded() {
        use super::{live_drain_budget, LIVE_DRAIN_BUDGET};
        assert_eq!(live_drain_budget(false, 0), LIVE_DRAIN_BUDGET * 4);
        assert_eq!(live_drain_budget(true, 0), LIVE_DRAIN_BUDGET * 2);
        assert_eq!(live_drain_budget(true, 3), LIVE_DRAIN_BUDGET * 2);
        assert_eq!(live_drain_budget(true, 4), LIVE_DRAIN_BUDGET * 3);
        assert_eq!(live_drain_budget(true, 12), LIVE_DRAIN_BUDGET * 5);
        assert_eq!(live_drain_budget(true, 31), LIVE_DRAIN_BUDGET * 5);
        assert_eq!(live_drain_budget(false, 64), LIVE_DRAIN_BUDGET * 8);
        assert_eq!(live_drain_budget(false, 256), LIVE_DRAIN_BUDGET * 12);
        assert_eq!(live_drain_budget(false, usize::MAX), LIVE_DRAIN_BUDGET * 16);
        assert_eq!(live_drain_budget(true, 32), LIVE_DRAIN_BUDGET * 7);
        assert_eq!(live_drain_budget(true, 128), LIVE_DRAIN_BUDGET * 10);
        assert_eq!(live_drain_budget(true, 512), LIVE_DRAIN_BUDGET * 14);
        assert_eq!(live_drain_budget(true, usize::MAX), LIVE_DRAIN_BUDGET * 14);
    }

    #[test]
    fn frame_pacing_reports_wall_clock_intervals_and_resets() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let mut timing = super::LiveFrameTiming::default();
        assert!(timing.observe(start).is_none());
        timing.observe_batch(start, start + Duration::from_millis(25));
        timing.observe_batch(start, start + Duration::from_millis(40));
        assert_eq!(timing.batch_count, 2);
        assert_eq!(timing.batch_age, Duration::from_millis(65));
        assert_eq!(timing.batch_age_max, Duration::from_millis(40));
        timing.observe_drain(3, 12, Duration::from_millis(4));
        timing.observe_drain(1, 40, Duration::from_millis(8));
        assert_eq!((timing.drain_batches_max, timing.drain_actions_max), (3, 40));
        assert_eq!(timing.drain_wall_max, Duration::from_millis(8));
        for i in 1..500 {
            assert!(timing.observe(start + Duration::from_millis(i * 20)).is_none());
        }
        let (fps, worst, slow, frames) = timing.observe(start + Duration::from_secs(10)).unwrap();
        assert_eq!(frames, 500);
        assert!((fps - 50.0).abs() < 0.001);
        assert!((worst - 20.0).abs() < 0.001);
        assert_eq!(slow, 0);
        assert!(timing.observe(start + Duration::from_millis(10_100)).is_none());
        let (_, worst, slow, _) = timing.observe(start + Duration::from_secs(20)).unwrap();
        assert!((worst - 9_900.0).abs() < 0.001 && slow >= 1);
        // Clearing the accumulator on hide/cover prevents the pause from
        // becoming a frame gap when observation resumes.
        timing = super::LiveFrameTiming::default();
        assert!(timing.observe(start + Duration::from_secs(100)).is_none());
        assert!(timing.observe(start + Duration::from_millis(100_020)).is_none());
        assert_eq!(timing.slow, 0);
    }

    #[test]
    fn loaded_screen_guard_rechecks_after_each_grace_period() {
        use std::time::Duration;
        assert!(!super::loading_guard_due(None));
        assert!(!super::loading_guard_due(Some(Duration::from_secs(2))));
        assert!(super::loading_guard_due(Some(Duration::from_secs(3))));
        // After a check, the timer is reset rather than permanently disarmed.
        assert!(!super::loading_guard_due(Some(Duration::ZERO)));
        assert!(super::loading_guard_due(Some(Duration::from_secs(3))));
    }

    #[test]
    fn initial_replication_marker_starts_unseen() {
        assert!(!super::JoinWindow::new().live_initial_tag);
    }

    #[test]
    fn direct_join_identity_does_not_follow_edited_text() {
        let mut join = super::JoinWindow::new();
        assert_eq!(join.direct_join_ids(), None);
        join.direct_place = Some(123);
        join.place_text = "456".into();
        assert_eq!(join.direct_join_ids(), Some((0, 123)));
        join.metadata_universe = Some(789);
        assert_eq!(join.direct_join_ids(), Some((789, 123)));
    }

    #[test]
    fn universe_lookup_wait_is_bounded_and_identity_is_ready_before_play() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut join = super::JoinWindow::new();
        join.direct_place = Some(123);
        assert!(!join.waiting_for_universe(now));
        join.metadata_universe_pending = true;
        assert!(join.waiting_for_universe(now));
        assert!(join.waiting_for_universe(now + Duration::from_millis(4_999)));
        assert!(!join.waiting_for_universe(now + Duration::from_secs(5)));
        // A late response is still usable, and the next Play sees it.
        join.metadata_universe = Some(789);
        join.metadata_universe_pending = false;
        join.metadata_wait_started = None;
        assert!(!join.waiting_for_universe(now + Duration::from_secs(6)));
        assert_eq!(join.direct_join_ids(), Some((789, 123)));
        // A failed lookup also releases the wait rather than blocking the join.
        join.metadata_universe = None;
        assert!(!join.waiting_for_universe(now + Duration::from_secs(7)));
    }

    #[test]
    fn details_match_universe_and_accept_group_or_user_creator() {
        let data = serde_json::json!({"data": [
            {"id": 1, "name": "Wrong", "creator": {"name": "Other"}},
            {"id": 2, "name": "Experience", "creator": {"id": 33, "name": "Group Name", "type": "Group"}},
            {"id": 3, "name": "Another", "creator": {"id": 44, "name": "Username", "type": "User"}},
            {"id": 5, "name": "Unknown", "creator": {"id": 55, "name": "Someone", "type": "Other"}}
        ]});
        use rustudio_account::cloud::CreatorKind;
        assert_eq!(super::parse_join_details(&data, 2), Some(("Experience".into(), "Group Name".into(), Some(super::JoinCreator { id: 33, kind: CreatorKind::Group }))));
        assert_eq!(super::parse_join_details(&data, 3), Some(("Another".into(), "Username".into(), Some(super::JoinCreator { id: 44, kind: CreatorKind::User }))));
        assert_eq!(super::parse_join_details(&data, 5), Some(("Unknown".into(), "Someone".into(), None)));
        assert_eq!(super::parse_join_details(&data, 4), None);
    }
    use super::*;

    #[test]
    fn replicated_player_is_found_before_local_player_is_assigned() {
        use rbx_dom_weak::InstanceBuilder;
        let mut doc = rustudio_core::doc::Document::new_place();
        let players = doc.find_child(doc.dom.root_ref(), "Players").unwrap();
        doc.dom.insert(players, InstanceBuilder::new("Player")
            .with_name("Other").with_property("UserId", 12_i64));
        let local = doc.dom.insert(players, InstanceBuilder::new("Player")
            .with_name("Local").with_property("UserId", 34_i64));
        assert_eq!(replicated_local_player(&doc, Some(34)), Some(local));
        assert_eq!(replicated_local_player(&doc, Some(99)), None);
        assert_eq!(replicated_local_player(&doc, None), None);
    }

    #[test]
    fn a_quiet_world_advances_without_another_batch() {
        // The first and last batch remain the same; only time passes.
        let busy = live_settled(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)), true, true, true, false);
        assert_eq!(live_handover(busy, false, false, false), LiveHandover::Wait);
        let quiet = live_settled(Some(LIVE_SETTLE_QUIET), Some(LIVE_SETTLE_QUIET), true, true, true, false);
        assert_eq!(live_handover(quiet, false, false, false), LiveHandover::StartPlay);
        assert_eq!(live_handover(quiet, true, false, false), LiveHandover::Wait, "allow a CoreGui frame first");
        assert_eq!(live_handover(quiet, true, false, true), LiveHandover::FinishLoading);
        assert_eq!(live_handover(quiet, true, true, true), LiveHandover::Wait);
    }

    #[test]
    fn join_cover_reports_which_handover_prerequisite_is_missing() {
        assert_eq!(handover_wait_reason(false, false), Some("waiting for the initial world marker"));
        assert_eq!(handover_wait_reason(false, true), Some("waiting for the initial world marker"));
        assert_eq!(handover_wait_reason(true, false), Some("waiting for your replicated player"));
        assert_eq!(handover_wait_reason(true, true), None);
    }

    #[test]
    fn timeout_does_not_bypass_initial_marker_or_local_player() {
        assert!(!live_settled(None, None, true, true, true, true));
        assert!(!live_settled(Some(LIVE_SETTLE_BOUND), Some(Duration::ZERO), false, true, true, true));
        assert!(!live_settled(Some(LIVE_SETTLE_BOUND), Some(Duration::ZERO), true, false, true, true));
        assert!(live_settled(Some(LIVE_SETTLE_BOUND), Some(Duration::ZERO), true, true, false, false));
        assert_eq!(live_handover(true, false, false, false), LiveHandover::StartPlay);
        assert_eq!(live_handover(true, true, false, true), LiveHandover::FinishLoading);
    }
}
