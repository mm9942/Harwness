//! `#[derive(Tool)]` und `#[tool]`-Expansion.
//!
//! `expand_tool` erzeugt aus einer Argumentstruktur einen `tool_spec()`-
//! Konstruktor (JSON-Schema via [`crate::schema`]); `parse_tool_attr` liest den
//! rohen `#[tool(...)]`-Attribut-Token-Stream in [`ToolAttr`] ein und
//! `expand_tool_fn` verwandelt eine `async fn` in eine
//! `ToolExecutor`-Implementierung. Diese drei Funktionen sind die
//! Einstiegspunkte, die das Crate-Root (`lib.rs`) aus den
//! `#[proc_macro_derive(Tool, ...)]`- bzw. `#[proc_macro_attribute] tool`-
//! Funktionen aufruft.
//!
//! # Sicherheits-Prologe
//!
//! `expand_tool_fn` erzeugt aus den optionalen Attribut-Schlüsseln
//! `permission` und `host_from` Sandbox-Prüfungen am Anfang von
//! `ToolExecutor::execute`. Zwei Invarianten sind dabei bewusst gewählt und
//! dürfen nicht aufgeweicht werden:
//!
//! 1. **Permission vor Deserialisierung.** Der `require_permission`-Prolog
//!    steht vor `serde_json::from_value`, damit vom Modell kontrollierte
//!    Argumente keinerlei Arbeit auslösen, bevor die Autorität geprüft ist.
//! 2. **Fail-closed bei unparsebarem Host.** Liefert `host_from_url` `None`,
//!    bricht der generierte Code mit einem `ToolOutput::Error` ab, statt einen
//!    leeren Hostnamen in die Scope-Prüfung zu geben. Ein leerer Host würde
//!    andernfalls an `NetworkScope::allows("")` weitergereicht — ein
//!    Fail-open-Risiko, falls diese Prüfung leere Eingaben permissiv behandelt.
//!
//! # Activity-Metadaten und Skill-Bindung (PL-71, PL-97 M2)
//!
//! Die optionalen Schlüssel `activity(domain = "..", verb = "..",
//! resource = "..", effect = "..")` und `skill = ".."` erzeugen die Consts
//! `ACTIVITY: Option<::harw_tools::ActivityDescriptor>` und
//! `SKILL: Option<&'static str>` am Wrapper (ohne die Schlüssel: `None`).
//! Dabei gelten zwei harte Grenzen:
//!
//! 1. Activity-Metadaten sind beschreibend und ersetzen oder erweitern
//!    niemals `Permission`-/Approval-Prüfungen; der Prolog bleibt unverändert.
//! 2. Nichts davon wandert in den model-facing `ToolSpec`: `spec()` wird
//!    exakt wie ohne die Schlüssel erzeugt (Golden-Test in
//!    `tests/tool_activity.rs`).
//!
//! `model_description = "..."` supplies separately authored concise model
//! help as `MODEL_DESCRIPTION: Option<&str>`. `description` and `spec()`
//! retain full operator help. Unit/stateful `tool_provider!` providers expose
//! this optional projection through the existing admitted ToolProvider; core
//! validates exact callable-schema parity before use. Include effect and
//! validation conditions in the authored help. No prose is auto-truncated and
//! no permission or approval is granted by descriptive metadata.
//!
//! Der Descriptor wird über `::harw_tools::ActivityDescriptor::new(..)`
//! gebaut (`harw-tools` re-exportiert `harw-activity`), damit `harw-tools`
//! die einzige Pfadwurzel des generierten Codes bleibt und `harw-macros`
//! keine Abhängigkeit auf `harw-activity` braucht.
//!
//! `resource` muss ein Feld des Args-Typs benennen. Das Attribut sieht nur den
//! Typnamen, nicht dessen Felder; deshalb erzeugt die Expansion eine nie
//! aufgerufene Prüffunktion in einem anonymen `const _`, die `&args.<feld>`
//! referenziert. Fehlt das Feld, meldet rustc den Fehler (`no field ..`) an der
//! Span des `resource`-Literals.

use crate::permission_request::{allowed_permission_list, permission_variant_ident};
use crate::schema::{doc_string, field_default, schema_for_type};
use crate::util::pascal_case;
use quote::{format_ident, quote};
use syn::parse::Parser;
use syn::{Data, Fields, FnArg, Ident, ItemFn, LitBool, LitStr, Type, spanned::Spanned};

pub(crate) fn expand_tool(input: &syn::DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let struct_name = &input.ident;

    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => &named.named,
            Fields::Unit => {
                // No parameters: still emit an (empty-object) spec.
                return Ok(tool_spec_impl(
                    struct_name,
                    &tool_meta(input)?,
                    Vec::new(),
                    Vec::new(),
                ));
            }
            Fields::Unnamed(_) => {
                return Err(syn::Error::new_spanned(
                    input,
                    "derive(Tool) requires a struct with named fields",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                input,
                "derive(Tool) can only be applied to structs",
            ));
        }
    };

    let meta = tool_meta(input)?;

    let mut property_inserts = Vec::new();
    let mut required = Vec::new();

    for field in fields {
        let ident = field.ident.as_ref().ok_or_else(|| {
            syn::Error::new_spanned(field, "derive(Tool) requires every field to be named")
        })?;
        let name = ident.to_string();

        let default = field_default(field)?;
        let description = doc_string(&field.attrs);

        let (schema_expr, optional) =
            schema_for_type(&field.ty, description.as_deref(), default.as_ref())?;

        property_inserts.push(quote! {
            __props.insert(#name.to_string(), #schema_expr);
        });

        if !optional && default.is_none() {
            required.push(name);
        }
    }

    Ok(tool_spec_impl(
        struct_name,
        &meta,
        property_inserts,
        required,
    ))
}

struct ToolMeta {
    name: String,
    description: String,
}

/// Read the struct-level `#[tool(name = ..., description = ...)]` attribute.
fn tool_meta(input: &syn::DeriveInput) -> syn::Result<ToolMeta> {
    let mut name = input.ident.to_string();
    let mut description = String::new();

    for attr in &input.attrs {
        if !attr.path().is_ident("tool") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                let lit: LitStr = meta.value()?.parse()?;
                name = lit.value();
                Ok(())
            } else if meta.path.is_ident("description") {
                let lit: LitStr = meta.value()?.parse()?;
                description = lit.value();
                Ok(())
            } else {
                Err(meta
                    .error("unsupported `tool` attribute key (expected `name` or `description`)"))
            }
        })?;
    }

    Ok(ToolMeta { name, description })
}

