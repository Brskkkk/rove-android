//! Android device glue for the standalone player: the JNI helpers the
//! IME bridge needs (`with_env` / `with_activity`, moved from the
//! editor's `src/android/jni.rs` — the editor's module can't be used
//! here: the player must not depend on the Studio app crate, and the
//! editor's jni.rs pulls in editor-only services) and the soft
//! keyboard's bridging view (`ime`, the same Java bridge the editor
//! loads, so composed/swiped words and emoji reach game TextBoxes).
//!
//! The activity handle: `run` in `android_app` stores the
//! `AndroidApp` here before eframe starts, exactly as the editor's
//! `android/mod.rs` does.

pub mod ime;

use std::sync::OnceLock;

use jni::objects::JObject;
use jni::{Env, JavaVM};

pub type Result<T> = std::result::Result<T, String>;

/// The running activity's handle (set by `android_app::run`).
static APP: OnceLock<android_activity::AndroidApp> = OnceLock::new();

pub fn set_app(app: android_activity::AndroidApp) {
    let _ = APP.set(app);
}

pub fn app() -> Option<&'static android_activity::AndroidApp> {
    APP.get()
}

fn vm() -> Result<JavaVM> {
    // jni's process-wide singleton is per jni-rs version: android-activity
    // registers the VM with its own copy of the crate, so the first call
    // here registers it with this one from the pointer AndroidApp carries.
    if let Ok(vm) = JavaVM::singleton() {
        return Ok(vm);
    }
    let app = app().ok_or("no AndroidApp yet")?;
    let ptr = app.vm_as_ptr();
    if ptr.is_null() {
        return Err("no JavaVM".into());
    }
    // SAFETY: the JavaVM NativeActivity was created in; it outlives the
    // process, and JavaVM::from_raw only stores the pointer.
    Ok(unsafe { JavaVM::from_raw(ptr.cast()) })
}

/// Runs `f` with this thread attached to the JVM (a local frame of its own;
/// a pending Java exception becomes the error). The exception is caught
/// and cleared here, and the error names it (`SecurityException: ...`):
/// left pending it would fail every JNI call made on this thread after
/// it — the player's thread never returns to Java to throw it — and on
/// the Java main thread it would be thrown out of the Looper and end the
/// process.
pub fn with_env<T>(f: impl FnOnce(&mut Env) -> jni::errors::Result<T>) -> Result<T> {
    vm()?
        .attach_current_thread(|env| {
            let r = f(env);
            if env.exception_check() {
                if let Err(e) = env.exception_catch() {
                    return Err(e);
                }
            }
            r
        })
        .map_err(|e: jni::errors::Error| match e {
            jni::errors::Error::CaughtJavaException { name, msg, .. } => format!("{name}: {msg}"),
            e => e.to_string(),
        })
}

/// Runs `f` with the Activity (a borrowed reference to the one
/// android-activity keeps alive for the lifetime of `AndroidApp`).
pub fn with_activity<T>(f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<T>) -> Result<T> {
    let app = app().ok_or("no AndroidApp yet")?;
    let raw: jni::sys::jobject = app.activity_as_ptr().cast();
    if raw.is_null() {
        return Err("the Activity is gone".into());
    }
    // SAFETY: a valid global reference, held by AndroidApp for as long as
    // `app()` hands it out.
    unsafe { with_java_activity(raw, f) }
}

/// Runs `f` with the Java Activity `raw` refers to, on this thread.
///
/// # Safety
/// `raw` must be a live JNI reference (global, or local to this thread) to
/// an `android.app.Activity`; it is borrowed, never deleted.
pub unsafe fn with_java_activity<T>(
    raw: jni::sys::jobject,
    f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<T>,
) -> Result<T> {
    with_env(|env| {
        // SAFETY: the caller's live reference; Cast never deletes it.
        let activity = unsafe { env.as_cast_raw::<JObject>(&raw)? };
        f(env, &activity)
    })
}
