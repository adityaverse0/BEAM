package org.localsend.localsend_app.beam

import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.PowerManager
import android.util.Log
import org.localsend.localsend_app.MainActivity

/**
 * Starts [BeamTvReceiverService] on Android TV boot or app update when permitted by OS
 * power/foreground-service rules, falling back to a one-tap start notification if blocked.
 */
class BeamBootReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        if (action != Intent.ACTION_BOOT_COMPLETED && action != Intent.ACTION_MY_PACKAGE_REPLACED) {
            return
        }

        if (!context.packageManager.hasSystemFeature(PackageManager.FEATURE_LEANBACK)) {
            return
        }

        if (!BeamTvReceiverService.isAutoStartEnabled(context)) {
            return
        }

        val batteryExempt = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            val pm = context.getSystemService(Context.POWER_SERVICE) as? PowerManager
            pm?.isIgnoringBatteryOptimizations(context.packageName) == true
        } else {
            true
        }

        // Android 15+ (targetSdk >= 35) bars BOOT_COMPLETED from launching dataSync foreground
        // services unless the app holds a background exemption (e.g. battery optimization allowlist).
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.VANILLA_ICE_CREAM && !batteryExempt) {
            Log.i(TAG, "Skipping background FGS start on Android 15+ without battery exemption; posting prompt")
            postOneTapStartNotification(context)
            return
        }

        val started = BeamTvReceiverService.start(context)
        if (!started) {
            postOneTapStartNotification(context)
        }
    }

    private fun postOneTapStartNotification(context: Context) {
        if (!BeamTvReceiverService.canPostNotifications(context)) {
            return
        }

        val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        BeamTvReceiverService.ensureNotificationChannels(nm)

        val launchIntent = Intent(context, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
            putExtra(EXTRA_START_BEAM_RECEIVER, true)
        }
        val immutableFlag = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) PendingIntent.FLAG_IMMUTABLE else 0
        val pendingIntent = PendingIntent.getActivity(
            context,
            NOTIFICATION_ID_BOOT_PROMPT,
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or immutableFlag,
        )

        val notification = BeamTvReceiverService.buildNotification(
            context = context,
            channelId = BeamTvReceiverService.CHANNEL_ID_ALERTS,
            title = "Tap to start BEAM Receiver",
            text = "Enable background file receiving on this TV",
            ongoing = false,
            pendingIntent = pendingIntent,
        )

        nm.notify(NOTIFICATION_ID_BOOT_PROMPT, notification)
    }

    companion object {
        private const val TAG = "BeamBootReceiver"
        private const val NOTIFICATION_ID_BOOT_PROMPT = 4103
        const val EXTRA_START_BEAM_RECEIVER = "beam_start_receiver"
    }
}
