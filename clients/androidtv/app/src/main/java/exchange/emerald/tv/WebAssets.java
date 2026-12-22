package exchange.emerald.tv;

import android.content.Context;
import android.webkit.WebResourceResponse;

import androidx.annotation.NonNull;
import androidx.annotation.Nullable;
import androidx.webkit.WebViewAssetLoader;

import java.io.IOException;
import java.io.InputStream;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;

/**
 * Serves the bundled web client (assets/web/) at
 * https://appassets.androidplatform.net/web/. A real https origin, so the page
 * gets the same CORS, cookie, storage and ES-module behaviour it has on the
 * web; file:// would break all four.
 *
 * A path that is not a file and has no extension is a client-side route
 * (history.pushState, then a reload): answer with index.html.
 */
final class WebAssets implements WebViewAssetLoader.PathHandler {
    static final String ORIGIN = "https://" + WebViewAssetLoader.DEFAULT_DOMAIN;
    static final String PATH = "/web/";
    static final String START_URL = ORIGIN + PATH + "index.html";

    private static final Map<String, String> MIME = new HashMap<>();

    static {
        MIME.put("html", "text/html");
        MIME.put("js", "text/javascript");
        MIME.put("mjs", "text/javascript");
        MIME.put("css", "text/css");
        MIME.put("json", "application/json");
        MIME.put("map", "application/json");
        MIME.put("wasm", "application/wasm");
        MIME.put("svg", "image/svg+xml");
        MIME.put("png", "image/png");
        MIME.put("jpg", "image/jpeg");
        MIME.put("jpeg", "image/jpeg");
        MIME.put("webp", "image/webp");
        MIME.put("gif", "image/gif");
        MIME.put("ico", "image/x-icon");
        MIME.put("woff", "font/woff");
        MIME.put("woff2", "font/woff2");
        MIME.put("ttf", "font/ttf");
        MIME.put("mp4", "video/mp4");
        MIME.put("webm", "video/webm");
        MIME.put("vtt", "text/vtt");
        MIME.put("txt", "text/plain");
    }

    private final Context context;

    WebAssets(Context context) {
        this.context = context.getApplicationContext();
    }

    static WebViewAssetLoader loader(Context context) {
        return new WebViewAssetLoader.Builder().addPathHandler(PATH, new WebAssets(context)).build();
    }

    @Nullable
    @Override
    public WebResourceResponse handle(@NonNull String path) {
        String file = path.isEmpty() ? "index.html" : path;
        InputStream in = open(file);
        if (in == null && extension(file).isEmpty()) {
            file = "index.html";
            in = open(file);
        }
        if (in == null) return null; // not ours: the WebView reports a normal 404
        String mime = MIME.get(extension(file));
        boolean text = mime != null && (mime.startsWith("text/") || mime.equals("application/json"));
        return new WebResourceResponse(mime != null ? mime : "application/octet-stream", text ? "utf-8" : null, in);
    }

    private InputStream open(String file) {
        if (file.contains("..")) return null;
        try {
            return context.getAssets().open("web/" + file);
        } catch (IOException e) {
            return null;
        }
    }

    private static String extension(String file) {
        int slash = file.lastIndexOf('/');
        int dot = file.lastIndexOf('.');
        return dot > slash ? file.substring(dot + 1).toLowerCase(Locale.ROOT) : "";
    }
}
