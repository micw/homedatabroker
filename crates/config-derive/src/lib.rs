//! Generate typed field reads; all input handling stays in `hdb-config`.

use std::collections::HashSet;

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, Error, Expr, Field, Fields, LitStr, Result, parse_macro_input};

#[proc_macro_derive(Config, attributes(config))]
pub fn derive_config(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand(input: DeriveInput) -> Result<TokenStream> {
    let name = &input.ident;
    if let Some(attr) = input
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("config"))
    {
        return Err(Error::new_spanned(
            attr,
            "config attributes belong on fields",
        ));
    }
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            input.generics,
            "Config requires a concrete struct",
        ));
    }
    let where_clause = input.generics.where_clause;
    let Data::Struct(syn::DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = input.data
    else {
        return Err(Error::new_spanned(
            name,
            "Config requires a struct with named fields",
        ));
    };

    let mut names = HashSet::new();
    let mut reads = Vec::new();
    let mut members = Vec::new();
    // Keep generated locals out of the scope of user-provided default expressions.
    let span = Span::mixed_site();
    for (index, field) in fields.named.iter().enumerate() {
        let ident = field.ident.as_ref().expect("named field");
        let ty = &field.ty;
        let options = FieldOptions::parse(field)?;
        let key = options
            .rename
            .unwrap_or_else(|| LitStr::new(&camel_case(&ident.unraw().to_string()), ident.span()));
        if !names.insert(key.value()) {
            return Err(Error::new_spanned(
                &key,
                format!("duplicate config field `{}`", key.value()),
            ));
        }

        let local = format_ident!("__hdb_field_{index}", span = span);
        let read = if let Some(default) = options.default {
            quote_spanned!(span=> __hdb_fields.read_or::<#ty>(#key, __hdb_errors, || #default))
        } else if options.non_empty {
            quote_spanned!(span=> __hdb_fields.non_empty::<#ty>(#key, __hdb_errors))
        } else {
            quote_spanned!(span=> __hdb_fields.read::<#ty>(#key, __hdb_errors))
        };
        reads.push(quote!(let #local = #read;));
        // Delay `?` until every field and all unknown keys have been checked.
        members.push(quote!(#ident: #local?));
    }

    Ok(quote_spanned! {span=>
        impl ::hdb_config::Config for #name #where_clause {
            fn decode(
                __hdb_cursor: ::hdb_config::Cursor<'_>,
                __hdb_errors: &mut ::hdb_config::Errors,
            ) -> ::core::option::Option<Self> {
                <Self as ::hdb_config::Record>::decode_fields(
                    __hdb_cursor.fields(__hdb_errors)?, __hdb_errors,
                )
            }
        }

        impl ::hdb_config::Record for #name #where_clause {
            fn decode_fields(
                mut __hdb_fields: ::hdb_config::Fields<'_>,
                __hdb_errors: &mut ::hdb_config::Errors,
            ) -> ::core::option::Option<Self> {
                #(#reads)*
                __hdb_fields.finish(__hdb_errors);
                ::core::option::Option::Some(Self { #(#members),* })
            }
        }
    })
}

#[derive(Default)]
struct FieldOptions {
    rename: Option<LitStr>,
    default: Option<Expr>,
    non_empty: bool,
}

impl FieldOptions {
    fn parse(field: &Field) -> Result<Self> {
        let mut options = Self::default();
        for attr in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("config"))
        {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    if options.rename.is_some() {
                        return Err(meta.error("duplicate rename"));
                    }
                    options.rename = Some(meta.value()?.parse()?);
                } else if meta.path.is_ident("default") {
                    if options.default.is_some() {
                        return Err(meta.error("duplicate default"));
                    }
                    options.default = Some(meta.value()?.parse()?);
                } else if meta.path.is_ident("non_empty") {
                    if options.non_empty {
                        return Err(meta.error("duplicate non_empty"));
                    }
                    options.non_empty = true;
                } else {
                    return Err(meta
                        .error("unknown config attribute; expected rename, default or non_empty"));
                }
                if options.non_empty && options.default.is_some() {
                    return Err(meta.error("non_empty and default cannot be combined"));
                }
                Ok(())
            })?;
        }
        Ok(options)
    }
}

fn camel_case(name: &str) -> String {
    let mut key = String::new();
    let mut capitalize = false;
    for ch in name.chars() {
        if ch == '_' {
            capitalize = !key.is_empty();
        } else if capitalize {
            key.extend(ch.to_uppercase());
            capitalize = false;
        } else {
            key.push(ch);
        }
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_collisions_after_external_name_conversion() {
        for (field, key) in [("min_value", "minValue"), ("r#type", "type")] {
            let input = format!(
                r#"struct S {{ {field}: String, #[config(rename = "{key}")] other: String }}"#
            );
            let err = expand(syn::parse_str(&input).unwrap()).unwrap_err();
            assert_eq!(err.to_string(), format!("duplicate config field `{key}`"));
        }
    }

    #[test]
    fn validates_options_across_attributes() {
        for attrs in [
            "#[config(default = make())] #[config(non_empty)]",
            "#[config(non_empty, default = make())]",
            r#"#[config(rename = "a")] #[config(rename = "b")]"#,
            "#[config(nonempty)]",
        ] {
            let input = format!("struct S {{ {attrs} id: String }}");
            assert!(expand(syn::parse_str(&input).unwrap()).is_err(), "{attrs}");
        }
    }
}
