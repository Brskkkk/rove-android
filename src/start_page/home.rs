//! The Start Page as a **player's** home, not a Studio one: who you are, one
//! field for a place, and one button that joins it.
//!
//! The Studio-style page (the module above, without the `live` feature) is
//! about opening places to edit: recent files, your experiences, templates,
//! groups. A person who installed this to *join 1818 and see it* is asked for
//! none of that, and the things they do need were two levels down. This page is
//! that person's:
//!
//! ```text
//! ┌───────────────────────────────────────────────────────────────┐
//! │  rustudio                            [avatar] name  [Sign out]│
//! ├───────────────────────────────────────────────────────────────┤
//! │                     Join a place                              │
//! │     [ roblox.com/games/… or a place ID        ]  [   Join  ]  │
//! │                                                               │
//! │  Sign in with the browser (no password typed here)            │
//! │  or paste a .ROBLOSECURITY value    [ paste ]  [ Sign in ]    │
//! │                                                               │
//! │  Recent joins   [card] [card] [card]                          │
//! │  Your places    [card] [card]                                 │
//! │  Open a file…   New place                                     │
//! └───────────────────────────────────────────────────────────────┘
//! ```
//!
//! Everything a join does is in `crate::join_window` (the report, the world);
//! this page only starts one and shows who is signed in. Both ways of signing
//! in are the ones the editor already had — Roblox's browser sign-in (a code,
//! confirmed in the browser) and a pasted cookie — so no new credential path
//! exists here, and the cookie still never reaches a UI module:
//! `rustudio_player::account::Account` holds it.

use egui::{CornerRadius, RichText, Vec2};
use rustudio_engine::theme;

use crate::app::Editor;

/// A join this device has made before, newest first.
#[derive(Clone, Debug, PartialEq)]
pub struct RecentJoin {
    pub place_id: u64,
    /// What the person called it, or the id.
    pub label: String,
    /// Seconds since it was joined.
    pub ago_s: u64,
}

impl RecentJoin {
    /// The line under the card's title.
    fn subtitle(&self) -> String {
        match self.ago_s {
            0 => "just now".to_owned(),
            s if s < 3600 => format!("{} min ago", s / 60),
            s if s < 86_400 => format!("{} h ago", s / 3600),
            s => format!("{} d ago", s / 86_400),
        }
    }
}

/// How much room the page's cards get.
const CARD: Vec2 = Vec2::new(184.0, 108.0);

impl Editor {
    /// Show the player's home page. Returns true while it is up (the caller
    /// draws no editor chrome in that case).
    pub fn player_home_visible(&self) -> bool {
        self.start.visible && self.game.doc.id == self.start.doc_id
    }

    /// True while the UniversalApp (LuaApp) is ready, signed in, and driving
    /// the start page instead of the native fallback.
    pub fn universal_app_active(&self) -> bool {
        self.player_home_visible()
            && matches!(
                self.start.player_app_loading.app_status(),
                rustudio_engine::universal_app::Status::Ready
            )
            && self.game.account.user_id().is_some()
    }

