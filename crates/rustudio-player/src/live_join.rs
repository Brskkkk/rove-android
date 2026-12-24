//! A live-server join for a bare player: no editor around it.
//!
//! This is the Studio join window's handover (`src/join_window.rs` in the
//! root crate) extracted so the standalone player can run it against its own
//! `Game` without constructing the Studio shell. The session itself is still
//! `rustudio_join::join::start_live` — same allocation, same five login
//! packets, same WebTransport stream, same cookie source — and the deltas are
//! applied by the same `live_remote::apply_ordered` the editor uses. What
//! lives here is only the frame-thread half: draining the ordered handover,
//! publishing pose/queues back, and starting Client Play on the replicated
//! document at the moment Studio starts it (when the world has *settled*,
//! not on the first batch).

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use rbx_dom_weak::types::{Ref, Variant};
use rustudio_engine::runtime::RunMode;

use crate::game::{ClientMode, Game, GameHost};
use crate::live_remote;

/// The place ID from the join field: a plain number, a pasted place link
/// (`.../games/<id>/...`), or a `placeId=<id>` query value. None for
/// anything else, so the home screen can say what it expected.
pub(crate) fn parse_place_id(text: &str) -> Option<u64> {
    let t = text.trim();
    if let Ok(n) = t.parse::<u64>() {
        return Some(n);
    }
    let digits_after = |rest: &str| -> Option<u64> {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    };
    if let Some(idx) = t.find("/games/") {
        if let Some(n) = digits_after(&t[idx + "/games/".len()..]) {
            return Some(n);
        }
    }
    for key in ["placeId=", "placeid=", "PlaceId="] {
        if let Some(idx) = t.find(key) {
            if let Some(n) = digits_after(&t[idx + key.len()..]) {
                return Some(n);
            }
        }
    }
    None
}

/// How long replication must be quiet before Play starts on the world.
/// `start_play` for a client is seconds of synchronous work on the frame
/// thread; doing it during the initial patch freezes the join and lets
/// batches pile up behind it. Half a second sits between a place's own
/// patches and a pause a person would notice.
const LIVE_SETTLE_QUIET: Duration = Duration::from_millis(500);

/// Bound the quiet-period wait for a busy streaming server. This does not
/// bypass the initial JoinData marker or the replicated local Player.
const LIVE_SETTLE_BOUND: Duration = Duration::from_secs(8);

/// Stop starting replication actions after this much wall time in one frame.
const LIVE_DRAIN_BUDGET: Duration = Duration::from_micros(rustudio_core::mech::LIVE_DRAIN_BUDGET_US);

/// Under sustained replication, a fixed per-frame budget loses throughput as
/// frame rate falls. Give the ordered FIFO more time when it is backing up,
/// with a cap so replication cannot take an entire frame. A started action
/// is still allowed to finish after the deadline.
fn live_drain_budget(playing: bool, pending_batches: usize) -> Duration {
    let multiplier = if !playing {
        match pending_batches {
            0..=63 => 4,
            64..=255 => 8,
            256..=511 => 12,
            _ => 16,
        }
    } else {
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

/// Escalates `live_drain_budget` when the oldest queued batch has waited
/// past Roblox 0.735's head-wait thresholds (40-120 ms), so a phone at
/// 15-25 FPS does not hover indefinitely behind the worker while still
/// keeping a strict wall cap.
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

/// Decide using elapsed time, including on a frame where no batch arrived:
/// the initial marker and the local Player are mandatory, and either a
/// character/parts plus 500 ms of quiet, or the 8 s bound, selects the
/// handover moment.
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
        // Let the first full-screen frame show CoreGui before Loaded can make
        // its loading script dismiss itself.
        LiveHandover::FinishLoading
    } else {
        LiveHandover::Wait
    }
}

/// Find this account's replicated Player before Play has set LocalPlayer.
fn replicated_local_player(
    doc: &rustudio_core::doc::Document,
    account_uid: Option<u64>,
) -> Option<Ref> {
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

/// The local character's root position in one document, or `None`: the
/// better ReplicationFocus once a character exists.
fn character_focus_in(doc: &rustudio_core::doc::Document) -> Option<glam::Vec3> {
    let (_, frame) = character_root_frame(doc)?;
    let p = frame.position;
    (p.x.is_finite() && p.y.is_finite() && p.z.is_finite())
        .then(|| glam::Vec3::new(p.x, p.y, p.z))
}

/// The local character's root part and its `CFrame`, in one document.
fn character_root_frame(
    doc: &rustudio_core::doc::Document,
) -> Option<(Ref, rbx_dom_weak::types::CFrame)> {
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

/// `"scope:index"` as the wire's two-number instance key. Scope zero is not
/// a scope, and a name that splits no other way cannot be placed.
fn parse_wire_id(id: &str) -> Result<(u32, u32), ()> {
    let (scope, index) = id.split_once(':').ok_or(())?;
    let scope: u32 = scope.parse().map_err(|_| ())?;
    let index: u32 = index.parse().map_err(|_| ())?;
    if scope == 0 {
        return Err(());
    }
    Ok((scope, index))
}

/// The cookie as the account holds it, for the join's worker. Read inside
/// the closure, on the worker thread, so the value exists only for the
/// sign-in step; this module keeps no copy and never logs it.
fn cookie_source() -> impl FnOnce() -> Option<String> + Send + 'static {
    move || {
        let client = rustudio_core::assets::session_client()?;
        let client = client.lock().ok()?;
        let client = client.as_ref()?;
        Some(client.session.cookie().header())
    }
}

/// How long the play gate waits, from the first otherwise-ready frame, for
/// the place's universe id: early scripts may read `game.GameId` once.
const UNIVERSE_LOOKUP_GRACE: Duration = Duration::from_secs(5);

fn wait_for_universe(pending: bool, elapsed: Duration) -> bool {
    pending && elapsed < UNIVERSE_LOOKUP_GRACE
}

/// Per-frame drain diagnostics (Phase F): what one frame's replication
/// application cost, so a phone report can separate a slow join from a
/// slow frame instead of guessing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DrainStats {
    pub actions: usize,
    pub chunks: usize,
    pub queued_batches: usize,
    pub drain_ms: f64,
    pub budget_ms: f64,
}

