package audio.litz.ui

import android.content.ClipData
import android.content.ClipboardManager
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import audio.litz.BuildConfig
import audio.litz.R
import audio.litz.StoreOptions
import audio.litz.native.Settings
import audio.litz.native.VoiceSettings
import audio.litz.session.UiState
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

private const val SOURCE_URL = "https://github.com/ArturoAtomplay/litz-audio"

@Composable
internal fun SettingsScreen(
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
