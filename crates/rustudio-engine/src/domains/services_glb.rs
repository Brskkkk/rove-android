//! GenerationService GLB load/export (LoadModelFromGlbAsync,
//! LoadModelFromUrlAsync's download, ExportMeshToGlbAsync) and the URL
//! fetch both downloaders poll. GLB 2.0 only: meshes/nodes/accessors,
//! triangle primitives (mode 4), node transforms baked into the parts.

use super::*;
use std::collections::HashMap;
use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use glam::{Mat3, Mat4, Quat, Vec2, Vec3};

#[derive(Default)]
struct UrlJobs {
    pending: HashMap<u64, Receiver<Result<Vec<u8>, String>>>,
}
static NEXT: AtomicU64 = AtomicU64::new(1);
static EXPORTS: AtomicU64 = AtomicU64::new(1);

pub(super) fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(UrlJobs::default());
    lua.globals().set("__svc_url_begin", lua.create_function(|lua, url: String| {
        let token = NEXT.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lua.app_data_mut::<UrlJobs>().unwrap().pending.insert(token, rx);
        std::thread::spawn(move || {
            let _ = tx.send(fetch_url(&url));
        });
        Ok(token)
    })?)?;
    lua.globals().set("__svc_url_poll", lua.create_function(|lua, token: u64| {
        let result = (|| -> mlua::Result<(bool, Value, Option<String>)> {
            let mut jobs = lua.app_data_mut::<UrlJobs>().unwrap();
            let rx = jobs.pending.get(&token).ok_or_else(|| rt_err("Unknown download"))?;
            let result = match rx.try_recv() {
                Err(TryRecvError::Empty) => return Ok((false, Value::Nil, None)),
                Err(_) => Err("Download disconnected".to_string()),
                Ok(r) => r,
            };
            jobs.pending.remove(&token);
            drop(jobs);
            match result {
                Ok(bytes) => Ok((true, Value::String(lua.create_string(bytes)?), None)),
                Err(e) => Ok((true, Value::Nil, Some(e))),
            }
        })();
        result
    })?)?;
    lua.globals().set("__svc_model_from_glb", lua.create_function(|lua, bytes: mlua::String| {
        Ok(match model_from_bytes(lua, &bytes.as_bytes()) {
            Ok(v) => (v, None::<String>),
            Err(e) => (Value::Nil, Some(e)),
        })
    })?)?;
    lua.globals().set("__svc_editable_mesh_bounds", lua.create_function(|lua, inst: mlua::Value| {
        let bounds = (|| -> Option<Value> {
            let r = crate::runtime::opt_inst(&inst)?;
            let data = crate::runtime::editable::editable_mesh_data(r)?;
            let t = lua.create_table().ok()?;
            for (k, v) in [
                ("minX", data.min.x as f64), ("minY", data.min.y as f64), ("minZ", data.min.z as f64),
                ("maxX", data.max.x as f64), ("maxY", data.max.y as f64), ("maxZ", data.max.z as f64),
            ] {
                t.set(k, v).ok()?;
            }
            Some(Value::Table(t))
        })();
        Ok(bounds.unwrap_or(Value::Nil))
    })?)?;
    lua.globals().set("__svc_compress_image", lua.create_function(|lua, (bytes_v, options): (Value, Table)| {
        let bytes = match &bytes_v {
            Value::String(s) => s.as_bytes().to_vec(),
            Value::Buffer(b) => b.to_vec(),
            _ => Vec::new(),
        };
        let r = compress_image(&bytes, &options);
        let t = lua.create_table()?;
        t.set("Status", r.status)?;
        if let Some(content) = r.content {
            t.set("Content", lua.create_buffer(content)?)?;
            t.set("MimeType", r.mime)?;
            t.set(
                "Resolution",
                Value::UserData(lua.create_userdata(crate::ltypes::LVector2(glam::Vec2::new(
                    r.width as f32,
                    r.height as f32,
                )))?),
            )?;
            t.set("SizeBytes", r.size as i64)?;
            t.set("Quality", r.quality)?;
            t.set("EncodeAttempts", r.attempts as i64)?;
        } else if r.status == "SizeLimitUnreachable" {
            t.set("EncodeAttempts", r.attempts as i64)?;
        }
        Ok(t)
    })?)?;
    lua.globals().set("__svc_mesh_glb_bytes", lua.create_function(|lua, inst: mlua::Value| {
        let result = (|| -> Result<Value, String> {
            let part = crate::runtime::opt_inst(&inst).ok_or_else(|| "Instance expected".to_string())?;
            mesh_glb_bytes(lua, part).map_err(|e| crate::runtime::describe_error(&e))
        })();
        Ok(match result {
            Ok(v) => (v, None::<String>),
            Err(e) => (Value::Nil, Some(e)),
        })
    })?)?;
    lua.globals().set("__svc_image_from_bytes", lua.create_function(|lua, bytes: mlua::String| {
        let result = rustudio_core::texture::decode(&bytes.as_bytes())
            .map_err(|e| e)
            .and_then(|d| crate::runtime::editable::add_image_from_pixels(lua, d.width, d.height, d.pixels).map_err(|e| crate::runtime::describe_error(&e)));
        Ok(match result {
            Ok(v) => (v, None::<String>),
            Err(e) => (Value::Nil, Some(e)),
        })
    })?)?;
    Ok(())
}

