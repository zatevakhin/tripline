//! Finds lock attributes in Rust source: in the working tree, to tell which
//! locks still exist, and in the base revision, to show where a missing lock
//! was and what is there now.
//!
//! This parses Rust source and computes each lock attribute's key with
//! `tripline-core`, as the macros do, so it finds the exact item even when the
//! key is an `id` or the name is common.

use crate::git::BaseRevision;
use crate::workspace::{Locks, Target};
use proc_macro2::{Span, TokenStream};
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fs, io};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprLit, ForeignItem, Ident, ImplItem, Item, ItemImpl, Lit, Meta, Token,
    TraitItem,
};
use tripline_core::SourceArgs;

/// A lock attribute in the working tree.
pub(crate) struct SourceLock {
    pub(crate) path: PathBuf,
    pub(crate) line: usize,
}

/// Finds the lock attributes in the workspace's source: each target's root
/// file and every file its `mod` declarations reach, whatever their `cfg`, so
/// locks behind features or platforms count.
pub(crate) fn source_locks(targets: &[Target]) -> Result<BTreeMap<String, SourceLock>, String> {
    let mut locks = BTreeMap::new();
    let mut seen = BTreeSet::new();
    // Each file, with the directory its `mod` declarations are relative to.
    // Target roots behave like mod.rs files.
    let mut pending: Vec<(PathBuf, PathBuf, &str)> = targets
        .iter()
        .filter_map(|target| {
            let dir = target.root.parent()?.to_owned();
            Some((target.root.clone(), dir, target.package.as_str()))
        })
        .collect();
    while let Some((file, dir, package)) = pending.pop() {
        let canonical = match fs::canonicalize(&file) {
            Ok(canonical) => canonical,
            // As rustc does, ignore missing files of modules that cfg disables.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", file.display())),
        };
        if !seen.insert((canonical, package)) {
            continue;
        }
        let source = fs::read(&file).map_err(|error| format!("{}: {error}", file.display()))?;
        let parsed =
            parse(&source, package).map_err(|error| format!("{}: {error}", file.display()))?;
        for found in parsed.found {
            for lock in found.locks {
                if let Some(key) = lock.key {
                    // Compiler reports coalesce identical fingerprints, including
                    // identical signatures on different types. Check sites here.
                    let site = SourceLock {
                        path: file.clone(),
                        line: lock.line,
                    };
                    if let Some(first) = locks.insert(key.clone(), site) {
                        return Err(format!(
                            "ambiguous lock key `{key}`\n  {}:{}\n  {}:{}\n\
                             Tripline cannot distinguish these items. Give one a distinct `id`, e.g. `id = \"module::item\"`.",
                            first.path.display(), first.line, file.display(), lock.line
                        ));
                    }
                }
            }
        }

        let file_dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
        for module in parsed.modules {
            let inline_dir = module
                .inline
                .iter()
                .fold(dir.clone(), |dir, name| dir.join(name));
            // Whether the file is like a mod.rs file, which keeps its modules
            // next to it rather than in a directory named after it.
            let (path, mod_rs) = match module.path {
                Some(path) if module.inline.is_empty() => (file_dir.join(path), true),
                Some(path) => (inline_dir.join(path), true),
                None => {
                    let flat = inline_dir.join(format!("{}.rs", module.name));
                    if flat.is_file() {
                        (flat, false)
                    } else {
                        (inline_dir.join(&module.name).join("mod.rs"), true)
                    }
                }
            };
            let module_dir = if mod_rs {
                path.parent().map(Path::to_path_buf).unwrap_or_default()
            } else {
                path.with_extension("")
            };
            pending.push((path, module_dir, package));
        }
    }
    Ok(locks)
}

/// Warns about locks in the source that have no entry because no `update`
/// compiled them, such as locks behind another platform.
pub(crate) fn warn_unaccepted(
    source: &BTreeMap<String, SourceLock>,
    accepted: &Locks,
    root: &Path,
) {
    for (key, lock) in source
        .iter()
        .filter(|(key, _)| !accepted.contains_key(*key))
    {
        let path = lock.path.strip_prefix(root).unwrap_or(&lock.path);
        eprintln!(
            "warning: {}:{}: `{key}` has no entry in tripline.lock yet, because no update compiled it; after review, run `cargo tripline update {key} --human-confirmed` with the features or target that compile it",
            path.display(),
            lock.line
        );
    }
}

