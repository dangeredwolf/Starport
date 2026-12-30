package com.dangeredwolf.starport.ui

import android.content.ClipboardManager
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.text.format.DateUtils
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.SshKeyKind
import com.dangeredwolf.starport.model.PrivateKey
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.nameOf
import java.io.IOException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

@Composable
fun KeysScreen(nav: Navigator, snackbars: SnackbarHostState) {
    val stage = LocalStage.current
    val store = stage.app.keys
    val context = LocalContext.current
    val keys by store.keys.collectAsStateWithLifecycle()
    var isNaming by remember { mutableStateOf(false) }
    var isMenuOpen by remember { mutableStateOf(false) }

    fun make(problem: String, work: suspend () -> PrivateKey) {
        stage.attempt(problem) { nav.open(Key(withContext(Dispatchers.IO) { work() }.id)) }
    }

    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri: Uri? ->
        if (uri != null) make(localized(R.string.could_not_add_the_key)) {
            val data = context.contentResolver.openInputStream(uri)?.use { input ->
                // Nobody has a key that is this large, but large files are easily picked by accident.
                val buffer = ByteArray(100_000)
                var size = 0
                while (size < buffer.size) {
                    val count = input.read(buffer, size, buffer.size - size)
                    if (count < 0) return@use buffer.copyOf(size)
                    size += count
                }
                throw IOException(localized(R.string.this_file_is_too_large_to))
            } ?: throw IOException(localized(R.string.the_file_cannot_be_read))
            store.add(data.decodeToString(), context.contentResolver.nameOf(uri) ?: localized(R.string.imported_key))
        }
    }

    RowsScreen(
        localized(R.string.ssh_keys), snackbars, nav::back,
        actions = {
            Box {
                ActionButton(R.drawable.ic_add, localized(R.string.add_key)) { isMenuOpen = true }
                DropdownMenu(isMenuOpen, { isMenuOpen = false }) {
                    MenuEntry(localized(R.string.generate_key), R.drawable.ic_key) {
                        isMenuOpen = false
                        isNaming = true
                    }
                    MenuEntry(localized(R.string.import_from_a_file), R.drawable.ic_file_open) {
                        isMenuOpen = false
                        pick.launch(arrayOf("*/*"))
                    }
                    MenuEntry(localized(R.string.paste_private_key), R.drawable.ic_paste) {
                        isMenuOpen = false
                        val clip = context.getSystemService(ClipboardManager::class.java).primaryClip
                        val text = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(context)?.toString().orEmpty()
                        make(localized(R.string.could_not_add_the_key)) { store.add(text, localized(R.string.pasted_key)) }
                    }
                }
            }
        },
    ) {
        if (keys.isEmpty()) EmptyState(
            R.drawable.ic_vpn_key, localized(R.string.no_ssh_keys), Modifier.padding(top = 32.dp), isAlone = false,
        ) {
            Button({ isNaming = true }) { Text(localized(R.string.generate_key)) }
            OutlinedButton({ pick.launch(arrayOf("*/*")) }) { Text(localized(R.string.import_from_a_file)) }
        }
        keys.forEachIndexed { index, key ->
            GroupRow(index, keys.size, key.name, detail = key.kind.ifEmpty { null }, icon = R.drawable.ic_key) {
                nav.open(Key(key.id))
            }
        }
        if (keys.isNotEmpty()) Note(
            localized(R.string.starport_tries_keys_in_order_unless)
        )
    }
    if (isNaming) {
        var kind by remember { mutableStateOf(SshKeyKind.ED25519) }
        NameDialog(
            localized(R.string.new_ssh_key), localized(R.string.generate), localized(R.string.starport_on, Build.MODEL),
            localized(R.string.the_public_key_includes_this_name), isFile = false, onDismiss = { isNaming = false },
            more = {
                Choices(SshKeyKind.entries, kind, { localized(it.title) }) { kind = it }
                Text(localized(kind.explanation), style = MaterialTheme.typography.bodySmall)
            },
        ) { name ->
            isNaming = false
            make(localized(R.string.could_not_generate_a_key)) { store.generate(name, kind) }
        }
    }
}

private val SshKeyKind.title: Int
    get() = when (this) {
        SshKeyKind.ED25519 -> R.string.key_kind_ed25519
        SshKeyKind.ML_DSA -> R.string.key_kind_ml_dsa
    }

private val SshKeyKind.explanation: Int
    get() = when (this) {
        SshKeyKind.ED25519 -> R.string.ed25519_keys_work_with_almost
        SshKeyKind.ML_DSA -> R.string.ml_dsa_keys_also_withstand
    }

/** One key, and what a server needs to know to accept it. */
@Composable
fun KeyScreen(id: String, nav: Navigator, snackbars: SnackbarHostState) {
    val stage = LocalStage.current
    val store = stage.app.keys
    val context = LocalContext.current
    val keys by store.keys.collectAsStateWithLifecycle()
    var isRenaming by remember { mutableStateOf(false) }
    var isDeleting by remember { mutableStateOf(false) }
    val key = keys.firstOrNull { it.id == id } ?: return Box(Modifier.fillMaxSize())
    val half = remember(key) { key.info }?.public

    RowsScreen(
        key.name, snackbars, nav::back,
        actions = {
            ActionButton(R.drawable.ic_edit, localized(R.string.rename)) { isRenaming = true }
            ActionButton(R.drawable.ic_delete, localized(R.string.delete)) { isDeleting = true }
        },
    ) {
        GroupRow(0, 2, localized(R.string.type), detail = key.kind.ifEmpty { localized(R.string.unknown) })
        GroupRow(
            1, 2, localized(R.string.added),
            detail = DateUtils.formatDateTime(context, key.created, DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_SHOW_YEAR),
        )
        SectionTitle(localized(R.string.public_key))
        if (half == null) return@RowsScreen Note(localized(R.string.unlock_this_key_to_view_its))
        SegmentedListItem(
            ListItemDefaults.segmentedShapes(0, 3), Modifier.padding(bottom = ListItemDefaults.SegmentedGap),
            colors = rowColors(),
        ) {
            SelectionContainer {
                Text(half.line, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
        GroupRow(1, 3, localized(R.string.copy_public_key), icon = R.drawable.ic_copy) { copyText(context, half.line) }
        GroupRow(2, 3, localized(R.string.share_public_key), icon = R.drawable.ic_share) {
            val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, half.line)
            context.startActivity(Intent.createChooser(send, null))
        }
        Note(localized(R.string.add_this_key_to_ssh_authorized))
        SectionTitle(localized(R.string.fingerprint))
        SegmentedListItem(ListItemDefaults.segmentedShapes(0, 1), colors = rowColors()) {
            SelectionContainer {
                Text(half.fingerprint, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
    if (isRenaming) NameDialog(
        localized(R.string.rename_key), localized(R.string.rename), key.name, isFile = false,
        onDismiss = { isRenaming = false },
    ) { name ->
        isRenaming = false
        stage.attempt(localized(R.string.could_not_rename_the_key)) { withContext(Dispatchers.IO) { store.rename(key, name) } }
    }
    if (isDeleting) ConfirmDialog(
        localized(R.string.delete_question, key.name), localized(R.string.deleting_this_key_may_lock_you),
        localized(R.string.delete), onDismiss = { isDeleting = false },
    ) {
        isDeleting = false
        nav.back()
        stage.attempt(localized(R.string.could_not_delete_the_key)) { withContext(Dispatchers.IO) { store.remove(key) } }
    }
}
