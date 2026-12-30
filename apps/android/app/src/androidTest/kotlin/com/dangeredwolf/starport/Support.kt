package com.dangeredwolf.starport

import android.Manifest
import android.content.ContentResolver
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.view.View
import androidx.compose.ui.test.ExperimentalTestApi
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.ComposeTestRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.espresso.Espresso.onView
import androidx.test.espresso.matcher.ViewMatchers.withContentDescription
import androidx.test.platform.app.InstrumentationRegistry
import com.dangeredwolf.starport.core.ConflictAnswer
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ModeEdit
import com.dangeredwolf.starport.core.Presence
import com.dangeredwolf.starport.core.Resolution
import com.dangeredwolf.starport.core.SecretRequest
import com.dangeredwolf.starport.core.TrustQuestion
import com.dangeredwolf.starport.documents.StarportDocuments
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.Dialogs
import com.dangeredwolf.starport.model.PrivateKey
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.Subject
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.app
import com.dangeredwolf.starport.model.makeFolder
import com.dangeredwolf.starport.model.run
import com.dangeredwolf.starport.model.setModes
import com.dangeredwolf.starport.model.symlink
import com.dangeredwolf.starport.model.versionIfAny
import com.dangeredwolf.starport.transfers.Transfer
import java.io.File
import java.util.Base64
import java.util.UUID
import kotlinx.coroutines.runBlocking
import org.hamcrest.Matcher
import org.junit.Assert.fail
import org.junit.rules.ExternalResource

/** Trusts every server, as there is only one here. */
internal object Trusting : Dialogs {
    override suspend fun confirmPresence(server: SavedServer, isConnecting: Boolean) = Presence.CONFIRMED
    override suspend fun secret(request: SecretRequest, subject: Subject) = null
    override suspend fun trust(question: TrustQuestion, subject: Subject) = Dialogs.Trust(true, true)
    override suspend fun conflict(item: Transfer.Item, transfer: Transfer) = ConflictAnswer(Resolution.STOP, false)
}

/**
 * A real OpenSSH server, with a folder for each test. It runs on the computer that the device is connected
 * to, see `Scripts/test.sh`. What the tests do there themselves goes through a connection of its own, as if
 * it was somebody else.
 */
class TestServer : ExternalResource() {
    val app: AppModel = InstrumentationRegistry.getInstrumentation().targetContext.app
    private val arguments: Bundle = InstrumentationRegistry.getArguments()
    private val work = File(app.context.cacheDir, "test-${UUID.randomUUID()}")

    /** Only if it was not there before. */
    private var added: PrivateKey? = null
    private lateinit var other: Connection

    lateinit var server: SavedServer
        private set
    lateinit var folder: ServerPath
        private set

    private fun argument(name: String) =
        checkNotNull(arguments.getString(name)) { "Run Scripts/test.sh, which also starts a server." }

    override fun before() = runBlocking {
        work.mkdirs()
        val before = app.keys.keys.value
        added = app.keys.add(String(Base64.getDecoder().decode(argument("key"))), "Test Key").takeIf { it !in before }
        val address = SavedServer(
            name = "Test Server", host = "127.0.0.1", port = argument("port").toInt(), user = argument("user"),
        )
        other = Connection(address, app, Trusting)
        folder = other.startFolder("").child(UUID.randomUUID().toString().take(8))
        other.session.makeFolder(folder)
        server = address.copy(folder = folder.text)
        app.servers.save(server)
    }

    override fun after() {
        app.connections.all.value.filter { it.server.id == server.id }.forEach(app.connections::close)
        app.servers.remove(server.id)
        app.edits.pending.value.filter { it.server.isSameConnection(server) }.forEach { app.edits.discard(it.id) }
        added?.let(app.keys::remove)
        runBlocking { runCatching { other.session.deleteEntry(folder.remote, EntryKind.DIRECTORY).run() } }
        other.close()
        work.deleteRecursively()
    }

