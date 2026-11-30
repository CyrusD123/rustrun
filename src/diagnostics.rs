//! Reading what rustc says about a failed build.
//!
//! Cargo is run with `--message-format=json`, which prints one JSON object
//! per line. We extract three kinds of [`Finding`] from the script's own
//! diagnostics:
//!
//! * **Missing crates.** E0432/E0433 whose primary span is a bare identifier
//!   at the *start* of a path and which mention a crate, plus E0463 ("can't
//!   find crate for `x`", emitted e.g. for crates needed only by derive
//!   output).
//! * **Feature-gated items.** rustc's "found an item that was configured out"
//!   note carries a span inside the dependency labelled
//!   "the item is gated behind the `F` feature".
//! * **Missing items** (`Serialize` derive, `Uuid::new_v4`, ...), which the
//!   feature table in [`crate::infer`] may recognise.
//!
//! Message wording has changed across rustc releases, so we rely on error
//! codes and span positions and only use the text for coarse checks.

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct CargoMessage {
    pub reason: String,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub message: Option<Diagnostic>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Target {
    pub name: String,
    #[serde(default)]
    pub kind: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Diagnostic {
    pub message: String,
    #[serde(default)]
    pub code: Option<Code>,
    pub level: String,
    #[serde(default)]
    pub spans: Vec<Span>,
    #[serde(default)]
    pub children: Vec<Diagnostic>,
    #[serde(default)]
    pub rendered: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Code {
    pub code: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Span {
    pub file_name: String,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub text: Vec<SpanLine>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpanLine {
    pub text: String,
    pub highlight_start: usize,
    pub highlight_end: usize,
}

impl Span {
    /// `(text before the highlight on that line, highlighted text)`. rustc's
    /// columns are 1-based and count characters, not bytes.
    pub fn highlight(&self) -> Option<(String, String)> {
        let line = self.text.first()?;
        let chars: Vec<char> = line.text.chars().collect();
        let start = line.highlight_start.checked_sub(1)?;
        let end = line.highlight_end.checked_sub(1)?.min(chars.len());
        if start > end {
            return None;
        }
        Some((chars[..start].iter().collect(), chars[start..end].iter().collect()))
    }
}

impl Diagnostic {
    pub fn code(&self) -> Option<&str> {
        self.code.as_ref().map(|c| c.code.as_str())
    }

    pub fn primary_span(&self) -> Option<&Span> {
        self.spans.iter().find(|s| s.is_primary).or(self.spans.first())
    }

    pub fn is_error(&self) -> bool {
        self.level == "error"
    }

    /// This diagnostic's message and all of its children's messages.
    fn all_text(&self) -> String {
        let mut out = self.message.clone();
        for c in &self.children {
            out.push('\n');
            out.push_str(&c.all_text());
        }
        out
    }

    fn mentions_crate(&self) -> bool {
        self.all_text().to_ascii_lowercase().contains("crate")
    }
}

/// Every compiler message from a cargo run, tagged with whether it belongs
/// to the script itself (as opposed to a dependency).
#[derive(Debug, Clone)]
pub struct Message {
    pub ours: bool,
    pub diagnostic: Diagnostic,
}

/// Parse cargo's JSON stdout. `bin_name` is the script's binary target.
pub fn parse_cargo_output(stdout: &str, bin_name: &str) -> Vec<Message> {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<CargoMessage>(l).ok())
        .filter(|m| m.reason == "compiler-message")
        .filter_map(|m| {
            let ours =
                m.target.as_ref().is_some_and(|t| t.name == bin_name && t.kind.iter().any(|k| k == "bin"));
            m.message.map(|diagnostic| Message { ours, diagnostic })
        })
        .collect()
}

/// Something we may be able to act on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Finding {
    /// rustc could not find a crate with this (library) name.
    MissingCrate { name: String },
    /// An item exists in `krate` but is behind `feature`. `krate` is the
    /// directory name the dependency's source lives in, minus any version.
    GatedFeature { krate: String, feature: String },
    /// `item` could not be found. `qualifier` is the path segment right
    /// before it (`Uuid` in `uuid::Uuid::new_v4`) and `root` the first
    /// segment of the path (`uuid`), when the item was reached through one.
    MissingItem { qualifier: Option<String>, item: String, root: Option<String>, kind: ItemKind },
    /// `impl Trait for Type` doesn't exist (E0277), e.g. `Version: Serialize`.
    MissingImpl { trait_: String, self_ty: String },
    /// A dependency is never used (from `unused_crate_dependencies`).
    UnusedCrate { name: String },
}

/// What kind of name a [`Finding::MissingItem`] is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ItemKind {
    /// A derive, attribute or function-like macro.
    Macro,
    /// A method or associated function (E0599), on a type if rustc says which.
    Method { self_ty: Option<String> },
    /// Anything else (a path rustc couldn't resolve).
    Any,
}

/// The `n`th `` `...` `` quoted text in a message (0-based).
fn nth_backticked(msg: &str, n: usize) -> Option<&str> {
    msg.split('`').skip(1).step_by(2).nth(n)
}

/// `Foo` from `Foo`, `foo::Foo<T>`, `&'a Foo` or `dyn foo::Foo`.
fn base_name(ty: &str) -> Option<String> {
    let ty = ty.trim().trim_start_matches('&').trim_start_matches("mut ").trim_start_matches("dyn ");
    let ty =
        ty.split_once(' ').map_or(ty, |(lifetime, rest)| if lifetime.starts_with('\'') { rest } else { ty });
    let head = ty.split('<').next()?.trim();
    let last = head.rsplit("::").next()?.trim();
    is_ident(last).then(|| strip_raw(last))
}

const NOT_CRATES: &[&str] = &["std", "core", "alloc", "proc_macro", "test", "crate", "self", "super", "Self"];

fn is_ident(s: &str) -> bool {
    let s = s.strip_prefix("r#").unwrap_or(s);
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn strip_raw(s: &str) -> String {
    s.strip_prefix("r#").unwrap_or(s).to_string()
}

/// The first `` `...` `` quoted text in a message.
fn first_backticked(msg: &str) -> Option<&str> {
    let start = msg.find('`')? + 1;
    let len = msg[start..].find('`')?;
    Some(&msg[start..start + len])
}

/// The path segments right before the highlight, in order
/// (`["uuid", "Uuid"]` for `let _ = uuid::Uuid::`).
fn path_before(before: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut rest = before.trim_end();
    while let Some(r) = rest.strip_suffix("::") {
        let r = r.trim_end();
        let ident: String = r
            .chars()
            .rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '#')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if !is_ident(&ident) {
            break;
        }
        rest = r[..r.len() - ident.len()].trim_end();
        segments.push(strip_raw(&ident));
    }
    segments.reverse();
    segments
}

/// Find which dependency a source path belongs to: the deepest path
/// component that, minus an optional `-<version>` suffix, satisfies `known`.
/// Registry sources live in `name-1.2.3/`, vendored ones in `name/`.
pub fn crate_from_path(path: &str, known: &dyn Fn(&str) -> bool) -> Option<String> {
    for comp in path.rsplit(['/', '\\']) {
        let candidates = std::iter::once(comp).chain(
            comp.match_indices('-')
                .filter(|(i, _)| semver::Version::parse(&comp[i + 1..]).is_ok())
                .map(|(i, _)| &comp[..i]),
        );
        for name in candidates {
            if known(name) {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn gated_feature(label: &str) -> Option<&str> {
    let start = label.find("gated behind the `")? + "gated behind the `".len();
    let len = label[start..].find('`')?;
    Some(&label[start..start + len])
}

/// Extract findings from the script's own diagnostics. `is_dependency`
/// answers whether a name is one of the script's current dependencies; it is
/// used to attribute feature-gate notes that point into dependency sources.
pub fn findings(messages: &[Message], is_dependency: &dyn Fn(&str) -> bool) -> Vec<Finding> {
    let mut out = Vec::new();
    for msg in messages.iter().filter(|m| m.ours) {
        let d = &msg.diagnostic;

        if d.level == "warning" && d.code() == Some("unused_crate_dependencies") {
            if let Some(name) = first_backticked(&d.message) {
                out.push(Finding::UnusedCrate { name: strip_raw(name) });
            }
            continue;
        }
        if !d.is_error() {
            continue;
        }

        // Feature gates, from any child note's spans.
        let mut gated = false;
        for child in &d.children {
            for span in &child.spans {
                if let Some(feature) = span.label.as_deref().and_then(gated_feature)
                    && let Some(krate) = crate_from_path(&span.file_name, is_dependency)
                {
                    out.push(Finding::GatedFeature { krate, feature: feature.to_string() });
                    gated = true;
                }
            }
        }
        if gated {
            continue;
        }

        if d.code() == Some("E0277")
            && let Some(bound) =
                nth_backticked(&d.message, 0).filter(|_| d.message.starts_with("the trait bound"))
            && let Some((ty, tr)) = bound.split_once(": ")
            && let (Some(self_ty), Some(trait_)) = (base_name(ty), base_name(tr))
        {
            out.push(Finding::MissingImpl { trait_, self_ty });
            continue;
        }

        if d.code() == Some("E0463") {
            if let Some(name) = first_backticked(&d.message).filter(|n| is_ident(n)) {
                out.push(Finding::MissingCrate { name: strip_raw(name) });
            }
            continue;
        }

        let Some((before, text)) = d.primary_span().and_then(Span::highlight) else { continue };
        // A whole highlighted path (`use md5::Md5;` highlights `md5::Md5`).
        let mut path = path_before(&before);
        let text_segments: Vec<&str> = text.split("::").map(str::trim).collect();
        if !text_segments.iter().all(|s| is_ident(s)) {
            continue;
        }
        path.extend(text_segments[..text_segments.len() - 1].iter().map(|s| strip_raw(s)));
        let name = strip_raw(text_segments[text_segments.len() - 1]);
        let qualifier = path.last().cloned();
        let root = path.first().cloned();
        let text = if text_segments.len() > 1 { String::new() } else { text };

        // The crate is the message's first `quoted` name in every rustc
        // wording so far. Normally the span highlights that same name, and
        // it must then start its path (`foo` in `foo::bar`, not `bar`).
        // Code generated by a proc macro is reported at the macro call
        // instead (span `MyDerive`), so the position can't be checked.
        let resolution_error = matches!(d.code(), Some("E0432" | "E0433"));
        if resolution_error
            && d.mentions_crate()
            && let Some(krate) = first_backticked(&d.message).filter(|n| is_ident(n)).map(strip_raw)
            && !text.is_empty()
            && (krate != name || qualifier.is_none())
        {
            if !NOT_CRATES.contains(&krate.as_str()) {
                out.push(Finding::MissingCrate { name: krate });
            }
            continue;
        }
        let msg = d.message.as_str();
        let kind = if ["cannot find derive macro", "cannot find attribute", "cannot find macro"]
            .iter()
            .any(|p| msg.starts_with(p))
        {
            ItemKind::Macro
        } else if d.code() == Some("E0599") {
            // "no method named `json` found for struct `RequestBuilder` ..."
            ItemKind::Method { self_ty: nth_backticked(msg, 1).and_then(base_name) }
        } else {
            ItemKind::Any
        };
        out.push(Finding::MissingItem { qualifier, item: name, root, kind });
    }
    out.sort();
    out.dedup();
    out
}

/// What to show the user: rendered diagnostics, optionally only errors.
pub fn render(messages: &[Message], include: &dyn Fn(&Message) -> bool) -> String {
    messages.iter().filter(|m| include(m)).filter_map(|m| m.diagnostic.rendered.as_deref()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<Message> {
        let path = format!("{}/tests/fixtures/diagnostics/{name}.jsonl", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).unwrap();
        let msgs = parse_cargo_output(&text, name);
        assert!(!msgs.is_empty(), "no messages parsed from {path}");
        msgs
    }

    fn found(name: &str, deps: &[&str]) -> Vec<Finding> {
        let deps: Vec<String> = deps.iter().map(|s| s.to_string()).collect();
        findings(&fixture(name), &|n: &str| deps.iter().any(|d| d == n))
    }

    fn missing(names: &[&str]) -> Vec<Finding> {
        names.iter().map(|n| Finding::MissingCrate { name: n.to_string() }).collect()
    }

    fn item(q: Option<&str>, i: &str) -> Finding {
        item_k(q, i, ItemKind::Any)
    }

    fn item_k(q: Option<&str>, i: &str, kind: ItemKind) -> Finding {
        Finding::MissingItem { qualifier: q.map(Into::into), item: i.into(), root: q.map(Into::into), kind }
    }

    #[test]
    fn all_missing_crates_from_one_compile() {
        let f = found("missing_crates", &[]);
        let crates: Vec<_> =
            f.iter().filter(|x| matches!(x, Finding::MissingCrate { .. })).cloned().collect();
        // `local` is a local module and `lazy_static!` is a bare macro: neither
        // is reported as a crate.
        assert_eq!(crates, missing(&["itoa", "rand", "regex", "serde_derive"]));
        assert!(f.contains(&item_k(None, "lazy_static", ItemKind::Macro)));
    }

    #[test]
    fn e0463_names_crate_needed_by_derive_output() {
        assert_eq!(found("e0463_derive", &["serde_derive"]), missing(&["serde"]));
    }

    #[test]
    fn feature_gates_are_attributed_to_the_dependency() {
        assert_eq!(
            found("gated_feature", &["tokio"]),
            vec![
                Finding::GatedFeature { krate: "tokio".into(), feature: "fs".into() },
                Finding::GatedFeature { krate: "tokio".into(), feature: "net".into() },
            ]
        );
    }

    #[test]
    fn derive_and_method_errors_become_missing_items() {
        let f = found("derive_feature", &["serde", "clap"]);
        assert!(f.contains(&item_k(None, "Serialize", ItemKind::Macro)), "{f:?}");
        assert!(f.contains(&item_k(None, "Parser", ItemKind::Macro)), "{f:?}");
        assert!(f.contains(&item_k(None, "arg", ItemKind::Macro)), "{f:?}");
        assert!(found("uuid_new_v4", &["uuid"]).contains(&Finding::MissingItem {
            qualifier: Some("Uuid".into()),
            item: "new_v4".into(),
            root: Some("uuid".into()),
            kind: ItemKind::Method { self_ty: Some("Uuid".into()) },
        }));
        assert!(found("tokio_main", &["tokio"]).contains(&item(Some("tokio"), "main")));
    }

    #[test]
    fn std_module_slip_is_not_a_crate() {
        // `use time::Duration` (meant `std::time`) gets "a similar path
        // exists" and no crate hint, so only `rand` is a missing crate.
        let f = found("std_time", &[]);
        assert!(f.contains(&Finding::MissingCrate { name: "rand".into() }));
        assert!(!f.contains(&Finding::MissingCrate { name: "time".into() }), "{f:?}");
    }

    #[test]
    fn typo_looks_like_a_missing_crate() {
        // Documented limitation: filtering typos is the safety checks' job.
        assert_eq!(found("typo", &[]), missing(&["colections"]));
    }

    #[test]
    fn glob_import_suppresses_follow_on_errors() {
        assert_eq!(found("glob", &[]), missing(&["semver"]));
    }

    #[test]
    fn local_module_items_are_not_crates() {
        let f = found("local_missing_item", &[]);
        assert!(f.iter().all(|x| !matches!(x, Finding::MissingCrate { .. })), "{f:?}");
    }

    #[test]
    fn unused_dependencies_are_reported() {
        assert_eq!(found("unused_dep", &[]), vec![Finding::UnusedCrate { name: "itoa".into() }]);
    }

    #[test]
    fn dependency_messages_are_not_ours() {
        let msgs = fixture("missing_crates");
        let renamed = parse_cargo_output(
            &std::fs::read_to_string(format!(
                "{}/tests/fixtures/diagnostics/missing_crates.jsonl",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap(),
            "some_other_bin",
        );
        assert!(msgs.iter().all(|m| m.ours));
        assert!(renamed.iter().all(|m| !m.ours));
        assert!(findings(&renamed, &|_| false).is_empty());
    }

    #[test]
    fn crate_from_registry_and_vendored_paths() {
        let known = |n: &str| ["tokio", "serde-json", "fake"].contains(&n);
        let reg = "/home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.54.1/src/lib.rs";
        assert_eq!(crate_from_path(reg, &known).as_deref(), Some("tokio"));
        let pre = "/x/serde-json-1.0.0-rc.1/src/lib.rs";
        assert_eq!(crate_from_path(pre, &known).as_deref(), Some("serde-json"));
        assert_eq!(crate_from_path("/v/vendor/fake/src/lib.rs", &known).as_deref(), Some("fake"));
        assert_eq!(crate_from_path("/v/vendor/other/src/lib.rs", &known), None);
    }

    #[test]
    fn highlighted_paths_become_rooted_items() {
        // `use foo::bar;` with a local `foo`: an item, rooted at `foo`, not a crate.
        let f = found("local_missing_item", &[]);
        assert!(f.contains(&item(Some("foo"), "bar")), "{f:?}");
    }

    #[test]
    fn path_segments_before_highlight() {
        assert_eq!(path_before("let _ = uuid::Uuid::"), ["uuid", "Uuid"]);
        assert_eq!(path_before("x = md5 :: "), ["md5"]);
        assert_eq!(path_before("let _ = "), Vec::<String>::new());
        assert_eq!(path_before("<T as a::"), ["a"]);
    }

    #[test]
    fn missing_trait_impl() {
        // `serde_json::to_string(&semver::Version)` without semver's `serde` feature.
        assert_eq!(
            found("trait_impl", &["semver", "serde_json"]),
            vec![Finding::MissingImpl { trait_: "Serialize".into(), self_ty: "Version".into() }]
        );
    }

    #[test]
    fn type_names_from_messages() {
        assert_eq!(base_name("Version").as_deref(), Some("Version"));
        assert_eq!(base_name("chrono::DateTime<Utc>").as_deref(), Some("DateTime"));
        assert_eq!(base_name("&'a mut foo::Bar").as_deref(), Some("Bar"));
        assert_eq!(base_name("serde::Serialize").as_deref(), Some("Serialize"));
        assert_eq!(base_name("(u8, u8)"), None);
        assert_eq!(
            nth_backticked("no method named `json` found for struct `RequestBuilder`", 1),
            Some("RequestBuilder")
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(path_before("let _ = tokio::"), ["tokio"]);
        assert_eq!(path_before("#[tokio :: "), ["tokio"]);
        assert_eq!(path_before("r#async::"), ["async"]);
        assert!(is_ident("serde_json") && is_ident("r#gen") && !is_ident("foo::bar") && !is_ident(""));
        assert_eq!(first_backticked("can't find crate for `serde`"), Some("serde"));
        assert_eq!(gated_feature("the item is gated behind the `fs` feature"), Some("fs"));
    }

    #[test]
    fn highlight_counts_characters_not_bytes() {
        let span = Span {
            file_name: "x.rs".into(),
            is_primary: true,
            label: None,
            text: vec![SpanLine { text: "let é = rand::x;".into(), highlight_start: 9, highlight_end: 13 }],
        };
        assert_eq!(span.highlight(), Some(("let é = ".into(), "rand".into())));
    }
}
