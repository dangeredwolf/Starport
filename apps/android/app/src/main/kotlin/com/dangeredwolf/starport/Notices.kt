package com.dangeredwolf.starport

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import androidx.core.app.NotificationChannelCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import com.dangeredwolf.starport.core.overallProgress
import com.dangeredwolf.starport.model.localized
import com.dangeredwolf.starport.model.localizedCount
import com.dangeredwolf.starport.transfers.StopReceiver
import com.dangeredwolf.starport.transfers.Transfer
import com.dangeredwolf.starport.transfers.TransferStatus
import com.dangeredwolf.starport.transfers.fraction
import com.dangeredwolf.starport.transfers.text
import com.dangeredwolf.starport.ui.MainActivity
import java.text.NumberFormat

/** What Starport says while it is not on screen. */
object Notices {
    const val TRANSFERS = 1
    private const val RESULT = 2
    private const val QUESTION = 3
    private const val EDIT = 4

    private const val PROGRESS_CHANNEL = "progress"
    private const val RESULT_CHANNEL = "results"
    private const val ATTENTION_CHANNEL = "attention"

    fun prepare(context: Context) {
        val manager = NotificationManagerCompat.from(context)
        fun channel(id: String, name: String, importance: Int, description: String) = manager.createNotificationChannel(
            NotificationChannelCompat.Builder(id, importance).setName(name).setDescription(description).build()
        )
        channel(
            PROGRESS_CHANNEL, localized(R.string.transfers_in_progress), NotificationManagerCompat.IMPORTANCE_LOW,
            localized(R.string.upload_and_download_progress),
        )
        channel(
            RESULT_CHANNEL, localized(R.string.finished_transfers), NotificationManagerCompat.IMPORTANCE_DEFAULT,
            localized(R.string.completed_and_failed_transfers),
        )
        channel(
            ATTENTION_CHANNEL, localized(R.string.needs_your_attention), NotificationManagerCompat.IMPORTANCE_HIGH,
            localized(R.string.server_prompts_and_unsaved_changes),
        )
    }

    private fun open(context: Context, action: String): PendingIntent = PendingIntent.getActivity(
        context, action.hashCode(),
        Intent(context, MainActivity::class.java).setAction(action).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    private fun builder(context: Context, channel: String) = NotificationCompat.Builder(context, channel)
        .setSmallIcon(R.drawable.ic_notification)
        .setColor(context.getColor(R.color.icon_background))

    private fun post(context: Context, tag: String?, id: Int, notification: Notification) {
        val manager = context.getSystemService(NotificationManager::class.java)
        if (manager.areNotificationsEnabled()) manager.notify(tag, id, notification)
    }

    fun progress(context: Context, transfers: List<Transfer>): Notification {
        val all = transfers.map { it.progress }
        val progress = overallProgress(all.map { it.totals }, all.mapNotNull { it.speed }.sum())
        val fraction = progress.fraction
        val stop = PendingIntent.getBroadcast(
            context, 0, Intent(context, StopReceiver::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val style = NotificationCompat.ProgressStyle().setProgressIndeterminate(fraction == null)
        if (fraction != null) style.setProgress((fraction * 100).toInt())
        return builder(context, PROGRESS_CHANNEL)
            .setContentTitle(
                transfers.singleOrNull()?.let { TransferStatus.of(it).title }
                    ?: if (transfers.isEmpty()) localized(R.string.preparing)
                    else localizedCount(R.plurals.transfers, transfers.size.toLong())
            )
            .setContentText(progress.text)
            .setStyle(style)
            .setShortCriticalText(fraction?.let { NumberFormat.getPercentInstance().format(it) })
            .setRequestPromotedOngoing(true)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setCategory(NotificationCompat.CATEGORY_PROGRESS)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .setContentIntent(open(context, MainActivity.SHOW_TRANSFERS))
            .addAction(0, localized(if (transfers.any { it.canPause }) R.string.pause else R.string.stop), stop)
            .build()
    }

    fun result(context: Context, transfer: Transfer) {
        val status = TransferStatus.of(transfer)
        post(
            context, transfer.id, RESULT,
            builder(context, RESULT_CHANNEL)
                .setContentTitle(status.title)
                .setContentText(status.detail)
                .setStyle(NotificationCompat.BigTextStyle().bigText(status.detail))
                .setAutoCancel(true)
                .setContentIntent(open(context, MainActivity.SHOW_TRANSFERS))
                .build(),
        )
    }

    fun question(context: Context, title: String) = post(
        context, null, QUESTION,
        builder(context, ATTENTION_CHANNEL)
            .setContentTitle(title)
            .setContentText(localized(R.string.tap_to_answer))
            .setAutoCancel(true)
            .setContentIntent(open(context, Intent.ACTION_MAIN))
            .build(),
    )

    fun cancelQuestion(context: Context) = NotificationManagerCompat.from(context).cancel(QUESTION)

    /** About a file that was changed by another app. */
    fun edit(context: Context, id: String, title: String, detail: String) = post(
        context, id, EDIT,
        builder(context, ATTENTION_CHANNEL)
            .setContentTitle(title)
            .setContentText(detail)
            .setStyle(NotificationCompat.BigTextStyle().bigText(detail))
            .setAutoCancel(true)
            .setContentIntent(open(context, MainActivity.SHOW_TRANSFERS))
            .build(),
    )

    fun cancelEdit(context: Context, id: String) = NotificationManagerCompat.from(context).cancel(id, EDIT)
}
