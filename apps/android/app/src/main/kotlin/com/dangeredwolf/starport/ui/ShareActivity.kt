package com.dangeredwolf.starport.ui

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.model.Connection
import com.dangeredwolf.starport.model.SavedServer
import com.dangeredwolf.starport.model.ServerPath
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.transfers.Staging
import java.io.FileNotFoundException

class ShareActivity : ComponentActivity() {
    private val stage: Stage by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val app = stage.app
        // The user may have picked the server along with the app.
        val chosen = intent.getStringExtra(Intent.EXTRA_SHORTCUT_ID)?.let { app.servers[it] }
        setContent {
            var server by remember { mutableStateOf<SavedServer?>(chosen) }
            val servers by app.servers.servers.collectAsStateWithLifecycle()
            val snackbars = remember { SnackbarHostState() }
            StarportTheme {
                CompositionLocalProvider(LocalStage provides stage) {
                    Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.surfaceContainer) {
                        when (val current = server) {
                            null -> ServerPicker(servers, ::finish) { server = it }
                            else -> FolderPicker(current, null, localized(R.string.upload_here), ::finish) { folder, connection ->
                                upload(folder, connection)
                            }
                        }
                        Box(Modifier.fillMaxSize().systemBarsPadding(), Alignment.BottomCenter) { SnackbarHost(snackbars) }
                    }
                    BusyDialog(stage)
                    Messages(stage, snackbars)
                    QuestionHost(app)
                }
            }
        }
    }

    private val shared: List<Uri>
        get() = if (intent.action == Intent.ACTION_SEND_MULTIPLE) {
            if (Build.VERSION.SDK_INT >= 33) intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
            else @Suppress("DEPRECATION") intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM).orEmpty()
        } else {
            listOfNotNull(
                if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                else @Suppress("DEPRECATION") intent.getParcelableExtra(Intent.EXTRA_STREAM)
            )
        }

    private fun upload(folder: ServerPath, connection: Connection) {
        stage.attempt(localized(R.string.could_not_read_the_files)) {
            val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)
            val uris = shared
            if (uris.isEmpty() && text == null) return@attempt stage.say(localized(R.string.there_is_nothing_to_upload))
            val staging = stage.app.transfers.staging()
            val files = try {
                stage.waiting(localized(R.string.getting_the_files_ready)) {
                    if (uris.isEmpty()) {
                        val name = intent.getStringExtra(Intent.EXTRA_SUBJECT)?.take(80)?.ifBlank { null } ?: localized(R.string.shared_text)
                        listOf(staging.take(text.toString(), Staging.tidy("$name.txt")))
                    } else {
                        // Later versions have checked what the other app can read, as the manifest asks for.
                        if (Build.VERSION.SDK_INT < 35 && !uris.all { isOffered(this, it) }) {
                            throw FileNotFoundException(localized(R.string.the_file_cannot_be_read))
                        }
                        uris.map { staging.take(it) }
                    }
                }
            } catch (error: Exception) {
                staging.remove()
                throw error
            }
            // From here on it does without this activity.
            stage.app.transfers.upload(files, folder, connection, staging)
            Toast.makeText(this, localized(R.string.uploading_everything_to, folder.displayName), Toast.LENGTH_SHORT).show()
            finish()
        }
    }

    companion object {
        /**
         * Starport can always read what its own providers have, so that this says nothing about whether the other
         * app can. Such files are only taken if Starport has shared them itself.
         */
        internal fun isOffered(context: Context, uri: Uri): Boolean {
            // Android ignores the user that may come before it.
            val authority = uri.authority?.substringAfterLast('@') ?: return false
            val owner = context.packageManager.resolveContentProvider(authority, 0)?.packageName
            return owner != context.packageName || FileActions.hasShared(uri)
        }
    }
}
