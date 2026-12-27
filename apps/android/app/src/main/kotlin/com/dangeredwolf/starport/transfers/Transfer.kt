package com.dangeredwolf.starport.transfers

import android.os.SystemClock
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.ConflictAnswer
import com.dangeredwolf.starport.core.ConflictPrompter
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.Existing
import com.dangeredwolf.starport.core.Resolution
import com.dangeredwolf.starport.core.StarportException
import com.dangeredwolf.starport.core.Totals
import com.dangeredwolf.starport.core.TransferDetails
import com.dangeredwolf.starport.core.TransferDirection
import com.dangeredwolf.starport.core.TransferFiles
import com.dangeredwolf.starport.core.TransferGroup
import com.dangeredwolf.starport.core.TransferItem
import com.dangeredwolf.starport.core.TransferNeed
import com.dangeredwolf.starport.core.TransferPhase
import com.dangeredwolf.starport.core.TransferProgress
import com.dangeredwolf.starport.core.TransferServer
import com.dangeredwolf.starport.core.TransferState
import com.dangeredwolf.starport.core.TransferSummary
import com.dangeredwolf.starport.core.overallProgress
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.Dialogs
import com.dangeredwolf.starport.model.FileItem
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import java.io.File
import java.lang.ref.WeakReference
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Things copied or deleted by one action of the user, such as uploading five files. The core does it, and
 * this is what is known about it on the main thread. To copy and to move is from one server to another.
 */
