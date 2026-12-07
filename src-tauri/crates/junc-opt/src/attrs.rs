use quote::quote;
use syn::{
    Data, DeriveInput, Field, Fields, LitStr, Token, Type, parse::Result, punctuated::Punctuated,
};

// What every `#[serde(...)]` among `attrs` lists.
pub(crate) fn serde_metas(attrs: &[syn::Attribute]) -> Result<Vec<syn::Meta>> {
    metas(attrs, "serde")
}

// the metas of every `#[name(...)]`
fn metas(attrs: &[syn::Attribute], name: &str) -> Result<Vec<syn::Meta>> {
    let mut metas = Vec::new();
    for attr in attrs_named(attrs, name) {
        metas.extend(attr.parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated)?);
    }
    Ok(metas)
}

// the text in `key = "text"`
pub(crate) fn meta_text(meta: &syn::Meta) -> Option<String> {
    match &meta.require_name_value().ok()?.value {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => Some(s.value()),
        _ => None,
    }
}

// `#[name(flatten)]` on the field, for `name` serde or ts
pub(crate) fn flattened(field: &Field, name: &str) -> bool {
    metas(&field.attrs, name).is_ok_and(|all| all.iter().any(|m| m.path().is_ident("flatten")))
}

// The name serde gives a field, by `rename` or `rename_all = "camelCase"`.
pub(crate) fn wire_name(input: &DeriveInput, field: &Field) -> Result<String> {
    let ident = field.ident.as_ref().expect("a named field");
    let mut name = syn::ext::IdentExt::unraw(ident).to_string();
    for meta in serde_metas(&input.attrs)? {
        if meta.path().is_ident("rename_all") {
            if meta_text(&meta).as_deref() != Some("camelCase") {
                return Err(syn::Error::new_spanned(meta, "only \"camelCase\" is read"));
            }
            let capital = |w: &str| w[..1].to_uppercase() + &w[1..];
            let mut words = name.split('_').filter(|w| !w.is_empty());
            let first = words.next().unwrap_or_default().to_string();
            name = words.map(capital).fold(first, |name, word| name + &word);
        }
    }
    for meta in serde_metas(&field.attrs)? {
        if meta.path().is_ident("rename") {
            let literal = || syn::Error::new_spanned(&meta, "only `rename = \"name\"` is read");
            name = meta_text(&meta).ok_or_else(literal)?;
        }
    }
    Ok(name)
}

