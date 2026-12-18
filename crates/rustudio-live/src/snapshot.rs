//! rove's world snapshot JSON, parsed and value-converted.
//!
//! The shape is rove `client-core`'s: `WorldStore::from_snapshot`
//! (`rove/client-core/src/world.rs:883`) reads `version`, `sequence`, every
//! other top-level key as metadata, and `nodes`; each node is a
//! `NodeRecord::parse` of `id`, `class_name`, `name` (optional), `parent`
//! (`null` for a service at the root), `properties` and `children`. This crate
//! parses the same text directly instead of depending on rove, because the
//! ported decoder (M2) writes into the same types and the two must not drift:
//! `WorldStore` is the reference these tests pin.
//!
//! **Values.** rove's replication carries `$`-tagged JSON (`$vector3`,
//! `$cframe`, `$ref`, `$enum`, `$udim`, `$udim2`, `$color3`, `$rect`,
//! `$brickcolor`, `$number_range`, `$color_sequence`, `$bytes_hex`,
//! `$shared_string`, `$number`, `$datetime`, `$faces`). A place file's shapes
//! (Rojo/Argon: bare arrays, bare scalars) are a *different* convention that
//! `rustudio_core::project_values` already reads against `api-dump.json`, so
//! this module does not duplicate it: the tags rove defines are read here and
//! map onto the same `Variant`s, and anything untagged (or a tag whose payload
//! is exactly a place-file shape, `$number_sequence` / `$color_sequence` /
//! `$font`) goes through `project_values::resolve`, so the property's own type
//! comes from `api-dump.json` in one place.
//!
//! A tag that cannot be honoured is an **error naming the property**, never a
//! silent default: a defaulted value is exactly what `docs/ENGINE-GAPS.md`
//! counts as `default-only`.

use rbx_dom_weak::types::{
    Axes, Color3, Color3uint8, ColorSequence, ColorSequenceKeypoint, Enum, Faces,
    NumberSequence, NumberSequenceKeypoint, Ray, Rect, UDim, UDim2, Variant, Vector2, Vector3,
};
use serde_json::{json, Value as J};

use crate::BridgeError;

/// The one snapshot version this crate reads. rove's `WorldStore` requires the
/// same and treats anything else as an error rather than guessing.
pub const SUPPORTED_VERSION: u64 = 1;

/// A snapshot as parsed, before any DataModel work: nodes in the order the
/// snapshot lists them (which need not be parent-first).
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub version: u64,
    /// The receipt sequence the snapshot was taken at (0 when absent).
    pub sequence: u64,
    /// The rest of the top level (`job_id`, `local_player`, `services`,
    /// `class_parents`, …), kept as rove keeps it: session metadata, not
    /// DataModel content. `local_player` is the entry the builder reads.
    pub metadata: J,
    pub nodes: Vec<Node>,
}

/// One instance in the snapshot.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub class_name: String,
    /// rove omits the name when it is the class's default; the builder gives
    /// the class's own name then (`doc::default_instance_name`).
    pub name: Option<String>,
    /// `None`: a service (or whatever else) at the DataModel root.
    pub parent: Option<String>,
    pub properties: J,
    /// A known server attribute map; None means it was not supplied or could
    /// not be trusted, not an authoritative empty map.
    pub attributes: Option<J>,
    pub children: Vec<String>,
}

impl Snapshot {
    /// The local player's rove id, from the top-level `local_player`.
    pub fn local_player(&self) -> Option<&str> {
        self.metadata.get("local_player").and_then(J::as_str)
    }
}

