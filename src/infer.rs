//! Dependency inference state and the feature table.
//!
//! Inference is driven by the build loop in `lib.rs`: build, read rustc's
//! diagnostics ([`crate::diagnostics`]), add what is missing, rebuild. This
//! module holds what the loop learns, persisted as `inferred.json` next to
//! the generated manifest so later runs start with the full dependency set
//! and need zero extra rounds.
//!
//! Features are inferred two ways:
//!
//! 1. **Generically**, from rustc's "the item is gated behind the `F`
//!    feature" note, which appears whenever an item is behind a plain
//!    `#[cfg(feature = "F")]`. No table needed (`tokio::fs`, `tokio::net`, ...).
//! 2. From [`FEATURE_TABLE`], for cases rustc gives no hint about: derive
//!    and attribute macros re-exported behind a feature (`serde`'s
//!    `Serialize`, `clap`'s `Parser`), macro-generated gates (`#[tokio::main]`)
//!    and gated associated functions (`Uuid::new_v4`).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::header::{DepSpec, Header};

/// Hard cap on build → infer → rebuild rounds. Real scripts settle in 1–3.
pub const MAX_ROUNDS: usize = 8;

/// `serde-json`, `serde_json` and `Serde_Json` are the same crate to Cargo.
pub fn normalize(name: &str) -> String {
    name.to_ascii_lowercase().replace('-', "_")
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferredState {
    /// Keyed by crate name: the crates.io package name for inferred crates,
    /// or the name written in the header for header crates we only added
    /// features to.
    pub crates: BTreeMap<String, InferredCrate>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferredCrate {
    /// `true` if the crate itself was inferred (and approved); `false` if it
    /// comes from the header and we only inferred extra features for it.
    pub inferred: bool,
    #[serde(default)]
    pub features: Vec<String>,
    /// The identifier in the code this crate was inferred for (`ini` for
    /// the `rust-ini` package).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ident: Option<String>,
    /// Other approved packages that might provide `ident`, best first. Tried
    /// in turn if this one doesn't fit; cleared once a build succeeds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<String>,
}

impl InferredState {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json + "\n").with_context(|| format!("writing {}", path.display()))
    }

    fn key_for(&self, name: &str) -> Option<String> {
        let n = normalize(name);
        self.crates.keys().find(|k| normalize(k) == n).cloned()
    }

    /// Drop anything the header now overrides: excluded crates, inferred
    /// crates the header lists itself (the header wins, but inferred
    /// features are kept), and feature additions for header crates that
    /// were removed from the header.
    pub fn reconcile(&mut self, header: &Header) {
        let listed = |k: &str| header.deps.iter().any(|d| normalize(&d.name) == normalize(k));
        let excluded = |k: &str| header.exclude.iter().any(|e| normalize(e) == normalize(k));
        self.crates.retain(|k, c| !excluded(k) && (c.inferred || listed(k)));
        for (k, c) in self.crates.iter_mut() {
            if listed(k) {
                c.inferred = false;
            }
        }
        self.crates.retain(|_, c| c.inferred || !c.features.is_empty());
    }

    /// Header dependencies plus everything inferred.
    pub fn merged_specs(&self, header: &Header) -> Vec<DepSpec> {
        let mut specs = header.deps.clone();
        for (name, c) in &self.crates {
            match specs.iter_mut().find(|s| normalize(&s.name) == normalize(name)) {
                Some(spec) => {
                    for f in &c.features {
                        if !spec.features.contains(f) {
                            spec.features.push(f.clone());
                        }
                    }
                }
                None if c.inferred => {
                    specs.push(DepSpec { name: name.clone(), req: None, features: c.features.clone() })
                }
                None => {}
            }
        }
        specs
    }

    pub fn add_crate(&mut self, package: &str) {
        let key = self.key_for(package).unwrap_or_else(|| package.to_string());
        self.crates.entry(key).or_default().inferred = true;
    }

    /// Add an inferred crate for `ident`, remembering approved alternatives.
    pub fn add_crate_for(&mut self, package: &str, ident: &str, alternatives: Vec<String>) {
        self.add_crate(package);
        let key = self.key_for(package).expect("just added");
        let entry = self.crates.get_mut(&key).expect("just added");
        entry.ident = Some(ident.to_string());
        entry.alternatives = alternatives;
    }

    /// Inferred crates that can still be swapped: `(key, ident)`.
    pub fn swappable(&self) -> Vec<(String, String)> {
        self.crates
            .iter()
            .filter(|(_, c)| c.inferred && !c.alternatives.is_empty())
            .filter_map(|(k, c)| Some((k.clone(), c.ident.clone()?)))
            .collect()
    }

    /// Replace the inferred crate `key` with its next alternative. Features
    /// inferred for the old crate are dropped: they belong to its API.
    /// Returns the new package.
    pub fn swap(&mut self, key: &str) -> Option<String> {
        if self.crates.get(key)?.alternatives.is_empty() {
            return None;
        }
        let old = self.crates.remove(key)?;
        let mut rest = old.alternatives.into_iter();
        let next = rest.next()?;
        self.add_crate_for(&next, old.ident.as_deref().unwrap_or(key), rest.collect());
        Some(next)
    }

    /// Replace inferred crate `key` with `package` (no alternatives left).
    pub fn replace_inferred(&mut self, key: &str, package: &str, ident: &str) {
        self.crates.remove(key);
        self.add_crate_for(package, ident, Vec::new());
    }

    /// After a successful build, the current choices are final.
    pub fn settle(&mut self) {
        for c in self.crates.values_mut() {
            c.alternatives.clear();
        }
    }

    /// Record `feature` for `krate`. Returns whether anything changed.
    pub fn add_feature(&mut self, krate: &str, feature: &str) -> bool {
        let key = self.key_for(krate).unwrap_or_else(|| krate.to_string());
        let entry = self.crates.entry(key).or_default();
        if entry.features.iter().any(|f| f == feature) {
            return false;
        }
        entry.features.push(feature.to_string());
        true
    }

    /// Forget an inferred crate (used when rustc reports it unused).
    /// Header crates are never removed. Returns the removed crate's key.
    pub fn remove_inferred(&mut self, name: &str) -> Option<String> {
        let key = self.key_for(name)?;
        if self.crates.get(&key)?.inferred {
            self.crates.remove(&key);
            return Some(key);
        }
        None
    }
}

