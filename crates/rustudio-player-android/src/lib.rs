//! Standalone NativeActivity wrapper for rustudio-player. This crate does not
//! link the root `rustudio` application or initialize RustudioApp.

#[cfg(target_os = "android")]
use std::ffi::c_void;

#[cfg(target_os = "android")]
unsafe extern "C" {
    fn ANativeActivity_onCreate(activity: *mut c_void, saved_state: *const c_void, saved_state_size: usize);
}

/// Entry named by android.app.func_name in manifest.yaml.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rove_player_on_create(
    activity: *mut c_void,
    saved_state: *const c_void,
    saved_state_size: usize,
) {
    // SAFETY: the Android framework supplies these NativeActivity arguments.
    unsafe { ANativeActivity_onCreate(activity, saved_state, saved_state_size) };
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );
    rustudio_player::android_app::run(app);
}
