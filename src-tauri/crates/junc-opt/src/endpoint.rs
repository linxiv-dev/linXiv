use quote::quote;
use syn::{DeriveInput, Field, LitStr, Token, parse::Result};

use crate::attrs::{is_type, is_vec, named_fields, refuse_attr, serde_metas, wire_name};
use crate::op::OpArg;

// ---------------------------------------------------------------------------
// HTTP side: derive the method, URL, headers and body of a request.
//
// The struct needs `#[endpoint("/path")]`, and the crate using the derive
// must have an `ApiCommand` trait in scope.
//
// Keys: `host = "https://..."` goes before the path, `reply = Type` is the
// associated type `Reply` (default `()`). The path may end in a fixed `?key=value`.
// Fields: `{name}` / `{name..}` fill the path, `#[header("Name")]` is a header,
// the rest are pairs, named as serde names them. A `Vec` repeats its pair (or
// header), an `Option` that is `None` has none.
// ---------------------------------------------------------------------------

// Which HTTP method a derive stands for. GET puts the fields in the URL,
// POST puts them in the body.
pub(crate) enum Method {
    Get,
    Post,
}

// Shared by both derives. Unlike an attribute macro, a derive can't change the
// struct it's attached to: whatever it returns is added *next to* the struct.
pub(crate) fn derive_api(input: &DeriveInput, method: Method) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;

    // `#[endpoint("/users/{id}")]`, optionally with the method spelled out
    let endpoint = Endpoint::find(input, "endpoint")?;
    let (mut host, mut reply) = (quote! { "" }, quote! { () });
    for arg in &endpoint.args {
        match arg {
            OpArg::Key(key, value) if key == "host" => host = quote! { #value },
            OpArg::Key(key, value) if key == "reply" => reply = quote! { #value },
            _ => {
                return Err(syn::Error::new_spanned(
                    &endpoint.path,
                    "#[endpoint] takes only METHOD \"/path\", host = \"..\", reply = Type",
                ));
            }
        }
    }
    let derived = match method {
        Method::Get => "GET",
        Method::Post => "POST",
    };
    if let Some(m) = &endpoint.method
        && m != derived
    {
        return Err(syn::Error::new_spanned(
            m,
            format!("this is a {derived} derive"),
        ));
    }
    let fields = named_fields(input)?;
    let path_fields = endpoint.bind(&fields)?;

    // `{name}` segments are filled from the field of the same name; only a
    // `{name..}` keeps its slashes
    let path = endpoint.path.value();
    let url_args = path_fields
        .iter()
        .zip(&endpoint.params)
        .map(|(f, (_, seg))| {
            let ident = &f.ident;
            let keep = if seg.ends_with("..}") { "/" } else { "" };
            quote! { encode(&self.#ident, concat!("-._~!$&'()*+,;=:@", #keep)) }
        });
    let url_fmt = endpoint
        .params
        .iter()
        .fold(path.clone(), |p, (_, seg)| p.replace(seg, "{}"));
    let url = quote! { format!(concat!("{}", #url_fmt), #host, #(#url_args),*) };

    // One `key=value` pair or header per remaining field.
    let (mut pairs, mut headers) = (Vec::new(), Vec::new());
    for field in &fields {
        let in_path = path_fields.iter().any(|p| p.ident == field.ident);
        let header = field.attrs.iter().find(|a| a.path().is_ident("header"));
        for meta in serde_metas(&field.attrs)? {
            if !meta.path().is_ident("rename") || in_path || header.is_some() {
                return Err(syn::Error::new_spanned(
                    &meta,
                    "a request reads only `rename`, of a pair",
                ));
            }
        }
        if in_path {
            refuse_attr(&field.attrs, "header", "the path takes this field")?;
            continue;
        }
        let ident = field.ident.as_ref().unwrap();
        let key = wire_name(input, field)?;
        let push = match header {
            Some(attr) => {
                let key: LitStr = attr.parse_args()?;
                quote! { headers.push((#key, value.to_string())); }
            }
            None => quote! { params.push(format!("{}={}", form(#key), form(value))); },
        };
        let each = if is_vec(&field.ty) || is_type(&field.ty, "Option") {
            quote! { for value in &self.#ident { #push } }
        } else {
            quote! { { let value = &self.#ident; #push } }
        };
        match header {
            Some(_) => headers.push(each),
            None => pairs.push(each),
        }
    }

    // `#( ... )*` repeats its contents once per field
    let params = quote! {
        {
            #[allow(unused_mut)]
            let mut params: Vec<String> = Vec::new();
            #(#pairs)*
            params.join("&")
        }
    };

    let joint = if path.contains('?') { "&" } else { "?" };
    let body = match method {
        Method::Get => quote! {
            fn method(&self) -> &'static str { "GET" }
            fn url(&self) -> String {
                let params = #params;
                let joint = if params.is_empty() { "" } else { #joint };
                format!("{}{}{}", #url, joint, params)
            }
            fn body(&self) -> Option<String> { None }
        },
        Method::Post => quote! {
            fn method(&self) -> &'static str { "POST" }
            fn url(&self) -> String { #url }
            fn body(&self) -> Option<String> { Some(#params) }
        },
    };

    // The trait itself can't live in this crate (a proc-macro crate may only
    // export macros), so whoever uses the derive must have `ApiCommand` in scope.
    let (generics, ty_generics, bounds) = input.generics.split_for_impl();
    Ok(quote! {
        const _: () = {
            #[allow(unused)]
            fn encode(value: impl ToString, keep: &str) -> String {
                let encode = |b: u8| match b as char {
                    c if c.is_ascii_alphanumeric() || keep.contains(c) => c.to_string(),
                    _ => format!("%{b:02X}"),
                };
                value.to_string().bytes().map(encode).collect()
            }
            #[allow(unused)]
            fn form(value: impl ToString) -> String {
                encode(value, "*-._ ").replace(' ', "+")
            }
            impl #generics ApiCommand for #name #ty_generics #bounds {
                type Reply = #reply;
                #body
                fn headers(&self) -> Vec<(&'static str, String)> {
                    #[allow(unused_mut)]
                    let mut headers = Vec::new();
                    #(#headers)*
                    headers
                }
            }
        };
    })
}

// `METHOD "/path/{param}", key = value, ...`: the one path syntax, read by
// `#[endpoint]` and `#[op]` alike.
pub(crate) struct Endpoint {
    pub(crate) method: Option<syn::Ident>,
    pub(crate) path: LitStr,
    // `{name}` / `{name..}` params as (name, segment), in path order
    pub(crate) params: Vec<(String, String)>,
    pub(crate) args: Vec<OpArg>,
}

impl syn::parse::Parse for Endpoint {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let method = if input.peek(syn::Ident) {
            Some(input.parse()?)
        } else {
            None
        };
        let path: LitStr = input.parse()?;
        let mut params = Vec::new();
        let mut rest = false;
        let text = path.value();
        // The query is one more segment, which its `?` keeps from being a param.
        let query = text.find('?').unwrap_or(text.len());
        for seg in text[..query].split('/').chain([&text[query..]]) {
            if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                // `{name..}` takes one or more segments; at most one per path
                let param = inner.strip_suffix("..").unwrap_or(inner);
                let bad = param.is_empty()
                    || !param.chars().all(|c| c.is_alphanumeric() || c == '_')
                    || (param != inner && std::mem::replace(&mut rest, true));
                if bad {
                    return Err(syn::Error::new_spanned(
                        &path,
                        format!("bad path param {seg:?}"),
                    ));
                }
                params.push((param.to_string(), seg.to_string()));
            } else if seg.contains(['{', '}']) {
                return Err(syn::Error::new_spanned(
                    &path,
                    format!("bad path segment {seg:?}"),
                ));
            }
        }
        let mut args = Vec::new();
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            args.push(input.parse()?);
        }
        Ok(Endpoint {
            method,
            path,
            params,
            args,
        })
    }
}

impl Endpoint {
    pub(crate) fn find(input: &DeriveInput, attr: &str) -> Result<Endpoint> {
        input
            .attrs
            .iter()
            .find(|a| a.path().is_ident(attr))
            .ok_or_else(|| {
                syn::Error::new_spanned(&input.ident, format!("missing #[{attr}(\"/path\")]"))
            })?
            .parse_args()
    }

    pub(crate) fn param_names(&self) -> std::collections::BTreeSet<&str> {
        self.params.iter().map(|(name, _)| name.as_str()).collect()
    }

    // The field behind each path param, in path order.
    pub(crate) fn bind<'a>(&self, fields: &[&'a Field]) -> Result<Vec<&'a Field>> {
        self.params
            .iter()
            .map(|(param, _)| {
                fields
                    .iter()
                    .find(|f| f.ident.as_ref().is_some_and(|i| i == param))
                    .copied()
                    .ok_or_else(|| {
                        syn::Error::new_spanned(
                            &self.path,
                            format!("path param `{param}` has no field"),
                        )
                    })
            })
            .collect()
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn mistaken_requests_are_refused() {
        let refused: [(DeriveInput, &str); 6] = [
            (
                parse_quote! { #[endpoint("/a?b={x}")] struct X { x: u8 } },
                "bad path segment",
            ),
            (
                parse_quote! { #[endpoint("/a")] #[serde(rename_all = "UPPERCASE")]
                struct X { x: u8 } },
                "camelCase",
            ),
            (
                parse_quote! { #[endpoint("/{x}")] struct X { #[serde(rename = "y")] x: u8 } },
                "of a pair",
            ),
            (
                parse_quote! { #[endpoint("/{x}")] struct X { #[header("Y")] x: u8 } },
                "the path takes",
            ),
            (
                parse_quote! { #[endpoint("/a")]
                struct X { #[header("Y")] #[serde(rename = "y")] x: u8 } },
                "of a pair",
            ),
            (
                parse_quote! { #[endpoint("/a")] struct X { #[serde(default)] x: u8 } },
                "of a pair",
            ),
        ];
        for (input, expected) in refused {
            let err = derive_api(&input, Method::Get).unwrap_err().to_string();
            assert!(err.contains(expected), "{err:?} lacks {expected:?}");
        }
    }
}