/// Why `verify` is looking for a lock.
#[derive(Clone, Copy)]
pub(crate) enum Missing {
    /// The key is in `tripline.lock`, but its lock isn't compiled or in the source.
    NotInSource,
    /// The key was removed from `tripline.lock` since the base revision.
    RemovedEntry,
}

pub(crate) struct Locator<'a> {
    base: &'a BaseRevision,
    /// The base revision's locks by key, found on first use.
    locks: Option<BTreeMap<String, Vec<BaseLock>>>,
    /// Working-tree files, parsed on first use.
    current: BTreeMap<PathBuf, Current>,
}

/// A lock in the base revision.
#[derive(Clone)]
struct BaseLock {
    /// Relative to the working tree.
    path: PathBuf,
    package: String,
    line: usize,
    attribute: String,
    item: Option<String>,
    scope: Vec<String>,
}

enum Current {
    Missing,
    Unreadable(String),
    Parsed(Vec<Found>),
}

impl<'a> Locator<'a> {
    pub(crate) fn new(base: &'a BaseRevision) -> Self {
        Self {
            base,
            locks: None,
            current: BTreeMap::new(),
        }
    }

    /// Describes where the lock with `key` was in the base revision and what
    /// is there now, one line each. Empty if the base revision's source
    /// doesn't have the lock, for example because a macro generates it.
    pub(crate) fn describe(&mut self, key: &str, missing: Missing) -> Vec<String> {
        let base = self.base;
        let locks = self.locks.get_or_insert_with(|| {
            base_locks(base).unwrap_or_else(|error| {
                eprintln!(
                    "tripline: could not search {} for locks: {error}",
                    base.name
                );
                BTreeMap::new()
            })
        });
        let mut lines = Vec::new();
        for lock in locks.get(key).cloned().unwrap_or_default() {
            let on = lock
                .item
                .as_ref()
                .map(|item| format!(" on `{item}`"))
                .unwrap_or_default();
            lines.push(format!(
                "{}:{}:{}: was {}{on}",
                base.name,
                lock.path.display(),
                lock.line,
                lock.attribute
            ));
            if let Some(item) = &lock.item {
                lines.push(self.now(&lock, item, key, missing));
            }
        }
        lines
    }

    fn now(&mut self, lock: &BaseLock, item: &str, key: &str, missing: Missing) -> String {
        let workdir = &self.base.workdir;
        let current = self
            .current
            .entry(lock.path.clone())
            .or_insert_with(|| read_current(&workdir.join(&lock.path), &lock.package));
        let path = lock.path.display();
        let found = match current {
            Current::Missing => return format!("{path} no longer exists"),
            Current::Unreadable(error) => return format!("{path}: cannot read: {error}"),
            Current::Parsed(found) => found,
        };
        let has_key = |found: &&Found| {
            found
                .locks
                .iter()
                .any(|lock| lock.key.as_deref() == Some(key))
        };
        let candidates: Vec<_> = found
            .iter()
            .filter(|found| found.item.as_deref() == Some(item))
            .collect();
        let Some(found) = candidates
            .iter()
            .find(|found| found.scope == lock.scope)
            .or_else(|| candidates.iter().find(|found| has_key(found)))
            .or(candidates.first())
        else {
            return format!("{path}: no `{item}` now (removed, renamed or moved)");
        };

        if let Some(same) = found
            .locks
            .iter()
            .find(|lock| lock.key.as_deref() == Some(key))
        {
            return match missing {
                Missing::NotInSource => format!(
                    "{path}:{}: the lock is still there, but no target or `mod` declaration includes this file",
                    same.line
                ),
                Missing::RemovedEntry => format!("{path}:{}: `{item}` still has the lock", same.line),
            };
        }
        match found.locks.first() {
            Some(FoundLock {
                line,
                key: Some(other),
                ..
            }) => format!("{path}:{line}: `{item}` is locked as `{other}` now"),
            Some(FoundLock { line, .. }) => {
                format!("{path}:{line}: `{item}` has an invalid lock attribute now")
            }
            None => format!("{path}:{}: `{item}` has no lock attribute now", found.line),
        }
    }
}

fn read_current(path: &Path, package: &str) -> Current {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Current::Missing,
        Err(error) => Current::Unreadable(error.to_string()),
        Ok(source) => match parse(&source, package) {
            Ok(parsed) => Current::Parsed(parsed.found),
            Err(error) => Current::Unreadable(error),
        },
    }
}

