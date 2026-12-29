// Included at crate root because a proc-macro entry point cannot live in a submodule.
// The integration harness includes the same parser without exporting a proc macro.

/// Declare first-party operations and a function returning their descriptor array.
///
/// Each operation exposes `node(step_id, inputs..., args...)` and `descriptor()`.
/// Input order and argument order are significant for Rust callers. Schema types
/// come from the sealed `::harw_python_core::PlanArg` trait. No adapter runs here.
///
/// ```text
/// harw_macros::py_operation! {
///     fn descriptors;
///     Filter {
///         id: "dataset.filter@1",
///         summary: "Keeps the rows that satisfy a condition.",
///         inputs: { data: Dataset },
///         args: { predicate: Expr },
///         output: Dataset,
///         effects: [ReadArtifact],
///         concurrency: IndependentInputs,
///     },
/// }
/// ```
///
/// Duplicate operation versions are rejected before code generation.
///
/// ```compile_fail
/// harw_macros::py_operation! {
///     fn descriptors;
///     A { id: "example.read@1", summary: "Read", inputs: { source: File },
///         args: {}, output: Dataset, effects: [ReadFile], concurrency: Serial },
///     B { id: "example.read@1", summary: "Read", inputs: { source: File },
///         args: {}, output: Dataset, effects: [ReadFile], concurrency: Serial },
/// }
/// ```
///
/// Effects and concurrency have no defaults.
///
/// ```compile_fail
/// harw_macros::py_operation! {
///     fn descriptors;
///     A { id: "example.read@1", summary: "Read", inputs: { source: File },
///         args: {}, output: Dataset },
/// }
/// ```
///
/// An untyped JSON argument cannot supply a plan schema.
///
/// ```compile_fail
/// harw_macros::py_operation! {
///     fn descriptors;
///     A { id: "example.read@1", summary: "Read", inputs: { source: File },
///         args: { options: serde_json::Value }, output: Dataset,
///         effects: [ReadFile], concurrency: Serial },
/// }
/// ```
#[cfg(proc_macro)]
#[proc_macro]
pub fn py_operation(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    py_operation::expand(input.into())
        .unwrap_or_else(|error| error.into_compile_error())
        .into()
}

mod py_operation {
    use std::collections::BTreeSet;

    use proc_macro2::TokenStream;
    use quote::quote;
    use syn::ext::IdentExt;
    use syn::parse::{Parse, ParseStream};
    use syn::{Error, Ident, LitStr, Result, Token, braced, bracketed};

    struct Group {
        descriptors: Ident,
        operations: Vec<Declaration>,
    }

    struct Declaration {
        name: Ident,
        id: LitStr,
        summary: LitStr,
        inputs: Vec<Input>,
        args: Vec<Argument>,
        output: Ident,
        effects: Vec<Ident>,
        concurrency: Ident,
    }

    struct Input {
        name: Ident,
        kind: Ident,
    }

    struct Argument {
        name: Ident,
        ty: syn::TypePath,
    }

    impl Parse for Group {
        fn parse(input: ParseStream<'_>) -> Result<Self> {
            input.parse::<Token![fn]>()?;
            let descriptors: Ident = input.parse()?;
            input.parse::<Token![;]>()?;
            let mut ids = BTreeSet::new();
            let mut names = BTreeSet::from([descriptors.unraw().to_string()]);
            let mut operations = Vec::new();
            for entry in input.parse_terminated(Declaration::parse, Token![,])? {
                if !ids.insert(entry.id.value()) {
                    return Err(Error::new(entry.id.span(), "duplicate operation id"));
                }
                if !names.insert(entry.name.unraw().to_string()) {
                    return Err(Error::new(entry.name.span(), "duplicate operation name"));
                }
                operations.push(entry);
            }
            if operations.is_empty() {
                return Err(input.error("expected at least one operation"));
            }
            Ok(Self {
                descriptors,
                operations,
            })
        }
    }

    // Match OperationName, ArgName and OperationId in harw-python-core/src/ids.rs.
    // The generated code still calls the authoritative checked constructors.
    fn valid_name(value: &str) -> bool {
        value.len() <= 64
            && value.starts_with(|c: char| c.is_ascii_lowercase())
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    }

    fn check_id(id: &LitStr) -> Result<()> {
        let value = id.value();
        let Some((path, version)) = value.split_once('@') else {
            return Err(Error::new(id.span(), "expected versioned operation id"));
        };
        if path.len() > 128
            || !path.contains('.')
            || !path.split('.').all(valid_name)
            || version.starts_with('0')
            || !version.bytes().all(|b| b.is_ascii_digit())
            || version.parse::<u32>().is_err()
        {
            return Err(Error::new(id.span(), "invalid operation id or version"));
        }
        Ok(())
    }

