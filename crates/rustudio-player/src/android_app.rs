//! Standalone player-only Android UI: sign in, tap a place ID, play.
//!
//! This is a separate app (`dev.rove.player`, own NativeActivity entry) that
//! never constructs the Studio shell. Joining is the extracted player join
//! in [`crate::live_join`], which drives the same `rustudio-join` session and
//! `live_remote` application the editor uses — the network code is reused
//! as-is, not forked — and starts the replicated place as a Client session
//! in the existing player viewport with its CoreGui/PlayerGui and touch
//! controls. The home screen (this file) and the in-game UI are separate:
//! the home is account + place ID, the game is the place's own.
//!
//! Built only for the standalone player APK, which enables this crate's
//! `live` feature (see `rustudio-player-android`).

use std::time::Instant;

use rustudio_core::log::LogLine;

use crate::game::{Game, GameHost};
use crate::live_join::{LiveJoin, parse_place_id};

#[derive(Default)]
struct PlayerHost {
    end_value: Option<String>,
}

impl GameHost for PlayerHost {
    fn end_test(&mut self, value: String, _: &[LogLine]) {
        self.end_value = Some(value);
    }
}

struct MobilePlayer {
    game: Game,
    host: PlayerHost,
    join: LiveJoin,
    place_id: String,
    notice: String,
    in_viewport: bool,
    started: Instant,
    last_frame: Instant,
    /// Immersive play: the top bar hides; the floating pills are the way
    /// back and the way out (see `show_viewport`).
    fullscreen: bool,
    /// Whether we asked the activity to show the soft keyboard for a
    /// focused game TextBox.
    kb_shown: bool,
    /// Frames since the keyboard was asked up/down (the bridge's show is
    /// re-asked for a frame or two after a focus change: the Java view
    /// takes focus asynchronously, and a single ask can land before it
    /// is ready and be lost).
    kb_frames: u32,
    android_app: Option<android_activity::AndroidApp>,
    /// The panel's current refresh rate in Hz (0 = unknown, taken
    /// as 60 where the hint session needs a budget). The standalone
    /// player never asks the window for another rate (that needs the
    /// Java main thread the editor's winit wrapper has and
    /// android-activity's AndroidApp does not), so this only feeds
    /// the frame-thread hint target, like the editor's refresh_hz.
    refresh_hz: f32,
}

impl MobilePlayer {
    fn new(ctx: &egui::Context, rs: Option<egui_wgpu::RenderState>, app: android_activity::AndroidApp) -> Self {
        rustudio_engine::ti::install(ctx);
        rustudio_engine::theme::apply(ctx);
        ctx.options_mut(|o| o.quit_shortcuts.clear());
        let mut game = Game::new(rs);
        // Studio's joined-client path forces the CoreGui on for the session
        // (studio_hooks.rs); Game::new already defaults it on, but say so
        // here so no saved/default drift can hide the top bar and chat.
        game.show_core_gui = true;
        // Prepare the Player CoreGui now, while the person signs in and
        // types a place ID: its download+verify otherwise sits inside the
        // join, in the play gate's bounded wait (first-join latency).
        if rustudio_core::rustudio_settings::core_scripts() {
            rustudio_engine::player_experience::start();
        }
        // The same account restore the desktop player does: a saved session,
        // or a browser sign-in Android stopped mid-flow. Nothing is joined
        // until the person taps Join.
        if std::env::var_os("RUSTUDIO_NO_SESSION").is_none() {
            game.account.restore();
        }
        game.info("Rove Player ready. Sign in, enter a place ID, tap Join.");
        let refresh_hz = match crate::android::display_refresh_rate() {
            Ok(hz) if hz > 1.0 => {
                log::info!("display: {hz:.0} Hz");
                hz
            }
            Ok(_) => 0.0,
            Err(e) => {
                log::info!("display refresh rate unknown: {e}");
                0.0
            }
        };
        Self {
            game,
            host: PlayerHost::default(),
            join: LiveJoin::new(),
            place_id: String::new(),
            notice: String::new(),
            in_viewport: false,
            started: Instant::now(),
            last_frame: Instant::now(),
            fullscreen: false,
            kb_shown: false,
            kb_frames: 0,
            android_app: Some(app),
            refresh_hz,
        }
    }

