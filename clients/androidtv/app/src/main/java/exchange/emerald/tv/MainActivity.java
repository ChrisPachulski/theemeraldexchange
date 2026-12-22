package exchange.emerald.tv;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.webkit.CookieManager;
import android.webkit.JavascriptInterface;
import android.webkit.RenderProcessGoneDetail;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;

import androidx.webkit.WebViewAssetLoader;

/**
 * Full-screen WebView host for the bundled web client.
 *
 * Remote control: the WebView has focus, so D-pad, OK and the media keys reach
 * the page as ordinary DOM key events (ArrowLeft 37 ... Enter 13,
 * MediaPlayPause 179). Nothing is intercepted here except Back, which Android
 * never delivers to a page: it is forwarded as a cancelable keydown
 * (EmeraldTV.dispatchBack in emerald-platform.js); if the page does not claim
 * it, WebView history goes back, and at the root the activity finishes.
 */
public class MainActivity extends Activity {
    private WebView webView;
    private FrameLayout root;
    private View fullscreenView;
    private WebChromeClient.CustomViewCallback fullscreenCallback;
    private String serverUrl;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        serverUrl = Prefs.getServerUrl(this);
        if (serverUrl == null) {
            // First run: ask before loading anything.
            startActivity(new Intent(this, SetupActivity.class));
            finish();
            return;
        }
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        root = new FrameLayout(this);
        webView = new WebView(this);
        root.addView(webView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        setContentView(root);
        hideSystemBars();
        configure(webView);
        if (savedInstanceState == null || webView.restoreState(savedInstanceState) == null) {
            webView.loadUrl(WebAssets.START_URL);
        }
        webView.requestFocus();
    }

    @SuppressLint("SetJavaScriptEnabled")
    private void configure(WebView view) {
        // Hardware acceleration is on for the whole app (manifest); a WebView
        // needs it to composite <video> at all.
        WebSettings settings = view.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        // Autoplay: the player starts on a remote key press, which the WebView
        // does not always count as a user gesture.
        settings.setMediaPlaybackRequiresUserGesture(false);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        // Everything local comes through WebViewAssetLoader; no file:// at all.
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setUserAgentString(settings.getUserAgentString() + " EmeraldTV/" + BuildConfig.VERSION_NAME);
        view.setBackgroundColor(0xFF0E1612);
        view.setOverScrollMode(View.OVER_SCROLL_NEVER);

        // The session cookie belongs to the server's origin, the page to
        // appassets.androidplatform.net: to the WebView that is third-party.
        CookieManager cookies = CookieManager.getInstance();
        cookies.setAcceptCookie(true);
        cookies.setAcceptThirdPartyCookies(view, true);

        final WebViewAssetLoader assets = WebAssets.loader(this);
        final String serverOrigin = ServerUrl.origin(serverUrl);
        view.addJavascriptInterface(new Bridge(), "EmeraldNative");
        view.setWebViewClient(new WebViewClient() {
            @Override
            public WebResourceResponse shouldInterceptRequest(WebView v, WebResourceRequest request) {
                return assets.shouldInterceptRequest(request.getUrl());
            }

            @Override
            public boolean shouldOverrideUrlLoading(WebView v, WebResourceRequest request) {
                return blocked(request.getUrl());
            }

            @Override
            @SuppressWarnings("deprecation") // the only overload called before API 24
            public boolean shouldOverrideUrlLoading(WebView v, String url) {
                return blocked(Uri.parse(url));
            }

            // Top-level navigation stays inside the app: the bundled UI, or the
            // configured server (a hosted sign-in redirect). Anything else is
            // dropped; it would otherwise inherit EmeraldNative.
            private boolean blocked(Uri url) {
                String origin = url.getScheme() + "://" + url.getAuthority();
                return !(WebAssets.ORIGIN.equals(origin) || origin.equals(serverOrigin));
            }

            @Override
            public boolean onRenderProcessGone(WebView v, RenderProcessGoneDetail detail) {
                // The renderer was killed (low memory on a stick): start over
                // instead of taking the whole app down with it.
                recreate();
                return true;
            }
        });
        view.setWebChromeClient(new WebChromeClient() {
            // element.requestFullscreen() from the player.
            @Override
            public void onShowCustomView(View custom, CustomViewCallback callback) {
                if (fullscreenView != null) {
                    callback.onCustomViewHidden();
                    return;
                }
                fullscreenView = custom;
                fullscreenCallback = callback;
                root.addView(custom, new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
                webView.setVisibility(View.GONE);
            }

            @Override
            public void onHideCustomView() {
                leaveFullscreen();
            }
        });
    }

    private boolean leaveFullscreen() {
        if (fullscreenView == null) return false;
        root.removeView(fullscreenView);
        fullscreenView = null;
        webView.setVisibility(View.VISIBLE);
        webView.requestFocus();
        if (fullscreenCallback != null) fullscreenCallback.onCustomViewHidden();
        fullscreenCallback = null;
        return true;
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (webView == null) return super.dispatchKeyEvent(event);
        if (event.getKeyCode() == KeyEvent.KEYCODE_BACK) {
            if (event.getAction() == KeyEvent.ACTION_UP && !event.isCanceled()) handleBack();
            return true;
        }
        if (event.getKeyCode() == KeyEvent.KEYCODE_MENU) {
            // The way back to the server screen that does not depend on the page.
            if (event.getAction() == KeyEvent.ACTION_UP) openSetup();
            return true;
        }
        return super.dispatchKeyEvent(event);
    }

    private void handleBack() {
        webView.evaluateJavascript(
                "(function(){try{return !!(window.EmeraldTV&&window.EmeraldTV.dispatchBack())}catch(e){return false}})()",
                claimed -> {
                    if ("true".equals(claimed) || isFinishing()) return;
                    if (leaveFullscreen()) return;
                    if (webView.canGoBack()) {
                        webView.goBack();
                    } else {
                        finish();
                    }
                });
    }

    private void openSetup() {
        startActivity(new Intent(this, SetupActivity.class));
        finish();
    }

    private void hideSystemBars() {
        getWindow().getDecorView().setSystemUiVisibility(
                View.SYSTEM_UI_FLAG_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                        | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus && webView != null) hideSystemBars();
    }

    @Override
    protected void onSaveInstanceState(Bundle outState) {
        super.onSaveInstanceState(outState);
        if (webView != null) webView.saveState(outState);
    }

    @Override
    protected void onPause() {
        // Home was pressed: stop decoding and the page's timers.
        if (webView != null) webView.onPause();
        super.onPause();
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (webView != null) {
            webView.onResume();
            webView.requestFocus();
        }
    }

    @Override
    protected void onDestroy() {
        if (webView != null) {
            root.removeView(webView);
            webView.destroy();
            webView = null;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) CookieManager.getInstance().flush();
        super.onDestroy();
    }

    /** window.EmeraldNative. Calls arrive on a WebView thread. */
    private final class Bridge {
        @JavascriptInterface
        public String getServerUrl() {
            return serverUrl;
        }

        @JavascriptInterface
        public void setServerUrl(String url) {
            String clean = ServerUrl.normalize(url);
            if (clean != null) Prefs.setServerUrl(MainActivity.this, clean);
        }

        @JavascriptInterface
        public void openSetup() {
            runOnUiThread(MainActivity.this::openSetup);
        }

        @JavascriptInterface
        public void exit() {
            runOnUiThread(MainActivity.this::finish);
        }

        @JavascriptInterface
        public String getAppVersion() {
            return BuildConfig.VERSION_NAME;
        }
    }
}
