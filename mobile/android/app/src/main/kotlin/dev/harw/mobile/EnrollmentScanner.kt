package dev.harw.mobile

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.icu.text.MeasureFormat
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import android.util.Size
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.StringRes
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.FilterQuality
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileDeviceAccessApproval
import uniffi.harw_mobile_ffi.MobileDeviceAccessDefault
import uniffi.harw_mobile_ffi.MobileDeviceAccessException
import uniffi.harw_mobile_ffi.MobileDeviceAccessKind
import uniffi.harw_mobile_ffi.MobileDeviceAccessPage
import uniffi.harw_mobile_ffi.MobileDeviceAccessRequest
import uniffi.harw_mobile_ffi.MobileDeviceAccessState
import uniffi.harw_mobile_ffi.MobileDeviceAccessTerm
import uniffi.harw_mobile_ffi.MobileQrException
import uniffi.harw_mobile_ffi.MobileTier
import uniffi.harw_mobile_ffi.ScannedEnrollment
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.decodeEnrollmentCode
import uniffi.harw_mobile_ffi.scanEnrollmentFrame

/** Same limit as the core's decoder. One trailing line ending comes on top. */
internal const val MaxCodeChars = 4096
private const val MaxCodeInput = MaxCodeChars + 2

private const val DaySeconds = 86_400L
private const val MaxCheckPages = 50
private const val MaxDeviceNameChars = 64L

/** Text for a rejected code; `null` for a frame that is simply followed by the next one. */
@StringRes
internal fun codeProblem(error: MobileQrException): Int? = when (error) {
    is MobileQrException.InvalidFrame -> null
    is MobileQrException.EnrollmentCode -> R.string.device_join_code_device
    is MobileQrException.ServerProfileCode -> R.string.device_join_code_server
    is MobileQrException.UnknownCode -> R.string.device_join_code_unknown
    is MobileQrException.TooLong -> R.string.device_join_code_too_long
    is MobileQrException.InvalidEncoding,
    is MobileQrException.Incomplete,
    is MobileQrException.InvalidLength,
    is MobileQrException.InvalidFields,
    -> R.string.device_join_code_damaged
    is MobileQrException.IdentityMismatch -> R.string.device_join_code_mismatch
    is MobileQrException.InvalidServer -> R.string.device_join_code_bad_server
}

internal sealed interface CodeRead<out T> {
    class Value<T>(val value: T) : CodeRead<T>
    class Problem(@StringRes val text: Int) : CodeRead<Nothing>
}

/** Never trims: a space is a valid character of these codes. */
internal fun <T> readPastedCode(text: String, decode: (String) -> T): CodeRead<T> {
    if (text.isBlank()) return CodeRead.Problem(R.string.device_join_code_unknown)
    if (text.length > MaxCodeInput) return CodeRead.Problem(R.string.device_join_code_too_long)
    return try {
        CodeRead.Value(decode(text))
    } catch (error: MobileQrException) {
        CodeRead.Problem(codeProblem(error) ?: R.string.device_join_code_damaged)
    } catch (_: Exception) {
        CodeRead.Problem(R.string.device_join_code_damaged)
    }
}

internal enum class CameraAccess { Asking, Allowed, Refused, Failed }

internal enum class CodeInput { Camera, Paste }

/** Pasting never depends on the camera. */
internal fun codeInputs(access: CameraAccess): Set<CodeInput> =
    if (access == CameraAccess.Allowed) setOf(CodeInput.Camera, CodeInput.Paste) else setOf(CodeInput.Paste)

/** An owner device is added on the server only. */
internal val AddDeviceRoles = listOf(MobileTier.OBSERVER, MobileTier.OPERATOR, MobileTier.MAINTAINER)

/** The server refuses assistant access for a device that is not connected yet, so none is chosen here. */
internal fun addDeviceApproval(role: MobileTier, term: MobileDeviceAccessTerm): MobileDeviceAccessApproval {
    require(role in AddDeviceRoles)
    return MobileDeviceAccessApproval(term = term, role = role, approvals = false, assistant = null)
}

internal fun addDeviceDefault(defaults: List<MobileDeviceAccessDefault>, role: MobileTier): MobileDeviceAccessTerm =
    defaults.firstOrNull { it.role == role }?.term ?: MobileDeviceAccessTerm.Seconds((30 * DaySeconds).toUInt())

