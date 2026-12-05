package org.localsend.localsend_app.beam

import android.Manifest
import android.content.ContentValues
import android.content.Context
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.util.Log
import androidx.annotation.RequiresApi
import androidx.core.content.ContextCompat
import java.io.File
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

/**
 * Validation result for the configured BEAM save destination.
 */
data class BeamDestinationStatus(
    val valid: Boolean,
    val code: String,
    val message: String? = null,
)

/**
 * Resolves and finalizes writable save targets using either a user-selected SAF `content://`
 * tree URI (with persisted read/write permissions) or the default `Download/BEAM/` target.
 */
class BeamStorageResolver(
    context: Context,
    private val minFreeSpaceHeadroomBytes: Long = DEFAULT_SAFETY_HEADROOM_BYTES,
) {
    private val appContext = context.applicationContext
    private val pendingTargets = ConcurrentHashMap<String, PendingTarget>()

    @Volatile
    var destinationUri: String? = null

    @Volatile
    var lastError: String? = null
        private set

    private sealed class PendingTarget(val sessionId: String) {
        class MediaStoreTarget(
            sessionId: String,
            val uri: Uri,
        ) : PendingTarget(sessionId)

        class SafTarget(
            sessionId: String,
            val uri: Uri,
        ) : PendingTarget(sessionId)

        class LegacyFileTarget(
            sessionId: String,
            val partFile: File,
            val beamDir: File,
            val sanitizedName: String,
            val mimeType: String,
        ) : PendingTarget(sessionId)
    }

    /**
     * Validates [candidateUri] (or default `Download/BEAM/` when null/blank) without
     * falling back to an arbitrary directory.
     */
    fun validateDestination(candidateUri: String? = destinationUri): BeamDestinationStatus {
        val trimmed = candidateUri?.trim()
        if (trimmed.isNullOrEmpty()) {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                val granted = ContextCompat.checkSelfPermission(
                    appContext,
                    Manifest.permission.WRITE_EXTERNAL_STORAGE,
                ) == PackageManager.PERMISSION_GRANTED
                if (!granted) {
                    return BeamDestinationStatus(
                        valid = false,
                        code = "MISSING_STORAGE_PERMISSION",
                        message = "Storage permission is required on Android 9 and below to save into Download/BEAM. Please grant storage permission or choose a folder.",
                    )
                }
            }
            return BeamDestinationStatus(valid = true, code = "VALID_DEFAULT")
        }

        if (!trimmed.startsWith("content://")) {
            return BeamDestinationStatus(
                valid = false,
                code = "UNSUPPORTED_DESTINATION",
                message = "Unsupported destination '$trimmed'. Please reselect a destination folder.",
            )
        }

        val treeUri = runCatching { Uri.parse(trimmed) }.getOrNull()
            ?: return BeamDestinationStatus(
                valid = false,
                code = "INVALID_URI",
                message = "Invalid destination URI. Please reselect a destination folder.",
            )

        val resolver = appContext.contentResolver
        val hasPersistedGrant = resolver.persistedUriPermissions.any { perm ->
            perm.uri == treeUri && perm.isReadPermission && perm.isWritePermission
        }
        if (!hasPersistedGrant) {
            return BeamDestinationStatus(
                valid = false,
                code = "PERMISSION_REVOKED",
                message = "Folder permission was revoked or expired. Please reselect the destination folder.",
            )
        }

        val accessible = runCatching {
            val docId = DocumentsContract.getTreeDocumentId(treeUri)
            val docUri = DocumentsContract.buildDocumentUriUsingTree(treeUri, docId)
            resolver.query(
                docUri,
                arrayOf(
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                    DocumentsContract.Document.COLUMN_MIME_TYPE,
                ),
                null,
                null,
                null,
            )?.use { cursor ->
                cursor.moveToFirst() &&
                    cursor.getString(1) == DocumentsContract.Document.MIME_TYPE_DIR
            } ?: false
        }.getOrDefault(false)

        if (!accessible) {
            return BeamDestinationStatus(
                valid = false,
                code = "UNREACHABLE_DESTINATION",
                message = "Selected destination folder is no longer accessible. Please reselect a folder.",
            )
        }

        return BeamDestinationStatus(valid = true, code = "VALID_SAF_TREE")
    }

    /**
     * Verifies destination validity and free space (`sizeBytes + headroom`), sanitizes [fileName],
     * and opens an owned writable file descriptor (`>= 0`) for Rust, or returns `-1` on failure.
     */
    fun prepareSaveTarget(
        sessionId: String,
        fileId: String,
        fileName: String,
        mimeType: String,
        sizeBytes: Long,
    ): Int {
        lastError = null
        if (sizeBytes < 0L) {
            val msg = "Rejecting negative file size ($sizeBytes) for $fileName"
            lastError = msg
            Log.w(TAG, msg)
            return -1
        }

        val configured = destinationUri?.trim()
        val validation = validateDestination(configured)
        if (!validation.valid) {
            lastError = validation.message ?: "Destination folder is invalid (${validation.code})"
            Log.w(TAG, "Destination validation failed (${validation.code}): $lastError")
            return -1
        }

        val safeName = sanitizeFileName(fileName)
        val safeMime = mimeType.trim().ifEmpty { DEFAULT_MIME_TYPE }
        val key = targetKey(sessionId, fileId)

        if (!configured.isNullOrEmpty()) {
            return prepareSafTarget(key, sessionId, Uri.parse(configured), safeName, safeMime, sizeBytes)
        }

        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            prepareMediaStoreTarget(key, sessionId, safeName, safeMime, sizeBytes)
        } else {
            prepareLegacyTarget(key, sessionId, safeName, safeMime, sizeBytes)
        }
    }

    /**
     * Commits or discards the pending target created by [prepareSaveTarget].
     */
    fun finalizeSaveTarget(sessionId: String, fileId: String, success: Boolean) {
        val target = pendingTargets.remove(targetKey(sessionId, fileId)) ?: return
        finalizeTarget(target, success)
    }

    /**
     * Discards any unfinalized targets belonging to [sessionId] (e.g. on cancellation).
     */
    fun abortSession(sessionId: String) {
        val iterator = pendingTargets.entries.iterator()
        while (iterator.hasNext()) {
            val entry = iterator.next()
            if (entry.value.sessionId == sessionId) {
                iterator.remove()
                finalizeTarget(entry.value, success = false)
            }
        }
    }

    /**
     * Discards all unfinalized targets on service shutdown.
     */
    fun abortAll() {
        val snapshot = pendingTargets.keys.toList()
        for (key in snapshot) {
            pendingTargets.remove(key)?.let { finalizeTarget(it, success = false) }
        }
    }

    fun hasActiveTargetsForSession(sessionId: String): Boolean =
        pendingTargets.values.any { it.sessionId == sessionId }

    fun hasActiveTargets(): Boolean = pendingTargets.isNotEmpty()

    private fun prepareSafTarget(
        key: String,
        sessionId: String,
        treeUri: Uri,
        safeName: String,
        safeMime: String,
        sizeBytes: Long,
    ): Int {
        val probePath = appContext.getExternalFilesDir(null)?.absolutePath
            ?: appContext.filesDir.absolutePath
        if (!hasEnoughSpace(probePath, sizeBytes)) {
            lastError = "Insufficient storage space for $safeName"
            return -1
        }

        val resolver = appContext.contentResolver
        val parentDocUri = try {
            DocumentsContract.buildDocumentUriUsingTree(
                treeUri,
                DocumentsContract.getTreeDocumentId(treeUri),
            )
        } catch (e: Exception) {
            lastError = "Invalid destination folder URI. Please reselect a folder."
            Log.e(TAG, "Failed to build tree document URI for $treeUri", e)
            return -1
        }

        val docUri = try {
            DocumentsContract.createDocument(resolver, parentDocUri, safeMime, safeName)
        } catch (e: Exception) {
            lastError = "Cannot create file in selected destination folder. Please reselect a folder."
            Log.e(TAG, "DocumentsContract.createDocument failed for $safeName in $treeUri", e)
            null
        } ?: return -1

        return try {
            val pfd = resolver.openFileDescriptor(docUri, "w")
                ?: throw IllegalStateException("Null ParcelFileDescriptor for $docUri")
            val fd = pfd.use { it.detachFd() }
            pendingTargets[key] = PendingTarget.SafTarget(sessionId, docUri)
            fd
        } catch (e: Exception) {
            lastError = "Cannot open writable file in selected destination folder."
            Log.e(TAG, "Failed to open SAF FD for $docUri", e)
            runCatching { DocumentsContract.deleteDocument(resolver, docUri) }
            -1
        }
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun prepareMediaStoreTarget(
        key: String,
        sessionId: String,
        safeName: String,
        safeMime: String,
        sizeBytes: Long,
    ): Int {
        val probePath = appContext.getExternalFilesDir(null)?.absolutePath
            ?: appContext.filesDir.absolutePath
        if (!hasEnoughSpace(probePath, sizeBytes)) {
            lastError = "Insufficient storage space for $safeName"
            return -1
        }

        val resolver = appContext.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, safeName)
            put(MediaStore.Downloads.MIME_TYPE, safeMime)
            put(MediaStore.Downloads.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/$BEAM_SUBDIR")
            put(MediaStore.Downloads.IS_PENDING, 1)
        }

        val uri = try {
            resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        } catch (e: Exception) {
            lastError = "Failed to create Download/BEAM entry for $safeName"
            Log.e(TAG, "Failed to insert MediaStore download for $safeName", e)
            null
        } ?: run {
            if (lastError == null) {
                lastError = "MediaStore rejected Download/BEAM entry for $safeName"
            }
            return -1
        }

        return try {
            val pfd = resolver.openFileDescriptor(uri, "w")
                ?: throw IllegalStateException("Null ParcelFileDescriptor for $uri")
            val fd = pfd.use { it.detachFd() }
            pendingTargets[key] = PendingTarget.MediaStoreTarget(sessionId, uri)
            fd
        } catch (e: Exception) {
            lastError = "Cannot open Download/BEAM file for $safeName"
            Log.e(TAG, "Failed to open MediaStore FD for $uri", e)
            runCatching { resolver.delete(uri, null, null) }
            -1
        }
    }

    @Suppress("DEPRECATION")
    private fun prepareLegacyTarget(
        key: String,
        sessionId: String,
        safeName: String,
        safeMime: String,
        sizeBytes: Long,
    ): Int {
        val downloadsDir = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
        val beamDir = File(downloadsDir, BEAM_SUBDIR)
        if (!beamDir.exists() && !beamDir.mkdirs()) {
            lastError = "Unable to create ${beamDir.absolutePath}. Check storage permission or choose another folder."
            Log.e(TAG, "Unable to create legacy destination directory: ${beamDir.absolutePath}")
            return -1
        }

        if (!hasEnoughSpace(beamDir.absolutePath, sizeBytes)) {
            lastError = "Insufficient storage space for $safeName"
            return -1
        }

        val partFile = File(beamDir, ".beam.part_${UUID.randomUUID()}")
        return try {
            val pfd = ParcelFileDescriptor.open(
                partFile,
                ParcelFileDescriptor.MODE_CREATE or
                    ParcelFileDescriptor.MODE_WRITE_ONLY or
                    ParcelFileDescriptor.MODE_TRUNCATE,
            )
            val fd = pfd.use { it.detachFd() }
            pendingTargets[key] = PendingTarget.LegacyFileTarget(
                sessionId = sessionId,
                partFile = partFile,
                beamDir = beamDir,
                sanitizedName = safeName,
                mimeType = safeMime,
            )
            fd
        } catch (e: Exception) {
            lastError = "Cannot write to ${beamDir.absolutePath}. Check storage permission or choose another folder."
            Log.e(TAG, "Failed to open legacy part file ${partFile.absolutePath}", e)
            runCatching { partFile.delete() }
            -1
        }
    }

    private fun finalizeTarget(target: PendingTarget, success: Boolean) {
        when (target) {
            is PendingTarget.MediaStoreTarget -> {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    val resolver = appContext.contentResolver
                    try {
                        if (success) {
                            val values = ContentValues().apply {
                                put(MediaStore.Downloads.IS_PENDING, 0)
                            }
                            resolver.update(target.uri, values, null, null)
                        } else {
                            resolver.delete(target.uri, null, null)
                        }
                    } catch (e: Exception) {
                        Log.w(TAG, "Failed to finalize MediaStore URI ${target.uri} (success=$success)", e)
                    }
                }
            }

            is PendingTarget.SafTarget -> {
                if (!success) {
                    runCatching {
                        DocumentsContract.deleteDocument(appContext.contentResolver, target.uri)
                    }.onFailure { e ->
                        Log.w(TAG, "Failed to delete incomplete SAF URI ${target.uri}", e)
                    }
                }
            }

            is PendingTarget.LegacyFileTarget -> {
                if (!success) {
                    runCatching { target.partFile.delete() }
                    return
                }

                val finalFile = resolveUniqueFile(target.beamDir, target.sanitizedName)
                if (!target.partFile.renameTo(finalFile)) {
                    Log.e(TAG, "Failed to rename ${target.partFile.name} to ${finalFile.name}")
                    runCatching { target.partFile.delete() }
                    return
                }

                try {
                    MediaScannerConnection.scanFile(
                        appContext,
                        arrayOf(finalFile.absolutePath),
                        arrayOf(target.mimeType),
                        null,
                    )
                } catch (e: Exception) {
                    Log.w(TAG, "MediaScannerConnection failed for ${finalFile.absolutePath}", e)
                }
            }
        }
    }

    private fun hasEnoughSpace(path: String, sizeBytes: Long): Boolean {
        val headroom = minFreeSpaceHeadroomBytes.coerceAtLeast(0L)
        if (sizeBytes > Long.MAX_VALUE - headroom) {
            Log.w(TAG, "File size overflow check failed: $sizeBytes")
            return false
        }
        return try {
            val available = StatFs(path).availableBytes
            val required = sizeBytes + headroom
            if (available < required) {
                Log.w(TAG, "Insufficient storage at $path: available=$available, required=$required")
                false
            } else {
                true
            }
        } catch (e: Exception) {
            Log.e(TAG, "StatFs failed for $path", e)
            false
        }
    }

    companion object {
        private const val TAG = "BeamStorageResolver"
        private const val BEAM_SUBDIR = "BEAM"
        private const val DEFAULT_MIME_TYPE = "application/octet-stream"
        private const val MAX_FILENAME_CHARS = 200
        const val DEFAULT_SAFETY_HEADROOM_BYTES = 64L * 1024L * 1024L

        private fun targetKey(sessionId: String, fileId: String): String = "$sessionId\u0000$fileId"

        internal fun sanitizeFileName(rawName: String): String {
            // Take basename if any separator was sent, then strip traversal and invalid chars.
            val base = rawName
                .replace('\u0000', '_')
                .substringAfterLast('/')
                .substringAfterLast('\\')
                .replace("..", "_")
                .trim()

            val cleaned = buildString(base.length) {
                for (ch in base) {
                    if (ch.code < 0x20 || ch.code == 0x7F || ch in INVALID_FILENAME_CHARS) {
                        append('_')
                    } else {
                        append(ch)
                    }
                }
            }.trimStart('.', ' ').trimEnd(' ')

            val nonEmpty = if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") {
                "beam_file"
            } else {
                cleaned
            }

            if (nonEmpty.length <= MAX_FILENAME_CHARS) {
                return nonEmpty
            }

            val dotIndex = nonEmpty.lastIndexOf('.')
            return if (dotIndex in 1 until nonEmpty.length - 1) {
                val ext = nonEmpty.substring(dotIndex)
                val stemLimit = (MAX_FILENAME_CHARS - ext.length).coerceAtLeast(1)
                nonEmpty.substring(0, stemLimit) + ext
            } else {
                nonEmpty.substring(0, MAX_FILENAME_CHARS)
            }
        }

        internal fun resolveUniqueFile(dir: File, sanitizedName: String): File {
            val initial = File(dir, sanitizedName)
            if (!initial.exists()) {
                return initial
            }

            val dotIndex = sanitizedName.lastIndexOf('.')
            val (stem, ext) = if (dotIndex in 1 until sanitizedName.length - 1) {
                sanitizedName.substring(0, dotIndex) to sanitizedName.substring(dotIndex)
            } else {
                sanitizedName to ""
            }

            var counter = 1
            while (true) {
                val candidate = File(dir, "$stem ($counter)$ext")
                if (!candidate.exists()) {
                    return candidate
                }
                counter++
            }
        }

        private val INVALID_FILENAME_CHARS = setOf('/', '\\', ':', '*', '?', '"', '<', '>', '|')
    }
}
