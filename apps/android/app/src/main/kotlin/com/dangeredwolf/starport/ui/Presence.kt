package com.dangeredwolf.starport.ui

import android.app.KeyguardManager
import android.content.Context
import android.hardware.biometrics.BiometricManager.Authenticators.BIOMETRIC_WEAK
import android.hardware.biometrics.BiometricManager.Authenticators.DEVICE_CREDENTIAL
import android.hardware.biometrics.BiometricPrompt
import android.os.CancellationSignal
import com.dangeredwolf.starport.R
import com.dangeredwolf.starport.core.Presence
import com.dangeredwolf.starport.model.localized
import kotlin.coroutines.resume
import kotlinx.coroutines.suspendCancellableCoroutine

/**
 * Has Android ask for whatever unlocks this device: a fingerprint, a face, or the PIN, pattern or password. The
 * dialog goes away if nobody wants to know any more.
 */
suspend fun confirmPresence(activity: Context, title: String): Presence {
    // With a screen lock, there always is a way. Without one, there is none.
    if (!activity.getSystemService(KeyguardManager::class.java).isDeviceSecure) return Presence.UNAVAILABLE
    return suspendCancellableCoroutine { continuation ->
        val signal = CancellationSignal()
        continuation.invokeOnCancellation { signal.cancel() }
        fun end(presence: Presence) {
            if (continuation.isActive) continuation.resume(presence)
        }
        BiometricPrompt.Builder(activity)
            .setTitle(title)
            .setDescription(localized(R.string.confirm_that_it_is_you))
            .setAllowedAuthenticators(BIOMETRIC_WEAK or DEVICE_CREDENTIAL)
            .build()
            .authenticate(
                signal, activity.mainExecutor,
                object : BiometricPrompt.AuthenticationCallback() {
                    override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) =
                        end(Presence.CONFIRMED)

                    // A finger that is not recognized does not get here, as there are more tries.
                    override fun onAuthenticationError(code: Int, message: CharSequence) = end(Presence.DECLINED)
                },
            )
    }
}
