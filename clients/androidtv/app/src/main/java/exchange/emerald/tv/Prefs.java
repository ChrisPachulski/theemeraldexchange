package exchange.emerald.tv;

import android.content.Context;
import android.content.SharedPreferences;

/** The one persisted setting: which server this TV talks to. */
final class Prefs {
    private static final String FILE = "emerald";
    private static final String KEY_SERVER_URL = "server_url";

    private Prefs() {}

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences(FILE, Context.MODE_PRIVATE);
    }

    /** The viewer's choice, else the build-time default, else null (first run). */
    static String getServerUrl(Context context) {
        String stored = ServerUrl.normalize(prefs(context).getString(KEY_SERVER_URL, null));
        return stored != null ? stored : ServerUrl.normalize(BuildConfig.DEFAULT_SERVER_URL);
    }

    static void setServerUrl(Context context, String normalized) {
        prefs(context).edit().putString(KEY_SERVER_URL, normalized).apply();
    }
}
