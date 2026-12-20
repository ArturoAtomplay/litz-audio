package audio.litz

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import androidx.activity.compose.BackHandler
import androidx.annotation.StringRes
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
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
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import audio.litz.native.DesktopRoutes
import audio.litz.native.Listen
import audio.litz.native.Route
import audio.litz.native.SavedComputer
import audio.litz.native.SessionState
import audio.litz.native.Settings
import audio.litz.native.VoiceSettings
import audio.litz.native.manualEndpoint
import kotlinx.coroutines.delay

internal val microphoneSources =
    listOf(
        MicrophoneSource(0, R.string.source_automatic, R.string.source_automatic_description),
        MicrophoneSource(1, R.string.source_standard, R.string.source_standard_description),
        MicrophoneSource(7, R.string.source_calls, R.string.source_calls_description),
        MicrophoneSource(6, R.string.source_speech, R.string.source_speech_description),
        MicrophoneSource(10, R.string.source_performance, R.string.source_performance_description),
        MicrophoneSource(5, R.string.source_camera, R.string.source_camera_description),
        MicrophoneSource(9, R.string.source_raw, R.string.source_raw_description),
    )

internal data class MicrophoneSource(
    val value: Int,
    @param:StringRes val title: Int,
    @param:StringRes val description: Int,
)

private enum class Screen {
    Home,
    Computers,
    Settings,
}

private const val SOURCE_URL = "https://github.com/ArturoAtomplay/litz-audio"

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

/** How the phone reaches the computer; Tethered is Wi-Fi while a USB tether is up. */
private enum class Link {
    Usb,
    Tethered,
    Wifi,
}

