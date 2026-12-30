package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.ConflictAnswer
import com.dangeredwolf.starport.core.Presence
import com.dangeredwolf.starport.core.Resolution
import com.dangeredwolf.starport.core.SecretAnswer
import com.dangeredwolf.starport.core.SecretRequest
import com.dangeredwolf.starport.core.TrustQuestion
import com.dangeredwolf.starport.transfers.Transfer
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

/** Who a question is about. If `server` is only on the way there, `target` is where the user wants to get to. */
data class Subject(val server: SavedServer, val target: SavedServer? = null) {
    /** With a word about that, if it is the case. */
    fun explained(question: Question): Question {
        if (target == null) return question
        val note = localized(R.string.this_is_the_jump_host_on, target.title)
        return question.copy(message = listOf(question.message, note).filter { it.isNotEmpty() }.joinToString("\n\n"))
    }
}

/**
 * How to put questions to the user. If the coroutine that asks one is cancelled, the question goes away,
 * and counts as declined.
 */
interface Dialogs {
    data class Trust(val isTrusted: Boolean, val remember: Boolean)

    /**
     * Has Android make sure that it is the owner of the device who is using it. That is either to connect to
     * `server`, or to change whether this is necessary.
     */
    suspend fun confirmPresence(server: SavedServer, isConnecting: Boolean): Presence

    /** A password, a passphrase or a code. `null` if the user does not want to give one. */
    suspend fun secret(request: SecretRequest, subject: Subject): SecretAnswer?

    /** Whether to go on although nobody vouches for the server. */
    suspend fun trust(question: TrustQuestion, subject: Subject): Trust

    suspend fun conflict(item: Transfer.Item, transfer: Transfer): ConflictAnswer
}

/** For when there is nobody to ask. Whatever needs an answer does not work then. */
object SilentDialogs : Dialogs {
    override suspend fun confirmPresence(server: SavedServer, isConnecting: Boolean) = Presence.DECLINED
    override suspend fun secret(request: SecretRequest, subject: Subject) = null
    override suspend fun trust(question: TrustQuestion, subject: Subject) = Dialogs.Trust(false, false)
    override suspend fun conflict(item: Transfer.Item, transfer: Transfer) = ConflictAnswer(Resolution.STOP, false)
}

/** Something to ask the user, with more to it than a simple dialog has room for. */
data class Question(
    val icon: Int,
    val title: String,
    val message: String = "",
    val isWarning: Boolean = false,
    /** Apart from the rest because it is meant to be compared character by character. */
    val fingerprint: Pair<String, String>? = null,
    val field: Field? = null,
    /** Something to agree to on the side. */
    val toggle: String? = null,
    val toggleIsOn: Boolean = true,
    /** The first is what most people want. There is always a way out as well. */
    val choices: List<Choice>,
    val wayOut: String = localized(R.string.cancel),
) {
    data class Field(val prompt: String, val isSecret: Boolean = true, val isCode: Boolean = false)
    data class Choice(val title: String, val isDestructive: Boolean = false)
}

/** `choice` is `null` for the way out. */
data class Answer(val choice: Int?, val text: String = "", val isOn: Boolean = false)

/** Asks on top of whatever the user is looking at, one question at a time. */
class QuestionCenter : Dialogs {
    class Open(val question: Question) {
        internal val answer = CompletableDeferred<Answer>()
        fun answer(answer: Answer) = this.answer.complete(answer)
    }

    private val turn = Mutex()
    private val state = MutableStateFlow<Open?>(null)

    /** To be shown by whatever is on screen. */
    val open: StateFlow<Open?> = state.asStateFlow()

    /** Android has a dialog of its own for this. */
    class PresenceRequest(val title: String) {
        internal val answer = CompletableDeferred<Presence>()
        fun answer(presence: Presence) = answer.complete(presence)
    }

