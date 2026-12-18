//! Rove-derived live-server character physics prediction & smooth rewind.
//!
//! Active **only** in `RunMode::Client` (live server sessions); Studio / Play
//! Solo / Official mode continues to run Rustudio's native physics solver
//! untouched.
//!
//! Adapted from `rove/rust-client/src/prediction_rewind.rs` and
//! `humanoid_motion.rs`:
//! - Maintains a bounded 240 Hz ring buffer (`HISTORY_STEPS = 720`, 3 s) of
//!   predicted character states and inputs (`MAX_INPUTS = 512`).
//! - On authoritative server root poses, filters wild/unconfirmed outliers
//!   (`MAX_SERVER_SPEED`, `SUSPECT_DISTANCE`, `CONFIRMATIONS`), matches the
//!   predicted history within `MATCH_WINDOW`, and when deviation exceeds
//!   `POSITION_TOLERANCE` or `VERTICAL_SPEED_TOLERANCE`, resets to the server
//!   pose and replays buffered inputs forward to the predicted present.
//! - Absorbs small corrections (`<= SMOOTH_LIMIT`) into a render-only
//!   exponentially decaying `visual_offset` (`SMOOTH_SECONDS = 0.05` s) so the
//!   authoritative DataModel stays exact while both character visuals and the
//!   camera glide smoothly without jarring snaps.

use std::collections::VecDeque;

use glam::{Mat3, Vec3};
use rbx_dom_weak::types::Ref;
use rustudio_core::math::Xform;

/// Fixed 240 Hz prediction sub-step matching Roblox's physics step rate.
const STEP_DT: f32 = 1.0 / 240.0;
/// Predicted states kept: 3 s of 240 Hz steps.
const HISTORY_STEPS: usize = 720;
const MAX_INPUTS: usize = 512;
/// Maximum sub-steps advanced in one frame (0.5 s cap on stalls).
const MAX_CATCH_UP: u32 = 120;
/// Server pose closer than this (studs) to predicted history is a match.
pub const POSITION_TOLERANCE: f32 = 0.15;
/// Vertical speed discrepancy (studs/s) that forces a rewind.
const VERTICAL_SPEED_TOLERANCE: f32 = 4.0;
/// Corrections larger than this (studs) snap immediately (teleport/respawn).
pub const SMOOTH_LIMIT: f32 = 6.0;
/// Exponential visual smoothing time constant (seconds).
pub const SMOOTH_SECONDS: f32 = 0.05;
/// Vertical speed under which consecutive equal-height server poses mark ground.
const GROUND_SPEED: f32 = 1.0;
const GROUND_HEIGHT: f32 = 0.05;
const FLOOR_SNAP: f32 = 0.2;
/// Steps around the latest step searched when matching an incoming server pose.
const MATCH_WINDOW: usize = 16;
/// Sudden deviation beyond this requires consecutive confirming poses.
const SUSPECT_DISTANCE: f32 = 6.0;
const CONFIRMATIONS: u8 = 4;
const CONFIRM_SPEED: f32 = 150.0;
/// Server speeds above this (studs/s) are treated as invalid/corrupt poses.
const MAX_SERVER_SPEED: f32 = 2000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepInput {
    pub move_dir: Vec3,
    pub walk_speed: f32,
    pub jump: bool,
    pub jump_velocity: f32,
    pub gravity: f32,
}

#[derive(Clone, Copy, Debug)]
struct PredictedState {
    step: u32,
    xform: Xform,
    velocity: Vec3,
    grounded: bool,
}

#[derive(Clone, Copy, Debug)]
struct SuspectPose {
    pos: Vec3,
    count: u8,
}

#[derive(Default, Debug)]
pub struct LivePrediction {
    model: Option<Ref>,
    current_step: u32,
    history: VecDeque<PredictedState>,
    inputs: VecDeque<(u32, StepInput)>,
    /// Render-only offset added to the local character and camera, decaying
    /// exponentially toward zero after a rewind correction.
    visual_offset: Vec3,
    /// Last authoritative server pose observed (for outlier & floor tracking).
    last_server_pos: Option<Vec3>,
    last_server_vel: Vec3,
    /// Ground Y observed from the server when standing still/walking on floor.
    server_floor_y: Option<f32>,
    suspect: Option<SuspectPose>,
    /// Diagnostics counters.
    pub rewinds: u64,
    pub snaps: u64,
    pub rejected_outliers: u64,
}

impl LivePrediction {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Current render-only visual offset (studs) applied to local character
    /// draws and the following camera; zero when settled.
    pub fn visual_offset(&self) -> Vec3 {
        if self.visual_offset.is_finite() && self.visual_offset.length_squared() > 1e-8 {
            self.visual_offset
        } else {
            Vec3::ZERO
        }
    }

