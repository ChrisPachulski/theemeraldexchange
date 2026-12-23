package exchange.emerald.phone.ui

import android.app.Activity
import android.view.accessibility.AccessibilityManager
import androidx.annotation.OptIn
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.media3.common.util.UnstableApi
import androidx.media3.ui.PlayerView
import exchange.emerald.core.Epg
import exchange.emerald.core.Playable
import exchange.emerald.core.PlayState
import exchange.emerald.core.Playback
import exchange.emerald.core.Track
import exchange.emerald.phone.Playing
import kotlinx.coroutines.delay

@OptIn(UnstableApi::class)
@Composable
private fun Video(p: Playing) {
    val player = p.port.player ?: return
    AndroidView({ PlayerView(it).apply { useController = false; keepScreenOn = true; setShutterBackgroundColor(0) } }, Modifier.fillMaxSize(), onRelease = { it.player = null }) {
        it.player = player
    }
}

/** The system bars step aside while the player is up. */
@Composable
private fun Immersive(hide: Boolean) {
    val view = LocalView.current
    val window = (view.context as? Activity)?.window ?: return
    val bars = remember(view) { WindowCompat.getInsetsController(window, view) }
    LaunchedEffect(hide) {
        bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        if (hide) bars.hide(WindowInsetsCompat.Type.systemBars()) else bars.show(WindowInsetsCompat.Type.systemBars())
    }
    DisposableEffect(Unit) { onDispose { bars.show(WindowInsetsCompat.Type.systemBars()) } }
}

@Composable
fun PlayerScreen(p: Playing, inPip: Boolean, onClose: () -> Unit) {
    val c = p.controller
    val state by c.state.collectAsState()
    val playing by p.port.playing.collectAsState()
    val buffering by p.port.buffering.collectAsState()
    val touch = LocalContext.current.getSystemService(AccessibilityManager::class.java)?.isTouchExplorationEnabled == true

    var shown by remember { mutableStateOf(true) }
    var stamp by remember { mutableIntStateOf(0) }
    // Captions stand on top of the controls, however tall the text makes them.
    var panel by remember { mutableIntStateOf(0) }
    var picker by remember { mutableStateOf<String?>(null) }
    fun stay() { stamp++ }

    val steady = state.phase == PlayState.Phase.READY && playing && picker == null
    // Controls leave by themselves, except for TalkBack, which could not find them again.
    LaunchedEffect(steady, stamp, shown) { if (steady && shown && !touch) { delay(4_000); shown = false } }
    val controls = !inPip && (shown || !steady)
    Immersive(hide = !controls)

    // Four times a second: often enough for captions and the clock.
    val tick by produceState(0L, c) { while (true) { delay(250); value = value + 1 } }
    val progress = remember(tick, state.phase) { c.progress() }
    val caption = remember(tick) { c.caption() }

    LaunchedEffect(state.phase) { if (state.phase == PlayState.Phase.ENDED) onClose() }

    Box(
        Modifier.fillMaxSize().background(Emerald.bg).clickable(remember { MutableInteractionSource() }, null, onClickLabel = if (controls) "Hide controls" else "Show controls") { shown = !controls; stay() },
    ) {
        Video(p)
        if (caption.isNotEmpty()) Text(
            caption,
            Modifier.align(Alignment.BottomCenter)
                .then(if (controls) Modifier.padding(bottom = with(LocalDensity.current) { panel.toDp() }) else Modifier.safeDrawingPadding()).padding(24.dp, 12.dp)
                .background(Emerald.scrim, FieldShape).padding(10.dp, 4.dp),
            style = if (inPip) Type.small else Type.title, textAlign = TextAlign.Center,
        )
        if (inPip) return@Box
        when (state.phase) {
            PlayState.Phase.FAILED -> Box(Modifier.fillMaxSize().background(Emerald.scrim)) { Notice(state.message, "Try again") { c.retry() } }
            PlayState.Phase.STILL_WATCHING -> Box(Modifier.fillMaxSize().background(Emerald.scrim)) { Notice("Still watching?", "Continue") { c.next() } }
            else -> if (state.phase == PlayState.Phase.PREPARING || buffering) CircularProgressIndicator(
                Modifier.align(Alignment.Center).size(72.dp).semantics { contentDescription = "Loading video" }, color = Emerald.emerald,
            )
        }
        if (controls) Controls(state, playing || (state.phase == PlayState.Phase.PREPARING && p.port.wantsPlay), progress, p, onClose, ::stay, { panel = it }) { picker = it }
    }

    when (picker) {
        "audio" -> Picker("Audio", state.audio, if (state.audioLimited) "Other languages are offered when the title starts from the beginning." else null, { picker = null }) { c.selectAudio(it); picker = null }
        "subtitles" -> Picker("Subtitles", state.subtitles, null, { picker = null }) { c.selectSubtitle(it); picker = null }
    }
}

