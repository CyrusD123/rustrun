//! Finding which feature gates an item, by reading the dependency's source.
//!
//! rustc names the feature ("the item is gated behind the `fs` feature") only
//! for ordinary items: modules, functions, types and constants. For three
//! kinds of item it says nothing, in every crate:
//!
//! * **macros**: derive, attribute and function-like (`#[derive(Serialize)]`,
//!   `#[tokio::main]`, `tokio::select!`);
//! * **methods and associated functions** (`Uuid::new_v4`);
//! * **trait impls** (`semver::Version: Serialize` needs `semver/serde`).
//!
//! Every dependency's source is already on disk after the first round (Cargo
//! downloaded it to build it), and `cargo metadata` says where. So we parse
//! it with `syn`, starting at `lib.rs` and following `mod` declarations, find
//! where the item is defined, re-exported or implemented, and collect every
//! `cfg(feature = ...)` on the way. That includes gates applied by wrapper
//! macros such as tokio's `cfg_rt! { ... }`, whose `macro_rules!` bodies
//! carry the `#[cfg]`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::Deserialize;
use syn::punctuated::Punctuated;
use syn::{Attribute, Item, Meta, Token, UseTree, Visibility};

use crate::infer::normalize;

/// What rustc couldn't find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// A name in the type/value/macro namespaces. With `macro_only`, only
    /// macros count: an ungated trait of the same name (serde's `Serialize`)
    /// doesn't mean the derive is available.
    Item { name: String, macro_only: bool },
    /// A method or associated function, optionally on a known type.
    Method { name: String, self_ty: Option<String> },
    /// `impl Trait for Type`.
    Impl { trait_: String, self_ty: String },
}

/// A dependency as described by `cargo metadata`.
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub lib_path: PathBuf,
    pub features: BTreeMap<String, Vec<String>>,
    /// Normalized names (as used in code) of optional dependencies.
    pub optional_deps: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<MetaPackage>,
}

#[derive(Deserialize)]
struct MetaPackage {
    name: String,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    dependencies: Vec<MetaDep>,
    #[serde(default)]
    targets: Vec<MetaTarget>,
}

#[derive(Deserialize)]
struct MetaDep {
    name: String,
    #[serde(default)]
    rename: Option<String>,
    #[serde(default)]
    optional: bool,
}

#[derive(Deserialize)]
struct MetaTarget {
    kind: Vec<String>,
    src_path: PathBuf,
}

/// The target triple rustc builds for by default (`rustc -vV`'s `host:`).
pub fn host_triple() -> Option<String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc).arg("-vV").output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    text.lines().find_map(|l| l.strip_prefix("host: ")).map(|h| h.trim().to_string())
}

/// The library packages in a project's dependency graph, by normalized name.
///
/// Only this machine's dependencies count (`--filter-platform`): without it
/// Cargo resolves for every platform and wants crates such as
/// `android_system_properties` that were never downloaded, so `--offline`
/// would fail.
pub fn packages(manifest_path: &Path, project_dir: &Path) -> Result<HashMap<String, Package>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["metadata", "--format-version", "1", "--offline", "--manifest-path"]).arg(manifest_path);
    if let Some(host) = host_triple() {
        cmd.args(["--filter-platform", &host]);
    }
    let out = cmd.current_dir(project_dir).output().context("failed to run `cargo metadata`")?;
    if !out.status.success() {
        anyhow::bail!("`cargo metadata` failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let meta: Metadata = serde_json::from_slice(&out.stdout).context("unexpected `cargo metadata` output")?;
    let mut map = HashMap::new();
    for p in meta.packages {
        let Some(lib) = p.targets.iter().find(|t| t.kind.iter().any(|k| k == "lib" || k == "rlib")) else {
            continue;
        };
        let optional_deps = p
            .dependencies
            .iter()
            .filter(|d| d.optional)
            .map(|d| normalize(d.rename.as_deref().unwrap_or(&d.name)))
            .collect();
        let pkg = Package {
            name: p.name.clone(),
            lib_path: lib.src_path.clone(),
            features: p.features,
            optional_deps,
        };
        map.insert(normalize(&p.name), pkg);
    }
    Ok(map)
}

/// A `cfg` predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pred {
    Feature(String),
    Not(Box<Pred>),
    All(Vec<Pred>),
    Any(Vec<Pred>),
    /// `unix`, `target_os = "linux"`, ...: assumed true.
    Other(String),
}

