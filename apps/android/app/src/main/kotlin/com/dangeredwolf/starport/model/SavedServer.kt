package com.dangeredwolf.starport.model

import androidx.annotation.StringRes
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.Jump
import com.dangeredwolf.starport.core.Scheme
import com.dangeredwolf.starport.core.ServerAddress
import com.dangeredwolf.starport.core.TransferServer
import com.dangeredwolf.starport.core.canJump
import com.dangeredwolf.starport.core.defaultPort
import com.dangeredwolf.starport.core.parseAddress
import java.util.UUID
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

/** An SSH server on the way to another: one of those that are saved, or how to reach it. */
@Serializable
data class SavedJump(
    val server: String? = null,
    val host: String = "",
    val port: Int? = null,
    val user: String = "",
    val sshKey: String? = null,
) {
    constructor(jump: Jump) : this(jump.server, jump.host, jump.port?.toInt(), jump.user, jump.sshKey)

    val jump: Jump get() = Jump(server, host, port?.toUShort(), user, sshKey)
}

/** How to reach a server, as entered by the user. Never contains secrets. */
@Serializable
data class SavedServer(
    val id: String = UUID.randomUUID().toString(),
    /** Shown instead of the host. */
    val name: String = "",
    val kind: Kind = Kind.SFTP,
    val host: String = "",
    val port: Int? = null,
    /** For S3, the access key. For NFS, the number of a user. */
    val user: String = "",
    /**
     * Where to start. Empty for the home folder, which for S3 is the list of buckets, and for SMB that of
     * shares. For NFS where the shares are, and for WebDAV the path in the address of the server.
     */
    val folder: String = "",
    /** Only for S3, and rarely needed there. */
    val region: String? = null,
    /** Only for SFTP: the `id` of the one [PrivateKey] to log in with. Without it, all are tried. */
    val sshKey: String? = null,
    /** The SSH servers to go through. */
    val through: List<SavedJump> = emptyList(),
    /** The `id` of the [ServerIcon] that the user has chosen, which this version may not know. */
    val icon: String? = null,
    /** The `id` of the [ServerColor] of the icon, in the same way. */
    val iconColor: String? = null,
    /** The user has to confirm that it is them before anything connects to it. */
    val requiresPresence: Boolean = false,
) {
    @Serializable
    enum class Kind(val scheme: Scheme, @param:StringRes private val encryptionText: Int) {
        @SerialName("sftp")
        SFTP(Scheme.SFTP, R.string.ssh),

        @SerialName("ftp-tls")
        FTP_TLS(Scheme.FTP_TLS, R.string.explicit_tls),

        @SerialName("ftp-implicit-tls")
        FTP_IMPLICIT_TLS(Scheme.FTP_IMPLICIT_TLS, R.string.implicit_tls),

        @SerialName("ftp-unencrypted")
        FTP_UNENCRYPTED(Scheme.FTP_UNENCRYPTED, R.string.none_insecure),

        /** Amazon S3 and everything that works like it. */
        @SerialName("s3")
        S3(Scheme.S3, R.string.https),

        @SerialName("s3-unencrypted")
        S3_UNENCRYPTED(Scheme.S3_UNENCRYPTED, R.string.none_insecure),

        /** Windows file sharing. */
        @SerialName("smb")
        SMB(Scheme.SMB, R.string.smb_3),

        @SerialName("smb-unencrypted")
        SMB_UNENCRYPTED(Scheme.SMB_UNENCRYPTED, R.string.none_insecure),

        @SerialName("nfs")
        NFS(Scheme.NFS, R.string.none_insecure),

        @SerialName("webdav")
        WEBDAV(Scheme.WEBDAV, R.string.https),

        @SerialName("webdav-unencrypted")
        WEBDAV_UNENCRYPTED(Scheme.WEBDAV_UNENCRYPTED, R.string.none_insecure);

        val encryption: String get() = localized(encryptionText)
        val defaultPort: Int get() = defaultPort(scheme).toInt()
        val isS3: Boolean get() = this == S3 || this == S3_UNENCRYPTED
        val isSmb: Boolean get() = this == SMB || this == SMB_UNENCRYPTED
        val isWebDav: Boolean get() = this == WEBDAV || this == WEBDAV_UNENCRYPTED

        /** Whether it can be reached through SSH servers. */
        val canJump: Boolean get() = canJump(scheme)

        /** The folders at the top are buckets or shares, and that is where everything starts. */
        val hasTopList: Boolean get() = isS3 || isSmb

        /** Files have the permissions of Unix there, and those can be changed. */
        val hasPermissions: Boolean get() = !isS3 && !isSmb && !isWebDav

        /** Others on the network can read along. */
        val isRisky: Boolean
            get() = this == FTP_UNENCRYPTED || this == S3_UNENCRYPTED || this == SMB_UNENCRYPTED ||
                this == NFS || this == WEBDAV_UNENCRYPTED

        /** Others on the network may even learn the password. */
        val revealsPassword: Boolean get() = isRisky && !isS3
    }

    val title: String get() = name.ifEmpty { host }

    val subtitle: String
        get() {
            val address = if (user.isEmpty()) host else "$user@$host"
            return if (port == null) address else "$address:$port"
        }

    /** What the core needs to know. It also has the rules for all of this. */
    val serverAddress: ServerAddress
        get() = ServerAddress(
            kind.scheme, host, port?.toUShort(), user, region, folder, sshKey,
            // It may have been another kind of server before.
            if (kind.canJump) through.map { it.jump } else emptyList(),
        )

    /** Whether both lead to the same place, whatever they are called and wherever they start. */
    fun isSameConnection(other: SavedServer): Boolean = serverAddress.isSameConnection(other.serverAddress)

    /**
     * Whether anybody could connect without confirming that it is them if this was replaced, or removed if there
     * is nothing to replace it with.
     */
    fun losesGuard(replacement: SavedServer?): Boolean = requiresPresence &&
        (replacement == null || !replacement.requiresPresence || !replacement.isSameConnection(this))

    /** Like `sftp://user@example.com/var/www`, for use elsewhere. */
    fun address(path: ServerPath): String = serverAddress.textFor(path.remote)

    private fun at(address: ServerAddress) = copy(
        kind = Kind.entries.first { it.scheme == address.scheme }, host = address.host, port = address.port?.toInt(),
        user = address.user, folder = address.folder, region = address.region, sshKey = address.sshKey,
        through = address.jumps.map(::SavedJump),
    )

    /**
     * What a form that says this should say after somebody has put `text` where the host goes, if that is a
     * whole address.
     */
    fun pasted(text: String): SavedServer? = serverAddress.pasted(text)?.let(::at)

    companion object {
        const val AMAZON = "s3.amazonaws.com"

        /** From an address like `sftp://user@example.com:2222/var/www`, see `parseAddress`. */
        fun from(address: String): SavedServer? = parseAddress(address)?.let { SavedServer().at(it) }

        /** One that was never saved, as a transfer remembers it. */
        internal fun from(server: TransferServer): SavedServer = SavedServer(name = server.name).at(server.address)
    }
}
