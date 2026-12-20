package audio.litz.audio

import android.annotation.SuppressLint
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.system.Os
import android.system.OsConstants
import android.util.Log
import androidx.annotation.RequiresApi
import java.io.File
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import kotlin.system.exitProcess

/**
 * Captures what the phone plays, calls included, for the Litz app. The app starts it through
 * wireless debugging with `app_process`, so it runs as the shell user, which may reroute any app's
 * playback; MediaProjection never reaches calls or apps that refuse capture. Android hands a
 * capture those apps only by taking their sound off the phone, so the helper plays it back on the
 * phone at once. Alarms, ringtones and notifications never pass through it.
 *
 * It lives until the phone restarts or the app it ran from is replaced, and serves one capture at a
 * time on loopback [PORT] to the Litz app alone: SELinux keeps apps from the shell user's Unix
 * sockets, and only privileged users can tell who opened a TCP connection.
 */
internal object ShellCapture {
    const val PORT = 47166
    /** What the helper prints once it listens, before it closes its output. */
    const val STARTED = "started"
    /** What the helper prints when another one already listens. */
    const val RUNNING = "running"
    /** What the helper sends the Litz app once it may capture. */
    const val READY = 2
    /** What the Litz app answers to start a capture; closing instead only checks for the helper. */
    const val CAPTURE = 'C'.code
    /** What the Litz app sends after [CAPTURE], and at any time later, to let the phone sound. */
    const val PHONE_SOUNDS = 'S'.code
    /** What the Litz app sends to keep the phone silent while the computer plays its sound. */
    const val PHONE_SILENT = 'Q'.code
    /** What the helper sends before the audio, or [FAILED] when it cannot capture. */
    const val CAPTURING = 1
    const val FAILED = 0
    const val RATE = 48_000
    /** Ten milliseconds of 16-bit stereo, the engine's packet size. */
    const val BLOCK = RATE / 100 * 4

    private const val TAG = "LitzCapture"
    private const val SHELL_UID = 2000

    /** Started with the Litz app's uid, the only one it serves, on Android 13 or later. */
    @JvmStatic
    @RequiresApi(33)
    fun main(args: Array<String>) {
        val litz = args.single().toInt()
        val apk = File(System.getProperty("java.class.path") ?: error("no class path"))
        val server =
            try {
                ServerSocket(PORT, 1, InetAddress.getLoopbackAddress())
            } catch (_: IOException) {
                println(RUNNING)
                exitProcess(0)
            }
        println(STARTED)
        System.out.flush()
        // The app reads until this output closes; the helper then outlives the call that
        // started it. Closing System.out leaves the descriptor open.
        val nothing = Os.open("/dev/null", OsConstants.O_WRONLY, 0)
        Os.dup2(nothing, 1)
        Os.close(nothing)
        while (true) {
            val client = server.accept()
            // An update installs the app elsewhere and deletes this file, so this code may no
            // longer match the app that connects.
            if (!apk.exists()) exitProcess(0)
            client.use {
                if (owner(it) != litz) return@use
                it.outputStream.write(READY)
                if (it.inputStream.read() == CAPTURE) capture(it, litz)
            }
        }
    }

    /**
     * The uid that opened [client]'s end, from the kernel's socket tables, which only privileged
     * users may read. A loopback connection appears there once from each side.
     */
    private fun owner(client: Socket): Int? =
        listOf("/proc/net/tcp6", "/proc/net/tcp").firstNotNullOfOrNull { table ->
            File(table).useLines { lines ->
                lines.drop(1).firstNotNullOfOrNull { line ->
                    val fields = line.trim().split(Regex("\\s+"))
                    val local = fields[1].substringAfterLast(':').toInt(16)
                    val remote = fields[2].substringAfterLast(':').toInt(16)
                    if (local == client.port && remote == client.localPort) fields[7].toInt()
                    else null
                }
            }
        }

