//! Inferring dependencies from compiler errors, end to end and offline.
//!
//! Each test gets a fake registry: real crate sources that Cargo compiles
//! through a vendored directory source, plus matching sparse-index and
//! crates.io API entries. So these exercise real rustc diagnostics.

mod common;
use common::*;

const RAND: FakeCrate = FakeCrate::new("fakerand", "pub fn roll() -> u8 { 4 }\n");
const DASH: FakeCrate = FakeCrate::new("fake-dash", "pub const NAME: &str = \"dash\";\n");
const CORE: FakeCrate = FakeCrate::new("fakecore", "pub const VALUE: u8 = 42;\n");
/// A derive whose output needs another crate, like `serde_derive` → `serde`.
const DERIVE: FakeCrate = FakeCrate {
    proc_macro: true,
    ..FakeCrate::new(
        "fakederive",
        r#"extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro_derive(Hello)]
pub fn hello(_: TokenStream) -> TokenStream {
    "extern crate fakecore as _fakecore; fn generated_hello() -> u8 { _fakecore::VALUE }".parse().unwrap()
}
"#,
    )
};
const FEAT: FakeCrate = FakeCrate {
    features: &["extra"],
    ..FakeCrate::new(
        "fakefeat",
        "pub fn base() -> u8 { 1 }\n#[cfg(feature = \"extra\")]\npub fn extra() -> u8 { 2 }\n",
    )
};
const SHADY: FakeCrate = FakeCrate {
    downloads: 12,
    created: "2099-01-01T00:00:00Z",
    ..FakeCrate::new("shadycrate", "pub fn f() -> u8 { 6 }\n")
};
const TYPO: FakeCrate =
    FakeCrate::new("colections", "pub struct HashMap;\nimpl HashMap { pub fn new() -> Self { HashMap } }\n");

fn all() -> [FakeCrate; 8] {
    [RAND, DASH, CORE, DERIVE, FEAT, SHADY, TYPO, FakeCrate::new("unusedcrate", "")]
}

fn setup() -> Fixture {
    let f = Fixture::new();
    f.registry(&all());
    f
}

