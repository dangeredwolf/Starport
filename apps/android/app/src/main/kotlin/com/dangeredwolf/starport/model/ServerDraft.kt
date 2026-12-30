package com.dangeredwolf.starport.model

import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.JumpChoices

data class ServerDraft(
    private val original: SavedServer,
    val kind: SavedServer.Kind,
    val host: String,
    val port: String,
    val user: String,
    val folder: String,
    val region: String,
    /** `null` for all of them. */
    val sshKey: String?,
    val name: String,
    /** The `id` of a [ServerIcon], or `null` for the usual one. */
    val icon: String?,
    /** The `id` of a [ServerColor], or `null` for the usual one. */
    val iconColor: String?,
    val requiresPresence: Boolean,
    /** The way there. */
    val jumps: JumpDraft,
) {
    /** The first kind is the safest. */
    enum class Family(val title: String, val kinds: List<SavedServer.Kind>) {
        SFTP("SFTP", listOf(SavedServer.Kind.SFTP)),
        FTP(
            "FTP",
            listOf(SavedServer.Kind.FTP_TLS, SavedServer.Kind.FTP_IMPLICIT_TLS, SavedServer.Kind.FTP_UNENCRYPTED),
        ),
        S3("S3", listOf(SavedServer.Kind.S3, SavedServer.Kind.S3_UNENCRYPTED)),
        SMB("SMB", listOf(SavedServer.Kind.SMB, SavedServer.Kind.SMB_UNENCRYPTED)),
        WEBDAV("WebDAV", listOf(SavedServer.Kind.WEBDAV, SavedServer.Kind.WEBDAV_UNENCRYPTED)),
        NFS("NFS", listOf(SavedServer.Kind.NFS)),
    }

    /** Those in `list` can be chosen for the way there. */
    constructor(server: SavedServer = SavedServer(), list: ServerList? = null) : this(
        server,
        JumpDraft(
            list?.jumpChoices(server) ?: JumpChoices(null, server.serverAddress.jumps, emptyList(), true),
        ),
    )

    private constructor(server: SavedServer, jumps: JumpDraft) : this(
        original = server, kind = server.kind, host = server.host, port = server.port?.toString().orEmpty(),
        user = server.user, folder = server.folder, region = server.region.orEmpty(), sshKey = server.sshKey,
        name = server.name, icon = server.icon, iconColor = server.iconColor,
        requiresPresence = server.requiresPresence, jumps = jumps,
    )

    val family: Family get() = Family.entries.first { kind in it.kinds }

    fun with(family: Family) = if (family == this.family) this else copy(kind = family.kinds.first())

    /** Someone may have pasted a whole address. While it is being typed, there is more to come. */
    fun withHost(text: String): ServerDraft {
        val isPasted = text.length > host.length + 1
        return copy(host = text).run { if (isPasted) takenApart() else this }
    }

    /** With everything in its place, if there is a whole address where only the host should be. */
    fun takenApart(): ServerDraft {
        if ("://" !in host && !host.trim().startsWith("\\\\")) return this
        return tidied().pasted(host.trim())?.let { ServerDraft(it, jumps) } ?: this
    }

    private val isPortValid: Boolean get() = port.isBlank() || port.trim().toIntOrNull() in 1..65535

    val isComplete: Boolean
        get() {
            val apart = takenApart()
            if (apart != this) return apart.isComplete
            // Nobody is logged in to a phone, so there is no name to fall back on.
            // It must not look like a direct connection as long as it is not clear how to get there.
            return isPortValid && (!kind.canJump || jumps.jumps != null) && tidied().serverAddress.isComplete() &&
                (!needsUser || user.isNotBlank())
        }

    /** Without one, servers for SMB take us for a guest, and those cannot use encryption. */
    val needsUser: Boolean get() = kind == SavedServer.Kind.SFTP || kind == SavedServer.Kind.SMB

    val server: SavedServer get() = takenApart().tidied()

    private fun tidied() = original.copy(
        kind = kind,
        host = host.trim().ifEmpty { if (kind.isS3) SavedServer.AMAZON else "" },
        port = port.trim().toIntOrNull()?.takeIf { it in 1..65535 },
        user = user.trim(),
        folder = folder.trim(),
        region = region.trim().takeIf { kind.isS3 && it.isNotEmpty() },
        sshKey = sshKey.takeIf { kind == SavedServer.Kind.SFTP },
        name = name.trim(),
        icon = icon,
        iconColor = iconColor,
        requiresPresence = requiresPresence,
        through = if (kind.canJump) jumps.jumps.orEmpty().map(::SavedJump) else emptyList(),
    )

    val note: String
        get() = when (kind) {
            SavedServer.Kind.SFTP ->
                if (sshKey != null) localized(R.string.starport_tries_only_this_key_before)
                else localized(R.string.starport_tries_your_ssh_keys_before)
            SavedServer.Kind.FTP_TLS ->
                localized(R.string.recommended_for_most_ftp_servers)
            SavedServer.Kind.FTP_IMPLICIT_TLS ->
                localized(R.string.only_for_older_servers_that_require_it)
            SavedServer.Kind.FTP_UNENCRYPTED, SavedServer.Kind.WEBDAV_UNENCRYPTED ->
                localized(R.string.others_on_this_network_can_read)
            SavedServer.Kind.S3 ->
                localized(R.string.leave_the_endpoint_blank_for_amazon)
            SavedServer.Kind.WEBDAV ->
                localized(R.string.paste_a_webdav_url_or_enter)
            SavedServer.Kind.S3_UNENCRYPTED ->
                localized(R.string.others_on_this_network_can_read_your_files)
            SavedServer.Kind.SMB ->
                localized(R.string.the_server_must_support_smb_3)
            SavedServer.Kind.SMB_UNENCRYPTED ->
                localized(R.string.others_on_this_network_can_read_your_files_guest_access)
            SavedServer.Kind.NFS ->
                localized(R.string.nfs_has_no_encryption_or_password)
        }

    val isRisky: Boolean get() = kind.isRisky
}
