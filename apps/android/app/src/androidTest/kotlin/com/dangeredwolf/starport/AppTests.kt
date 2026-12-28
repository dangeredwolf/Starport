package com.dangeredwolf.starport

import android.content.Intent
import android.net.Uri
import android.os.Build
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.test.ExperimentalTestApi
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertIsOff
import androidx.compose.ui.test.assertIsOn
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.isEnabled
import androidx.compose.ui.test.junit4.createEmptyComposeRule
import androidx.compose.ui.test.longClick
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTextReplacement
import androidx.compose.ui.test.performTouchInput
import androidx.core.content.FileProvider
import androidx.test.core.app.ActivityScenario
import androidx.test.espresso.Espresso.onView
import androidx.test.espresso.action.ViewActions.typeTextIntoFocusedView
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.parseMode
import com.dangeredwolf.starport.documents.StarportDocuments
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.transfers.Staging
import com.dangeredwolf.starport.ui.FileActions
import com.dangeredwolf.starport.ui.MainActivity
import com.dangeredwolf.starport.ui.ShareActivity
import java.util.UUID
import kotlinx.coroutines.test.StandardTestDispatcher
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@OptIn(ExperimentalTestApi::class)
@RunWith(AndroidJUnit4::class)
class AppTests : ScreenTests {
    @get:Rule(order = 0)
    val on = TestServer()

    @get:Rule(order = 1)
    // Effects have to continue on the main thread, as in the app. By default they would do so on the core's own threads.
    override val screen = createEmptyComposeRule(StandardTestDispatcher())
    private lateinit var activity: ActivityScenario<MainActivity>

    @Before
    fun prepare() = allowNotifications()

    @After
    fun close() {
        if (::activity.isInitialized) activity.close()
    }

    private fun start(intent: Intent = MainActivity.open(on.app.context, on.server)) {
        activity = ActivityScenario.launch(intent)
    }

    @Test
    fun foldersOpenAndBackLeadsOut() {
        on.addFolder("site")
        on.add("site/index.html", "<p>")
        on.add("notes.txt")
        start()
        tap("site")
        waitFor("index.html")
        waitUntilGone("notes.txt")
        activity.onActivity { it.onBackPressedDispatcher.onBackPressed() }
        waitFor("notes.txt")
    }

    @Test
    fun serversCanBeRearranged() {
        val servers = on.app.servers
        val others = listOf("Second", "Third").map { SavedServer(name = it, host = "$it.example.com") }
        // Any that were there before stay in front of these.
        fun order() = servers.servers.value.map { it.title }.filter { it in listOf("Test Server", "Second", "Third") }
        try {
            others.forEach(servers::save)
            servers.pin(on.server, on.folder.child("pinned"))
            start(Intent(on.app.context, MainActivity::class.java))
            waitFor("Third")
            fun drag(name: String, onto: String, part: Float) {
                val row = screen.onNodeWithText(name)
                val target = screen.onNodeWithText(onto).fetchSemanticsNode().boundsInRoot
                val distance = target.top + target.height * part - row.fetchSemanticsNode().boundsInRoot.center.y
                row.performTouchInput {
                    down(center)
                    advanceEventTime(viewConfiguration.longPressTimeoutMillis + 100)
                    repeat(20) { moveBy(Offset(0f, distance / 20)) }
                    up()
                }
                screen.waitForIdle()
                screen.onNodeWithText("Edit").assertDoesNotExist()
            }
            drag("Third", "Second", 0.1f)
            assertEquals(listOf("Test Server", "Third", "Second"), order())
            // Along with the folder below it.
            drag("Test Server", "Second", 0.9f)
            assertEquals(listOf("Third", "Second", "Test Server"), order())
            val rows = listOf("Third", "Second", "Test Server", "pinned")
                .map { screen.onNodeWithText(it).fetchSemanticsNode().boundsInRoot.top }
            assertEquals(rows.sorted(), rows)

            // Without moving, there is a menu as before.
            screen.onNodeWithText("Second").performTouchInput { longClick() }
            waitFor("Edit")
        } finally {
            others.forEach { servers.remove(it.id) }
        }
    }

    @Test
    fun newFoldersAppear() {
        start()
        waitFor("This folder is empty")
        screen.onNodeWithContentDescription("Add").performClick()
        tap("New folder")
        waitFor("Create")
        screen.onNode(hasSetTextAction()).performTextInput("made here")
        tap("Create")
        waitFor("made here")
        eventually("the server has it") { on.names() == listOf("made here") }
    }

