//! rove's live stream applied to a rustudio world.
//!
//! The offline half ([`crate::world`]) builds a whole world from a snapshot in
//! one pass. This is the other case: instances arrive a piece at a time, in
//! receipt order, and each piece is a small edit to a world that is already
//! being drawn.
//!
//! The seam is rove's own vocabulary, not a copy of it. `rove-client-core`'s
//! `SessionCore` takes the packets a live session receives (a schema, the
//! globals, replication) and publishes them as journal records after decoding;
//! the records carry world actions in the shape
//!
//! ```json
//! {"sequence": 7, "kind": "create", "id": "3:12", "node": {…}}
//! {"sequence": 8, "kind": "set", "id": "3:12", "fields": {"Size": {"$vector3": …}}}
//! {"sequence": 9, "kind": "remove", "id": "3:12"}
//! {"sequence": 10, "kind": "event", "id": "3:12", "event": "ChildAdded", …}
//! ```
//!
//! that rove's `WorldStore` consumes. So the live path never re-decodes the
//! wire (that would be a second decoder, drifting from rove's), and it never
//! converts a value twice: [`crate::snapshot::ValueConverter`] is the one
//! reader of rove's `$`-tagged values, whether they come from a snapshot or
//! from a packet.
//!
//! What this module does only: **Refs**. rove names instances `scope:index`;
//! the client names them `Ref`, and the mapping has to live somewhere. Here,
//! in one place, with both directions and the counts that say whether it is
//! keeping up.

/// The peer id a joined world's creates are stamped with: rove's server is peer
/// `1` in the session ids it hands out (`rove/rust-client/src/live_physics.rs`,
/// `SERVER_NETWORK_OWNER`), and the client's own scope is a larger word.
pub const SERVER_PEER: u64 = 1;

use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder, Ustr};
use rustc_hash::{FxHashMap, FxHashSet};
use rustudio_core::doc::{default_instance_name, is_a, Document};
use serde_json::Value as J;

use crate::snapshot::ValueConverter;

/// What a batch of rove actions did to the world, for the harness to print.
#[derive(Debug, Clone, Default)]
pub struct ApplyStats {
    /// Actions read from rove's journal.
    pub actions: usize,
    /// `create` actions that made an instance.
    pub created: usize,
    /// `create` actions whose rove id was already in the world (a re-send, not
    /// a second instance: rove can repeat a create after a reconnect).
    pub duplicate_creates: usize,
    /// `set` actions that wrote at least one property.
    pub sets: usize,
    /// Properties written by `set` actions.
    pub properties: usize,
    /// `set` actions naming an id the world does not have (arrived after the
    /// instance was removed, or before its create was journaled).
    pub unknown_ids: usize,
    /// `remove` actions that destroyed a subtree.
    pub removed: usize,
    /// Instances destroyed, the subtree included.
    pub instances_removed: usize,
    /// Parent edges adopted (`fields.Parent`, and a create's parent).
    pub parents: usize,
    /// Creates whose class the reflection database does not know. The instance
    /// is still made; this is the count that explains a world of Models with
    /// no parts in them.
    pub unknown_classes: usize,
    /// Creates for a singleton service the document already had (`Players`,
    /// `Workspace`, `Lighting`…): the server's id was bound to the existing
    /// instance rather than inserted beside it. A non-zero count is normal — a
    /// join always re-states the services — but it was *9,200 instances* while
    /// the server said 62 before this existed.
    pub services_bound: usize,
    /// Events carried by the journal (the Lua dispatch is the engine's).
    pub events: usize,
    /// Values the converter refused, so the property kept its default.
    pub refused_values: usize,
    /// Values *not* counted as refusals because no client can read them at all
    /// (`Player.User`, `GameplayPaused`, `CharacterRegionId`). Kept apart so the
    /// report says "expected" with a number rather than nothing.
    pub kept_client_unreadable: usize,
    /// Wall time this batch took.
    pub duration_ms: f64,
    /// **What a Runtime has to be told.** `Live` writes the document directly,
    /// which is what makes a join fast and is also why nothing in it ran: a
    /// `LocalScript` that arrived after the client's runtime started was never
    /// started, and no `ChildAdded`, `DescendantAdded` or `AncestryChanged`
    /// ever fired for the world it was writing. These are the refs, in order,
    /// for the caller to replay through the client's own runtime.
    pub changes: Vec<LiveChange>,
}

/// One thing that happened to the document, in the terms a `Runtime` needs to
/// fire the right signals. Refs only: what the instance *was* is already gone
/// or already there by the time a caller gets here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveChange {
    /// A new instance, under this parent.
    Created { child: Ref, parent: Ref },
    /// An instance that already existed moved.
    Reparented { child: Ref, old: Ref, new: Ref },
    /// An instance was destroyed (the subtree went with it).
    Removed { child: Ref, old: Ref },
    /// A replicated property changed outside the client runtime.
    Property { instance: Ref, name: rbx_dom_weak::Ustr },
    /// An attribute changed outside the client runtime.
    Attribute { instance: Ref, name: rbx_dom_weak::Ustr },
    /// Humanoid health transition; bit representation keeps this record Copy.
    Health { instance: Ref, old_bits: u32, new_bits: u32 },
    /// A script received a code property after its create.
    ScriptCode { script: Ref },
    /// Membership derived from replicated Neutral and TeamColor.
    TeamMembership { player: Ref, old: Ref, new: Ref },
}

impl ApplyStats {
    pub fn add(&mut self, other: &ApplyStats) {
        self.actions += other.actions;
        self.created += other.created;
        self.duplicate_creates += other.duplicate_creates;
        self.sets += other.sets;
        self.properties += other.properties;
        self.unknown_ids += other.unknown_ids;
        self.removed += other.removed;
        self.instances_removed += other.instances_removed;
        self.parents += other.parents;
        self.unknown_classes += other.unknown_classes;
        self.services_bound += other.services_bound;
        self.events += other.events;
        self.refused_values += other.refused_values;
        self.kept_client_unreadable += other.kept_client_unreadable;
        self.duration_ms += other.duration_ms;
        self.changes.extend_from_slice(&other.changes);
    }

    /// The one line the harness prints (and `--result` carries).
    pub fn line(&self) -> String {
        format!(
            "{} actions: {} created ({} repeat), {} sets ({} properties), \
             {} removed ({} instances), {} parents, {} events; {} services bound, \
             {} unknown classes, {} unknown ids, {} values kept their default, \
             in {:.2} ms",
            self.actions,
            self.created,
            self.duplicate_creates,
            self.sets,
            self.properties,
            self.removed,
            self.instances_removed,
            self.parents,
            self.events,
            self.services_bound,
            self.unknown_classes,
            self.unknown_ids,
            self.refused_values,
            self.duration_ms,
        )
    }

    pub fn json(&self) -> J {
        serde_json::json!({
            "actions": self.actions,
            "created": self.created,
            "duplicate_creates": self.duplicate_creates,
            "sets": self.sets,
            "properties": self.properties,
            "unknown_ids": self.unknown_ids,
            "removed": self.removed,
            "instances_removed": self.instances_removed,
            "parents": self.parents,
            "unknown_classes": self.unknown_classes,
            "services_bound": self.services_bound,
            "events": self.events,
            "refused_values": self.refused_values,
            "duration_ms": self.duration_ms,
        })
    }
}

/// The id to `Ref` mapping a live session adds to a built world, and the one
/// place actions are applied.
///
/// It borrows nothing: the document is passed in on every call, because a live
/// session's world is re-made by Play/Stop and must not be held here.
pub struct Live {
    ids: FxHashMap<String, Ref>,
    refs: FxHashMap<Ref, String>,
    /// rove ids whose create arrived before their parent's. A create's parent
    /// may be journaled after the child (replication is ordered by receipt,
    /// not by tree), so the child is made under the root and moved when the
    /// parent arrives — the same deferral the snapshot build does.
    waiting_for_parent: FxHashMap<String, String>,
    /// Reverse index of `waiting_for_parent`: missing parent id → waiting child ids,
    /// so `attach_waiting` only inspects children whose parent actually arrived.
    waiting_by_parent: FxHashMap<String, Vec<String>>,
    /// Events too old to dispatch (their instances are gone).
    dropped_events: usize,
    /// Every `Class.Property` the converter refused, counted. A join whose
    /// DataModel is missing pieces says so here by name rather than as a
    /// number: "{} refused" is a fault, `Part.Shape` refused 412 times is a
    /// thing to go and fix.
    refused_properties: std::collections::BTreeMap<String, usize>,
    /// Per-class counts of replicated effect instances (ParticleEmitter and
    /// friends), logged at powers of two so a join-heavy place still shows
    /// when an emote's instances arrive.
    effect_creates: std::collections::BTreeMap<String, u32>,
    /// Bounded budget for `join: effect property …` lines (property names
    /// are schema names; post-join sets on effect classes are rare).
    effect_reports: usize,
    /// The same refusals, by **class**: the second question a report is read for
    /// ("one property in one class", or "everything about `Model`"), and the one
    /// the phone's log left unanswerable.
    refused_class_totals: std::collections::BTreeMap<String, usize>,
    /// Creates whose class the reflection database does not know (or which
    /// named none). Every one of these made an instance nothing can draw or
    /// simulate, so the count is the answer to "why is the world half here".
    refused_classes: std::collections::BTreeMap<String, usize>,
    /// Properties written, by `Class.Property`. Not a fault list — this is the
    /// evidence that properties *are* replicating: a report with `Part.CFrame
    /// ×1900` in it is a world being updated, and the same report without one
    /// is a world that arrived and stopped.
    // Interned `Ustr` keys let the hot property loop increment counts with O(1)
    // pointer-hash lookups and zero heap allocations per replicated property.
    written_properties: FxHashMap<Ustr, FxHashMap<Ustr, usize>>,
    /// `$ref` targets that were not in the world when the property arrived and
    /// were dropped: a dangling reference, which is how a Model loses its
    /// PrimaryPart. Only a reference that *cannot* be kept is counted here —
    /// one whose target is simply late is held in `pending_refs` instead.
    dangling_refs: std::collections::BTreeMap<String, usize>,
    /// A `$ref` that arrived before its target, kept until the target does:
    /// `(owner id, property) → target id`. Roblox's own stream does this all
    /// the time — a `Model.PrimaryPart` is set in the same delta that creates
    /// the part, and `Player.Character` names a model the server has not sent
    /// yet — and dropping the property is what leaves a Model with no
    /// PrimaryPart and a player with no character, on a world where every
    /// value arrived.
    pending_refs: std::collections::BTreeMap<(String, String), String>,
    /// Reverse index of `pending_refs`: missing target id → waiting `(owner, property)`
    /// keys so `bind_pending_refs` resolves newly arrived targets in O(1) amortized time.
    pending_ref_targets: FxHashMap<String, Vec<(String, String)>>,
    /// Count of pending refs per owner id so the hot `Live::set` / removal
    /// paths skip `(id.to_string(), property.to_string())` allocations for the
    /// 99.9% of instances with zero unresolved references.
    pending_ref_owners: FxHashMap<String, usize>,
    /// Wire IDs newly bound into `self.ids` since the last flush of pending refs/parents.
    dirty_new_ids: Vec<String>,
    /// Names last received from the server; snapshots must not erase unrelated
    /// client-local attributes. Removed instances discard this bookkeeping.
    server_attributes: FxHashMap<Ref, FxHashSet<String>>,
    /// Bounded, value-free diagnostics for live Workspace attribute replication.
    workspace_attribute_reports: usize,
    /// Bounded, value-free diagnostics for attribute snapshots/updates on any
    /// class (names and values are never logged).
    attribute_reports: usize,
    /// `$ref`s resolved by the batch that made their target, for the report.
    refs_bound: usize,
    /// A snapshot-derived world needs an initial membership reconciliation.
    teams_dirty: bool,
    /// During Play, keep streamed-out instances alive for Lua references and
    /// removal callbacks. The runtime garbage-collects the detached subtree.
    retain_removed: bool,
    /// The network peer these deltas came from (the server's session id), stamped
    /// onto every instance created here (`Document::replicated_peer`).
    peer: u64,
    /// Next session-local index allocated for client-created replicated
    /// instances (such as `RightGrip`), formatted as `"{scope}:{index}"`.
    next_local_id: u32,
}

/// Classes the renderer simulates as world effects (rustudio-render's
/// `effects::CLASSES`, plus the legacy effect classes games still parent):
/// their replication is what a server-driven emote looks like from here.
const EFFECT_CLASSES: [&str; 7] = ["ParticleEmitter", "Sparkles", "Beam", "Trail", "Fire", "Smoke", "Explosion"];

impl Live {
    pub fn new() -> Live {
        Live {
            ids: FxHashMap::default(),
            refs: FxHashMap::default(),
            waiting_for_parent: FxHashMap::default(),
            waiting_by_parent: FxHashMap::default(),
            dropped_events: 0,
            written_properties: FxHashMap::default(),
            refused_properties: std::collections::BTreeMap::new(),
            effect_creates: std::collections::BTreeMap::new(),
            effect_reports: 0,
            refused_class_totals: std::collections::BTreeMap::new(),
            refused_classes: std::collections::BTreeMap::new(),
            dangling_refs: std::collections::BTreeMap::new(),
            pending_refs: std::collections::BTreeMap::new(),
            pending_ref_targets: FxHashMap::default(),
            pending_ref_owners: FxHashMap::default(),
            dirty_new_ids: Vec::new(),
            server_attributes: FxHashMap::default(),
            workspace_attribute_reports: 0,
            attribute_reports: 0,
            refs_bound: 0,
            teams_dirty: true,
            retain_removed: false,
            peer: SERVER_PEER,
            next_local_id: 1,
        }
    }

    /// Start from a world the snapshot build produced, so a joined session's
    /// first delta applies to the instances the join already brought.
    pub fn from_world(world: &crate::world::World) -> Live {
        Live {
            ids: world.ids.iter().map(|(k, &v)| (k.clone(), v)).collect(),
            refs: world.refs.iter().map(|(&k, v)| (k, v.clone())).collect(),
            waiting_for_parent: FxHashMap::default(),
            waiting_by_parent: FxHashMap::default(),
            dropped_events: 0,
            written_properties: FxHashMap::default(),
            refused_properties: std::collections::BTreeMap::new(),
            effect_creates: std::collections::BTreeMap::new(),
            effect_reports: 0,
            refused_class_totals: std::collections::BTreeMap::new(),
            refused_classes: std::collections::BTreeMap::new(),
            dangling_refs: std::collections::BTreeMap::new(),
            pending_refs: std::collections::BTreeMap::new(),
            pending_ref_targets: FxHashMap::default(),
            pending_ref_owners: FxHashMap::default(),
            dirty_new_ids: Vec::new(),
            server_attributes: world
                .server_attributes
                .iter()
                .map(|(&r, names)| (r, names.iter().cloned().collect()))
                .collect(),
            workspace_attribute_reports: 0,
            attribute_reports: 0,
            refs_bound: 0,
            teams_dirty: true,
            retain_removed: false,
            peer: SERVER_PEER,
            next_local_id: 1,
        }
    }

    /// Enable only when the consumer will replay removals into a running
    /// runtime and hand detached instances to its orphan collector.
    pub fn retain_removed_for_runtime(&mut self, retain: bool) {
        self.retain_removed = retain;
    }

    /// The `Ref` rove's id means in this world, if it has arrived.
    pub fn referent(&self, id: &str) -> Option<Ref> {
        self.ids.get(id).copied()
    }

    /// The rove id a `Ref` means (`$ref`, remotes and physics read this way).
    pub fn id_of(&self, r: Ref) -> Option<&str> {
        self.refs.get(&r).map(String::as_str)
    }

    /// Allocate and register a session-scoped wire GUID (`"{scope}:{index}"`)
    /// for a client-created replicated instance (such as a local `RightGrip`),
    /// without marking it server-owned in `Document::replicated_peer`.
    pub fn register_local_replicated(&mut self, scope: u64, r: Ref) -> Option<String> {
        let scope = u32::try_from(scope).ok().filter(|&s| s != 0)?;
        if let Some(existing) = self.refs.get(&r) {
            return Some(existing.clone());
        }
        loop {
            let idx = self.next_local_id;
            self.next_local_id = self.next_local_id.checked_add(1)?;
            let id = format!("{scope}:{idx}");
            if !self.ids.contains_key(&id) {
                self.ids.insert(id.clone(), r);
                self.refs.insert(r, id.clone());
                self.dirty_new_ids.push(id.clone());
                return Some(id);
            }
        }
    }

    /// Forget a client-created replicated instance's wire GUID when it leaves
    /// the local character or is destroyed.
    pub fn unregister_local_replicated(&mut self, r: Ref) -> Option<String> {
        let id = self.refs.remove(&r)?;
        self.ids.remove(&id);
        Some(id)
    }

