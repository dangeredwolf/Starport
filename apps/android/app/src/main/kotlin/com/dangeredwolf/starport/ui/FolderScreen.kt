package com.dangeredwolf.starport.ui

import android.content.Intent
import android.provider.Settings
import android.view.KeyEvent
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.calculateEndPadding
import androidx.compose.foundation.layout.calculateStartPadding
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.itemsIndexed
import androidx.compose.foundation.lazy.grid.rememberLazyGridState
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Badge
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.FloatingActionButtonMenu
import androidx.compose.material3.FloatingActionButtonMenuItem
import androidx.compose.material3.FloatingToolbarDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.HorizontalFloatingToolbar
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedSecureTextField
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.ToggleFloatingActionButton
import androidx.compose.material3.ToggleFloatingActionButtonDefaults.animateIcon
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.animateFloatingActionButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.pulltorefresh.PullToRefreshDefaults
import androidx.compose.material3.pulltorefresh.rememberPullToRefreshState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.net.toUri
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.sudoLimitSeconds
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.Failure
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.FileOrder
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.errorKind
import com.dangeredwolf.starport.model.isTransient
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import com.dangeredwolf.starport.ui.FileActions.Prompt
import com.dangeredwolf.starport.ui.FileActions.Way

@Composable
fun FolderScreen(folder: Folder, nav: Navigator, isAlone: Boolean, snackbars: SnackbarHostState) {
    val stage = LocalStage.current
    val app = stage.app
    val context = LocalContext.current
    val model = viewModel { FolderModel(app, folder.server, folder.path, folder.start, folder.highlight) }
    val actions = remember(model, context) { FileActions(stage, model, context, nav) }
    val isSelecting = model.selection.isNotEmpty()
    var isAdding by rememberSaveable { mutableStateOf(false) }

    val elevated = nav.sudo?.takeIf { it.server.isSameConnection(model.server) }
    LaunchedEffect(elevated) { model.useSudo(elevated) }

    LaunchedEffect(model.path) { if (folder.path == null) model.path?.let { nav.started(folder, it) } }

    LifecycleEventEffect(Lifecycle.Event.ON_START) { if (model.error?.isTransient == true) model.reload() }

    val pickFiles = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        if (uris.isNotEmpty()) actions.upload(uris)
    }
    val pickFolder = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        uri?.let(actions::uploadTree)
    }
    val pickPhotos = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia()) { uris ->
        if (uris.isNotEmpty()) actions.upload(uris)
    }

    BackHandler(isAdding) { isAdding = false }
    BackHandler(model.query != null && !isSelecting) { model.query = null }
    BackHandler(isSelecting) { model.clearSelection() }
    KeyHandler { event -> handle(event, model, actions, nav) }

    val dropState = rememberDropState(actions, model)
    Scaffold(
        // What was found is in many folders, so there is no telling which one is meant.
        modifier = if (model.results == null) Modifier.fileDropTarget(dropState, null) else Modifier,
        topBar = {
            // Files scroll away under all of it.
            Column(Modifier.background(backdrop)) {
                if (model.connection.isElevated) TextButton(onClick = nav::exitSudo) { Text(localized(R.string.sudo_mode_exit)) }
                if (isSelecting) SelectionBar(model) else FolderBar(model, nav, isAlone, actions)
                model.path?.takeIf { model.query == null }?.let { Breadcrumbs(it, model.server, nav, dropState) }
                AnimatedVisibility(model.error != null && model.shown != null) { OutOfReach(model) }
                SearchStatus(model, actions)
            }
        },
        snackbarHost = { SnackbarHost(snackbars) },
        floatingActionButton = {
            // The toolbar for what is selected takes its place.
            val isVisible = model.canChange && !isSelecting && model.shown != null && model.query == null
            FloatingActionButtonMenu(
                expanded = isAdding && isVisible,
                button = {
                    ToggleFloatingActionButton(
                        isAdding, { isAdding = it },
                        Modifier.animateFloatingActionButton(isVisible, Alignment.BottomEnd).semantics {
                            contentDescription = localized(R.string.add)
                            stateDescription = localized(if (isAdding) R.string.expanded else R.string.collapsed)
                        },
                    ) {
                        Symbol(
                            if (checkedProgress > 0.5f) R.drawable.ic_close else R.drawable.ic_add,
                            Modifier.animateIcon({ checkedProgress }), tint = Color.Unspecified,
                        )
                    }
                },
            ) {
                @Composable
                fun Entry(icon: Int, text: String, action: () -> Unit) = FloatingActionButtonMenuItem(
                    onClick = {
                        isAdding = false
                        action()
                    },
                    text = { Text(text) }, icon = { Symbol(icon) },
                )
                Entry(R.drawable.ic_new_file, localized(R.string.new_text_file)) { actions.prompt = Prompt.NewFile }
                Entry(R.drawable.ic_new_folder, localized(R.string.new_folder)) { actions.prompt = Prompt.NewFolder }
                if (model.connection.session.supportsSymlinks()) {
                    Entry(R.drawable.ic_link, localized(R.string.new_symbolic_link)) { actions.prompt = Prompt.NewSymlink }
                }
                // There cannot be one in another.
                if (model.path?.let(model.connection::openVault) == null) {
                    Entry(R.drawable.ic_lock, localized(R.string.new_vault)) { actions.prompt = Prompt.NewVault }
                }
                Entry(R.drawable.ic_upload_folder, localized(R.string.upload_folder)) { pickFolder.launch(null) }
                Entry(R.drawable.ic_photo, localized(R.string.upload_photos)) { pickPhotos.launch(PickVisualMediaRequest()) }
                Entry(R.drawable.ic_upload_file, localized(R.string.upload_files)) { pickFiles.launch(arrayOf("*/*")) }
            }
        },
        containerColor = backdrop,
    ) { padding ->
        Box(Modifier.fillMaxSize()) {
            Contents(model, actions, nav, dropState, padding)
            if (isAdding) Box(Modifier.fillMaxSize().clickable(null, null, onClickLabel = localized(R.string.close_menu)) { isAdding = false })
            AnimatedVisibility(
                isSelecting, Modifier.align(Alignment.BottomCenter),
                enter = slideInVertically { it } + fadeIn(), exit = slideOutVertically { it } + fadeOut(),
            ) { SelectionToolbar(model, actions) }
        }
    }
    Prompts(actions, model, nav)
}

