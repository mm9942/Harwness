package dev.harw.mobile

import android.content.Context
import androidx.annotation.StringRes
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import java.net.URI
import java.util.Locale
import uniffi.harw_mobile_ffi.ProviderKind

private const val BEDROCK_CHAT = "bedrock-chat"
private const val OPENAI_COMPATIBLE_PATH = "/openai/v1"
private const val VERTEX_OPENAI = "vertex-openai"
private const val CUSTOM_PREFIX = "custom-"

/**
 * Anbieter-Vorlagen der alten Kit-App (ProviderCatalog, 24 Zeilen), als Daten portiert.
 * Der Kern kennt nur fuenf Familien ([ProviderKind]); [kind] bildet das Protokoll darauf ab.
 */
internal data class ProviderPreset(
    val id: String,
    val label: String,
    val api: String,
    val endpoint: String,
    val model: String,
    @StringRes val modelHint: Int,
    @StringRes val endpointHint: Int,
    @StringRes val description: Int,
    val available: Boolean,
    /** `0`, wenn die Vorlage verfuegbar ist. */
    @StringRes val unavailableReason: Int,
    @StringRes val credentialLabel: Int,
    /** Uebersetzbarer Anzeigename; `0`, wenn [label] ein Markenname ist. */
    @StringRes val labelRes: Int = 0,
) {
    fun displayLabel(context: Context): String = if (labelRes != 0) context.getString(labelRes) else label

    /** Familie im Kern; `null`, wenn der Kern das Protokoll (noch) nicht spricht. */
    val kind: ProviderKind?
        get() = when (api) {
            "anthropic-messages" -> ProviderKind.ANTHROPIC
            "openai-responses" -> ProviderKind.OPEN_AI
            // Azure-v1-Endpunkte (/openai/v1) nehmen den Ressourcenschluessel auch als Bearer-Token an.
            "openai-chat", BEDROCK_CHAT, VERTEX_OPENAI, "azure-openai-chat", "azure-foundry-chat" -> ProviderKind.OPEN_AI_COMPATIBLE
            else -> null
        }

    /** Ob die Vorlage in dieser App nicht speicherbar ist. */
    val blocked: Boolean get() = !available || kind == null

    /** Warum die Vorlage in dieser App nicht speicherbar ist, sonst `null`. */
    fun blocker(context: Context): String? = when {
        !available -> context.getString(unavailableReason)
        kind == null -> context.getString(R.string.provider_screen_unsupported_protocol, api)
        else -> null
    }

    val group: ProviderGroup
        get() = when {
            id in GATEWAY_IDS -> ProviderGroup.Gateways
            id.startsWith(CUSTOM_PREFIX) -> ProviderGroup.Custom
            id.startsWith("azure-") || id.startsWith("bedrock-") || id.startsWith("vertex-") -> ProviderGroup.Cloud
            else -> ProviderGroup.Direct
        }
}

private val GATEWAY_IDS = setOf("openrouter", "vercel-ai-gateway", "huggingface")

internal enum class ProviderGroup(@StringRes val label: Int) {
    All(R.string.provider_screen_group_all),
    Gateways(R.string.provider_screen_group_gateways),
    Cloud(R.string.provider_screen_group_cloud),
    Direct(R.string.provider_screen_group_direct),
    Custom(R.string.provider_screen_group_custom),
}

internal val PROVIDER_GROUPS = ProviderGroup.entries

