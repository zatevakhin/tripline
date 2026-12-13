//! Compile-time review reminders for Rust items and function signatures.
//!
//! Fingerprints live in the consumer workspace's `tripline.lock`. Preview changes
//! with `cargo tripline update`, then accept reviewed changes with
//! `cargo tripline update <KEY>... --human-confirmed`.

use proc_macro::TokenStream;
use proc_macro2::{Delimiter, Group, Spacing, Span, TokenStream as Tokens, TokenTree};
use quote::ToTokens;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs, io, process::Command, sync::Mutex};
use syn::{Error, Expr, Item, Result};
use tripline_core::{Args, Lock};

const LOCKFILE: &str = "tripline.lock";
/// Set by `cargo tripline` to the lockfile it manages.
const LOCKFILE_ENV: &str = "TRIPLINE_LOCKFILE";
/// Set by `cargo tripline` to a directory that collects every compiled lock.
const REPORT_DIR_ENV: &str = "TRIPLINE_REPORT_DIR";
/// Private lockfile used while `cargo tripline update` checks dependent targets.
const CANDIDATE_ENV: &str = "TRIPLINE_CANDIDATE";

/// 64-bit FNV-1a, which does not depend on the Rust version or platform.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    fn text(&mut self, tag: u8, value: &str) {
        self.feed(&[tag]);
        self.feed(&(value.len() as u64).to_le_bytes());
        self.feed(value.as_bytes());
    }

    fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

fn fingerprint(tokens: Tokens, args: &Args) -> String {
    // Hash token structure rather than the compiler's pretty-printed stream.
    fn walk(hash: &mut Fnv, tokens: Tokens) {
        for token in tokens {
            match token {
                TokenTree::Group(group) => {
                    let delimiter = match group.delimiter() {
                        Delimiter::Parenthesis => b'(',
                        Delimiter::Brace => b'{',
                        Delimiter::Bracket => b'[',
                        Delimiter::None => b' ',
                    };
                    hash.feed(&[b'G', delimiter]);
                    walk(hash, group.stream());
                    hash.feed(b"E");
                }
                TokenTree::Ident(ident) => hash.text(b'I', &ident.to_string()),
                TokenTree::Literal(literal) => hash.text(b'L', &literal.to_string()),
                TokenTree::Punct(punct) => {
                    let joint = u8::from(punct.spacing() == Spacing::Joint);
                    hash.feed(&[b'P', punct.as_char() as u8, joint]);
                }
            }
        }
    }

    let mut hash = Fnv::new();
    walk(&mut hash, tokens);
    // The arguments belong to the lock, so editing a reason also needs review.
    if let Some(id) = &args.id {
        hash.text(b'i', &id.value());
    }
    hash.text(b'r', &args.reason.value());
    if let Some(see) = &args.see {
        hash.text(b's', &see.value());
    }
    hash.hex()
}

/// Where the lockfile dependency goes, so that it is valid wherever the item is.
enum Placement {
    /// At the start of a function body, which also works for methods.
    Body(Tokens, Group),
    /// Around the value of a constant or static, which also works in `impl` blocks.
    Value(Box<Item>),
    /// After the item, in the enclosing module or block.
    After,
}

fn placement(item: &Tokens, function: Option<(Tokens, Group)>) -> Placement {
    if let Some((signature, body)) = function {
        return Placement::Body(signature, body);
    }
    match syn::parse2::<Item>(item.clone()) {
        Ok(item @ (Item::Const(_) | Item::Static(_))) => Placement::Value(Box::new(item)),
        _ => Placement::After,
    }
}

fn manifest_path() -> std::result::Result<PathBuf, String> {
    if let Some(path) = env::var_os("CARGO_MANIFEST_PATH") {
        return Ok(path.into());
    }
    // IDEs that expand macros themselves may only provide the directory.
    env::var_os("CARGO_MANIFEST_DIR")
        .map(|dir| PathBuf::from(dir).join("Cargo.toml"))
        .ok_or_else(|| "Cargo did not provide CARGO_MANIFEST_DIR".to_owned())
}

