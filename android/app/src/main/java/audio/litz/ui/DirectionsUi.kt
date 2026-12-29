package audio.litz.ui

import android.content.Intent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import audio.litz.R
import audio.litz.native.DesktopRoutes
import audio.litz.native.Listen
import audio.litz.native.Route
import audio.litz.native.Settings
import audio.litz.session.PhoneAudio

@Composable
internal fun MicrophoneCard(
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
internal fun ListenCard(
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
