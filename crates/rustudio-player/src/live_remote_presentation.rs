//! Render-only presentation of a joined client's remote characters, local
//! prediction rewind smoothing, and camera follow on the interpolated root.
//!
//! Remote characters are not simulated here: their roots arrive as replicated
//! `CFrame` writes. `PhysicsPresentation` (`live_physics_presentation.rs`)
//! keeps a cubic Hermite spline history with adaptive jitter delay per received
//! root and samples it at `now - delay`; this module applies that sample to the
//! whole rig as one rigid transform — position *and* rotation — so welded gear,
//! accessories and tool handles turn with the body instead of snapping on each
//! packet.
//!
//! When the active `CurrentCamera.CameraSubject` follows a smoothed/interpolated
//! Humanoid or BasePart (either a local character under smooth prediction rewind
//! or a spectated remote rig/part), the render camera shifts by the exact
//! `displayed_root.pos - authoritative_root.pos` delta for the duration of the
//! draw passes and is restored immediately afterward so input/scripts always see
//! authoritative coordinates.

use std::collections::HashMap;
use std::time::Instant;

use glam::Vec3;
use rbx_dom_weak::types::{Ref, Variant};
use rustudio_core::{doc::Document, math::Xform};
use rustudio_render::scene::Scene;

/// Render-only presentation state for remote characters: the parts moved last
/// frame (restored before the next sync), any camera shift applied so the camera
/// follows the interpolated/smoothed root, and external rigid constraints.
#[derive(Default)]
pub(crate) struct RemotePresentation {
    pub(crate) external_attachments: crate::live_external_attachments::ExternalAttachments,
    /// Draws offset last frame; restore their authoritative scene transforms
    /// before the incremental renderer sync (also handles removal/ownership).
    pub(crate) offset_parts: Vec<Ref>,
    /// Render-only camera shift `(delta, shifted_pos, shifted_focus)` applied so
    /// the camera follows the displayed interpolated/smoothed root.
    pub(crate) saved_camera_shift: Option<(Vec3, Vec3, Vec3)>,
}

impl RemotePresentation {
    pub(crate) fn clear(&mut self) {
        self.offset_parts.clear();
        self.external_attachments.clear();
        self.saved_camera_shift = None;
    }
}

/// Move a part from the current root pose to the displayed buffered root pose,
/// retaining its animated pose relative to that root. Render transforms only.
fn rigid_presentation(
    part: Xform,
    root: Xform,
    desired: Xform,
) -> Xform {
    let turn = desired.rot * root.rot.transpose();
    Xform {
        pos: desired.pos + turn * (part.pos - root.pos),
        rot: turn * part.rot,
    }
}

/// Resolve the `BasePart` currently tracked by `Workspace.CurrentCamera.CameraSubject`
/// (or fall back to the local character root when no explicit subject is set).
fn camera_subject_part(doc: &Document, local_root: Option<Ref>) -> Option<Ref> {
    let ws = doc.workspace()?;
    let cam = match doc.prop(ws, "CurrentCamera") {
        Some(Variant::Ref(r)) if doc.exists(r) => r,
        _ => doc.find_child(ws, "Camera")?,
    };
    let subj = match doc.prop(cam, "CameraSubject") {
        Some(Variant::Ref(r)) if doc.exists(r) => r,
        _ => return local_root,
    };
    let inst = doc.dom.get_by_ref(subj)?;
    if rustudio_core::doc::is_a(inst.class.as_str(), "BasePart") {
        return Some(subj);
    }
    if inst.class == "Humanoid" {
        let parent = inst.parent();
        if doc.exists(parent) {
            return doc
                .find_named(parent, "HumanoidRootPart")
                .or_else(|| doc.find_named(parent, "Torso"))
                .or(local_root);
        }
    }
    local_root
}

/// Compute the render-only camera shift needed to follow the displayed
/// (interpolated or prediction-smoothed) transform of the camera subject.
fn camera_subject_delta(
    doc: &Document,
    scene: &Scene,
    drawn: &HashMap<Ref, Xform>,
    local_root: Option<Ref>,
) -> Option<Vec3> {
    let part = camera_subject_part(doc, local_root)?;
    let auth = scene.get(part)?.xf.pos;
    let shown = drawn.get(&part)?.pos;
    let delta = shown - auth;
    (delta.is_finite() && delta.length_squared() > 1e-8).then_some(delta)
}