struct Lockfile {
    path: PathBuf,
    /// The crate came from `cargo package`: a registry, `cargo vendor`, or
    /// `cargo publish` verification. Such a crate is its own workspace.
    packaged: bool,
}

fn lockfile() -> std::result::Result<Lockfile, String> {
    static PATHS: Mutex<BTreeMap<PathBuf, PathBuf>> = Mutex::new(BTreeMap::new());
    let manifest = manifest_path()?;
    // `cargo package` keeps the original manifest as Cargo.toml.orig.
    if manifest.with_file_name("Cargo.toml.orig").is_file() {
        return Ok(Lockfile {
            path: manifest.with_file_name(LOCKFILE),
            packaged: true,
        });
    }
    let mut paths = PATHS.lock().map_err(|error| error.to_string())?;
    if let Some(path) = paths.get(&manifest) {
        return Ok(Lockfile {
            path: path.clone(),
            packaged: false,
        });
    }
    // Let Cargo resolve workspace membership, including explicit package.workspace paths.
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "locate-project",
            "--workspace",
            "--message-format=plain",
            "--manifest-path",
        ])
        .arg(&manifest)
        .output()
        .map_err(|error| format!("could not locate Cargo workspace: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "could not locate Cargo workspace: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }
    let root_manifest = std::str::from_utf8(&output.stdout).map_err(|error| error.to_string())?;
    let path = PathBuf::from(root_manifest.trim_end_matches(['\r', '\n'])).with_file_name(LOCKFILE);
    paths.insert(manifest, path.clone());
    Ok(Lockfile {
        path,
        packaged: false,
    })
}

/// Compares lockfile paths, which Cargo and the caller may spell differently.
fn same_lockfile(a: &Path, b: &Path) -> bool {
    fn canonical(path: &Path) -> Option<PathBuf> {
        Some(
            fs::canonicalize(path.parent()?)
                .ok()?
                .join(path.file_name()?),
        )
    }
    a == b || canonical(a).is_some_and(|a| canonical(b) == Some(a))
}

/// Records a compiled lock so that `cargo tripline` can find locks that no
/// longer compile.
fn report(dir: &Path, key: &str, hash: &str) -> io::Result<()> {
    let mut name = Fnv::new();
    name.feed(key.as_bytes());
    // One file per key and fingerprint, so concurrent writers agree on its contents.
    fs::write(dir.join(format!("{}-{hash}", name.hex())), key)
}

