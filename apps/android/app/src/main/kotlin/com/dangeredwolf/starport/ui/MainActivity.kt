package com.dangeredwolf.starport.ui

import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.view.KeyEvent
import android.view.KeyboardShortcutGroup
import android.view.KeyboardShortcutInfo
import android.view.Menu
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.adaptive.currentWindowAdaptiveInfoV2
import androidx.compose.material3.adaptive.layout.calculatePaneScaffoldDirective
import androidx.compose.material3.adaptive.navigation.BackNavigationBehavior
import androidx.compose.material3.adaptive.navigation3.ListDetailSceneStrategy
import androidx.compose.material3.adaptive.navigation3.rememberListDetailSceneStrategy
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.navigation3.rememberViewModelStoreNavEntryDecorator
import androidx.navigation3.runtime.entryProvider
import androidx.navigation3.runtime.rememberNavBackStack
import androidx.navigation3.runtime.rememberSaveableStateHolderNavEntryDecorator
import androidx.navigation3.ui.NavDisplay
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.localized
import kotlinx.coroutines.channels.Channel

class MainActivity : ComponentActivity() {
    private val stage: Stage by viewModels()

    /** What was asked for from outside, until it can be shown. */
    private val requests = Channel<Intent>(Channel.BUFFERED)

    override fun onCreate(savedInstanceState: Bundle?) {
        installSplashScreen()
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (savedInstanceState == null) requests.trySend(intent)
        setContent {
            StarportTheme {
                CompositionLocalProvider(LocalStage provides stage) {
                    Surface(Modifier.fillMaxSize(), color = backdrop) { MainScreen(stage, requests) }
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        requests.trySend(intent)
    }

    // Only what nothing else had a use for gets here.
    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean = stage.handle(event) || super.onKeyDown(keyCode, event)

    override fun onProvideKeyboardShortcuts(data: MutableList<KeyboardShortcutGroup>, menu: Menu?, deviceId: Int) {
        super.onProvideKeyboardShortcuts(data, menu, deviceId)
        val control = KeyEvent.META_CTRL_ON
        fun group(name: String, vararg keys: Triple<String, Int, Int>) =
            data.add(KeyboardShortcutGroup(name, keys.map { KeyboardShortcutInfo(it.first, it.second, it.third) }))
        group(
            localized(R.string.folders),
            Triple(localized(R.string.search), KeyEvent.KEYCODE_F, control),
            Triple(localized(R.string.select_all), KeyEvent.KEYCODE_A, control),
            Triple(localized(R.string.new_folder), KeyEvent.KEYCODE_N, control or KeyEvent.META_SHIFT_ON),
            Triple(localized(R.string.download), KeyEvent.KEYCODE_D, control),
            Triple(localized(R.string.info), KeyEvent.KEYCODE_I, control),
            Triple(localized(R.string.refresh), KeyEvent.KEYCODE_R, control),
            Triple(localized(R.string.rename), KeyEvent.KEYCODE_F2, 0),
            Triple(localized(R.string.delete), KeyEvent.KEYCODE_FORWARD_DEL, 0),
            Triple(localized(R.string.enclosing_folder), KeyEvent.KEYCODE_DEL, 0),
        )
        group(
            localized(R.string.text),
            Triple(localized(R.string.save), KeyEvent.KEYCODE_S, control),
            Triple(localized(R.string.find), KeyEvent.KEYCODE_F, control),
        )
    }

    companion object {
        const val OPEN_SERVER = "com.dangeredwolf.starport.OPEN_SERVER"
        const val SHOW_TRANSFERS = "com.dangeredwolf.starport.SHOW_TRANSFERS"

        /** The identity of one, or nothing if Starport does not know which. */
        const val SERVER = "server"

        fun open(context: Context, server: SavedServer): Intent =
            Intent(context, MainActivity::class.java).setAction(OPEN_SERVER).putExtra(SERVER, server.id)
    }
}

@Composable
private fun MainScreen(stage: Stage, requests: Channel<Intent>) {
    val app = stage.app
    val stack = rememberNavBackStack(Servers)
    var showsTransfers by rememberSaveable { mutableStateOf(false) }
    var form by remember { mutableStateOf<ServerFormState?>(null) }
    val nav = remember(stack) { Navigator(stack, app) { showsTransfers = true } }
    DisposableEffect(nav) { onDispose { nav.end() } }
    LaunchedEffect(nav.sudo) { nav.watchSudo() }
    LaunchedEffect(nav) {
        app.transfers.ended.collect { transfer ->
            stage.attempt(localized(R.string.could_not_enter_sudo_mode)) { nav.offerSudo(transfer, stage) }
        }
    }
    val snackbars = remember { SnackbarHostState() }
    val connections by app.connections.all.collectAsStateWithLifecycle()

    LaunchedEffect(requests) {
        for (intent in requests) when (intent.action) {
            MainActivity.SHOW_TRANSFERS -> showsTransfers = true
            MainActivity.OPEN_SERVER -> intent.getStringExtra(MainActivity.SERVER)?.let { app.servers[it] }?.let { nav.switchTo(it) }
            Intent.ACTION_VIEW -> {
                val server = app.servers.serverFor(intent.dataString.orEmpty())
                val saved = server?.let { app.servers[it.id] }
                when {
                    server == null -> stage.say(localized(R.string.starport_cannot_open_this_address))
                    // Links can come from anywhere, so nothing happens before the user has seen where they lead.
                    saved == null -> form = ServerFormState(server, isSaved = false, app.servers)
                    else -> nav.switchTo(saved, server.folder)
                }
            }
        }
    }
    // Disconnecting leads back to the list, wherever that was done.
    LaunchedEffect(connections) {
        stack.filterIsInstance<Folder>().map { it.server.id }.distinct()
            .filter { id -> connections.none { it.server.id == id } }
            // After Android has ended the app, they are only not connected yet.
            .filter { it in seen }.forEach(nav::leave)
        seen += connections.map { it.server.id }
    }

    val directive = calculatePaneScaffoldDirective(currentWindowAdaptiveInfoV2())
    val isAlone = directive.maxHorizontalPartitions < 2
    NavDisplay(
        backStack = stack,
        onBack = nav::back,
        entryDecorators = listOf(rememberSaveableStateHolderNavEntryDecorator(), rememberViewModelStoreNavEntryDecorator()),
        sceneStrategies = listOf(
            // Folders lead to more folders, and going back should not skip any.
            rememberListDetailSceneStrategy(
                backNavigationBehavior = BackNavigationBehavior.PopLatest,
                directive = directive.copy(defaultPanePreferredWidth = 340.dp),
            )
        ),
        entryProvider = entryProvider {
            entry<Servers>(metadata = ListDetailSceneStrategy.listPane(detailPlaceholder = {
                Surface(Modifier.fillMaxSize(), color = backdrop) {
                    EmptyState(R.drawable.ic_folder, localized(R.string.no_server_open))
                }
            })) {
                val current = stack.filterIsInstance<Folder>().lastOrNull()
                ServersScreen(nav, isAlone, current, snackbars) { form = ServerFormState(it, isSaved = it != null, app.servers) }
            }
            entry<Folder>(metadata = ListDetailSceneStrategy.detailPane()) { FolderScreen(it, nav, isAlone, snackbars) }
            entry<Editor> { EditorScreen(it, nav, snackbars) }
            entry<Settings> { SettingsScreen(nav, snackbars) }
            entry<Keys> { KeysScreen(nav, snackbars) }
            entry<Key> { KeyScreen(it.id, nav, snackbars) }
        },
    )

    if (showsTransfers) TransfersSheet(nav) { showsTransfers = false }
    nav.sudoQuestion?.let { SudoDialog(it) }
    // It would cover the keys, so it comes back after them.
    val isAddingKey = form?.knownKeys != null && nav.current.let { it is Keys || it is Key }
    form?.takeIf { !isAddingKey }?.let { request ->
        ServerForm(request, { form = null }, { nav.open(Keys) }) { server, isKept ->
            form = null
            stage.attempt(localized(R.string.could_not_save_the_list_of)) {
                if (isKept) {
                    if (!app.servers.mayChange(server.id, server, app.dialogs)) {
                        // With what was entered, which may have been a lot.
                        form = request
                        return@attempt
                    }
                    app.servers.save(server)
                }
                if (!request.isSaved) nav.switchTo(server)
                // What it looks like or where it starts is no reason to stop what is going on.
                else app.connections[server.id]?.takeUnless { it.leadsTo(server) }?.let(app.connections::close)
            }
        }
    }
    BusyDialog(stage)
    Messages(stage, snackbars)
    QuestionHost(app)
}

/** Servers that were connected since the app was started. */
private val seen = mutableSetOf<String>()
