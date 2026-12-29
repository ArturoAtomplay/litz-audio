package audio.litz

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.view.View
import android.view.ViewTreeObserver
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.RequiresApi
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import audio.litz.discovery.DebuggingSetup
import audio.litz.discovery.VERSION
import audio.litz.native.Settings
import audio.litz.session.SessionViewModel
import audio.litz.session.streaming
import audio.litz.ui.DevicesApp
import audio.litz.ui.LitzTheme
import audio.litz.ui.UiText

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Ads.start(this)
        val vm = ViewModelProvider(this)[SessionViewModel::class.java]
        val content = findViewById<View>(android.R.id.content)
        content.viewTreeObserver.addOnPreDrawListener(
            object : ViewTreeObserver.OnPreDrawListener {
                override fun onPreDraw(): Boolean {
                    if (!vm.state.value.ready) return false
                    content.viewTreeObserver.removeOnPreDrawListener(this)
                    return true
                }
            }
        )
        setContent {
            LitzTheme {
                val ui by vm.state.collectAsStateWithLifecycle()
                val owner = LocalLifecycleOwner.current
                DisposableEffect(owner) {
                    val observer = LifecycleEventObserver { _, event ->
                        if (event == Lifecycle.Event.ON_START) vm.visible(true)
                        if (event == Lifecycle.Event.ON_STOP) vm.visible(false)
                    }
                    owner.lifecycle.addObserver(observer)
                    vm.visible(owner.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED))
                    onDispose {
                        owner.lifecycle.removeObserver(observer)
                        vm.visible(false)
                    }
                }
                var pending by remember { mutableStateOf<Settings?>(null) }
                var connectPending by remember { mutableStateOf(false) }
                val discoveryPermission =
                    rememberLauncherForActivityResult(
                        ActivityResultContracts.RequestPermission()
                    ) { granted ->
                        if (granted) vm.startDiscovery()
                        else vm.message(UiText(R.string.message_local_network_needed))
                    }
                val notifications =
                    rememberLauncherForActivityResult(
                        ActivityResultContracts.RequestPermission()
                    ) { granted ->
                        if (granted && Build.VERSION.SDK_INT >= 33) pairDebugging()
                        else vm.message(UiText(R.string.message_permission_denied))
                    }
                LaunchedEffect(Unit) {
                    if (needsLocalNetwork()) discoveryPermission.launch(LOCAL_NETWORK)
                    else vm.startDiscovery()
                }
                val permissions =
                    rememberLauncherForActivityResult(
                        ActivityResultContracts.RequestMultiplePermissions()
                    ) {
                        val next = pending
                        pending = null
                        val lan = !needsLocalNetwork()
                        val mic =
                            next?.microphone?.enabled != true ||
                                checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
                                    PackageManager.PERMISSION_GRANTED
                        if (lan && mic) {
                            if (connectPending) vm.connect() else next?.let(vm::startAuthorized)
                        } else vm.message(UiText(R.string.message_permission_denied))
                        connectPending = false
                    }
                fun authorize(settings: Settings?) {
                    if (settings != null && !settings.streaming) {
                        vm.stop()
                        return
                    }
                    val needed = buildList {
                        if (
                            settings?.microphone?.enabled == true &&
                                checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
                                    PackageManager.PERMISSION_GRANTED
                        )
                            add(Manifest.permission.RECORD_AUDIO)
                        if (needsLocalNetwork()) add(LOCAL_NETWORK)
                        if (
                            settings != null &&
                                Build.VERSION.SDK_INT >= 33 &&
                                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
                                    PackageManager.PERMISSION_GRANTED
                        )
                            add(Manifest.permission.POST_NOTIFICATIONS)
                    }
                    if (needed.isEmpty()) {
                        if (settings == null) vm.connect() else vm.startAuthorized(settings)
                    } else {
                        pending = settings
                        connectPending = settings == null
                        permissions.launch(needed.toTypedArray())
                    }
                }
                DevicesApp(
                    ui,
                    pending != null || connectPending,
                    start = { authorize(it) },
                    stop = vm::stop,
                    connect = { authorize(null) },
                    pair = vm::pair,
                    confirmPair = vm::confirmPair,
                    cancelPair = vm::cancelPair,
                    select = vm::select,
                    refresh = {
                        if (needsLocalNetwork()) discoveryPermission.launch(LOCAL_NETWORK)
                        else vm.refreshDiscovery()
                    },
                    edit = vm::edit,
                    apply = vm::applyGains,
                    forget = vm::forget,
                    route = vm::route,
                    refreshRoutes = vm::refreshRoutes,
                    voice = vm::voice,
                    direction = vm::direction,
                    refreshReadings = vm::refreshReadings,
                    microphoneLevel = vm::microphoneLevel,
                    pairDebugging = {
                        // Listening to the phone, and so its setup, needs Android 13.
                        if (Build.VERSION.SDK_INT >= 33) {
                            if (
                                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
                                    PackageManager.PERMISSION_GRANTED
                            )
                                pairDebugging()
                            else notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
                        }
                    },
                )
            }
        }
    }

    /**
     * Shows the notification that takes the pairing code, then wireless debugging in Settings,
     * where the person asks for a code.
     */
    @RequiresApi(33)
    private fun pairDebugging() {
        DebuggingSetup.ask(this)
        startActivity(
            Intent(android.provider.Settings.ACTION_APPLICATION_DEVELOPMENT_SETTINGS)
                // Settings scrolls to and highlights the preference this names.
                .putExtra(":settings:fragment_args_key", "toggle_adb_wireless")
        )
    }

    /** Android 17 asks the person before an app may reach the local network. */
    private fun needsLocalNetwork() =
        Build.VERSION.SDK_INT >= 37 &&
            checkSelfPermission(LOCAL_NETWORK) != PackageManager.PERMISSION_GRANTED

    private companion object {
        const val LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"
    }
}
