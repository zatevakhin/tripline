//! Lock keys shared by the `tripline` macros and `cargo-tripline`.
//!
//! A key names a lock in `tripline.lock`: the package name, then the lock's
//! `id` or the item's name, with `#sig` appended for signature locks. The
//! macros use it to look up fingerprints, and `cargo tripline verify` uses it
//! to find a lock in source code. This crate is an implementation detail;
//! depend on `tripline` instead.

use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream, Parser};
use syn::{
    Attribute, Error, ForeignItemFn, ForeignItemStatic, Ident, Item, LitStr, Result, Signature,
    Token, TraitItemConst, TraitItemType, Visibility,
};

/// Compiled locks always carry the reason for the protected decision.
pub struct Args {
    pub id: Option<LitStr>,
    pub reason: LitStr,
    pub see: Option<LitStr>,
}

impl Parse for Args {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let SourceArgs { id, reason, see } = input.parse()?;
        let reason = reason.ok_or_else(|| {
            Error::new(
                Span::call_site(),
                "TRIPLINE: explain the protected decision with `reason = \"...\"`",
            )
        })?;
        if reason.value().trim().is_empty() {
            return Err(Error::new(
                reason.span(),
                "TRIPLINE: `reason` cannot be empty or whitespace",
            ));
        }
        Ok(Self { id, reason, see })
    }
}

/// The scanner also reads historical and disabled items. A missing reason
/// must not make an older lock look like a deletion.
pub struct SourceArgs {
    pub id: Option<LitStr>,
    reason: Option<LitStr>,
    see: Option<LitStr>,
}

impl Parse for SourceArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let (mut id, mut reason, mut see) = (None, None, None);
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            let slot = if key == "id" {
                &mut id
            } else if key == "reason" {
                &mut reason
            } else if key == "see" {
                &mut see
            } else {
                return Err(Error::new(key.span(), "expected `id`, `reason`, or `see`"));
            };
            if slot.is_some() {
                return Err(Error::new(
                    key.span(),
                    format!("duplicate `{key}` argument"),
                ));
            }
            input.parse::<Token![=]>()?;
            *slot = Some(input.parse::<LitStr>()?);
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        if let Some(id) = &id {
            let value = id.value();
            if value.is_empty()
                || !value
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            {
                return Err(Error::new(
                    id.span(),
                    "expected a nonempty ID containing letters, digits, `_`, `-`, `.`, or `:`",
                ));
            }
        }
        Ok(Self { id, reason, see })
    }
}

/// A lock attribute applied to an item.
pub struct Lock {
    /// The key in `tripline.lock`, such as `my-crate::parse#sig`.
    pub key: String,
    /// Where messages about the lock point: its `id`, or else the item's name.
    pub span: Span,
    /// The declaration and body of the item, if it is a function with a body.
    pub function: Option<(TokenStream, Group)>,
}

/// Returns the lock that `#[tripline::locked]` puts on `item` in `package`,
/// or `#[tripline::locked_signature]` if `signature_only`. Other attributes
/// on `item` don't affect the result.
pub fn lock(
    package: &str,
    id: Option<&LitStr>,
    item: &TokenStream,
    signature_only: bool,
) -> Result<Lock> {
    let function = if signature_only {
        Some(function_parts(item)?)
    } else {
        function_parts(item).ok()
    };
    if function.is_none() && is_declaration(item) {
        return Err(Error::new(
            Span::call_site(),
            "TRIPLINE: cannot lock a declaration without a body or value; lock the enclosing trait or extern block instead",
        ));
    }
    let (name, span) = if let Some(id) = id {
        (id.value(), id.span())
    } else {
        let ident = function
            .as_ref()
            .map(|(_, _, name)| name.clone())
            .or_else(|| item_name(item))
            .ok_or_else(|| {
                Error::new(
                    Span::call_site(),
                    "TRIPLINE: cannot infer item name; set `id = \"...\"`",
                )
            })?;
        (ident.unraw().to_string(), ident.span())
    };
    let suffix = if signature_only { "#sig" } else { "" };
    Ok(Lock {
        key: format!("{package}::{name}{suffix}"),
        span,
        function: function.map(|(signature, body, _)| (signature, body)),
    })
}

