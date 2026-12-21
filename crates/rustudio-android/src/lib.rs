//! The Android app around the rustudio library.
//!
//! `NativeActivity` (declared in manifest.yaml, `android.app.lib_name` =
//! `rustudio_android`) dlopens this library and calls the entry point its
//! `android.app.func_name` meta-data names: [`rustudio_on_create`] here. It
//! hands the activity to android-activity's own `ANativeActivity_onCreate`
//! (the glue, which runs [`android_main`] on its own thread with the
//! `AndroidApp` handle) and then wraps the activity's `onDestroy`
//! (`rustudio::android::lifecycle`), which needs the `ANativeActivity`
//! itself: `AndroidApp` only gives out the Java `Activity` reference.
//! Everything after that is `rustudio::android::run`. An activity created
//! while that one runs (a VIEW intent from a file manager: a new instance
//! per intent) never reaches the glue: `rustudio::android::intent` hands
//! its file to the running editor and finishes it.
//!
//! On every other target this crate is empty (see Cargo.toml).

#[cfg(target_os = "android")]
use std::ffi::c_void;

#[cfg(target_os = "android")]
unsafe extern "C" {
    /// android-activity's glue entry (`native_activity::glue`), exported
    /// from this same library.
    fn ANativeActivity_onCreate(activity: *mut c_void, saved_state: *const c_void, saved_state_size: usize);
}

/// The activity's native entry point (`android.app.func_name` in
/// manifest.yaml): the same signature as `ANativeActivity_onCreate`.
///
/// # Safety
/// Called by the framework (NativeActivity.loadNativeCode) on the Java
/// main thread with the live `ANativeActivity` and its saved state.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rustudio_on_create(activity: *mut c_void, saved_state: *const c_void, saved_state_size: usize) {
    // SAFETY: the framework's arguments, passed on unchanged; the glue has
    // filled `activity->callbacks` when it returns, and no callback can
    // run before this returns (they share the main thread).
    unsafe {
        if rustudio::android::intent::second_activity(activity) {
            return;
        }
        ANativeActivity_onCreate(activity, saved_state, saved_state_size);
        rustudio::android::lifecycle::hook(activity);
    }
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: rustudio::android::AndroidApp) {
    rustudio::android::run(app);
}

/// ARM32 (armv7) Android shims for the libgcc/compiler-rt runtime helpers
/// luaur-code-gen references: `flush_instruction_cache_mut` calls
/// `__clear_cache` and `create_block_unwind_info` calls `__register_frame`.
/// On aarch64 the flush is inline asm and the NDK's libc++abi provides
/// `__register_frame`, so the arm64 APK links; on arm32 neither symbol is
/// provided and `-Wl,--no-undefined` (build.rs) fails the link with both
/// undefined (ld.lld, referencing luaur_code_gen cgu.08).
///
/// Neither is reachable at runtime on arm32: luaur-code-gen's `Arch` is
/// X64/A64 only, so no native code is ever emitted (hence no cache to flush
/// and no JIT eh_frame to register) — the definitions exist to satisfy the
/// link. `__clear_cache` is still implemented for real, via the kernel
/// `cacheflush` syscall (ARM private syscall 0x0f0002, args
/// `(addr, len, flags)` in r0/r1/r2 with the number in r7 — the same call
/// compiler-rt's own `__clear_cache` makes), in case a future ARM32 emitter
/// ever calls it.
#[cfg(all(target_os = "android", target_arch = "arm"))]
#[allow(dead_code)]
mod arm32_codegen_shims {
    use std::ffi::c_void;

    /// `void __clear_cache(void *begin, void *end)`: clean the data cache
    /// and invalidate the instruction cache over `[begin, end)`.
    #[unsafe(no_mangle)]
    pub extern "C" fn __clear_cache(begin: *mut c_void, end: *mut c_void) {
        let begin = begin as usize;
        let end = end as usize;
        if end <= begin {
            return;
        }
        let len = end - begin;
        // SAFETY: `svc 0` with r7 = __NR_cacheflush (0x0f0002) is the ARM
        // Linux cacheflush syscall; r0/r1/r2 are its (addr, len, flags=0)
        // arguments and r0 receives the result, which is ignored (a failed
        // flush can only matter to code that emitted JIT code, which arm32
        // never does — see the module docs). r7 is the frame pointer on
        // ARM EABI, so Rust refuses it as an asm operand: it is saved,
        // loaded with the syscall number, and restored inside the template,
        // leaving the frame pointer exactly as the compiler expects.
        unsafe {
            core::arch::asm!(
                "push {{r7}}",
                "mov r7, {nr}",
                "svc 0",
                "pop {{r7}}",
                inlateout("r0") begin => _,
                inlateout("r1") len => _,
                inlateout("r2") 0usize => _,
                nr = in(reg) 0x0f_0002usize,
            );
        }
    }

    /// `void __register_frame(const void *begin)`: register one `.eh_frame`
    /// FDE with the unwinder. No-op here — see the module docs: on arm32
    /// there is no JIT code whose frames could be registered.
    #[unsafe(no_mangle)]
    pub extern "C" fn __register_frame(_begin: *const c_void) {}
}