    private val presenceState = MutableStateFlow<PresenceRequest?>(null)
    val presence: StateFlow<PresenceRequest?> = presenceState.asStateFlow()

    override suspend fun confirmPresence(server: SavedServer, isConnecting: Boolean): Presence = turn.withLock {
        val title = if (isConnecting) R.string.connect_to_name else R.string.change_protection_of
        val request = PresenceRequest(localized(title, server.title))
        presenceState.value = request
        try {
            request.answer.await()
        } finally {
            presenceState.value = null
        }
    }

    suspend fun ask(question: Question): Answer = turn.withLock {
        val open = Open(question)
        state.value = open
        try {
            open.answer.await()
        } finally {
            state.value = null
        }
    }

    override suspend fun secret(request: SecretRequest, subject: Subject): SecretAnswer? {
        val answer = ask(question(request, subject))
        return if (answer.choice == null) null else SecretAnswer(answer.text, answer.isOn)
    }

    override suspend fun trust(question: TrustQuestion, subject: Subject): Dialogs.Trust {
        val answer = ask(question(question, subject))
        // The core keeps track of SSH keys that were accepted.
        return Dialogs.Trust(answer.choice != null, question !is TrustQuestion.Certificate || answer.isOn)
    }

    override suspend fun conflict(item: Transfer.Item, transfer: Transfer): ConflictAnswer {
        val hasMore = transfer.count > 1
        val answer = ask(
            Question(
                icon = if (item.isFolder) R.drawable.ic_folder else R.drawable.ic_copy,
                title = localized(R.string.already_exists_in, item.name, transfer.place),
                message = if (item.isFolder) {
                    localized(R.string.merging_replaces_only_files_with_matching)
                } else localized(R.string.keep_both_renames_the_incoming_file),
                toggle = if (hasMore) localized(R.string.apply_to_all_conflicts) else null,
                toggleIsOn = false,
                choices = listOf(
                    Question.Choice(localized(if (item.isFolder) R.string.merge else R.string.replace)),
                    Question.Choice(localized(R.string.keep_both)),
                ),
                wayOut = localized(if (hasMore) R.string.skip else R.string.cancel),
            )
        )
        val resolution = when (answer.choice) {
            0 -> Resolution.REPLACE
            1 -> Resolution.KEEP_BOTH
            // Without anything else to go on with, that is the end of it.
            else -> if (hasMore) Resolution.SKIP else Resolution.STOP
        }
        return ConflictAnswer(resolution, answer.isOn)
    }

