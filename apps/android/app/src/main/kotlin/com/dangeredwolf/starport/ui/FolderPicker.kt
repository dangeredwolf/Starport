package com.dangeredwolf.starport.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.material3.Button
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.Failure
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerColor
import com.dangeredwolf.starport.model.ServerIcon
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.isCancellation
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.makeFolder
import com.dangeredwolf.starport.model.reason
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

@Composable
fun FolderPicker(
    server: SavedServer, start: ServerPath?, action: String, onDismiss: () -> Unit,
    isAllowed: (ServerPath) -> Boolean = { true },
    other: Pair<String, (ServerPath, Connection) -> Unit>? = null,
    onPick: (ServerPath, Connection) -> Unit,
) {
    val app = LocalStage.current.app
    val connection = remember(server) { app.connections.open(server) }
    var path by remember { mutableStateOf(start) }
    var folders by remember { mutableStateOf<List<FileItem>?>(null) }
    var error by remember { mutableStateOf<Throwable?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    var isNaming by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    val snackbars = remember { SnackbarHostState() }

    LaunchedEffect(path, attempt) {
        error = null
        folders = null
        suspend fun show(items: List<FileItem>) {
            folders = withContext(Dispatchers.Default) {
                val isShown = { item: FileItem -> app.preferences.showsHiddenFiles || !item.isHidden }
                app.preferences.order.sort(items.filter { (it.isFolder || it.kind == EntryKind.SYMLINK) && isShown(it) })
            }
        }
        try {
            val folder = path ?: connection.startFolder().also { path = it }
            connection.lastKnownContents(folder)?.let { show(it) }
            show(connection.contents(folder))
        } catch (failure: Exception) {
            if (failure !is CancellationException) error = failure
        }
    }

    val current = path
    val canGoUp = current != null && !current.isRoot
    val goUp = { path = current?.parent }
    val canPick = current != null && !connection.isTopList(current)
    Panel(
        if (current == null || current.isRoot) server.title else current.displayName,
        onClose = { if (canGoUp) goUp() else onDismiss() },
        closeIcon = if (canGoUp) R.drawable.ic_arrow_back else R.drawable.ic_close,
        closeLabel = localized(if (canGoUp) R.string.up else R.string.cancel),
        actions = {
            if (canPick) ActionButton(R.drawable.ic_new_folder, localized(R.string.new_folder)) { isNaming = true }
        },
        snackbarHost = { SnackbarHost(snackbars) },
        bottomBar = {
            Row(
                Modifier.fillMaxWidth().navigationBarsPadding().padding(16.dp, 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                TextButton(onDismiss) { Text(localized(R.string.cancel)) }
                Box(Modifier.weight(1f))
                val choice = current?.takeIf { canPick && folders != null && isAllowed(it) }
                other?.let { (label, pick) ->
                    TextButton({ choice?.let { pick(it, connection) } }, enabled = choice != null) { Text(label) }
                }
                Button({ choice?.let { onPick(it, connection) } }, enabled = choice != null) { Text(action) }
            }
        },
    ) { padding ->
        val inside = Modifier.fillMaxSize().padding(padding)
        val shown = folders
        val problem = error
        when {
            problem != null -> {
                val failure = Failure.of(problem, server, app)
                EmptyState(R.drawable.ic_cloud_off, failure.title, inside, failure.detail, isProblem = true) {
                    Button({ attempt++ }) { Text(localized(R.string.try_again)) }
                }
            }
            shown == null -> Box(inside) { Loading() }
            shown.isEmpty() -> EmptyState(R.drawable.ic_folder, localized(R.string.no_folders), inside)
            else -> LazyColumn(
                contentPadding = PaddingValues(
                    12.dp, padding.calculateTopPadding() + 4.dp, 12.dp, padding.calculateBottomPadding() + 12.dp,
                ),
            ) {
                itemsIndexed(shown, key = { _, item -> item.key }) { index, item ->
                    GroupRow(
                        index, shown.size, item.name, Modifier.animateItem(),
                        icon = if (item.isFolder) R.drawable.ic_folder else R.drawable.ic_link,
                    ) { path = item.path }
                }
            }
        }
    }
    if (isNaming) NameDialog(localized(R.string.new_folder), localized(R.string.create), onDismiss = { isNaming = false }) { name ->
        isNaming = false
        val parent = path ?: return@NameDialog
        scope.launch {
            try {
                connection.session.makeFolder(parent.child(name))
                connection.changed(parent)
                path = parent.child(name)
            } catch (failure: Exception) {
                if (!failure.isCancellation) snackbars.showSnackbar(localized(R.string.could_not_create_the_folder_because, failure.reason))
            }
        }
    }
}

@Composable
fun ServerPicker(
    servers: List<SavedServer>, onDismiss: () -> Unit, title: String = localized(R.string.upload_to), onPick: (SavedServer) -> Unit,
) = Panel(title, onDismiss) { padding ->
    if (servers.isEmpty()) EmptyState(
        R.drawable.ic_server, localized(R.string.no_servers), Modifier.fillMaxSize().padding(padding),
        localized(R.string.open_starport_and_connect_to_a),
    ) else LazyColumn(
        contentPadding = PaddingValues(12.dp, padding.calculateTopPadding() + 4.dp, 12.dp, padding.calculateBottomPadding() + 12.dp),
    ) {
        itemsIndexed(servers, key = { _, server -> server.id }) { index, server ->
            GroupRow(
                index, servers.size, server.title, detail = server.subtitle.takeIf { it != server.title },
                icon = server.symbol, iconTint = server.tint,
            ) { onPick(server) }
        }
    }
}

/** The one that is right for the theme. */
val ServerColor.tint: Color
    @Composable get() = if (isSystemInDarkTheme()) onDark else onLight

/** `null` for the usual one. */
val SavedServer.tint: Color?
    @Composable get() = ServerColor.of(iconColor)?.tint

val SavedServer.symbol: Int
    get() = ServerIcon.of(icon)?.symbol ?: if (kind.isS3) R.drawable.ic_bucket else R.drawable.ic_server