    fn key(input: ParseStream<'_>, expected: &str) -> Result<()> {
        if input.is_empty() {
            return Err(input.error(format!("expected field {expected}")));
        }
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

    fn choice(input: ParseStream<'_>, allowed: &[&str]) -> Result<Ident> {
        let symbol = input.parse::<Ident>()?.unraw();
        if !allowed.iter().any(|name| symbol == *name) {
            return Err(Error::new(
                symbol.span(),
                format!("expected one of {}", allowed.join(", ")),
            ));
        }
        Ok(symbol)
    }

    impl Parse for Input {
        fn parse(input: ParseStream<'_>) -> Result<Self> {
            let name = input.parse()?;
            input.parse::<Token![:]>()?;
            let kind = choice(input, &["File", "Dataset"])?;
            Ok(Self { name, kind })
        }
    }

    fn is_column_list(path: &syn::Path) -> bool {
        if path.leading_colon.is_some() || path.segments.len() != 1 {
            return false;
        }
        let segment = &path.segments[0];
        let syn::PathArguments::AngleBracketed(list) = &segment.arguments else {
            return false;
        };
        segment.ident == "Vec"
            && list.args.len() == 1
            && matches!(&list.args[0], syn::GenericArgument::Type(syn::Type::Path(ty))
                if ty.qself.is_none() && ty.path.is_ident("ColumnName"))
    }

    impl Parse for Argument {
        fn parse(input: ParseStream<'_>) -> Result<Self> {
            let name = input.parse()?;
            input.parse::<Token![:]>()?;
            let ty: syn::TypePath = input.parse()?;
            // Keep the declaration language to named types and the one
            // supported collection. PlanArg supplies the actual schema.
            let simple = ty.path.get_ident().is_some_and(|ident| {
                !matches!(ident.unraw().to_string().as_str(), "Value" | "JsonValue")
            });
            if ty.qself.is_some() || !(simple || is_column_list(&ty.path)) {
                return Err(Error::new_spanned(ty, "unsupported argument schema"));
            }
            Ok(Self { name, ty })
        }
    }

    impl Parse for Declaration {
        fn parse(input: ParseStream<'_>) -> Result<Self> {
            let name = input.parse()?;
            let body;
            braced!(body in input);
            key(&body, "id")?;
            let id = body.parse()?;
            check_id(&id)?;
            body.parse::<Token![,]>()?;
            key(&body, "summary")?;
            let summary: LitStr = body.parse()?;
            if summary.value().trim().is_empty() {
                return Err(Error::new(summary.span(), "expected nonempty summary"));
            }
            body.parse::<Token![,]>()?;
            key(&body, "inputs")?;
            let receivers;
            braced!(receivers in body);
            let inputs: Vec<_> = receivers
                .parse_terminated(Input::parse, Token![,])?
                .into_iter()
                .collect();
            body.parse::<Token![,]>()?;
            key(&body, "args")?;
            let parameters;
            braced!(parameters in body);
            let args: Vec<_> = parameters
                .parse_terminated(Argument::parse, Token![,])?
                .into_iter()
                .collect();
            let mut fields = BTreeSet::new();
            let names = inputs
                .iter()
                .map(|i| &i.name)
                .chain(args.iter().map(|a| &a.name));
            for field in names {
                let wire = field.unraw().to_string();
                if !valid_name(&wire) || !fields.insert(wire) {
                    return Err(Error::new(field.span(), "invalid or duplicate parameter"));
                }
            }
            body.parse::<Token![,]>()?;
            key(&body, "output")?;
            let output = choice(&body, &["Dataset", "Artifact"])?;
            body.parse::<Token![,]>()?;
            key(&body, "effects")?;
            let list;
            bracketed!(list in body);
            let effects: Vec<_> = list
                .parse_terminated(
                    |s| choice(s, &["ReadFile", "ReadArtifact", "WriteArtifact", "Network"]),
                    Token![,],
                )?
                .into_iter()
                .collect();
            if effects.is_empty() {
                return Err(list.error("expected an explicit effect"));
            }
            let mut seen = BTreeSet::new();
            for effect in &effects {
                if !seen.insert(effect.unraw().to_string()) {
                    return Err(Error::new(effect.span(), "duplicate effect"));
                }
            }
            for receiver in &inputs {
                let required = if receiver.kind == "File" {
                    "ReadFile"
                } else {
                    "ReadArtifact"
                };
                if !seen.contains(required) {
                    return Err(Error::new(
                        receiver.kind.span(),
                        format!("input requires {required}"),
                    ));
                }
            }
            if output == "Artifact" && !seen.contains("WriteArtifact") {
                return Err(Error::new(output.span(), "output requires WriteArtifact"));
            }
            body.parse::<Token![,]>()?;
            key(&body, "concurrency")?;
            let concurrency = choice(&body, &["IndependentInputs", "Serial"])?;
            body.parse::<Option<Token![,]>>()?;
            if !body.is_empty() {
                return Err(body.error("unexpected operation field"));
            }
            Ok(Self {
                name,
                id,
                summary,
                inputs,
                args,
                output,
                effects,
                concurrency,
            })
        }
    }

    impl Declaration {
        fn emit(&self) -> TokenStream {
            let Self {
                name,
                id,
                summary,
                inputs,
                args,
                output,
                effects,
                concurrency,
            } = self;
            let core = quote!(::harw_python_core);
            let mut params = TokenStream::new();
            let mut steps = TokenStream::new();
            let mut input_specs = TokenStream::new();
            let mut arg_specs = TokenStream::new();
            for Input { name, kind } in inputs {
                let wire = name.unraw().to_string();
                let (ty, wrap) = if kind == "File" {
                    (quote!(#core::FileRef), quote!(#core::ValueRef::File))
                } else {
                    (quote!(#core::StepId), quote!(#core::ValueRef::Step))
                };
                params.extend(quote!(#name: #ty,));
                steps.extend(quote!(.with_input(#core::ArgName::try_new(#wire)?, #wrap(#name))?));
                input_specs.extend(quote! {
                    #core::InputSpec {
                        name: #core::ArgName::try_new(#wire)?,
                        accepts: [#core::ValueType::#kind].into(),
                        required: true,
                    },
                });
            }
            for Argument { name, ty } in args {
                let wire = name.unraw().to_string();
                params.extend(quote!(#name: #ty,));
                steps.extend(quote!(.with_arg(#core::ArgName::try_new(#wire)?, #name)?));
                arg_specs.extend(quote! {
                    #core::ArgSpec {
                        name: #core::ArgName::try_new(#wire)?,
                        ty: <#ty as #core::PlanArg>::TYPE,
                        required: true,
                    },
                });
            }
            quote! {
                #[doc = #summary]
                #[derive(Debug, Clone, Copy)]
                pub struct #name;

                impl #core::ReviewOperation for #name {
                    fn review_descriptor(&self) -> ::core::result::Result<
                        #core::OperationDescriptor, #core::PyError,
                    > {
                        Self::descriptor()
                    }
                }

                impl #name {
                    const ID: &'static str = #id;

                    /// Build one unchecked step without running it.
                    ///
                    /// # Errors
                    /// Returns a declaration error for an invalid id or parameter.
                    pub fn node(
                        __step: #core::StepId,
                        #params
                    ) -> ::core::result::Result<#core::PyNode, #core::PyError> {
                        ::core::result::Result::Ok(
                            #core::PyNode::new(__step, Self::ID.parse()?) #steps
                        )
                    }

                    /// Bind host-supplied implementation metadata to this exact operation.
                    /// No execution permission is conveyed by a registration.
                    ///
                    /// # Errors
                    /// Returns an error if the operation contract is invalid.
                    pub fn register_adapter(
                        owner: &impl #core::ReviewAdapterFor<Self>,
                    ) -> ::core::result::Result<#core::AdapterRegistration, #core::PyError> {
                        #core::AdapterRegistration::bind(Self, owner)
                    }

                    /// Describe the same operation for discovery and validation.
                    ///
                    /// # Errors
                    /// Returns an error if the declaration violates the core contract.
                    pub fn descriptor() -> ::core::result::Result<
                        #core::OperationDescriptor, #core::PyError
                    > {
                        let contract = #core::OperationContract::new(
                            Self::ID.parse()?,
                            [#input_specs],
                            [#arg_specs],
                            #core::ValueType::#output,
                            #core::EffectTemplate::new([#(#core::EffectKind::#effects),*]),
                            #core::ConcurrencyContract::#concurrency,
                        )?;
                        ::core::result::Result::Ok(
                            #core::OperationDescriptor::new(contract, #summary)
                        )
                    }
                }
            }
        }
    }

    pub(super) fn expand(tokens: TokenStream) -> Result<TokenStream> {
        let Group {
            descriptors,
            operations,
        } = syn::parse2(tokens)?;
        let count = operations.len();
        let definitions = operations.iter().map(Declaration::emit);
        let names: Vec<_> = operations.iter().map(|op| &op.name).collect();
        let registrations = quote::format_ident!("{}_adapters", descriptors.unraw());
        let declares = quote::format_ident!("{}_declares", descriptors.unraw());
        Ok(quote! {
            #(#definitions)*

            fn #declares(marker: ::core::any::TypeId) -> bool {
                [#(::core::any::TypeId::of::<#names>()),*].contains(&marker)
            }

            /// Require an explicit typed review provider for every declared operation.
            /// A partial installation can use individual register_adapter methods.
            ///
            /// # Errors
            /// Returns an error if a generated descriptor is invalid.
            pub fn #registrations(
                owner: &(impl #(::harw_python_core::ReviewAdapterFor<#names>)+*),
            ) -> ::core::result::Result<
                [::harw_python_core::AdapterRegistration; #count],
                ::harw_python_core::PyError,
            > {
                ::core::result::Result::Ok([#(#names::register_adapter(owner)?),*])
            }

            fn #descriptors() -> ::core::result::Result<
                [::harw_python_core::OperationDescriptor; #count],
                ::harw_python_core::PyError,
            > {
                ::core::result::Result::Ok([#(#names::descriptor()?),*])
            }
        })
    }
}
