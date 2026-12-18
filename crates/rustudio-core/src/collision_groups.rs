//! Collision groups (PhysicsService): the registered group names and which
//! pairs don't collide. In Roblox they are set on the server and replicated,
//! and both the physics and spatial queries (RaycastParams / OverlapParams
//! CollisionGroup) obey them; here one table is shared by the server and
//! client runtimes and the physics of a Play session.
//!
//! Roblox allows 32 groups (PhysicsService:GetMaxCollisionGroups), which maps
//! one to one onto rapier's 32-bit interaction groups: a part is a member of
//! its group's bit and collides with the bits of the groups that collide with
//! its own.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use rbx_dom_weak::types::{Ref, Variant};

pub const MAX_GROUPS: usize = 32; // "Cannot register more than 32 collision groups."
pub const DEFAULT: &str = "Default";
pub const MAX_NAME_LEN: usize = 100; // "Collision group name length cannot exceed %zu chars", 0x64

/// One replicated collision group entry parsed from Roblox's wire properties
/// (`Workspace.CollisionGroupData` binary v1 or `CollisionGroups` text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicatedGroup {
    pub id: u8,
    pub name: String,
    pub mask: u32,
}

/// Studio's name check before registering, renaming or removing a group
/// empty, "Default" and over 100 bytes refused.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Collision group requires a valid name.".into());
    }
    if name == DEFAULT {
        return Err("Can not use/change the Default collision group.".into());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!(
            "Collision group name length cannot exceed {MAX_NAME_LEN} chars"
        ));
    }
    Ok(())
}

/// Parse Roblox's binary `CollisionGroupData` (format v1):
/// `[version=1, count(1..=32)]` followed by `count` records of
/// `[id: u8 (< 32), mask_width: u8 (== 4), mask: u32 LE, name_len: u8, utf8]`.
/// Enforces `id == 0 <=> name == "Default"` and unique IDs / names.
pub fn parse_collision_group_data(bytes: &[u8]) -> Option<Vec<ReplicatedGroup>> {
    if bytes.len() < 2 || bytes[0] != 1 {
        return None;
    }
    let count = bytes[1] as usize;
    if count == 0 || count > MAX_GROUPS {
        return None;
    }
    let mut pos = 2usize;
    let mut out = Vec::with_capacity(count);
    let mut seen_ids = 0u32;
    let mut seen_names = HashSet::with_capacity(count);
    let mut has_default = false;
    for _ in 0..count {
        if pos + 7 > bytes.len() {
            return None;
        }
        let id = bytes[pos];
        let mask_width = bytes[pos + 1];
        if id as usize >= MAX_GROUPS || mask_width != 4 {
            return None;
        }
        let mask = u32::from_le_bytes([
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
            bytes[pos + 5],
        ]);
        let name_len = bytes[pos + 6] as usize;
        pos += 7;
        if name_len == 0 || name_len > MAX_NAME_LEN || pos + name_len > bytes.len() {
            return None;
        }
        let name = std::str::from_utf8(&bytes[pos..pos + name_len]).ok()?.to_string();
        pos += name_len;
        if (id == 0) != (name == DEFAULT) {
            return None;
        }
        let bit = 1u32 << id;
        if (seen_ids & bit) != 0 || !seen_names.insert(name.clone()) {
            return None;
        }
        seen_ids |= bit;
        if id == 0 {
            has_default = true;
        }
        out.push(ReplicatedGroup { id, name, mask });
    }
    if !has_default {
        return None;
    }
    Some(out)
}

