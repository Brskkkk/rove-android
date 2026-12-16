//! Outgoing instance-state (`161`) physics records using the session's received
//! ISR schema (`ReplicationPV`, type_id 57) on `(application=4, channel=5, wire=10)`.
//! Ported from `rove/rust-client/src/isr_sender.rs`. Unknown remote/local clock
//! offset is represented explicitly (`i32::MAX`), never guessed.

use crate::physics_codec::{encode_position, encode_velocity};
use rove_client_core::{schema::Schema, world::WorldView};

pub const APPLICATION: u8 = 4;
pub const CHANNEL: u8 = 5;
pub const WIRE_ID: u32 = 10;
pub const MAX_DATAGRAM: usize = 1100;

/// One owned-part pose to encode as an ISR `ReplicationPV` record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IsrPartFrame {
    /// `(scope << 32) | index`
    pub id: u64,
    pub position: [f64; 3],
    /// Row-major 3×3 rotation matrix.
    pub rotation: [f64; 9],
    pub linear: [f64; 3],
    pub angular: [f64; 3],
}

struct StackGuid {
    buf: [u8; 24],
    len: usize,
}

impl StackGuid {
    fn new(id: u64) -> Self {
        use std::io::Write;
        let mut buf = [0u8; 24];
        let mut cursor = &mut buf[..];
        write!(cursor, "{}:{}", id >> 32, id as u32).expect("u32:u32 fits in 24 bytes");
        let len = 24 - cursor.len();
        Self { buf, len }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).expect("ASCII guid")
    }
}

pub fn record_into(
    output: &mut Vec<u8>,
    schema: &Schema,
    view: &WorldView,
    frame: &IsrPartFrame,
) -> Result<(), &'static str> {
    output.clear();
    let guid = StackGuid::new(frame.id);
    let id = guid.as_str();
    let name = view.class_name(id).ok_or("isr-part-unavailable")?;
    let class_index = schema
        .classes
        .iter()
        .position(|class| class.name == name)
        .ok_or("isr-class-unavailable")?;
    let class = &schema.classes[class_index];
    if class.id != class_index
        || class_index > u16::MAX as usize
        || class.isr_properties.is_empty()
        || class.isr_properties.len() > 256
    {
        return Err("isr-property-table-invalid");
    }
    let mut selected = None;
    for (bit, &index) in class.isr_properties.iter().enumerate() {
        let property = schema
            .properties
            .get(index as usize)
            .ok_or("isr-property-index-invalid")?;
        if property.name == "ReplicationPV" {
            if property.type_id != 57 || selected.replace(bit).is_some() {
                return Err("isr-pv-schema-ambiguous");
            }
        }
    }
    let bit = selected.ok_or("isr-pv-schema-unavailable")?;
    let pos = encode_position(frame.position).map_err(|_| "isr-position-invalid")?;
    let rot = crate::physics_rotation::encode(frame.rotation)?;
    let lin = encode_velocity(frame.linear).map_err(|_| "isr-velocity-invalid")?;
    let ang = encode_velocity(frame.angular).map_err(|_| "isr-velocity-invalid")?;
    let body_len = 1 + pos.len() + rot.len() + lin.len() + ang.len();
    let mask_words = class.isr_properties.len().div_ceil(64);
    output.reserve(9 + 6 + mask_words * 8 + body_len);
    if let Err(err) =
        crate::physics_sender::reference(output, (frame.id >> 32) as u32, frame.id as u32)
    {
        output.clear();
        return Err(err);
    }
    output.extend_from_slice(&(class_index as u16).to_le_bytes());
    output.extend_from_slice(&(class.isr_properties.len() as u16).to_le_bytes());
    for word in 0..mask_words {
        let mask = if word == bit / 64 { 1u64 << (bit % 64) } else { 0 };
        output.extend_from_slice(&mask.to_le_bytes());
    }
    output.extend_from_slice(&(body_len as u16).to_le_bytes());
    output.push(0); // LOD 0, explicit position/rotation/both velocities
    output.extend_from_slice(&pos);
    output.extend_from_slice(&rot);
    output.extend_from_slice(&lin);
    output.extend_from_slice(&ang);
    Ok(())
}

pub fn record(
    schema: &Schema,
    view: &WorldView,
    frame: &IsrPartFrame,
) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    record_into(&mut output, schema, view, frame)?;
    Ok(output)
}

pub fn packet_with_offset_into<R: AsRef<[u8]>>(
    output: &mut Vec<u8>,
    local_step: u32,
    records: &[R],
    offset: Option<i32>,
) -> Result<(), &'static str> {
    output.clear();
    if offset.is_some_and(|v| !(-0x7fff_fffe..=0x7fff_fffe).contains(&v)) {
        return Err("isr-clock-reserved-offset");
    }
    let body_bytes: usize = records.iter().map(|r| r.as_ref().len()).sum();
    if records.is_empty()
        || records.len() > 8
        || records.iter().any(|r| r.as_ref().is_empty())
        || 17 + body_bytes > MAX_DATAGRAM
    {
        return Err("isr-packet-batch-invalid");
    }
    output.reserve(17 + body_bytes);
    output.push(161);
    output.extend_from_slice(&local_step.to_le_bytes());
    output.extend_from_slice(&1u32.to_le_bytes()); // one group
    output.extend_from_slice(&offset.map_or(i32::MAX, |v| -v).to_le_bytes()); // unknown until real delivery history
    output.extend_from_slice(&(records.len() as u16).to_le_bytes());
    output.extend_from_slice(&[0, 0]); // LOD 0, current state at this group's own local step
    for record in records {
        output.extend_from_slice(record.as_ref());
    }
    Ok(())
}

pub fn packet_with_offset(
    local_step: u32,
    records: &[Vec<u8>],
    offset: Option<i32>,
) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    packet_with_offset_into(&mut output, local_step, records, offset)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_header_and_offset_encoding() {
        let rec = vec![1u8, 2, 3, 4];
        let pkt = packet_with_offset(42, std::slice::from_ref(&rec), None).unwrap();
        assert_eq!(pkt[0], 161);
        assert_eq!(u32::from_le_bytes(pkt[1..5].try_into().unwrap()), 42);
        assert_eq!(u32::from_le_bytes(pkt[5..9].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(pkt[9..13].try_into().unwrap()), i32::MAX);
        assert_eq!(u16::from_le_bytes(pkt[13..15].try_into().unwrap()), 1);
        assert_eq!(&pkt[15..17], &[0, 0]);
        assert_eq!(&pkt[17..], &rec[..]);

        let pkt2 = packet_with_offset(100, std::slice::from_ref(&rec), Some(25)).unwrap();
        assert_eq!(i32::from_le_bytes(pkt2[9..13].try_into().unwrap()), -25);
    }

    #[test]
    fn rejects_reserved_offset_and_empty_batch() {
        let rec = vec![1u8];
        assert!(packet_with_offset(1, &[], None).is_err());
        assert!(packet_with_offset(1, &[rec], Some(i32::MIN)).is_err());
    }
}
