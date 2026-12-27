package com.dangeredwolf.starport.edits

import java.nio.ByteBuffer
import java.nio.CharBuffer
import java.nio.charset.CharacterCodingException
import java.nio.charset.Charset
import kotlinx.serialization.Serializable

/**
 * How a text is written down in its file. What is saved is written the same way, so that nothing changes but
 * what the user changed.
 */
@Serializable
data class TextFormat(
    private val charset: String = "UTF-8",
    /** Whether it starts with a mark that says how it is encoded. */
    private val isMarked: Boolean = false,
    /** Lines end like on Windows. While being edited, they end like everywhere else. */
    private val hasReturns: Boolean = false,
) {
    /** What to call the encoding. */
    val encoding: String get() = charset

    /** `null` if there is something in it that the encoding of the file has no room for. */
    fun encode(text: String): ByteArray? {
        val lines = if (hasReturns) text.replace("\n", "\r\n") else text
        val bytes = try {
            Charset.forName(charset).newEncoder().encode(CharBuffer.wrap(lines))
        } catch (_: CharacterCodingException) {
            return null
        }
        val mark = if (isMarked) marks.getValue(charset) else ByteArray(0)
        return ByteArray(mark.size + bytes.remaining()).also {
            mark.copyInto(it)
            bytes.get(it, mark.size, bytes.remaining())
        }
    }

    fun asUtf8() = copy(charset = "UTF-8", isMarked = false)

    companion object {
        /** Beyond this, editing is no fun. */
        const val LIMIT = 2_000_000L

        private val marks = mapOf(
            "UTF-8" to byteArrayOf(0xef.toByte(), 0xbb.toByte(), 0xbf.toByte()),
            "UTF-16LE" to byteArrayOf(0xff.toByte(), 0xfe.toByte()),
            "UTF-16BE" to byteArrayOf(0xfe.toByte(), 0xff.toByte()),
        )

        /** The text, with lines that end in `\n`, and how to turn it back. */
        fun decode(data: ByteArray): Pair<String, TextFormat> {
            val marked = marks.entries.firstOrNull { (_, mark) ->
                data.size >= mark.size && mark.indices.all { data[it] == mark[it] }
            }
            // What looks like a mark is part of the text if the rest is not encoded that way. The last one takes
            // anything.
            val candidates = listOfNotNull(marked).map { it.key to it.value.size } +
                listOf("UTF-8" to 0, "windows-1252" to 0, "ISO-8859-1" to 0)
            for ((name, start) in candidates) {
                val text = try {
                    Charset.forName(name).newDecoder().decode(ByteBuffer.wrap(data, start, data.size - start)).toString()
                } catch (_: CharacterCodingException) {
                    continue
                }
                val format = TextFormat(name, isMarked = start > 0)
                // Android decodes the gaps in this one to something that does not lead back.
                if (name == "windows-1252" && format.encode(text)?.contentEquals(data) != true) continue
                val returns = Regex("\r\n").findAll(text).count()
                val hasReturns = returns > 0 && returns == text.count { it == '\n' }
                return if (hasReturns) text.replace("\r\n", "\n") to format.copy(hasReturns = true) else text to format
            }
            error("ISO-8859-1 takes anything")
        }
    }
}
