package com.dangeredwolf.starport

import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.system.Os
import android.system.OsConstants
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.dangeredwolf.starport.edits.Stamp
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.run
import com.dangeredwolf.starport.model.versionIfAny
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.util.UUID
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class DocumentTests {
    @get:Rule
    val on = TestServer()

    @Test
    fun serversShowUpInOtherApps() {
        on.add("notes.txt", "hello")
        on.addFolder("site")
        val roots = on.resolver.query(DocumentsContract.buildRootsUri(on.authority), null, null, null, null)!!.use {
            buildList { while (it.moveToNext()) add(it.getString(it.getColumnIndexOrThrow(Root.COLUMN_ROOT_ID))) }
        }
        assertTrue(on.server.id in roots)
        val documents = on.documents()
        assertEquals(setOf("notes.txt", "site"), documents.keys)
        assertEquals("text/plain", on.resolver.getType(documents.getValue("notes.txt")))
        assertEquals(Document.MIME_TYPE_DIR, on.resolver.getType(documents.getValue("site")))
        assertEquals("hello", on.open(documents.getValue("notes.txt")))
    }

    @Test
    fun whatIsSavedGetsToTheServer() {
        on.add("notes.txt", "before, and longer")
        val document = on.documents().getValue("notes.txt")
        on.write(document, "after")
        eventually("the server has it") { on.read("notes.txt") == "after" }
        assertEquals("after", on.open(document))
        // Again, as nobody saves only once.
        on.write(document, "after that")
        eventually("the server has that too") { on.read("notes.txt") == "after that" }
        assertEquals(listOf("notes.txt"), on.names())
        eventually("nothing is waiting") { on.app.edits.pending.value.none { it.id == copy.id } }
    }

    @Test
    fun filesCanBeChangedInPlace() {
        on.add("data.bin", "0123456789")
        val document = on.documents().getValue("data.bin")
        on.resolver.openFileDescriptor(document, "rw")!!.use {
            assertEquals(10, Os.lseek(it.fileDescriptor, 0, OsConstants.SEEK_END))
            Os.pwrite(it.fileDescriptor, "xx".toByteArray(), 0, 2, 4)
        }
        eventually("the server has it") { on.read("data.bin") == "0123xx6789" }
    }

    @Test
    fun appsMayTakeTheFileDescriptorWithThem() {
        on.add("notes.txt", "before")
        val document = on.documents().getValue("notes.txt")
        val number = on.resolver.openFileDescriptor(document, "rwt")!!.detachFd()
        ParcelFileDescriptor.AutoCloseOutputStream(ParcelFileDescriptor.adoptFd(number)).use { it.write("after".toByteArray()) }
        eventually("the server has it") { on.read("notes.txt") == "after" }
    }

    @Test
    fun changesByOthersShowUp() {
        on.add("notes.txt", "one")
        val document = on.documents().getValue("notes.txt")
        assertEquals("one", on.open(document))
        on.add("notes.txt", "two, by somebody else")
        assertEquals("two, by somebody else", on.open(document))
    }

    @Test
    fun changesByOthersAreNotOverwritten() {
        on.add("notes.txt", "original")
        val document = on.documents().getValue("notes.txt")
        val stream = on.resolver.openOutputStream(document, "rwt")!!
        on.add("notes.txt", "theirs, which is newer")
        stream.use { it.write("mine".toByteArray()) }
        eventually("both are there") { on.names().size == 2 }
        assertEquals("theirs, which is newer", on.read("notes.txt"))
        val copy = on.names().first { it != "notes.txt" }
        eventually("mine is complete") { on.read(copy) == "mine" }
        // The app does not know about that, and goes on saving to the same document.
        on.write(document, "mine again")
        eventually("the copy has it") { on.read(copy) == "mine again" }
        assertEquals("theirs, which is newer", on.read("notes.txt"))
        assertEquals(2, on.names().size)
    }

    /** As when an app creates a document where there was one before. */
    private fun create() = runBlocking {
        val path = on.folder.child("notes.txt")
        val connection = on.app.connections.open(on.server)
        val empty = File.createTempFile("new", null)
        val outcome = connection.session.store(empty.path, path.remote, null).run()
        empty.delete()
        on.app.edits.created(connection, path, outcome.version)
    }

    @Test
    fun newFilesDoNotContainWhatWasThereBefore() {
        on.add("notes.txt", "old")
        val document = on.documents().getValue("notes.txt")
        assertEquals("old", on.open(document))
        on.delete("notes.txt")
        create()
        assertEquals("", on.open(document))
    }

    @Test
    fun newFilesAreNotReplacedByOlderChanges() {
        on.add("notes.txt", "old")
        val document = on.documents().getValue("notes.txt")
        assertEquals("old", on.open(document))
        val old = copy
        // As if the server had been out of reach since.
        old.content.writeText("old, and changed")
        on.delete("notes.txt")
        create()
        assertEquals("", on.open(document))
        on.write(document, "new")
        eventually("the server has it") { on.read("notes.txt") == "new" }
        on.app.edits.sync(old.id)
        eventually("both are there") { on.names().size == 2 }
        assertEquals("new", on.read("notes.txt"))
        val other = on.names().first { it != "notes.txt" }
        eventually("the other one is complete") { on.read(other) == "old, and changed" }
    }

    /** What Starport's own editor does. */
    private fun save(text: String, seen: Stamp? = null) = runBlocking {
        val path = on.folder.child("notes.txt")
        val connection = on.app.connections.open(on.server)
        on.app.edits.save(connection, path, text.toByteArray(), connection.session.versionIfAny(path), seen)
    }

    private val copy get() = on.app.edits.find(on.server, on.folder.child("notes.txt"))!!

    @Test
    fun savingInStarportLeavesAloneWhatAnotherAppIsWriting() {
        on.add("notes.txt", "original")
        val document = on.documents().getValue("notes.txt")
        on.resolver.openOutputStream(document, "wt")!!.use { stream ->
            assertNull(save("from Starport").stamp)
            assertEquals("from Starport", on.read("notes.txt"))
            stream.write("from the other app".toByteArray())
        }
        eventually("both are there") { on.names().size == 2 }
        assertEquals("from Starport", on.read("notes.txt"))
        val other = on.names().first { it != "notes.txt" }
        eventually("the other one is complete") { on.read(other) == "from the other app" }
    }

    @Test
    fun savingInStarportLeavesAloneWhatIsStillToBeUploaded() {
        on.add("notes.txt", "original")
        assertEquals("original", on.open(on.documents().getValue("notes.txt")))
        // As if the server had been out of reach since.
        copy.content.writeText("from the other app")
        assertNull(save("from Starport").stamp)
        assertEquals("from the other app", copy.content.readText())
        on.app.edits.sync(copy.id)
        eventually("both are there") { on.names().size == 2 }
        assertEquals("from Starport", on.read("notes.txt"))
    }

    @Test
    fun savingInStarportReplacesWhatItIsBasedOn() {
        on.add("notes.txt", "original")
        assertEquals("original", on.open(on.documents().getValue("notes.txt")))
        copy.content.writeText("from the other app")
        assertNotNull(save("from the other app, and Starport", seen = Stamp.of(copy.content)).stamp)
        assertFalse(copy.isChanged)
        assertEquals("from the other app, and Starport", copy.content.readText())
        assertEquals("from the other app, and Starport", on.read("notes.txt"))
        assertEquals(listOf("notes.txt"), on.names())
    }

    /** Files cannot take the place of a folder that is not empty. The copy still counts as unchanged. */
    private fun obstructCopy() {
        copy.content.delete()
        File(copy.content, "obstacle").mkdirs()
        copy.update { copy(stamp = Stamp.of(copy.content)) }
        assertFalse(copy.isChanged)
    }

    @Test
    fun copiesThatCannotBeReplacedDoNotPassForNewOnes() {
        on.add("notes.txt", "one")
        val document = on.documents().getValue("notes.txt")
        assertEquals("one", on.open(document))
        val before = copy.record.version
        on.add("notes.txt", "two, by somebody else")
        obstructCopy()
        assertThrows(IOException::class.java) {
            runBlocking { on.app.edits.prepare(on.app.connections.open(on.server), on.folder.child("notes.txt")) }
        }
        assertEquals(before, copy.record.version)
        assertFalse(copy.incoming.exists())
        copy.content.deleteRecursively()
        assertEquals("two, by somebody else", on.open(document))
    }

    @Test
    fun savingInStarportWorksEvenIfTheCopyCannotBeReplaced() {
        on.add("notes.txt", "original")
        val document = on.documents().getValue("notes.txt")
        assertEquals("original", on.open(document))
        val before = copy.record.version
        obstructCopy()
        assertNull(save("from Starport").stamp)
        assertEquals("from Starport", on.read("notes.txt"))
        assertEquals(before, copy.record.version)
        assertFalse(copy.outgoing.exists())
        copy.content.deleteRecursively()
        assertEquals("from Starport", on.open(document))
        assertEquals(listOf("notes.txt"), on.names())
    }

    @Test
    fun changesAreKeptWhenThereIsNoSpaceToUploadThem() {
        on.add("notes.txt", "before")
        val document = on.documents().getValue("notes.txt")
        assertEquals("before", on.open(document))
        // Fails in the same way, and is easier to come by.
        val obstacle = File(copy.outgoing, "obstacle").apply { mkdirs() }
        on.write(document, "after")
        eventually("it is reported") { on.app.edits.pending.value.any { it.id == copy.id && it.problem != null } }
        assertEquals("before", on.read("notes.txt"))
        assertEquals("after", copy.content.readText())
        obstacle.delete()
        on.app.edits.sync(copy.id)
        eventually("the server has it") { on.read("notes.txt") == "after" }
        eventually("nothing is waiting") { on.app.edits.pending.value.none { it.id == copy.id } }
    }

    @Test
    fun changesAreUploadedEvenIfThereIsNoSpaceToRememberThem() {
        on.add("notes.txt", "before")
        val document = on.documents().getValue("notes.txt")
        val stream = on.resolver.openOutputStream(document, "wt")!!
        val obstacle = File(copy.folder, "record.json.new").apply { mkdirs() }
        stream.use { it.write("after".toByteArray()) }
        eventually("the server has it") { on.read("notes.txt") == "after" }
        obstacle.delete()
    }

    @Test
    fun whoeverOnlyReadsIsNotInTheWay() {
        on.add("notes.txt", "before")
        val document = on.documents().getValue("notes.txt")
        on.resolver.openFileDescriptor(document, "r")!!.use {
            assertEquals(0, copy.writers)
            on.write(document, "after")
            eventually("the server has it") { on.read("notes.txt") == "after" }
            on.add("notes.txt", "by somebody else")
            assertEquals("by somebody else", on.open(document))
        }
    }

    @Test
    fun foldersAreListedAgainAfterChanges() {
        on.add("a.txt")
        assertEquals(setOf("a.txt"), on.documents().keys)
        val connection = on.app.background(on.server)
        assertNotNull(connection.lastKnownContents(on.folder, age = 60_000))
        on.add("b.txt")
        connection.changed(on.folder)
        // Something to show in the meantime, but not for longer than that.
        assertNotNull(connection.lastKnownContents(on.folder))
        assertNull(connection.lastKnownContents(on.folder, age = 60_000))
        assertEquals(setOf("a.txt", "b.txt"), on.documents().keys)
    }

    @Test
    fun answersFromBeforeAChangeDoNotCountAsRecent() = runBlocking {
        on.add("a.txt")
        val connection = on.app.background(on.server)
        connection.contents(on.folder)
        val early = async(start = CoroutineStart.UNDISPATCHED) { connection.contents(on.folder) }
        connection.changed(on.folder)
        early.await()
        assertNull(connection.lastKnownContents(on.folder, age = 60_000))
    }

    @Test
    fun whatSomebodyDeletedComesBackWhenSaved() {
        on.add("notes.txt", "original")
        on.add("other.txt")
        val document = on.documents().getValue("notes.txt")
        assertEquals("original", on.open(document))
        on.resolver.openOutputStream(document, "wt")!!.use { stream ->
            on.delete("notes.txt")
            stream.write("mine".toByteArray())
        }
        eventually("it is back") { "notes.txt" in on.names() && on.read("notes.txt") == "mine" }
    }

    @Test
    fun filesAndFoldersCanBeMade() {
        val folder = DocumentsContract.createDocument(on.resolver, on.root, Document.MIME_TYPE_DIR, "new")!!
        val file = DocumentsContract.createDocument(on.resolver, folder, "text/plain", "notes")!!
        on.write(file, "hello")
        eventually("the server has it") { on.names("new") == listOf("notes.txt") && on.read("new/notes.txt") == "hello" }
        // The name is taken, which is for us to solve.
        val second = DocumentsContract.createDocument(on.resolver, folder, "text/plain", "notes.txt")!!
        assertFalse(second == file)
        assertEquals("hello", on.read("new/notes.txt"))
        assertEquals(2, on.names("new").size)
    }

    @Test
    fun filesCanBeRenamedMovedAndDeleted() {
        on.add("a.txt", "a")
        on.add("taken.txt", "taken")
        on.addFolder("folder")
        val documents = on.documents()
        val renamed = DocumentsContract.renameDocument(on.resolver, documents.getValue("a.txt"), "b.txt")!!
        assertEquals(listOf("b.txt", "folder", "taken.txt"), on.names())
        assertThrows(Exception::class.java) {
            DocumentsContract.renameDocument(on.resolver, renamed, "taken.txt") ?: throw FileNotFoundException()
        }
        assertEquals("taken", on.read("taken.txt"))
        val moved = DocumentsContract.moveDocument(on.resolver, renamed, on.root, documents.getValue("folder"))!!
        assertEquals("a", on.open(moved))
        assertEquals(listOf("b.txt"), on.names("folder"))
        assertTrue(DocumentsContract.deleteDocument(on.resolver, documents.getValue("folder")))
        assertEquals(listOf("taken.txt"), on.names())
    }

    @Test
    fun accessToAFolderEndsThere() {
        on.addFolder("site")
        on.add("site/index.html", "public")
        on.add("secret.txt", "secret")
        val tree = DocumentsContract.buildTreeDocumentUri(
            on.authority, DocumentsContract.getDocumentId(on.documents().getValue("site")),
        )
        fun document(path: String, kind: String = "f") = DocumentsContract.buildDocumentUriUsingTree(
            tree, "${on.server.id}:$kind:${ServerPath("${on.folder.text}/$path").encoded}",
        )
        assertEquals("public", on.open(document("site/index.html")))
        for (path in listOf("secret.txt", "site/../secret.txt", "site/x/../../secret.txt", "site/..\\secret.txt")) {
            assertThrows(path, SecurityException::class.java) { on.open(document(path)) }
            assertThrows(path, SecurityException::class.java) { on.write(document(path), "changed") }
            assertThrows(path, SecurityException::class.java) { DocumentsContract.deleteDocument(on.resolver, document(path)) }
        }
        val above = DocumentsContract.getDocumentId(document("site/..", "d"))
        assertThrows(SecurityException::class.java) {
            on.resolver.query(DocumentsContract.buildChildDocumentsUriUsingTree(tree, above), null, null, null, null)
        }
        // Names are not a way out either, although only Windows would see it like this.
        assertThrows(Exception::class.java) {
            DocumentsContract.createDocument(on.resolver, document("site", "d"), "text/plain", "..\\new.txt")
                ?: throw FileNotFoundException()
        }
        assertThrows(Exception::class.java) {
            DocumentsContract.renameDocument(on.resolver, document("site/index.html"), "..\\index.html")
                ?: throw FileNotFoundException()
        }
        assertEquals(listOf("index.html"), on.names("site"))
        assertEquals(listOf("secret.txt", "site"), on.names())
        assertEquals("secret", on.read("secret.txt"))
    }

    @Test
    fun deletingLinksLeavesWhatTheyLeadTo() {
        on.addFolder("folder")
        on.add("folder/a.txt", "a")
        on.add("b.txt", "b")
        on.addLink("to-folder", "folder")
        on.addLink("to-file", "b.txt")
        val documents = on.documents()
        assertEquals(Document.MIME_TYPE_DIR, on.resolver.getType(documents.getValue("to-folder")))
        assertEquals("b", on.open(documents.getValue("to-file")))
        assertTrue(DocumentsContract.deleteDocument(on.resolver, documents.getValue("to-folder")))
        assertTrue(DocumentsContract.deleteDocument(on.resolver, documents.getValue("to-file")))
        assertEquals(listOf("b.txt", "folder"), on.names())
        assertEquals("a", on.read("folder/a.txt"))
        assertEquals("b", on.read("b.txt"))
    }

    @Test
    fun changesFollowFilesThatAreRenamed() {
        on.add("a.txt", "before")
        val document = on.documents().getValue("a.txt")
        val stream = on.resolver.openOutputStream(document, "wt")!!
        DocumentsContract.renameDocument(on.resolver, document, "b.txt")
        stream.use { it.write("after".toByteArray()) }
        eventually("the server has it") { on.read("b.txt") == "after" }
        assertEquals(listOf("b.txt"), on.names())
    }

    @Test
    fun whatIsMissingIsReportedAsMissing() {
        on.add("a.txt")
        val document = on.documents().getValue("a.txt")
        on.delete("a.txt")
        assertThrows(FileNotFoundException::class.java) { on.open(document) }
        // The last one is not something that Starport would come up with.
        for (id in listOf(UUID.randomUUID().toString(), "${on.server.id}:f", "${on.server.id}:f:*")) {
            val unknown = DocumentsContract.buildDocumentUri(on.authority, id)
            assertNull(id, on.resolver.query(unknown, null, null, null, null))
            assertThrows(id, FileNotFoundException::class.java) { on.open(unknown) }
        }
    }
}
