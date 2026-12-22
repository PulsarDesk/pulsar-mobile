package dev.pulsar.video

import android.Manifest
import android.app.Activity
import android.app.DownloadManager
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ClipData
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.annotation.RequiresApi
import androidx.core.app.ActivityCompat
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import java.io.File
import java.util.concurrent.atomic.AtomicInteger

/**
 * Files and folders received from a peer (pulsar-core's transfer engine writes them).
 *
 * They go straight into the public Downloads/Pulsar Received folder when plain file access works
 * there: always on Android 11+ (an app may create files in Download by path), before that with
 * WRITE_EXTERNAL_STORAGE (and requestLegacyExternalStorage on Android 10). So a large copy needs
 * its space once. Rust tries the folder out (`copies.rs`); where it cannot write, it uses the
 * app's external files dir, and [finish] moves a single file from there to Downloads through
 * MediaStore on Android 10+.
 *
 * Other apps read them through the plugin's FileProvider (res/xml/pulsar_updates.xml).
 */
object ReceivedFiles {
    private const val TAG = "PulsarFiles"
    private const val SUBDIR = "Pulsar Received"
    private const val CHANNEL = "pulsar-files"
    private const val STORAGE_DOCS = "com.android.externalstorage.documents"
    private const val WRITE_PERM_CODE = 0x5746 // 'WF'
    /** Notification ids for received files: 100, 101, ... (distinct from 2, 7 and 8). */
    private val nextNotifId = AtomicInteger(100)

    class Result(val uri: Uri, val location: String, val mime: String)

    fun mimeOf(name: String): String {
        val ext = name.substringAfterLast('.', "").lowercase()
        if (ext.isEmpty()) return "application/octet-stream"
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "application/octet-stream"
    }

