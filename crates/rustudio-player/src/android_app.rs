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
use crate::live_join::LiveJoin;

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
}

impl MobilePlayer {
    fn new(ctx: &egui::Context, rs: Option<egui_wgpu::RenderState>) -> Self {
        rustudio_engine::ti::install(ctx);
        rustudio_engine::theme::apply(ctx);
        ctx.options_mut(|o| o.quit_shortcuts.clear());
        let mut game = Game::new(rs);
        // The same account restore the desktop player does: a saved session,
        // or a browser sign-in Android stopped mid-flow. Nothing is joined
        // until the person taps Join.
        if std::env::var_os("RUSTUDIO_NO_SESSION").is_none() {
            game.account.restore();
        }
        game.info("Rove Player ready. Sign in, enter a place ID, tap Join.");
        Self {
            game,
            host: PlayerHost::default(),
            join: LiveJoin::new(),
            place_id: String::new(),
            notice: String::new(),
            in_viewport: false,
            started: Instant::now(),
            last_frame: Instant::now(),
        }
    }

    fn show_home(&mut self, ui: &mut egui::Ui) {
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
                    .hint_text("Place ID")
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
                match self.place_id.trim().parse::<u64>() {
                    Ok(place) if place > 0 => {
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
                    _ => self.notice = "Enter a numeric place ID.".into(),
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
        });
    }

    fn show_viewport(&mut self, ui: &mut egui::Ui) {
        let mut leave = false;
        egui::Panel::top("mobile-player-status").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.add_sized([96.0, 48.0], egui::Button::new("Leave")).clicked() {
                    leave = true;
                }
                ui.label(egui::RichText::new(self.join.status(&self.game)).small());
            });
        });
        if leave {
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
                self.join.leave(&mut self.game, &mut self.host);
                self.in_viewport = false;
                self.notice = "Left the place.".into();
                return;
            }
            if self.game.poll_teleport() {
                // A live session has no second place to teleport to in this
                // build: leave cleanly rather than restart a local copy.
                self.join.leave(&mut self.game, &mut self.host);
                self.notice = "That teleport left this build without a joined destination, so the session ended.".into();
                self.in_viewport = false;
                return;
            }
        }
        self.game.scene.sync(&mut self.game.doc);
        self.game.game_keys(&ctx, true);
        self.game.player_viewport(ui, self.started);
        // After a Client viewport frame is drawn, Loaded may fire.
        self.join.mark_presented(&self.game);
        if self.host.end_value.is_some() {
            let _ = self.host.end_value.take();
        }
        ui.ctx().request_repaint();
    }
}

impl eframe::App for MobilePlayer {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        rustudio_render::gpu_health::check();
        rustudio_core::sim_clock::advance();
        self.game.frame_no += 1;
        // Account messages, asset downloads and texture decodes land here,
        // in home and in game alike (the desktop player's order).
        self.game.poll_assets();
        if self.join.has_session() || self.game.is_playing() {
            self.in_viewport = true;
        }
        if self.in_viewport {
            self.show_viewport(ui);
        } else {
            self.show_home(ui);
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        // Feed the existing Player/Game input path so touch gestures over the
        // viewport retain the same behavior as the standalone player.
        if self.game.play_game_input() && ctx.memory(|m| m.focused().is_none()) {
            crate::keys::PhysicalKeys::keep_tab_for_game(raw);
        }
        self.game.phys.ingest(raw);
    }
}

/// Start eframe on android-activity's NativeActivity owned by the app crate.
pub fn run(app: android_activity::AndroidApp) {
    rustudio_core::load_trace::init();
    let _ = rustudio_engine::runtime::process_start();
    rustudio_engine::runtime::luau_flags();
    rustudio_core::rustudio_settings::init(false);
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        android_app: Some(app),
        viewport: egui::ViewportBuilder::default().with_fullscreen(true),
        ..Default::default()
    };
    if let Err(err) = eframe::run_native(
        "Rove Player",
        options,
        Box::new(|cc| Ok(Box::new(MobilePlayer::new(&cc.egui_ctx, cc.wgpu_render_state.clone())))),
    ) {
        log::error!("player Android window failed: {err}");
    }
}
