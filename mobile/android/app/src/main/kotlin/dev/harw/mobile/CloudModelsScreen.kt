package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.clickable
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Tab
import androidx.compose.material3.TabRow
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.CloudCatalog
import uniffi.harw_mobile_ffi.CloudModel
import uniffi.harw_mobile_ffi.CloudProvider
import uniffi.harw_mobile_ffi.CloudRole
import uniffi.harw_mobile_ffi.ManageAuthKind
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageKnownAuth
import uniffi.harw_mobile_ffi.ManageKnownProvider
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.ManageSupport
import uniffi.harw_mobile_ffi.ServerProfile

// ---------------------------------------------------------------------------
// Reine Funktionen (testbar)
// ---------------------------------------------------------------------------

internal val EFFORT_LEVELS = listOf("minimal", "low", "medium", "high", "xhigh", "max")

/** Rollen mit eigenem Gewichtsfeld (harw-ops `role_effort_field`); andere bekommen keine Aufwand-Chips. */
internal val ROLES_WITH_EFFORT = setOf("uia", "orchestrator", "sub-orchestrator", "worker-simple", "worker-complex")
internal val CUSTOM_APIS = listOf("openai-chat", "openai-responses", "anthropic-messages")
internal val AUTH_HEADERS = listOf("bearer", "x-api-key", "api-key")

private const val MAX_LINE = 512
private val TokenPattern = Regex("^[^\\s\\p{Cntrl}]{1,256}$")
private val ProviderNamePattern = Regex("^[A-Za-z0-9_-]{1,48}$")
private val SecretNamePattern = Regex("^[A-Za-z0-9._-]{1,64}$")
private val Ipv4Pattern = Regex("^[0-9]+(\\.[0-9]+){3}$")

private fun isToken(text: String): Boolean = TokenPattern.matches(text)

private fun lineOrNull(parts: List<String>): String? {
    val line = parts.joinToString(" ")
    return if (line.length > MAX_LINE) null else line
}

/** `/models set <role> <provider>/<model> [effort]`; null bei ungueltigem Token. */
internal fun modelsSetLine(role: String, provider: String, model: String, effort: String?): String? {
    if (!isToken(role) || !isToken(provider) || !isToken(model)) return null
    if (provider.contains('/')) return null
    if (effort != null && effort !in EFFORT_LEVELS) return null
    val parts = mutableListOf("/models", "set", role, "$provider/$model")
    if (effort != null) parts.add(effort)
    return lineOrNull(parts)
}

/** `/models reset <role>`. */
internal fun modelsResetLine(role: String): String? =
    if (isToken(role)) lineOrNull(listOf("/models", "reset", role)) else null

/** `/models scan [provider]`. */
internal fun modelsScanLine(provider: String?): String? {
    if (provider == null) return "/models scan"
    return if (isToken(provider)) lineOrNull(listOf("/models", "scan", provider)) else null
}

/** `/model switch <provider>/<model>`. */
internal fun modelSwitchLine(provider: String, model: String): String? {
    if (!isToken(provider) || !isToken(model) || provider.contains('/')) return null
    return lineOrNull(listOf("/model", "switch", "$provider/$model"))
}

/** `/provider enable|disable <name>`. */
internal fun providerToggleLine(name: String, enable: Boolean): String? =
    if (isToken(name)) lineOrNull(listOf("/provider", if (enable) "enable" else "disable", name)) else null

/** `/provider remove <name>`. */
internal fun providerRemoveLine(name: String): String? =
    if (isToken(name)) lineOrNull(listOf("/provider", "remove", name)) else null

internal data class ProviderAddRequest(
    val known: Boolean,
    /** Bekannt. */
    val catalogId: String?,
    /** Bekannt: API_KEY|OAUTH; eigen: API_KEY|NONE. */
    val auth: ManageKnownAuth,
    val name: String,
    val keyName: String,
    /** Eigen. */
    val api: String?,
    /** Eigen. */
    val baseUrl: String?,
    /** Eigen, optional. */
    val authHeader: String?,
)

/**
 * Bekannt: `/provider add <catalogId> --auth api-key|oauth --name <name> [--key <handle>]`
 * Eigen:   `/provider add-custom <name> --api <api> --base-url <url> (--key <handle> | --no-auth) [--auth-header <h>]`
 * null bei ungueltigem Token, fehlendem Pflichtfeld oder Zeile > 512 Zeichen.
 */
internal fun providerAddLine(request: ProviderAddRequest, handle: String?): String? {
    if (!ProviderNamePattern.matches(request.name)) return null
    if (handle != null && !isToken(handle)) return null
    return if (request.known) knownProviderAddLine(request, handle) else customProviderAddLine(request, handle)
}