    @Test
    fun newSymbolicLink() {
        on.addFolder("folder")
        on.add("folder/file", "hello")
        start()
        waitFor("folder")
        screen.onNodeWithContentDescription("Add").performClick()
        tap("New symbolic link")
        waitFor("Create")
        screen.onNode(hasSetTextAction() and hasText("Name")).performTextInput("shortcut")
        screen.onNode(hasSetTextAction() and hasText("Target path")).performTextInput("folder/file")
        tap("Create")
        waitFor("shortcut")
        assertEquals("hello", on.read("shortcut"))
    }

    @Test
    fun permissionsCanBeChanged() {
        on.add("notes.txt")
        on.allow(parseMode("644")!!, "notes.txt")
        start()
        waitFor("notes.txt")
        fun edit() {
            screen.onNodeWithContentDescription("More about notes.txt").performClick()
            waitFor("Permissions")
            screen.onNodeWithText("Permissions").performScrollTo().performClick()
            waitFor("Permissions of “notes.txt”")
        }
        edit()
        screen.onNodeWithContentDescription("Group: Read").assertIsOn()
        screen.onNodeWithContentDescription("Group: Write").assertIsOff().performClick()
        waitFor("664")
        tap("Apply")
        eventually("the server has it") { on.permissions("notes.txt") == "rw-rw-r--" }

        waitUntilGone("Apply")
        edit()
        screen.onNode(hasSetTextAction()).performTextReplacement("60")
        screen.onNodeWithText("Apply").assertIsNotEnabled()
        screen.onNode(hasSetTextAction()).performTextReplacement("600")
        screen.onNodeWithContentDescription("Group: Read").assertIsOff()
        tap("Apply")
        eventually("the server has it") { on.permissions("notes.txt") == "rw-------" }
    }

    @Test
    fun deletingAsksFirst() {
        on.add("notes.txt")
        start()
        waitFor("notes.txt")
        screen.onNodeWithContentDescription("More about notes.txt").performClick()
        waitFor("Delete")
        // On a phone that lies on its side the menu is longer than the screen.
        screen.onNodeWithText("Delete").performScrollTo().performClick()
        waitFor("cannot be undone")
        assertEquals(listOf("notes.txt"), on.names())
        screen.onNodeWithText("Delete").performClick()
        eventually("it is gone") { on.names().isEmpty() }
        waitUntilGone("notes.txt")
    }

    @Test
    fun filesCanGoToAnotherServer() {
        on.addFolder("there")
        on.add("notes.txt", "hello")
        val other = on.server.copy(
            id = UUID.randomUUID().toString(), name = "Other Server", folder = on.folder.child("there").text,
        )
        on.app.servers.save(other)
        try {
            start()
            waitFor("notes.txt")
            screen.onNodeWithContentDescription("More about notes.txt").performClick()
            waitFor("Copy to server")
            screen.onNodeWithText("Copy to server").performScrollTo().performClick()
            tap("Other Server")
            waitFor("No folders")
            waitFor("Copy here")
            tap("Move here")
            eventually("it is there") { on.names("there") == listOf("notes.txt") }
            eventually("it is gone from here") { on.names() == listOf("there") }
            waitUntilGone("notes.txt")
            assertEquals("hello", on.read("there/notes.txt"))
        } finally {
            on.app.connections.all.value.filter { it.server.id == other.id }.forEach(on.app.connections::close)
            on.app.servers.remove(other.id)
        }
    }

    @Test
    fun textCanBeEditedAndConflictsAreAskedAbout() {
        on.add("nginx.conf", "root /srv;\n")
        start()
        tap("nginx.conf")
        val field = waitForEditor("nginx.conf")
        onView(field).perform(typeTextIntoFocusedView("# one "))
        tap("Save")
        eventually("the server has it") { on.read("nginx.conf") == "# one root /srv;\n" }
        on.add("nginx.conf", "theirs")
        onView(field).perform(typeTextIntoFocusedView("two "))
        tap("Save")
        waitFor("was changed on the server")
        assertEquals("theirs", on.read("nginx.conf"))
        tap("Keep both")
        eventually("both are there") { on.names().size == 2 }
        assertEquals("theirs", on.read("nginx.conf"))
    }