class Transfer private constructor(
    val direction: TransferDirection,
    /** Where things are going to, or being deleted from, for display. */
    val place: String,
    private val app: AppModel,
    /** Both ends, for what is not in the queue. */
    private val direct: Ends?,
) {
    private class Ends(val connection: Connection, val source: Connection?)

    /** One of the things in it, as it was when it was asked for. */
    class Item internal constructor(internal val number: UInt, item: TransferItem) {
        val name = item.name
        val isFolder = item.isFolder
        val state = item.state
        val totals = item.totals

        /** The folder on the server that this changes. */
        val changes = item.changes?.let { ServerPath(it) }

        /** What is being deleted, or moved away from the other server. */
        internal val target = item.removes?.let { ServerPath(it) }

        /** Why there is nothing to show for it, or why a folder is incomplete. */
        val error: Throwable?
            get() = when (state) {
                TransferState.Waiting, TransferState.Running -> null
                is TransferState.Done -> state.problems.firstOrNull()?.let { first ->
                    val more = state.problems.size - 1
                    StarportException.Failed(
                        first.kind, if (more == 0) first.message
                        else localizedCount(R.plurals.and_more_problems, more.toLong(), first.message),
                    )
                }
                TransferState.Skipped, TransferState.Cancelled, TransferState.Interrupted ->
                    StarportException.Failed(ErrorKind.CANCELLED, localized(R.string.it_was_stopped))
                is TransferState.Failed -> StarportException.Failed(state.kind, state.message)
            }
    }

    private lateinit var group: TransferGroup
    private var server: TransferServer? = null
    private var sourceServer: TransferServer? = null

    /** What is only there for this, if it is not in the queue. */
    private var staging: Staging? = null

    /** What this goes on with, see `TransferCenter.redoDenied`. */
    internal var original: Transfer? = null

    /** Called for each item that has ended, if this is not in the queue. */
    internal var onItemEnd: (Item) -> Unit = {}

    /** One that ends with the app, see [TransferCenter]. */
    internal constructor(
        direction: TransferDirection, connection: Connection, place: String, app: AppModel, source: Connection? = null,
    ) : this(direction, place, app, Ends(connection, source)) {
        group = TransferGroup(connection.session, Conflicts(this))
        id = UUID.randomUUID().toString()
        refresh()
    }

    /** One of those in the queue. */
    internal constructor(group: TransferGroup, app: AppModel) :
        this(group.direction() ?: TransferDirection.COPY, group.place(), app, null) {
        this.group = group
        number = group.id()
        id = "queue-$number"
        refresh()
    }

    /** Stays the same after starting the app again, if it is in the queue. */
    internal var number: ULong = 0u
        private set
    lateinit var id: String
        private set

    /** Whether it goes on after the app was closed. */
    val isQueued: Boolean get() = direct == null

    /** Where things are going to, or else where they come from. Nothing if that is not open. */
    val connection: Connection? get() = direct?.connection ?: server?.let(app.connections::to)

    /** The other server, if things come from one, and if that is open. */
    val source: Connection? get() = if (direct != null) direct.source else sourceServer?.let(app.connections::to)
    val serverTitle: String get() = direct?.connection?.server?.title ?: server?.let(::title).orEmpty()
    val sourceTitle: String? get() = if (direct != null) direct.source?.server?.title else sourceServer?.let(::title)

    /** Whether the server is still saved, whatever its address is. */
    val isServerKnown: Boolean get() = server?.let { app.servers.of(it) != null } ?: true

    /** Where the servers are. */
    internal val addresses get() = listOfNotNull(server, sourceServer).mapNotNull { app.servers.of(it) }

    private fun title(server: TransferServer) = app.servers.of(server)?.title ?: server.name

    // What was known when it was last refreshed.

    /** How many things there are in it. */
    var count = 0
        private set

    /** How far along this was when it was last measured. */
    lateinit var progress: TransferProgress
        private set
    private lateinit var details: TransferDetails
    private lateinit var summary: TransferSummary

    /** When the last item ended, in milliseconds since the phone was started. Nothing while there is more to do. */
    internal var endTime: Long? = null
        private set

    /** Finds out what has changed. */
    internal fun refresh() {
        details = group.details()
        summary = group.summary()
        count = group.count().toInt()
        server = group.server()
        sourceServer = group.source()
        measure()
        if (!isOver) {
            endTime = null
        } else if (endTime == null) {
            // It may have been over before the app was started.
            val age = details.ended?.takeIf { isQueued }?.let { System.currentTimeMillis() - it * 1000 } ?: 0
            endTime = SystemClock.elapsedRealtime() - age.coerceAtLeast(0)
        }
    }

    /** Call regularly while this is active. */
    internal fun measure() {
        progress = group.progress()
    }

    /** There can be thousands, so only ask for what is of interest. */
    internal fun items(from: Int, most: Int): List<Item> =
        group.items(from.toUInt(), most.toUInt()).mapIndexed { index, item -> Item((from + index).toUInt(), item) }

    val items: List<Item> get() = items(0, Int.MAX_VALUE)

    /** What is going on in a folder. Of the files that are done, only some. */
    internal suspend fun files(item: Item, most: Int): TransferFiles? = group.files(item.number, 0u, most.toUInt())

    fun upload(file: File, folder: ServerPath, existing: Existing = Existing.FAIL) =
        added(group.addUpload(file.name, file.isDirectory, file.path, folder.remote, existing))

    fun download(item: FileItem, target: File, existing: Existing) =
        added(group.addDownload(item.name, item.path.remote, item.kind, target.path, existing))

    /** From the other server. To move something, the original is deleted once everything has arrived. */
    fun copy(item: FileItem, source: Connection, folder: ServerPath, existing: Existing = Existing.FAIL) = added(
        group.addCopy(
            item.name, source.session, item.path.remote, item.kind, folder.remote, existing,
            direction == TransferDirection.MOVE,
        )
    )

    fun delete(path: ServerPath, name: String, kind: EntryKind) = added(group.addDelete(name, path.remote, kind))

    /** Goes on with what the server did not permit another transfer, over the connection of this one. */
    internal fun takeOverDenied(other: Transfer) {
        for (number in other.summary.denied) group.takeOver(other.group, number)?.let(::added)
    }

    /**
     * Files that are only there for this. They stay for as long as there may be another try, even if the app is
     * closed in between.
     */
    fun keep(staging: Staging) = if (isQueued) group.addBaggage(staging.folder.path) else this.staging = staging

    /** Nothing in the queue begins before this. */
    internal fun ready() {
        group.ready()
        refresh()
    }

    private fun added(number: UInt) {
        if (!isQueued) follow(number)
    }

    /** The queue says by itself when something has ended. */
    private fun follow(number: UInt) {
        app.scope.launch {
            group.end(number)
            refresh()
            if (isOver && !canRetry) letGo()
            items(number.toInt(), 1).forEach(onItemEnd)
        }
    }

    private fun letGo() {
        staging?.remove()
        staging = null
    }

    val phase: TransferPhase get() = details.phase

    /** What the user has to do, if it waits for them. */
    val need: TransferNeed? get() = details.need

    /** Why it does not go on right now. */
    val trouble: String? get() = details.trouble
    val triesAgain: Boolean get() = details.retriesInSeconds != null

    /** So soon that it is not worth going to sleep. */
    internal val triesAgainSoon: Boolean get() = (details.retriesInSeconds ?: ULong.MAX_VALUE) <= 60u

    /** Whether it goes on without the user, or is about to ask them something. */
    val isActive: Boolean get() = details.isActive

    /** Whether nothing is going to happen any more, unless the user wants it to. */
    val isOver: Boolean get() = details.isOver

    /** Whether the user should have a look. */
    val needsAttention: Boolean
        get() = if (isOver) problems.isNotEmpty()
        else phase == TransferPhase.WAITING_FOR_USER && need != TransferNeed.CONFLICT

    /** Whether it is over, with nothing left to say or do about it. */
    val isSettled: Boolean get() = isOver && summary.isSettled

    /** Whether clearing the list takes it off. */
    val isClearable: Boolean get() = if (isQueued) details.isClearable else !isActive

    /** Everything that did not work out, in sentences. */
    val problems: List<String> get() = summary.problems

    /** Whether there is nothing to show for it at all. */
    val hasFailed: Boolean get() = summary.hasFailed
    val wasCancelled: Boolean get() = summary.wasCancelled

    /** By Android, not by the user. */
    val wasPaused: Boolean get() = summary.wasInterrupted
    val canRetry: Boolean get() = isOver && summary.canRetry

    /** Whether this is safe to pick up again without asking. */
    val isSafeToRetry: Boolean get() = !isActive && summary.canResume
    val canPause: Boolean get() = isQueued && details.canPause
    val canResume: Boolean get() = isQueued && details.canResume

    /** Whether the user can change when it begins. */
    val canBeMoved: Boolean
        get() = isQueued && !isOver && phase != TransferPhase.PREPARING && phase != TransferPhase.TRANSFERRING
    val isPrioritized: Boolean get() = details.isPrioritized
    val skipped: Int get() = summary.skipped.toInt()

    /** What the server did not permit, once everything is over. */
    val denied: List<Item> get() = if (isActive) emptyList() else summary.denied.flatMap { items(it.toInt(), 1) }

    /** Whether that is all that went wrong. */
    val wasOnlyDenied: Boolean get() = summary.wasOnlyDenied
    val savedFiles: List<File> get() = summary.savedFiles.map(::File)

    fun cancel() = group.cancel()

    /** Leaves out one of the things in it. */
    internal fun cancel(item: Item) = group.cancelItem(item.number)

    /** Stays like this until the user wants it to go on, even if the app is started again. */
    fun pause() = group.pause()

    /** Stops because Android wants it to. It can go on later. */
    internal fun suspend() = group.suspend()

    /**
     * Picks up where it ended, or goes on with what is paused or waiting. If nobody has asked for it, this only
     * does what is safe.
     */
    internal fun retry(isAutomatic: Boolean = false) {
        for (number in group.retry(isAutomatic)) if (!isQueued) follow(number)
        refresh()
    }

    /** Takes it off the list for good. */
    internal fun forget() = letGo()

    /** Asks what to do with something whose name is taken. */
    internal suspend fun resolve(number: UInt, dialogs: Dialogs): ConflictAnswer =
        // The user may have settled that once and for all.
        app.preferences.conflictAnswer() ?: dialogs.conflict(items(number.toInt(), 1).single(), this)

    private class Conflicts(transfer: Transfer) : ConflictPrompter {
        /** The core holds on to this for as long as there is the transfer, which would then be forever. */
        private val transfer = WeakReference(transfer)

        override suspend fun resolve(item: UInt): ConflictAnswer = withContext(Dispatchers.Main) {
            transfer.get()?.run { direct?.connection?.let { resolve(item, it.dialogs) } }
                ?: ConflictAnswer(Resolution.STOP, false)
        }
    }
}

/** From 0 to 1, or nothing if there is no telling yet. */
val TransferProgress.fraction: Float? get() = permille?.let { it.toFloat() / 1000 }

/** For something that goes on by itself, and without its speed. */
val Totals.progress: TransferProgress get() = overallProgress(listOf(this))
