//! Tests that resolve against the real crates.io index and download crates.
//! Ignored by default; run with `cargo test -- --ignored`.

mod common;
use common::*;

fn online(f: &Fixture, args: &[&str]) -> String {
    let out = f.cmd().env_remove("RUSTRUN_INDEX").env_remove("RUSTRUN_API").args(args).output().unwrap();
    assert_success(&out);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore = "needs network access"]
fn real_dependency_without_version() {
    let f = Fixture::new();
    f.write(
        "fmt.rs",
        "// deps: itoa\nfn main() { let mut b = itoa::Buffer::new(); println!(\"{}\", b.format(42u8)); }\n",
    );
    assert_eq!(online(&f, &["fmt.rs"]), "42\n");
}

#[test]
#[ignore = "needs network access"]
fn real_dependency_with_features() {
    let f = Fixture::new();
    f.write(
        "json.rs",
        r##"// deps: serde[derive], serde_json
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug)]
struct Point { x: i32, y: i32 }

fn main() {
    let p: Point = serde_json::from_str(r#"{"x":1,"y":2}"#).unwrap();
    println!("{}", serde_json::to_string(&p).unwrap());
}
"##,
    );
    assert_eq!(online(&f, &["json.rs"]), "{\"x\":1,\"y\":2}\n");
}

#[test]
#[ignore = "needs network access"]
fn real_dependency_with_local_module() {
    // Dependencies and local modules together: the module uses the crate.
    let f = Fixture::new();
    f.write("util.rs", "pub fn fmt(n: u64) -> String { itoa::Buffer::new().format(n).to_string() }\n");
    f.write("both.rs", "// deps: itoa\nmod util;\nfn main() { println!(\"{}\", util::fmt(7)); }\n");
    assert_eq!(online(&f, &["both.rs"]), "7\n");
}

#[test]
#[ignore = "needs network access"]
fn underscore_name_resolves_to_hyphenated_crate() {
    let f = Fixture::new();
    f.write("pm.rs", "// deps: proc_macro2\nfn main() { println!(\"{}\", proc_macro2::Span::call_site().start().line); }\n");
    let out = f
        .cmd()
        .env_remove("RUSTRUN_INDEX")
        .env_remove("RUSTRUN_API")
        .args(["--print-manifest", "pm.rs"])
        .output()
        .unwrap();
    assert_success(&out);
    assert!(String::from_utf8(out.stdout).unwrap().contains("proc-macro2 = \""));
}

// ---------------------------------------------------------------- inference

#[test]
#[ignore = "needs network access"]
fn infers_serde_and_its_derive_feature() {
    // No header at all. Round 1: `serde`, `serde_json`. Round 2: the
    // feature table maps the missing `Serialize` derive to `serde/derive`.
    let f = Fixture::new();
    f.write(
        "json.rs",
        r##"use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug)]
struct Point { x: i32, y: i32 }

fn main() {
    let p: Point = serde_json::from_str(r#"{"x":1,"y":2}"#).unwrap();
    println!("{}", serde_json::to_string(&p).unwrap());
}
"##,
    );
    let out = f
        .cmd()
        .env_remove("RUSTRUN_INDEX")
        .env_remove("RUSTRUN_API")
        .args(["--yes", "json.rs"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "{\"x\":1,\"y\":2}\n");
    let err = stderr(&out);
    assert!(err.contains("enabling feature `derive` of `serde`"), "{err}");
}

#[test]
#[ignore = "needs network access"]
fn infers_tokio_with_table_and_gate_features() {
    // `#[tokio::main]` has no rustc hint (feature table); `tokio::time` does
    // (generic "gated behind" note).
    let f = Fixture::new();
    f.write(
        "t.rs",
        "#[tokio::main]\nasync fn main() {\n    tokio::time::sleep(std::time::Duration::from_millis(1)).await;\n    println!(\"slept\");\n}\n",
    );
    let out = f
        .cmd()
        .env_remove("RUSTRUN_INDEX")
        .env_remove("RUSTRUN_API")
        .args(["--yes", "t.rs"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "slept\n");
    let err = stderr(&out);
    for feature in ["macros", "rt-multi-thread", "time"] {
        assert!(err.contains(&format!("enabling feature `{feature}` of `tokio`")), "{feature}: {err}");
    }
}

#[test]
#[ignore = "needs network access"]
fn infers_uuid_v4_feature() {
    let f = Fixture::new();
    f.write("u.rs", "fn main() { println!(\"{}\", uuid::Uuid::new_v4().get_version_num()); }\n");
    assert_eq!(online(&f, &["--yes", "u.rs"]), "4\n");
}

#[test]
#[ignore = "needs network access"]
fn infers_serde_features_of_field_types_from_their_source() {
    // `Uuid` and `DateTime` only implement `Serialize` with their crates'
    // `serde` features. rustc doesn't say so (trait impls get no "gated
    // behind" note) and the feature table doesn't cover it: only reading
    // uuid's and chrono's source finds it.
    let f = Fixture::new();
    f.write(
        "event.rs",
        r#"use serde::Serialize;
#[derive(Serialize)]
struct Event { id: uuid::Uuid, at: chrono::DateTime<chrono::Utc> }
fn main() {
    let e = Event { id: uuid::Uuid::nil(), at: chrono::DateTime::UNIX_EPOCH };
    println!("{}", serde_json::to_string(&e).unwrap());
}
"#,
    );
    let out = f
        .cmd()
        .env_remove("RUSTRUN_INDEX")
        .env_remove("RUSTRUN_API")
        .args(["--yes", "event.rs"])
        .output()
        .unwrap();
    assert_success(&out);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "{\"id\":\"00000000-0000-0000-0000-000000000000\",\"at\":\"1970-01-01T00:00:00Z\"}\n"
    );
    let err = stderr(&out);
    for (feature, krate) in [("derive", "serde"), ("serde", "chrono"), ("serde", "uuid")] {
        assert!(
            err.contains(&format!("enabling feature `{feature}` of `{krate}` (gated in {krate}'s source)")),
            "{err}"
        );
    }
}