internal fun addDeviceTerms(default: MobileDeviceAccessTerm): List<MobileDeviceAccessTerm> {
    val seconds = listOf(1L, 7L, 30L, 90L, 365L).map { (it * DaySeconds).toUInt() } +
        listOfNotNull((default as? MobileDeviceAccessTerm.Seconds)?.secs)
    return seconds.distinct().sorted().map { MobileDeviceAccessTerm.Seconds(it) } + MobileDeviceAccessTerm.UntilRevoked
}

/** The server's own reason in `Denied` is diagnosis and never shown. */
@StringRes
internal fun addDeviceProblem(error: MobileDeviceAccessException): Int = when (error) {
    is MobileDeviceAccessException.NotConnected -> R.string.device_join_offline
    is MobileDeviceAccessException.SourceChanged -> R.string.device_join_error_source
    is MobileDeviceAccessException.Unsupported -> R.string.device_join_error_unsupported
    is MobileDeviceAccessException.Revoked -> R.string.device_join_error_revoked
    is MobileDeviceAccessException.Denied -> R.string.device_join_error_denied
    is MobileDeviceAccessException.NotFound,
    is MobileDeviceAccessException.Changed,
    -> R.string.device_join_error_changed
    is MobileDeviceAccessException.Busy -> R.string.device_join_error_busy
    is MobileDeviceAccessException.Invalid,
    is MobileDeviceAccessException.ReviewUsed,
    -> R.string.device_join_error_invalid
    is MobileDeviceAccessException.InvalidCode -> R.string.device_join_code_damaged
    is MobileDeviceAccessException.Unavailable -> R.string.device_join_error_unavailable
    is MobileDeviceAccessException.OutcomeUnknown -> R.string.device_join_error_unknown
}

/** The answer is about exactly the device whose code was compared. */
internal fun MobileDeviceAccessRequest.isFor(scanned: ScannedEnrollment): Boolean =
    kind == MobileDeviceAccessKind.JOIN && node == scanned.enrollment.nodeId && keyCode == scanned.keyCode

internal sealed interface ProposalCheck {
    class Found(val request: MobileDeviceAccessRequest) : ProposalCheck
    data object Missing : ProposalCheck
    data object Unknown : ProposalCheck
}

/**
 * Looks for the request after a lost answer. An older, already answered request of the same device
 * is not this one. Only a complete list proves that the request is missing.
 */
internal suspend fun findProposal(
    scanned: ScannedEnrollment,
    read: suspend (after: String?) -> MobileDeviceAccessPage,
): ProposalCheck {
    var after: String? = null
    repeat(MaxCheckPages) {
        val page = read(after)
        if (!page.owner) return ProposalCheck.Unknown
        page.requests.firstOrNull {
            it.isFor(scanned) &&
                (it.state == MobileDeviceAccessState.OPEN || it.state == MobileDeviceAccessState.APPLYING)
        }?.let { return ProposalCheck.Found(it) }
        after = page.more ?: return ProposalCheck.Missing
    }
    return ProposalCheck.Unknown
}

/** The name is free text of the device: nothing invisible, nothing long. */
internal fun shownDeviceName(label: String): String = buildString {
    label.codePoints().filter {
        when (Character.getType(it).toByte()) {
            Character.CONTROL, Character.FORMAT, Character.SURROGATE, Character.PRIVATE_USE, Character.UNASSIGNED,
            Character.LINE_SEPARATOR, Character.PARAGRAPH_SEPARATOR,
            -> false
            else -> true
        }
    }.limit(MaxDeviceNameChars).forEach { appendCodePoint(it) }
}.trim()

private sealed interface OwnerAccess {
    data object Loading : OwnerAccess
    data object NotOwner : OwnerAccess
    class Failed(@StringRes val text: Int) : OwnerAccess
    class Ready(val defaults: List<MobileDeviceAccessDefault>) : OwnerAccess
}

