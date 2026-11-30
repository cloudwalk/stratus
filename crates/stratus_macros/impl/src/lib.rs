// Panics in proc macros abort compilation with an error message, so they are safe to use here.
#![allow(clippy::panic)]

use proc_macro::TokenStream;
use quote::quote;
use syn::parse_macro_input;
use syn::Data;
use syn::DeriveInput;
use syn::Expr;
use syn::ExprLit;
use syn::ItemEnum;
use syn::Lit;
use syn::LitInt;
use syn::Meta;

mod fake_enum_variants;
mod variant_tags;

use variant_tags::tag_match_arms;
use variant_tags::variant_tags;
use variant_tags::VariantTag;

#[proc_macro_derive(FakeEnum, attributes(fake_enum))]
pub fn derive_fake_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as ItemEnum);
    fake_enum_variants::derive_fake_enum_impl(input)
}

#[proc_macro_derive(ErrorCode, attributes(error_code, major_error_code))]
pub fn derive_error_code(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive_error_code_impl(input).into()
}

fn derive_error_code_impl(input: DeriveInput) -> proc_macro2::TokenStream {
    let name = &input.ident;

    let Data::Enum(data_enum) = &input.data else {
        panic!("ErrorCode can only be derived for enums");
    };

    // Get the major error code if specified
    let major_error_code = input
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("major_error_code"))
        .and_then(|attr| {
            if let Meta::NameValue(meta) = &attr.meta {
                if let Expr::Lit(ExprLit { lit: Lit::Int(lit_int), .. }) = &meta.value {
                    lit_int.base10_parse::<i32>().ok()
                } else {
                    None
                }
            } else {
                None
            }
        })
        .unwrap_or(0);

    let mut tagged = Vec::new();
    let mut reverse_match_arms = Vec::new();

    for tag in variant_tags(data_enum, "error_code") {
        let ident = tag.ident;
        let Expr::Lit(ExprLit { lit: Lit::Int(lit_int), .. }) = &tag.value else {
            panic!("error_code attribute must be an integer literal for variant {ident}");
        };
        let error_code = match lit_int.base10_parse::<i32>() {
            Ok(code) => code + major_error_code,
            Err(_) => panic!("error_code must fit in i32 for variant {ident}"),
        };

        reverse_match_arms.push(quote! { #error_code => Some(stringify!(#ident)) });

        tagged.push(VariantTag {
            ident,
            fields: tag.fields,
            cfg_attrs: tag.cfg_attrs,
            value: Expr::Lit(ExprLit {
                attrs: Vec::new(),
                lit: Lit::Int(LitInt::new(&error_code.to_string(), proc_macro2::Span::call_site())),
            }),
        });
    }

    let match_arms = tag_match_arms(name, &tagged);

    let expanded = quote! {
        impl ErrorCode for #name {
            fn error_code(&self) -> i32 {
                match self {
                    #match_arms
                }
            }

            fn str_repr_from_err_code(code: i32) -> Option<&'static str> {
                match code {
                    #(#reverse_match_arms),*,
                    _ => None
                }
            }
        }
    };

    expanded
}

/// Generates the `HasRegistrationKind` impl mapping each variant to the value of its
/// `#[kind(<expr>)]` attribute.
#[proc_macro_derive(RegistrationKind, attributes(kind))]
pub fn derive_registration_kind(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    derive_registration_kind_impl(input).into()
}

fn derive_registration_kind_impl(input: DeriveInput) -> proc_macro2::TokenStream {
    let name = &input.ident;

    let Data::Enum(data_enum) = &input.data else {
        panic!("RegistrationKind can only be derived for enums");
    };

    let tags = variant_tags(data_enum, "kind");
    let kind_type = shared_kind_type(&tags);
    let match_arms = tag_match_arms(name, &tags);

    quote! {
        impl ::stratus_macros::HasRegistrationKind for #name {
            type Kind = #kind_type;

            fn registration_kind(&self) -> Self::Kind {
                match self {
                    #match_arms
                }
            }
        }
    }
}

