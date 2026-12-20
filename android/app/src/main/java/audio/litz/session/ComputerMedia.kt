package audio.litz.session

import android.content.Context
import android.media.MediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import audio.litz.R
import audio.litz.native.MediaAction
import audio.litz.native.MediaState
import audio.litz.native.MediaStatus

/**
 * The computer's media player as the phone's media session, while the phone listens to the
 * computer: the lock screen, headset buttons and watches control the computer through it. Created
 * when listening to the computer starts and released when it stops.
 */
internal class ComputerMedia(
    context: Context,
    private val control: (MediaAction) -> Unit,
    private val muteComputer: (Boolean) -> Unit,
    private val stop: () -> Unit,
) {
    private val session =
        MediaSession(context, "Litz").apply {
            setCallback(
                object : MediaSession.Callback() {
                    override fun onPlay() = control(MediaAction.PLAY)

                    override fun onPause() = control(MediaAction.PAUSE)

                    override fun onSkipToNext() = control(MediaAction.NEXT)

                    override fun onSkipToPrevious() = control(MediaAction.PREVIOUS)

                    override fun onStop() = stop()

                    override fun onCustomAction(action: String, extras: android.os.Bundle?) {
                        when (action) {
                            MUTE -> muteComputer(true)
                            UNMUTE -> muteComputer(false)
                            STOP -> stop()
                        }
                    }
                }
            )
            isActive = true
        }

    val token: MediaSession.Token
        get() = session.sessionToken

    /** Shows [media], or [computer]'s name while it plays nothing Litz can name. */
    fun update(computer: String, media: MediaState?, muteComputer: Boolean, labels: Labels) {
        session.setMetadata(
            MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, media?.title ?: computer)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, media?.artist ?: media?.player)
                .putString(MediaMetadata.METADATA_KEY_ALBUM, media?.album)
                .build()
        )
        val actions = media?.actions
        var supported = PlaybackState.ACTION_STOP
        if (actions?.play == true) supported = supported or PlaybackState.ACTION_PLAY
        if (actions?.pause == true) supported = supported or PlaybackState.ACTION_PAUSE
        if (actions?.play == true || actions?.pause == true)
            supported = supported or PlaybackState.ACTION_PLAY_PAUSE
        if (actions?.next == true) supported = supported or PlaybackState.ACTION_SKIP_TO_NEXT
        if (actions?.previous == true)
            supported = supported or PlaybackState.ACTION_SKIP_TO_PREVIOUS
        val state =
            when (media?.status) {
                MediaStatus.PAUSED -> PlaybackState.STATE_PAUSED
                MediaStatus.STOPPED -> PlaybackState.STATE_STOPPED
                // The computer's sound reaches the phone either way.
                MediaStatus.PLAYING,
                null -> PlaybackState.STATE_PLAYING
            }
        session.setPlaybackState(
            PlaybackState.Builder()
                .setActions(supported)
                .setState(state, PlaybackState.PLAYBACK_POSITION_UNKNOWN, 1f)
                .apply {
                    addCustomAction(
                        if (muteComputer) UNMUTE else MUTE,
                        if (muteComputer) labels.unmute else labels.mute,
                        if (muteComputer) R.drawable.ic_speaker_off else R.drawable.ic_speaker_on,
                    )
                    addCustomAction(STOP, labels.stop, R.drawable.ic_media_stop)
                }
                .build()
        )
    }

    fun release() {
        session.isActive = false
        session.release()
    }

    /** The words the session shows, from the app's resources. */
    data class Labels(val mute: String, val unmute: String, val stop: String)

    companion object {
        const val MUTE = "audio.litz.MUTE_COMPUTER"
        const val UNMUTE = "audio.litz.UNMUTE_COMPUTER"
        const val STOP = "audio.litz.STOP_LISTENING"
    }
}