private suspend fun readOwnerAccess(connection: HarwConnection, profile: ServerProfile): OwnerAccess = try {
    val core = connection.fleetCore()
    val page = withContext(Dispatchers.IO) { core.deviceAccessPage(profile, null) }
    if (page.owner) OwnerAccess.Ready(page.defaults) else OwnerAccess.NotOwner
} catch (error: CancellationException) {
    throw error
} catch (error: MobileDeviceAccessException) {
    OwnerAccess.Failed(addDeviceProblem(error))
} catch (_: Exception) {
    OwnerAccess.Failed(R.string.device_join_offline)
}

private sealed interface Proposed {
    class Sent(val request: MobileDeviceAccessRequest) : Proposed
    class Failed(@StringRes val text: Int) : Proposed
    data object Unknown : Proposed
}

/** Sends once. Everything that is not a clear answer about this device counts as unknown. */
private suspend fun propose(
    connection: HarwConnection,
    profile: ServerProfile,
    scanned: ScannedEnrollment,
): Proposed {
    val core = try {
        connection.fleetCore()
    } catch (error: CancellationException) {
        throw error
    } catch (_: Exception) {
        return Proposed.Failed(R.string.device_join_offline)
    }
    val code = try {
        withContext(Dispatchers.Default) {
            scanned.enrollment.let { enrollmentQrText(it.label, it.nodeId, it.publicKeyHex) }
        }
    } catch (_: IllegalArgumentException) {
        return Proposed.Failed(R.string.device_join_code_damaged)
    }
    return try {
        val request = withContext(Dispatchers.IO) { core.deviceAccessPropose(profile, code) }
        if (request.isFor(scanned)) Proposed.Sent(request) else Proposed.Unknown
    } catch (error: CancellationException) {
        throw error
    } catch (_: MobileDeviceAccessException.OutcomeUnknown) {
        Proposed.Unknown
    } catch (error: MobileDeviceAccessException) {
        Proposed.Failed(addDeviceProblem(error))
    } catch (_: Exception) {
        Proposed.Unknown
    }
}

private suspend fun checkProposal(
    connection: HarwConnection,
    profile: ServerProfile,
    scanned: ScannedEnrollment,
): ProposalCheck = try {
    val core = connection.fleetCore()
    findProposal(scanned) { after -> withContext(Dispatchers.IO) { core.deviceAccessPage(profile, after) } }
} catch (error: CancellationException) {
    throw error
} catch (_: Exception) {
    ProposalCheck.Unknown
}

private enum class ProposalStep { Ready, Sending, Unknown, Checking, Done }

private class Proposal {
    var role by mutableStateOf(AddDeviceRoles.first())
    /** `null` = the server's default duration of the role. */
    var picked by mutableStateOf<MobileDeviceAccessTerm?>(null)
    var step by mutableStateOf(ProposalStep.Ready)
    var problem by mutableStateOf<Int?>(null)
}

/**
 * Owner phone: scan the code of a new device, compare it, choose role and duration, create the request.
 * Nothing is approved here. [onProposed] gets the request and the choice for the normal review.
 */
@Composable
internal fun AddDeviceFlow(
    connection: HarwConnection,
    onClose: () -> Unit,
    onProposed: (requestId: String, approval: MobileDeviceAccessApproval) -> Unit,
    modifier: Modifier = Modifier,
) {
    val state by connection.state.collectAsState()
    val visit = state.profileVisit()
    Column(modifier.fillMaxSize()) {
        HarwHeader(stringResource(R.string.device_join_add_title), onBack = onClose) {}
        // Another server drops the scan, the choice and a running call.
        key(visit) {
            Column(
                Modifier.weight(1f).fillMaxWidth().verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp, vertical = 17.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                val profile = state.profile
                if (visit == null || profile == null) StatusMessage(stringResource(R.string.device_join_offline))
                else AddDevice(connection, profile, state.online, onProposed)
            }
        }
    }
}