    /**
     * Sends the phone's sound to [client] until the app closes it, letting the phone sound as the
     * app asks.
     */
    @RequiresApi(33)
    private fun capture(client: Socket, litz: Int) {
        val reroutes =
            try {
                listOf(
                    // Played on the music stream; the phone's media volume applies to them.
                    Reroute(
                        intArrayOf(
                            AudioAttributes.USAGE_MEDIA,
                            AudioAttributes.USAGE_GAME,
                            AudioAttributes.USAGE_UNKNOWN,
                            AudioAttributes.USAGE_ASSISTANT,
                        ),
                        AudioAttributes.USAGE_MEDIA,
                        litz,
                    ),
                    Reroute(
                        intArrayOf(AudioAttributes.USAGE_VOICE_COMMUNICATION),
                        AudioAttributes.USAGE_VOICE_COMMUNICATION,
                        litz,
                    ),
                )
            } catch (e: ReflectiveOperationException) {
                Log.e(TAG, "cannot reroute the phone's sound", e)
                client.outputStream.write(FAILED)
                return
            }
        val (media, calls) = reroutes
        val outgoing = ArrayBlockingQueue<ByteArray>(QUEUED)
        try {
            val input = client.inputStream
            fun follow(request: Int) = reroutes.forEach { it.replay = request == PHONE_SOUNDS }
            follow(input.read())
            client.outputStream.write(CAPTURING)
            thread(name = "litz-phone-sound") {
                try {
                    while (true) follow(input.read().takeIf { it >= 0 } ?: break)
                } catch (_: IOException) {
                    // The capture ended.
                }
            }
            calls.start { block -> calls.queued.offer(block) }
            media.start { block ->
                calls.queued.poll()?.let { add(block, it) }
                while (!outgoing.offer(block)) outgoing.poll()
            }
            val output = client.outputStream
            while (true) output.write(outgoing.poll(1, TimeUnit.SECONDS) ?: continue)
        } catch (_: IOException) {
            // The app closed the socket: listening ended.
        } finally {
            reroutes.forEach(Reroute::close)
        }
    }

