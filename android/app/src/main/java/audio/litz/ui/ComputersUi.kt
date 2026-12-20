package audio.litz.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.unit.dp
import audio.litz.R
import audio.litz.discovery.NearbyComputer
import audio.litz.discovery.UsbTether
import audio.litz.native.SavedComputer
import audio.litz.native.SessionState
import audio.litz.native.manualEndpoint
import audio.litz.session.UiState

/** How the phone reaches the computer; Tethered is Wi-Fi while a USB tether is up. */
private enum class Link {
    Usb,
    Tethered,
    Wifi,
}

@Composable
internal fun ComputerCard(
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
internal fun PairingCard(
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
internal fun AddComputer(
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
internal fun Computers(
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