impl DrainStats {
    pub fn line(&self) -> String {
        format!(
            "drain: {} acts/{} chunks · {} queued · {:.1}/{:.1} ms",
            self.actions, self.chunks, self.queued_batches, self.drain_ms, self.budget_ms
        )
    }
}

/// `RUSTUDIO_LIVE_DRAIN_SCALE`: clamp a tuning multiplier so a bad env
/// value cannot starve replication (0) or freeze the frame thread.
fn drain_scale_from_env_value(raw: Option<&str>) -> f32 {
    raw.and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map_or(1.0, |v| v.clamp(0.25, 4.0))
}

/// One live join, from the tap on Join to Leave. Owns the session handle and
/// every piece of handover state the Studio window keeps, minus the window:
/// cover, reports and recent-places are the caller's chrome, not the join's.
pub struct LiveJoin {
    join: Option<rustudio_join::join::Join>,
    live_world: Option<rustudio_join::live_world::LiveWorld>,
    live_local: Option<rustudio_live::live::Live>,
    converter: rustudio_live::snapshot::ValueConverter,
    pending: live_remote::Pending,
    animation_sent: rustudio_engine::anim_replicate::OwnerSent,
    place: u64,
    universe: Option<u64>,
    universe_rx: Option<Receiver<Option<u64>>>,
    universe_pending: bool,
    universe_wait_started: Option<Instant>,
    started: Option<Instant>,
    first_batch: Option<Instant>,
    last_batch: Option<Instant>,
    initial_tag: bool,
    installed: bool,
    loaded: bool,
    /// A full-screen Client viewport frame has been drawn since Play
    /// started. `Loaded` waits for it, exactly as Studio's cover hands the
    /// screen to CoreGui before the loading script may dismiss itself.
    presented: bool,
    loading_guard_at: Option<Instant>,
    play_next_tick: bool,
    play_started_at: Option<Instant>,
    /// Last Player CoreGui preparation restart from the play gate (a failed
    /// first attempt retries inside the gate's bounded wait, throttled).
    core_retry_at: Option<Instant>,
    applied: usize,
    drain_scale: f32,
    drain_last: DrainStats,
    /// Teleport rejoins used for this manual join (bounded, Phase E).
    teleport_rejoins: u32,
    teleport_rejoin_pending: bool,
    /// Exact redirect target place from a Phase E-2 signal, if one was proven.
    redirect_place: Option<u64>,
    /// Last consumed redirect summary (numeric fields only) for status().
    last_redirect_line: Option<String>,
    last_teleport_code: Option<String>,
    counters: Option<rustudio_join::live_world::Counters>,
    last_focus_at: Option<Instant>,
    error: Option<String>,
    note: Option<String>,
}

impl Default for LiveJoin {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether Player CoreGui preparation should be restarted while the play
/// gate waits: it failed, the join is still inside its bounded wait, and
/// the last restart was long enough ago that a slow download is not being
/// restarted underneath itself. A phone that dropped the 29 MB Player
/// download once (network switch, a 60 s read timeout) otherwise joined
/// with no CoreGui at all for the whole session.
fn core_retry_due(
    status: &rustudio_engine::player_experience::Status,
    elapsed: Duration,
    last_retry: Option<Instant>,
    now: Instant,
) -> bool {
    use rustudio_engine::player_experience::Status;
    matches!(status, Status::Failed(_))
        && elapsed < Duration::from_secs(90)
        && last_retry.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10))
}

/// One short character/camera line for the status bar, so a phone report
/// can say which half is missing when the world loads but no body is in
/// view: no character bound yet, a character bound with the camera on
/// something else, or the default camera on our own Humanoid.
fn character_camera_line(game: &Game) -> String {
    let doc = &game.doc;
    let bound = game
        .play
        .as_ref()
        .and_then(|s| s.character.as_ref())
        .map(|c| c.humanoid);
    let char_text = if bound.is_some() { "char bound" } else { "char waiting" };
    let camera = doc.workspace().and_then(|ws| match doc.prop(ws, "CurrentCamera") {
        Some(Variant::Ref(c)) if doc.exists(c) => Some(c),
        _ => None,
    });
    let Some(camera) = camera else {
        return format!("{char_text} · no camera");
    };
    let cam_type = match rustudio_render::scene::enum_u32(doc.prop(camera, "CameraType")) {
        Some(5) => "Custom".to_string(),
        Some(6) => "Scriptable".to_string(),
        Some(n) => format!("type {n}"),
        None => "type ?".to_string(),
    };
    let subject = match doc.prop(camera, "CameraSubject") {
        Some(Variant::Ref(r)) if Some(r) == bound => "subj self",
        Some(Variant::Ref(r)) if r.is_none() => "subj none",
        Some(Variant::Ref(_)) => "subj other",
        _ => "subj ?",
    };
    let mut held = String::new();
    for (k, label) in [
        (egui::Key::W, "W"),
        (egui::Key::A, "A"),
        (egui::Key::S, "S"),
        (egui::Key::D, "D"),
        (egui::Key::Space, "_"),
    ] {
        if game.phys.down(k) {
            held.push_str(label);
        }
    }
    let keys_text = if held.is_empty() {
        "keys -".to_string()
    } else {
        format!("keys {held}")
    };
    let stick_text = match game.touch.stick {
        Some(s) => format!("stick {:+.0},{:+.0}", s.pos.x - s.center.x, s.pos.y - s.center.y),
        None => "stick -".to_string(),
    };
    let mv_text = match bound.and_then(|b| doc.prop(b, "MoveDirection")) {
        Some(Variant::Vector3(v)) => format!("mv {:.1},{:.1},{:.1}", v.x, v.y, v.z),
        _ => "mv ?".to_string(),
    };
    let root = doc.dom.root_ref();
    let sp_pm = doc.find_child(root, "StarterPlayer").is_some_and(|sp| {
        rustudio_core::default_scripts::child_named(doc, sp, "PlayerModule").is_some()
            || doc
                .find_child(sp, "StarterPlayerScripts")
                .is_some_and(|sps| {
                    rustudio_core::default_scripts::child_named(doc, sps, "PlayerModule").is_some()
                })
    });
    let ps_pm = doc
        .find_child(root, "Players")
        .and_then(|p| match doc.prop(p, "LocalPlayer") {
            Some(Variant::Ref(r)) if doc.exists(r) => Some(r),
            _ => None,
        })
        .and_then(|lp| doc.find_child(lp, "PlayerScripts"))
        .is_some_and(|ps| {
            rustudio_core::default_scripts::child_named(doc, ps, "PlayerModule").is_some()
        });
    format!(
        "{char_text} · cam {cam_type} · {subject} · {keys_text} · {stick_text} · {mv_text} · pm ps:{} sp:{}",
        if ps_pm { "y" } else { "n" },
        if sp_pm { "y" } else { "n" },
    )
}

