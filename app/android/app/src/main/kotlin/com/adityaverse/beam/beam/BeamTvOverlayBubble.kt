package com.adityaverse.beam.beam

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.PixelFormat
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import android.util.TypedValue
import android.view.Gravity
import android.view.LayoutInflater
import android.view.View
import android.view.WindowManager
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import androidx.core.app.NotificationCompat
import com.adityaverse.beam.R
import java.util.Locale

/**
 * Non-intrusive Android TV floating overlay bubble for incoming BEAM transfers.
 *
 * Never steals D-pad focus or interrupts playback (`FLAG_NOT_FOCUSABLE | FLAG_NOT_TOUCHABLE`),
 * respects TV overscan margins, throttles progress redraws to ~10 Hz, and falls back
 * gracefully to a silent notification / completion toast when overlay permission is missing
 * or `WindowManager.addView` fails.
 */
class BeamTvOverlayBubble(context: Context) : BeamTvBubblePresenter {

    private val appContext = context.applicationContext
    private val mainHandler = Handler(Looper.getMainLooper())
    private val windowManager = appContext.getSystemService(Context.WINDOW_SERVICE) as? WindowManager
    private val notificationManager = appContext.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager

    private var bubbleView: View? = null
    private var filenameView: TextView? = null
    private var senderView: TextView? = null
    private var progressView: ProgressBar? = null
    private var metricsView: TextView? = null

    @Volatile
    private var lastRenderUptimeMs: Long = 0L

    @Volatile
    private var lastPhase: String? = null

    private var lastToastUptimeMs: Long = 0L
    private var usingFallbackNotification = false

    private val autoDismissRunnable = Runnable {
        hideInternal()
    }

    fun showOrUpdate(
        fileName: String,
        senderAlias: String,
        bytesTransferred: Long,
        totalBytes: Long,
        phase: String,
    ) {
        val safePhase = phase.lowercase(Locale.US)
        val now = SystemClock.uptimeMillis()
        val isTerminal = safePhase == PHASE_COMPLETED || safePhase == PHASE_FAILED || safePhase == PHASE_CANCELLED
        val phaseChanged = safePhase != lastPhase

        if (!isTerminal && !phaseChanged && now - lastRenderUptimeMs < MIN_UPDATE_INTERVAL_MS) {
            return
        }
        lastRenderUptimeMs = now
        lastPhase = safePhase

        val renderTask = Runnable {
            renderOnMain(
                fileName = fileName,
                senderAlias = senderAlias,
                bytesTransferred = bytesTransferred,
                totalBytes = totalBytes,
                phase = safePhase,
            )
        }

        if (Looper.myLooper() == Looper.getMainLooper()) {
            renderTask.run()
        } else {
            mainHandler.post(renderTask)
        }
    }