@Composable
private fun AddDevice(
    connection: HarwConnection,
    profile: ServerProfile,
    online: Boolean,
    onProposed: (String, MobileDeviceAccessApproval) -> Unit,
) {
    val scope = rememberCoroutineScope()
    val currentOnProposed by rememberUpdatedState(onProposed)
    var access by remember { mutableStateOf<OwnerAccess>(OwnerAccess.Loading) }
    var attempt by remember { mutableIntStateOf(0) }
    var scanned by remember { mutableStateOf<ScannedEnrollment?>(null) }
    var matches by remember { mutableStateOf(false) }
    // Kept outside the connected view: an unknown outcome must survive a short interruption.
    val proposal = remember(scanned) { Proposal() }

    LaunchedEffect(profile, online, attempt) {
        if (!online || access is OwnerAccess.Ready) return@LaunchedEffect
        access = OwnerAccess.Loading
        access = readOwnerAccess(connection, profile)
    }

    if (!online) {
        StatusMessage(stringResource(R.string.device_join_offline))
        return
    }
    val device = scanned
    when (val current = access) {
        OwnerAccess.Loading -> JoinWorking(R.string.device_join_checking)
        OwnerAccess.NotOwner -> StatusMessage(stringResource(R.string.device_join_not_owner), error = true)
        is OwnerAccess.Failed -> {
            StatusMessage(stringResource(current.text), error = true)
            OutlinedButton(onClick = { attempt++ }) { Text(stringResource(R.string.connection_setup_retry)) }
        }
        is OwnerAccess.Ready -> when {
            device == null -> HarwCodeReader(
                hint = stringResource(R.string.device_join_scan_device),
                scan = ::scanEnrollmentFrame,
                decode = ::decodeEnrollmentCode,
                onRead = { scanned = it },
            )
            !matches -> CompareDevice(device, onMatch = { matches = true }, onMismatch = { scanned = null })
            else -> ChooseAccess(
                proposal = proposal,
                defaults = current.defaults,
                onRequest = { approval ->
                    if (proposal.step == ProposalStep.Ready) {
                        proposal.step = ProposalStep.Sending
                        proposal.problem = null
                        scope.launch {
                            when (val result = propose(connection, profile, device)) {
                                is Proposed.Sent -> {
                                    proposal.step = ProposalStep.Done
                                    currentOnProposed(result.request.id, approval)
                                }
                                is Proposed.Failed -> {
                                    proposal.problem = result.text
                                    proposal.step = ProposalStep.Ready
                                }
                                Proposed.Unknown -> proposal.step = ProposalStep.Unknown
                            }
                        }
                    }
                },
                onCheck = { approval ->
                    if (proposal.step == ProposalStep.Unknown) {
                        proposal.step = ProposalStep.Checking
                        scope.launch {
                            when (val result = checkProposal(connection, profile, device)) {
                                is ProposalCheck.Found -> {
                                    proposal.step = ProposalStep.Done
                                    currentOnProposed(result.request.id, approval)
                                }
                                ProposalCheck.Missing -> {
                                    proposal.problem = R.string.device_join_not_found
                                    proposal.step = ProposalStep.Ready
                                }
                                ProposalCheck.Unknown -> proposal.step = ProposalStep.Unknown
                            }
                        }
                    }
                },
            )
        }
    }
}

