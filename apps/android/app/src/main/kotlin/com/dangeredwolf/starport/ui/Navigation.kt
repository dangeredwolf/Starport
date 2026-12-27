package com.dangeredwolf.starport.ui

import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.navigation3.runtime.NavBackStack
import androidx.navigation3.runtime.NavKey
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.SudoPrompt
import com.dangeredwolf.starport.core.sudoLimitSeconds
import com.dangeredwolf.starport.core.use
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.cancellable
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.transfers.Transfer
import com.dangeredwolf.starport.transfers.deniedTask
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.delay
import kotlinx.serialization.Serializable

@Serializable
data object Servers : NavKey

/**
 * Without a path, it is wherever the server starts, or where `start` leads from the home folder. Only the
 * server knows where that is.
 */
@Serializable
data class Folder(
    val server: SavedServer,
    val path: ServerPath? = null,
    val start: String? = null,
    val highlight: ServerPath? = null,
) : NavKey

@Serializable
data class Editor(val server: SavedServer, val path: ServerPath) : NavKey

@Serializable
data object Settings : NavKey

@Serializable
data object Keys : NavKey

@Serializable
data class Key(val id: String) : NavKey

class Navigator(private val stack: NavBackStack<NavKey>, private val app: AppModel, val showTransfers: () -> Unit) {
    val current: NavKey? get() = stack.lastOrNull()

    // Never serialized into navigation keys or added to the app's shared connections.
    var sudo by mutableStateOf<Connection?>(null)
        private set

    /** The user is asked whether to enter sudo mode, and for the password. */
    class SudoQuestion(val prompt: SudoPrompt, val reason: String?) {
        internal class Answer(val password: String, val save: Boolean)

        internal val answer = CompletableDeferred<Answer?>()

        fun enter(password: String, save: Boolean) = answer.complete(Answer(password, save))
        fun cancel() = answer.complete(null)
    }

    var sudoQuestion by mutableStateOf<SudoQuestion?>(null)
        private set

    /** Those who need sudo mode while the user is already being asked wait for the same answer. */
    private var entering: Pair<Connection, CompletableDeferred<Connection?>>? = null

    /**
     * Asks to enter sudo mode, which this then stays in, and returns the connection of that, or `null` if the
     * user does not want to. Does not ask if that was done already. `task` is what the user has no permission
     * for, such as “Deleting this”.
     */
    suspend fun enterSudo(ordinary: Connection, stage: Stage, task: String? = null): Connection? {
        entering?.let { (connection, result) -> return if (connection === ordinary) result.await() else null }
        app.connections.sudo(ordinary.server)?.takeIf { it === sudo }?.let { return it }
        if (!ordinary.canElevate || !shows(ordinary)) return null
        val result = CompletableDeferred<Connection?>()
        entering = ordinary to result
        var entered: Connection? = null
        try {
            cancellable { ordinary.session.prepareSudo(it) }.use { prompt ->
                val question = SudoQuestion(prompt, task?.let { localized(R.string.requires_elevated_permissions, it) })
                sudoQuestion = question
                val answer = try {
                    question.answer.await()
                } finally {
                    sudoQuestion = null
                } ?: return null
                val session = stage.waiting(localized(R.string.entering_sudo_mode)) {
                    cancellable { prompt.confirm(answer.password, answer.save, it) }
                }
                val elevated = ordinary.elevated(session)
                if (!shows(ordinary) || isOver) elevated.close()
                else {
                    exitSudo()
                    app.connections.sudo = elevated
                    sudo = elevated
                    entered = elevated
                }
            }
            return entered
        } finally {
            entering = null
            result.complete(entered)
        }
    }

    /** Whether the user is still there to be asked, and it still is the connection that is used. */
    private fun shows(connection: Connection): Boolean {
        val server = when (val current = current) {
            is Folder -> current.server
            is Editor -> current.server
            else -> return false
        }
        return server.isSameConnection(connection.server) && app.connections.all.value.any { it === connection }
    }

    /** Asks to enter sudo mode for what the server did not permit, and then goes on with that. */
    suspend fun offerSudo(transfer: Transfer, stage: Stage) {
        val connection = transfer.connection ?: return
        if (transfer.denied.isEmpty() || !connection.canElevate) return
        val elevated = enterSudo(connection, stage, transfer.deniedTask) ?: return
        app.transfers.redoDenied(transfer, elevated)
    }

    /** Nobody should be root forever just because they forgot about it. */
    suspend fun watchSudo() {
        val connection = sudo ?: return
        val limit = sudoLimitSeconds()
        while (sudo === connection) {
            delay(minOf(limit, 15uL).toInt().seconds)
            val isBusy = app.transfers.active.any { it.connection === connection || it.source === connection }
            if (!isBusy && sudo === connection && connection.session.idleSeconds() >= limit) {
                Log.i("Starport", "Sudo mode was not used for a while")
                exitSudo()
            }
        }
    }

    fun exitSudo() {
        val connection = sudo ?: return
        sudo = null
        if (app.connections.sudo === connection) app.connections.sudo = null
        app.transfers.cancelDirect(connection)
        connection.close()
    }

    private var isOver = false

    /** Call when this is no longer used. */
    fun end() {
        isOver = true
        sudoQuestion?.cancel()
        exitSudo()
    }

    /** Where servers turned out to start. */
    private val starts = mutableMapOf<Folder, ServerPath>()

    fun started(folder: Folder, path: ServerPath) {
        starts[folder] = path
    }

    private fun path(folder: Folder) = folder.path ?: starts[folder]

    fun open(server: SavedServer, path: ServerPath, highlight: ServerPath? = null) {
        if (!returnTo(server, path)) stack += Folder(server, path, highlight = highlight)
        else if (highlight != null) stack[stack.lastIndex] = Folder(server, path, highlight = highlight)
    }

    /** From the list, which starts over. The folder is written like that of a server. */
    fun switchTo(server: SavedServer, folder: String = "") = switchTo(
        if (folder.startsWith("/")) Folder(server, ServerPath(folder)) else Folder(server, start = folder.ifEmpty { null })
    )

    fun switchTo(folder: Folder) {
        exitSudo()
        app.connections.open(folder.server)
        stack.removeAll { it !is Servers }
        stack += folder
        Shortcuts.used(app.context, folder.server)
    }

    /** Back to a folder that this one is in, rather than on to it. */
    fun goUp(server: SavedServer, path: ServerPath) {
        if (returnTo(server, path)) return
        // Going back from there should not lead down again.
        stack.removeAll { it is Folder && it.server.id == server.id && path(it)?.isInside(path) != false }
        stack += Folder(server, path)
    }

    /** No folder is there twice. */
    private fun returnTo(server: SavedServer, path: ServerPath): Boolean {
        val index = stack.indexOfLast { it is Folder && it.server.id == server.id && path(it) == path }
        if (index < 0) return false
        while (stack.size > index + 1) stack.removeAt(stack.lastIndex)
        return true
    }

    fun edit(server: SavedServer, path: ServerPath) = open(Editor(server, path))

    fun open(key: NavKey) {
        stack -= key
        stack += key
    }

    fun back() {
        if (stack.size > 1) stack.removeAt(stack.lastIndex)
        if (current is Servers) exitSudo()
    }

    /** What was shown of a server that is no longer connected. */
    fun leave(serverId: String) {
        if (sudo?.server?.id == serverId) exitSudo()
        stack.removeAll { it is Folder && it.server.id == serverId }
    }
}