fn function_parts(item: &TokenStream) -> Result<(TokenStream, Group, Ident)> {
    let mut tokens: Vec<_> = item.clone().into_iter().collect();
    let Some(TokenTree::Group(body)) = tokens.pop().filter(
        |last| matches!(last, TokenTree::Group(group) if group.delimiter() == Delimiter::Brace),
    ) else {
        return Err(Error::new(
            Span::call_site(),
            "`locked_signature` requires a function with a body",
        ));
    };
    let signature: TokenStream = tokens.into_iter().collect();
    let name = (|input: ParseStream<'_>| {
        input.call(Attribute::parse_outer)?;
        input.parse::<Visibility>()?;
        Ok(input.parse::<Signature>()?.ident)
    })
    .parse2(signature.clone())?;
    Ok((signature, body, name))
}

fn item_name(item: &TokenStream) -> Option<Ident> {
    match syn::parse2::<Item>(item.clone()).ok()? {
        Item::Const(item) => Some(item.ident),
        Item::Enum(item) => Some(item.ident),
        Item::Macro(item) => item.ident,
        Item::Mod(item) => Some(item.ident),
        Item::Static(item) => Some(item.ident),
        Item::Struct(item) => Some(item.ident),
        Item::Trait(item) => Some(item.ident),
        Item::TraitAlias(item) => Some(item.ident),
        Item::Type(item) => Some(item.ident),
        Item::Union(item) => Some(item.ident),
        _ => None,
    }
}

/// Whether `item` is a declaration that has no body or value to lock.
fn is_declaration(item: &TokenStream) -> bool {
    syn::parse2::<ForeignItemFn>(item.clone()).is_ok()
        || syn::parse2::<ForeignItemStatic>(item.clone()).is_ok()
        || syn::parse2::<TraitItemConst>(item.clone()).is_ok_and(|item| item.default.is_none())
        || syn::parse2::<TraitItemType>(item.clone()).is_ok_and(|item| item.default.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(args: &str, item: &str, signature_only: bool) -> Result<String> {
        let args: SourceArgs = syn::parse_str(args)?;
        let item: TokenStream = item.parse().unwrap();
        lock("demo", args.id.as_ref(), &item, signature_only).map(|lock| lock.key)
    }

    #[test]
    fn compiled_locks_require_a_nonblank_named_reason() {
        for args in [
            "",
            r#"id = "api""#,
            r#"see = "docs.md""#,
            r#"reason = """#,
            r#"reason = " \t\n""#,
            r#""positional""#,
            r#"reason = "one", reason = "two""#,
        ] {
            assert!(syn::parse_str::<Args>(args).is_err(), "{args}");
        }
        let args: Args = syn::parse_str(r#"reason = "Keep old URLs valid""#).unwrap();
        assert_eq!(args.reason.value(), "Keep old URLs valid");
    }

    #[test]
    fn keys_use_the_id_or_the_item_name() {
        let function = "#[test] pub(crate) fn parse<T>(input: T) -> u32 where T: Copy { 1 }";
        assert_eq!(key("", function, false).unwrap(), "demo::parse");
        assert_eq!(key("", function, true).unwrap(), "demo::parse#sig");
        let args = r#"id = "api", reason = "callers", see = "docs.md""#;
        assert_eq!(key(args, function, true).unwrap(), "demo::api#sig");
        assert_eq!(key("", "fn r#type() {}", false).unwrap(), "demo::type");
        assert_eq!(
            key("", "pub struct Config;", false).unwrap(),
            "demo::Config"
        );
        assert_eq!(
            key("", "pub const LIMIT: u32 = 3;", false).unwrap(),
            "demo::LIMIT"
        );
        assert_eq!(key("", "mod layer {}", false).unwrap(), "demo::layer");
        assert_eq!(
            key("", "macro_rules! m { () => {} }", false).unwrap(),
            "demo::m"
        );
        assert_eq!(
            key(r#"id = "S.impl""#, "impl S {}", false).unwrap(),
            "demo::S.impl"
        );
    }

    #[test]
    fn rejects_what_the_macros_reject() {
        let error =
            |args, item, signature_only| key(args, item, signature_only).unwrap_err().to_string();
        assert!(error("", "impl S {}", false).contains("cannot infer item name"));
        assert!(error("", "fn call(&self);", false).contains("lock the enclosing trait"));
        assert!(error("", "pub struct Config {}", true).contains("expected `fn`"));
        assert!(error("", "pub struct Config;", true).contains("requires a function with a body"));
        assert!(error(r#"id = "a", id = "b""#, "fn f() {}", false).contains("duplicate `id`"));
        assert!(error(r#"unknown = "1""#, "fn f() {}", false)
            .contains("expected `id`, `reason`, or `see`"));
        assert!(error(r#"id = "a|b""#, "fn f() {}", false).contains("expected a nonempty ID"));
    }
}