    /** Where received files go: the public folder, and the app's own for when that is closed. */
    @Suppress("DEPRECATION")
    fun publicDir(): File =
        File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), SUBDIR)

    fun ownDir(ctx: Context): File? =
        ctx.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)?.let { File(it, SUBDIR) }

    /** Before Android 11 the public folder needs a permission: ask, it counts from the next copy on. */
    fun askForPublicDir(activity: Activity) {
        if (Build.VERSION.SDK_INT > Build.VERSION_CODES.Q) return
        val perm = Manifest.permission.WRITE_EXTERNAL_STORAGE
        if (ContextCompat.checkSelfPermission(activity, perm) == PackageManager.PERMISSION_GRANTED) return
        activity.runOnUiThread {
            try { ActivityCompat.requestPermissions(activity, arrayOf(perm), WRITE_PERM_CODE) } catch (_: Exception) {}
        }
    }

    /**
     * What one copy brought is complete: how to show, open and share it. Of several files and folders
     * that is the folder they are in. Blocking.
     */
    fun finish(ctx: Context, all: List<File>): Result {
        val done = all.map { finish(ctx, it) }
        if (done.size == 1) return done[0]
        val into = done.first().location.substringBeforeLast('/')
        val dir = if (into.startsWith("/")) File(into) else publicDir()
        return Result(folderUri(dir), into, DocumentsContract.Document.MIME_TYPE_DIR)
    }

    private fun folderUri(dir: File): Uri {
        @Suppress("DEPRECATION")
        val root = Environment.getExternalStorageDirectory().path + "/"
        if (!dir.path.startsWith(root)) return Uri.EMPTY
        return DocumentsContract.buildDocumentUri(STORAGE_DOCS, "primary:" + dir.path.removePrefix(root))
    }

    private fun finish(ctx: Context, src: File): Result {
        val public = src.path.startsWith(publicDir().path + "/")
        val shown = if (public) {
            Environment.DIRECTORY_DOWNLOADS + "/" + SUBDIR + "/" + src.name
        } else {
            src.path
        }
        if (src.isDirectory) return Result(folderUri(src), shown, DocumentsContract.Document.MIME_TYPE_DIR)
        val mime = mimeOf(src.name)
        if (!public && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            return publishMediaStore(ctx, src, src.name, mime).also { src.delete() }
        }
        try { MediaScannerConnection.scanFile(ctx, arrayOf(src.path), arrayOf(mime), null) } catch (_: Exception) {}
        return Result(FileProvider.getUriForFile(ctx, ctx.packageName + ".updates", src), shown, mime)
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun publishMediaStore(ctx: Context, src: File, name: String, mime: String): Result {
        val resolver = ctx.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, name)
            put(MediaStore.Downloads.MIME_TYPE, mime)
            put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/" + SUBDIR)
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw IllegalStateException("MediaStore insert returned null")
        try {
            resolver.openOutputStream(uri)?.use { out ->
                src.inputStream().use { it.copyTo(out, 1 shl 16) }
            } ?: throw IllegalStateException("MediaStore output stream is null")
            val done = ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }
            resolver.update(uri, done, null, null)
        } catch (e: Exception) {
            try { resolver.delete(uri, null, null) } catch (_: Exception) {}
            throw e
        }
        // MediaStore renames on a clash ("photo (1).png"): show the name it really got.
        var finalName = name
        try {
            resolver.query(uri, arrayOf(MediaStore.Downloads.DISPLAY_NAME), null, null, null)?.use { c ->
                if (c.moveToFirst()) c.getString(0)?.let { finalName = it }
            }
        } catch (_: Exception) {}
        return Result(uri, Environment.DIRECTORY_DOWNLOADS + "/" + SUBDIR + "/" + finalName, mime)
    }

    private fun isFolder(mime: String) = mime == DocumentsContract.Document.MIME_TYPE_DIR

    private fun viewIntent(uri: Uri, mime: String): Intent =
        Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, mime)
            // A folder's URI belongs to the system's file app: there is nothing we could grant.
            if (!isFolder(mime)) addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }

    private fun shareIntent(uri: Uri, mime: String): Intent {
        val send = Intent(Intent.ACTION_SEND).apply {
            type = mime
            putExtra(Intent.EXTRA_STREAM, uri)
            clipData = ClipData.newRawUri("", uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        // createChooser carries the ClipData + read grant over to the chooser intent.
        return Intent.createChooser(send, null).apply { addFlags(Intent.FLAG_ACTIVITY_NEW_TASK) }
    }

    /** Open [uri] in another app. Throws ActivityNotFoundException when none handles it. */
    fun open(ctx: Context, uri: Uri, mime: String) {
        if (isFolder(mime)) {
            try {
                ctx.startActivity(viewIntent(uri, mime))
            } catch (_: Exception) {
                // No file app takes a folder: the Downloads list is the closest.
                ctx.startActivity(
                    Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                )
            }
            return
        }
        ctx.startActivity(viewIntent(uri, mime.ifEmpty { ctx.contentResolver.getType(uri) ?: "*/*" }))
    }

    fun share(ctx: Context, uri: Uri, mime: String) {
        ctx.startActivity(shareIntent(uri, mime.ifEmpty { ctx.contentResolver.getType(uri) ?: "*/*" }))
    }

    /** "File received" notification: tap or Open opens it, Share opens the share sheet. */
    fun notifyReceived(ctx: Context, r: Result, name: String) {
        try {
            val nm = ctx.getSystemService(NotificationManager::class.java) ?: return
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                nm.createNotificationChannel(
                    NotificationChannel(CHANNEL, NotifI18n.t(ctx, "chanFiles"), NotificationManager.IMPORTANCE_DEFAULT)
                )
            }
            val id = nextNotifId.getAndIncrement()
            val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
            val openPi = PendingIntent.getActivity(ctx, id * 2, viewIntent(r.uri, r.mime), flags)
            val sharePi = PendingIntent.getActivity(ctx, id * 2 + 1, shareIntent(r.uri, r.mime), flags)
            val n = NotificationCompat.Builder(ctx, CHANNEL)
                .setSmallIcon(ctx.applicationInfo.icon)
                .setContentTitle(NotifI18n.t(ctx, if (isFolder(r.mime)) "folderRecvTitle" else "fileRecvTitle"))
                .setContentText(name)
                .setSubText(r.location.substringBeforeLast('/'))
                .setAutoCancel(true)
                .setContentIntent(openPi)
                .addAction(0, NotifI18n.t(ctx, "fileOpen"), openPi)
                .apply { if (!isFolder(r.mime)) addAction(0, NotifI18n.t(ctx, "fileShare"), sharePi) }
                .build()
            nm.notify(id, n)
        } catch (e: Exception) {
            Log.w(TAG, "file notification failed: ${e.message}")
        }
    }
}
