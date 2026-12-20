package audio.litz.session

import android.Manifest
import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.net.wifi.WifiManager
import android.os.Binder
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.annotation.DrawableRes
import androidx.annotation.RequiresApi
import androidx.annotation.StringRes
import androidx.compose.runtime.Immutable
import audio.litz.MainActivity
import audio.litz.R
import audio.litz.audio.ShellAudio
import audio.litz.data.IdentityStore
import audio.litz.data.Preferences
import audio.litz.data.preferences
import audio.litz.data.settingsFrom
import audio.litz.discovery.UsbMdns
import audio.litz.discovery.UsbRoutes
import audio.litz.discovery.UsbSubnet
import audio.litz.discovery.VERSION
import audio.litz.discovery.WirelessDebugging
import audio.litz.native.Engine
import audio.litz.native.Failure
import audio.litz.native.Listen
import audio.litz.native.MediaAction
import audio.litz.native.MediaStatus
import audio.litz.native.Route
import audio.litz.native.SessionState
import audio.litz.native.Settings
import audio.litz.native.Status
import audio.litz.native.StatusUpdate
import audio.litz.native.VoiceSettings
import audio.litz.native.changesAudioPath
import audio.litz.native.defaultPort
import audio.litz.ui.Snapshot
import audio.litz.ui.UiText
import audio.litz.ui.UserFacingException
import audio.litz.ui.failureText
import audio.litz.ui.text
import java.util.concurrent.Executors
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.cancel
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

@Immutable
internal data class SessionStatus(
    val settings: Settings = Settings(listen = Listen.OFF),
    val status: Status? = null,
    val pending: Boolean = false,
    val error: UiText? = null,
    val directionErrors: List<UiText?> = listOf(null, null),
    val audioPending: Boolean = false,
)

internal data class UsbLink(
    val subnets: List<UsbSubnet> = emptyList(),
    /** The selected computer's fingerprint and its address on the tether. */
    val endpoint: Pair<String, String>? = null,
)

