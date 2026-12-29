package com.dangeredwolf.starport.ui

import android.app.Activity
import android.view.DragEvent
import android.view.View
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.border
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.draganddrop.dragAndDropTarget
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.composed
import androidx.compose.ui.draganddrop.DragAndDropEvent
import androidx.compose.ui.draganddrop.DragAndDropTarget
import androidx.compose.ui.draganddrop.toAndroidDragEvent
import androidx.compose.ui.draw.clip
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.PointerEventType
import androidx.compose.ui.input.pointer.PointerType
import androidx.compose.ui.input.pointer.changedToUp
import androidx.compose.ui.input.pointer.isCtrlPressed
import androidx.compose.ui.input.pointer.isSecondaryPressed
import androidx.compose.ui.input.pointer.isShiftPressed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.MeasuredTotals
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.FileKinds
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.changed
import com.dangeredwolf.starport.model.contentsText
import com.dangeredwolf.starport.model.exactTimeText
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import com.dangeredwolf.starport.model.measure
import com.dangeredwolf.starport.model.sizeText
import com.dangeredwolf.starport.model.summary
import com.dangeredwolf.starport.model.warning

/** Says what kind of file it is at a glance. */
@Composable
private fun FileIcon(item: FileItem, size: Int, isSelected: Boolean, modifier: Modifier = Modifier) {
    val look = FileKinds.look(item)
    val colors = MaterialTheme.colorScheme
    val (back, front) = when {
        isSelected -> colors.primary to colors.onPrimary
        item.isFolder -> colors.primaryContainer to colors.onPrimaryContainer
        look in media -> colors.tertiaryContainer to colors.onTertiaryContainer
        look in code -> colors.secondaryContainer to colors.onSecondaryContainer
        else -> colors.surfaceContainerHighest to colors.onSurfaceVariant
    }
    Surface(modifier.size(size.dp), MaterialTheme.shapes.medium, back, front) {
        Box(contentAlignment = Alignment.Center) {
            Symbol(if (isSelected) R.drawable.ic_check else look.icon, Modifier.size((size * 0.55).dp))
        }
    }
}

private val media = setOf(FileKinds.Look.IMAGE, FileKinds.Look.MOVIE, FileKinds.Look.AUDIO)
private val code = setOf(FileKinds.Look.CODE, FileKinds.Look.SCRIPT, FileKinds.Look.DATA, FileKinds.Look.DATABASE)

/** What a tap does depends on whether something is selected already. */
private fun tap(item: FileItem, model: FolderModel, actions: FileActions, isExtending: Boolean, isAdding: Boolean) = when {
    isExtending -> model.extend(item)
    isAdding || model.selection.isNotEmpty() -> model.toggle(item)
    else -> actions.open(item)
}

@Composable
fun FileRow(
    item: FileItem, index: Int, count: Int, model: FolderModel, actions: FileActions, dropState: DropState, modifier: Modifier,
) {
    val isSelected = item.key in model.selection
    var isMenuOpen by remember { mutableStateOf(false) }
    val keys = LocalWindowInfo.current
    Box(modifier.segmentGap(index, count)) {
        SegmentedListItem(
            selected = isSelected,
            onClick = { tap(item, model, actions, keys.keyboardModifiers.isShiftPressed, keys.keyboardModifiers.isCtrlPressed) },
            shapes = ListItemDefaults.segmentedShapes(index, count),
            modifier = Modifier.secondaryClick { isMenuOpen = true }.fileDragSource(item, model, actions)
                .then(if (item.isFolder) Modifier.fileDropTarget(dropState, item.path) else Modifier),
            onLongClick = { model.toggle(item) }, onLongClickLabel = localized(R.string.select),
            leadingContent = { FileIcon(item, 40, isSelected) },
            supportingContent = listOfNotNull(item.location, item.summary.ifEmpty { null }).ifEmpty { null }?.let { lines ->
                { Column { lines.forEach { Text(it, maxLines = 1, overflow = TextOverflow.MiddleEllipsis) } } }
            },
            trailingContent = {
                Box {
                    if (model.selection.isEmpty()) {
                        ActionButton(R.drawable.ic_more_vert, localized(R.string.more_about, item.name)) { isMenuOpen = true }
                    }
                    DropdownMenu(isMenuOpen, { isMenuOpen = false }) { FileMenu(item, model, actions) { isMenuOpen = false } }
                }
            },
            colors = rowColors(),
        ) { Text(item.name, maxLines = 2, overflow = TextOverflow.MiddleEllipsis) }
    }
}