#[test]
fn infers_crates_from_one_compile_and_runs() {
    let f = setup();
    f.write("s.rs", "fn main() { println!(\"{} {}\", fakerand::roll(), fake_dash::NAME); }\n");
    let out = f.irun(&["--yes", "s.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "4 dash\n");
    let err = stderr(&out);
    assert!(err.contains("adding inferred dependencies"), "{err}");
    // Both crates in one approval: they came from the same compile.
    assert_eq!(err.matches("adding inferred dependencies").count(), 1, "{err}");
    assert!(err.contains("fakerand 1.0.0") && err.contains("fake-dash 1.0.0 (for `fake_dash`)"), "{err}");
}

#[test]
fn inferred_crates_are_remembered() {
    let f = setup();
    f.write("s.rs", "fn main() { println!(\"{}\", fakerand::roll()); }\n");
    assert_success(&f.irun(&["--yes", "s.rs"]));

    // No index, no API, no --yes: everything is already known.
    f.go_offline();
    let out = f.irun(&["s.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "4\n");
    assert!(!stderr(&out).contains("adding"), "{}", stderr(&out));

    let manifest = stdout(&f.irun(&["--print-manifest", "s.rs"]));
    assert!(manifest.contains("fakerand = \"1.0.0\""), "{manifest}");
}

#[test]
fn needs_approval_when_not_interactive() {
    let f = setup();
    f.write("s.rs", "fn main() { println!(\"{}\", fakerand::roll()); }\n");
    let out = f.irun(&["s.rs"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("--yes") && err.contains("// deps: fakerand"), "{err}");

    // RUSTRUN_YES works for shebang use, where flags are awkward.
    let out = f.icmd().env("RUSTRUN_YES", "1").arg("s.rs").output().unwrap();
    assert_success(&out);
}

#[test]
fn derive_output_needs_a_second_round() {
    let f = setup();
    f.write("d.rs", "use fakederive::Hello;\n#[derive(Hello)]\nstruct S;\nfn main() { println!(\"{}\", generated_hello()); }\n");
    let out = f.irun(&["--yes", "d.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "42\n");
    let err = stderr(&out);
    // Round 1 finds the derive crate; round 2 (E0463) finds what its output needs.
    assert_eq!(err.matches("adding inferred dependencies").count(), 2, "{err}");
    let (first, second) = (err.find("fakederive 1.0.0").unwrap(), err.find("fakecore 1.0.0").unwrap());
    assert!(first < second, "{err}");
}

#[test]
fn features_are_inferred_from_rustc_gate_notes() {
    let f = setup();
    f.write("g.rs", "fn main() { println!(\"{}\", fakefeat::base() + fakefeat::extra()); }\n");
    let out = f.irun(&["--yes", "g.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "3\n");
    assert!(stderr(&out).contains("enabling feature `extra` of `fakefeat`"), "{}", stderr(&out));
    let manifest = stdout(&f.irun(&["--print-manifest", "g.rs"]));
    assert!(manifest.contains(r#"fakefeat = { version = "1.0.0", features = ["extra"] }"#), "{manifest}");
}

#[test]
fn features_are_added_to_header_crates_without_approval() {
    let f = setup();
    f.write("h.rs", "// deps: fakefeat\nfn main() { println!(\"{}\", fakefeat::extra()); }\n");
    // No --yes needed: no new crate, only a feature of one the user listed.
    let out = f.irun(&["h.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "2\n");
}

#[test]
fn flagged_crates_are_never_added_automatically() {
    let f = setup();
    f.write("x.rs", "fn main() { println!(\"{}\", shadycrate::f()); }\n");
    let out = f.irun(&["--yes", "x.rs"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("refusing to add flagged crates"), "{err}");
    assert!(err.contains("only 12 downloads") && err.contains("published today"), "{err}");
    assert!(err.contains("// deps: shadycrate"), "{err}");

    // Listing it in the header is the explicit opt-in.
    f.write("x.rs", "// deps: shadycrate\nfn main() { println!(\"{}\", shadycrate::f()); }\n");
    let out = f.irun(&["x.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "6\n");
}

#[test]
fn std_typos_are_flagged() {
    let f = setup();
    f.write("t.rs", "fn main() { let _ = colections::HashMap::new(); }\n");
    let out = f.irun(&["--yes", "t.rs"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("looks like a typo of `std::collections`"), "{}", stderr(&out));
}

#[test]
fn unknown_crates_fall_back_to_rustc_errors() {
    let f = setup();
    f.write("u.rs", "fn main() { nosuchcrate::f(); }\n");
    let out = f.irun(&["--yes", "u.rs"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("cannot find module or crate `nosuchcrate`") || err.contains("nosuchcrate"),
        "{err}"
    );
    assert!(err.contains("no crate by that name on crates.io"), "{err}");
}

#[test]
fn excluded_crates_are_not_inferred() {
    let f = setup();
    f.write("e.rs", "// deps: !fakerand\nfn main() { fakerand::roll(); }\n");
    let out = f.irun(&["--yes", "e.rs"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("excluded by `!fakerand`"), "{}", stderr(&out));
}

#[test]
fn local_module_wins_over_a_crate_of_the_same_name() {
    let f = setup();
    f.write(
        "l.rs",
        "mod fakerand { pub fn roll() -> u8 { 9 } }\nfn main() { println!(\"{}\", fakerand::roll()); }\n",
    );
    let out = f.irun(&["l.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "9\n");
    assert!(!stderr(&out).contains("adding"), "{}", stderr(&out));
}

#[test]
fn unused_inferred_crates_are_pruned() {
    let f = setup();
    f.write("p.rs", "fn main() { println!(\"{}\", fakerand::roll()); }\n");
    assert_success(&f.irun(&["--yes", "p.rs"]));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    f.write("p.rs", "fn main() { println!(\"no deps now\"); }\n");
    let out = f.irun(&["p.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "no deps now\n");
    assert!(stderr(&out).contains("removing unused inferred dependencies: fakerand"), "{}", stderr(&out));
    let manifest = stdout(&f.irun(&["--print-manifest", "p.rs"]));
    assert!(!manifest.contains("fakerand"), "{manifest}");
}

#[test]
fn header_crates_are_never_pruned() {
    let f = setup();
    f.write("k.rs", "// deps: unusedcrate\nfn main() {}\n");
    assert_success(&f.irun(&["k.rs"]));
    let manifest = stdout(&f.irun(&["--print-manifest", "k.rs"]));
    assert!(manifest.contains("unusedcrate"), "{manifest}");
}

#[test]
fn no_infer_reports_rustcs_error() {
    let f = setup();
    f.write("n.rs", "fn main() { fakerand::roll(); }\n");
    let out = f.irun(&["--no-infer", "--yes", "n.rs"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("fakerand") && !err.contains("adding"), "{err}");
}

#[test]
fn warnings_are_still_shown_but_not_the_unused_lint() {
    let f = setup();
    f.write("w.rs", "// deps: unusedcrate\nfn main() { let x = 1; }\n");
    let out = f.irun(&["w.rs"]);
    assert_success(&out);
    let err = stderr(&out);
    assert!(err.contains("unused variable"), "{err}");
    assert!(
        !err.contains("unused_crate_dependencies") && !err.contains("extern crate `unusedcrate` is unused"),
        "{err}"
    );
}

// ---------------------------------------------------------------- library name ≠ package name
//
// Modeled on real crates: `use ini` is the `rust-ini` package (although a
// small `ini` crate exists), and both `md5` and `md-5` have a library named
// `md5` with different APIs.

const INI_SMALL: FakeCrate =
    FakeCrate { downloads: 2_000_000, ..FakeCrate::new("fakeini", "pub fn other() {}\n") };
const INI_POPULAR: FakeCrate = FakeCrate {
    lib_name: Some("fakeini"),
    downloads: 150_000_000,
    ..FakeCrate::new(
        "rust-fakeini",
        "pub struct Ini;\nimpl Ini { pub fn load() -> &'static str { \"rust-fakeini\" } }\n",
    )
};
const MD5_FN: FakeCrate = FakeCrate {
    downloads: 200_000_000,
    ..FakeCrate::new("fakemd5", "pub fn compute(s: &str) -> usize { s.len() }\n")
};
const MD5_STRUCT: FakeCrate = FakeCrate {
    lib_name: Some("fakemd5"),
    downloads: 500_000_000,
    ..FakeCrate::new("fakemd-5", "pub struct Md5;\nimpl Md5 { pub fn name() -> &'static str { \"md-5\" } }\n")
};
const Q_SAME: FakeCrate =
    FakeCrate { downloads: 1_000_000, ..FakeCrate::new("fakeq", "pub fn q() -> u8 { 1 }\n") };
/// More downloads, but its library is `fakeq_rs`, not `fakeq`.
const Q_RS: FakeCrate =
    FakeCrate { downloads: 9_000_000, ..FakeCrate::new("fakeq-rs", "pub fn q() -> u8 { 2 }\n") };
/// A flagged look-alike: must never be offered as an alternative.
const RAND_SQUAT: FakeCrate =
    FakeCrate { downloads: 12, ..FakeCrate::new("rust-fakerand", "pub fn roll() -> u8 { 66 }\n") };

fn names_setup() -> Fixture {
    let f = Fixture::new();
    f.registry(&[RAND, RAND_SQUAT, INI_SMALL, INI_POPULAR, MD5_FN, MD5_STRUCT, Q_SAME, Q_RS]);
    f
}

#[test]
fn library_name_variant_is_found_and_ranked_by_downloads() {
    let f = names_setup();
    f.write("i.rs", "use fakeini::Ini;\nfn main() { println!(\"{}\", Ini::load()); }\n");
    let out = f.irun(&["--yes", "i.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "rust-fakeini\n");
    let err = stderr(&out);
    assert!(err.contains("rust-fakeini 1.0.0 (for `fakeini`)"), "{err}");
    assert!(err.contains("or, if it doesn't fit the code: fakeini 1.0.0"), "{err}");
    // It fit on the first try, so no swap happened.
    assert!(!err.contains("trying"), "{err}");
}

#[test]
fn api_mismatch_swaps_to_the_alternative() {
    let f = names_setup();
    // Code written for the `compute` API, but `fakemd-5` has more downloads.
    f.write("m.rs", "fn main() { println!(\"{}\", fakemd5::compute(\"abc\")); }\n");
    let out = f.irun(&["--yes", "m.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "3\n");
    let err = stderr(&out);
    assert!(
        err.contains("`fakemd-5` doesn't fit (it doesn't have what the code uses from `fakemd5`); trying `fakemd5` instead"),
        "{err}"
    );
    let manifest = stdout(&f.irun(&["--print-manifest", "m.rs"]));
    assert!(manifest.contains("fakemd5 = ") && !manifest.contains("fakemd-5"), "{manifest}");

    // The other API picks `fakemd-5` and keeps it.
    f.write("n.rs", "fn main() { println!(\"{}\", fakemd5::Md5::name()); }\n");
    let out = f.irun(&["--yes", "n.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "md-5\n");
}

#[test]
fn wrong_library_name_swaps_to_the_alternative() {
    let f = names_setup();
    f.write("q.rs", "fn main() { println!(\"{}\", fakeq::q()); }\n");
    let out = f.irun(&["--yes", "q.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "1\n");
    assert!(
        stderr(&out)
            .contains("`fakeq-rs` doesn't fit (its library isn't named `fakeq`); trying `fakeq` instead")
    );
}

#[test]
fn flagged_variants_are_never_alternatives() {
    let f = names_setup();
    f.write("r.rs", "fn main() { println!(\"{}\", fakerand::roll()); }\n");
    let out = f.irun(&["--yes", "r.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "4\n");
    assert!(!stderr(&out).contains("rust-fakerand"), "{}", stderr(&out));
}

#[test]
fn exhausting_alternatives_explains_what_was_tried() {
    let f = names_setup();
    f.write("x.rs", "fn main() { fakemd5::does_not_exist(); }\n");
    let out = f.irun(&["--yes", "x.rs"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("tried `fakemd-5`, `fakemd5` for `fakemd5`, and none provides everything"), "{err}");
    // Equal scores: back to the first (most-downloaded) choice, and the
    // errors shown are about it.
    assert!(
        err.contains("going back to `fakemd-5`") && err.contains("errors above are against `fakemd-5`"),
        "{err}"
    );
    assert!(err.contains("does_not_exist"), "{err}");
}

#[test]
fn typo_in_the_right_crate_is_reported_against_that_crate() {
    let f = names_setup();
    // Written for `fakemd-5` (the first choice), with one misspelled name.
    // `fakemd5` lacks both names, so it scores worse and we go back.
    f.write("t.rs", "use fakemd5::Md5;\nfn main() { Md5::name(); fakemd5::nmae(); }\n");
    let out = f.irun(&["--yes", "t.rs"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("going back to `fakemd-5`"), "{err}");
    assert!(err.contains("cannot find function `nmae`"), "the real error is shown: {err}");
    assert!(!err.contains("unresolved import `fakemd5::Md5`"), "no errors from the wrong crate: {err}");
    let manifest = stdout(&f.irun(&["--print-manifest", "t.rs"]));
    assert!(manifest.contains("fakemd-5") && !manifest.contains("fakemd5 ="), "{manifest}");
}

#[test]
fn settled_choice_is_remembered_without_alternatives() {
    let f = names_setup();
    f.write("m.rs", "fn main() { println!(\"{}\", fakemd5::compute(\"ab\")); }\n");
    assert_success(&f.irun(&["--yes", "m.rs"]));
    let state = std::fs::read_to_string(f.projects()[0].join("inferred.json")).unwrap();
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    assert_eq!(state["crates"]["fakemd5"]["ident"], "fakemd5");
    assert!(state["crates"]["fakemd5"].get("alternatives").is_none(), "{state}");
    f.go_offline();
    assert_eq!(stdout(&f.irun(&["m.rs"])), "2\n");
}

// ---------------------------------------------------------------- features found in dependency source
//
// rustc names the feature only for ordinary items. These mirror the real
// layouts where it says nothing: a trait impl behind a feature (uuid/semver
// `serde`), a derive re-exported from an optional dependency (serde), and an
// attribute macro behind a `cfg_*!` wrapper macro (`#[tokio::main]`).

const TRAIT: FakeCrate = FakeCrate::new("faketrait", "pub trait Speak { fn speak(&self) -> u8; }\n");
const THING: FakeCrate = FakeCrate {
    features: &["speak"],
    deps: &[("faketrait", false)],
    ..FakeCrate::new("fakething", "pub struct Thing;\n#[cfg(feature = \"speak\")]\nmod speak_impl;\n")
};
const SHOUT_DERIVE: FakeCrate = FakeCrate {
    proc_macro: true,
    ..FakeCrate::new(
        "fakeshout_derive",
        "extern crate proc_macro;\nuse proc_macro::TokenStream;\n\
         #[proc_macro_derive(Shout)]\npub fn d(_: TokenStream) -> TokenStream { \"fn shout_generated() -> u8 { 5 }\".parse().unwrap() }\n",
    )
};
const SHOUT: FakeCrate = FakeCrate {
    deps: &[("fakeshout_derive", true)],
    feature_defs: &[("derive", &["fakeshout_derive"])],
    ..FakeCrate::new(
        "fakeshout",
        "pub trait Shout {}\n#[cfg(feature = \"fakeshout_derive\")]\npub use fakeshout_derive::Shout;\n",
    )
};
const ATTR: FakeCrate = FakeCrate {
    proc_macro: true,
    ..FakeCrate::new(
        "fakeattr",
        "extern crate proc_macro;\nuse proc_macro::TokenStream;\n\
         #[proc_macro_attribute]\npub fn start(_: TokenStream, item: TokenStream) -> TokenStream { item }\n",
    )
};
const RT: FakeCrate = FakeCrate {
    deps: &[("fakeattr", true)],
    feature_defs: &[("macros", &["dep:fakeattr"])],
    ..FakeCrate::new(
        "fakert",
        "macro_rules! cfg_macros { ($($i:item)*) => { $( #[cfg(feature = \"macros\")] $i )* } }\n\
         cfg_macros! { pub use fakeattr::start; }\n",
    )
};

fn source_setup() -> Fixture {
    let f = Fixture::new();
    f.registry(&[TRAIT, THING, SHOUT_DERIVE, SHOUT, ATTR, RT]);
    f.write(
        "../registry/vendor/fakething/src/speak_impl.rs",
        "impl faketrait::Speak for crate::Thing { fn speak(&self) -> u8 { 7 } }\n",
    );
    f
}

#[test]
fn trait_impl_feature_from_source_via_method_call() {
    let f = source_setup();
    f.write("s.rs", "use faketrait::Speak;\nfn main() { println!(\"{}\", fakething::Thing.speak()); }\n");
    let out = f.irun(&["--yes", "s.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "7\n");
    assert!(
        stderr(&out).contains("enabling feature `speak` of `fakething` (gated in fakething's source)"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn trait_impl_feature_from_source_via_trait_bound() {
    let f = source_setup();
    f.write(
        "b.rs",
        "fn show<T: faketrait::Speak>(t: T) -> u8 { t.speak() }\nfn main() { println!(\"{}\", show(fakething::Thing)); }\n",
    );
    let out = f.irun(&["--yes", "b.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "7\n");
    assert!(stderr(&out).contains("(gated in fakething's source)"), "{}", stderr(&out));
}

#[test]
fn derive_feature_from_optional_dependency_reexport() {
    let f = source_setup();
    f.write("d.rs", "use fakeshout::Shout;\n#[derive(Shout)]\nstruct S;\nfn main() { println!(\"{}\", shout_generated()); }\n");
    let out = f.irun(&["--yes", "d.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "5\n");
    // `fakeshout_derive` is the implicit feature; `derive` is the named one.
    assert!(
        stderr(&out).contains("enabling feature `derive` of `fakeshout` (gated in fakeshout's source)"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn attribute_macro_behind_a_cfg_wrapper_macro() {
    let f = source_setup();
    f.write("a.rs", "#[fakert::start]\nfn main() { println!(\"started\"); }\n");
    let out = f.irun(&["--yes", "a.rs"]);
    assert_success(&out);
    assert_eq!(stdout(&out), "started\n");
    assert!(stderr(&out).contains("enabling feature `macros` of `fakert`"), "{}", stderr(&out));
}
