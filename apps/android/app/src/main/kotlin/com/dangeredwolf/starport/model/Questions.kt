package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.core.Presence
import com.dangeredwolf.starport.core.Prompter
import com.dangeredwolf.starport.core.SecretAnswer
import com.dangeredwolf.starport.core.SecretPurpose
import com.dangeredwolf.starport.core.SecretRequest
import com.dangeredwolf.starport.core.TrustDecision
import com.dangeredwolf.starport.core.TrustQuestion
import java.lang.ref.WeakReference
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Answers the core's questions about one server, from what is stored where possible, and otherwise by
 * asking. The core knows when to do what, and cancels whatever is no longer of interest.
 */
class Questions(connection: Connection, private val app: AppModel) : Prompter {
    /** The core holds on to this for as long as there is a connection, which would then be forever. */
    private val connection = WeakReference(connection)
    private val dialogs = connection.dialogs
    private val firstServer = connection.server
    private val server get() = connection.get()?.server ?: firstServer

    override suspend fun confirmPresence(): Presence =
        connection.get()?.run { dialogs.confirmPresence(server, isConnecting = true) } ?: Presence.DECLINED

    override suspend fun savedSecret(purpose: SecretPurpose): String? =
        withContext(Dispatchers.IO) { app.vault[purpose.key] }

    override suspend fun saveSecret(purpose: SecretPurpose, secret: String) =
        withContext(Dispatchers.IO) { app.vault[purpose.key] = secret }

    override suspend fun secret(request: SecretRequest, jumpHost: String?): SecretAnswer? =
        connection.get()?.run { dialogs.secret(request, subject(server, jumpHost)) }

    private fun subject(server: SavedServer, jumpHost: String?): Subject =
        if (jumpHost == null) Subject(server) else Subject(SavedServer(host = jumpHost), target = server)

    override suspend fun isTrusted(question: TrustQuestion): Boolean =
        question is TrustQuestion.Certificate && app.certificates.contains(question.fingerprint, question.host)

    override suspend fun trust(question: TrustQuestion, jumpHost: String?): TrustDecision {
        if (isTrusted(question)) return TrustDecision.ALWAYS
        val answer = connection.get()?.run { dialogs.trust(question, subject(server, jumpHost)) }
        if (answer?.isTrusted != true) return TrustDecision.REJECT
        // The core keeps track of SSH keys. Certificates are up to us.
        if (question !is TrustQuestion.Certificate) return TrustDecision.ALWAYS
        if (answer.remember) app.certificates.trust(question.fingerprint, question.host)
        return TrustDecision.ONCE
    }

    override suspend fun connected() {
        connection.get()?.established()
    }
}