    /// Same as `visual_offset`, returning zero unless `model` matches the
    /// tracked local character model (prevents stale offset across respawns).
    pub fn visual_offset_for(&self, model: Ref) -> Vec3 {
        if self.model == Some(model) {
            self.visual_offset()
        } else {
            Vec3::ZERO
        }
    }

    /// Decay the smooth render-only correction over one rendered frame (`dt`).
    pub fn decay_visual_offset(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let decay = (-dt.min(0.1) / SMOOTH_SECONDS).exp();
        self.visual_offset *= decay;
        if self.visual_offset.length_squared() < 1e-6 {
            self.visual_offset = Vec3::ZERO;
        }
    }

    /// Record a freshly stepped local-character frame into the 240 Hz rewind
    /// history buffer and decay any active visual correction offset.
    #[allow(clippy::too_many_arguments)]
    pub fn record_local_frame(
        &mut self,
        model: Ref,
        xform: Xform,
        velocity: Vec3,
        grounded: bool,
        input: StepInput,
        dt: f32,
    ) {
        if self.model != Some(model) {
            self.clear();
            self.model = Some(model);
        }
        self.decay_visual_offset(dt);

        let substeps = ((dt.clamp(1.0 / 240.0, 0.5) * 240.0).round() as u32)
            .clamp(1, MAX_CATCH_UP);
        self.current_step = self.current_step.wrapping_add(substeps);

        if self.inputs.len() >= MAX_INPUTS {
            self.inputs.pop_front();
        }
        self.inputs.push_back((self.current_step, input));

        if self.history.len() >= HISTORY_STEPS {
            self.history.pop_front();
        }
        self.history.push_back(PredictedState {
            step: self.current_step,
            xform,
            velocity,
            grounded,
        });
    }

