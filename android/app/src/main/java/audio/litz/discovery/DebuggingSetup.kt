package audio.litz.discovery

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.RemoteInput
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.annotation.RequiresApi
import audio.litz.R
import audio.litz.ui.text
import kotlin.concurrent.thread

/**
 * Pairs Litz with wireless debugging. Android shows the pairing code only while its pairing screen
 * stays open, so a notification takes the code there; its answer starts this short foreground
 * service, which pairs and starts the capture helper.
 */
internal class DebuggingSetup : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    @RequiresApi(33)
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val code =
            intent
                ?.let(RemoteInput::getResultsFromIntent)
                ?.getCharSequence(CODE)
                ?.toString()
                ?.trim()
        if (code == null) {
            stopSelf(startId)
            return START_NOT_STICKY
        }
        val working = notification(this, getString(R.string.debugging_pairing), ask = false)
        if (Build.VERSION.SDK_INT >= 34)
            startForeground(
                NOTIFICATION,
                working,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SHORT_SERVICE,
            )
        else startForeground(NOTIFICATION, working)
        thread(name = "litz-debugging-setup") {
            val debugging = WirelessDebugging(this)
            val result =
                try {
                    debugging.pair(code)
                    debugging.startHelper()
                    null
                } catch (e: Exception) {
                    e.text()
                }
            // Detaching keeps the result on screen after the service ends.
            stopForeground(STOP_FOREGROUND_DETACH)
            val manager = getSystemService(NotificationManager::class.java)
            if (result == null)
                manager.notify(
                    NOTIFICATION,
                    notification(this, getString(R.string.debugging_paired), ask = false),
                )
            else manager.notify(NOTIFICATION, notification(this, result.resolve(this), ask = true))
            stopSelf(startId)
        }
        return START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) = stopSelf(startId)

    companion object {
        private const val CHANNEL = "debugging"
        private const val NOTIFICATION = 2
        private const val CODE = "code"

        /** Shows the notification that takes the pairing code. */
        @RequiresApi(33)
        fun ask(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java)
            manager.createNotificationChannel(
                NotificationChannel(
                    CHANNEL,
                    context.getString(R.string.debugging_channel),
                    NotificationManager.IMPORTANCE_HIGH,
                )
            )
            manager.notify(
                NOTIFICATION,
                notification(context, context.getString(R.string.debugging_ask), ask = true),
            )
        }

        @RequiresApi(33)
        private fun notification(context: Context, text: String, ask: Boolean): Notification =
            Notification.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_litz)
                .setContentTitle(context.getString(R.string.debugging_title))
                .setContentText(text)
                .setStyle(Notification.BigTextStyle().bigText(text))
                .setOnlyAlertOnce(!ask)
                .apply { if (ask) addAction(codeAction(context)) }
                .build()

        @RequiresApi(33)
        private fun codeAction(context: Context): Notification.Action {
            val label = context.getString(R.string.debugging_code)
            // The answer travels inside the intent, so it must stay mutable.
            val answer =
                PendingIntent.getForegroundService(
                    context,
                    0,
                    Intent(context, DebuggingSetup::class.java),
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
                )
            return Notification.Action.Builder(null, label, answer)
                .addRemoteInput(RemoteInput.Builder(CODE).setLabel(label).build())
                .build()
        }
    }
}