@Composable
fun FileTile(item: FileItem, model: FolderModel, actions: FileActions, dropState: DropState, modifier: Modifier) {
    val isSelected = item.key in model.selection
    var isMenuOpen by remember { mutableStateOf(false) }
    val keys = LocalWindowInfo.current
    val colors = MaterialTheme.colorScheme
    Box(modifier) {
        Surface(
            Modifier.fillMaxWidth().secondaryClick { isMenuOpen = true }.fileDragSource(item, model, actions)
                .then(if (item.isFolder) Modifier.fileDropTarget(dropState, item.path) else Modifier)
                .clip(MaterialTheme.shapes.large)
                .combinedClickable(onLongClickLabel = localized(R.string.select), onLongClick = { model.toggle(item) }) {
                    tap(item, model, actions, keys.keyboardModifiers.isShiftPressed, keys.keyboardModifiers.isCtrlPressed)
                }.semantics { selected = isSelected },
            shape = MaterialTheme.shapes.large, color = if (isSelected) colors.secondaryContainer else colors.surfaceBright,
        ) {
            Column(
                Modifier.padding(12.dp, 16.dp, 12.dp, 12.dp), Arrangement.spacedBy(4.dp), Alignment.CenterHorizontally,
            ) {
                FileIcon(item, 56, isSelected, Modifier.padding(bottom = 8.dp))
                Text(
                    item.name, minLines = 2, maxLines = 2, overflow = TextOverflow.Ellipsis, textAlign = TextAlign.Center,
                    style = MaterialTheme.typography.bodyMedium,
                )
                Text(
                    item.location ?: if (item.kind == EntryKind.FILE) item.size?.let(::sizeText).orEmpty() else FileKinds.describe(item),
                    color = colors.onSurfaceVariant, style = MaterialTheme.typography.bodySmall, maxLines = 1,
                    overflow = TextOverflow.MiddleEllipsis,
                )
            }
        }
        DropdownMenu(isMenuOpen, { isMenuOpen = false }) { FileMenu(item, model, actions) { isMenuOpen = false } }
    }
}

/** What the right button of a mouse does everywhere else. */
private fun Modifier.secondaryClick(onClick: () -> Unit): Modifier = composed {
    val current by rememberUpdatedState(onClick)
    pointerInput(Unit) {
        awaitPointerEventScope {
            while (true) {
                val event = awaitPointerEvent(PointerEventPass.Initial)
                if (event.type == PointerEventType.Press && event.buttons.isSecondaryPressed) {
                    event.changes.forEach { it.consume() }
                    current()
                }
            }
        }
    }
}

/**
 * Holding a file selects it, and moving it from there picks it up, together with whatever else is selected.
 * With a mouse there is no need to hold it first.
 */
private fun Modifier.fileDragSource(item: FileItem, model: FolderModel, actions: FileActions): Modifier = composed {
    val view = LocalView.current
    val current by rememberUpdatedState(item)
    pointerInput(model, actions) {
        awaitEachGesture {
            val down = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial)
            val isMouse = down.type == PointerType.Mouse
            while (true) {
                val change = awaitPointerEvent(PointerEventPass.Initial).changes.firstOrNull { it.id == down.id } ?: break
                if (change.changedToUp() || !change.pressed) break
                if ((change.position - down.position).getDistance() < viewConfiguration.touchSlop) continue
                val isHeld = change.uptimeMillis - down.uptimeMillis >= viewConfiguration.longPressTimeoutMillis
                // Otherwise this is scrolling.
                if (!isMouse && !isHeld) break
                change.consume()
                val items = if (current.key in model.selection) model.selected else listOf(current)
                view.startDragAndDrop(
                    actions.clip(items), FileShadow(view, items), null, View.DRAG_FLAG_GLOBAL or View.DRAG_FLAG_GLOBAL_URI_READ,
                )
                break
            }
        }
    }
}

/** What to do with files that are held over something. */
class DropState(internal val actions: FileActions, internal val model: FolderModel, internal val activity: Activity?) {
    /** `null` is for the folder that is shown. */
    internal var target: ServerPath? by mutableStateOf(null)
    internal var isOver by mutableStateOf(false)
}

@Composable
fun rememberDropState(actions: FileActions, model: FolderModel): DropState {
    val activity = LocalActivity.current
    return remember(actions, model, activity) { DropState(actions, model, activity) }
}