    /// Reconcile an incoming authoritative server pose for the local character
    /// root against our predicted history.
    ///
    /// Returns `Some((reconciled_xform, reconciled_velocity))` when a
    /// rewind/resimulation or server teleport snap occurred and the local
    /// character body should move to `reconciled_xform`, while placing any
    /// smoothable visual delta into `self.visual_offset`.
    pub fn observe_server_pose(
        &mut self,
        model: Ref,
        server_xform: Xform,
        server_velocity: Vec3,
    ) -> Option<(Xform, Vec3)> {
        if !server_xform.pos.is_finite() || !server_velocity.is_finite() {
            return None;
        }
        if self.model != Some(model) {
            self.clear();
            self.model = Some(model);
            self.last_server_pos = Some(server_xform.pos);
            self.last_server_vel = server_velocity;
            return None;
        }

        // Reject physically impossible server speeds (corrupt PV decode).
        if server_velocity.length() > MAX_SERVER_SPEED {
            self.rejected_outliers += 1;
            return None;
        }

        // Track observed server floor height whenever vertical speed is calm.
        if let Some(prev_pos) = self.last_server_pos {
            if server_velocity.y.abs() < GROUND_SPEED
                && (server_xform.pos.y - prev_pos.y).abs() < GROUND_HEIGHT
            {
                self.server_floor_y = Some(server_xform.pos.y);
            }
        }
        self.last_server_pos = Some(server_xform.pos);
        self.last_server_vel = server_velocity;

        let latest = *self.history.back()?;

        // Search the recent prediction window for the closest matching predicted
        // state (accounting for live RTT & tick jitter).
        let search_len = self.history.len().min(MATCH_WINDOW);
        let start_idx = self.history.len() - search_len;
        let mut best_idx = self.history.len() - 1;
        let mut best_dist = f32::INFINITY;
        for (offset, state) in self.history.iter().skip(start_idx).enumerate() {
            let d = (state.xform.pos - server_xform.pos).length();
            if d < best_dist {
                best_dist = d;
                best_idx = start_idx + offset;
            }
        }
        let matched = self.history[best_idx];

        // Suspect-jump confirmation filter: hold high-speed outliers across
        // several packets so a single corrupt PV packet cannot fling the player,
        // while allowing calm server teleports/respawns (`<= CONFIRM_SPEED`,
        // e.g. Prison Life spawn/cell teleports) to snap on their single packet.
        if best_dist > SUSPECT_DISTANCE {
            let calm_teleport = server_velocity.length() <= CONFIRM_SPEED;
            let confirmed = if calm_teleport {
                true
            } else {
                match self.suspect {
                    Some(mut s) => {
                        let step_delta = (server_xform.pos - s.pos).length();
                        if step_delta <= CONFIRM_SPEED * 0.1 {
                            s.pos = server_xform.pos;
                            s.count = s.count.saturating_add(1);
                            self.suspect = Some(s);
                            s.count >= CONFIRMATIONS
                        } else {
                            self.suspect = Some(SuspectPose { pos: server_xform.pos, count: 1 });
                            false
                        }
                    }
                    None => {
                        self.suspect = Some(SuspectPose { pos: server_xform.pos, count: 1 });
                        false
                    }
                }
            };
            if !confirmed {
                self.rejected_outliers += 1;
                return None;
            }
            self.suspect = None;
        } else {
            self.suspect = None;
        }

        // Large confirmed server teleport/respawn: snap directly to the server
        // pose without replaying stale pre-teleport inputs onto the new room.
        if best_dist > SMOOTH_LIMIT {
            self.visual_offset = Vec3::ZERO;
            self.snaps += 1;
            self.history.clear();
            self.inputs.clear();
            self.server_floor_y = (server_velocity.y.abs() < GROUND_SPEED)
                .then_some(server_xform.pos.y);
            return Some((server_xform, server_velocity));
        }

        let vy_err = (matched.velocity.y - server_velocity.y).abs();
        if best_dist <= POSITION_TOLERANCE && vy_err <= VERTICAL_SPEED_TOLERANCE {
            return None;
        }

        // Rewind to the authoritative server pose at `matched.step` and replay
        // buffered inputs forward to `self.current_step` using Rove's 240 Hz
        // live character step law. Seed floor support when the local character
        // was grounded and server vertical speed is calm so missing floor history
        // never accelerates the replay downward through solid geometry.
        let mut pos = server_xform.pos;
        let rot = latest.xform.rot;
        let mut vel = server_velocity;
        let effective_floor_y = self.server_floor_y.or_else(|| {
            (matched.grounded && server_velocity.y.abs() < GROUND_SPEED)
                .then_some(server_xform.pos.y)
        });
        let mut grounded = server_velocity.y.abs() < GROUND_SPEED
            && (effective_floor_y.is_some_and(|fy| (pos.y - fy).abs() <= FLOOR_SNAP)
                || matched.grounded);

        let replay_from = matched.step;
        let mut step_cursor = replay_from;
        for &(input_step, inp) in &self.inputs {
            let ahead = input_step.wrapping_sub(step_cursor) as i32;
            if ahead <= 0 {
                continue;
            }
            let n = (ahead as u32).min(MAX_CATCH_UP);
            for i in 0..n {
                let jump_now = inp.jump && i == 0;
                step_once(
                    &mut pos,
                    &mut vel,
                    &mut grounded,
                    inp,
                    jump_now,
                    effective_floor_y,
                );
            }
            step_cursor = input_step;
        }
        // `step_once` has no world collider: when no floor height is known yet
        // and neither the server nor the local body was falling, never drop
        // below the supporting server/local floor height.
        if effective_floor_y.is_none() && server_velocity.y >= -GROUND_SPEED && latest.grounded {
            let min_y = server_xform.pos.y.min(latest.xform.pos.y);
            if pos.y < min_y {
                pos.y = min_y;
                if vel.y < 0.0 {
                    vel.y = 0.0;
                }
                grounded = true;
            }
        }

        let reconciled = Xform { pos, rot };
        let visual_delta = (latest.xform.pos + self.visual_offset) - reconciled.pos;
        if visual_delta.length() <= SMOOTH_LIMIT {
            self.visual_offset = visual_delta;
            self.rewinds += 1;
        } else {
            self.visual_offset = Vec3::ZERO;
            self.snaps += 1;
        }

        // Replace latest history entry with the reconciled state so consecutive
        // packets compare against the newly reconciled trajectory.
        if let Some(back) = self.history.back_mut() {
            back.xform = reconciled;
            back.velocity = vel;
            back.grounded = grounded;
        }
        Some((reconciled, vel))
    }
}

