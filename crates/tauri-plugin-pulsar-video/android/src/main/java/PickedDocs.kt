package dev.pulsar.video

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Process
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.OpenableColumns
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject

/**
 * Files and folders the user picks to send, through the system's document picker (no storage
 * permission). Rust reads them where they are (`docs.rs`): [describe] says what a document is now,
 * [list] describes a folder level, [open] hands over a descriptor.
 *
 * What the picker returns may be read until the app ends. [keep] makes that last over a restart, so
 * an unfinished copy can go on, and gives back what no copy needs any more.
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
        return i.addFlags(
            Intent.FLAG_ACTIVITY_NO_USER_ACTION or
                Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
        )
    }

    /** What the picker returned. */
    fun picked(ctx: Context, data: Intent, folder: Boolean): JSArray {
        val out = JSArray()
        if (folder) {
            val tree = data.data ?: return out
            val root = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
            out.put(picked(ctx, root, true))
            return out
        }
        val clip = data.clipData
        if (clip != null) {
            for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { out.put(picked(ctx, it, false)) }
        } else {
            data.data?.let { out.put(picked(ctx, it, false)) }
        }
        return out
    }

    /** One that says nothing about itself is still offered: the copy will name what is wrong. */
    private fun picked(ctx: Context, uri: Uri, dir: Boolean): JSObject =
        try {
            describe(ctx, uri)
        } catch (_: Exception) {
            doc(uri, lastName(uri), dir, -1L, 0L)
        }

    private fun lastName(uri: Uri) = uri.lastPathSegment?.substringAfterLast('/')?.substringAfterLast(':') ?: ""

    /** What a document is now. Throws when it is gone or may not be read. */
    fun describe(ctx: Context, uri: Uri): JSObject {
        // All columns: a provider may refuse to be asked for one it does not have.
        val c = ctx.contentResolver.query(uri, null, null, null, null)
            ?: throw IllegalStateException("the document could not be read")
        c.use {
            if (!c.moveToFirst()) throw java.io.FileNotFoundException("the document is not there")
            fun long(column: String, unknown: Long): Long {
                val i = c.getColumnIndex(column)
                return if (i < 0 || c.isNull(i)) unknown else c.getLong(i)
            }
            fun text(column: String) = c.getColumnIndex(column).let { if (it < 0) null else c.getString(it) }
            return doc(
                uri, text(OpenableColumns.DISPLAY_NAME)?.ifEmpty { null } ?: lastName(uri),
                text(Document.COLUMN_MIME_TYPE) == Document.MIME_TYPE_DIR,
                long(OpenableColumns.SIZE, -1L), long(Document.COLUMN_LAST_MODIFIED, 0L)
            )
        }
    }

    /**
     * Keep the right to read [uris] over a restart, where the provider allows it, and return those
     * the app may read now. [only]: all other kept rights are given back; the system keeps 128 or 512
     * for an app, and drops the oldest.
     */
    fun keep(ctx: Context, uris: List<String>, only: Boolean): JSArray {
        val resolver = ctx.contentResolver
        val read = Intent.FLAG_GRANT_READ_URI_PERMISSION
        val kept = resolver.persistedUriPermissions.filter { it.isReadPermission }.map { it.uri }.toSet()
        val wanted = uris.map { granted(Uri.parse(it)) }.toSet()
        for (u in wanted - kept) {
            // Not every provider offers it: such a document can be read until the app ends.
            try { resolver.takePersistableUriPermission(u, read) } catch (_: SecurityException) {}
        }
        if (only) {
            for (u in kept - wanted) {
                try { resolver.releasePersistableUriPermission(u, read) } catch (_: SecurityException) {}
            }
        }
        val out = JSArray()
        for (u in uris) {
            val r = ctx.checkUriPermission(Uri.parse(u), Process.myPid(), Process.myUid(), read)
            if (r == PackageManager.PERMISSION_GRANTED) out.put(u)
        }
        return out
    }

    /** The address a right was given for: of a folder that is its tree, not the document in it. */
    private fun granted(uri: Uri): Uri {
        val p = uri.pathSegments
        return if (p.size >= 2 && p[0] == "tree") DocumentsContract.buildTreeDocumentUri(uri.authority, p[1]) else uri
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