/** Takes files from other apps and servers, and moves those that are on the server already. */
fun Modifier.fileDropTarget(state: DropState, folder: ServerPath?): Modifier = composed {
    val current by rememberUpdatedState(folder)
    val model = state.model
    val target = remember(state) {
        object : DragAndDropTarget {
            override fun onEntered(event: DragAndDropEvent) {
                state.target = current
                state.isOver = true
            }

            override fun onExited(event: DragAndDropEvent) {
                if (state.target == current) state.isOver = false
            }

            override fun onEnded(event: DragAndDropEvent) {
                state.isOver = false
            }

            override fun onDrop(event: DragAndDropEvent): Boolean {
                state.isOver = false
                val path = current ?: model.path ?: return false
                val drag = event.toAndroidDragEvent()
                FileActions.dragged(drag)?.let { dragged ->
                    if (model.connection.isTopList(path)) return false
                    if (!dragged.connection.server.isSameConnection(model.server)) {
                        state.actions.copy(dragged.items, dragged.connection, path, model.connection)
                        return true
                    }
                    val paths = dragged.items.map { it.path }
                    if (paths.any { it.parent == path || path.isInside(it) }) return false
                    state.actions.move(dragged.items, path)
                    return true
                }
                return upload(drag, path)
            }

            private fun upload(event: DragEvent, path: ServerPath): Boolean {
                if (model.connection.isTopList(path)) return false
                val clip = event.clipData ?: return false
                val uris = (0..<clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
                if (uris.isEmpty()) return false
                val permissions = state.activity?.requestDragAndDropPermissions(event)
                state.actions.upload(uris, path) { permissions?.release() }
                return true
            }
        }
    }
    val isTarget = state.isOver && state.target == folder
    dragAndDropTarget({ model.path != null }, target)
        .then(if (isTarget) Modifier.border(2.dp, MaterialTheme.colorScheme.primary, MaterialTheme.shapes.large) else Modifier)
}

/** Adds up how large these are for as long as this is shown. */
@Composable
private fun measured(items: List<FileItem>, connection: Connection): MeasuredTotals? {
    var totals by remember(items, connection) { mutableStateOf<MeasuredTotals?>(null) }
    LaunchedEffect(items, connection) {
        val measure = connection.session.measure(items)
        try {
            var state = measure.state()
            totals = state
            while (state.isRunning) {
                state = measure.changed(state)
                totals = state
            }
        } finally {
            measure.end()
            measure.close()
        }
    }
    return totals
}

/** What there is to know about files and folders. `onPermissions` is `null` if there are none to change. */
@Composable
fun InfoSheet(
    items: List<FileItem>, connection: Connection, server: SavedServer, onPermissions: (() -> Unit)?, onDismiss: () -> Unit,
) = ModalBottomSheet(onDismiss) {
    val context = LocalContext.current
    val item = items.singleOrNull()
    val totals = measured(items, connection)
    Column(
        Modifier.verticalScroll(rememberScrollState()).padding(horizontal = 16.dp).navigationBarsPadding(),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        if (item != null) FileIcon(item, 72, false)
        SelectionContainer {
            Text(
                item?.name ?: localizedCount(R.plurals.items, items.size.toLong()), Modifier.padding(16.dp),
                textAlign = TextAlign.Center, style = MaterialTheme.typography.titleLargeEmphasized,
            )
        }
        val permissions = localized(R.string.permissions)
        val facts = listOfNotNull(
            item?.let { localized(R.string.kind) to FileKinds.describe(it) },
            totals?.sizeText(items)?.let { localized(R.string.size) to it },
            totals?.contentsText(items)?.let { localized(R.string.contains) to it },
            item?.modified?.let { localized(R.string.modified) to exactTimeText(it) },
            item?.permissions?.let { permissions to it },
            localized(R.string.server) to server.title,
        )
        facts.forEachIndexed { index, (title, value) ->
            SegmentedListItem(
                ListItemDefaults.segmentedShapes(index, facts.size), Modifier.padding(bottom = ListItemDefaults.SegmentedGap),
                overlineContent = { Text(title) },
                colors = rowColors(),
            ) { Text(value, fontFamily = if (title == permissions) FontFamily.Monospace else null) }
        }
        if (totals?.isRunning == true) LinearProgressIndicator(Modifier.fillMaxWidth().padding(vertical = 8.dp))
        totals?.warning(items)?.let {
            Text(
                it, Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp), MaterialTheme.colorScheme.onSurfaceVariant,
                style = MaterialTheme.typography.bodySmall,
            )
        }
        Box(Modifier.size(12.dp))
        val rows = buildList<@Composable (index: Int, count: Int) -> Unit> {
            if (onPermissions != null) add { index, count ->
                GroupRow(index, count, localized(R.string.change_permissions), icon = R.drawable.ic_lock, onClick = onPermissions)
            }
            if (item != null) {
                add { index, count ->
                    GroupRow(index, count, localized(R.string.copy_path), detail = item.path.text, icon = R.drawable.ic_copy) {
                        copyText(context, item.path.text)
                    }
                }
                add { index, count ->
                    val address = server.address(item.path)
                    GroupRow(index, count, localized(R.string.copy_address), detail = address, icon = R.drawable.ic_link) {
                        copyText(context, address)
                    }
                }
            }
        }
        rows.forEachIndexed { index, row -> row(index, rows.size) }
        Box(Modifier.size(24.dp))
    }
}