impl crate::game::Game {
    /// Restore the render-only camera shift applied by `apply_remote_presentation`.
    /// Safe to call both at the end of draw (`finish_view_gui`) and before the
    /// next frame's sync (`restore_remote_presentation`).
    pub fn restore_remote_camera(&mut self) {
        if let Some((delta, shifted_pos, shifted_focus)) =
            self.remote_presentation.saved_camera_shift.take()
        {
            if self.cam.pos.abs_diff_eq(shifted_pos, 1e-4)
                && self.cam.focus.abs_diff_eq(shifted_focus, 1e-4)
            {
                self.cam.pos -= delta;
                self.cam.focus -= delta;
            }
        }
    }

    /// Undo last frame's render-only offsets before synchronizing scene draws.
    pub fn restore_remote_presentation(&mut self) {
        self.restore_remote_camera();
        let parts = std::mem::take(&mut self.remote_presentation.offset_parts);
        let Some(renderer) = self.renderer.as_mut() else { return };
        for r in parts {
            let (Some(sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
            if renderer.move_item(r, old, sp.xf) {
                self.draw_cache.xf.insert(r, sp.xf);
            }
        }
    }

    /// Apply joined-client render-only character transforms after draw sync.
    ///
    /// - Remote roots come from `PhysicsPresentation` (Cubic Hermite Spline +
    ///   adaptive delay) and move each rig as one rigid transform.
    /// - If the local character has an active `LivePrediction` rewind visual
    ///   offset, it shifts every movable part of the local rig smoothly.
    /// - Finally, `self.cam` follows the displayed (interpolated/smoothed)
    ///   `CameraSubject` root so camera motion never stutters against the rig.
    pub fn apply_remote_presentation(&mut self) {
        let _scope = rustudio_core::bench::scope("live_buffer_draw");
        let client = self
            .play
            .as_ref()
            .is_some_and(|s| s.mode == rustudio_engine::runtime::RunMode::Client);
        if !client {
            self.restore_remote_camera();
            self.remote_presentation.clear();
            self.physics_presentation.clear();
            self.live_prediction.clear();
            return;
        }
        if self.renderer.is_none() {
            return;
        }
        let local_info = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref().map(|c| (c.model, c.rig.root)));
        let local = local_info.map(|(m, _)| m);
        let local_root = local_info.map(|(_, r)| r);
        let physics = self.physics_presentation.transforms(&self.doc, local, Instant::now());
        let local_visual_offset = local
            .map(|m| self.live_prediction.visual_offset_for(m))
            .unwrap_or(Vec3::ZERO);
        let renderer = self.renderer.as_mut().expect("renderer checked above");
        for (r, model, desired) in physics {
            if let Some(model) = model {
                // A remote Humanoid's root: one rigid transform moves the body,
                // its welded parts and the gear it holds together.
                let Some(root) = self.scene.get(r) else { continue };
                let root_xf = root.xf;
                if !self.doc.exists(model) { continue; }
                for part in self.doc.dom.descendants_of(model) {
                    let part_ref = part.referent();
                    if !rustudio_core::doc::is_a(part.class.as_str(), "BasePart")
                        || matches!(self.doc.prop(part_ref, "Anchored"), Some(Variant::Bool(true))) { continue; }
                    let (Some(sp), Some(old)) = (self.scene.get(part_ref), self.draw_cache.xf.get(&part_ref).copied()) else { continue };
                    let pose = rigid_presentation(sp.xf, root_xf, desired);
                    if pose == sp.xf { continue; }
                    if renderer.move_item(part_ref, old, pose) {
                        self.draw_cache.xf.insert(part_ref, pose);
                        self.remote_presentation.offset_parts.push(part_ref);
                    }
                }
            } else {
                let (Some(_sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
                if renderer.move_item(r, old, desired) {
                    self.draw_cache.xf.insert(r, desired);
                    self.remote_presentation.offset_parts.push(r);
                }
            }
        }
        // Apply decaying prediction-rewind visual offset to the local character
        // rig (render-only; DataModel keeps the authoritative reconciled pose).
        if let Some(model) = local {
            if local_visual_offset.length_squared() > 1e-8
                && local_visual_offset.is_finite()
                && self.doc.exists(model)
            {
                for part in self.doc.dom.descendants_of(model) {
                    let part_ref = part.referent();
                    if !rustudio_core::doc::is_a(part.class.as_str(), "BasePart")
                        || matches!(self.doc.prop(part_ref, "Anchored"), Some(Variant::Bool(true)))
                    {
                        continue;
                    }
                    let (Some(sp), Some(old)) =
                        (self.scene.get(part_ref), self.draw_cache.xf.get(&part_ref).copied())
                    else {
                        continue;
                    };
                    let pose = Xform { pos: sp.xf.pos + local_visual_offset, rot: sp.xf.rot };
                    if renderer.move_item(part_ref, old, pose) {
                        self.draw_cache.xf.insert(part_ref, pose);
                        self.remote_presentation.offset_parts.push(part_ref);
                    }
                }
            }
        }
        // Use the character's displayed limb, after smoothing, not its raw
        // network pose. These corrections are restored before the next sync.
        let attached = self
            .remote_presentation
            .external_attachments
            .poses(&mut self.doc, |r| self.draw_cache.xf.get(&r).copied());
        for (r, desired) in attached {
            let (Some(_sp), Some(old)) = (self.scene.get(r), self.draw_cache.xf.get(&r).copied()) else { continue };
            if desired != old && renderer.move_item(r, old, desired) {
                self.draw_cache.xf.insert(r, desired);
                self.remote_presentation.offset_parts.push(r);
            }
        }
        // Shift the render camera to follow the displayed (interpolated or
        // prediction-smoothed) CameraSubject root, restored right after draw.
        if let Some(delta) =
            camera_subject_delta(&self.doc, &self.scene, &self.draw_cache.xf, local_root)
        {
            self.cam.pos += delta;
            self.cam.focus += delta;
            self.remote_presentation.saved_camera_shift =
                Some((delta, self.cam.pos, self.cam.focus));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Mat3;

    fn xf(x: f32, rot: Mat3) -> Xform {
        Xform { pos: Vec3::new(x, 0.0, 0.0), rot }
    }

    #[test]
    fn rigid_presentation_turns_the_whole_rig_with_the_root() {
        let root = xf(0.0, Mat3::IDENTITY);
        let part = Xform { pos: Vec3::new(0.0, 0.0, -1.0), rot: Mat3::IDENTITY };
        let desired = xf(4.0, Mat3::from_rotation_y(std::f32::consts::FRAC_PI_2));
        let shown = rigid_presentation(part, root, desired);
        // The part stays one stud from the root, in the direction the buffered
        // root faces — this is what keeps a turning character's limbs, welded
        // accessories and held gear together.
        let from_root = shown.pos - desired.pos;
        assert!((from_root.length() - 1.0).abs() < 1e-5, "the part keeps its distance: {shown:?}");
        assert!((shown.pos.x - 3.0).abs() < 1e-5, "the part turned with the root: {shown:?}");
        assert!(shown.rot.abs_diff_eq(desired.rot, 1e-5));
    }

    #[test]
    fn an_unchanged_root_leaves_every_part_where_it_is() {
        let root = xf(2.0, Mat3::from_rotation_y(0.7));
        let part = Xform { pos: Vec3::new(1.5, 2.0, -0.25), rot: Mat3::from_rotation_x(0.3) };
        let shown = rigid_presentation(part, root, root);
        assert!((shown.pos - part.pos).length() < 1e-5);
        assert!(shown.rot.abs_diff_eq(part.rot, 1e-5));
    }

    #[test]
    fn clear_forgets_last_frames_offsets() {
        let mut presentation = RemotePresentation::default();
        presentation.offset_parts.push(Ref::none());
        presentation.saved_camera_shift = Some((Vec3::X, Vec3::X, Vec3::X));
        presentation.clear();
        assert!(presentation.offset_parts.is_empty());
        assert!(presentation.saved_camera_shift.is_none());
    }

    #[test]
    fn camera_subject_resolves_humanoid_root_and_part() {
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let cam = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Camera").with_name("Camera"));
        let model = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Model").with_name("Remote"));
        let hum = doc.dom.insert(model, rbx_dom_weak::InstanceBuilder::new("Humanoid").with_name("Humanoid"));
        let hrp = doc.dom.insert(model, rbx_dom_weak::InstanceBuilder::new("Part").with_name("HumanoidRootPart"));
        doc.dom.get_by_ref_mut(ws).unwrap().properties.insert(rbx_dom_weak::ustr("CurrentCamera"), Variant::Ref(cam));
        doc.dom.get_by_ref_mut(cam).unwrap().properties.insert(rbx_dom_weak::ustr("CameraSubject"), Variant::Ref(hum));
        assert_eq!(camera_subject_part(&doc, None), Some(hrp));
        doc.dom.get_by_ref_mut(cam).unwrap().properties.insert(rbx_dom_weak::ustr("CameraSubject"), Variant::Ref(hrp));
        assert_eq!(camera_subject_part(&doc, None), Some(hrp));
    }
}
