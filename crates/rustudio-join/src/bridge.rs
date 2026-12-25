//! C ABI bridge used by the focused C++ player (`cpp-player/`).
//!
//! Thin adapter over the exact join path the v9 Rust player uses:
//! `crate::join::start_live` / `start_live_teleport` feeding a
//! `crate::live_world::LiveWorld`. No allocation/sign-in/session wire
//! behaviour is reimplemented here; the C++ frontend drives this boundary
//! and the Rust session does the networking as-is.
//!
//! Teleport/redirection: the session publishes server redirects on the
//! LiveWorld (Phase E-2). `rove_bridge_take_redirect` consumes one pending
//! redirect; the C++ session driver validates it, tears the old place
//! down, and calls `rove_bridge_join` again with `is_teleport = 1`, a fresh
//! ticket being obtained inside `start_live_teleport` exactly as in v9.
//!
//! Secrets: the cookie is handed in once per join, moved into the join
//! worker, and never logged or returned. For asset fetches the bridge also
//! keeps one memory-only copy behind a mutex solely to build the account
//! session lazily (cleared on destroy); it is never stored on disk. A reserved-server code from a redirect is
//! returned as a freshly allocated C string the caller frees with
//! `rove_bridge_free_string`; it is never logged here.

use crate::join::{start_live, start_live_teleport};
use crate::live_world::LiveWorld;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::ptr;
use std::sync::{Arc, Mutex};

/// One live join, as `LiveJoin` in the v9 player holds it: the worker
/// handle plus the world handover it publishes replication/redirects into.
struct FetchState {
    session: Option<rustudio_account::Session>,
}
struct RoveBridge {
    join: Option<crate::join::Join>,
    live: Option<LiveWorld>,
    cookie: Option<String>,
    fetch_gate: Arc<Mutex<()>>,
    fetch_state: Arc<Mutex<FetchState>>,
}

fn cstr_owned(ptr: *const c_char) -> Result<Option<String>, ()> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: caller guarantees a NUL-terminated string for the call.
    let text = unsafe { CStr::from_ptr(ptr) };
    text.to_str().map(|s| Some(s.to_owned())).map_err(|_| ())
}

/// Bridge ABI version string (static storage; do not free).
#[no_mangle]
pub extern "C" fn rove_bridge_version() -> *const c_char {
    const VERSION: &[u8] = b"rove-bridge-m2\0";
    VERSION.as_ptr() as *const c_char
}

/// Create an empty bridge. Returns null only if allocation fails.
#[no_mangle]
pub extern "C" fn rove_bridge_create() -> *mut RoveBridge {
    Box::into_raw(Box::new(RoveBridge {
        join: None,
        live: None,
        cookie: None,
        fetch_gate: Arc::new(Mutex::new(())),
        fetch_state: Arc::new(Mutex::new(FetchState { session: None })),
    }))
}

/// Destroy a bridge: ask the session to stop, then drop worker + world.
#[no_mangle]
pub extern "C" fn rove_bridge_destroy(handle: *mut RoveBridge) {
    if handle.is_null() {
        return;
    }
    // SAFETY: handle came from rove_bridge_create and is destroyed once.
    let bridge = unsafe { Box::from_raw(handle) };
    // Wait out any in-flight asset fetch before dropping the session.
    let _gate = bridge.fetch_gate.lock();
    if let Some(live) = bridge.live.as_ref() {
        live.request_stop();
    }
    // Release the gate before moving `bridge` (the guard borrows it).
    // The wait already happened when lock() acquired; the C++ side
    // serializes fetch vs destroy, so no fetch can start here.
    drop(_gate);
    drop(bridge);
}

/// Free a string returned by rove_bridge_take_redirect or
/// rove_bridge_take_chunk_json. Null is a no-op.
#[no_mangle]
pub extern "C" fn rove_bridge_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: ptr came from CString::into_raw on this bridge.
    unsafe {
        drop(CString::from_raw(ptr));
    }
}