/// Parses a snapshot. Unknown top-level keys are metadata, as in rove; a node
/// that lacks what identifies it, or repeats an id, fails here — before any
/// instance exists to leave half-built.
pub fn parse(text: &str) -> Result<Snapshot, String> {
    let root: J = serde_json::from_str(text).map_err(|e| format!("world snapshot is not JSON: {e}"))?;
    let object = root.as_object().ok_or("world snapshot must be an object")?;
    let version = object
        .get("version")
        .and_then(J::as_u64)
        .ok_or("world snapshot has no version")?;
    if version != SUPPORTED_VERSION {
        return Err(format!(
            "world snapshot has version {version}; this build reads version {SUPPORTED_VERSION}"
        ));
    }
    let sequence = match object.get("sequence") {
        None => 0,
        Some(v) => v.as_u64().ok_or("world snapshot sequence must be an unsigned integer")?,
    };
    let nodes = object
        .get("nodes")
        .and_then(J::as_array)
        .ok_or("world snapshot has no nodes array")?;
    let mut out = Vec::with_capacity(nodes.len());
    let mut seen = std::collections::HashSet::with_capacity(nodes.len());
    for (i, node) in nodes.iter().enumerate() {
        let node = node.as_object().ok_or_else(|| format!("node {i} is not an object"))?;
        let id = node
            .get("id")
            .and_then(J::as_str)
            .ok_or_else(|| format!("node {i} has no string id"))?
            .to_string();
        if !seen.insert(id.clone()) {
            return Err(format!("node {i}: duplicate id {id:?}"));
        }
        let class_name = node
            .get("class_name")
            .and_then(J::as_str)
            .ok_or_else(|| format!("node {id:?} has no class_name"))?;
        // rove's slots: a key that is *absent* and a key that is *null* mean
        // different things (`world.rs` parse_name_slot / parse_parent_slot),
        // so both are kept as absence here and a wrong type is refused.
        let name = match node.get("name") {
            None | Some(J::Null) => None,
            Some(J::String(s)) => Some(s.clone()),
            Some(_) => return Err(format!("node {id:?} has a name that is not a string or null")),
        };
        let parent = match node.get("parent") {
            None | Some(J::Null) => None,
            Some(J::String(s)) => Some(s.clone()),
            // rove's `WorldStore` writes a parent as a `$ref` object as well
            // as a plain string; both are the same edge.
            Some(J::Object(object)) if object.len() == 1 => match object.get("$ref").and_then(J::as_str) {
                Some(id) => Some(id.to_string()),
                None => return Err(format!("node {id:?} has a parent $ref that is not a string")),
            },
            Some(_) => return Err(format!(
                "node {id:?} has a parent that is not a string, a $ref object, or null"
            )),
        };
        let properties = node.get("properties").cloned().unwrap_or_else(|| J::Object(Default::default()));
        if !properties.is_object() {
            return Err(format!("node {id:?} has properties that are not an object"));
        }
        let children = match node.get("children") {
            None => Vec::new(),
            Some(J::Array(items)) => items
                .iter()
                .map(|c| {
                    c.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("node {id:?} has a child that is not an id"))
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(format!("node {id:?} has children that are not an array")),
        };
        out.push(Node {
            id,
            class_name: class_name.to_string(),
            name,
            parent,
            properties,
            attributes: (node.get("attributes_known").and_then(J::as_bool) == Some(true))
                .then(|| node.get("attributes").filter(|v| v.is_object()).cloned())
                .flatten(),
            children,
        });
    }
    let mut metadata = object.clone();
    for key in ["version", "sequence", "nodes"] {
        metadata.remove(key);
    }
    Ok(Snapshot { version, sequence, metadata: J::Object(metadata), nodes: out })
}

// ---------------------------------------------------------------- the values

/// rove's `$`-tagged JSON → `rbx_types::Variant`, once per property.
///
/// A converter is per world so its counters mean something for that world; none
/// of it runs per frame. `Clone` so a world that is replaced (Play, then a
/// rejoin) can start from a converter whose totals the report still has.
#[derive(Debug, Default, Clone)]
pub struct ValueConverter {
    /// Values that went through a `$` tag.
    pub converted: usize,
    /// Values with no tag: read as a place-file value of the property's own type.
    pub scalar: usize,
    /// What could not be honoured, by property (also in the returned error).
    pub refused: Vec<String>,
}

impl ValueConverter {
    /// One property value. `class`/`property` are for the error text and for
    /// asking `api-dump.json` what type the property has.
    ///
    /// The order is deliberate and is the reason `Vector3Value.Value` converted
    /// in a test but was refused on a phone: the class's *own* type is asked
    /// first (`value_of`, for a `…Value` family whose `Value` is the class's
    /// subject), then rove's `$` tags, then the place-file reader. A tag this
    /// bridge does not know is not a dead end either — `via_place_value` reads
    /// the payload as the property's declared type before anything is refused.
    pub fn value(&mut self, property: &str, class: &str, v: &J) -> Result<Variant, String> {
        // Studio's GuiButton EventReplicator keeps these server listener
        // counts in hidden integer properties absent from the public API dump.
        // Preserve received evidence for the live event bridge; this alone
        // does not send any button event back to the server.
        if rustudio_core::doc::is_a(class, "GuiButton") && matches!(property,
            "MouseButton1ClickConnectionCount" | "MouseButton1DownConnectionCount" |
            "MouseButton1UpConnectionCount" | "MouseButton2ClickConnectionCount" |
            "MouseButton2DownConnectionCount" | "MouseButton2UpConnectionCount") {
            let count = v.as_i64().and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| format!("{property} wants a 32-bit integer"))?;
            return Ok(Variant::Int32(count));
        }
        // The live wire uses distinct Animator structs; do not parse them as
        // Studio's BinaryString slots or as ordinary script-visible properties.
        if class == "Animator" {
            if let Some((field, _)) = rustudio_core::live_animation::field(property) {
                return rustudio_core::live_animation::convert(field, v);
            }
        }
        // **`NetworkOwnerV3`** is the network-ownership word the server writes on
        // an assembly's root: `1` (rove's server) for a part it simulates, our
        // own session scope (`self.core.scope()`) for one it has handed to this
        // client, another player's scope for one it handed to them, and `nil`
        // for the server. It is not in `api-dump.json` at all — it is rove's
        // replication field, not a Roblox member a place file holds — so the
        // typed reader below refuses it ("Unknown property BasePart.
        // NetworkOwnerV3", eight of them in the phone's report) and the
        // document kept whatever default it had, which is precisely the fact
        // that decides whose solver may move the part. Read here, as a number,
        // which is what both sides of the wire agree it is
        // (`rove/rust-client/src/live_physics.rs`).
        if property == "NetworkOwnerV3" {
            return Ok(Variant::Int64(match v {
                J::Number(n) => n
                    .as_f64()
                    .filter(|x| x.is_finite() && *x >= 0.0)
                    .ok_or_else(|| format!("NetworkOwnerV3 wants a peer id: {v}"))?
                    as i64,
                // Nil is a *value* here: the server owns it.
                J::Null => -1,
                J::Object(o) if o.len() == 1 => match o.get("$number") {
                    Some(n) => n.as_f64().unwrap_or(0.0) as i64,
                    // A `$ref` to a Player is the same ownership said the long
                    // way round; the peer is the ref's own scope word.
                    None => o
                        .get("$ref")
                        .and_then(J::as_str)
                        .and_then(|id| id.split(':').next())
                        .and_then(|scope| scope.parse::<i64>().ok())
                        .unwrap_or(-1),
                },
                _ => return Err(format!("NetworkOwnerV3 wants a peer id: {v}")),
            }));
        }
        // Some replicated script code fields are absent from the API dump.
        // Preserve text here; tagged binary values use the normal path below.
        if matches!(class, "Script" | "LocalScript" | "ModuleScript")
            && matches!(property, "Source" | "Bytecode" | "ScriptBytecode")
        {
            if let J::String(s) = v {
                return Ok(Variant::String(s.clone()));
            }
            if let J::Array(blocks) = v {
                // Rove's script catalog also tries the concatenation of two
                // byte blocks. This is a representation conversion only: the
                // runtime must still authenticate the resulting bytes.
                // Match the engine's bounded live-script limit. This only
                // converts a representation; the runtime still verifies trust.
                const MAX_CODE: usize = 4 * 1024 * 1024;
                if blocks.len() != 2 {
                    return Err(format!("{class}.{property} needs exactly two byte blocks"));
                }
                let mut bytes = Vec::new();
                for block in blocks {
                    let hex = block.as_object().filter(|o| o.len() == 1)
                        .and_then(|o| o.get("$bytes_hex")).and_then(J::as_str)
                        .filter(|s| !s.is_empty() && s.len() % 2 == 0)
                        .ok_or_else(|| format!("{class}.{property} has an invalid byte block"))?;
                    if hex.len() / 2 > MAX_CODE.saturating_sub(bytes.len()) {
                        return Err(format!("{class}.{property} exceeds the bytecode size limit"));
                    }
                    for pair in hex.as_bytes().chunks_exact(2) {
                        let text = std::str::from_utf8(pair).map_err(|_| format!("{class}.{property} has invalid hex"))?;
                        bytes.push(u8::from_str_radix(text, 16).map_err(|_| format!("{class}.{property} has invalid hex"))?);
                    }
                }
                self.converted += 1;
                return Ok(Variant::BinaryString(rbx_dom_weak::types::BinaryString::from(bytes)));
            }
        }
        // `Tags` is CollectionService's list, and rove sends it as the same
        // comma-separated string Roblox stores (`instance_state.rs` writes the
        // raw field). `api-dump.json` has no `Tags` member at all, so
        // `project_values` cannot type it and every part with a tag was
        // refused — `Tool.Tags ×56` in the phone's report. It is a
        // `BinaryString` in the DOM (which is what Studio saves), so a string
        // and a hex blob both convert here.
        if property.eq_ignore_ascii_case("tags") {
            return Ok(Variant::BinaryString(tags(v)));
        }
        // Roblox collision-group replication properties are absent from
        // `api-dump.json`, so untagged JSON strings (`CollisionGroups` text,
        // UTF-8 `CollisionGroupReplicate` / `CollisionGroupData`) would be
        // refused by `project_values`. Tagged `$bytes_hex` still decodes hex
        // bytes cleanly; plain strings preserve their raw bytes/text.
        if matches!(property, "CollisionGroupData" | "CollisionGroupReplicate") {
            if let Some((tag, inner)) = tagged(v) {
                self.converted += 1;
                return self.tagged(tag, inner, property, class).map(|var| match var {
                    Variant::String(s) => Variant::BinaryString(rbx_dom_weak::types::BinaryString::from(s.into_bytes())),
                    other => other,
                });
            }
            if let J::String(s) = v {
                self.converted += 1;
                return Ok(Variant::BinaryString(rbx_dom_weak::types::BinaryString::from(
                    s.as_bytes().to_vec(),
                )));
            }
        }
        if property == "CollisionGroups" {
            if let J::String(s) = v {
                self.converted += 1;
                return Ok(Variant::String(s.clone()));
            }
        }
        // The `…Value` family's `Value`, which the class types and the stream
        // tags: read where both are known (`Vector3Value.Value` was a refusal,
        // `Vector3Value.Value ×7` in the phone's report).
        if let Some(variant) = rustudio_core::project_values::value_of(class, property, v) {
            return Ok(variant);
        }
        if let Some((tag, inner)) = tagged(v) {
            self.converted += 1;
            match self.tagged(tag, inner, property, class) {
                Ok(v) => return Ok(v),
                Err(detail) => {
                    self.refused.push(detail.clone());
                    return Err(detail);
                }
            }
        }
        // **A property no client can read is not a fault.** `Player.User`
        // (`User`, `RobloxSecurity`), `GameplayPaused` (`NotAccessibleSecurity`)
        // and `CharacterRegionId` arrive because the server serialises its own
        // Player; there is no reader for their types on this side and nothing to
        // read. Counted as refusals they filled the report (`Vector3Value.Value`
        // alongside them) and made a healthy join look broken — and, worse, a
        // report whose top entry is expected has no room for the one that is
        // not. `Live::refuse` already makes this distinction for the delta path;
        // this is the same rule for the instant a value is *converted*.
        if not_client_readable(class, property) {
            return Err(format!(
                "{class}.{property} is not readable by a client (its type has no \
                 client-side reader); it keeps its default"
            ));
        }
        self.scalar += 1;
        // A place-file value first: it is the reader that knows the property's
        // type from `api-dump.json`.
        if let Ok(variant) = via_place_value(class, property, v) {
            return Ok(variant);
        }
        // An **untagged** frame object — `{"position": …, "rotation_id": …}`
        // with no `$cframe` around it. rove writes that shape in an
        // instance-state record and in a create's node properties
        // (`instance_state.rs:266`, `runtime_delta.rs:962`), and
        // `project_values` reads only the place-file forms (`[12 floats]`, or
        // `position` plus a 3×3 `orientation`), so it was refused:
        // `Part.CFrame ×57` in the phone's report. Only reached once the
        // typed reader has said no, so a property whose own type is not a frame
        // is never forced into one.
        if v.get("position").is_some() {
            if let Some(frame) = crate::cframe::frame_in(v, Some(property)) {
                return Ok(Variant::CFrame(frame));
            }
        }
        // Members stubbed in `api_stubs.rs` (absent from `api-dump.json`, e.g.
        // `LayerCollector.ResetOnSpawn` on PlayerGui / ScreenGui) have no
        // place-file descriptor, so an untagged JSON boolean was refused and
        // silently kept its default. A JSON bool on the wire is unambiguous
        // (numbers, strings and tagged types were already handled above).
        if let J::Bool(b) = v {
            self.converted += 1;
            return Ok(Variant::Bool(*b));
        }
        // Roblox 0.735 ISR internal Motor/Motor6D replication angle property
        // (`InstanceStateReplicationBridge::nextGenReplicationPropWhiteList`):
        // absent from `api-dump.json`, replicated as a finite float32 angle.
        if property == "ReplicateCurrentAngle" && matches!(class, "Motor" | "Motor6D") {
            if let Some(n) = v.as_f64().filter(|n| n.is_finite() && (*n as f32).is_finite()) {
                self.converted += 1;
                return Ok(Variant::Float32(n as f32));
            }
        }
        via_place_value(class, property, v)
    }

    /// Decode a received attribute without pretending it is a reflected
    /// property. Scalar attribute numbers are Lua numbers, not class fields.
    pub fn attribute(&mut self, value: &J) -> Result<Variant, String> {
        match value {
            J::Bool(v) => Ok(Variant::Bool(*v)),
            J::Number(v) => v.as_f64().filter(|n| n.is_finite()).map(Variant::Float64)
                .ok_or_else(|| "invalid attribute number".into()),
            J::String(v) => Ok(Variant::String(v.clone())),
            J::Object(_) => {
                let (tag, inner) = tagged(value).ok_or("invalid attribute value")?;
                match tag {
                    "$brickcolor" => {
                        let number = inner.as_u64().and_then(|n| u16::try_from(n).ok())
                            .and_then(rbx_dom_weak::types::BrickColor::from_number)
                            .ok_or("invalid attribute BrickColor")?;
                        Ok(Variant::BrickColor(number))
                    }
                    "$number_range" => {
                        let a = inner.as_array().filter(|a| a.len() == 2).ok_or("invalid attribute NumberRange")?;
                        let n = |v: &J| v.as_f64().filter(|n| n.is_finite() && (*n as f32).is_finite())
                            .map(|n| n as f32).ok_or("invalid attribute NumberRange");
                        Ok(Variant::NumberRange(rbx_dom_weak::types::NumberRange::new(n(&a[0])?, n(&a[1])?)))
                    }
                    "$udim" | "$udim2" | "$color3" | "$vector2" | "$vector3" | "$cframe" | "$number_sequence" | "$color_sequence" | "$rect" | "$bytes_hex" =>
                        self.tagged(tag, inner, "attribute", "Instance"),
                    _ => Err("unsupported attribute type".into()),
                }
            }
            _ => Err("invalid attribute value".into()),
        }
    }

    fn tagged(&mut self, tag: &str, inner: &J, property: &str, class: &str) -> Result<Variant, String> {
        let ctx = || format!("(for {class}.{property})");
        let nums = |n: usize| -> Result<Vec<f64>, String> {
            let a = inner
                .as_array()
                .filter(|a| a.len() == n)
                .ok_or_else(|| format!("{tag} wants {n} numbers {}", ctx()))?;
            a.iter()
                .map(|x| x.as_f64().ok_or_else(|| format!("{tag}: {x} is not a number {}", ctx())))
                .collect()
        };
        let f32s = |n: usize| -> Result<Vec<f32>, String> {
            Ok(nums(n)?.into_iter().map(|x| x as f32).collect())
        };
        Ok(match tag {
            "$vector3" => {
                let a = f32s(3)?;
                Variant::Vector3(Vector3::new(a[0], a[1], a[2]))
            }
            "$vector2" => {
                let a = f32s(2)?;
                Variant::Vector2(Vector2::new(a[0], a[1]))
            }
            // Every spelling rove emits, not only the decoded one: a selector
            // (`rotation_id` 1..=36), a packed quaternion (`rotation_id` 0 with
            // `packed_rotation`), and the type-51 form where the small
            // `rotation` number *is* the selector. `crate::cframe` is the one
            // reader; see its module docs for the four shapes and where each
            // comes from in rove.
            "$cframe" => Variant::CFrame(
                crate::cframe::frame_in(inner, Some(property))
                    .ok_or_else(|| format!("$cframe: no position, or an unusable rotation {}", ctx()))?,
            ),

            "$udim" | "$udim2" => {
                // Rove's DATA decoder uses [scale,offset], and UDim2 nests
                // two {$udim:[...]} values. Snapshots may use named fields or
                // unwrapped pairs instead. Do not silently replace them by 0.
                let read = |part: &J| -> Result<UDim, String> {
                    let part = part.get("$udim").unwrap_or(part);
                    let (scale, offset) = if let Some(a) = part.as_array().filter(|a| a.len() == 2) {
                        (a[0].as_f64(), a[1].as_i64())
                    } else {
                        (part.get("scale").and_then(J::as_f64), part.get("offset").and_then(J::as_i64))
                    };
                    let scale = scale.filter(|n| n.is_finite() && (*n as f32).is_finite())
                        .ok_or_else(|| format!("invalid UDim scale {}", ctx()))? as f32;
                    let offset = offset.and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(|| format!("invalid UDim offset {}", ctx()))?;
                    Ok(UDim::new(scale, offset))
                };
                if tag == "$udim" { Variant::UDim(read(inner)?) } else {
                    let (x, y) = if let Some(a) = inner.as_array().filter(|a| a.len() == 2) {
                        (&a[0], &a[1])
                    } else {
                        (inner.get("x").ok_or_else(|| format!("invalid UDim2 {}", ctx()))?,
                         inner.get("y").ok_or_else(|| format!("invalid UDim2 {}", ctx()))?)
                    };
                    Variant::UDim2(UDim2::new(read(x)?, read(y)?))
                }
            }
            "$color3" => {
                let a = f32s(3)?;
                Variant::Color3(Color3::new(a[0], a[1], a[2]))
            }
            // rove sends a Color3uint8 as 0–1 floats (the `$color3` shape);
            // an integer 0–255 triple is accepted too.
            "$color3uint8" => {
                let a = nums(3)?;
                let byte = |x: f64| {
                    if x <= 1.0 && x >= 0.0 {
                        (x * 255.0).round() as u8
                    } else {
                        x.round().clamp(0.0, 255.0) as u8
                    }
                };
                Variant::Color3uint8(Color3uint8::new(byte(a[0]), byte(a[1]), byte(a[2])))
            }
            "$rect" => {
                // DATA: [[min_x,min_y],[max_x,max_y]]; snapshots may use a
                // flat four-component form.
                let a = if let Some(rows) = inner.as_array().filter(|a| a.len() == 2) {
                    let mut flat = Vec::with_capacity(4);
                    for row in rows {
                        let row = row.get("$vector2").unwrap_or(row);
                        for n in row.as_array().filter(|a| a.len() == 2)
                            .ok_or_else(|| format!("invalid Rect {}", ctx()))? {
                            flat.push(n.as_f64().ok_or_else(|| format!("invalid Rect {}", ctx()))? as f32);
                        }
                    }
                    flat
                } else { f32s(4)? };
                Variant::Rect(Rect::new(Vector2::new(a[0], a[1]), Vector2::new(a[2], a[3])))
            }
            "$ray" => {
                let parts = inner.as_array().filter(|a| a.len() == 2)
                    .ok_or_else(|| format!("invalid Ray {}", ctx()))?;
                let vector = |v: &J| -> Result<Vector3, String> {
                    let a = v.get("$vector3").and_then(J::as_array).filter(|a| a.len() == 3)
                        .ok_or_else(|| format!("invalid Ray vector {}", ctx()))?;
                    let n = |i: usize| a[i].as_f64().filter(|n| n.is_finite() && (*n as f32).is_finite())
                        .map(|n| n as f32).ok_or_else(|| format!("invalid Ray component {}", ctx()));
                    Ok(Vector3::new(n(0)?, n(1)?, n(2)?))
                };
                Variant::Ray(Ray::new(vector(&parts[0])?, vector(&parts[1])?))
            }
            "$axes" if inner.is_number() => {
                let bits = inner.as_u64().and_then(|n| u8::try_from(n).ok())
                    .and_then(Axes::from_bits).ok_or_else(|| format!("invalid Axes {}", ctx()))?;
                Variant::Axes(bits)
            }
            // rove's replication writes `{"$brickcolor": number}`; a place
            // file and a snapshot's name form are read by the same reader
            // rather than a second one here (`BrickColor` has no `to_number`,
            // and the number form is the one that arrives on the wire).
            "$brickcolor" => via_place_value(class, property, inner)?,
            // Wire sequences contain tagged keypoints, not the place-file
            // {keypoints:[...]} shape. Reject the entire malformed sequence;
            // silently dropping a keypoint changes particle and UI gradients.
            "$number_sequence" | "$color_sequence" if inner.is_array() => {
                let points = inner.as_array().filter(|p| p.len() <= 20)
                    .ok_or_else(|| format!("invalid sequence {}", ctx()))?;
                let num = |v: &J| v.as_f64().filter(|n| n.is_finite() && (*n as f32).is_finite())
                    .map(|n| n as f32).ok_or_else(|| format!("invalid sequence number {}", ctx()));
                if tag == "$number_sequence" {
                    let mut keypoints = Vec::with_capacity(points.len());
                    for point in points {
                        let p = point.get("$number_keypoint").and_then(J::as_array)
                            .filter(|p| p.len() == 3).ok_or_else(|| format!("invalid number keypoint {}", ctx()))?;
                        keypoints.push(NumberSequenceKeypoint::new(num(&p[0])?, num(&p[1])?, num(&p[2])?));
                    }
                    Variant::NumberSequence(NumberSequence { keypoints })
                } else {
                    let mut keypoints = Vec::with_capacity(points.len());
                    for point in points {
                        let p = point.get("$color_keypoint").and_then(J::as_array)
                            .filter(|p| p.len() == 2).ok_or_else(|| format!("invalid color keypoint {}", ctx()))?;
                        let rgb = p[1].get("$color3").and_then(J::as_array)
                            .filter(|p| p.len() == 3).ok_or_else(|| format!("invalid keypoint color {}", ctx()))?;
                        keypoints.push(ColorSequenceKeypoint::new(num(&p[0])?, Color3::new(num(&rgb[0])?, num(&rgb[1])?, num(&rgb[2])?)));
                    }
                    Variant::ColorSequence(ColorSequence { keypoints })
                }
            }
            // Place-file shaped payloads remain supported by the shared reader.
            "$number_range" | "$number_sequence" | "$color_sequence" | "$font" | "$axes"
            | "$physical_properties" => via_place_value(class, property, inner)?,
            "$faces" => {
                let mut bits = 0u8;
                let pairs = [
                    ("Right", Faces::RIGHT),
                    ("Top", Faces::TOP),
                    ("Back", Faces::BACK),
                    ("Left", Faces::LEFT),
                    ("Bottom", Faces::BOTTOM),
                    ("Front", Faces::FRONT),
                ];
                match inner {
                    // rove's wire form: {"$faces": 63} — one byte, the bit
                    // per face (replication.rs writes `r.u8()`).
                    J::Number(_) => {
                        bits = inner
                            .as_u64()
                            .filter(|b| *b <= u64::from(u8::MAX))
                            .ok_or_else(|| format!("$faces wants one byte, got {inner} {}", ctx()))?
                            as u8;
                    }
                    // A named form: {"Top": true, …}, as a place file spells it.
                    J::Object(o) => {
                        for (name, on) in o {
                            let bit = pairs
                                .iter()
                                .find(|(n, _)| n == name)
                                .map(|(_, b)| *b)
                                .ok_or_else(|| format!("$faces names {name:?}, which is not a face {}", ctx()))?;
                            if on.as_bool().unwrap_or(false) {
                                bits |= bit.bits();
                            }
                        }
                    }
                    // A place file's named-list form: ["Top", "Front"]. Read
                    // here rather than by the class's descriptor, because the
                    // property is spelled differently across classes (a Part
                    // has no `Faces`; the selected faces live on `Handles`).
                    J::Array(names) => {
                        for name in names {
                            let name = name.as_str().ok_or_else(|| {
                                format!("$faces list wants face names {}", ctx())
                            })?;
                            let (_, bit) = pairs
                                .iter()
                                .find(|(n, _)| *n == name)
                                .ok_or_else(|| {
                                    format!("$faces names {name:?}, which is not a face {}", ctx())
                                })?;
                            bits |= bit.bits();
                        }
                    }
                    _ => return Err(format!("$faces wants a byte, an object or a list of faces {}", ctx())),
                }
                // from_bits answers None for a bit outside the six faces
                // (project_values' own reader `?`s it in an Option function):
                // a wrong world, said by name rather than clipped.
                Variant::Faces(
                    Faces::from_bits(bits)
                        .ok_or_else(|| format!("$faces has an invalid bit set {}: {bits}", ctx()))?,
                )
            }
            "$enum" => match inner {
                J::Number(_) => Variant::Enum(Enum::from_u32(
                    inner.as_f64().ok_or_else(|| format!("$enum wants a number {}", ctx()))? as u32,
                )),
                J::String(_) => via_place_value(class, property, inner)?,
                _ => return Err(format!("$enum wants a number or an item name {}", ctx())),
            },
            "$number" => Variant::Float64(
                inner.as_f64().ok_or_else(|| format!("$number wants a number {}", ctx()))?,
            ),
            "$string" | "$shared_string" | "$content" => Variant::String(
                inner
                    .as_str()
                    .ok_or_else(|| format!("{tag} wants a string {}", ctx()))?
                    .to_string(),
            ),
            "$bytes_hex" => {
                let hex = inner
                    .as_str()
                    .filter(|s| s.len() % 2 == 0)
                    .ok_or_else(|| format!("$bytes_hex wants an even-length hex string {}", ctx()))?;
                let mut bytes = Vec::with_capacity(hex.len() / 2);
                for pair in hex.as_bytes().chunks(2) {
                    let pair = std::str::from_utf8(pair).map_err(|_| format!("$bytes_hex is not hex {}", ctx()))?;
                    bytes.push(
                        u8::from_str_radix(pair, 16)
                            .map_err(|_| format!("$bytes_hex is not hex {}", ctx()))?,
                    );
                }
                Variant::BinaryString(rbx_dom_weak::types::BinaryString::from(bytes))
            }
            // Not converted yet, and said so rather than defaulted: a
            // DateTime property is not something a world is drawn with.
            "$datetime" => return Err(format!("$datetime is not converted yet {}", ctx())),
            other => return Err(format!("no conversion for {other} {}", ctx())),
        })
    }
}