    companion object {
        fun question(request: SecretRequest, subject: Subject): Question =
            subject.explained(question(request, subject.server))

        private fun question(request: SecretRequest, server: SavedServer): Question = when (request) {
            is SecretRequest.Password -> {
                val isS3 = server.kind.isS3
                Question(
                    icon = R.drawable.ic_password,
                    title = when {
                        request.retry && isS3 -> localized(R.string.that_secret_key_was_not_accepted)
                        request.retry -> localized(R.string.that_password_was_not_accepted)
                        isS3 -> localized(R.string.secret_key_for_on, request.user, server.title)
                        else -> localized(R.string.password_for_on, request.user, server.title)
                    },
                    message = listOfNotNull(
                        when {
                            !request.retry -> null
                            isS3 -> localized(R.string.check_the_secret_key_for_on, request.user, request.host)
                            else -> localized(R.string.check_the_password_for_on_and, request.user, request.host)
                        },
                        request.attempts.takeIf { it.isNotEmpty() }?.let { attempts ->
                            localized(R.string.starport_tried_these_first) + attempts.joinToString("") { "\n• $it" }
                        },
                        localized(R.string.this_connection_is_not_encrypted_others)
                            .takeIf { server.kind.revealsPassword },
                    ).joinToString("\n\n"),
                    field = Question.Field(localized(if (isS3) R.string.secret_key else R.string.password)),
                    toggle = localized(R.string.remember_on_this_device),
                    choices = listOf(Question.Choice(localized(R.string.connect))),
                )
            }
            is SecretRequest.KeyPassphrase -> Question(
                icon = R.drawable.ic_vpn_key,
                title = localized(
                    if (request.retry) R.string.that_passphrase_was_not_correct else R.string.passphrase_for_your_ssh_key,
                ),
                message = localized(R.string.accepts_the_key_which_is_locked, server.title, request.path),
                field = Question.Field(localized(R.string.passphrase)),
                toggle = localized(R.string.remember_on_this_device),
                choices = listOf(Question.Choice(localized(R.string.connect))),
            )
            is SecretRequest.Vault -> Question(
                icon = R.drawable.ic_lock,
                title = if (request.retry) localized(R.string.that_password_was_not_correct)
                else localized(R.string.password_for_the_vault, ServerPath(request.folder).displayName),
                message = localized(R.string.the_files_in_are_encrypted_with_cryptomator, request.folder, server.title),
                field = Question.Field(localized(R.string.password)),
                toggle = localized(R.string.remember_on_this_device),
                choices = listOf(Question.Choice(localized(R.string.unlock))),
            )
            is SecretRequest.Challenge -> {
                val prompt = request.prompt.trim(':', ' ', '\n')
                Question(
                    icon = R.drawable.ic_password,
                    title = localized(R.string.asks, server.title, prompt),
                    message = request.instructions.ifEmpty { localized(R.string.to_log_in_to, request.host) },
                    field = Question.Field(prompt, isSecret = !request.echo, isCode = true),
                    choices = listOf(Question.Choice(localized(R.string.connect))),
                )
            }
        }

        fun question(question: TrustQuestion, subject: Subject): Question =
            subject.explained(question(question, subject.server, isJump = subject.target != null))

        private fun question(question: TrustQuestion, server: SavedServer, isJump: Boolean): Question = when (question) {
            is TrustQuestion.UnknownHost -> {
                val name = if (question.host == server.title) quoted(question.host)
                else localized(R.string.name_and_host, server.title, question.host)
                val isNew = question.knownAlgorithms.isEmpty()
                Question(
                    icon = if (isNew) R.drawable.ic_help else R.drawable.ic_warning,
                    isWarning = !isNew,
                    title = when {
                        !isNew -> localized(R.string.has_a_new_type_of_key, name)
                        isJump -> localized(R.string.trust_the_jump_host, name)
                        else -> localized(R.string.trust_the_server, name)
                    },
                    message = if (isNew) {
                        localized(R.string.you_have_not_connected_to_this)
                    } else {
                        localized(R.string.its_key_was_previously_of_type, question.knownAlgorithms.joinToString())
                    },
                    fingerprint = question.algorithm to question.fingerprint,
                    choices = listOf(Question.Choice(localized(R.string.trust_and_connect))),
                )
            }
            is TrustQuestion.Certificate -> Question(
                icon = R.drawable.ic_untrusted,
                isWarning = true,
                title = localized(R.string.the_certificate_of_cannot_be_verified, question.host),
                message = if (server.kind.isS3) {
                    localized(R.string.someone_could_be_impersonating_the_server, question.problem)
                } else localized(R.string.someone_could_be_impersonating_the_server_to_get, question.problem),
                fingerprint = localized(R.string.fingerprint) to question.fingerprint,
                toggle = localized(R.string.always_trust_this_certificate),
                toggleIsOn = false,
                choices = listOf(Question.Choice(localized(R.string.connect_anyway), isDestructive = true)),
            )
            // Only comes from SSH configurations, and there are none here.
            is TrustQuestion.Command -> Question(
                icon = R.drawable.ic_warning,
                isWarning = true,
                title = localized(R.string.run_this_command_to_connect_to, server.title),
                fingerprint = localized(R.string.command) to question.commandLine,
                choices = listOf(Question.Choice(localized(R.string.run_and_connect))),
            )
        }
    }
}