/// Parse Roblox's legacy/text `CollisionGroups` property:
/// `\`-separated `Name^Id^Mask` entries (where `Mask` may be signed `i32`
/// such as `-1` or unsigned `u32`).
pub fn parse_collision_groups_text(text: &str) -> Option<Vec<ReplicatedGroup>> {
    if text.trim().is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut seen_ids = 0u32;
    let mut seen_names = HashSet::new();
    let mut has_default = false;
    for entry in text.split('\\') {
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.split('^');
        let name = parts.next()?.to_string();
        let id_str = parts.next()?;
        let mask_str = parts.next()?;
        if parts.next().is_some() || name.is_empty() || name.len() > MAX_NAME_LEN {
            return None;
        }
        let id: u8 = id_str.parse::<u8>().ok()?;
        if id as usize >= MAX_GROUPS {
            return None;
        }
        let mask: u32 = mask_str.parse::<i64>().ok().and_then(|v| {
            if v < i32::MIN as i64 || v > u32::MAX as i64 {
                None
            } else {
                Some(v as u32)
            }
        })?;
        if (id == 0) != (name == DEFAULT) {
            return None;
        }
        let bit = 1u32 << id;
        if (seen_ids & bit) != 0 || !seen_names.insert(name.clone()) {
            return None;
        }
        seen_ids |= bit;
        if id == 0 {
            has_default = true;
        }
        out.push(ReplicatedGroup { id, name, mask });
    }
    if out.is_empty() || !has_default {
        return None;
    }
    Some(out)
}

/// Decode a BasePart's replicated `CollisionGroupReplicate` payload:
/// Roblox prefixes the UTF-8 group name with a 1-byte header (typically
/// `0x01`, or `0x00`/empty for `"Default"`). A single non-zero byte may carry
/// a numeric group ID rather than `"Default"` and returns `None` here so
/// [`CollisionGroups::resolve_part_group`] can resolve it via `name_by_id`.
pub fn decode_collision_group_replicate(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || (bytes.len() == 1 && bytes[0] == 0) {
        return Some(DEFAULT.to_string());
    }
    if bytes.len() == 1 {
        return None;
    }
    let raw = &bytes[1..];
    let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
    if trimmed.is_empty() {
        return Some(DEFAULT.to_string());
    }
    let name = std::str::from_utf8(trimmed).ok()?;
    if name.len() > MAX_NAME_LEN {
        return None;
    }
    Some(name.to_string())
}

#[derive(Debug, Clone)]
pub struct CollisionGroups {
    /// Sparse slots indexed by Roblox collision group ID `0..32` (slot 0 is
    /// always `"Default"`). Preserving sparse IDs lets `CollisionGroupId` and
    /// `CollisionGroupData` bitmasks map 1:1 to rapier's 32-bit interaction groups.
    slots: [Option<String>; MAX_GROUPS],
    /// Registered names in ID order (kept in sync with `slots` for `names()`).
    names: Vec<String>,
    /// Unordered pairs set not to collide (a ≤ b).
    off: HashSet<(String, String)>,
    /// Bumped on every change (the physics re-applies groups when it moves).
    pub version: u64,
}

pub type Shared = Arc<Mutex<CollisionGroups>>;

pub fn shared() -> Shared {
    Arc::new(Mutex::new(CollisionGroups::default()))
}

impl Default for CollisionGroups {
    fn default() -> Self {
        let mut slots: [Option<String>; MAX_GROUPS] = std::array::from_fn(|_| None);
        slots[0] = Some(DEFAULT.to_string());
        CollisionGroups {
            slots,
            names: vec![DEFAULT.to_string()],
            off: HashSet::new(),
            version: 0,
        }
    }
}

fn pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

