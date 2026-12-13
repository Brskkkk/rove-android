//! Render-only presentation of a joined client's remote characters.
//!
//! Remote characters are not simulated here: their roots arrive as replicated
//! `CFrame` writes. `PhysicsPresentation` (`live_physics_presentation.rs`)
//! keeps a ~100 ms history per received root and samples it at `now - delay`;
//! this module applies that sample to the whole rig as one rigid transform —
//! position *and* rotation — so welded gear, accessories and tool handles turn
//! with the body instead of snapping on each packet.
//!
//! It used to keep a second, position-only tween of its own (a per-model lerp
//! toward the last arrived pose). Two independent histories for one rig
//! alternately show an old and a new pose, and a rotation was never smoothed
//! at all: a remote player turning in place appeared to slide. One history now
//! drives the rig. Nothing here writes the DataModel: `restore` puts the
//! authoritative transforms back before the next scene sync.

use std::time::Instant;

use rbx_dom_weak::types::{Ref, Variant};

/// Render-only presentation state for remote characters: the parts moved last
/// frame (restored before the next sync) and the external rigid constraints
/// the server attached to a character.
#[derive(Default)]
pub(crate) struct RemotePresentation {
    pub(crate) external_attachments: crate::live_external_attachments::ExternalAttachments,
    /// Draws offset last frame; restore their authoritative scene transforms
    /// before the incremental renderer sync (also handles removal/ownership).
    pub(crate) offset_parts: Vec<Ref>,
}

impl RemotePresentation {
    pub(crate) fn clear(&mut self) {
        self.offset_parts.clear();
        self.external_attachments.clear();
    }
}

/// Move a part from the current root pose to the displayed buffered root pose,
/// retaining its animated pose relative to that root. Render transforms only.
fn rigid_presentation(
    part: rustudio_core::math::Xform,
    root: rustudio_core::math::Xform,
    desired: rustudio_core::math::Xform,
) -> rustudio_core::math::Xform {
    let turn = desired.rot * root.rot.transpose();
    rustudio_core::math::Xform {
        pos: desired.pos + turn * (part.pos - root.pos),
        rot: turn * part.rot,
    }
}

impl crate::game::Game {
    /// Undo last frame's render-only offsets before synchronizing scene draws.
    pub fn restore_remote_presentation(&mut self) {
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
    /// The samples come from `PhysicsPresentation`: one per received root,
    /// interpolated at a fixed delay, and applied to every movable part of the
    /// rig. Parts the client owns (or an anchored part) are left alone, and the
    /// document keeps the authoritative pose.
    pub fn apply_remote_presentation(&mut self) {
        let _scope = rustudio_core::bench::scope("live_buffer_draw");
        let client = self
            .play
            .as_ref()
            .is_some_and(|s| s.mode == rustudio_engine::runtime::RunMode::Client);
        if !client {
            self.remote_presentation.clear();
            self.physics_presentation.clear();
            return;
        }
        if self.renderer.is_none() {
            return;
        }
        let local = self.play.as_ref().and_then(|s| s.character.as_ref().map(|c| c.model));
        let physics = self.physics_presentation.transforms(&self.doc, local, Instant::now());
        let renderer = self.renderer.as_mut().expect("renderer checked above");
        for (r, model, desired) in physics {
            if let Some(model) = model {
                // A remote Humanoid's root: one rigid transform moves the body,
                // its welded parts and the gear it holds together.
                let Some(root) = self.scene.get(r) else { continue };
                let root_xf = root.xf;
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::{Mat3, Vec3};
    use rustudio_core::math::Xform;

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
        presentation.clear();
        assert!(presentation.offset_parts.is_empty());
    }
}