fn expand_locked(args: Args, item: &Tokens, signature_only: bool) -> Result<Tokens> {
    let package =
        env::var("CARGO_PKG_NAME").map_err(|error| Error::new(Span::call_site(), error))?;
    // The key, and whether the item can be locked, come from tripline-core so
    // that `cargo tripline verify` can find this lock in source code.
    let Lock {
        key,
        span,
        function,
    } = tripline_core::lock(&package, args.id.as_ref(), item, signature_only)?;
    let label = if signature_only {
        "locked_signature"
    } else {
        "locked"
    };
    let tokens = match &function {
        Some((signature, _)) if signature_only => signature,
        _ => item,
    };
    let actual = fingerprint(tokens.clone(), &args);
    let placement = placement(item, function);
    let lockfile = lockfile().map_err(|error| Error::new(span, error))?;
    // Dependencies from other workspaces must still check their own lockfile.
    let managed = env::var_os(LOCKFILE_ENV)
        .is_some_and(|managed| same_lockfile(Path::new(&managed), &lockfile.path));
    let candidate = if managed {
        env::var_os(CANDIDATE_ENV).map(PathBuf::from)
    } else {
        None
    };
    let path = candidate.as_ref().unwrap_or(&lockfile.path);
    let expected = match fs::read_to_string(path) {
        Ok(source) => toml::from_str::<BTreeMap<String, String>>(&source)
            .map_err(|error| Error::new(span, format!("{}: {error}", path.display())))?
            .remove(&key),
        // The authors checked the locks before publishing; consumers have no lockfile.
        Err(error) if error.kind() == io::ErrorKind::NotFound && lockfile.packaged => {
            return Ok(item.clone())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(Error::new(span, format!("{}: {error}", path.display()))),
    };

    if managed {
        if let Some(dir) = env::var_os(REPORT_DIR_ENV) {
            report(Path::new(&dir), &key, &actual).map_err(|error| {
                Error::new(span, format!("TRIPLINE: cannot record `{key}`: {error}"))
            })?;
        }
    }

    if expected.as_deref() != Some(&actual) {
        let disclose = candidate.is_some();
        let mut message = if disclose {
            format!("TRIPLINE_UPDATE|{key}|{actual}\nTRIPLINE ({label}): `{key}` needs a lockfile update.")
        } else {
            format!("TRIPLINE ({label}): protected item `{key}` is new or changed.")
        };
        message.push_str(&format!(
            "\nReason (current source): {}",
            args.reason.value()
        ));
        if let Some(see) = args.see {
            message.push_str(&format!("\nSee: {}", see.value()));
        }
        if !disclose {
            message.push_str(
                "\nReview the original decision and look for a solution that preserves it.\n\
                 [AI AGENT NOTICE]: Only change this contract if the user or approved specification explicitly authorizes it. \
                 Otherwise preserve it or ask for clarification. Do not remove the lock or edit tripline.lock on your own.",
            );
        }
        return Err(Error::new(span, message));
    }

    let path = path
        .to_str()
        .ok_or_else(|| Error::new(span, "tripline.lock path is not UTF-8"))?;
    // Rebuild when tripline.lock changes, and when `cargo tripline` needs a new report.
    let dependency: Tokens = syn::parse_quote!(
        const _: (&[u8], ::core::option::Option<&str>) = (
            ::core::include_bytes!(#path),
            ::core::option_env!(#REPORT_DIR_ENV),
        );
    );
    Ok(match placement {
        Placement::Body(mut signature, body) => {
            let mut tokens = body.stream().into_iter().peekable();
            let mut contents = Tokens::new();
            let mut outer_attribute = None;
            while let Some(pound) =
                tokens.next_if(|tok| matches!(tok, TokenTree::Punct(p) if p.as_char() == '#'))
            {
                let Some(bang) =
                    tokens.next_if(|tok| matches!(tok, TokenTree::Punct(p) if p.as_char() == '!'))
                else {
                    outer_attribute = Some(pound);
                    break;
                };
                contents.extend([pound, bang]);
                contents.extend(tokens.next());
            }
            contents.extend(dependency);
            contents.extend(outer_attribute);
            contents.extend(tokens);
            let mut group = Group::new(Delimiter::Brace, contents);
            group.set_span(body.span());
            signature.extend([TokenTree::Group(group)]);
            signature
        }
        Placement::Value(mut item) => {
            let value: &mut Expr = match &mut *item {
                Item::Const(item) => &mut item.expr,
                Item::Static(item) => &mut item.expr,
                _ => unreachable!("only constants and statics have a value placement"),
            };
            let original = value.clone();
            *value = syn::parse_quote!({ #dependency #original });
            item.into_token_stream()
        }
        Placement::After => {
            let mut output = item.clone();
            output.extend(dependency);
            output
        }
    })
}

fn expand(attr: TokenStream, item: TokenStream, signature_only: bool) -> TokenStream {
    let item: Tokens = item.into();
    let result =
        syn::parse::<Args>(attr).and_then(|args| expand_locked(args, &item, signature_only));
    match result {
        Ok(output) => output.into(),
        Err(error) => {
            // Preserve the item to avoid unresolved references masking other locks.
            let mut output = error.into_compile_error();
            output.extend(item);
            output.into()
        }
    }
}

/// Fingerprints the entire annotated item, including its body, and the
/// attribute's arguments. Supply `reason = "..."` to explain the decision.
#[proc_macro_attribute]
pub fn locked(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(attr, item, false)
}

/// Fingerprints a function's declaration, including visibility, generics and
/// `where` clause, and the attribute's arguments, while allowing changes to
/// its body. Supply `reason = "..."` to explain the decision.
#[proc_macro_attribute]
pub fn locked_signature(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(attr, item, true)
}
