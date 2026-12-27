package com.dangeredwolf.starport

import android.content.Intent
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.junit4.createEmptyComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextReplacement
import androidx.test.core.app.ActivityScenario
import androidx.test.espresso.Espresso.onView
import androidx.test.espresso.action.ViewActions.typeTextIntoFocusedView
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.Scheme
import com.dangeredwolf.starport.core.SecretPurpose
import com.dangeredwolf.starport.core.parseMode
import com.dangeredwolf.starport.documents.StarportDocuments
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.app
import com.dangeredwolf.starport.model.cancellable
import com.dangeredwolf.starport.model.key
import com.dangeredwolf.starport.model.makeFolder
import com.dangeredwolf.starport.model.run
import com.dangeredwolf.starport.model.setModes
import com.dangeredwolf.starport.model.version
import com.dangeredwolf.starport.ui.MainActivity
import java.io.File
import java.io.FileNotFoundException
import java.net.Socket
import java.util.UUID
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** Somebody on the SSH server in tests/servers, as nobody can use sudo on this computer without a password. */
@RunWith(AndroidJUnit4::class)
class SudoTests : ScreenTests {
    @get:Rule
    override val screen = createEmptyComposeRule()
    private val app: AppModel = InstrumentationRegistry.getInstrumentation().targetContext.app
    private val login = SecretPurpose.Password("alice", "127.0.0.1", PORT.toUShort(), Scheme.SFTP)
    private val server = SavedServer(name = "Real Server", host = "127.0.0.1", port = PORT, user = "alice", folder = "/srv")
    private val name = "android-${UUID.randomUUID().toString().take(8)}"
    private lateinit var other: Connection
    private var activity: ActivityScenario<MainActivity>? = null

    @Before
    fun prepare() {
        // Forwarding a port works even if nobody listens on the other side, but then nobody says anything.
        val isThere = runCatching {
            Socket("127.0.0.1", PORT).use { socket ->
                socket.soTimeout = 5000
                socket.getInputStream().read() == 'S'.code
            }
        }.getOrDefault(false)
        assumeTrue("needs tests/servers", isThere)
        allowNotifications()
        app.vault[login.key] = "wonderland"
        // So that the app knows it already.
        other = Connection(server, app, Trusting)
        runBlocking { other.contents(ServerPath("/srv")) }
        app.servers.save(server)
    }

    @After
    fun tidy() {
        activity?.close()
        if (!::other.isInitialized) return
        app.connections.sudo?.close()
        app.connections.all.value.filter { it.server.id == server.id }.forEach(app.connections::close)
        app.servers.remove(server.id)
        app.vault[login.key] = null
        other.close()
    }

    private fun create(what: String, name: String) {
        screen.onNodeWithContentDescription("Add").performClick()
        tap(what)
        waitFor("Create")
        screen.onNode(hasSetTextAction()).performTextReplacement(name)
        tap("Create")
    }

    private fun delete(name: String) {
        screen.onNodeWithContentDescription("More about $name").performClick()
        waitFor("Delete")
        screen.onNodeWithText("Delete").performScrollTo().performClick()
        waitFor("cannot be undone")
        screen.onNodeWithText("Delete").performClick()
    }

    private fun names(): List<String> = runBlocking { other.contents(ServerPath("/srv"), fresh = true).map { it.name } }

    @Test
    fun whatIsRefusedEntersSudoModeAndStaysInIt() {
        val intent: Intent = MainActivity.open(app.context, server)
        activity = ActivityScenario.launch(intent)
        waitFor("test")

        create("New folder", name)
        waitFor("Enter sudo mode?")
        waitFor("Creating “/srv/$name” requires elevated permissions.")
        assertNull(app.connections.sudo)
        tap("Enter sudo mode")
        waitFor(name)
        waitFor("Sudo mode · Exit")
        val elevated = checkNotNull(app.connections.sudo)

        // In there as well, and after coming back. Nobody is asked again.
        tap(name)
        waitFor("This folder is empty")
        create("New text file", "notes.txt")
        val field = waitForEditor("notes.txt")
        onView(field).perform(typeTextIntoFocusedView("as root"))
        tap("Save")
        waitUntilGone("Edited")
        screen.onNodeWithContentDescription("Close").performClick()
        waitFor("notes.txt")
        activity!!.onActivity { it.onBackPressedDispatcher.onBackPressed() }
        waitFor("test")
        assertSame(elevated, app.connections.sudo)

        // It is over once the user says so, and then what is refused asks again.
        tap("Sudo mode · Exit")
        waitUntilGone("Sudo mode · Exit")
        assertNull(app.connections.sudo)
        waitFor(name)
        delete(name)
        waitFor("Deleting “$name” requires elevated permissions.")
        assertTrue(name in names())
        tap("Enter sudo mode")
        eventually("it is gone") { name !in names() }
        waitUntilGone(name)
        waitFor("Sudo mode · Exit")
        eventually("nothing is left to say") { app.transfers.transfers.none { it.problems.isNotEmpty() } }

        // Those who do not want to are not told more than they know.
        tap("Sudo mode · Exit")
        waitUntilGone("Sudo mode · Exit")
        create("New folder", name)
        waitFor("Enter sudo mode?")
        tap("Cancel")
        waitUntilGone("Enter sudo mode?")
        assertNull(app.connections.sudo)
        assertFalse(name in names())
    }

    @Test
    fun otherAppsCanOpenWhatWasOpenedInSudoMode() {
        val elevated = runBlocking {
            cancellable { other.session.prepareSudo(it) }.use { prompt ->
                other.elevated(cancellable { prompt.confirm("wonderland", false, it) })
            }
        }
        app.connections.sudo = elevated
        val folder = ServerPath("/srv").child(name)
        val path = folder.child("secret.txt")
        val local = File(app.context.cacheDir, name)
        fun put(text: String, expected: String?) = runBlocking {
            local.writeText(text)
            elevated.session.store(local.path, path.remote, expected).run()
        }
        fun onServer(): String = runBlocking {
            elevated.session.fetch(path.remote, local.path).run()
            local.readText()
        }
        val resolver = app.context.contentResolver
        val document = StarportDocuments.uri(app.context, server, FileItem(path, "secret.txt", EntryKind.FILE))
        fun read() = resolver.openInputStream(document)!!.use { it.reader().readText() }
        try {
            // Without permission to enter the folder, nothing in it can even be looked at.
            runBlocking {
                elevated.session.makeFolder(folder)
                elevated.session.setModes(listOf(folder), checkNotNull(parseMode("700")))
            }
            put("one", null)
            assertThrows(FileNotFoundException::class.java) { read() }

            // Once the user has opened it, other apps get it, also if it is not the same any more.
            runBlocking { app.edits.prepare(elevated, path) }
            assertEquals("one", read())
            put("number two", runBlocking { elevated.session.version(path) })
            assertEquals("number two", read())
            resolver.openOutputStream(document, "wt")!!.use { it.write("three".toByteArray()) }
            eventually("it is uploaded") { onServer() == "three" }
            eventually("nothing is pending") { app.edits.pending.value.none { it.server.isSameConnection(server) } }

            // It is over as soon as sudo mode is.
            app.connections.sudo = null
            assertThrows(FileNotFoundException::class.java) { read() }
        } finally {
            app.connections.sudo = null
            runBlocking { runCatching { elevated.session.deleteEntry(folder.remote, EntryKind.DIRECTORY).run() } }
            elevated.gone(folder, isFolder = true)
            elevated.close()
            local.delete()
        }
    }

    private companion object {
        const val PORT = 2125
    }
}
