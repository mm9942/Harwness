//! Syntax layer for py_operation! declarations. The consumer supplies the
//! lowering function so parsing requires neither a runtime nor an IR crate.

use std::collections::BTreeSet;

use proc_macro2::TokenStream;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{Error, Ident, LitStr, Result, Token, braced, bracketed};

pub(crate) struct Declaration {
    pub name: Ident,
    pub id: LitStr,
    pub input: Ident,
    pub args: Ident,
    pub output: Ident,
    pub effects: Vec<Ident>,
    pub concurrency: Ident,
    pub backend: Ident,
}

// Validate the entire declaration group before generating any code.
pub(crate) fn expand(
    tokens: TokenStream,
    lower: impl FnOnce(&[Declaration]) -> Result<TokenStream>,
) -> Result<TokenStream> {
    let group = syn::parse2::<Group>(tokens)?;
    lower(&group.0)
}

struct Group(Vec<Declaration>);

impl Parse for Group {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut declarations = Vec::new();
        for entry in input.parse_terminated(Declaration::parse, Token![,])? {
            if !ids.insert(entry.id.value()) {
                return Err(Error::new(entry.id.span(), "duplicate operation id"));
            }
            if !names.insert(entry.name.unraw().to_string()) {
                return Err(Error::new(entry.name.span(), "duplicate operation name"));
            }
            declarations.push(entry);
        }
        if declarations.is_empty() {
            return Err(input.error("expected at least one operation"));
        }
        Ok(Self(declarations))
    }
}

fn key(input: ParseStream<'_>, expected: &str) -> Result<()> {
    let field: Ident = input.parse()?;
    if field != expected {
        return Err(Error::new(
            field.span(),
            format!("expected field {expected}"),
        ));
    }
    input.parse::<Token![:]>()?;
    Ok(())
}

fn symbol(input: ParseStream<'_>, field: &str) -> Result<Ident> {
    key(input, field)?;
    let value = input.parse()?;
    input.parse::<Token![,]>()?;
    Ok(value)
}

impl Parse for Declaration {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let name = input.parse()?;
        let body;
        braced!(body in input);
        key(&body, "id")?;
        let id: LitStr = body.parse()?;
        let value = id.value();
        let Some((path, version)) = value.split_once('@') else {
            return Err(Error::new(id.span(), "expected versioned operation id"));
        };
        if path.split('.').any(str::is_empty)
            || path.chars().any(char::is_whitespace)
            || version.is_empty()
            || version.starts_with('0')
            || !version.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::new(id.span(), "invalid operation id or version"));
        }
        body.parse::<Token![,]>()?;
        let input = symbol(&body, "input")?;
        key(&body, "args")?;
        // A named schema is required. Reject arbitrary type syntax and
        // dynamic JSON. Concrete supported schemas are resolved by lowering.
        let args: Ident = body.parse()?;
        if !body.peek(Token![,])
            || matches!(args.unraw().to_string().as_str(), "Value" | "JsonValue")
        {
            return Err(Error::new(args.span(), "unsupported argument schema"));
        }
        body.parse::<Token![,]>()?;
        let output = symbol(&body, "output")?;
        key(&body, "effects")?;
        let list;
        bracketed!(list in body);
        let effects: Vec<Ident> = list
            .parse_terminated(|stream| stream.parse::<Ident>(), Token![,])?
            .into_iter()
            .collect();
        if effects.is_empty() {
            return Err(list.error("expected an explicit effect"));
        }
        body.parse::<Token![,]>()?;
        let concurrency = symbol(&body, "concurrency")?;
        key(&body, "backend")?;
        let backend = body.parse()?;
        body.parse::<Option<Token![,]>>()?;
        if !body.is_empty() {
            return Err(body.error("unexpected operation field"));
        }
        Ok(Self {
            name,
            id,
            input,
            args,
            output,
            effects,
            concurrency,
            backend,
        })
    }
}
