package com.dangeredwolf.starport.transfers

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import android.webkit.MimeTypeMap
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.nameOf
import java.io.File
import java.io.FileNotFoundException
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

/**
 * A folder for files that are on their way from or to a server. The core works with files, while Android's
 * apps hand each other streams.
 */
class Staging(
    context: Context,
    /** What is in the cache goes when the app is started again, or when Android needs the space. */
    root: File = root(context),
) {
    private val resolver: ContentResolver = context.contentResolver
    val folder = File(root, UUID.randomUUID().toString()).apply { mkdirs() }

    fun remove() {
        folder.deleteRecursively()
    }

    /** Every file gets a folder of its own, as names may repeat. */
    fun place(name: String): File = File(File(folder, UUID.randomUUID().toString()).apply { mkdirs() }, tidy(name))

    /**
     * Copies something that another app offers, which may first have to come out of a cloud. Only what is offered
     * by an app is taken: a path would be opened as Starport, and so could lead to its own private files.
     */
    suspend fun take(uri: Uri): File = withContext(Dispatchers.IO) {
        if (uri.scheme != ContentResolver.SCHEME_CONTENT) {
            throw FileNotFoundException(localized(R.string.cannot_be_read, uri.lastPathSegment ?: localized(R.string.file)))
        }
        val target = place(name(uri))
        copy(uri, target)
        target
    }

    suspend fun take(text: String, name: String): File = withContext(Dispatchers.IO) {
        place(name).apply { writeText(text) }
    }

    /** Copies a folder that the user picked, and everything in it. */
    suspend fun takeTree(tree: Uri): File = withContext(Dispatchers.IO) {
        val id = DocumentsContract.getTreeDocumentId(tree)
        val target = place(name(DocumentsContract.buildDocumentUriUsingTree(tree, id)))
        takeFolder(tree, id, target)
        target
    }

    private suspend fun takeFolder(tree: Uri, id: String, target: File) {
        target.mkdirs()
        val children = mutableListOf<Triple<String, String, String>>()
        fun unreadable(): Nothing = throw FileNotFoundException(localized(R.string.cannot_be_read, target.name))
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
        val columns = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE,
        )
        // Providers may return a partial snapshot while fetching the rest. Read a fresh
        // cursor each time and stage only the final snapshot, never a union of the two.
        var retries = 60
        while (true) {
            currentCoroutineContext().ensureActive()
            val complete = resolver.query(uri, columns, null, null, null)?.use { cursor ->
                if (cursor.extras.containsKey(DocumentsContract.EXTRA_ERROR)) unreadable()
                if (cursor.extras.getBoolean(DocumentsContract.EXTRA_LOADING)) return@use false
                while (cursor.moveToNext()) children += Triple(cursor.getString(0), cursor.getString(1), cursor.getString(2))
                true
            } ?: unreadable()
            if (complete) break
            if (retries-- == 0) unreadable()
            delay(500)
        }
        for ((child, name, type) in children) {
            currentCoroutineContext().ensureActive()
            val file = free(target, tidy(name), type == DocumentsContract.Document.MIME_TYPE_DIR)
            if (type == DocumentsContract.Document.MIME_TYPE_DIR) takeFolder(tree, child, file)
            else copy(DocumentsContract.buildDocumentUriUsingTree(tree, child), file)
        }
    }

    private suspend fun copy(from: Uri, to: File) {
        val input = resolver.openInputStream(from) ?: throw FileNotFoundException(localized(R.string.cannot_be_read, to.name))
        input.use {
            to.outputStream().use { output ->
                val buffer = ByteArray(1 shl 18)
                while (true) {
                    currentCoroutineContext().ensureActive()
                    val count = it.read(buffer)
                    if (count < 0) break
                    output.write(buffer, 0, count)
                }
            }
        }
    }

    private fun name(uri: Uri): String {
        val known = if (uri.scheme == ContentResolver.SCHEME_CONTENT) resolver.nameOf(uri) else null
        val name = known?.ifBlank { null } ?: uri.lastPathSegment?.substringAfterLast('/')?.ifBlank { null }
            ?: localized(R.string.file)
        if ('.' in name || DocumentsContract.isTreeUri(uri)) return name
        // Pictures that never were a file may come without an ending. Real files are meant to be like that.
        val type = resolver.getType(uri).orEmpty()
        if (!type.startsWith("image/") && !type.startsWith("video/")) return name
        return MimeTypeMap.getSingleton().getExtensionFromMimeType(type)?.let { "$name.$it" } ?: name
    }

    companion object {
        /** Can be told apart from what others put into the cache. */
        private fun root(context: Context) = File(context.cacheDir, "staging")

        /** What was left when the app was last ended. Call before making any. */
        fun removeLeftovers(context: Context): File? {
            val old = File(context.cacheDir, "leftovers-${UUID.randomUUID()}")
            return old.takeIf { root(context).renameTo(it) }
        }

        /**
         * A place in `folder` that is not taken yet, as other apps may have several files of the same name,
         * and tidying them up can make them the same as well.
         */
        fun free(folder: File, name: String, isFolder: Boolean): File {
            // Like the core does it. Names that start with a dot do not have an ending.
            val dot = if (isFolder) -1 else name.lastIndexOf('.')
            val (stem, ending) = if (dot > 0) name.take(dot) to name.drop(dot) else name to ""
            return generateSequence(1) { it + 1 }
                .map { File(folder, if (it == 1) name else "$stem $it$ending") }.first { !it.exists() }
        }

        /** Names come from other apps, and must not lead anywhere else. */
        fun tidy(name: String): String =
            name.replace('/', '_').replace('\u0000', '_').let { if (it == "." || it == ".." || it.isEmpty()) localized(R.string.file) else it }
    }
}