fn pred_from_meta(meta: &Meta) -> Pred {
    let name = meta.path().get_ident().map(|i| i.to_string()).unwrap_or_default();
    match meta {
        Meta::NameValue(nv) if name == "feature" => match &nv.value {
            syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Pred::Feature(s.value()),
            _ => Pred::Other(name),
        },
        Meta::List(list) if matches!(name.as_str(), "all" | "any" | "not") => {
            let inner: Vec<Pred> = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .map(|p| p.iter().map(pred_from_meta).collect())
                .unwrap_or_default();
            match name.as_str() {
                "all" => Pred::All(inner),
                "any" => Pred::Any(inner),
                _ => Pred::Not(Box::new(inner.into_iter().next().unwrap_or(Pred::Other(String::new())))),
            }
        }
        _ => Pred::Other(name),
    }
}

/// Code only compiled for tests or docs is never what a script uses.
fn unreachable_pred(p: &Pred) -> bool {
    match p {
        Pred::Other(n) => matches!(n.as_str(), "test" | "doc" | "docsrs"),
        Pred::All(v) => v.iter().any(unreachable_pred),
        Pred::Any(v) => !v.is_empty() && v.iter().all(unreachable_pred),
        _ => false,
    }
}

fn cfgs_of(attrs: &[Attribute]) -> Vec<Pred> {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg"))
        .filter_map(|a| a.parse_args::<Meta>().ok())
        .map(|m| pred_from_meta(&m))
        .collect()
}

/// A gate on the way to an item: a predicate, or a wrapper macro whose own
/// `#[cfg]`s are only known once the whole crate has been read.
#[derive(Debug, Clone)]
enum Gate {
    Pred(Pred),
    Wrapper(String),
}

#[derive(Debug, Clone)]
struct Hit {
    gates: Vec<Gate>,
    /// A macro definition, or a re-export from one of the crate's optional
    /// dependencies (where derive and attribute macros live).
    macro_like: bool,
}

struct Walker<'a> {
    query: &'a Query,
    pkg: &'a Package,
    hits: Vec<Hit>,
    /// `macro_rules!` name → the `#[cfg]`s its body applies.
    wrappers: HashMap<String, Vec<Pred>>,
    visited: BTreeSet<PathBuf>,
}

/// `#[cfg(...)]` attributes anywhere in a token stream (a `macro_rules!` body).
fn cfgs_in_tokens(tokens: TokenStream, out: &mut Vec<Pred>) {
    let toks: Vec<TokenTree> = tokens.into_iter().collect();
    for (i, t) in toks.iter().enumerate() {
        if let TokenTree::Punct(p) = t
            && p.as_char() == '#'
            && let Some(TokenTree::Group(g)) = toks.get(i + 1)
            && g.delimiter() == Delimiter::Bracket
            && let Ok(attr) = syn::parse2::<Meta>(g.stream())
            && attr.path().is_ident("cfg")
            && let Meta::List(list) = &attr
            && let Ok(inner) = list.parse_args::<Meta>()
        {
            out.push(pred_from_meta(&inner));
        }
        if let TokenTree::Group(g) = t {
            cfgs_in_tokens(g.stream(), out);
        }
    }
}

fn last_segment(path: &syn::Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
}

fn type_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(p) => last_segment(&p.path),
        syn::Type::Reference(r) => type_name(&r.elem),
        syn::Type::Paren(p) => type_name(&p.elem),
        _ => None,
    }
}

