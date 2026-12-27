package com.dangeredwolf.starport

import com.dangeredwolf.starport.edits.Draft
import com.dangeredwolf.starport.edits.TextFormat
import com.dangeredwolf.starport.edits.WorkingCopies
import com.dangeredwolf.starport.edits.WorkingCopy
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.json
import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class WorkingCopyTests {
    @get:Rule
    val root = TemporaryFolder()
    private val folder by lazy { root.newFolder("copy") }
    private val content get() = File(folder, "content")
    private val record = WorkingCopy.Record(SavedServer(host = "example.com", user = "me"), ServerPath("/notes.txt"), "1")

    @Test
    fun copiesAreKnownAfterwards() {
        File(folder, "record.json").writeText(json.encodeToString(record))
        content.writeText("work")
        val copy = WorkingCopies.read(folder)!!
        assertEquals(record, copy.record)
        assertEquals("work", copy.content.readText())
    }

    @Test
    fun datesAreWrittenEvenIfTheyAreFromJustNow() {
        repeat(1000) {
            assertTrue("\"used\"" in json.encodeToString(record.copy(used = System.currentTimeMillis())))
            val draft = Draft(record.server, record.path, version = null, text = "", format = TextFormat())
            assertTrue("\"time\"" in json.encodeToString(draft))
        }
    }

    @Test
    fun workIsNotDeletedIfItsRecordCannotBeRead() {
        content.writeText("work")
        for (damaged in listOf("", "{", """{"server": 1}""")) {
            File(folder, "record.json").writeText(damaged)
            assertThrows(Exception::class.java) { WorkingCopies.read(folder) }
            assertEquals("work", content.readText())
            assertEquals(damaged, File(folder, "record.json").readText())
        }
    }

    @Test
    fun downloadsThatWereNeverFinishedAreCleanedUp() {
        File(folder, "incoming").writeText("half of")
        assertNull(WorkingCopies.read(folder))
        assertFalse(folder.exists())
    }
}