/// Packages that might provide the library `ident`, in the order to look
/// them up. crates.io doesn't record library names, so this covers the
/// common naming patterns: `rust-ini` and `ini-rs` provide `ini`, and `md-5`
/// provides `md5`. (`_` vs `-` is handled by [`crate::resolve::find`].)
pub fn package_variants(ident: &str) -> Vec<String> {
    let mut out =
        vec![ident.to_string(), format!("rust-{ident}"), format!("{ident}-rs"), format!("{ident}-rust")];
    let digits = ident.len() - ident.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    if digits > 0 && digits < ident.len() && !ident[..ident.len() - digits].ends_with(['-', '_']) {
        let (head, tail) = ident.split_at(ident.len() - digits);
        out.push(format!("{head}-{tail}"));
    }
    out
}

/// A feature-table entry: if an item named in `items` is missing and the
/// script depends on `krate`, enable `features`.
pub struct FeatureRule {
    pub krate: &'static str,
    pub items: &'static [&'static str],
    pub features: &'static [&'static str],
}

/// Only cases where rustc gives *no* "gated behind" hint belong here; see
/// the module docs. Each entry was checked against a real build.
pub const FEATURE_TABLE: &[FeatureRule] = &[
    // Derive macros re-exported behind a feature.
    FeatureRule { krate: "serde", items: &["Serialize", "Deserialize"], features: &["derive"] },
    FeatureRule {
        krate: "clap",
        items: &["Parser", "Subcommand", "Args", "ValueEnum", "arg", "command", "value"],
        features: &["derive"],
    },
    FeatureRule {
        krate: "strum",
        items: &[
            "EnumString",
            "EnumIter",
            "EnumCount",
            "AsRefStr",
            "IntoStaticStr",
            "VariantNames",
            "EnumDiscriminants",
        ],
        features: &["derive"],
    },
    // Attribute macros behind tokio's `cfg_macros!` (no rustc hint). The
    // default `#[tokio::main]` flavor also needs the multi-threaded runtime.
    FeatureRule { krate: "tokio", items: &["main", "test"], features: &["macros", "rt-multi-thread"] },
    // Associated functions behind features.
    FeatureRule { krate: "uuid", items: &["new_v4"], features: &["v4"] },
    FeatureRule { krate: "uuid", items: &["new_v7", "now_v7"], features: &["v7"] },
    FeatureRule { krate: "uuid", items: &["new_v5"], features: &["v5"] },
    FeatureRule { krate: "uuid", items: &["new_v3"], features: &["v3"] },
    FeatureRule { krate: "uuid", items: &["now_v1", "new_v1"], features: &["v1"] },
    FeatureRule { krate: "uuid", items: &["now_v6", "new_v6"], features: &["v6"] },
    // Methods behind features.
    FeatureRule { krate: "reqwest", items: &["json"], features: &["json"] },
    FeatureRule { krate: "reqwest", items: &["blocking"], features: &["blocking"] },
    FeatureRule { krate: "tracing-subscriber", items: &["EnvFilter"], features: &["env-filter"] },
];