/// Finds every lock attribute in the base revision's workspace.
fn base_locks(base: &BaseRevision) -> Result<BTreeMap<String, Vec<BaseLock>>, String> {
    let files = base.files(|name| name.ends_with(".rs") || name == "Cargo.toml")?;
    let packages: BTreeMap<PathBuf, String> = files
        .iter()
        .filter(|(path, _)| path.file_name() == Some(OsStr::new("Cargo.toml")))
        .filter_map(|(path, manifest)| Some((path.parent()?.to_owned(), package_name(manifest)?)))
        .collect();

    let mut locks: BTreeMap<String, Vec<BaseLock>> = BTreeMap::new();
    for (path, source) in &files {
        if path.extension() != Some(OsStr::new("rs"))
            || !source.windows(6).any(|window| window == b"locked")
        {
            continue;
        }
        // A file belongs to the package with the nearest manifest.
        let Some(package) = path.ancestors().skip(1).find_map(|dir| packages.get(dir)) else {
            continue;
        };
        let Ok(parsed) = parse(source, package) else {
            continue;
        };
        for found in parsed.found {
            for lock in found.locks {
                if let Some(key) = lock.key {
                    locks.entry(key).or_default().push(BaseLock {
                        path: path.clone(),
                        package: package.clone(),
                        line: lock.line,
                        attribute: lock.attribute,
                        item: found.item.clone(),
                        scope: found.scope.clone(),
                    });
                }
            }
        }
    }
    Ok(locks)
}

fn package_name(manifest: &[u8]) -> Option<String> {
    let manifest: toml::Table = toml::from_str(std::str::from_utf8(manifest).ok()?).ok()?;
    Some(manifest.get("package")?.get("name")?.as_str()?.to_owned())
}

/// An item in a Rust file.
struct Found {
    /// Enclosing modules, `impl` blocks, traits and functions, outermost first.
    scope: Vec<String>,
    /// Such as `fn parse`, if the item has a name.
    item: Option<String>,
    /// The line of the item's name.
    line: usize,
    locks: Vec<FoundLock>,
}

/// A lock attribute in a Rust file.
struct FoundLock {
    line: usize,
    /// Such as `#[tripline::locked(id = "api")]`, without `reason` or `see`.
    attribute: String,
    /// The lock's key, unless the macros would reject the lock.
    key: Option<String>,
}

/// A `mod name;` declaration, whose contents are in another file.
struct ModuleFile {
    /// Inline modules it is in, such as `a` and `b` in `mod a { mod b { mod name; } }`.
    inline: Vec<String>,
    name: String,
    /// From a `#[path = "..."]` attribute.
    path: Option<String>,
}

struct Parsed {
    found: Vec<Found>,
    modules: Vec<ModuleFile>,
}

fn parse(source: &[u8], package: &str) -> Result<Parsed, String> {
    let source = std::str::from_utf8(source).map_err(|error| error.to_string())?;
    let file = syn::parse_file(source).map_err(|error| error.to_string())?;
    let mut visitor = Visitor {
        package,
        scope: Vec::new(),
        inline: Vec::new(),
        found: Vec::new(),
        modules: Vec::new(),
    };
    visitor.visit_file(&file);
    Ok(Parsed {
        found: visitor.found,
        modules: visitor.modules,
    })
}

/// A conditional `path` leaves the default module file reachable in other builds.
/// Only an unconditional `path` rules out the default (`None`).
fn module_paths(attrs: &[Attribute]) -> Vec<Option<String>> {
    fn collect(meta: &Meta, paths: &mut Vec<Option<String>>) {
        match meta {
            Meta::NameValue(pair) if pair.path.is_ident("path") => {
                if let Expr::Lit(ExprLit {
                    lit: Lit::Str(path),
                    ..
                }) = &pair.value
                {
                    paths.push(Some(path.value()));
                }
            }
            Meta::List(list) if list.path.is_ident("cfg_attr") => {
                if let Ok(metas) =
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                {
                    for nested in metas.iter().skip(1) {
                        collect(nested, paths);
                    }
                }
            }
            _ => {}
        }
    }
    let mut paths = Vec::new();
    for attr in attrs {
        collect(&attr.meta, &mut paths);
    }
    if !attrs.iter().any(|attr| attr.path().is_ident("path")) {
        paths.push(None);
    }
    paths
}

