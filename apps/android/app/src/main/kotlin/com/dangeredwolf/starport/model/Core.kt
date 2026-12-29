package com.dangeredwolf.starport.model

import android.content.Context
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.Cancellation
import com.dangeredwolf.starport.core.CoreJob
import com.dangeredwolf.starport.core.EntryKind
import com.dangeredwolf.starport.core.ErrorKind
import com.dangeredwolf.starport.core.Hashes
import com.dangeredwolf.starport.core.Hashing
import com.dangeredwolf.starport.core.Measure
import com.dangeredwolf.starport.core.MeasuredItem
import com.dangeredwolf.starport.core.MeasuredTotals
import com.dangeredwolf.starport.core.ModeEdit
import com.dangeredwolf.starport.core.Outcome
import com.dangeredwolf.starport.core.Session
import com.dangeredwolf.starport.core.StarportException
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.withContext

// The generated declarations, made pleasant to use from Kotlin.

object Core {
    init {
        System.loadLibrary("starport_ffi")
    }

    /** To be called before anything connects, see android.rs. */
    @JvmStatic
    external fun prepare(context: Context)
}

val Throwable.errorKind: ErrorKind? get() = (this as? StarportException.Failed)?.kind

val ErrorKind.isTransient: Boolean
    get() = this == ErrorKind.CONNECTION_LOST || this == ErrorKind.TIMED_OUT || this == ErrorKind.UNREACHABLE

/** The connection is at fault, so trying again may help. */
val Throwable.isTransient: Boolean get() = errorKind?.isTransient == true

val Throwable.isCancellation: Boolean
    get() = this is CancellationException || errorKind == ErrorKind.CANCELLED

val Throwable.reason: String
    get() = when (this) {
        is StarportException.Failed -> reason
        is SecurityException -> localized(R.string.android_does_not_allow_it)
        is IOException -> message ?: localized(R.string.the_file_could_not_be_read)
        else -> localizedMessage ?: javaClass.simpleName
    }

/**
 * Runs a call into the core so that cancelling the coroutine also stops the Rust side. Does not return
 * before that has cleaned up.
 */
suspend fun <T> cancellable(call: suspend (Cancellation) -> T): T = Cancellation().use { cancellation ->
    coroutineScope {
        val work = async(start = CoroutineStart.UNDISPATCHED) {
            // How it ends is up to the core.
            withContext(NonCancellable) { runCatching { call(cancellation) } }
        }
        try {
            work.await()
        } catch (error: CancellationException) {
            cancellation.cancel()
            throw error
        }.getOrThrow()
    }
}

suspend fun Session.isFolder(path: ServerPath): Boolean = cancellable { isFolder(path.remote, it) }

suspend fun Session.resolve(path: ServerPath): ServerPath = cancellable { ServerPath(resolve(path.remote, it)) }

suspend fun Session.version(path: ServerPath): String = cancellable { version(path.remote, it) }

/** `null` if there is no such file. */
suspend fun Session.versionIfAny(path: ServerPath): String? = try {
    version(path)
} catch (error: StarportException.Failed) {
    if (error.kind == ErrorKind.NOT_FOUND) null else throw error
}

/** An address where anyone can download a file for this many hours. */
suspend fun Session.link(path: ServerPath, hours: Int): String =
    cancellable { link(path.remote, hours.toULong() * 3600u, it) }

suspend fun Session.makeFolder(path: ServerPath) = cancellable { makeFolder(path.remote, it) }

/** Creates a folder with a Cryptomator vault in it, which is open from then on. */
suspend fun Session.createVault(folder: ServerPath, password: String, remember: Boolean) =
    cancellable { createVault(folder.remote, password, remember, it) }

suspend fun Session.symlink(path: ServerPath, target: String) = cancellable { symlink(path.remote, target, it) }

suspend fun Session.rename(from: ServerPath, kind: EntryKind, to: ServerPath) =
    cancellable { rename(from.remote, kind, to.remote, it) }

/** The permissions that files have, all in one. */
suspend fun Session.modes(paths: List<ServerPath>): ModeEdit = cancellable { modes(paths.map(ServerPath::remote), it) }

/** Goes on with the others if one of them cannot be changed. */
suspend fun Session.setModes(paths: List<ServerPath>, edit: ModeEdit) =
    cancellable { setModes(paths.map(ServerPath::remote), edit, it) }

suspend fun Hashing.calculate(): Hashes = cancellable { calculate(it) }

/** Adds up how large these are, with everything in them. Runs from the start, until it is ended. */
fun Session.measure(items: List<FileItem>): Measure =
    measure(items.map { MeasuredItem(it.path.remote, it.kind, it.size?.toULong()) })

/** Waits for something newer than `totals`, for as long as it takes. */
suspend fun Measure.changed(totals: MeasuredTotals): MeasuredTotals = cancellable { changed(totals.revision, it) }

suspend fun CoreJob.run(): Outcome = cancellable { run(it) }
