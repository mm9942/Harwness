//! `#[agent]`-Expansion.
//!
//! Bindet die native Eintrittsfunktion an genau ein versioniertes Artefakt.

use quote::quote;
use syn::LitStr;
use syn::parse::Parser;

#[derive(Debug, Default)]
pub(crate) struct AgentArgs {
    name: Option<LitStr>,
    role: Option<LitStr>,
    description: Option<LitStr>,
    artifact: Option<LitStr>,
    digest: Option<LitStr>,
}

pub(crate) fn parse_agent_args(attr: proc_macro2::TokenStream) -> syn::Result<AgentArgs> {
    let mut args = AgentArgs::default();
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            if args.name.is_some() {
                return Err(meta.error("duplicate `agent` attribute field `name`"));
            }
            args.name = Some(meta.value()?.parse()?);
            Ok(())
        } else if meta.path.is_ident("role") {
            if args.role.is_some() {
                return Err(meta.error("duplicate `agent` attribute field `role`"));
            }
            args.role = Some(meta.value()?.parse()?);
            Ok(())
        } else if meta.path.is_ident("artifact") || meta.path.is_ident("digest") {
            let slot = if meta.path.is_ident("artifact") {
                &mut args.artifact
            } else {
                &mut args.digest
            };
            if slot.is_some() {
                return Err(meta.error("duplicate `agent` artifact or digest"));
            }
            *slot = Some(meta.value()?.parse()?);
            Ok(())
        } else if meta.path.is_ident("description") {
            if args.description.is_some() {
                return Err(meta.error("duplicate `agent` attribute field `description`"));
            }
            args.description = Some(meta.value()?.parse()?);
            Ok(())
        } else {
            Err(meta.error(
                "unknown `agent` attribute field; expected `name`, `role`, `artifact`, `digest` or `description`",
            ))
        }
    });
    parser.parse2(attr)?;
    Ok(args)
}

pub(crate) fn expand_agent(
    item: syn::Item,
    args: AgentArgs,
) -> syn::Result<proc_macro2::TokenStream> {
    let syn::Item::Fn(mut function) = item else {
        return Err(syn::Error::new_spanned(item, "#[agent] may only be applied to a function"));
    };
    let sig = &function.sig;
    if !sig.inputs.is_empty() || sig.asyncness.is_some() || sig.unsafety.is_some()
        || sig.constness.is_some() || sig.abi.is_some() || !sig.generics.params.is_empty()
        || sig.variadic.is_some() || matches!(sig.output, syn::ReturnType::Default)
    {
        return Err(syn::Error::new_spanned(sig, "expected a safe fn() -> std::process::ExitCode"));
    }
    let required = |value: Option<LitStr>, key: &str| {
        value.filter(|value| !value.value().trim().is_empty()).ok_or_else(|| {
            syn::Error::new_spanned(sig, format!("missing or empty agent field `{key}`"))
        })
    };
    let name = required(args.name, "name")?;
    let role = required(args.role, "role")?;
    let artifact = required(args.artifact, "artifact")?;
    let digest = required(args.digest, "digest")?;
    if !matches!(role.value().as_str(), "user-interface" | "root-orchestrator"
        | "child-orchestrator" | "worker" | "uia-worker")
    {
        return Err(syn::Error::new_spanned(role, "unknown standalone agent role"));
    }
    if digest.value().len() != 64 || !digest.value().bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(syn::Error::new_spanned(digest, "expected a lowercase artifact digest"));
    }
    if let Some(description) = args.description {
        let description = required(Some(description), "description")?;
        function.attrs.push(syn::parse_quote!(#[doc = #description]));
    }
    let body = function.block;
    function.block = Box::new(syn::parse_quote!({
        let registration = ::harw_agent_artifact::NativeRegistration {
            id: #name,
            role: #role,
            version: ::core::env!("CARGO_PKG_VERSION"),
            digest: #digest,
        };
        registration.launch(::core::include_bytes!(#artifact), || #body)
    }));
    Ok(quote! { #function })
}

#[cfg(test)]
mod agent_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    #[test]
    fn accepts_supported_fields_once() -> TestResult {
        let args = parse_agent_args(quote! {
            name = "worker", role = "coding", description = "bounded task"
        })
        .map_err(ctx("supported agent fields should parse"))?;

        assert_eq!(
            args.name.as_ref().map(LitStr::value),
            Some("worker".to_owned())
        );
        assert_eq!(
            args.role.as_ref().map(LitStr::value),
            Some("coding".to_owned())
        );
        assert_eq!(
            args.description.as_ref().map(LitStr::value),
            Some("bounded task".to_owned())
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_field() -> TestResult {
        let Err(error) = parse_agent_args(quote!(model = "gpt-5")) else {
            return Err(TestError::Unexpected(
                "unknown agent fields must be rejected".to_owned(),
            ));
        };
        assert!(
            error
                .to_string()
                .contains("unknown `agent` attribute field")
        );
        Ok(())
    }

    #[test]
    fn rejects_duplicate_field() -> TestResult {
        let Err(error) = parse_agent_args(quote!(name = "one", name = "two")) else {
            return Err(TestError::Unexpected(
                "duplicate agent fields must be rejected".to_owned(),
            ));
        };
        assert!(
            error
                .to_string()
                .contains("duplicate `agent` attribute field `name`")
        );
        Ok(())
    }

    #[test]
    fn expansion_binds_the_entrypoint_and_rejects_incomplete_declarations() -> TestResult {
        let item: syn::Item = syn::parse_quote! {
            fn main() -> std::process::ExitCode { run() }
        };
        let args = parse_agent_args(quote! {
            name = "acme.agent.worker@1", role = "worker", artifact = "../agent.harwa",
            digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        }).map_err(ctx("parse binding"))?;
        let expanded = expand_agent(item.clone(), args).map_err(ctx("expand"))?;
        let parsed: syn::ItemFn = syn::parse2(expanded).map_err(ctx("parse expansion"))?;
        let Some(syn::Stmt::Expr(syn::Expr::MethodCall(call), None)) = parsed.block.stmts.last() else {
            return Err(TestError::Unexpected("missing registration call".into()));
        };
        assert_eq!(call.method, "launch");
        assert_eq!(call.args.len(), 2);
        assert!(expand_agent(item, AgentArgs::default()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_non_function_items() -> TestResult {
        let item: syn::Item = syn::parse_quote!(
            struct Worker;
        );
        let Err(error) = expand_agent(item, AgentArgs::default()) else {
            return Err(TestError::Unexpected(
                "agent must only annotate functions".to_owned(),
            ));
        };
        assert_eq!(
            error.to_string(),
            "#[agent] may only be applied to a function"
        );
        Ok(())
    }
}
