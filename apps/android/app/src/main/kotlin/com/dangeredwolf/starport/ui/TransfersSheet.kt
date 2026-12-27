package com.dangeredwolf.starport.ui

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.provider.DocumentsContract
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SegmentedListItem
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.TransferDirection
import com.dangeredwolf.starport.edits.WorkingCopies
import com.dangeredwolf.starport.model.FileKinds
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import com.dangeredwolf.starport.transfers.Transfer
import com.dangeredwolf.starport.transfers.TransferParts
import com.dangeredwolf.starport.transfers.TransferStatus
import com.dangeredwolf.starport.transfers.fraction
import com.dangeredwolf.starport.transfers.route
import java.io.File
import kotlinx.coroutines.delay

@Composable
fun TransfersSheet(nav: Navigator, onDismiss: () -> Unit) = ModalBottomSheet(onDismiss) {
    val stage = LocalStage.current
    val app = stage.app
    val context = LocalContext.current
    val center = app.transfers
    val pending by app.edits.pending.collectAsStateWithLifecycle()
    var opened by remember { mutableStateOf<Transfer?>(null) }
    var discarding by remember { mutableStateOf<WorkingCopies.Pending?>(null) }

    Row(Modifier.fillMaxWidth().padding(start = 24.dp, end = 12.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(
            localized(R.string.transfers), Modifier.weight(1f).semantics { heading() }, style = MaterialTheme.typography.titleLargeEmphasized,
        )
        if (center.canPauseAny) ActionButton(R.drawable.ic_pause, localized(R.string.pause_all), onClick = center::pauseAll)
        else if (center.canResumeAny) ActionButton(R.drawable.ic_play, localized(R.string.resume_all), onClick = center::resumeAll)
        TextButton(center::clearFinished, enabled = center.transfers.any { it.isClearable }) { Text(localized(R.string.clear)) }
    }
    if (center.transfers.isEmpty() && pending.isEmpty()) {
        return@ModalBottomSheet Box(Modifier.height(280.dp)) {
            EmptyState(R.drawable.ic_transfers, localized(R.string.no_transfers))
        }
    }
    LazyColumn(Modifier.fillMaxWidth().padding(horizontal = 12.dp).navigationBarsPadding()) {
        if (pending.isNotEmpty()) item { SectionTitle(localized(R.string.changes_waiting_to_be_uploaded)) }
        itemsIndexed(pending, key = { _, edit -> edit.id }) { index, edit ->
            SegmentedListItem(
                ListItemDefaults.segmentedShapes(index, pending.size), Modifier.padding(bottom = 2.dp).animateItem(),
                leadingContent = {
                    if (edit.problem == null) Symbol(R.drawable.ic_cloud_upload)
                    else Symbol(R.drawable.ic_sync_problem, tint = MaterialTheme.colorScheme.error)
                },
                supportingContent = {
                    Text(edit.problem ?: if (edit.isUploading) localized(R.string.uploading) else localized(R.string.waiting_for, edit.server.title))
                },
                trailingContent = {
                    Row {
                        ActionButton(R.drawable.ic_refresh, localized(R.string.try_again)) {
                            val ordinary = app.connections.all.value.firstOrNull { it.server.isSameConnection(edit.server) }
                            if (!edit.wasDenied || ordinary?.canElevate != true) app.edits.sync(edit.id)
                            else stage.attempt(localized(R.string.could_not_enter_sudo_mode)) {
                                val elevated = nav.enterSudo(ordinary, stage, localized(R.string.saving, edit.name))
                                app.edits.sync(edit.id, mayUseSudo = elevated != null)
                            }
                        }
                        ActionButton(R.drawable.ic_delete, localized(R.string.discard_changes)) { discarding = edit }
                    }
                },
                colors = rowColors(),
            ) { Text(edit.name) }
        }
        if (pending.isNotEmpty() && center.transfers.isNotEmpty()) item { SectionTitle(localized(R.string.transfers)) }
        itemsIndexed(center.transfers, key = { _, transfer -> transfer.id }) { index, transfer ->
            TransferRow(transfer, index, center.transfers.size, Modifier.animateItem(), center.beat) {
                if (transfer.problems.isNotEmpty()) opened = transfer else show(context, stage, transfer.savedFiles)
            }
        }
        item { Box(Modifier.height(16.dp)) }
    }

    opened?.let { transfer ->
        AlertDialog(
            onDismissRequest = { opened = null },
            title = { Text(TransferStatus.of(transfer).title) },
            text = {
                Text(transfer.problems.take(30).joinToString("\n\n"), Modifier.verticalScroll(rememberScrollState()))
            },
            confirmButton = {
                if (transfer.canRetry) Button({
                    opened = null
                    center.retry(transfer)
                }) { Text(localized(R.string.try_again)) }
            },
            dismissButton = { TextButton({ opened = null }) { Text(localized(R.string.close)) } },
        )
    }
    discarding?.let { edit ->
        ConfirmDialog(
            localized(R.string.discard_your_changes_to, edit.name),
            localized(R.string.the_file_on_stays_as_it, edit.server.title), localized(R.string.discard),
            onDismiss = { discarding = null },
        ) {
            discarding = null
            app.edits.discard(edit.id)
        }
    }
}

@Composable
private fun TransferRow(
    transfer: Transfer, index: Int, count: Int, modifier: Modifier,
    /** Only here to have this drawn again. */
    @Suppress("unused") beat: Long, onClick: () -> Unit,
) {
    val center = LocalStage.current.app.transfers
    val status = TransferStatus.of(transfer)
    val isActive = transfer.isActive
    val hasProblems = transfer.needsAttention
    var showsDetails by remember { mutableStateOf(false) }
    val colors = MaterialTheme.colorScheme
    SegmentedListItem(
        { if (transfer.isOver) onClick() else showsDetails = !showsDetails }, ListItemDefaults.segmentedShapes(index, count),
        modifier.segmentGap(index, count),
        leadingContent = {
            val icon = when (transfer.direction) {
                TransferDirection.DOWNLOAD -> R.drawable.ic_download
                TransferDirection.UPLOAD -> R.drawable.ic_upload
                TransferDirection.COPY, TransferDirection.MOVE -> R.drawable.ic_move
                TransferDirection.DELETE -> R.drawable.ic_delete
            }
            Symbol(
                if (hasProblems) R.drawable.ic_error else icon,
                tint = if (hasProblems) colors.error else if (isActive) colors.primary else colors.onSurfaceVariant,
            )
        },
        supportingContent = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (!transfer.isOver) {
                    val fraction = transfer.progress.fraction
                    val bar = Modifier.fillMaxWidth().padding(top = 8.dp)
                    // Only what is going on moves.
                    if (!isActive) LinearProgressIndicator({ fraction ?: 0f }, bar)
                    else if (fraction == null) LinearWavyProgressIndicator(bar) else LinearWavyProgressIndicator({ fraction }, bar)
                }
                Text(status.detail, maxLines = 3, overflow = TextOverflow.Ellipsis)
                if (showsDetails) TransferDetails(transfer)
            }
        },
        trailingContent = {
            Row {
                when {
                    transfer.canPause -> ActionButton(R.drawable.ic_pause, localized(R.string.pause)) { transfer.pause() }
                    transfer.canResume -> ActionButton(R.drawable.ic_play, localized(R.string.resume)) { center.retry(transfer) }
                    transfer.canRetry -> ActionButton(R.drawable.ic_refresh, localized(R.string.try_again)) { center.retry(transfer) }
                    !transfer.isOver -> ActionButton(R.drawable.ic_close, localized(R.string.stop)) { transfer.cancel() }
                }
                TransferMenu(transfer, showsDetails) { showsDetails = !showsDetails }
            }
        },
        colors = rowColors(),
    ) { Text(status.title, maxLines = 2, overflow = TextOverflow.Ellipsis) }
}

