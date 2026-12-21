package dev.rustudio.studio;

import android.app.Activity;
import android.view.View;
import android.view.ViewGroup;
import android.webkit.JavascriptInterface;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

/**
 * The system WebView behind WebViewService: one android.webkit.WebView
 * added to the NativeActivity's decor view, shown over the native
 * surface. The static entry points are called from Rust (any thread)
 * and hop to the UI thread themselves. Page JavaScript reaches native
 * code through the "RobloxWebView" JavascriptInterface:
 * {@code RobloxWebView.postMessage(content)} lands in
 * {@link #nativeOnJsCall}, on a WebView bridge thread, so the Rust side
 * only queues it there. Compiled into assets/android/ImeBridge.dex by
 * tools/android/build-dex.sh alongside ImeBridge.
 */
public final class WebViewBridge {
    private static Activity activity;
    private static WebView view;

    private WebViewBridge() {
    }

    /** WebViewService.OnJavaScriptCall's content, from page JS. */
    private static native void nativeOnJsCall(String content);

    private static final class Bridge {
        @JavascriptInterface
        public void postMessage(String content) {
            nativeOnJsCall(content);
        }
    }

    private static void onUi(Runnable r) {
        Activity a = activity;
        if (a != null) {
            a.runOnUiThread(r);
        }
    }

    public static void attach(Activity a) {
        activity = a;
    }

    private static void ensureView() {
        if (view != null || activity == null) {
            return;
        }
        view = new WebView(activity);
        WebSettings settings = view.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        view.addJavascriptInterface(new Bridge(), "RobloxWebView");
        view.setWebViewClient(new WebViewClient() {
            @Override
            public void onPageFinished(WebView v, String url) {
                // A stable handle for page scripts to call back into
                // native code (the interface object itself is replaced
                // by some pages' frameworks less often than expected).
                v.evaluateJavascript(
                        "window.__roveWebViewPost = function(m) { RobloxWebView.postMessage(m); };",
                        null);
            }
        });
        ViewGroup decor = (ViewGroup) activity.getWindow().getDecorView();
        decor.addView(view, new ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));
    }

    public static void open(final String url, final boolean visible) {
        onUi(new Runnable() {
            @Override
            public void run() {
                ensureView();
                if (view == null) {
                    return;
                }
                view.setVisibility(visible ? View.VISIBLE : View.GONE);
                if (url != null && !url.isEmpty()) {
                    view.loadUrl(url);
                }
            }
        });
    }

    public static void loadUrl(final String url) {
        onUi(new Runnable() {
            @Override
            public void run() {
                ensureView();
                if (view != null && url != null && !url.isEmpty()) {
                    view.setVisibility(View.VISIBLE);
                    view.loadUrl(url);
                }
            }
        });
    }

    public static void setVisible(final boolean visible) {
        onUi(new Runnable() {
            @Override
            public void run() {
                if (view != null) {
                    view.setVisibility(visible ? View.VISIBLE : View.GONE);
                }
            }
        });
    }

    public static void close() {
        onUi(new Runnable() {
            @Override
            public void run() {
                if (view == null) {
                    return;
                }
                ViewGroup parent = (ViewGroup) view.getParent();
                if (parent != null) {
                    parent.removeView(view);
                }
                view.destroy();
                view = null;
            }
        });
    }
}
