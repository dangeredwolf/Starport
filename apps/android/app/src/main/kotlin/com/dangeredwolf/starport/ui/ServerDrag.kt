package com.dangeredwolf.starport.ui

import androidx.compose.animation.core.animate
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.scrollBy
import androidx.compose.foundation.lazy.LazyListItemInfo
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.AwaitPointerEventScope
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.PointerId
import androidx.compose.ui.input.pointer.PointerInputChange
import androidx.compose.ui.input.pointer.changedToUpIgnoreConsumed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.moving
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/** What a row in the list of servers stands for. Without a folder, it is the server itself. */
data class ServerRowKey(val server: String, val folder: String? = null) : java.io.Serializable

/**
 * Moves saved servers to other places in the list, along with the folders that are pinned there. This starts
 * by holding a row, as its menu does, which goes away once the finger moves.
 */
class ServerDrag(private val list: LazyListState, private val scope: CoroutineScope) {
    /** The server that is on its way, or getting to its new place. */
    var server by mutableStateOf<String?>(null)
        private set

    /** Its place among the others for now. */
    private var index by mutableStateOf(0)

    /** Where its row would be if that followed the finger. */
    private var top by mutableFloatStateOf(0f)

    /** How far it still has to go after it was let go. */
    private var rest by mutableFloatStateOf(0f)
    private var settling: Job? by mutableStateOf(null)

    /** Where the finger is, from the top of the list. */
    private var finger = 0f

    val isHeld get() = server != null && settling == null

    fun arrange(servers: List<SavedServer>): List<SavedServer> = server?.let { servers.moving(it, index) } ?: servers

    private fun rows() = list.layoutInfo.visibleItemsInfo

    private fun row(server: String): LazyListItemInfo? = rows().firstOrNull { it.key == ServerRowKey(server) }

    fun offset(): Float {
        if (settling != null) return rest
        return server?.let(::row)?.let { top - it.offset } ?: 0f
    }

    /** Whether there is something to drag at `y`, which is measured from the top of the list. */
    internal fun start(y: Float, servers: List<SavedServer>): Boolean {
        val place = y + list.layoutInfo.viewportStartOffset
        val row = rows().firstOrNull { place >= it.offset && place < it.offset + it.size } ?: return false
        val key = row.key as? ServerRowKey ?: return false
        // Pinned folders stay with their server, and only what is saved has a place of its own.
        val old = servers.indexOfFirst { it.id == key.server }
        if (key.folder != null || old < 0 || servers.size < 2) return false
        settling?.cancel()
        settling = null
        index = old
        top = row.offset.toFloat()
        server = key.server
        finger = y
        return true
    }

    internal fun drag(by: Float, servers: List<SavedServer>) {
        top += by
        finger += by
        update(servers)
    }

    /** Swaps places with those whose middle it has passed. */
    internal fun update(servers: List<SavedServer>) {
        val server = server ?: return
        val groups = rows().groupBy { (it.key as? ServerRowKey)?.server }
        val height = groups[server]?.let(::height) ?: return
        val middle = top + height / 2
        val order = arrange(servers)
        val above = order.withIndex().count { (place, other) ->
            if (other.id == server) return@count false
            // Those that are off the screen are where they were.
            val group = groups[other.id] ?: return@count place < index
            group.first().offset + height(group) / 2 < middle
        }
        if (above == index) return
        // Or else the list would follow the first row to its new place.
        list.requestScrollToItem(list.firstVisibleItemIndex, list.firstVisibleItemScrollOffset)
        index = above
    }

    private fun height(group: List<LazyListItemInfo>) = group.last().run { offset + size } - group.first().offset.toFloat()

    /** How far to scroll now, as the finger is close to an end of the list. */
    internal fun overshoot(edge: Float): Float {
        val info = list.layoutInfo
        val start = info.beforeContentPadding + edge
        val end = info.viewportSize.height - info.afterContentPadding - edge
        return if (finger < start) finger - start else if (finger > end) finger - end else 0f
    }

    internal fun finish(onMove: (String, Int) -> Unit) {
        val server = server ?: return
        rest = offset()
        settling = scope.launch {
            onMove(server, index)
            animate(rest, 0f) { value, _ -> rest = value }
            this@ServerDrag.server = null
            settling = null
        }
    }

    internal fun cancel(servers: List<SavedServer>) {
        index = servers.indexOfFirst { it.id == server }.coerceAtLeast(0)
        finish { _, _ -> }
    }
}

@Composable
fun rememberServerDrag(list: LazyListState, servers: List<SavedServer>): ServerDrag {
    val scope = rememberCoroutineScope()
    val drag = remember(list) { ServerDrag(list, scope) }
    val current by rememberUpdatedState(servers)
    val edge = with(LocalDensity.current) { 48.dp.toPx() }
    LaunchedEffect(drag, drag.isHeld) {
        while (drag.isHeld) {
            withFrameNanos {}
            val distance = drag.overshoot(edge)
            if (distance == 0f) continue
            list.scrollBy(distance.coerceIn(-edge, edge) / 4)
            drag.update(current)
        }
    }
    return drag
}

/** For the list itself, as rows can leave the screen on the way. */
@Composable
fun Modifier.dragsServers(drag: ServerDrag, servers: List<SavedServer>, onMove: (String, Int) -> Unit): Modifier {
    val current by rememberUpdatedState(servers)
    val move by rememberUpdatedState(onMove)
    return pointerInput(drag) {
        awaitEachGesture {
            // Before the rows and the list, which would take it for something else.
            val down = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial)
            if (!isHeld(down)) return@awaitEachGesture
            var y = down.position.y
            var isDragging = false
            while (true) {
                val change = next(down.id)
                if (change == null || change.changedToUpIgnoreConsumed()) {
                    // The system takes it back by saying that somebody else has used it.
                    if (isDragging && change?.isConsumed == false) drag.finish(move)
                    else if (isDragging) drag.cancel(current)
                    if (isDragging) change?.consume()
                    return@awaitEachGesture
                }
                if (!isDragging) {
                    if ((change.position - down.position).getDistance() > viewConfiguration.touchSlop) {
                        if (!drag.start(down.position.y, current)) return@awaitEachGesture
                        isDragging = true
                    }
                }
                change.consume()
                if (isDragging) {
                    drag.drag(change.position.y - y, current)
                    y = change.position.y
                }
            }
        }
    }
}

/** For rows of the server that is on its way, instead of what animates the others. */
fun Modifier.dragged(drag: ServerDrag): Modifier = zIndex(1f).graphicsLayer { translationY = drag.offset() }

private suspend fun AwaitPointerEventScope.next(id: PointerId): PointerInputChange? =
    awaitPointerEvent(PointerEventPass.Initial).changes.firstOrNull { it.id == id }

/** Whether it stays in place for long enough. */
private suspend fun AwaitPointerEventScope.isHeld(down: PointerInputChange): Boolean =
    withTimeoutOrNull(viewConfiguration.longPressTimeoutMillis) {
        while (true) {
            val change = next(down.id)
            if (change == null || change.changedToUpIgnoreConsumed()) break
            if ((change.position - down.position).getDistance() > viewConfiguration.touchSlop) break
        }
        false
    } ?: true