/** Everything else that can be done with it. */
@Composable
private fun TransferMenu(transfer: Transfer, showsDetails: Boolean, onDetails: () -> Unit) = Box {
    val center = LocalStage.current.app.transfers
    var isOpen by remember { mutableStateOf(false) }

    @Composable
    fun Entry(text: Int, icon: Int, isDestructive: Boolean = false, action: () -> Unit) =
        MenuEntry(localized(text), icon, isDestructive = isDestructive) {
            isOpen = false
            action()
        }
    ActionButton(R.drawable.ic_more_vert, localized(R.string.more)) { isOpen = true }
    DropdownMenu(isOpen, { isOpen = false }) {
        Entry(if (showsDetails) R.string.hide_details else R.string.show_details, R.drawable.ic_info, action = onDetails)
        if (transfer.canBeMoved) {
            val isFirst = transfer.isPrioritized
            Entry(if (isFirst) R.string.do_not_transfer_first else R.string.transfer_first, R.drawable.ic_sort) {
                center.prioritize(transfer, !isFirst)
            }
        }
        if (center.canShift(transfer, isUp = true)) {
            Entry(R.string.move_up, R.drawable.ic_arrow_upward) { center.shift(transfer, isUp = true) }
        }
        if (center.canShift(transfer, isUp = false)) {
            Entry(R.string.move_down, R.drawable.ic_arrow_downward) { center.shift(transfer, isUp = false) }
        }
        if (transfer.isOver) Entry(R.string.remove_from_list, R.drawable.ic_close) { center.remove(transfer) }
        else Entry(R.string.stop, R.drawable.ic_close, isDestructive = true) { transfer.cancel() }
    }
}

/** What there is in it, and how far along each is. */
@Composable
private fun TransferDetails(transfer: Transfer) {
    val contents by produceState<TransferParts?>(null, transfer) {
        while (true) {
            value = TransferParts.of(transfer, 20)
            delay(1000)
        }
    }
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(transfer.route)
        contents?.run {
            for (part in parts) {
                val color = if (part.isProblem) MaterialTheme.colorScheme.error else Color.Unspecified
                Text(
                    "${part.name} · ${part.detail}", color = color, maxLines = 2, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            if (others > 0) Text(localizedCount(R.plurals.more_items, others), style = MaterialTheme.typography.bodySmall)
        }
    }
}

/** Opens what was downloaded, or where it is if it is more than one file. */
private fun show(context: Context, stage: Stage, files: List<File>) {
    val there = files.filter { it.exists() }
    if (files.isEmpty()) return
    if (there.isEmpty()) return stage.say(localized(R.string.it_is_no_longer_in_download))
    val file = there.singleOrNull()?.takeIf { it.isFile }
    val intent = if (file != null) {
        Intent(Intent.ACTION_VIEW).setDataAndType(
            FileProvider.getUriForFile(context, "${context.packageName}.files", file), FileKinds.mimeType(file.name),
        ).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
    } else {
        val folder = there.singleOrNull()?.let { "/${it.name}" }.orEmpty()
        Intent(Intent.ACTION_VIEW).setDataAndType(
            DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", "primary:Download/Starport$folder"),
            DocumentsContract.Document.MIME_TYPE_DIR,
        )
    }
    try {
        context.startActivity(intent)
    } catch (_: ActivityNotFoundException) {
        if (file != null) context.startActivity(FileActions.shareIntent(context, listOf(file)))
        else stage.say(localized(R.string.the_files_are_in_download_starport))
    }
}
