package dev.harw.mobile

import android.content.Context
import android.os.Looper
import uniffi.harw_app_paired_ffi.EnrollmentWrappingException
import uniffi.harw_app_paired_ffi.EnrollmentWrappingPermit
import uniffi.harw_app_paired_ffi.EnrollmentWrappingSeedSink
import uniffi.harw_app_paired_ffi.EnrollmentWrappingStorage

/**
 * Protected native-owner callback only. The native permit supplies its exact
 * immutable binding and consumes the independent create decision. Neither
 * a Binder request, a URI nor the UI can fabricate it. Storage errors fail
 * closed; a restore never becomes a new creation.
 */
internal class AndroidEnrollmentWrappingStorage(context: Context) : EnrollmentWrappingStorage {
    private val store = EnrollmentWrappingSeedStore(AndroidEnrollmentWrappingDisk(context))

    override fun createOnce(permit: EnrollmentWrappingPermit) {
        workerOnly()
        val expected = EnrollmentWrappingBinding.parse(permit.binding()) ?: throw EnrollmentWrappingException.Unavailable()
        val current = { if (permit.current() && permit.binding() == expected.hex) expected else null }
        if (!store.createOnce(expected, current, permit::claimCreate)) throw EnrollmentWrappingException.Unavailable()
    }

    override fun recover(permit: EnrollmentWrappingPermit, sink: EnrollmentWrappingSeedSink) {
        workerOnly()
        val expected = EnrollmentWrappingBinding.parse(permit.binding()) ?: throw EnrollmentWrappingException.Unavailable()
        val current = { if (permit.current() && permit.binding() == expected.hex) expected else null }
        // The sink holds one native sealed derivation input, never a signer or
        // response bytes. The local plaintext array is always cleared by store.
        if (!store.withExisting(expected, current, sink::receive)) throw EnrollmentWrappingException.Unavailable()
    }

    private fun workerOnly() {
        if (Looper.myLooper() == Looper.getMainLooper()) throw EnrollmentWrappingException.Unavailable()
    }
}
