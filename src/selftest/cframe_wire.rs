//! Every `$cframe` spelling rove sends, decoded the way play decodes it
//! (`rustudio_live::cframe`) and composed the way a weld composes it
//! (`cf_mul`/`cf_inv`) — the shapes that reached the phone as broken
//! accessories and broken welds: a packed quaternion written inline in
//! `rotation` used to read back as the identity, so a WeldConstraint.CFrame0
//! or an animated Motor6D.Transform arrived as no rotation at all.
use rustudio_core::math::{cf_inv, cf_mul, Xform};
use serde_json::json;

/// Row-major rows of an `Xform`'s rotation — the wire's own ordering, so a
/// decoded frame can be compared with the matrix rove sent.
fn rows(x: &Xform) -> [f64; 9] {
    let m = x.rot;
    [
        m.x_axis.x, m.y_axis.x, m.z_axis.x, m.x_axis.y, m.y_axis.y, m.z_axis.y, m.x_axis.z,
        m.y_axis.z, m.z_axis.z,
    ]
    .map(f64::from)
}

fn close(actual: [f64; 9], wanted: [f64; 9], what: &str) -> Result<(), String> {
    for (a, w) in actual.iter().zip(&wanted) {
        if (a - w).abs() > 1e-4 {
            return Err(format!("{what}: {a} != {w} (rows {actual:?})"));
        }
    }
    Ok(())
}