    fn show_home(&mut self, ui: &mut egui::Ui) {
        // Scrollable: a phone in landscape is short, and the sign-in block
        // plus the graphics settings below it must all be reachable.
        egui::ScrollArea::vertical().show(ui, |ui| {
        let width = ui.available_width().min(440.0);
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.05).max(16.0));
            ui.heading("Rove Player");
            ui.add_space(14.0);

            // Account first: a join needs the signed-in session, and the
            // cookie behind it is never shown. `status_short` is the same
            // line Studio's account panel shows.
            if let Some((name, display)) = self.game.account.names() {
                ui.label(format!("Signed in as {display} (@{name})"));
            } else {
                ui.label(self.game.account.status_short());
            }
            if self.game.account.busy() {
                ui.label("Working…");
            }
            let quick_view = self.game.account.quick.as_ref().map(|quick| {
                (
                    quick.note.lock().map(|n| n.clone()).unwrap_or_default(),
                    quick.code.lock().ok().and_then(|c| c.clone()),
                    quick.opened,
                )
            });
            if let Some((note, code, opened)) = quick_view {
                ui.label(&note);
                if let Some(code) = code {
                    ui.label(egui::RichText::new(code).heading());
                    // Send the browser to Roblox's confirm page once, as
                    // Studio's account panel does; the code stays on screen
                    // so the page can also be opened by hand in any browser
                    // signed in to roblox.com.
                    if !opened {
                        if let Some(quick) = self.game.account.quick.as_mut() {
                            quick.opened = true;
                        }
                        ui.ctx().open_url(egui::OpenUrl::new_tab(
                            rustudio_account::quick_login::CONFIRM_URL,
                        ));
                    }
                    if ui.button("Open Roblox confirm page").clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(
                            rustudio_account::quick_login::CONFIRM_URL,
                        ));
                    }
                }
                if ui.button("Cancel browser sign-in").clicked() {
                    if let Some(quick) = self.game.account.quick.as_ref() {
                        quick.cancel();
                    }
                    self.game.account.quick = None;
                }
            } else if !self.game.account.signed_in() {
                ui.add_space(6.0);
                if ui
                    .add_sized([width, 52.0], egui::Button::new("Sign in with browser"))
                    .clicked()
                {
                    self.game.account.browser_sign_in();
                }
                ui.add_space(6.0);
                ui.label("…or paste a session to add the account:");
                ui.add_sized(
                    [width, 48.0],
                    egui::TextEdit::singleline(&mut self.game.account.cookie_input)
                        .password(true)
                        .hint_text("Session (kept only in the account store)"),
                );
                if ui
                    .add_sized([width, 52.0], egui::Button::new("Add account"))
                    .clicked()
                {
                    self.game.account.add_account();
                }
                if let Some(error) = self.game.account.add_error.clone() {
                    ui.label(egui::RichText::new(error).color(egui::Color32::LIGHT_RED));
                }
            }

            ui.add_space(18.0);
            ui.label("Enter a place ID");
            ui.add_sized(
                [width, 56.0],
                egui::TextEdit::singleline(&mut self.place_id)
                    .hint_text("Place ID or place link")
                    .font(egui::TextStyle::Heading),
            );
            ui.add_space(8.0);
            let message = if !self.notice.is_empty() {
                self.notice.as_str()
            } else if !self.game.account.signed_in() {
                "Sign in above, then join a place."
            } else {
                "Tap Join and the place loads here; tap Leave in game to go home."
            };
            ui.label(egui::RichText::new(message).color(egui::Color32::YELLOW));
            ui.add_space(14.0);
            if ui
                .add_sized([width, 64.0], egui::Button::new("Join place"))
                .clicked()
            {
                match parse_place_id(&self.place_id) {
                    Some(place) if place > 0 => {
                        if !self.game.account.signed_in() {
                            self.notice =
                                "Sign in first — a join uses your Roblox session.".into();
                        } else {
                            match self.join.start(&mut self.game, place) {
                                Ok(()) => {
                                    self.notice.clear();
                                    self.in_viewport = true;
                                }
                                Err(error) => self.notice = error,
                            }
                        }
                    }
                    _ => self.notice = "Enter a numeric place ID or paste a place link.".into(),
                }
            }
            ui.add_space(10.0);
            if ui
                .add_sized([width, 52.0], egui::Button::new("Open offline viewport"))
                .clicked()
            {
                self.in_viewport = true;
                self.notice =
                    "Offline viewport: no place is loaded until you join one.".into();
            }

            // Graphics & performance: the same persisted choices the
            // desktop Performance settings write (rustudio_settings).
            // 3D resolution is the biggest frame-cost lever: a lower
            // percent draws a smaller scene while UI stays sharp.
            ui.add_space(18.0);
            ui.heading("Graphics & performance");
            ui.label("Saved on this device. Lower 3D resolution = faster, softer 3D.");
            for key in [
                "resolution",
                "quality",
                "detail",
                "shadows",
                "ssao",
                "bloom",
                "grass",
                "game_fps_on",
                "game_fps",
            ] {
                let Some(opt) = rustudio_core::rustudio_settings::OPTS
                    .iter()
                    .find(|o| o.key == key)
                else {
                    continue;
                };
                let rustudio_core::rustudio_settings::OptKind::Choice(items) = opt.kind else {
                    continue;
                };
                ui.label(opt.label);
                let current = rustudio_core::rustudio_settings::performance_choice(key);
                ui.horizontal_wrapped(|ui| {
                    for (i, (id, shown)) in items.iter().enumerate() {
                        if ui.selectable_label(i == current, *shown).clicked() {
                            rustudio_core::rustudio_settings::set_choice(
                                key,
                                id,
                                items.first().map(|f| f.0).unwrap_or(""),
                            );
                            rustudio_core::rustudio_settings::flush();
                        }
                    }
                });
            }
        });
        });
    }

    fn show_viewport(&mut self, ui: &mut egui::Ui) {
        // The in-game menu (or a Luau UserGameSettings change) may have
        // flipped the game's own fullscreen flag; stay in step with it.
        self.fullscreen = self.game.fullscreen;
        let mut leave = false;
        let mut want_fullscreen: Option<bool> = None;
        if !self.fullscreen {
            egui::Panel::top("mobile-player-status").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.add_sized([96.0, 48.0], egui::Button::new("Leave")).clicked() {
                        leave = true;
                    }
                    ui.label(egui::RichText::new(self.join.status(&self.game)).small());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_sized([128.0, 48.0], egui::Button::new("Fullscreen"))
                            .clicked()
                        {
                            want_fullscreen = Some(true);
                        }
                    });
                });
            });
        }
        if let Some(on) = want_fullscreen {
            self.apply_fullscreen(ui.ctx(), on);
        }
        if leave {
            self.apply_fullscreen(ui.ctx(), false);
            self.join.leave(&mut self.game, &mut self.host);
            self.in_viewport = false;
            return;
        }
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32();
        self.last_frame = now;
        // The Studio frame order, on a bare Game: next-tick play gate, then
        // the live drain (so this frame's deltas are in the frame drawn),
        // then the client tick, then the viewport.
        let was_playing = self.game.is_playing();
        self.join.tick_play_gate(&mut self.game, &mut self.host, &ctx);
        self.join.frame(&mut self.game);
        if self.game.is_playing() {
            let step = self.game.play_step(dt);
            self.game.play_tick(&ctx, step, &mut self.host, true, false);
            if was_playing && !self.game.is_playing() {
                // The in-game menu's Leave (or EndTest) stopped Play inside
                // play_tick. End the live session with it: leaving the
                // session running would either restart Play on the next
                // handover frame or strand a connected session with no
                // game behind it.
                self.apply_fullscreen(&ctx, false);
                self.join.leave(&mut self.game, &mut self.host);
                self.in_viewport = false;
                self.notice = "Left the place.".into();
                return;
            }
            if self.game.poll_teleport() {
                // Phase E: a server teleport/redirect rejoins live to the
                // destination place instead of ending the session.
                let teleport = self.game.teleport_to.take();
                let target = teleport.as_ref().map(|t| t.place_id);
                let code = teleport
                    .and_then(|t| t.reserved_server_access_code.clone())
                    .or_else(|| self.join.last_teleport_code().map(|c| c.to_owned()));
                self.apply_fullscreen(&ctx, false);
                self.join.leave(&mut self.game, &mut self.host);
                match target {
                    Some(place) if place > 0 => {
                        match self.join.start_teleport(&mut self.game, place, code) {
                            Ok(()) => self.in_viewport = true,
                            Err(error) => {
                                self.notice = error;
                                self.in_viewport = false;
                            }
                        }
                    }
                    _ => {
                        self.notice = "That teleport carried no place, so the session ended.".into();
                        self.in_viewport = false;
                    }
                }
                return;
            }
            if let Some(place) = self.join.take_teleport_rejoin() {
                // The live session ended while playing (what a server
                // teleport does on the wire): bounded rejoin, Phase E-1.
                let code = self.join.last_teleport_code().map(|c| c.to_owned());
                self.apply_fullscreen(&ctx, false);
                self.join.leave(&mut self.game, &mut self.host);
                match self.join.start_teleport(&mut self.game, place, code) {
                    Ok(()) => self.in_viewport = true,
                    Err(error) => {
                        self.notice = error;
                        self.in_viewport = false;
                    }
                }
                return;
            }
        }
        self.game.scene.sync(&mut self.game.doc);
        self.game.game_keys(&ctx, true);
        self.game.player_viewport(ui, self.started);
        // Fullscreen is hiding the top bar: these two pills at the upper
        // right are the way back (Exit fullscreen restores the bar) and
        // the way out (Leave ends the session without opening anything).
        let mut fs_leave = false;
        let mut fs_exit = false;
        if self.fullscreen {
            let out = egui::Area::new(egui::Id::new("mobile-player-fs"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-8.0, 8.0))
                .show(&ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button("Leave").clicked() {
                            fs_leave = true;
                        }
                        if ui.button("Exit fullscreen").clicked() {
                            fs_exit = true;
                        }
                    });
                });
            // A finger landing on the pills stays egui's (touch_input.rs
            // Zones::ui), not a game touch behind them.
            self.game.touch.zones.ui.push(out.response.rect);
        }
        if fs_exit {
            self.apply_fullscreen(&ctx, false);
        }
        if fs_leave {
            self.apply_fullscreen(&ctx, false);
            self.join.leave(&mut self.game, &mut self.host);
            self.in_viewport = false;
            self.notice = "Left the place.".into();
            return;
        }
        // After a Client viewport frame is drawn, Loaded may fire.
        self.join.mark_presented(&self.game);
        if self.host.end_value.is_some() {
            let _ = self.host.end_value.take();
        }
        ui.ctx().request_repaint();
    }

    fn apply_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen == on && self.game.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        self.game.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }
}

