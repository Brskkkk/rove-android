//! Preparation for the separate Player UniversalApp. Download and model
//! validation happen on a worker; the editor's place and Studio content are
//! never replaced. A verified model alone is not a working app runtime.

use std::sync::mpsc::{self, Receiver, TryRecvError};

use egui::RichText;
use rustudio_engine::theme;

#[derive(Default)]
pub(super) struct PlayerAppLoading {
    state: State,
    rx: Option<Receiver<Result<(), String>>>,
    /// The running UniversalApp world, once the verified model is
    /// prepared (universal_app.rs). Built with the editor's identity.
    app: Option<rustudio_engine::universal_app::AppWorld>,
    /// Building the app world failed repeatedly; the native home shows
    /// instead. Retried a few times first: a boot failure that depends
    /// on the moment must not disable the app for the whole launch.
    app_failed: bool,
    app_attempts: u8,
}

#[derive(Default)]
enum State {
    #[default]
    NotStarted,
    Working,
    /// The model installed in an isolated test document, but the app world,
    /// renderer and game launch lifecycle have not yet been connected.
    Prepared,
    Failed(String),
    Continue,
}

impl PlayerAppLoading {
    fn begin(&mut self, ctx: &egui::Context) {
        self.app = None;
        self.app_failed = false;
        self.app_attempts = 0;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        match std::thread::Builder::new().name("player-app-content".into()).spawn(move || {
            let result = (|| {
                let path = rustudio_core::studio_content::install_universal_app()?;
                // The privileged bytecode is not executed here. This checks
                // the real model in a throwaway document, not the open place.
                let mut doc = rustudio_core::doc::Document::new_place();
                let patch = rustudio_core::studio_content::install_verified_universal_app(&mut doc, &path)?;
                if !patch.scripts.contains_key("LuaAppStarterScript") || patch.modules.is_empty() {
                    return Err("The Player app model is missing its entry or modules".to_string());
                }
                Ok(())
            })();
            let _ = tx.send(result);
            wake.request_repaint();
        }) {
            Ok(_) => { self.rx = Some(rx); self.state = State::Working; }
            Err(e) => self.state = State::Failed(format!("Could not start content worker: {e}")),
        }
    }

    fn poll(&mut self) {
        let result = self.rx.as_ref().map(|rx| rx.try_recv());
        match result {
            Some(Ok(Ok(()))) => {
                self.rx = None;
                self.state = State::Prepared;
                // The model is verified; prepare the runnable copy
                // (signature + opcode normalization) off-thread.
                rustudio_engine::universal_app::start();
            }
            Some(Ok(Err(e))) => { self.rx = None; self.state = State::Failed(e); }
            Some(Err(TryRecvError::Disconnected)) => {
                self.rx = None;
                self.state = State::Failed("The content worker stopped unexpectedly".into());
            }
            _ => {}
        }
    }

    fn continue_to_fallback(&mut self) {
        // A late result cannot change the page after the user has skipped it.
        self.rx = None;
        self.state = State::Continue;
    }

    /// True while the waiting/error page is visible. Bypassing it never
    /// cancels or grants trust to the worker's partially downloaded bytes.
    pub(super) fn show(&mut self, ui: &mut egui::Ui) -> bool {
        if matches!(self.state, State::NotStarted) { self.begin(ui.ctx()); }
        self.poll();
        if matches!(self.state, State::Prepared | State::Continue) { return false; }
        if matches!(self.state, State::Working) {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
        }
        let mut retry = false;
        let mut skip = false;
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG)).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.30).max(20.0));
                ui.heading(RichText::new("Preparing Roblox app content").color(theme::TEXT));
                ui.add_space(12.0);
                match &self.state {
                    State::Working => {
                        ui.spinner();
                        ui.label(RichText::new("Downloading, verifying and checking the Player app model…").color(theme::TEXT_DIM));
                    }
                    State::Failed(error) => {
                        ui.label(RichText::new("Could not prepare the Player app content.").color(theme::ERROR));
                        ui.label(RichText::new(error).color(theme::TEXT_DIM));
                        retry = ui.button("Retry").clicked();
                    }
                    _ => {}
                }
                ui.add_space(12.0);
                skip = ui.button("Continue to current start page").clicked();
            });
        });
        if skip { self.continue_to_fallback(); }
        else if retry { self.begin(ui.ctx()); }
        true
    }

    pub(super) fn app_status(&self) -> rustudio_engine::universal_app::Status {
        rustudio_engine::universal_app::status()
    }

    /// The running LuaApp world, built on first use after preparation.
    /// None while preparing, after the user skipped preparation, or
    /// when building it failed (the native home then shows).
    pub(super) fn take_app(
        &mut self,
        identity: &rustudio_engine::universal_app::Identity,
    ) -> Option<&mut rustudio_engine::universal_app::AppWorld> {
        if !matches!(self.state, State::Prepared) || self.app_failed {
            return None;
        }
        if self.app.is_none() {
            match rustudio_engine::universal_app::AppWorld::new(identity) {
                Ok(app) => self.app = Some(app),
                Err(e) => {
                    self.app_attempts += 1;
                    if self.app_attempts >= 3 {
                        self.app_failed = true;
                    }
                    log::warn!("UniversalApp world failed to start (attempt {}): {e}", self.app_attempts);
                    return None;
                }
            }
        }
        self.app.as_mut()
    }

    /// Resets a failed preparation so the next frame retries once connectivity returns.
    pub(super) fn retry_if_failed(&mut self) {
        if matches!(self.state, State::Failed(_)) {
            self.rx = None;
            self.state = State::NotStarted;
        }
    }

    pub(super) fn status(&self) -> Option<&'static str> {
        match self.state {
            State::Prepared => Some("Player app content was verified, but Roblox Home is not connected yet. Showing the current start page."),
            State::Continue => Some("Roblox Home is not connected yet. Showing the current start page."),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_reports_success_failure_and_disconnected_worker() {
        for result in [Ok(()), Err("network unavailable".to_string())] {
            let (tx, rx) = mpsc::channel();
            let ok = result.is_ok();
            tx.send(result).unwrap();
            let mut loading = PlayerAppLoading { state: State::Working, rx: Some(rx), ..Default::default() };
            loading.poll();
            assert_eq!(matches!(loading.state, State::Prepared), ok);
            assert_eq!(matches!(loading.state, State::Failed(_)), !ok);
            assert!(loading.rx.is_none());
        }
        let (tx, rx) = mpsc::channel();
        drop(tx);
        let mut loading = PlayerAppLoading { state: State::Working, rx: Some(rx), ..Default::default() };
        loading.poll();
        assert!(matches!(loading.state, State::Failed(_)));
    }

    #[test]
    fn bypass_ignores_a_late_worker_result() {
        let (tx, rx) = mpsc::channel();
        let mut loading = PlayerAppLoading { state: State::Working, rx: Some(rx), ..Default::default() };
        loading.continue_to_fallback();
        assert!(tx.send(Ok(())).is_err());
        loading.poll();
        assert!(matches!(loading.state, State::Continue));
    }
}
