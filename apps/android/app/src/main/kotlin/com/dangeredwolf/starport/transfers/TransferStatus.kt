package com.dangeredwolf.starport.transfers

import android.icu.text.MeasureFormat
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.Totals
import com.dangeredwolf.starport.core.TransferDirection as Direction
import com.dangeredwolf.starport.core.TransferNeed
import com.dangeredwolf.starport.core.TransferPhase
import com.dangeredwolf.starport.core.TransferProgress
import com.dangeredwolf.starport.core.TransferState
import com.dangeredwolf.starport.model.countText
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import com.dangeredwolf.starport.model.nameOrCount
import com.dangeredwolf.starport.model.sizeText
import java.util.Locale

/** What the server did not permit, such as “Deleting “this””. */
val Transfer.deniedTask: String
    get() = doing(nameOrCount(denied.map { it.name }))

// Whole sentences, as other languages put the words in another order.

private fun Transfer.doing(what: String): String = when (direction) {
    Direction.DOWNLOAD -> localized(R.string.downloading, what)
    Direction.UPLOAD -> localized(R.string.uploading_to, what, place)
    Direction.COPY -> localized(R.string.copying_to, what, place)
    Direction.MOVE -> localized(R.string.moving_to, what, place)
    Direction.DELETE -> localized(R.string.deleting, what)
}

private fun Transfer.done(what: String): String = when (direction) {
    Direction.DOWNLOAD -> localized(R.string.downloaded, what)
    Direction.UPLOAD -> localized(R.string.uploaded_to, what, place)
    Direction.COPY -> localized(R.string.copied_to, what, place)
    Direction.MOVE -> localized(R.string.moved_to, what, place)
    Direction.DELETE -> localized(R.string.deleted, what)
}

private fun Transfer.doneWithProblems(what: String): String = when (direction) {
    Direction.DOWNLOAD -> localized(R.string.downloaded_with_problems, what)
    Direction.UPLOAD -> localized(R.string.uploaded_with_problems, what)
    Direction.COPY -> localized(R.string.copied_with_problems, what)
    Direction.MOVE -> localized(R.string.moved_with_problems, what)
    Direction.DELETE -> localized(R.string.deleted_with_problems, what)
}

private fun Transfer.notDone(what: String): String = when (direction) {
    Direction.DOWNLOAD -> localized(R.string.could_not_download, what)
    Direction.UPLOAD -> localized(R.string.could_not_upload_to, what, place)
    Direction.COPY -> localized(R.string.could_not_copy_to, what, place)
    Direction.MOVE -> localized(R.string.could_not_move_to, what, place)
    Direction.DELETE -> localized(R.string.could_not_delete, what)
}

/** Why it does not go on right now. Nothing if it does. */
private val Transfer.waiting: String?
    get() {
        val name = if (sourceTitle != null && connection != null) sourceTitle.orEmpty() else serverTitle
        return when (phase) {
            TransferPhase.QUEUED -> withAmount(localized(R.string.waiting_for_other_transfers))
            TransferPhase.PAUSING -> localized(R.string.pausing)
            TransferPhase.PAUSED -> withAmount(localized(R.string.is_paused))
            TransferPhase.WAITING_FOR_CONNECTION -> trouble.let {
                when {
                    it == null -> withAmount(localized(R.string.waiting_for, name))
                    triesAgain -> localized(R.string.trying_again_soon, it)
                    else -> it
                }
            }
            TransferPhase.WAITING_FOR_USER -> when (need) {
                TransferNeed.SIGN_IN -> localized(R.string.resume_to_sign_in_to, name)
                TransferNeed.CONFLICT -> localized(R.string.something_with_this_name_already_exists)
                TransferNeed.CONSENT -> localized(
                    if (direction == Direction.MOVE) R.string.interrupted_resume_to_go_on_moving
                    else R.string.interrupted_resume_to_go_on_replacing
                )
                TransferNeed.SERVER -> localized(
                    if (isServerKnown) R.string.has_another_address_now else R.string.is_not_saved_any_more, name,
                )
                null -> null
            }
            else -> null
        }
    }