    fun add(name: String, contents: String = "") = runBlocking {
        val local = File(work, UUID.randomUUID().toString()).apply { writeText(contents) }
        val path = folder.child(name)
        other.session.store(local.path, path.remote, other.session.versionIfAny(path)).run()
        Unit
    }

    fun addFolder(name: String) = runBlocking { other.session.makeFolder(folder.child(name)) }

    fun addLink(name: String, target: String) = runBlocking { other.session.symlink(folder.child(name), target) }

    fun delete(name: String) = runBlocking {
        other.session.deleteEntry(folder.child(name).remote, EntryKind.FILE).run()
        Unit
    }

    fun read(name: String): String = runBlocking {
        val local = File(work, UUID.randomUUID().toString())
        other.session.fetch(folder.child(name).remote, local.path).run()
        local.readText()
    }

    fun names(name: String? = null): List<String> = runBlocking {
        other.contents(name?.let(folder::child) ?: folder, fresh = true).map { it.name }.sorted()
    }

    /** Like `rw-r--r--`. */
    fun permissions(name: String): String? = runBlocking {
        other.contents(folder, fresh = true).first { it.name == name }.permissions
    }

    fun allow(edit: ModeEdit, name: String) = runBlocking { other.session.setModes(listOf(folder.child(name)), edit) }

    val resolver: ContentResolver get() = app.context.contentResolver
    val authority: String get() = StarportDocuments.authority(app.context)
    val root: Uri get() = DocumentsContract.buildDocumentUri(authority, server.id)

    fun documents(folder: Uri = root): Map<String, Uri> {
        val id = DocumentsContract.getDocumentId(folder)
        val columns = arrayOf(Document.COLUMN_DISPLAY_NAME, Document.COLUMN_DOCUMENT_ID)
        return resolver.query(DocumentsContract.buildChildDocumentsUri(authority, id), columns, null, null, null)!!.use {
            buildMap {
                while (it.moveToNext()) put(it.getString(0), DocumentsContract.buildDocumentUri(authority, it.getString(1)))
            }
        }
    }

    fun open(document: Uri): String = resolver.openInputStream(document)!!.use { it.reader().readText() }

    fun write(document: Uri, text: String, mode: String = "wt") =
        resolver.openOutputStream(document, mode)!!.use { it.write(text.toByteArray()) }
}

/** Tests that use the app like somebody in front of it. */
@OptIn(ExperimentalTestApi::class)
interface ScreenTests {
    val screen: ComposeTestRule

    fun waitFor(text: String) = screen.waitUntilAtLeastOneExists(hasText(text, substring = true), 10_000)
    fun waitUntilGone(text: String) = screen.waitUntilDoesNotExist(hasText(text), 10_000)
    fun tap(text: String) {
        waitFor(text)
        screen.onNodeWithText(text).performClick()
    }

    /** Returns what finds its text field, which is not made with Compose. */
    fun waitForEditor(name: String): Matcher<View> {
        val field = withContentDescription("Contents of $name")
        screen.waitUntil(10_000) { runCatching { onView(field).check { view, _ -> checkNotNull(view) } }.isSuccess }
        return field
    }
}

/** Waits until `condition` holds, while the app keeps running. */
fun eventually(what: String, seconds: Int = 10, condition: () -> Boolean) {
    val end = System.nanoTime() + seconds * 1_000_000_000L
    while (!condition()) {
        if (System.nanoTime() > end) fail("Waited in vain until $what")
        Thread.sleep(30)
    }
}

/** So that Android does not ask in the middle of a test. */
fun allowNotifications() {
    if (Build.VERSION.SDK_INT < 33) return
    val instrumentation = InstrumentationRegistry.getInstrumentation()
    instrumentation.uiAutomation.grantRuntimePermission(
        instrumentation.targetContext.packageName, Manifest.permission.POST_NOTIFICATIONS,
    )
}