@Composable
private fun CompareDevice(scanned: ScannedEnrollment, onMatch: () -> Unit, onMismatch: () -> Unit) {
    val name = remember(scanned) { shownDeviceName(scanned.enrollment.label) }
    if (name.isNotEmpty()) {
        JoinDetail(stringResource(R.string.device_join_device_name), name)
        Text(
            stringResource(R.string.device_join_device_name_note),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    JoinDetail(stringResource(R.string.device_join_device_id), scanned.enrollment.nodeId, mono = true)
    KeyCodeText(scanned.keyCode)
    Text(stringResource(R.string.device_join_compare), style = MaterialTheme.typography.bodyLarge)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedButton(onClick = onMismatch) { Text(stringResource(R.string.device_join_mismatch)) }
        Button(onClick = onMatch) { Text(stringResource(R.string.device_join_match)) }
    }
}

@StringRes
private fun roleNote(role: MobileTier): Int? = when (role) {
    MobileTier.OBSERVER -> R.string.device_join_role_observer
    MobileTier.OPERATOR -> R.string.device_join_role_operator
    MobileTier.MAINTAINER -> R.string.device_join_role_maintainer
    MobileTier.OWNER -> null
}

@Composable
private fun ChooseAccess(
    proposal: Proposal,
    defaults: List<MobileDeviceAccessDefault>,
    onRequest: (MobileDeviceAccessApproval) -> Unit,
    onCheck: (MobileDeviceAccessApproval) -> Unit,
) {
    val role = proposal.role
    val default = addDeviceDefault(defaults, role)
    val term = proposal.picked ?: default
    val editable = proposal.step == ProposalStep.Ready
    val locale = LocalConfiguration.current.locales[0]
    val untilRevoked = stringResource(R.string.device_join_until_revoked)

    Text(stringResource(R.string.device_join_role_heading), style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (choice in AddDeviceRoles) {
            FilterChip(
                selected = choice == role, enabled = editable,
                onClick = {
                    proposal.role = choice
                    // A duration that is not offered for the new role falls back to its default.
                    if (proposal.picked !in addDeviceTerms(addDeviceDefault(defaults, choice))) proposal.picked = null
                },
                label = { Text(stringResource(choice.workspaceLabel())) },
            )
        }
    }
    roleNote(role)?.let { Text(stringResource(it), style = MaterialTheme.typography.bodyMedium) }

    Text(stringResource(R.string.device_join_term_heading), style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (choice in addDeviceTerms(default)) {
            FilterChip(
                selected = choice == term, enabled = editable,
                onClick = { proposal.picked = choice },
                label = { Text(termText(choice, locale, untilRevoked)) },
            )
        }
    }
    StatusMessage(stringResource(R.string.device_join_owner_note))
    StatusMessage(stringResource(R.string.device_join_assistant_note))

    proposal.problem?.let { StatusMessage(stringResource(it), error = true) }
    when (proposal.step) {
        ProposalStep.Sending -> JoinWorking(R.string.device_join_working)
        ProposalStep.Checking -> JoinWorking(R.string.device_join_checking)
        ProposalStep.Unknown -> {
            StatusMessage(stringResource(R.string.device_join_error_unknown), error = true)
            OutlinedButton(onClick = { onCheck(addDeviceApproval(role, term)) }) {
                Text(stringResource(R.string.device_join_check))
            }
        }
        ProposalStep.Ready, ProposalStep.Done -> Unit
    }
    Button(onClick = { onRequest(addDeviceApproval(role, term)) }, enabled = editable) {
        Text(stringResource(R.string.device_join_request))
    }
}

private fun termText(term: MobileDeviceAccessTerm, locale: Locale, untilRevoked: String): String {
    val seconds = when (term) {
        is MobileDeviceAccessTerm.Seconds -> term.secs.toLong()
        is MobileDeviceAccessTerm.UntilRevoked -> return untilRevoked
    }
    val parts = listOf(
        seconds / DaySeconds to MeasureUnit.DAY,
        seconds % DaySeconds / 3600 to MeasureUnit.HOUR,
        seconds % 3600 / 60 to MeasureUnit.MINUTE,
        seconds % 60 to MeasureUnit.SECOND,
    ).filter { it.first > 0 }.map { (amount, unit) -> Measure(amount, unit) }
    return MeasureFormat.getInstance(locale, MeasureFormat.FormatWidth.WIDE).formatMeasures(*parts.toTypedArray())
}

/** Owner phone after the approval: the finished code of the server for the new device. */
@Composable
internal fun ServerProfileCode(text: String, modifier: Modifier = Modifier) {
    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(stringResource(R.string.device_join_server_code), style = MaterialTheme.typography.bodyLarge)
        HarwCodeImage(text, stringResource(R.string.device_join_qr_server))
        CodeTextActions(text)
    }
}

@Composable
internal fun JoinWorking(@StringRes text: Int) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(stringResource(text), style = MaterialTheme.typography.bodyMedium)
        LinearProgressIndicator(Modifier.fillMaxWidth())
    }
}

@Composable
internal fun JoinDetail(label: String, value: String, mono: Boolean = false) {
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(label, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.labelMedium)
        Text(value, style = MaterialTheme.typography.bodyMedium, fontFamily = if (mono) FontFamily.Monospace else null)
    }
}

/** Shown exactly as delivered, so that both devices show the same characters. */
@Composable
internal fun KeyCodeText(code: String) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(
            stringResource(R.string.device_join_check_code),
            color = MaterialTheme.colorScheme.primary,
            style = MaterialTheme.typography.titleSmall,
        )
        SelectionContainer {
            Text(
                code,
                style = MaterialTheme.typography.headlineSmall,
                fontFamily = FontFamily.Monospace,
                fontWeight = FontWeight.SemiBold,
            )
        }
    }
}