impl Walker<'_> {
    fn walk_file(&mut self, file: &Path, child_dir: &Path, gates: &[Gate], depth: usize) {
        if depth > 64 || !self.visited.insert(file.to_path_buf()) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(file) else { return };
        let Ok(parsed) = syn::parse_file(&text) else { return };
        self.walk_items(&parsed.items, file, child_dir, gates, depth);
    }

    fn hit(&mut self, gates: &[Gate], attrs: &[Attribute], macro_like: bool) {
        let mut gates = gates.to_vec();
        gates.extend(cfgs_of(attrs).into_iter().map(Gate::Pred));
        self.hits.push(Hit { gates, macro_like });
    }

    fn walk_items(&mut self, items: &[Item], file: &Path, child_dir: &Path, gates: &[Gate], depth: usize) {
        for item in items {
            let attrs: &[Attribute] = match item {
                Item::Const(i) => &i.attrs,
                Item::Enum(i) => &i.attrs,
                Item::Fn(i) => &i.attrs,
                Item::Impl(i) => &i.attrs,
                Item::Macro(i) => &i.attrs,
                Item::Mod(i) => &i.attrs,
                Item::Static(i) => &i.attrs,
                Item::Struct(i) => &i.attrs,
                Item::Trait(i) => &i.attrs,
                Item::Type(i) => &i.attrs,
                Item::Union(i) => &i.attrs,
                Item::Use(i) => &i.attrs,
                _ => &[],
            };
            let own = cfgs_of(attrs);
            if own.iter().any(unreachable_pred) {
                continue;
            }
            let mut inner = gates.to_vec();
            inner.extend(own.into_iter().map(Gate::Pred));

            let is_pub = |v: &Visibility| matches!(v, Visibility::Public(_));
            let named = |ident: &syn::Ident| matches!(self.query, Query::Item { name, .. } if ident == name);
            match item {
                Item::Mod(m) => {
                    let dir = child_dir.join(m.ident.to_string());
                    if let Some((_, content)) = &m.content {
                        self.walk_items(content, file, &dir, &inner, depth + 1);
                        continue;
                    }
                    let explicit =
                        m.attrs.iter().find(|a| a.path().is_ident("path")).and_then(|a| match &a.meta {
                            Meta::NameValue(nv) => match &nv.value {
                                syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => Some(s.value()),
                                _ => None,
                            },
                            _ => None,
                        });
                    let (path, next_dir) = match explicit {
                        Some(p) => {
                            let path = file.parent().unwrap_or(Path::new(".")).join(p);
                            let next = path.parent().unwrap_or(Path::new(".")).to_path_buf();
                            (path, next)
                        }
                        None => {
                            let flat = child_dir.join(format!("{}.rs", m.ident));
                            if flat.exists() { (flat, dir) } else { (dir.join("mod.rs"), dir) }
                        }
                    };
                    self.walk_file(&path, &next_dir, &inner, depth + 1);
                }
                Item::Macro(m) if m.mac.path.is_ident("macro_rules") => {
                    let Some(ident) = &m.ident else { continue };
                    let mut preds = Vec::new();
                    cfgs_in_tokens(m.mac.tokens.clone(), &mut preds);
                    self.wrappers.insert(ident.to_string(), preds);
                    let exported = m.attrs.iter().any(|a| a.path().is_ident("macro_export"));
                    if exported && named(ident) {
                        self.hit(gates, attrs, true);
                    }
                }
                Item::Macro(m) => {
                    // An invocation like `cfg_rt! { pub use ...; }`: its items
                    // get the wrapper's gates.
                    let Some(name) = last_segment(&m.mac.path) else { continue };
                    if let Ok(file_items) = syn::parse2::<syn::File>(m.mac.tokens.clone()) {
                        let mut wrapped = inner.clone();
                        wrapped.push(Gate::Wrapper(name));
                        self.walk_items(&file_items.items, file, child_dir, &wrapped, depth + 1);
                    }
                }
                Item::Use(u) if is_pub(&u.vis) => {
                    let mut leaves = Vec::new();
                    collect_use_leaves(&u.tree, None, &mut leaves);
                    for (root, ident) in leaves {
                        if matches!(self.query, Query::Item { name, .. } if *name == ident) {
                            let from_optional = root
                                .as_deref()
                                .is_some_and(|r| self.pkg.optional_deps.contains(&normalize(r)));
                            self.hit(gates, attrs, from_optional);
                        }
                    }
                }
                Item::Fn(f) if is_pub(&f.vis) && named(&f.sig.ident) => self.hit(gates, attrs, false),
                Item::Struct(s) if is_pub(&s.vis) && named(&s.ident) => self.hit(gates, attrs, false),
                Item::Enum(e) if is_pub(&e.vis) && named(&e.ident) => self.hit(gates, attrs, false),
                Item::Trait(t) if is_pub(&t.vis) && named(&t.ident) => self.hit(gates, attrs, false),
                Item::Type(t) if is_pub(&t.vis) && named(&t.ident) => self.hit(gates, attrs, false),
                Item::Const(c) if is_pub(&c.vis) && named(&c.ident) => self.hit(gates, attrs, false),
                Item::Static(s) if is_pub(&s.vis) && named(&s.ident) => self.hit(gates, attrs, false),
                Item::Union(u) if is_pub(&u.vis) && named(&u.ident) => self.hit(gates, attrs, false),
                Item::Impl(imp) => {
                    let self_name = type_name(&imp.self_ty);
                    match self.query {
                        Query::Impl { trait_, self_ty } => {
                            let trait_name = imp.trait_.as_ref().and_then(|(p, _)| last_segment(p));
                            if trait_name.as_deref() == Some(trait_) && self_name.as_deref() == Some(self_ty)
                            {
                                self.hit(gates, attrs, false);
                            }
                        }
                        Query::Method { name, self_ty } => {
                            if self_ty.as_ref().is_some_and(|t| self_name.as_deref() != Some(t)) {
                                continue;
                            }
                            for ii in &imp.items {
                                let syn::ImplItem::Fn(f) = ii else { continue };
                                // Trait impl methods have no `pub` of their own.
                                let visible = imp.trait_.is_some() || is_pub(&f.vis);
                                if visible && f.sig.ident == name {
                                    let mut g = inner.clone();
                                    g.extend(cfgs_of(&f.attrs).into_iter().map(Gate::Pred));
                                    self.hits.push(Hit { gates: g, macro_like: false });
                                }
                            }
                        }
                        Query::Item { .. } => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// `(first path segment, imported name)` for each leaf of a `use` tree.
fn collect_use_leaves(tree: &UseTree, root: Option<String>, out: &mut Vec<(Option<String>, String)>) {
    match tree {
        UseTree::Path(p) => {
            let root = root.or_else(|| Some(p.ident.to_string()));
            collect_use_leaves(&p.tree, root, out);
        }
        UseTree::Name(n) => out.push((root, n.ident.to_string())),
        UseTree::Rename(r) => out.push((root, r.rename.to_string())),
        UseTree::Group(g) => {
            for t in &g.items {
                collect_use_leaves(t, root.clone(), out);
            }
        }
        _ => {}
    }
}

/// Features required (positively) by a predicate, and whether it requires
/// some feature to be *off*. `any(...)` takes its first alternative.
fn requirements(p: &Pred, positive: &mut Vec<String>, negative: &mut bool) {
    match p {
        Pred::Feature(f) => {
            if !positive.contains(f) {
                positive.push(f.clone());
            }
        }
        Pred::All(v) => v.iter().for_each(|q| requirements(q, positive, negative)),
        Pred::Any(v) => {
            if let Some(first) = v.iter().find(|q| matches!(q, Pred::Feature(_) | Pred::All(_))) {
                requirements(first, positive, negative);
            }
        }
        Pred::Not(inner) => {
            let mut pos = Vec::new();
            requirements(inner, &mut pos, &mut false);
            *negative |= !pos.is_empty();
        }
        Pred::Other(_) => {}
    }
}

/// Prefer a named feature over the implicit one an optional dependency
/// creates: serde gates its derives on `serde_derive`, which the `derive`
/// feature turns on.
fn public_feature(pkg: &Package, gate: &str) -> Option<String> {
    let implicit = |f: &str| pkg.features.get(f).is_some_and(|v| v == &[format!("dep:{f}")]);
    if pkg.features.contains_key(gate) && !implicit(gate) {
        return Some(gate.to_string());
    }
    let dep_ref = format!("dep:{gate}");
    let named = pkg
        .features
        .iter()
        .filter(|(k, v)| *k != gate && *k != "default" && v.iter().any(|x| x == gate || *x == dep_ref))
        .map(|(k, _)| k.clone())
        .min_by_key(|k| k.len());
    named.or_else(|| {
        (pkg.features.contains_key(gate) || pkg.optional_deps.contains(&normalize(gate)))
            .then(|| gate.to_string())
    })
}

/// The features of `pkg` that would make `query` available, if reading the
/// source finds any. `None` means "not found" or "already available".
pub fn features_for(pkg: &Package, query: &Query) -> Option<Vec<String>> {
    let child_dir = pkg.lib_path.parent()?.to_path_buf();
    let mut w = Walker { query, pkg, hits: Vec::new(), wrappers: HashMap::new(), visited: BTreeSet::new() };
    w.walk_file(&pkg.lib_path.clone(), &child_dir, &[], 0);

    let macro_only = matches!(query, Query::Item { macro_only: true, .. });
    let mut best: Option<(bool, usize, Vec<String>)> = None;
    for hit in w.hits.iter().filter(|h| !macro_only || h.macro_like) {
        let preds: Vec<Pred> = hit
            .gates
            .iter()
            .flat_map(|g| match g {
                Gate::Pred(p) => vec![p.clone()],
                Gate::Wrapper(name) => w.wrappers.get(name).cloned().unwrap_or_default(),
            })
            .collect();
        let (mut positive, mut negative) = (Vec::new(), false);
        preds.iter().for_each(|p| requirements(p, &mut positive, &mut negative));
        if positive.is_empty() && !negative {
            return None; // Available without any feature: not a feature problem.
        }
        if positive.is_empty() {
            continue;
        }
        let key = (negative, positive.len());
        if best.as_ref().is_none_or(|(n, l, _)| key < (*n, *l)) {
            best = Some((negative, positive.len(), positive));
        }
    }
    let (_, _, gates) = best?;
    let mut out: Vec<String> = Vec::new();
    for g in gates {
        let f = public_feature(pkg, &g)?;
        if !out.contains(&f) {
            out.push(f);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake crate on disk: `(relative path, contents)` files.
    fn krate(
        files: &[(&str, &str)],
        features: &[(&str, &[&str])],
        optional: &[&str],
    ) -> (tempfile::TempDir, Package) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, body) in files {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        let pkg = Package {
            name: "k".into(),
            lib_path: dir.path().join("src/lib.rs"),
            features: features
                .iter()
                .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
                .collect(),
            optional_deps: optional.iter().map(|s| normalize(s)).collect(),
        };
        (dir, pkg)
    }

    fn item(name: &str) -> Query {
        Query::Item { name: name.into(), macro_only: false }
    }

    fn strs(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn plain_gate_on_an_item() {
        let (_d, pkg) = krate(
            &[("src/lib.rs", "#[cfg(feature = \"extra\")]\npub fn extra() {}\npub fn base() {}\n")],
            &[("extra", &[])],
            &[],
        );
        assert_eq!(features_for(&pkg, &item("extra")), strs(&["extra"]));
        assert_eq!(features_for(&pkg, &item("base")), None, "ungated: not a feature problem");
        assert_eq!(features_for(&pkg, &item("nope")), None);
    }

    #[test]
    fn module_gates_and_file_layouts() {
        let (_d, pkg) = krate(
            &[
                (
                    "src/lib.rs",
                    "#[cfg(feature = \"v4\")]\nmod v4;\npub mod outer;\n#[path = \"odd/place.rs\"]\n#[cfg(feature = \"odd\")]\nmod placed;\n",
                ),
                ("src/v4.rs", "impl crate::Uuid { pub fn new_v4() -> Self { todo!() } }\n"),
                ("src/outer.rs", "#[cfg(feature = \"deep\")]\npub mod inner;\n"),
                ("src/outer/inner/mod.rs", "pub struct Deep;\n"),
                ("src/odd/place.rs", "pub struct Placed;\n"),
            ],
            &[("v4", &[]), ("deep", &[]), ("odd", &[])],
            &[],
        );
        let m = Query::Method { name: "new_v4".into(), self_ty: Some("Uuid".into()) };
        assert_eq!(features_for(&pkg, &m), strs(&["v4"]));
        let wrong_type = Query::Method { name: "new_v4".into(), self_ty: Some("Other".into()) };
        assert_eq!(features_for(&pkg, &wrong_type), None);
        assert_eq!(features_for(&pkg, &item("Deep")), strs(&["deep"]));
        assert_eq!(features_for(&pkg, &item("Placed")), strs(&["odd"]));
    }

    #[test]
    fn trait_impl_gates() {
        let (_d, pkg) = krate(
            &[
                ("src/lib.rs", "pub struct Version;\n#[cfg(feature = \"serde\")]\nmod serde_impls;\n"),
                (
                    "src/serde_impls.rs",
                    "impl serde::Serialize for crate::Version {}\nimpl Clone for super::Version { fn clone(&self) -> Self { todo!() } }\n",
                ),
            ],
            &[("serde", &["dep:serde"])],
            &["serde"],
        );
        let q = Query::Impl { trait_: "Serialize".into(), self_ty: "Version".into() };
        // `serde = ["dep:serde"]` is explicit (named the same as the dep) and wins.
        assert_eq!(features_for(&pkg, &q), strs(&["serde"]));
        // Trait-impl methods count for method queries, with no `pub` needed.
        let m = Query::Method { name: "clone".into(), self_ty: Some("Version".into()) };
        assert_eq!(features_for(&pkg, &m), strs(&["serde"]));
    }

    #[test]
    fn derive_reexport_from_optional_dep_maps_to_named_feature() {
        // serde's layout: the trait is ungated, the derive is a gated
        // re-export from the optional `serde_derive`, and the public feature
        // is `derive = ["serde_derive"]`.
        let (_d, pkg) = krate(
            &[(
                "src/lib.rs",
                "pub use serde_core::{Serialize, Deserialize};\n\
                 #[cfg(feature = \"serde_derive\")]\npub use serde_derive::{Deserialize, Serialize};\n",
            )],
            &[("derive", &["serde_derive"]), ("serde_derive", &["dep:serde_derive"]), ("default", &["std"])],
            &["serde_derive"],
        );
        let derive = Query::Item { name: "Serialize".into(), macro_only: true };
        assert_eq!(features_for(&pkg, &derive), strs(&["derive"]));
        // As a plain name, the ungated trait makes it available.
        assert_eq!(features_for(&pkg, &item("Serialize")), None);
    }

    #[test]
    fn wrapper_macros_and_negative_gates() {
        // tokio's layout for `#[tokio::main]`.
        let (_d, pkg) = krate(
            &[
                (
                    "src/lib.rs",
                    "#[macro_use]\nmod macros;\n\
                     cfg_macros! {\n\
                         cfg_rt! {\n\
                             #[cfg(feature = \"rt-multi-thread\")]\n\
                             pub use tokio_macros::main;\n\
                             cfg_not_rt_multi_thread! { pub use tokio_macros::main_rt as main; }\n\
                         }\n\
                         cfg_not_rt! { pub use tokio_macros::main_fail as main; }\n\
                     }\n",
                ),
                (
                    "src/macros/mod.rs",
                    "macro_rules! cfg_macros { ($($i:item)*) => { $( #[cfg(feature = \"macros\")] $i )* } }\n\
                     macro_rules! cfg_rt { ($($i:item)*) => { $( #[cfg(feature = \"rt\")] #[cfg_attr(docsrs, doc(cfg(feature = \"rt\")))] $i )* } }\n\
                     macro_rules! cfg_not_rt { ($($i:item)*) => { $( #[cfg(not(feature = \"rt\"))] $i )* } }\n\
                     macro_rules! cfg_not_rt_multi_thread { ($($i:item)*) => { $( #[cfg(not(feature = \"rt-multi-thread\"))] $i )* } }\n",
                ),
            ],
            &[
                ("macros", &["tokio-macros"]),
                ("tokio-macros", &["dep:tokio-macros"]),
                ("rt", &[]),
                ("rt-multi-thread", &["rt"]),
            ],
            &["tokio-macros"],
        );
        // The variant with no `not(feature)` wins, despite needing more features.
        assert_eq!(features_for(&pkg, &item("main")), strs(&["macros", "rt", "rt-multi-thread"]));
    }

    #[test]
    fn any_all_and_unreachable_code() {
        let (_d, pkg) = krate(
            &[(
                "src/lib.rs",
                "#[cfg(any(feature = \"a\", feature = \"b\"))]\npub fn either() {}\n\
                 #[cfg(all(feature = \"x\", unix, feature = \"y\"))]\npub fn both() {}\n\
                 #[cfg(test)]\npub fn only_in_tests() {}\n\
                 #[cfg(feature = \"t\")]\npub fn only_in_tests() {}\n",
            )],
            &[("a", &[]), ("b", &[]), ("x", &[]), ("y", &[]), ("t", &[])],
            &[],
        );
        assert_eq!(features_for(&pkg, &item("either")), strs(&["a"]));
        assert_eq!(features_for(&pkg, &item("both")), strs(&["x", "y"]));
        // The `cfg(test)` copy is ignored rather than counted as "available".
        assert_eq!(features_for(&pkg, &item("only_in_tests")), strs(&["t"]));
    }

    #[test]
    fn private_items_and_unknown_features_are_ignored() {
        let (_d, pkg) = krate(
            &[(
                "src/lib.rs",
                "#[cfg(feature = \"x\")]\nfn private() {}\n#[cfg(feature = \"ghost\")]\npub fn haunted() {}\n",
            )],
            &[("x", &[])],
            &[],
        );
        assert_eq!(features_for(&pkg, &item("private")), None);
        // A cfg feature the manifest doesn't declare can't be enabled.
        assert_eq!(features_for(&pkg, &item("haunted")), None);
    }
}