private fun knownProviderAddLine(request: ProviderAddRequest, handle: String?): String? {
    val id = request.catalogId ?: return null
    if (!isToken(id)) return null
    val auth = when (request.auth) {
        ManageKnownAuth.API_KEY -> "api-key"
        ManageKnownAuth.OAUTH -> "oauth"
        else -> return null
    }
    val parts = mutableListOf("/provider", "add", id, "--auth", auth, "--name", request.name)
    if (handle != null) {
        parts.add("--key")
        parts.add(handle)
    }
    return lineOrNull(parts)
}

private fun customProviderAddLine(request: ProviderAddRequest, handle: String?): String? {
    val api = request.api ?: return null
    if (api !in CUSTOM_APIS) return null
    val url = request.baseUrl ?: return null
    if (customBaseUrlProblem(url) != null) return null
    val header = request.authHeader
    if (header != null && header !in AUTH_HEADERS) return null
    val parts = mutableListOf("/provider", "add-custom", request.name, "--api", api, "--base-url", url)
    when (request.auth) {
        ManageKnownAuth.API_KEY -> {
            if (handle == null) return null
            parts.add("--key")
            parts.add(handle)
        }
        ManageKnownAuth.NONE -> parts.add("--no-auth")
        else -> return null
    }
    if (header != null) {
        parts.add("--auth-header")
        parts.add(header)
    }
    return lineOrNull(parts)
}

/**
 * Lokale Vorpruefung einer eigenen Basis-URL (Server prueft erneut). null = ok, sonst Text-Ressource des Grunds.
 */
@StringRes
internal fun customBaseUrlProblem(url: String): Int? {
    val scheme = "https://"
    if (!url.startsWith(scheme, ignoreCase = true)) return R.string.models_screen_url_https
    val rest = url.substring(scheme.length)
    val authority = rest.substringBefore('/')
    if (authority.contains('@')) return R.string.models_screen_url_credentials
    if (url.contains('?') || url.contains('#')) return R.string.models_screen_url_query
    if (url.any { it.isWhitespace() || Character.isISOControl(it) || it == '<' || it == '>' }) return R.string.models_screen_url_characters
    if (authority.startsWith("[")) return R.string.models_screen_url_local
    val host = authority.substringBefore(':')
    if (host.isEmpty()) return R.string.models_screen_url_host
    if (host.trimEnd('.').equals("localhost", ignoreCase = true) || Ipv4Pattern.matches(host)) {
        return R.string.models_screen_url_local
    }
    return null
}

@StringRes
internal fun providerNameProblem(name: String): Int? =
    if (ProviderNamePattern.matches(name)) null else R.string.models_screen_provider_name_rule

@StringRes
internal fun secretNameProblem(name: String): Int? =
    if (SecretNamePattern.matches(name)) null else R.string.models_screen_secret_name_rule

/** Anmeldeart als Text-Ressource; [name] ist nur der Name der Quelle, nie ein Wert. */
internal data class AuthLabel(@StringRes val res: Int, val name: String?, val missing: Boolean)

internal fun authLabel(kind: ManageAuthKind, name: String?, hasSecret: Boolean): AuthLabel {
    val res = when (kind) {
        ManageAuthKind.NONE -> R.string.models_screen_auth_none
        ManageAuthKind.ENV -> R.string.models_screen_auth_env
        ManageAuthKind.KEYRING -> R.string.models_screen_auth_keyring
        ManageAuthKind.SECRETS -> R.string.models_screen_auth_secrets
        ManageAuthKind.FILE, ManageAuthKind.FILE_JSON -> R.string.models_screen_auth_file
        ManageAuthKind.INLINE_KEY -> R.string.models_screen_auth_inline
        ManageAuthKind.UNKNOWN -> R.string.models_screen_auth_unknown
    }
    val named = kind == ManageAuthKind.ENV || kind == ManageAuthKind.KEYRING || kind == ManageAuthKind.SECRETS
    return AuthLabel(res, name.takeIf { named }, missing = !hasSecret && kind != ManageAuthKind.NONE)
}

@Composable
private fun AuthLabel.text(): String {
    val base = stringResource(res, name.orEmpty()).trim()
    return if (missing) stringResource(R.string.models_screen_auth_missing, base) else base
}

/** Grund, warum Schreib-Bedienelemente aus sind; null = erlaubt. */
@StringRes
internal fun manageWriteBlock(support: ManageSupport?): Int? = when {
    support == null || !support.manage -> R.string.models_screen_no_manage
    !support.control -> R.string.models_screen_block_control
    !support.stepup -> R.string.models_screen_block_stepup
    else -> null
}

internal data class CloudModelSource(
    val profile: ServerProfile,
    val visit: SessionProfileVisit,
    val generation: Long,
    val deviceNodeId: String,
)

internal fun cloudModelSource(state: WorkspaceState): CloudModelSource? {
    if (state.local || !state.canSetUp || state.forgetting || !state.online) return null
    return CloudModelSource(
        state.profile ?: return null, state.profileVisit() ?: return null,
        state.generation ?: return null, state.deviceNodeId ?: return null,
    )
}

