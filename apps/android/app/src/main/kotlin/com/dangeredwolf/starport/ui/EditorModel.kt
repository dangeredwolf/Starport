package com.dangeredwolf.starport.ui

import android.text.Editable
import android.text.SpannableStringBuilder
import android.text.format.DateUtils
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.edits.Draft
import com.dangeredwolf.starport.edits.Stamp
import com.dangeredwolf.starport.edits.TextFormat
import com.dangeredwolf.starport.edits.WorkingCopies
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.Question
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.errorKind
import com.dangeredwolf.starport.model.isCancellation
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.versionIfAny
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class EditorModel(
    private val stage: Stage,
    val server: SavedServer,
    path: ServerPath,
    /** Whether this was opened in sudo mode, or needed it since. It is asked for again if that is over by then. */
    private var needsSudo: Boolean = false,
) : ViewModel() {
    private val app = stage.app
    var path by mutableStateOf(path)
        private set
    val name: String get() = path.displayName

    /** Asks to enter sudo mode for something. */
    var enterSudo: (suspend (Connection, String) -> Connection?)? = null

    /** What the server had when this was opened, or saved last. */
    private var version: String? = null

    /** The same for the copy here, which other apps may change as well. */
    private var seen: Stamp? = null
    private var format = TextFormat()

    /** What the text field shows. It works on this directly. */
    var buffer: Editable by mutableStateOf(SpannableStringBuilder())
        private set

    /** Goes up when there is another `buffer`. */
    var edition by mutableIntStateOf(0)
        private set
    var isLoading by mutableStateOf(true)
        private set
    var error: Throwable? by mutableStateOf(null)
        private set
    var isEdited by mutableStateOf(false)
        private set
    var isSaving by mutableStateOf(false)
        private set
    var isClosed by mutableStateOf(false)
        private set
    private var saving: Deferred<Boolean>? = null
    private var keeping: Job? = null

    /** Tells one state of the text from another without comparing all of it. */
    private var changes = 0

    init {
        load()
    }

    fun load(ignoresDraft: Boolean = false) {
        isLoading = true
        error = null
        viewModelScope.launch {
            try {
                // First, as what was typed here does not depend on the server, or on whether the file is still there.
                val draft = if (ignoresDraft) null else withContext(Dispatchers.IO) { app.drafts.find(server, path) }
                if (draft != null) {
                    when (askAbout(draft)) {
                        0 -> {
                            version = draft.version
                            seen = draft.seen
                            format = draft.format
                            show(draft.text, isEdited = true)
                            return@launch
                        }
                        1 -> forgetDraft(path)
                        else -> {
                            isClosed = true
                            return@launch
                        }
                    }
                }
                val copy = permitted(localized(R.string.opening, path.text)) { app.edits.prepare(it, path) }
                val data = withContext(Dispatchers.IO) {
                    // It may have grown since it was opened the last time.
                    if (copy.content.length() > TextFormat.LIMIT) throw IOException(localized(R.string.it_is_too_large_to_be))
                    seen = Stamp.of(copy.content)
                    copy.content.readBytes()
                }
                version = copy.record.version
                forgetDraft(path)
                val (text, format) = withContext(Dispatchers.Default) { TextFormat.decode(data) }
                this@EditorModel.format = format
                show(text, isEdited = false)
            } catch (failure: Exception) {
                if (failure is CancellationException) throw failure
                error = failure
                isLoading = false
            }
        }
    }

    /** Does something in sudo mode if the server does not permit it otherwise. The user is asked first. */
    private suspend fun <T> permitted(task: String, work: suspend (Connection) -> T): T {
        val ordinary = app.connections.reopen(server)
        app.connections.sudo(server)?.takeIf { needsSudo }?.let { return work(it) }
        try {
            return work(ordinary)
        } catch (failure: Exception) {
            if (failure.errorKind != ErrorKind.PERMISSION_DENIED) throw failure
            val elevated = enterSudo?.invoke(ordinary, task) ?: throw failure
            needsSudo = true
            return work(elevated)
        }
    }

    private fun show(text: String, isEdited: Boolean) {
        buffer = SpannableStringBuilder(text)
        edition++
        this.isEdited = isEdited
        isLoading = false
    }

    private suspend fun askAbout(draft: Draft): Int? {
        val isRecent = System.currentTimeMillis() - draft.time < DateUtils.MINUTE_IN_MILLIS
        val time = DateUtils.getRelativeTimeSpanString(draft.time)
        return app.dialogs.ask(
            Question(
                R.drawable.ic_edit, localized(R.string.unsaved_changes),
                if (isRecent) localized(R.string.your_edits_from_a_moment_ago)
                else localized(R.string.your_edits_from_havent_uploaded, time),
                choices = listOf(
                    Question.Choice(localized(R.string.keep_editing)),
                    Question.Choice(localized(R.string.discard_changes), isDestructive = true),
                ),
                wayOut = localized(R.string.close),
            )
        ).choice
    }

    fun changed() {
        isEdited = true
        changes++
        keeping?.cancel()
        keeping = viewModelScope.launch {
            delay(1000)
            keepDraft()
        }
    }

    /** So that nothing is lost, whatever happens to the app. */
    fun keepDraft(): Job? {
        if (!isEdited) return null
        val draft = Draft(server, path, version, seen, buffer.toString(), format)
        // This has to work out even if the user leaves right now.
        return app.scope.launch(Dispatchers.IO) {
            runCatching { app.drafts.keep(draft) }.onFailure { Log.e("Starport", "Cannot keep a draft", it) }
        }
    }

    private suspend fun forgetDraft(path: ServerPath) {
        keeping?.cancel()
        withContext(Dispatchers.IO) { app.drafts.remove(server, path) }
    }

    fun revert() = load(ignoresDraft = true)

    fun save() {
        viewModelScope.launch { store() }
    }

    /** Returns whether everything is on the server now. */
    private suspend fun store(): Boolean {
        saving?.let { return it.await() }
        if (!isEdited) return true
        // Leaving the screen is no reason to stop.
        val task = app.scope.async { upload() }
        saving = task
        isSaving = true
        try {
            return task.await()
        } finally {
            saving = null
            isSaving = false
        }
    }

    private suspend fun upload(): Boolean {
        val text = buffer.toString()
        val edition = changes
        val data = withContext(Dispatchers.Default) { format.encode(text) } ?: run {
            val answer = app.dialogs.ask(
                Question(
                    R.drawable.ic_font, localized(R.string.save_as_utf_8_question),
                    localized(R.string.cant_represent_some_characters_in_this, format.encoding),
                    choices = listOf(Question.Choice(localized(R.string.save_as_utf_8))),
                )
            )
            if (answer.choice == null) return false
            format = format.asUtf8()
            checkNotNull(format.encode(text))
        }
        val before = path
        // In case this takes longer than the app is allowed to live.
        keepDraft()?.join()
        val saved = try {
            permitted(localized(R.string.saving, path.text)) { store(data, it) } ?: return false
        } catch (failure: Exception) {
            if (!failure.isCancellation) stage.attempt(localized(R.string.could_not_save, name)) { throw failure }
            return false
        }
        version = saved.version
        // Otherwise the copy here is still the one from before, or somebody else's by now.
        if (saved.stamp != null || saved.path != before) seen = saved.stamp
        path = saved.path
        if (path != before) stage.say(localized(R.string.saved_as, name))
        if (path != before) forgetDraft(before)
        // Typing does not have to wait for the server.
        if (edition != changes) keepDraft() else {
            forgetDraft(path)
            isEdited = false
        }
        return true
    }

    /** Asks what to do if the server has something else by now. `null` if the user decided to do nothing. */
    private suspend fun store(data: ByteArray, connection: Connection): WorkingCopies.Saved? {
        var expected = version
        var asCopy = false
        while (true) {
            try {
                return app.edits.save(connection, path, data, expected, seen, asCopy)
            } catch (failure: Exception) {
                if (failure.errorKind != ErrorKind.REMOTE_CHANGED && failure.errorKind != ErrorKind.ALREADY_EXISTS) throw failure
            }
            val current = connection.session.versionIfAny(path)
            val question = if (current != null) Question(
                R.drawable.ic_difference, localized(R.string.was_changed_on_the_server, name),
                localized(R.string.keep_both_saves_your_copy_under),
                choices = listOf(
                    Question.Choice(localized(R.string.keep_both)),
                    Question.Choice(localized(R.string.replace_their_version), isDestructive = true),
                ),
            ) else Question(
                R.drawable.ic_difference, localized(R.string.file_was_deleted_on_the_server, name),
                localized(R.string.saving_will_recreate_the_file_on), choices = listOf(Question.Choice(localized(R.string.save_anyway))),
            )
            val choice = app.dialogs.ask(question).choice ?: return null
            asCopy = current != null && choice == 0
            expected = current
        }
    }

    fun close() {
        if (!isEdited) {
            isClosed = true
            return
        }
        viewModelScope.launch {
            val answer = app.dialogs.ask(
                Question(
                    R.drawable.ic_save, localized(R.string.save_your_changes_to, name),
                    choices = listOf(
                        Question.Choice(localized(R.string.save)),
                        Question.Choice(localized(R.string.discard_changes), isDestructive = true),
                    ),
                    wayOut = localized(R.string.keep_editing),
                )
            )
            when (answer.choice) {
                0 -> if (store() && !isEdited) isClosed = true
                1 -> {
                    isEdited = false
                    forgetDraft(path)
                    isClosed = true
                }
            }
        }
    }
}