impl LiveJoin {
    pub fn new() -> Self {
        Self {
            join: None,
            live_world: None,
            live_local: None,
            converter: Default::default(),
            pending: Default::default(),
            animation_sent: Default::default(),
            place: 0,
            universe: None,
            universe_rx: None,
            universe_pending: false,
            universe_wait_started: None,
            started: None,
            first_batch: None,
            last_batch: None,
            initial_tag: false,
            installed: false,
            loaded: false,
            presented: false,
            loading_guard_at: None,
            play_next_tick: false,
            play_started_at: None,
            core_retry_at: None,
            applied: 0,
            drain_scale: drain_scale_from_env_value(
                std::env::var("RUSTUDIO_LIVE_DRAIN_SCALE").ok().as_deref(),
            ),
            drain_last: DrainStats::default(),
            teleport_rejoins: 0,
            teleport_rejoin_pending: false,
            redirect_place: None,
            last_redirect_line: None,
            last_teleport_code: None,
            counters: None,
            last_focus_at: None,
            error: None,
            note: None,
        }
    }

    /// True while the session worker is still going.
    pub fn running(&self) -> bool {
        self.join.as_ref().is_some_and(|join| join.running())
    }

    /// A session exists (running or ended): the caller stays in the game
    /// view while this holds, and `leave` is what clears it.
    pub fn has_session(&self) -> bool {
        self.join.is_some() || self.live_world.is_some()
    }

    pub fn place(&self) -> u64 {
        self.place
    }

    /// Reserved-server code from the last teleport rejoin, if any.
    pub fn last_teleport_code(&self) -> Option<&str> {
        self.last_teleport_code.as_deref()
    }

    /// Consume a pending teleport-end rejoin (Phase E-1 heuristic: a
    /// loaded live session ended while playing). Bounded per manual
    /// join by the caller-visible counter; `leave` keeps the count,
    /// a fresh manual `start` resets it.
    pub fn take_teleport_rejoin(&mut self) -> Option<u64> {
        if !self.teleport_rejoin_pending || self.place == 0 {
            return None;
        }
        self.teleport_rejoin_pending = false;
        self.teleport_rejoins += 1;
        Some(
            self.redirect_place
                .take()
                .filter(|place| *place > 0)
                .unwrap_or(self.place),
        )
    }

    /// Consume a Phase E-2 redirect signal from the session worker. This
    /// is the proven signal path (application-close / connection close),
    /// ahead of the ended-session heuristic below. Same bound: max 3
    /// rejoins per manual join. Exact target fields are used only when
    /// present; today the signal is numeric-only, so the rejoin stays
    /// same-place with `isTeleport` (the backend routes the reserved
    /// server), and the summary line tells a device report which it was.
    fn mark_redirect_rejoin_if_signaled(
        &mut self,
        game: &Game,
        live: &rustudio_join::live_world::LiveWorld,
    ) {
        let Some(redirect) = live.take_redirect() else { return };
        self.last_redirect_line = Some(redirect.summary());
        if redirect.place_id.is_some() {
            self.redirect_place = redirect.place_id;
        }
        if self.last_teleport_code.is_none() {
            self.last_teleport_code = redirect.reserved_server_access_code.clone();
        }
        if self.teleport_rejoin_pending
            || self.teleport_rejoins >= 3
            || live.stop_requested()
            || self.error.is_some()
        {
            return;
        }
        if game.play.is_none() || !self.loaded || !self.initial_tag {
            return;
        }
        log::warn!(
            "player join: server redirect signaled ({}); bounded teleport rejoin {}/3 to place {}",
            self.last_redirect_line.as_deref().unwrap_or("redirect"),
            self.teleport_rejoins + 1,
            self.redirect_place.unwrap_or(self.place)
        );
        self.teleport_rejoin_pending = true;
        self.note = Some("Server redirect; rejoining...".into());
    }

    fn mark_teleport_rejoin_if_ended(
        &mut self,
        game: &Game,
        live: &rustudio_join::live_world::LiveWorld,
    ) {
        if self.teleport_rejoin_pending || self.teleport_rejoins >= 3 {
            return;
        }
        if game.play.is_none() || !self.loaded || !self.initial_tag {
            return;
        }
        if self.running() || live.stop_requested() || self.error.is_some() {
            return;
        }
        let stage = self
            .join
            .as_ref()
            .map(|join| join.stats().stage_name().to_string())
            .unwrap_or_else(|| "ended".into());
        log::warn!(
            "player join: live session ended while playing (stage {stage}); bounded teleport rejoin {}/3 to place {}",
            self.teleport_rejoins + 1,
            self.place
        );
        self.teleport_rejoin_pending = true;
        self.note = Some(format!("Server ended ({stage}); rejoining..."));
    }

    /// `DataModel.Loaded` has fired on the joined client.
    pub fn loaded(&self) -> bool {
        self.loaded
    }