/** Returns whether it was one of ours. */
private fun handle(event: KeyEvent, model: FolderModel, actions: FileActions, nav: Navigator): Boolean {
    val selected = model.selected
    val canChange = model.canChange
    if (event.isCtrlPressed || event.isMetaPressed) {
        when (event.keyCode) {
            KeyEvent.KEYCODE_A -> model.selectAll()
            KeyEvent.KEYCODE_F -> model.query = model.query ?: ""
            KeyEvent.KEYCODE_R -> model.refresh()
            KeyEvent.KEYCODE_N -> if (!event.isShiftPressed) return false else if (canChange) actions.prompt = Prompt.NewFolder
            KeyEvent.KEYCODE_D -> if (selected.isNotEmpty()) actions.download(selected)
            KeyEvent.KEYCODE_I -> if (selected.isNotEmpty()) actions.prompt = Prompt.Info(selected)
            else -> return false
        }
        return true
    }
    when (event.keyCode) {
        KeyEvent.KEYCODE_FORWARD_DEL -> if (canChange && selected.isNotEmpty()) actions.prompt = Prompt.Delete(selected)
        KeyEvent.KEYCODE_F2 -> if (canChange) selected.singleOrNull()?.let { actions.prompt = Prompt.Rename(it) }
        KeyEvent.KEYCODE_F5 -> model.refresh()
        KeyEvent.KEYCODE_ESCAPE -> when {
            model.selection.isNotEmpty() -> model.clearSelection()
            model.query != null -> model.query = null
            else -> return false
        }
        KeyEvent.KEYCODE_DEL -> {
            val path = model.path?.takeIf { !it.isRoot } ?: return false
            nav.goUp(model.server, path.parent)
        }
        else -> return false
    }
    return true
}