private class CodeImage(val bitmap: ImageBitmap?)

@Composable
internal fun HarwCodeImage(text: String, description: String, modifier: Modifier = Modifier) {
    val image by produceState<CodeImage?>(null, text) {
        value = null
        value = withContext(Dispatchers.Default) {
            try {
                CodeImage(pairingQrImage(text).asImageBitmap())
            } catch (_: Exception) {
                CodeImage(null)
            }
        }
    }
    val current = image
    val bitmap = current?.bitmap
    when {
        bitmap != null -> Image(
            bitmap, contentDescription = description,
            modifier = modifier.fillMaxWidth().aspectRatio(1f),
            contentScale = ContentScale.Fit, filterQuality = FilterQuality.None,
        )
        current == null -> LinearProgressIndicator(modifier.fillMaxWidth())
        else -> StatusMessage(stringResource(R.string.device_join_qr_failed), modifier, error = true)
    }
}

/** For a device without a camera, or a server. */
@Composable
internal fun CodeTextActions(text: String) {
    val context = LocalContext.current
    FlowRow(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedButton(onClick = { copyCode(context, text) }) { Text(stringResource(R.string.device_join_copy)) }
        OutlinedButton(onClick = { shareCode(context, text) }) { Text(stringResource(R.string.device_join_share)) }
    }
}

private fun copyCode(context: Context, text: String) {
    val message = try {
        checkNotNull(context.getSystemService(ClipboardManager::class.java))
            .setPrimaryClip(ClipData.newPlainText("Harw", text))
        R.string.device_join_copied
    } catch (_: Exception) {
        R.string.device_join_copy_failed
    }
    Toast.makeText(context, message, Toast.LENGTH_SHORT).show()
}

private fun shareCode(context: Context, text: String) {
    try {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text)
        context.startActivity(
            Intent.createChooser(send, context.getString(R.string.device_join_share)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    } catch (_: Exception) {
        Toast.makeText(context, R.string.device_join_share_failed, Toast.LENGTH_SHORT).show()
    }
}

/** Reads one code with the camera or from pasted text and delivers it at most once. */
@Composable
internal fun <T : Any> HarwCodeReader(
    hint: String,
    scan: (ByteArray, UInt, UInt, UInt) -> T?,
    decode: (String) -> T,
    onRead: (T) -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val open = remember { AtomicBoolean(true) }
    var access by remember {
        val granted = ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        mutableStateOf(if (granted) CameraAccess.Allowed else CameraAccess.Asking)
    }
    var problem by remember { mutableStateOf<Int?>(null) }
    var pasted by remember { mutableStateOf("") }
    var decoding by remember { mutableStateOf(false) }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        access = if (granted) CameraAccess.Allowed else CameraAccess.Refused
    }
    LaunchedEffect(Unit) {
        if (access == CameraAccess.Asking) permission.launch(Manifest.permission.CAMERA)
    }
    val deliver: (T) -> Unit = { if (open.compareAndSet(true, false)) onRead(it) }
    val inputs = codeInputs(access)

    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(hint, style = MaterialTheme.typography.bodyLarge)
        if (CodeInput.Camera in inputs) {
            // Apart from the text field: the camera reports the same reason only once, so typing must not clear it.
            var seen by remember { mutableStateOf<Int?>(null) }
            HarwCodeCamera(
                // The shape of an upright 4:3 frame, so that the whole picture is visible.
                Modifier.fillMaxWidth().aspectRatio(3f / 4f).clip(RoundedCornerShape(22.dp)),
                scan = scan,
                onRead = deliver,
                onProblem = { seen = it },
                onFailed = { access = CameraAccess.Failed },
            )
            seen?.let { StatusMessage(stringResource(it), error = true) }
        } else if (access != CameraAccess.Asking) {
            val text = if (access == CameraAccess.Failed) R.string.device_join_camera_failed else R.string.device_join_camera_refused
            StatusMessage(stringResource(text), error = true)
            OutlinedButton(onClick = {
                access = CameraAccess.Asking
                permission.launch(Manifest.permission.CAMERA)
            }) { Text(stringResource(R.string.device_join_camera_ask)) }
        }
        problem?.let { StatusMessage(stringResource(it), error = true) }
        if (CodeInput.Paste in inputs) {
            OutlinedTextField(
                value = pasted,
                onValueChange = {
                    if (it.length > MaxCodeInput) {
                        problem = R.string.device_join_code_too_long
                    } else {
                        pasted = it
                        problem = null
                    }
                },
                label = { Text(stringResource(R.string.device_join_paste_label)) },
                modifier = Modifier.fillMaxWidth(),
                keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
                maxLines = 4,
            )
            OutlinedButton(
                enabled = pasted.isNotEmpty() && !decoding,
                onClick = {
                    val text = pasted
                    decoding = true
                    scope.launch {
                        val read = withContext(Dispatchers.Default) { readPastedCode(text, decode) }
                        decoding = false
                        when (read) {
                            is CodeRead.Value -> deliver(read.value)
                            is CodeRead.Problem -> problem = read.text
                        }
                    }
                },
            ) { Text(stringResource(R.string.device_join_paste_use)) }
        }
    }
}