/// Start a live join through the existing v9 session path.
/// `is_teleport != 0` selects `start_live_teleport` (fresh ticket,
/// `isTeleport` in the allocation). `reserved_code`/`cookie` may be null.
/// Returns 0 ok, -1 null handle, -2 place_id 0, -3 already running,
/// -4 a C string was not valid UTF-8.
#[no_mangle]
pub extern "C" fn rove_bridge_join(
    handle: *mut RoveBridge,
    place_id: u64,
    is_teleport: c_int,
    reserved_code: *const c_char,
    cookie: *const c_char,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    if place_id == 0 {
        return -2;
    }
    let code = match cstr_owned(reserved_code) {
        Ok(v) => v,
        Err(()) => return -4,
    };
    let cookie = match cstr_owned(cookie) {
        Ok(v) => v,
        Err(()) => return -4,
    };
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &mut *handle };
    if bridge.join.as_ref().is_some_and(|j| j.running()) {
        return -3;
    }
    bridge.cookie = cookie.clone();
    let live = LiveWorld::new();
    let cookie_source = move || cookie.clone();
    bridge.join = Some(if is_teleport != 0 {
        start_live_teleport(place_id, 0, cookie_source, Some(live.clone()), code)
    } else {
        start_live(place_id, 0, cookie_source, Some(live.clone()))
    });
    bridge.live = Some(live);
    0
}

/// 1 while the join worker is still running, else 0 (null handle: 0).
#[no_mangle]
pub extern "C" fn rove_bridge_running(handle: *mut RoveBridge) -> c_int {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &*handle };
    if bridge.join.as_ref().is_some_and(|j| j.running()) { 1 } else { 0 }
}

/// Ask the current session to stop (same request v9's leave() makes).
#[no_mangle]
pub extern "C" fn rove_bridge_request_stop(handle: *mut RoveBridge) {
    if handle.is_null() {
        return;
    }
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &*handle };
    if let Some(live) = bridge.live.as_ref() {
        live.request_stop();
    }
}

/// Replication batches waiting on the handover (diagnostic count).
#[no_mangle]
pub extern "C" fn rove_bridge_pending(handle: *mut RoveBridge) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &*handle };
    bridge.live.as_ref().map_or(0, |l| l.pending() as u64)
}

/// Consume one pending server redirect, if any (Phase E-2 signal).
/// Returns 1 when a redirect was taken, 0 when none is pending, -1 on a
/// bad handle or output pointer. On 1: `*out_place_id`/`*out_has_place`
/// describe the target place when the redirect carries one;
/// `*out_reserved_code` is a caller-owned C string (free with
/// `rove_bridge_free_string`) or null when no code is present.
#[no_mangle]
pub extern "C" fn rove_bridge_take_redirect(
    handle: *mut RoveBridge,
    out_place_id: *mut u64,
    out_has_place: *mut c_int,
    out_reserved_code: *mut *mut c_char,
) -> c_int {
    if handle.is_null() || out_place_id.is_null() || out_has_place.is_null() || out_reserved_code.is_null() {
        return -1;
    }
    // SAFETY: handle came from rove_bridge_create and is alive; the
    // outputs are caller-provided and valid for this call.
    let bridge = unsafe { &*handle };
    let taken = bridge.live.as_ref().and_then(|l| l.take_redirect());
    let redirect = match taken {
        Some(r) => r,
        None => return 0,
    };
    unsafe {
        *out_place_id = redirect.place_id.unwrap_or(0);
        *out_has_place = if redirect.place_id.is_some() { 1 } else { 0 };
        *out_reserved_code = match redirect.reserved_server_access_code {
            Some(code) => CString::new(code).map_or(ptr::null_mut(), |c| c.into_raw()),
            None => ptr::null_mut(),
        };
    }
    1
}



