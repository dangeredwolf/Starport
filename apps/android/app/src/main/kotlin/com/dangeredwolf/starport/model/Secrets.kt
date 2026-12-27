package com.dangeredwolf.starport.model

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Log
import androidx.core.content.edit
import com.dangeredwolf.starport.core.Scheme
import com.dangeredwolf.starport.core.SecretPurpose
import java.io.File
import java.security.KeyStore
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * What it is stored as. Says how a password travels, as one that was given for an encrypted connection must
 * not be used for another. There may still be entries called just "ftp", which could be for either. Nothing
 * finds them.
 */
val SecretPurpose.key: String
    get() = when (this) {
        is SecretPurpose.Password -> {
            val service = when (scheme) {
                Scheme.SFTP -> "ssh"
                Scheme.FTP_TLS -> "ftp-tls"
                Scheme.FTP_IMPLICIT_TLS -> "ftp-implicit-tls"
                Scheme.FTP_UNENCRYPTED -> "ftp-unencrypted"
                // Older "s3" and "smb" entries could be for either, and are safe to use with encryption.
                Scheme.S3 -> "s3"
                Scheme.S3_UNENCRYPTED -> "s3-unencrypted"
                Scheme.SMB -> "smb"
                // The password does not travel, but whoever records the login can try to guess it.
                Scheme.SMB_UNENCRYPTED -> "smb-unencrypted"
                // It has no passwords.
                Scheme.NFS -> "nfs"
                Scheme.WEBDAV -> "webdav"
                Scheme.WEBDAV_UNENCRYPTED -> "webdav-unencrypted"
            }
            "password $service://$user@$host:$port"
        }
        is SecretPurpose.Sudo -> "sudo $user@$host:$port"
        // For a private key held by the app.
        is SecretPurpose.HeldKey -> "passphrase $id"
        is SecretPurpose.KeyFile -> "passphrase file $path"
        // Of Cryptomator. Not to be confused with the class below.
        is SecretPurpose.Vault -> "vault $id"
    }

/**
 * Passwords and private SSH keys. They are encrypted with a key that never leaves the Android Keystore,
 * and so are worth nothing on any other device.
 */
class Vault(context: Context) {
    private val store = context.getSharedPreferences("secrets", Context.MODE_PRIVATE)

    private val key: SecretKey by lazy {
        val keys = KeyStore.getInstance(PROVIDER).apply { load(null) }
        (keys.getKey(ALIAS, null) as? SecretKey) ?: KeyGenerator.getInstance(
            KeyProperties.KEY_ALGORITHM_AES, PROVIDER
        ).run {
            // Without asking who is there, as servers are also needed by what goes on in the background.
            init(
                KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build()
            )
            generateKey()
        }
    }

    /** Takes a moment, so not for the main thread. The same goes for the others. */
    @Synchronized
    operator fun get(name: String): String? {
        val stored = store.getString(name, null) ?: return null
        return try {
            val bytes = Base64.getDecoder().decode(stored)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 0, NONCE))
            // So that one cannot pass for another.
            cipher.updateAAD(name.encodeToByteArray())
            cipher.doFinal(bytes, NONCE, bytes.size - NONCE).decodeToString()
        } catch (error: Exception) {
            Log.e("Starport", "Cannot read a secret", error)
            null
        }
    }

    /** `null` removes it. */
    @Synchronized
    operator fun set(name: String, secret: String?) {
        if (secret == null) return store.edit(commit = true) { remove(name) }
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key)
        cipher.updateAAD(name.encodeToByteArray())
        val bytes = cipher.iv + cipher.doFinal(secret.encodeToByteArray())
        store.edit(commit = true) { putString(name, Base64.getEncoder().encodeToString(bytes)) }
    }

    fun names(start: String): List<String> = store.all.keys.filter { it.startsWith(start) }

    private companion object {
        const val PROVIDER = "AndroidKeyStore"
        const val ALIAS = "Starport"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val NONCE = 12
    }
}

/** Certificates the user chose to trust although the system does not. */
class TrustedCertificates(folder: File) {
    private val file = File(folder, "Certificates.json")
    private var fingerprints = file.readSaved<Map<String, Set<String>>>().orEmpty()

    @Synchronized
    fun contains(fingerprint: String, host: String): Boolean = fingerprints[host]?.contains(fingerprint) == true

    @Synchronized
    fun trust(fingerprint: String, host: String) {
        fingerprints = fingerprints + (host to fingerprints[host].orEmpty() + fingerprint)
        try {
            file.writeSafely(json.encodeToString(fingerprints))
        } catch (error: Exception) {
            Log.e("Starport", "Cannot save trusted certificates", error)
        }
    }
}
