package exchange.emerald.phone.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import exchange.emerald.phone.AppModel
import exchange.emerald.phone.BuildConfig

@Composable
fun SettingsScreen(model: AppModel) {
    var asking by remember { mutableStateOf(false) }
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp), Arrangement.spacedBy(20.dp)) {
        BackButton(Modifier.offset(x = (-12).dp)) { model.back() }
        Heading("Settings")
        Fact("Signed in as", model.data?.access?.member?.username.orEmpty())
        Fact("Server", model.server?.origin?.toString().orEmpty().removeSuffix("/"))
        Fact("Version", BuildConfig.VERSION_NAME)
        Buttons { PillButton("Sign out", { asking = true }) }
        Text("Display type: Space Grotesk, SIL Open Font License 1.1.", style = Type.small)
    }
    if (asking) Confirm("Sign out of this phone?", "You will need another signed-in device to link it again.", "Sign out", { asking = false }) {
        asking = false
        model.signOut()
    }
}

@Composable
private fun Fact(name: String, value: String) = Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
    Label(name)
    Text(value, style = Type.body)
}
