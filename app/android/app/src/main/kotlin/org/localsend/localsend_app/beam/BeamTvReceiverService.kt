package org.localsend.localsend_app.beam

import android.Manifest
import android.app.ForegroundServiceStartNotAllowedException
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Binder
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.util.Log
import android.widget.Toast
import org.localsend.localsend_app.MainActivity
import org.localsend.localsend_app.R
import java.io.File
import java.util.concurrent.Executors

/**
 * UI presenter hook for BEAM TV transfer/pairing feedback.
 * Implementations must be safe to call from background threads.
 */
interface BeamTvBubblePresenter {
    fun onTransferProgress(
        sessionId: String,
        fileId: String,
        fileName: String,
        senderAlias: String,
        bytesTransferred: Long,
        totalBytes: Long,
        phase: String,
    )

    fun onPairingCompleted(fingerprint: String, alias: String)

    fun onError(code: String, message: String)

    fun dismiss()
}

/**
 * Headless Android TV receiver foreground service.
 *
 * Hosts the Rust `beam_core` runtime via [BeamNativeBridge] with zero `FlutterEngine`
 * overhead, acquires WakeLock/WifiLock strictly during active transfers, and routes
 * incoming files through [BeamStorageResolver].
 */
class BeamTvReceiverService : Service(), BeamReceiverCallback {

    inner class LocalBinder : Binder() {
        fun getService(): BeamTvReceiverService = this@BeamTvReceiverService
    }

