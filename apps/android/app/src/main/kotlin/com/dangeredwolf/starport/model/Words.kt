package com.dangeredwolf.starport.model

import android.text.format.DateFormat
import android.text.format.DateUtils
import android.text.format.Formatter
import androidx.annotation.PluralsRes
import androidx.annotation.StringRes
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.StarportApp
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.MeasuredTotals
import java.text.NumberFormat
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.util.Date

/** The text is in `strings.xml`. This also works where there is no `stringResource`. */
fun localized(@StringRes text: Int, vararg values: Any): String = StarportApp.instance.getString(text, *values)

/** Languages have up to six forms of it. The number is the first of the values. */
fun localizedCount(@PluralsRes text: Int, count: Long, vararg values: Any): String {
    val quantity = count.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
    return StarportApp.instance.resources.getQuantityString(text, quantity, countText(count), *values)
}

fun countText(count: Long): String = NumberFormat.getIntegerInstance().format(count)

fun quoted(name: String): String = localized(R.string.quoted, name)

/** The name if it is only one, or how many there are. */
fun nameOrCount(names: List<String>): String =
    names.singleOrNull()?.let(::quoted) ?: localizedCount(R.plurals.items, names.size.toLong())

// Sizes and times, the way the user writes them.

fun sizeText(bytes: Long): String = Formatter.formatShortFileSize(StarportApp.instance, bytes)

fun exactTimeText(time: Instant): String = DateUtils.formatDateTime(
    StarportApp.instance, time.toEpochMilli(),
    DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_SHOW_YEAR or DateUtils.FORMAT_SHOW_TIME,
)

/** As short as it can be: the time for today, and no year for this one. */
fun timeText(time: Instant): String {
    val context = StarportApp.instance
    val day = time.atZone(ZoneId.systemDefault()).toLocalDate()
    val today = LocalDate.now()
    val clock = DateFormat.getTimeFormat(context).format(Date(time.toEpochMilli()))
    return when (day) {
        today -> clock
        today.minusDays(1) -> localized(R.string.yesterday, clock)
        else -> DateUtils.formatDateTime(
            context, time.toEpochMilli(),
            DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_ABBREV_MONTH or
                if (day.year == today.year) DateUtils.FORMAT_NO_YEAR else DateUtils.FORMAT_SHOW_YEAR,
        )
    }
}

/** Like “Yesterday, 14:05 · 12 kB”. */
val FileItem.summary: String
    get() = listOfNotNull(modified?.let(::timeText), size.takeIf { kind == EntryKind.FILE }?.let(::sizeText))
        .joinToString(" · ")

/** `null` if there is nothing that has a size, or if the server does not say. */
fun MeasuredTotals.sizeText(items: List<FileItem>): String? {
    val size = bytes.toLong()
    return when {
        items.singleOrNull()?.kind == EntryKind.SYMLINK || (files > 0u && unknown == files) -> null
        isRunning && files == 0uL -> localized(R.string.calculating)
        size < 1000 -> sizeText(size)
        else -> localizedCount(R.plurals.bytes, size, sizeText(size))
    }
}

/** How much there is in `items`. `null` if it is a single file. */
fun MeasuredTotals.contentsText(items: List<FileItem>): String? = when (items.singleOrNull()?.isFolder) {
    false -> null
    else -> localized(
        R.string.files_and_folders, localizedCount(R.plurals.files, files.toLong()),
        localizedCount(R.plurals.folder_count, folders.toLong()),
    )
}

/** Why there may be more than that. */
fun MeasuredTotals.warning(items: List<FileItem>): String? {
    val problem = failure?.takeIf { it.kind != ErrorKind.CANCELLED }
    return when {
        problem != null -> localized(R.string.the_size_could_not_be_calculated, problem.message)
        missed > 0u -> localizedCount(R.plurals.folders_could_not_be_opened, missed.toLong())
        unknown > 0u && sizeText(items) != null -> localizedCount(R.plurals.files_without_a_size, unknown.toLong())
        else -> null
    }
}

/** Why there is nothing to see, or why something did not work. */
data class Failure(val title: String, val detail: String, val isUntrusted: Boolean, val needsLocalNetwork: Boolean) {
    companion object {
        fun of(error: Throwable, server: SavedServer?, app: AppModel): Failure {
            if (error.isCancellation) return Failure(localized(R.string.stopped), "", isUntrusted = false, needsLocalNetwork = false)
            val kind = error.errorKind
            val name = server?.let { quoted(it.title) } ?: localized(R.string.the_server)
            // Android keeps it to itself when it is the one that said no.
            val isBlocked = kind?.isTransient == true && server != null && !app.localNetwork.isAllowed &&
                app.servers.entrance(server)?.let(LocalNetwork::looksLocal) == true
            val title = when (kind) {
                ErrorKind.UNREACHABLE -> localized(R.string.could_not_connect_to, name)
                ErrorKind.AUTHENTICATION_FAILED -> localized(R.string.could_not_log_in_to, name)
                ErrorKind.UNTRUSTED -> localized(R.string.the_identity_of_was_not_accepted, name)
                ErrorKind.CONNECTION_LOST -> localized(R.string.lost_contact_with, name)
                // Perhaps it never did.
                ErrorKind.TIMED_OUT -> localized(if (isBlocked) R.string.could_not_connect_to else R.string.no_answer_from, name)
                ErrorKind.NOT_FOUND -> localized(R.string.this_folder_does_not_exist)
                ErrorKind.PERMISSION_DENIED -> localized(R.string.you_may_not_open_this_folder)
                else -> localized(R.string.something_went_wrong)
            }
            val detail = if (isBlocked) {
                localized(R.string.this_looks_like_a_server_on)
            } else error.reason
            return Failure(title, detail, kind == ErrorKind.UNTRUSTED, isBlocked)
        }
    }
}
