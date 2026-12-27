package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.core.RemotePath
import java.util.Base64
import kotlinx.serialization.KSerializer
import kotlinx.serialization.Serializable
import kotlinx.serialization.descriptors.PrimitiveKind
import kotlinx.serialization.descriptors.PrimitiveSerialDescriptor
import kotlinx.serialization.encoding.Decoder
import kotlinx.serialization.encoding.Encoder

/**
 * Where something is on a server. Held as bytes, as servers are not obliged to use UTF-8. Unlike the
 * core's `RemotePath`, it knows when two are equal, and does not need the core for every row of a listing.
 */
@Serializable(with = ServerPath.Serializer::class)
class ServerPath(bytes: ByteArray) {
    private val bytes: ByteArray = run {
        var end = bytes.size
        while (end > 1 && bytes[end - 1] == SLASH) end--
        if (end == bytes.size) bytes else bytes.copyOf(end)
    }

    constructor(text: String) : this(text.encodeToByteArray())
    constructor(path: RemotePath) : this(path.bytes)

    val remote: RemotePath get() = RemotePath(bytes)

    /** For display only: names that are not UTF-8 do not survive this. */
    val text: String get() = bytes.decodeToString()

    /** Has no `/` or anything else that is special in addresses and file names. */
    val encoded: String get() = Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)

    val isRoot: Boolean get() = bytes.size == 1 && bytes[0] == SLASH

    /** `null` for the root. */
    val name: ByteArray?
        get() = if (isRoot) null else bytes.copyOfRange(bytes.lastIndexOf(SLASH) + 1, bytes.size)

    val displayName: String get() = name?.decodeToString() ?: "/"

    /** The root is its own parent. */
    val parent: ServerPath
        get() {
            val at = bytes.lastIndexOf(SLASH)
            return if (at <= 0) root else ServerPath(bytes.copyOf(at))
        }

    /** From the root down to this. */
    val ancestry: List<ServerPath>
        get() = remote.ancestry().map(::ServerPath)

    fun child(name: ByteArray) = ServerPath(if (isRoot) bytes + name else bytes + SLASH + name)

    fun child(name: String) = child(name.encodeToByteArray())

    /** Goes by how it is written. Where the path comes from somebody else, see `isSurelyInside`. */
    fun isInside(folder: ServerPath): Boolean = remote.isInside(folder.remote)

    /**
     * Whether it is this folder or somewhere in it, also if somebody has made up the path to get out of there.
     * Only what comes after the folder counts, as the folder itself may have been typed with a `..` in it.
     */
    fun isSurelyInside(folder: ServerPath): Boolean {
        if (this == folder) return true
        val start = if (folder.isRoot) 1 else folder.bytes.size + 1
        if (bytes.size < start || bytes[start - 1] != SLASH) return false
        if (!folder.isRoot && !bytes.copyOf(start - 1).contentEquals(folder.bytes)) return false
        // Windows servers also take backslashes, and some servers may stop at a zero.
        val rest = String(bytes, start, bytes.size - start, Charsets.ISO_8859_1)
        return rest.split('/', '\\', '\u0000').none { it == ".." }
    }

    /** Where this is once `old` has become `new`, if that makes a difference. */
    fun moved(old: ServerPath, new: ServerPath): ServerPath? = remote.rebased(old.remote, new.remote)?.let(::ServerPath)

    override fun equals(other: Any?) = other is ServerPath && bytes.contentEquals(other.bytes)
    override fun hashCode() = bytes.contentHashCode()
    override fun toString() = text

    object Serializer : KSerializer<ServerPath> {
        override val descriptor = PrimitiveSerialDescriptor("ServerPath", PrimitiveKind.STRING)
        override fun serialize(encoder: Encoder, value: ServerPath) = encoder.encodeString(value.encoded)
        override fun deserialize(decoder: Decoder) = decode(decoder.decodeString())
    }

    companion object {
        private const val SLASH = '/'.code.toByte()
        val root = ServerPath("/")

        fun decode(encoded: String) = ServerPath(Base64.getUrlDecoder().decode(encoded))
    }
}
