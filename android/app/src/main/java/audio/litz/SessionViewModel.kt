package audio.litz

import android.app.Application
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import android.os.IBinder
import android.os.SystemClock
import androidx.compose.runtime.Immutable
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import audio.litz.native.Failure
import audio.litz.native.Pairing
import audio.litz.native.PairingState
import audio.litz.native.Route
import audio.litz.native.SavedComputer
import audio.litz.native.Settings
import audio.litz.native.VoiceSettings
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal fun retryDelay(seen: Boolean, failures: Int): Long =
    if (seen) 2_000L shl failures.coerceIn(0, 3) else 60_000L

private const val IDLE_CLOSE_MS = 30_000L

@Immutable
internal data class UiState(
    val settings: Settings = Settings(),
    val session: SessionStatus = SessionStatus(),
    val paired: Boolean = false,
    val desktop: String = "",
    val message: UiText? = null,
    val ready: Boolean = false,
    val nearby: List<NearbyComputer> = emptyList(),
    val incompatible: List<NearbyComputer> = emptyList(),
    val saved: List<SavedComputer> = emptyList(),
    val selected: String? = null,
    val pairing: String? = null,
    val pairingCode: String? = null,
    val pairingConfirm: Boolean = false,
    val discovering: Boolean = false,
    val quiet: Boolean = false,
)

class SessionViewModel(application: Application) : AndroidViewModel(application) {
    private val context
        get() = getApplication<Application>()

    private val mutable = MutableStateFlow(UiState())
    internal val state = mutable.asStateFlow()
    // This Application-bound service is intentionally retained until onCleared;
    // no Activity context is retained, and the binding is explicitly released.
    @android.annotation.SuppressLint("StaticFieldLeak") private var service: SessionService? = null
    private var collection: Job? = null
    private var draft: PreferenceDraft? = null
    private val discovery =
        NearbyDiscovery(
            context,
            failed = { reason -> mutable.update { it.copy(message = reason, discovering = false) } },
        ) { nearby ->
            val update = ++discoveryUpdate
            viewModelScope.launch { showNearby(nearby, update) }
        }
    private var forgetting = false
    private var idleClose: Job? = null

    private var lastAttempt = SystemClock.elapsedRealtime()
    private var visible = false
    private var addressAttempt = 0
    private var usbWatch: Job? = null
    private val usb
        get() = service?.usb?.value ?: UsbLink()

    internal fun visible(value: Boolean) {
        visible = value
        idleClose?.cancel()
        if (value) reconnectIfIdle()
        else
            idleClose =
                viewModelScope.launch {
                    delay(IDLE_CLOSE_MS)
                    val ui = mutable.value
                    if (!ui.settings.mic && !ui.settings.playback && ui.pairing == null)
                        service?.disconnectAndWait()
                }
    }

    /**
     * Shows the computers found in discovery update [update], unless a newer one superseded it, and
     * saves any new address of a paired computer. While a session streams over USB, the selected
     * computer keeps its saved address.
     */
    private suspend fun showNearby(nearby: List<NearbyComputer>, update: Int) {
        val link = usb
        val selected = mutable.value.selected
        val selectedUsb = link.endpoint?.takeIf { it.first == selected }?.second
        val candidates =
            nearby
                .filter { it.compatible }
                .map { computer ->
                    if (computer.fingerprint == selected && selectedUsb != null)
                        computer.copy(endpoints = computer.endpoints + selectedUsb)
                    else computer
                }
        val ordered =
            withContext(Dispatchers.IO) { UsbRoutes.prefer(candidates, UsbRoutes.subnets()) }
        if (update != discoveryUpdate) return
        mutable.update {
            it.copy(nearby = ordered, incompatible = nearby.filterNot { it.compatible })
        }
        ordered
            .firstOrNull { it.fingerprint == selected }
            ?.endpoints
            ?.firstOrNull { endpoint ->
                endpoint.firstOrNull()?.isDigit() == true &&
                    link.subnets.none { it.contains(endpoint) }
            }
            ?.let { service?.rememberWifiAddress(it) }
        val streaming = mutable.value.settings.mic || mutable.value.settings.playback
        val keepSelected = streaming && link.subnets.isNotEmpty()
        val store = IdentityStore(context)
        var selectedMoved = false
        val saved =
            withContext(Dispatchers.IO) {
                for (computer in ordered) {
                    val isSelected = computer.fingerprint == selected
                    if (isSelected && keepSelected) continue
                    if (store.updateAddress(computer.fingerprint, computer.endpoint) && isSelected)
                        selectedMoved = true
                }
                store.saved()
            }
        mutable.update { it.copy(saved = saved) }
        if (selectedMoved)
            saved.firstOrNull { it.fingerprint == selected }?.let { service?.address(it.endpoint) }
        reconnectIfIdle()
    }