/// Emit the `impl <Struct> { pub fn tool_spec() -> ToolSpec { ... } }`.
fn tool_spec_impl(
    struct_name: &Ident,
    meta: &ToolMeta,
    property_inserts: Vec<proc_macro2::TokenStream>,
    required: Vec<String>,
) -> proc_macro2::TokenStream {
    let name = &meta.name;
    let description = &meta.description;

    let required_tokens = if required.is_empty() {
        quote! { ::core::option::Option::None }
    } else {
        quote! { ::core::option::Option::Some(::std::vec![ #( #required.to_string() ),* ]) }
    };

    let properties_tokens = if property_inserts.is_empty() {
        quote! { ::core::option::Option::Some(::std::collections::BTreeMap::new()) }
    } else {
        quote! {
            ::core::option::Option::Some({
                let mut __props: ::std::collections::BTreeMap<
                    ::std::string::String,
                    ::harw_tools::JsonSchema,
                > = ::std::collections::BTreeMap::new();
                #( #property_inserts )*
                __props
            })
        }
    };

    quote! {
        impl #struct_name {
            /// JSON-Schema-backed tool specification generated by `#[derive(Tool)]`.
            pub fn tool_spec() -> ::harw_tools::ToolSpec {
                let parameters = ::harw_tools::JsonSchema {
                    schema_type: ::core::option::Option::Some(
                        ::harw_tools::JsonSchemaType::Object,
                    ),
                    properties: #properties_tokens,
                    required: #required_tokens,
                    ..::core::default::Default::default()
                };

                ::harw_tools::ToolSpec::Function(::harw_tools::FunctionToolSpec {
                    name: ::harw_tools::ToolName::new(#name),
                    description: #description.to_string(),
                    parameters,
                    strict: false,
                })
            }
        }
    }
}

// Die erlaubten `permission = "..."`-Werte stehen in genau einer Tabelle,
// [`PERMISSION_VALUES`] (geteilt mit `permission_request!`): ein unbekannter
// Wert wird abgelehnt statt stillschweigend auf eine andere Variante zu fallen.

/// Der Permission-Wert, der Netzzugriff bedeutet; `host_from` ist nur in
/// Kombination mit diesem Wert sinnvoll.
const NETWORK_PERMISSION: &str = "network_access";

/// Erlaubte `effect = "..."`-Werte in `activity(...)` und die zugehörige
/// Variante von `harw_activity::Effect` (re-exportiert als
/// `::harw_tools::Effect`), in `Effect::ALL`-Reihenfolge. Die Schreibweise ist
/// `Effect::as_str()`; der Test `effect_table_matches_the_activity_vocabulary`
/// gleicht beides ab.
const EFFECT_VALUES: &[(&str, &str)] = &[
    ("observe", "Observe"),
    ("mutate", "Mutate"),
    ("execute", "Execute"),
    ("communicate", "Communicate"),
    ("create", "Create"),
    ("delete", "Delete"),
    ("control", "Control"),
    ("other", "Other"),
];

// Kommaseparierte Liste der erlaubten Effect-Strings für Fehlermeldungen.
fn allowed_effect_list() -> String {
    EFFECT_VALUES
        .iter()
        .map(|(key, _)| format!("\"{key}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Geparster `activity(...)`-Schlüssel des `#[tool(...)]`-Attributs.
///
/// Alle Werte sind bereits validiert: `domain`/`verb` sind Vokabular-Wörter
/// (siehe [`vocabulary_word`]), `effect` ist ein Wert aus [`EFFECT_VALUES`],
/// `resource` ein gültiger Feld-Bezeichner. Ob das Feld im Args-Typ existiert,
/// prüft erst der generierte Code (siehe Moduldoku).
#[derive(Debug)]
struct ActivityAttr {
    /// `domain = "..."`, z. B. `"filesystem"`.
    domain: LitStr,
    /// `verb = "..."`, z. B. `"read"`.
    verb: LitStr,
    /// `resource = "<feld>"` — optional.
    resource: Option<LitStr>,
    /// Bezeichner der `Effect`-Variante (Span des `effect`-Literals).
    effect: Ident,
}

/// Geparste Argumente des `#[tool(...)]`-Attributs.
///
/// Die Felder bleiben modul-privat; `lib.rs` reicht den Wert nur an
/// [`expand_tool_fn`] weiter.
#[derive(Debug)]
pub(crate) struct ToolAttr {
    /// `name = "..."` — überschreibt den aus dem Funktionsnamen abgeleiteten Tool-Namen.
    name: Option<String>,
    /// `description = "..."` — Beschreibung für Modell und `ToolSpec`.
    description: String,
    /// Optional authored concise help; never derived by truncating the full help.
    model_description: Option<LitStr>,
    /// `permission = "..."` — bereits gegen [`PERMISSION_VALUES`] validiert.
    permission: Option<LitStr>,
    /// `host_from = "..."` — Feldname im Args-Struct, aus dem der Host gezogen wird.
    host_from: Option<LitStr>,
    /// `parallel_safe` (Flag) oder `parallel_safe = <bool>`; Default `false`.
    parallel_safe: bool,
    /// `state = <Type>` — der Executor trägt einen Zustand dieses Typs; die
    /// Funktion bekommt ihn als erstes Argument (`&Type`).
    state: Option<Type>,
    /// `schema_from = <path>` — Pfad zu einer Funktion `fn() -> ToolSpec`, die
    /// die Spezifikation extern baut, statt sie aus `#[derive(Tool)]` des
    /// Args-Typs abzuleiten.
    schema_from: Option<syn::Path>,
    /// `activity(...)` — beschreibende Activity-Metadaten (PL-71), nie Autorität.
    activity: Option<ActivityAttr>,
    /// `skill = "..."` — Name des gebündelten Skills, der dieses Tool erklärt.
    skill: Option<LitStr>,
}

/// Liest den rohen `#[tool(...)]`-Attribut-Token-Stream in [`ToolAttr`] ein.
///
/// # Unterstützte Schlüssel
/// - `name = "..."`, `description = "..."` (unverändert zum bisherigen Verhalten)
/// - `permission = "<wert>"` — einer der Schlüssel aus
///   [`crate::permission_request::PERMISSION_VALUES`]
/// - `host_from = "<feldname>"`
/// - `parallel_safe` als Flag oder `parallel_safe = true|false`
/// - `state = <Typ>` — zustandsbehafteter Executor (siehe [`ToolAttr::state`])
/// - `schema_from = <pfad>` — extern gebaute Spezifikation (siehe
///   [`ToolAttr::schema_from`])
/// - `activity(domain = "..", verb = "..", resource = "..", effect = "..")` —
///   `resource` optional, die übrigen drei Pflicht (siehe [`parse_activity`])
/// - `skill = "<skill-name>"` — Kleinbuchstaben, Ziffern und `-`, höchstens
///   64 Zeichen (dieselbe Regel wie `harw-catalog` für Skill-Namen)
///
/// # Errors
/// - unbekannter Attribut-Schlüssel,
/// - unbekannter `permission`-Wert (Fehlermeldung listet die erlaubten Werte),
/// - `host_from` ohne `permission = "network_access"` — der Host-Check ohne
///   Netz-Berechtigung wäre eine halbe Prüfung und wird deshalb abgelehnt,
/// - doppeltes `activity(...)` oder `skill`, ungültiger `skill`-Name und alle
///   Fehler aus [`parse_activity`].
pub(crate) fn parse_tool_attr(attr: proc_macro2::TokenStream) -> syn::Result<ToolAttr> {
    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut model_description: Option<LitStr> = None;
    let mut permission: Option<LitStr> = None;
    let mut host_from: Option<LitStr> = None;
    let mut parallel_safe = false;
    let mut state: Option<Type> = None;
    let mut schema_from: Option<syn::Path> = None;
    let mut activity: Option<ActivityAttr> = None;
    let mut skill: Option<LitStr> = None;

    let attr_parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            let lit: LitStr = meta.value()?.parse()?;
            name = Some(lit.value());
            Ok(())
        } else if meta.path.is_ident("description") {
            let lit: LitStr = meta.value()?.parse()?;
            description = lit.value();
            Ok(())
        } else if meta.path.is_ident("model_description") {
            let lit: LitStr = meta.value()?.parse()?;
            if model_description.is_some() {
                return Err(meta.error("duplicate `model_description`"));
            }
            if lit.value().trim().is_empty() {
                return Err(meta.error("`model_description` must preserve nonempty semantic help"));
            }
            model_description = Some(lit);
            Ok(())
        } else if meta.path.is_ident("permission") {
            let lit: LitStr = meta.value()?.parse()?;
            permission = Some(lit);
            Ok(())
        } else if meta.path.is_ident("host_from") {
            let lit: LitStr = meta.value()?.parse()?;
            host_from = Some(lit);
            Ok(())
        } else if meta.path.is_ident("parallel_safe") {
            // Sowohl `parallel_safe` (Flag) als auch `parallel_safe = true|false`.
            if meta.input.peek(syn::Token![=]) {
                let lit: LitBool = meta.value()?.parse()?;
                parallel_safe = lit.value();
            } else {
                parallel_safe = true;
            }
            Ok(())
        } else if meta.path.is_ident("state") {
            if state.is_some() {
                return Err(meta.error("duplicate `state` key"));
            }
            state = Some(meta.value()?.parse()?);
            Ok(())
        } else if meta.path.is_ident("schema_from") {
            if schema_from.is_some() {
                return Err(meta.error("duplicate `schema_from` key"));
            }
            schema_from = Some(meta.value()?.parse()?);
            Ok(())
        } else if meta.path.is_ident("activity") {
            if activity.is_some() {
                return Err(meta.error(
                    "duplicate `activity` key: a tool declares at most one activity descriptor",
                ));
            }
            activity = Some(parse_activity(&meta)?);
            Ok(())
        } else if meta.path.is_ident("skill") {
            if skill.is_some() {
                return Err(meta.error("duplicate `skill` key"));
            }
            let lit: LitStr = meta.value()?.parse()?;
            validate_skill_name(&lit)?;
            skill = Some(lit);
            Ok(())
        } else {
            Err(meta.error(
                "unsupported `tool` attribute key (expected `name`, `description`, `model_description`, \
                 `permission`, `host_from`, `parallel_safe`, `state`, `schema_from`, \
                 `activity`, or `skill`)",
            ))
        }
    });
    attr_parser.parse2(attr)?;

    // Permission-String sofort validieren, damit der Fehler am Literal hängt
    // und nicht erst im generierten Code auftaucht.
    if let Some(lit) = permission.as_ref() {
        permission_variant(lit)?;
    }

    // `host_from` ohne Netz-Permission: der Host-Check allein sagt nichts über
    // die Berechtigung aus, Netzzugriff überhaupt zu eröffnen.
    if let Some(lit) = host_from.as_ref() {
        let is_network = permission
            .as_ref()
            .is_some_and(|perm| perm.value() == NETWORK_PERMISSION);
        if !is_network {
            return Err(syn::Error::new(
                lit.span(),
                format!(
                    "`host_from` requires `permission = \"{NETWORK_PERMISSION}\"` on the same \
                     `#[tool]` attribute; a host check without the network permission would \
                     only be half a guard"
                ),
            ));
        }
        // Feldname muss ein gültiger Bezeichner sein, sonst panickt `Ident::new`.
        field_ident(lit, "host_from")?;
    }

    Ok(ToolAttr {
        name,
        description,
        model_description,
        permission,
        host_from,
        parallel_safe,
        state,
        schema_from,
        activity,
        skill,
    })
}

/// Liest den Inhalt von `activity(...)`.
///
/// Pflicht sind `domain`, `verb` und `effect`; `resource` ist optional. Jeder
/// Schlüssel darf nur einmal vorkommen.
///
/// # Errors
/// - unbekannter oder doppelter Schlüssel,
/// - fehlender Pflichtschlüssel,
/// - `domain`/`verb` kein Vokabular-Wort (siehe [`vocabulary_word`]),
/// - unbekannter `effect`-Wert (Fehlermeldung listet die erlaubten Werte),
/// - `resource` kein gültiger Feld-Bezeichner.
fn parse_activity(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<ActivityAttr> {
    let mut domain: Option<LitStr> = None;
    let mut verb: Option<LitStr> = None;
    let mut resource: Option<LitStr> = None;
    let mut effect: Option<LitStr> = None;

    meta.parse_nested_meta(|inner| {
        let slot = if inner.path.is_ident("domain") {
            &mut domain
        } else if inner.path.is_ident("verb") {
            &mut verb
        } else if inner.path.is_ident("resource") {
            &mut resource
        } else if inner.path.is_ident("effect") {
            &mut effect
        } else {
            return Err(inner.error(
                "unsupported `activity` key (expected `domain`, `verb`, `resource`, or `effect`)",
            ));
        };
        if slot.is_some() {
            return Err(inner.error("duplicate key inside `activity(...)`"));
        }
        *slot = Some(inner.value()?.parse()?);
        Ok(())
    })?;

    let missing = |key: &str| {
        meta.error(format!(
            "`activity(...)` requires `{key} = \"...\"` (required keys: `domain`, `verb`, \
             `effect`; optional: `resource`)"
        ))
    };
    let domain = domain.ok_or_else(|| missing("domain"))?;
    let verb = verb.ok_or_else(|| missing("verb"))?;
    let effect = effect.ok_or_else(|| missing("effect"))?;

    vocabulary_word(&domain, "domain")?;
    vocabulary_word(&verb, "verb")?;
    let effect = effect_variant(&effect)?;
    if let Some(lit) = resource.as_ref() {
        field_ident(lit, "resource")?;
    }

    Ok(ActivityAttr {
        domain,
        verb,
        resource,
        effect,
    })
}

/// Prüft ein `domain`-/`verb`-Wort: nicht leer, ASCII-Kleinbuchstabe am
/// Anfang, danach Kleinbuchstaben, Ziffern, `_` oder `-`. Ein leeres oder
/// verunglücktes Wort würde den Descriptor sonst still zu „unbekannt“ machen
/// (`ActivityDescriptor::is_known`) oder neben dem Vokabular herlaufen.
fn vocabulary_word(lit: &LitStr, key: &str) -> syn::Result<()> {
    let value = lit.value();
    let mut bytes = value.bytes();
    let valid = bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        });
    if valid {
        return Ok(());
    }
    Err(syn::Error::new(
        lit.span(),
        format!(
            "`{key} = \"{value}\"` is not a valid activity vocabulary word (expected a lowercase \
             ASCII letter followed by lowercase letters, digits, `_` or `-`, e.g. \"filesystem\")"
        ),
    ))
}

/// Übersetzt einen `effect`-String in den Bezeichner der zugehörigen
/// `Effect`-Variante (Span des Literals).
fn effect_variant(lit: &LitStr) -> syn::Result<Ident> {
    let value = lit.value();
    EFFECT_VALUES
        .iter()
        .find(|(key, _)| *key == value)
        .map(|(_, variant)| Ident::new(variant, lit.span()))
        .ok_or_else(|| {
            syn::Error::new(
                lit.span(),
                format!(
                    "unknown activity `effect` value \"{value}\" (allowed: {})",
                    allowed_effect_list()
                ),
            )
        })
}

/// Prüft einen `skill = "..."`-Namen nach der Skill-Namensregel von
/// `harw-catalog`: 1 bis 64 Zeichen aus Kleinbuchstaben, Ziffern und `-`.
fn validate_skill_name(lit: &LitStr) -> syn::Result<()> {
    let value = lit.value();
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        return Ok(());
    }
    Err(syn::Error::new(
        lit.span(),
        format!(
            "`skill = \"{value}\"` is not a valid skill name (1 to 64 lowercase ASCII letters, \
             digits or `-`, e.g. \"fsread-tools\")"
        ),
    ))
}

/// Übersetzt einen `permission`-String in den Bezeichner der zugehörigen
/// `Permission`-Variante.
fn permission_variant(lit: &LitStr) -> syn::Result<Ident> {
    let value = lit.value();

    permission_variant_ident(&value, lit.span()).ok_or_else(|| {
        syn::Error::new(
            lit.span(),
            format!(
                "unknown `permission` value \"{value}\" (allowed: {})",
                allowed_permission_list('"')
            ),
        )
    })
}

/// Übersetzt einen Feldnamen-String (`host_from`, `activity(resource)`) in
/// einen Feld-Bezeichner mit der Span des Literals, damit Fehler auf das
/// Attribut zeigen. `key` nennt den Schlüssel in der Fehlermeldung.
fn field_ident(lit: &LitStr, key: &str) -> syn::Result<Ident> {
    let value = lit.value();
    let mut ident = syn::parse_str::<Ident>(&value).map_err(|_| {
        syn::Error::new(
            lit.span(),
            format!("`{key} = \"{value}\"` is not a valid field identifier"),
        )
    })?;
    ident.set_span(lit.span());
    Ok(ident)
}

pub(crate) fn expand_tool_fn(
    func: ItemFn,
    attr: ToolAttr,
) -> syn::Result<proc_macro2::TokenStream> {
    if func.sig.asyncness.is_none() {
        return Err(syn::Error::new(
            func.sig.span(),
            "#[tool] requires an `async fn`",
        ));
    }

    let has_state = attr.state.is_some();
    let signature_hint = if has_state {
        "#[tool(state = ..)] requires `(state: &State, context: &ToolExecutionContext, args: Args)`"
    } else {
        "#[tool] requires `(context: &ToolExecutionContext, args: Args)`"
    };
    let mut arguments = func.sig.inputs.iter();
    if has_state {
        // Der Zustand ist ein geliehener Verweis auf das Feld des Wrappers;
        // ein Wert-Parameter müsste bei jedem Aufruf klonen.
        let state_argument = arguments
            .next()
            .ok_or_else(|| syn::Error::new(func.sig.span(), signature_hint))?;
        let is_reference = matches!(state_argument, FnArg::Typed(argument)
            if matches!(argument.ty.as_ref(), Type::Reference(_)));
        if !is_reference {
            return Err(syn::Error::new_spanned(
                state_argument,
                "the first #[tool(state = ..)] argument must be a reference to the state (`&State`)",
            ));
        }
    }
    let context_argument = arguments
        .next()
        .ok_or_else(|| syn::Error::new(func.sig.span(), signature_hint))?;
    let args_argument = arguments
        .next()
        .ok_or_else(|| syn::Error::new(func.sig.span(), signature_hint))?;
    if arguments.next().is_some() {
        return Err(syn::Error::new(
            func.sig.span(),
            if has_state {
                "#[tool(state = ..)] accepts exactly `(state: &State, context: &ToolExecutionContext, args: Args)`"
            } else {
                "#[tool] accepts exactly `(context: &ToolExecutionContext, args: Args)`"
            },
        ));
    }
    let has_context_reference = matches!(context_argument, FnArg::Typed(argument)
        if matches!(argument.ty.as_ref(), Type::Reference(_)));
    if !has_context_reference {
        return Err(syn::Error::new_spanned(
            context_argument,
            "the first #[tool] argument must be `&ToolExecutionContext`",
        ));
    }
    let FnArg::Typed(args_pattern) = args_argument else {
        return Err(syn::Error::new_spanned(
            args_argument,
            "the second #[tool] argument must be deserializable arguments",
        ));
    };
    let args_type = args_pattern.ty.as_ref();

    let fn_ident = func.sig.ident.clone();
    let fn_name = fn_ident.to_string();
    let wrapper_ident = format_ident!("{}Tool", pascal_case(&fn_name));

    let ToolAttr {
        name,
        description,
        model_description,
        permission,
        host_from,
        parallel_safe,
        state,
        schema_from,
        activity,
        skill,
    } = attr;
    let tool_name = name.unwrap_or_else(|| fn_name.clone());
    let model_description_const = match model_description {
        Some(help) => quote! { ::core::option::Option::Some(#help) },
        None => quote! { ::core::option::Option::None },
    };

    // `PERMISSION` ist die auditierbare Deklaration; der Prolog unten ist die
    // tatsächliche Durchsetzung. Beide stammen aus demselben Attribut-Literal.
    let (permission_const, permission_prologue) = match permission.as_ref() {
        Some(lit) => {
            let variant = permission_variant(lit)?;
            (
                quote! {
                    ::core::option::Option::Some(::harw_tools::Permission::#variant)
                },
                quote! {
                    if let ::core::option::Option::Some(__denied) = ::harw_tools::require_permission(
                        context,
                        ::harw_tools::Permission::#variant,
                        Self::NAME,
                    ) {
                        return ::core::result::Result::Ok(__denied);
                    }
                },
            )
        }
        None => (
            quote! { ::core::option::Option::None },
            proc_macro2::TokenStream::new(),
        ),
    };

    // Host-Prüfung erst nach der Deserialisierung: der Host steckt in den
    // Argumenten. Ein nicht extrahierbarer Host bricht ab (fail closed) statt
    // einen leeren Hostnamen in die Scope-Prüfung zu geben.
    let host_prologue = match host_from.as_ref() {
        Some(lit) => {
            let field = field_ident(lit, "host_from")?;
            let field_name = lit.value();
            quote! {
                let __host = match ::harw_tools::host_from_url(&args.#field) {
                    ::core::option::Option::Some(__host) => __host,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Ok(::harw_tools::ToolOutput::error(
                            ::std::format!(
                                "Tool '{}': Feld '{}' enthält keinen extrahierbaren Hostnamen",
                                Self::NAME,
                                #field_name,
                            ),
                        ));
                    }
                };
                if let ::core::option::Option::Some(__denied) = ::harw_tools::require_host_access(
                    context,
                    &__host,
                    Self::NAME,
                ) {
                    return ::core::result::Result::Ok(__denied);
                }
            }
        }
        None => proc_macro2::TokenStream::new(),
    };

    // Activity-Descriptor (rein beschreibend) und, falls `resource` gesetzt
    // ist, eine nie aufgerufene Prüffunktion: sie referenziert `&args.<feld>`,
    // damit rustc ein fehlendes Feld an der Span des `resource`-Literals meldet.
    // Beides berührt weder den Prolog noch `spec()`.
    let (activity_const, resource_check) = match activity.as_ref() {
        Some(ActivityAttr {
            domain,
            verb,
            resource,
            effect,
        }) => {
            let (resource_tokens, resource_check) = match resource.as_ref() {
                Some(lit) => {
                    let field = field_ident(lit, "resource")?;
                    (
                        quote! { ::core::option::Option::Some(#lit) },
                        quote! {
                            const _: () = {
                                #[allow(dead_code)]
                                fn __harw_activity_resource_is_an_args_field(args: &#args_type) {
                                    let _ = &args.#field;
                                }
                            };
                        },
                    )
                }
                None => (
                    quote! { ::core::option::Option::None },
                    proc_macro2::TokenStream::new(),
                ),
            };
            (
                quote! {
                    ::core::option::Option::Some(::harw_tools::ActivityDescriptor::new(
                        #domain,
                        #verb,
                        #resource_tokens,
                        ::harw_tools::Effect::#effect,
                    ))
                },
                resource_check,
            )
        }
        None => (
            quote! { ::core::option::Option::None },
            proc_macro2::TokenStream::new(),
        ),
    };
    let skill_const = match skill.as_ref() {
        Some(lit) => quote! { ::core::option::Option::Some(#lit) },
        None => quote! { ::core::option::Option::None },
    };

    // Spezifikationsquelle: extern gebaut (`schema_from`) oder aus dem Args-Typ.
    let spec_source = match schema_from.as_ref() {
        Some(path) => quote! { #path() },
        None => quote! { <#args_type>::tool_spec() },
    };

    // Ohne Zustand: Unit-Struktur mit `Default`/`Copy` (bisheriges Verhalten).
    // Mit Zustand: ein Feld, `new(state)`, kein `Default`/`Copy`.
    let (wrapper_decl, wrapper_ctor, state_arg) = match state.as_ref() {
        Some(state_type) => (
            quote! {
                #[derive(::core::fmt::Debug, ::core::clone::Clone)]
                pub struct #wrapper_ident {
                    state: #state_type,
                }
            },
            quote! {
                /// Baut den Executor über seinem Zustand.
                #[must_use]
                pub fn new(state: #state_type) -> Self {
                    Self { state }
                }
            },
            quote! { &self.state, },
        ),
        None => (
            quote! {
                #[derive(::core::fmt::Debug, ::core::clone::Clone, ::core::marker::Copy, ::core::default::Default)]
                pub struct #wrapper_ident;
            },
            proc_macro2::TokenStream::new(),
            proc_macro2::TokenStream::new(),
        ),
    };

    Ok(quote! {
        #func

        #wrapper_decl

        #resource_check

        impl #wrapper_ident {
            #wrapper_ctor

            pub const NAME: &'static str = #tool_name;
            pub const DESCRIPTION: &'static str = #description;
            /// Authored model help only. The full spec and execution guards stay unchanged.
            pub const MODEL_DESCRIPTION: ::core::option::Option<&'static str> = #model_description_const;
            /// Ob unabhängige Aufrufe dieses Tools nebenläufig laufen dürfen.
            /// Default `false` — Seiteneffekte gelten als nicht kommutativ,
            /// solange das Tool nichts anderes erklärt.
            pub const PARALLEL_SAFE: bool = #parallel_safe;
            /// Die vom generierten Prolog geprüfte Berechtigung, als
            /// auditierbare Deklaration. `None` bedeutet: dieses Tool erzwingt
            /// keine Berechtigung im Makro-Prolog.
            pub const PERMISSION: ::core::option::Option<::harw_tools::Permission> =
                #permission_const;
            /// Descriptive activity metadata from `#[tool(activity(...))]`
            /// (PL-71). It grants, implies or checks no permission and is not
            /// part of [`Self::spec`]. `None` means unknown semantics: the
            /// tool stays a standalone activity.
            pub const ACTIVITY: ::core::option::Option<::harw_tools::ActivityDescriptor> =
                #activity_const;
            /// The bundled skill from `#[tool(skill = "...")]` that explains
            /// this tool; `None` without a binding. Not part of [`Self::spec`].
            pub const SKILL: ::core::option::Option<&'static str> = #skill_const;

            /// Die `ToolSpec` dieses Tools, abgeleitet aus dem Args-Struct.
            ///
            /// Name und Beschreibung werden bewusst aus `NAME`/`DESCRIPTION`
            /// überschrieben: `tools()` und `executor(name)` müssen denselben
            /// Namen verwenden, sonst bewirbt ein Provider ein Tool, das er
            /// anschließend nicht auflösen kann.
            #[must_use]
            pub fn spec() -> ::harw_tools::ToolSpec {
                match #spec_source {
                    ::harw_tools::ToolSpec::Function(mut __function) => {
                        __function.name = ::harw_tools::ToolName::new(Self::NAME);
                        __function.description =
                            ::std::string::ToString::to_string(Self::DESCRIPTION);
                        ::harw_tools::ToolSpec::Function(__function)
                    }
                }
            }
        }

        impl ::harw_tools::ToolExecutor for #wrapper_ident {
            fn execute<'a>(
                &'a self,
                context: &'a ::harw_tools::ToolExecutionContext,
                call: &'a ::harw_tools::ToolCall,
            ) -> ::harw_tools::ToolExecutorFuture<'a> {
                ::std::boxed::Box::pin(async move {
                    // Autorität zuerst: vor jeder Verarbeitung modell-kontrollierter Argumente.
                    #permission_prologue
                    let args: #args_type = ::serde_json::from_value(call.arguments.clone())?;
                    #host_prologue
                    #fn_ident(#state_arg context, args).await
                })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission_request::PERMISSION_VALUES;
    use crate::test_support::{TestError, TestResult, ctx};
    use syn::DeriveInput;

    /// Erzeugt eine `#[tool]`-taugliche Beispielfunktion für Expansionstests.
    fn sample_fn() -> ItemFn {
        syn::parse_quote! {
            async fn fetch_page(
                context: &ToolExecutionContext,
                args: FetchPageArgs,
            ) -> Result<ToolOutput, ToolsError> {
                let _ = (context, args);
                Ok(ToolOutput::text("ok"))
            }
        }
    }

    // ---------------------------------------------------------------------
    // parse_tool_attr
    // ---------------------------------------------------------------------

    #[test]
    fn authored_model_description_is_distinct_from_full_tool_help() -> TestResult {
        let attr = parse_tool_attr(quote! {
            name = "files.read",
            description = "Full operator documentation with examples.",
            model_description = "Reads selected workspace files with read permission.",
            permission = "read_workspace",
        })
        .map_err(ctx("authored concise help parses"))?;
        assert_eq!(
            attr.description,
            "Full operator documentation with examples."
        );
        Ok(())
    }

    #[test]
    fn authored_model_description_rejects_empty_and_duplicate_help() {
        for attr in [
            quote! { model_description = "   " },
            quote! { model_description = "Reads data.", model_description = "Writes data." },
        ] {
            assert!(parse_tool_attr(attr).is_err());
        }
    }

    /// Alle fünf Schlüssel werden gelesen und landen in [`ToolAttr`].
    #[test]
    fn test_parse_tool_attr_reads_all_supported_keys() -> TestResult {
        let attr = parse_tool_attr(quote! {
            name = "http.fetch",
            description = "Fetches a page",
            permission = "network_access",
            host_from = "url",
            parallel_safe,
        })
        .map_err(ctx("a fully populated attribute must parse"))?;

        assert_eq!(attr.name.as_deref(), Some("http.fetch"));
        assert_eq!(attr.description, "Fetches a page");
        assert_eq!(
            attr.permission.as_ref().map(LitStr::value).as_deref(),
            Some("network_access")
        );
        assert_eq!(
            attr.host_from.as_ref().map(LitStr::value).as_deref(),
            Some("url")
        );
        assert!(attr.parallel_safe);
        Ok(())
    }

    /// Ohne Angaben bleiben die sicherheitsrelevanten Felder fail-closed:
    /// keine Permission und `parallel_safe == false`.
    #[test]
    fn test_parse_tool_attr_defaults_are_fail_closed() -> TestResult {
        let attr = parse_tool_attr(quote! { description = "no keys" })
            .map_err(ctx("a minimal attribute must parse"))?;

        assert!(attr.name.is_none());
        assert!(attr.permission.is_none());
        assert!(attr.host_from.is_none());
        assert!(
            !attr.parallel_safe,
            "parallel_safe must default to false so side effects are presumed non-commutative"
        );
        Ok(())
    }

    /// `parallel_safe = false` überschreibt das Flag explizit.
    #[test]
    fn test_parse_tool_attr_parallel_safe_accepts_explicit_bool() -> TestResult {
        let attr = parse_tool_attr(quote! { parallel_safe = false })
            .map_err(ctx("explicit bool form must parse"))?;
        assert!(!attr.parallel_safe);

        let attr = parse_tool_attr(quote! { parallel_safe = true })
            .map_err(ctx("explicit bool form must parse"))?;
        assert!(attr.parallel_safe);
        Ok(())
    }

    /// Jeder Tabellenwert wird akzeptiert und auf die erwartete Variante abgebildet.
    #[test]
    fn test_parse_tool_attr_accepts_every_known_permission() -> TestResult {
        for (key, variant) in PERMISSION_VALUES {
            let literal = LitStr::new(key, proc_macro2::Span::call_site());
            let resolved = permission_variant(&literal)
                .map_err(|_| TestError::Unexpected(format!("permission {key:?} must resolve")))?;
            assert_eq!(resolved.to_string(), *variant);
        }
        Ok(())
    }

    /// Unbekannter Permission-String → Fehler, der die erlaubten Werte auflistet.
    #[test]
    fn test_parse_tool_attr_rejects_unknown_permission() -> TestResult {
        let Err(error) = parse_tool_attr(quote! { permission = "root_access" }) else {
            return Err(TestError::Unexpected(
                "an unknown permission must be a macro diagnostic".to_owned(),
            ));
        };
        let message = error.to_string();

        assert!(
            message.contains("root_access"),
            "message must name the rejected value, got: {message}"
        );
        assert!(
            message.contains("read_workspace") && message.contains("manage_plugins"),
            "message must list the allowed values, got: {message}"
        );
        Ok(())
    }

    /// `read_cargo_registry` ist seit W1-18 eine echte `Permission`-Variante und
    /// muss regulär auf `ReadCargoRegistry` abbilden — Dependency-Quellen-Tools
    /// hängen daran.
    #[test]
    fn test_parse_tool_attr_accepts_read_cargo_registry() -> TestResult {
        let parsed = parse_tool_attr(quote! { permission = "read_cargo_registry" }).map_err(
            ctx("read_cargo_registry must resolve to a Permission variant"),
        )?;
        let permission = parsed
            .permission
            .as_ref()
            .ok_or(TestError::Missing("permission must be present"))?;
        assert_eq!(
            permission_variant(permission)
                .map_err(ctx("variant lookup must succeed"))?
                .to_string(),
            "ReadCargoRegistry"
        );
        Ok(())
    }

    /// `host_from` ohne `permission = "network_access"` ist nur eine halbe Prüfung.
    #[test]
    fn test_parse_tool_attr_rejects_host_from_without_network_access() -> TestResult {
        let Err(error) = parse_tool_attr(quote! {
            permission = "read_workspace",
            host_from = "url",
        }) else {
            return Err(TestError::Unexpected(
                "host_from without the network permission must be rejected".to_owned(),
            ));
        };
        let message = error.to_string();

        assert!(
            message.contains("network_access"),
            "message must name the required permission, got: {message}"
        );
        Ok(())
    }

    /// Auch ganz ohne `permission` ist `host_from` unzulässig.
    #[test]
    fn test_parse_tool_attr_rejects_host_from_without_any_permission() -> TestResult {
        let Err(error) = parse_tool_attr(quote! { host_from = "url" }) else {
            return Err(TestError::Unexpected(
                "host_from alone must be rejected".to_owned(),
            ));
        };
        assert!(error.to_string().contains("network_access"));
        Ok(())
    }

    /// Kein gültiger Bezeichner → Fehler statt Panik in `Ident::new`.
    #[test]
    fn test_parse_tool_attr_rejects_non_identifier_host_from() -> TestResult {
        let Err(error) = parse_tool_attr(quote! {
            permission = "network_access",
            host_from = "not a field",
        }) else {
            return Err(TestError::Unexpected(
                "a non-identifier field name must be rejected".to_owned(),
            ));
        };
        assert!(error.to_string().contains("valid field identifier"));
        Ok(())
    }

    /// Unbekannter Schlüssel → Fehler, der die unterstützten Schlüssel nennt.
    #[test]
    fn test_parse_tool_attr_rejects_unknown_key() -> TestResult {
        let Err(error) = parse_tool_attr(quote! { retries = 3 }) else {
            return Err(TestError::Unexpected(
                "an unknown key must be a macro diagnostic".to_owned(),
            ));
        };
        let message = error.to_string();

        assert!(
            message.contains("host_from") && message.contains("parallel_safe"),
            "message must list the supported keys, got: {message}"
        );
        Ok(())
    }

    /// `manage_containers` ist die achte `Permission`-Variante (PL-97 §2.2:
    /// fehlte bisher in der Tabelle) und muss auf `ManageContainers` abbilden.
    #[test]
    fn test_parse_tool_attr_accepts_manage_containers() -> TestResult {
        let parsed = parse_tool_attr(quote! { permission = "manage_containers" }).map_err(ctx(
            "manage_containers must resolve to a Permission variant",
        ))?;
        let permission = parsed
            .permission
            .as_ref()
            .ok_or(TestError::Missing("permission must be present"))?;
        assert_eq!(
            permission_variant(permission)
                .map_err(ctx("variant lookup must succeed"))?
                .to_string(),
            "ManageContainers"
        );
        Ok(())
    }

    // ---------------------------------------------------------------------
    // activity(...) und skill
    // ---------------------------------------------------------------------

    /// Die Effect-Tabelle ist genau das Vokabular von `harw_activity::Effect`
    /// (über den `harw-tools`-Re-Export): gleiche Reihenfolge, Schreibweise
    /// `Effect::as_str()`, Variantenname wie `Debug`.
    #[test]
    fn effect_table_matches_the_activity_vocabulary() {
        assert_eq!(EFFECT_VALUES.len(), harw_tools::Effect::ALL.len());
        for (effect, (key, variant)) in harw_tools::Effect::ALL.iter().zip(EFFECT_VALUES) {
            assert_eq!(effect.as_str(), *key);
            assert_eq!(harw_tools::Effect::from_name(key), Some(*effect));
            assert_eq!(format!("{effect:?}"), *variant);
        }
    }

    #[test]
    fn test_parse_tool_attr_reads_activity_and_skill() -> TestResult {
        let attr = parse_tool_attr(quote! {
            name = "fs.read",
            activity(domain = "filesystem", verb = "read", resource = "path", effect = "observe"),
            skill = "fsread-tools",
        })
        .map_err(ctx("activity and skill must parse"))?;

        let activity = attr
            .activity
            .as_ref()
            .ok_or(TestError::Missing("activity must be present"))?;
        assert_eq!(activity.domain.value(), "filesystem");
        assert_eq!(activity.verb.value(), "read");
        assert_eq!(
            activity.resource.as_ref().map(LitStr::value).as_deref(),
            Some("path")
        );
        assert_eq!(activity.effect.to_string(), "Observe");
        assert_eq!(
            attr.skill.as_ref().map(LitStr::value).as_deref(),
            Some("fsread-tools")
        );
        Ok(())
    }

    #[test]
    fn test_parse_tool_attr_activity_resource_is_optional() -> TestResult {
        let attr = parse_tool_attr(quote! {
            activity(domain = "job", verb = "start", effect = "execute"),
        })
        .map_err(ctx("activity without resource must parse"))?;
        let activity = attr
            .activity
            .as_ref()
            .ok_or(TestError::Missing("activity"))?;
        assert!(activity.resource.is_none());
        assert_eq!(activity.effect.to_string(), "Execute");
        Ok(())
    }

    /// Fehlerfälle von `activity(...)`/`skill` mit dem jeweils erwarteten
    /// Bestandteil der Fehlermeldung.
    #[test]
    fn test_parse_tool_attr_rejects_invalid_activity_and_skill() -> TestResult {
        let cases = [
            (
                quote! { activity(domain = "filesystem", verb = "read", effect = "observes") },
                "unknown activity `effect` value \"observes\"",
            ),
            (
                quote! {
                    activity(domain = "filesystem", verb = "read", effect = "observe"),
                    activity(domain = "filesystem", verb = "edit", effect = "mutate"),
                },
                "duplicate `activity` key",
            ),
            (
                quote! { activity(domain = "filesystem", domain = "fs", verb = "read", effect = "observe") },
                "duplicate key inside `activity(...)`",
            ),
            (
                quote! { activity(domain = "filesystem", effect = "observe") },
                "requires `verb",
            ),
            (
                quote! { activity(domain = "filesystem", verb = "read") },
                "requires `effect",
            ),
            (
                quote! { activity(domain = "filesystem", verb = "read", effect = "observe", key = "path") },
                "unsupported `activity` key",
            ),
            (
                quote! { activity(domain = "", verb = "read", effect = "observe") },
                "not a valid activity vocabulary word",
            ),
            (
                quote! { activity(domain = "File System", verb = "read", effect = "observe") },
                "not a valid activity vocabulary word",
            ),
            (
                quote! { activity(domain = "filesystem", verb = "read", resource = "not a field", effect = "observe") },
                "`resource = \"not a field\"` is not a valid field identifier",
            ),
            (quote! { activity = "filesystem.read" }, ""),
            (
                quote! { skill = "Fsread_Tools" },
                "is not a valid skill name",
            ),
            (quote! { skill = "" }, "is not a valid skill name"),
            (
                quote! { skill = "fsread-tools", skill = "sys-tools" },
                "duplicate `skill` key",
            ),
        ];
        for (tokens, expected) in cases {
            let Err(error) = parse_tool_attr(tokens.clone()) else {
                return Err(TestError::Unexpected(format!(
                    "`{tokens}` must be a macro diagnostic"
                )));
            };
            let message = error.to_string();
            assert!(
                message.contains(expected),
                "`{tokens}`: expected {expected:?} in {message:?}"
            );
        }
        Ok(())
    }

    /// Mit `activity(...)` und `skill` entstehen beide Consts samt Prüffunktion
    /// für das `resource`-Feld; der Prolog und `spec()` bleiben unverändert.
    #[test]
    fn test_expand_tool_fn_emits_activity_skill_and_resource_check() -> TestResult {
        let plain = expand_tool_fn(
            sample_fn(),
            parse_tool_attr(quote! { name = "http.fetch", permission = "read_workspace" })
                .map_err(ctx("parses"))?,
        )
        .map_err(ctx("expands"))?
        .to_string();
        let annotated = expand_tool_fn(
            sample_fn(),
            parse_tool_attr(quote! {
                name = "http.fetch",
                permission = "read_workspace",
                activity(domain = "network", verb = "fetch", resource = "url", effect = "communicate"),
                skill = "web-tools",
            })
            .map_err(ctx("parses"))?,
        )
        .map_err(ctx("expands"))?
        .to_string();

        assert!(annotated.contains(
            "ACTIVITY : :: core :: option :: Option < :: harw_tools :: ActivityDescriptor > = \
             :: core :: option :: Option :: Some (:: harw_tools :: ActivityDescriptor :: new \
             (\"network\" , \"fetch\" , :: core :: option :: Option :: Some (\"url\") , \
             :: harw_tools :: Effect :: Communicate ,))"
        ));
        assert!(annotated.contains(
            "SKILL : :: core :: option :: Option < & 'static str > = :: core :: option :: \
             Option :: Some (\"web-tools\")"
        ));
        assert!(annotated.contains(
            "fn __harw_activity_resource_is_an_args_field (args : & FetchPageArgs) { let _ = \
             & args . url ; }"
        ));
        assert!(plain.contains(
            "ACTIVITY : :: core :: option :: Option < :: harw_tools :: ActivityDescriptor > = \
             :: core :: option :: Option :: None"
        ));
        assert!(plain.contains(
            "SKILL : :: core :: option :: Option < & 'static str > = :: core :: option :: \
             Option :: None"
        ));
        assert!(!plain.contains("__harw_activity_resource_is_an_args_field"));

        // Prolog, Deserialisierung, Ausführung und `spec()` sind identisch.
        let body = |expanded: &str| -> TestResult<String> {
            let start = expanded
                .find("pub fn spec ()")
                .ok_or(TestError::Missing("spec()"))?;
            Ok(expanded[start..].to_owned())
        };
        assert_eq!(body(&plain)?, body(&annotated)?);
        Ok(())
    }

    /// Ohne `resource` gibt es keine Feldprüfung und `resource_field` ist `None`.
    #[test]
    fn test_expand_tool_fn_activity_without_resource_has_no_field_check() -> TestResult {
        let expanded = expand_tool_fn(
            sample_fn(),
            parse_tool_attr(quote! { activity(domain = "job", verb = "list", effect = "observe") })
                .map_err(ctx("parses"))?,
        )
        .map_err(ctx("expands"))?
        .to_string();
        assert!(expanded.contains(
            "ActivityDescriptor :: new (\"job\" , \"list\" , :: core :: option :: Option :: \
             None , :: harw_tools :: Effect :: Observe ,)"
        ));
        assert!(!expanded.contains("__harw_activity_resource_is_an_args_field"));
        Ok(())
    }

    // ---------------------------------------------------------------------
    // expand_tool_fn
    // ---------------------------------------------------------------------

    /// Der Permission-Prolog steht vor der Deserialisierung der Argumente.
    #[test]
    fn test_expand_tool_fn_checks_permission_before_deserialization() -> TestResult {
        let attr =
            parse_tool_attr(quote! { permission = "read_workspace" }).map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(sample_fn(), attr)
            .map_err(ctx("a permission-guarded tool must expand"))?
            .to_string();

        let guard = expanded
            .find("require_permission")
            .ok_or(TestError::Missing(
                "expansion must contain the permission prologue",
            ))?;
        let deserialize = expanded.find("from_value").ok_or(TestError::Missing(
            "expansion must still deserialize the arguments",
        ))?;

        assert!(
            guard < deserialize,
            "the permission guard must run before model-controlled arguments are parsed"
        );
        assert!(expanded.contains("Permission :: ReadWorkspace"));
        assert!(expanded.contains("PARALLEL_SAFE : bool = false"));
        Ok(())
    }

    /// Ohne `permission` wird kein Prolog erzeugt und `PERMISSION` ist `None`.
    #[test]
    fn test_expand_tool_fn_without_permission_emits_no_prologue() -> TestResult {
        let attr = parse_tool_attr(quote! { description = "plain" }).map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(sample_fn(), attr)
            .map_err(ctx("an unguarded tool must still expand"))?
            .to_string();

        assert!(!expanded.contains("require_permission"));
        assert!(expanded.contains("PERMISSION : :: core :: option :: Option"));
        assert!(expanded.contains(":: core :: option :: Option :: None"));
        Ok(())
    }

    /// Der Host-Prolog liegt nach der Deserialisierung und bricht bei einem
    /// nicht extrahierbaren Host ab, statt einen leeren Host weiterzureichen.
    #[test]
    fn test_expand_tool_fn_host_prologue_is_fail_closed() -> TestResult {
        let attr = parse_tool_attr(quote! {
            permission = "network_access",
            host_from = "url",
        })
        .map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(sample_fn(), attr)
            .map_err(ctx("a host-guarded tool must expand"))?
            .to_string();

        let deserialize = expanded
            .find("from_value")
            .ok_or(TestError::Missing("deserialization"))?;
        let host = expanded
            .find("host_from_url")
            .ok_or(TestError::Missing("expansion must extract the host"))?;
        let guard = expanded
            .find("require_host_access")
            .ok_or(TestError::Missing("expansion must check host access"))?;

        assert!(deserialize < host, "the host is read out of the arguments");
        assert!(host < guard, "extraction precedes the scope check");
        assert!(
            !expanded.contains("unwrap_or_default"),
            "an unparseable URL must not silently become an empty host"
        );
        assert!(
            expanded.contains("keinen extrahierbaren Hostnamen"),
            "an unparseable URL must return an explicit error"
        );
        assert!(expanded.contains("args . url"));
        Ok(())
    }

    /// `spec()` überschreibt Name und Beschreibung aus den Consts, damit
    /// `tools()` und `executor(name)` nicht auseinanderlaufen können.
    #[test]
    fn test_expand_tool_fn_spec_overrides_name_and_description() -> TestResult {
        let attr = parse_tool_attr(quote! {
            name = "http.fetch",
            description = "Fetches a page",
        })
        .map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(sample_fn(), attr)
            .map_err(ctx("expands"))?
            .to_string();

        assert!(expanded.contains("const NAME"));
        assert!(expanded.contains("\"http.fetch\""));
        assert!(expanded.contains("< FetchPageArgs > :: tool_spec ()"));
        assert!(
            expanded
                .contains("__function . name = :: harw_tools :: ToolName :: new (Self :: NAME)")
        );
        assert!(expanded.contains("__function . description"));
        Ok(())
    }

    /// `state` und `schema_from` werden gelesen.
    #[test]
    fn test_parse_tool_attr_reads_state_and_schema_from() -> TestResult {
        let attr = parse_tool_attr(quote! {
            state = std::sync::Arc<Store>,
            schema_from = specs::fetch_spec,
        })
        .map_err(ctx("state and schema_from must parse"))?;

        assert!(attr.state.is_some());
        assert!(attr.schema_from.is_some());
        Ok(())
    }

    /// Ohne beide Schlüssel bleibt das bisherige Verhalten unverändert.
    #[test]
    fn test_parse_tool_attr_state_and_schema_from_default_to_none() -> TestResult {
        let attr = parse_tool_attr(quote! { name = "x" }).map_err(ctx("parses"))?;

        assert!(attr.state.is_none());
        assert!(attr.schema_from.is_none());
        Ok(())
    }

    /// Doppelte `state`-/`schema_from`-Schlüssel sind ein Fehler.
    #[test]
    fn test_parse_tool_attr_rejects_duplicate_state_and_schema_from() -> TestResult {
        for tokens in [
            quote! { state = u8, state = u16 },
            quote! { schema_from = a, schema_from = b },
        ] {
            let Err(error) = parse_tool_attr(tokens) else {
                return Err(TestError::Unexpected(
                    "duplicate keys must be rejected".to_owned(),
                ));
            };
            assert!(error.to_string().contains("duplicate"));
        }
        Ok(())
    }

    /// Mit `state` bekommt der Wrapper ein Feld, `new(state)` und reicht
    /// `&self.state` als erstes Argument durch; `Default`/`Copy` entfallen.
    #[test]
    fn test_expand_tool_fn_with_state_builds_stateful_wrapper() -> TestResult {
        let func: ItemFn = syn::parse_quote! {
            async fn fetch_page(
                store: &Store,
                context: &ToolExecutionContext,
                args: FetchPageArgs,
            ) -> Result<ToolOutput, ToolsError> {
                let _ = (store, context, args);
                Ok(ToolOutput::text("ok"))
            }
        };
        let attr = parse_tool_attr(quote! { state = Store }).map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(func, attr)
            .map_err(ctx("a stateful tool must expand"))?
            .to_string();

        assert!(expanded.contains("pub struct FetchPageTool { state : Store , }"));
        assert!(expanded.contains("pub fn new (state : Store) -> Self"));
        assert!(expanded.contains("fetch_page (& self . state , context , args)"));
        assert!(!expanded.contains(":: core :: default :: Default"));
        assert!(!expanded.contains(":: core :: marker :: Copy"));
        Ok(())
    }

    /// Mit `state` ist eine Funktion ohne Zustands-Argument ein Fehler.
    #[test]
    fn test_expand_tool_fn_with_state_requires_state_argument() -> TestResult {
        let attr = parse_tool_attr(quote! { state = Store }).map_err(ctx("parses"))?;
        let Err(error) = expand_tool_fn(sample_fn(), attr) else {
            return Err(TestError::Unexpected(
                "two-argument fn must be rejected when `state` is set".to_owned(),
            ));
        };
        assert!(error.to_string().contains("state: &State"));
        Ok(())
    }

    /// Der Zustand muss als Verweis übergeben werden.
    #[test]
    fn test_expand_tool_fn_with_state_rejects_by_value_state() -> TestResult {
        let func: ItemFn = syn::parse_quote! {
            async fn fetch_page(
                store: Store,
                context: &ToolExecutionContext,
                args: FetchPageArgs,
            ) -> Result<ToolOutput, ToolsError> {
                let _ = (store, context, args);
                Ok(ToolOutput::text("ok"))
            }
        };
        let attr = parse_tool_attr(quote! { state = Store }).map_err(ctx("parses"))?;
        let Err(error) = expand_tool_fn(func, attr) else {
            return Err(TestError::Unexpected(
                "by-value state must be rejected".to_owned(),
            ));
        };
        assert!(error.to_string().contains("reference to the state"));
        Ok(())
    }

    /// Ohne `state` bleibt der Wrapper die bisherige Unit-Struktur.
    #[test]
    fn test_expand_tool_fn_without_state_keeps_unit_wrapper() -> TestResult {
        let attr = parse_tool_attr(quote! {}).map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(sample_fn(), attr)
            .map_err(ctx("expands"))?
            .to_string();

        assert!(expanded.contains("pub struct FetchPageTool ;"));
        assert!(expanded.contains(":: core :: default :: Default"));
        assert!(expanded.contains("fetch_page (context , args)"));
        Ok(())
    }

    /// `schema_from` ersetzt `Args::tool_spec()`, Name/Beschreibung werden
    /// weiterhin aus den Consts überschrieben.
    #[test]
    fn test_expand_tool_fn_schema_from_replaces_derived_spec() -> TestResult {
        let attr =
            parse_tool_attr(quote! { schema_from = specs::fetch_spec }).map_err(ctx("parses"))?;
        let expanded = expand_tool_fn(sample_fn(), attr)
            .map_err(ctx("expands"))?
            .to_string();

        assert!(expanded.contains("match specs :: fetch_spec ()"));
        assert!(!expanded.contains("tool_spec"));
        assert!(expanded.contains("__function . name = :: harw_tools :: ToolName :: new"));
        Ok(())
    }

    /// Nicht-`async fn` bleibt ein Makro-Fehler.
    #[test]
    fn test_expand_tool_fn_rejects_sync_functions() -> TestResult {
        let func: ItemFn = syn::parse_quote! {
            fn fetch_page(context: &ToolExecutionContext, args: FetchPageArgs) -> u8 { 0 }
        };
        let attr = parse_tool_attr(quote! {}).map_err(ctx("parses"))?;
        let Err(error) = expand_tool_fn(func, attr) else {
            return Err(TestError::Unexpected(
                "sync functions must be rejected".to_owned(),
            ));
        };
        assert!(error.to_string().contains("async fn"));
        Ok(())
    }

    #[test]
    fn schema_for_type_emits_supported_literal_defaults() -> TestResult {
        let cases: Vec<(Type, syn::Expr, &str)> = vec![
            (syn::parse_quote!(u8), syn::parse_quote!(10), "json ! (10)"),
            (
                syn::parse_quote!(bool),
                syn::parse_quote!(false),
                "json ! (false)",
            ),
            (
                syn::parse_quote!(Vec<String>),
                syn::parse_quote!(["fast", "safe"]),
                "json ! ([\"fast\" , \"safe\"])",
            ),
        ];

        for (ty, default, expected_default) in cases {
            let (schema, optional) = schema_for_type(&ty, None, Some(&default))
                .map_err(ctx("supported field type must generate a schema"))?;
            let schema = schema.to_string();

            assert!(!optional);
            assert!(schema.contains("default : :: core :: option :: Option :: Some"));
            assert!(schema.contains(":: harw_tools :: serde_json :: json !"));
            assert!(schema.contains(expected_default), "schema was: {schema}");
        }
        Ok(())
    }

    #[test]
    fn option_field_default_is_emitted_and_not_required() -> TestResult {
        let input: DeriveInput = syn::parse_quote! {
            struct SearchArgs {
                required: String,
                #[tool(default = 25)]
                page_size: Option<u8>,
            }
        };

        let expanded = expand_tool(&input)
            .map_err(ctx("supported tool arguments must expand"))?
            .to_string();

        assert!(expanded.contains(
            "default : :: core :: option :: Option :: Some (:: harw_tools :: serde_json :: json ! (25))"
        ));
        assert!(expanded.contains(":: std :: vec ! [\"required\" . to_string ()]"));
        Ok(())
    }

    #[test]
    fn rejects_default_expressions_that_cannot_be_serialized_safely() -> TestResult {
        let field: syn::Field = syn::parse_quote! {
            #[tool(default = DEFAULT_PAGE_SIZE)]
            page_size: u8
        };

        let Err(error) = field_default(&field) else {
            return Err(TestError::Unexpected(
                "non-literal defaults must remain macro diagnostics".to_owned(),
            ));
        };
        assert_eq!(
            error.to_string(),
            "tool default must be a JSON-compatible literal expression"
        );
        Ok(())
    }
}
