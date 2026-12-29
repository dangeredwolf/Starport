package com.dangeredwolf.starport.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.Search
import com.dangeredwolf.starport.core.SearchFailure
import com.dangeredwolf.starport.core.SearchState
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Change
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.FileOrder
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.cancellable
import com.dangeredwolf.starport.model.isTransient
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class FolderModel(
    private val app: AppModel,
    initial: SavedServer,
    path: ServerPath?,
    private val start: String? = null,
    initialHighlight: ServerPath? = null,
) : ViewModel() {
    /** Its name and the like may change while it is in use. */
    var server: SavedServer by mutableStateOf(
        app.servers[initial.id]?.takeIf { it.isSameConnection(initial) } ?: initial
    )
        private set

    /** Unknown until connected, if the server decides where to start. */
    var path: ServerPath? by mutableStateOf(path)
        private set
    var connection: Connection by mutableStateOf(app.connections.open(server))
        private set

    /** Everything the server listed, in no particular order. */
    private var items: List<FileItem>? by mutableStateOf(null)

    /** What the user gets to see of it. `null` before there is anything. */
    var shown: List<FileItem>? by mutableStateOf(null)
        private set
    var error: Throwable? by mutableStateOf(null)
        private set

    /** The user asked for it, rather than it being up to date by itself. */
    var isRefreshing by mutableStateOf(false)
        private set
    private var task: Job? = null

    /** What the user looks for, here and in all folders below. `null` when not searching. */
    var query: String? by mutableStateOf(null)

    /** What came of it so far. */
    class Results(state: SearchState) {
        val items: List<FileItem> = state.hits.map(::FileItem)
        val missed: Int = state.missed.toInt()
        val wasDenied: Boolean = state.wasDenied
        val isRunning: Boolean = state.isRunning
        val isPartial: Boolean = state.isPartial

        /** Why it ended early, unless the user wanted that. */
        val failure: SearchFailure? = state.failure?.takeIf { it.kind != ErrorKind.CANCELLED }
    }

    /** `null` as long as there is nothing to look for. */
    var results: Results? by mutableStateOf(null)
        private set
    private var search: Search? = null
    private var following: Job? = null
    var selection: Set<String> by mutableStateOf(emptySet())
        private set

    /** Something new, to be scrolled to once it is there. */
    var highlight: ServerPath? by mutableStateOf(initialHighlight)

    val title: String get() = path?.name?.decodeToString() ?: server.title
    val canSearchWithSudo: Boolean
        get() = connection.canElevate && results?.let { it.wasDenied && it.failure == null } == true
    val canChange: Boolean get() = path?.let { !connection.isTopList(it) } ?: false
    val selected: List<FileItem> get() = shown.orEmpty().filter { it.key in selection }

    init {
        load()
        viewModelScope.launch {
            app.servers.servers.collect { servers ->
                servers.firstOrNull { it.id == server.id && it.isSameConnection(server) }?.let { server = it }
            }
        }
        viewModelScope.launch {
            app.connections.changes.collect { change ->
                if (change is Change.Folder && change.folder == this@FolderModel.path && change.server.isSameConnection(server)) {
                    load(fresh = true)
                }
            }
        }
        viewModelScope.launch {
            app.networkChanges.collect { if (error?.isTransient == true) reload() }
        }
        viewModelScope.launch {
            data class Wanted(val folder: ServerPath?, val text: String, val hidden: Boolean)
            snapshotFlow { Wanted(path, query.orEmpty().trim(), app.preferences.showsHiddenFiles) }
                .collect { look(isNew = false) }
        }
        viewModelScope.launch {
            data class View(val items: List<FileItem>?, val order: FileOrder, val hidden: Boolean)
            snapshotFlow {
                View(results?.items ?: items, app.preferences.order, app.preferences.showsHiddenFiles)
            }.collectLatest { view ->
                shown = view.items?.let { all ->
                    // Comparing names the way people do takes a while.
                    withContext(Dispatchers.Default) {
                        view.order.sort(all.filter { view.hidden || !it.isHidden })
                    }
                }
                val keys = shown.orEmpty().mapTo(HashSet()) { it.key }
                if (!keys.containsAll(selection)) selection = selection.intersect(keys)
            }
        }
    }

    /** Goes on in sudo mode, or without it. What is shown stays until there is something newer. */
    fun useSudo(elevated: Connection?) {
        val next = elevated ?: app.connections[server.id] ?: return
        if (connection === next) return
        connection = next
        load(fresh = true)
        // As root, only what was not permitted before is left to look into. The other way around, there may be
        // results that are out of reach now.
        if (next.isElevated) search?.goOn(next.session) else look(isNew = true)
    }

    /** Looks for what the user has typed. Unless it `isNew`, this makes use of what was found before. */
    private fun look(isNew: Boolean) {
        following?.cancel()
        val previous = search
        search = null
        val text = query.orEmpty().trim()
        val folder = path
        if (text.isNotEmpty() && folder != null) {
            val next = connection.session.search(
                folder.remote, text, app.preferences.showsHiddenFiles, previous.takeIf { !isNew },
            )
            search = next
            following = viewModelScope.launch { follow(next) }
        } else results = null
        previous?.end()
        previous?.close()
    }

    private suspend fun follow(search: Search) {
        var state = search.state()
        while (true) {
            val next = withContext(Dispatchers.Default) { Results(state) }
            if (this.search !== search) return
            results = next
            state = cancellable { search.changed(state.revision, it) }
        }
    }

    override fun onCleared() {
        search?.end()
    }

    /** What is shown stays until the answer is there. */
    private fun load(fresh: Boolean = false) {
        task?.cancel()
        if (items == null) {
            error = null
            items = path?.let { connection.lastKnownContents(it) }
        }
        task = viewModelScope.launch {
            try {
                val folder = path ?: connection.startFolder(start ?: server.folder).also { path = it }
                items = connection.contents(folder, fresh)
                error = null
                isRefreshing = false
            } catch (failure: Exception) {
                // Somebody else has taken over. `task` may already be theirs, so it cannot tell.
                if (!isActive) return@launch
                isRefreshing = false
                error = failure
                // While the server is out of reach, what was there last is better than nothing.
                if (!failure.isTransient) items = null
            }
        }
    }

    fun refresh() {
        isRefreshing = items != null
        load(fresh = true)
        if (query != null) look(isNew = true)
    }

    /** Starts over after a failure, with a new connection if the old one was given up. */
    fun reload() {
        if (!connection.isElevated) connection = app.connections.open(server)
        load(fresh = true)
        if (query != null) look(isNew = true)
    }

    fun stop() {
        task?.cancel()
        isRefreshing = false
        if (items == null) error = CancellationException()
    }

    fun toggle(item: FileItem) {
        selection = if (item.key in selection) selection - item.key else selection + item.key
    }

    /** Everything from the last one that was selected up to this one. */
    fun extend(item: FileItem) {
        val all = shown.orEmpty()
        val from = all.indexOfLast { it.key in selection }.coerceAtLeast(0)
        // It may have changed since it was drawn, or be gone.
        val to = all.indexOfFirst { it.key == item.key }
        if (to < 0) return
        selection = selection + all.subList(minOf(from, to), maxOf(from, to) + 1).map { it.key }
    }

    fun select(items: List<FileItem>) {
        selection = items.mapTo(HashSet()) { it.key }
    }

    fun selectAll() = select(shown.orEmpty())
    fun clearSelection() = select(emptyList())
}
