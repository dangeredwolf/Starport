package com.dangeredwolf.starport.transfers

import android.app.NotificationManager
import android.app.Service
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.annotation.RequiresApi
import androidx.core.app.ServiceCompat
import com.dangeredwolf.starport.Notices
import com.dangeredwolf.starport.model.anyNetwork
import com.dangeredwolf.starport.model.app
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** Tells how the active transfers are doing until there are none, and then what came of them. */
private fun CoroutineScope.follow(context: Context, onEnd: () -> Unit): Job = launch {
    val transfers = context.app.transfers
    val manager = context.getSystemService(NotificationManager::class.java)
    // Android may have started the app only for this.
    transfers.loaded()
    while (transfers.isBusy) {
        manager.notify(Notices.TRANSFERS, Notices.progress(context, transfers.active))
        // Android drops what comes faster.
        delay(1000)
    }
    onEnd()
}

/**
 * Lets transfers go on when the app is no longer on screen. Only possible while it still is, which is the
 * case when the user starts something.
 */
fun keepGoing(context: Context) {
    // Without this they still run for as long as the app is open.
    runCatching { if (Build.VERSION.SDK_INT >= 34) TransferJob.start(context) else TransferService.start(context) }
        .onFailure { Log.w("Starport", "Transfers cannot go on by themselves", it) }
}

/**
 * Keeps the app going while it transfers files, even when it is no longer on screen. Transfers themselves
 * know nothing about this.
 */
@RequiresApi(34)
class TransferJob : JobService() {
    private var following: Job? = null

    override fun onStartJob(parameters: JobParameters): Boolean {
        val transfers = app.transfers
        // Android may have stopped them earlier.
        transfers.resume()
        setNotification(
            parameters, Notices.TRANSFERS, Notices.progress(this, transfers.active), JOB_END_NOTIFICATION_POLICY_REMOVE,
        )
        following = app.scope.follow(this) { jobFinished(parameters, false) }
        return true
    }

    override fun onStopJob(parameters: JobParameters): Boolean {
        following?.cancel()
        val isUnwanted = parameters.stopReason == JobParameters.STOP_REASON_USER ||
            parameters.stopReason == JobParameters.STOP_REASON_CANCELLED_BY_APP
        if (isUnwanted) app.transfers.stopForNow() else app.transfers.suspendAll()
        return !isUnwanted
    }

    companion object {
        /** Not one of those that WorkManager uses, see `StarportApp`. */
        private const val ID = 1

        fun start(context: Context) {
            val scheduler = context.getSystemService(JobScheduler::class.java)
            if (scheduler.getPendingJob(ID) != null) return
            val job = JobInfo.Builder(ID, ComponentName(context, TransferJob::class.java))
                .setUserInitiated(true)
                .setRequiredNetwork(anyNetwork())
                .build()
            scheduler.schedule(job)
        }
    }
}

/** The same for Android before version 14. */
class TransferService : Service() {
    private var following: Job? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        ServiceCompat.startForeground(
            this, Notices.TRANSFERS, Notices.progress(this, app.transfers.active),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
        )
        following?.cancel()
        following = app.scope.follow(this) {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
            // Not if something else was started since, which Android would take for a broken promise.
            stopSelf(startId)
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        following?.cancel()
        super.onDestroy()
    }

    companion object {
        fun start(context: Context) {
            context.startForegroundService(Intent(context, TransferService::class.java))
        }
    }
}

/** The button in the notification. It is for pausing if there is something to pause. */
class StopReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val transfers = context.app.transfers
        if (transfers.active.any { it.canPause }) transfers.pauseAll() else transfers.cancelDirect()
    }
}