internal val PROVIDER_PRESETS: List<ProviderPreset> = listOf(
    ProviderPreset("openai", "OpenAI", "openai-responses", "https://api.openai.com/v1", "gpt-4.1-mini",
        R.string.provider_screen_preset_openai_model_hint,
        R.string.provider_screen_preset_openai_endpoint_hint,
        R.string.provider_screen_preset_openai_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("anthropic", "Anthropic", "anthropic-messages", "https://api.anthropic.com/v1", "claude-sonnet-4-5",
        R.string.provider_screen_preset_anthropic_model_hint,
        R.string.provider_screen_preset_anthropic_endpoint_hint,
        R.string.provider_screen_preset_anthropic_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("google-gemini", "Google Gemini", "openai-chat", "https://generativelanguage.googleapis.com/v1beta/openai", "gemini-2.5-flash",
        R.string.provider_screen_preset_google_gemini_model_hint,
        R.string.provider_screen_preset_google_gemini_endpoint_hint,
        R.string.provider_screen_preset_google_gemini_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("xai", "xAI", "openai-chat", "https://api.x.ai/v1", "grok-3-mini",
        R.string.provider_screen_hint_publisher_model_id,
        R.string.provider_screen_preset_xai_endpoint_hint,
        R.string.provider_screen_preset_xai_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("deepseek", "DeepSeek", "openai-chat", "https://api.deepseek.com/v1", "deepseek-chat",
        R.string.provider_screen_hint_publisher_model_id,
        R.string.provider_screen_preset_deepseek_endpoint_hint,
        R.string.provider_screen_preset_deepseek_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("mistral", "Mistral", "openai-chat", "https://api.mistral.ai/v1", "mistral-small-latest",
        R.string.provider_screen_hint_publisher_model_id,
        R.string.provider_screen_preset_mistral_endpoint_hint,
        R.string.provider_screen_preset_mistral_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("groq", "Groq", "openai-chat", "https://api.groq.com/openai/v1", "llama-3.3-70b-versatile",
        R.string.provider_screen_preset_groq_model_hint,
        R.string.provider_screen_preset_groq_endpoint_hint,
        R.string.provider_screen_preset_groq_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("together", "Together AI", "openai-chat", "https://api.together.xyz/v1", "meta-llama/Meta-Llama-3.1-8B-Instruct-Turbo",
        R.string.provider_screen_preset_together_model_hint,
        R.string.provider_screen_preset_together_endpoint_hint,
        R.string.provider_screen_preset_together_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("fireworks", "Fireworks AI", "openai-chat", "https://api.fireworks.ai/inference/v1", "accounts/fireworks/models/llama-v3p1-8b-instruct",
        R.string.provider_screen_preset_fireworks_model_hint,
        R.string.provider_screen_preset_fireworks_endpoint_hint,
        R.string.provider_screen_preset_fireworks_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("openrouter", "OpenRouter", "openai-chat", "https://openrouter.ai/api/v1", "openai/gpt-4.1-mini",
        R.string.provider_screen_preset_openrouter_model_hint,
        R.string.provider_screen_preset_openrouter_endpoint_hint,
        R.string.provider_screen_preset_openrouter_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("vercel-ai-gateway", "Vercel AI Gateway", "openai-chat", "https://ai-gateway.vercel.sh/v1", "openai/gpt-4.1-mini",
        R.string.provider_screen_preset_vercel_ai_gateway_model_hint,
        R.string.provider_screen_preset_vercel_ai_gateway_endpoint_hint,
        R.string.provider_screen_preset_vercel_ai_gateway_description,
        true, 0, R.string.provider_screen_api_key),
    ProviderPreset("huggingface", "Hugging Face", "openai-chat", "https://router.huggingface.co/v1", "openai/gpt-oss-120b:fastest",
        R.string.provider_screen_preset_huggingface_model_hint,
        R.string.provider_screen_preset_huggingface_endpoint_hint,
        R.string.provider_screen_preset_huggingface_description,
        true, 0, R.string.provider_screen_hf_token),
    ProviderPreset("custom-chat", "", "openai-chat", "https://api.example.com/v1", "",
        R.string.provider_screen_hint_custom_model_id,
        R.string.provider_screen_preset_custom_chat_endpoint_hint,
        R.string.provider_screen_preset_custom_chat_description,
        true, 0, R.string.provider_screen_api_key, labelRes = R.string.provider_screen_preset_custom_chat_label),
    ProviderPreset("custom-responses", "", "openai-responses", "https://api.example.com/v1", "",
        R.string.provider_screen_hint_custom_model_id,
        R.string.provider_screen_preset_custom_responses_endpoint_hint,
        R.string.provider_screen_preset_custom_responses_description,
        true, 0, R.string.provider_screen_api_key, labelRes = R.string.provider_screen_preset_custom_responses_label),
    ProviderPreset("custom-anthropic", "", "anthropic-messages", "https://api.example.com/v1", "",
        R.string.provider_screen_hint_custom_model_id,
        R.string.provider_screen_preset_custom_anthropic_endpoint_hint,
        R.string.provider_screen_preset_custom_anthropic_description,
        true, 0, R.string.provider_screen_api_key, labelRes = R.string.provider_screen_preset_custom_anthropic_label),
    ProviderPreset("azure-openai-chat", "Azure OpenAI Chat", "azure-openai-chat", "https://YOUR_RESOURCE.openai.azure.com/openai/v1", "",
        R.string.provider_screen_preset_azure_openai_model_hint,
        R.string.provider_screen_preset_azure_openai_endpoint_hint,
        R.string.provider_screen_preset_azure_openai_description,
        true, 0, R.string.provider_screen_azure_key),
    ProviderPreset("azure-openai-responses", "Azure OpenAI Responses", "azure-openai-responses", "https://YOUR_RESOURCE.openai.azure.com/openai/v1", "",
        R.string.provider_screen_preset_azure_openai_model_hint,
        R.string.provider_screen_preset_azure_openai_endpoint_hint,
        R.string.provider_screen_preset_azure_openai_description,
        true, 0, R.string.provider_screen_azure_key),
    ProviderPreset("azure-foundry-chat", "Azure AI Foundry Chat", "azure-foundry-chat", "https://YOUR_RESOURCE.services.ai.azure.com/openai/v1", "grok-4.6",
        R.string.provider_screen_preset_azure_foundry_chat_model_hint,
        R.string.provider_screen_preset_azure_foundry_chat_endpoint_hint,
        R.string.provider_screen_preset_azure_foundry_chat_description,
        true, 0, R.string.provider_screen_azure_key),
    ProviderPreset("azure-foundry-anthropic", "Azure AI Foundry Anthropic", "azure-foundry-anthropic", "https://YOUR_RESOURCE.services.ai.azure.com/anthropic", "",
        R.string.provider_screen_preset_azure_foundry_anthropic_model_hint,
        R.string.provider_screen_preset_azure_foundry_anthropic_endpoint_hint,
        R.string.provider_screen_preset_azure_foundry_anthropic_description,
        true, 0, R.string.provider_screen_azure_key),
    ProviderPreset(BEDROCK_CHAT, "Amazon Bedrock Chat", BEDROCK_CHAT, "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1", "",
        R.string.provider_screen_preset_bedrock_model_hint,
        R.string.provider_screen_preset_bedrock_endpoint_hint,
        R.string.provider_screen_preset_bedrock_description,
        true, 0, R.string.provider_screen_bedrock_key),
    ProviderPreset("bedrock-responses", "Amazon Bedrock Responses", "bedrock-responses", "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1", "",
        R.string.provider_screen_preset_bedrock_model_hint,
        R.string.provider_screen_preset_bedrock_endpoint_hint,
        R.string.provider_screen_preset_bedrock_description,
        true, 0, R.string.provider_screen_bedrock_key),
    ProviderPreset(VERTEX_OPENAI, "", VERTEX_OPENAI, "https://aiplatform.googleapis.com/v1/projects/YOUR_PROJECT/locations/global/endpoints/openapi", "",
        R.string.provider_screen_preset_vertex_openai_model_hint,
        R.string.provider_screen_preset_vertex_openai_endpoint_hint,
        R.string.provider_screen_preset_vertex_openai_description,
        true, 0, R.string.provider_screen_google_token, labelRes = R.string.provider_screen_preset_vertex_openai_label),
    ProviderPreset("vertex-claude", "", "anthropic-messages", "https://aiplatform.googleapis.com", "",
        R.string.provider_screen_preset_anthropic_model_hint,
        R.string.provider_screen_preset_vertex_claude_endpoint_hint,
        R.string.provider_screen_preset_vertex_claude_description,
        false, R.string.provider_screen_preset_vertex_claude_unavailable, R.string.provider_screen_api_key, labelRes = R.string.provider_screen_preset_vertex_claude_label),
    ProviderPreset("bedrock-native", "Amazon Bedrock Claude / Converse", "anthropic-messages", "https://bedrock-runtime.us-east-1.amazonaws.com", "",
        R.string.provider_screen_preset_bedrock_native_model_hint,
        R.string.provider_screen_preset_bedrock_native_endpoint_hint,
        R.string.provider_screen_preset_bedrock_native_description,
        false, R.string.provider_screen_preset_bedrock_native_unavailable, R.string.provider_screen_api_key),
)

internal fun presetById(id: String): ProviderPreset? = PROVIDER_PRESETS.firstOrNull { it.id == id }

/** Suche ueber Anzeigename, Id und Beschreibung (ohne Gross-/Kleinschreibung). */
internal fun searchPresets(context: Context, query: String, group: ProviderGroup): List<ProviderPreset> {
    val q = query.trim().lowercase(Locale.ROOT)
    return PROVIDER_PRESETS.filter { p ->
        (group == ProviderGroup.All || p.group == group) &&
            (q.isEmpty() || p.displayLabel(context).lowercase(Locale.ROOT).contains(q) || p.id.contains(q) ||
                context.getString(p.description).lowercase(Locale.ROOT).contains(q))
    }
}

/** Ordnet eine gespeicherte Route (api-Familie + Endpunkt) wieder einer Vorlage zu. */
internal fun inferPreset(api: String, endpoint: String): ProviderPreset? {
    val uri = parseHttps(endpoint) ?: return PROVIDER_PRESETS.firstOrNull { it.api == api && it.id.startsWith(CUSTOM_PREFIX) }
    val host = uri.host.lowercase(Locale.ROOT)
    val path = uri.path.orEmpty().trimEnd('/')
    PROVIDER_PRESETS.firstOrNull { p ->
        !p.id.startsWith(CUSTOM_PREFIX) && p.available && p.api == api &&
            parseHttps(p.endpoint)?.let { it.host.equals(host, true) && it.path.orEmpty().trimEnd('/') == path } == true
    }?.let { return it }
    return PROVIDER_PRESETS.firstOrNull { it.api == api && it.id.startsWith(CUSTOM_PREFIX) }
}

private fun parseHttps(text: String): URI? = try {
    val uri = URI(text.trim())
    if (uri.scheme.equals("https", true) && !uri.host.isNullOrEmpty()) uri else null
} catch (_: Exception) {
    null
}

private val BEDROCK_RUNTIME = Regex("^bedrock-runtime\\.[^.]+\\.amazonaws\\.com$")
private val BEDROCK_MANTLE = Regex("^bedrock-mantle\\.[^.]+\\.api\\.aws$")
private val VERTEX_HOST = Regex("^[^.]+-aiplatform\\.googleapis\\.com$")
private val VERTEX_PATH = Regex("^/v1/projects/[^/]+/locations/[^/]+/endpoints/openapi$")

private fun routeAllowed(preset: ProviderPreset, host: String, path: String, port: Int): Boolean = when {
    preset.id == "huggingface" -> host == "router.huggingface.co" && path == "/v1" && (port == -1 || port == 443)
    preset.id.startsWith("azure-openai") -> host.endsWith(".openai.azure.com") && path == OPENAI_COMPATIBLE_PATH
    preset.id == "azure-foundry-chat" -> host.endsWith(".services.ai.azure.com") && path == OPENAI_COMPATIBLE_PATH
    preset.id == "azure-foundry-anthropic" ->
        host.endsWith(".services.ai.azure.com") && (path == "/anthropic" || path == "/anthropic/v1")
    preset.id.startsWith("bedrock-") ->
        (BEDROCK_RUNTIME.matches(host) && path == OPENAI_COMPATIBLE_PATH) || (BEDROCK_MANTLE.matches(host) && path.startsWith("/v1"))
    preset.id == VERTEX_OPENAI ->
        (host == "aiplatform.googleapis.com" || VERTEX_HOST.matches(host)) && VERTEX_PATH.matches(path)
    else -> true
}

/** Uebersetzte Fehlermeldung oder `null`, wenn Endpunkt und Modell zur Vorlage passen. */
internal fun validatePreset(context: Context, preset: ProviderPreset, endpoint: String, model: String): String? {
    if (!preset.available) return context.getString(preset.unavailableReason)
    val uri = parseHttps(endpoint) ?: return context.getString(R.string.provider_screen_error_url_invalid)
    if (!uri.userInfo.isNullOrEmpty() || uri.rawQuery != null || uri.rawFragment != null) {
        return context.getString(R.string.provider_screen_error_url_credentials)
    }
    if (endpoint.uppercase(Locale.ROOT).contains("YOUR_")) {
        return context.getString(R.string.provider_screen_error_url_placeholder)
    }
    val path = uri.path.orEmpty().trimEnd('/')
    if (!routeAllowed(preset, uri.host.lowercase(Locale.ROOT), path, uri.port)) {
        return context.getString(
            R.string.provider_screen_endpoint_mismatch,
            preset.displayLabel(context),
            context.getString(preset.endpointHint),
        )
    }
    val m = model.trim()
    if (m.isEmpty()) return context.getString(R.string.provider_screen_error_model_missing)
    if (m.length > 200 || m.any { it.isISOControl() }) return context.getString(R.string.provider_screen_error_model_invalid)
    return null
}

/** Kurze Hinweise zu bekannten Anbieterfehlern (ProviderErrorText des Kits); `null` fuer unbekannte Fehler. */
@StringRes
private fun friendlyProviderErrorRes(message: String): Int? {
    val key = message.lowercase(Locale.ROOT)
    return when {
        "invalid x-api-key" in key -> R.string.provider_screen_friendly_invalid_key
        "subscription_sharing_usage_limit_exceeded" in key -> R.string.provider_screen_friendly_usage_limit
        "subscription_sharing_usage_unavailable" in key -> R.string.provider_screen_friendly_usage_unavailable
        "codex response stream reported a failure" in key -> R.string.provider_screen_friendly_codex_stream
        else -> null
    }
}

@Composable
internal fun friendlyProviderError(message: String): String =
    friendlyProviderErrorRes(message)?.let { stringResource(it) } ?: message

internal fun friendlyProviderError(context: Context, message: String): String =
    friendlyProviderErrorRes(message)?.let { context.getString(it) } ?: message
