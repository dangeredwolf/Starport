package com.dangeredwolf.starport.ui

import android.view.KeyEvent
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.StarportApp
import com.dangeredwolf.starport.core.CoreJob
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.model.isCancellation
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.reason
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch

/** What an activity is busy with and has to say, whatever it shows. */
class Stage : ViewModel() {
    val app: AppModel = StarportApp.instance.model

    class Busy(val title: String) {
        internal var work: Deferred<*>? = null

        /** Has more to say about how far along it is. */
        var job: CoreJob? by mutableStateOf(null)

        fun cancel() = work?.cancel()
    }

    data class Message(val text: String, val action: String? = null, val onAction: () -> Unit = {})

    var busy: Busy? by mutableStateOf(null)
        private set
    val messages = Channel<Message>(Channel.BUFFERED)

    fun say(text: String, action: String? = null, onAction: () -> Unit = {}) {
        messages.trySend(Message(text, action, onAction))
    }

    /** Runs something that the user asked for, and says so if it did not work. */
    fun attempt(problem: String, work: suspend () -> Unit): Job = viewModelScope.launch {
        try {
            work()
        } catch (error: Exception) {
            if (!error.isCancellation) say(localized(R.string.problem_and_reason, problem, error.reason))
        }
    }

    /** Has the user wait for `work`, which they can cancel. */
    suspend fun <T> waiting(title: String, work: suspend (Busy) -> T): T = coroutineScope {
        val busy = Busy(title)
        val running = async { work(busy) }
        busy.work = running
        this@Stage.busy = busy
        try {
            running.await()
        } finally {
            if (this@Stage.busy === busy) this@Stage.busy = null
        }
    }

    private val keyHandlers = mutableListOf<(KeyEvent) -> Boolean>()

    /** Whatever was shown last gets to decide first. */
    fun handle(event: KeyEvent): Boolean = keyHandlers.asReversed().any { it(event) }

    fun addKeyHandler(handler: (KeyEvent) -> Boolean): () -> Unit {
        keyHandlers += handler
        return { keyHandlers -= handler }
    }
}

val LocalStage = staticCompositionLocalOf<Stage> { error("There is no stage.") }

/** Keys that nothing else wants, for as long as this is shown. */
@Composable
fun KeyHandler(handler: (KeyEvent) -> Boolean) {
    val stage = LocalStage.current
    val current by rememberUpdatedState(handler)
    DisposableEffect(stage) {
        val remove = stage.addKeyHandler { current(it) }
        onDispose(remove)
    }
}