    /// Compact floating `Logs | Editor` host bar shown over LuaApp so the
    /// user can export runtime logs or switch into the Rustudio editor on
    /// demand without cluttering the Roblox home view.
    fn draw_lua_app_host_bar(&mut self, ctx: &egui::Context) -> egui::Rect {
        let safe = rustudio_engine::gui::device_safe_insets();
        let top = (safe[1] + 8.0).max(8.0);
        let right = (safe[2] + 10.0).max(10.0);
        let mut save_logs = false;
        let mut open_editor = false;
        let mut toggle_collapse = false;
        let collapsed = self.start.host_bar_collapsed;
        let area = egui::Area::new(egui::Id::new("lua_app_host_bar"))
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-right, top))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(egui::Color32::from_rgba_unmultiplied(24, 26, 32, 205))
                    .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(36)))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if !collapsed {
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("Logs").size(12.0).color(theme::TEXT))
                                            .fill(theme::PANEL_ALT)
                                            .corner_radius(CornerRadius::same(10)),
                                    )
                                    .on_hover_text("Save runtime & logcat logs to Download/rustudio")
                                    .clicked()
                                {
                                    save_logs = true;
                                }
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("Editor").size(12.0).color(theme::TEXT))
                                            .fill(theme::PANEL_ALT)
                                            .corner_radius(CornerRadius::same(10)),
                                    )
                                    .on_hover_text("Open the Rustudio editor UI")
                                    .clicked()
                                {
                                    open_editor = true;
                                }
                            }
                            let toggle_label = if collapsed { "☰" } else { "›" };
                            if ui
                                .add(
                                    egui::Button::new(RichText::new(toggle_label).size(12.0).color(theme::TEXT_DIM))
                                        .fill(egui::Color32::TRANSPARENT)
                                        .corner_radius(CornerRadius::same(10)),
                                )
                                .on_hover_text(if collapsed { "Show Logs & Editor buttons" } else { "Collapse host bar" })
                                .clicked()
                            {
                                toggle_collapse = true;
                            }
                        });
                    });
            });
        if toggle_collapse {
            self.start.host_bar_collapsed = !self.start.host_bar_collapsed;
        }
        if save_logs {
            self.export_logs_with_notice("LuaApp");
        }
        if open_editor {
            self.start.visible = false;
            ctx.request_repaint();
        }
        self.draw_logs_toast(ctx, top + 38.0);
        area.response.rect
    }

    pub fn player_home_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut join_place: Option<u64> = None;
        let mut paste_cookie = false;
        let mut sign_in = false;
        let mut sign_out = false;
        let mut save_logs = false;
        let mut open_editor = false;
        let mut retry_network = false;
        let mut open_file = false;
        let mut new_place = false;
        let mut recent_clicked: Option<u64> = None;
        // The field's text, edited inside the closure and put back after.
        let mut place_text = std::mem::take(&mut self.start.url);
        let mut url_error = self.start.url_error.take();

        let signed_in = self.game.account.signed_in();
        let checking_session = matches!(
            self.game.account.state,
            rustudio_player::account::SessionState::Checking(_)
        );
        let network_error = self.game.account.network_error().map(str::to_owned);
        let retry_pending = self.game.account.retry_pending();
        let who = self.game.account.status_short();

        egui::Panel::top("home_top")
            .exact_size(56.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::MENU_BAR)
                    .inner_margin(egui::Margin::symmetric(20, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    crate::icons::logo(ui, 28.0);
                    ui.add_space(6.0);
                    ui.label(RichText::new("rustudio").size(19.0).strong().color(theme::TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if signed_in {
                            if ui
                                .add(egui::Button::new(RichText::new("Sign out").color(theme::TEXT)).fill(theme::PANEL_ALT))
                                .clicked()
                            {
                                sign_out = true;
                            }
                            ui.add_space(8.0);
                            ui.label(RichText::new(who.trim_start_matches("Roblox: ")).color(theme::TEXT_DIM));
                        } else if ui
                            .add(egui::Button::new(RichText::new("Sign in").color(theme::TEXT)).fill(theme::PANEL_ALT))
                            .clicked()
                        {
                            sign_in = true;
                        }
                        ui.add_space(8.0);
                        if ui
                            .add(egui::Button::new(RichText::new("Editor").color(theme::TEXT)).fill(theme::PANEL_ALT))
                            .on_hover_text("Open the Rustudio editor UI")
                            .clicked()
                        {
                            open_editor = true;
                        }
                        ui.add_space(6.0);
                        if ui
                            .add(egui::Button::new(RichText::new("Logs").color(theme::TEXT)).fill(theme::PANEL_ALT))
                            .on_hover_text("Save runtime & logcat logs to Download/rustudio")
                            .clicked()
                        {
                            save_logs = true;
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin { left: 40, right: 40, top: 28, bottom: 20 }),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(6.0);
                    if let Some(status) = self.start.player_app_loading.status() {
                        ui.label(RichText::new(status).color(theme::TEXT_DIM));
                        ui.add_space(8.0);
                    }
                    ui.label(RichText::new("Join a place").size(30.0).strong().color(theme::TEXT));
                    ui.label(
                        RichText::new("An official Roblox server, played by this app.")
                            .color(theme::TEXT_DIM),
                    );
                    ui.add_space(14.0);

                    // The one control that matters, full width.
                    ui.horizontal(|ui| {
                        let field = ui.add_sized(
                            [ui.available_width() - 132.0, 40.0],
                            egui::TextEdit::singleline(&mut place_text)
                                .hint_text("roblox.com/games/… or a place ID — 1818")
                                .font(egui::TextStyle::Heading),
                        );
                        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let join = ui
                            .add_sized([124.0, 40.0], egui::Button::new(RichText::new("Join").strong()))
                            .clicked()
                            || enter;
                        if join {
                            match rustudio_account::parse_place_ref(&place_text) {
                                Ok(p) => join_place = Some(p.place_id),
                                Err(e) => url_error = Some(e),
                            }
                        }
                    });
                    if let Some(e) = &url_error {
                        ui.add_space(4.0);
                        ui.label(RichText::new(e).color(theme::ERROR));
                    }
                    ui.add_space(10.0);

                    // Who is signed in decides what a join would do, so the
                    // sign-in is here, not behind a menu.
                    egui::Frame::new()
                        .fill(theme::PANEL_DARK)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            if signed_in {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Signed in — a join signs in and allocates with this account.")
                                            .color(theme::TEXT_DIM),
                                    );
                                });
                            } else if checking_session {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new("Checking your Roblox session…")
                                            .color(theme::TEXT_DIM),
                                    );
                                });
                            } else if let Some(err) = &network_error {
                                ui.label(
                                    RichText::new("Could not reach Roblox (offline or network changed)")
                                        .strong()
                                        .color(theme::ERROR),
                                );
                                ui.add_space(4.0);
                                ui.label(RichText::new(err).color(theme::TEXT_DIM));
                                if retry_pending {
                                    ui.label(
                                        RichText::new("Retrying automatically…")
                                            .color(theme::TEXT_DIM),
                                    );
                                }
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(egui::Button::new(RichText::new("Retry connection").strong()).fill(theme::PANEL_ALT))
                                        .clicked()
                                    {
                                        retry_network = true;
                                    }
                                    ui.add_space(8.0);
                                    if ui
                                        .add(egui::Button::new("Sign in with the browser").fill(theme::PANEL_ALT))
                                        .clicked()
                                    {
                                        sign_in = true;
                                    }
                                    ui.add_space(8.0);
                                    if ui
                                        .add(egui::Button::new("Paste a cookie").fill(theme::PANEL_ALT))
                                        .clicked()
                                    {
                                        paste_cookie = true;
                                    }
                                });
                            } else {
                                ui.label(RichText::new("Sign in to play").strong().color(theme::TEXT));
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(egui::Button::new("Sign in with the browser").fill(theme::PANEL_ALT))
                                        .on_hover_text("Roblox shows a code, you confirm it in your browser — no password is typed here")
                                        .clicked()
                                    {
                                        sign_in = true;
                                    }
                                    ui.add_space(8.0);
                                    if ui
                                        .add(egui::Button::new("Paste a cookie").fill(theme::PANEL_ALT))
                                        .on_hover_text("The editor's account window, with the .ROBLOSECURITY field")
                                        .clicked()
                                    {
                                        paste_cookie = true;
                                    }
                                });
                            }
                        });

                    ui.add_space(22.0);
                    // Recent joins: the places this device joined, so the
                    // second join is one tap.
                    if !self.join_win.recent.is_empty() {
                        ui.label(RichText::new("Recent joins").size(18.0).strong().color(theme::TEXT));
                        ui.add_space(8.0);
                        let recent = self.join_win.recent.clone();
                        ui.horizontal_wrapped(|ui| {
                            for r in &recent {
                                let (rect, resp) = ui.allocate_exact_size(CARD, egui::Sense::click());
                                let hovered = resp.hovered();
                                ui.painter().rect_filled(
                                    rect,
                                    CornerRadius::same(8),
                                    if hovered { theme::HOVER_BG } else { theme::PANEL_DARK },
                                );
                                let mut text = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(rect.shrink(14.0))
                                        .layout(egui::Layout::top_down(egui::Align::Min)),
                                );
                                text.label(
                                    RichText::new(&r.label).size(16.0).strong().color(theme::TEXT),
                                );
                                text.label(
                                    RichText::new(format!("place {}", r.place_id)).color(theme::TEXT_DIM),
                                );
                                text.label(RichText::new(r.subtitle()).color(theme::ACCENT));
                                if resp.clicked() {
                                    recent_clicked = Some(r.place_id);
                                }
                                ui.add_space(12.0);
                            }
                        });
                        ui.add_space(20.0);
                    }

                    // The editor is still here: a place can be opened to edit
                    // or a new one started, without another way in.
                    ui.horizontal(|ui| {
                        if ui.button("Open a file…").clicked() {
                            open_file = true;
                        }
                        ui.add_space(6.0);
                        if ui.button("New place").clicked() {
                            new_place = true;
                        }
                    });
                });
            });

        self.start.url = place_text;
        self.start.url_error = url_error;

        if let Some(place) = join_place.or(recent_clicked) {
            self.join_place(place);
        }
        if sign_in {
            self.game.account.open = true;
            self.game.account.browser_sign_in();
        }
        if paste_cookie {
            self.game.account.open = true;
            self.game.account.adding = true;
        }
        if sign_out {
            self.game.account.open = true;
        }
        if retry_network {
            self.on_network_recovered();
            self.game.account.retry_now();
        }
        if open_file {
            self.request(crate::app::PendingAction::Open(None));
        }
        if new_place {
            self.request(crate::app::PendingAction::New);
        }
        if save_logs {
            self.export_logs_with_notice("Home");
        }
        if open_editor {
            self.start.visible = false;
            ctx.request_repaint();
        }
        self.draw_logs_toast(&ctx, 64.0);
        // The lists behind the cards load on their own thread.
        if self.start.busy() || self.game.account.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        } else if self.game.account.retry_pending() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    /// Draw the player's home instead of the Studio page, before the editor's
    /// chrome (the same place `start_page_ui` is called from).
    pub fn home_ui(&mut self, ui: &mut egui::Ui) -> bool {
        if !self.player_home_visible() {
            return false;
        }
        // The session behind LuaApp's HTTP. Idempotent; the egui
        // start page's own restore sits below the early return this
        // home takes, so without this a signed-in user's stored
        // cookie may never register before LuaApp mounts.
        self.game.account.restore();
        if self.start.player_app_loading.show(ui) {
            return true;
        }
        // The Roblox home itself: once the pinned UniversalApp is
        // verified and prepared, LuaApp draws here and the native
        // page below is only its fallback.
        if self.universal_app_home(ui) {
            return true;
        }
        self.player_home_ui(ui);
        true
    }

    /// Runs the verified UniversalApp (LuaApp) as the home page: steps
    /// its world, draws its CoreGui full-window, forwards GUI events,
    /// and acts on its two host requests (launch a place, sign in).
    /// False when the app is unavailable, so the native page shows.
    fn universal_app_home(&mut self, ui: &mut egui::Ui) -> bool {
        use rustudio_engine::universal_app::{Identity, Status};
        if matches!(self.start.player_app_loading.app_status(), Status::Preparing) {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::BG))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space((ui.available_height() * 0.30).max(20.0));
                        ui.heading(RichText::new("Preparing Roblox Home").color(theme::TEXT));
                        ui.add_space(12.0);
                        ui.spinner();
                    });
                });
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
            return true;
        }
        if !matches!(self.start.player_app_loading.app_status(), Status::Ready) {
            return false;
        }
        // LuaApp must not mount signed-out: its LaunchApp calls
        // app-launch-info unauthenticated (401), lands on LOGGED_OUT
        // and dispatches LoginNative — unhandled, the shell stalls
        // half-loaded. While the session check runs, hold on a
        // spinner; signed-out falls back to the native page (the
        // sign-in buttons live there) and mounts next frame once
        // signed in.
        if self.game.account.user_id().is_none() {
            if self.game.account.busy() {
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(theme::BG))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space((ui.available_height() * 0.30).max(20.0));
                            ui.heading(RichText::new("Checking your Roblox session").color(theme::TEXT));
                            ui.add_space(12.0);
                            ui.spinner();
                        });
                    });
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
                return true;
            }
            return false;
        }
        let (user_id, name, display_name) = {
            let account = &self.game.account;
            let names = account.names();
            (
                account.user_id().unwrap_or(0),
                names.clone().map(|n| n.0).unwrap_or_default(),
                names.map(|n| n.1).unwrap_or_default(),
            )
        };
        let identity = Identity { user_id, name, display_name };
        let ctx = ui.ctx().clone();
        let host_rect = ctx
            .data(|d| d.get_temp::<egui::Rect>(egui::Id::new("lua_app_host_bar_rect")))
            .unwrap_or(egui::Rect::NOTHING);
        let on_host_bar = ctx.input(|i| {
            i.pointer.interact_pos().is_some_and(|p| host_rect.contains(p))
                || i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Touch { pos, .. } if host_rect.contains(*pos)))
        });
        let outcome = {
            let Some(app) = self.start.player_app_loading.take_app(&identity) else {
                return false;
            };
            app.step(1.0 / 60.0);
            let full = ui.available_rect_before_wrap();
            let painter = ui.painter().clone();
            // Full-window in both orientations: a rotated phone gets
            // the landscape shell (ViewportManager adapts to whatever
            // viewport it is given), not a centered portrait strip —
            // the strip (height/2 wide) cut the GUI in half on device
            // (2026-12-21 landscape report). The system bars are
            // hidden immersive-mode while this runs
            // (android::system_bars), so the zero bar sizes
            // device_prop answers match the drawn window.
            let rect = full;
            app.draw(&ctx, &painter, rect, &mut self.game.assets, self.game.render_state.as_ref());
            // 3D only where LuaApp itself draws it (Catalog/avatar
            // ViewportFrame previews): render_vfs is a no-op on
            // every other frame, and the editor viewport behind the
            // home is never drawn at all (app.rs's start-page return).
            if let (Some(renderer), Some(rs)) =
                (self.game.renderer.as_mut(), self.game.render_state.as_ref())
            {
                app.render_vfs(renderer, rs);
            }
            let resp = ui.interact(rect, ui.id().with("lua_app_home"), egui::Sense::all());
            let events = if on_host_bar {
                Vec::new()
            } else {
                app.input(&ctx, &resp, rect)
            };
            let gui_service = app.gui_service_ref();
            crate::play::game::fire_gui_events(app.runtime(), events, gui_service);
            app.dispatch();
            let launches = app.take_exp_launches();
            let magic_login = app.take_magic_login();
            for (level, text) in app.take_output() {
                // LuaAppDiag v4: dump the line ring when the boot
                // nil-index surfaces, so logcat names the exact line.
                if text.contains("attempt to index nil")
                    || text.contains("attempt to call a nil value")
                    || text.contains("Error caught by React")
                {
                    app.dump_diag_ring();
                }
                match level {
                    rustudio_core::log::Level::Error => log::error!("LuaApp: {text}"),
                    rustudio_core::log::Level::Warn => log::warn!("LuaApp: {text}"),
                    // Info included: script-error stack traces ("Stack
                    // Begin" ... "Stack End") ride the Info level, and
                    // swallowing them left boot failures undiagnosable
                    // from logcat alone.
                    rustudio_core::log::Level::Info => log::info!("LuaApp: {text}"),
                    _ => {}
                }
            }
            Some((launches, magic_login))
        };
        let Some(outcome) = outcome else { return false };
        let (launches, magic_login) = outcome;
        let drawn_host_rect = self.draw_lua_app_host_bar(&ctx);
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("lua_app_host_bar_rect"), drawn_host_rect));
        if let Some(place) = launches.first().copied().filter(|id| *id > 0) {
            self.join_place(place);
        }
        if magic_login {
            self.game.account.open = true;
            self.game.account.browser_sign_in();
        }
        ui.ctx().request_repaint();
        true
    }
}
