package org.localsend.localsend_app.beam

/**
 * Callback interface invoked from the Rust `beam_core` JNI runtime for file target
 * lifecycle, transfer progress, pairing completion, and runtime errors.
 *
 * Implementations may be called from Rust Tokio worker threads.
 */
interface BeamReceiverCallback {
    /**
     * Prepares a writable file target for an incoming file and returns a detached POSIX file
     * descriptor (`>= 0`) owned by Rust, or `-1` if the transfer should be rejected.
     */
    fun onPrepareSaveTarget(
        sessionId: String,
        fileId: String,
        fileName: String,
        mimeType: String,
        sizeBytes: Long,
        senderAlias: String,
        senderFingerprint: String,
    ): Int

    /**
     * Finalizes a previously prepared target after Rust finishes writing and closes its FD.
     */
    fun onFinalizeSaveTarget(sessionId: String, fileId: String, success: Boolean)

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
}

/**
 * JNI bridge to the headless Rust `beam_core` receiver runtime.
 */
object BeamNativeBridge {
    init {
        System.loadLibrary("beam_core")
    }

    @JvmStatic
    external fun nativeStartReceiver(
        configDir: String,
        deviceAlias: String,
        port: Int,
        maxFileSizeBytes: Long,
        minFreeSpaceBytes: Long,
        callback: BeamReceiverCallback,
    ): Long

    @JvmStatic
    external fun nativeStopReceiver(handle: Long)

    @JvmStatic
    external fun nativeEnablePairing(handle: Long, ttlSeconds: Int): String?

    @JvmStatic
    external fun nativeDisablePairing(handle: Long)

    @JvmStatic
    external fun nativeRevokePeer(handle: Long, fingerprint: String): Boolean

    @JvmStatic
    external fun nativeGetPairedPeersJson(handle: Long): String

    @JvmStatic
    external fun nativeAnnounceNetworkChange(handle: Long)

    @JvmStatic
    external fun nativeCancelSession(handle: Long, sessionId: String)

    @JvmStatic
    external fun nativePairWithTv(
        privateKeyPem: String,
        certificatePem: String,
        ip: String,
        port: Int,
        code: String,
        expectedFingerprint: String?,
        alias: String,
    ): String
}
