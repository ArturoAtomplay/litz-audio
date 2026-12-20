package audio.litz.audio

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import audio.litz.R
import audio.litz.discovery.WirelessDebugging
import audio.litz.session.stopped
import audio.litz.ui.UiText
import audio.litz.ui.text
import java.io.DataInputStream
import java.io.IOException
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.nio.ByteBuffer
import java.util.concurrent.Executors

/**
 * Sends what the phone plays to [deliver], from its own thread, through [ShellCapture]. It starts
 * the helper through [debugging] when it does not run, and again when adbd ends it, as adbd does
 * whenever it restarts, such as when the USB connection changes. [onStopped] runs on the main
 * thread with the reason when the helper cannot start, or keeps ending as soon as it starts.
 */
internal class ShellAudio(
    private val debugging: WirelessDebugging,
    phoneSounds: Boolean,
    private val deliver: (ByteBuffer) -> Unit,
    onStopped: (UiText) -> Unit,
) {
    @Volatile private var running = true
    /** Starting the helper can wait on the network for a long time. */
    @Volatile private var starting = true
    @Volatile private var phoneSounds = phoneSounds
    @Volatile private var connection: Socket? = null
    /** Writes to the helper, which Android forbids on the main thread. */
    private val control = Executors.newSingleThreadExecutor()

    private val thread =
        Thread(
                {
                    var switched = false
                    try {
                        var failures = 0
                        while (running) {
                            starting = true
                            switched = debugging.startHelper() || switched
                            starting = false
                            val began = SystemClock.elapsedRealtime()
                            try {
                                capture()
                            } catch (e: IOException) {
                                if (!running) break
                                val steady = SystemClock.elapsedRealtime() - began > STEADY_MS
                                failures = if (steady) 1 else failures + 1
                                if (failures > RESTARTS) throw e
                            }
                        }
                    } catch (e: IOException) {
                        if (running)
                            stopped(onStopped, UiText(R.string.message_phone_audio_stopped))
                    } catch (e: Exception) {
                        if (running) stopped(onStopped, e.text())
                    } finally {
                        if (switched) debugging.switchOff()
                    }
                },
                "litz-shell-audio",
            )
            .apply {
                priority = Thread.MAX_PRIORITY
                start()
            }

    /** Captures until the helper goes away or [close] ends it, which both throw. */
    private fun capture() {
        val socket = Socket()
        connection = socket
        if (!running) throw IOException("closed")
        socket.connect(InetSocketAddress(InetAddress.getLoopbackAddress(), ShellCapture.PORT))
        val input = DataInputStream(socket.inputStream)
        if (input.read() != ShellCapture.READY) throw IOException("not ready")
        socket.outputStream.write(byteArrayOf(ShellCapture.CAPTURE.toByte(), request(phoneSounds)))
        if (input.read() != ShellCapture.CAPTURING) throw IOException("refused")
        // The engine copies each block before deliver returns.
        val scratch = ByteArray(ShellCapture.BLOCK)
        val block = ByteBuffer.allocateDirect(ShellCapture.BLOCK)
        while (true) {
            input.readFully(scratch)
            block.clear()
            block.put(scratch)
            block.flip()
            deliver(block)
        }
    }

    /** Lets the phone sound while the computer plays it, or keeps it silent. */
    fun phoneSounds(sounds: Boolean) {
        if (sounds == phoneSounds) return
        phoneSounds = sounds
        control.execute {
            try {
                connection?.outputStream?.write(request(sounds).toInt())
            } catch (_: IOException) {
                // A capture starting again sends the current choice.
            }
        }
    }

    private fun request(sounds: Boolean): Byte =
        (if (sounds) ShellCapture.PHONE_SOUNDS else ShellCapture.PHONE_SILENT).toByte()

    private fun stopped(onStopped: (UiText) -> Unit, reason: UiText) {
        Handler(Looper.getMainLooper()).post { onStopped(reason) }
    }

    /**
     * Ends the capture, which gives the sound back to the phone. A start still under way is
     * interrupted instead of awaited; it then leaves without capturing.
     */
    fun close() {
        running = false
        control.shutdownNow()
        // Closing also returns a read that is waiting for audio.
        connection?.close()
        if (starting) thread.interrupt() else thread.join()
    }

    companion object {
        /** A capture that lasted this long ended for a reason outside the helper. */
        private const val STEADY_MS = 5_000L
        /** How many times in a row the helper may end soon after starting. */
        private const val RESTARTS = 3

        /**
         * Whether the helper runs and serves this app, without starting a capture; it blocks on the
         * network. An app holding the port first could only send audio, which it can do anyway by
         * playing it.
         */
        fun available(): Boolean =
            try {
                Socket(InetAddress.getLoopbackAddress(), ShellCapture.PORT).use {
                    it.inputStream.read() == ShellCapture.READY
                }
            } catch (_: IOException) {
                false
            }
    }
}
