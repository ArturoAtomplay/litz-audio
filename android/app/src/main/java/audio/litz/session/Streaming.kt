package audio.litz.session

import audio.litz.native.Listen
import audio.litz.native.Settings

/** Whether anything streams: the microphone, or listening either way. */
internal val Settings.streaming: Boolean
    get() = microphone.enabled || listen != Listen.OFF

/** These settings with nothing streaming. */
internal fun Settings.stopped(): Settings =
    copy(microphone = microphone.copy(enabled = false), listen = Listen.OFF)