private fun Transfer.withAmount(text: String): String {
    val totals = progress.totals
    if (totals.bytesDone == 0uL && totals.filesDone == 0uL) return text
    return "$text · ${progress.copy(speed = null, secondsLeft = null).text}"
}

/** Where things come from and where they are going to. */
val Transfer.route: String
    get() {
        val from = sourceTitle
        return when {
            direction == Direction.DOWNLOAD -> localized(R.string.from_to, serverTitle, place)
            direction == Direction.DELETE -> localized(R.string.on_server, serverTitle)
            from != null -> localized(R.string.from_to_on, from, place, serverTitle)
            else -> localized(R.string.to_on, place, serverTitle)
        }
    }

data class TransferStatus(val title: String, val detail: String) {
    companion object {
        fun of(transfer: Transfer): TransferStatus {
            val skipped = if (transfer.isOver) transfer.skipped else 0
            val isPartial = skipped in 1..<transfer.count
            // There can be thousands, and mostly it is enough to know how many.
            val count = if (isPartial) transfer.count - skipped else transfer.count
            val what = if (count == 1) {
                nameOrCount(transfer.items.filter { !isPartial || it.state != TransferState.Skipped }.map { it.name })
            } else localizedCount(R.plurals.items, count.toLong())
            if (!transfer.isOver) {
                return TransferStatus(transfer.doing(what), transfer.waiting ?: transfer.progress.text)
            }
            val problems = transfer.problems
            val left = if (isPartial) " · " + localizedCount(R.plurals.skipped, skipped.toLong()) else ""
            val amount = transfer.progress.totals.amount + left
            return when {
                problems.isNotEmpty() -> TransferStatus(
                    if (transfer.hasFailed) transfer.notDone(what) else transfer.doneWithProblems(what),
                    (problems.singleOrNull()
                        ?: localizedCount(R.plurals.problems, problems.size.toLong(), problems[0])) + left,
                )
                transfer.wasPaused -> TransferStatus(localized(R.string.paused, what), amount)
                transfer.wasCancelled -> TransferStatus(localized(R.string.stopped_what, what), amount)
                skipped > 0 && !isPartial -> TransferStatus(localized(R.string.skipped_what, what), localized(R.string.it_already_exists))
                else -> TransferStatus(transfer.done(what), amount)
            }
        }
    }
}

val Totals.amount: String
    get() {
        val files = localizedCount(R.plurals.files, filesDone.toLong())
        return if (bytes == 0uL) files else "$files · ${sizeText(bytesDone.toLong())}"
    }

val TransferProgress.text: String
    get() = totals.run {
        if (files == 0uL) return localized(R.string.preparing)
        if (!counted) return localizedCount(R.plurals.files_so_far, files.toLong())
        val parts = mutableListOf<String>()
        // It depends on how many there are, and not on how many are done.
        if (files > 1u) parts += localizedCount(R.plurals.of_files, files.toLong(), countText(filesDone.toLong()))
        if (bytes > 0u) parts += localized(R.string.part_of_whole, sizeText(bytesDone.toLong()), sizeText(bytes.toLong()))
        if (bytes > bytesDone) speed?.let { parts += localized(R.string.per_second, sizeText(it.toLong())) }
        secondsLeft?.let { parts += localized(R.string.time_left, durationText(it.toLong())) }
        return if (parts.isEmpty()) localized(R.string.waiting) else parts.joinToString(" · ")
    }

private fun durationText(seconds: Long): String {
    val measure = when {
        seconds >= 5400 -> Measure((seconds + 1800) / 3600, MeasureUnit.HOUR)
        seconds >= 90 -> Measure((seconds + 30) / 60, MeasureUnit.MINUTE)
        else -> Measure(seconds, MeasureUnit.SECOND)
    }
    return MeasureFormat.getInstance(Locale.getDefault(), MeasureFormat.FormatWidth.SHORT).format(measure)
}
