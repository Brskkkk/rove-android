//! The whole of a real join, in one place: sign in, allocate, dial, log in,
//! receive — with a [`Report`] that says which of those it reached.
//!
//! This module is the seam between the crate's parts and the app. The parts
//! were each proven offline (the allocation parser against recorded bodies, the
//! five packets against rove's encoder, a session against a recording); what no
//! local test can prove is that Roblox accepts the join, and that is what the
//! caller runs here on a device.
//!
//! Two deliberate shapes:
//!
//! - **The work happens on a thread of its own.** `run` builds a
//!   current-thread Tokio runtime — the same one rove's own live session builds
//!   — and blocks on it, so the caller is free to poll [`Join::report`] from a
//!   render loop. Nothing here touches a UI type.
//! - **The cookie comes from a closure, not from this crate.** The app already
//!   holds the account (its own keyring, its own sign-in). Passing
//!   `FnOnce() -> Option<String>` keeps a second cookie store out of the tree and
//!   keeps the value out of every log: it is turned into an `AccountSession`
//!   immediately and never returned.
//!
//! ## What a report means
//!
//! | last step | what it means |
//! |---|---|
//! | `sign in` | no cookie, or Roblox refused it |
//! | `allocate` | the account cannot join this place (or needs a human challenge) |
//! | `connect` | the issued pins or address did not get a WebTransport session |
//! | `log in` | connected, the five packets were written |
//! | `receive` | logged in and now reading; the world's counters are in [`Join::stats`] |
//!
//! A report that stops at `connect` is a transport or pinning bug; one that
//! stops at `receive` is the server ending the session, and its `Stage` says
//! whether it closed before any packet or after.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::allocation::{
    new_join_attempt_id, request_allocation_until_ready, AllocationError, AllocationResult,
    IssuedJoinAllocation, JoinTarget,
};
use crate::diagnostics::Report;
use crate::http::AccountSession;
use crate::session::{self, Stage};

/// The session's own counters, as an overlay shows them while it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The stage the session reached.
    pub stage_tag: u8,
    pub packets: usize,
    pub schema: usize,
    pub globals: usize,
    pub replication: usize,
    pub refused: usize,
    pub journal_rows: usize,
    pub created: usize,
    pub removed: usize,
    pub properties: usize,
    pub elapsed_ms: u64,
    /// Streams the server opened that were not the world's (read so their
    /// packets are counted, not dropped).
    pub other_streams: usize,
    /// The first few `(application, channel, id) → count` arrivals, for a
    /// session whose counters say nothing arrived.
    pub arrivals: Vec<(u8, u32, u8, usize)>,
    /// Replication pings the server asked for (unanswered, and said so).
    pub pings: usize,
    /// Features the server's table offered.
    pub features: usize,
    /// Packets on a channel this client does not dispatch.
    pub unhandled: usize,
    /// Reliable streams the server opened and the session accepted.
    pub streams: usize,
    /// World packets held for globals, fed once it arrived, and dropped at the
    /// bound. A join whose place arrived in full reports held == released.
    pub held: usize,
    pub released: usize,
    pub dropped: usize,
    /// Unreliable datagrams read, and the time-sync probe's request/reply
    /// counts. A probe with requests and no replies is a server that is not
    /// answering the handshake, which is a different fault from a quiet one.
    pub datagrams: usize,
    pub sync_requests: usize,
    pub sync_replies: usize,
}

// The stage is what an overlay draws, and the poller only ever sees a copy:
// storing the `&'static str` reason across threads would need a lock for one
// word. A tag is enough to name the state, and the reason is in the report.
const IDLE: u8 = 0;
const ALLOCATED: u8 = 1;
const CONNECTED: u8 = 2;
const LOGGED_IN: u8 = 3;
const RECEIVING: u8 = 4;
const CLOSED: u8 = 5;