    /// One status block for a phone screen: where the session got to, what
    /// it failed on, and the two waits a person can actually observe.
    pub fn status(&self, game: &Game) -> String {
        if let Some(error) = &self.error {
            return format!("Join failed: {error}\nTap Leave, then join again.");
        }
        if self.place == 0 && self.join.is_none() {
            return self.note.clone().unwrap_or_else(|| "Not connected.".into());
        }
        let playing = game.play.is_some();
        let stage = self
            .join
            .as_ref()
            .map(|join| join.stats().stage_name().to_string())
            .unwrap_or_else(|| "ended".into());
        let mut text = format!("Place {}", self.place);
        if playing {
            text.push_str(" · playing");
        } else if self.running() {
            text.push_str(&format!(" · joining ({stage})"));
        } else {
            text.push_str(&format!(" · session ended ({stage})"));
        }
        if let Some(counters) = &self.counters {
            let line = counters.line();
            if !line.is_empty() {
                text.push_str(&format!("\n{line}"));
            }
        }
        if self.applied > 0 {
            text.push_str(&format!("\n{} writes applied here", self.applied));
        }
        if self.drain_last.chunks > 0 {
            text.push_str(&format!("\n{}", self.drain_last.line()));
        }
        if let Some(line) = &self.last_redirect_line {
            text.push_str(&format!("\nredirect: {line}"));
        }
        if let Some(renderer) = game.renderer.as_ref() {
            let st = &renderer.stats;
            if st.draw_calls > 0 || st.items > 0 {
                text.push_str(&format!(
                    "\nrender: {} draws \u{00b7} {} culled \u{00b7} {} items \u{00b7} {} drawn",
                    st.draw_calls, st.culled_batches, st.items, st.drawn_instances
                ));
            }
        }
        if self.teleport_rejoin_pending {
            text.push_str("\nteleport rejoin pending...");
        }
        if playing {
            text.push_str(&format!("\n{}", character_camera_line(game)));
            // Which UI half is live, in the same phone-reportable terms: the
            // CoreScripts' top bar/chat/thumbstick, or the native fallback's.
            let core_on = game.core_scripts_mounted();
            let core_started = game
                .play
                .as_ref()
                .is_some_and(|s| s.game.core_scripts_started);
            let touch = if game.touch.zones.game { "game touch" } else { "fallback touch" };
            text.push_str(&format!(
                "\ncore gui: {} · touch: {touch}",
                if core_on {
                    "on"
                } else if core_started {
                    "started, topbar not mounted (fallback)"
                } else {
                    "off (fallback)"
                }
            ));
        }
        if self.join.is_some() && !self.initial_tag {
            text.push_str("\nWaiting for the initial world…");
        } else if self.initial_tag && !self.loaded && !playing {
            text.push_str("\nWorld arriving — starting play…");
        }
        if let Some(note) = &self.note {
            text.push_str(&format!("\n{note}"));
        }
        text
    }

    /// Start joining `place`. Refuses while Play or another join is live:
    /// replacing the document under either would lose the session's world.
    pub fn start(&mut self, game: &mut Game, place: u64) -> Result<(), String> {
        self.start_inner(game, place, None, false)
    }

    /// Rejoin as a server teleport continuation (Phase E).
    pub fn start_teleport(
        &mut self,
        game: &mut Game,
        place: u64,
        reserved_server_access_code: Option<String>,
    ) -> Result<(), String> {
        self.start_inner(game, place, reserved_server_access_code, true)
    }

