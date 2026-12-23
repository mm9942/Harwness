package dev.harw.mobile

import android.annotation.SuppressLint
import android.app.Activity
import android.app.KeyguardManager
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.os.Build
import android.os.CancellationSignal
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.RequiresApi
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

/** One platform authentication for one explicitly selected approval decision. */
internal class ApprovalAuthorization(private val activity: ComponentActivity) {
    private class Request(
        val result: (String?) -> Unit,
        val onAbandoned: (() -> Unit)?,
        val cancellation: CancellationSignal = CancellationSignal(),
    )

    private var pending by mutableStateOf<Request?>(null)
    var awaitingCredential by mutableStateOf(false)
        private set
    val busy: Boolean get() = pending != null || awaitingCredential

    // MainActivity is a ComponentActivity, not a legacy FragmentActivity.
    @SuppressLint("InvalidFragmentVersionForActivityResult")
    private val credential = activity.registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (!awaitingCredential) return@registerForActivityResult
        awaitingCredential = false
        val request = pending ?: return@registerForActivityResult
        finish(request, if (result.resultCode == Activity.RESULT_OK) null else activity.getString(R.string.review_auth_cancelled))
    }

    fun restoreCredentialState(awaiting: Boolean) {
        awaitingCredential = awaiting
    }

    fun confirm(
        decisionLabel: String,
        title: String = activity.getString(R.string.review_auth_title),
        onAbandoned: (() -> Unit)? = null,
        result: (String?) -> Unit,
    ) {
        if (busy) {
            onAbandoned?.invoke()
            return
        }
        val request = Request(result, onAbandoned)
        pending = request
        try {
            if (Build.VERSION.SDK_INT >= 30) {
                useBiometricPrompt(request, title, decisionLabel)
            } else {
                useDeviceCredential(request, title, decisionLabel)
            }
        } catch (_: Exception) {
            awaitingCredential = false
            finish(request, activity.getString(R.string.review_auth_start))
        }
    }

    fun cancel() {
        val request = pending ?: return
        pending = null
        request.cancellation.cancel()
        request.onAbandoned?.invoke()
    }

    @RequiresApi(30)
    private fun useBiometricPrompt(request: Request, title: String, decisionLabel: String) {
        val authenticators = BiometricManager.Authenticators.BIOMETRIC_STRONG or
            BiometricManager.Authenticators.DEVICE_CREDENTIAL
        val biometrics = activity.getSystemService(BiometricManager::class.java)
        if (biometrics?.canAuthenticate(authenticators) != BiometricManager.BIOMETRIC_SUCCESS) {
            finish(request, activity.getString(R.string.review_auth_setup))
            return
        }
        val prompt = BiometricPrompt.Builder(activity)
            .setTitle(title)
            .setSubtitle(decisionLabel)
            .setAllowedAuthenticators(authenticators)
            .build()
        prompt.authenticate(request.cancellation, activity.mainExecutor, object : BiometricPrompt.AuthenticationCallback() {
            override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                finish(request, null)
            }

            override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                finish(request, activity.getString(R.string.review_auth_error, errString))
            }
        })
    }

    @Suppress("DEPRECATION") // The device-credential intent is the platform API on Android 9 and 10.
    private fun useDeviceCredential(request: Request, title: String, decisionLabel: String) {
        val lock = activity.getSystemService(KeyguardManager::class.java)
        val intent = lock?.takeIf { it.isDeviceSecure }
            ?.createConfirmDeviceCredentialIntent(title, decisionLabel)
        if (intent == null) {
            finish(request, activity.getString(R.string.review_auth_lock))
        } else {
            awaitingCredential = true
            credential.launch(intent)
        }
    }

    private fun finish(request: Request, error: String?) {
        if (pending !== request) return
        pending = null
        request.result(error)
    }
}
