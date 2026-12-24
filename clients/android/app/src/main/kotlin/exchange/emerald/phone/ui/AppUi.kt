package exchange.emerald.phone.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.exclude
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.Icon
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.NavigationRailItemDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.path
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import exchange.emerald.phone.AppModel
import exchange.emerald.phone.Route
import exchange.emerald.phone.Stage
import kotlinx.coroutines.delay

/** A 24dp glyph from rectangles: the few shapes the core icon set lacks. */
private fun glyph(name: String, vararg rects: FloatArray) = ImageVector.Builder(name, 24.dp, 24.dp, 24f, 24f).apply {
    rects.forEach { (x, y, w, h) ->
        path(fill = SolidColor(Emerald.text)) { moveTo(x, y); horizontalLineToRelative(w); verticalLineToRelative(h); horizontalLineToRelative(-w); close() }
    }
}.build()

object Glyphs {
    val pause = glyph("Pause", floatArrayOf(6f, 5f, 4f, 14f), floatArrayOf(14f, 5f, 4f, 14f))
    val film = glyph("Film", floatArrayOf(3f, 4f, 3f, 16f), floatArrayOf(8f, 4f, 8f, 7f), floatArrayOf(8f, 13f, 8f, 7f), floatArrayOf(18f, 4f, 3f, 16f))
    val rows = glyph("Shows", floatArrayOf(3f, 4f, 18f, 4f), floatArrayOf(3f, 10f, 18f, 4f), floatArrayOf(3f, 16f, 18f, 4f))
}

private data class Tab(val route: Route, val name: String, val icon: ImageVector)

/** Five names share the width of a phone, so these stop growing at 1.3x. TalkBack still reads them whole. */
@Composable
private fun TabName(name: String) {
    val d = LocalDensity.current
    CompositionLocalProvider(LocalDensity provides Density(d.density, d.fontScale.coerceAtMost(1.3f))) {
        Text(name, maxLines = 1, softWrap = false, style = Type.small)
    }
}

@Composable
fun App(model: AppModel, inPip: Boolean, onExit: () -> Unit) {
    Box(Modifier.fillMaxSize().background(Emerald.bg)) {
        when (val s = model.stage) {
            is Stage.Server -> ServerScreen(s, model::connect)
            is Stage.Linking -> {
                BackHandler { model.changeServer() }
                LinkScreen(s, model::newCode, model::changeServer)
            }
            Stage.Ready -> CompositionLocalProvider(LocalServer provides model.server) { Signed(model, inPip, onExit) }
        }
        val toast = model.toast
        if (toast.isNotEmpty() && model.routes.last() != Route.Player) {
            LaunchedEffect(toast) { delay(5_000); model.toast = "" }
            Text(
                toast,
                Modifier.align(Alignment.BottomCenter).navigationBarsPadding().padding(24.dp).padding(bottom = 80.dp).clip(FieldShape)
                    .background(Emerald.surface2).padding(horizontal = 20.dp, vertical = 14.dp).semantics { liveRegion = LiveRegionMode.Polite },
                style = Type.small.copy(color = Emerald.text),
            )
        }
    }
}

@Composable
private fun Signed(model: AppModel, inPip: Boolean, onExit: () -> Unit) {
    val route = model.routes.last()
    BackHandler { if (!model.back()) onExit() }
    if (route == Route.Player) {
        model.playing?.let { PlayerScreen(it, inPip, onClose = { model.back() }) }
        return
    }
    val live = model.data?.access?.live == true
    val tabs = listOfNotNull(
        Tab(Route.Home, "Home", Icons.Filled.Home),
        Tab(Route.Movies, "Movies", Glyphs.film),
        Tab(Route.Shows, "Shows", Glyphs.rows),
        Tab(Route.Live, "Live", Icons.Filled.PlayArrow).takeIf { live },
        Tab(Route.Search, "Search", Icons.Filled.Search),
    )
    val current = model.routes.lastOrNull { r -> tabs.any { it.route == r } }
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val wide = maxWidth > maxHeight && maxWidth >= 560.dp
        val screen: @Composable () -> Unit = {
            // Each place keeps its scroll while it is on the stack.
            val holder = rememberSaveableStateHolder()
            holder.SaveableStateProvider(route.toString()) { Screen(model, route) }
        }
        if (wide) Row(Modifier.fillMaxSize().safeDrawingPadding()) {
            NavigationRail(Modifier.verticalScroll(rememberScrollState()), containerColor = Emerald.bg) {
                tabs.forEach { t ->
                    NavigationRailItem(
                        current == t.route, { model.tab(t.route) }, { Icon(t.icon, null) }, label = { TabName(t.name) },
                        colors = NavigationRailItemDefaults.colors(Emerald.emerald, Emerald.emerald, Emerald.emeraldBg, Emerald.muted, Emerald.muted),
                    )
                }
            }
            Box(Modifier.weight(1f)) { screen() }
        } else Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.ime.exclude(WindowInsets.navigationBars))) {
            // The bar below pads for the system's own; this must not do it twice.
            Box(Modifier.weight(1f).fillMaxWidth().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal))) { screen() }
            NavigationBar(containerColor = Emerald.surface) {
                tabs.forEach { t ->
                    NavigationBarItem(
                        current == t.route, { model.tab(t.route) }, { Icon(t.icon, null) }, label = { TabName(t.name) },
                        colors = NavigationBarItemDefaults.colors(Emerald.emerald, Emerald.emerald, Emerald.emeraldBg, Emerald.muted, Emerald.muted),
                    )
                }
            }
        }
    }
}

@Composable
private fun Screen(model: AppModel, route: Route) = when (route) {
    Route.Home -> HomeScreen(model)
    Route.Movies -> LibraryScreen(model, shows = false)
    Route.Shows -> LibraryScreen(model, shows = true)
    Route.Live -> LiveScreen(model)
    Route.Search -> SearchScreen(model)
    Route.Settings -> SettingsScreen(model)
    is Route.Movie -> MovieScreen(model, route.id)
    is Route.Show -> ShowScreen(model, route.id)
    Route.Player -> Unit
}