class SessionService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val executor = Executors.newSingleThreadExecutor { Thread(it, "litz-control") }
    private val nativeDispatcher = executor.asCoroutineDispatcher()
    private val mutex = Mutex()
    // Commands run on nativeDispatcher; `lifetime` lets an urgent cancel reach
    // the engine from another thread without racing its close.
    private var engine: Engine? = null
    private var watcher: Job? = null
    /** Version of the engine status on screen; each engine counts from zero. */
    private var shownVersion = 0UL
    private val lifetime = Any()
    private var stopGeneration = 0
    private val mutable = MutableStateFlow(SessionStatus())
    internal val status = mutable.asStateFlow()
    private var desired = Settings(listen = Listen.OFF)
    private var capture: ShellAudio? = null
    private var computerMedia: ComputerMedia? = null
    private lateinit var audio: AudioManager
    private var foreground = false
    private var foregroundTypes = 0
    private var localError: UiText? = null
    private var active = false
    private var controlConnected = false
    /** Null until the first look at USB tethering finishes. */
    private val usbLink = MutableStateFlow<UsbLink?>(null)
    internal val usb = usbLink.asStateFlow()
    /** Whether the screen wants the tether watched while nothing is streaming. */
    internal var watchUsbWhenIdle: () -> Boolean = { false }
    private var wifiFallback: String? = null
    private val usbChecks = Channel<Unit>(Channel.CONFLATED)
    /** Orders USB and discovery changes to the selected computer's saved address. */
    private val selectedAddress = Mutex()
    private val usbChanged =
        object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                checkUsb()
            }
        }
    private lateinit var wake: PowerManager.WakeLock
    // Wi-Fi power save delivers incoming audio in ~100 ms beacon bursts.
    private lateinit var wifiLocks: List<WifiManager.WifiLock>
    private val binder = LocalBinder()

    inner class LocalBinder : Binder() {
        val service
            get() = this@SessionService
    }

    private val devices =
        object : AudioDeviceCallback() {
            override fun onAudioDevicesRemoved(removed: Array<out AudioDeviceInfo>) {
                val ids = removed.map { it.id }.toSet()
                val next =
                    desired.copy(
                        input = desired.input.takeUnless { it in ids } ?: 0,
                        output = desired.output.takeUnless { it in ids } ?: 0,
                    )
                if (next != desired) update(next, UiText(R.string.message_device_disconnected))
            }
        }

    override fun onCreate() {
        super.onCreate()
        audio = getSystemService(AudioManager::class.java)
        wake =
            getSystemService(PowerManager::class.java)
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Litz:duplex")
                .apply { setReferenceCounted(false) }
        val wifi = applicationContext.getSystemService(WifiManager::class.java)
        wifiLocks =
            buildList {
                    if (wifi == null) return@buildList
                    if (Build.VERSION.SDK_INT >= 29)
                        add(
                            wifi.createWifiLock(
                                WifiManager.WIFI_MODE_FULL_LOW_LATENCY,
                                "Litz:low-latency",
                            )
                        )
                    // No-op from Android 14; covers older releases and background use.
                    if (Build.VERSION.SDK_INT < 34)
                        @Suppress("DEPRECATION")
                        add(
                            wifi.createWifiLock(
                                WifiManager.WIFI_MODE_FULL_HIGH_PERF,
                                "Litz:high-perf",
                            )
                        )
                }
                .onEach { it.setReferenceCounted(false) }
        if (Build.VERSION.SDK_INT >= 26)
            getSystemService(NotificationManager::class.java)
                .createNotificationChannel(
                    NotificationChannel(
                        CHANNEL,
                        getString(R.string.notification_channel),
                        NotificationManager.IMPORTANCE_LOW,
                    )
                )
        audio.registerAudioDeviceCallback(devices, Handler(mainLooper))
        val tethering =
            IntentFilter().apply {
                addAction(TETHER_STATE_CHANGED)
                addAction(USB_STATE)
            }
        // Other apps may send these too; a spoofed one only triggers a look.
        if (Build.VERSION.SDK_INT >= 33) registerReceiver(usbChanged, tethering, RECEIVER_EXPORTED)
        else registerReceiver(usbChanged, tethering)
        scope.launch {
            while (isActive) {
                if (followUsb()) withTimeoutOrNull(5000) { usbChecks.receive() }
                else usbChecks.receive()
            }
        }
    }

    /**
     * Moves the session onto USB tethering when the computer answers there, and back to Wi-Fi when
     * the tether goes. Whether to look again soon: USB is up but not in use yet.
     */
    private suspend fun followUsb(): Boolean {
        val streaming = desired.streaming
        if (!streaming && !watchUsbWhenIdle() && usbLink.value != null) return false
        val (interfaces, saved, found) =
            try {
                withContext(Dispatchers.IO) {
                    val interfaces = UsbRoutes.interfaces()
                    val stored = IdentityStore(this@SessionService).computers()
                    val saved = stored.saved.firstOrNull { it.fingerprint == stored.selected }
                    Triple(
                        interfaces,
                        saved,
                        saved?.let {
                            UsbMdns.resolve(
                                it.fingerprint,
                                it.endpoint.substringAfterLast(':').toIntOrNull()
                                    ?: defaultPort().toInt(),
                                interfaces,
                            )
                        },
                    )
                }
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                if (usbLink.value == null) usbLink.value = UsbLink()
                return true
            }
        selectedAddress.withLock {
            var endpoint = usbLink.value?.endpoint
            var again = false
            if (saved != null && found != null) {
                if (endpoint != (saved.fingerprint to found)) {
                    if (interfaces.none { it.subnet.contains(saved.endpoint) })
                        wifiFallback = saved.endpoint
                    endpoint = saved.fingerprint to found
                    if (!streaming) {
                        withContext(Dispatchers.IO) {
                            IdentityStore(this@SessionService)
                                .updateAddress(saved.fingerprint, found)
                        }
                        address(found)
                    }
                }
                val current = mutable.value.status?.connectedEndpoint
                if ((streaming || current != null) && current != found) {
                    address(found)
                    again = true
                } else if (streaming && saved.endpoint != found)
                    withContext(Dispatchers.IO) {
                        IdentityStore(this@SessionService).updateAddress(saved.fingerprint, found)
                    }
            } else if (interfaces.isEmpty() && endpoint != null) {
                endpoint = null
                if (saved != null)
                    wifiFallback?.let { fallback ->
                        withContext(Dispatchers.IO) {
                            IdentityStore(this@SessionService)
                                .updateAddress(saved.fingerprint, fallback)
                        }
                        address(fallback)
                    }
            } else again = interfaces.isNotEmpty() && saved != null
            usbLink.value = UsbLink(interfaces.map { it.subnet }, endpoint)
            return again
        }
    }

    /**
     * Saves the address discovery found for the selected computer and moves the session there,
     * unless the tether reaches that computer or a session streams over USB.
     */
    internal suspend fun discovered(fingerprint: String, endpoint: String) =
        selectedAddress.withLock {
            val link = usbLink.value
            if (link?.endpoint?.first == fingerprint) return@withLock
            if (desired.streaming && !link?.subnets.isNullOrEmpty()) return@withLock
            val moved =
                withContext(Dispatchers.IO) {
                    IdentityStore(this@SessionService).updateAddress(fingerprint, endpoint)
                }
            if (moved) address(endpoint)
        }

    /** Looks at USB tethering again after something it depends on changed. */
    internal fun checkUsb() {
        usbChecks.trySend(Unit)
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            START -> {
                try {
                    val settings =
                        settingsFrom(intent.getBundleExtra("settings") ?: error("Missing settings"))
                    // Only the visible Activity issues START. No boot receiver,
                    // sticky restart, remote command, or notification can enable mic
                    // or capture the phone's playback.
                    require(settings.streaming)
                    if (settings.microphone.enabled)
                        require(
                            checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
                                PackageManager.PERMISSION_GRANTED
                        )
                    if (settings.listen == Listen.PHONE) require(Build.VERSION.SDK_INT >= 33)
                    promote(settings)
                    update(settings)
                } catch (e: Exception) {
                    fail(e.text())
                }
            }
            STOP -> update(desired.stopped())
            MUTE ->
                if (active && desired.microphone.enabled)
                    update(desired.copy(microphone = desired.microphone.copy(muted = true)))
            MUTE_COMPUTER -> if (active) muteComputer(true)
            UNMUTE_COMPUTER -> if (active) muteComputer(false)
            PLAY -> if (active) mediaControl(MediaAction.PLAY)
            PAUSE -> if (active) mediaControl(MediaAction.PAUSE)
            NEXT -> if (active) mediaControl(MediaAction.NEXT)
            PREVIOUS -> if (active) mediaControl(MediaAction.PREVIOUS)
        }
        return START_NOT_STICKY
    }

    @RequiresApi(29)
    private fun serviceTypes(s: Settings): Int {
        var types = 0
        if (s.microphone.enabled && Build.VERSION.SDK_INT >= 30)
            types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        when (s.listen) {
            Listen.COMPUTER,
            Listen.PHONE -> types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            Listen.OFF -> {}
        }
        return types
    }

    private fun promote(s: Settings) {
        val types = if (Build.VERSION.SDK_INT >= 29) serviceTypes(s) else 0
        require(s.streaming)
        // Android 14+ checks microphone while-in-use permissions here.
        if (Build.VERSION.SDK_INT >= 29 && types != 0)
            startForeground(NOTIFICATION, notification(R.string.notification_connecting, s), types)
        else startForeground(NOTIFICATION, notification(R.string.notification_connecting, s))
        foreground = true
        foregroundTypes = types
    }

    internal fun update(settings: Settings, reason: UiText? = null) {
        scope.launch {
            mutex.withLock {
                val changingAudioPath = changesAudioPath(desired, settings)
                desired = settings
                checkUsb()
                localError = reason
                mutable.value =
                    mutable.value.copy(
                        settings = desired,
                        pending = true,
                        audioPending = changingAudioPath,
                        error = reason,
                        directionErrors = listOf(null, null),
                    )
                try {
                    applyLocked(reason)
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    fail(e.text())
                }
            }
        }
    }

    // Android before 24 and 26 lacks the unprocessed-source property and the
    // USB headset type; it never reports them, which reads as unsupported.
    @SuppressLint("InlinedApi")
    private suspend fun applyLocked(reason: UiText?) {
        val generation = stopGeneration
        if (!desired.streaming) {
            val result = native { it.stop() }
            active = controlConnected
            releaseLocks()
            if (foreground) {
                removeForeground()
                foreground = false
            }
            syncCapture()
            syncComputerMedia()
            mutable.value =
                SessionStatus(
                    desired,
                    newest(result),
                    error = reason,
                    directionErrors =
                        if (reason != null) mutable.value.directionErrors else listOf(null, null),
                )
            stopSelf()
            return
        }
        promote(desired)
        syncCapture()
        // Listening deliberately mixes with other media, including YouTube.
        // Claiming AUDIOFOCUS_GAIN pauses the other app and invites Android to
        // mute us when it resumes. Hardware routing remains shared as well.
        openEngine()
        if (generation != stopGeneration) {
            desired = desired.stopped()
            applyLocked(reason)
            return
        }
        active = true
        holdLocks()
        desired =
            desired.copy(
                rawSupported =
                    audio.getProperty(AudioManager.PROPERTY_SUPPORT_AUDIO_SOURCE_UNPROCESSED) ==
                        "true",
                headsetIds =
                    audio
                        .getDevices(AudioManager.GET_DEVICES_OUTPUTS)
                        .filter {
                            it.type in
                                listOf(
                                    AudioDeviceInfo.TYPE_WIRED_HEADSET,
                                    AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
                                    AudioDeviceInfo.TYPE_USB_HEADSET,
                                )
                        }
                        .map { it.id },
            )
        publish(native { it.set(desired) }, reason)
    }

    /**
     * Captures the phone's playback for as long as listening sends it. The capture outlives
     * reconnections and ends with listening.
     */
    private fun syncCapture() {
        if (desired.listen != Listen.PHONE || !foreground) {
            capture?.close()
            capture = null
            return
        }
        capture?.let {
            it.phoneSounds(!desired.mutes.phone)
            return
        }
        capture =
            ShellAudio(
                WirelessDebugging(this),
                phoneSounds = !desired.mutes.phone,
                deliver = { pcm -> synchronized(lifetime) { engine?.phoneAudio(pcm) } },
                onStopped = { reason ->
                    if (desired.listen == Listen.PHONE)
                        update(desired.copy(listen = Listen.OFF), reason)
                },
            )
    }

    /** The computer's player as the phone's media session, while the phone listens to it. */
    private fun syncComputerMedia() {
        if (desired.listen != Listen.COMPUTER || !foreground) {
            computerMedia?.release()
            computerMedia = null
            return
        }
        val media =
            computerMedia
                ?: ComputerMedia(
                        this,
                        control = ::mediaControl,
                        muteComputer = ::muteComputer,
                        stop = { update(desired.stopped()) },
                    )
                    .also { computerMedia = it }
        val status = mutable.value.status
        media.update(
            status?.desktopRoutes?.name ?: getString(R.string.app_name),
            status?.media,
            desired.mutes.computer,
            ComputerMedia.Labels(
                mute = getString(R.string.notification_mute_computer),
                unmute = getString(R.string.notification_unmute_computer),
                stop = getString(R.string.notification_stop),
            ),
        )
    }

    /** Runs with [mutex] held, which keeps a second engine from opening. */
    private suspend fun openEngine() {
        if (engine != null) return
        // Happy Eyeballs (RFC 8305): give the preferred USB path a moment, then use Wi-Fi.
        withTimeoutOrNull(USB_HEAD_START_MS) { usbLink.first { it != null } }
        val opened =
            withContext(nativeDispatcher) {
                val identity =
                    IdentityStore(this@SessionService).readSelected()
                        ?: throw UserFacingException(UiText(R.string.message_pair_first))
                Engine(identity)
            }
        shownVersion = 0UL
        synchronized(lifetime) {
            engine = opened
            watcher = watch(opened)
        }
    }

    /** Publishes each status change the engine reports, until it shuts down. */
    private fun watch(opened: Engine) =
        scope.launch {
            var seen = 0UL
            while (true) {
                val update =
                    try {
                        withContext(Dispatchers.IO) { opened.changes(seen) }
                    } catch (_: Failure) {
                        return@launch
                    }
                seen = update.version
                Log.i(TAG, describe(update.status))
                mutex.withLock { if (active && engine === opened) publish(update) }
            }
        }

    private fun describe(status: Status): String = buildString {
        append(status.state.name.lowercase())
        status.connectedEndpoint?.let { append(" to ").append(it) }
        if (status.microphone.running) append(", microphone on")
        if (status.listening.running) append(", listening")
        status.error?.let { append(", error: ").append(name(it)) }
        status.microphone.error?.let { append(", microphone: ").append(name(it)) }
        status.listening.error?.let { append(", listening: ").append(name(it)) }
    }

    private fun name(failure: Failure): String =
        when (failure) {
            is Failure.ComputerRefused -> "ComputerRefused(${failure.reason})"
            is Failure.Internal -> "Internal(${failure.detail})"
            else -> failure::class.simpleName.orEmpty()
        }

    internal fun microphoneLevel(): Float? = synchronized(lifetime) { engine?.microphoneLevel() }

    /** Fresh readings for screens that show them; state changes arrive by themselves. */
    internal fun refreshReadings() {
        scope.launch {
            val fresh =
                try {
                    native { it.status() }
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    null
                } ?: return@launch
            mutable.update { it.copy(status = newest(fresh)) }
        }
    }

    private suspend fun native(call: (Engine) -> StatusUpdate): StatusUpdate? =
        withContext(nativeDispatcher) { engine?.let(call) }

    /**
     * The status [update] carries, or the one already shown when that is newer: a command's reply
     * and the watcher's update can arrive in either order.
     */
    private fun newest(update: StatusUpdate?): Status? {
        if (update == null) return null
        if (update.version < shownVersion) return mutable.value.status
        shownVersion = update.version
        return update.status
    }

    /**
     * Takes the engine out of use. A call on a closed engine throws, so the caller closes it only
     * after `shutdown` has released its watcher and the watcher has finished.
     */
    private fun detachEngine(): Pair<Engine, Job?>? =
        synchronized(lifetime) {
            val closing = engine ?: return null
            (closing to watcher).also {
                engine = null
                watcher = null
                closing.shutdown()
            }
        }

    private suspend fun closeEngine() {
        val (closing, watching) = detachEngine() ?: return
        watching?.cancelAndJoin()
        withContext(nativeDispatcher) { closing.close() }
    }

    private suspend fun publish(update: StatusUpdate?, reason: UiText? = null) {
        val status = newest(update)
        if (status?.connectedEndpoint != mutable.value.status?.connectedEndpoint) checkUsb()
        status?.let { desired = it.desired }
        val error = reason ?: status?.error?.let { failureText(it) } ?: localError
        val reachable =
            status?.state in
                listOf(
                    SessionState.AUTHENTICATED,
                    SessionState.STREAMING,
                    SessionState.RECONNECTING,
                )
        val perDirection =
            listOf(status?.microphone, status?.listening).mapIndexed { index, direction ->
                direction?.error?.let { failureText(it, index) }
                    ?: error?.takeIf {
                        !reachable &&
                            if (index == 0) desired.microphone.enabled
                            else desired.listen != Listen.OFF
                    }
                    ?: mutable.value.directionErrors[index].takeIf { direction?.running != true }
            }
        mutable.value =
            SessionStatus(
                desired,
                status,
                pending = false,
                error = error,
                directionErrors = perDirection,
            )
        val hasAudio = status?.microphone?.running == true || status?.listening?.running == true
        val reconnecting = status?.state == SessionState.RECONNECTING
        if (!desired.streaming && foreground) {
            val movedAway = status?.owned != true && !status?.owner.isNullOrBlank()
            applyLocked(
                error ?: if (movedAway) null else UiText(R.string.message_directions_stopped)
            )
            return
        }
        if (!hasAudio && !reconnecting && error != null && foreground) {
            desired = desired.stopped()
            localError = error
            applyLocked(error)
            return
        }
        if (hasAudio || reconnecting) {
            holdLocks()
        } else releaseLocks()
        if (
            foreground &&
                Build.VERSION.SDK_INT >= 29 &&
                foregroundTypes != serviceTypes(desired) &&
                (desired.streaming)
        )
            promote(desired)
        syncComputerMedia()
        if (foreground)
            getSystemService(NotificationManager::class.java)
                .notify(NOTIFICATION, notification(stateText(status?.state), desired))
    }

    internal fun address(endpoint: String) {
        if (engine != null) control { it.address(endpoint) }
    }

    internal fun rememberWifiAddress(endpoint: String) {
        wifiFallback = endpoint
    }

    internal fun connect() {
        localError = null
        control { it.connect() }
    }

    internal fun refreshRoutes() = control { it.refreshRoutes() }

    internal suspend fun forgetAndWait() {
        mutex.withLock {
            try {
                native { it.forget() }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {}
        }
        disconnectAndWait()
    }

    internal suspend fun disconnectAndWait() {
        stopGeneration++
        synchronized(lifetime) { engine?.cancel() }
        mutex.withLock {
            desired = desired.stopped()
            controlConnected = false
            applyLocked(null)
            closeEngine()
            active = false
            mutable.value = SessionStatus(desired)
        }
    }

    internal fun route(revision: ULong, route: Route) = control { it.route(revision, route) }

    /** Saves the choice to mute the computer while listening, and applies it at once. */
    private fun muteComputer(muted: Boolean) {
        val next = desired.copy(mutes = desired.mutes.copy(computer = muted))
        val before = desired
        scope.launch { Preferences(this@SessionService).writeChanged(before, next) }
        update(next)
    }

    internal fun mediaControl(action: MediaAction) = control { it.mediaControl(action) }

    private var pendingVoice: VoiceSettings? = null
    private var voiceJob: Job? = null

    internal fun voice(revision: ULong, voice: VoiceSettings) {
        localError = null
        mutable.value = mutable.value.copy(error = null)
        pendingVoice = voice
        if (voiceJob?.isActive == true) return
        voiceJob =
            scope.launch {
                while (pendingVoice != null) {
                    val next = pendingVoice ?: break
                    pendingVoice = null
                    mutex.withLock {
                        try {
                            val current = mutable.value.status?.desktopRoutes?.revision ?: revision
                            publish(native { it.voice(current, next) })
                        } catch (e: CancellationException) {
                            throw e
                        } catch (e: Exception) {
                            mutable.value = mutable.value.copy(error = e.text())
                        }
                    }
                }
            }
    }

    private fun control(call: (Engine) -> StatusUpdate) {
        mutable.value = mutable.value.copy(pending = true, audioPending = false, error = null)
        scope.launch {
            mutex.withLock {
                try {
                    if (engine == null) {
                        openEngine()
                        val preferences = Preferences(this@SessionService).read()
                        native { it.set(preferences) }
                    }
                    controlConnected = true
                    active = true
                    publish(native(call))
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    mutable.value = mutable.value.copy(pending = false, error = e.text())
                }
            }
        }
    }

    // Held for exactly as long as audio flows; releaseLocks() ends it.
    @SuppressLint("WakelockTimeout")
    private fun holdLocks() {
        if (!wake.isHeld) wake.acquire()
        wifiLocks.forEach { if (!it.isHeld) it.acquire() }
    }

    private fun releaseLocks() {
        if (wake.isHeld) wake.release()
        wifiLocks.forEach { if (it.isHeld) it.release() }
    }

    private fun fail(message: UiText) {
        stopGeneration++
        desired = desired.stopped().let { it.copy(microphone = it.microphone.copy(muted = false)) }
        active = false
        controlConnected = false
        synchronized(lifetime) { engine?.cancel() }
        releaseLocks()
        if (foreground) {
            removeForeground()
            foreground = false
        }
        syncCapture()
        syncComputerMedia()
        mutable.value = SessionStatus(settings = desired, error = message)
        scope.launch { mutex.withLock { closeEngine() } }
        stopSelf()
    }

    @StringRes
    private fun stateText(state: SessionState?): Int =
        when (state) {
            SessionState.RECONNECTING -> R.string.notification_reconnecting
            SessionState.STREAMING -> R.string.notification_streaming
            SessionState.AUTHENTICATED -> R.string.notification_connected
            SessionState.IDLE,
            null -> R.string.notification_idle
        }

    private fun notification(@StringRes state: Int, s: Settings): Notification {
        fun action(name: String, code: Int) =
            PendingIntent.getService(
                this,
                code,
                Intent(this, SessionService::class.java).setAction(name),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
        fun button(@DrawableRes icon: Int?, @StringRes label: Int, name: String, code: Int) =
            Notification.Action.Builder(
                    icon?.let { Icon.createWithResource(this, it) },
                    getString(label),
                    action(name, code),
                )
                .build()
        val open =
            PendingIntent.getActivity(
                this,
                0,
                Intent(this, MainActivity::class.java),
                PendingIntent.FLAG_IMMUTABLE,
            )
        val status = mutable.value.status
        val desktop = status?.desktop.orEmpty()
        val snapshot = Snapshot(mutable.value)
        val microphone =
            when {
                snapshot.running(0) -> R.string.diagnostics_on
                s.microphone.muted && snapshot.connected -> R.string.diagnostics_muted
                else -> R.string.diagnostics_off
            }
        val listen = if (snapshot.running(1)) R.string.diagnostics_on else R.string.diagnostics_off
        val builder =
            if (Build.VERSION.SDK_INT >= 26) Notification.Builder(this, CHANNEL)
            else @Suppress("DEPRECATION") Notification.Builder(this)
        builder
            .setSmallIcon(R.drawable.ic_stat_litz)
            .setContentTitle(getString(R.string.notification_title, desktop))
            .setContentText(
                getString(
                    R.string.notification_text,
                    getString(state),
                    getString(microphone),
                    getString(listen),
                )
            )
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
        val media = computerMedia
        if (media == null) {
            builder.addAction(button(null, R.string.notification_stop, STOP, 1))
            if (s.microphone.enabled && !s.microphone.muted)
                builder.addAction(button(null, R.string.notification_mute, MUTE, 2))
            return builder.build()
        }
        // Android 13 and later draw these from the media session instead.
        val player = status?.media
        val playing = player?.status == MediaStatus.PLAYING
        val transport = buildList {
            if (player?.actions?.previous == true)
                add(button(R.drawable.ic_media_previous, R.string.media_previous, PREVIOUS, 3))
            if (playing && player.actions.pause)
                add(button(R.drawable.ic_media_pause, R.string.media_pause, PAUSE, 4))
            else if (player?.actions?.play == true)
                add(button(R.drawable.ic_media_play, R.string.media_play, PLAY, 5))
            if (player?.actions?.next == true)
                add(button(R.drawable.ic_media_next, R.string.media_next, NEXT, 6))
        }
        val extra = buildList {
            if (s.mutes.computer)
                add(
                    button(
                        R.drawable.ic_speaker_off,
                        R.string.notification_unmute_computer,
                        UNMUTE_COMPUTER,
                        7,
                    )
                )
            else
                add(
                    button(
                        R.drawable.ic_speaker_on,
                        R.string.notification_mute_computer,
                        MUTE_COMPUTER,
                        8,
                    )
                )
            add(button(R.drawable.ic_media_stop, R.string.notification_stop, STOP, 1))
        }
        (transport + extra).forEach(builder::addAction)
        player?.title?.let { title ->
            builder.setContentTitle(title)
            builder.setContentText(player.artist ?: player.player)
        }
        val compact = if (transport.isEmpty()) extra.indices else transport.indices
        return builder
            .setStyle(
                Notification.MediaStyle()
                    .setMediaSession(media.token)
                    .setShowActionsInCompactView(*compact.toList().toIntArray())
            )
            .build()
    }

    @SuppressLint("ObsoleteSdkInt") // The foss flavor still runs on Android 6.
    private fun removeForeground() {
        if (Build.VERSION.SDK_INT >= 24) stopForeground(STOP_FOREGROUND_REMOVE)
        else @Suppress("DEPRECATION") stopForeground(true)
    }

    override fun onDestroy() {
        active = false
        scope.cancel()
        audio.unregisterAudioDeviceCallback(devices)
        unregisterReceiver(usbChanged)
        releaseLocks()
        capture?.close()
        capture = null
        computerMedia?.release()
        computerMedia = null
        detachEngine()?.let { (closing, watching) ->
            executor.execute {
                runBlocking { watching?.join() }
                closing.close()
            }
        }
        executor.shutdown()
        super.onDestroy()
    }

    companion object {
        internal const val START = "audio.litz.START"
        internal const val STOP = "audio.litz.STOP"
        private const val MUTE = "audio.litz.MUTE"
        private const val MUTE_COMPUTER = "audio.litz.MUTE_COMPUTER"
        private const val UNMUTE_COMPUTER = "audio.litz.UNMUTE_COMPUTER"
        private const val PLAY = "audio.litz.PLAY"
        private const val PAUSE = "audio.litz.PAUSE"
        private const val NEXT = "audio.litz.NEXT"
        private const val PREVIOUS = "audio.litz.PREVIOUS"
        private const val CHANNEL = "session"
        private const val TAG = "Litz"
        // Hidden in the SDK, but sent to every app.
        private const val TETHER_STATE_CHANGED = "android.net.conn.TETHER_STATE_CHANGED"
        private const val USB_STATE = "android.hardware.usb.action.USB_STATE"
        private const val NOTIFICATION = 1
        private const val USB_HEAD_START_MS = 250L
    }
}
