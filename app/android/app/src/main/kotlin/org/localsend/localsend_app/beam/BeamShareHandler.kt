package org.localsend.localsend_app.beam

import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.app.Person
import androidx.core.content.IntentCompat
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import org.localsend.localsend_app.MainActivity
import org.localsend.localsend_app.R
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone

data class BeamSharedFile(
    val name: String,
    val size: Long,
    val uri: String,
    val lastModified: String?,
) {
    fun toMap(): Map<String, Any?> = mapOf(
        "name" to name,
        "size" to size,
        "uri" to uri,
        "lastModified" to lastModified,
    )
}

data class BeamSharePayload(
    val shortcutId: String?,
    val text: String?,
    val files: List<BeamSharedFile>,
) {
    val isEmpty: Boolean
        get() = text.isNullOrBlank() && files.isEmpty()

    fun toMap(): Map<String, Any?> = mapOf(
        "shortcutId" to shortcutId,
        "text" to text,
        "files" to files.map { it.toMap() },
    )
}

/**
 * Parses Android share intents (ACTION_SEND / ACTION_SEND_MULTIPLE) into metadata-only
 * payloads without copying content:// URIs into temporary storage, buffers intents until
 * Dart is ready, and publishes dynamic Direct Share shortcuts for paired TVs.
 */
class BeamShareHandler {
    private var ready = false
    private var initialPayload: BeamSharePayload? = null
    private val pendingPayloads = mutableListOf<BeamSharePayload>()

    fun isShareIntent(intent: Intent?): Boolean {
        val action = intent?.action ?: return false
        return action == Intent.ACTION_SEND || action == Intent.ACTION_SEND_MULTIPLE
    }

    /**
     * Captures a cold-start share intent from MainActivity.onCreate without consuming it
     * until Dart calls getInitialSharePayload().
     */
    fun captureInitialIntent(context: Context, intent: Intent?) {
        if (!isShareIntent(intent)) return
        val payload = parseShareIntent(context, intent!!) ?: return
        initialPayload = payload
    }

    /**
     * Returns and clears the cold-start share payload (one-shot).
     */
    fun getInitialSharePayload(): Map<String, Any?>? {
        val payload = initialPayload ?: return null
        initialPayload = null
        return payload.toMap()
    }

    /**
     * Handles an incoming share intent delivered via MainActivity.onNewIntent.
     * Buffers the payload if Dart has not called markReady() yet; otherwise returns it
     * immediately so the caller can forward it over the MethodChannel.
     */
    fun onNewIntent(context: Context, intent: Intent): BeamSharePayload? {
        if (!isShareIntent(intent)) return null
        val payload = parseShareIntent(context, intent) ?: return null
        if (!ready) {
            pendingPayloads.add(payload)
            return null
        }
        return payload
    }

    fun markReady() {
        ready = true
    }

    fun consumePendingPayloads(): List<Map<String, Any?>> {
        if (pendingPayloads.isEmpty()) return emptyList()
        val drained = pendingPayloads.map { it.toMap() }
        pendingPayloads.clear()
        return drained
    }

    /**
     * Replaces/updates dynamic Direct Share shortcuts for paired TVs.
     * Each entry expects {"id": String, "alias": String}.
     */
    fun syncDirectShareShortcuts(context: Context, targets: List<Map<String, Any?>>) {
        try {
            val maxCount = ShortcutManagerCompat.getMaxShortcutCountPerActivity(context).coerceAtMost(MAX_SHORTCUTS)
            if (maxCount <= 0) return

            val desiredIds = LinkedHashSet<String>()
            val shortcuts = ArrayList<ShortcutInfoCompat>(targets.size.coerceAtMost(maxCount))

            for (target in targets) {
                if (shortcuts.size >= maxCount) break
                val id = (target["id"] as? String)?.trim().orEmpty()
                val alias = (target["alias"] as? String)?.trim().orEmpty()
                if (id.isEmpty() || alias.isEmpty() || !desiredIds.add(id)) continue

                val person = Person.Builder()
                    .setName(alias)
                    .setKey(id)
                    .build()

                val launchIntent = Intent(context, MainActivity::class.java).apply {
                    action = Intent.ACTION_SEND
                }

                val shortcut = ShortcutInfoCompat.Builder(context, id)
                    .setShortLabel(alias)
                    .setLongLabel("BEAM -> $alias")
                    .setIcon(IconCompat.createWithResource(context, R.mipmap.ic_launcher))
                    .setPerson(person)
                    .setCategories(setOf(SHARE_TARGET_CATEGORY))
                    .setRank(shortcuts.size)
                    .setLongLived(true)
                    .setIntent(launchIntent)
                    .build()

                shortcuts.add(shortcut)
            }

            val existingIds = ShortcutManagerCompat.getDynamicShortcuts(context).map { it.id }
            val staleIds = existingIds.filter { it !in desiredIds }
            if (staleIds.isNotEmpty()) {
                ShortcutManagerCompat.removeDynamicShortcuts(context, staleIds)
            }

            for (shortcut in shortcuts) {
                ShortcutManagerCompat.pushDynamicShortcut(context, shortcut)
            }
        } catch (e: Exception) {
            Log.w(TAG, "Failed to sync direct share shortcuts", e)
        }
    }

