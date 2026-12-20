package audio.litz.discovery

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import android.os.Process
import android.provider.Settings
import audio.litz.R
import audio.litz.audio.ShellAudio
import audio.litz.audio.ShellCapture
import audio.litz.data.SealedFile
import audio.litz.native.Failure
import audio.litz.native.debuggingPair
import audio.litz.native.debuggingRun
import audio.litz.ui.UiText
import audio.litz.ui.UserFacingException
import java.io.File
import java.net.Inet6Address
import java.net.InetAddress
import java.net.NetworkInterface
import java.security.KeyPairGenerator
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

/**
 * The phone's own wireless debugging, through which Litz starts [ShellCapture] as the shell user.
 * The person pairs Litz once with the code Android shows. After that Litz keeps wireless debugging
 * on while it listens to the phone and leaves it as it found it afterwards; the shell user grants
 * it that permission. Everything here blocks, so it runs off the main thread.
 */
internal class WirelessDebugging(private val context: Context) {
    private val key = SealedFile(File(context.noBackupFilesDir, "debugging.gcm"))

    /** Whether Litz is paired: its key is kept only once pairing succeeds. */
    fun paired(): Boolean = key.exists()

    /** Pairs with the pairing service Android advertises while it shows [code]. */
    fun pair(code: String) {
        val address = find(PAIRING, PAIRING_SEARCH) ?: throw Failure.DebuggingUnreachable()
        val fresh =
            KeyPairGenerator.getInstance("RSA").run {
                initialize(2048)
                generateKeyPair().private.encoded
            }
        debuggingPair(address, code, fresh)
        key.write(fresh)
    }

    /**
     * Starts [ShellCapture] unless it already runs, and returns whether this switched wireless
     * debugging on. adbd ends everything it started when it stops, as it does once no debugging is
     * on, so wireless debugging stays on while the helper serves; [switchOff] restores it.
     */
    fun startHelper(): Boolean {
        if (ShellAudio.available()) return false
        val key = key.read() ?: throw Failure.DebuggingNotPaired()
        val switchable =
            context.checkSelfPermission(Manifest.permission.WRITE_SECURE_SETTINGS) ==
                PackageManager.PERMISSION_GRANTED
        val switched = !on()
        if (switched) {
            if (!switchable) throw UserFacingException(UiText(R.string.debugging_turn_on))
            switch(true)
        }
        try {
            // Android may first ask whether to allow wireless debugging on this Wi-Fi network.
            val address =
                find(CONNECT, CONNECT_SEARCH)
                    ?: throw UserFacingException(
                        UiText(
                            if (on()) R.string.debugging_unreachable
                            else R.string.debugging_needs_wifi
                        )
                    )
            val started = debuggingRun(address, key, launch()).trim()
            if (!switchable) debuggingRun(address, key, GRANT.format(context.packageName))
            if (started != ShellCapture.STARTED && started != ShellCapture.RUNNING)
                throw Failure.Internal(started)
        } catch (e: Exception) {
            if (switched) switch(false)
            if (e is Failure.DebuggingNotPaired) this.key.delete()
            throw e
        }
        return switched
    }

    /** Switches wireless debugging off again after [startHelper] switched it on. */
    fun switchOff() = switch(false)

    /** Runs the helper from this app's own APK, detached so it outlives the call. */
    private fun launch(): String {
        val apk = context.applicationInfo.sourceDir
        require('\'' !in apk)
        // The pipe lets the helper announce itself; adbd closes the output as soon as
        // the shell exits, which would end a helper still writing to it.
        return "(CLASSPATH='$apk' setsid app_process / ${ShellCapture::class.java.name} " +
            "${Process.myUid()} </dev/null 2>/dev/null &) | cat"
    }

    private fun on(): Boolean = Settings.Global.getInt(context.contentResolver, ADB_WIFI, 0) == 1

    private fun switch(on: Boolean) {
        Settings.Global.putInt(context.contentResolver, ADB_WIFI, if (on) 1 else 0)
    }

    /**
     * This phone's own service of [type] as `address:port`, or `null` after [timeoutMs]. Other
     * phones on the network advertise the same services, so only this phone's addresses count.
     */
    private fun find(type: String, timeoutMs: Long): String? {
        val nsd = context.getSystemService(NsdManager::class.java)
        val found = LinkedBlockingQueue<NsdServiceInfo>()
        val listener =
            object : NsdManager.DiscoveryListener {
                override fun onServiceFound(service: NsdServiceInfo) {
                    found.put(service)
                }

                override fun onServiceLost(service: NsdServiceInfo) = Unit

                override fun onDiscoveryStarted(type: String) = Unit

                override fun onDiscoveryStopped(type: String) = Unit

                override fun onStartDiscoveryFailed(type: String, code: Int) = Unit

                override fun onStopDiscoveryFailed(type: String, code: Int) = Unit
            }
        nsd.discoverServices(type, NsdManager.PROTOCOL_DNS_SD, listener)
        try {
            val own = ownAddresses()
            val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)
            while (true) {
                val left = deadline - System.nanoTime()
                val service = found.poll(left, TimeUnit.NANOSECONDS) ?: return null
                val resolved = resolve(nsd, service) ?: continue
                val host = resolved.first.firstOrNull { it in own } ?: continue
                return address(host, resolved.second)
            }
        } finally {
            nsd.stopServiceDiscovery(listener)
        }
    }

    /** One service's addresses and port; resolving waits, as Android allows one at a time. */
    private fun resolve(nsd: NsdManager, service: NsdServiceInfo): Pair<List<InetAddress>, Int>? {
        val done = CountDownLatch(1)
        var result: Pair<List<InetAddress>, Int>? = null
        @Suppress("DEPRECATION") // Its replacement needs Android 14; the helper needs 13.
        nsd.resolveService(
            service,
            object : NsdManager.ResolveListener {
                override fun onServiceResolved(info: NsdServiceInfo) {
                    result =
                        (if (Build.VERSION.SDK_INT >= 34) info.hostAddresses
                        else listOfNotNull(info.host)) to info.port
                    done.countDown()
                }

                override fun onResolveFailed(info: NsdServiceInfo, code: Int) = done.countDown()
            },
        )
        done.await(RESOLVE_WAIT, TimeUnit.MILLISECONDS)
        return result
    }

    private fun ownAddresses(): Set<InetAddress> =
        NetworkInterface.getNetworkInterfaces()
            .asSequence()
            .flatMap { it.inetAddresses.asSequence() }
            .toSet()

    private fun address(host: InetAddress, port: Int): String =
        if (host is Inet6Address) "[${host.hostAddress}]:$port" else "${host.hostAddress}:$port"

    private companion object {
        const val PAIRING = "_adb-tls-pairing._tcp"
        const val CONNECT = "_adb-tls-connect._tcp"
        /** Global setting behind the wireless debugging switch, hidden from the SDK. */
        const val ADB_WIFI = "adb_wifi_enabled"
        const val GRANT = "pm grant %s android.permission.WRITE_SECURE_SETTINGS"
        const val PAIRING_SEARCH = 5_000L
        /** Long enough to answer Android's question about the network. */
        const val CONNECT_SEARCH = 30_000L
        const val RESOLVE_WAIT = 5_000L
    }
}
