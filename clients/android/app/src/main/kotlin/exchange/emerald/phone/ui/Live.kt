package exchange.emerald.phone.ui

import android.text.format.DateFormat
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import exchange.emerald.core.ApiException
import exchange.emerald.core.Channel
import exchange.emerald.core.Epg
import exchange.emerald.core.GuideWindow
import exchange.emerald.core.IptvCategory
import exchange.emerald.core.Playable
import exchange.emerald.core.Programme
import exchange.emerald.core.Recording
import exchange.emerald.core.RecordingList
import exchange.emerald.core.RecordingOne
import exchange.emerald.core.memberMessage
import exchange.emerald.phone.AppModel
import exchange.emerald.phone.Load
import java.util.Date
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** 12 or 24 hour, as the phone is set. */
@Composable
fun clock(): (Long) -> String {
    val context = LocalContext.current
    return remember(context) { DateFormat.getTimeFormat(context).let { f -> { secs: Long -> f.format(Date(secs * 1000)) } } }
}

@Composable
private fun now(): Long = produceState(System.currentTimeMillis() / 1000) {
    while (true) { delay(30_000); value = System.currentTimeMillis() / 1000 }
}.value

private enum class LiveView(val label: String) { CHANNELS("On now"), GUIDE("Guide"), RECORDINGS("Recordings") }

