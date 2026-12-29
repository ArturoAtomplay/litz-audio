package audio.litz.data

import android.content.Context
import android.os.Bundle
import androidx.datastore.preferences.core.booleanPreferencesKey
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.floatPreferencesKey
import androidx.datastore.preferences.core.intPreferencesKey
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStore
import audio.litz.native.Listen
import audio.litz.native.Microphone
import audio.litz.native.Mutes
import audio.litz.native.Settings
import audio.litz.native.isCaptureSource
import kotlinx.coroutines.flow.first

internal val Context.preferences by preferencesDataStore("preferences")

internal fun Settings.toBundle(): Bundle =
    Bundle().apply {
        putBoolean("mic", microphone.enabled)
        putString("listen", listen.name)
        putBoolean("muted", microphone.muted)
        putBoolean("mute_computer", mutes.computer)
        putBoolean("mute_phone", mutes.phone)
        putFloat("playback_gain", playbackGain)
        putInt("input", input)
        putInt("source", source)
        putInt("output", output)
        putBoolean("reconnect", reconnect)
        takeover?.let { putLong("takeover", it.toLong()) }
        putBoolean("raw_supported", rawSupported)
        putIntArray("headset_ids", headsetIds.toIntArray())
    }

internal fun settingsFrom(bundle: Bundle): Settings =
    Settings(
        microphone =
            Microphone(enabled = bundle.getBoolean("mic"), muted = bundle.getBoolean("muted")),
        listen = bundle.getString("listen")?.let(Listen::valueOf) ?: Listen.OFF,
        mutes =
            Mutes(
                computer = bundle.getBoolean("mute_computer"),
                phone = bundle.getBoolean("mute_phone"),
            ),
        playbackGain = bundle.getFloat("playback_gain", 1f),
        input = bundle.getInt("input"),
        source = bundle.getInt("source"),
        output = bundle.getInt("output"),
        reconnect = bundle.getBoolean("reconnect", true),
        takeover =
            if (bundle.containsKey("takeover")) bundle.getLong("takeover").toULong() else null,
        rawSupported = bundle.getBoolean("raw_supported"),
        headsetIds = bundle.getIntArray("headset_ids")?.toList().orEmpty(),
    )

internal data class PreferenceDraft(
    val source: Int? = null,
    val playbackGain: Float? = null,
    val reconnect: Boolean? = null,
) {
    fun withChanges(before: Settings, after: Settings) =
        copy(
            source = if (before.source != after.source) after.source else source,
            playbackGain =
                if (before.playbackGain != after.playbackGain) after.playbackGain else playbackGain,
            reconnect = if (before.reconnect != after.reconnect) after.reconnect else reconnect,
        )
}

internal fun mergePreferences(actual: Settings, draft: PreferenceDraft?): Settings =
    actual.copy(
        playbackGain = draft?.playbackGain ?: actual.playbackGain,
        source = draft?.source ?: actual.source,
        reconnect = draft?.reconnect ?: actual.reconnect,
    )

internal class Preferences(private val context: Context) {
    private val source = intPreferencesKey("source")
    private val playbackGain = floatPreferencesKey("playback_gain")
    private val reconnect = booleanPreferencesKey("reconnect")
    private val muteComputer = booleanPreferencesKey("mute_computer")
    private val mutePhone = booleanPreferencesKey("mute_phone")
    private val direction = stringPreferencesKey("listen_direction")

    suspend fun read(): Settings {
        val p = context.preferences.data.first()
        return Settings(
            listen = Listen.OFF,
            playbackGain = p[playbackGain]?.takeIf(Float::isFinite)?.coerceIn(0f, 2f) ?: 1f,
            reconnect = p[reconnect] ?: true,
            mutes = Mutes(computer = p[muteComputer] ?: false, phone = p[mutePhone] ?: false),
            source = p[source]?.takeIf(::isCaptureSource) ?: 0,
        )
    }

    /** The direction listening last started in; computer to phone until one is chosen. */
    suspend fun direction(): Listen =
        context.preferences.data.first()[direction]?.let { name ->
            Listen.entries.firstOrNull { it.name == name && it != Listen.OFF }
        } ?: Listen.COMPUTER

    suspend fun writeDirection(listen: Listen) {
        if (listen == Listen.OFF) return
        context.preferences.edit { it[direction] = listen.name }
    }

    suspend fun writeChanged(before: Settings, after: Settings) {
        context.preferences.edit { p ->
            if (before.source != after.source) p[source] = after.source
            if (before.playbackGain != after.playbackGain) p[playbackGain] = after.playbackGain
            if (before.reconnect != after.reconnect) p[reconnect] = after.reconnect
            if (before.mutes.computer != after.mutes.computer)
                p[muteComputer] = after.mutes.computer
            if (before.mutes.phone != after.mutes.phone) p[mutePhone] = after.mutes.phone
        }
    }
}
