use proc_macro2::TokenStream;
use quote::quote;
use syn::Attribute;
use syn::DataEnum;
use syn::Expr;
use syn::Fields;
use syn::Ident;
use syn::Meta;

/// A `#[<attr>(<expr>)]` tag on one enum variant.
pub struct VariantTag<'a> {
    pub ident: &'a Ident,
    pub fields: &'a Fields,
    pub cfg_attrs: Vec<&'a Attribute>,
    pub value: Expr,
}

/// Extracts the tag of every variant of `data_enum` under `attr`, panicking on any variant missing
/// the attribute. Both `#[<attr>(<expr>)]` and `#[<attr> = <expr>]` spellings are accepted.
pub fn variant_tags<'a>(data_enum: &'a DataEnum, attr: &str) -> Vec<VariantTag<'a>> {
    data_enum
        .variants
        .iter()
        .map(|variant| {
            let tag_attr = variant
                .attrs
                .iter()
                .find(|attribute| attribute.path().is_ident(attr))
                .unwrap_or_else(|| panic!("Missing {attr} attribute for variant {}", variant.ident));

            let value = match &tag_attr.meta {
                Meta::List(meta) => meta
                    .parse_args::<Expr>()
                    .unwrap_or_else(|err| panic!("Invalid {attr} attribute for variant {}: {err}", variant.ident)),
                Meta::NameValue(meta) => meta.value.clone(),
                Meta::Path(_) => panic!("Missing value in {attr} attribute for variant {}", variant.ident),
            };

            let cfg_attrs = variant.attrs.iter().filter(|attribute| attribute.path().is_ident("cfg")).collect();

            VariantTag {
                ident: &variant.ident,
                fields: &variant.fields,
                cfg_attrs,
                value,
            }
        })
        .collect()
}

/// Match arms mapping every variant to its tag value, with each arm carrying the variant's `cfg`
/// attributes so the arms compile under every feature combination.
pub fn tag_match_arms(enum_name: &Ident, tags: &[VariantTag<'_>]) -> TokenStream {
    let arms = tags.iter().map(|tag| {
        let ident = tag.ident;
        let value = &tag.value;
        let cfg_attrs = &tag.cfg_attrs;
        match tag.fields {
            Fields::Named(_) => quote! { #(#cfg_attrs)* #enum_name::#ident { .. } => #value },
            Fields::Unnamed(_) => quote! { #(#cfg_attrs)* #enum_name::#ident(..) => #value },
            Fields::Unit => quote! { #(#cfg_attrs)* #enum_name::#ident => #value },
        }
    });
    quote! { #(#arms),* }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_data_enum(input: proc_macro2::TokenStream) -> syn::DataEnum {
        let input: syn::DeriveInput = syn::parse2(input).unwrap();
        let syn::Data::Enum(data_enum) = input.data else {
            panic!("test input must be an enum");
        };
        data_enum
    }

    #[test]
    fn tags_both_attribute_spellings_and_cfg_passthrough() {
        let data_enum = parse_data_enum(quote! {
            enum Test {
                #[tag(Value::A)]
                First,
                #[cfg(feature = "dev")]
                #[tag = Value::B]
                Second,
                #[tag(Value::C)]
                Third(u32),
            }
        });

        let tags = variant_tags(&data_enum, "tag");
        assert_eq!(tags.len(), 3);
        assert_eq!(tags[0].ident, "First");

        let enum_name = syn::Ident::new("Test", proc_macro2::Span::call_site());
        let arms = tag_match_arms(&enum_name, &tags).to_string();
        assert!(arms.contains("Test :: First => Value :: A"));
        assert!(arms.contains("# [cfg (feature = \"dev\")] Test :: Second => Value :: B"));
        assert!(arms.contains("Test :: Third (..) => Value :: C"));
    }

    #[test]
    #[should_panic(expected = "Missing tag attribute for variant Second")]
    fn tags_missing_attribute() {
        let data_enum = parse_data_enum(quote! {
            enum Test {
                #[tag(Value::A)]
                First,
                Second,
            }
        });
        let _ = variant_tags(&data_enum, "tag");
    }

    #[test]
    #[should_panic(expected = "Invalid tag attribute for variant First")]
    fn tags_invalid_expression() {
        let data_enum = parse_data_enum(quote! {
            enum Test {
                #[tag(=>)]
                First,
            }
        });
        let _ = variant_tags(&data_enum, "tag");
    }
}