@Composable
private fun Picker(title: String, tracks: List<Track>, note: String?, onDismiss: () -> Unit, pick: (String) -> Unit) = Panel(title, onDismiss) {
    Column { tracks.forEach { t -> Choice(t.label, t.selected) { pick(t.id) } } }
    if (tracks.isEmpty()) Text("Nothing to choose from yet.", style = Type.body)
    if (note != null) Text(note, style = Type.small)
}

@Composable
private fun Controls(state: PlayState, playing: Boolean, progress: Playback.Progress, p: Playing, onClose: () -> Unit, stay: () -> Unit, onHeight: (Int) -> Unit, open: (String) -> Unit) {
    val c = p.controller
    Box(Modifier.fillMaxSize()) {
        Row(Modifier.align(Alignment.TopStart).fillMaxWidth().background(Emerald.scrim).safeDrawingPadding().padding(8.dp), Arrangement.spacedBy(8.dp), Alignment.CenterVertically) {
            BackButton(onClick = onClose)
            Column(Modifier.weight(1f)) {
                Heading(state.title, style = Type.title)
                val live = state.item as? Playable.Live
                val line = if (live != null) Epg.onNow(live.channel.programmes, System.currentTimeMillis() / 1000)?.title.orEmpty() else state.line2
                if (line.isNotEmpty()) Text(line, style = Type.small, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
        }
        if (state.phase != PlayState.Phase.FAILED && state.phase != PlayState.Phase.STILL_WATCHING) {
            Column(Modifier.align(Alignment.BottomCenter).onSizeChanged { onHeight(it.height) }.fillMaxWidth().background(Emerald.scrim).safeDrawingPadding().padding(16.dp, 8.dp), Arrangement.spacedBy(4.dp), Alignment.CenterHorizontally) {
                if (state.message.isNotEmpty()) Text(state.message, Modifier.semantics { liveRegion = LiveRegionMode.Polite }, style = Type.small)
                if (state.canSeek) Scrubber(progress) { c.seekTo(it); stay() }
                Row(horizontalArrangement = Arrangement.spacedBy(24.dp), verticalAlignment = Alignment.CenterVertically) {
                    if (state.canSeek) Skip("-10", "Back 10 seconds") { c.seekBy(-10.0); stay() } else Skip("<<", "Previous channel") { c.zap(-1); stay() }
                    IconButton({ c.playPause(); stay() }, Modifier.size(64.dp).clip(CircleShape).background(Emerald.emerald)) {
                        Icon(if (playing) Glyphs.pause else Icons.Filled.PlayArrow, if (playing) "Pause" else "Play", Modifier.size(32.dp), Emerald.text)
                    }
                    if (state.canSeek) Skip("+10", "Forward 10 seconds") { c.seekBy(10.0); stay() } else Skip(">>", "Next channel") { c.zap(1); stay() }
                }
                Buttons {
                    if (state.audio.isNotEmpty()) PillButton("Audio", { open("audio") })
                    if (state.subtitles.size > 1) PillButton("Subtitles", { open("subtitles") })
                    if (state.next != null) PillButton("Next episode", { c.next() })
                }
            }
        }
    }
}

@Composable
private fun Skip(glyph: String, spoken: String, onClick: () -> Unit) =
    IconButton(onClick, Modifier.size(56.dp).semantics { contentDescription = spoken }) { Text(glyph, style = Type.mono.copy(color = Emerald.text)) }

@Composable
private fun Scrubber(progress: Playback.Progress, seek: (Double) -> Unit) {
    val duration = progress.durationSecs?.takeIf { it > 0 }
    // While a finger is down the bar follows it; the seek happens on release.
    var held by remember { mutableStateOf<Float?>(null) }
    val at = held?.toDouble() ?: progress.positionSecs
    Column(Modifier.fillMaxWidth()) {
        Slider(
            at.toFloat().coerceIn(0f, (duration ?: 1.0).toFloat()), { held = it },
            Modifier.fillMaxWidth().semantics {
                contentDescription = "Position"
                stateDescription = Playback.clock(at) + (duration?.let { " of " + Playback.clock(it) } ?: "")
            },
            enabled = duration != null, valueRange = 0f..(duration ?: 1.0).toFloat(),
            onValueChangeFinished = { held?.let { seek(it.toDouble()) }; held = null },
            colors = SliderDefaults.colors(Emerald.emerald, Emerald.emerald, inactiveTrackColor = Emerald.surface2),
        )
        // The slider already says both.
        Row(Modifier.fillMaxWidth().clearAndSetSemantics {}, Arrangement.SpaceBetween) {
            Text(Playback.clock(at), style = Type.mono.copy(color = Emerald.text))
            Text(duration?.let { Playback.clock(it) } ?: "--:--", style = Type.mono)
        }
    }
}
