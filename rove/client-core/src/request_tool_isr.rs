//! Low-level `Player.PendingRequestedTool` ISR encoding.
//!
//! This is a wire codec, not authorization to send: callers must establish
//! the active server-authority mode, feature gates, Player ownership, Tool
//! ownership, ordering, clock and transport semantics. It is not wired into
//! the live client until those facts are established against a real server.
use crate::{schema::Schema, world::WorldView};

/// Build one ISR packet using the negotiated Player ISR table. `requested` is
/// a received Tool, or None for the native null reference. The client clock
/// offset is unknown, represented by the reserved i32::MAX sentinel used by
/// the existing physics sender. No server acceptance is implied.
pub fn encode(
    schema: &Schema,
    view: &WorldView,
    player: &str,
    requested: Option<&str>,
    local_step: u32,
) -> Result<Vec<u8>, &'static str> {
    if view.class_name(player) != Some("Player") {
        return Err("player not received");
    }
    if requested.is_some_and(|tool| view.class_name(tool) != Some("Tool")) {
        return Err("requested tool not received");
    }
    let mut matches = schema.classes.iter().enumerate().filter(|(_, c)| c.name == "Player");
    let (class_index, class) = matches.next().ok_or("Player schema unavailable")?;
    if matches.next().is_some() || class.id != class_index || class_index > u16::MAX as usize
        || class.isr_properties.is_empty() || class.isr_properties.len() > 256 {
        return Err("invalid Player ISR table");
    }
    let mut selected = None;
    for (bit, &id) in class.isr_properties.iter().enumerate() {
        let property = schema.properties.get(id as usize).ok_or("invalid ISR property index")?;
        if property.name == "PendingRequestedTool" {
            if property.class != class_index || !matches!(property.type_id, 28 | 69)
                || selected.replace(bit).is_some() {
                return Err("incompatible PendingRequestedTool ISR descriptor");
            }
        }
    }
    let bit = selected.ok_or("PendingRequestedTool absent from ISR table")?;
    let owner = crate::rpc::encode_guid(player).map_err(|_| "invalid player GUID")?;
    let value = match requested {
        Some(id) => crate::rpc::encode_guid(id).map_err(|_| "invalid tool GUID")?,
        None => vec![0],
    };
    let mut out = Vec::with_capacity(64);
    out.push(161);
    out.extend_from_slice(&local_step.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // one group
    out.extend_from_slice(&i32::MAX.to_le_bytes()); // unknown clock offset
    out.extend_from_slice(&1u16.to_le_bytes()); // one record
    out.extend_from_slice(&[0, 0]); // LOD 0, time delta 0
    out.extend_from_slice(&owner);
    out.extend_from_slice(&(class_index as u16).to_le_bytes());
    out.extend_from_slice(&(class.isr_properties.len() as u16).to_le_bytes());
    for word in 0..class.isr_properties.len().div_ceil(64) {
        let mask = if word == bit / 64 { 1u64 << (bit % 64) } else { 0 };
        out.extend_from_slice(&mask.to_le_bytes());
    }
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(&value);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{ClassDesc, PropertyDesc};
    use serde_json::json;

    fn fixture() -> (Schema, crate::world::WorldStore) {
        let schema = Schema { version: 3, flags: 0, enums: vec![],
            classes: vec![ClassDesc { id: 0, name: "Player".into(), properties: vec![],
                events: vec![], isr_properties: vec![0], unknown_u16: 0 }],
            properties: vec![PropertyDesc { id: 0, class: 0, name: "PendingRequestedTool".into(),
                type_id: 28, enum_id: None, lr_type: None }],
            events: vec![], strings: vec![], names: vec![], lr_types: vec![],
            parent_property_id: 1, decoded_bytes: 0 };
        let world = crate::world::WorldStore::from_snapshot(&json!({"version":1,"sequence":0,"nodes":[
            {"id":"7:1","class_name":"Player","parent":null,"properties":{}},
            {"id":"1:2","class_name":"Tool","parent":null,"properties":{}},
            {"id":"1:3","class_name":"Part","parent":null,"properties":{}}
        ]})).unwrap();
        (schema, world)
    }

    #[test]
    fn requested_tool_isr_round_trip_and_refusals() {
        let (mut schema, world) = fixture();
        let view = world.view();
        for (tool, expected) in [(Some("1:2"), json!({"$ref":"1:2"})), (None, json!(null))] {
            let bytes = encode(&schema, &view, "7:1", tool, 123).unwrap();
            let decoded = crate::instance_state::decode_packet(&bytes, &schema, false).unwrap();
            assert_eq!(decoded.timestamp, 123);
            assert_eq!(decoded.records.len(), 1);
            assert_eq!(decoded.records[0].id.as_deref(), Some("7:1"));
            assert_eq!(decoded.records[0].fields.get("PendingRequestedTool"), Some(&expected));
        }
        assert!(encode(&schema, &view, "7:1", Some("1:3"), 0).is_err());
        assert!(encode(&schema, &view, "1:2", None, 0).is_err());
        schema.properties[0].type_id = 10;
        assert!(encode(&schema, &view, "7:1", None, 0).is_err());
        schema.properties[0].type_id = 28;
        schema.classes[0].isr_properties.push(0);
        assert!(encode(&schema, &view, "7:1", None, 0).is_err());
    }
}