impl eframe::App for MobilePlayer {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // Frame-thread hints (android/perf_hint.rs, the editor's ADPF
        // session + display priority + fast-core pinning): report how
        // long the last frame's work took against the panel period so
        // the governor raises clocks instead of idling between vsyncs.
        if let Some(cpu) = frame.info().cpu_usage {
            let hz = if self.refresh_hz > 1.0 { self.refresh_hz } else { 60.0 };
            crate::android::perf_hint::frame(
                std::time::Duration::from_secs_f32(cpu.max(0.0)),
                std::time::Duration::from_secs_f32(1.0 / hz),
            );
        }
        rustudio_render::gpu_health::check();
        rustudio_core::sim_clock::advance();
        self.game.frame_no += 1;
        // Account messages, asset downloads and texture decodes land here,
        // in home and in game alike (the desktop player's order).
        self.game.poll_assets();
        if self.join.has_session() || self.game.is_playing() {
            self.in_viewport = true;
        }
        // The soft keyboard, through the IME bridge (android/ime.rs, the
        // same Java InputConnection view Studio loads): a focused egui
        // field (the home screen's) or a game TextBox (chat). Without
        // the bridge, NativeActivity has no InputConnection at all, so
        // composed/swiped words never arrived and the chat box took
        // taps but no typing; the bridge's `before_frame` (raw_input_hook)
        // turns its operations into TextBox insertions / Text events.
        // Fallback when the bridge failed to load: the activity's own
        // show_soft_input (key events only), which still types plain
        // keys. egui-winit's own showing is left alone: with the bridge
        // up it also asks, and the editor's keyboard.rs suppresses that
        // only to stop its flicker on focus moves; here the bridge's
        // SHOWN flag keeps its own asks from fighting.
        let textbox = self.in_viewport
            && self.game.gui.focus.is_some()
            && crate::android::ime::focused_text(ui.ctx()).is_none();
        let want_kb = textbox || crate::android::ime::focused_text(ui.ctx()).is_some();
        if want_kb != self.kb_shown || (want_kb && self.kb_frames < 3) {
            let bridged = if want_kb {
                crate::android::ime::show()
            } else {
                crate::android::ime::hide()
            };
            if !bridged {
                if let Some(app) = &self.android_app {
                    if want_kb {
                        app.show_soft_input(true);
                    } else {
                        app.hide_soft_input(true);
                    }
                }
            }
            if want_kb != self.kb_shown {
                self.kb_shown = want_kb;
                self.kb_frames = 0;
            } else {
                self.kb_frames += 1;
            }
        }
        // End of the frame's keyboard bookkeeping: the bridge's text
        // sync (its session mirror follows the focused field/TextBox).
        crate::android::ime::end_frame(ui.ctx(), textbox);
        if self.in_viewport {
            self.show_viewport(ui);
        } else {
            self.show_home(ui);
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        // Fingers first (touch_input.rs, the Studio Android hook): in the
        // viewport the touch layer classifies every finger (stick, jump,
        // look, GUI taps) before egui or the game's key path sees the raw
        // events; on the home screen it stays off and egui gets plain
        // touches (scroll, tap). The zones are the ones the last viewport
        // frame laid out -- frame_no has not advanced yet.
        self.game.touch.set_enabled(self.in_viewport, raw);
        self.game.touch.filter(ctx, raw, self.game.frame_no);
        // What the soft keyboard typed (the IME bridge): composed text
        // as TextBox insertions, held-back key characters resolved.
        crate::android::ime::before_frame(ctx, raw);
        // Feed the existing Player/Game input path so touch gestures over the
        // viewport retain the same behavior as the standalone player.
        if self.game.play_game_input() && ctx.memory(|m| m.focused().is_none()) {
            crate::keys::PhysicalKeys::keep_tab_for_game(raw);
        }
        self.game.phys.ingest(raw);
    }
}