    @Test
    fun otherAppsMayEditWhatIsOpenedInThem() {
        on.add("notes.txt", "a line of mine\n")
        val document = StarportDocuments.uri(
            on.app.context, on.server, FileItem(on.folder.child("notes.txt"), "notes.txt", EntryKind.FILE),
        )
        start()
        activity.onActivity {
            val editors = FileActions.chooser(it, document)
                .getParcelableArrayExtra(Intent.EXTRA_INITIAL_INTENTS)!!.map { editor -> editor as Intent }
            it.startActivity(editors.first { editor -> "stranger" in editor.component!!.className })
        }
        eventually("the server has it") { on.read("notes.txt") == "a line of mine\na line by a stranger\n" }
    }

    @Test
    fun linksToKnownServersLeadToTheirFolder() {
        on.addFolder("site")
        on.add("site/index.html", "<p>")
        on.add("notes.txt")
        // This one starts in the home folder, unlike the server in the list.
        val address = on.server.run { "sftp://$user@$host:$port/~/${on.folder.displayName}/site" }
        start(Intent(Intent.ACTION_VIEW, Uri.parse(address)).setClass(on.app.context, MainActivity::class.java))
        waitFor("index.html")
        waitUntilGone("notes.txt")
    }

    @Test
    fun linksToUnknownServersAreShownFirst() {
        start(
            Intent(Intent.ACTION_VIEW, Uri.parse("sftp://someone@example.invalid/srv"))
                .setClass(on.app.context, MainActivity::class.java),
        )
        waitFor("example.invalid")
        waitFor("someone")
        assertTrue(on.app.connections.all.value.none { it.server.host == "example.invalid" })
    }

    @Test
    fun aKeyCanBeChosenForAServer() {
        start(
            Intent(Intent.ACTION_VIEW, Uri.parse("sftp://someone@example.invalid/srv"))
                .setClass(on.app.context, MainActivity::class.java),
        )
        waitFor("Starport will use your default SSH key when connecting")
        screen.onNodeWithText("Automatic").performScrollTo().performClick()
        tap(on.app.keys.keys.value.first().name)
        waitFor("Starport will use this SSH key when connecting")
    }

    @Test
    fun aKeyCanBeAddedFromTheFormOfAServer() {
        val known = on.app.keys.keys.value.map { it.id }.toSet()
        try {
            start(
                Intent(Intent.ACTION_VIEW, Uri.parse("sftp://someone@example.invalid/srv"))
                    .setClass(on.app.context, MainActivity::class.java),
            )
            waitFor("example.invalid")
            screen.onNodeWithText("Automatic").performScrollTo().performClick()
            tap("Add SSH key…")
            waitUntilGone("example.invalid")
            waitFor("SSH keys")
            val added = on.app.keys.generate("From the form")
            waitFor(added.name)
            activity.onActivity { it.onBackPressedDispatcher.onBackPressed() }
            // What was filled in is still there, and the new key is chosen.
            waitFor("example.invalid")
            waitFor("someone")
            waitFor(added.name)
            waitFor("Starport will use this SSH key when connecting")
        } finally {
            on.app.keys.keys.value.filter { it.id !in known }.forEach(on.app.keys::remove)
        }
    }

    /** From Android 15 on, the system turns such apps away before they get here. */
    @Test
    fun othersCannotHaveStarportUploadItsOwnFiles() {
        assumeTrue(Build.VERSION.SDK_INT < 35)
        val context = on.app.context
        val staging = Staging(context)
        try {
            val file = staging.place("own.txt").apply { writeText("own") }
            val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", file)
            val send = Intent(Intent.ACTION_SEND).setClass(context, ShareActivity::class.java).setType("text/plain")
                .putExtra(Intent.EXTRA_STREAM, uri).putExtra(Intent.EXTRA_SHORTCUT_ID, on.server.id)
            fun upload() {
                screen.waitUntilAtLeastOneExists(hasText("Upload here") and isEnabled(), 10_000)
                screen.onNodeWithText("Upload here").performClick()
            }
            ActivityScenario.launch<ShareActivity>(send).use {
                upload()
                waitFor("The file cannot be read")
                assertEquals(emptyList<String>(), on.names())
            }
            // It is fine once Starport has shared it.
            FileActions.shareIntent(context, listOf(file))
            ActivityScenario.launch<ShareActivity>(send).use {
                upload()
                eventually("the server has it") { on.names() == listOf("own.txt") }
            }
        } finally {
            staging.remove()
        }
    }
}
