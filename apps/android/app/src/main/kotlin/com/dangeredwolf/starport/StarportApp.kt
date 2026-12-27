package com.dangeredwolf.starport

import android.app.Application
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ProcessLifecycleOwner
import androidx.work.Configuration
import com.dangeredwolf.starport.core.setLanguages
import com.dangeredwolf.starport.documents.StarportDocuments
import com.dangeredwolf.starport.model.AppModel
import com.dangeredwolf.starport.transfers.Staging
import com.dangeredwolf.starport.ui.Shortcuts
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch

class StarportApp : Application(), Configuration.Provider {
    /** The provider may need this before the rest is up. */
    val model by lazy { AppModel(this) }

    override val workManagerConfiguration: Configuration
        // The job for transfers must not be mistaken for one of these.
        get() = Configuration.Builder().setJobSchedulerJobIdRange(1000, 100_000).build()

    init {
        instance = this
    }

    override fun onCreate() {
        super.onCreate()
        chooseLanguage()
        val leftovers = Staging.removeLeftovers(this)
        Notices.prepare(this)
        model.watchNetwork()
        model.edits.recover()
        val scope = model.scope
        scope.launch(Dispatchers.IO) { leftovers?.deleteRecursively() }
        scope.launch {
            model.servers.servers.collect {
                StarportDocuments.serversChanged(this@StarportApp)
                Shortcuts.update(this@StarportApp, it)
            }
        }
        scope.launch { model.connections.changes.collect { StarportDocuments.follow(this@StarportApp, it) } }
        val isVisible = ProcessLifecycleOwner.get().lifecycle.currentStateFlow
            .map { it.isAtLeast(Lifecycle.State.STARTED) }.distinctUntilChanged()
        scope.launch {
            // Whoever is not looking has to be told that there is a question.
            combine(model.dialogs.open, isVisible, ::Pair).collect { (question, isVisible) ->
                if (question != null && !isVisible) Notices.question(this@StarportApp, question.question.title)
                else Notices.cancelQuestion(this@StarportApp)
            }
        }
        scope.launch {
            // Only now, as Android also starts this for other apps that look for files. Nobody would know then that
            // transfers are going on.
            isVisible.collect { if (it) model.transfers.resume() }
        }
    }

    /** The language may be another one from now on. Android starts the activities over by itself. */
    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        chooseLanguage()
        Notices.prepare(this)
    }

    /** The core has something to say as well. */
    private fun chooseLanguage() {
        setLanguages(resources.configuration.locales.toLanguageTags().split(','))
    }

    companion object {
        lateinit var instance: StarportApp
            private set
    }
}
