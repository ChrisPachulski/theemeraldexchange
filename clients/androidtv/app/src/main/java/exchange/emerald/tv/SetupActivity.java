package exchange.emerald.tv;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.view.inputmethod.EditorInfo;
import android.widget.Button;
import android.widget.EditText;
import android.widget.TextView;

import java.net.HttpURLConnection;
import java.net.URL;

/**
 * First run (and the Menu key later): which server does this TV talk to?
 * Plain framework widgets, so the D-pad moves focus without any extra code:
 * the field, Down to Connect, OK.
 */
public class SetupActivity extends Activity {
    private EditText field;
    private Button connect;
    private TextView status;
    /** The address a failed check already warned about; Connect again saves it. */
    private String unverified;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_setup);
        field = findViewById(R.id.server_url);
        connect = findViewById(R.id.connect);
        status = findViewById(R.id.status);

        String current = Prefs.getServerUrl(this);
        if (current != null) field.setText(current);
        connect.setOnClickListener(v -> submit());
        field.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId != EditorInfo.IME_ACTION_DONE) return false;
            connect.requestFocus();
            return false; // let the keyboard close
        });
    }

    private void submit() {
        final String url = ServerUrl.normalize(field.getText().toString());
        if (url == null) {
            status.setText(R.string.setup_invalid);
            field.requestFocus();
            return;
        }
        if (url.equals(unverified)) {
            save(url);
            return;
        }
        status.setText(getString(R.string.setup_checking, url));
        connect.setEnabled(false);
        new Thread(() -> {
            final boolean ok = reachable(url);
            runOnUiThread(() -> {
                if (isFinishing()) return;
                connect.setEnabled(true);
                connect.requestFocus();
                if (ok) {
                    save(url);
                } else {
                    unverified = url;
                    status.setText(R.string.setup_unreachable);
                }
            });
        }, "emerald-setup-check").start();
    }

    /** GET /api/health: public, answers 200 when the gateway is up. */
    private static boolean reachable(String url) {
        HttpURLConnection connection = null;
        try {
            connection = (HttpURLConnection) new URL(url + "/api/health").openConnection();
            connection.setConnectTimeout(6000);
            connection.setReadTimeout(6000);
            connection.setInstanceFollowRedirects(false);
            int code = connection.getResponseCode();
            return code >= 200 && code < 300;
        } catch (Exception e) {
            return false;
        } finally {
            if (connection != null) connection.disconnect();
        }
    }

    private void save(String url) {
        Prefs.setServerUrl(this, url);
        startActivity(new Intent(this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP));
        finish();
    }
}