/// One 240 Hz Rove-compatible live character kinematic sub-step used during
/// prediction rewind replay (horizontal target velocity damping, jump impulse,
/// gravity, and server-observed floor support).
fn step_once(
    pos: &mut Vec3,
    vel: &mut Vec3,
    grounded: &mut bool,
    inp: StepInput,
    jump_now: bool,
    floor_y: Option<f32>,
) {
    let wish = Vec3::new(inp.move_dir.x, 0.0, inp.move_dir.z);
    let mag = wish.length().min(1.0);
    let target_horiz = if mag > 1e-4 {
        (wish / mag) * (inp.walk_speed * mag)
    } else {
        Vec3::ZERO
    };
    // Rove / Roblox responsive ground acceleration vs gentler air control.
    let accel_rate = if *grounded { 20.0 } else { 6.0 };
    let blend = (accel_rate * STEP_DT).min(1.0);
    vel.x += (target_horiz.x - vel.x) * blend;
    vel.z += (target_horiz.z - vel.z) * blend;

    if jump_now && *grounded {
        vel.y = inp.jump_velocity.max(0.0);
        *grounded = false;
    } else if !*grounded {
        let g = if inp.gravity.is_finite() && inp.gravity > 0.0 {
            inp.gravity
        } else {
            196.2
        };
        vel.y -= g * STEP_DT;
    }

    *pos += *vel * STEP_DT;

    if let Some(fy) = floor_y {
        if pos.y <= fy + FLOOR_SNAP && vel.y <= 0.0 && pos.y >= fy - 2.0 {
            pos.y = fy;
            vel.y = 0.0;
            *grounded = true;
        } else if pos.y > fy + FLOOR_SNAP {
            *grounded = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xf(x: f32, y: f32, z: f32) -> Xform {
        Xform { pos: Vec3::new(x, y, z), rot: Mat3::IDENTITY }
    }

    #[test]
    fn small_matching_server_pose_does_not_rewind() {
        let mut pred = LivePrediction::default();
        let m = Ref::new();
        let inp = StepInput {
            move_dir: Vec3::X,
            walk_speed: 16.0,
            jump: false,
            jump_velocity: 50.0,
            gravity: 196.2,
        };
        pred.record_local_frame(m, xf(1.0, 5.0, 0.0), Vec3::new(16.0, 0.0, 0.0), true, inp, 1.0 / 60.0);
        assert!(pred.observe_server_pose(m, xf(1.05, 5.0, 0.0), Vec3::new(16.0, 0.0, 0.0)).is_none());
        assert_eq!(pred.rewinds, 0);
        assert_eq!(pred.visual_offset(), Vec3::ZERO);
    }

    #[test]
    fn mismatch_rewinds_replays_buffered_inputs_and_smooths_visually() {
        let mut pred = LivePrediction::default();
        let m = Ref::new();
        let inp = StepInput {
            move_dir: Vec3::X,
            walk_speed: 16.0,
            jump: false,
            jump_velocity: 50.0,
            gravity: 196.2,
        };
        for i in 1..=6 {
            let x = i as f32 * (16.0 / 60.0);
            pred.record_local_frame(m, xf(x, 3.0, 0.0), Vec3::new(16.0, 0.0, 0.0), true, inp, 1.0 / 60.0);
        }
        // Server pushes the character back by 2 studs at an earlier step.
        let (reconciled, vel) = pred
            .observe_server_pose(m, xf(-1.0, 3.0, 0.0), Vec3::new(16.0, 0.0, 0.0))
            .expect("should rewind on >0.15 stud deviation");
        assert_eq!(pred.rewinds, 1);
        assert!(reconciled.pos.x > -1.0, "buffered inputs replayed forward from server pose");
        assert!((reconciled.pos.y - 3.0).abs() < 0.05, "grounded replay must not tunnel through floor: y={}", reconciled.pos.y);
        assert!(vel.y.abs() < 0.5, "grounded replay must keep calm vertical speed: vy={}", vel.y);
        let initial_vis = pred.visual_offset().length();
        assert!(initial_vis > 0.1 && initial_vis <= SMOOTH_LIMIT);
        pred.decay_visual_offset(0.05);
        assert!(pred.visual_offset().length() < initial_vis * 0.5);
    }

    #[test]
    fn high_speed_outlier_requires_confirmations_while_calm_teleport_snaps_immediately() {
        let mut pred = LivePrediction::default();
        let m = Ref::new();
        let inp = StepInput::default();
        pred.record_local_frame(m, xf(0.0, 3.0, 0.0), Vec3::ZERO, true, inp, 1.0 / 60.0);
        // High-speed jumps require CONFIRMATIONS consistent packets.
        let fast = Vec3::new(CONFIRM_SPEED + 20.0, 0.0, 0.0);
        for _ in 0..(CONFIRMATIONS - 1) {
            assert!(pred.observe_server_pose(m, xf(100.0, 3.0, 0.0), fast).is_none());
        }
        let (snapped, snapped_vel) = pred
            .observe_server_pose(m, xf(100.0, 3.0, 0.0), fast)
            .expect("confirmed high-speed jump snaps");
        assert!((snapped.pos.x - 100.0).abs() < 1e-3);
        assert!((snapped_vel - fast).length() < 1e-3);
        assert_eq!(pred.snaps, 1);
        assert_eq!(pred.visual_offset(), Vec3::ZERO);

        // Calm server respawn/cell teleport snaps on its single packet.
        pred.record_local_frame(m, xf(100.0, 3.0, 0.0), Vec3::ZERO, true, inp, 1.0 / 60.0);
        let (teleported, tp_vel) = pred
            .observe_server_pose(m, xf(250.0, 100.0, 0.0), Vec3::ZERO)
            .expect("calm server teleport snaps immediately");
        assert!((teleported.pos - Vec3::new(250.0, 100.0, 0.0)).length() < 1e-3);
        assert_eq!(tp_vel, Vec3::ZERO);
        assert_eq!(pred.snaps, 2);
        assert_eq!(pred.visual_offset(), Vec3::ZERO);
    }
}
