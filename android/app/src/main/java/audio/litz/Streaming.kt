package audio.litz

import audio.litz.native.Listen
import audio.litz.native.Settings

/** Whether anything streams: the microphone, or listening either way. */
internal val Settings.streaming: Boolean
    get() = mic || listen != Listen.OFF

/** These settings with nothing streaming. */
internal fun Settings.stopped(): Settings = copy(mic = false, listen = Listen.OFF)
