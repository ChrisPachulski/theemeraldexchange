package exchange.emerald.phone

import android.app.PictureInPictureParams
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
import android.util.Rational
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import exchange.emerald.phone.ui.App
import exchange.emerald.phone.ui.EmeraldTheme

class MainActivity : ComponentActivity() {
    private val model: AppModel by viewModels { viewModelFactory { initializer { AppModel(application) } } }
    private var inPip by mutableStateOf(false)
    private var pipReady = false
    private var aspect = Rational(16, 9)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge(SystemBarStyle.dark(0), SystemBarStyle.dark(0))
        setContent {
            EmeraldTheme { App(model, inPip, onExit = ::finish) }
            // Picture-in-picture is offered only while something is playing.
            val port = model.playing?.port
            if (port == null) {
                LaunchedEffect(Unit) { offerPip(false, aspect) }
            } else {
                val on by port.playing.collectAsState()
                val shape by port.aspect.collectAsState()
                LaunchedEffect(on, shape) { offerPip(on, shape) }
            }
        }
    }

    private fun offerPip(on: Boolean, shape: Rational) {
        pipReady = on && packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)
        aspect = shape
        if (Build.VERSION.SDK_INT >= 31 && packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)) {
            setPictureInPictureParams(PictureInPictureParams.Builder().setAspectRatio(aspect).setAutoEnterEnabled(pipReady).build())
        }
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        if (pipReady && Build.VERSION.SDK_INT < 31) {
            // The system may refuse (the member turned it off): then the app just stops.
            runCatching { enterPictureInPictureMode(PictureInPictureParams.Builder().setAspectRatio(aspect).build()) }
        }
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        inPip = isInPictureInPictureMode
    }

    override fun onStart() {
        super.onStart()
        model.foreground()
    }

    override fun onStop() {
        super.onStop()
        // Not reached while the picture-in-picture window is up; closing it lands here.
        if (!isChangingConfigurations) model.background()
    }
}