@Composable
fun LiveScreen(model: AppModel) {
    val access = model.data?.access ?: return
    var view by rememberSaveable { mutableStateOf(LiveView.CHANNELS) }
    var category by rememberSaveable { mutableStateOf<Long?>(null) }
    var shift by rememberSaveable { mutableIntStateOf(0) }
    var picked by remember { mutableStateOf<Pair<Channel, Programme?>?>(null) }
    var opened by remember { mutableLongStateOf(System.currentTimeMillis() / 1000) }
    val now = now()
    // A guide left open rolls on with the half hours.
    LaunchedEffect(now / 1800) { opened = now }
    val window = Epg.window(opened, hours = 3, shiftHours = if (view == LiveView.GUIDE) shift else 0)

    val (categories, _) = load(model, "categories") { r -> call<List<IptvCategory>>(r.categories()) }
    val (guide, retry) = load(model, window to category) { r -> call<List<Channel>>(r.guide(window.fromIso, window.toIso, category)) }
    val (recordings, reload) = load(model, "recordings") { r -> if (access.recordings) call<RecordingList>(r.recordings()).recordings else emptyList() }

    Column(Modifier.fillMaxSize(), Arrangement.spacedBy(4.dp)) {
        Heading("Live TV", Modifier.padding(16.dp, 16.dp, 16.dp, 4.dp))
        LazyRow(contentPadding = PaddingValues(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            items(LiveView.entries.filter { it != LiveView.RECORDINGS || access.recordings }) { v -> Chip(v.label, v == view) { view = v } }
        }
        val list = (categories as? Load.Done)?.data.orEmpty()
        if (view != LiveView.RECORDINGS && list.isNotEmpty()) LazyRow(contentPadding = PaddingValues(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            item { Chip("All", category == null) { category = null } }
            items(list, { it.categoryId }) { c -> Chip(c.name, category == c.categoryId) { category = c.categoryId } }
        }
        when (view) {
            LiveView.CHANNELS -> Loaded(guide, retry) { channels ->
                LazyColumn(contentPadding = PaddingValues(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (channels.isEmpty()) item { Text("No channels here.", style = Type.body) }
                    items(channels, { it.streamId }) { c -> ChannelRow(c, now) { model.play(Playable.Live(c, channels)) } }
                }
            }
            LiveView.GUIDE -> Loaded(guide, retry) { channels ->
                Guide(channels, window, now, shift, { shift = it }) { c, p -> picked = c to p }
            }
            LiveView.RECORDINGS -> Loaded(recordings, reload) { Recordings(model, it, access.canRecord, reload) }
        }
    }
    picked?.let { (channel, programme) ->
        val rows = (recordings as? Load.Done)?.data.orEmpty()
        ProgrammePanel(model, channel, programme, now, rows, access.canRecord, reload, { picked = null }) {
            picked = null
            model.play(Playable.Live(channel, (guide as? Load.Done)?.data.orEmpty()))
        }
    }
}

@Composable
fun ChannelRow(c: Channel, now: Long, onClick: () -> Unit) {
    val on = Epg.onNow(c.programmes, now)
    val next = Epg.nextAfter(c.programmes, now)
    val clock = clock()
    val spoken = listOfNotNull(
        c.name, on?.title?.let { "now $it" }, next?.let { "next ${it.title ?: "Untitled"} at ${clock(Epg.parse(it.startUtc)!!)}" },
    ).joinToString(", ")
    Column(
        Modifier.fillMaxWidth().iceBlock().clickable(role = Role.Button, onClickLabel = "Watch", onClick = onClick).heightIn(min = 56.dp).padding(14.dp)
            .semantics(mergeDescendants = true) { contentDescription = spoken },
    ) {
        Column(Modifier.clearAndSetSemantics {}, Arrangement.spacedBy(4.dp)) {
            Text(listOfNotNull(c.num?.takeIf { it > 0 }?.toString(), c.name).joinToString("  "), style = Type.title, maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text(on?.title ?: "No information", style = Type.body, maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (on != null) {
                val a = Epg.parse(on.startUtc)!!
                val b = Epg.parse(on.stopUtc)!!
                ProgressLine((now - a).toFloat() / (b - a))
            }
            if (next != null) Text("${clock(Epg.parse(next.startUtc)!!)} -- ${next.title ?: "Untitled"}", style = Type.small, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
    }
}

@Composable
private fun Guide(channels: List<Channel>, w: GuideWindow, now: Long, shift: Int, setShift: (Int) -> Unit, pick: (Channel, Programme?) -> Unit) {
    // One scroll position for the hours and every row.
    val hours: ScrollState = rememberScrollState()
    val clock = clock()
    // Large text needs taller rows and longer hours.
    val scale = LocalDensity.current.fontScale
    val rowHeight = 64.dp * scale.coerceAtLeast(1f)
    val minute = 4.dp * scale.coerceIn(1f, 1.6f)
    val nameWidth = 104.dp * scale.coerceIn(1f, 1.3f)
    Column(Modifier.fillMaxSize()) {
        Row(Modifier.padding(16.dp, 8.dp), Arrangement.spacedBy(8.dp), Alignment.CenterVertically) {
            PillButton("Earlier", { setShift(shift - 3) }, enabled = shift > 0)
            PillButton("Later", { setShift(shift + 3) }, enabled = shift < 45)
        }
        Row(Modifier.fillMaxWidth()) {
            Box(Modifier.width(nameWidth))
            Row(Modifier.horizontalScroll(hours)) {
                w.halfHours.forEach { Text(clock(it), Modifier.width(minute * 30).padding(start = 8.dp, bottom = 4.dp), style = Type.mono, maxLines = 1) }
            }
        }
        LazyColumn(Modifier.fillMaxSize()) {
            if (channels.isEmpty()) item { Text("No channels here.", Modifier.padding(16.dp), style = Type.body) }
            items(channels, { it.streamId }) { c ->
                val cells = remember(c, w) { Epg.cells(c.programmes, w) }
                Row(Modifier.fillMaxWidth().height(rowHeight)) {
                    Box(
                        Modifier.width(nameWidth).fillMaxHeight().clickable(role = Role.Button, onClickLabel = "Watch") { pick(c, Epg.onNow(c.programmes, now)) }.padding(8.dp),
                        Alignment.CenterStart,
                    ) { Text(c.name, style = Type.small.copy(color = Emerald.text), maxLines = 2, overflow = TextOverflow.Ellipsis) }
                    Row(Modifier.horizontalScroll(hours)) {
                        cells.forEach { cell ->
                            val onNow = cell.isOn(now)
                            val spoken = "${cell.title}, ${clock(cell.startSecs)} to ${clock(cell.stopSecs)}, ${c.name}" + if (onNow) ", on now" else ""
                            Box(
                                Modifier.width(minute * cell.minutes).fillMaxHeight().padding(1.dp).background(if (onNow) Emerald.emeraldBg else Emerald.surface, FieldShape)
                                    .border(1.dp, if (onNow) Emerald.hairline else Emerald.border, FieldShape)
                                    .clickable(role = Role.Button) { pick(c, cell.programme) }.padding(8.dp, 6.dp).semantics(mergeDescendants = true) { contentDescription = spoken },
                            ) { Text(cell.title, Modifier.clearAndSetSemantics {}, style = Type.small.copy(color = if (cell.programme == null) Emerald.subtle else Emerald.text), maxLines = 2, overflow = TextOverflow.Ellipsis) }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun ProgrammePanel(
    model: AppModel, channel: Channel, p: Programme?, now: Long, recordings: List<Recording>, canRecord: Boolean,
    reload: () -> Unit, onDismiss: () -> Unit, onWatch: () -> Unit,
) {
    val clock = clock()
    val scope = rememberCoroutineScope()
    var busy by remember { mutableStateOf(false) }
    var said by remember { mutableStateOf("") }
    Panel(p?.title?.takeIf(String::isNotBlank) ?: channel.name, onDismiss) {
        val start = Epg.parse(p?.startUtc)
        val stop = Epg.parse(p?.stopUtc)
        Text(listOfNotNull(channel.name, if (start != null && stop != null) "${clock(start)} to ${clock(stop)}" else null).joinToString(" -- "), style = Type.mono)
        if (!p?.description.isNullOrBlank()) Text(p!!.description!!, style = Type.body)
        if (said.isNotEmpty()) Text(said, style = Type.small)
        Buttons {
            PillButton("Watch channel", onWatch, primary = true)
            if (canRecord && p != null && Epg.canRecord(p, now)) {
                val input = Epg.recordingInput(channel, p)
                if (Epg.isScheduled(recordings, input)) Text("Recording set.", style = Type.small)
                else PillButton("Record", {
                    busy = true
                    scope.launch {
                        val s = model.server ?: return@launch
                        said = try {
                            s.api.call<RecordingOne>(s.requests.schedule(input))
                            reload()
                            ""
                        } catch (e: ApiException) {
                            memberMessage(e)
                        }
                        busy = false
                    }
                }, enabled = !busy)
            }
            PillButton("Close", onDismiss)
        }
    }
}

@Composable
private fun Recordings(model: AppModel, rows: List<Recording>, canDelete: Boolean, reload: () -> Unit) {
    var removing by remember { mutableStateOf<Recording?>(null) }
    val scope = rememberCoroutineScope()
    val context = LocalContext.current
    val day = remember(context) { DateFormat.getMediumDateFormat(context) }
    val clock = clock()
    val shown = rows.filter { it.status != "cancelled" }.sortedByDescending { it.startUtc }
    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        if (shown.isEmpty()) item { Text("No recordings.", style = Type.body) }
        items(shown, { it.id }) { r ->
            Column(Modifier.fillMaxWidth().iceBlock().padding(14.dp), Arrangement.spacedBy(8.dp)) {
                Text(r.title, style = Type.title)
                val at = Epg.parse(r.startUtc)
                Text(listOfNotNull(r.channelName, at?.let { day.format(Date(it * 1000)) + " " + clock(it) }, r.status).joinToString(" -- "), style = Type.mono)
                Buttons {
                    if (r.isPlayable) PillButton("Play ${r.title}", { model.play(Playable.Recorded(r)) }, Modifier.widthIn(max = 320.dp), primary = true)
                    if (canDelete) PillButton(if (r.status == "scheduled") "Cancel recording" else "Delete", { removing = r })
                }
            }
        }
    }
    removing?.let { r ->
        val scheduled = r.status == "scheduled"
        Confirm(if (scheduled) "Cancel this recording?" else "Delete this recording?", r.title, if (scheduled) "Cancel recording" else "Delete", { removing = null }) {
            removing = null
            scope.launch {
                val s = model.server ?: return@launch
                try {
                    s.api.text(s.requests.removeRecording(r.id))
                    reload()
                } catch (e: ApiException) {
                    model.toast = memberMessage(e)
                }
            }
        }
    }
}
