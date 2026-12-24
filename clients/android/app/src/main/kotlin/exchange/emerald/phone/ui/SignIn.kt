package exchange.emerald.phone.ui

import android.content.ActivityNotFoundException
import android.content.Intent
import androidx.compose.foundation.Image
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.net.toUri
import exchange.emerald.core.LinkState
import exchange.emerald.core.Playback
import exchange.emerald.phone.R
import exchange.emerald.phone.Stage
import kotlinx.coroutines.delay

@Composable
private fun Entrance(content: @Composable ColumnScope.() -> Unit) = Column(
    Modifier.fillMaxSize().safeDrawingPadding().verticalScroll(rememberScrollState()).padding(24.dp),
    Arrangement.spacedBy(20.dp, Alignment.CenterVertically), Alignment.CenterHorizontally,
) {
    Image(painterResource(R.drawable.kraken_mark), null, Modifier.size(72.dp))
    Column(Modifier.widthIn(max = 440.dp).fillMaxWidth(), Arrangement.spacedBy(16.dp), content = content)
}

@Composable
private fun Problem(text: String) =
    Text(text, Modifier.semantics { liveRegion = LiveRegionMode.Polite }, style = Type.small.copy(color = Emerald.danger))

@Composable
fun fieldColors() = OutlinedTextFieldDefaults.colors(
    focusedBorderColor = Emerald.emerald, unfocusedBorderColor = Emerald.border, cursorColor = Emerald.emerald,
    focusedContainerColor = Emerald.surface, unfocusedContainerColor = Emerald.surface,
    focusedLabelColor = Emerald.emerald, unfocusedLabelColor = Emerald.muted,
)

@Composable
fun ServerScreen(s: Stage.Server, connect: (String) -> Unit) = Entrance {
    var typed by rememberSaveable { mutableStateOf(s.typed) }
    Heading("Where is your server?", style = Type.display)
    Text("Enter the address you use for The Emerald Exchange in a browser.", style = Type.small)
    OutlinedTextField(
        typed, { typed = it }, Modifier.fillMaxWidth(), enabled = !s.busy, singleLine = true, textStyle = Type.body,
        label = { Text("Server address") }, shape = FieldShape, colors = fieldColors(), isError = s.error.isNotEmpty(),
        keyboardOptions = KeyboardOptions(KeyboardCapitalization.None, autoCorrectEnabled = false, KeyboardType.Uri, ImeAction.Go),
        keyboardActions = KeyboardActions(onGo = { connect(typed) }),
    )
    if (s.error.isNotEmpty()) Problem(s.error)
    PillButton(if (s.busy) "Connecting" else "Connect", { connect(typed) }, Modifier.fillMaxWidth(), primary = !s.busy, enabled = !s.busy)
}

@Composable
fun LinkScreen(s: Stage.Linking, newCode: () -> Unit, changeServer: () -> Unit) = Entrance {
    val link = s.link
    val context = LocalContext.current
    Heading("Link this phone", style = Type.display)
    if (s.notice.isNotEmpty()) Text(s.notice, style = Type.body)
    when (link.phase) {
        LinkState.Phase.PENDING -> {
            Text("On a device that is already signed in, open the link page and enter this code.", style = Type.small)
            SelectionContainer(Modifier.fillMaxWidth().border(1.dp, Emerald.hairline, CardShape).padding(vertical = 20.dp)) {
                Text(
                    link.displayCode,
                    Modifier.fillMaxWidth().semantics { contentDescription = "Code: " + link.code.toList().joinToString(" ") },
                    style = Type.mono.copy(fontSize = 32.sp, lineHeight = 40.sp, letterSpacing = 2.sp, color = Emerald.emerald), textAlign = TextAlign.Center, maxLines = 1,
                )
            }
            if (link.displayUrl.isNotEmpty()) SelectionContainer { Text(link.displayUrl, style = Type.mono.copy(color = Emerald.text)) }
            var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
            LaunchedEffect(link.code) { while (true) { now = System.currentTimeMillis(); delay(1000) } }
            Text("[ waiting for approval -- ${Playback.clock(link.secondsLeft(now).toDouble())} ]", style = Type.mono)
            val page = link.verifyUrl.toUri()
            if (page.scheme == "https" || page.scheme == "http") Buttons {
                PillButton("Approve in this phone's browser", {
                    try {
                        context.startActivity(Intent(Intent.ACTION_VIEW, page))
                    } catch (_: ActivityNotFoundException) {
                        // No browser: the code and address are on screen.
                    }
                })
            }
        }
        LinkState.Phase.EXPIRED, LinkState.Phase.DENIED, LinkState.Phase.FAILED -> {
            Problem(link.message)
            PillButton("Get a new code", newCode, primary = true)
        }
        else -> Text("Asking ${s.server} for a code.", style = Type.small)
    }
    Buttons { PillButton("Change server", changeServer) }
}