impl CollisionGroups {
    fn rebuild_names(&mut self) {
        self.names.clear();
        for name in self.slots.iter().flatten() {
            self.names.push(name.clone());
        }
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn id(&self, name: &str) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.as_deref() == Some(name))
    }

    pub fn name_by_id(&self, id: i32) -> Option<&str> {
        usize::try_from(id)
            .ok()
            .and_then(|idx| self.slots.get(idx))
            .and_then(|slot| slot.as_deref())
    }

    pub fn is_registered(&self, name: &str) -> bool {
        self.id(name).is_some()
    }

    /// Replace the local table with an authoritative replicated table parsed
    /// from `Workspace.CollisionGroupData` or `CollisionGroups`. Returns true
    /// iff the effective slots or collision pairs changed.
    pub fn apply_replicated_table(&mut self, groups: &[ReplicatedGroup]) -> bool {
        let mut next_slots: [Option<String>; MAX_GROUPS] = std::array::from_fn(|_| None);
        let mut masks = [u32::MAX; MAX_GROUPS];
        next_slots[0] = Some(DEFAULT.to_string());
        for g in groups {
            let idx = g.id as usize;
            if idx >= MAX_GROUPS {
                continue;
            }
            next_slots[idx] = Some(g.name.clone());
            masks[idx] = g.mask;
        }
        // Roblox treats two groups as collidable iff BOTH masks allow the other.
        let mut next_off = HashSet::new();
        for i in 0..MAX_GROUPS {
            let Some(a) = next_slots[i].as_deref() else { continue };
            for j in i..MAX_GROUPS {
                let Some(b) = next_slots[j].as_deref() else { continue };
                let ab = (masks[i] & (1u32 << j)) != 0;
                let ba = (masks[j] & (1u32 << i)) != 0;
                if !(ab && ba) {
                    next_off.insert(pair(a, b));
                }
            }
        }
        if next_slots == self.slots && next_off == self.off {
            return false;
        }
        self.slots = next_slots;
        self.off = next_off;
        self.rebuild_names();
        self.version += 1;
        true
    }

    /// Read and import any replicated collision group table stored in `doc`
    /// (`Workspace.CollisionGroupData`, `PhysicsService.CollisionGroupData`,
    /// `WorldModel.CollisionGroupData`, `Workspace.CollisionGroups`, or
    /// `PhysicsService.CollisionGroups`).
    /// Reads stored instance properties directly so `doc.prop`'s reflection
    /// default on `Workspace` does not shadow replicated tables stored on
    /// `PhysicsService`, `WorldModel`, or `CollisionGroups`.
    pub fn sync_from_document(&mut self, doc: &crate::doc::Document) -> bool {
        let read_data = |r: Ref| -> Option<Vec<ReplicatedGroup>> {
            let inst = doc.dom.get_by_ref(r)?;
            match inst.properties.get(&rbx_dom_weak::ustr("CollisionGroupData")) {
                Some(Variant::BinaryString(b)) => parse_collision_group_data(b.as_ref()),
                Some(Variant::String(s)) => parse_collision_group_data(s.as_bytes()),
                _ => None,
            }
        };
        let read_text = |r: Ref| -> Option<Vec<ReplicatedGroup>> {
            let inst = doc.dom.get_by_ref(r)?;
            match inst.properties.get(&rbx_dom_weak::ustr("CollisionGroups")) {
                Some(Variant::String(s)) => parse_collision_groups_text(s),
                Some(Variant::BinaryString(b)) => {
                    std::str::from_utf8(b.as_ref()).ok().and_then(parse_collision_groups_text)
                }
                _ => None,
            }
        };
        let ws = doc.workspace();
        let ps = doc.find_child(doc.dom.root_ref(), "PhysicsService");
        let parsed = ws
            .and_then(read_data)
            .or_else(|| ps.and_then(read_data))
            .or_else(|| {
                ws.and_then(|w| {
                    doc.dom
                        .get_by_ref(w)?
                        .children()
                        .iter()
                        .copied()
                        .filter(|c| doc.class_of(*c).is_some_and(|cl| cl == "WorldModel"))
                        .find_map(read_data)
                })
            })
            .or_else(|| ws.and_then(read_text))
            .or_else(|| ps.and_then(read_text));
        match parsed {
            Some(groups) => self.apply_replicated_table(&groups),
            None => false,
        }
    }

    /// Resolve a BasePart's effective collision group name from its replicated
    /// properties (`CollisionGroup`, `CollisionGroupReplicate`, `CollisionGroupId`).
    /// Reads stored instance properties directly so `doc.prop`'s reflection
    /// default (`"Default"`) does not shadow `CollisionGroupReplicate` or
    /// `CollisionGroupId` on parts that never carried a `CollisionGroup` string.
    pub fn resolve_part_group(&self, doc: &crate::doc::Document, r: Ref) -> String {
        let Some(inst) = doc.dom.get_by_ref(r) else {
            return DEFAULT.to_string();
        };
        if let Some(Variant::String(s)) = inst.properties.get(&rbx_dom_weak::ustr("CollisionGroup")) {
            if !s.is_empty() {
                return s.clone();
            }
        }
        let rep_bytes = match inst.properties.get(&rbx_dom_weak::ustr("CollisionGroupReplicate")) {
            Some(Variant::BinaryString(b)) => Some(b.as_ref()),
            Some(Variant::String(s)) => Some(s.as_bytes()),
            _ => None,
        };
        if let Some(bytes) = rep_bytes {
            if let Some(name) = decode_collision_group_replicate(bytes) {
                return name;
            }
            if bytes.len() == 1 {
                if let Some(name) = self.name_by_id(i32::from(bytes[0])) {
                    return name.to_string();
                }
            }
        }
        let id = match inst.properties.get(&rbx_dom_weak::ustr("CollisionGroupId")) {
            Some(Variant::Int32(n)) => Some(*n),
            Some(Variant::Int64(n)) => i32::try_from(*n).ok(),
            _ => None,
        };
        if let Some(id) = id {
            if let Some(name) = self.name_by_id(id) {
                return name.to_string();
            }
        }
        DEFAULT.to_string()
    }

    /// PhysicsService:RegisterCollisionGroup: the name check,
    /// then at most 32 groups (Default counts), then no duplicate names.
    pub fn register(&mut self, name: &str) -> Result<(), String> {
        check_name(name)?;
        if self.is_registered(name) {
            return Err("Could not register collision group, the name already exists.".into());
        }
        let Some(slot) = self.slots.iter().position(|s| s.is_none()) else {
            return Err("Cannot register more than 32 collision groups.".into());
        };
        self.slots[slot] = Some(name.to_string());
        self.rebuild_names();
        self.version += 1;
        Ok(())
    }

    /// CollisionGroupSetCollidable: both groups registered
    /// (Default included).
    pub fn set_collidable_checked(&mut self, a: &str, b: &str, on: bool) -> Result<(), String> {
        if !self.is_registered(a) || !self.is_registered(b) {
            return Err("Both collision groups must be registered.".into());
        }
        self.set_collidable(a, b, on);
        Ok(())
    }

    pub fn unregister(&mut self, name: &str) {
        if name == DEFAULT {
            return;
        }
        if let Some(i) = self.id(name) {
            self.slots[i] = None;
            self.off.retain(|(a, b)| a != name && b != name);
            self.rebuild_names();
            self.version += 1;
        }
    }

    pub fn rename(&mut self, from: &str, to: &str) {
        if let Some(i) = self.id(from) {
            self.slots[i] = Some(to.to_string());
            self.off = self
                .off
                .drain()
                .map(|(a, b)| {
                    let r = |s: String| if s == from { to.to_string() } else { s };
                    pair(&r(a), &r(b))
                })
                .collect();
            self.rebuild_names();
            self.version += 1;
        }
    }

    pub fn set_collidable(&mut self, a: &str, b: &str, on: bool) {
        let p = pair(a, b);
        let changed = if on {
            self.off.remove(&p)
        } else {
            self.off.insert(p)
        };
        if changed {
            self.version += 1;
        }
    }

    pub fn collidable(&self, a: &str, b: &str) -> bool {
        !self.off.contains(&pair(a, b))
    }

    /// Groups set not to collide with `group`.
    pub fn uncollidable_with(&self, group: &str) -> Vec<String> {
        self.off
            .iter()
            .filter_map(|(a, b)| {
                if a == group {
                    Some(b.clone())
                } else if b == group {
                    Some(a.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// (membership, filter) bits for a part in `group` (an unregistered
    /// name counts as Default, as Roblox treats it).
    pub fn bits(&self, group: &str) -> (u32, u32) {
        let name = if self.is_registered(group) { group } else { DEFAULT };
        let me = self.id(name).unwrap_or(0);
        let mut filter = 0u32;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(other) = slot.as_deref() else { continue };
            if self.collidable(name, other) {
                filter |= 1u32 << i;
            }
        }
        (1u32 << me, filter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_and_bits() {
        let mut g = CollisionGroups::default();
        assert!(g.register("WeaponRay").is_ok());
        assert!(g.register("PlayerClip").is_ok());
        assert!(g.register("PlayerClip").unwrap_err().contains("already exists"));
        assert!(g.register("Default").unwrap_err().contains("Default"));
        assert!(g.register("").is_err());
        assert!(g.register(&"x".repeat(101)).is_err());
        assert!(g.set_collidable_checked("WeaponRay", "Nope", false).is_err());
        g.set_collidable("WeaponRay", "PlayerClip", false);
        assert!(!g.collidable("PlayerClip", "WeaponRay"));
        assert!(g.collidable("WeaponRay", "Default"));
        let (m, f) = g.bits("WeaponRay");
        assert_eq!(m, 0b010);
        assert_eq!(f, 0b011);
        // Unknown names act as Default.
        assert_eq!(g.bits("Nope"), (1, 0b111));
        g.rename("PlayerClip", "Clip");
        assert!(!g.collidable("Clip", "WeaponRay"));
        g.unregister("Clip");
        assert_eq!(g.names().len(), 2);
        for i in 0..40 {
            let _ = g.register(&format!("G{i}"));
        }
        assert_eq!(g.names().len(), MAX_GROUPS);
        assert!(g.register("More").unwrap_err().contains("more than 32"));
    }

    #[test]
    fn sparse_binary_and_text_replication() {
        let mut bytes = vec![1u8, 3u8];
        let push = |out: &mut Vec<u8>, id: u8, mask: u32, name: &str| {
            out.push(id);
            out.push(4);
            out.extend_from_slice(&mask.to_le_bytes());
            out.push(name.len() as u8);
            out.extend_from_slice(name.as_bytes());
        };
        push(&mut bytes, 0, u32::MAX, "Default");
        push(&mut bytes, 5, u32::MAX & !(1 << 5) & !(1 << 12), "Players");
        push(&mut bytes, 12, u32::MAX & !(1 << 5), "Doors");

        let parsed = parse_collision_group_data(&bytes).expect("valid v1 binary table");
        assert_eq!(parsed.len(), 3);

        let mut g = CollisionGroups::default();
        assert!(g.apply_replicated_table(&parsed));
        assert_eq!(g.version, 1);
        assert!(!g.apply_replicated_table(&parsed));
        assert_eq!(g.version, 1);

        assert_eq!(g.id("Default"), Some(0));
        assert_eq!(g.id("Players"), Some(5));
        assert_eq!(g.id("Doors"), Some(12));
        assert_eq!(g.name_by_id(5), Some("Players"));
        assert_eq!(g.name_by_id(12), Some("Doors"));
        assert_eq!(g.name_by_id(7), None);

        assert!(g.collidable("Default", "Players"));
        assert!(g.collidable("Default", "Doors"));
        assert!(!g.collidable("Players", "Players"));
        assert!(!g.collidable("Players", "Doors"));
        assert!(g.collidable("Doors", "Doors"));

        let (pm, pf) = g.bits("Players");
        assert_eq!(pm, 1 << 5);
        assert_eq!(pf, 1 << 0);
        let (dm, df) = g.bits("Doors");
        assert_eq!(dm, 1 << 12);
        assert_eq!(df, (1 << 0) | (1 << 12));

        let text = format!("Default^0^-1\\Ghost^9^{}", !(1i32 << 0));
        let parsed_text = parse_collision_groups_text(&text).expect("valid text table");
        assert!(g.apply_replicated_table(&parsed_text));
        assert_eq!(g.name_by_id(9), Some("Ghost"));
        assert!(!g.collidable("Default", "Ghost"));
        assert!(g.collidable("Ghost", "Ghost"));
    }

    #[test]
    fn decode_replicate_property_and_resolve_part() {
        assert_eq!(decode_collision_group_replicate(&[]).as_deref(), Some("Default"));
        assert_eq!(decode_collision_group_replicate(&[0]).as_deref(), Some("Default"));
        assert_eq!(decode_collision_group_replicate(b"\x01Players").as_deref(), Some("Players"));
        assert_eq!(decode_collision_group_replicate(b"\x01Players\0").as_deref(), Some("Players"));

        let mut doc = crate::doc::Document::empty();
        let root = doc.dom.root_ref();
        let ws = doc.dom.insert(root, rbx_dom_weak::InstanceBuilder::new("Workspace").with_name("Workspace"));
        let p_id = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part").with_name("ById"));
        doc.set_prop_live(p_id, rbx_dom_weak::ustr("CollisionGroupId"), Variant::Int32(5));
        let p_rep = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part").with_name("ByRep"));
        doc.set_prop_live(
            p_rep,
            rbx_dom_weak::ustr("CollisionGroupReplicate"),
            Variant::BinaryString(b"\x01Doors".to_vec().into()),
        );
        let p_explicit = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part").with_name("Explicit"));
        doc.set_prop_live(
            p_explicit,
            rbx_dom_weak::ustr("CollisionGroup"),
            Variant::String("Default".into()),
        );
        doc.set_prop_live(
            p_explicit,
            rbx_dom_weak::ustr("CollisionGroupReplicate"),
            Variant::BinaryString(b"\x01Doors".to_vec().into()),
        );

        let mut bytes = vec![1u8, 3u8];
        for (id, mask, name) in [(0u8, u32::MAX, "Default"), (5, u32::MAX, "Players"), (12, u32::MAX, "Doors")] {
            bytes.push(id);
            bytes.push(4);
            bytes.extend_from_slice(&mask.to_le_bytes());
            bytes.push(name.len() as u8);
            bytes.extend_from_slice(name.as_bytes());
        }
        doc.set_prop_live(
            ws,
            rbx_dom_weak::ustr("CollisionGroupData"),
            Variant::BinaryString(bytes.into()),
        );

        let mut g = CollisionGroups::default();
        assert!(g.sync_from_document(&doc));
        assert_eq!(g.resolve_part_group(&doc, p_id), "Players");
        assert_eq!(g.resolve_part_group(&doc, p_rep), "Doors");
        assert_eq!(g.resolve_part_group(&doc, p_explicit), "Default");

        // Single non-zero byte CollisionGroupReplicate resolves by group ID
        // rather than collapsing to "Default".
        assert_eq!(decode_collision_group_replicate(&[5]), None);
        let p_byte_id = doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part").with_name("ByByteId"));
        doc.set_prop_live(
            p_byte_id,
            rbx_dom_weak::ustr("CollisionGroupReplicate"),
            Variant::BinaryString(vec![5u8].into()),
        );
        assert_eq!(g.resolve_part_group(&doc, p_byte_id), "Players");

        // PhysicsService.CollisionGroupData is also read when Workspace lacks it.
        let mut doc2 = crate::doc::Document::empty();
        let root2 = doc2.dom.root_ref();
        let _ws2 = doc2.dom.insert(root2, rbx_dom_weak::InstanceBuilder::new("Workspace").with_name("Workspace"));
        let ps2 = doc2.dom.insert(root2, rbx_dom_weak::InstanceBuilder::new("PhysicsService").with_name("PhysicsService"));
        let mut ps_bytes = vec![1u8, 2u8];
        for (id, mask, name) in [(0u8, u32::MAX, "Default"), (3, !(1u32 << 3), "Smilers")] {
            ps_bytes.push(id);
            ps_bytes.push(4);
            ps_bytes.extend_from_slice(&mask.to_le_bytes());
            ps_bytes.push(name.len() as u8);
            ps_bytes.extend_from_slice(name.as_bytes());
        }
        doc2.set_prop_live(ps2, rbx_dom_weak::ustr("CollisionGroupData"), Variant::BinaryString(ps_bytes.into()));
        let mut g2 = CollisionGroups::default();
        assert!(g2.sync_from_document(&doc2));
        assert_eq!(g2.name_by_id(3), Some("Smilers"));
        assert!(!g2.collidable("Smilers", "Smilers"));
    }
}
