package exchange.emerald.phone.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import coil3.compose.AsyncImage
import exchange.emerald.core.Card
import exchange.emerald.phone.Load
import exchange.emerald.phone.Server
import java.util.Locale

val LocalServer = staticCompositionLocalOf<Server?> { null }

val Pill = RoundedCornerShape(percent = 50)
val CardShape = RoundedCornerShape(14.dp)
val PanelShape = RoundedCornerShape(18.dp)
val FieldShape = RoundedCornerShape(12.dp)

/** An ice block: opaque slate, a frost line on the top edge, a thin emerald bezel. */
fun Modifier.iceBlock() = clip(CardShape).background(Emerald.surface).drawWithContent {
    drawContent()
    drawLine(Emerald.frost, Offset(0f, 1f), Offset(size.width, 1f), 1.dp.toPx())
}.border(1.dp, Emerald.hairline, CardShape)

/** Chrome text. TalkBack reads [text] as written, not letter by letter in capitals. */
@Composable
fun Label(text: String, modifier: Modifier = Modifier, color: androidx.compose.ui.graphics.Color = Emerald.muted) =
    Text(text.uppercase(Locale.ENGLISH), modifier.semantics { contentDescription = text }, style = Type.label, color = color)

@Composable
fun PillButton(text: String, onClick: () -> Unit, modifier: Modifier = Modifier, primary: Boolean = false, danger: Boolean = false, enabled: Boolean = true) {
    val fill = when { danger -> Emerald.danger; primary -> Emerald.emerald; else -> Emerald.surface2 }
    Button(
        onClick, modifier.heightIn(min = 48.dp).alpha(if (enabled) 1f else 0.6f).semantics { contentDescription = text }, enabled,
        shape = Pill,
        colors = ButtonDefaults.buttonColors(fill, Emerald.text, fill, Emerald.text),
        border = if (primary || danger) null else androidx.compose.foundation.BorderStroke(1.dp, Emerald.border),
        contentPadding = PaddingValues(horizontal = 24.dp, vertical = 12.dp),
    ) {
        // The arrow is texture: DESIGN.md's literal ASCII one, on primary actions.
        Text(text.uppercase(Locale.ENGLISH) + if (primary) "  ->" else "", Modifier.clearAndSetSemantics {}, style = Type.label)
    }
}

@Composable
fun BackButton(modifier: Modifier = Modifier, onClick: () -> Unit) = IconButton(onClick, modifier.defaultMinSize(48.dp, 48.dp)) {
    Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back", tint = Emerald.text)
}

@Composable
fun Heading(text: String, modifier: Modifier = Modifier, style: androidx.compose.ui.text.TextStyle = Type.heading) =
    Text(text, modifier.semantics { heading() }, style = style)