/// Tell the core crate the app's own folders before anything reads a
/// path, and export the same folders as the environment desktop code and
/// the `dirs` crate read (rustudio-account's config/cache folders,
/// `TMPDIR`). Studio does this in `src/android/mod.rs`; the standalone
/// player must do it too, or `android_dirs` falls back to
/// `/data/local/tmp/rustudio` (not writable by the app) and the account
/// store falls back to `.` under an unset `HOME` — sign-in would work
/// only in memory and every path-based cache would fail on a device.
fn init_android_dirs(app: &android_activity::AndroidApp) {
    let files = app
        .internal_data_path()
        .unwrap_or_else(|| std::path::PathBuf::from("/data/local/tmp/rustudio"));
    rustudio_core::android_dirs::init(files, app.external_data_path());
    let set = |k: &str, v: &std::path::Path| std::env::set_var(k, v);
    set("HOME", &rustudio_core::android_dirs::files_dir());
    set("XDG_CONFIG_HOME", &rustudio_core::android_dirs::config_dir());
    set("XDG_STATE_HOME", &rustudio_core::android_dirs::state_dir());
    set("XDG_CACHE_HOME", &rustudio_core::android_dirs::cache_dir());
    set("XDG_DATA_HOME", &rustudio_core::android_dirs::data_dir());
    let tmp = rustudio_core::android_dirs::cache_dir().join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    set("TMPDIR", &tmp);
}