    private fun seen(ui: UiState) =
        ui.nearby.any { it.fingerprint == ui.selected } || usb.endpoint?.first == ui.selected

    private fun reconnectIfIdle(): Boolean {
        val ui = mutable.value
        if (
            visible &&
                !forgetting &&
                Snapshot(ui.session).reconnectAllowed &&
                ui.selected != null &&
                ui.pairing == null &&
                !ui.session.pending &&
                !Snapshot(ui.session).connected &&
                !ui.settings.mic &&
                !ui.settings.playback
        ) {
            ui.nearby
                .firstOrNull { it.fingerprint == ui.selected }
                ?.endpoints
                ?.takeIf { it.isNotEmpty() }
                ?.let { service?.address(it[Math.floorMod(addressAttempt++, it.size)]) }
            val service = service ?: return false
            mutable.update { it.copy(quiet = true) }
            service.connect()
            return true
        }
        return false
    }

    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private val networkCallback =
        object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                viewModelScope.launch { discovery.refresh() }
            }

            override fun onLost(network: Network) {
                viewModelScope.launch { discovery.refresh() }
            }
        }
    private var networkCallbackRegistered = false
    private val pairLifetime = Any()
    private var pairing: Pairing? = null
    private var pairJob: Job? = null
    private var discoveryUpdate = 0
    private val connection =
        object : ServiceConnection {
            override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
                val bound = (binder as SessionService.LocalBinder).service
                service = bound
                reconnectIfIdle()
                bound.watchUsbWhenIdle = { mutable.value.discovering }
                bound.checkUsb()
                usbWatch =
                    viewModelScope.launch {
                        var previous = UsbLink()
                        bound.usb.collect { link ->
                            val moved = link.endpoint != null && link.endpoint != previous.endpoint
                            val rerouted = link.subnets != previous.subnets
                            previous = link
                            val ui = mutable.value
                            if (moved && !ui.settings.mic && !ui.settings.playback) {
                                val saved =
                                    withContext(Dispatchers.IO) { IdentityStore(context).saved() }
                                mutable.update { it.copy(saved = saved) }
                                reconnectIfIdle()
                            }
                            if (rerouted && ui.discovering) discovery.refresh()
                        }
                    }
                collection =
                    viewModelScope.launch {
                        bound.status.collect { status ->
                            val enrolled = status.status?.enrolled == true
                            mutable.update {
                                it.copy(
                                    session = status,
                                    paired = it.paired || enrolled,
                                    settings =
                                        mergePreferences(
                                            if (
                                                status.status != null ||
                                                    status.pending ||
                                                    status.error != null
                                            )
                                                status.settings
                                            else it.settings,
                                            draft,
                                        ),
                                )
                            }
                        }
                    }
            }

            override fun onServiceDisconnected(name: ComponentName?) {
                service = null
                collection?.cancel()
                usbWatch?.cancel()
                mutable.update {
                    it.copy(
                        settings = it.settings.copy(mic = false, playback = false),
                        session = SessionStatus(),
                        message = UiText(R.string.message_service_stopped),
                    )
                }
            }
        }

    init {
        viewModelScope.launch {
            var failures = 0
            mutable.collectLatest { ui ->
                if (Snapshot(ui.session).connected) {
                    failures = 0
                    return@collectLatest
                }
                delay(lastAttempt + retryDelay(seen(ui), failures) - SystemClock.elapsedRealtime())
                if (reconnectIfIdle()) {
                    lastAttempt = SystemClock.elapsedRealtime()
                    failures++
                }
            }
        }
        context.bindService(
            Intent(context, SessionService::class.java),
            connection,
            Context.BIND_AUTO_CREATE,
        )
        viewModelScope.launch {
            try {
                val preferences = Preferences(context).read()
                val store = IdentityStore(context)
                val identity = withContext(Dispatchers.IO) { store.phone() }
                val saved = withContext(Dispatchers.IO) { store.saved() }
                val selected = withContext(Dispatchers.IO) { store.selectedFingerprint() }
                mutable.update {
                    it.copy(
                        settings =
                            if (it.session.status == null && !it.session.pending) preferences
                            else it.settings,
                        ready = true,
                        paired = selected != null,
                        saved = saved,
                        selected = selected,
                        desktop = identity.endpoint,
                    )
                }
                reconnectIfIdle()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                mutable.update { it.copy(ready = true, message = e.text()) }
            }
        }
    }

    internal fun message(text: UiText) {
        mutable.update { it.copy(message = text) }
    }

    internal fun startDiscovery() {
        mutable.update { it.copy(discovering = true) }
        service?.checkUsb()
        runCatching {
                discovery.start()
                if (!networkCallbackRegistered) {
                    connectivity.registerNetworkCallback(
                        NetworkRequest.Builder()
                            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                            .build(),
                        networkCallback,
                    )
                    networkCallbackRegistered = true
                }
            }
            .onFailure { error ->
                mutable.update {
                    it.copy(
                        discovering = false,
                        message = UiText(R.string.discovery_unavailable, listOf(error.reason())),
                    )
                }
            }
    }

    internal fun refreshDiscovery() {
        mutable.update { it.copy(discovering = true) }
        discovery.refresh()
    }

    internal fun pair(computer: NearbyComputer) {
        if (pairJob != null) return
        mutable.update { it.copy(pairing = computer.name, message = null, quiet = false) }
        pairJob =
            viewModelScope.launch {
                try {
                    service?.disconnectAndWait()
                    val store = IdentityStore(context)
                    val identity = withContext(Dispatchers.IO) { store.phone() }
                    val name =
                        Build.MODEL.take(64).ifBlank {
                            context.getString(R.string.phone_default_name)
                        }
                    val pairing =
                        withContext(NonCancellable + Dispatchers.IO) {
                            Pairing(identity, computer.endpoint, computer.fingerprint, name).also {
                                synchronized(pairLifetime) { this@SessionViewModel.pairing = it }
                            }
                        }
                    var seen = withContext(Dispatchers.IO) { pairing.state() }
                    while (true) {
                        when (val state = seen) {
                            is PairingState.Connecting -> {}
                            is PairingState.Reviewing ->
                                mutable.update { it.copy(pairingCode = state.code) }
                            is PairingState.Confirming ->
                                mutable.update {
                                    it.copy(pairingCode = state.code, pairingConfirm = true)
                                }
                            is PairingState.Accepted -> {
                                withContext(Dispatchers.IO) {
                                    store.remember(computer.name, state.certificate, state.endpoint)
                                }
                                val saved = withContext(Dispatchers.IO) { store.saved() }
                                mutable.update {
                                    it.copy(
                                        saved = saved,
                                        selected = state.fingerprint,
                                        paired = true,
                                        desktop = computer.endpoint,
                                        pairing = null,
                                        message =
                                            UiText(R.string.paired_with, listOf(computer.name)),
                                    )
                                }
                                service?.connect()
                                break
                            }
                            is PairingState.Cancelled -> {
                                message(UiText(R.string.pairing_cancelled))
                                break
                            }
                            is PairingState.Failed -> {
                                message(failureText(state.failure))
                                break
                            }
                        }
                        val previous = seen
                        seen = withContext(Dispatchers.IO) { pairing.nextState(previous) }
                    }
                } catch (_: CancellationException) {
                    message(UiText(R.string.pairing_cancelled))
                } catch (e: Failure) {
                    message(failureText(e))
                } catch (e: Exception) {
                    message(UiText(R.string.pairing_failed, listOf(e.reason())))
                } finally {
                    withContext(NonCancellable + Dispatchers.IO) {
                        synchronized(pairLifetime) {
                            pairing?.close()
                            pairing = null
                        }
                    }
                    mutable.update {
                        it.copy(pairing = null, pairingCode = null, pairingConfirm = false)
                    }
                    pairJob = null
                }
            }
    }

    internal fun confirmPair() {
        synchronized(pairLifetime) { pairing?.confirm() }
    }

    internal fun cancelPair() {
        val cancelled = synchronized(pairLifetime) { pairing?.cancel() != null }
        if (!cancelled) pairJob?.cancel()
    }

    internal fun forget() {
        val pin = mutable.value.selected ?: return
        forgetting = true
        viewModelScope.launch {
            try {
                service?.forgetAndWait()
                val saved =
                    withContext(Dispatchers.IO) {
                        val store = IdentityStore(context)
                        store.forget(pin)
                        store.saved()
                    }
                mutable.update {
                    it.copy(
                        saved = saved,
                        selected = null,
                        paired = false,
                        settings = it.settings.copy(mic = false, playback = false),
                        message = UiText(R.string.computer_forgotten),
                    )
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                message(UiText(R.string.computer_forget_failed, listOf(e.reason())))
            } finally {
                forgetting = false
            }
        }
    }

    internal fun select(computer: SavedComputer) {
        mutable.update { it.copy(quiet = false) }
        viewModelScope.launch {
            try {
                service?.disconnectAndWait()
                withContext(Dispatchers.IO) { IdentityStore(context).select(computer.fingerprint) }
                mutable.update {
                    it.copy(
                        selected = computer.fingerprint,
                        paired = true,
                        desktop = computer.endpoint,
                        message = null,
                    )
                }
                service?.connect()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                message(UiText(R.string.computer_select_failed, listOf(e.reason())))
            }
        }
    }

    internal fun edit(settings: Settings) {
        val before = mutable.value.settings
        draft = (draft ?: PreferenceDraft()).withChanges(before, settings)
        mutable.update { it.copy(settings = settings, message = null) }
        viewModelScope.launch { Preferences(context).writeChanged(before, settings) }
    }

    internal fun connect() {
        lastAttempt = SystemClock.elapsedRealtime()
        mutable.update { it.copy(quiet = false) }
        service?.connect() ?: message(UiText(R.string.message_service_starting))
    }

    internal fun route(revision: ULong, route: Route) {
        service?.route(revision, route)
    }

    internal fun voice(revision: ULong, voice: VoiceSettings) {
        service?.voice(revision, voice)
    }

    internal fun refreshRoutes() {
        service?.refreshRoutes()
    }

    internal fun refreshReadings() {
        service?.refreshReadings()
    }

    internal fun microphoneLevel(): Float? = service?.microphoneLevel()

    internal fun startAuthorized(settings: Settings) {
        if (!mutable.value.paired) {
            message(UiText(R.string.message_pair_first))
            return
        }
        mutable.update { it.copy(quiet = false) }
        edit(settings)
        draft = null
        try {
            val intent =
                Intent(context, SessionService::class.java)
                    .setAction(SessionService.START)
                    .putExtra("settings", settings.toBundle())
            if (Build.VERSION.SDK_INT >= 26) context.startForegroundService(intent)
            else context.startService(intent)
        } catch (e: Exception) {
            message(e.text())
        }
    }

    internal fun stop() {
        draft = null
        val current = mutable.value.settings.copy(mic = false, playback = false)
        service?.update(current)
            ?: runCatching {
                    context.startService(
                        Intent(context, SessionService::class.java).setAction(SessionService.STOP)
                    )
                }
                .onFailure { message(it.text()) }
    }

    internal fun mute() {
        service?.update(mutable.value.settings.copy(muted = true))
    }

    internal fun applyGains() {
        if (mutable.value.settings.mic || mutable.value.settings.playback) {
            service?.update(mutable.value.settings)
            draft = null
        }
    }

    override fun onCleared() {
        discovery.stop()
        if (networkCallbackRegistered) connectivity.unregisterNetworkCallback(networkCallback)
        cancelPair()
        collection?.cancel()
        usbWatch?.cancel()
        service?.watchUsbWhenIdle = { false }
        context.unbindService(connection)
        service = null
    }
}