internal fun WorkspaceState.currentCloudCatalog(source: CloudModelSource, catalog: CloudCatalog): Boolean =
    cloudModelSource(this) == source && manage.catalogSource == source &&
        manage.catalog === catalog && manage.catalogError == null

/** Generic step-up and the dedicated, owner-only UIA grant are independent. */
@StringRes
internal fun uiaModelWriteBlock(support: ManageSupport?, hasAccess: Boolean): Int? = when {
    support == null || !support.manage || !support.observe -> R.string.models_screen_no_manage
    !support.control && !support.approve -> R.string.models_screen_uia_no_control_approve
    !support.control -> R.string.models_screen_uia_no_control
    !support.approve -> R.string.models_screen_uia_no_approve
    !hasAccess -> R.string.models_screen_uia_no_grant
    else -> null
}

private val UiaProvider = Regex("[A-Za-z0-9._-]{1,256}")
private val UiaModel = Regex("[A-Za-z0-9._:/-]{1,256}")

internal fun uiaModelLine(catalog: CloudCatalog, provider: String?, model: String?): String? {
    if (provider == null || model == null || !UiaProvider.matches(provider) || !UiaModel.matches(model) ||
        provider == "." || provider == ".." || model.split('/').any { it.isEmpty() || it == "." || it == ".." } ||
        catalog.roles.none { it.role == "uia" } || catalog.providers.none { it.enabled && it.name == provider } ||
        selectableModels(catalog.models, provider).none { it.id == model }
    ) return null
    return modelsSetLine("uia", provider, model, null)
}

internal val ManageCard.savedUiaModel: Boolean
    get() = line.startsWith("/models set uia ") && uiaModelSaved(result)

internal fun uiaModelSaved(result: ManageRunResult): Boolean =
    result.ok && result.stepup == null && result.effect == ManageEffect.NEXT_SESSION

internal fun roleChangeApplied(result: ManageRunResult?): Boolean =
    result != null && result.ok && result.stepup == null &&
        result.effect in setOf(ManageEffect.APPLIED, ManageEffect.STAGED, ManageEffect.NEXT_SESSION)

/** Waehlbare Modelle eines Providers: `retired` ausgeblendet. */
internal fun selectableModels(models: List<CloudModel>, provider: String?): List<CloudModel> =
    if (provider == null) emptyList() else models.filter { it.provider == provider && it.lifecycle != "retired" }

@Composable
internal fun roleSummary(role: CloudRole): String {
    val target = if (role.provider != null && role.model != null) {
        "${role.provider}/${role.model}"
    } else {
        stringResource(R.string.models_screen_default)
    }
    return if (role.effort != null) "$target · ${role.effort}" else target
}

// ---------------------------------------------------------------------------
// Bildschirm
// ---------------------------------------------------------------------------

