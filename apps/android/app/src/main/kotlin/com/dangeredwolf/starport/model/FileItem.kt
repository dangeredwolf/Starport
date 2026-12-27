package com.dangeredwolf.starport.model

import android.icu.text.Collator
import android.icu.text.RuleBasedCollator
import com.dangeredwolf.starport.core.Entry
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.SearchHit
import java.time.Instant

data class FileItem(
    val path: ServerPath,
    /** For display. What the server calls it may not be UTF-8, so use `path` to refer to it. */
    val name: String,
    val kind: EntryKind,
    val size: Long? = null,
    val modified: Instant? = null,
    /** Like `rwxr-xr-x`. */
    val permissions: String? = null,
    /** Which folder it was found in, for display. `null` if that is the one that is shown. */
    val location: String? = null,
) {
    constructor(folder: ServerPath, entry: Entry) : this(
        path = folder.child(entry.name),
        name = entry.text,
        kind = entry.kind,
        size = entry.size?.toLong(),
        modified = entry.modified,
        permissions = entry.permissions,
    )

    constructor(hit: SearchHit) : this(
        path = ServerPath(hit.path),
        name = hit.entry.text,
        kind = hit.entry.kind,
        size = hit.entry.size?.toLong(),
        modified = hit.entry.modified,
        permissions = hit.entry.permissions,
        location = hit.location,
    )

    val isFolder: Boolean get() = kind == EntryKind.DIRECTORY
    val isHidden: Boolean get() = name.startsWith(".")
    val extension: String get() = if (isFolder) "" else extensionOf(name)

    /** Different for a file and a folder of the same name, which S3 may have. */
    val key: String get() = (if (isFolder) "d" else "f") + path.encoded

    companion object {
        /** In lower case. Empty for names like `.profile`. */
        fun extensionOf(name: String): String {
            val dot = name.lastIndexOf('.')
            return if (dot <= 0) "" else name.substring(dot + 1).lowercase()
        }
    }
}

/**
 * The folder, or whatever else there is, at `path`. S3 may have both, in any order. A link can be either, as only
 * the server knows what it leads to, but it does not stand in for what is there itself.
 */
fun List<FileItem>.select(path: ServerPath, isFolder: Boolean): FileItem? {
    var link: FileItem? = null
    for (item in this) {
        if (item.path != path) continue
        if (item.kind == EntryKind.SYMLINK) link = item
        else if (item.isFolder == isFolder) return item
    }
    return link
}

/** Without what is inside of something else in here, as a search finds both. */
fun List<FileItem>.separate(): List<FileItem> {
    if (none { it.isFolder && it.location != null }) return this
    val folders = filter { it.isFolder }.mapTo(HashSet()) { it.path }
    return filter { item -> generateSequence(item.path) { path -> path.parent.takeIf { it != path } }.drop(1).none { it in folders } }
}

data class FileOrder(val key: Key = Key.NAME, val ascending: Boolean = true, val foldersOnTop: Boolean = true) {
    enum class Key { NAME, MODIFIED, SIZE, KIND }

    /** Choosing the same again turns it around. */
    fun by(key: Key) = if (key == this.key) copy(ascending = !ascending) else {
        // The latest and the largest are what people look for.
        copy(key = key, ascending = key != Key.MODIFIED && key != Key.SIZE)
    }

    /** Takes a while for large folders, so not for the main thread. */
    fun sort(items: List<FileItem>): List<FileItem> {
        // “Photo 2” comes before “Photo 10”.
        val collator = (Collator.getInstance() as RuleBasedCollator).apply { numericCollation = true }
        val names = items.associateWith { collator.getCollationKey(it.name) }
        val byName = compareBy<FileItem> { names.getValue(it) }.thenBy { it.name }
        // What is not known sorts first, like the smallest value.
        val order = when (key) {
            Key.NAME -> byName
            Key.MODIFIED -> compareBy { it.modified }
            Key.SIZE -> compareBy { if (it.isFolder) null else it.size }
            Key.KIND -> compareBy { FileKinds.describe(it) }
        }
        val sorted = when {
            key == Key.NAME -> if (ascending) order else order.reversed()
            // Equal rows go by name, always the same way up.
            else -> (if (ascending) order else order.reversed()).then(byName)
        }
        return items.sortedWith(if (foldersOnTop) compareBy<FileItem> { !it.isFolder }.then(sorted) else sorted)
    }
}