    fn start_inner(
        &mut self,
        game: &mut Game,
        place: u64,
        teleport_code: Option<String>,
        is_teleport: bool,
    ) -> Result<(), String> {
        if place == 0 {
            return Err("Enter a place ID first.".into());
        }
        if game.is_playing() || self.running() {
            return Err("Stop the current session before joining another place.".into());
        }
        if rustudio_core::rustudio_settings::core_scripts() {
            // Download, authenticate and normalize Player CoreGui off-thread
            // while the network session and initial world are prepared.
            rustudio_engine::player_experience::start();
        }
        // `RUSTUDIO_JOIN_SECONDS`: 0 (the default) stays joined; a bound is
        // the harness shape Studio also offers.
        let seconds = std::env::var("RUSTUDIO_JOIN_SECONDS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let live = rustudio_join::live_world::LiveWorld::new();
        self.live_world = Some(live.clone());
        self.join = None;
        self.place = place;
        self.universe = None;
        self.universe_pending = true;
        self.universe_wait_started = None;
        self.error = None;
        self.note = None;
        self.presented = false;
        self.loaded = false;
        self.loading_guard_at = None;
        self.first_batch = None;
        self.last_batch = None;
        self.play_next_tick = false;
        self.play_started_at = None;
        self.core_retry_at = None;
        self.live_local = Some(Default::default());
        self.converter = Default::default();
        self.applied = 0;
        self.drain_last = DrainStats::default();
        self.drain_scale = drain_scale_from_env_value(
            std::env::var("RUSTUDIO_LIVE_DRAIN_SCALE").ok().as_deref(),
        );
        self.teleport_rejoin_pending = false;
        self.redirect_place = None;
        self.last_redirect_line = None;
        if is_teleport {
            self.last_teleport_code = teleport_code;
        } else {
            self.teleport_rejoins = 0;
            self.last_teleport_code = None;
        }
        self.initial_tag = false;
        self.pending = Default::default();
        self.animation_sent = Default::default();
        self.installed = false;
        self.counters = None;
        self.last_focus_at = None;
        // The universe lookup runs off the frame thread and only ever
        // decorates the handover (GameId); the join itself needs the place.
        let (tx, rx) = std::sync::mpsc::channel();
        self.universe_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(place_universe(place));
        });
        // A new session's deltas describe a world built from nothing, so the
        // document they are applied to starts from nothing too. And the
        // place context is set before the live world can request assets.
        game.client_mode = ClientMode::LiveClient;
        game.doc = rustudio_core::doc::Document::empty();
        rustudio_account::session::set_place_context(place);
        rustudio_core::assets::forget_refusals();
        game.assets.retry_failed();
        self.join = Some(if is_teleport {
            rustudio_join::join::start_live_teleport(
                place,
                seconds,
                cookie_source(),
                Some(live),
                self.last_teleport_code.clone(),
            )
        } else {
            rustudio_join::join::start_live(place, seconds, cookie_source(), Some(live))
        });
        self.started = Some(Instant::now());
        log::info!("player join {place}: signing in (the place arrives while it runs)");
        Ok(())
    }

    /// Leave: stop the session, then Play, and put every piece of handover
    /// state back. A later `start` sees none of this session.
    pub fn leave(&mut self, game: &mut Game, host: &mut dyn GameHost) {
        if let Some(live) = self.live_world.as_ref() {
            live.request_stop();
        }
        self.join = None;
        self.universe_rx = None;
        self.universe_pending = false;
        self.universe_wait_started = None;
        self.universe = None;
        self.live_world = None;
        self.counters = None;
        self.initial_tag = false;
        self.pending = Default::default();
        self.animation_sent = Default::default();
        self.live_local = None;
        self.converter = Default::default();
        self.applied = 0;
        self.drain_last = DrainStats::default();
        self.teleport_rejoin_pending = false;
        self.redirect_place = None;
        // teleport_rejoins/last_teleport_code survive leave() so a
        // teleport rejoin right after it stays bounded; a fresh
        // manual start resets them.
        self.presented = false;
        self.installed = false;
        self.play_next_tick = false;
        self.play_started_at = None;
        self.loaded = false;
        self.loading_guard_at = None;
        self.first_batch = None;
        self.last_batch = None;
        self.started = None;
        self.place = 0;
        self.error = None;
        if game.play.is_some() {
            game.stop_play(host);
        }
        game.client_mode = ClientMode::StudioLocal;
        game.cam = Default::default();
        // Asset delivery answers for the open place again.
        let place = game.doc.cloud.as_ref().map_or(0, |o| o.place_id);
        rustudio_account::session::set_place_context(place);
        self.note = Some("Left the place.".into());
    }

    /// Called after a full-screen Client viewport has been drawn.
    pub fn mark_presented(&mut self, game: &Game) {
        if !self.presented
            && game.play.as_ref().is_some_and(|play| play.mode == RunMode::Client)
        {
            self.presented = true;
            log::info!("player join: handed the screen to the live game and CoreGui");
        }
    }

    fn poll_universe(&mut self) {
        let Some(rx) = self.universe_rx.as_ref() else { return };
        match rx.try_recv() {
            Ok(universe) => {
                self.universe = universe;
                self.universe_pending = false;
                self.universe_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.universe_pending = false;
                self.universe_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    fn waiting_for_universe(&mut self, now: Instant) -> bool {
        if !self.universe_pending {
            return false;
        }
        let started = *self.universe_wait_started.get_or_insert(now);
        wait_for_universe(true, now.saturating_duration_since(started))
    }

    /// `(universe, place)` for Client Play. The universe is 0 until the
    /// lookup answers — Studio's direct joins do exactly this, and the
    /// play gate waits a bounded grace for the real id.
    fn live_ids(&self) -> Option<(u64, u64)> {
        (self.place != 0).then_some((self.universe.unwrap_or(0), self.place))
    }

    /// The per-frame half of a join, in Studio's order: publish where we
    /// are, flush the startup buffer, send what the local character produced
    /// this frame, then drain replication into the document — and only then
    /// let `advance_handover` start Play between bursts.
    pub fn frame(&mut self, game: &mut Game) {
        if self.error.is_some() {
            return;
        }
        self.poll_universe();
        let Some(live) = self
            .join
            .as_ref()
            .and_then(|join| join.live())
            .or_else(|| self.live_world.clone())
        else {
            return;
        };
        // Stop can restore the document before the worker has finished
        // shutting down. Never apply that worker's queued world afterwards.
        if live.stop_requested() {
            return;
        }
        self.mark_redirect_rejoin_if_signaled(game, &live);
        // The handover is an ordered delta stream, not a snapshot. Once a
        // batch is lost, a create or the JoinData marker may never arrive
        // again: waiting hangs forever, and proceeding on an incomplete
        // world would be unsafe. Stop and say so.
        let dropped = live.dropped();
        if dropped != 0 {
            live.request_stop();
            live_remote::fail_active_invokes(game, "Live world updates were lost");
            self.play_next_tick = false;
            self.error = Some(format!(
                "lost {dropped} world update batch(es); the live world is incomplete"
            ));
            return;
        }
        // Pinning and self-peer are published together, before physics reads
        // them: the peer is the id the server writes into `NetworkOwnerV3`
        // when it hands an assembly to this client.
        game.doc.pinned_session_code = live.pinned_session_code();
        if let Some(peer) = live.self_peer() {
            if game.doc.self_peer != Some(peer) {
                game.doc.self_peer = Some(peer);
            }
        }
        // Every frame, not once a second: the uplink's staleness rule is a
        // quarter of a second, and the pose is read from the world as the
        // last tick left it.
        self.publish_character_pose(game, &live);
        // A runtime can be created on a quiet frame after earlier events
        // were received. Drain the reliable startup buffer before newer packets.
        self.pending.flush(game);
        let rpc_unavailable = !self.running() || live.dropped() != 0;
        let contacts = game
            .play
            .as_mut()
            .map(|s| std::mem::take(&mut s.game.live_contacts))
            .unwrap_or_default();
        if !contacts.is_empty() && !rpc_unavailable {
            if let Some(local) = self.live_local.as_ref() {
                let mut batch = Vec::new();
                for (part, other, listener, began) in contacts {
                    let ids = local.id_of(part).zip(local.id_of(other)).zip(local.id_of(listener));
                    if let Some(((part, other), listener)) = ids {
                        batch.push(rustudio_join::live_world::ContactTransition {
                            part: part.to_owned(),
                            other: other.to_owned(),
                            listener: listener.to_owned(),
                            began,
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
        let interactions = game
            .play
            .as_mut()
            .map(|s| std::mem::take(&mut s.game.live_interactions))
            .unwrap_or_default();
        for (target, action, coords) in interactions {
            let queued = if rpc_unavailable {
                Err("live session unavailable")
            } else {
                self.live_local
                    .as_ref()
                    .and_then(|local| local.id_of(target))
                    .ok_or("interaction target is not replicated")
                    .and_then(|id| live.queue_native_interaction(id.to_owned(), action.to_owned(), coords))
            };
            if let Err(reason) = queued {
                log::warn!("Live: native interaction not queued: {reason}");
            }
        }
        let states = game
            .play
            .as_mut()
            .map(|s| std::mem::take(&mut s.game.live_humanoid_states))
            .unwrap_or_default();
        for (humanoid, root, state) in states {
            let queued = if rpc_unavailable {
                Err("live session unavailable")
            } else {
                self.live_local
                    .as_ref()
                    .and_then(|local| local.id_of(humanoid).zip(local.id_of(root)))
                    .ok_or("character state references are not replicated")
                    .and_then(|(h, r)| live.queue_humanoid_state(h.to_owned(), r.to_owned(), state))
            };
            if let Err(reason) = queued {
                log::warn!("Live: humanoid state not queued: {reason}");
            }
        }
        let reset = game.play.as_mut().and_then(|s| s.game.live_reset_character.take());
        if let Some(character) = reset {
            let queued = if rpc_unavailable {
                Err("live session unavailable")
            } else {
                self.live_local
                    .as_ref()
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
            if let Some(local) = self.live_local.as_mut() {
                live_remote::flush_outgoing_events(game, local, &live);
                live_remote::flush_character_animations(game, local, &live, &mut self.animation_sent);
            }
        }
        // Nothing waiting: still advance the handover and the focus, because
        // a quiet interval can only elapse on a frame without new batches.
        if live.pending() == 0 {
            if rpc_unavailable {
                live_remote::fail_active_invokes(game, "Live RPC session ended or lost world updates");
            }
            self.mark_redirect_rejoin_if_signaled(game, &live);
            self.mark_teleport_rejoin_if_ended(game, &live);
            self.counters = Some(live.counters());
            self.advance_handover(game);
            self.tick_overlay(game, &live);
            return;
        }
        let apply_started = Instant::now();
        let playing = game.play.is_some();
        let budget =
            live_drain_budget_for_age(playing, live.pending(), live.oldest_batch_age())
                .mul_f32(self.drain_scale);
        let deadline = apply_started + budget;
        let chunk_limit = if playing { 128 } else { 256 };
        let mut drained_actions = 0usize;
        let mut drained_chunks = 0usize;
        // Taken out for the loop and put back, so `game.doc` can be written
        // while the `Live` that writes into it is in hand.
        let mut live_local = self.live_local.take().unwrap_or_default();
        let mut converter = std::mem::take(&mut self.converter);
        let mut written = 0usize;
        let mut changes = Vec::new();
        let mut physics_parts: Vec<Ref> = Vec::new();
        let mut physics_parts_seen: std::collections::HashSet<Ref> = std::collections::HashSet::new();
        loop {
            let Some(chunk) = live.take_replication_chunk(deadline, chunk_limit) else { break };
            drained_chunks += 1;
            drained_actions += chunk.actions.len();
            let before = if game.play.is_some() {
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
                    Some(game.live_physics_before(&physics_parts))
                }
            } else {
                None
            };
            written += live_remote::apply_ordered(
                game,
                &mut live_local,
                &mut converter,
                &mut self.pending,
                &mut changes,
                &chunk.actions,
            );
            // Phase C: accumulate LiveChanges across this frame's chunks
            // and replay once below, instead of replaying per chunk.
            // Document writes above stay in chunk order; physics
            // before/after stays per chunk.
            if let Some(before) = before {
                game.live_physics_after(&before, chunk.published_at);
            }
            if let Some((counters, marker)) = chunk.completed {
                if marker {
                    self.initial_tag = true;
                    log::info!(
                        "player join: initial JoinData tag applied in {} ms; dropped batches={}",
                        self.started.map_or(0, |s| s.elapsed().as_millis()),
                        live.dropped()
                    );
                }
                self.counters = Some(counters);
            }
        }
        if !changes.is_empty() && game.play.is_some() {
            crate::live_bridge::replay(game, &changes);
        }
        changes.clear();
        self.drain_last = DrainStats {
            actions: drained_actions,
            chunks: drained_chunks,
            queued_batches: live.pending(),
            drain_ms: apply_started.elapsed().as_secs_f64() * 1000.0,
            budget_ms: budget.as_secs_f64() * 1000.0,
        };
        self.live_local = Some(live_local);
        self.converter = converter;
        if drained_actions > 0 && game.play.is_some() {
            // Re-pose locally held Tools after server deltas, and flush any
            // RightGrip/remote messages replayed changes triggered, same frame.
            game.place_live_held_tools_now();
            if !rpc_unavailable {
                if let Some(local) = self.live_local.as_mut() {
                    live_remote::flush_outgoing_events(game, local, &live);
                }
            }
        }
        if !self.running() && live.pending() == 0 {
            live_remote::fail_active_invokes(game, "Live RPC session ended or lost world updates");
        }
        self.applied += written;
        // A marker-only step is a boundary, not an arriving world: it must
        // not install an empty document or restart the quiet-period timer.
        if drained_actions == 0 {
            self.advance_handover(game);
            self.tick_overlay(game, &live);
            return;
        }
        let now = Instant::now();
        self.last_batch = Some(now);
        self.first_batch.get_or_insert(now);
        if !self.installed {
            self.installed = true;
            log::info!(
                "player join: the world is here ({} instance(s)); it keeps arriving while you play",
                game.doc.dom.len()
            );
        }
        self.advance_handover(game);
        self.tick_overlay(game, &live);
    }

    /// Advance even on frames with no incoming batches: the quiet period,
    /// timeout and loading guard are measured from the last batch, not from
    /// a subsequent one.
    fn advance_handover(&mut self, game: &mut Game) {
        if self
            .live_world
            .as_ref()
            .is_some_and(|live| live.dropped() != 0)
        {
            return;
        }
        if loading_guard_due(self.loading_guard_at.map(|at| at.elapsed())) {
            if let Some(hidden) = game.with_live_client(|rt| rt.dismiss_stuck_loading_screen()) {
                // CoreScripts/GUI can arrive after the first check. Keep a
                // low-frequency guard, hiding only RobloxLoadingGui itself.
                self.loading_guard_at = Some(Instant::now());
                if hidden {
                    log::warn!("player join: default loading screen was still enabled after Loaded; hid it");
                }
            }
        }
        let settled = !self.loaded && self.live_world_settled(game);
        match live_handover(settled, game.play.is_some(), self.loaded, self.presented) {
            LiveHandover::Wait => {}
            LiveHandover::StartPlay => self.play_next_tick = true,
            LiveHandover::FinishLoading => {
                // Loaded must fire with the live runtime's document entered.
                if game.with_live_client(|rt| rt.finish_loading()).is_some() {
                    self.loaded = true;
                    self.loading_guard_at = Some(Instant::now());
                    log::info!(
                        "player join: Loaded at {} ms from the join tap",
                        self.started.map_or(0, |t| t.elapsed().as_millis())
                    );
                }
            }
        }
    }

    /// Whether the initial world has arrived well enough to start Play:
    /// JoinDataCompleted applied, the account's replicated Player present,
    /// and either a character/parts in Workspace or the settle bound.
    fn live_world_settled(&self, game: &Game) -> bool {
        let Some(first) = self.first_batch else {
            return false;
        };
        let doc = &game.doc;
        let local_player = replicated_local_player(doc, game.account.user_id());
        let initial_tag = self.initial_tag;
        if !initial_tag || local_player.is_none() {
            return false;
        }
        let first_age = Some(first.elapsed());
        let last_age = self
            .last_batch
            .filter(|_| self.live_world.as_ref().is_none_or(|live| live.pending() == 0))
            .map(|at| at.elapsed());
        if first_age.is_some_and(|age| age >= LIVE_SETTLE_BOUND)
            || !last_age.is_some_and(|age| age >= LIVE_SETTLE_QUIET)
        {
            return live_settled(first_age, last_age, initial_tag, true, false, false);
        }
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
        live_settled(first_age, last_age, initial_tag, true, character, has_parts)
    }

    /// The next-tick handover, called once per frame before `frame`: a world
    /// installed on one frame is played on the next, because `start_play`
    /// reads the document the drain loop has just finished writing. Every
    /// gate Studio checks is checked here, in the same order.
    pub fn tick_play_gate(&mut self, game: &mut Game, host: &mut dyn GameHost, ctx: &egui::Context) {
        if !std::mem::take(&mut self.play_next_tick) {
            return;
        }
        self.poll_universe();
        if game.play.is_some() {
            self.note = Some("A session is already running.".into());
            return;
        }
        if !self.initial_tag
            || replicated_local_player(&game.doc, game.account.user_id()).is_none()
        {
            // The scheduled handover runs a frame later; the Player may have
            // disappeared in between. Recheck before starting scripts.
            self.play_next_tick = true;
            return;
        }
        if rustudio_core::rustudio_settings::core_scripts() {
            use rustudio_engine::player_experience::Status;
            let status = rustudio_engine::player_experience::status();
            let elapsed = self.started.map_or(Duration::ZERO, |s| s.elapsed());
            if core_retry_due(&status, elapsed, self.core_retry_at, Instant::now()) {
                log::warn!(
                    "player join: Player CoreGui preparation failed ({status:?}) after {} ms; restarting it while the gate waits",
                    elapsed.as_millis()
                );
                self.core_retry_at = Some(Instant::now());
                rustudio_engine::player_experience::start();
                self.play_next_tick = true;
                ctx.request_repaint_after(Duration::from_millis(150));
                return;
            }
            if matches!(status, Status::Preparing) && elapsed < Duration::from_secs(90) {
                // Keep applying replication while Player content downloads and
                // validates. Bounded, so a broken CDN cannot trap a join.
                self.play_next_tick = true;
                ctx.request_repaint_after(Duration::from_millis(150));
                return;
            }
        }
        if self.waiting_for_universe(Instant::now()) {
            // Early scripts may read game.GameId once and never retry.
            self.play_next_tick = true;
            ctx.request_repaint_after(Duration::from_millis(150));
            return;
        }
        if self.universe.is_none() {
            log::warn!("player join: universe ID unavailable at client startup; game.GameId may be 0 until resolved");
        }
        // Studio's Client start_play forces the CoreGui on for the session
        // (studio_hooks.rs; restored on leave): a saved layout must not hide
        // a joined place's top bar/chat. The player has no layout to restore
        // from, but mirror the force so nothing upstream can hide it.
        game.show_core_gui = true;
        // `RunMode::Client`, never `start_play_threaded` and never Play Solo:
        // a joined place's server is elsewhere, the replicated document
        // stays the one on this thread, and a local server copy would be a
        // second world nothing replicates to.
        game.start_play(RunMode::Client, host, false, self.live_ids());
        if !game.play.as_ref().is_some_and(|p| p.mode == RunMode::Client) {
            // `start_play` already logged the underlying error. Do not print
            // a success or retry every frame.
            if let Some(live) = &self.live_world {
                live.request_stop();
            }
            self.presented = false;
            self.play_next_tick = false;
            self.error = Some("the client runtime did not start (see the log for the cause)".into());
            return;
        }
        self.play_started_at = Some(Instant::now());
        if let Some(started) = self.started {
            log::info!(
                "player join timing: place {} reached the play gate in {} ms (coregui {:?}, first batch {:?} ms)",
                self.place,
                started.elapsed().as_millis(),
                rustudio_engine::player_experience::status(),
                self.first_batch.map(|t| t.duration_since(started).as_millis())
            );
        }
        // After Play has had the document, does the join's id map still name
        // this document's instances? If it does not, later deltas would be
        // written into refs that belong to nothing.
        let matched = self.live_local.as_ref().map(|live| live.matches(&game.doc));
        let mapped = self.live_local.as_ref().map_or(0, |live| live.len());
        match matched {
            Some(true) => {
                log::info!(
                    "player join: playing the replicated place — {mapped} instance id(s) still bound to this document; streaming continues"
                );
            }
            Some(false) => {
                log::error!(
                    "player join: the live id map does not name this document ({mapped} id(s)): later deltas would be lost"
                );
                self.note = Some(
                    "Warning: the live id map does not match this document; later updates may not appear. Leave and join again."
                        .into(),
                );
            }
            None => {}
        }
    }

    /// Tell the session's thread where our character root is. A root with no
    /// wire id yet is one the server has not admitted; publishing a made-up
    /// id would be a physics frame about nothing.
    fn publish_character_pose(&self, game: &Game, live: &rustudio_join::live_world::LiveWorld) {
        let Some(owned) = game.play_owned_root() else {
            live.clear_character_pose();
            return;
        };
        let Some(applied) = self.live_local.as_ref() else {
            live.clear_character_pose();
            return;
        };
        let Some(id) = applied.id_of(owned.root) else {
            live.clear_character_pose();
            return;
        };
        let Ok((scope, index)) = parse_wire_id(id) else {
            live.clear_character_pose();
            return;
        };
        if !live.set_character_pose_with_state_at(
            (u64::from(scope) << 32) | u64::from(index),
            owned.position,
            owned.rotation,
            owned.velocity,
            owned.grounded,
            owned.humanoid_state,
            owned.produced_at,
        ) {
            live.clear_character_pose();
        }
    }

    /// Once a second: where the view is, for the streamer. A streaming
    /// server sends the parts around this client's ReplicationFocus and
    /// nothing else, and the session thread cannot know the camera itself.
    fn tick_overlay(&mut self, game: &Game, live: &rustudio_join::live_world::LiveWorld) {
        let due = self
            .last_focus_at
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if !due {
            return;
        }
        self.last_focus_at = Some(Instant::now());
        let at = character_focus_in(&game.doc).unwrap_or(game.cam.focus);
        live.set_focus([at.x, at.y, at.z]);
    }
}

/// The place's universe id, fetched off the frame thread with no account
/// credentials attached: a public mapping, used only for `game.GameId`.
fn place_universe(place: u64) -> Option<u64> {
    let url = format!("https://apis.roblox.com/universes/v1/places/{place}/universe");
    let mut response = rustudio_account::api::agent().get(&url).call().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_vec()
        .ok()?;
    let data: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    data.get("universeId")?
        .as_u64()
        .filter(|n| *n > 0 && *n <= i64::MAX as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn core_retry_due_only_after_failure_throttled_and_bounded() {
        use rustudio_engine::player_experience::Status;
        let now = Instant::now();
        let failed = Status::Failed("download".into());
        // Failed, never retried, inside the bound: retry now.
        assert!(core_retry_due(&failed, Duration::from_secs(5), None, now));
        // Throttled: a restart 3 s ago waits; one 10 s ago goes again.
        assert!(!core_retry_due(&failed, Duration::from_secs(20), Some(now - Duration::from_secs(3)), now));
        assert!(core_retry_due(&failed, Duration::from_secs(20), Some(now - Duration::from_secs(10)), now));
        // Past the gate's 90 s bound a failure no longer traps the join.
        assert!(!core_retry_due(&failed, Duration::from_secs(90), None, now));
        // Preparing/Ready/never-started never restart.
        assert!(!core_retry_due(&Status::Preparing, Duration::from_secs(5), None, now));
        assert!(!core_retry_due(&Status::Ready, Duration::from_secs(5), None, now));
        assert!(!core_retry_due(&Status::NotStarted, Duration::from_secs(5), None, now));
    }

    #[test]
    fn drain_scale_clamps_and_defaults() {
        assert_eq!(drain_scale_from_env_value(None), 1.0);
        assert_eq!(drain_scale_from_env_value(Some("2")), 2.0);
        assert_eq!(drain_scale_from_env_value(Some(" 0.5 ")), 0.5);
        assert_eq!(drain_scale_from_env_value(Some("0")), 0.25);
        assert_eq!(drain_scale_from_env_value(Some("99")), 4.0);
        assert_eq!(drain_scale_from_env_value(Some("junk")), 1.0);
        assert_eq!(drain_scale_from_env_value(Some("NaN")), 1.0);
    }

    #[test]
    fn drain_stats_line_reports_frame_cost() {
        let d = DrainStats { actions: 1200, chunks: 9, queued_batches: 4, drain_ms: 6.26, budget_ms: 8.0 };
        assert_eq!(d.line(), "drain: 1200 acts/9 chunks \u{00b7} 4 queued \u{00b7} 6.3/8.0 ms");
    }

    #[test]
    fn client_mode_defaults_to_studio_local() {
        assert!(!ClientMode::default().is_live_client());
        assert!(ClientMode::LiveClient.is_live_client());
    }

    #[test]
    fn replication_budget_grows_with_backlog_and_is_bounded() {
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
    fn settle_needs_marker_player_and_quiet_or_bound() {
        let quiet = LIVE_SETTLE_QUIET;
        let bound = LIVE_SETTLE_BOUND;
        // No first batch, no settle — ever.
        assert!(!live_settled(None, None, true, true, true, true));
        // The marker and the player are mandatory at any age.
        assert!(!live_settled(Some(bound), Some(bound), false, true, true, true));
        assert!(!live_settled(Some(bound), Some(bound), true, false, true, true));
        // Quiet alone is not enough without a character or parts.
        assert!(!live_settled(Some(quiet), Some(quiet), true, true, false, false));
        // Character or parts plus quiet settles.
        assert!(live_settled(Some(quiet), Some(quiet), true, true, true, false));
        assert!(live_settled(Some(quiet), Some(quiet), true, true, false, true));
        // Not quiet yet.
        assert!(!live_settled(
            Some(quiet),
            Some(quiet - Duration::from_millis(1)),
            true,
            true,
            true,
            true
        ));
        // The bound settles even without quiet/parts, but never without the
        // marker and player (covered above).
        assert!(live_settled(Some(bound), None, true, true, false, false));
    }

    #[test]
    fn handover_waits_for_presentation_before_loaded() {
        assert_eq!(live_handover(false, false, false, false), LiveHandover::Wait);
        assert_eq!(live_handover(true, true, true, true), LiveHandover::Wait);
        assert_eq!(live_handover(true, false, false, false), LiveHandover::StartPlay);
        assert_eq!(live_handover(true, true, false, false), LiveHandover::Wait);
        assert_eq!(live_handover(true, true, false, true), LiveHandover::FinishLoading);
    }

    #[test]
    fn wire_id_splits_scope_and_index_and_refuses_zero_scope() {
        assert_eq!(parse_wire_id("3:17"), Ok((3, 17)));
        assert_eq!(parse_wire_id("0:17"), Err(()));
        assert_eq!(parse_wire_id("17"), Err(()));
        assert_eq!(parse_wire_id("a:17"), Err(()));
        assert_eq!(parse_wire_id("3:b"), Err(()));
    }

    #[test]
    fn place_id_plain_number() {
        assert_eq!(parse_place_id("1818"), Some(1818));
        assert_eq!(parse_place_id("  92058734  "), Some(92058734));
        assert_eq!(parse_place_id("0"), Some(0));
    }

    #[test]
    fn place_id_from_links() {
        assert_eq!(
            parse_place_id("https://www.roblox.com/games/1818/Classic-Place"),
            Some(1818)
        );
        assert_eq!(parse_place_id("roblox://placeId=12345"), Some(12345));
        assert_eq!(
            parse_place_id("https://www.roblox.com/games/2753915549?privateServerLinkCode=x"),
            Some(2753915549)
        );
    }

    #[test]
    fn place_id_rejects_garbage() {
        assert_eq!(parse_place_id(""), None);
        assert_eq!(parse_place_id("abc"), None);
        assert_eq!(parse_place_id("https://www.roblox.com/games/"), None);
        assert_eq!(parse_place_id("-5"), None);
    }

    #[test]
    fn universe_wait_is_bounded_by_the_grace() {
        assert!(wait_for_universe(true, Duration::from_secs(1)));
        assert!(!wait_for_universe(true, UNIVERSE_LOOKUP_GRACE));
        assert!(!wait_for_universe(false, Duration::ZERO));
    }
}
