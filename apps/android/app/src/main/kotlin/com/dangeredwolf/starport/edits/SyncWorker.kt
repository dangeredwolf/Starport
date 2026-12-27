package com.dangeredwolf.starport.edits

import android.content.Context
import android.content.pm.ServiceInfo
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.OutOfQuotaPolicy
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.dangeredwolf.starport.Notices
import com.dangeredwolf.starport.model.anyNetwork
import com.dangeredwolf.starport.model.app
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.joinAll

/** Has Android wake the app until everything that was changed is uploaded. */
class SyncWorker(context: Context, parameters: WorkerParameters) : CoroutineWorker(context, parameters) {
    override suspend fun doWork(): Result {
        val edits = applicationContext.app.edits
        edits.syncAll().joinAll()
        return if (edits.isWaiting) Result.retry() else Result.success()
    }

    /** Only before Android 12, which insists on it. */
    override suspend fun getForegroundInfo() = ForegroundInfo(
        Notices.TRANSFERS, Notices.progress(applicationContext, emptyList()),
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
    )

    companion object {
        fun start(context: Context) {
            val request = OneTimeWorkRequestBuilder<SyncWorker>()
                .setConstraints(Constraints.Builder().setRequiredNetworkRequest(anyNetwork(), NetworkType.CONNECTED).build())
                .setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 15, TimeUnit.SECONDS)
                .build()
            // Uploads do not depend on whoever waits for them, so replacing one that runs does no harm.
            WorkManager.getInstance(context).enqueueUniqueWork("sync", ExistingWorkPolicy.REPLACE, request)
        }
    }
}
