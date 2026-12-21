//! The system WebView behind WebViewService: `WebViewBridge` (in the
//! same dex as ImeBridge, tools/android/build-dex.sh) holds one
//! android.webkit.WebView over the native surface; the engine's
//! WebViewService arms drive it through the host registered in
//! [`install`], and page JavaScript calls queue into [`JS_CALLS`] (from
//! the Java bridge thread) for the engine's per-frame pump
//! (services::step fires WebViewService.OnJavaScriptCall).
//!
//! Until the dex is rebuilt with WebViewBridge in it (build-dex.sh with
//! an SDK + JDK), the class load fails here, no host is registered and
//! WebViewService.IsAvailable stays false, as before.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

use jni::objects::{Global, JClass, JString, JValue};
use jni::sys::jboolean;
use jni::{EnvUnowned, jni_sig, jni_str};

use super::jni::{with_activity, with_env};

/// The Java side, compiled by tools/android/build-dex.sh (the same dex
/// as ImeBridge; the class is looked up by name, so an older dex
/// without it simply fails to load, above).
const DEX: &[u8] = include_bytes!("../../assets/android/ImeBridge.dex");
const CLASS: &str = "dev.rustudio.studio.WebViewBridge";

static CLASS_REF: OnceLock<Option<Global<JClass<'static>>>> = OnceLock::new();
/// `WebViewService.OnJavaScriptCall` contents queued by page JS.
static JS_CALLS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

pub fn install() {
    let loaded = CLASS_REF.get_or_init(|| match load_class() {
        Ok(class) => {
            let attached = with_activity(|env, activity| {
                env.call_static_method(&class, jni_str!("attach"), jni_sig!("(Landroid/app/Activity;)V"), &[JValue::Object(activity)])?;
                Ok(())
            });
            match attached {
                Ok(()) => {
                    log::info!("webview: bridge loaded");
                    Some(class)
                }
                Err(e) => {
                    log::error!("webview: the bridge couldn't attach ({e}): WebViewService stays unavailable");
                    None
                }
            }
        }
        Err(e) => {
            log::error!("webview: the bridge's class couldn't be loaded ({e}): WebViewService stays unavailable");
            None
        }
    });
    if loaded.is_some() {
        rustudio_engine::runtime::domains::services::set_webview_host(Arc::new(Host));
    }
}

fn load_class() -> Result<Global<JClass<'static>>, String> {
    with_activity(|env, activity| {
        let parent = env.call_method(activity, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?.l()?;
        // SAFETY: DEX is a 'static slice; the buffer is read by the class
        // loader's constructor, which copies what it needs.
        let buffer = unsafe { env.new_direct_byte_buffer(DEX.as_ptr().cast_mut(), DEX.len())? };
        let loader = env.new_object(
            jni_str!("dalvik/system/InMemoryDexClassLoader"),
            jni_sig!("(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V"),
            &[JValue::Object(&buffer), JValue::Object(&parent)],
        )?;
        let name = env.new_string(CLASS)?;
        let class = env
            .call_method(&loader, jni_str!("loadClass"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"), &[JValue::Object(&name)])?
            .l()?;
        let class = env.as_cast::<JClass>(&class)?;
        // SAFETY: the signature matches `native_on_js_call`'s parameters
        // (a static method: EnvUnowned, the class, then the arguments).
        let methods = [
            unsafe { jni::NativeMethod::from_raw_parts(jni_str!("nativeOnJsCall"), jni_str!("(Ljava/lang/String;)V"), native_on_js_call as *mut c_void) },
        ];
        // SAFETY: as above; the class stays loaded (a global reference is
        // taken below) for as long as the function exists.
        unsafe { env.register_native_methods(&*class, &methods)? };
        env.new_global_ref(&*class)
    })
}

/// `WebViewBridge.nativeOnJsCall`: page JS called
/// `RobloxWebView.postMessage(content)` (on the bridge thread);
/// queued for the engine's pump.
unsafe extern "system" fn native_on_js_call<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    content: JString<'l>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let content: String = if content.is_null() { String::new() } else { content.try_to_string(env)? };
        if let Ok(mut q) = JS_CALLS.lock() {
            q.push_back(content);
        }
        Ok(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
}

struct Host;

fn class() -> Option<&'static Global<JClass<'static>>> {
    match CLASS_REF.get() {
        Some(Some(class)) => Some(class),
        _ => None,
    }
}

impl rustudio_engine::runtime::domains::services::WebViewHost for Host {
    fn available(&self) -> bool {
        class().is_some()
    }

    fn open(&self, url: &str, visible: bool) {
        let Some(class) = class() else { return };
        let r = with_env(|env| {
            let jurl = env.new_string(url)?;
            env.call_static_method(
                class,
                jni_str!("open"),
                jni_sig!("(Ljava/lang/String;Z)V"),
                &[JValue::Object(&jurl), JValue::Bool(visible as jboolean)],
            )?;
            Ok(())
        });
        if let Err(e) = r {
            log::warn!("webview: open failed: {e}");
        }
    }

    fn load_url(&self, url: &str) {
        let Some(class) = class() else { return };
        let r = with_env(|env| {
            let jurl = env.new_string(url)?;
            env.call_static_method(class, jni_str!("loadUrl"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&jurl)])?;
            Ok(())
        });
        if let Err(e) = r {
            log::warn!("webview: load failed: {e}");
        }
    }

    fn set_visible(&self, visible: bool) {
        let Some(class) = class() else { return };
        let r = with_env(|env| {
            env.call_static_method(class, jni_str!("setVisible"), jni_sig!("(Z)V"), &[JValue::Bool(visible as jboolean)])?;
            Ok(())
        });
        if let Err(e) = r {
            log::warn!("webview: setVisible failed: {e}");
        }
    }

    fn close(&self) {
        let Some(class) = class() else { return };
        let r = with_env(|env| {
            env.call_static_method(class, jni_str!("close"), jni_sig!("()V"), &[])?;
            Ok(())
        });
        if let Err(e) = r {
            log::warn!("webview: close failed: {e}");
        }
    }

    fn take_js_calls(&self) -> Vec<String> {
        JS_CALLS.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default()
    }
}