@Composable
private fun ComputerCard(
    computer: SavedComputer,
    ui: UiState,
    status: Snapshot,
    busy: Boolean,
    connect: () -> Unit,
    change: () -> Unit,
    forget: () -> Unit,
    pairAgain: (NearbyComputer) -> Unit,
) {
    val nearby = ui.nearby.firstOrNull { it.fingerprint == computer.fingerprint }
    val seen = nearby != null || ui.usb?.endpoint?.first == computer.fingerprint
    val connecting =
        status.state == SessionState.RECONNECTING ||
            (ui.session.pending && !status.connected && (!ui.quiet || seen))
    val subnets = ui.usb?.subnets
    val link =
        when {
            subnets == null -> null
            status.endpoint?.let { endpoint -> subnets.any { it.contains(endpoint) } } == true ->
                Link.Usb
            subnets.isNotEmpty() -> Link.Tethered
            else -> Link.Wifi
        }
    val (line, color) =
        when {
            status.revoked && !status.connected ->
                stringResource(R.string.status_revoked) to MaterialTheme.colorScheme.error
            status.inUse ->
                stringResource(R.string.status_in_use, status.owner.orEmpty()) to
                    MaterialTheme.colorScheme.tertiary
            status.connected ->
                stringResource(
                    if (link == Link.Usb) R.string.status_connected_usb
                    else R.string.status_connected
                ) to MaterialTheme.colorScheme.primary
            connecting ->
                stringResource(R.string.status_connecting) to MaterialTheme.colorScheme.tertiary
            nearby != null && ui.session.error != null ->
                stringResource(R.string.status_not_answering) to MaterialTheme.colorScheme.outline
            else -> stringResource(R.string.status_offline) to MaterialTheme.colorScheme.outline
        }
    var menu by remember { mutableStateOf(false) }
    var confirmForget by remember { mutableStateOf(false) }
    Card(
        Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(28.dp),
        colors =
            CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.secondaryContainer),
    ) {
        Column(Modifier.padding(start = 20.dp, end = 8.dp, top = 12.dp, bottom = 16.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    computer.name,
                    Modifier.weight(1f),
                    style = MaterialTheme.typography.titleLarge,
                )
                Box {
                    IconButton(onClick = { menu = true }) {
                        Icon(
                            painterResource(R.drawable.ic_more),
                            contentDescription = stringResource(R.string.action_more),
                        )
                    }
                    DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                        DropdownMenuItem(
                            text = { Text(stringResource(R.string.computer_change)) },
                            enabled = !busy,
                            onClick = {
                                menu = false
                                change()
                            },
                        )
                        DropdownMenuItem(
                            text = {
                                Text(
                                    stringResource(R.string.computer_forget),
                                    color = MaterialTheme.colorScheme.error,
                                )
                            },
                            enabled = !busy,
                            onClick = {
                                menu = false
                                confirmForget = true
                            },
                        )
                    }
                }
            }
            Row(
                Modifier.padding(end = 12.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Canvas(Modifier.size(8.dp)) { drawCircle(color) }
                Text(line, style = MaterialTheme.typography.bodyMedium)
            }
            if (status.connected && link == Link.Wifi) UsbTetherHint()
            if (!status.connected && !connecting) {
                Text(
                    when {
                        status.revoked -> stringResource(R.string.hint_pair_again)
                        nearby != null -> stringResource(R.string.hint_firewall)
                        else -> stringResource(R.string.hint_connects_by_itself, computer.name)
                    },
                    Modifier.padding(top = 8.dp, end = 12.dp),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSecondaryContainer,
                )
                Row(Modifier.padding(top = 12.dp)) {
                    if (status.revoked)
                        nearby?.let {
                            Button(onClick = { pairAgain(it) }, enabled = !busy) {
                                Text(stringResource(R.string.action_pair_again))
                            }
                        }
                    else
                        Button(onClick = connect, enabled = !busy) {
                            Text(stringResource(R.string.action_try_again))
                        }
                }
            }
        }
    }
    if (confirmForget)
        AlertDialog(
            containerColor = MaterialTheme.colorScheme.surface,
            onDismissRequest = { confirmForget = false },
            title = { Text(stringResource(R.string.computer_forget_title, computer.name)) },
            text = { Text(stringResource(R.string.computer_forget_body)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmForget = false
                        forget()
                    }
                ) {
                    Text(
                        stringResource(R.string.action_forget),
                        color = MaterialTheme.colorScheme.error,
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmForget = false }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
}

@Composable
private fun PairingCard(
    computer: String,
    ui: UiState,
    confirmPair: () -> Unit,
    cancelPair: () -> Unit,
) {
    Card(Modifier.fillMaxWidth(), shape = RoundedCornerShape(24.dp)) {
        Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            LitzBars(Modifier.size(width = 54.dp, height = 40.dp))
            Text(
                stringResource(R.string.pairing_with, computer),
                style = MaterialTheme.typography.titleLarge,
            )
            val code = ui.pairingCode
            if (code == null) {
                Text(stringResource(R.string.pairing_waiting))
            } else if (ui.pairingConfirm) {
                Text(stringResource(R.string.pairing_confirm_if_showed))
                Text(code, style = MaterialTheme.typography.displaySmall)
                Text(stringResource(R.string.pairing_codes_differ))
                Button(onClick = confirmPair) { Text(stringResource(R.string.action_codes_match)) }
            } else {
                Text(stringResource(R.string.pairing_allow_if_shows))
                Text(code, style = MaterialTheme.typography.displaySmall)
                Text(stringResource(R.string.pairing_codes_differ))
            }
            TextButton(onClick = cancelPair) { Text(stringResource(R.string.action_cancel)) }
        }
    }
}