private sealed interface CloudView {
    data object Overview : CloudView
    data class Role(val role: String) : CloudView
    data object AddProvider : CloudView
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun CloudModelsScreen(
    state: WorkspaceState,
    connection: HarwConnection,
    sessionId: String?,
    onBack: () -> Unit,
    tabs: @Composable () -> Unit = {},
) {
    val manage = state.manage
    val source = cloudModelSource(state)
    LaunchedEffect(source, sessionId) {
        if (source != null) {
            connection.refreshManageSupport()
            connection.refreshCatalog(sessionId)
        }
    }
    val catalog = manage.catalog?.takeIf { source != null && manage.catalogSource == source }
    var view by remember(source, sessionId, catalog == null) { mutableStateOf<CloudView>(CloudView.Overview) }
    LaunchedEffect(manage.card) {
        if ((view as? CloudView.Role)?.role == "uia" && manage.card?.savedUiaModel == true) {
            view = CloudView.Overview
        }
    }
    val running = manage.running != null
    val busy = when {
        manage.catalogError != null -> R.string.models_screen_busy_reload
        manage.stepUp != null -> R.string.models_screen_busy_confirm
        else -> null
    }
    val uiaBlock = busy ?: uiaModelWriteBlock(manage.support, manage.uiaModelAccess != null)
    val block = busy ?: manageWriteBlock(manage.support)?.let {
        if (uiaBlock == null) R.string.models_screen_only_uia else it
    }
    val blockText = block?.let { stringResource(it) }
    val uiaBlockText = uiaBlock?.let { stringResource(it) }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(
            title = stringResource(R.string.models_screen_title_providers),
            onBack = { if (view == CloudView.Overview) onBack() else view = CloudView.Overview },
        ) {}
        tabs()
        if (source == null) {
            StatusMessage(stringResource(R.string.models_screen_need_connection), Modifier.padding(horizontal = pageInset, vertical = 12.dp))
            return@Column
        }
        val support = manage.support
        if (support != null && !support.manage) {
            StatusMessage(stringResource(R.string.models_screen_no_manage), Modifier.padding(horizontal = pageInset, vertical = 12.dp))
            return@Column
        }
        manage.card?.let { card ->
            CommandResultCard(
                card = card,
                onClose = connection::clearCommandCard,
                modifier = Modifier.padding(horizontal = pageInset, vertical = 6.dp),
            )
        }
        (manage.catalogError ?: manage.modelError)?.let {
            StatusMessage(it, Modifier.padding(horizontal = pageInset, vertical = 4.dp), error = true)
            TextButton(onClick = { connection.refreshCatalog(sessionId) }, enabled = !running) { Text(stringResource(R.string.models_screen_reload_catalog)) }
        }
        if (catalog == null) {
            if (manage.catalogError == null) StatusMessage(stringResource(R.string.models_screen_loading_models), Modifier.padding(horizontal = pageInset, vertical = 12.dp))
            return@Column
        }
        when (val current = view) {
            is CloudView.Role -> {
                val role = catalog.roles.firstOrNull { it.role == current.role }
                if (role == null) {
                    view = CloudView.Overview
                } else {
                    RoleEditor(
                        role = role,
                        catalog = catalog,
                        running = running,
                        block = if (role.role == "uia") uiaBlockText else blockText,
                        onSave = { provider, model, effort ->
                            if (role.role == "uia") {
                                connection.reviewUiaModel(source, catalog, provider, model)
                            } else if (connection.state.value.currentCloudCatalog(source, catalog)) {
                                val line = modelsSetLine(role.role, provider, model, effort)
                                if (line != null) connection.runCommand(null, line) {
                                    if (roleChangeApplied(it)) view = CloudView.Overview
                                }
                            }
                        },
                        onReset = {
                            if (role.role != "uia" && connection.state.value.currentCloudCatalog(source, catalog)) {
                                val line = modelsResetLine(role.role)
                                if (line != null) connection.runCommand(null, line) {
                                    if (roleChangeApplied(it)) view = CloudView.Overview
                                }
                            }
                        },
                        onClose = { view = CloudView.Overview },
                    )
                }
            }
            CloudView.AddProvider -> ProviderAddForm(
                state = state,
                connection = connection,
                running = running,
                block = blockText,
                onClose = { view = CloudView.Overview },
            )
            CloudView.Overview -> Column(
                Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (blockText != null) StatusMessage(blockText)
                SectionTitle(stringResource(R.string.models_screen_roles))
                if (catalog.roles.isEmpty()) StatusMessage(stringResource(R.string.models_screen_no_roles))
                catalog.roles.forEach { role ->
                    RoleRow(role, onClick = { view = CloudView.Role(role.role) })
                }
                SectionTitle(stringResource(R.string.models_screen_provider))
                if (catalog.providers.isEmpty()) StatusMessage(stringResource(R.string.models_screen_no_providers))
                catalog.providers.forEach { provider ->
                    ProviderCard(
                        provider = provider,
                        writeBlock = blockText,
                        running = running,
                        onToggle = { enable ->
                            providerToggleLine(provider.name, enable)?.let { connection.runCommand(null, it) }
                        },
                        onScan = { modelsScanLine(provider.name)?.let { connection.runCommand(null, it) } },
                        onRemove = { providerRemoveLine(provider.name)?.let { connection.runCommand(null, it) } },
                    )
                }
                Button(enabled = block == null && !running, onClick = { view = CloudView.AddProvider }) {
                    Text(stringResource(R.string.models_screen_add_provider))
                }
                if (sessionId != null) {
                    SectionTitle(stringResource(R.string.models_screen_live_model))
                    val live = if (manage.catalogSessionId == sessionId && catalog.liveProvider != null && catalog.liveModel != null) {
                        "${catalog.liveProvider}/${catalog.liveModel}"
                    } else {
                        stringResource(R.string.models_screen_unknown)
                    }
                    Text(live, style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
                }
                if (catalog.note.isNotBlank() || uiaBlock == null) {
                    Text(
                        if (uiaBlock == null) stringResource(R.string.models_screen_uia_scope) else catalog.note,
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
}

@Composable
private fun SectionTitle(text: String) {
    Text(text, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
}

@Composable
private fun RoleRow(role: CloudRole, onClick: () -> Unit) {
    Surface(
        Modifier.fillMaxWidth().clickable(onClick = onClick),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(role.label, style = MaterialTheme.typography.titleSmall)
            Text(roleSummary(role), style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
            if (role.source.isNotBlank()) {
                Text(
                    role.source,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
private fun ProviderCard(
    provider: CloudProvider,
    writeBlock: String?,
    running: Boolean,
    onToggle: (Boolean) -> Unit,
    onScan: () -> Unit,
    onRemove: () -> Unit,
) {
    var menu by remember { mutableStateOf(false) }
    var confirmRemove by remember { mutableStateOf(false) }
    val canWrite = writeBlock == null && !running
    Surface(
        Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(3.dp)) {
            Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    Text(provider.name, style = MaterialTheme.typography.titleSmall)
                    Text(provider.api, style = MaterialTheme.typography.labelMedium)
                }
                Switch(checked = provider.enabled, enabled = canWrite, onCheckedChange = onToggle)
                androidx.compose.foundation.layout.Box {
                    TextButton(onClick = { menu = true }) { Text(stringResource(R.string.models_screen_more_menu)) }
                    DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                        DropdownMenuItem(
                            text = { Text(stringResource(R.string.models_screen_load_models)) },
                            enabled = canWrite,
                            onClick = {
                                menu = false
                                onScan()
                            },
                        )
                        DropdownMenuItem(
                            text = { Text(stringResource(R.string.models_screen_remove)) },
                            enabled = canWrite,
                            onClick = {
                                menu = false
                                confirmRemove = true
                            },
                        )
                    }
                }
            }
            SelectionContainer {
                Text(provider.baseUrl, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
            }
            Text(
                stringResource(R.string.models_screen_auth_line, authLabel(provider.authKind, provider.authName, provider.hasSecret).text()),
                style = MaterialTheme.typography.bodySmall,
            )
            Text(stringResource(R.string.models_screen_model_count, provider.models.size), style = MaterialTheme.typography.bodySmall)
            if (writeBlock != null) {
                Text(writeBlock, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
    if (confirmRemove) {
        AlertDialog(
            onDismissRequest = { confirmRemove = false },
            title = { Text(stringResource(R.string.models_screen_remove_title)) },
            text = { Text(stringResource(R.string.models_screen_remove_text, provider.name)) },
            confirmButton = {
                TextButton(onClick = {
                    confirmRemove = false
                    onRemove()
                }) { Text(stringResource(R.string.models_screen_remove)) }
            },
            dismissButton = { TextButton(onClick = { confirmRemove = false }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun RoleEditor(
    role: CloudRole,
    catalog: CloudCatalog,
    running: Boolean,
    block: String?,
    onSave: (provider: String, model: String, effort: String?) -> Unit,
    onReset: () -> Unit,
    onClose: () -> Unit,
) {
    val uia = role.role == "uia"
    var provider by remember(role, catalog) { mutableStateOf(role.provider) }
    var model by remember(role, catalog) { mutableStateOf(role.model) }
    var effort by remember(role, catalog) { mutableStateOf(role.effort) }
    val providers = catalog.providers.filter { it.enabled }
    val models = selectableModels(catalog.models, provider)
    val chosen = models.firstOrNull { it.id == model }
    val valid = if (uia) uiaModelLine(catalog, provider, model) != null
        else providers.any { it.name == provider } && chosen != null
    val canSave = block == null && !running && valid
    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text(role.label, style = MaterialTheme.typography.titleMedium)
        Text(stringResource(R.string.models_screen_current, roleSummary(role)), style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
        if (block != null) StatusMessage(block)
        Text(stringResource(R.string.models_screen_provider), style = MaterialTheme.typography.labelMedium)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            providers.forEach { entry ->
                FilterChip(
                    selected = provider == entry.name,
                    enabled = !uia || !running,
                    onClick = {
                        if (provider != entry.name) {
                            provider = entry.name
                            model = null
                        }
                    },
                    label = { Text(entry.name) },
                )
            }
        }
        if (providers.isEmpty()) Text(stringResource(R.string.models_screen_no_active_provider), style = MaterialTheme.typography.bodySmall)
        if (provider != null) {
            Text(stringResource(R.string.models_screen_model), style = MaterialTheme.typography.labelMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                models.forEach { entry ->
                    FilterChip(
                        selected = model == entry.id,
                        enabled = !uia || !running,
                        onClick = { model = entry.id },
                        label = { Text(entry.name ?: entry.id) },
                    )
                }
            }
            if (models.isEmpty()) Text(stringResource(R.string.models_screen_no_models_catalog), style = MaterialTheme.typography.bodySmall)
            if (chosen != null && chosen.lifecycle != "active") {
                Text(
                    if (chosen.lifecycle == "unknown") {
                        stringResource(R.string.models_screen_lifecycle_unknown)
                    } else {
                        stringResource(R.string.models_screen_lifecycle_note, chosen.lifecycle.replace('_', ' '))
                    },
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.error,
                )
            }
        }
        if (uia) {
            Text(stringResource(R.string.models_screen_uia_profile_note))
            Text(stringResource(R.string.models_screen_uia_scope))
            if (chosen != null) {
                Text("${chosen.provider}/${chosen.id}", fontFamily = FontFamily.Monospace)
                if (!valid) StatusMessage(stringResource(R.string.models_screen_unavailable), error = true)
            }
        } else if (role.role in ROLES_WITH_EFFORT) {
            Text(stringResource(R.string.models_screen_effort), style = MaterialTheme.typography.labelMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                FilterChip(selected = effort == null, onClick = { effort = null }, label = { Text("—") })
                EFFORT_LEVELS.forEach { level ->
                    FilterChip(selected = effort == level, onClick = { effort = level }, label = { Text(level) })
                }
            }
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(
                enabled = canSave,
                onClick = {
                    val p = provider
                    val m = model
                    if (p != null && m != null) onSave(p, m, effort?.takeIf { !uia && role.role in ROLES_WITH_EFFORT })
                },
            ) { Text(if (uia) stringResource(R.string.models_screen_review_change) else stringResource(R.string.common_save)) }
            if (!uia) OutlinedButton(enabled = block == null && !running, onClick = onReset) { Text(stringResource(R.string.models_screen_reset)) }
            TextButton(onClick = onClose) { Text(stringResource(R.string.common_back)) }
        }
        if (!uia) Text(
            catalog.note.ifBlank { stringResource(R.string.models_screen_next_session) },
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

// ---------------------------------------------------------------------------
// Provider anlegen
// ---------------------------------------------------------------------------

@Composable
private fun knownAuthLabel(auth: ManageKnownAuth): String = when (auth) {
    ManageKnownAuth.API_KEY -> stringResource(R.string.models_screen_api_key)
    ManageKnownAuth.OAUTH -> stringResource(R.string.models_screen_oauth)
    ManageKnownAuth.NONE -> stringResource(R.string.models_screen_auth_none)
}

@Composable
private fun headerLabel(header: String?): String = header ?: stringResource(R.string.models_screen_default)

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun ProviderAddForm(
    state: WorkspaceState,
    connection: HarwConnection,
    running: Boolean,
    block: String?,
    onClose: () -> Unit,
) {
    val manage = state.manage
    var tab by rememberSaveable { mutableStateOf(0) }
    LaunchedEffect(state.online, state.generation) { connection.refreshKnownProviders() }
    Column(Modifier.fillMaxSize()) {
        TabRow(selectedTabIndex = tab) {
            Tab(selected = tab == 0, onClick = { tab = 0 }, text = { Text(stringResource(R.string.models_screen_tab_known)) })
            Tab(selected = tab == 1, onClick = { tab = 1 }, text = { Text(stringResource(R.string.models_screen_tab_custom)) })
        }
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            if (block != null) StatusMessage(block)
            if (tab == 0) {
                KnownProviderForm(manage.known, manage.knownError, running, block, connection, onClose)
            } else {
                CustomProviderForm(running, block, connection, onClose)
            }
            TextButton(onClick = onClose) { Text(stringResource(R.string.common_back)) }
        }
    }
}

@Composable
private fun SecretField(label: String, value: String, onChange: (String) -> Unit) {
    OutlinedTextField(
        value = value,
        onValueChange = { onChange(it.replace("\n", "").replace("\r", "")) },
        label = { Text(label) },
        singleLine = true,
        visualTransformation = PasswordVisualTransformation(),
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, autoCorrectEnabled = false),
        modifier = Modifier.fillMaxWidth(),
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun KnownProviderForm(
    known: List<ManageKnownProvider>,
    knownError: String?,
    running: Boolean,
    block: String?,
    connection: HarwConnection,
    onClose: () -> Unit,
) {
    var selectedId by rememberSaveable { mutableStateOf<String?>(null) }
    var authName by rememberSaveable { mutableStateOf<String?>(null) }
    var name by rememberSaveable { mutableStateOf("") }
    var keyName by rememberSaveable { mutableStateOf("") }
    var secret by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    DisposableEffect(Unit) { onDispose { secret = "" } }

    knownError?.let { StatusMessage(it, error = true) }
    if (known.isEmpty() && knownError == null) StatusMessage(stringResource(R.string.models_screen_loading_known))
    val entry = known.firstOrNull { it.id == selectedId }
    val auth = entry?.authKinds?.firstOrNull { it.name == authName } ?: entry?.authKinds?.firstOrNull { it != ManageKnownAuth.NONE }
    if (entry == null) {
        known.forEach { item ->
            Surface(
                Modifier.fillMaxWidth().clickable {
                    selectedId = item.id
                    val first = item.authKinds.firstOrNull { it != ManageKnownAuth.NONE }
                    authName = first?.name
                    name = if (first == ManageKnownAuth.OAUTH) item.defaultNameOauth ?: item.defaultNameApiKey else item.defaultNameApiKey
                    keyName = name
                    secret = ""
                    error = null
                },
                shape = RoundedCornerShape(12.dp),
                color = MaterialTheme.colorScheme.surfaceContainer,
            ) {
                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(item.displayName, style = MaterialTheme.typography.titleSmall)
                    Text(item.baseUrl, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                    Text(stringResource(R.string.models_screen_model_count, item.models.size), style = MaterialTheme.typography.labelMedium)
                }
            }
        }
        return
    }
    if (auth == null) {
        StatusMessage(stringResource(R.string.models_screen_no_auth_kind))
        OutlinedButton(onClick = { selectedId = null }) { Text(stringResource(R.string.models_screen_choose_other)) }
        return
    }
    val needsKey = auth == ManageKnownAuth.API_KEY || (auth == ManageKnownAuth.OAUTH && entry.oauthTokenPrefix != null)
    val prefix = if (auth == ManageKnownAuth.OAUTH) entry.oauthTokenPrefix else null
    val defaultName = if (auth == ManageKnownAuth.OAUTH) entry.defaultNameOauth else entry.defaultNameApiKey
    val taken = if (auth == ManageKnownAuth.OAUTH) entry.oauthTaken else entry.apiKeyTaken
    val nameTaken = taken && name == defaultName

    Text(entry.displayName, style = MaterialTheme.typography.titleMedium)
    SelectionContainer {
        Text(entry.baseUrl, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
    }
    Text(stringResource(R.string.models_screen_sign_in), style = MaterialTheme.typography.labelMedium)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        entry.authKinds.filter { it != ManageKnownAuth.NONE }.forEach { kind ->
            FilterChip(
                selected = auth == kind,
                onClick = {
                    authName = kind.name
                    name = (if (kind == ManageKnownAuth.OAUTH) entry.defaultNameOauth else entry.defaultNameApiKey)
                        ?: entry.defaultNameApiKey
                    keyName = name
                    secret = ""
                },
                label = { Text(knownAuthLabel(kind)) },
            )
        }
    }
    OutlinedTextField(
        value = name,
        onValueChange = { name = it.replace("\n", "") },
        label = { Text(stringResource(R.string.models_screen_name)) },
        singleLine = true,
        isError = name.isNotEmpty() && providerNameProblem(name) != null,
        supportingText = {
            Text(
                providerNameProblem(name)?.takeIf { name.isNotEmpty() }?.let { stringResource(it) }
                    ?: if (nameTaken) stringResource(R.string.models_screen_name_taken) else "",
            )
        },
        modifier = Modifier.fillMaxWidth(),
    )
    if (needsKey) {
        val secretLabel = if (prefix != null) {
            stringResource(R.string.models_screen_setup_token, prefix)
        } else {
            stringResource(R.string.models_screen_api_key)
        }
        SecretField(secretLabel, secret) { secret = it }
        OutlinedTextField(
            value = keyName,
            onValueChange = { keyName = it.replace("\n", "") },
            label = { Text(stringResource(R.string.models_screen_key_name)) },
            singleLine = true,
            isError = keyName.isNotEmpty() && secretNameProblem(keyName) != null,
            supportingText = {
                Text(secretNameProblem(keyName)?.takeIf { keyName.isNotEmpty() }?.let { stringResource(it) } ?: "")
            },
            modifier = Modifier.fillMaxWidth(),
        )
        Text(
            stringResource(R.string.models_screen_key_privacy),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    } else {
        Text(stringResource(R.string.models_screen_linked_account), style = MaterialTheme.typography.bodySmall)
    }
    val prefixOk = prefix == null || secret.startsWith(prefix)
    if (needsKey && prefix != null && secret.isNotEmpty() && !prefixOk) {
        Text(
            stringResource(R.string.models_screen_token_prefix, prefix),
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.error,
        )
    }
    val request = ProviderAddRequest(
        known = true, catalogId = entry.id, auth = auth, name = name, keyName = keyName,
        api = null, baseUrl = null, authHeader = null,
    )
    val valid = providerNameProblem(name) == null && !nameTaken &&
        (!needsKey || (secret.isNotEmpty() && prefixOk && secretNameProblem(keyName) == null)) &&
        providerAddLine(request, if (needsKey) "0" else null) != null
    error?.let { StatusMessage(it, error = true) }
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Button(
            enabled = valid && block == null && !running,
            onClick = {
                val value = secret
                error = null
                connection.addProvider(request, value.takeIf { needsKey }) { problem ->
                    secret = ""
                    if (problem == null) onClose() else error = problem
                }
                secret = ""
            },
        ) { Text(stringResource(R.string.models_screen_create)) }
        OutlinedButton(onClick = { selectedId = null; secret = "" }) { Text(stringResource(R.string.models_screen_choose_other)) }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun CustomProviderForm(
    running: Boolean,
    block: String?,
    connection: HarwConnection,
    onClose: () -> Unit,
) {
    var name by rememberSaveable { mutableStateOf("") }
    var api by rememberSaveable { mutableStateOf(CUSTOM_APIS.first()) }
    var baseUrl by rememberSaveable { mutableStateOf("https://") }
    var withKey by rememberSaveable { mutableStateOf(true) }
    var header by rememberSaveable { mutableStateOf<String?>(null) }
    var keyName by rememberSaveable { mutableStateOf("") }
    var secret by remember { mutableStateOf("") }
    var confirm by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    DisposableEffect(Unit) { onDispose { secret = "" } }

    OutlinedTextField(
        value = name,
        onValueChange = {
            val same = keyName == name
            name = it.replace("\n", "")
            if (same) keyName = name
        },
        label = { Text(stringResource(R.string.models_screen_name)) },
        singleLine = true,
        isError = name.isNotEmpty() && providerNameProblem(name) != null,
        supportingText = {
            Text(providerNameProblem(name)?.takeIf { name.isNotEmpty() }?.let { stringResource(it) } ?: "")
        },
        modifier = Modifier.fillMaxWidth(),
    )
    Text(stringResource(R.string.models_screen_api), style = MaterialTheme.typography.labelMedium)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        CUSTOM_APIS.forEach { option ->
            FilterChip(selected = api == option, onClick = { api = option }, label = { Text(option) })
        }
    }
    val urlProblem = customBaseUrlProblem(baseUrl)
    OutlinedTextField(
        value = baseUrl,
        onValueChange = { baseUrl = it.replace("\n", "").trim() },
        label = { Text(stringResource(R.string.models_screen_base_url)) },
        singleLine = true,
        isError = baseUrl.length > 8 && urlProblem != null,
        supportingText = {
            Text(urlProblem?.takeIf { baseUrl.length > 8 }?.let { stringResource(it) } ?: stringResource(R.string.models_screen_url_hint))
        },
        modifier = Modifier.fillMaxWidth(),
    )
    Text(stringResource(R.string.models_screen_sign_in), style = MaterialTheme.typography.labelMedium)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        FilterChip(selected = withKey, onClick = { withKey = true }, label = { Text(stringResource(R.string.models_screen_api_key)) })
        FilterChip(selected = !withKey, onClick = { withKey = false; secret = "" }, label = { Text(stringResource(R.string.models_screen_auth_none)) })
    }
    Text(stringResource(R.string.models_screen_header), style = MaterialTheme.typography.labelMedium)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        FilterChip(selected = header == null, onClick = { header = null }, label = { Text(headerLabel(null)) })
        AUTH_HEADERS.forEach { option ->
            FilterChip(selected = header == option, onClick = { header = option }, label = { Text(option) })
        }
    }
    if (withKey) {
        SecretField(stringResource(R.string.models_screen_api_key), secret) { secret = it }
        OutlinedTextField(
            value = keyName,
            onValueChange = { keyName = it.replace("\n", "") },
            label = { Text(stringResource(R.string.models_screen_key_name)) },
            singleLine = true,
            isError = keyName.isNotEmpty() && secretNameProblem(keyName) != null,
            supportingText = {
                Text(secretNameProblem(keyName)?.takeIf { keyName.isNotEmpty() }?.let { stringResource(it) } ?: "")
            },
            modifier = Modifier.fillMaxWidth(),
        )
    }
    val request = ProviderAddRequest(
        known = false, catalogId = null,
        auth = if (withKey) ManageKnownAuth.API_KEY else ManageKnownAuth.NONE,
        name = name, keyName = keyName, api = api, baseUrl = baseUrl, authHeader = header,
    )
    val valid = providerAddLine(request, if (withKey) "0" else null) != null &&
        (!withKey || (secret.isNotEmpty() && secretNameProblem(keyName) == null))
    error?.let { StatusMessage(it, error = true) }
    Button(enabled = valid && block == null && !running, onClick = { confirm = true }) { Text(stringResource(R.string.models_screen_create)) }

    if (confirm) {
        AlertDialog(
            onDismissRequest = { confirm = false },
            title = { Text(stringResource(R.string.models_screen_custom_title)) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(stringResource(R.string.models_screen_custom_sends))
                    SelectionContainer {
                        Text(baseUrl, style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
                    }
                    if (withKey) {
                        Text(stringResource(R.string.models_screen_key_name_label))
                        SelectionContainer {
                            Text(keyName, style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
                        }
                    } else {
                        Text(stringResource(R.string.models_screen_no_sign_in))
                    }
                }
            },
            confirmButton = {
                TextButton(onClick = {
                    confirm = false
                    error = null
                    val value = secret
                    connection.addProvider(request, value.takeIf { withKey }) { problem ->
                        secret = ""
                        if (problem == null) onClose() else error = problem
                    }
                    secret = ""
                }) { Text(stringResource(R.string.models_screen_continue)) }
            },
            dismissButton = { TextButton(onClick = { confirm = false }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}
