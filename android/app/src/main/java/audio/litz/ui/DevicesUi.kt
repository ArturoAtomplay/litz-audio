package audio.litz.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import audio.litz.AdBanner
import audio.litz.R
import audio.litz.discovery.NearbyComputer
import audio.litz.native.Listen
import audio.litz.native.Route
import audio.litz.native.SavedComputer
import audio.litz.native.Settings
import audio.litz.native.VoiceSettings
import audio.litz.session.UiState

private enum class Screen {
    Home,
    Computers,
    Settings,
}

@Composable
internal fun DevicesApp(
    ui: UiState,
    permissionPending: Boolean,
    start: (Settings) -> Unit,
    stop: () -> Unit,
    connect: () -> Unit,
    pair: (NearbyComputer) -> Unit,
    confirmPair: () -> Unit,
    cancelPair: () -> Unit,
    select: (SavedComputer) -> Unit,
    refresh: () -> Unit,
    edit: (Settings) -> Unit,
    apply: () -> Unit,
    forget: () -> Unit,
    route: (ULong, Route) -> Unit = { _, _ -> },
    refreshRoutes: () -> Unit = {},
    voice: (ULong, VoiceSettings) -> Unit = { _, _ -> },
    direction: (Listen) -> Unit = {},
    refreshReadings: () -> Unit = {},
    microphoneLevel: () -> Float? = { null },
    pairDebugging: () -> Unit = {},
) {
    var screen by rememberSaveable { mutableStateOf(Screen.Home) }
    BackHandler(enabled = screen != Screen.Home) { screen = Screen.Home }
    var lastSelected by remember { mutableStateOf(ui.selected) }
    LaunchedEffect(ui.selected) {
        if (ui.selected != lastSelected) {
            lastSelected = ui.selected
            if (ui.selected != null) screen = Screen.Home
        }
    }
    val status = remember(ui.session) { Snapshot(ui.session) }
    val busy = ui.session.audioPending || ui.pairing != null || permissionPending
    val selected = ui.saved.firstOrNull { it.fingerprint == ui.selected }
    val error = ui.session.error?.takeUnless { ui.quiet && !status.connected }
    val scrolls = Screen.entries.associateWith { rememberScrollState() }
    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            Box(Modifier.fillMaxWidth().statusBarsPadding(), contentAlignment = Alignment.Center) {
                Row(
                    Modifier.widthIn(max = 600.dp)
                        .fillMaxWidth()
                        .padding(horizontal = 20.dp, vertical = 4.dp),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        stringResource(
                            when (screen) {
                                Screen.Home -> R.string.app_short_name
                                Screen.Computers -> R.string.screen_computers
                                Screen.Settings -> R.string.screen_settings
                            }
                        ),
                        modifier = Modifier.weight(1f),
                        style = MaterialTheme.typography.headlineSmall,
                    )
                    if (screen == Screen.Home)
                        TextButton(onClick = { screen = Screen.Settings }) {
                            Text(stringResource(R.string.screen_settings))
                        }
                    else
                        TextButton(onClick = { screen = Screen.Home }) {
                            Text(stringResource(R.string.action_done))
                        }
                }
            }
        },
        bottomBar = { AdBanner() },
    ) { padding ->
        Box(Modifier.fillMaxSize().padding(padding), contentAlignment = Alignment.TopCenter) {
            Column(
                Modifier.widthIn(max = 600.dp)
                    .fillMaxWidth()
                    .fillMaxHeight()
                    .verticalScroll(scrolls.getValue(screen))
                    .padding(horizontal = 20.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                ui.message?.takeUnless { it == ui.session.error }?.let { Notice(it.resolve()) }
                error?.let { Notice(it.resolve(), error = true) }
                when (screen) {
                    Screen.Home ->
                        if (selected == null && ui.saved.isNotEmpty()) {
                            Computers(
                                ui,
                                null,
                                busy,
                                select,
                                pair,
                                confirmPair,
                                cancelPair,
                                refresh,
                            )
                        } else if (selected == null) {
                            Text(
                                stringResource(R.string.home_add_title),
                                style = MaterialTheme.typography.titleLarge,
                            )
                            Text(
                                stringResource(R.string.home_add_body),
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                            AddComputer(ui, busy, pair, confirmPair, cancelPair, refresh)
                        } else if (ui.pairing != null) {
                            PairingCard(ui.pairing, ui, confirmPair, cancelPair)
                        } else {
                            ComputerCard(
                                selected,
                                ui,
                                status,
                                busy,
                                connect = connect,
                                change = { screen = Screen.Computers },
                                forget = forget,
                                pairAgain = pair,
                            )
                            MicrophoneCard(ui.settings, status, busy, start)
                            ListenCard(
                                ui.settings,
                                ui.direction,
                                ui.phoneAudio,
                                status,
                                busy,
                                start,
                                edit,
                                apply,
                                ListenActions(direction, route, refreshRoutes, pairDebugging),
                            )
                        }
                    Screen.Computers ->
                        Computers(
                            ui,
                            selected,
                            busy,
                            select,
                            pair,
                            confirmPair,
                            cancelPair,
                            refresh,
                        )
                    Screen.Settings ->
                        SettingsScreen(
                            ui,
                            status,
                            busy,
                            edit,
                            apply,
                            voice,
                            refreshReadings,
                            microphoneLevel,
                        )
                }
            }
        }
    }
}