fn fetch_url(url: &str) -> Result<Vec<u8>, String> {
    let agent = rustudio_account::http::agent(
        ureq::Agent::config_builder()
            .timeout_resolve(Some(std::time::Duration::from_secs(10)))
            .timeout_connect(Some(std::time::Duration::from_secs(10)))
            .timeout_global(Some(std::time::Duration::from_secs(60)))
            .http_status_as_error(false)
            .build(),
    );
    let resp = agent.get(url).call().map_err(|e| e.to_string())?;
    if resp.status().as_u16() >= 400 {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut reader = resp.into_body().into_reader();
    let mut bytes = Vec::new();
    reader.by_ref().take(64 * 1024 * 1024).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

// ------------------------------------------------------------------ export

pub(super) fn export_mesh_part(lua: &Lua, part: Ref) -> mlua::Result<Value> {
    let data = crate::runtime::editable::part_mesh_data(lua, part)
        .filter(|d| !d.positions.is_empty())
        .ok_or_else(|| rt_err("ExportMeshToGlbAsync: the MeshPart has no mesh"))?;
    let bytes = write_glb(&data);
    let n = EXPORTS.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("rustudio-export-{n}.glb"));
    std::fs::write(&path, &bytes).map_err(|e| rt_err(format!("ExportMeshToGlbAsync: {e}")))?;
    rustudio_core::assets::register_generated(&format!("rbxtemp://rustudio/export/{n}.glb"), bytes);
    Ok(Value::String(lua.create_string(path.to_string_lossy().into_owned())?))
}

/// GenerationService.ExportMeshToGlbAsync / ExportInstanceToGlbAsync:
/// the mesh's GLB 2.0 bytes as a binary Lua string (the API's string
/// result), unlike export_mesh_part which files the bytes and answers
/// with the temp path.

/// LoadedFileService.CompressImageAsync's result: the LuaApp
/// FilePicker reads Status plus, on success, Content/MimeType/
/// Resolution/SizeBytes/Quality/EncodeAttempts.
struct Compressed {
    status: &'static str,
    content: Option<Vec<u8>>,
    mime: &'static str,
    width: u32,
    height: u32,
    size: usize,
    quality: f64,
    attempts: usize,
}

fn compress_image(bytes: &[u8], options: &Table) -> Compressed {
    use image::ImageEncoder as _;
    let unsupported = Compressed {
        status: "UnsupportedFormat",
        content: None,
        mime: "",
        width: 0,
        height: 0,
        size: 0,
        quality: 0.0,
        attempts: 0,
    };
    let num = |t: &Table, k: &str| -> Option<f64> {
        match t.get::<Value>(k) {
            Ok(Value::Number(n)) => Some(n),
            Ok(Value::Integer(i)) => Some(i as f64),
            _ => None,
        }
    };
    let encoding = match options.get::<Value>("Encoding") {
        Ok(Value::String(s)) => s.to_str().map(|x| x.to_string()).unwrap_or_default(),
        _ => String::new(),
    };
    if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("jpeg") {
        return unsupported;
    }
    let mut img = match rustudio_core::texture::decode(bytes) {
        Ok(i) => i,
        Err(_) => return unsupported,
    };
    // Downscale to MaxDimension (nearest neighbour: this is the
    // chat-photo path, not a resampler showcase).
    if let Some(max_dim) = num(options, "MaxDimension").filter(|v| *v >= 1.0) {
        let m = img.width.max(img.height) as f64;
        if m > max_dim && img.width > 0 && img.height > 0 {
            let scale = max_dim / m;
            let (nw, nh) = (
                ((img.width as f64 * scale).round().max(1.0)) as u32,
                ((img.height as f64 * scale).round().max(1.0)) as u32,
            );
            let (ow, oh, src) = (img.width, img.height, &img.pixels);
            let mut px = vec![0u8; (nw as usize) * (nh as usize) * 4];
            for y in 0..nh {
                let sy = ((y as f64 * oh as f64 / nh as f64) as u32).min(oh - 1) as usize;
                for x in 0..nw {
                    let sx = ((x as f64 * ow as f64 / nw as f64) as u32).min(ow - 1) as usize;
                    let si = (sy * ow as usize + sx) * 4;
                    let di = ((y * nw + x) * 4) as usize;
                    px[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            img = rustudio_core::texture::Rgba { width: nw, height: nh, pixels: px };
        }
    }
    // Quality candidates: the size-limit ladder when the caller gave
    // one (the FilePicker retries down it until the budget fits).
    let mut candidates: Vec<f64> = Vec::new();
    let mut max_bytes = 0usize;
    if let Ok(Value::Table(sl)) = options.get::<Value>("SizeLimit") {
        max_bytes = num(&sl, "MaxBytes").map(|n| n.max(0.0) as usize).unwrap_or(0);
        if let Ok(Value::Table(steps)) = sl.get::<Value>("QualitySteps") {
            for v in steps.sequence_values::<Value>() {
                match v {
                    Ok(Value::Number(n)) => candidates.push(n),
                    Ok(Value::Integer(i)) => candidates.push(i as f64),
                    _ => {}
                }
            }
        }
    }
    if candidates.is_empty() {
        candidates.push(num(options, "Quality").unwrap_or(85.0));
    }
    let mut attempts = 0usize;
    for q in &candidates {
        attempts += 1;
        let quality = q.round().clamp(1.0, 100.0) as u8;
        let mut out: Vec<u8> = Vec::new();
        let encoded = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
            .write_image(&img.pixels, img.width, img.height, image::ExtendedColorType::Rgba8)
            .is_ok();
        if !encoded {
            return unsupported;
        }
        if max_bytes == 0 || out.len() <= max_bytes {
            return Compressed {
                status: "Success",
                mime: "image/jpeg",
                size: out.len(),
                content: Some(out),
                width: img.width,
                height: img.height,
                quality: *q,
                attempts,
            };
        }
    }
    Compressed {
        status: "SizeLimitUnreachable",
        content: None,
        mime: "",
        width: img.width,
        height: img.height,
        size: 0,
        quality: candidates.last().copied().unwrap_or(0.0),
        attempts,
    }
}

pub(super) fn mesh_glb_bytes(lua: &Lua, part: Ref) -> mlua::Result<Value> {
    let data = crate::runtime::editable::part_mesh_data(lua, part)
        .filter(|d| !d.positions.is_empty())
        .ok_or_else(|| rt_err("the MeshPart has no mesh"))?;
    Ok(Value::String(lua.create_string(write_glb(&data))?))
}

fn flat_normals(p: &[Vec3]) -> Vec<Vec3> {
    let mut out = Vec::with_capacity(p.len());
    for t in p.chunks_exact(3) {
        let n = (t[1] - t[0]).cross(t[2] - t[0]).normalize_or_zero();
        out.extend([n, n, n]);
    }
    out
}

fn write_glb(data: &rustudio_core::mesh::MeshData) -> Vec<u8> {
    let normals: Vec<Vec3> = if data.normals.len() == data.positions.len() && !data.normals.is_empty() {
        data.normals.clone()
    } else {
        flat_normals(&data.positions)
    };
    let mut bin: Vec<u8> = Vec::new();
    let mut views: Vec<serde_json::Value> = Vec::new();
    let mut accessors: Vec<serde_json::Value> = Vec::new();
    let f32s = |vals: &[f32]| -> Vec<u8> { vals.iter().flat_map(|v| v.to_le_bytes()).collect() };
    let mut add = |bin: &mut Vec<u8>, views: &mut Vec<serde_json::Value>, accessors: &mut Vec<serde_json::Value>, bytes: &[u8], ty: &str, count: usize, minmax: Option<(Vec<f32>, Vec<f32>)>| {
        let off = bin.len();
        bin.extend_from_slice(bytes);
        views.push(serde_json::json!({"buffer": 0, "byteOffset": off, "byteLength": bytes.len()}));
        let mut acc = serde_json::json!({"bufferView": views.len() - 1, "componentType": 5126, "count": count, "type": ty});
        if let Some((mn, mx)) = minmax {
            acc["min"] = serde_json::json!(mn);
            acc["max"] = serde_json::json!(mx);
        }
        accessors.push(acc);
        accessors.len() - 1
    };
    let positions: Vec<f32> = data.positions.iter().flat_map(|p| [p.x, p.y, p.z]).collect();
    let pacc = add(&mut bin, &mut views, &mut accessors, &f32s(&positions), "VEC3", data.positions.len(),
        Some((vec![data.min.x, data.min.y, data.min.z], vec![data.max.x, data.max.y, data.max.z])));
    let nbytes: Vec<f32> = normals.iter().flat_map(|p| [p.x, p.y, p.z]).collect();
    let nacc = add(&mut bin, &mut views, &mut accessors, &f32s(&nbytes), "VEC3", normals.len(), None);
    let mut attributes = serde_json::json!({"POSITION": pacc, "NORMAL": nacc});
    if data.uvs.len() == data.positions.len() && !data.uvs.is_empty() {
        let uvf: Vec<f32> = data.uvs.iter().flat_map(|p| [p.x, p.y]).collect();
        let uacc = add(&mut bin, &mut views, &mut accessors, &f32s(&uvf), "VEC2", data.uvs.len(), None);
        attributes["TEXCOORD_0"] = serde_json::json!(uacc);
    }
    let root = serde_json::json!({
        "asset": {"version": "2.0", "generator": "Rove"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": attributes}]}],
        "buffers": [{"byteLength": bin.len()}],
        "bufferViews": views,
        "accessors": accessors,
    });
    let mut json = serde_json::to_vec(&root).unwrap_or_default();
    while json.len() % 4 != 0 { json.push(b' '); }
    let mut out: Vec<u8> = Vec::new();
    let bin_len = bin.len() + (4 - bin.len() % 4) % 4;
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&((12 + 8 + json.len() + 8 + bin_len) as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(&(bin_len as u32).to_le_bytes());
    out.extend_from_slice(&0x004E_4942u32.to_le_bytes());
    out.extend_from_slice(&bin);
    while out.len() % 4 != 0 { out.push(0); }
    out
}

// ------------------------------------------------------------------ import

pub(super) fn load_model_from_path(lua: &Lua, path: &str) -> mlua::Result<Value> {
    let bytes = rustudio_core::assets::generated(path).map(|b| (*b).clone())
        .or_else(|| std::fs::read(path).ok())
        .ok_or_else(|| rt_err(format!("LoadModelFromGlbAsync: could not read '{path}'")))?;
    model_from_bytes(lua, &bytes).map_err(rt_err)
}

fn model_from_bytes(lua: &Lua, bytes: &[u8]) -> Result<Value, String> {
    let parts = read_glb(bytes)?;
    if parts.is_empty() {
        return Err("LoadModelFromGlbAsync: GLB contains no meshes".to_string());
    }
    let model = ext::create_any(lua, "Model").map_err(|e| crate::runtime::describe_error(&e))?;
    if let Some(i) = world(lua).map_err(|e| crate::runtime::describe_error(&e))?.dm().dom.get_by_ref_mut(model) {
        i.name = "Model".to_string();
    }
    for (name, data) in &parts {
        let part = crate::runtime::editable::mesh_part_from_soup(lua, data).map_err(|e| crate::runtime::describe_error(&e))?;
        if let Some(i) = world(lua).map_err(|e| crate::runtime::describe_error(&e))?.dm().dom.get_by_ref_mut(part) {
            i.name = name.clone();
        }
        set_parent(lua, part, model).map_err(|e| crate::runtime::describe_error(&e))?;
    }
    inst_value(lua, model).map_err(|e| crate::runtime::describe_error(&e))
}

fn u32le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

type Views = [(usize, usize, usize)];

fn accessor_values(root: &serde_json::Value, bin: &[u8], views: &Views, idx: usize) -> Result<(Vec<f64>, usize), String> {
    let acc = root.get("accessors").and_then(|a| a.as_array()).and_then(|a| a.get(idx))
        .ok_or_else(|| format!("LoadModelFromGlbAsync: bad accessor {idx}"))?;
    let view_idx = acc.get("bufferView").and_then(|v| v.as_u64()).ok_or("LoadModelFromGlbAsync: accessor without bufferView")? as usize;
    let (voff, _, stride) = *views.get(view_idx).ok_or("LoadModelFromGlbAsync: bad bufferView")?;
    let comp = acc.get("componentType").and_then(|v| v.as_u64()).unwrap_or(0);
    let count = acc.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let ncomp = match acc.get("type").and_then(|v| v.as_str()) {
        Some("SCALAR") => 1,
        Some("VEC2") => 2,
        Some("VEC3") => 3,
        Some("VEC4") => 4,
        Some("MAT2") => 4,
        Some("MAT3") => 9,
        Some("MAT4") => 16,
        _ => return Err("LoadModelFromGlbAsync: unknown accessor type".to_string()),
    };
    let normalized = acc.get("normalized").and_then(|v| v.as_bool()).unwrap_or(false);
    let elem = match comp { 5120 | 5121 => 1, 5122 | 5123 => 2, 5125 | 5126 => 4, _ => return Err("LoadModelFromGlbAsync: unknown componentType".to_string()) };
    let stride = if stride == 0 { elem * ncomp } else { stride };
    let base = voff + acc.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let mut out: Vec<f64> = Vec::with_capacity(count * ncomp);
    for i in 0..count {
        let at = base + i * stride;
        for c in 0..ncomp {
            let p = at + c * elem;
            let raw = bin.get(p..p + elem).ok_or("LoadModelFromGlbAsync: accessor out of bounds")?;
            let v = match comp {
                5120 => raw[0] as i8 as f64 / if normalized { 127.0 } else { 1.0 },
                5121 => raw[0] as f64 / if normalized { 255.0 } else { 1.0 },
                5122 => i16::from_le_bytes(raw.try_into().unwrap()) as f64 / if normalized { 32767.0 } else { 1.0 },
                5123 => u16::from_le_bytes(raw.try_into().unwrap()) as f64 / if normalized { 65535.0 } else { 1.0 },
                5125 => u32::from_le_bytes(raw.try_into().unwrap()) as f64,
                _ => f32::from_le_bytes(raw.try_into().unwrap()) as f64,
            };
            out.push(v);
        }
    }
    Ok((out, ncomp))
}

fn node_matrix(node: &serde_json::Value) -> Mat4 {
    if let Some(m) = node.get("matrix").and_then(|v| v.as_array()) {
        let f: Vec<f32> = m.iter().map(|v| v.as_f64().unwrap_or(0.0) as f32).collect();
        if f.len() == 16 {
            let arr: [f32; 16] = f.try_into().unwrap();
            return Mat4::from_cols_array(&arr);
        }
    }
    let floats = |key: &str, dflt: &[f32]| -> Vec<f32> {
        node.get(key).and_then(|v| v.as_array()).map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect()).unwrap_or_else(|| dflt.to_vec())
    };
    let t = floats("translation", &[0.0, 0.0, 0.0]);
    let r = floats("rotation", &[0.0, 0.0, 0.0, 1.0]);
    let s = floats("scale", &[1.0, 1.0, 1.0]);
    let q = if r.len() >= 4 { Quat::from_xyzw(r[0], r[1], r[2], r[3]) } else { Quat::IDENTITY };
    Mat4::from_scale_rotation_translation(
        Vec3::new(s.first().copied().unwrap_or(1.0), s.get(1).copied().unwrap_or(1.0), s.get(2).copied().unwrap_or(1.0)),
        q,
        Vec3::new(t.first().copied().unwrap_or(0.0), t.get(1).copied().unwrap_or(0.0), t.get(2).copied().unwrap_or(0.0)),
    )
}

fn primitive_soup(root: &serde_json::Value, bin: &[u8], views: &Views, prim: &serde_json::Value, world: Mat4) -> Result<(Vec<Vec3>, Vec<Vec3>, Vec<Vec2>), String> {
    if prim.get("mode").and_then(|v| v.as_u64()).unwrap_or(4) != 4 {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    let attrs = prim.get("attributes").ok_or("LoadModelFromGlbAsync: primitive without attributes")?;
    let get = |key: &str| attrs.get(key).and_then(|v| v.as_u64()).map(|i| i as usize);
    let (pos_raw, pn) = accessor_values(root, bin, views, get("POSITION").ok_or("LoadModelFromGlbAsync: primitive without POSITION")?)?;
    let count = if pn == 0 { 0 } else { pos_raw.len() / pn };
    let read3 = |raw: &[f64], ncomp: usize, i: usize| -> Vec3 {
        Vec3::new(
            raw.get(i * ncomp).copied().unwrap_or(0.0) as f32,
            raw.get(i * ncomp + 1).copied().unwrap_or(0.0) as f32,
            raw.get(i * ncomp + 2).copied().unwrap_or(0.0) as f32,
        )
    };
    let points: Vec<Vec3> = (0..count).map(|i| world.transform_point3(read3(&pos_raw, pn, i))).collect();
    let normal_mat = Mat3::from_cols(world.x_axis.truncate(), world.y_axis.truncate(), world.z_axis.truncate());
    let mut normals: Vec<Vec3> = Vec::new();
    if let Some(ni) = get("NORMAL") {
        let (nraw, nn) = accessor_values(root, bin, views, ni)?;
        normals = (0..count).map(|i| (normal_mat * read3(&nraw, nn, i)).normalize_or_zero()).collect();
    }
    let mut uvs = vec![Vec2::ZERO; count];
    if let Some(ui) = get("TEXCOORD_0") {
        let (uraw, un) = accessor_values(root, bin, views, ui)?;
        for i in 0..count {
            uvs[i] = Vec2::new(uraw.get(i * un).copied().unwrap_or(0.0) as f32, uraw.get(i * un + 1).copied().unwrap_or(0.0) as f32);
        }
    }
    let indices: Vec<usize> = match prim.get("indices").and_then(|v| v.as_u64()) {
        Some(ii) => {
            let (raw, _) = accessor_values(root, bin, views, ii as usize)?;
            raw.iter().map(|v| *v as usize).collect()
        }
        None => (0..count).collect(),
    };
    let soup = |idxs: &[usize], pts: &[Vec3]| -> Vec<Vec3> { idxs.iter().filter_map(|&i| pts.get(i).copied()).collect() };
    let soup2 = |idxs: &[usize], pts: &[Vec2]| -> Vec<Vec2> { idxs.iter().filter_map(|&i| pts.get(i).copied()).collect() };
    let spositions = soup(&indices, &points);
    let snormals = if normals.is_empty() { flat_normals(&spositions) } else { soup(&indices, &normals) };
    let suvs = soup2(&indices, &uvs);
    Ok((spositions, snormals, suvs))
}

fn read_glb(bytes: &[u8]) -> Result<Vec<(String, rustudio_core::mesh::MeshData)>, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"glTF" {
        return Err("LoadModelFromGlbAsync: not a GLB file".to_string());
    }
    if u32le(bytes, 4) != Some(2) {
        return Err("LoadModelFromGlbAsync: unsupported GLB version".to_string());
    }
    let (mut json, mut bin): (Option<&[u8]>, Option<&[u8]>) = (None, None);
    let mut off = 12usize;
    loop {
        let (Some(len), Some(ty)) = (u32le(bytes, off), u32le(bytes, off + 4)) else { break };
        let start = off + 8;
        let end = start.saturating_add(len as usize).min(bytes.len());
        match ty {
            0x4E4F_534A => json = Some(&bytes[start..end]),
            0x004E_4942 => bin = Some(&bytes[start..end]),
            _ => {}
        }
        if len == 0 || end >= bytes.len() { break }
        off = end;
    }
    let json = json.ok_or("LoadModelFromGlbAsync: GLB has no JSON chunk")?;
    let bin = bin.ok_or("LoadModelFromGlbAsync: GLB has no binary chunk")?;
    let root: serde_json::Value = serde_json::from_slice(json).map_err(|e| format!("LoadModelFromGlbAsync: invalid GLB JSON ({e})"))?;
    let views: Vec<(usize, usize, usize)> = root.get("bufferViews").and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(|v| (
            v.get("byteOffset").and_then(|n| n.as_u64()).unwrap_or(0) as usize,
            v.get("byteLength").and_then(|n| n.as_u64()).unwrap_or(0) as usize,
            v.get("byteStride").and_then(|n| n.as_u64()).unwrap_or(0) as usize,
        )).collect())
        .unwrap_or_default();
    let nodes: Vec<&serde_json::Value> = root.get("nodes").and_then(|v| v.as_array()).map(|a| a.iter().collect()).unwrap_or_default();
    let meshes: Vec<&serde_json::Value> = root.get("meshes").and_then(|v| v.as_array()).map(|a| a.iter().collect()).unwrap_or_default();
    let mut roots_idx: Vec<usize> = Vec::new();
    let scene_idx = root.get("scene").and_then(|v| v.as_u64()).unwrap_or(0);
    if let Some(list) = root.get("scenes").and_then(|v| v.as_array()).and_then(|s| s.get(scene_idx as usize)).and_then(|s| s.get("nodes")).and_then(|n| n.as_array()) {
        roots_idx = list.iter().filter_map(|n| n.as_u64()).map(|n| n as usize).collect();
    }
    if roots_idx.is_empty() {
        let mut is_child = vec![false; nodes.len()];
        for n in &nodes {
            if let Some(kids) = n.get("children").and_then(|c| c.as_array()) {
                for k in kids {
                    if let Some(ki) = k.as_u64() {
                        if (ki as usize) < is_child.len() { is_child[ki as usize] = true; }
                    }
                }
            }
        }
        roots_idx = (0..nodes.len()).filter(|&i| !is_child[i]).collect();
    }
    let mut out: Vec<(String, rustudio_core::mesh::MeshData)> = Vec::new();
    fn walk(idx: usize, parent: Mat4, nodes: &[&serde_json::Value], meshes: &[&serde_json::Value], root: &serde_json::Value, bin: &[u8], views: &Views, out: &mut Vec<(String, rustudio_core::mesh::MeshData)>, depth: usize) {
        if depth > 64 { return; }
        let Some(node) = nodes.get(idx) else { return };
        let world = parent * node_matrix(node);
        if let Some(mi) = node.get("mesh").and_then(|v| v.as_u64()).map(|v| v as usize) {
            if let Some(mesh) = meshes.get(mi) {
                if let Some(prims) = mesh.get("primitives").and_then(|p| p.as_array()) {
                    let mut acc = rustudio_core::mesh::MeshData {
                        positions: Vec::new(), normals: Vec::new(), uvs: Vec::new(), colors: Vec::new(),
                        colors_tint: false, projection_tags: Vec::new(), min: Vec3::ZERO, max: Vec3::ZERO, skin: None,
                    };
                    for prim in prims {
                        if let Ok((p, n, u)) = primitive_soup(root, bin, views, prim, world) {
                            acc.positions.extend(p);
                            acc.normals.extend(n);
                            acc.uvs.extend(u);
                        }
                    }
                    if !acc.positions.is_empty() {
                        let (mut mn, mut mx) = (acc.positions[0], acc.positions[0]);
                        for p in &acc.positions { mn = mn.min(*p); mx = mx.max(*p); }
                        acc.min = mn;
                        acc.max = mx;
                        let name = node.get("name").and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .or_else(|| mesh.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
                            .unwrap_or("Mesh")
                            .to_string();
                        out.push((name, acc));
                    }
                }
            }
        }
        if let Some(kids) = node.get("children").and_then(|c| c.as_array()) {
            for k in kids {
                if let Some(ki) = k.as_u64() {
                    walk(ki as usize, world, nodes, meshes, root, bin, views, out, depth + 1);
                }
            }
        }
    }
    for r in roots_idx {
        walk(r, Mat4::IDENTITY, &nodes, &meshes, &root, bin, &views, &mut out, 0);
    }
    Ok(out)
}
