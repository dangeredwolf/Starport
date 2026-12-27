package com.dangeredwolf.starport

import com.dangeredwolf.starport.edits.TextFormat
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class TextFormatTests {
    private fun roundTrip(data: ByteArray, expected: String) {
        val (text, format) = TextFormat.decode(data)
        assertEquals(expected, text)
        assertArrayEquals(data, format.encode(text))
    }

    @Test
    fun textsAreWrittenTheWayTheyWere() {
        roundTrip("grüße\n".toByteArray(), "grüße\n")
        roundTrip("a\r\nb\r\n".toByteArray(), "a\nb\n")
        roundTrip("grüße “x”\n".toByteArray(charset("windows-1252")), "grüße “x”\n")
        roundTrip(byteArrayOf(0xff.toByte(), 0xfe.toByte()) + "hé\n".toByteArray(Charsets.UTF_16LE), "hé\n")
        roundTrip(byteArrayOf(0xef.toByte(), 0xbb.toByte(), 0xbf.toByte()) + "x".toByteArray(), "x")
        roundTrip(ByteArray(0), "")
    }

    @Test
    fun mixedLineEndsStayMixed() = roundTrip("a\r\nb\nc".toByteArray(), "a\r\nb\nc")

    @Test
    fun anyBytesSurvive() {
        val data = ByteArray(256) { it.toByte() }
        val (text, format) = TextFormat.decode(data)
        assertArrayEquals(data, format.encode(text))
    }

    @Test
    fun whatDoesNotFitIsNotLost() {
        val (text, format) = TextFormat.decode("café".toByteArray(Charsets.ISO_8859_1))
        assertNull(format.encode("$text 日本"))
        assertArrayEquals("$text 日本".toByteArray(), format.asUtf8().encode("$text 日本"))
    }
}