/// CollectionService's `Tags` as the DOM holds it.
///
/// Roblox stores the tag list as a `BinaryString` (a NUL-separated blob in a
/// place file; the property is not in `api-dump.json` at all). rove replicates
/// the field as whatever the server serialised, so both shapes are accepted:
/// a plain string (the comma-separated form Studio's Properties panel shows)
/// and a hex blob (`$bytes_hex`, or a string that is one). Anything else — an
/// array of names — is joined, because a tag list is a list of strings
/// whichever way it was written.
fn tags(v: &J) -> rbx_dom_weak::types::BinaryString {
    let text = match v {
        J::String(s) => s.clone(),
        J::Array(items) => items
            .iter()
            .map(|i| match i {
                J::String(s) => s.clone(),
                J::Object(o) => o
                    .get("$string")
                    .or_else(|| o.get("$shared_string"))
                    .and_then(J::as_str)
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(","),
        J::Object(o) => o
            .get("$bytes_hex")
            .or_else(|| o.get("$string"))
            .or_else(|| o.get("$shared_string"))
            .and_then(J::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    rbx_dom_weak::types::BinaryString::from(text.into_bytes())
}

/// The one `$` key of a tagged value, and its payload.
fn tagged(v: &J) -> Option<(&str, &J)> {
    let object = v.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let (key, inner) = object.iter().next()?;
    key.starts_with('$').then(|| (key.as_str(), inner))
}

/// A value read as a place-file value of the property's own type, through
/// `rustudio_core::project_values` (the one reader of `api-dump.json`).
fn via_place_value(class: &str, property: &str, v: &J) -> Result<Variant, String> {
    rustudio_core::project_values::resolve(class, property, v)
        .map(|(_name, variant)| variant)
        .map_err(|detail| format!("{detail} (from {})", short(v)))
}

/// A value for an error line: a big blob does not belong in a log.
///
/// Cut on a character boundary, never a byte one: a property whose text is not
/// ASCII must not panic the build while it is being reported.
fn short(v: &J) -> String {
    const LIMIT: usize = 120;
    let s = v.to_string();
    match s.char_indices().nth(LIMIT) {
        Some((cut, _)) => format!("{}…", &s[..cut]),
        None => s,
    }
}

/// One property, converted: the error carries the class and property so the
/// builder can report it and keep the default.
pub fn convert_property(
    converter: &mut ValueConverter,
    class: &str,
    property: &str,
    value: &J,
) -> Result<Variant, BridgeError> {
    converter.value(property, class, value).map_err(|detail| BridgeError::Value {
        class: class.to_string(),
        property: property.to_string(),
        detail,
    })
}

/// `{"Enum": n}` — the place-file form of an enum value, for a caller that has
/// a number and a class/property.
pub fn enum_json(n: u32) -> J {
    json!({ "Enum": n })
}

/// Properties rove replicates that a client cannot read at all, so a value the
/// converter has no type for is expected rather than a fault: `Player.User` (a
/// `User`, `RobloxSecurity`) and `Player.GameplayPaused` (`Hidden`,
/// `NotAccessibleSecurity`). They arrive on the wire because the server
/// serialises its own Player; they are not a conversion the client got wrong,
/// and counting them as refused properties made a healthy join look broken.
///
/// Matched by name rather than looked up in `api-dump.json` because the type is
/// the reason: the reflection database lists both, and a reader for a `User`
/// value is not something a client can have. `crate::live` asks this *after* a
/// refusal, so the property keeps its default and the ledger says nothing.
pub fn not_client_readable(class: &str, property: &str) -> bool {
    matches!(
        (class, property),
        ("Player", "User")
            | ("Player", "GameplayPaused")
            | ("Player", "CharacterRegionId")
            | ("Player", "CharacterAppearanceId")
    ) || property == "UniqueId"
}