/// Publish one stepped character pose for the physics uplink (the same
/// handover v9's frame driver feeds via `set_character_pose`). `root_key`
/// is `(scope << 32) | index` of the character root's wire id; arrays are
/// borrowed for this call only. Returns 1 when the pose was accepted
/// (root/state/finiteness are validated inside LiveWorld), else 0.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn rove_bridge_set_character_pose(
    handle: *mut RoveBridge,
    root_key: u64,
    position: *const f32,
    rotation: *const f64,
    velocity: *const f64,
    grounded: c_int,
    humanoid_state: c_int,
) -> c_int {
    if handle.is_null() || position.is_null() || rotation.is_null() || velocity.is_null() {
        return 0;
    }
    // SAFETY: handle came from rove_bridge_create and is alive; the arrays
    // are caller-owned with the documented lengths (3 / 9 / 3) for this call.
    let bridge = unsafe { &*handle };
    let Some(live) = bridge.live.as_ref() else {
        return 0;
    };
    let position = unsafe { std::slice::from_raw_parts(position, 3) };
    let rotation = unsafe { std::slice::from_raw_parts(rotation, 9) };
    let velocity = unsafe { std::slice::from_raw_parts(velocity, 3) };
    if !(0..=18).contains(&humanoid_state) {
        return 0;
    }
    let accepted = live.set_character_pose_with_state_at(
        root_key,
        [position[0], position[1], position[2]],
        [rotation[0], rotation[1], rotation[2], rotation[3], rotation[4],
         rotation[5], rotation[6], rotation[7], rotation[8]],
        [velocity[0], velocity[1], velocity[2]],
        grounded != 0,
        humanoid_state as u8,
        std::time::Instant::now(),
    );
    if accepted { 1 } else { 0 }
}

/// Revoke the published character pose immediately (same call v9 makes
/// when the editor/client no longer owns the character).
#[no_mangle]
pub extern "C" fn rove_bridge_clear_character_pose(handle: *mut RoveBridge) {
    if handle.is_null() {
        return;
    }
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &*handle };
    if let Some(live) = bridge.live.as_ref() {
        live.clear_character_pose();
    }
}

/// Queue one humanoid-state change (jump/land/etc.) for the session, the
/// same queue v9's frame driver drains into `queue_humanoid_state`.
/// Returns 0 queued, -1 bad handle/arguments, -2 a C string was not valid
/// UTF-8, -3 the queue rejected it (e.g. an over-long wire id).
#[no_mangle]
pub extern "C" fn rove_bridge_queue_humanoid_state(
    handle: *mut RoveBridge,
    humanoid_wire_id: *const c_char,
    root_wire_id: *const c_char,
    state: u32,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let humanoid = match cstr_owned(humanoid_wire_id) {
        Ok(Some(v)) => v,
        Ok(None) => return -1,
        Err(()) => return -2,
    };
    let root = match cstr_owned(root_wire_id) {
        Ok(Some(v)) => v,
        Ok(None) => return -1,
        Err(()) => return -2,
    };
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &*handle };
    let Some(live) = bridge.live.as_ref() else {
        return -1;
    };
    match live.queue_humanoid_state(humanoid, root, state) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// Take one budgeted replication chunk as a JSON string the caller frees
