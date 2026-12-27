package com.dangeredwolf.starport.model

import android.content.ContentResolver
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Log
import com.dangeredwolf.starport.R
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import kotlinx.serialization.json.Json

/** Takes what a later version may have written. */
val json = Json {
    ignoreUnknownKeys = true
    prettyPrint = true
}

/** Either all of it, or what was there before. */
fun File.writeSafely(text: String) {
    parentFile?.mkdirs()
    val next = File("$path.new")
    next.outputStream().use {
        it.write(text.encodeToByteArray())
        it.fd.sync()
    }
    if (!next.renameTo(this)) throw IOException(localized(R.string.cannot_save, name))
}

/** What was saved there, or `null` if that is nothing yet, or damaged. */
inline fun <reified T : Any> File.readSaved(): T? = try {
    json.decodeFromString<T>(readText())
} catch (_: FileNotFoundException) {
    null
} catch (error: Exception) {
    // Out of the way, so that the next save does not destroy what may be repairable.
    Log.e("Starport", "Cannot read $name", error)
    renameTo(File(parentFile, "$nameWithoutExtension (damaged).$extension"))
    null
}

/** What another app calls something that it offers, if it says so. */
fun ContentResolver.nameOf(uri: Uri): String? = runCatching {
    query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
        if (it.moveToFirst()) it.getString(0) else null
    }
}.getOrNull()
