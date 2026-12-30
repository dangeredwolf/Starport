package com.dangeredwolf.starport.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.MediumFlexibleTopAppBar
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.localized

/** The servers that the user has saved, with the folders that are pinned there, and those that are only in use for now. */
@Composable
fun ServersScreen(
    nav: Navigator, isAlone: Boolean, current: Folder?, snackbars: SnackbarHostState,
    /** `null` for a new one. */
    onEdit: (SavedServer?) -> Unit,
) {
    val stage = LocalStage.current
    val app = stage.app
    val saved by app.servers.servers.collectAsStateWithLifecycle()
    val connections by app.connections.all.collectAsStateWithLifecycle()
    val list = rememberLazyListState()
    val drag = rememberServerDrag(list, saved)
    val servers = drag.arrange(saved) + connections.map { it.server }.filter { open -> saved.none { it.id == open.id } }
    val pinned by app.servers.pinned.collectAsStateWithLifecycle()
    // Without a folder, it is the server itself.
    val rows = servers.flatMap { server -> listOf(server to null) + pinned[server.id].orEmpty().map { server to it } }
    val isCurrentPinned = current?.path in pinned[current?.server?.id].orEmpty()
    var removing by remember { mutableStateOf<SavedServer?>(null) }
    val scrolling = TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    val isAtTop by remember { derivedStateOf { list.firstVisibleItemIndex == 0 } }

    Scaffold(
        Modifier.nestedScroll(scrolling.nestedScrollConnection),
        topBar = {
            MediumFlexibleTopAppBar(
                { Text("Starport") },
                actions = {
                    TransfersButton(nav.showTransfers)
                    ActionButton(R.drawable.ic_settings, localized(R.string.settings)) { nav.open(Settings) }
                },
                colors = barColors(), scrollBehavior = scrolling,
            )
        },
        snackbarHost = { if (isAlone) SnackbarHost(snackbars) },
        floatingActionButton = {
            if (servers.isNotEmpty()) ExtendedFloatingActionButton(
                text = { Text(localized(R.string.connect)) }, icon = { Symbol(R.drawable.ic_add, label = localized(R.string.connect_to_server)) },
                onClick = { onEdit(null) }, expanded = isAtTop,
            )
        },
        containerColor = backdrop,
    ) { padding ->
        if (servers.isEmpty()) return@Scaffold EmptyState(
            R.drawable.ic_server, localized(R.string.welcome_to_starport), Modifier.fillMaxSize().padding(padding),
        ) {
            Button({ onEdit(null) }, Modifier.padding(top = 8.dp)) { ButtonLabel(R.drawable.ic_add, localized(R.string.connect_to_server)) }
        }
        LazyColumn(
            Modifier.fillMaxSize().dragsServers(drag, saved, app.servers::move), list,
            PaddingValues(12.dp, padding.calculateTopPadding() + 4.dp, 12.dp, padding.calculateBottomPadding() + 96.dp),
        ) {
            itemsIndexed(rows, key = { _, (server, folder) -> ServerRowKey(server.id, folder?.encoded) }) {
                index, (server, folder) ->
                val isShown = !isAlone && server.id == current?.server?.id
                val motion = if (server.id == drag.server) Modifier.dragged(drag) else Modifier.animateItem()
                if (folder != null) {
                    PinnedRow(
                        server, folder, index, rows.size, isCurrent = isShown && folder == current?.path, motion,
                        onOpen = { nav.switchTo(Folder(server, folder)) }, onUnpin = { app.servers.unpin(server, folder) },
                    )
                    return@itemsIndexed
                }
                val connection = connections.firstOrNull { it.server.id == server.id }
                val place = saved.indexOfFirst { it.id == server.id }
                ServerRow(
                    server, index, rows.size, isSaved = place >= 0, isConnected = connection != null,
                    isCurrent = isShown && !isCurrentPinned, isDragged = server.id == drag.server, motion,
                    onMoveUp = { app.servers.move(server.id, place - 1) }.takeIf { place > 0 },
                    onMoveDown = { app.servers.move(server.id, place + 1) }.takeIf { place in 0..<saved.lastIndex },
                    onOpen = { nav.switchTo(server) }, onEdit = { onEdit(server) }, onRemove = { removing = server },
                    onKeep = { app.servers.save(server) },
                    onDisconnect = { connection?.let(app.connections::close) },
                )
            }
        }
    }

    removing?.let { server ->
        ConfirmDialog(
            localized(R.string.remove_question, server.title), localized(R.string.files_on_the_server_wont_change), localized(R.string.remove),
            onDismiss = { removing = null },
        ) {
            removing = null
            stage.attempt(localized(R.string.could_not_save_the_list_of)) {
                if (!app.servers.mayChange(server.id, null, app.dialogs)) return@attempt
                app.connections[server.id]?.let(app.connections::close)
                app.servers.remove(server.id)
            }
        }
    }
}

