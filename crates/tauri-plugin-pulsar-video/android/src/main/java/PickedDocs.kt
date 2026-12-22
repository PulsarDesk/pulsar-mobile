package dev.pulsar.video

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.OpenableColumns
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject

/**
 * Files and folders the user picks to send, through the system's document picker (no storage
 * permission). Rust reads them: [list] describes a folder level, [open] hands over a descriptor.
 */
object PickedDocs {
    fun pickIntent(folder: Boolean): Intent {
        val i = if (folder) {
            Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
        } else {
            Intent(Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("*/*")
                .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }
        // The user is not leaving the session: no picture-in-picture.
        return i.addFlags(Intent.FLAG_ACTIVITY_NO_USER_ACTION)
    }

    /** What the picker returned. */
    fun picked(ctx: Context, data: Intent, folder: Boolean): JSArray {
        val out = JSArray()
        if (folder) {
            val tree = data.data ?: return out
            val root = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
            out.put(describe(ctx, root, true))
            return out
        }
        val clip = data.clipData
        if (clip != null) {
            for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { out.put(describe(ctx, it, false)) }
        } else {
            data.data?.let { out.put(describe(ctx, it, false)) }
        }
        return out
    }

    private fun describe(ctx: Context, uri: Uri, dir: Boolean): JSObject {
        var name = ""
        var size = -1L
        var time = 0L
        try {
            // All columns: a provider may refuse to be asked for one it does not have.
            ctx.contentResolver.query(uri, null, null, null, null)?.use { c ->
                if (c.moveToFirst()) {
                    val n = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    val s = c.getColumnIndex(OpenableColumns.SIZE)
                    val t = c.getColumnIndex(Document.COLUMN_LAST_MODIFIED)
                    if (n >= 0) name = c.getString(n) ?: ""
                    if (s >= 0 && !c.isNull(s)) size = c.getLong(s)
                    if (t >= 0 && !c.isNull(t)) time = c.getLong(t)
                }
            }
        } catch (_: Exception) {}
        if (name.isEmpty()) name = uri.lastPathSegment?.substringAfterLast('/')?.substringAfterLast(':') ?: ""
        return doc(uri, name, dir, size, time)
    }

    /** The entries of a folder below a picked one. Throws when it cannot be read. */
    fun list(ctx: Context, folder: Uri): JSArray {
        val out = JSArray()
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(folder, DocumentsContract.getDocumentId(folder))
        val columns = arrayOf(
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED
        )
        val c = ctx.contentResolver.query(children, columns, null, null, null)
            ?: throw IllegalStateException("the folder could not be read")
        c.use {
            while (c.moveToNext()) {
                val uri = DocumentsContract.buildDocumentUriUsingTree(folder, c.getString(0))
                out.put(
                    doc(
                        uri, c.getString(1) ?: "", c.getString(2) == Document.MIME_TYPE_DIR,
                        if (c.isNull(3)) -1L else c.getLong(3), if (c.isNull(4)) 0L else c.getLong(4)
                    )
                )
            }
        }
        return out
    }

    /** A descriptor that now belongs to the caller. */
    fun open(ctx: Context, uri: Uri): Int =
        ctx.contentResolver.openFileDescriptor(uri, "r")?.detachFd()
            ?: throw IllegalStateException("the file could not be opened")

    private fun doc(uri: Uri, name: String, dir: Boolean, size: Long, time: Long) = JSObject().apply {
        put("uri", uri.toString())
        put("name", name)
        put("dir", dir)
        put("size", size)
        put("modified", time)
    }
}