    private fun parseShareIntent(context: Context, intent: Intent): BeamSharePayload? {
        val shortcutId = intent.getStringExtra(ShortcutManagerCompat.EXTRA_SHORTCUT_ID)
            ?.trim()
            ?.takeIf { it.isNotEmpty() }

        val uris = collectSharedUris(intent)
        val files = uris.mapNotNull { resolveSharedUri(context, it) }

        var text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
        if (text.isNullOrBlank() && files.isEmpty()) {
            val clipData = intent.clipData
            if (clipData != null && clipData.itemCount > 0) {
                text = clipData.getItemAt(0).text?.toString()
            }
        }

        val payload = BeamSharePayload(
            shortcutId = shortcutId,
            text = text?.takeIf { it.isNotBlank() },
            files = files,
        )
        return if (payload.isEmpty) null else payload
    }

    private fun collectSharedUris(intent: Intent): List<Uri> {
        val uris = LinkedHashSet<Uri>()

        when (intent.action) {
            Intent.ACTION_SEND -> {
                IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)?.let {
                    uris.add(it)
                }
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)?.let {
                    uris.addAll(it)
                }
            }
        }

        val clipData = intent.clipData
        if (clipData != null) {
            for (i in 0 until clipData.itemCount) {
                clipData.getItemAt(i).uri?.let { uris.add(it) }
            }
        }

        return uris.toList()
    }

    private fun resolveSharedUri(context: Context, uri: Uri): BeamSharedFile? {
        return when (uri.scheme?.lowercase(Locale.ROOT)) {
            ContentResolver.SCHEME_CONTENT -> resolveContentUri(context, uri)
            ContentResolver.SCHEME_FILE -> resolveFileUri(context, uri)
            else -> {
                Log.w(TAG, "Ignoring unsupported URI scheme: ${uri.scheme}")
                null
            }
        }
    }

    private fun resolveContentUri(context: Context, uri: Uri): BeamSharedFile? {
        val resolver = context.contentResolver
        var displayName: String? = null
        var size: Long? = null

        // Do NOT call takePersistableUriPermission(): ACTION_SEND grants temporary read access
        // tied to the Activity/Intent, so persistable permission calls throw SecurityException.
        try {
            resolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIdx >= 0 && !cursor.isNull(nameIdx)) {
                        displayName = cursor.getString(nameIdx)
                    }
                    val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                        val reportedSize = cursor.getLong(sizeIdx)
                        if (reportedSize >= 0L) {
                            size = reportedSize
                        }
                    }
                }
            }
        } catch (e: SecurityException) {
            Log.w(TAG, "Permission denied querying shared content URI: $uri", e)
            return null
        } catch (e: Exception) {
            Log.w(TAG, "Failed to query OpenableColumns for $uri", e)
        }

        if (size == null) {
            size = resolveContentSizeFallback(resolver, uri)
        }

        val lastModified = queryLastModified(context, resolver, uri)
        val safeName = sanitizeDisplayName(displayName) ?: fallbackFileName(resolver, uri)

        return BeamSharedFile(
            name = safeName,
            size = size ?: 0L,
            uri = uri.toString(),
            lastModified = lastModified,
        )
    }

    private fun resolveContentSizeFallback(resolver: ContentResolver, uri: Uri): Long? {
        try {
            resolver.openAssetFileDescriptor(uri, "r")?.use { afd ->
                if (afd.length >= 0L) {
                    return afd.length
                }
                val statSize = afd.parcelFileDescriptor.statSize
                if (statSize >= 0L) {
                    return statSize
                }
            }
        } catch (e: SecurityException) {
            Log.w(TAG, "Permission denied opening AFD for size fallback: $uri", e)
        } catch (e: Exception) {
            Log.w(TAG, "AFD size fallback failed for $uri", e)
        }
        return null
    }

    private fun queryLastModified(context: Context, resolver: ContentResolver, uri: Uri): String? {
        if (!DocumentsContract.isDocumentUri(context, uri)) {
            return null
        }
        return try {
            resolver.query(
                uri,
                arrayOf(DocumentsContract.Document.COLUMN_LAST_MODIFIED),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst() && !cursor.isNull(0)) {
                    val millis = cursor.getLong(0)
                    if (millis > 0L) millis.toUtcRfc3339() else null
                } else {
                    null
                }
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun resolveFileUri(context: Context, uri: Uri): BeamSharedFile? {
        val rawPath = uri.path
        if (rawPath.isNullOrBlank()) return null

        // Reject explicit traversal segments before canonicalizing.
        if (rawPath.split('/', '\\').any { it == ".." }) {
            Log.w(TAG, "Rejected file URI containing path traversal: $uri")
            return null
        }

        return try {
            val canonicalFile = File(rawPath).canonicalFile
            val appDataDir = getAppDataDir(context)?.canonicalFile
            if (appDataDir != null && isInsideDirectory(canonicalFile, appDataDir)) {
                Log.w(TAG, "Rejected file URI inside app private data directory")
                return null
            }

            if (!canonicalFile.isFile || !canonicalFile.canRead()) {
                Log.w(TAG, "Rejected non-readable or non-regular file URI: $uri")
                return null
            }

            val modifiedMillis = canonicalFile.lastModified()
            BeamSharedFile(
                name = canonicalFile.name.ifBlank { "shared_file" },
                size = canonicalFile.length().coerceAtLeast(0L),
                uri = canonicalFile.absolutePath,
                lastModified = if (modifiedMillis > 0L) modifiedMillis.toUtcRfc3339() else null,
            )
        } catch (e: SecurityException) {
            Log.w(TAG, "Security error resolving file URI: $uri", e)
            null
        } catch (e: Exception) {
            Log.w(TAG, "Failed resolving file URI: $uri", e)
            null
        }
    }

    private fun getAppDataDir(context: Context): File? {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            return context.dataDir
        }
        val dir = context.applicationInfo.dataDir
        return if (dir.isNullOrBlank()) null else File(dir)
    }

    private fun isInsideDirectory(target: File, dir: File): Boolean {
        val targetPath = target.path
        val dirPath = dir.path.trimEnd(File.separatorChar)
        return targetPath == dirPath || targetPath.startsWith("$dirPath${File.separatorChar}")
    }

    private fun sanitizeDisplayName(name: String?): String? {
        if (name.isNullOrBlank()) return null
        val baseName = name.substringAfterLast('/').substringAfterLast('\\').trim()
        if (baseName.isEmpty() || baseName == "." || baseName == "..") return null
        return baseName
    }

    private fun fallbackFileName(resolver: ContentResolver, uri: Uri): String {
        val segment = sanitizeDisplayName(uri.lastPathSegment)
        val ext = resolver.getType(uri)?.let { MimeTypeMap.getSingleton().getExtensionFromMimeType(it) }
        if (segment != null) {
            return if (ext != null && !segment.contains('.')) "$segment.$ext" else segment
        }
        return if (ext != null) "shared_file.$ext" else "shared_file"
    }

    private fun Long.toUtcRfc3339(): String {
        val format = SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss.SSS'Z'", Locale.US)
        format.timeZone = TimeZone.getTimeZone("UTC")
        return format.format(Date(this))
    }

    companion object {
        private const val TAG = "BeamShareHandler"
        private const val MAX_SHORTCUTS = 4
        const val SHARE_TARGET_CATEGORY = "org.localsend.localsend_app.beam.SHARE_TARGET"
    }
}