@Composable
private fun FolderBar(model: FolderModel, nav: Navigator, isAlone: Boolean, actions: FileActions) {
    val stage = LocalStage.current
    val focus = remember { FocusRequester() }
    val query = model.query
    val back: @Composable () -> Unit = {
        if (query != null) ActionButton(R.drawable.ic_arrow_back, localized(R.string.stop_searching)) { model.query = null }
        else if (isAlone) ActionButton(R.drawable.ic_arrow_back, localized(R.string.back), onClick = nav::back)
    }
    if (query != null) {
        LaunchedEffect(Unit) { focus.requestFocus() }
        TopAppBar(
            title = {
                TextField(
                    query, { model.query = it }, Modifier.fillMaxWidth().focusRequester(focus),
                    placeholder = { Text(localized(R.string.search_in, model.title), maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    singleLine = true, textStyle = MaterialTheme.typography.bodyLarge,
                    keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Search),
                    colors = plainFieldColors(),
                )
            },
            navigationIcon = back,
            actions = { if (query.isNotEmpty()) ActionButton(R.drawable.ic_close, localized(R.string.clear)) { model.query = "" } },
            colors = barColors(),
        )
        return
    }
    TopAppBar(
        title = { Text(model.title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
        subtitle = {
            Text(
                if (model.title == model.server.title) model.server.subtitle else model.server.title,
                maxLines = 1, overflow = TextOverflow.Ellipsis,
            )
        },
        navigationIcon = back,
        actions = {
            ActionButton(R.drawable.ic_search, localized(R.string.search)) { model.query = "" }
            if (isAlone) TransfersButton(nav.showTransfers)
            ViewMenu()
            MoreMenu(model, stage, actions)
        },
        colors = barColors(),
    )
}

@Composable
private fun ViewMenu() {
    val preferences = LocalStage.current.app.preferences
    var isOpen by remember { mutableStateOf(false) }
    Box {
        ActionButton(R.drawable.ic_sort, localized(R.string.view)) { isOpen = true }
        DropdownMenu(isOpen, { isOpen = false }) {
            val order = preferences.order
            for (key in FileOrder.Key.entries) {
                val arrow = if (order.ascending) R.drawable.ic_arrow_upward else R.drawable.ic_arrow_downward
                MenuEntry(
                    when (key) {
                        FileOrder.Key.NAME -> localized(R.string.sort_by_name)
                        FileOrder.Key.MODIFIED -> localized(R.string.sort_by_date)
                        FileOrder.Key.SIZE -> localized(R.string.sort_by_size)
                        FileOrder.Key.KIND -> localized(R.string.sort_by_kind)
                    }, if (order.key == key) R.drawable.ic_check else null,
                    trailingIcon = if (order.key == key) ({
                        Symbol(arrow, label = localized(if (order.ascending) R.string.ascending else R.string.descending))
                    }) else null,
                ) { preferences.order = order.by(key) }
            }
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            MenuEntry(
                localized(if (preferences.showsGrid) R.string.show_as_list else R.string.show_as_grid),
                if (preferences.showsGrid) R.drawable.ic_view_list else R.drawable.ic_grid_view,
            ) {
                preferences.showsGrid = !preferences.showsGrid
                isOpen = false
            }
            MenuEntry(localized(R.string.hidden_files), if (preferences.showsHiddenFiles) R.drawable.ic_check else null) {
                preferences.showsHiddenFiles = !preferences.showsHiddenFiles
            }
        }
    }
}

@Composable
fun SudoDialog(question: Navigator.SudoQuestion) {
    val request = question.prompt
    val isPasswordless = remember(request) { request.isPasswordless() }
    val password = remember(request) { TextFieldState(request.password().orEmpty()) }
    var save by remember(request) { mutableStateOf(false) }
    AlertDialog(
        onDismissRequest = { question.cancel() },
        title = { Text(localized(R.string.enter_sudo_mode_question)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                val account = remember(request) { request.account() }
                question.reason?.let { Text(it) }
                Text(
                    localizedCount(R.plurals.file_operations_will_have_root_permissions, (sudoLimitSeconds() / 60uL).toLong())
                )
                Text(
                    localized(if (isPasswordless) R.string.has_passwordless_sudo_enabled else R.string.enter_the_password_of, account)
                )
                if (!isPasswordless) {
                    // Sudo asks for the password of whoever is logged in. That cannot be somebody else.
                    OutlinedTextField(
                        remember(request) { request.user() }, {}, label = { Text(localized(R.string.user)) }, enabled = false, singleLine = true,
                    )
                    OutlinedSecureTextField(
                        password, label = { Text(localized(R.string.sudo_password)) },
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                    )
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(save, { save = it })
                        Text(localized(R.string.remember_sudo_password))
                    }
                }
            }
        },
        confirmButton = {
            TextButton(onClick = {
                question.enter(password.text.toString(), save)
            }) { Text(localized(R.string.enter_sudo_mode)) }
        },
        dismissButton = { TextButton(onClick = { question.cancel() }) { Text(localized(R.string.cancel)) } },
    )
}

@Composable
private fun MoreMenu(model: FolderModel, stage: Stage, actions: FileActions) {
    var isOpen by remember { mutableStateOf(false) }
    val context = LocalContext.current
    Box {
        ActionButton(R.drawable.ic_more_vert, localized(R.string.more)) { isOpen = true }
        DropdownMenu(isOpen, { isOpen = false }) {
            @Composable
            fun Entry(text: String, icon: Int, action: () -> Unit) = MenuEntry(text, icon) {
                isOpen = false
                action()
            }
            Entry(localized(R.string.refresh), R.drawable.ic_refresh) { model.refresh() }
            if (!model.shown.isNullOrEmpty()) Entry(localized(R.string.select_all), R.drawable.ic_select_all) { model.selectAll() }
            model.path?.let { path ->
                if (model.shown != null) PinEntry(model.server, path) { isOpen = false }
                Entry(localized(R.string.copy_address), R.drawable.ic_link) { copyText(context, model.server.address(path)) }
            }
            if (model.path?.let(model.connection::openVault) != null) {
                Entry(localized(R.string.lock_vault), R.drawable.ic_lock) { actions.lockVault() }
            }
            if (model.connection.offersSudo) {
                Entry(localized(R.string.enter_sudo_mode_ellipsis), R.drawable.ic_key) {
                    actions.enterSudo()
                }
            }
            Entry(localized(R.string.disconnect), R.drawable.ic_disconnect) {
                stage.app.connections[model.server.id]?.let(stage.app.connections::close)
            }
        }
    }
}

/** Puts a folder below its server in the list, or takes it out of there. */
@Composable
private fun PinEntry(server: SavedServer, path: ServerPath, onClose: () -> Unit) {
    val stage = LocalStage.current
    val servers = stage.app.servers
    val isPinned = servers.isPinned(server, path)
    MenuEntry(localized(if (isPinned) R.string.unpin_folder else R.string.pin_folder), R.drawable.ic_pin) {
        onClose()
        if (isPinned) servers.unpin(server, path)
        else stage.attempt(localized(R.string.could_not_save_the_list_of)) { servers.pin(server, path) }
    }
}

/** Shows that something is going on, and leads to it. */
@Composable
fun TransfersButton(onClick: () -> Unit) {
    val app = LocalStage.current.app
    val count = app.transfers.active.size
    val pending by app.edits.pending.collectAsStateWithLifecycle()
    // Not a `BadgedBox`, which crashes when a foldable is closed and the panes around it move.
    Box {
        val label = if (count > 0) localizedCount(R.plurals.transfers_active, count.toLong()) else localized(R.string.transfers)
        ActionButton(R.drawable.ic_transfers, label, onClick = onClick)
        val corner = Modifier.align(Alignment.TopEnd)
        if (count > 0) Badge(corner.padding(4.dp)) { Text(count.toString()) }
        else if (pending.any { it.problem != null } || app.transfers.transfers.any { !it.isOver && it.needsAttention }) Badge(corner.padding(10.dp).size(8.dp))
    }
}

@Composable
private fun SelectionBar(model: FolderModel) = TopAppBar(
    title = { Text(localizedCount(R.plurals.selected, model.selection.size.toLong())) },
    navigationIcon = { ActionButton(R.drawable.ic_close, localized(R.string.clear_selection), onClick = model::clearSelection) },
    actions = { ActionButton(R.drawable.ic_select_all, localized(R.string.select_all), onClick = model::selectAll) },
    colors = TopAppBarDefaults.topAppBarColors(containerColor = MaterialTheme.colorScheme.surfaceContainerHigh),
)

/** Where this is, and a quick way out of there. */
@Composable
private fun Breadcrumbs(path: ServerPath, server: SavedServer, nav: Navigator, dropState: DropState) {
    val scroll = rememberScrollState()
    LaunchedEffect(path, scroll.maxValue) { scroll.scrollTo(scroll.maxValue) }
    Row(
        Modifier.fillMaxWidth().horizontalScroll(scroll).padding(horizontal = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        path.ancestry.forEachIndexed { index, step ->
            if (index > 0) Symbol(R.drawable.ic_chevron_right, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.outline)
            val isLast = step == path
            val color = MaterialTheme.colorScheme.run { if (isLast) onSurface else primary }
            Box(
                Modifier.fileDropTarget(dropState, step).clip(MaterialTheme.shapes.small)
                    .clickable(!isLast, onClickLabel = localized(R.string.open)) { nav.goUp(server, step) }.padding(8.dp, 10.dp),
            ) {
                if (step.isRoot) Symbol(R.drawable.ic_server, Modifier.size(18.dp), localized(R.string.top_folder), color)
                else Text(step.displayName, color = color, style = MaterialTheme.typography.labelLarge, maxLines = 1)
            }
        }
    }
}

/** What is shown may not be true anymore. */
@Composable
private fun OutOfReach(model: FolderModel) = Surface(
    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp), MaterialTheme.shapes.large,
    MaterialTheme.colorScheme.errorContainer,
) {
    Row(Modifier.padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Symbol(R.drawable.ic_cloud_off, Modifier.size(20.dp))
        Text(
            localized(R.string.no_contact_with_the_server), Modifier.weight(1f).padding(horizontal = 12.dp),
            style = MaterialTheme.typography.bodyMedium,
        )
        TextButton(
            model::reload, colors = ButtonDefaults.textButtonColors(contentColor = LocalContentColor.current),
        ) { Text(localized(R.string.try_again)) }
    }
}

/** How far the search is, and what it has left out. */
@Composable
private fun SearchStatus(model: FolderModel, actions: FileActions) {
    val results = model.results ?: return
    val count = results.items.size.toLong()
    val style = MaterialTheme.typography.bodyMedium
    Row(Modifier.padding(horizontal = 20.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(
            if (results.isPartial) localized(R.string.the_first_results, count.toString())
            else localizedCount(R.plurals.search_results, count),
            Modifier.weight(1f), style = style, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (results.isRunning) Text(localized(R.string.searching), style = style, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    val failure = results.failure
    if (failure == null && results.missed == 0) return
    Surface(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp), MaterialTheme.shapes.large,
        MaterialTheme.colorScheme.secondaryContainer,
    ) {
        Row(Modifier.heightIn(min = 48.dp).padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Symbol(if (failure != null) R.drawable.ic_cloud_off else R.drawable.ic_lock, Modifier.size(20.dp))
            Text(
                if (failure != null) localized(R.string.the_search_was_interrupted, failure.message)
                else localizedCount(R.plurals.folders_could_not_be_searched, results.missed.toLong()),
                Modifier.weight(1f).padding(horizontal = 12.dp), style = style,
            )
            val colors = ButtonDefaults.textButtonColors(contentColor = LocalContentColor.current)
            if (failure != null) TextButton(model::reload, colors = colors) { Text(localized(R.string.try_again)) }
            else if (model.canSearchWithSudo) TextButton(
                { actions.enterSudo(localized(R.string.searching_all_folders)) }, colors = colors,
            ) { Text(localized(R.string.enter_sudo_mode_ellipsis)) }
        }
    }
}

@Composable
private fun SelectionToolbar(model: FolderModel, actions: FileActions) {
    val selected = model.selected
    val single = selected.singleOrNull()
    var isMore by remember { mutableStateOf(false) }
    HorizontalFloatingToolbar(
        expanded = true, Modifier.navigationBarsPadding().padding(bottom = 16.dp),
        colors = FloatingToolbarDefaults.vibrantFloatingToolbarColors(),
    ) {
        ActionButton(R.drawable.ic_download, localized(R.string.download)) { actions.download(selected) }
        if (selected.none { it.isFolder }) ActionButton(R.drawable.ic_share, localized(R.string.share)) { actions.share(selected) }
        if (model.canChange) {
            ActionButton(R.drawable.ic_move, localized(R.string.move)) { actions.prompt = Prompt.Move(selected) }
            ActionButton(R.drawable.ic_delete, localized(R.string.delete)) { actions.prompt = Prompt.Delete(selected) }
        }
        // For a single one, this is under “More”.
        if (single == null && otherServers(model.server).isNotEmpty()) {
            ActionButton(R.drawable.ic_server, localized(R.string.copy_to_server)) { actions.prompt = Prompt.Copy(selected) }
        }
        Box {
            ActionButton(R.drawable.ic_more_vert, localized(R.string.more)) { isMore = true }
            DropdownMenu(isMore, { isMore = false }) {
                if (single != null) FileMenu(single, model, actions, isShort = true) { isMore = false }
                else {
                    MenuEntry(localized(R.string.info), R.drawable.ic_info) {
                        isMore = false
                        actions.prompt = Prompt.Info(selected)
                    }
                    if (actions.canEditPermissions) MenuEntry(localized(R.string.permissions), R.drawable.ic_lock) {
                        isMore = false
                        actions.askForPermissions(selected)
                    }
                    if (actions.canCalculateHashes(selected)) MenuEntry(localized(R.string.calculate_hash), R.drawable.ic_tag) {
                        isMore = false
                        actions.prompt = Prompt.Hash(selected)
                    }
                }
            }
        }
    }
}

@Composable
private fun otherServers(server: SavedServer): List<SavedServer> {
    val servers by LocalStage.current.app.servers.servers.collectAsStateWithLifecycle()
    return servers.filter { it.id != server.id }
}

@Composable
fun FileMenu(item: FileItem, model: FolderModel, actions: FileActions, isShort: Boolean = false, onClose: () -> Unit) {
    @Composable
    fun Entry(text: String, icon: Int, isDestructive: Boolean = false, action: () -> Unit) =
        MenuEntry(text, icon, isDestructive = isDestructive) {
            onClose()
            action()
        }
    val hasOthers = otherServers(model.server).isNotEmpty()
    val groups = buildList<@Composable () -> Unit> {
        add {
            Entry(localized(R.string.info), R.drawable.ic_info) { actions.prompt = Prompt.Info(listOf(item)) }
            if (item.kind == EntryKind.SYMLINK && model.connection.session.supportsSymlinks()) {
                Entry(localized(R.string.show_original), R.drawable.ic_link) { actions.showOriginal(item) }
            }
            if (item.location != null) {
                Entry(localized(R.string.show_in_enclosing_folder), R.drawable.ic_folder) { actions.showEnclosing(item) }
            }
            if (!item.isFolder) {
                Entry(localized(R.string.open_with), R.drawable.ic_open_in_new) { actions.open(item, Way.OTHER_APP) }
                Entry(localized(R.string.edit_as_text), R.drawable.ic_edit) { actions.open(item, Way.TEXT) }
            }
        }
        if (model.canChange || actions.canEditPermissions) {
            add {
                if (model.canChange) {
                    Entry(localized(R.string.rename), R.drawable.ic_font) { actions.prompt = Prompt.Rename(item) }
                    if (!isShort) Entry(localized(R.string.move), R.drawable.ic_move) { actions.prompt = Prompt.Move(listOf(item)) }
                }
                if (actions.canEditPermissions) {
                    Entry(localized(R.string.permissions), R.drawable.ic_lock) { actions.askForPermissions(listOf(item)) }
                }
            }
        }
        if (!isShort || hasOthers) {
            add {
                if (!isShort) Entry(localized(R.string.download), R.drawable.ic_download) { actions.download(listOf(item)) }
                if (hasOthers) {
                    Entry(localized(R.string.copy_to_server), R.drawable.ic_server) { actions.prompt = Prompt.Copy(listOf(item)) }
                }
            }
        }
        add {
            Entry(localized(R.string.copy_address), R.drawable.ic_link) { actions.copyAddress(item) }
            if (item.kind == EntryKind.FILE && model.connection.session.supportsLinks()) {
                Entry(localized(R.string.copy_link), R.drawable.ic_link) { actions.prompt = Prompt.Link(item) }
            }
            if (actions.canCalculateHashes(listOf(item))) {
                Entry(localized(R.string.calculate_hash), R.drawable.ic_tag) { actions.prompt = Prompt.Hash(listOf(item)) }
            }
            if (!isShort && !item.isFolder) Entry(localized(R.string.share), R.drawable.ic_share) { actions.share(listOf(item)) }
            if (item.isFolder) PinEntry(model.server, item.path, onClose)
        }
        if (!isShort && model.canChange) {
            add {
                Entry(localized(R.string.delete), R.drawable.ic_delete, isDestructive = true) { actions.prompt = Prompt.Delete(listOf(item)) }
            }
        }
    }
    groups.forEachIndexed { index, group ->
        if (index > 0) HorizontalDivider(Modifier.padding(vertical = 4.dp))
        group()
    }
}

@Composable
private fun Contents(model: FolderModel, actions: FileActions, nav: Navigator, dropState: DropState, padding: PaddingValues) {
    val stage = LocalStage.current
    val context = LocalContext.current
    val error = model.error
    val items = model.shown
    val inside = Modifier.fillMaxSize().padding(padding)
    when {
        error != null && items == null -> {
            val failure = Failure.of(error, model.server, stage.app)
            EmptyState(
                if (failure.isUntrusted) R.drawable.ic_untrusted else R.drawable.ic_cloud_off, failure.title, inside,
                failure.detail, isProblem = true,
            ) {
                if (failure.needsLocalNetwork) Button({
                    context.startActivity(
                        Intent(
                            Settings.ACTION_APPLICATION_DETAILS_SETTINGS, "package:${context.packageName}".toUri(),
                        )
                    )
                }) { Text(localized(R.string.open_settings)) }
                if (failure.needsLocalNetwork) OutlinedButton(model::reload) { Text(localized(R.string.try_again)) }
                else Button(model::reload) { Text(localized(R.string.try_again)) }
                if (error.errorKind == ErrorKind.AUTHENTICATION_FAILED && model.server.kind == SavedServer.Kind.SFTP) {
                    OutlinedButton({ nav.open(Keys) }) { Text(localized(R.string.ssh_keys)) }
                }
                if (error.errorKind == ErrorKind.PERMISSION_DENIED && model.connection.canElevate) {
                    OutlinedButton({ actions.enterSudo() }) { Text(localized(R.string.enter_sudo_mode_ellipsis)) }
                }
            }
        }
        items == null -> Box(inside) {
            Loading(if (model.path == null) localized(R.string.connecting_to, model.server.title) else null, model::stop)
        }
        else -> {
            val state = rememberPullToRefreshState()
            PullToRefreshBox(
                model.isRefreshing, model::refresh, state = state,
                indicator = {
                    PullToRefreshDefaults.LoadingIndicator(
                        state, model.isRefreshing, Modifier.align(Alignment.TopCenter).padding(top = padding.calculateTopPadding()),
                    )
                },
            ) {
                if (items.isEmpty()) {
                    val results = model.results
                    if (results == null) EmptyState(
                        R.drawable.ic_folder, localized(R.string.this_folder_is_empty), inside,
                        if (model.canChange) localized(R.string.tap_to_add_files) else "",
                    ) else if (results.isRunning) Box(inside) { Loading(localized(R.string.searching), null) }
                    else EmptyState(
                        R.drawable.ic_search, localized(R.string.nothing_found), inside,
                        localized(R.string.all_folders_in_were_searched, model.title).takeIf { results.missed == 0 && results.failure == null }.orEmpty(),
                    )
                } else FileList(items, model, actions, nav, dropState, padding)
            }
        }
    }
}

@Composable
private fun FileList(
    items: List<FileItem>, model: FolderModel, actions: FileActions, nav: Navigator, dropState: DropState, padding: PaddingValues,
) {
    val direction = LocalLayoutDirection.current
    // The last one must not end up under the button.
    val inside = PaddingValues(
        start = padding.calculateStartPadding(direction) + 12.dp, top = padding.calculateTopPadding() + 4.dp,
        end = padding.calculateEndPadding(direction) + 12.dp, bottom = padding.calculateBottomPadding() + 96.dp,
    )
    val target = model.highlight?.let { path -> items.indexOfFirst { it.path == path } } ?: -1
    if (LocalStage.current.app.preferences.showsGrid) {
        val state = rememberLazyGridState()
        LaunchedEffect(target) {
            if (target >= 0) state.animateScrollToItem(target)
            if (target >= 0) model.highlight = null
        }
        LazyVerticalGrid(
            GridCells.Adaptive(132.dp), Modifier.fillMaxSize(), state, inside,
            horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            itemsIndexed(items, key = { _, item -> item.key }) { _, item ->
                FileTile(item, model, actions, dropState, Modifier.animateItem())
            }
        }
    } else {
        val state = rememberLazyListState()
        LaunchedEffect(target) {
            if (target >= 0) state.animateScrollToItem(target)
            if (target >= 0) model.highlight = null
        }
        LazyColumn(Modifier.fillMaxSize(), state, inside) {
            itemsIndexed(items, key = { _, item -> item.key }) { index, item ->
                FileRow(item, index, items.size, model, actions, dropState, Modifier.animateItem())
            }
        }
    }
}

@Composable
private fun Prompts(actions: FileActions, model: FolderModel, nav: Navigator) {
    val close = { actions.prompt = null }
    when (val prompt = actions.prompt) {
        null -> {}
        Prompt.NewFolder -> NameDialog(localized(R.string.new_folder), localized(R.string.create), onDismiss = close) {
            close()
            actions.newFolder(it)
        }
        Prompt.NewSymlink -> SymlinkDialog(onDismiss = close) { name, target ->
            close()
            actions.newSymlink(name, target)
        }
        Prompt.NewVault -> VaultDialog(onDismiss = close) { name, password, remember ->
            close()
            actions.newVault(name, password, remember)
        }
        Prompt.NewFile -> NameDialog(
            localized(R.string.new_text_file), localized(R.string.create), localized(R.string.untitled_txt),
            selectsStem = true, onDismiss = close,
        ) {
            close()
            actions.newFile(it)
        }
        is Prompt.Rename -> NameDialog(
            localized(R.string.rename), localized(R.string.rename), prompt.item.name, selectsStem = !prompt.item.isFolder, onDismiss = close,
        ) {
            close()
            actions.rename(prompt.item, it)
        }
        is Prompt.Permissions -> PermissionsDialog(describe(prompt.items), prompt.edit, close) {
            close()
            actions.setPermissions(prompt.items, it)
        }
        is Prompt.Delete -> {
            val items = prompt.items
            val what = describe(items)
            ConfirmDialog(
                localized(R.string.delete_from, what, model.server.title),
                if (items.any { it.isFolder }) localized(R.string.folder_contents_will_also_be_deleted)
                else localized(R.string.this_cannot_be_undone),
                localized(R.string.delete), onDismiss = close,
            ) {
                close()
                actions.delete(items)
            }
        }
        is Prompt.Move -> {
            val paths = prompt.items.map { it.path }
            FolderPicker(
                model.server, model.path, localized(R.string.move_here), close,
                isAllowed = { target -> paths.any { it.parent != target } && paths.none { target.isInside(it) } },
            ) { target, _ ->
                close()
                actions.move(prompt.items, target)
            }
        }
        is Prompt.Copy -> {
            var server by remember { mutableStateOf<SavedServer?>(null) }
            val copy = { isMove: Boolean ->
                { target: ServerPath, connection: Connection ->
                    close()
                    actions.copy(prompt.items, model.connection, target, connection, isMove)
                }
            }
            when (val current = server) {
                null -> ServerPicker(otherServers(model.server), close, localized(R.string.copy_to)) { server = it }
                else -> FolderPicker(
                    current, null, localized(R.string.copy_here), close,
                    other = if (model.canChange) localized(R.string.move_here) to copy(true) else null, onPick = copy(false),
                )
            }
        }
        is Prompt.Info -> InfoSheet(
            prompt.items, model.connection, model.server,
            onPermissions = {
                close()
                actions.askForPermissions(prompt.items)
            }.takeIf { actions.canEditPermissions },
            onDismiss = close,
        )
        is Prompt.Hash -> HashDialog(describe(prompt.items), { actions.hashing(prompt.items, it) }, close)
        is Prompt.Link -> AlertDialog(
            onDismissRequest = close,
            icon = { Symbol(R.drawable.ic_link) },
            title = { Text(localized(R.string.copy_link)) },
            text = {
                Column {
                    Text(localized(R.string.anyone_with_the_link_can_download, prompt.item.name), Modifier.padding(bottom = 16.dp))
                    val times = listOf(R.string.valid_for_1_hour to 1, R.string.valid_for_1_day to 24, R.string.valid_for_7_days to 7 * 24)
                    times.forEachIndexed { index, (title, hours) ->
                        GroupRow(index, times.size, localized(title)) {
                            close()
                            actions.copyLink(prompt.item, hours)
                        }
                    }
                }
            },
            confirmButton = { TextButton(close) { Text(localized(R.string.cancel)) } },
        )
        is Prompt.NoApp -> AlertDialog(
            onDismissRequest = close,
            icon = { Symbol(R.drawable.ic_open_in_new) },
            title = { Text(localized(R.string.no_app_can_open, prompt.item.name)) },
            text = { Text(localized(R.string.you_can_still_download_it_or)) },
            confirmButton = {
                Button({
                    close()
                    actions.download(listOf(prompt.item))
                }) { Text(localized(R.string.download)) }
            },
            dismissButton = {
                TextButton({
                    close()
                    actions.open(prompt.item, Way.TEXT)
                }) { Text(localized(R.string.open_as_text)) }
            },
        )
    }
}