    /// Whether every `Ref` this half holds still means an instance in `doc`.
    ///
    /// The check a session makes when it starts playing the world the join
    /// built: the editor's half and the document it writes into are two things
    /// that can come apart (a Play that swapped the document, a document
    /// swapped back), and a map that points at another document's refs writes
    /// every later delta into nothing — the world arrives once and the stream
    /// stops meaning anything. Being wrong about this is a game that freezes
    /// the moment it is entered, with every packet still arriving.
    pub fn matches(&self, doc: &Document) -> bool {
        self.ids.values().all(|r| doc.dom.get_by_ref(*r).is_some())
            && self.refs.keys().all(|r| doc.dom.get_by_ref(*r).is_some())
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// How many creates are still waiting for the parent they name.
    pub fn waiting(&self) -> usize {
        self.waiting_for_parent.len()
    }

    pub fn dropped_events(&self) -> usize {
        self.dropped_events
    }

    /// `Class.Property` values the converter refused, most-frequent first.
    ///
    /// A live world that is missing pieces is diagnosable from this list: the
    /// top entry is almost always one property in one class, and knowing which
    /// is the difference between "the join is broken" and "`Part.Shape` is not
    /// converted yet".
    /// Owned strings on purpose: a caller reports these while holding `&mut`
    /// elsewhere (the overlay prints them), and `&str` borrowed from the ledger
    /// would make that borrow conflict for no reason.
    pub fn refused_properties(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = self
            .refused_properties
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Properties written, most-frequent first, by `Class.Property`.
    ///
    /// This is the positive counterpart to `refused_properties`: "are properties
    /// arriving at all" is answered by `Part.CFrame ×1900` being here, and by
    /// nothing else in the report.
    pub fn written_properties(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = self.written_properties.iter()
            .flat_map(|(class, properties)| properties.iter()
                .map(move |(property, count)| (format!("{class}.{property}"), *count)))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    #[inline]
    fn count_written_ustr(&mut self, class_u: Ustr, prop_u: Ustr) {
        *self
            .written_properties
            .entry(class_u)
            .or_default()
            .entry(prop_u)
            .or_insert(0) += 1;
    }

    fn count_written(&mut self, class: &str, property: &str) {
        self.count_written_ustr(ustr(class), ustr(property));
    }

    /// Refusals by class, most-frequent first: "is this one property, or all of
    /// one class".
    pub fn refused_properties_by_class(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = self
            .refused_class_totals
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Creates refused because the node named no class.
    pub fn refused_classes(&self) -> Vec<(String, usize)> {
        self.refused_classes
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect()
    }

    /// References that were held for a target that arrived later, and are now
    /// written: the positive counterpart to `dangling_refs`.
    pub fn refs_bound(&self) -> usize {
        self.refs_bound
    }

    /// References still held, waiting for their target: `(owner, property)`.
    pub fn refs_pending(&self) -> usize {
        self.pending_refs.len()
    }

    /// Properties dropped because the `$ref` target was not in the world yet,
    /// by `Class.Property`.
    pub fn dangling_refs(&self) -> Vec<(String, usize)> {
        self.dangling_refs
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect()
    }

    /// One batch of journal records' world actions, applied to `doc`.
    ///
    /// `actions` is what `SessionRecord::world_delta` derefs to (`actions`), in
    /// receipt order; the journal's own sequence decides the order, so a caller
    /// must pass them in the order the records gave them and not re-sort by
    /// anything else.
    pub fn apply(&mut self, doc: &mut Document, actions: &[J], conv: &mut ValueConverter) -> ApplyStats {
        let started = std::time::Instant::now();
        let mut stats = ApplyStats::default();
        // A joined world is a game client's: it keeps no edit history, so
        // neither the server's writes nor the client's own pile up as undo
        // (doc_history.rs). Idempotent; frees anything recorded before.
        doc.set_live_replica(true);
        if !actions.is_empty() {
            doc.begin_replicated_batch();
        }
        for action in actions {
            stats.actions += 1;
            match action.get("kind").and_then(J::as_str) {
                Some("create") => self.create(doc, action, conv, &mut stats),
                Some("set") => self.set(doc, action, conv, &mut stats),
                Some("remove") => self.remove(doc, action, &mut stats),
                Some("attribute") => self.attribute_update(doc, action, conv, &mut stats),
                Some("event") => stats.events += 1,
                // Unknown actions are version skew, worth counting.
                _ => stats.unknown_ids += 1,
            }
        }
        // A `$ref` whose target arrived in this batch, then a create that named
        // a parent which has now arrived. Resolved via reverse indices in
        // O(newly_created) time instead of scanning all pending entries.
        let new_ids = std::mem::take(&mut self.dirty_new_ids);
        if !new_ids.is_empty() {
            self.bind_pending_refs(doc, &new_ids, &mut stats);
            self.attach_waiting(doc, &new_ids, &mut stats);
        }
        if self.teams_dirty {
            reconcile_teams(doc, &mut stats);
            self.teams_dirty = false;
        }
        stats.duration_ms = started.elapsed().as_secs_f64() * 1000.0;
        stats
    }

    fn create(&mut self, doc: &mut Document, action: &J, conv: &mut ValueConverter, stats: &mut ApplyStats) {
        // Normalized deltas carry the id on the action. Raw deltas can carry
        // only `node.id` (rove's WorldStore accepts that form too), and the
        // session deliberately falls back to raw actions when no normalizer is
        // available. Accept both forms instead of silently dropping the create.
        let node = action.get("node");
        let id = action
            .get("id")
            .and_then(J::as_str)
            .or_else(|| node.and_then(|n| n.get("id")).and_then(J::as_str));
        let Some(id) = id else {
            stats.unknown_ids += 1;
            return;
        };
        if let Some(&old) = self.ids.get(id) {
            if let Some(existing) = doc.dom.get_by_ref(old) {
                // A repeated ID must not insert a second instance. However a
                // later full receipt may carry authoritative properties and/or
                // an attribute snapshot absent from an earlier placeholder.
                let existing_class = existing.class.to_string();
                if matches!(existing_class.as_str(), "Player" | "Players" | "Team" | "Teams") {
                    self.teams_dirty = true;
                }
                let same_class = action.get("node").and_then(|n| {
                    n.get("class_name").or_else(|| n.get("class"))
                }).and_then(J::as_str).is_some_and(|class| existing_class == class);
                stats.duplicate_creates += 1;
                if same_class {
                    if let Some(node) = action.get("node") {
                        if let Some(name) = node
                            .get("properties")
                            .and_then(|p| p.get("Name"))
                            .and_then(name_of)
                            .or_else(|| node.get("name").and_then(name_of))
                        {
                            if let Some(inst) = doc.dom.get_by_ref_mut(old) {
                                if inst.name != name {
                                    inst.name = name;
                                    doc.mark_prop(old, ustr("Name"));
                                    stats.changes.push(LiveChange::Property {
                                        instance: old,
                                        name: ustr("Name"),
                                    });
                                    stats.properties += 1;
                                }
                            }
                        }
                        self.apply_node_properties(doc, id, old, &existing_class, node, true, conv, stats);
                        self.attribute_snapshot(doc, old, node, conv, stats);
                        if let Some(parent) = node.get("parent").and_then(parent_id) {
                            self.reparent(doc, id, &parent, stats);
                        }
                    }
                }
                return;
            }
            // Local destruction can leave the id map pointing at a dead ref.
            // A later create must be able to restore it and attach waiting
            // children, rather than being mistaken for a live duplicate.
            self.ids.remove(id);
            self.refs.remove(&old);
            self.server_attributes.remove(&old);
            self.forget_pending_owner(id);
            self.clear_waiting_parent(id);
            doc.replicated_peer.remove(&old);
            doc.forget_replicated_cframe(old);
            for name in ["Source", "Bytecode", "ScriptBytecode"] {
                doc.live_received_code.remove(&(old, ustr(name)));
            }
        }
        let Some(node) = action.get("node") else {
            stats.unknown_ids += 1;
            return;
        };
        // Normalized deltas use `class_name`; raw WorldStore deltas may use
        // the older `class` spelling. Both carry the same class name.
        let Some(class) = node.get("class_name").or_else(|| node.get("class"))
            .and_then(J::as_str) else {
            stats.unknown_ids += 1;
            *self.refused_classes.entry("<no class_name>".to_owned()).or_default() += 1;
            return;
        };
        if matches!(class, "Player" | "Players" | "Team" | "Teams") {
            self.teams_dirty = true;
        }
        // The parent, if this delta brought one and the world has it; else the
        // root, with a note for `attach_waiting`.
        let wanted_parent = node.get("parent").and_then(parent_id);
        let root_ref = doc.dom.root_ref();
        // The parent has to be *in the DOM*, not merely in the id map. A remove
        // in an earlier batch drops the id, but a re-sent create for a child of
        // a parent the journal has re-created in a new generation can name an id
        // whose ref this side still holds, and `WeakDom::insert` **panics** with
        // "cannot insert into parent that does not exist" (dom.rs:313) rather
        // than refusing — the phone's crash report, 22:30:22, was this line.
        let resolved_parent = wanted_parent
            .as_deref()
            .and_then(|p| self.ids.get(p).copied())
            .filter(|r| doc.dom.get_by_ref(*r).is_some());
        let parent_ref = resolved_parent.unwrap_or(root_ref);
        let name = node
            .get("properties")
            .and_then(|p| p.get("Name"))
            .and_then(name_of)
            .or_else(|| node.get("name").and_then(name_of))
            .unwrap_or_else(|| default_instance_name(class).to_string());
        // A class the reflection database does not know cannot be rendered,
        // simulated or edited — `Scene` has no geometry for it and the physics
        // has no shape. It is still inserted (the server said it exists, and a
        // later delta may make it real), but it is *named* in the report,
        // because "the welds are missing" is answered by "Motor6D was created
        // 214 times" and by nothing else.
        if !rustudio_core::doc::class_known(class) {
            *self.refused_classes.entry(class.to_owned()).or_default() += 1;
            stats.unknown_classes += 1;
        }
        // **A service is a singleton, and the document already made one.** Every
        // place document comes with `ALWAYS_SERVICES` (`Document::ensure_services`)
        // — `Players`, `Workspace`, `Lighting` and the rest — so the server's
        // create for one is a *duplicate*, not a new instance. Inserting it made
        // the second `Players` in the tree: one the document made with no children
        // and one the server filled, while `setup_live_client_player` searched
        // the document for the first `Players` child and found the empty one, so
        // our own Player was never bound even though it had arrived. That is the
        // phone's report — "no LocalPlayer yet" over a world with 9,200
        // instances — and a document with two of every service.
        //
        // The server's id is bound to the existing ref instead, which is what
        // "the id and the instance are the same thing" means here: the `set`
        // actions that follow name that id, and they must land on the service
        // the rest of the client reads.
        let existing = if parent_ref == root_ref && rustudio_core::doc::is_service(class) {
            doc.find_child(root_ref, class).filter(|r| !self.refs.contains_key(r))
        } else if class == "Terrain" && doc.workspace() == Some(parent_ref) {
            // Document::ensure_services also constructs Workspace.Terrain.
            // Reuse it only when the received parent is already resolved and
            // the local singleton has not been bound to a different wire id.
            doc.find_child(parent_ref, "Terrain").filter(|r| !self.refs.contains_key(r))
        } else if matches!(class, "PlayerGui" | "Backpack" | "StarterGear" | "PlayerScripts")
            && doc.class_of(parent_ref).as_deref() == Some("Player")
        {
            // As in Play Solo's `replicate::arrive`, the local client makes
            // its own PlayerGui (and may have local PlayerScripts / Backpack
            // children) before the server's container arrives. Bind the
            // unmapped one under *this* Player rather than inserting a sibling
            // duplicate that `FindFirstChild("PlayerGui")` would miss.
            doc.dom.get_by_ref(parent_ref).and_then(|p| {
                p.children().iter().copied().find(|&k| {
                    !self.refs.contains_key(&k)
                        && doc.class_of(k).as_deref() == Some(class)
                })
            })
        } else {
            None
        };
        let bound = existing.is_some();
        let r = if let Some(existing) = existing {
            stats.services_bound += 1;
            existing
        } else {
            // A present empty name is meaningful; only an absent name gets
            // the constructor default chosen above.
            let instance = InstanceBuilder::new(class).with_name(name);
            let r = doc.dom.insert(parent_ref, instance);
            stats.created += 1;
            if EFFECT_CLASSES.contains(&class) {
                let n = self.effect_creates.entry(class.to_owned()).or_default();
                *n += 1;
                if n.is_power_of_two() {
                    log::info!("join: effect create class={class} parent={} total={n}",
                        doc.class_of(parent_ref).map_or("?", |c| c.as_str()));
                }
            }
            doc.mark_tree(r);
            stats.changes.push(LiveChange::Created { child: r, parent: parent_ref });
            if parent_ref != root_ref {
                stats.parents += 1;
            } else if resolved_parent.is_none() {
                if let Some(parent) = wanted_parent {
                    self.set_waiting_parent(id.to_string(), parent);
                }
            }
            r
        };
        let owned_id = id.to_string();
        self.ids.insert(owned_id.clone(), r);
        self.refs.insert(r, owned_id.clone());
        self.dirty_new_ids.push(owned_id);
        doc.replicated_peer.insert(r, self.peer);
        // A bound singleton was already in the document, so it emits no
        // Created signal. Its initial properties still belong to the server:
        // skipping them loses e.g. Workspace.Gravity until a later set arrives.

        // The create's properties: the converter is the only reader of rove's
        // tagged values, and the class decides an untagged one's type.
        self.apply_node_properties(doc, id, r, class, node, bound, conv, stats);
        self.attribute_snapshot(doc, r, node, conv, stats);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_node_properties(
        &mut self,
        doc: &mut Document,
        id: &str,
        r: Ref,
        class: &str,
        node: &J,
        notify_changes: bool,
        conv: &mut ValueConverter,
        stats: &mut ApplyStats,
    ) {
        let Some(properties) = node.get("properties").and_then(J::as_object) else {
            return;
        };
        let class_u = ustr(class);
        let mut values: Vec<(Ustr, Variant)> = Vec::with_capacity(properties.len());
        let has_pending_owner = self.pending_ref_owners.contains_key(id);
        for (property, value) in properties {
            if property == "Name" {
                continue;
            }
            // Decoded into the attribute map below; never stored as a
            // script-visible property.
            if property == "AttributesReplicate" {
                continue;
            }
            match self.convert(property, class, value, conv) {
                Ok(v) => {
                    if notify_changes && has_pending_owner {
                        self.remove_pending_ref(&(id.to_string(), property.to_string()));
                    }
                    values.push((ustr(property), v));
                }
                // A `$ref` in a create's initial properties: resolve immediately
                // when the target is already live in the document (e.g. a later
                // Motor6D/Weld/AccessoryWeld/RightGrip referencing existing parts),
                // and hold only when the target has not arrived yet.
                Err(ConvertError::Ref(target)) => {
                    if let Some(target_ref) = self
                        .ids
                        .get(&target)
                        .copied()
                        .filter(|tr| doc.dom.get_by_ref(*tr).is_some())
                    {
                        if has_pending_owner {
                            self.remove_pending_ref(&(id.to_string(), property.to_string()));
                        }
                        values.push((ustr(property), Variant::Ref(target_ref)));
                        self.refs_bound += 1;
                    } else {
                        values.push((ustr(property), Variant::Ref(Ref::none())));
                        self.hold_ref(id, property, &target);
                    }
                }
                Err(ConvertError::Value(_)) => {
                    self.refuse(class, property, stats);
                }
            }
        }
        if matches!(class, "Script" | "LocalScript" | "ModuleScript") {
            for (key, value) in &values {
                if matches!(key.as_str(), "Source" | "Bytecode" | "ScriptBytecode") {
                    doc.note_received_code(r, *key, value);
                }
            }
        }
        let cg_key = ustr("CollisionGroup");
        let cg_rep_key = ustr("CollisionGroupReplicate");
        let ang_key = ustr("CurrentAngle");
        let ang_rep_key = ustr("ReplicateCurrentAngle");
        let has_explicit_cg = values.iter().any(|(p, _)| *p == cg_key);
        let has_explicit_angle = values.iter().any(|(p, _)| *p == ang_key);
        let mut derived_cg: Option<String> = None;
        let mut derived_angle: Option<f32> = None;
        let mut changed_keys: Vec<rbx_dom_weak::Ustr> = Vec::new();
        if let Some(instance) = doc.dom.get_by_ref_mut(r) {
            for (key, value) in values {
                if !has_explicit_cg && key == cg_rep_key {
                    derived_cg = decode_replicated_collision_group(&value);
                }
                if !has_explicit_angle
                    && key == ang_rep_key
                    && matches!(class, "Motor" | "Motor6D")
                {
                    if let Variant::Float32(a) = value {
                        if a.is_finite() {
                            derived_angle = Some(a);
                        }
                    }
                }
                if notify_changes {
                    clear_weld_script_shadow(instance, key.as_str());
                }
                // A bound singleton/container or duplicate full create already
                // existed: report changed server writes just as `set` does so
                // `Changed` / `GetPropertyChangedSignal` and physics marks see them.
                let changed = notify_changes && instance.properties.get(&key) != Some(&value);
                instance.properties.insert(key, value);
                stats.properties += 1;
                if changed {
                    stats.changes.push(LiveChange::Property { instance: r, name: key });
                    changed_keys.push(key);
                }
                // **A create's properties are written properties too.**
                // Only `set` recorded them, so the report's per-property
                // count was a count of *updates*: a joined world whose
                // parts were all created with their `CFrame` reported
                // `Part.CFrame 0`, which reads as "the frames never
                // arrived" when in fact every one did. That is the number
                // the M3 report is read for.
                self.count_written_ustr(class_u, key);
            }
            if let Some(group) = derived_cg {
                let cg_key = ustr("CollisionGroup");
                let cg_val = Variant::String(group);
                let changed = notify_changes && instance.properties.get(&cg_key) != Some(&cg_val);
                instance.properties.insert(cg_key, cg_val);
                if changed {
                    stats.changes.push(LiveChange::Property { instance: r, name: cg_key });
                    changed_keys.push(cg_key);
                }
            }
            if let Some(angle) = derived_angle {
                let ang_key = ustr("CurrentAngle");
                let ang_val = Variant::Float32(angle);
                let changed = notify_changes && instance.properties.get(&ang_key) != Some(&ang_val);
                instance.properties.insert(ang_key, ang_val);
                if changed {
                    stats.changes.push(LiveChange::Property { instance: r, name: ang_key });
                    changed_keys.push(ang_key);
                }
            }
        }
        for key in changed_keys {
            doc.mark_prop(r, key);
        }
    }

    fn set(&mut self, doc: &mut Document, action: &J, conv: &mut ValueConverter, stats: &mut ApplyStats) {
        let Some(id) = action.get("id").and_then(J::as_str) else {
            stats.unknown_ids += 1;
            return;
        };
        let Some(&r) = self.ids.get(id) else {
            stats.unknown_ids += 1;
            return;
        };
        let Some(fields) = action.get("fields").and_then(J::as_object) else {
            stats.sets += 1;
            return;
        };
        let Some(class_u) = doc.dom.get_by_ref(r).map(|i| i.class) else {
            stats.unknown_ids += 1;
            return;
        };
        let class = class_u.as_str();
        if matches!(class, "Player" | "Players" | "Team" | "Teams") {
            self.teams_dirty = true;
        }
        let physics_field_names = action.get("_physics_fields").and_then(J::as_array);
        let owner_has_pending_refs = self.pending_ref_owners.contains_key(id);
        stats.sets += 1;
        for (property, value) in fields {
            // Applied as the attribute map below (normalized actions carry
            // `attribute_snapshot`; raw ones are decoded at the end of set).
            if property == "AttributesReplicate" {
                continue;
            }
            if EFFECT_CLASSES.contains(&class) && self.effect_reports < 24 {
                self.effect_reports += 1;
                // The value decides visibility questions (Enabled true or
                // false, Transparency at which step): scalars only, short
                // strings truncated, never instance ids or asset payloads.
                let shown = match value {
                    J::Bool(b) => format!("={b}"),
                    J::Number(n) => format!("={n}"),
                    J::Null => "=null".to_owned(),
                    J::String(v) if v.len() <= 24 => format!("={v}"),
                    J::String(_) => "=…".to_owned(),
                    _ => String::new(),
                };
                log::info!("join: effect property class={class} name={property}{shown} ({}/24)",
                    self.effect_reports);
            }
            if property == "Parent" {
                if let Some(parent) = parent_id(value) {
                    self.reparent(doc, id, &parent, stats);
                } else if value.is_null() || value.get("$ref").is_some_and(J::is_null) {
                    self.clear_waiting_parent(id);
                    if let Some(old) = doc.dom.get_by_ref(r).map(|i| i.parent()).filter(|p| p.is_some()) {
                        if r != doc.dom.root_ref() {
                            doc.dom.transfer_within(r, Ref::none());
                            doc.mark_tree(r);
                            stats.parents += 1;
                            stats.changes.push(LiveChange::Reparented { child: r, old, new: Ref::none() });
                        }
                    }
                }
                continue;
            }
            // A newer write supersedes any old unresolved reference, including
            // null and references to a different target.
            if owner_has_pending_refs && self.pending_ref_owners.contains_key(id) {
                self.remove_pending_ref(&(id.to_string(), property.to_string()));
            }
            let physics = physics_field_names
                .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(property.as_str())));
            if property == "Name" {
                if let Some(name) = name_of(value) {
                    if let Some(instance) = doc.dom.get_by_ref_mut(r) {
                        if instance.name != name {
                            instance.name = name;
                            doc.mark_prop(r, ustr("Name"));
                            stats.changes.push(LiveChange::Property { instance: r, name: ustr("Name") });
                        }
                        stats.properties += 1;
                    }
                } else { self.refuse(class, property, stats); }
                continue;
            }
            match self.convert(property, class, value, conv) {
                Ok(v) => {
                    let key = ustr(property);
                    let derived_cg = if property == "CollisionGroupReplicate" {
                        decode_replicated_collision_group(&v)
                    } else {
                        None
                    };
                    let derived_angle = if property == "ReplicateCurrentAngle"
                        && matches!(class, "Motor" | "Motor6D")
                    {
                        match v {
                            Variant::Float32(a) if a.is_finite() => Some(a),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if matches!(class, "Script" | "LocalScript" | "ModuleScript")
                        && matches!(property.as_str(), "Source" | "Bytecode" | "ScriptBytecode")
                    {
                        doc.note_received_code(r, key, &v);
                    }
                    let mut cg_changed = false;
                    let mut angle_changed = false;
                    if let Some(instance) = doc.dom.get_by_ref_mut(r) {
                        let (changed, health) = if !physics {
                            let old_ref = instance.properties.get(&key);
                            let changed = old_ref != Some(&v);
                            let health = match (old_ref, &v) {
                                (Some(Variant::Float32(old)), Variant::Float32(new))
                                    if changed && class == "Humanoid" && property == "Health" =>
                                {
                                    Some((*old, *new))
                                }
                                _ => None,
                            };
                            (changed, health)
                        } else {
                            (false, None)
                        };
                        clear_weld_script_shadow(instance, property);
                        instance.properties.insert(key, v);
                        stats.properties += 1;
                        if changed {
                            stats.changes.push(LiveChange::Property { instance: r, name: key });
                            if let Some((old, new)) = health {
                                stats.changes.push(LiveChange::Health { instance: r, old_bits: old.to_bits(), new_bits: new.to_bits() });
                            }
                        }
                        if let Some(group) = derived_cg {
                            let cg_key = ustr("CollisionGroup");
                            let cg_val = Variant::String(group);
                            cg_changed = instance.properties.get(&cg_key) != Some(&cg_val);
                            instance.properties.insert(cg_key, cg_val);
                            if cg_changed {
                                stats.changes.push(LiveChange::Property { instance: r, name: cg_key });
                            }
                        }
                        if let Some(angle) = derived_angle {
                            let ang_key = ustr("CurrentAngle");
                            let ang_val = Variant::Float32(angle);
                            angle_changed = instance.properties.get(&ang_key) != Some(&ang_val);
                            instance.properties.insert(ang_key, ang_val);
                            if angle_changed && !physics {
                                stats.changes.push(LiveChange::Property { instance: r, name: ang_key });
                            }
                        }
                        self.count_written_ustr(class_u, key);
                    }
                    // The mark is what tells the scene, the physics and the
                    // Properties panel that this instance changed. Without it a
                    // moving part is a part that never moves on screen.
                    doc.mark_prop(r, key);
                    if property == "CFrame" && is_a(class, "BasePart") {
                        doc.note_replicated_cframe(r, physics);
                    }
                    if cg_changed {
                        doc.mark_prop(r, ustr("CollisionGroup"));
                    }
                    if angle_changed {
                        doc.mark_prop(r, ustr("CurrentAngle"));
                    }
                    if matches!(class, "Script" | "LocalScript" | "ModuleScript")
                        && matches!(property.as_str(), "Source" | "Bytecode" | "ScriptBytecode")
                    {
                        stats.changes.push(LiveChange::ScriptCode { script: r });
                    }
                }
                // `$ref`: a property that points at another instance (a
                // Player's Character, a seat's Occupant). Resolved here, where
                // the id map is, and dropped — counted — when the target is
                // not in the world yet.
                Err(ConvertError::Ref(target)) => match self.ids.get(&target).copied() {
                    Some(target_ref) if doc.dom.get_by_ref(target_ref).is_some() => {
                        let key = ustr(property);
                        if let Some(instance) = doc.dom.get_by_ref_mut(r) {
                            let changed = !physics
                                && instance.properties.get(&key) != Some(&Variant::Ref(target_ref));
                            clear_weld_script_shadow(instance, property);
                            instance.properties.insert(key, Variant::Ref(target_ref));
                            stats.properties += 1;
                            if changed {
                                stats.changes.push(LiveChange::Property { instance: r, name: key });
                            }
                            // A late resolution of something held earlier is a
                            // property written now, and the report's positive
                            // count should say so.
                            self.count_written_ustr(class_u, key);
                        }
                        doc.mark_prop(r, key);
                    }
                    // The target had not arrived when the property naming it
                    // did: `Player.Character` is set in the delta that creates
                    // the model, a `Model.PrimaryPart` in the one that creates
                    // the part. Held, not dropped — dropping it is what leaves a
                    // Model with no PrimaryPart and a player with no character
                    // on a world where every value arrived.
                    _ => {
                        self.hold_ref(id, property, &target);
                        // `Ref::none()` while it waits: not a ref into
                        // nowhere (the scene walk and the physics reader would
                        // follow one) and not nil-as-a-real-target either — it
                        // is what an unset reference is in this DOM.
                        let key = ustr(property);
                        if let Some(instance) = doc.dom.get_by_ref_mut(r) {
                            let changed = !physics
                                && instance.properties.get(&key) != Some(&Variant::Ref(Ref::none()));
                            clear_weld_script_shadow(instance, property);
                            instance.properties.insert(key, Variant::Ref(Ref::none()));
                            if changed {
                                stats.changes.push(LiveChange::Property { instance: r, name: key });
                            }
                        }
                        doc.mark_prop(r, key);
                    }
                }
                Err(ConvertError::Value(_)) => {
                    // Diagnose the repeated Vector3Value refusals without logging
                    // game data. The shape is enough to distinguish a vector
                    // from a schema/type mismatch on the next device run.
                    if class == "Vector3Value" && property == "Value"
                        && self.refused_properties.get("Vector3Value.Value").copied().unwrap_or(0) < 3
                    {
                        let shape = match value {
                            J::Null => "null", J::Bool(_) => "bool", J::Number(_) => "number",
                            J::String(_) => "string", J::Array(_) => "array",
                            J::Object(o) if o.contains_key("$vector3") => "tagged vector3",
                            J::Object(_) => "object",
                        };
                        log::info!("join: Vector3Value.Value refused, wire shape={shape}");
                    }
                    self.refuse(class, property, stats);
                }
            }
        }
        if let Some(snapshot) = action.get("attribute_snapshot") {
            self.attribute_snapshot(doc, r, snapshot, conv, stats);
        }
        // A raw set may still carry `fields.AttributesReplicate`: the session
        // converts it to `attribute_snapshot` before publishing (see
        // `inject_raw_attribute_blobs`), and the property loop above skips
        // the raw key rather than decoding it a second time.
    }

    /// A bad/unknown snapshot cannot be treated as an authoritative empty map.
    fn attribute_snapshot(&mut self, doc: &mut Document, r: Ref, snapshot: &J, conv: &mut ValueConverter, stats: &mut ApplyStats) {
        // `snapshot` is a node's normalized keys (`attributes_known`) or a
        // session-converted `attribute_snapshot`. A raw create still carrying
        // `properties.AttributesReplicate` never reaches this map: the session
        // converts it before publishing (`inject_raw_attribute_blobs`), and
        // the property loops skip the raw key, so it can never become a
        // script-visible property here either.
        let source = snapshot;
        if doc.class_of(r).as_deref() == Some("Workspace") && self.workspace_attribute_reports < 12 {
            self.workspace_attribute_reports += 1;
            let state = match source.get("attributes_known").and_then(J::as_bool) {
                Some(true) => "known", Some(false) => "unknown", None => "not provided",
            };
            let loading_flag = source.get("attributes").and_then(J::as_object)
                .and_then(|v| v.get("ServerLoaded")).and_then(J::as_bool);
            let raw_blob = snapshot.get("properties").is_some_and(|p| p.get("AttributesReplicate").is_some());
            log::info!("join: Workspace attribute snapshot state={} count={} loading_flag={:?} raw_blob={}",
                state, source.get("attributes").and_then(J::as_object).map_or(0, |v| v.len()), loading_flag, raw_blob);
        } else if source.get("attributes_known").and_then(J::as_bool) == Some(true)
            && self.attribute_reports < 24
        {
            self.attribute_reports += 1;
            log::info!("join: attribute snapshot class={} count={}",
                doc.class_of(r).map_or("?", |c| c.as_str()),
                source.get("attributes").and_then(J::as_object).map_or(0, |v| v.len()));
        }
        if source.get("attributes_known").and_then(J::as_bool) != Some(true) { return; }
        let Some(values) = source.get("attributes").and_then(J::as_object) else { return };
        // A valid snapshot may contain a value type this client cannot yet
        // represent. Apply the supported keys rather than losing an unrelated
        // boolean (for example a game state flag). Keep unsupported keys in
        // the incoming set so their last known local value is not mistaken for
        // a server deletion. An invalid/unknown snapshot is still ignored.
        let incoming: FxHashSet<String> = values.keys().cloned().collect();
        let mut converted = Vec::with_capacity(values.len());
        for (name, value) in values {
            match conv.attribute(value) {
                Ok(value) => converted.push((name.clone(), value)),
                Err(_) => {
                    if doc.class_of(r).as_deref() == Some("Workspace") && self.workspace_attribute_reports < 12 {
                        self.workspace_attribute_reports += 1;
                        log::warn!("join: Workspace attribute value unsupported; applying other known attributes");
                    }
                }
            }
        }
        let old = self.server_attributes.remove(&r).unwrap_or_default();
        for name in old.difference(&incoming) {
            Self::write_attribute(doc, r, name, None, stats);
        }
        for (name, value) in converted {
            Self::write_attribute(doc, r, &name, Some(value), stats);
        }
        if !incoming.is_empty() { self.server_attributes.insert(r, incoming); }
    }

    fn attribute_update(&mut self, doc: &mut Document, action: &J, conv: &mut ValueConverter, stats: &mut ApplyStats) {
        let Some(r) = action.get("id").and_then(J::as_str).and_then(|id| self.ids.get(id)).copied() else {
            stats.unknown_ids += 1; return;
        };
        let Some(update) = action.get("attribute_update") else { return };
        let known = update.get("known").and_then(J::as_bool) == Some(true);
        let value_present = update.get("value").is_some();
        let name = update.get("name").and_then(J::as_str);
        if self.attribute_reports < 24 {
            self.attribute_reports += 1;
            log::info!("join: attribute update class={} known={} value_present={} name_len={} gate={}",
                doc.class_of(r).map_or("?", |c| c.as_str()), known, value_present,
                name.map_or(0, |n| n.len()),
                doc.class_of(r).as_deref() == Some("Workspace") && name == Some("ServerLoaded"));
        }
        if update.get("known").and_then(J::as_bool) != Some(true) { return; }
        let Some(name) = update.get("name").and_then(J::as_str).filter(|s| !s.is_empty() && s.len() <= 100) else { return };
        let Some(value) = update.get("value") else { return };
        // This flag is the loading gate in the user-supplied place. Do not log
        // any other attribute names or values from a live game session.
        if doc.class_of(r).as_deref() == Some("Workspace") && name == "ServerLoaded" {
            log::info!("join: Workspace loading flag update bool={:?}", value.as_bool());
        }
        let value = if value.is_null() { None } else {
            let Ok(value) = conv.attribute(value) else { return };
            Some(value)
        };
        if value.is_some() {
            self.server_attributes.entry(r).or_default().insert(name.to_owned());
        } else if let Some(names) = self.server_attributes.get_mut(&r) {
            names.remove(name);
            if names.is_empty() { self.server_attributes.remove(&r); }
        }
        Self::write_attribute(doc, r, name, value, stats);
    }

    fn write_attribute(doc: &mut Document, r: Ref, name: &str, value: Option<Variant>, stats: &mut ApplyStats) {
        use rbx_dom_weak::types::Attributes;
        let key = ustr("Attributes");
        let Some(instance) = doc.dom.get_by_ref_mut(r) else { return };
        let empty = Attributes::new();
        let old = match instance.properties.get(&key) {
            Some(Variant::Attributes(attrs)) => attrs,
            _ => &empty,
        };
        if old.get(name) == value.as_ref() { return; }
        let mut attributes = Attributes::new();
        for (n, v) in old.iter() {
            if n.as_str() != name { attributes.insert(n.clone(), v.clone()); }
        }
        if let Some(value) = value { attributes.insert(name.to_owned(), value); }
        instance.properties.insert(key, Variant::Attributes(attributes));
        doc.mark_prop(r, key);
        stats.properties += 1;
        stats.changes.push(LiveChange::Attribute { instance: r, name: ustr(name) });
    }

    fn remove(&mut self, doc: &mut Document, action: &J, stats: &mut ApplyStats) {
        let Some(id) = action.get("id").and_then(J::as_str) else {
            stats.unknown_ids += 1;
            return;
        };
        let Some(&r) = self.ids.get(id) else {
            stats.unknown_ids += 1;
            return;
        };
        // The subtree goes with it; the id map must not keep the refs of
        // instances that no longer exist, or a later `$ref` binds a dead ref.
        // `descendants` yields `&Instance` (the ref is `referent()`), and a
        // whole map is dropped per batch rather than per instance.
        // `descendants_of` *panics* when the ref is not in the DOM, and this is
        // the one place a live stream can hand it a ref that is not: the server
        // may send a remove for an instance a previous remove in the same batch
        // already destroyed, and a writer that panicked on that took the
        // editor's thread down with it (a phone log, 21:10:21).
        let doomed: Vec<Ref> = match doc.dom.get_by_ref(r) {
            Some(_) => doc.dom.descendants_of(r).map(|i| i.referent()).collect(),
            None => {
                // Gone already: forget the id so a later `$ref` cannot bind it,
                // and count it as the duplicate it is.
                if let Some(id) = self.refs.remove(&r) {
                    self.ids.remove(&id);
                    self.clear_waiting_parent(&id);
                }
                stats.unknown_ids += 1;
                return;
            }
        };
        for d in &doomed {
            if let Some(inst) = doc.dom.get_by_ref(*d) {
                if matches!(inst.class.as_str(), "Player" | "Players" | "Team" | "Teams") {
                    self.teams_dirty = true;
                }
            }
            self.server_attributes.remove(d);
            if !self.retain_removed {
                // Destroyed below: nothing may keep answering to its ref
                // (a streaming session made these maps grow without bound).
                doc.replicated_peer.remove(d);
                doc.forget_replicated_cframe(*d);
                doc.live_template_scripts.remove(d);
            }
            for name in ["Source", "Bytecode", "ScriptBytecode"] {
                doc.live_received_code.remove(&(*d, ustr(name)));
            }
            // Retained stream-outs replay the whole subtree as one parent
            // change. The old destructive path reports each former edge.
            if !self.retain_removed || *d == r {
                if let Some(old) = doc.dom.get_by_ref(*d).map(|i| i.parent()) {
                    stats.changes.push(LiveChange::Removed { child: *d, old });
                }
            }
            if let Some(id) = self.refs.remove(d) {
                self.ids.remove(&id);
                self.clear_waiting_parent(&id);
                self.forget_pending_owner(&id);
            }
        }
        stats.removed += 1;
        // The subtree minus the instance itself, which `destroy` takes with it.
        stats.instances_removed += doomed.len().saturating_sub(1);
        if !doomed.is_empty() && r != doc.dom.root_ref() {
            // Marked before the destruction: a reader that looks the ref up to
            // find out what was there finds nothing once it is gone, so the
            // scene is told first and re-checks the subtree while it can.
            doc.mark_tree(r);
            if self.retain_removed {
                // A normalized remove does not distinguish streaming out from
                // a server Destroy. Do not invent locked-Parent semantics;
                // detach and let the client runtime retire unreachable refs.
                doc.dom.transfer_within(r, Ref::none());
            } else {
                doc.dom.destroy(r);
            }
        }
    }

    fn set_waiting_parent(&mut self, child: String, parent: String) {
        if let Some(old_parent) = self.waiting_for_parent.insert(child.clone(), parent.clone()) {
            if old_parent != parent {
                if let Some(list) = self.waiting_by_parent.get_mut(&old_parent) {
                    list.retain(|c| c != &child);
                    if list.is_empty() {
                        self.waiting_by_parent.remove(&old_parent);
                    }
                }
            }
        }
        let list = self.waiting_by_parent.entry(parent).or_default();
        if !list.iter().any(|c| c == &child) {
            list.push(child);
        }
    }

    fn clear_waiting_parent(&mut self, child: &str) {
        if let Some(old_parent) = self.waiting_for_parent.remove(child) {
            if let Some(list) = self.waiting_by_parent.get_mut(&old_parent) {
                list.retain(|c| c != child);
                if list.is_empty() {
                    self.waiting_by_parent.remove(&old_parent);
                }
            }
        }
    }

    /// `fields.Parent`, when the parent has arrived; else remembered.
    fn reparent(&mut self, doc: &mut Document, id: &str, parent: &str, stats: &mut ApplyStats) {
        let Some(&r) = self.ids.get(id) else {
            stats.unknown_ids += 1;
            return;
        };
        match self.ids.get(parent).copied() {
            // `transfer_within` panics on a parent that is not in the DOM, and
            // on a *destroyed* child — both reachable here, because a re-sent
            // create and a remove can name the same id in one session
            // (dom.rs:313 again). Anything already gone becomes a waiting edge,
            // which is where a parent that has not arrived yet goes too.
            Some(parent_ref)
                if doc.dom.get_by_ref(parent_ref).is_some()
                    && doc.dom.get_by_ref(r).is_some() =>
            {
                // Reject a cycle before mutating the tree, including a pending
                // edge that becomes resolvable after its child has arrived.
                let mut cursor = parent_ref;
                while cursor.is_some() {
                    if cursor == r {
                        self.clear_waiting_parent(id);
                        stats.unknown_ids += 1;
                        return;
                    }
                    cursor = doc.dom.get_by_ref(cursor).map(|i| i.parent()).unwrap_or(Ref::none());
                }
                if r != doc.dom.root_ref() {
                    let old_parent = doc.dom.get_by_ref(r).map(|i| i.parent());
                    if old_parent == Some(parent_ref) {
                        self.clear_waiting_parent(id);
                        return;
                    }
                    doc.dom.transfer_within(r, parent_ref);
                    if let Some(old) = old_parent {
                        stats.changes.push(LiveChange::Reparented {
                            child: r,
                            old,
                            new: parent_ref,
                        });
                    }
                    // A move changes the tree, not a property: the old parent
                    // has lost a child and the new one has gained one.
                    doc.mark_tree(r);
                    stats.parents += 1;
                    self.clear_waiting_parent(id);
                }
            }
            _ => {
                self.set_waiting_parent(id.to_string(), parent.to_string());
            }
        }
    }

    /// A create that named a parent which was not in the world yet, moved now
    /// that it is. Uses `waiting_by_parent` reverse index so only children whose
    /// parent arrived in `new_ids` are visited.
    fn attach_waiting(&mut self, doc: &mut Document, new_ids: &[String], stats: &mut ApplyStats) {
        if self.waiting_for_parent.is_empty() || new_ids.is_empty() {
            return;
        }
        for parent in new_ids {
            let Some(children) = self.waiting_by_parent.remove(parent) else {
                continue;
            };
            for child in children {
                if self.waiting_for_parent.get(&child).map(String::as_str) != Some(parent.as_str()) {
                    continue;
                }
                // reparent removes the edge on success, or re-inserts into
                // waiting_by_parent if the parent ref was destroyed locally.
                self.reparent(doc, &child, parent, stats);
            }
        }
    }

    /// Count a value the converter would not take — unless the property is one
    /// no client can read in the first place.
    ///
    /// `Player.User` (a `User`, `RobloxSecurity`), `Player.GameplayPaused` and
    /// `Player.CharacterRegionId` arrive because the server serialises its own
    /// Player. Their types have no reader on this side and there is nothing to
    /// read: they are not a conversion the client got wrong, and the phone's
    /// report listed two of them among 75 "refused properties" on a world that
    /// was arriving fine. A ledger full of expected refusals is a ledger nobody
    /// reads, which is the one fault worse than a missing entry.
    fn refuse(&mut self, class: &str, property: &str, stats: &mut ApplyStats) {
        if crate::snapshot::not_client_readable(class, property) {
            stats.kept_client_unreadable += 1;
            return;
        }
        stats.refused_values += 1;
        *self
            .refused_properties
            .entry(format!("{class}.{property}"))
            .or_default() += 1;
        *self.refused_class_totals.entry(class.to_string()).or_default() += 1;
    }

    fn remove_pending_ref(&mut self, key: &(String, String)) {
        if let Some(old_target) = self.pending_refs.remove(key) {
            self.dec_pending_ref_owner(&key.0);
            if let Some(waiters) = self.pending_ref_targets.get_mut(&old_target) {
                waiters.retain(|k| k != key);
                if waiters.is_empty() {
                    self.pending_ref_targets.remove(&old_target);
                }
            }
        }
    }

    fn dec_pending_ref_owner(&mut self, owner: &str) {
        if let Some(count) = self.pending_ref_owners.get_mut(owner) {
            if *count <= 1 {
                self.pending_ref_owners.remove(owner);
            } else {
                *count -= 1;
            }
        }
    }

    /// Remove just this owner's pending properties. Scanning the entire map
    /// for every destroyed descendant makes a streamed-out subtree quadratic
    /// when many other instances have unresolved references.
    fn forget_pending_owner(&mut self, owner: &str) {
        if !self.pending_ref_owners.contains_key(owner) {
            return;
        }
        let start = (owner.to_owned(), String::new());
        let keys: Vec<_> = self.pending_refs.range(start..)
            .take_while(|((id, _), _)| id == owner)
            .map(|(key, _)| key.clone()).collect();
        for key in keys {
            self.remove_pending_ref(&key);
        }
    }

    /// Remember a `$ref` whose target has not arrived, keyed by the owner and
    /// the property so a later batch can write it (`bind_pending_refs`).
    fn hold_ref(&mut self, owner: &str, property: &str, target: &str) {
        let key = (owner.to_string(), property.to_string());
        if let Some(old_target) = self.pending_refs.insert(key.clone(), target.to_string()) {
            if old_target != target {
                if let Some(waiters) = self.pending_ref_targets.get_mut(&old_target) {
                    waiters.retain(|k| k != &key);
                    if waiters.is_empty() {
                        self.pending_ref_targets.remove(&old_target);
                    }
                }
            }
        } else {
            *self.pending_ref_owners.entry(owner.to_string()).or_insert(0) += 1;
        }
        let waiters = self.pending_ref_targets.entry(target.to_string()).or_default();
        if !waiters.iter().any(|k| k == &key) {
            waiters.push(key);
        }
    }

    /// Write every held `$ref` whose target arrived in `new_ids`.
    ///
    /// Uses `pending_ref_targets` reverse index so resolving newly arrived
    /// targets is O(newly_created + resolved) instead of O(all_pending_refs).
    fn bind_pending_refs(&mut self, doc: &mut Document, new_ids: &[String], stats: &mut ApplyStats) {
        if self.pending_refs.is_empty() || new_ids.is_empty() {
            return;
        }
        for target in new_ids {
            let Some(waiters) = self.pending_ref_targets.remove(target) else {
                continue;
            };
            let target_ref = self.ids.get(target).copied().filter(|r| doc.dom.get_by_ref(*r).is_some());
            let Some(target_ref) = target_ref else {
                // Target ref is not live in the DOM yet; keep waiters indexed.
                self.pending_ref_targets.insert(target.clone(), waiters);
                continue;
            };
            for key in waiters {
                // Ensure the pending entry still points at this target (not superseded).
                if self.pending_refs.get(&key).map(String::as_str) != Some(target.as_str()) {
                    continue;
                }
                self.pending_refs.remove(&key);
                self.dec_pending_ref_owner(&key.0);
                let (owner, property) = key;
                let Some(&owner_ref) = self.ids.get(&owner) else {
                    continue;
                };
                if doc.dom.get_by_ref(owner_ref).is_some() {
                    if let Some(instance) = doc.dom.get_by_ref_mut(owner_ref) {
                        clear_weld_script_shadow(instance, &property);
                        instance.properties.insert(ustr(&property), Variant::Ref(target_ref));
                    }
                    doc.mark_prop(owner_ref, ustr(&property));
                    stats.changes.push(LiveChange::Property { instance: owner_ref, name: ustr(&property) });
                    let class = doc
                        .dom
                        .get_by_ref(owner_ref)
                        .map(|i| i.class)
                        .unwrap_or_else(|| ustr("Instance"));
                    self.count_written(class.as_str(), &property);
                    stats.properties += 1;
                    self.refs_bound += 1;
                }
            }
        }
    }

    fn convert(
        &mut self,
        property: &str,
        class: &str,
        value: &J,
        conv: &mut ValueConverter,
    ) -> Result<Variant, ConvertError> {
        // **A null ref is a ref to nothing.** `Player.Character` is set to
        // `nil` on death and on respawn (`{"$ref": null}` on the wire), as are a
        // dying tool's `Part1` and a Model's `PrimaryPart` when its part goes:
        // three of the phone's log's refused properties were this, and each one
        // left the property at its default (a player still pointing at the
        // character that no longer exists). `Ref::none()` is what Roblox means by
        // it, and it is a value, not a refusal.
        if value.is_null()
            && ((class == "Player" && property == "PendingRequestedTool")
                || (property == "PhysicsRepRootPart" && is_a(class, "BasePart"))
                || rustudio_core::project_values::descriptor(class, property)
                    .is_some_and(|(_, ty)| ty.ty() == rbx_dom_weak::types::VariantType::Ref))
        {
            return Ok(Variant::Ref(Ref::none()));
        }
        match value.get("$ref") {
            Some(J::Null) => return Ok(Variant::Ref(Ref::none())),
            Some(v) => {
                if let Some(target) = v.as_str() {
                    return Err(ConvertError::Ref(target.to_string()));
                }
            }
            None => {}
        }
        conv.value(property, class, value)
            .map_err(ConvertError::Value)
    }

    /// Events this batch carried, for the engine to dispatch to `LocalScript`s.
    /// Returned as rove's own JSON so the dispatch reads the same shapes as
    /// rove's `WorldStore` does.
    pub fn events<'a>(&self, actions: &'a [J]) -> Vec<&'a J> {
        actions
            .iter()
            .filter(|a| a.get("kind").and_then(J::as_str) == Some("event"))
            .collect()
    }
}

/// Roblox replicates Neutral and TeamColor, while Player.Team is derived and
/// marked NotReplicated. Recompute only after relevant batches, including late
/// Team arrivals and removals. Do not invent membership before those values exist.
fn reconcile_teams(doc: &mut Document, stats: &mut ApplyStats) {
    use rbx_dom_weak::types::BrickColor;
    let root = doc.dom.root_ref();
    let Some(players) = doc.find_child(root, "Players") else { return };
    let children = |r| doc.dom.get_by_ref(r).map(|i| i.children().to_vec()).unwrap_or_default();
    let players = children(players);
    let teams = doc.find_child(root, "Teams").map(children).unwrap_or_default();
    let color = |r| match doc.prop(r, "TeamColor") {
        Some(Variant::BrickColor(c)) => Some(c),
        Some(Variant::Int32(n)) => BrickColor::from_number(n as u16),
        _ => Some(BrickColor::White),
    };
    let updates: Vec<_> = players.into_iter().filter(|p| doc.class_of(*p).is_some_and(|c| c == "Player"))
        .filter_map(|player| {
            // Roblox's wire omits default property values: Player.Neutral defaults
            // to true and TeamColor defaults to BrickColor::White (1).
            let neutral = match doc.prop(player, "Neutral") {
                Some(Variant::Bool(v)) => v,
                _ => true,
            };
            let wanted = if neutral { Ref::none() } else {
                let player_color = color(player)?;
                teams.iter().copied().find(|t| doc.class_of(*t).is_some_and(|c| c == "Team")
                    && color(*t) == Some(player_color)).unwrap_or(Ref::none())
            };
            let old = match doc.prop(player, "Team") { Some(Variant::Ref(r)) => r, _ => Ref::none() };
            (old != wanted).then_some((player, old, wanted))
        }).collect();
    for (player, old, new) in updates {
        doc.set_prop_live(player, ustr("Team"), Variant::Ref(new));
        stats.changes.push(LiveChange::Property { instance: player, name: ustr("Team") });
        stats.changes.push(LiveChange::TeamMembership { player, old, new });
    }
}

fn decode_replicated_collision_group(v: &Variant) -> Option<String> {
    match v {
        Variant::BinaryString(b) => rustudio_core::collision_groups::decode_collision_group_replicate(b.as_ref()),
        Variant::String(s) => rustudio_core::collision_groups::decode_collision_group_replicate(s.as_bytes()),
        _ => None,
    }
}

impl Default for Live {
    fn default() -> Self {
        Live::new()
    }
}

enum ConvertError {
    /// The value points at another instance (`$ref`).
    Ref(String),
    /// The converter refused it; the property keeps its default.
    Value(String),
}

/// A parent in any of rove's spellings: a string, `{"$ref": id}`, or `null`.
fn parent_id(v: &J) -> Option<String> {
    match v {
        J::String(s) => Some(s.clone()),
        J::Object(o) => o.get("$ref").and_then(J::as_str).map(str::to_string),
        _ => None,
    }
}

/// A name from a received value, including rove's non-UTF8 byte form.
pub(crate) fn name_of(v: &J) -> Option<String> {
    match v {
        J::String(s) => Some(s.clone()),
        J::Object(o) if o.len() == 1 => {
            if let Some(s) = o.get("$string").or_else(|| o.get("$shared_string")).and_then(J::as_str) {
                return Some(s.to_string());
            }
            let hex = o.get("$bytes_hex")?.as_str()?;
            if hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let bytes: Vec<u8> = hex.as_bytes().chunks_exact(2).map(|pair| {
                (pair[0] as char).to_digit(16).unwrap() as u8 * 16
                    + (pair[1] as char).to_digit(16).unwrap() as u8
            }).collect();
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        _ => None,
    }
}

/// Ids in the world that no longer answer to a live `Ref`: the check a
/// disconnect uses to decide whether the map can be dropped.
pub fn stale_ids(world_ids: &std::collections::HashSet<String>, live: &Live) -> usize {
    world_ids.iter().filter(|id| live.referent(id).is_none()).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::types::Vector3;

    #[test]
    fn live_create_names_default_mesh_and_preserves_explicit_and_renamed_values() {
        use serde_json::json;
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[
            json!({"kind":"create","id":"ws","node":{"class_name":"Workspace","properties":{}}}),
            json!({"kind":"create","id":"vfx","node":{"class_name":"Folder","parent":"ws","properties":{"Name":"VFX"}}}),
            json!({"kind":"create","id":"ring","node":{"class_name":"Part","parent":"vfx","name":"ring","properties":{}}}),
            json!({"kind":"create","id":"mesh","node":{"class_name":"SpecialMesh","parent":"ring","properties":{}}}),
            json!({"kind":"create","id":"empty","node":{"class_name":"SpecialMesh","parent":"ring","name":"","properties":{}}}),
            json!({"kind":"create","id":"custom","node":{"class_name":"SpecialMesh","parent":"ring","properties":{"Name":"Custom"}}}),
        ], &mut conv);
        let ws = doc.workspace().unwrap();
        let vfx = doc.find_named(ws, "VFX").unwrap();
        let ring = doc.find_named(vfx, "ring").unwrap();
        let mesh = live.referent("mesh").unwrap();
        assert_eq!(doc.find_named(ring, "Mesh"), Some(mesh));
        assert_eq!(doc.dom.get_by_ref(live.referent("empty").unwrap()).unwrap().name, "");
        assert_eq!(doc.find_named(ring, "Custom"), live.referent("custom"));
        live.apply(&mut doc, &[json!({"kind":"set","id":"mesh","fields":{"Name":"Renamed"}})], &mut conv);
        assert_eq!(doc.find_named(ring, "Mesh"), None);
        assert_eq!(doc.find_named(ring, "Renamed"), Some(mesh));
        live.apply(&mut doc, &[json!({"kind":"set","id":"mesh","fields":{"Name":{"$bytes_hex":"4d657368"}}})], &mut conv);
        assert_eq!(doc.find_named(ring, "Mesh"), Some(mesh));
    }

    #[test]
    fn workspace_server_loaded_attribute_survives_singleton_binding_and_updates() {
        let mut doc = Document::new_place();
        let workspace = doc.workspace().unwrap();
        let mut live = Live::new();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[serde_json::json!({"kind":"create","id":"ws","node":{
            "id":"ws","class_name":"Workspace","parent":null,"properties":{},
            "attributes_known":true,"attributes":{"ServerLoaded":true}}})], &mut conv);
        assert_eq!(live.referent("ws"), Some(workspace));
        let get = |doc: &Document| match doc.prop(workspace, "Attributes") {
            Some(Variant::Attributes(a)) => a.get("ServerLoaded").cloned(),
            _ => None,
        };
        assert_eq!(get(&doc), Some(Variant::Bool(true)));
        live.apply(&mut doc, &[serde_json::json!({"kind":"attribute","id":"ws",
            "attribute_update":{"name":"ServerLoaded","known":true,"value":false}})], &mut conv);
        assert_eq!(get(&doc), Some(Variant::Bool(false)));
        live.apply(&mut doc, &[serde_json::json!({"kind":"attribute","id":"ws",
            "attribute_update":{"name":"ServerLoaded","known":true,"value":true}})], &mut conv);
        assert_eq!(get(&doc), Some(Variant::Bool(true)));
    }

    #[test]
    fn raw_attribute_blob_property_is_skipped_and_never_stored() {
        use rbx_dom_weak::ustr;
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        // One attribute's worth of wire bytes: name "a" (text "hey"). The raw
        // wire shape has neither `attributes_known` on the node nor
        // `attribute_snapshot` on the set — what a no-normalizer fallback
        // produces. The session converts it (`inject_raw_attribute_blobs`);
        // Live's contract is to never store the raw key as a property.
        let blob = serde_json::json!({"$bytes_hex":"0100000001000000610203000000686579"});
        live.apply(&mut doc, &[serde_json::json!({"kind":"create","id":"1:1","node":{
            "id":"1:1","class_name":"Folder","parent":null,
            "properties":{"AttributesReplicate":blob.clone()}}})], &mut conv);
        let r = live.referent("1:1").expect("the folder");
        assert!(doc.dom.get_by_ref(r).unwrap().properties.get(&ustr("AttributesReplicate")).is_none(),
            "the raw wire blob must not become a script-visible property");
        assert!(live.server_attributes.get(&r).is_none(),
            "without the session's conversion Live holds no decoded map for this node");
        live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1",
            "fields":{"AttributesReplicate":blob}})], &mut conv);
        assert!(doc.dom.get_by_ref(r).unwrap().properties.get(&ustr("AttributesReplicate")).is_none(),
            "the set path skips the raw key too — no property, no refuse-noise");
        assert!(live.server_attributes.get(&r).is_none());
    }

    #[test]
    fn repeated_create_applies_authoritative_attribute_snapshot_without_duplicate() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let create = |attrs: serde_json::Value| serde_json::json!({"kind":"create","id":"ws","node":{
            "id":"ws","class_name":"Workspace","parent":null,"properties":{},
            "attributes_known":true,"attributes":attrs}});
        live.apply(&mut doc, &[create(serde_json::json!({}))], &mut conv);
        let workspace = live.referent("ws").unwrap();
        let stats = live.apply(&mut doc, &[create(serde_json::json!({"Ready":true}))], &mut conv);
        assert_eq!(live.referent("ws"), Some(workspace));
        assert_eq!(stats.duplicate_creates, 1);
        let Some(Variant::Attributes(attrs)) = doc.prop(workspace, "Attributes") else { panic!("attributes missing") };
        assert_eq!(attrs.get("Ready"), Some(&Variant::Bool(true)));
        assert!(stats.changes.iter().any(|c| matches!(c, LiveChange::Attribute { instance, name } if *instance == workspace && name.as_str() == "Ready")));
        // A different class may not overwrite the existing instance's state.
        live.apply(&mut doc, &[serde_json::json!({"kind":"create","id":"ws","node":{
            "id":"ws","class_name":"Folder","attributes_known":true,"attributes":{"Ready":false}}})], &mut conv);
        let Some(Variant::Attributes(attrs)) = doc.prop(workspace, "Attributes") else { panic!("attributes missing") };
        assert_eq!(attrs.get("Ready"), Some(&Variant::Bool(true)));
    }

    #[test]
    fn received_attributes_apply_without_erasing_client_local_values() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let create = serde_json::json!({"kind":"create","id":"1:1","node":{
            "id":"1:1","class_name":"Folder","parent":null,"properties":{},
            "attributes_known":true,"attributes":{"phase":1,"tint":{"$color3":[1,0,0]}}}});
        live.apply(&mut doc, &[create], &mut conv);
        let r = live.referent("1:1").unwrap();
        let attrs = |doc: &Document| match doc.prop(r, "Attributes") {
            Some(Variant::Attributes(a)) => a,
            _ => panic!("missing attributes"),
        };
        assert_eq!(attrs(&doc).get("phase"), Some(&Variant::Float64(1.0)));
        let mut local = attrs(&doc);
        local.insert("local".to_string(), Variant::Bool(true));
        doc.dom.get_by_ref_mut(r).unwrap().properties.insert(ustr("Attributes"), Variant::Attributes(local));
        let stats = live.apply(&mut doc, &[serde_json::json!({"kind":"attribute","id":"1:1",
            "attribute_update":{"name":"phase","known":true,"value":2}})], &mut conv);
        assert!(stats.changes.contains(&LiveChange::Attribute { instance:r, name:ustr("phase") }));
        assert_eq!(attrs(&doc).get("phase"), Some(&Variant::Float64(2.0)));
        live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1","fields":{},
            "attribute_snapshot":{"attributes_known":false,"attributes":{}}})], &mut conv);
        assert_eq!(attrs(&doc).get("phase"), Some(&Variant::Float64(2.0)));
        live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1","fields":{},
            "attribute_snapshot":{"attributes_known":true,"attributes":{"phase":3}}})], &mut conv);
        assert_eq!(attrs(&doc).get("phase"), Some(&Variant::Float64(3.0)));
        assert!(attrs(&doc).get("tint").is_none());
        assert_eq!(attrs(&doc).get("local"), Some(&Variant::Bool(true)));
        live.apply(&mut doc, &[serde_json::json!({"kind":"attribute","id":"1:1",
            "attribute_update":{"name":"phase","known":true,"value":null}})], &mut conv);
        assert!(attrs(&doc).get("phase").is_none());
    }

    #[test]
    fn received_pending_requested_tool_clears_on_isr_null() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[serde_json::json!({"kind":"create","id":"1:1","node":{
            "class_name":"Player","parent":null,"properties":{}}}),
            serde_json::json!({"kind":"create","id":"1:2","node":{
            "class_name":"Tool","parent":null,"properties":{}}})], &mut conv);
        let player = live.referent("1:1").unwrap();
        let tool = live.referent("1:2").unwrap();
        let set = live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1",
            "fields":{"PendingRequestedTool":{"$ref":"1:2"}}})], &mut conv);
        assert_eq!(set.refused_values, 0);
        assert_eq!(doc.prop(player, "PendingRequestedTool"), Some(Variant::Ref(tool)));
        let clear = live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1",
            "fields":{"PendingRequestedTool":null}})], &mut conv);
        assert_eq!(clear.refused_values, 0);
        assert_eq!(doc.prop(player, "PendingRequestedTool"), Some(Variant::Ref(Ref::none())));
    }

    #[test]
    fn received_gui_button_listener_counts_are_preserved() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let stats = live.apply(&mut doc, &[serde_json::json!({"kind":"create","id":"1:1","node":{
            "id":"1:1","class_name":"TextButton","parent":null,
            "properties":{"MouseButton1ClickConnectionCount":1,"MouseButton1DownConnectionCount":2}}})], &mut conv);
        let button = live.referent("1:1").unwrap();
        assert_eq!(stats.refused_values, 0);
        assert_eq!(doc.prop(button, "MouseButton1ClickConnectionCount"), Some(Variant::Int32(1)));
        assert_eq!(doc.prop(button, "MouseButton1DownConnectionCount"), Some(Variant::Int32(2)));
        live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1",
            "fields":{"MouseButton1ClickConnectionCount":0}})], &mut conv);
        assert_eq!(doc.prop(button, "MouseButton1ClickConnectionCount"), Some(Variant::Int32(0)));
        assert!(conv.value("MouseButton1ClickConnectionCount", "TextButton", &serde_json::json!(1.5)).is_err());
    }

    #[test]
    fn snapshot_world_keeps_received_attributes_and_reconciles_later_updates() {
        let snapshot = crate::snapshot::parse(&serde_json::json!({"version":1,"sequence":0,"nodes":[
            {"id":"1:1","class_name":"Folder","parent":null,"properties":{},
             "attributes_known":true,"attributes":{"active":false,"remove":1,"unknown":{"$new_type":4}}},
            {"id":"1:2","class_name":"Folder","parent":null,"properties":{},
             "attributes_known":false,"attributes":{"not_trusted":true}}
        ]}).to_string()).unwrap();
        let built = crate::world::build(snapshot, "Snapshot attributes".into()).unwrap();
        let mut live = Live::from_world(&built.world);
        let mut doc = built.world.doc;
        let r = live.referent("1:1").unwrap();
        let other = live.referent("1:2").unwrap();
        let attrs = |doc: &Document| match doc.prop(r, "Attributes") {
            Some(Variant::Attributes(a)) => a,
            _ => panic!("missing received attributes"),
        };
        assert_eq!(attrs(&doc).get("active"), Some(&Variant::Bool(false)));
        assert_eq!(attrs(&doc).get("remove"), Some(&Variant::Float64(1.0)));
        assert!(matches!(doc.prop(other, "Attributes"), None | Some(Variant::Attributes(_))));
        if let Some(Variant::Attributes(a)) = doc.prop(other, "Attributes") {
            assert!(a.get("not_trusted").is_none());
        }
        let mut local = attrs(&doc);
        local.insert("local".to_owned(), Variant::Bool(true));
        doc.dom.get_by_ref_mut(r).unwrap().properties.insert(ustr("Attributes"), Variant::Attributes(local));
        let mut conv = ValueConverter::default();
        let stats = live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1","fields":{},
            "attribute_snapshot":{"attributes_known":true,"attributes":{"active":true}}})], &mut conv);
        let updated = attrs(&doc);
        assert_eq!(updated.get("active"), Some(&Variant::Bool(true)));
        assert!(updated.get("remove").is_none());
        assert_eq!(updated.get("local"), Some(&Variant::Bool(true)));
        assert!(stats.changes.contains(&LiveChange::Attribute { instance:r, name:ustr("active") }));
    }

    #[test]
    fn supported_snapshot_attributes_survive_an_unsupported_neighbor() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[serde_json::json!({"kind":"create","id":"1:1","node":{
            "id":"1:1","class_name":"Folder","parent":null,"properties":{},
            "attributes_known":true,"attributes":{"flag":false,"other":"old","gone":1}}})], &mut conv);
        let r = live.referent("1:1").unwrap();
        live.apply(&mut doc, &[serde_json::json!({"kind":"set","id":"1:1","fields":{},
            "attribute_snapshot":{"attributes_known":true,"attributes":{
                "flag":true,"other":{"$unsupported_type":42},
                "pose":{"$cframe":{"position":[1,2,3],"rotation":[1,0,0,0,1,0,0,0,1]}}
            }}})], &mut conv);
        let attrs = match doc.prop(r, "Attributes") {
            Some(Variant::Attributes(a)) => a,
            _ => panic!("missing attributes"),
        };
        assert_eq!(attrs.get("flag"), Some(&Variant::Bool(true)));
        assert_eq!(attrs.get("other"), Some(&Variant::String("old".into())));
        assert!(attrs.get("gone").is_none());
        assert!(matches!(attrs.get("pose"), Some(Variant::CFrame(_))));
    }

    fn empty_world() -> (Document, Live) {
        let snapshot = crate::snapshot::parse(
            r#"{"version":1,"sequence":0,"job_id":"live","services":{},"class_parents":{},"defaults":{},"default_origins":{},"nodes":[]}"#,
        )
        .expect("an empty snapshot parses");
        let built = crate::world::build(snapshot, "Live".into()).expect("an empty world builds");
        let live = Live::from_world(&built.world);
        (built.world.doc, live)
    }

    fn action(v: J) -> J {
        v
    }

    /// Narrow synthetic microbenchmark: unresolved-reference scans only, not
    /// a device join or a comparison with Roblox's engine.
    #[test]
    #[ignore]
    fn benchmark_unresolved_refs_single_actions_vs_chunks() {
        fn run(chunk: usize) -> (std::time::Duration, usize) {
            let (mut doc, mut live) = empty_world();
            let root = doc.dom.root_ref();
            live.ids.insert("owner".to_owned(), root);
            for i in 0..2_000 { live.hold_ref("owner", &format!("field{i}"), "not-yet-arrived"); }
            let actions: Vec<_> = (0..2_048).map(|_| serde_json::json!({"kind":"benchmark-noop"})).collect();
            let mut conv = ValueConverter::default();
            let start = std::time::Instant::now();
            for part in actions.chunks(chunk) { std::hint::black_box(live.apply(&mut doc, part, &mut conv)); }
            (start.elapsed(), live.pending_refs.len())
        }
        let (one, pending_one) = run(1);
        let (chunk, pending_chunk) = run(64);
        assert_eq!((pending_one, pending_chunk), (2_000, 2_000));
        println!("unresolved refs synthetic, 2048 actions and 2000 pending: one={one:?}, chunk64={chunk:?}");
    }

    #[test]
    fn local_player_containers_bind_without_duplicates_and_keep_local_children() {
        use serde_json::json;
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[
            action(json!({"kind":"create","id":"1:1","node":{"id":"1:1","class_name":"Players","parent":null,"properties":{}}})),
            action(json!({"kind":"create","id":"1:2","node":{"id":"1:2","class_name":"Player","parent":"1:1","properties":{"Name":"Me"}}})),
            action(json!({"kind":"create","id":"1:5","node":{"id":"1:5","class_name":"Player","parent":"1:1","properties":{"Name":"Other"}}})),
        ], &mut conv);
        let me = live.referent("1:2").unwrap();
        let other = live.referent("1:5").unwrap();
        // The local join setup / a loading LocalScript made PlayerGui and a
        // local ScreenGui before the server's PlayerGui arrived.
        let own_gui = doc.dom.insert(me, rbx_dom_weak::InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
        let local_screen = doc.dom.insert(own_gui, rbx_dom_weak::InstanceBuilder::new("ScreenGui").with_name("Loading"));
        let own_pack = doc.dom.insert(me, rbx_dom_weak::InstanceBuilder::new("Backpack").with_name("Backpack"));

        let stats = live.apply(&mut doc, &[
            action(json!({"kind":"create","id":"1:3","node":{"id":"1:3","class_name":"PlayerGui","parent":"1:2","properties":{"ResetOnSpawn":false}}})),
            action(json!({"kind":"create","id":"1:4","node":{"id":"1:4","class_name":"ScreenGui","parent":"1:3","properties":{"Name":"Hud"}}})),
            action(json!({"kind":"create","id":"1:7","node":{"id":"1:7","class_name":"Backpack","parent":"1:2","properties":{}}})),
            action(json!({"kind":"create","id":"1:8","node":{"id":"1:8","class_name":"Tool","parent":"1:7","properties":{"Name":"Sword"}}})),
            action(json!({"kind":"create","id":"1:6","node":{"id":"1:6","class_name":"PlayerGui","parent":"1:5","properties":{}}})),
        ], &mut conv);

        assert_eq!(live.referent("1:3"), Some(own_gui), "server PlayerGui binds the client's unmapped one");
        assert_eq!(live.referent("1:7"), Some(own_pack));
        let guis: Vec<_> = doc.dom.get_by_ref(me).unwrap().children().iter().copied()
            .filter(|&c| doc.class_of(c).as_deref() == Some("PlayerGui")).collect();
        assert_eq!(guis, vec![own_gui], "no sibling duplicate PlayerGui under the local Player");
        assert!(doc.dom.get_by_ref(own_gui).unwrap().children().contains(&local_screen), "local GUI children survive the bind");
        let hud = live.referent("1:4").unwrap();
        assert_eq!(doc.dom.get_by_ref(hud).unwrap().parent(), own_gui);
        let sword = live.referent("1:8").unwrap();
        assert_eq!(doc.dom.get_by_ref(sword).unwrap().parent(), own_pack);
        assert_eq!(doc.prop(own_gui, "ResetOnSpawn"), Some(Variant::Bool(false)));
        assert!(stats.changes.contains(&LiveChange::Property { instance: own_gui, name: ustr("ResetOnSpawn") }));
        let other_gui = live.referent("1:6").unwrap();
        assert_ne!(other_gui, own_gui, "another Player's PlayerGui is never merged into ours");
        assert_eq!(doc.dom.get_by_ref(other_gui).unwrap().parent(), other);
    }

    #[test]
    fn bound_service_create_emits_property_changes_for_changed_initial_values() {
        use serde_json::json;
        let (mut doc, mut live) = empty_world();
        // As a place / Play document has (world::build alone makes no services).
        doc.ensure_services();
        let mut conv = ValueConverter::default();
        let ws = doc.workspace().unwrap();
        let stats = live.apply(&mut doc, &[action(json!({"kind":"create","id":"2:1","node":{
            "id":"2:1","class_name":"Workspace","parent":null,"properties":{"StreamingEnabled":true}}}))], &mut conv);
        assert_eq!(live.referent("2:1"), Some(ws));
        assert_eq!(doc.prop(ws, "StreamingEnabled"), Some(Variant::Bool(true)));
        assert!(
            stats.changes.contains(&LiveChange::Property { instance: ws, name: ustr("StreamingEnabled") }),
            "changed initial value on a bound service notifies: {:?}", stats.changes,
        );
    }

    #[test]
    fn replicated_team_color_and_neutral_resolve_late_team_membership() {
        use serde_json::json;
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let create = |id: &str, class: &str, parent: Option<&str>, props: J| json!({
            "kind":"create", "id":id, "node":{"class_name":class,"name":class,"parent":parent,"properties":props}
        });
        live.apply(&mut doc, &[
            create("players", "Players", None, json!({})),
            create("teams", "Teams", None, json!({})),
            create("p", "Player", Some("players"), json!({"Neutral":false,"TeamColor":{"$brickcolor":21}})),
        ], &mut conv);
        let p = live.referent("p").unwrap();
        assert!(!matches!(doc.prop(p, "Team"), Some(Variant::Ref(r)) if r.is_some()));
        let stats = live.apply(&mut doc, &[create("red", "Team", Some("teams"), json!({"TeamColor":{"$brickcolor":21}}))], &mut conv);
        let red = live.referent("red").unwrap();
        assert_eq!(doc.prop(p, "Team"), Some(Variant::Ref(red)));
        assert!(stats.changes.contains(&LiveChange::TeamMembership { player:p, old:Ref::none(), new:red }));
        let stats = live.apply(&mut doc, &[json!({"kind":"set", "id":"p", "fields":{"Neutral":true}})], &mut conv);
        assert_eq!(doc.prop(p, "Team"), Some(Variant::Ref(Ref::none())));
        assert!(stats.changes.contains(&LiveChange::TeamMembership { player:p, old:red, new:Ref::none() }));
        live.apply(&mut doc, &[json!({"kind":"set", "id":"p", "fields":{"Neutral":false}})], &mut conv);
        assert_eq!(doc.prop(p, "Team"), Some(Variant::Ref(red)));
        live.apply(&mut doc, &[json!({"kind":"remove", "id":"red"})], &mut conv);
        assert_eq!(doc.prop(p, "Team"), Some(Variant::Ref(Ref::none())));
    }

    #[test]
    fn late_script_code_is_preserved_and_notified() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[serde_json::json!({
            "kind":"create", "id":"3:1", "node": {"id":"3:1", "class_name":"LocalScript", "parent":null, "properties":{}}
        })], &mut conv);
        let script = live.referent("3:1").unwrap();
        let stats = live.apply(&mut doc, &[serde_json::json!({
            "kind":"set", "id":"3:1", "fields":{"Source":{"$bytes_hex":"000102ff"}}
        })], &mut conv);
        assert!(stats.changes.contains(&LiveChange::ScriptCode { script }));
        assert_eq!(doc.prop(script, "Source"), Some(Variant::BinaryString(
            rbx_dom_weak::types::BinaryString::from(vec![0, 1, 2, 255]))));
        assert_eq!(doc.live_received_code.get(&(script, ustr("Source"))), doc.prop(script, "Source").as_ref());
        let stats = live.apply(&mut doc, &[serde_json::json!({
            "kind":"set", "id":"3:1", "fields":{"ScriptBytecode":"abc"}
        })], &mut conv);
        assert!(stats.changes.contains(&LiveChange::ScriptCode { script }));
        assert_eq!(doc.prop(script, "ScriptBytecode"), Some(Variant::String("abc".into())));
    }

    #[test]
    fn a_create_makes_an_instance_under_its_parent() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let actions = vec![
            action(serde_json::json!({
                "sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Part", "parent": null,
                         "properties": {"Name": "Floor", "Size": {"$vector3": [4, 1, 2]}}}
            })),
        ];
        let stats = live.apply(&mut doc, &actions, &mut conv);
        assert_eq!(stats.created, 1);
        assert_eq!(stats.properties, 1, "Size (Name sets the instance's name)");
        assert_eq!(live.len(), 1);
        let r = live.referent("3:1").expect("the id maps to a Ref");
        let instance = doc.dom.get_by_ref(r).expect("it exists");
        assert_eq!(instance.name.as_str(), "Floor");
        assert_eq!(instance.class.as_str(), "Part");
        assert_eq!(
            instance.properties.get(&ustr("Size")),
            Some(&Variant::Vector3(rbx_dom_weak::types::Vector3::new(4.0, 1.0, 2.0)))
        );
    }

    #[test]
    fn a_service_create_binds_to_the_service_the_document_already_has() {
        // The phone's report: a joined world of 9,200 instances where the
        // server's 62 included our Player, and `LocalPlayer` was never bound.
        // The cause was here — `Players` already exists (every place document
        // makes `ALWAYS_SERVICES`), so the server's create for it became a
        // *second* `Players`, and the reader searching for the service by class
        // found the empty one the document had made.
        let (mut doc, mut live) = empty_world();
        let root = doc.dom.root_ref();
        // A document that came from a place file or from Play's copy of one —
        // not from `world::build`, which makes no services at all.
        doc.ensure_services();
        let existing = doc.find_child(root, "Players").expect("a Players service");
        let before = doc
            .dom
            .get_by_ref(root)
            .map(|i| i.children().len())
            .unwrap_or(0);
        let mut conv = ValueConverter::default();
        let actions = vec![action(serde_json::json!({
            "sequence": 1, "kind": "create", "id": "7:9",
            "node": {"id": "7:9", "class_name": "Players", "parent": null,
                     "properties": {"Name": "Players"}}
        }))];
        let stats = live.apply(&mut doc, &actions, &mut conv);

        assert_eq!(stats.services_bound, 1, "the service create is a bind");
        assert_eq!(stats.created, 0, "and not a second instance");
        assert_eq!(
            live.referent("7:9"),
            Some(existing),
            "the server's id names the service the client reads"
        );
        assert_eq!(
            doc.dom.get_by_ref(root).map(|i| i.children().len()),
            Some(before),
            "no duplicate was inserted at the root"
        );
        // And a *set* naming the server's id lands on that service, which is
        // what makes the binding worth anything.
        let sets = vec![action(serde_json::json!({
            "sequence": 2, "kind": "set", "id": "7:9",
            "fields": {"RespawnTime": 5.0}
        }))];
        live.apply(&mut doc, &sets, &mut conv);
        assert!(
            doc.dom
                .get_by_ref(existing)
                .is_some_and(|i| i.properties.contains_key(&ustr("RespawnTime"))),
            "the set reached the service, not a copy of it"
        );
    }

    #[test]
    fn singleton_creates_keep_initial_properties_and_reuse_workspace_terrain() {
        let (mut doc, mut live) = empty_world();
        doc.ensure_services();
        let workspace = doc.workspace().unwrap();
        let terrain = doc.find_child(workspace, "Terrain").unwrap();
        let before = doc.dom.get_by_ref(workspace).unwrap().children().len();
        let mut conv = ValueConverter::default();
        let actions = vec![
            action(serde_json::json!({"kind":"create", "id":"7:1", "node":{
                "class_name":"Workspace", "parent":null,
                "properties":{"Gravity":100.0, "CurrentCamera":{"$ref":"7:3"}}}})),
            action(serde_json::json!({"kind":"create", "id":"7:2", "node":{
                "class_name":"Terrain", "parent":"7:1", "properties":{"NetworkOwnerV3":1}}})),
            action(serde_json::json!({"kind":"create", "id":"7:3", "node":{
                "class_name":"Camera", "parent":"7:1", "properties":{}}})),
        ];
        let stats = live.apply(&mut doc, &actions, &mut conv);
        assert_eq!(live.referent("7:1"), Some(workspace));
        assert_eq!(live.referent("7:2"), Some(terrain));
        assert_eq!(stats.services_bound, 2);
        assert_eq!(doc.prop(workspace, "Gravity"), Some(Variant::Float32(100.0)));
        assert_eq!(doc.prop(workspace, "CurrentCamera"), Some(Variant::Ref(live.referent("7:3").unwrap())));
        assert_eq!(doc.prop(terrain, "NetworkOwnerV3"), Some(Variant::Int64(1)));
        assert_eq!(doc.dom.get_by_ref(workspace).unwrap().children().len(), before + 1);
        assert!(!stats.changes.iter().any(|change| matches!(change,
            LiveChange::Created { child, .. } if *child == workspace || *child == terrain)));
    }

    #[test]
    fn removal_forgets_only_pending_refs_owned_by_the_removed_subtree() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[
            action(serde_json::json!({"kind":"create","id":"a","node":{"class_name":"Model","parent":null,"properties":{}}})),
            action(serde_json::json!({"kind":"create","id":"a:child","node":{"class_name":"Part","parent":"a","properties":{}}})),
            action(serde_json::json!({"kind":"create","id":"aa","node":{"class_name":"Part","parent":null,"properties":{}}})),
        ], &mut conv);
        live.hold_ref("a", "Alpha", "missing");
        live.hold_ref("a", "Zulu", "missing");
        live.hold_ref("a:child", "Property", "missing");
        live.hold_ref("aa", "Property", "missing");
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"remove","id":"a"}))], &mut conv);
        assert_eq!(live.refs_pending(), 1);
        assert_eq!(live.pending_refs.get(&("aa".to_owned(), "Property".to_owned())).map(String::as_str), Some("missing"));
    }

    #[test]
    fn a_child_created_before_its_parent_moves_when_the_parent_arrives() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        // The child's create is journaled first and names a parent the world
        // does not have yet.
        let first = vec![action(serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:2",
            "node": {"id": "3:2", "class_name": "Part", "parent": "3:1",
                     "properties": {"Name": "Child"}}
        }))];
        let stats = live.apply(&mut doc, &first, &mut conv);
        assert_eq!(stats.created, 1);
        assert_eq!(live.waiting(), 1, "it is waiting for 3:1");
        let child = live.referent("3:2").unwrap();
        assert_eq!(
            doc.dom.get_by_ref(child).unwrap().parent(),
            doc.dom.root_ref(),
            "an orphan waits at the root, as the snapshot build does"
        );

        // The parent arrives.
        let second = vec![action(serde_json::json!({
            "sequence": 2, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Model", "parent": null,
                     "properties": {"Name": "Model"}}
        }))];
        let stats = live.apply(&mut doc, &second, &mut conv);
        assert_eq!(stats.parents, 1, "the waiting child was moved");
        assert_eq!(live.waiting(), 0);
        let parent = live.referent("3:1").unwrap();
        assert_eq!(doc.dom.get_by_ref(child).unwrap().parent(), parent);
    }

    #[test]
    fn a_set_writes_the_properties_it_names_and_adopts_a_parent() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let creates = vec![
            action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Part", "properties": {"Name": "Floor"}}})),
            action(serde_json::json!({"sequence": 2, "kind": "create", "id": "3:2",
                "node": {"id": "3:2", "class_name": "Model", "properties": {"Name": "Model"}}})),
        ];
        live.apply(&mut doc, &creates, &mut conv);

        let sets = vec![action(serde_json::json!({
            "sequence": 3, "kind": "set", "id": "3:1",
            "fields": {"Anchored": true, "Parent": "3:2"}
        }))];
        let stats = live.apply(&mut doc, &sets, &mut conv);
        assert_eq!(stats.sets, 1);
        assert_eq!(stats.parents, 1);
        assert_eq!(stats.properties, 1, "Anchored; Parent is an edge, not a value");
        let r = live.referent("3:1").unwrap();
        assert_eq!(
            doc.dom.get_by_ref(r).unwrap().properties.get(&ustr("Anchored")),
            Some(&Variant::Bool(true))
        );
        assert_eq!(
            doc.dom.get_by_ref(r).unwrap().parent(),
            live.referent("3:2").unwrap()
        );
    }

    #[test]
    fn a_ref_field_binds_when_its_target_has_arrived_and_is_held_otherwise() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Model", "properties": {"Name": "M"}}}))],
            &mut conv,
        );
        // Target absent: **held**, not counted as an unknown id and not written
        // as a ref into nowhere. This is the case that used to drop a
        // `Player.Character` and every `Model.PrimaryPart` whose part was
        // created by a later action, and the report from the phone listed 101
        // of them. `bind_pending_refs` writes it when the target arrives.
        let stats = live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 2, "kind": "set", "id": "3:1",
                "fields": {"PrimaryPart": {"$ref": "3:9"}}}))],
            &mut conv,
        );
        assert_eq!(stats.unknown_ids, 0, "a late target is not an unknown id");
        assert_eq!(live.refs_pending(), 1, "it is waiting for 3:9");
        let model = live.referent("3:1").expect("the model");
        // The property is `Ref::none()` while it waits: the DOM's own "unset",
        // so nothing follows it into an instance that does not exist yet.
        assert_eq!(
            doc.prop(model, "PrimaryPart"),
            Some(Variant::Ref(Ref::none())),
            "held as an unset reference, not a ref into nowhere"
        );
        // And when the target arrives, the same batch writes it.
        let stats = live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 3, "kind": "create", "id": "3:9",
                "node": {"id": "3:9", "class_name": "Part", "parent": "3:1",
                         "properties": {"Name": "Base"}}}))],
            &mut conv,
        );
        assert_eq!(live.refs_pending(), 0, "settled");
        assert_eq!(live.refs_bound(), 1);
        assert!(stats.properties >= 1, "the held property was written: {stats:?}");
        let part = live.referent("3:9").expect("the part");
        assert_eq!(doc.prop(model, "PrimaryPart"), Some(Variant::Ref(part)));
    }

    #[test]
    fn pending_reference_survives_unrelated_sets_and_binds_on_create() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"create", "id":"3:1",
            "node":{"id":"3:1", "class_name":"Model", "properties":{"Name":"M"}}}))], &mut conv);
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"set", "id":"3:1",
            "fields":{"PrimaryPart":{"$ref":"3:9"}}}))], &mut conv);
        for n in 0..32 {
            live.apply(&mut doc, &[action(serde_json::json!({"kind":"set", "id":"3:1",
                "fields":{"Name":format!("M{n}")}}))], &mut conv);
        }
        assert_eq!(live.refs_pending(), 1);
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"create", "id":"3:9",
            "node":{"id":"3:9", "class_name":"Part", "parent":"3:1", "properties":{}}}))], &mut conv);
        let model = live.referent("3:1").unwrap();
        let target = live.referent("3:9").unwrap();
        assert_eq!(doc.prop(model, "PrimaryPart"), Some(Variant::Ref(target)));
        assert_eq!(live.refs_pending(), 0);
    }

    #[test]
    fn a_remove_destroys_the_subtree_and_forgets_its_ids() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[
                action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                    "node": {"id": "3:1", "class_name": "Model", "properties": {}}})),
                action(serde_json::json!({"sequence": 2, "kind": "create", "id": "3:2",
                    "node": {"id": "3:2", "class_name": "Part", "parent": "3:1", "properties": {}}})),
            ],
            &mut conv,
        );
        let stats = live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 3, "kind": "remove", "id": "3:1"}))],
            &mut conv,
        );
        assert_eq!(stats.removed, 1);
        assert_eq!(stats.instances_removed, 1, "the child went with the model");
        assert!(live.referent("3:1").is_none());
        assert!(live.referent("3:2").is_none(), "no dead refs stay in the map");
        assert_eq!(live.len(), 0);
    }

    #[test]
    fn runtime_removal_detaches_subtree_and_forgets_wire_ids() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.retain_removed_for_runtime(true);
        live.apply(&mut doc, &[
            action(serde_json::json!({"kind":"create", "id":"3:1", "node":{
                "id":"3:1", "class_name":"Model", "name":"Gone", "properties":{}}})),
            action(serde_json::json!({"kind":"create", "id":"3:2", "node":{
                "id":"3:2", "class_name":"Part", "parent":"3:1", "properties":{}}})),
        ], &mut conv);
        let root = live.referent("3:1").unwrap();
        let child = live.referent("3:2").unwrap();
        let old = doc.dom.get_by_ref(root).unwrap().parent();
        let stats = live.apply(&mut doc, &[action(serde_json::json!({"kind":"remove", "id":"3:1"}))], &mut conv);
        assert_eq!(live.referent("3:1"), None);
        assert_eq!(live.referent("3:2"), None);
        assert!(doc.exists(root) && doc.exists(child));
        assert_eq!(doc.dom.get_by_ref(root).unwrap().parent(), Ref::none());
        assert_eq!(doc.dom.get_by_ref(child).unwrap().parent(), root);
        assert_eq!(stats.changes, vec![LiveChange::Removed { child: root, old }]);
    }

    /// A remove for an instance a previous remove already destroyed must be
    /// counted, not fatal.
    ///
    /// `descendants_of` **panics** when the ref is not in the DOM, and a live
    /// stream can hand one a dead ref: the server may remove a subtree and then
    /// name a child of it, or send the same remove twice around a region
    /// rebuild. On a phone this took the editor's thread down at 21:10:21,
    /// seconds after the world had been arriving perfectly.
    #[test]
    fn a_remove_for_something_already_gone_does_not_panic() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[
                action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                    "node": {"id": "3:1", "class_name": "Model", "properties": {}}})),
                action(serde_json::json!({"sequence": 2, "kind": "create", "id": "3:2",
                    "node": {"id": "3:2", "class_name": "Part", "parent": "3:1",
                             "properties": {}}})),
            ],
            &mut conv,
        );
        let first = live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 3, "kind": "remove", "id": "3:1"}))],
            &mut conv,
        );
        assert_eq!(first.removed, 1);
        assert_eq!(first.unknown_ids, 0);
        // The child is gone with its parent, and the server names it anyway.
        let stats = live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 4, "kind": "remove", "id": "3:2"}))],
            &mut conv,
        );
        assert_eq!(stats.removed, 0, "there was nothing left to remove");
        assert_eq!(stats.unknown_ids, 1, "and it is counted, not ignored");
        assert_eq!(live.len(), 0, "the id map holds no dead refs");
    }

    /// A `set` on a part's `CFrame` reaches the document, and is recorded.
    ///
    /// This is the positive half of the missing-parts question. `refused` being
    /// zero said the converter accepted every property, but nothing checked that
    /// an accepted value was *written* — and a report listing only refusals
    /// could not tell "properties are replicating" from "the world arrived and
    /// stopped". A character that stands still is the second.
    #[test]
    fn a_set_writes_the_property_and_is_counted_by_class() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Part",
                         "properties": {"Name": "Floor"}}}))],
            &mut conv,
        );
        let r = live.referent("3:1").expect("the part is in the world");
        let before = doc.prop(r, "CFrame");
        // Built in two statements so the nested tags do not become a thicket of
        // braces that a reader has to count.
        let cframe = serde_json::json!({
            "$cframe": {
                "position": [0.0, 10.0, 0.0],
                "rotation": [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            }
        });
        let set = action(serde_json::json!({
            "sequence": 2,
            "kind": "set",
            "id": "3:1",
            "fields": { "CFrame": cframe },
        }));
        let stats = live.apply(&mut doc, &[set], &mut conv);
        assert_eq!(stats.properties, 1, "one property written: {stats:?}");
        assert_eq!(stats.refused_values, 0);
        let after = doc.prop(r, "CFrame");
        assert_ne!(
            format!("{before:?}"),
            format!("{after:?}"),
            "the CFrame in the document changed"
        );
        let written = live.written_properties();
        assert!(
            written.iter().any(|(name, count)| name == "Part.CFrame" && *count == 1),
            "the write is attributed to Part.CFrame: {written:?}"
        );
    }

    #[test]
    fn property_counts_still_accumulate_and_sort_by_frequency() {
        let (_, mut live) = empty_world();
        live.count_written("Part", "CFrame");
        live.count_written("MeshPart", "CFrame");
        live.count_written("Part", "CFrame");
        live.count_written("Part", "Velocity");
        assert_eq!(live.written_properties(), vec![
            ("Part.CFrame".to_owned(), 2),
            ("MeshPart.CFrame".to_owned(), 1),
            ("Part.Velocity".to_owned(), 1),
        ]);
    }

    /// A create whose `CFrame` is the *compact* wire form — a basis selector,
    /// not nine floats — converts instead of being refused.
    ///
    /// This is the phone's `Part.CFrame ×57`: rove's type-27 payload is
    /// `{"position": …, "rotation_id": n}`, and only the nine-float shape was
    /// read. A world of parts at a default CFrame is a world that draws as void.
    #[test]
    fn a_selector_cframe_in_a_create_is_written_not_refused() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let cframe = serde_json::json!({
            "$cframe": {"position": [12.0, 3.0, -4.0], "rotation_id": 2}
        });
        let create = action(serde_json::json!({
            "sequence": 1,
            "kind": "create",
            "id": "3:1",
            "node": {"id": "3:1", "class_name": "Part",
                     "properties": {"Name": "Floor", "CFrame": cframe}},
        }));
        let stats = live.apply(&mut doc, &[create], &mut conv);
        assert_eq!(stats.refused_values, 0, "no refusal: {stats:?}");
        assert!(live.refused_properties().is_empty(), "{:?}", live.refused_properties());
        let r = live.referent("3:1").expect("the part is in the world");
        match doc.prop(r, "CFrame") {
            Some(Variant::CFrame(cf)) => {
                assert!((cf.position.x - 12.0).abs() < 1e-6, "{:?}", cf.position);
                assert!((cf.position.y - 3.0).abs() < 1e-6);
                assert!((cf.position.z + 4.0).abs() < 1e-6);
            }
            other => panic!("the part has the CFrame: {other:?}"),
        }
    }

    #[test]
    fn newer_reference_and_null_supersede_late_pending_target() {
        for replacement in [serde_json::json!({"$ref":"3:3"}), serde_json::Value::Null] {
            let (mut doc, mut live) = empty_world();
            let mut conv = ValueConverter::default();
            let create = |id: &str, class: &str| action(serde_json::json!({
                "kind":"create", "id":id, "node":{"id":id,"class_name":class,"properties":{}}
            }));
            live.apply(&mut doc, &[create("3:1", "Model"), create("3:3", "Part")], &mut conv);
            live.apply(&mut doc, &[action(serde_json::json!({"kind":"set","id":"3:1","fields":{"PrimaryPart":{"$ref":"3:2"}}}))], &mut conv);
            assert_eq!(live.refs_pending(), 1);
            live.apply(&mut doc, &[action(serde_json::json!({"kind":"set","id":"3:1","fields":{"PrimaryPart":replacement.clone()}}))], &mut conv);
            assert_eq!(live.refs_pending(), 0);
            live.apply(&mut doc, &[create("3:2", "Part")], &mut conv);
            let expected = if replacement.is_null() { Ref::none() } else { live.referent("3:3").unwrap() };
            assert_eq!(doc.prop(live.referent("3:1").unwrap(), "PrimaryPart"), Some(Variant::Ref(expected)));
        }
    }

    #[test]
    fn parent_null_detaches_cancels_waiting_and_can_reattach() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let create = |id: &str, parent: serde_json::Value| action(serde_json::json!({
            "kind":"create", "id":id, "node":{"id":id,"class_name":"Folder","parent":parent,"properties":{}}
        }));
        let set_parent = |parent: serde_json::Value| action(serde_json::json!({"kind":"set","id":"3:1","fields":{"Parent":parent}}));
        live.apply(&mut doc, &[create("3:1", serde_json::json!("3:2"))], &mut conv);
        live.apply(&mut doc, &[set_parent(serde_json::Value::Null), create("3:2", serde_json::Value::Null)], &mut conv);
        let child = live.referent("3:1").unwrap();
        let parent = live.referent("3:2").unwrap();
        assert!(doc.dom.get_by_ref(child).unwrap().parent().is_none());
        live.apply(&mut doc, &[set_parent(serde_json::json!({"$ref":"3:2"}))], &mut conv);
        assert_eq!(doc.dom.get_by_ref(child).unwrap().parent(), parent);
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"set","id":"3:2","fields":{"Parent":{"$ref":"3:1"}}}))], &mut conv);
        assert_ne!(doc.dom.get_by_ref(parent).unwrap().parent(), child);
    }

    #[test]
    fn humanoid_health_transitions_capture_intermediate_values() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"create","id":"3:1","node":{"id":"3:1","class_name":"Humanoid","properties":{"Health":100}}}))], &mut conv);
        let humanoid = live.referent("3:1").unwrap();
        let stats = live.apply(&mut doc, &[
            action(serde_json::json!({"kind":"set","id":"3:1","fields":{"Health":50}})),
            action(serde_json::json!({"kind":"set","id":"3:1","fields":{"Health":0}})),
        ], &mut conv);
        let transitions: Vec<_> = stats.changes.iter().filter_map(|change| match change {
            LiveChange::Health { instance, old_bits, new_bits } if *instance == humanoid => Some((f32::from_bits(*old_bits), f32::from_bits(*new_bits))),
            _ => None,
        }).collect();
        assert_eq!(transitions, vec![(100.0, 50.0), (50.0, 0.0)]);
    }

    #[test]
    fn property_notifications_exclude_physics_and_include_late_refs() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[action(serde_json::json!({"kind":"create","id":"3:1","node":{"id":"3:1","class_name":"Model","properties":{}}}))], &mut conv);
        let model = live.referent("3:1").unwrap();
        let stats = live.apply(&mut doc, &[action(serde_json::json!({"kind":"set","id":"3:1","_physics_fields":["WorldPivot"],"fields":{"Name":"New","PrimaryPart":{"$ref":"3:2"}}}))], &mut conv);
        assert!(stats.changes.contains(&LiveChange::Property { instance:model, name:ustr("Name") }));
        let stats = live.apply(&mut doc, &[action(serde_json::json!({"kind":"create","id":"3:2","node":{"id":"3:2","class_name":"Part","properties":{}}}))], &mut conv);
        assert!(stats.changes.contains(&LiveChange::Property { instance:model, name:ustr("PrimaryPart") }));
        let part = live.referent("3:2").unwrap();
        let stats = live.apply(&mut doc, &[action(serde_json::json!({"kind":"set","id":"3:2","_physics_fields":["Anchored"],"fields":{"Anchored":true}}))], &mut conv);
        assert!(!stats.changes.contains(&LiveChange::Property { instance:part, name:ustr("Anchored") }));
    }

    /// A `Model.PrimaryPart` naming a part created later in the same batch is
    /// held and then written — the shape that left every model in the phone's
    /// join without a PrimaryPart.
    #[test]
    fn a_ref_to_a_later_create_is_bound_when_the_target_arrives() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let model = serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Model",
                     "properties": {"Name": "Kit", "PrimaryPart": {"$ref": "3:2"}}},
        });
        let part = serde_json::json!({
            "sequence": 2, "kind": "create", "id": "3:2",
            "node": {"id": "3:2", "class_name": "Part", "parent": "3:1",
                     "properties": {"Name": "Base"}},
        });
        let stats = live.apply(
            &mut doc,
            &[action(model), action(part)],
            &mut conv,
        );
        assert_eq!(stats.refused_values, 0, "{stats:?}");
        assert!(live.refused_properties().is_empty(), "{:?}", live.refused_properties());
        let model = live.referent("3:1").expect("the model");
        let part = live.referent("3:2").expect("the part");
        match doc.prop(model, "PrimaryPart") {
            Some(Variant::Ref(target)) => assert_eq!(target, part, "PrimaryPart bound"),
            other => panic!("PrimaryPart is a ref to the part: {other:?}"),
        }
        assert_eq!(live.refs_pending(), 0, "nothing is left waiting");
    }

    /// **A create from the server is stamped with the peer that sent it**, which
    /// is what `Document::owner` reads to decide what a local solver may
    /// integrate: a replicated part is somebody else's until a
    /// `NetworkOwnerV3` hands its assembly over.
    #[test]
    fn a_replicated_create_is_stamped_with_the_server_peer() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let part = serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Part", "parent": null,
                     "properties": {"Name": "Floor", "Anchored": true}},
        });
        let stats = live.apply(&mut doc, &[action(part)], &mut conv);
        assert_eq!(stats.created, 1, "{stats:?}");
        let r = live.referent("3:1").expect("the part");
        assert_eq!(
            doc.replicated_peer.get(&r).copied(),
            Some(SERVER_PEER),
            "the part came from the server"
        );
        // And a document like this has an owner: `None` means "an edit place,
        // simulate everything".
        assert!(doc.owner().is_some(), "a replicated world has an owner");
    }

    /// **`NetworkOwnerV3` is read, not refused** — it is the one property that
    /// decides whose solver moves a part, and it is not in `api-dump.json` at
    /// all (`BasePart.NetworkOwnerV3 ×2` in the phone's refusal list).
    #[test]
    fn network_ownership_is_decoded_and_says_whose_part_it_is() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        // Our own scope, as `self.core.scope()` reports it.
        doc.self_peer = Some(0x2a);
        let owned = serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Part", "parent": null,
                     "properties": {"Name": "Chassis", "Anchored": false,
                                    "NetworkOwnerV3": 42}},
        });
        let server = serde_json::json!({
            "sequence": 2, "kind": "create", "id": "3:2",
            "node": {"id": "3:2", "class_name": "Part", "parent": null,
                     "properties": {"Name": "MapPart", "Anchored": false,
                                    "NetworkOwnerV3": 1}},
        });
        let nil = serde_json::json!({
            "sequence": 3, "kind": "create", "id": "3:3",
            "node": {"id": "3:3", "class_name": "Part", "parent": null,
                     "properties": {"Name": "Kept", "Anchored": false,
                                    "NetworkOwnerV3": null}},
        });
        let stats = live.apply(&mut doc, &[owned, server, nil], &mut conv);
        assert_eq!(stats.refused_values, 0, "no refusal: {stats:?}");
        assert!(
            live.refused_properties().is_empty(),
            "{:?}",
            live.refused_properties()
        );
        let owner = doc.owner().expect("a replicated world has an owner");
        let mine = live.referent("3:1").expect("ours");
        let theirs = live.referent("3:2").expect("the server's");
        let kept = live.referent("3:3").expect("nil is a value, not a refusal");
        assert!(owner.owns(&doc, mine, mine), "42 is our scope: ours to move");
        assert!(!owner.owns(&doc, theirs, theirs), "1 is the server's: only drawn");
        assert!(!owner.owns(&doc, kept, kept), "nil is the server's too");
        assert_eq!(doc.prop(kept, "NetworkOwnerV3"), Some(Variant::Int64(-1)));
        // A part this client's own scripts made is nobody's but ours, whatever
        // any `NetworkOwnerV3` says — nothing will replicate its pose.
        let made = doc.dom.insert(doc.dom.root_ref(), InstanceBuilder::new("Part"));
        assert!(owner.owns(&doc, made, made), "locally made: ours");
    }

    /// A snapshot-built world is the server's, instance for instance: without
    /// that stamp a join that started from a snapshot would read every part as
    /// this client's own (`Document::owner` says `None` for a document with no
    /// replicated instance at all) and simulate the whole map.
    #[test]
    fn a_snapshot_world_is_stamped_as_the_servers() {
        let snapshot = crate::snapshot::parse(
            r#"{"version":1,"sequence":0,"job_id":"live","services":{},
                "class_parents":{},"defaults":{},"default_origins":{},
                "nodes":[{"id":"3:1","class_name":"Part","parent":null,
                          "properties":{"Name":"MapPart"}}]}"#,
        )
        .expect("parses");
        let built = crate::world::build(snapshot, "Live".into()).expect("builds");
        // (the `ids` map in hand first: `doc` moves out of `world` below)
        let part = built.world.ids["3:1"];
        let doc = built.world.doc;
        assert_eq!(doc.replicated_peer.get(&part), Some(&SERVER_PEER));
        let owner = doc.owner().expect("a server's world");
        assert!(
            !owner.owns(&doc, part, part),
            "the server's part is not this client's to simulate"
        );
    }

    /// The three property types the phone's report counted as refused, each in
    /// rove's live spelling: `Vector3Value.Value` tagged, a part's
    /// `CustomPhysicalProperties` as the array `CurrentPhysicalProperties`
    /// carries, and a label's `FontFace` with numeric weight and style.
    #[test]
    fn the_refused_types_convert_in_the_live_spelling() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let creates = vec![
            action(serde_json::json!({
                "sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Vector3Value", "parent": null,
                         "properties": {"Name": "Size", "Value": {"$vector3": [1.0, 2.0, 3.0]}}},
            })),
            action(serde_json::json!({
                "sequence": 2, "kind": "create", "id": "3:2",
                "node": {"id": "3:2", "class_name": "Part", "parent": null,
                         "properties": {"Name": "Heavy", "Anchored": true,
                                        "CustomPhysicalProperties": [3.0, 0.1, 0.2, 1.0, 1.0]}},
            })),
            action(serde_json::json!({
                "sequence": 3, "kind": "create", "id": "3:3",
                "node": {"id": "3:3", "class_name": "TextLabel", "parent": null,
                         "properties": {"Name": "Label",
                                        "FontFace": {"family": "rbxasset://fonts/families/SourceSansPro.json",
                                                     "weight": 700, "style": 1}}},
            })),
        ];
        let stats = live.apply(&mut doc, &creates, &mut conv);
        assert_eq!(stats.refused_values, 0, "no refusal: {stats:?}");
        assert!(
            live.refused_properties().is_empty(),
            "{:?}",
            live.refused_properties()
        );
        let value = live.referent("3:1").expect("the value object");
        assert_eq!(
            doc.prop(value, "Value"),
            Some(Variant::Vector3(Vector3::new(1.0, 2.0, 3.0)))
        );
        let heavy = live.referent("3:2").expect("the part");
        match doc.prop(heavy, "CustomPhysicalProperties") {
            Some(Variant::PhysicalProperties(rbx_dom_weak::types::PhysicalProperties::Custom(c))) => {
                assert!((c.density() - 3.0).abs() < 1e-6, "{c:?}");
                assert!((c.friction() - 0.1).abs() < 1e-6, "{c:?}");
            }
            other => panic!("the part has its custom physics: {other:?}"),
        }
        let label = live.referent("3:3").expect("the label");
        match doc.prop(label, "FontFace") {
            Some(Variant::Font(f)) => assert_eq!(f.family, "rbxasset://fonts/families/SourceSansPro.json"),
            other => panic!("the label has its font: {other:?}"),
        }
    }

    /// A `$ref` whose target never arrives stays held (and is reported as
    /// pending), not flung into the refusal list.
    #[test]
    fn a_ref_with_no_target_yet_is_held_not_refused() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let set = serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:9",
            "node": {"id": "3:9", "class_name": "Player",
                     "properties": {"Name": "me", "Character": {"$ref": "3:10"}}},
        });
        let stats = live.apply(&mut doc, &[action(set)], &mut conv);
        assert_eq!(stats.refused_values, 0, "{stats:?}");
        assert!(live.refused_properties().is_empty(), "{:?}", live.refused_properties());
        assert_eq!(live.refs_pending(), 1, "held until the character arrives");
    }

    /// A create naming a parent that is in the id map but *not* in the DOM must
    /// not panic (dom.rs:313, the phone's crash report): it goes to the root and
    /// waits, as a parent that has not arrived does.
    #[test]
    fn a_create_under_a_removed_parent_does_not_panic() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Model", "properties": {}}}))],
            &mut conv,
        );
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 2, "kind": "remove", "id": "3:1"}))],
            &mut conv,
        );
        // Re-created and removed again: the id map and the DOM disagree for a
        // moment, which is what a re-sent pair of packets does.
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 3, "kind": "create", "id": "3:5",
                "node": {"id": "3:5", "class_name": "Part", "parent": "3:1",
                         "properties": {}}}))],
            &mut conv,
        );
        assert!(live.referent("3:5").is_some(), "the part is still made");
        assert_eq!(live.waiting(), 1, "and it waits for the parent to come back");
    }

    #[test]
    fn stale_parent_mapping_keeps_waiting_child_until_parent_is_recreated() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let parent = action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Model", "properties": {}}}));
        live.apply(&mut doc, &[parent.clone()], &mut conv);
        let old = live.referent("3:1").unwrap();
        doc.dom.destroy(old);
        let child = action(serde_json::json!({"sequence": 2, "kind": "create", "id": "3:2",
            "node": {"id": "3:2", "class_name": "Part", "parent": "3:1", "properties": {}}}));
        live.apply(&mut doc, &[child], &mut conv);
        assert_eq!(live.waiting(), 1);
        let child_ref = live.referent("3:2").unwrap();
        live.apply(&mut doc, &[parent], &mut conv);
        let restored = live.referent("3:1").unwrap();
        assert_ne!(restored, old);
        assert_eq!(live.waiting(), 0);
        assert_eq!(doc.dom.get_by_ref(child_ref).unwrap().parent(), restored);
    }

    #[test]
    fn a_repeat_create_is_not_a_second_instance() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let create = action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Part", "properties": {}}}));
        live.apply(&mut doc, &[create.clone()], &mut conv);
        let stats = live.apply(&mut doc, &[create], &mut conv);
        assert_eq!(stats.duplicate_creates, 1);
        assert_eq!(stats.created, 0);
        assert_eq!(live.len(), 1);
    }

    #[test]
    fn the_id_map_still_means_this_document_after_the_session_starts() {
        // The check a join makes when it enters the world it has been building:
        // every `Ref` the editor's half holds has to be an instance in *this*
        // document. A map that names another document's refs (a Play that
        // swapped the document, a document swapped back) writes every later
        // delta into nothing — the world arrives once and then stands still.
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Part", "properties": {"Name": "Floor"}}}))],
            &mut conv,
        );
        assert_eq!(live.len(), 1);
        assert!(live.matches(&doc), "the id means an instance of this document");

        // Another document, made the way a Play session makes one: new refs,
        // nothing of the live world in it.
        let other = Document::empty();
        assert!(!live.matches(&other), "the same ref means nothing in another document");
        assert!(other.dom.get_by_ref(live.referent("3:1").unwrap()).is_none());
    }

    /// A live world keeps no edit history, and a destroyed instance leaves
    /// nothing behind in the document's per-ref maps.
    #[test]
    fn a_live_world_keeps_no_history_and_forgets_destroyed_refs() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Part", "properties": {}}}))],
            &mut conv,
        );
        assert!(doc.is_live_replica());
        let r = live.referent("3:1").unwrap();
        assert!(!doc.records_change(r));
        assert!(doc.replicated_peer.contains_key(&r));
        live.apply(&mut doc, &[action(serde_json::json!({"sequence": 2, "kind": "remove", "id": "3:1"}))], &mut conv);
        assert!(!doc.replicated_peer.contains_key(&r));
        assert!(doc.history_refs().is_empty());
    }

    #[test]
    fn a_set_for_an_unknown_id_is_counted_not_applied() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let stats = live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 1, "kind": "set", "id": "9:9",
                "fields": {"Anchored": true}}))],
            &mut conv,
        );
        assert_eq!(stats.unknown_ids, 1);
        assert_eq!(stats.properties, 0);
    }

    #[test]
    fn live_weld_constraint_defaults_and_wire_overrides() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(
            &mut doc,
            &[
                action(serde_json::json!({"sequence": 1, "kind": "create", "id": "3:1",
                    "node": {"id": "3:1", "class_name": "Part", "properties": {}}})),
                action(serde_json::json!({"sequence": 2, "kind": "create", "id": "3:2",
                    "node": {"id": "3:2", "class_name": "Part", "properties": {}}})),
                action(serde_json::json!({"sequence": 3, "kind": "create", "id": "3:3",
                    "node": {"id": "3:3", "class_name": "Part", "properties": {}}})),
                // Server omits State (= 3 default) and CFrame0 (= Identity default)
                // for an active identity weld, sending only Part0Internal/Part1Internal.
                action(serde_json::json!({"sequence": 4, "kind": "create", "id": "3:4",
                    "node": {"id": "3:4", "class_name": "WeldConstraint", "properties": {
                        "Part0Internal": {"$ref": "3:1"},
                        "Part1Internal": {"$ref": "3:2"},
                    }}})),
            ],
            &mut conv,
        );
        let p1 = live.referent("3:1").unwrap();
        let p2 = live.referent("3:2").unwrap();
        let p3 = live.referent("3:3").unwrap();
        let w = live.referent("3:4").unwrap();
        assert_eq!(rustudio_core::body::joint_parts(&doc, w), Some((p1, p2)));
        assert!(rustudio_core::body::joint_enabled(&doc, w));
        let off = rustudio_core::body::weld_offset(&doc, w).expect("active identity wire weld holds Identity");
        assert!(off.pos.length() < 1e-6);
        assert_eq!(off.to_cframe(), rbx_dom_weak::types::CFrame::identity());

        // Simulate a LocalScript writing script-facing Part1 / Enabled, then
        // a server wire update overriding Part1Internal / State.
        {
            let inst = doc.dom.get_by_ref_mut(w).unwrap();
            inst.properties.insert(ustr("Part1"), Variant::Ref(p3));
            inst.properties.insert(ustr("Enabled"), Variant::Bool(true));
        }
        live.apply(
            &mut doc,
            &[action(serde_json::json!({"sequence": 5, "kind": "set", "id": "3:4",
                "fields": {"Part1Internal": {"$ref": "3:2"}, "State": 2}}))],
            &mut conv,
        );
        assert_eq!(rustudio_core::body::joint_parts(&doc, w), Some((p1, p2)));
        assert!(!rustudio_core::body::joint_enabled(&doc, w));
        assert!(doc.dom.get_by_ref(w).unwrap().properties.get(&ustr("Part1")).is_none());
        assert!(doc.dom.get_by_ref(w).unwrap().properties.get(&ustr("Enabled")).is_none());
    }

    #[test]
    fn register_and_unregister_local_replicated_guid() {
        let (mut doc, mut live) = empty_world();
        let root = doc.dom.root_ref();
        let r1 = doc.dom.insert(root, InstanceBuilder::new("Weld").with_name("RightGrip"));
        let r2 = doc.dom.insert(root, InstanceBuilder::new("Weld").with_name("RightGrip"));

        assert_eq!(live.register_local_replicated(0, r1), None);
        let id1 = live.register_local_replicated(7, r1).expect("allocates first scoped GUID");
        assert_eq!(id1, "7:1");
        assert_eq!(live.register_local_replicated(7, r1).as_deref(), Some("7:1"));
        let id2 = live.register_local_replicated(7, r2).expect("allocates second scoped GUID");
        assert_eq!(id2, "7:2");
        assert_eq!(live.id_of(r1), Some("7:1"));
        assert_eq!(live.referent("7:1"), Some(r1));
        assert!(!doc.replicated_peer.contains_key(&r1), "client-created GUID is not server-owned");

        assert_eq!(live.unregister_local_replicated(r1).as_deref(), Some("7:1"));
        assert_eq!(live.id_of(r1), None);
        assert_eq!(live.referent("7:1"), None);
        assert_eq!(live.unregister_local_replicated(r1), None);
    }

    #[test]
    fn collision_groups_and_replicate_property_apply_without_refusal() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let mut table = vec![1u8, 2u8];
        for (id, mask, name) in [
            (0u8, u32::MAX, "Default"),
            (5u8, u32::MAX & !(1 << 5), "Players"),
        ] {
            table.push(id);
            table.push(4);
            table.extend_from_slice(&mask.to_le_bytes());
            table.push(name.len() as u8);
            table.extend_from_slice(name.as_bytes());
        }
        let table_hex: String = table.iter().map(|b| format!("{b:02x}")).collect();
        let rep_hex: String = b"\x01Players".iter().map(|b| format!("{b:02x}")).collect();

        let actions = [
            action(serde_json::json!({
                "sequence": 1, "kind": "create", "id": "ws:1",
                "node": {
                    "id": "ws:1", "class_name": "Workspace",
                    "properties": {
                        "CollisionGroupData": { "$bytes_hex": table_hex },
                        "CollisionGroups": "Default^0^-1\\Players^5^-33"
                    }
                }
            })),
            action(serde_json::json!({
                "sequence": 2, "kind": "create", "id": "p:1",
                "node": {
                    "id": "p:1", "class_name": "Part", "parent": "ws:1",
                    "properties": {
                        "CollisionGroupReplicate": { "$bytes_hex": rep_hex }
                    }
                }
            })),
        ];
        let stats = live.apply(&mut doc, &actions, &mut conv);
        assert_eq!(stats.refused_values, 0, "collision group properties must not be refused");
        let part = live.referent("p:1").unwrap();
        assert_eq!(doc.prop(part, "CollisionGroup"), Some(Variant::String("Players".into())));

        let mut cg = rustudio_core::collision_groups::CollisionGroups::default();
        assert!(cg.sync_from_document(&doc));
        assert!(!cg.collidable("Players", "Players"));
        assert!(cg.collidable("Players", "Default"));

        let reset = [action(serde_json::json!({
            "sequence": 3, "kind": "set", "id": "p:1",
            "fields": { "CollisionGroupReplicate": { "$bytes_hex": "00" } }
        }))];
        let stats2 = live.apply(&mut doc, &reset, &mut conv);
        assert_eq!(stats2.refused_values, 0);
        assert_eq!(doc.prop(part, "CollisionGroup"), Some(Variant::String("Default".into())));
    }

    #[test]
    fn duplicate_same_class_create_applies_properties_and_white_default_team_matches() {
        use serde_json::json;
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let create = |id: &str, class: &str, parent: Option<&str>, props: J| json!({
            "kind":"create", "id":id, "node":{"class_name":class,"name":class,"parent":parent,"properties":props}
        });
        // Create placeholder Player and White Team whose TeamColor is omitted (wire default = BrickColor::White).
        live.apply(&mut doc, &[
            create("players", "Players", None, json!({})),
            create("teams", "Teams", None, json!({})),
            create("white_team", "Team", Some("teams"), json!({})),
            create("p", "Player", Some("players"), json!({})),
        ], &mut conv);
        let p = live.referent("p").unwrap();
        let white_team = live.referent("white_team").unwrap();
        // Neutral omitted -> defaults to true -> no team yet.
        assert!(!matches!(doc.prop(p, "Team"), Some(Variant::Ref(r)) if r.is_some()));

        // Duplicate same-class create delivers Neutral=false (TeamColor still omitted -> White).
        let stats = live.apply(&mut doc, &[
            create("p", "Player", Some("players"), json!({"Neutral": false})),
        ], &mut conv);
        assert_eq!(stats.duplicate_creates, 1);
        assert_eq!(doc.prop(p, "Team"), Some(Variant::Ref(white_team)));
    }

    /// Regression test: a `create` arriving in a later batch with `$ref`
    /// properties pointing at targets created in an earlier batch (such as
    /// `Motor6D`, `AccessoryWeld`, `RightGrip`, or respawn rig joints) must
    /// resolve those references immediately instead of stranding them in
    /// `pending_refs` as `Ref::none()`.
    #[test]
    fn create_resolves_refs_to_targets_from_earlier_batches() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let torso = action(serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Part", "properties": {"Name": "Torso"}},
        }));
        let head = action(serde_json::json!({
            "sequence": 2, "kind": "create", "id": "3:2",
            "node": {"id": "3:2", "class_name": "Part", "properties": {"Name": "Head"}},
        }));
        live.apply(&mut doc, &[torso, head], &mut conv);
        let torso_ref = live.referent("3:1").unwrap();
        let head_ref = live.referent("3:2").unwrap();

        // Separate batch creates Motor6D referencing parts from Batch 1.
        let neck = action(serde_json::json!({
            "sequence": 3, "kind": "create", "id": "3:3",
            "node": {
                "id": "3:3", "class_name": "Motor6D", "parent": "3:1",
                "properties": {
                    "Name": "Neck",
                    "Part0": {"$ref": "3:1"},
                    "Part1": {"$ref": "3:2"},
                }
            },
        }));
        live.apply(&mut doc, &[neck], &mut conv);
        let neck_ref = live.referent("3:3").unwrap();
        assert_eq!(doc.prop(neck_ref, "Part0"), Some(Variant::Ref(torso_ref)));
        assert_eq!(doc.prop(neck_ref, "Part1"), Some(Variant::Ref(head_ref)));
        assert_eq!(live.refs_pending(), 0);
        assert!(live.refs_bound() >= 2);
    }

    /// Regression test: a duplicate same-class `create` delivering a `$ref` to
    /// an earlier-batch target must resolve it, clear any stale pending ref,
    /// and emit `LiveChange::Property`.
    #[test]
    fn duplicate_create_resolves_ref_to_earlier_batch_target() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        live.apply(&mut doc, &[
            action(serde_json::json!({
                "sequence": 1, "kind": "create", "id": "3:1",
                "node": {"id": "3:1", "class_name": "Part", "properties": {"Name": "Handle"}},
            })),
            action(serde_json::json!({
                "sequence": 2, "kind": "create", "id": "3:2",
                "node": {
                    "id": "3:2", "class_name": "Weld",
                    "properties": {"Name": "RightGrip", "Part0": {"$ref": "3:99"}}
                },
            })),
        ], &mut conv);
        assert_eq!(live.refs_pending(), 1);
        let handle_ref = live.referent("3:1").unwrap();
        let weld_ref = live.referent("3:2").unwrap();

        let stats = live.apply(&mut doc, &[action(serde_json::json!({
            "sequence": 3, "kind": "create", "id": "3:2",
            "node": {
                "id": "3:2", "class_name": "Weld",
                "properties": {"Name": "RightGrip", "Part0": {"$ref": "3:1"}}
            },
        }))], &mut conv);
        assert_eq!(stats.duplicate_creates, 1);
        assert_eq!(doc.prop(weld_ref, "Part0"), Some(Variant::Ref(handle_ref)));
        assert_eq!(live.refs_pending(), 0);
        assert!(stats.changes.contains(&LiveChange::Property {
            instance: weld_ref,
            name: ustr("Part0"),
        }));
    }

    /// Regression test: if `attach_waiting` attempts to reparent a child to a
    /// parent that was created and removed in the same batch, the child must
    /// remain indexed in `waiting_by_parent` so a later recreate attaches it.
    #[test]
    fn waiting_child_survives_same_batch_parent_create_and_remove() {
        let (mut doc, mut live) = empty_world();
        let mut conv = ValueConverter::default();
        let child = action(serde_json::json!({
            "sequence": 1, "kind": "create", "id": "3:2",
            "node": {"id": "3:2", "class_name": "Part", "parent": "3:1", "properties": {}},
        }));
        live.apply(&mut doc, &[child], &mut conv);
        assert_eq!(live.waiting(), 1);

        // Parent arrives and is immediately removed in the same batch.
        let parent_create = action(serde_json::json!({
            "sequence": 2, "kind": "create", "id": "3:1",
            "node": {"id": "3:1", "class_name": "Model", "properties": {}},
        }));
        let parent_remove = action(serde_json::json!({
            "sequence": 3, "kind": "remove", "id": "3:1",
        }));
        live.apply(&mut doc, &[parent_create.clone(), parent_remove], &mut conv);
        assert_eq!(live.waiting(), 1);

        // Parent is recreated in a subsequent batch -> child must attach.
        live.apply(&mut doc, &[parent_create], &mut conv);
        let child_ref = live.referent("3:2").unwrap();
        let parent_ref = live.referent("3:1").unwrap();
        assert_eq!(live.waiting(), 0);
        assert_eq!(doc.dom.get_by_ref(child_ref).unwrap().parent(), parent_ref);
    }

    #[test]
    fn duplicate_same_class_create_updates_name_and_parent() {
        let mut doc = Document::new_place();
        let mut live = Live::default();
        let mut conv = ValueConverter::default();
        let ws_create = serde_json::json!({
            "kind": "create", "id": "1:1",
            "node": { "class_name": "Workspace", "name": "Workspace", "parent": null, "properties": {} }
        });
        let folder_create = serde_json::json!({
            "kind": "create", "id": "1:2",
            "node": { "class_name": "Folder", "name": "Target", "parent": "1:1", "properties": {} }
        });
        let first = serde_json::json!({
            "kind": "create", "id": "1:3",
            "node": { "class_name": "Part", "name": "Placeholder", "parent": "1:1", "properties": {} }
        });
        let second = serde_json::json!({
            "kind": "create", "id": "1:3",
            "node": {
                "class_name": "Part",
                "name": "HumanoidRootPart",
                "parent": "1:2",
                "properties": { "Name": "HumanoidRootPart" }
            }
        });
        live.apply(&mut doc, &[ws_create, folder_create, first], &mut conv);
        let part_ref = live.referent("1:3").unwrap();
        let folder_ref = live.referent("1:2").unwrap();
        assert_eq!(doc.dom.get_by_ref(part_ref).unwrap().name, "Placeholder");
        assert_ne!(doc.dom.get_by_ref(part_ref).unwrap().parent(), folder_ref);

        let stats = live.apply(&mut doc, &[second], &mut conv);
        assert_eq!(stats.duplicate_creates, 1);
        assert_eq!(doc.dom.get_by_ref(part_ref).unwrap().name, "HumanoidRootPart");
        assert_eq!(doc.dom.get_by_ref(part_ref).unwrap().parent(), folder_ref);
    }

    #[test]
    fn motor_replicate_current_angle_and_null_physics_rep_root_part_convert_cleanly() {
        let mut doc = Document::new_place();
        let mut live = Live::new();
        let mut conv = ValueConverter::default();
        let actions = vec![
            // Raw creates may keep the id on `node` and use either the
            // normalized `class_name` key or the older raw `class` key.
            serde_json::json!({"kind": "create", "node": {"id": "1:1", "class_name": "Workspace", "name": "Workspace", "parent": null, "properties": {}}}),
            serde_json::json!({"kind": "create", "node": {"id": "1:2", "class": "Part", "name": "Root", "parent": "1:1", "properties": {}}}),
            serde_json::json!({"kind": "create", "node": {"id": "1:3", "class": "Motor6D", "name": "Neck", "parent": "1:2", "properties": {}}}),
            serde_json::json!({"kind": "set", "id": "1:3", "fields": {"ReplicateCurrentAngle": 0.75}}),
            serde_json::json!({"kind": "set", "id": "1:2", "fields": {"PhysicsRepRootPart": null}}),
        ];
        let stats = live.apply(&mut doc, &actions, &mut conv);
        assert_eq!(stats.unknown_ids, 0, "raw creates must retain their node.id");
        assert_eq!(stats.refused_values, 0, "ISR internal props must not be refused");
        let neck = live.referent("1:3").unwrap();
        let root = live.referent("1:2").unwrap();
        assert_eq!(doc.prop(neck, "CurrentAngle"), Some(Variant::Float32(0.75)));
        assert_eq!(doc.prop(root, "PhysicsRepRootPart"), Some(Variant::Ref(Ref::none())));
    }
}

/// A live wire update to `WeldConstraint`'s replicated properties (`State`,
/// `Part0Internal`, `Part1Internal`) clears any script-written shadow property
/// (`Enabled`, `Part0`, `Part1`) so `Document::prop` and `body::joint_enabled`
/// observe the server's authoritative state.
fn clear_weld_script_shadow(instance: &mut rbx_dom_weak::Instance, property: &str) {
    if instance.class != "WeldConstraint" {
        return;
    }
    let shadow = match property {
        "State" => "Enabled",
        "Part0Internal" => "Part0",
        "Part1Internal" => "Part1",
        _ => return,
    };
    instance.properties.remove(&ustr(shadow));

}