/// rove's own packing of a quaternion into six bytes (`pack_quaternion`),
/// used here to produce the inline-hex spelling from a known rotation.
fn pack(q: [f64; 4]) -> String {
    let mut q = q;
    let mut omitted = 0;
    for i in 1..4 {
        if q[i].abs() > q[omitted].abs() {
            omitted = i;
        }
    }
    if q[omitted] < 0.0 {
        q = q.map(|v| -v);
    }
    let components = [[1usize, 2, 3], [0, 2, 3], [0, 1, 3], [0, 1, 2]][omitted];
    let mut words = [0u32; 3];
    for (index, component) in components.into_iter().enumerate() {
        let ratio = q[component] / f64::from(std::f32::consts::FRAC_1_SQRT_2);
        words[index] = (((ratio * 16383.0) as i32) & 0x7fff) as u32;
    }
    let second = ((omitted as u32) << 30) | (words[1] << 15) | words[2];
    let mut packed = [0u8; 6];
    packed[..2].copy_from_slice(&(words[0] as u16).to_le_bytes());
    packed[2..].copy_from_slice(&second.to_le_bytes());
    packed.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn run() -> Result<String, String> {
    use rustudio_live::cframe::{frame, frame_in};
    let mut checks = 0u32;

    // 1. The decoded nine-number matrix survives the row→column conversion
    //    play applies (Xform::from_cframe) with its rows intact.
    let nine = [1., 0., 0., 0., 0., -1., 0., 1., 0.];
    let f = frame(&json!({"position": [1, 2, 3], "rotation": nine}))
        .ok_or("nine-number rotation refused")?;
    close(rows(&Xform::from_cframe(&f)), nine, "nine-number rows")?;
    checks += 1;

    // 2. A `rotation_id` selector decodes to the same matrix.
    let f =
        frame(&json!({"position": [1, 2, 3], "rotation_id": 3})).ok_or("rotation_id 3 refused")?;
    close(rows(&Xform::from_cframe(&f)), nine, "rotation_id rows")?;
    checks += 1;

    // 3. The packed quaternion written inline in `rotation` — ISR type 51
    //    flag 128, the journal's TAG_OPT_CF_QUAT — is that rotation, not the
    //    identity it used to fall back to.
    let theta = std::f64::consts::FRAC_PI_4; // a 45° turn about +Y
    let hex = pack([0.0, (theta / 2.0).sin(), 0.0, (theta / 2.0).cos()]);
    let f = frame(&json!({"position": [0, 5, 0], "rotation": hex}))
        .ok_or("inline hex rotation refused")?;
    let got = rows(&Xform::from_cframe(&f));
    let c = std::f64::consts::FRAC_1_SQRT_2;
    // Ry(45°): row 0 is (cos45, 0, +sin45), row 2 is (−sin45, 0, cos45).
    close(got, [c, 0., c, 0., 1., 0., -c, 0., c], "hex rotation rows")
        .map_err(|e| format!("inline packed quaternion: {e}"))?;
    checks += 1;

    // 4. ReplicationPV's compact `rotation` numbers are rove's PAIRS table
    //    (1 = identity), while the same number on a CFrame is a rotation_id
    //    (2 = identity).
    let pv1 = frame_in(
        &json!({"position": [0, 0, 0], "rotation": 1}),
        Some("ReplicationPV"),
    )
    .ok_or("pv selector 1 refused")?;
    close(
        rows(&Xform::from_cframe(&pv1)),
        [1., 0., 0., 0., 1., 0., 0., 0., 1.],
        "pv identity",
    )?;
    let pv2 = frame_in(
        &json!({"position": [0, 0, 0], "rotation": 2}),
        Some("ReplicationPV"),
    )
    .ok_or("pv selector 2 refused")?;
    close(rows(&Xform::from_cframe(&pv2)), nine, "pv selector 2 rows")?;
    let cf2 =
        frame(&json!({"position": [0, 0, 0], "rotation": 2})).ok_or("cframe selector 2 refused")?;
    close(
        rows(&Xform::from_cframe(&cf2)),
        [1., 0., 0., 0., 1., 0., 0., 0., 1.],
        "cframe selector 2",
    )?;
    checks += 3;

    // 5. Seven numbers (replication type 57 selector 31) mean "no rotation"
    //    without dropping the position — a refused frame would freeze the part.
    let f =
        frame(&json!({"position": [4, 0, -2], "rotation": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7]}))
            .ok_or("seven-number rotation refused its position")?;
    if (f.position.x - 4.0).abs() > 1e-6 || (f.position.z + 2.0).abs() > 1e-6 {
        return Err(format!(
            "seven-number rotation moved the part: {:?}",
            f.position
        ));
    }
    close(
        rows(&Xform::from_cframe(&f)),
        [1., 0., 0., 0., 1., 0., 0., 0., 1.],
        "seven-number basis",
    )?;
    checks += 1;

    // 6. A weld composed from decoded frames: Part1 = Part0 · C0 · T · C1⁻¹
    //    with C0 carrying the packed rotation — the composition that broke
    //    when the hex read back as the identity.
    let p0 = Xform::from_cframe(
        &frame(&json!({"position": [10, 0, 0], "rotation_id": 2})).ok_or("root refused")?,
    );
    let c0 = Xform::from_cframe(
        &frame(&json!({"position": [0, 1, 0], "rotation": pack([
            0.0,
            (theta / 2.0).sin(),
            0.0,
            (theta / 2.0).cos(),
        ])}))
        .ok_or("weld C0 refused")?,
    );
    let c1 = Xform::from_cframe(
        &frame(&json!({"position": [0, 0.5, 0], "rotation_id": 2})).ok_or("weld C1 refused")?,
    );
    let t = Xform {
        pos: glam::Vec3::ZERO,
        rot: glam::Mat3::IDENTITY,
    };
    let part1 = cf_mul(&cf_mul(&cf_mul(&p0, &c0), &t), &cf_inv(&c1));
    if (part1.pos - glam::Vec3::new(10.0, 0.5, 0.0)).length() > 1e-4 {
        return Err(format!(
            "welded part at {:?}, wanted (10, 0.5, 0)",
            part1.pos
        ));
    }
    close(
        rows(&part1),
        [c, 0., c, 0., 1., 0., -c, 0., c],
        "welded part rotation",
    )?;
    checks += 1;

    Ok(format!(
        "{checks} wire spellings decoded and welded correctly"
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn cframe_wire_decodes_every_rove_spelling() {
        println!("{}", super::run().expect("wire CFrame decode"));
    }
}