/** Art through the member's server, or the title's initial when there is none. */
@Composable
fun Poster(path: String?, title: String, modifier: Modifier = Modifier) {
    val server = LocalServer.current
    val url = server?.requests?.poster(path, 342)?.url
    Box(modifier.aspectRatio(2f / 3f).clip(FieldShape).background(Emerald.surface2).clearAndSetSemantics {}, Alignment.Center) {
        Text(title.firstOrNull()?.uppercase().orEmpty(), style = Type.heading, color = Emerald.subtle)
        if (url != null) AsyncImage(url.toString(), null, server.images, Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
    }
}

/** Poster-led and asymmetric: words flow beside the art. */
@Composable
fun MediaCard(card: Card, onClick: () -> Unit, modifier: Modifier = Modifier) {
    val percent = card.progress?.let { (it * 100).toInt() }
    val spoken = listOfNotNull(card.title, card.line2.replace(" -- ", ", ").takeIf(String::isNotEmpty), percent?.let { "$it percent watched" }).joinToString(", ")
    Row(
        modifier.iceBlock().clickable(role = Role.Button, onClick = onClick).padding(12.dp).semantics(mergeDescendants = true) { contentDescription = spoken },
        Arrangement.spacedBy(12.dp),
    ) {
        Poster(card.posterPath, card.title, Modifier.width(76.dp))
        Column(Modifier.weight(1f).heightIn(min = 114.dp).clearAndSetSemantics {}, Arrangement.spacedBy(4.dp)) {
            Text(card.title, style = Type.title, maxLines = 2, overflow = TextOverflow.Ellipsis)
            if (card.line2.isNotEmpty()) Text(card.line2, style = Type.mono, maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (card.overview.isNotEmpty()) Text(card.overview, style = Type.small, maxLines = 2, overflow = TextOverflow.Ellipsis)
            if (card.progress != null) {
                Spacer(Modifier.weight(1f))
                ProgressLine(card.progress!!)
            }
        }
    }
}

@Composable
fun ProgressLine(fraction: Float, modifier: Modifier = Modifier) =
    Box(modifier.fillMaxWidth().height(4.dp).clip(Pill).background(Emerald.surface2)) {
        Box(Modifier.fillMaxWidth(fraction.coerceIn(0f, 1f)).height(4.dp).background(Emerald.emerald))
    }

@Composable
fun Busy(text: String = "Loading") = Box(Modifier.fillMaxSize(), Alignment.Center) {
    CircularProgressIndicator(Modifier.semantics { contentDescription = text }, color = Emerald.emerald)
}

@Composable
fun Notice(message: String, action: String? = null, onAction: () -> Unit = {}) =
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(32.dp), Arrangement.spacedBy(24.dp, Alignment.CenterVertically), Alignment.CenterHorizontally) {
        Text(message, Modifier.semantics { liveRegion = LiveRegionMode.Polite }, style = Type.body)
        if (action != null) PillButton(action, onAction, primary = true)
    }

@Composable
fun <T> Loaded(load: Load<T>, retry: () -> Unit, content: @Composable (T) -> Unit) = when (load) {
    Load.Busy -> Busy()
    is Load.Failed -> Notice(load.message, "Try again", retry)
    is Load.Done -> content(load.data)
}

/** A panel over the scrim. */
@Composable
fun Panel(title: String, onDismiss: () -> Unit, content: @Composable () -> Unit) = Dialog(onDismiss) {
    Column(
        Modifier.padding(16.dp).widthIn(max = 480.dp).clip(PanelShape).background(Emerald.surface).border(1.dp, Emerald.border, PanelShape)
            .verticalScroll(rememberScrollState()).padding(24.dp),
        Arrangement.spacedBy(16.dp),
    ) {
        Heading(title, style = Type.title)
        content()
    }
}

/** Cancel comes first; only the button carries it out. */
@Composable
fun Confirm(title: String, body: String, action: String, onCancel: () -> Unit, onConfirm: () -> Unit) = Panel(title, onCancel) {
    Text(body, style = Type.small)
    Buttons {
        PillButton("Cancel", onCancel)
        PillButton(action, onConfirm, danger = true)
    }
}

/** Buttons that wrap instead of shrinking when the text is large. */
@OptIn(androidx.compose.foundation.layout.ExperimentalLayoutApi::class)
@Composable
fun Buttons(modifier: Modifier = Modifier, content: @Composable RowScope.() -> Unit) =
    androidx.compose.foundation.layout.FlowRow(modifier, Arrangement.spacedBy(12.dp), Arrangement.spacedBy(8.dp)) { content() }

@Composable
fun Choice(text: String, selected: Boolean, onClick: () -> Unit) = Row(
    Modifier.fillMaxWidth().heightIn(min = 48.dp).clip(FieldShape).selectable(selected, role = Role.RadioButton, onClick = onClick).padding(horizontal = 8.dp),
    Arrangement.spacedBy(12.dp), Alignment.CenterVertically,
) {
    RadioButton(selected, null)
    Text(text, style = Type.body)
}