fn tag(stage: &Stage) -> u8 {
    match stage {
        Stage::Idle => IDLE,
        Stage::Allocated => ALLOCATED,
        Stage::Connected => CONNECTED,
        Stage::LoggedIn => LOGGED_IN,
        Stage::Receiving => RECEIVING,
        Stage::Closed(_) => CLOSED,
    }
}

impl Stats {
    /// The stage as a word, for a caller that does not want the tag.
    pub fn stage_name(&self) -> &'static str {
        match self.stage_tag {
            ALLOCATED => "allocated",
            CONNECTED => "connected",
            LOGGED_IN => "logged in",
            RECEIVING => "receiving",
            CLOSED => "closed",
            _ => "idle",
        }
    }
}

struct Shared {
    report: Report,
    stats: Stats,
    /// Whether the session is still running; the poller stops asking when it is
    /// not, and the thread has finished then.
    running: AtomicBool,
}

/// A join in progress (or finished). Poll it; do not block on it.
pub struct Join {
    shared: Arc<Mutex<Shared>>,
    /// The session's document, once there is one. `None` until then, so a
    /// caller can wait for a world before replacing what it shows.
    ///
    /// For a *live* join this is never used: the editor builds the world from
    /// the deltas `handover` publishes, so there is one document per side and
    /// nothing to hand over when the session ends.
    document: Arc<Mutex<Option<rustudio_core::doc::Document>>>,
    /// The delta stream, for a caller that draws while the session runs (M3).
    /// `None` for a bounded join, which builds the place on this side and hands
    /// it over at the end.
    handover: Option<crate::live_world::LiveWorld>,
}

impl Join {
    /// The report so far: one line per stage reached, the failure named.
    pub fn report(&self) -> Option<Report> {
        self.shared.lock().ok().map(|shared| shared.report.clone())
    }

    /// The overlay's lines, or a single line before the first step.
    pub fn lines(&self) -> Vec<String> {
        match self.shared.lock() {
            Ok(shared) => shared.report.lines(),
            Err(_) => vec!["join: the report is locked".to_owned()],
        }
    }

    /// The session's counters as of now.
    ///
    /// `Arc`, not `Stats`: the report's newest field is a list of arrivals, so
    /// the struct is no longer `Copy`, and an overlay asks every frame.
    pub fn stats(&self) -> std::sync::Arc<Stats> {
        self.shared
            .lock()
            .map(|shared| std::sync::Arc::new(shared.stats.clone()))
            .unwrap_or_default()
    }

