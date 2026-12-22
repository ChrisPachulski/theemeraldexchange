package exchange.emerald.tv;

import java.net.URI;
import java.net.URISyntaxException;
import java.util.Locale;

/**
 * The server address a viewer types at first run. Pure Java (no Android
 * imports) so it is checked without an SDK: clients/androidtv/check-java.sh.
 */
public final class ServerUrl {
    private ServerUrl() {}

    /**
     * {@code https://host[:port][/prefix]} without a trailing slash, or null.
     * A bare host gets https://. Plain http is refused: the UI is served from
     * an https origin and the WebView blocks mixed content, so it could never
     * work.
     */
    public static String normalize(String raw) {
        if (raw == null) return null;
        String s = raw.trim();
        if (s.isEmpty()) return null;
        if (!s.contains("://")) s = "https://" + s;
        URI uri;
        try {
            uri = new URI(s);
        } catch (URISyntaxException e) {
            return null;
        }
        if (!"https".equalsIgnoreCase(uri.getScheme())) return null;
        String host = uri.getHost();
        if (host == null || host.isEmpty()) return null;
        if (uri.getRawUserInfo() != null || uri.getRawQuery() != null || uri.getRawFragment() != null) return null;
        StringBuilder out = new StringBuilder("https://").append(host.toLowerCase(Locale.ROOT));
        if (uri.getPort() != -1 && uri.getPort() != 443) out.append(':').append(uri.getPort());
        String path = uri.getRawPath() == null ? "" : uri.getRawPath();
        while (path.endsWith("/")) path = path.substring(0, path.length() - 1);
        return out.append(path).toString();
    }

    /** scheme://host[:port] of a normalized URL. */
    public static String origin(String normalized) {
        if (normalized == null) return null;
        int slash = normalized.indexOf('/', "https://".length());
        return slash < 0 ? normalized : normalized.substring(0, slash);
    }
}