    fun hide() {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            hideInternal()
        } else {
            mainHandler.post { hideInternal() }
        }
    }

    override fun onTransferProgress(
        sessionId: String,
        fileId: String,
        fileName: String,
        senderAlias: String,
        bytesTransferred: Long,
        totalBytes: Long,
        phase: String,
    ) {
        showOrUpdate(
            fileName = fileName,
            senderAlias = senderAlias,
            bytesTransferred = bytesTransferred,
            totalBytes = totalBytes,
            phase = phase,
        )
    }

    override fun onPairingCompleted(fingerprint: String, alias: String) {
        showOrUpdate(
            fileName = "Paired with $alias",
            senderAlias = "BEAM",
            bytesTransferred = 1L,
            totalBytes = 1L,
            phase = PHASE_COMPLETED,
        )
    }

    override fun onError(code: String, message: String) {
        showOrUpdate(
            fileName = message.ifBlank { "Transfer error" },
            senderAlias = "BEAM",
            bytesTransferred = 0L,
            totalBytes = 0L,
            phase = PHASE_FAILED,
        )
    }

    override fun dismiss() {
        hide()
    }

    private fun renderOnMain(
        fileName: String,
        senderAlias: String,
        bytesTransferred: Long,
        totalBytes: Long,
        phase: String,
    ) {
        mainHandler.removeCallbacks(autoDismissRunnable)

        if (!canDrawOverlaysCompat() || windowManager == null) {
            detachOverlayView()
            showFallbackFeedback(fileName, senderAlias, bytesTransferred, totalBytes, phase)
            scheduleAutoDismissIfTerminal(phase)
            return
        }

        val attached = ensureAttachedOverlayView()
        if (!attached) {
            showFallbackFeedback(fileName, senderAlias, bytesTransferred, totalBytes, phase)
            scheduleAutoDismissIfTerminal(phase)
            return
        }

        usingFallbackNotification = false
        bindBubbleContent(fileName, senderAlias, bytesTransferred, totalBytes, phase)
        scheduleAutoDismissIfTerminal(phase)
    }

    private fun ensureAttachedOverlayView(): Boolean {
        if (bubbleView != null) {
            return true
        }
        val wm = windowManager ?: return false

        return try {
            val view = LayoutInflater.from(appContext).inflate(R.layout.beam_tv_bubble, null, false)
            val senderBadge = view.findViewById<TextView>(R.id.beam_bubble_sender)
            senderBadge.background = GradientDrawable().apply {
                shape = GradientDrawable.RECTANGLE
                cornerRadius = dpToPxF(999f)
                setColor(COLOR_BADGE_FILL)
                setStroke(dpToPx(1), COLOR_BADGE_STROKE)
            }

            val windowType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY
            } else {
                @Suppress("DEPRECATION")
                WindowManager.LayoutParams.TYPE_SYSTEM_ALERT
            }

            val params = WindowManager.LayoutParams(
                dpToPx(BUBBLE_WIDTH_DP),
                WindowManager.LayoutParams.WRAP_CONTENT,
                windowType,
                WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                    WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                    WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
                PixelFormat.TRANSLUCENT,
            ).apply {
                gravity = Gravity.TOP or Gravity.END
                x = dpToPx(OVERSCAN_END_DP)
                y = dpToPx(OVERSCAN_TOP_DP)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && wm.isCrossWindowBlurEnabled) {
                    flags = flags or WindowManager.LayoutParams.FLAG_BLUR_BEHIND
                    blurBehindRadius = dpToPx(16)
                }
            }

            view.alpha = 0f
            wm.addView(view, params)
            view.animate().alpha(1f).setDuration(180L).start()

            bubbleView = view
            filenameView = view.findViewById(R.id.beam_bubble_filename)
            senderView = senderBadge
            progressView = view.findViewById(R.id.beam_bubble_progress)
            metricsView = view.findViewById(R.id.beam_bubble_metrics)
            true
        } catch (t: Throwable) {
            Log.w(TAG, "Unable to attach BEAM TV overlay bubble; using fallback notification", t)
            detachOverlayView()
            false
        }
    }

    private fun bindBubbleContent(
        fileName: String,
        senderAlias: String,
        bytesTransferred: Long,
        totalBytes: Long,
        phase: String,
    ) {
        val safeName = fileName.ifBlank { "Incoming file" }
        val safeSender = senderAlias.ifBlank { "Paired phone" }

        filenameView?.text = safeName
        senderView?.text = safeSender

        val progressBar = progressView ?: return
        val metrics = metricsView ?: return

        when (phase) {
            PHASE_COMPLETED -> {
                progressBar.isIndeterminate = false
                progressBar.progress = PROGRESS_MAX
                progressBar.progressTintList = ColorStateList.valueOf(COLOR_TEAL_BRIGHT)
                metrics.setTextColor(COLOR_TEAL_BRIGHT)
                metrics.text = if (totalBytes > 0L) "Saved · ${formatBytes(totalBytes)}" else "Saved"
            }

            PHASE_FAILED -> {
                progressBar.isIndeterminate = false
                progressBar.progressTintList = ColorStateList.valueOf(COLOR_ERROR)
                metrics.setTextColor(COLOR_ERROR)
                metrics.text = "Failed"
            }

            PHASE_CANCELLED -> {
                progressBar.isIndeterminate = false
                progressBar.progressTintList = ColorStateList.valueOf(COLOR_MUTED)
                metrics.setTextColor(COLOR_MUTED)
                metrics.text = "Cancelled"
            }

            else -> {
                progressBar.progressTintList = null
                metrics.setTextColor(COLOR_METRICS_TEXT)
                if (totalBytes > 0L) {
                    val clamped = bytesTransferred.coerceIn(0L, totalBytes)
                    val pct = ((clamped * 100L) / totalBytes).coerceIn(0L, 100L)
                    val permille = ((clamped * PROGRESS_MAX) / totalBytes).toInt().coerceIn(0, PROGRESS_MAX)
                    progressBar.isIndeterminate = false
                    progressBar.progress = permille
                    metrics.text = "$pct% · ${formatBytes(totalBytes)}"
                } else {
                    progressBar.isIndeterminate = true
                    metrics.text = formatBytes(bytesTransferred.coerceAtLeast(0L))
                }
            }
        }
    }

    private fun scheduleAutoDismissIfTerminal(phase: String) {
        val delayMs = when (phase) {
            PHASE_COMPLETED -> AUTO_DISMISS_COMPLETED_MS
            PHASE_FAILED, PHASE_CANCELLED -> AUTO_DISMISS_FAILED_MS
            else -> return
        }
        mainHandler.postDelayed(autoDismissRunnable, delayMs)
    }

    private fun hideInternal() {
        mainHandler.removeCallbacks(autoDismissRunnable)
        lastPhase = null
        detachOverlayView()
        if (usingFallbackNotification) {
            usingFallbackNotification = false
            runCatching { notificationManager?.cancel(NOTIFICATION_ID_FALLBACK) }
        }
    }

    private fun detachOverlayView() {
        val view = bubbleView ?: return
        bubbleView = null
        filenameView = null
        senderView = null
        progressView = null
        metricsView = null
        runCatching { view.animate().cancel() }
        runCatching { windowManager?.removeViewImmediate(view) }
            .onFailure {
                runCatching { windowManager?.removeView(view) }
            }
    }

    private fun showFallbackFeedback(
        fileName: String,
        senderAlias: String,
        bytesTransferred: Long,
        totalBytes: Long,
        phase: String,
    ) {
        val safeName = fileName.ifBlank { "Incoming file" }
        val safeSender = senderAlias.ifBlank { "Paired phone" }

        if (canPostNotificationsCompat() && notificationManager != null) {
            ensureFallbackChannel(notificationManager)
            val isTerminal = phase == PHASE_COMPLETED || phase == PHASE_FAILED || phase == PHASE_CANCELLED
            val contentText = when (phase) {
                PHASE_COMPLETED -> if (totalBytes > 0L) "Saved $safeName (${formatBytes(totalBytes)})" else "Saved $safeName"
                PHASE_FAILED -> "Failed receiving $safeName"
                PHASE_CANCELLED -> "Cancelled by $safeSender"
                else -> if (totalBytes > 0L) {
                    val pct = ((bytesTransferred.coerceIn(0L, totalBytes) * 100L) / totalBytes).toInt()
                    "$safeName · $pct%"
                } else {
                    "$safeName · ${formatBytes(bytesTransferred.coerceAtLeast(0L))}"
                }
            }

            val builder = NotificationCompat.Builder(appContext, CHANNEL_ID_FALLBACK)
                .setSmallIcon(R.mipmap.ic_launcher_quicktile_foreground)
                .setContentTitle("BEAM · $safeSender")
                .setContentText(contentText)
                .setPriority(NotificationCompat.PRIORITY_LOW)
                .setOnlyAlertOnce(true)
                .setSilent(true)
                .setAutoCancel(isTerminal)
                .setOngoing(!isTerminal)

            if (!isTerminal) {
                if (totalBytes > 0L) {
                    val permille = ((bytesTransferred.coerceIn(0L, totalBytes) * PROGRESS_MAX) / totalBytes).toInt()
                    builder.setProgress(PROGRESS_MAX, permille, false)
                } else {
                    builder.setProgress(0, 0, true)
                }
            } else {
                builder.setProgress(0, 0, false)
            }

            runCatching {
                notificationManager?.let { nm ->
                    nm.notify(NOTIFICATION_ID_FALLBACK, builder.build())
                    usingFallbackNotification = true
                }
            }
        }

        if (phase == PHASE_COMPLETED || phase == PHASE_FAILED) {
            val now = SystemClock.uptimeMillis()
            if (now - lastToastUptimeMs >= TOAST_THROTTLE_MS) {
                lastToastUptimeMs = now
                val message = if (phase == PHASE_COMPLETED) {
                    "BEAM: Saved $safeName from $safeSender"
                } else {
                    "BEAM: Failed receiving $safeName"
                }
                runCatching {
                    Toast.makeText(appContext, message, Toast.LENGTH_SHORT).show()
                }
            }
        }
    }

    private fun canDrawOverlaysCompat(): Boolean {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            Settings.canDrawOverlays(appContext)
        } else {
            true
        }
    }

    private fun canPostNotificationsCompat(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            return true
        }
        return appContext.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
    }

    private fun ensureFallbackChannel(manager: NotificationManager) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
            return
        }
        if (manager.getNotificationChannel(CHANNEL_ID_FALLBACK) != null) {
            return
        }
        val channel = NotificationChannel(
            CHANNEL_ID_FALLBACK,
            "BEAM Transfer Progress",
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = "Quiet transfer progress fallback when TV overlay permission is off"
            setShowBadge(false)
            setSound(null, null)
            enableVibration(false)
        }
        manager.createNotificationChannel(channel)
    }

    private fun dpToPx(dp: Int): Int {
        return TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            dp.toFloat(),
            appContext.resources.displayMetrics,
        ).toInt()
    }

    private fun dpToPxF(dp: Float): Float {
        return TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            dp,
            appContext.resources.displayMetrics,
        )
    }

    private fun formatBytes(bytes: Long): String {
        if (bytes < 1000L) return "$bytes B"
        if (bytes < 1_000_000L) return String.format(Locale.US, "%.1f KB", bytes / 1000.0)
        if (bytes < 1_000_000_000L) return String.format(Locale.US, "%.1f MB", bytes / 1_000_000.0)
        return String.format(Locale.US, "%.1f GB", bytes / 1_000_000_000.0)
    }

    companion object {
        private const val TAG = "BeamTvOverlayBubble"
        private const val BUBBLE_WIDTH_DP = 308
        private const val OVERSCAN_TOP_DP = 28
        private const val OVERSCAN_END_DP = 36
        private const val PROGRESS_MAX = 1000
        private const val MIN_UPDATE_INTERVAL_MS = 100L
        private const val AUTO_DISMISS_COMPLETED_MS = 2500L
        private const val AUTO_DISMISS_FAILED_MS = 4000L
        private const val TOAST_THROTTLE_MS = 1500L

        private const val PHASE_COMPLETED = "completed"
        private const val PHASE_FAILED = "failed"
        private const val PHASE_CANCELLED = "cancelled"

        private const val CHANNEL_ID_FALLBACK = "beam_tv_bubble_fallback"
        private const val NOTIFICATION_ID_FALLBACK = 4103

        private val COLOR_TEAL_BRIGHT = Color.parseColor("#2DD4BF")
        private val COLOR_ERROR = Color.parseColor("#F87171")
        private val COLOR_MUTED = Color.parseColor("#94A3B8")
        private val COLOR_METRICS_TEXT = Color.parseColor("#CBD5E1")
        private val COLOR_BADGE_FILL = Color.parseColor("#1A2DD4BF")
        private val COLOR_BADGE_STROKE = Color.parseColor("#4D2DD4BF")
    }
}