/// An item's attributes, and its description with the span of its name.
type Parts<'a> = (&'a [Attribute], Option<(String, Span)>);

struct Visitor<'a> {
    package: &'a str,
    scope: Vec<String>,
    /// The inline modules being visited.
    inline: Vec<String>,
    found: Vec<Found>,
    modules: Vec<ModuleFile>,
}

impl Visitor<'_> {
    fn record(&mut self, (attrs, name): Parts<'_>, item: &dyn ToTokens) {
        let mut tokens = None;
        let mut locks = Vec::new();
        for attr in attrs {
            for (meta, signature_only) in lock_attributes(&attr.meta) {
                let args = match &meta {
                    Meta::Path(_) => syn::parse2::<SourceArgs>(TokenStream::new()),
                    Meta::List(list) => syn::parse2::<SourceArgs>(list.tokens.clone()),
                    Meta::NameValue(_) => continue,
                };
                let attribute = describe_attribute(meta.path(), args.as_ref().ok());
                // Other attributes don't affect the key, so pass the whole item.
                let key = args.ok().and_then(|args| {
                    let tokens = tokens.get_or_insert_with(|| item.to_token_stream());
                    tripline_core::lock(self.package, args.id.as_ref(), tokens, signature_only)
                        .ok()
                        .map(|lock| lock.key)
                });
                locks.push(FoundLock {
                    line: attr.pound_token.span.start().line,
                    attribute,
                    key,
                });
            }
        }
        if locks.is_empty() && name.is_none() {
            return;
        }
        let line = match &name {
            Some((_, span)) => span.start().line,
            None => attrs[0].pound_token.span.start().line,
        };
        self.found.push(Found {
            scope: self.scope.clone(),
            item: name.map(|(name, _)| name),
            line,
            locks,
        });
    }

    /// Visits the contents of an item that is part of the scope of what it contains.
    fn within(&mut self, scope: Option<String>, visit: impl FnOnce(&mut Self)) {
        let Some(scope) = scope else {
            return visit(self);
        };
        self.scope.push(scope);
        visit(self);
        self.scope.pop();
    }
}

impl<'ast> Visit<'ast> for Visitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        let parts = item_parts(item);
        let scope = matches!(
            item,
            Item::Fn(_) | Item::Impl(_) | Item::Mod(_) | Item::Trait(_)
        )
        .then(|| parts.1.as_ref().map(|(name, _)| name.clone()))
        .flatten();
        self.record(parts, item);
        let mut inline = false;
        if let Item::Mod(module) = item {
            let name = module.ident.unraw().to_string();
            if module.content.is_some() {
                self.inline.push(name);
                inline = true;
            } else {
                for path in module_paths(&module.attrs) {
                    self.modules.push(ModuleFile {
                        inline: self.inline.clone(),
                        name: name.clone(),
                        path,
                    });
                }
            }
        }
        self.within(scope, |this| visit::visit_item(this, item));
        if inline {
            self.inline.pop();
        }
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        let parts = impl_item_parts(item);
        let scope = matches!(item, ImplItem::Fn(_))
            .then(|| parts.1.as_ref().map(|(name, _)| name.clone()))
            .flatten();
        self.record(parts, item);
        self.within(scope, |this| visit::visit_impl_item(this, item));
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        let parts = trait_item_parts(item);
        let scope = matches!(item, TraitItem::Fn(_))
            .then(|| parts.1.as_ref().map(|(name, _)| name.clone()))
            .flatten();
        self.record(parts, item);
        self.within(scope, |this| visit::visit_trait_item(this, item));
    }

    fn visit_foreign_item(&mut self, item: &'ast ForeignItem) {
        self.record(foreign_item_parts(item), item);
        visit::visit_foreign_item(self, item);
    }
}

/// Returns the lock attributes in `meta`, including those in `cfg_attr`, and
/// whether each is a signature lock. Imported and renamed paths count, so
/// this matches any path ending in `locked` or `locked_signature`.
fn lock_attributes(meta: &Meta) -> Vec<(Meta, bool)> {
    if let Meta::List(list) = meta {
        if list.path.is_ident("cfg_attr") {
            return list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .map(|metas| metas.iter().skip(1).flat_map(lock_attributes).collect())
                .unwrap_or_default();
        }
    }
    match meta.path().segments.last() {
        Some(last) if last.ident == "locked" => vec![(meta.clone(), false)],
        Some(last) if last.ident == "locked_signature" => vec![(meta.clone(), true)],
        _ => Vec::new(),
    }
}