@Composable
private fun ServerRow(
    server: SavedServer, index: Int, count: Int, isSaved: Boolean, isConnected: Boolean, isCurrent: Boolean,
    isDragged: Boolean, modifier: Modifier,
    /** `null` if there is nothing on that side. */
    onMoveUp: (() -> Unit)?, onMoveDown: (() -> Unit)?,
    onOpen: () -> Unit, onEdit: () -> Unit, onRemove: () -> Unit, onKeep: () -> Unit, onDisconnect: () -> Unit,
) {
    var isMenuOpen by remember { mutableStateOf(false) }
    // Both start by holding the row.
    LaunchedEffect(isDragged) { if (isDragged) isMenuOpen = false }
    // For those who cannot drag it.
    val moves = listOf(R.string.move_up to onMoveUp, R.string.move_down to onMoveDown).mapNotNull { (label, move) ->
        move?.let { CustomAccessibilityAction(localized(label)) { it(); true } }
    }
    val colors = MaterialTheme.colorScheme
    SegmentedListItem(
        selected = isCurrent, onClick = onOpen, shapes = ListItemDefaults.segmentedShapes(index, count),
        modifier = modifier.segmentGap(index, count)
            .semantics {
                if (isConnected) stateDescription = localized(R.string.connected)
                customActions = moves
            },
        onLongClick = { isMenuOpen = true }, onLongClickLabel = localized(R.string.more),
        leadingContent = {
            val tint = server.tint
            Surface(
                Modifier.size(40.dp), MaterialTheme.shapes.medium,
                if (isConnected) tint ?: colors.primary else tint?.copy(alpha = 0.16f) ?: colors.secondaryContainer,
                if (isConnected) tint?.let { colors.surface } ?: colors.onPrimary else tint ?: colors.onSecondaryContainer,
            ) { Box(contentAlignment = Alignment.Center) { Symbol(server.symbol, Modifier.size(22.dp)) } }
        },
        supportingContent = server.subtitle.takeIf { it != server.title }?.let {
            { Text(it, maxLines = 1, overflow = TextOverflow.MiddleEllipsis) }
        },
        trailingContent = {
            Box {
                ActionButton(R.drawable.ic_more_vert, localized(R.string.more_about, server.title)) { isMenuOpen = true }
                DropdownMenu(isMenuOpen, { isMenuOpen = false }) {
                    @Composable
                    fun Entry(text: String, icon: Int, isDestructive: Boolean = false, action: () -> Unit) =
                        MenuEntry(text, icon, isDestructive = isDestructive) {
                            isMenuOpen = false
                            action()
                        }
                    if (isSaved) Entry(localized(R.string.edit), R.drawable.ic_edit, action = onEdit)
                    else Entry(localized(R.string.keep_in_list), R.drawable.ic_save, action = onKeep)
                    if (isConnected) Entry(localized(R.string.disconnect), R.drawable.ic_disconnect, action = onDisconnect)
                    if (isSaved) Entry(localized(R.string.remove), R.drawable.ic_delete, isDestructive = true, onRemove)
                }
            }
        },
        colors = rowColors(),
    ) { Text(server.title, maxLines = 1, overflow = TextOverflow.Ellipsis) }
}

@Composable
private fun PinnedRow(
    server: SavedServer, folder: ServerPath, index: Int, count: Int, isCurrent: Boolean, modifier: Modifier,
    onOpen: () -> Unit, onUnpin: () -> Unit,
) {
    val context = LocalContext.current
    var isMenuOpen by remember { mutableStateOf(false) }
    SegmentedListItem(
        selected = isCurrent, onClick = onOpen, shapes = ListItemDefaults.segmentedShapes(index, count),
        modifier = modifier.segmentGap(index, count)
            .semantics { stateDescription = localized(R.string.on, server.title) },
        onLongClick = { isMenuOpen = true }, onLongClickLabel = localized(R.string.more),
        leadingContent = {
            // Below the name of the server.
            Box(Modifier.padding(start = 40.dp)) { Symbol(R.drawable.ic_folder, Modifier.size(22.dp)) }
        },
        trailingContent = {
            Box {
                ActionButton(R.drawable.ic_more_vert, localized(R.string.more_about, folder.displayName)) { isMenuOpen = true }
                DropdownMenu(isMenuOpen, { isMenuOpen = false }) {
                    MenuEntry(localized(R.string.copy_address), R.drawable.ic_link) {
                        isMenuOpen = false
                        copyText(context, server.address(folder))
                    }
                    MenuEntry(localized(R.string.unpin_folder), R.drawable.ic_pin) {
                        isMenuOpen = false
                        onUnpin()
                    }
                }
            }
        },
        colors = rowColors(),
    ) { Text(folder.displayName, maxLines = 1, overflow = TextOverflow.Ellipsis) }
}