    /** Adds [other] into [block], both 16-bit stereo, clipping at full scale. */
    private fun add(block: ByteArray, other: ByteArray) {
        for (i in block.indices step 2) {
            val sum = sample(block, i) + sample(other, i)
            val clipped = sum.coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt())
            block[i] = clipped.toByte()
            block[i + 1] = (clipped shr 8).toByte()
        }
    }

    private fun sample(bytes: ByteArray, i: Int) =
        (bytes[i].toInt() and 0xff) or (bytes[i + 1].toInt() shl 8)

    /**
     * Takes [usages] off the phone into a recording through the hidden AudioPolicy API that the
     * shell user's MODIFY_AUDIO_ROUTING allows, and plays what it records back on the phone as
     * [playedAs], so routing and volume stay the phone's. The helper's own playback stays out of
     * the recording, and so does the Litz app's. Unregistering gives the sound back to the phone.
     */
    @RequiresApi(33)
    @SuppressLint("PrivateApi", "DiscouragedPrivateApi", "SoonBlockedPrivateApi")
    private class Reroute(usages: IntArray, playedAs: Int, litz: Int) : AutoCloseable {
        private val policyClass = Class.forName("android.media.audiopolicy.AudioPolicy")
        private val policy: Any
        private val record: AudioRecord
        private val track: AudioTrack
        private var reader: Thread? = null
        @Volatile private var running = true
        /** Whether the phone plays what is recorded. */
        @Volatile var replay = true
        /** Blocks waiting to be mixed in elsewhere, bounded so drift never adds delay. */
        val queued = ArrayBlockingQueue<ByteArray>(QUEUED)

        init {
            val ruleClass = Class.forName("android.media.audiopolicy.AudioMixingRule")
            val ruleBuilder = Class.forName("android.media.audiopolicy.AudioMixingRule\$Builder")
            val mixClass = Class.forName("android.media.audiopolicy.AudioMix")
            val mixBuilder = Class.forName("android.media.audiopolicy.AudioMix\$Builder")
            val policyBuilder = Class.forName("android.media.audiopolicy.AudioPolicy\$Builder")
            fun constant(name: String) = ruleClass.getField(name).getInt(null)

            val rule = ruleBuilder.getConstructor().newInstance()
            ruleBuilder
                .getMethod("setTargetMixRole", Int::class.java)
                .invoke(rule, constant("MIX_ROLE_PLAYERS"))
            val addRule = ruleBuilder.getMethod("addMixRule", Int::class.java, Any::class.java)
            for (usage in usages) addRule.invoke(
                rule,
                constant("RULE_MATCH_ATTRIBUTE_USAGE"),
                AudioAttributes.Builder().setUsage(usage).build(),
            )
            val excludeRule =
                ruleBuilder.getMethod("excludeMixRule", Int::class.java, Any::class.java)
            for (uid in listOf(SHELL_UID, litz)) excludeRule.invoke(
                rule,
                constant("RULE_MATCH_UID"),
                uid,
            )
            ruleBuilder
                .getMethod("voiceCommunicationCaptureAllowed", Boolean::class.java)
                .invoke(rule, AudioAttributes.USAGE_VOICE_COMMUNICATION in usages)

            val mixing =
                mixBuilder
                    .getConstructor(ruleClass)
                    .newInstance(ruleBuilder.getMethod("build").invoke(rule))
            mixBuilder.getMethod("setFormat", AudioFormat::class.java).invoke(mixing, FORMAT)
            mixBuilder
                .getMethod("setRouteFlags", Int::class.java)
                .invoke(mixing, mixClass.getField("ROUTE_FLAG_LOOP_BACK").getInt(null))
            val mix = mixBuilder.getMethod("build").invoke(mixing)

            // Without a context the framework speaks for this process's own uid.
            val building =
                policyBuilder.getConstructor(android.content.Context::class.java).newInstance(null)
            policyBuilder.getMethod("addMix", mixClass).invoke(building, mix)
            policy = policyBuilder.getMethod("build").invoke(building)!!
            val registered =
                AudioManager::class
                    .java
                    .getDeclaredMethod("registerAudioPolicyStatic", policyClass)
                    .apply { isAccessible = true }
                    .invoke(null, policy) as Int
            if (registered != 0)
                throw ReflectiveOperationException("registration returned $registered")
            try {
                record =
                    policyClass.getMethod("createAudioRecordSink", mixClass).invoke(policy, mix)
                        as AudioRecord
                track =
                    AudioTrack.Builder()
                        .setAudioAttributes(AudioAttributes.Builder().setUsage(playedAs).build())
                        .setAudioFormat(FORMAT)
                        .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                        .setBufferSizeInBytes(
                            AudioTrack.getMinBufferSize(
                                RATE,
                                AudioFormat.CHANNEL_OUT_STEREO,
                                AudioFormat.ENCODING_PCM_16BIT,
                            )
                        )
                        .build()
            } catch (e: ReflectiveOperationException) {
                unregister()
                throw e
            }
        }

        /** Records, plays back and hands each block to [recorded], from its own thread. */
        /**
         * Records, plays back and hands each block to [recorded], from its own thread. The
         * recording runs silent while nothing plays; the playback then pauses, since an active
         * stream decides what the volume keys change and keeps the audio hardware awake.
         */
        fun start(recorded: (ByteArray) -> Unit) {
            record.startRecording()
            reader =
                thread(name = "litz-reroute", priority = Thread.MAX_PRIORITY) {
                    var silent = PAUSE_AFTER
                    var playing = false
                    while (running) {
                        val block = ByteArray(BLOCK)
                        val read = record.read(block, 0, block.size, AudioRecord.READ_BLOCKING)
                        if (read != block.size) continue
                        silent =
                            if (block.any { it != 0.toByte() }) 0
                            else minOf(silent + 1, PAUSE_AFTER)
                        val play = replay && silent < PAUSE_AFTER
                        if (play != playing) {
                            if (play) track.play()
                            else {
                                track.pause()
                                // What is queued would otherwise play late on resuming.
                                track.flush()
                            }
                            playing = play
                        }
                        if (playing) track.write(block, 0, read, AudioTrack.WRITE_BLOCKING)
                        recorded(block)
                    }
                }
        }

        override fun close() {
            running = false
            // Stopping returns a read that is waiting for audio.
            record.stop()
            reader?.join()
            track.release()
            record.release()
            unregister()
        }

        private fun unregister() {
            AudioManager::class
                .java
                .getDeclaredMethod("unregisterAudioPolicyAsyncStatic", policyClass)
                .apply { isAccessible = true }
                .invoke(null, policy)
        }
    }

    /** A second of silence, in blocks. */
    private const val PAUSE_AFTER = 100

    /** About 100 ms; a slower reader loses the oldest blocks instead of falling behind. */
    private const val QUEUED = 10

    private val FORMAT =
        AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(RATE)
            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
            .build()
}