fn describe_attribute(path: &syn::Path, args: Option<&SourceArgs>) -> String {
    let segments: Vec<_> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let colon = if path.leading_colon.is_some() {
        "::"
    } else {
        ""
    };
    let id = args
        .and_then(|args| args.id.as_ref())
        .map(|id| format!("(id = {:?})", id.value()))
        .unwrap_or_default();
    format!("#[{colon}{}{id}]", segments.join("::"))
}

fn named(kind: &str, ident: &Ident) -> Option<(String, Span)> {
    Some((format!("{kind} {ident}"), ident.span()))
}

fn item_parts(item: &Item) -> Parts<'_> {
    match item {
        Item::Const(item) => (&item.attrs, named("const", &item.ident)),
        Item::Enum(item) => (&item.attrs, named("enum", &item.ident)),
        Item::ExternCrate(item) => (&item.attrs, named("extern crate", &item.ident)),
        Item::Fn(item) => (&item.attrs, named("fn", &item.sig.ident)),
        Item::ForeignMod(item) => (&item.attrs, None),
        Item::Impl(item) => (&item.attrs, Some((impl_name(item), item.impl_token.span))),
        Item::Macro(item) => (
            &item.attrs,
            item.ident
                .as_ref()
                .and_then(|ident| named("macro_rules!", ident)),
        ),
        Item::Mod(item) => (&item.attrs, named("mod", &item.ident)),
        Item::Static(item) => (&item.attrs, named("static", &item.ident)),
        Item::Struct(item) => (&item.attrs, named("struct", &item.ident)),
        Item::Trait(item) => (&item.attrs, named("trait", &item.ident)),
        Item::TraitAlias(item) => (&item.attrs, named("trait", &item.ident)),
        Item::Type(item) => (&item.attrs, named("type", &item.ident)),
        Item::Union(item) => (&item.attrs, named("union", &item.ident)),
        Item::Use(item) => (&item.attrs, None),
        _ => (&[], None),
    }
}

fn impl_item_parts(item: &ImplItem) -> Parts<'_> {
    match item {
        ImplItem::Const(item) => (&item.attrs, named("const", &item.ident)),
        ImplItem::Fn(item) => (&item.attrs, named("fn", &item.sig.ident)),
        ImplItem::Type(item) => (&item.attrs, named("type", &item.ident)),
        ImplItem::Macro(item) => (&item.attrs, None),
        _ => (&[], None),
    }
}

fn trait_item_parts(item: &TraitItem) -> Parts<'_> {
    match item {
        TraitItem::Const(item) => (&item.attrs, named("const", &item.ident)),
        TraitItem::Fn(item) => (&item.attrs, named("fn", &item.sig.ident)),
        TraitItem::Type(item) => (&item.attrs, named("type", &item.ident)),
        TraitItem::Macro(item) => (&item.attrs, None),
        _ => (&[], None),
    }
}

fn foreign_item_parts(item: &ForeignItem) -> Parts<'_> {
    match item {
        ForeignItem::Fn(item) => (&item.attrs, named("fn", &item.sig.ident)),
        ForeignItem::Static(item) => (&item.attrs, named("static", &item.ident)),
        ForeignItem::Type(item) => (&item.attrs, named("type", &item.ident)),
        ForeignItem::Macro(item) => (&item.attrs, None),
        _ => (&[], None),
    }
}

fn impl_name(item: &ItemImpl) -> String {
    let self_ty = source_text(item.self_ty.to_token_stream());
    match &item.trait_ {
        Some((negative, path, _)) => format!(
            "impl {}{} for {self_ty}",
            if negative.is_some() { "!" } else { "" },
            source_text(path.to_token_stream())
        ),
        None => format!("impl {self_ty}"),
    }
}

/// Formats tokens like source code, keeping only spaces between words.
fn source_text(tokens: TokenStream) -> String {
    let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '\'' | '"');
    let text = tokens.to_string();
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' '
            && !(output.chars().next_back().is_some_and(word)
                && chars.peek().copied().is_some_and(word))
        {
            continue;
        }
        output.push(c);
    }
    output
}
