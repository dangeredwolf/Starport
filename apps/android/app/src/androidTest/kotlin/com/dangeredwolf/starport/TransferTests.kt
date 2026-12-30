package com.dangeredwolf.starport

import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import androidx.core.content.FileProvider
import androidx.lifecycle.Lifecycle
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.dangeredwolf.starport.core.ClearRule
import com.dangeredwolf.starport.core.ConflictRule
import com.dangeredwolf.starport.core.SettingChange
import com.dangeredwolf.starport.core.TransferPhase
import com.dangeredwolf.starport.model.Answer
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.transfers.Staging
import com.dangeredwolf.starport.transfers.Transfer
import com.dangeredwolf.starport.transfers.TransferCenter
import com.dangeredwolf.starport.transfers.TransferStatus
import com.dangeredwolf.starport.ui.FileActions
import com.dangeredwolf.starport.ui.ShareActivity
import java.io.File
import java.io.FileNotFoundException
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class TransferTests {
    @get:Rule
    val on = TestServer()
    private val connection: Connection by lazy { on.app.connections.open(on.server) }

    @Before
    fun prepare() = allowNotifications()

    private fun download(vararg names: String): Transfer = runBlocking {
        val items = connection.contents(on.folder, fresh = true).filter { it.name in names }
        withContext(Dispatchers.Main) { on.app.transfers.download(items, connection) }
    }

    private fun upload(names: List<String>, contents: String): Transfer = runBlocking {
        val staging = on.app.transfers.staging()
        val files = names.map { staging.take(contents, it) }
        withContext(Dispatchers.Main) { on.app.transfers.upload(files, on.folder, connection, staging) }
    }

    @Test
    fun downloadsEndUpWherePeopleLookForThem() {
        val name = "test ${UUID.randomUUID()}"
        on.add("$name.txt", "hello")
        on.addFolder(name)
        on.add("$name/inside.txt", "inside")
        // Android does not allow these in names.
        on.add("$name?:*.txt", "odd")
        val transfer = download("$name.txt", name, "$name?:*.txt")
        eventually("they are here") { !transfer.isActive }
        val downloads = TransferCenter.downloads
        try {
            assertEquals(emptyList<Throwable>(), transfer.items.mapNotNull { it.error })
            assertEquals("hello", File(downloads, "$name.txt").readText())
            assertEquals("inside", File(downloads, "$name/inside.txt").readText())
            assertEquals("odd", File(downloads, "${name}___.txt").readText())
        } finally {
            downloads.listFiles().orEmpty().filter { it.name.startsWith(name) }.forEach { it.deleteRecursively() }
        }
    }

    /** Where people keep their files, both would be the same. */
    @Test
    fun downloadsDoNotReplaceEachOther() {
        val name = "test ${UUID.randomUUID()}"
        on.add("$name.txt", "one")
        on.add("$name.TXT", "two")
        val transfer = download("$name.txt", "$name.TXT")
        eventually("they are here") { !transfer.isActive }
        val found = TransferCenter.downloads.listFiles().orEmpty().filter { it.name.startsWith(name) }
        try {
            assertEquals(emptyList<Throwable>(), transfer.items.mapNotNull { it.error })
            assertEquals(setOf("one", "two"), found.map { it.readText() }.toSet())
        } finally {
            found.forEach { it.delete() }
        }
    }

    @Test
    fun settingsAnswerAndClear() {
        fun change(change: SettingChange) = runBlocking(Dispatchers.Main) { on.app.preferences.change(change) }
        on.add("notes.txt", "theirs")
        try {
            change(SettingChange.Conflicts(ConflictRule.REPLACE))
            val transfer = upload(listOf("notes.txt"), "mine")
            eventually("it is over") { !transfer.isActive }
            assertEquals("mine", on.read("notes.txt"))
            change(SettingChange.ClearTransfers(ClearRule.WHEN_DONE))
            eventually("it is gone") { transfer !in on.app.transfers.transfers }
        } finally {
            change(SettingChange.Conflicts(ConflictRule.ASK))
            change(SettingChange.ClearTransfers(ClearRule.NEVER))
        }
    }

    @Test
    fun filesGoFromOneServerToAnother() {
        on.addFolder("here")
        on.addFolder("there")
        on.addFolder("here/site")
        on.add("here/site/page.html", "hello")
        val (here, there) = on.folder.child("here") to on.folder.child("there")
        // As far as the app is concerned, these are two servers.
        val other = on.server.copy(id = UUID.randomUUID().toString(), name = "Other Server", folder = there.text)
        on.app.servers.save(other)
        val target = on.app.connections.open(other)
        try {
            assertNotSame(connection, target)
            fun copy(isMove: Boolean): Transfer = runBlocking {
                val items = connection.contents(here, fresh = true)
                withContext(Dispatchers.Main) { on.app.transfers.copy(items, connection, there, target, isMove) }
            }
            val copy = copy(isMove = false)
            eventually("it is over") { !copy.isActive }
            assertEquals("Copied “site” to “there”", runBlocking(Dispatchers.Main) { TransferStatus.of(copy) }.title)
            assertEquals("hello", on.read("there/site/page.html"))
            assertEquals(listOf("site"), on.names("here"))

            val move = copy(isMove = true)
            eventually("it asks") { on.app.dialogs.open.value != null }
            on.app.dialogs.open.value!!.answer(Answer(1))
            eventually("it is over") { !move.isActive }
            assertEquals(emptyList<String>(), move.problems)
            assertEquals(listOf("site", "site 2"), on.names("there"))
            assertEquals(emptyList<String>(), on.names("here"))
        } finally {
            on.app.connections.close(target)
            on.app.servers.remove(other.id)
        }
    }

    @Test
    fun uploadsAskBeforeReplacing() {
        on.add("notes.txt", "theirs")
        val first = upload(listOf("notes.txt"), "mine")
        eventually("it asks") { on.app.dialogs.open.value?.question?.title?.contains("notes.txt") == true }
        assertEquals("theirs", on.read("notes.txt"))
        on.app.dialogs.open.value!!.answer(Answer(1))
        eventually("it is over") { !first.isActive }
        assertEquals("theirs", on.read("notes.txt"))
        assertEquals(2, on.names().size)

        val second = upload(listOf("notes.txt"), "mine")
        eventually("it asks again") { on.app.dialogs.open.value != null }
        on.app.dialogs.open.value!!.answer(Answer(0))
        eventually("it is over") { !second.isActive }
        assertEquals("mine", on.read("notes.txt"))
    }

    /** The core has tests for everything else about this. */
    @Test
    fun transfersAreStillThereAfterARestart() {
        on.add("notes.txt", "theirs")
        val folder = File(on.app.context.noBackupFilesDir, "test-${UUID.randomUUID()}")
        fun <T> main(action: suspend () -> T): T = runBlocking(Dispatchers.Main) { action() }
        fun start() = main { TransferCenter(on.app, folder).apply { loaded() } }
        var center = start()
        try {
            val staging = main { center.staging() }
            val file = runBlocking { staging.take("mine", "notes.txt") }
            val first = main { center.upload(listOf(file), on.folder, connection, staging) }
            eventually("it asks") { on.app.dialogs.open.value != null }
            main { first.pause() }
            eventually("it is paused") { first.phase == TransferPhase.PAUSED }
            assertEquals(null, on.app.dialogs.open.value)
            main { center.stop() }

            center = start()
            val transfer = center.transfers.single()
            assertEquals(TransferPhase.PAUSED, transfer.phase)
            assertFalse(transfer.isActive)
            assertEquals("Paused", main { TransferStatus.of(transfer) }.detail)
            main { center.clearFinished() }
            assertEquals("It is not finished.", 1, center.transfers.size)
            assertTrue("It is still needed.", file.exists())
            main { center.retry(transfer) }
            eventually("it asks again") { on.app.dialogs.open.value != null }
            on.app.dialogs.open.value!!.answer(Answer(0))
            eventually("it is over") { transfer.isOver }
            assertEquals("mine", on.read("notes.txt"))
            eventually("the copy is gone") { !file.exists() }

            val second = main { center.upload(listOf(File(folder, "again.txt").apply { writeText("x") }), on.folder, connection) }
            main { second.cancel() }
            main { center.stop() }
            center = start()
            assertEquals(emptyList<Transfer>(), center.active)
        } finally {
            main { center.stop() }
            folder.deleteRecursively()
        }
    }

    @Test
    fun whatWasSkippedIsNotCalledDone() {
        on.add("a.txt", "theirs")
        fun decline(transfer: Transfer): TransferStatus {
            eventually("it is over") {
                on.app.dialogs.open.value?.answer(Answer(null))
                !transfer.isActive
            }
            return runBlocking(Dispatchers.Main) { TransferStatus.of(transfer) }
        }
        val partial = decline(upload(listOf("a.txt", "b.txt"), "mine"))
        assertEquals("Uploaded “b.txt” to “${on.folder.displayName}”", partial.title)
        assertTrue(partial.detail, partial.detail.endsWith(" · 1 skipped"))
        assertEquals("Skipped 2 items", decline(upload(listOf("a.txt", "b.txt"), "mine")).title)
        // There is nothing else to go on with, so this can be tried again.
        val single = upload(listOf("a.txt"), "mine")
        assertEquals("Stopped: “a.txt”", decline(single).title)
        assertTrue(single.canRetry)
        assertEquals("theirs", on.read("a.txt"))
    }

    @Test
    fun anotherStartFolderDoesNotStopTransfers() {
        on.addFolder("sub")
        on.add("a.txt", "theirs")
        val transfer = upload(listOf("a.txt"), "mine")
        eventually("it asks") { on.app.dialogs.open.value != null }
        val edited = on.server.copy(name = "Renamed", folder = on.folder.child("sub").text)
        assertSame(connection, on.app.connections.open(edited))
        assertEquals(edited, connection.server)
        assertEquals(on.folder.child("sub"), runBlocking { connection.startFolder() })
        assertTrue(transfer.isActive)
        assertTrue(connection.leadsTo(edited.copy(icon = "music", iconColor = "teal")))
        on.app.dialogs.open.value!!.answer(Answer(0))
        eventually("it is over") { !transfer.isActive }
        assertEquals("mine", on.read("a.txt"))
        // Somewhere else is another matter.
        assertNotSame(connection, on.app.connections.open(edited.copy(user = "somebody-else")))
    }

    @Test
    fun filesOfTheSameNameInAFolderAreAllTaken() = runBlocking {
        val staging = Staging(on.app.context)
        try {
            val folder = staging.takeTree(DocumentsContract.buildTreeDocumentUri("com.dangeredwolf.starport.stranger.files", "top"))
            val files = folder.walk().filter { it.isFile }.associate { it.relativeTo(folder).path to it.readText() }
            val expected = mapOf(
                "same.txt" to "one", "same 2.txt" to "two", "a_b" to "three", "a_b 2" to "four",
                "folder.d/inside.txt" to "in-folder-one", "folder.d 2/inside.txt" to "in-folder-two",
            )
            assertEquals(expected, files)
        } finally {
            staging.remove()
        }
    }

    @Test
    fun onlyWhatAnAppOffersIsTaken() = runBlocking {
        val secret = File(on.app.context.filesDir, "secret-${UUID.randomUUID()}.txt").apply { writeText("secret") }
        val staging = Staging(on.app.context)
        try {
            assertThrows(FileNotFoundException::class.java) { runBlocking { staging.take(Uri.fromFile(secret)) } }
            assertEquals(emptyList<File>(), staging.folder.walk().filter { it.isFile }.toList())
            val offered = DocumentsContract.buildDocumentUri("com.dangeredwolf.starport.stranger.files", "one")
            assertEquals("one", staging.take(offered).readText())
        } finally {
            staging.remove()
            secret.delete()
        }
        Unit
    }

    /** Android turns away who shares what they cannot read, which must not hit Starport's own files. */
    @Test
    fun filesCanBeSharedWithStarportItself() {
        val staging = Staging(on.app.context)
        try {
            val file = staging.place("a.txt").apply { writeText("a") }
            val chooser = FileActions.shareIntent(on.app.context, listOf(file))
            @Suppress("DEPRECATION") val send = chooser.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)!!
            ActivityScenario.launch<ShareActivity>(send.setClass(on.app.context, ShareActivity::class.java)).use {
                assertEquals(Lifecycle.State.RESUMED, it.state)
            }
        } finally {
            staging.remove()
        }
    }

    /** Before Android 15, it is up to Starport to tell. */
    @Test
    fun ownFilesAreOnlyTakenIfTheyWereShared() {
        val context = on.app.context
        val staging = Staging(context)
        try {
            val file = staging.place("a.txt").apply { writeText("a") }
            val own = FileProvider.getUriForFile(context, "${context.packageName}.files", file)
            assertFalse(ShareActivity.isOffered(context, own))
            // Android opens this one just the same.
            val withUser = own.buildUpon().encodedAuthority("0@${own.authority}").build()
            assertEquals("a", on.open(withUser))
            assertFalse(ShareActivity.isOffered(context, withUser))
            assertFalse(ShareActivity.isOffered(context, on.root))
            FileActions.shareIntent(context, listOf(file))
            assertTrue(ShareActivity.isOffered(context, own))
            val theirs = DocumentsContract.buildDocumentUri("com.example.nobody", "one")
            assertTrue(ShareActivity.isOffered(context, theirs))
        } finally {
            staging.remove()
        }
    }

    @Test
    fun deletingTakesEverythingInAFolderAlong() {
        on.addFolder("folder")
        on.add("folder/inside.txt")
        on.add("stays.txt")
        val transfer = runBlocking {
            val items = connection.contents(on.folder).filter { it.isFolder }
            withContext(Dispatchers.Main) { on.app.transfers.delete(items, connection) }
        }
        eventually("it is gone") { !transfer.isActive }
        assertEquals(listOf("stays.txt"), on.names())
    }

    @Test
    fun whatFailsSaysSoAndCanBeTriedAgain() {
        on.add("notes.txt", "hello")
        val items = runBlocking { connection.contents(on.folder) }
        on.delete("notes.txt")
        val transfer = runBlocking(Dispatchers.Main) { on.app.transfers.download(items, connection) }
        eventually("it fails") { !transfer.isActive }
        assertTrue(transfer.canRetry)
        on.add("notes.txt", "hello again")
        runBlocking(Dispatchers.Main) { on.app.transfers.retry(transfer) }
        eventually("it works") { !transfer.isActive && transfer.savedFiles.isNotEmpty() }
        val file = transfer.savedFiles.single()
        assertEquals("hello again", file.readText())
        file.delete()
    }
}