    private val binder = LocalBinder()
    private val mainHandler = Handler(Looper.getMainLooper())
    private val jniExecutor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "beam-tv-jni").apply { isDaemon = true }
    }

    private val lockGuard = Any()
    private val activeFileKeys = mutableSetOf<String>()
    private var lastTransferActivityMs: Long = 0L
    private val lockWatchdogRunnable = Runnable {
        synchronized(lockGuard) {
            if (activeFileKeys.isNotEmpty() && System.currentTimeMillis() - lastTransferActivityMs >= TRANSFER_WAKELOCK_TIMEOUT_MS) {
                Log.w(TAG, "Transfer lock watchdog expired after ${TRANSFER_WAKELOCK_TIMEOUT_MS}ms; releasing stale locks")
                activeFileKeys.clear()
                releaseLocksLocked()
            }
        }
    }
    private val networkChangeRunnable = Runnable {
        val handle = nativeHandle
        if (handle == 0L || jniExecutor.isShutdown) {
            return@Runnable
        }
        jniExecutor.execute {
            val current = nativeHandle
            if (current != 0L) {
                runCatching { BeamNativeBridge.nativeAnnounceNetworkChange(current) }
                    .onFailure { Log.w(TAG, "nativeAnnounceNetworkChange failed", it) }
            }
        }
    }

    private lateinit var notificationManager: NotificationManager
    private lateinit var storageResolver: BeamStorageResolver
    private var connectivityManager: ConnectivityManager? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var bubblePresenter: BeamTvBubblePresenter? = null

    @Volatile
    private var nativeHandle: Long = 0L

    @Volatile
    private var lastNotificationUpdateMs: Long = 0L

    override fun onCreate() {
        super.onCreate()
        activeInstance = this
        notificationManager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureNotificationChannels(notificationManager)

        val prefs = getPrefs(this)
        val minFree = prefs.getLong(PREF_MIN_FREE_SPACE_BYTES, BeamStorageResolver.DEFAULT_SAFETY_HEADROOM_BYTES)
        storageResolver = BeamStorageResolver(this, minFree).apply {
            destinationUri = prefs.getString(PREF_DESTINATION_URI, null)
        }

        val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "beam:tv_transfer").apply {
            setReferenceCounted(false)
        }

        val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        val wifiMode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            WifiManager.WIFI_MODE_FULL_LOW_LATENCY
        } else {
            @Suppress("DEPRECATION")
            WifiManager.WIFI_MODE_FULL_HIGH_PERF
        }
        wifiLock = wm.createWifiLock(wifiMode, "beam:tv_wifi").apply {
            setReferenceCounted(false)
        }

        bubblePresenter = resolveBubblePresenter()
        registerNetworkCallback()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopReceiverAndSelf()
            return START_NOT_STICKY
        }

        startForegroundCompat(
            buildServiceNotification(
                title = "BEAM Receiver Active",
                text = "Ready to receive files from paired devices",
            ),
        )

        if (intent != null) {
            persistOverridesFromIntent(intent)
        }

        ensureReceiverStarted()
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onDestroy() {
        unregisterNetworkCallback()
        stopNativeReceiver()
        storageResolver.abortAll()
        forceReleaseAllTransferLocks()
        bubblePresenter?.dismiss()
        jniExecutor.shutdownNow()
        if (activeInstance === this) {
            activeInstance = null
        }
        super.onDestroy()
    }

    private fun resolveBubblePresenter(): BeamTvBubblePresenter {
        val factory = bubblePresenterFactory
        val canDraw = Build.VERSION.SDK_INT < Build.VERSION_CODES.M || Settings.canDrawOverlays(this)
        if (canDraw) {
            return factory?.invoke(this) ?: BeamTvOverlayBubble(this)
        }
        return FallbackNotificationBubblePresenter(this)
    }

    private fun persistOverridesFromIntent(intent: Intent) {
        val editor = getPrefs(this).edit()
        var changed = false
        intent.getStringExtra(EXTRA_ALIAS)?.takeIf { it.isNotBlank() }?.let {
            editor.putString(PREF_ALIAS, it)
            changed = true
        }
        if (intent.hasExtra(EXTRA_PORT)) {
            editor.putInt(PREF_PORT, intent.getIntExtra(EXTRA_PORT, DEFAULT_PORT))
            changed = true
        }
        if (intent.hasExtra(EXTRA_MAX_FILE_SIZE_BYTES)) {
            editor.putLong(PREF_MAX_FILE_SIZE_BYTES, intent.getLongExtra(EXTRA_MAX_FILE_SIZE_BYTES, DEFAULT_MAX_FILE_SIZE_BYTES))
            changed = true
        }
        if (intent.hasExtra(EXTRA_MIN_FREE_SPACE_BYTES)) {
            editor.putLong(
                PREF_MIN_FREE_SPACE_BYTES,
                intent.getLongExtra(EXTRA_MIN_FREE_SPACE_BYTES, BeamStorageResolver.DEFAULT_SAFETY_HEADROOM_BYTES),
            )
            changed = true
        }
        if (intent.hasExtra(EXTRA_DESTINATION_URI)) {
            val dest = intent.getStringExtra(EXTRA_DESTINATION_URI)?.takeIf { it.isNotBlank() }
            if (dest == null) {
                editor.remove(PREF_DESTINATION_URI)
            } else {
                editor.putString(PREF_DESTINATION_URI, dest)
            }
            if (::storageResolver.isInitialized) {
                storageResolver.destinationUri = dest
            }
            changed = true
        }
        if (changed) {
            editor.apply()
        }
    }

    @Synchronized
    private fun ensureReceiverStarted() {
        if (nativeHandle != 0L) {
            return
        }

        val prefs = getPrefs(this)
        val configDir = File(filesDir, "beam").apply { mkdirs() }.absolutePath
        val alias = prefs.getString(PREF_ALIAS, null)?.takeIf { it.isNotBlank() }
            ?: Build.MODEL?.takeIf { it.isNotBlank() }
            ?: "Android TV"
        val port = prefs.getInt(PREF_PORT, DEFAULT_PORT)
        val maxFileSize = prefs.getLong(PREF_MAX_FILE_SIZE_BYTES, DEFAULT_MAX_FILE_SIZE_BYTES)
        val minFreeSpace = prefs.getLong(PREF_MIN_FREE_SPACE_BYTES, BeamStorageResolver.DEFAULT_SAFETY_HEADROOM_BYTES)

        val handle = try {
            BeamNativeBridge.nativeStartReceiver(
                configDir = configDir,
                deviceAlias = alias,
                port = port,
                maxFileSizeBytes = maxFileSize,
                minFreeSpaceBytes = minFreeSpace,
                callback = this,
            )
        } catch (t: Throwable) {
            Log.e(TAG, "Failed to start Rust beam_core receiver", t)
            0L
        }

        if (handle == 0L) {
            onError("START_FAILED", "Could not start BEAM receiver on port $port")
            stopReceiverAndSelf()
            return
        }

        nativeHandle = handle
        updateServiceNotification(
            title = "BEAM Receiver Active ($alias)",
            text = "Listening on port $port",
            force = true,
        )
    }

    @Synchronized
    private fun stopNativeReceiver() {
        val handle = nativeHandle
        if (handle != 0L) {
            nativeHandle = 0L
            runCatching { BeamNativeBridge.nativeStopReceiver(handle) }
                .onFailure { Log.w(TAG, "nativeStopReceiver failed", it) }
        }
    }

    private fun stopReceiverAndSelf() {
        stopNativeReceiver()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } else {
            @Suppress("DEPRECATION")
            stopForeground(true)
        }
        stopSelf()
    }

    // --- BeamReceiverCallback ---

    override fun onPrepareSaveTarget(
        sessionId: String,
        fileId: String,
        fileName: String,
        mimeType: String,
        sizeBytes: Long,
        senderAlias: String,
        senderFingerprint: String,
    ): Int {
        val fd = storageResolver.prepareSaveTarget(
            sessionId = sessionId,
            fileId = fileId,
            fileName = fileName,
            mimeType = mimeType,
            sizeBytes = sizeBytes,
        )
        if (fd >= 0) {
            acquireTransferLock(transferKey(sessionId, fileId))
        } else {
            onError(
                "STORAGE_TARGET_REJECTED",
                storageResolver.lastError ?: "Android storage resolver rejected save target",
            )
        }
        return fd
    }

    override fun onFinalizeSaveTarget(sessionId: String, fileId: String, success: Boolean) {
        try {
            storageResolver.finalizeSaveTarget(sessionId, fileId, success)
        } finally {
            releaseTransferLock(transferKey(sessionId, fileId))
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
        if (phase == PHASE_COMPLETED || phase == PHASE_FAILED || phase == PHASE_CANCELLED) {
            if (phase == PHASE_CANCELLED) {
                storageResolver.abortSession(sessionId)
            }
            releaseSessionLocks(sessionId)
            updateServiceNotification(
                title = "BEAM Receiver Active",
                text = "Ready to receive files from paired devices",
                force = true,
            )
        } else {
            refreshTransferLockWatchdog()
            val pct = if (totalBytes > 0L) ((bytesTransferred * 100L) / totalBytes).coerceIn(0L, 100L) else 0L
            updateServiceNotification(
                title = "Receiving from $senderAlias",
                text = "$fileName ($pct%)",
                force = false,
            )
        }

        bubblePresenter?.onTransferProgress(
            sessionId = sessionId,
            fileId = fileId,
            fileName = fileName,
            senderAlias = senderAlias,
            bytesTransferred = bytesTransferred,
            totalBytes = totalBytes,
            phase = phase,
        )
    }

    override fun onPairingCompleted(fingerprint: String, alias: String) {
        bubblePresenter?.onPairingCompleted(fingerprint, alias)
    }

    override fun onError(code: String, message: String) {
        Log.e(TAG, "Receiver error [$code]: $message")
        bubblePresenter?.onError(code, message)
    }

    // --- Transfer locks (idle = 0 locks held) ---

    private fun acquireTransferLock(key: String) {
        synchronized(lockGuard) {
            val wasEmpty = activeFileKeys.isEmpty()
            activeFileKeys.add(key)
            lastTransferActivityMs = System.currentTimeMillis()
            rescheduleLockWatchdogLocked()
            if (wasEmpty) {
                runCatching {
                    if (wakeLock?.isHeld == false) {
                        wakeLock?.acquire(TRANSFER_WAKELOCK_TIMEOUT_MS)
                    }
                    if (wifiLock?.isHeld == false) {
                        wifiLock?.acquire()
                    }
                }.onFailure { Log.w(TAG, "Failed acquiring transfer locks", it) }
            }
        }
    }

    private fun refreshTransferLockWatchdog() {
        synchronized(lockGuard) {
            if (activeFileKeys.isNotEmpty()) {
                lastTransferActivityMs = System.currentTimeMillis()
                rescheduleLockWatchdogLocked()
            }
        }
    }

    private fun rescheduleLockWatchdogLocked() {
        mainHandler.removeCallbacks(lockWatchdogRunnable)
        mainHandler.postDelayed(lockWatchdogRunnable, TRANSFER_WAKELOCK_TIMEOUT_MS)
    }

    private fun releaseTransferLock(key: String) {
        synchronized(lockGuard) {
            activeFileKeys.remove(key)
            if (activeFileKeys.isEmpty()) {
                releaseLocksLocked()
            }
        }
    }

    private fun releaseSessionLocks(sessionId: String) {
        val prefix = "$sessionId\u0000"
        synchronized(lockGuard) {
            activeFileKeys.removeAll { it.startsWith(prefix) }
            if (activeFileKeys.isEmpty()) {
                releaseLocksLocked()
            }
        }
    }

    private fun forceReleaseAllTransferLocks() {
        synchronized(lockGuard) {
            activeFileKeys.clear()
            releaseLocksLocked()
        }
    }

    private fun releaseLocksLocked() {
        mainHandler.removeCallbacks(lockWatchdogRunnable)
        runCatching {
            if (wakeLock?.isHeld == true) {
                wakeLock?.release()
            }
        }.onFailure { Log.w(TAG, "Failed releasing WakeLock", it) }
        runCatching {
            if (wifiLock?.isHeld == true) {
                wifiLock?.release()
            }
        }.onFailure { Log.w(TAG, "Failed releasing WifiLock", it) }
    }

    // --- Network monitoring (event-driven, zero polling) ---

    private fun registerNetworkCallback() {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        connectivityManager = cm
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .build()

        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) = notifyNetworkChange()
            override fun onLost(network: Network) = notifyNetworkChange()
            override fun onLinkPropertiesChanged(network: Network, linkProperties: android.net.LinkProperties) = notifyNetworkChange()
        }

        try {
            cm.registerNetworkCallback(request, callback)
            networkCallback = callback
        } catch (e: Exception) {
            Log.w(TAG, "Could not register NetworkCallback", e)
        }
    }

    private fun unregisterNetworkCallback() {
        mainHandler.removeCallbacks(networkChangeRunnable)
        val cm = connectivityManager
        val callback = networkCallback
        if (cm != null && callback != null) {
            runCatching { cm.unregisterNetworkCallback(callback) }
        }
        networkCallback = null
    }

    private fun notifyNetworkChange() {
        if (nativeHandle == 0L || jniExecutor.isShutdown) {
            return
        }
        mainHandler.removeCallbacks(networkChangeRunnable)
        mainHandler.postDelayed(networkChangeRunnable, NETWORK_CHANGE_DEBOUNCE_MS)
    }

    // --- Binder API ---

    fun enablePairingSession(ttlSeconds: Int): String? {
        val handle = nativeHandle
        return if (handle == 0L) null else BeamNativeBridge.nativeEnablePairing(handle, ttlSeconds)
    }

    fun disablePairingSession() {
        val handle = nativeHandle
        if (handle != 0L) {
            BeamNativeBridge.nativeDisablePairing(handle)
        }
    }

    fun getPairedPeers(): String {
        val handle = nativeHandle
        return if (handle == 0L) "[]" else BeamNativeBridge.nativeGetPairedPeersJson(handle)
    }

    fun revokePairedPeer(fingerprint: String): Boolean {
        val handle = nativeHandle
        return handle != 0L && BeamNativeBridge.nativeRevokePeer(handle, fingerprint)
    }

    fun cancelActiveSession(sessionId: String) {
        val handle = nativeHandle
        if (handle != 0L) {
            BeamNativeBridge.nativeCancelSession(handle, sessionId)
        }
        storageResolver.abortSession(sessionId)
        releaseSessionLocks(sessionId)
    }

    // --- Notifications ---

    private fun startForegroundCompat(notification: Notification) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIFICATION_ID_FOREGROUND,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            )
        } else {
            startForeground(NOTIFICATION_ID_FOREGROUND, notification)
        }
    }

    private fun updateServiceNotification(title: String, text: String, force: Boolean) {
        val now = System.currentTimeMillis()
        if (!force && now - lastNotificationUpdateMs < NOTIFICATION_THROTTLE_MS) {
            return
        }
        lastNotificationUpdateMs = now
        if (!canPostNotifications(this)) {
            return
        }
        notificationManager.notify(NOTIFICATION_ID_FOREGROUND, buildServiceNotification(title, text))
    }

    private fun buildServiceNotification(title: String, text: String): Notification {
        val launchIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val immutableFlag = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) PendingIntent.FLAG_IMMUTABLE else 0
        val pendingIntent = PendingIntent.getActivity(
            this,
            0,
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or immutableFlag,
        )
        return buildNotification(
            context = this,
            channelId = CHANNEL_ID_SERVICE,
            title = title,
            text = text,
            ongoing = true,
            pendingIntent = pendingIntent,
        )
    }

    private inner class FallbackNotificationBubblePresenter(
        private val context: Context,
    ) : BeamTvBubblePresenter {
        private var lastToastMs = 0L

        override fun onTransferProgress(
            sessionId: String,
            fileId: String,
            fileName: String,
            senderAlias: String,
            bytesTransferred: Long,
            totalBytes: Long,
            phase: String,
        ) {
            when (phase) {
                PHASE_COMPLETED -> showThrottledToast("Saved $fileName from $senderAlias")
                PHASE_FAILED -> showThrottledToast("Failed receiving $fileName")
                PHASE_CANCELLED -> showThrottledToast("Transfer cancelled by $senderAlias")
            }
        }

        override fun onPairingCompleted(fingerprint: String, alias: String) {
            showThrottledToast("Paired with $alias")
            postAlertNotification("BEAM Paired", "$alias can now send files to this TV")
        }

        override fun onError(code: String, message: String) {
            showThrottledToast("BEAM error: $message")
        }

        override fun dismiss() = Unit

        private fun showThrottledToast(message: String) {
            val now = System.currentTimeMillis()
            if (now - lastToastMs < TOAST_THROTTLE_MS) {
                return
            }
            lastToastMs = now
            mainHandler.post {
                Toast.makeText(context.applicationContext, message, Toast.LENGTH_SHORT).show()
            }
        }

        private fun postAlertNotification(title: String, text: String) {
            if (!canPostNotifications(context)) {
                return
            }
            val notification = buildNotification(
                context = context,
                channelId = CHANNEL_ID_ALERTS,
                title = title,
                text = text,
                ongoing = false,
                pendingIntent = null,
            )
            notificationManager.notify(NOTIFICATION_ID_ALERT, notification)
        }
    }

    companion object {
        private const val TAG = "BeamTvReceiverService"
        private const val PREFS_NAME = "beam_tv_prefs"
        private const val PREF_AUTO_START = "auto_start_enabled"
        private const val PREF_ALIAS = "device_alias"
        private const val PREF_PORT = "port"
        private const val PREF_MAX_FILE_SIZE_BYTES = "max_file_size_bytes"
        private const val PREF_MIN_FREE_SPACE_BYTES = "min_free_space_bytes"
        private const val PREF_DESTINATION_URI = "destination_uri"

        private const val ACTION_START = "org.localsend.localsend_app.beam.ACTION_START"
        private const val ACTION_STOP = "org.localsend.localsend_app.beam.ACTION_STOP"
        private const val EXTRA_ALIAS = "alias"
        private const val EXTRA_PORT = "port"
        private const val EXTRA_MAX_FILE_SIZE_BYTES = "max_file_size_bytes"
        private const val EXTRA_MIN_FREE_SPACE_BYTES = "min_free_space_bytes"
        private const val EXTRA_DESTINATION_URI = "destination_uri"

        const val CHANNEL_ID_SERVICE = "beam_tv_receiver"
        const val CHANNEL_ID_ALERTS = "beam_tv_alerts"
        private const val NOTIFICATION_ID_FOREGROUND = 4101
        private const val NOTIFICATION_ID_ALERT = 4102

        private const val DEFAULT_PORT = 53317
        private const val DEFAULT_MAX_FILE_SIZE_BYTES = 4L * 1024L * 1024L * 1024L
        private const val TRANSFER_WAKELOCK_TIMEOUT_MS = 30L * 60L * 1000L
        private const val NETWORK_CHANGE_DEBOUNCE_MS = 500L
        private const val NOTIFICATION_THROTTLE_MS = 500L
        private const val TOAST_THROTTLE_MS = 1500L

        private const val PHASE_COMPLETED = "completed"
        private const val PHASE_FAILED = "failed"
        private const val PHASE_CANCELLED = "cancelled"

        @Volatile
        private var activeInstance: BeamTvReceiverService? = null

        /** Optional Phase 3 hook to attach `BeamTvOverlayBubble` when overlay permission is granted. */
        @Volatile
        var bubblePresenterFactory: ((Context) -> BeamTvBubblePresenter)? = null

        private fun transferKey(sessionId: String, fileId: String): String = "$sessionId\u0000$fileId"

        private fun getPrefs(context: Context) =
            context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

        fun isAutoStartEnabled(context: Context): Boolean =
            getPrefs(context).getBoolean(PREF_AUTO_START, true)

        fun setAutoStartEnabled(context: Context, enabled: Boolean) {
            getPrefs(context).edit().putBoolean(PREF_AUTO_START, enabled).apply()
        }

        fun getDestinationUri(context: Context): String? =
            getPrefs(context).getString(PREF_DESTINATION_URI, null)?.takeIf { it.isNotBlank() }

        fun setDestinationUri(context: Context, uri: String?): BeamDestinationStatus {
            val cleaned = uri?.trim()?.takeIf { it.isNotEmpty() }
            val editor = getPrefs(context).edit()
            if (cleaned == null) {
                editor.remove(PREF_DESTINATION_URI)
            } else {
                editor.putString(PREF_DESTINATION_URI, cleaned)
            }
            editor.apply()

            activeInstance?.let { instance ->
                if (instance::storageResolver.isInitialized) {
                    instance.storageResolver.destinationUri = cleaned
                }
            }
            return validateDestination(context, cleaned)
        }

        fun validateDestination(context: Context, candidateUri: String? = getDestinationUri(context)): BeamDestinationStatus {
            val activeResolver = activeInstance?.takeIf { it::storageResolver.isInitialized }?.storageResolver
            val resolver = activeResolver ?: BeamStorageResolver(context.applicationContext)
            return resolver.validateDestination(candidateUri)
        }

        internal fun canPostNotifications(context: Context): Boolean {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
                return true
            }
            return context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        }

        internal fun ensureNotificationChannels(manager: NotificationManager) {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
                return
            }
            val serviceChannel = NotificationChannel(
                CHANNEL_ID_SERVICE,
                "BEAM TV Receiver",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = "Keeps the BEAM TV file receiver ready in the background"
                setShowBadge(false)
                setSound(null, null)
                enableVibration(false)
            }
            val alertChannel = NotificationChannel(
                CHANNEL_ID_ALERTS,
                "BEAM Alerts",
                NotificationManager.IMPORTANCE_DEFAULT,
            ).apply {
                description = "Pairing and transfer notifications on Android TV"
            }
            manager.createNotificationChannel(serviceChannel)
            manager.createNotificationChannel(alertChannel)
        }

        internal fun buildNotification(
            context: Context,
            channelId: String,
            title: String,
            text: String,
            ongoing: Boolean,
            pendingIntent: PendingIntent?,
        ): Notification {
            val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                Notification.Builder(context, channelId)
            } else {
                @Suppress("DEPRECATION")
                Notification.Builder(context)
            }
            builder
                .setSmallIcon(R.mipmap.ic_launcher_quicktile_foreground)
                .setContentTitle(title)
                .setContentText(text)
                .setOngoing(ongoing)
                .setOnlyAlertOnce(ongoing)
                .setAutoCancel(!ongoing)
            if (pendingIntent != null) {
                builder.setContentIntent(pendingIntent)
            }
            return builder.build()
        }

        /**
         * Starts the foreground receiver service. Returns `false` if the OS blocked
         * starting a foreground service from the background (e.g. Android 12–15+ restrictions).
         */
        fun start(
            context: Context,
            alias: String? = null,
            port: Int? = null,
            maxFileSizeBytes: Long? = null,
            minFreeSpaceBytes: Long? = null,
            destinationUri: String? = null,
        ): Boolean {
            val appCtx = context.applicationContext
            val intent = Intent(appCtx, BeamTvReceiverService::class.java).apply {
                action = ACTION_START
                alias?.let { putExtra(EXTRA_ALIAS, it) }
                port?.let { putExtra(EXTRA_PORT, it) }
                maxFileSizeBytes?.let { putExtra(EXTRA_MAX_FILE_SIZE_BYTES, it) }
                minFreeSpaceBytes?.let { putExtra(EXTRA_MIN_FREE_SPACE_BYTES, it) }
                destinationUri?.let { putExtra(EXTRA_DESTINATION_URI, it) }
            }
            return try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    appCtx.startForegroundService(intent)
                } else {
                    appCtx.startService(intent)
                }
                true
            } catch (e: Exception) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && e is ForegroundServiceStartNotAllowedException) {
                    Log.w(TAG, "ForegroundServiceStartNotAllowedException starting BEAM receiver", e)
                } else {
                    Log.e(TAG, "Failed to start BeamTvReceiverService", e)
                }
                false
            }
        }

        fun stop(context: Context) {
            val appCtx = context.applicationContext
            activeInstance?.let {
                val intent = Intent(appCtx, BeamTvReceiverService::class.java).apply {
                    action = ACTION_STOP
                }
                runCatching { appCtx.startService(intent) }
                return
            }
            runCatching { appCtx.stopService(Intent(appCtx, BeamTvReceiverService::class.java)) }
        }

        fun isRunning(): Boolean = activeInstance?.nativeHandle?.let { it != 0L } == true

        fun enablePairing(ttlSeconds: Int): String? = activeInstance?.enablePairingSession(ttlSeconds)

        fun disablePairing() {
            activeInstance?.disablePairingSession()
        }

        fun getPairedPeersJson(): String = activeInstance?.getPairedPeers() ?: "[]"

        fun revokePeer(fingerprint: String): Boolean = activeInstance?.revokePairedPeer(fingerprint) ?: false

        fun cancelSession(sessionId: String) {
            activeInstance?.cancelActiveSession(sessionId)
        }
    }
}