pub(crate) fn fields_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let fields = named_fields(input)?;
    let names = fields.iter().map(|f| wire_name(input, f));
    let names = names.collect::<Result<Vec<_>>>()?;
    let paths = fields.iter().zip(&names).map(|(field, name)| {
        if !has_attr(&field.attrs, "nested") {
            return quote! { paths.push(#name.to_string()); };
        }
        let mut of = &field.ty;
        while let Some(inner) = inner(of) {
            of = inner;
        }
        quote! { paths.extend(<#of>::paths().iter().map(|p| format!("{}.{p}", #name))); }
    });
    Ok(quote! {
        impl #name {
            #[allow(dead_code)]
            const FIELDS: &'static [&'static str] = &[#(#names),*];

            #[allow(dead_code)]
            fn paths() -> ::std::vec::Vec<::std::string::String> {
                let mut paths = ::std::vec::Vec::new();
                #(#paths)*
                paths
            }
        }
    })
}

// `From<T>` from the struct's `#[from(m: T)]`: each field is `m`'s field of its name,
// or what the field's `#[from(expr)]` makes of `m`.
pub(crate) fn from_impl(input: &DeriveInput) -> Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let attr = find_attr(&input.attrs, "from")
        .ok_or_else(|| syn::Error::new_spanned(name, "needs #[from(name: Type)]"))?;
    let (source, ty) = attr.parse_args_with(|input: syn::parse::ParseStream| {
        let source: syn::Ident = input.parse()?;
        input.parse::<Token![:]>()?;
        Ok((source, input.parse::<Type>()?))
    })?;
    let mut fields = Vec::new();
    for field in named_fields(input)? {
        let ident = &field.ident;
        let value: syn::Expr = match find_attr(&field.attrs, "from") {
            Some(attr) => attr.parse_args()?,
            None => syn::parse_quote!(#source.#ident),
        };
        fields.push(quote! { #ident: #value });
    }
    Ok(quote! {
        impl ::core::convert::From<#ty> for #name {
            fn from(#source: #ty) -> Self {
                Self { #(#fields),* }
            }
        }
    })
}

// the type in a type's angle brackets
pub(crate) fn inner(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let syn::PathArguments::AngleBracketed(args) = &path.path.segments.last()?.arguments else {
        return None;
    };
    match args.args.last()? {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

// the column a field is about: `#[column("roles.name")]`, or its own name
pub(crate) fn column_name(field: &Field) -> Result<LitStr> {
    let ident = field.ident.as_ref().unwrap();
    match find_attr(&field.attrs, "column") {
        Some(attr) => attr.parse_args(),
        None => Ok(LitStr::new(&ident.to_string(), ident.span())),
    }
}

// every `#[name]`
pub(crate) fn attrs_named<'a>(
    attrs: &'a [syn::Attribute],
    name: &'a str,
) -> impl Iterator<Item = &'a syn::Attribute> {
    attrs.iter().filter(move |a| a.path().is_ident(name))
}

// The named fields, then one per `#[bind(name = expr)]`: a value the statement
// binds as `:name`, `expr` evaluated each time it runs, that no caller gives.
pub(crate) fn sql_fields(input: &DeriveInput) -> Result<Vec<&Field>> {
    let mut fields = named_fields(input)?;
    for attr in attrs_named(&input.attrs, "bind") {
        if has_attr(&input.attrs, "dynamic") {
            return Err(syn::Error::new_spanned(attr, "is for compiled statements"));
        }
        let (name, expr) = attr.parse_args_with(|p: syn::parse::ParseStream| {
            let name: syn::Ident = p.parse()?;
            p.parse::<Token![=]>()?;
            Ok((name, p.parse::<syn::Expr>()?))
        })?;
        if fields.iter().any(|f| f.ident.as_ref() == Some(&name)) {
            return Err(syn::Error::new_spanned(name, "a field has this name"));
        }
        let field = syn::parse_quote! { #[bound(#expr)] #name: _ };
        fields.push(Box::leak(Box::new(field)));
    }
    Ok(fields)
}

// What a `#[bind]` field binds.
pub(crate) fn bound(field: &Field) -> Option<syn::Expr> {
    find_attr(&field.attrs, "bound").and_then(|a| a.parse_args().ok())
}

pub(crate) fn find_attr<'a>(
    attrs: &'a [syn::Attribute],
    name: &'a str,
) -> Option<&'a syn::Attribute> {
    attrs_named(attrs, name).next()
}

pub(crate) fn has_attr(attrs: &[syn::Attribute], name: &str) -> bool {
    find_attr(attrs, name).is_some()
}

// a compile error at the first of `names` that is there, `#[name]`
pub(crate) fn refuse_attr(attrs: &[syn::Attribute], names: &[&str], why: &str) -> Result<()> {
    for name in names {
        if let Some(attr) = find_attr(attrs, name) {
            return Err(syn::Error::new_spanned(attr, format!("#[{name}] {why}")));
        }
    }
    Ok(())
}

// A macro never sees real types, only how they are spelled. So "is this a
// list?" is literally "is the type written `Vec<...>` or `&[...]`?". One of bytes
// is a BLOB.
pub(crate) fn is_vec(ty: &Type) -> bool {
    let of = match ty {
        Type::Reference(to) => match &*to.elem {
            Type::Slice(list) => Some(&*list.elem),
            _ => None,
        },
        _ => inner(ty).filter(|_| is_type(ty, "Vec")),
    };
    of.is_some_and(|of| !is_type(of, "u8"))
}

// `Option<Vec<...>>` or `Option<&[...]>`
pub(crate) fn is_optional_vec(ty: &Type) -> bool {
    is_type(ty, "Option") && inner(ty).is_some_and(is_vec)
}

pub(crate) fn is_type(ty: &Type, name: &str) -> bool {
    match ty {
        Type::Path(p) => p.path.segments.last().is_some_and(|s| s.ident == name),
        _ => false,
    }
}

// reads `#[name("a", "b", ...)]` from the struct, if it is there
pub(crate) fn string_list_attr(input: &DeriveInput, name: &str) -> Result<Option<Vec<LitStr>>> {
    let Some(attr) = find_attr(&input.attrs, name) else {
        return Ok(None);
    };
    let list = attr.parse_args_with(Punctuated::<LitStr, Token![,]>::parse_terminated)?;
    Ok(Some(list.into_iter().collect()))
}

// reads the name out of `#[table("name")]` on the struct
pub(crate) fn table_name(input: &DeriveInput) -> Result<LitStr> {
    find_attr(&input.attrs, "table")
        .ok_or_else(|| syn::Error::new_spanned(&input.ident, "missing #[table(\"name\")]"))?
        .parse_args()
}

// a struct's named fields, or a compile error for anything else
pub(crate) fn named_fields(input: &DeriveInput) -> Result<Vec<&Field>> {
    match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(f) => Ok(f.named.iter().collect()),
            Fields::Unit => Ok(Vec::new()),
            Fields::Unnamed(_) => Err(syn::Error::new_spanned(
                &input.ident,
                "fields must be named",
            )),
        },
        _ => Err(syn::Error::new_spanned(
            &input.ident,
            "only structs are supported",
        )),
    }
}