/// Features the table suggests for a missing `item`, as `(dependency, feature)`.
///
/// `deps` are the script's current dependency names. If `qualifier` names
/// one of them (`tokio` in `tokio::main`), only rules for that crate apply;
/// otherwise (no qualifier, or a type such as `Uuid`) rules for any
/// dependency may.
pub fn table_features(qualifier: Option<&str>, item: &str, deps: &[String]) -> Vec<(String, String)> {
    let qual_dep = qualifier.and_then(|q| deps.iter().find(|d| normalize(d) == normalize(q)));
    let mut out = Vec::new();
    for rule in FEATURE_TABLE.iter().filter(|r| r.items.contains(&item)) {
        let Some(dep) = deps.iter().find(|d| normalize(d) == normalize(rule.krate)) else { continue };
        if qual_dep.is_some_and(|q| q != dep) {
            continue;
        }
        for f in rule.features {
            let pair = (dep.clone(), f.to_string());
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(src: &str) -> Header {
        crate::header::parse(src).unwrap()
    }

    fn names(specs: &[DepSpec]) -> Vec<String> {
        specs
            .iter()
            .map(|s| {
                let mut n = s.name.clone();
                if !s.features.is_empty() {
                    n += &format!("[{}]", s.features.join(","));
                }
                n
            })
            .collect()
    }

    #[test]
    fn merges_inferred_crates_and_features_with_header() {
        let mut st = InferredState::default();
        st.add_crate("rand");
        st.add_feature("serde", "derive");
        st.add_feature("tokio", "fs");
        st.add_crate("tokio");
        let h = header("// deps: serde@1\n");
        assert_eq!(names(&st.merged_specs(&h)), ["serde[derive]", "rand", "tokio[fs]"]);
    }

    #[test]
    fn header_overrides_and_exclusions() {
        let mut st = InferredState::default();
        st.add_crate("rand");
        st.add_crate("utils");
        st.add_crate("serde");
        st.add_feature("serde", "derive");
        st.add_feature("removed_from_header", "x");
        st.reconcile(&header("// deps: serde, !utils\n"));
        // `utils` excluded; `serde` now listed by the header (features kept);
        // a feature for a crate no longer in the header is dropped.
        assert_eq!(st.crates.keys().collect::<Vec<_>>(), ["rand", "serde"]);
        assert!(!st.crates["serde"].inferred);
        assert_eq!(names(&st.merged_specs(&header("// deps: serde\n"))), ["serde[derive]", "rand"]);
    }

    #[test]
    fn names_are_normalized() {
        let mut st = InferredState::default();
        st.add_crate("proc-macro2");
        assert!(st.add_feature("proc-macro2", "span-locations"));
        // Same crate under its `use` spelling: already recorded.
        assert!(!st.add_feature("proc_macro2", "span-locations"));
        assert_eq!(st.crates.len(), 1);
        assert_eq!(st.remove_inferred("PROC_MACRO2").as_deref(), Some("proc-macro2"));
    }

    #[test]
    fn header_crates_are_never_removed() {
        let mut st = InferredState::default();
        st.add_feature("serde", "derive");
        assert_eq!(st.remove_inferred("serde"), None);
        assert_eq!(st.remove_inferred("nope"), None);
    }

    #[test]
    fn variants() {
        assert_eq!(package_variants("ini"), ["ini", "rust-ini", "ini-rs", "ini-rust"]);
        assert_eq!(package_variants("md5"), ["md5", "rust-md5", "md5-rs", "md5-rust", "md-5"]);
        assert_eq!(package_variants("sha1").last().unwrap(), "sha-1");
        // No hyphen variant for all-digit, already-separated, or digitless names.
        assert_eq!(package_variants("x_2").len(), 4);
        assert_eq!(package_variants("serde").len(), 4);
    }

    #[test]
    fn swapping_through_alternatives() {
        let mut st = InferredState::default();
        st.add_crate_for("md-5", "md5", vec!["md5".into(), "rust-md5".into()]);
        st.add_feature("md-5", "asm");
        assert_eq!(st.swappable(), [("md-5".to_string(), "md5".to_string())]);
        assert_eq!(st.swap("md-5").as_deref(), Some("md5"));
        let c = &st.crates["md5"];
        assert!(c.inferred && c.features.is_empty());
        assert_eq!((c.ident.as_deref(), c.alternatives.clone()), (Some("md5"), vec!["rust-md5".to_string()]));
        st.settle();
        assert!(st.swappable().is_empty());
        assert_eq!(st.swap("md5"), None, "no alternatives left");
        assert!(st.crates.contains_key("md5"), "a failed swap keeps the crate");
    }

    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("inferred.json");
        let mut st = InferredState::default();
        st.add_crate("rand");
        st.save(&p).unwrap();
        assert_eq!(InferredState::load(&p), st);
        std::fs::write(&p, "garbage").unwrap();
        assert_eq!(InferredState::load(&p), InferredState::default());
    }

    fn deps(d: &[&str]) -> Vec<String> {
        d.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn feature_table_lookups() {
        let d = deps(&["serde", "tokio", "uuid", "tracing_subscriber"]);
        assert_eq!(table_features(None, "Serialize", &d), [("serde".into(), "derive".into())]);
        assert_eq!(
            table_features(Some("tokio"), "main", &d),
            [("tokio".into(), "macros".into()), ("tokio".into(), "rt-multi-thread".into())]
        );
        // A type qualifier (`Uuid::new_v4`) is not a dependency, so any matching rule applies.
        assert_eq!(table_features(Some("Uuid"), "new_v4", &d), [("uuid".into(), "v4".into())]);
        // Normalized match on the dependency name.
        assert_eq!(
            table_features(None, "EnvFilter", &d),
            [("tracing_subscriber".into(), "env-filter".into())]
        );
        // Qualified by a *different* dependency: the serde rule doesn't apply.
        assert!(table_features(Some("tokio"), "Serialize", &d).is_empty());
        // Rule's crate isn't a dependency.
        assert!(table_features(None, "Parser", &d).is_empty());
        assert!(table_features(None, "Unrelated", &d).is_empty());
    }

    #[test]
    fn every_table_entry_is_well_formed() {
        for r in FEATURE_TABLE {
            crate::header::validate_crate_name(r.krate).unwrap();
            assert!(!r.items.is_empty() && !r.features.is_empty(), "{}", r.krate);
        }
    }
}