/// Start eframe on android-activity's NativeActivity owned by the app crate.
pub fn run(app: android_activity::AndroidApp) {
    // The JNI helpers' handle and the IME bridge's view: both need the
    // activity before anything else draws (the bridge logs and falls
    // back to key-event typing if its dex fails to load).
    crate::android::set_app(app.clone());
    crate::android::ime::install();
    init_android_dirs(&app);
    rustudio_core::load_trace::init();
    let _ = rustudio_engine::runtime::process_start();
    rustudio_engine::runtime::luau_flags();
    // init(true): load the saved settings file and let `flush` write it, so
    // the home screen's graphics choices persist across relaunches. With
    // init(false) every choice lived only in memory (Studio Android calls
    // init(true) the same way).
    rustudio_core::rustudio_settings::init(true);
    // Studio's built-in content (the CDN download) in the background when
    // it isn't there yet, as Studio Android does: disk scripts stay
    // preferred once downloaded, and the embedded classics cover the
    // first launches meanwhile.
    rustudio_core::studio_content::spawn_background_install_if_missing();
    let player_app = app.clone();
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        android_app: Some(app),
        viewport: egui::ViewportBuilder::default().with_fullscreen(true),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Rove Player",
        options,
        Box::new(move |cc| {
            Ok(Box::new(MobilePlayer::new(
                &cc.egui_ctx,
                cc.wgpu_render_state.clone(),
                player_app.clone(),
            )))
        }),
    );
    crate::android::perf_hint::stop();
    if let Err(err) = result {
        log::error!("player Android window failed: {err}");
    }
}