    /// True while the worker is still going.
    pub fn running(&self) -> bool {
        self.shared
            .lock()
            .map(|shared| shared.running.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// The live world channel, for a caller that applies the deltas and asks
    /// for a stop. Cloned rather than borrowed: the editor needs it while it
    /// also holds `self` mutably, and it is an `Arc` handle.
    pub fn live(&self) -> Option<crate::live_world::LiveWorld> {
        self.handover.clone()
    }

    /// The world the session built, if it has one worth showing.
    ///
    /// Taken rather than borrowed: the caller installs it into its editor, and
    /// a live session's document keeps growing while it is open, so the caller
    /// re-takes it each time it wants the current state.
    pub fn take_document(&self) -> Option<rustudio_core::doc::Document> {
        self.document.lock().ok().and_then(|mut slot| slot.take())
    }
}

/// Join `place_id` as the account behind `cookie`, for at most `seconds` of
/// replication, and report every stage.
///
/// `cookie` is called on the worker thread and its value is used and dropped:
/// nothing here returns it, prints it, or keeps it past the sign-in step.
pub fn start(
    place_id: u64,
    seconds: u64,
    cookie: impl FnOnce() -> Option<String> + Send + 'static,
) -> Join {
    start_live(place_id, seconds, cookie, None)
}

/// Join and stay joined: the same session, with a world handover so a caller can
/// draw it while it runs (M3).
///
/// `seconds` is a bound, not a length: `0` runs until the connection ends or the
/// caller asks it to stop through [`Join::live`].
pub fn start_live(
    place_id: u64,
    seconds: u64,
    cookie: impl FnOnce() -> Option<String> + Send + 'static,
    handover: Option<crate::live_world::LiveWorld>,
) -> Join {
    start_live_inner(JoinTarget::place(place_id), seconds, cookie, handover)
}

/// Join again as the continuation of a server teleport/redirect (Phase E):
/// same session shape, `isTeleport: true` in the allocation.
pub fn start_live_teleport(
    place_id: u64,
    seconds: u64,
    cookie: impl FnOnce() -> Option<String> + Send + 'static,
    handover: Option<crate::live_world::LiveWorld>,
    reserved_server_access_code: Option<String>,
) -> Join {
    start_live_inner(
        JoinTarget::teleport(place_id, reserved_server_access_code),
        seconds,
        cookie,
        handover,
    )
}

fn start_live_inner(
    target: JoinTarget,
    seconds: u64,
    cookie: impl FnOnce() -> Option<String> + Send + 'static,
    handover: Option<crate::live_world::LiveWorld>,
) -> Join {
    let place_id = target.place_id;
    let shared = Arc::new(Mutex::new(Shared {
        report: Report::begin(place_id),
        stats: Stats::default(),
        running: AtomicBool::new(true),
    }));
    let document = Arc::new(Mutex::new(None));
    let worker_shared = Arc::clone(&shared);
    let worker_document = Arc::clone(&document);
    let worker_handover = handover.clone();
    let worker_target = target.clone();

    std::thread::spawn(move || {
        let outcome = run(
            worker_target,
            seconds,
            cookie,
            &worker_shared,
            &worker_document,
            worker_handover,
        );
        let mut shared = match worker_shared.lock() {
            Ok(shared) => shared,
            Err(_) => return,
        };
        // A step that ended without saying so is a bug, not a silent success:
        // name it, so a report never stops in the middle with no reason.
        if let Err(why) = outcome {
            if !shared.report.failed_any() {
                shared.report.failed("join", why);
            }
        }
        shared.running.store(false, Ordering::Relaxed);
        log::info!("join {}: {}", place_id, shared.report.stage);
    });

    Join {
        shared,
        document,
        handover,
    }
}

fn run(
    target: JoinTarget,
    seconds: u64,
    cookie: impl FnOnce() -> Option<String>,
    shared: &Mutex<Shared>,
    document: &Mutex<Option<rustudio_core::doc::Document>>,
    handover: Option<crate::live_world::LiveWorld>,
) -> Result<(), String> {
    let place_id = target.place_id;
    // 1. Sign in. The value is used here and nowhere else.
    let mut account = match cookie() {
        // A value that cannot go into a header is a sign-in problem, not a
        // network one: say so here rather than let it fall out of `?` and be
        // reported against the join as a whole.
        Some(raw) => match AccountSession::new(&raw) {
            Ok(account) => account,
            Err(error) => {
                let why = describe(&error);
                settle(shared, |report| report.failed("sign in", why));
                return Ok(());
            }
        },
        None => {
            settle(shared, |report| {
                report.failed("sign in", "no account is signed in");
            });
            return Ok(());
        }
    };
    let (user_id, user_name, _display) = match account.authenticated_user() {
        Ok(user) => user,
        Err(error) => {
            let why = describe(&error);
            settle(shared, |report| report.failed("sign in", why));
            return Ok(());
        }
    };
    settle(shared, |report| {
        report.user_id = user_id;
        report.ok("sign in", format!("user {user_id} ({user_name})"));
    });

    // 2–5. Allocate, dial, log in, read.
    //
    // A single UDMUX relay or freshly allocated server can reject a WebTransport
    // CONNECT or hit a transient network/Wi-Fi hiccup right after reconnect.
    // When `session::run` fails before `Stage::Connected` with a retryable error
    // (never a certificate-pin refusal or user cancellation), re-allocate with a
    // fresh attempt id up to `MAX_CONNECT_ATTEMPTS` times before reporting failure.
    const MAX_CONNECT_ATTEMPTS: usize = 3;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "the transport runtime could not be started".to_owned())?;
    // `target` comes from the caller: a plain place join, or a teleport
    // rejoin built by JoinTarget::teleport (Phase E).

    let mut world = session::Session::new();
    let mut ran: Result<Stage, session::RunError> = Err("connect did not start".into());

    for attempt in 1..=MAX_CONNECT_ATTEMPTS {
        if handover.as_ref().is_some_and(|h| h.stop_requested()) {
            settle(shared, |report| report.failed("connect", "cancelled"));
            return Ok(());
        }
        if attempt > 1 {
            let prev = ran
                .as_ref()
                .err()
                .map(|e| e.message.as_str())
                .unwrap_or("connect failed");
            log::info!(
                "join {place_id}: retrying allocate + connect (attempt {attempt}/{MAX_CONNECT_ATTEMPTS}) after: {prev}"
            );
            let wait_ms = if attempt == 2 { 1000 } else { 2000 };
            let mut waited = 0u64;
            while waited < wait_ms {
                if handover.as_ref().is_some_and(|h| h.stop_requested()) {
                    settle(shared, |report| report.failed("connect", "cancelled"));
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                waited += 100;
            }
        }

        // 2. Allocate. The matchmaker decides which server; this asks until it
        //    has one, the same poll loop rove's client makes.
        if attempt == 1 {
            settle(shared, |report| report.begins("allocate"));
        }
        let attempt_id =
            new_join_attempt_id().map_err(|_| "no entropy for an attempt id".to_owned())?;
        let result = request_allocation_until_ready(
            &mut account,
            &target,
            None,
            &attempt_id,
            user_id,
        );
        let issued: IssuedJoinAllocation = match result {
            Ok(AllocationResult::Ready(issued)) => issued,
            Ok(AllocationResult::Pending { status, http_status }) => {
                settle(shared, |report| {
                    report.failed(
                        "allocate",
                        format!("the matchmaker is still placing us (status {status}, http {http_status})"),
                    )
                });
                return Ok(());
            }
            Ok(AllocationResult::Challenge { http_status }) => {
                settle(shared, |report| {
                    report.failed(
                        "allocate",
                        format!("the account needs a challenge (http {http_status})"),
                    )
                });
                return Ok(());
            }
            Ok(AllocationResult::Rejected { http_status, status, message }) => {
                settle(shared, |report| {
                    // Both halves: the number is what Roblox's own documentation
                    // indexes, and the sentence is what says which refusal it is.
                    report.failed(
                        "allocate",
                        format!(
                            "refused (http {http_status}, status {}): {}",
                            status.map_or("none".to_owned(), |s| s.to_string()),
                            message.unwrap_or_else(|| "no message".to_owned())
                        ),
                    )
                });
                return Ok(());
            }
            Err(error) => {
                let why = describe(&error);
                if attempt < MAX_CONNECT_ATTEMPTS {
                    ran = Err(session::RunError {
                        message: why,
                        retryable: true,
                    });
                    continue;
                }
                settle(shared, |report| report.failed("allocate", why));
                return Ok(());
            }
        };
        let endpoint = issued
            .endpoint
            .map(|address| address.to_string())
            .unwrap_or_else(|| "no endpoint".to_owned());
        if !issued.is_transport_ready() {
            settle(shared, |report| {
                report.failed(
                    "allocate",
                    format!(
                        "{endpoint} but not transport-ready: endpoint {}, backend {}, token {}, {} pin(s)",
                        yes(issued.endpoint.is_some()),
                        yes(issued.backend.is_some()),
                        yes(issued.token().is_some()),
                        issued.certificate_sha256.len()
                    ),
                )
            });
            return Ok(());
        }
        let alt_note = if issued.alternate_endpoints.is_empty() {
            String::new()
        } else {
            format!(" (+{} alt)", issued.alternate_endpoints.len())
        };
        let alloc_note = if attempt == 1 {
            format!(
                "{endpoint}{alt_note}, {} pin(s), token yes",
                issued.certificate_sha256.len()
            )
        } else {
            format!(
                "{endpoint}{alt_note} (attempt {attempt}/{MAX_CONNECT_ATTEMPTS}), {} pin(s), token yes",
                issued.certificate_sha256.len()
            )
        };
        settle(shared, |report| {
            report.settle(
                "allocate",
                crate::diagnostics::Step {
                    name: "allocate",
                    outcome: crate::diagnostics::Outcome::Ok(alloc_note),
                    took: std::time::Duration::ZERO,
                },
            );
        });

        // 3–5. Dial, log in, read.
        world = session::Session::new();
        // Who we are, so the session can find *its* Player in a world full of
        // other people's: a streaming server will not send a character until the
        // client acknowledges the spawn region for that Player.
        world.account_user_id = Some(user_id);
        // The world goes to the caller as it is built, when there is somewhere to
        // put it (M3). Without one the session collects the place and this hands it
        // over at the end, exactly as M2 did.
        world.handover = handover.clone();
        let seen = shared;
        ran = runtime.block_on(async {
            // `session::run` reports the stage it reached even when it fails, so
            // the report below can say connect-vs-log-in-vs-receive exactly. Its
            // callback publishes the counters *while* the session runs: before it,
            // the overlay read the initial `Stats` for the whole join and a working
            // session looked exactly like a stalled one.
            // The callback takes `&Session` from its argument, not from the
            // closure's environment: capturing `world` here would borrow it for the
            // whole of `block_on` and keep the `applied` read below from working.
            session::run(&issued, &mut world, seconds, |running| publish(&seen, running)).await
        });
        let should_retry = attempt < MAX_CONNECT_ATTEMPTS
            && tag(&world.stage) == ALLOCATED
            && matches!(&ran, Err(err) if err.retryable)
            && !handover.as_ref().is_some_and(|h| h.stop_requested());
        if !should_retry {
            break;
        }
    }
    let stage = world.stage.clone();
    // Taken before the report below: a session that applied rows while it ran
    // has its world in `applied`, and the report has to read the same numbers
    // the stats are built from.
    let applied = world.applied.clone();
    match tag(&stage) {
        ALLOCATED => {
            let why = match &ran {
                Err(err) => err.message.clone(),
                Ok(_) => "connect did not finish".to_owned(),
            };
            settle(shared, |report| report.failed("connect", why));
        }
        CONNECTED => {
            let why = match &ran {
                Err(err) => format!("connected, then failed before login finished: {err}"),
                Ok(_) => "connected, but the login packets were not all written".to_owned(),
            };
            settle(shared, |report| report.failed("log in", why));
        }
        LOGGED_IN => {
            settle(shared, |report| close_login(report, "5 packets"));
            settle(shared, |report| {
                report.failed("receive", format!("the server closed before any packet ({stage})"))
            });
        }
        RECEIVING | CLOSED => {
            let ingested = world.ingested;
            // What arrived, on which channel: the one line that tells a
            // silent session from one receiving packets the decoder drops.
            let arrivals: Vec<String> = world
                .arrivals
                .iter()
                .take(6)
                .map(|((application, channel, kind), count)| {
                    format!("{application}/{channel} id {kind} ×{count}")
                })
                .collect();
            let arrival_note = if arrivals.is_empty() {
                format!(
                    "nothing at all on {} stream(s) ({} of them not the world's)",
                    world.other_streams + 1,
                    world.other_streams
                )
            } else {
                arrivals.join(", ")
            };
            settle(shared, |report| close_login(report, "5 packets"));
            let note = format!(
                "{} packet(s): {} schema, {} globals, {} replication, {} refused — \
                 {} held then released, {} dropped — \
                 {} feature(s), {} marker(s), {} ping(s), {} unhandled — {arrival_note}",
                ingested.packets,
                ingested.schema,
                ingested.globals,
                ingested.replication,
                ingested.refused,
                world.released,
                world.dropped,
                world.features,
                world.markers,
                world.pings,
                world.unhandled
            );
            // A packet is not a world. `Receiving` means the decoder accepted
            // one, and M2's acceptance is an instance: a session that read a
            // schema and a feature table and built nothing has not joined a
            // place, and calling that "ok" is how a stalled join got reported
            // as a working one.
            //
            // The `receive` step is *already open* by now (`publish` opens it at
            // the first packet, so the report is live while a session runs), so
            // its outcome is settled here rather than pushed: `settle` replaces
            // the waiting step in place, and a `push` would leave the report
            // saying "waiting" above its own "ok".
            if ingested.packets == 0 {
                settle(shared, |report| {
                    report.failed(
                        "receive",
                        format!(
                            "no packet arrived on {} stream(s), {} datagram(s), \
                             {} ping(s); time-sync {} request(s), {} reply(ies) ({stage})",
                            world.streams,
                            world.datagrams,
                            world.pings,
                            world.sync_requests,
                            world.sync_replies
                        ),
                    )
                });
            } else if applied.created == 0 {
                settle(shared, |report| {
                    report.failed(
                        "receive",
                        format!("no world was built — {note}"),
                    )
                });
            } else {
                settle(shared, |report| {
                    report.settle(
                        "receive",
                        crate::diagnostics::Step {
                            name: "receive",
                            outcome: crate::diagnostics::Outcome::Ok(note),
                            took: std::time::Duration::ZERO,
                        },
                    )
                });
            }
        }
        _ => settle(shared, |report| {
            report.failed("connect", format!("the session did not reach a stage ({stage})"))
        }),
    }
    let _ = ran;

    // Copied, not moved: `Session` implements `Drop` (it releases a journal
    // lease), and a partly-moved value cannot be dropped.
    let ingested = world.ingested;
    let journal_rows = world.journal_rows();
    let stage_tag = tag(&world.stage);
    let elapsed_ms = elapsed_ms(shared);
    let world_other_streams = world.other_streams;
    let world_arrivals = world
        .arrivals
        .iter()
        .take(6)
        .map(|((application, channel, kind), count)| (*application, *channel, *kind, *count))
        .collect();
    // The world is handed over before the counters: a caller that sees a
    // finished report can then take a consistent document.
    //
    // A live session has been publishing deltas the whole time and the editor
    // has been applying them to its own document, so there is no document to
    // hand over here: the two sides disagree about nothing. `document` stays for
    // the bounded join (M2), where the place genuinely does arrive at the end.
    if let Some(live) = handover {
        // A live session has been publishing deltas the whole time, and the
        // editor has been applying them: there is no document to hand over at
        // the end. Taking it here would only empty a world the editor is
        // already drawing, so the final counters are what says the session is
        // over.
        let _ = world.take_document();
        live.set_counters(world.overlay_counters());
        let _ = document;
    } else {
        let place = world.take_document();
        if let Ok(mut slot) = document.lock() {
            *slot = Some(place);
        }
    }
    if let Ok(mut shared) = shared.lock() {
        shared.stats = Stats {
            stage_tag,
            packets: ingested.packets,
            schema: ingested.schema,
            globals: ingested.globals,
            replication: ingested.replication,
            refused: ingested.refused,
            journal_rows,
            created: applied.created,
            removed: applied.removed,
            properties: applied.properties,
            elapsed_ms,
            other_streams: world_other_streams,
            pings: world.pings,
            features: world.features,
            unhandled: world.unhandled,
            streams: world.streams,
            held: world.held,
            released: world.released,
            dropped: world.dropped,
            datagrams: world.datagrams,
            sync_requests: world.sync_requests,
            sync_replies: world.sync_replies,
            arrivals: world_arrivals,
        };
    }
    Ok(())
}

/// Whether the report already has a step by this name. A free function, not a
/// closure: `publish` mutates `shared.report` right after asking.
fn pushed(report: &Report, name: &str) -> bool {
    report.steps().iter().any(|step| step.name == name)
}

fn elapsed_ms(shared: &Mutex<Shared>) -> u64 {
    shared
        .lock()
        .map(|shared| shared.report.elapsed().as_millis() as u64)
        .unwrap_or(0)
}

/// Copy a running session's counters into the shared stats the overlay reads.
///
/// Cheap on purpose: it runs from the join's own thread while a render loop is
/// polling, so it takes the same lock for the length of a struct copy and never
/// touches the document.
fn publish(shared: &Mutex<Shared>, session: &session::Session) {
    if let Ok(mut shared) = shared.lock() {
        // The stages the session owns are pushed *as they happen*, in order,
        // because the report is read while the join runs and each step is a
        // span of its own:
        //
        // - `connect` is the dial, from the end of allocate to the accepted
        //   CONNECT;
        // - `log in` begins when the five packets are written and ends when the
        //   session does. Pushing it once at the end charged connect and the
        //   whole receive to it — a two-second login reported as 33 s.
        if matches!(
            session.stage,
            Stage::Connected | Stage::LoggedIn | Stage::Receiving
        ) && !pushed(&shared.report, "connect")
        {
            shared.report.ok("connect", "webtransport");
        }
        if matches!(session.stage, Stage::LoggedIn | Stage::Receiving)
            && !pushed(&shared.report, "log in")
        {
            shared.report.begins("log in");
            shared.report.waiting("log in");
        }
        // **`log in` ends at the first packet the server sends, not at the end
        // of the session.** A live join runs until Stop or a disconnect, so
        // `session::run` does not return while a person is playing: waiting for
        // it to return is what made the report say "log in: waiting" forever on
        // a session that was receiving two and a half thousand packets.
        //
        // The packet is the answer. The five packets were written and something
        // came back, which is a successful login by the only definition that
        // matters here; `receive` then begins, and its note moves with the
        // packets instead of being written once at the end.
        if session.stage == Stage::Receiving {
            if !pushed(&shared.report, "receive") {
                close_login(&mut shared.report, "5 packets");
                shared.report.begins("receive");
            }
            shared.report.waiting("receive");
        }
        let ingested = session.ingested;
        // Fields the session does not own (nothing is applied to the document
        // until it is handed over) are carried across, not zeroed.
        let (created, removed, properties) = (
            shared.stats.created,
            shared.stats.removed,
            shared.stats.properties,
        );
        let elapsed_ms = shared.report.elapsed().as_millis() as u64;
        shared.stats = Stats {
            stage_tag: tag(&session.stage),
            packets: ingested.packets,
            schema: ingested.schema,
            globals: ingested.globals,
            replication: ingested.replication,
            refused: ingested.refused,
            journal_rows: session.journal_rows(),
            created,
            removed,
            properties,
            elapsed_ms,
            other_streams: session.other_streams,
            pings: session.pings,
            features: session.features,
            unhandled: session.unhandled,
            streams: session.streams,
            held: session.held,
            released: session.released,
            dropped: session.dropped,
            datagrams: session.datagrams,
            sync_requests: session.sync_requests,
            sync_replies: session.sync_replies,
            arrivals: session
                .arrivals
                .iter()
                .take(6)
                .map(|((application, channel, kind), count)| {
                    (*application, *channel, *kind, *count)
                })
                .collect(),
        };
    }
}

/// `log in` spans the session, so it is measured from where it began.
///
/// The five packets are written before the session reads anything, and whether
/// the login succeeded is only known when it ends. Pushing the step at the end
/// measured connect, the login and the whole receive as one number — a
/// 33-second "log in" for a two-second login.
fn close_login(report: &mut Report, note: &str) {
    report.settle(
        "log in",
        crate::diagnostics::Step {
            name: "log in",
            outcome: crate::diagnostics::Outcome::Ok(note.to_owned()),
            took: std::time::Duration::ZERO,
        },
    );
}

fn settle(shared: &Mutex<Shared>, change: impl FnOnce(&mut Report)) {
    if let Ok(mut shared) = shared.lock() {
        change(&mut shared.report);
    }
}

fn yes(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

/// An allocation error's message, which is a wire shape and never a secret.
fn describe(error: &AllocationError) -> String {
    error.to_string()
}