/// Type carried by the `#[kind(...)]` tags: the path prefix shared by every tag value, so a tag
/// like `RegistrationKind::Sync(handler)` carries the type `RegistrationKind`.
fn shared_kind_type(tags: &[VariantTag<'_>]) -> proc_macro2::TokenStream {
    let mut kind_paths = tags.iter().map(|tag| tag_value_type_path(&tag.value));
    let Some(first) = kind_paths.next() else {
        panic!("RegistrationKind derive requires at least one variant");
    };
    let first_kind = quote! { #first }.to_string();

    for kind_path in kind_paths {
        let kind = quote! { #kind_path }.to_string();
        if kind != first_kind {
            panic!("#[kind(...)] tag values must share the same type path, found `{first_kind}` and `{kind}`");
        }
    }

    first_kind.parse().unwrap()
}

/// Path prefix of a `#[kind(...)]` tag value: the tag path minus its last segment, so
/// `RegistrationKind::Sync(handler)` yields `RegistrationKind`.
fn tag_value_type_path(expr: &Expr) -> syn::Path {
    let path = match expr {
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(expr_path) => &expr_path.path,
            _ => panic!("#[kind(...)] tag value must be a kind path or constructor call"),
        },
        Expr::Path(expr_path) => &expr_path.path,
        _ => panic!("#[kind(...)] tag value must be a kind path or constructor call"),
    };

    let mut segments = path.segments.clone();
    let last_ident = match segments.pop() {
        Some(pair) => pair.into_value().ident.clone(),
        None => panic!("a path always has at least one segment"),
    };
    match segments.pop() {
        Some(pair) => segments.push_value(pair.into_value()),
        None => panic!("#[kind(...)] tag value `{last_ident}` must carry a type path prefix"),
    }
    syn::Path {
        leading_colon: path.leading_colon,
        segments,
    }
}

#[cfg(test)]
mod tests {
    use quote::quote;

    use crate::derive_error_code_impl;
    use crate::derive_registration_kind_impl;

    #[test]
    fn test_derive_error_code() {
        let input = quote! {
            #[derive(ErrorCode)]
            #[major_error_code = 100]
            pub enum TestError {
                #[error_code = 3]
                First,
                #[error_code = 4]
                Second { field: String },
                #[error_code = 0]
                Third(u32),
            }
        };
        let input = syn::parse2(input).unwrap();

        let out = derive_error_code_impl(input);
        let expected = quote! {
            impl ErrorCode for TestError {
                fn error_code(&self) -> i32 {
                    match self {
                        TestError::First => 103,
                        TestError::Second { .. } => 104,
                        TestError::Third(..) => 100
                    }
                }

                fn str_repr_from_err_code(code: i32) -> Option<&'static str> {
                    match code {
                        103i32 => Some(stringify ! (First)),
                        104i32 => Some(stringify ! (Second)),
                        100i32 => Some(stringify ! (Third)),
                        _ => None
                    }
                }
            }
        };
        assert_eq!(out.to_string(), expected.to_string());
    }

    #[test]
    #[should_panic(expected = "Missing error_code attribute")]
    fn test_missing_error_code() {
        let input = quote! {
            #[derive(ErrorCode)]
            pub enum TestError {
                First,
            }
        };
        let input = syn::parse2(input).unwrap();

        let _out = derive_error_code_impl(input);
    }

    #[test]
    #[should_panic(expected = "ErrorCode can only be derived for enums")]
    fn test_non_enum() {
        let input = quote! {
            #[derive(ErrorCode)]
            pub struct TestError {
                field: String,
            }
        };
        let input = syn::parse2(input).unwrap();
        let _out = derive_error_code_impl(input);
    }

    #[test]
    fn test_derive_registration_kind() {
        let input = quote! {
            #[derive(RegistrationKind)]
            pub enum TestMethod {
                #[kind(RegistrationKind::sync_handler(first_handler))]
                First,
                #[cfg(feature = "dev")]
                #[kind(RegistrationKind::Blocking)]
                Second,
            }
        };
        let input = syn::parse2(input).unwrap();

        let out = derive_registration_kind_impl(input);
        let expected = quote! {
            impl ::stratus_macros::HasRegistrationKind for TestMethod {
                type Kind = RegistrationKind;

                fn registration_kind(&self) -> Self::Kind {
                    match self {
                        TestMethod::First => RegistrationKind::sync_handler(first_handler),
                        #[cfg(feature = "dev")]
                        TestMethod::Second => RegistrationKind::Blocking
                    }
                }
            }
        };
        assert_eq!(out.to_string(), expected.to_string());
    }

    #[test]
    #[should_panic(expected = "must share the same type path")]
    fn test_registration_kind_mixed_type_paths() {
        let input = quote! {
            #[derive(RegistrationKind)]
            pub enum TestMethod {
                #[kind(RegistrationKind::sync_handler(first_handler))]
                First,
                #[kind(OtherKind::Async(second_handler))]
                Second,
            }
        };
        let input = syn::parse2(input).unwrap();
        let _out = derive_registration_kind_impl(input);
    }

    #[test]
    #[should_panic(expected = "must carry a type path prefix")]
    fn test_registration_kind_missing_type_prefix() {
        let input = quote! {
            #[derive(RegistrationKind)]
            pub enum TestMethod {
                #[kind(Sync(first_handler))]
                First,
            }
        };
        let input = syn::parse2(input).unwrap();
        let _out = derive_registration_kind_impl(input);
    }
}