@Composable
private fun <T : Any> HarwCodeCamera(
    modifier: Modifier,
    scan: (ByteArray, UInt, UInt, UInt) -> T?,
    onRead: (T) -> Unit,
    onProblem: (Int) -> Unit,
    onFailed: () -> Unit,
) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current
    val currentScan by rememberUpdatedState(scan)
    val currentOnRead by rememberUpdatedState(onRead)
    val currentOnProblem by rememberUpdatedState(onProblem)
    val currentOnFailed by rememberUpdatedState(onFailed)
    val view = remember { PreviewView(context).apply {
        implementationMode = PreviewView.ImplementationMode.COMPATIBLE
        scaleType = PreviewView.ScaleType.FIT_CENTER
    } }
    DisposableEffect(lifecycle, view) {
        val main = ContextCompat.getMainExecutor(context)
        val worker = Executors.newSingleThreadExecutor()
        val preview = Preview.Builder().build().apply { setSurfaceProvider(view.surfaceProvider) }
        // The code of a phone holds a whole public key and is very dense.
        val strategy = ResolutionStrategy(Size(1920, 1440), ResolutionStrategy.FALLBACK_RULE_CLOSEST_LOWER_THEN_HIGHER)
        val analysis = ImageAnalysis.Builder()
            .setResolutionSelector(ResolutionSelector.Builder().setResolutionStrategy(strategy).build())
            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
            .setOutputImageFormat(ImageAnalysis.OUTPUT_IMAGE_FORMAT_YUV_420_888)
            .build()
        var disposed = false
        // Used on the worker thread only.
        var lastProblem: Int? = null
        var provider: ProcessCameraProvider? = null
        analysis.setAnalyzer(worker) { image ->
            try {
                val plane = image.planes[0]
                if (image.width !in 1..4096 || image.height !in 1..4096 ||
                    plane.pixelStride != 1 || plane.rowStride !in image.width..8192
                ) return@setAnalyzer
                val result = currentScan(
                    yPlaneBytes(plane.buffer), image.width.toUInt(), image.height.toUInt(), plane.rowStride.toUInt(),
                )
                if (result != null) main.execute {
                    if (!disposed && lifecycle.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) currentOnRead(result)
                }
            } catch (error: MobileQrException) {
                val problem = codeProblem(error)
                if (problem != null && problem != lastProblem) {
                    lastProblem = problem
                    main.execute { if (!disposed) currentOnProblem(problem) }
                }
            } catch (_: Exception) {
                // A malformed frame is never logged.
            } finally {
                image.close()
            }
        }
        fun failed() = main.execute { if (!disposed) currentOnFailed() }
        try {
            val camera = ProcessCameraProvider.getInstance(context)
            camera.addListener({
                if (!disposed) try {
                    provider = camera.get().also {
                        it.bindToLifecycle(lifecycle, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                    }
                } catch (_: Exception) {
                    failed()
                }
            }, main)
        } catch (_: Exception) {
            failed()
        }
        onDispose {
            disposed = true
            analysis.clearAnalyzer()
            provider?.unbind(preview, analysis)
            worker.shutdown()
        }
    }
    AndroidView(factory = { view }, modifier = modifier)
}