@Composable
private fun AddComputer(
    ui: UiState,
    busy: Boolean,
    pair: (NearbyComputer) -> Unit,
    confirmPair: () -> Unit,
    cancelPair: () -> Unit,
    refresh: () -> Unit,
) {
    var manualDialog by remember { mutableStateOf(false) }
    ui.pairing?.let { PairingCard(it, ui, confirmPair, cancelPair) }
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Text(
            stringResource(R.string.nearby),
            style = MaterialTheme.typography.titleLarge,
            modifier = Modifier.weight(1f),
        )
        TextButton(onClick = refresh, enabled = !busy) {
            Text(stringResource(R.string.action_refresh))
        }
    }
    val nearby = ui.nearby.filter { n -> ui.saved.none { it.fingerprint == n.fingerprint } }
    if (nearby.isEmpty() && ui.incompatible.isEmpty())
        Text(
            stringResource(if (ui.discovering) R.string.nearby_looking else R.string.nearby_none),
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    nearby.forEach { computer ->
        ChoiceCard(computer.name, stringResource(R.string.nearby_tap_to_pair), enabled = !busy) {
            pair(computer)
        }
    }
    ui.incompatible.forEach { computer ->
        ChoiceCard(
            computer.name,
            stringResource(
                if (computer.newer) R.string.nearby_update_app else R.string.nearby_update_computer
            ),
            enabled = false,
        ) {}
    }
    OutlinedButton(
        onClick = { manualDialog = true },
        enabled = !busy,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(stringResource(R.string.pair_by_ip))
    }
    if (manualDialog) ManualPairDialog(dismiss = { manualDialog = false }, pair = pair)
}

@Composable
private fun ManualPairDialog(dismiss: () -> Unit, pair: (NearbyComputer) -> Unit) {
    var address by remember { mutableStateOf("") }
    var name by remember { mutableStateOf("") }
    val endpoint = manualEndpoint(address)
    val defaultName = stringResource(R.string.computer_default_name)
    AlertDialog(
        onDismissRequest = dismiss,
        title = { Text(stringResource(R.string.pair_by_ip)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(stringResource(R.string.pair_by_ip_body))
                OutlinedTextField(
                    value = address,
                    onValueChange = { address = it.take(21) },
                    label = { Text(stringResource(R.string.ip_address)) },
                    placeholder = { Text("192.168.1.10") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it.take(64) },
                    label = { Text(stringResource(R.string.computer_name_optional)) },
                    singleLine = true,
                )
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    endpoint?.let {
                        pair(NearbyComputer(name.trim().ifEmpty { defaultName }, "", it))
                        dismiss()
                    }
                },
                enabled = endpoint != null,
            ) {
                Text(stringResource(R.string.action_pair))
            }
        },
        dismissButton = {
            TextButton(onClick = dismiss) { Text(stringResource(R.string.action_cancel)) }
        },
    )
}

@Composable
private fun MicrophoneCard(
    settings: Settings,
    status: Snapshot,
    busy: Boolean,
    start: (Settings) -> Unit,
) {
    val takeover = status.generation.takeIf { status.inUse }
    DirectionCard(
        stringResource(R.string.microphone),
        stringResource(R.string.microphone_description),
        settings.microphone.enabled,
        status.error(0),
        busy,
        toggle = { on ->
            start(
                settings.copy(
                    microphone = settings.microphone.copy(enabled = on, muted = false),
                    input = 0,
                    output = 0,
                    takeover = takeover,
                )
            )
        },
    ) {
        SettingRow(
            stringResource(R.string.mute),
            stringResource(R.string.mute_description),
            enabled = !busy && takeover == null,
            onClick = {
                start(
                    settings.copy(
                        microphone = settings.microphone.copy(muted = !settings.microphone.muted)
                    )
                )
            },
        ) {
            Switch(
                checked = settings.microphone.muted,
                onCheckedChange = null,
                enabled = !busy && takeover == null,
            )
        }
    }
}

/** What the listening card can ask of the session, besides starting it. */
internal class ListenActions(
    val direction: (Listen) -> Unit,
    val route: (ULong, Route) -> Unit,
    val refreshRoutes: () -> Unit,
    val pairDebugging: () -> Unit,
)

