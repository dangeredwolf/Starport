package com.dangeredwolf.starport.transfers

import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.TransferFiles
import com.dangeredwolf.starport.core.TransferState
import com.dangeredwolf.starport.core.withoutPath
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import com.dangeredwolf.starport.model.sizeText

/** Something in a transfer, for whoever wants to know all about it. */
class TransferPart(
    val name: String,
    val detail: String,
    val isProblem: Boolean = false,
    /** Leaves out only this one, if that is possible. */
    val stop: (() -> Unit)? = null,
)

/**
 * Some of what is in a transfer, with the most interesting first. These are files if it is a single folder, and
 * otherwise whatever the user has picked.
 */
class TransferParts(
    val parts: List<TransferPart>,
    /** How many there are that are not mentioned. */
    val others: Long,
) {
    companion object {
        suspend fun of(transfer: Transfer, most: Int): TransferParts {
            val items = transfer.items
            val folder = items.singleOrNull()?.takeIf { it.isFolder }
            if (folder != null) {
                val files = transfer.files(folder, most) ?: return TransferParts(emptyList(), 0)
                return of(files, folder, most)
            }
            val parts = items.sortedBy { it.state.rank }.take(most).map { of(it) { transfer.cancel(it) } }
            return TransferParts(parts, (items.size - parts.size).toLong())
        }

        private fun of(item: Transfer.Item, stop: () -> Unit): TransferPart = when (val state = item.state) {
            TransferState.Running -> TransferPart(
                item.name, item.totals.run {
                    if (filesDone == 0uL && bytesDone == 0uL) localized(R.string.preparing) else amount(bytesDone, bytes)
                }, stop = stop,
            )
            TransferState.Waiting -> TransferPart(item.name, localized(R.string.waiting), stop = stop)
            TransferState.Interrupted -> TransferPart(item.name, localized(R.string.interrupted), stop = stop)
            TransferState.Skipped -> TransferPart(item.name, localized(R.string.skipped))
            TransferState.Cancelled -> TransferPart(item.name, localized(R.string.stopped))
            is TransferState.Failed -> TransferPart(item.name, withoutPath(state.message, item.name), isProblem = true)
            is TransferState.Done -> when (val problems = state.problems.size) {
                0 -> TransferPart(item.name, localized(R.string.done))
                1 -> TransferPart(item.name, state.problems[0].message, isProblem = true)
                else -> TransferPart(
                    item.name,
                    localizedCount(R.plurals.and_more_problems, (problems - 1).toLong(), state.problems[0].message),
                    isProblem = true,
                )
            }
        }

        private fun of(files: TransferFiles, folder: Transfer.Item, most: Int): TransferParts {
            val current = files.current.map { TransferPart(it.path, amount(it.done, it.size)) }
            val problems = files.problems.map { TransferPart(it.path, withoutPath(it.message, it.path), isProblem = true) }
            val done = files.done.map { TransferPart(it, localized(R.string.done)) }
            val parts = (current + problems + done).take(most)
            return TransferParts(parts, (folder.totals.files.toLong() - parts.size).coerceAtLeast(0))
        }

        private fun amount(done: ULong, all: ULong) =
            localized(R.string.part_of_whole, sizeText(done.toLong()), sizeText(all.toLong()))

        private val TransferState.rank: Int
            get() = when (this) {
                TransferState.Running -> 0
                is TransferState.Failed -> 1
                is TransferState.Done -> if (problems.isEmpty()) 3 else 1
                TransferState.Waiting, TransferState.Interrupted -> 2
                TransferState.Skipped, TransferState.Cancelled -> 3
            }
    }
}
