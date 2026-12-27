package com.dangeredwolf.starport.edits

import android.util.Log
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.json
import com.dangeredwolf.starport.model.writeSafely
import java.io.File
import java.security.MessageDigest
import kotlinx.serialization.EncodeDefault
import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.Serializable

/** Text that was changed but is not on the server yet. It survives whatever happens to the app. */
@Serializable
data class Draft(
    val server: SavedServer,
    val path: ServerPath,
    /** What was on the server when it was opened. */
    val version: String?,
    /** What the copy here looked like then, which other apps may have changed since. */
    val seen: Stamp? = null,
    val text: String,
    val format: TextFormat,
    /** Always written, as it would otherwise be missing if that is done within the same millisecond. */
    @OptIn(ExperimentalSerializationApi::class)
    @EncodeDefault
    val time: Long = System.currentTimeMillis(),
)

/** Takes a moment, so not for the main thread. */
class Drafts(private val folder: File) {
    /** Without what sets connections to the same address apart, which earlier versions did not look at. */
    private fun sharedFile(server: SavedServer, path: ServerPath, details: String = ""): File {
        // The same place goes by the same name, whatever the server is called.
        val place = "${server.kind}://${server.user}@${server.host}:${server.port}${path.encoded}$details"
        val hash = MessageDigest.getInstance("SHA-256").digest(place.encodeToByteArray())
        return File(folder, hash.joinToString("") { "%02x".format(it) } + ".json")
    }

    private fun file(server: SavedServer, path: ServerPath): File {
        // Connections that differ in these are not the same, see `isSameConnection`.
        val region = server.region.orEmpty()
        val key = server.sshKey.orEmpty().takeIf { server.kind == SavedServer.Kind.SFTP }.orEmpty()
        val way = server.through.joinToString("") { "\u0000${it.server ?: "${it.user}@${it.host}:${it.port}"}" }
        val details = if (region.isEmpty() && key.isEmpty() && way.isEmpty()) "" else "\u0000$region\u0000$key$way"
        return sharedFile(server, path, details)
    }

    private fun read(file: File): Draft? {
        if (!file.exists()) return null
        return runCatching { json.decodeFromString<Draft>(file.readText()) }
            .onFailure { Log.w("Starport", "Cannot read a draft", it) }.getOrNull()
    }

    @Synchronized
    fun find(server: SavedServer, path: ServerPath): Draft? {
        // An earlier version may have put the draft of another connection there, or the one for this.
        val shared = sharedFile(server, path)
        val sharedDraft = read(shared)
        if (sharedDraft != null) {
            val own = file(sharedDraft.server, sharedDraft.path)
            if (own != shared && !own.exists()) shared.renameTo(own)
        }
        val file = file(server, path)
        return read(file)?.takeIf { file(it.server, it.path) == file }
    }

    @Synchronized
    fun keep(draft: Draft) = file(draft.server, draft.path).writeSafely(json.encodeToString(draft))

    @Synchronized
    fun remove(server: SavedServer, path: ServerPath) {
        file(server, path).delete()
    }
}