@Composable
private fun ListenCard(
    settings: Settings,
    direction: Listen,
    phoneAudio: PhoneAudio,
    status: Snapshot,
    busy: Boolean,
    start: (Settings) -> Unit,
    edit: (Settings) -> Unit,
    apply: () -> Unit,
    actions: ListenActions,
) {
    val takeover = status.generation.takeIf { status.inUse }
    val on = settings.listen != Listen.OFF
    val shown = if (on) settings.listen else direction
    val ready = shown != Listen.PHONE || phoneAudio == PhoneAudio.READY
    fun listen(listen: Listen) =
        start(settings.copy(listen = listen, input = 0, output = 0, takeover = takeover))
    DirectionCard(
        stringResource(R.string.listen),
        stringResource(
            if (shown == Listen.PHONE) R.string.listen_phone_summary
            else R.string.listen_computer_description
        ),
        on,
        status.error(1),
        busy || (!on && !ready),
        toggle = { listen(if (it) shown else Listen.OFF) },
        choice = {
            DirectionChoice(shown, phoneAudio != PhoneAudio.UNSUPPORTED, enabled = !busy) { next ->
                actions.direction(next)
                val nextReady = next != Listen.PHONE || phoneAudio == PhoneAudio.READY
                if (on && next != settings.listen) listen(if (nextReady) next else Listen.OFF)
            }
            if (!ready) PhoneSetup(phoneAudio, actions.pairDebugging)
        },
    ) {
        val routes = status.routes
        val controls = !busy && status.connected && !status.inUse
        when (shown) {
            Listen.PHONE -> {
                Text(
                    stringResource(R.string.listen_phone_description),
                    Modifier.padding(horizontal = 20.dp, vertical = 12.dp),
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                ComputerOutput(
                    stringResource(R.string.sound_to),
                    routes,
                    controls,
                    actions.route,
                    actions.refreshRoutes,
                )
                SettingRow(
                    stringResource(R.string.mute_phone),
                    stringResource(R.string.mute_phone_description),
                    enabled = !busy && !status.inUse,
                    onClick = {
                        start(
                            settings.copy(
                                mutes = settings.mutes.copy(phone = !settings.mutes.phone)
                            )
                        )
                    },
                ) {
                    Switch(
                        checked = settings.mutes.phone,
                        onCheckedChange = null,
                        enabled = !busy && !status.inUse,
                    )
                }
            }
            Listen.COMPUTER,
            Listen.OFF -> {
                ListeningVolume(settings, enabled = !busy && !status.inUse, edit, apply)
                ComputerOutput(
                    stringResource(R.string.sound_from),
                    routes,
                    controls,
                    actions.route,
                    actions.refreshRoutes,
                )
                SettingRow(
                    stringResource(R.string.mute_computer),
                    stringResource(R.string.mute_computer_description),
                    enabled = !busy && !status.inUse,
                    onClick = {
                        start(
                            settings.copy(
                                mutes = settings.mutes.copy(computer = !settings.mutes.computer)
                            )
                        )
                    },
                ) {
                    Switch(
                        checked = settings.mutes.computer,
                        onCheckedChange = null,
                        enabled = !busy && !status.inUse,
                    )
                }
            }
        }
    }
}

@Composable
private fun ListeningVolume(
    settings: Settings,
    enabled: Boolean,
    edit: (Settings) -> Unit,
    apply: () -> Unit,
) {
    val listeningVolume = stringResource(R.string.volume_listening)
    Column(Modifier.padding(horizontal = 20.dp, vertical = 8.dp)) {
        Row(Modifier.fillMaxWidth()) {
            Text(
                stringResource(R.string.volume),
                Modifier.weight(1f),
                style = MaterialTheme.typography.bodyLarge,
            )
            Text(
                stringResource(R.string.volume_percent, (settings.playbackGain * 100).toInt()),
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Slider(
            value = settings.playbackGain,
            onValueChange = { edit(settings.copy(playbackGain = it)) },
            valueRange = 0f..2f,
            enabled = enabled,
            modifier = Modifier.semantics { contentDescription = listeningVolume },
            onValueChangeFinished = apply,
        )
        Text(
            stringResource(R.string.volume_boost_hint),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** Which way listening goes; the phone's own sound needs Android 10. */
/**
 * The one-time setup listening to the phone needs: Litz reaches the shell user through wireless
 * debugging, which hides among the developer options.
 */
@Composable
private fun PhoneSetup(phoneAudio: PhoneAudio, pair: () -> Unit) {
    val context = LocalContext.current
    Column(
        Modifier.padding(horizontal = 20.dp).padding(bottom = 12.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        val steps =
            when (phoneAudio) {
                PhoneAudio.UNSUPPORTED -> R.string.listen_phone_unsupported
                PhoneAudio.DEVELOPER_OPTIONS -> R.string.debugging_developer_options
                PhoneAudio.PAIRING,
                PhoneAudio.READY -> R.string.debugging_steps
            }
        Text(
            stringResource(steps),
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        when (phoneAudio) {
            PhoneAudio.DEVELOPER_OPTIONS ->
                OutlinedButton(
                    onClick = {
                        context.startActivity(
                            Intent(android.provider.Settings.ACTION_DEVICE_INFO_SETTINGS)
                        )
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(stringResource(R.string.debugging_open_about))
                }
            PhoneAudio.PAIRING ->
                OutlinedButton(onClick = pair, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.debugging_pair))
                }
            PhoneAudio.UNSUPPORTED,
            PhoneAudio.READY -> Unit
        }
    }
}

@Composable
private fun DirectionChoice(
    shown: Listen,
    phoneSupported: Boolean,
    enabled: Boolean,
    choose: (Listen) -> Unit,
) {
    val options =
        listOf(Listen.COMPUTER to R.string.listen_computer, Listen.PHONE to R.string.listen_phone)
    Column(Modifier.padding(horizontal = 20.dp).padding(bottom = 12.dp)) {
        SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth()) {
            options.forEachIndexed { index, (listen, label) ->
                SegmentedButton(
                    selected = shown == listen,
                    onClick = { choose(listen) },
                    shape = SegmentedButtonDefaults.itemShape(index, options.size),
                    enabled = enabled && (listen != Listen.PHONE || phoneSupported),
                ) {
                    Text(stringResource(label), maxLines = 1)
                }
            }
        }
        if (!phoneSupported)
            Text(
                stringResource(R.string.listen_phone_unsupported),
                Modifier.padding(top = 4.dp),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
    }
}

@Composable
private fun DirectionCard(
    title: String,
    description: String,
    on: Boolean,
    error: UiText?,
    busy: Boolean,
    toggle: (Boolean) -> Unit,
    choice: @Composable ColumnScope.() -> Unit = {},
    details: @Composable ColumnScope.() -> Unit,
) {
    OutlinedCard(Modifier.fillMaxWidth(), shape = RoundedCornerShape(24.dp)) {
        Column(Modifier.padding(vertical = 6.dp)) {
            Row(
                Modifier.fillMaxWidth()
                    .toggleable(
                        value = on,
                        enabled = !busy,
                        role = Role.Switch,
                        onValueChange = toggle,
                    )
                    .semantics { contentDescription = title }
                    .padding(horizontal = 20.dp, vertical = 14.dp),
                horizontalArrangement = Arrangement.spacedBy(16.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(title, style = MaterialTheme.typography.titleMedium)
                    Text(
                        description,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Switch(checked = on, onCheckedChange = null, enabled = !busy)
            }
            choice()
            if (on) {
                HorizontalDivider(Modifier.padding(horizontal = 20.dp))
                details()
            }
            error?.let {
                Box(Modifier.padding(horizontal = 16.dp, vertical = 8.dp)) {
                    Notice(it.resolve(), error = true)
                }
            }
        }
    }
}

@Composable
private fun ComputerOutput(
    title: String,
    routes: DesktopRoutes?,
    enabled: Boolean,
    route: (ULong, Route) -> Unit,
    refresh: () -> Unit,
) {
    var outputs by remember { mutableStateOf(false) }
    SettingRow(
        title,
        routes?.let { routeDescription(it.effective, it) } ?: stringResource(R.string.unavailable),
        enabled = enabled && routes != null,
        onClick = {
            refresh()
            outputs = true
        },
    )
    if (outputs && routes != null) {
        val mirror = routes.effective as? Route.Mirror
        fun choose(name: String?) {
            route(routes.revision, Route.Mirror(name))
            outputs = false
        }
        AudioChoiceSheet(title, dismiss = { outputs = false }) {
            AudioChoiceRow(
                stringResource(R.string.output_default),
                selected = mirror != null && mirror.name == null,
                enabled = enabled,
                description = stringResource(R.string.output_default_description),
            ) {
                choose(null)
            }
            routes.endpoints.forEach { endpoint ->
                val chosen = mirror?.name == endpoint.name
                AudioChoiceRow(
                    endpoint.label,
                    selected = chosen,
                    enabled = enabled,
                    description =
                        stringResource(R.string.output_waiting).takeIf {
                            chosen && routes.resolved != endpoint.name
                        },
                ) {
                    choose(endpoint.name)
                }
            }
        }
    }
}

@Composable
private fun SettingsScreen(
    ui: UiState,
    status: Snapshot,
    busy: Boolean,
    edit: (Settings) -> Unit,
    apply: () -> Unit,
    voice: (ULong, VoiceSettings) -> Unit,
    refreshReadings: () -> Unit,
    microphoneLevel: () -> Float?,
) {
    LaunchedEffect(Unit) {
        while (true) {
            refreshReadings()
            delay(500)
        }
    }
    var sources by remember { mutableStateOf(false) }
    val context = LocalContext.current
    SectionHeader(stringResource(R.string.settings_phone_microphone))
    OutlinedCard(Modifier.fillMaxWidth(), shape = RoundedCornerShape(24.dp)) {
        Column(Modifier.padding(vertical = 6.dp)) {
            SettingRow(
                stringResource(R.string.recording_mode),
                recordingModeDescription(context, ui.settings.source, status),
                enabled = !busy,
                onClick = { sources = true },
            )
        }
    }
    if (sources)
        AudioChoiceSheet(stringResource(R.string.recording_mode), dismiss = { sources = false }) {
            microphoneSources.forEach { source ->
                AudioChoiceRow(
                    stringResource(source.title),
                    selected = ui.settings.source == source.value,
                    enabled = !busy,
                    description = stringResource(source.description),
                ) {
                    edit(ui.settings.copy(source = source.value))
                    apply()
                    sources = false
                }
            }
        }
    SectionHeader(stringResource(R.string.voice_header))
    voiceRuntimeDescription(status)?.let { Notice(it.resolve()) }
    val routes = status.routes
    if (routes == null)
        OutlinedCard(Modifier.fillMaxWidth(), shape = RoundedCornerShape(24.dp)) {
            Column(Modifier.padding(vertical = 6.dp)) {
                SettingRow(
                    stringResource(R.string.voice_not_connected),
                    stringResource(R.string.voice_connect_hint),
                    enabled = false,
                )
            }
        }
    else
        VoiceControls(
            ui.selected,
            routes.revision,
            VoicePreferences.from(routes.voice),
            enabled = !busy && !status.inUse && status.connected,
            supported = routes.suppressionAlgorithms,
            failure = ui.session.error,
            inputLevel = microphoneLevel.takeIf { status.running(0) },
            apply = voice,
        )
    SectionHeader(stringResource(R.string.about))
    val uriHandler = LocalUriHandler.current
    var details by rememberSaveable { mutableStateOf(false) }
    OutlinedCard(Modifier.fillMaxWidth(), shape = RoundedCornerShape(24.dp)) {
        Column(Modifier.padding(vertical = 6.dp)) {
            SettingRow(
                stringResource(R.string.about_version, BuildConfig.VERSION_NAME),
                stringResource(R.string.about_license),
            )
            SettingRow(
                stringResource(R.string.source_code),
                "github.com/ArturoAtomplay/litz-audio",
                onClick = { uriHandler.openUri(SOURCE_URL) },
            )
            StoreOptions()
            SettingRow(
                stringResource(R.string.diagnostics),
                stringResource(R.string.diagnostics_description),
                onClick = { details = !details },
            ) {
                Text(
                    stringResource(if (details) R.string.action_hide else R.string.action_show),
                    style = MaterialTheme.typography.labelLarge,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            if (details) {
                val sections = diagnostics(context, ui, status)
                val clipLabel = stringResource(R.string.diagnostics)
                Surface(
                    Modifier.fillMaxWidth().padding(horizontal = 16.dp),
                    shape = RoundedCornerShape(16.dp),
                    color = MaterialTheme.colorScheme.surfaceContainerHighest,
                ) {
                    Column(
                        Modifier.padding(16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        sections.forEach { section ->
                            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                Text(
                                    section.title,
                                    style = MaterialTheme.typography.labelLarge,
                                    color = MaterialTheme.colorScheme.primary,
                                )
                                section.rows.forEach { (label, value) ->
                                    Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                                        Text(
                                            label,
                                            Modifier.weight(1f),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                        Text(
                                            value,
                                            Modifier.weight(1.4f),
                                            style = MaterialTheme.typography.bodySmall,
                                            textAlign = TextAlign.End,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
                TextButton(
                    onClick = {
                        context
                            .getSystemService(ClipboardManager::class.java)
                            .setPrimaryClip(
                                ClipData.newPlainText(
                                    clipLabel,
                                    diagnosticText(diagnostics(context.inEnglish(), ui, status)),
                                )
                            )
                    },
                    modifier = Modifier.padding(horizontal = 8.dp),
                ) {
                    Text(stringResource(R.string.diagnostics_copy))
                }
            }
        }
    }
}

@Composable
private fun ChoiceCard(name: String, state: String, enabled: Boolean, action: () -> Unit) {
    OutlinedCard(
        onClick = action,
        enabled = enabled,
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(24.dp),
    ) {
        SettingValue(name, state, enabled = enabled)
    }
}

@Composable
private fun UsbTetherHint() {
    val context = LocalContext.current
    var lost by rememberSaveable { mutableStateOf(false) }
    Row(Modifier.padding(top = 4.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(
            stringResource(if (lost) R.string.usb_find_it else R.string.usb_hint),
            Modifier.weight(1f),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSecondaryContainer,
        )
        TextButton(onClick = { lost = !UsbTether.open(context) }) {
            Text(stringResource(R.string.action_open_settings))
        }
    }
}

@Composable
private fun Notice(text: String, error: Boolean = false) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        color =
            if (error) MaterialTheme.colorScheme.errorContainer
            else MaterialTheme.colorScheme.surfaceVariant,
        contentColor =
            if (error) MaterialTheme.colorScheme.onErrorContainer
            else MaterialTheme.colorScheme.onSurfaceVariant,
        shape = RoundedCornerShape(20.dp),
    ) {
        Text(text, Modifier.padding(16.dp))
    }
}

@Composable
private fun Computers(
    ui: UiState,
    selected: SavedComputer?,
    busy: Boolean,
    select: (SavedComputer) -> Unit,
    pair: (NearbyComputer) -> Unit,
    confirmPair: () -> Unit,
    cancelPair: () -> Unit,
    refresh: () -> Unit,
) {
    val others = ui.saved.filter { it.fingerprint != ui.selected }
    if (selected != null || others.isNotEmpty()) {
        Text(stringResource(R.string.computers_yours), style = MaterialTheme.typography.titleLarge)
        selected?.let {
            OutlinedCard(Modifier.fillMaxWidth(), shape = RoundedCornerShape(24.dp)) {
                SettingValue(it.name, stringResource(R.string.computer_using_now), enabled = false)
            }
        }
        others.forEach { computer ->
            ChoiceCard(
                computer.name,
                stringResource(R.string.computer_tap_to_switch),
                enabled = !busy,
            ) {
                select(computer)
            }
        }
    }
    AddComputer(ui, busy, pair, confirmPair, cancelPair, refresh)
}