/// with `rove_bridge_free_string`: {"actions":[...],
/// "initial_world_tag":bool, "completed":bool}. `completed` is true when
/// this chunk drained the rest of its wire batch; `initial_world_tag`
/// then carries that batch's tag-13 marker. Returns null when nothing is
/// pending, `max_actions <= 0`, or the handle is bad. The deadline is a
/// short internal budget (the take itself is a queue lock + drain, so it
/// never waits on the network).
#[no_mangle]
pub extern "C" fn rove_bridge_take_chunk_json(
    handle: *mut RoveBridge,
    max_actions: c_int,
) -> *mut c_char {
    if handle.is_null() || max_actions <= 0 {
        return ptr::null_mut();
    }
    // SAFETY: handle came from rove_bridge_create and is alive.
    let bridge = unsafe { &*handle };
    let Some(live) = bridge.live.as_ref() else {
        return ptr::null_mut();
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(10);
    let Some(chunk) = live.take_replication_chunk(deadline, max_actions as usize) else {
        return ptr::null_mut();
    };
    let (completed, initial_world_tag) = match &chunk.completed {
        Some((_, tag)) => (true, *tag),
        None => (false, false),
    };
    let doc = serde_json::json!({
        "actions": chunk.actions,
        "initial_world_tag": initial_world_tag,
        "completed": completed,
    });
    match serde_json::to_string(&doc) {
        Ok(text) => CString::new(text).map_or(ptr::null_mut(), |c| c.into_raw()),
        Err(_) => ptr::null_mut(),
    }
}


/// Download one asset (mesh/texture bytes) for the C++ AssetCache.
/// Authenticated through the same account session path the join uses
/// (`set_place_context` + `download_asset_typed`), falling back to the
/// anonymous public delivery for unversioned public assets only.
/// `version == 0` means none. Returns 1 ok (buffer via out_ptr/out_len,
/// freed with rove_bridge_free_asset_bytes), -1 null handle/out,
/// -2 asset id 0, -3 no usable session, -4 download failed.
#[no_mangle]
pub extern "C" fn rove_bridge_fetch_asset(
    handle: *mut RoveBridge,
    asset_id: u64,
    version: u64,
    place_id: u64,
    out_ptr: *mut *mut u8,
    out_len: *mut u64,
) -> c_int {
    if handle.is_null() || out_ptr.is_null() || out_len.is_null() {
        return -1;
    }
    if asset_id == 0 {
        return -2;
    }
    // SAFETY: handle came from rove_bridge_create and destroy() waits on
    // fetch_gate, which the C++ side also holds around this call.
    let bridge = unsafe { &*handle };
    let _gate = bridge.fetch_gate.lock();
    let version = if version == 0 { None } else { Some(version) };
    rustudio_account::session::set_place_context(place_id);
    let downloader = {
        let mut state = bridge.fetch_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.session.is_none() {
            let cookie = match bridge.cookie.as_deref().and_then(rustudio_account::Cookie::new) {
                Some(c) => c,
                None => return -3,
            };
            match rustudio_account::Session::validate(cookie) {
                Ok(session) => state.session = Some(session),
                Err(_) => return -3,
            }
        }
        state.session.as_ref().map(|s| s.downloader())
    };
    let downloader = match downloader {
        Some(d) => d,
        None => return -3,
    };
    let bytes = downloader
        .download_asset_typed(asset_id, version)
        .or_else(|_| {
            if version.is_none() {
                rustudio_account::api::public_asset_typed(asset_id)
            } else {
                downloader.download_asset_typed(asset_id, version)
            }
        });
    let mut bytes = match bytes {
        Ok(b) => b,
        Err(_) => return -4,
    };
    if bytes.is_empty() {
        return -4;
    }
    let len = bytes.len() as u64;
    let ptr = bytes.as_mut_ptr();
    std::mem::forget(bytes);
    unsafe {
        *out_ptr = ptr;
        *out_len = len;
    }
    1
}

/// Free a buffer returned by rove_bridge_fetch_asset.
#[no_mangle]
pub extern "C" fn rove_bridge_free_asset_bytes(ptr: *mut u8, len: u64) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: ptr/len came from a Vec<u8> leaked by rove_bridge_fetch_asset.
    unsafe {
        drop(Vec::from_raw_parts(ptr, len as usize, len as usize));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_world::Redirect;
    use std::ffi::CStr as StdCStr;

    fn take(handle: *mut RoveBridge) -> (c_int, u64, c_int, Option<String>) {
        let (mut place, mut has, mut code) = (0u64, 0 as c_int, ptr::null_mut());
        let rc = rove_bridge_take_redirect(handle, &mut place, &mut has, &mut code);
        let text = if code.is_null() {
            None
        } else {
            // SAFETY: bridge allocated this string for the caller.
            let s = unsafe { StdCStr::from_ptr(code) }.to_str().unwrap().to_owned();
            rove_bridge_free_string(code);
            Some(s)
        };
        (rc, place, has, text)
    }

    #[test]
    fn null_handles_are_safe() {
        assert_eq!(rove_bridge_running(ptr::null_mut()), 0);
        assert_eq!(rove_bridge_pending(ptr::null_mut()), 0);
        assert_eq!(rove_bridge_join(ptr::null_mut(), 123, 0, ptr::null(), ptr::null()), -1);
        rove_bridge_destroy(ptr::null_mut());
        rove_bridge_free_string(ptr::null_mut());
        rove_bridge_request_stop(ptr::null_mut());
    }

    #[test]
    fn create_join_rejects_zero_place() {
        let handle = rove_bridge_create();
        assert!(!handle.is_null());
        assert_eq!(rove_bridge_running(handle), 0);
        assert_eq!(take(handle).0, 0);
        assert_eq!(rove_bridge_join(handle, 0, 0, ptr::null(), ptr::null()), -2);
        rove_bridge_destroy(handle);
    }

    #[test]
    fn redirect_with_target_roundtrips_once() {
        let handle = rove_bridge_create();
        // Seed the same handover a real `start_live*` call would publish on.
        unsafe { (*handle).live = Some(LiveWorld::new()) };
        let live = unsafe { (*handle).live.as_ref().unwrap() };
        live.publish_redirect(Redirect {
            place_id: Some(456),
            reserved_server_access_code: Some("sea-code".to_owned()),
            ..Default::default()
        });
        let (rc, place, has, code) = take(handle);
        assert_eq!((rc, place, has), (1, 456, 1));
        assert_eq!(code.as_deref(), Some("sea-code"));
        assert_eq!(take(handle).0, 0, "redirect is consumed once");
        rove_bridge_destroy(handle);
    }

    #[test]
    fn bare_redirect_has_no_target() {
        let handle = rove_bridge_create();
        unsafe { (*handle).live = Some(LiveWorld::new()) };
        let live = unsafe { (*handle).live.as_ref().unwrap() };
        live.publish_redirect(Redirect::connection_closed("closed", Some(1006)));
        let (rc, _place, has, code) = take(handle);
        assert_eq!((rc, has), (1, 0));
        assert_eq!(code, None);
        rove_bridge_destroy(handle);
    }

    fn take_chunk(handle: *mut RoveBridge, max_actions: c_int) -> Option<serde_json::Value> {
        let ptr = rove_bridge_take_chunk_json(handle, max_actions);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: bridge allocated this string for the caller.
        let text = unsafe { StdCStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        rove_bridge_free_string(ptr);
        serde_json::from_str(&text).ok()
    }

    #[test]
    fn chunk_json_null_without_live_or_budget() {
        let handle = rove_bridge_create();
        assert!(take_chunk(handle, 16).is_none(), "no live world yet");
        assert!(take_chunk(handle, 0).is_none(), "zero budget takes nothing");
        assert!(take_chunk(ptr::null_mut(), 16).is_none(), "null handle");
        rove_bridge_destroy(handle);
    }

    #[test]
    fn chunk_json_splits_batch_and_carries_tag() {
        use crate::live_world::Counters;
        let handle = rove_bridge_create();
        unsafe { (*handle).live = Some(LiveWorld::new()) };
        let live = unsafe { (*handle).live.as_ref().unwrap() };
        let actions = vec![
            serde_json::json!({"kind": "create", "id": "1:2"}),
            serde_json::json!({"kind": "create", "id": "1:3"}),
            serde_json::json!({"kind": "set", "id": "1:3"}),
        ];
        live.publish_with_initial_tag(actions, Counters::default(), true);

        let first = take_chunk(handle, 2).expect("first chunk");
        assert_eq!(first["actions"].as_array().unwrap().len(), 2);
        assert_eq!(first["actions"][0]["kind"], "create");
        assert_eq!(first["completed"], false);
        assert_eq!(first["initial_world_tag"], false, "tag arrives with the tail");

        let second = take_chunk(handle, 2).expect("second chunk");
        assert_eq!(second["actions"].as_array().unwrap().len(), 1);
        assert_eq!(second["actions"][0]["kind"], "set");
        assert_eq!(second["completed"], true);
        assert_eq!(second["initial_world_tag"], true);

        assert!(take_chunk(handle, 2).is_none(), "queue drained");
        rove_bridge_destroy(handle);
    }

    #[test]
    fn character_pose_roundtrips_and_clears() {
        let handle = rove_bridge_create();
        unsafe { (*handle).live = Some(LiveWorld::new()) };
        let live = unsafe { (*handle).live.as_ref().unwrap() };
        let pos = [1.0f32, 2.0, 3.0];
        let rot = [1.0f64, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let vel = [0.0f64, -4.0, 0.5];
        let root_key = (3u64 << 32) | 17;
        assert_eq!(rove_bridge_set_character_pose(handle, root_key, pos.as_ptr(), rot.as_ptr(), vel.as_ptr(), 1, 8), 1);
        let pose = live.character_pose().expect("pose published");
        assert_eq!(pose.root, root_key);
        assert_eq!(pose.position, [1.0, 2.0, 3.0]);
        assert_eq!(pose.humanoid_state, 8, "explicit state byte rides the pose");
        assert_eq!(rove_bridge_set_character_pose(handle, 0, pos.as_ptr(), rot.as_ptr(), vel.as_ptr(), 1, 8), 0, "root 0 rejected");
        assert_eq!(rove_bridge_set_character_pose(ptr::null_mut(), root_key, pos.as_ptr(), rot.as_ptr(), vel.as_ptr(), 1, 8), 0);
        assert_eq!(rove_bridge_set_character_pose(handle, root_key, ptr::null(), rot.as_ptr(), vel.as_ptr(), 1, 8), 0);
        assert_eq!(rove_bridge_set_character_pose(handle, root_key, pos.as_ptr(), rot.as_ptr(), vel.as_ptr(), 1, 99), 0, "impossible state byte rejected");
        rove_bridge_clear_character_pose(handle);
        assert!(live.character_pose().is_none(), "cleared pose is gone");
        rove_bridge_clear_character_pose(ptr::null_mut());
        rove_bridge_destroy(handle);
    }

    #[test]
    fn humanoid_state_queue_codes() {
        let handle = rove_bridge_create();
        unsafe { (*handle).live = Some(LiveWorld::new()) };
        let hum = CString::new("1:3").unwrap();
        let root = CString::new("1:4").unwrap();
        assert_eq!(rove_bridge_queue_humanoid_state(handle, hum.as_ptr(), root.as_ptr(), 8), 0);
        assert_eq!(rove_bridge_queue_humanoid_state(ptr::null_mut(), hum.as_ptr(), root.as_ptr(), 8), -1);
        assert_eq!(rove_bridge_queue_humanoid_state(handle, ptr::null(), root.as_ptr(), 8), -1);
        let bad = [0xffu8, 0];
        assert_eq!(rove_bridge_queue_humanoid_state(handle, bad.as_ptr() as *const c_char, root.as_ptr(), 8), -2);
        let long_id = CString::new("x".repeat(33)).unwrap();
        assert_eq!(rove_bridge_queue_humanoid_state(handle, long_id.as_ptr(), root.as_ptr(), 8), -3, "queue rejects over-long ids");
        rove_bridge_destroy(handle);
    }
}
