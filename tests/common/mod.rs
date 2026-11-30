//! Shared helpers for the integration tests.
//!
//! Every test gets its own temporary "user" directory (where scripts are
//! written) and its own cache directory, so tests never see each other's
//! generated projects and never touch the real `~/.cache/rustrun`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct Fixture {
    pub root: tempfile::TempDir,
    pub cache: tempfile::TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        let f = Fixture { root: tempfile::tempdir().unwrap(), cache: tempfile::tempdir().unwrap() };
        std::fs::create_dir_all(f.base()).unwrap();
        f
    }

    /// The working directory for scripts. It is a subdirectory of the temp
    /// dir so tests can also write `../something` without escaping it.
    pub fn base(&self) -> PathBuf {
        self.root.path().join("w")
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.base().join(rel)
    }

    /// Write `contents` to `rel` (creating parent directories) and return its path.
    pub fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        path
    }

    /// A `rustrun` command that runs from the fixture root.
    pub fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustrun"));
        cmd.current_dir(self.base())
            .env("RUSTRUN_CACHE_DIR", self.cache.path())
            // Any test that resolves versions must opt in to a fake index.
            .env("RUSTRUN_INDEX", self.root.path().join("no-index-configured"))
            .env("RUSTRUN_API", self.root.path().join("no-api-configured"))
            .env_remove("RUSTRUN_YES")
            .env_remove("RUSTRUN_NO_INFER")
            .env_remove("CARGO_TARGET_DIR");
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    /// Run and assert success, returning stdout.
    pub fn run_ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_success(&out);
        String::from_utf8(out.stdout).unwrap()
    }

    /// The hidden project directories rustrun has created so far.
    pub fn projects(&self) -> Vec<PathBuf> {
        let dir = self.cache.path().join("projects");
        let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
        let mut v: Vec<_> = rd.map(|e| e.unwrap().path()).collect();
        v.sort();
        v
    }
}

pub fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "rustrun failed with {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Lay out a fake sparse index: `crates` is `(name, [(version, rust_version, features)])`.
/// `(version, rust_version, features)`
pub type FakeVersion<'a> = (&'a str, Option<&'a str>, &'a [&'a str]);

pub fn write_index(dir: &Path, crates: &[(&str, &[FakeVersion])]) {
    for (name, versions) in crates {
        let rel = rustrun::resolve::index_path(name);
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines: Vec<String> = versions
            .iter()
            .map(|(vers, rv, features)| {
                let features: serde_json::Map<String, serde_json::Value> =
                    features.iter().map(|f| (f.to_string(), serde_json::json!([]))).collect();
                serde_json::json!({
                    "name": name, "vers": vers, "deps": [], "cksum": "0",
                    "features": features, "yanked": false, "rust_version": rv,
                })
                .to_string()
            })
            .collect();
        std::fs::write(path, lines.join("\n")).unwrap();
    }
}

/// Snapshot of every file under `dir` with its contents, for "rustrun left
/// the user's directory untouched" assertions.
pub fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.strip_prefix(dir).unwrap().to_path_buf(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// A crate in the fake registry: real source Cargo compiles (through a
/// vendored directory source), plus matching sparse-index and crates.io API
/// entries, so the whole inference loop runs offline.
pub struct FakeCrate {
    pub name: &'static str,
    pub version: &'static str,
    pub features: &'static [&'static str],
    pub lib_rs: &'static str,
    pub proc_macro: bool,
    /// `[lib] name`, when it differs from the package name.
    pub lib_name: Option<&'static str>,
    /// Dependencies on other fake crates: `(name, optional)`.
    pub deps: &'static [(&'static str, bool)],
    /// Features that enable something: `(feature, [what it enables])`.
    pub feature_defs: &'static [(&'static str, &'static [&'static str])],
    pub downloads: u64,
    pub created: &'static str,
}

impl FakeCrate {
    pub const fn new(name: &'static str, lib_rs: &'static str) -> Self {
        FakeCrate {
            name,
            version: "1.0.0",
            features: &[],
            lib_rs,
            proc_macro: false,
            lib_name: None,
            deps: &[],
            feature_defs: &[],
            downloads: 5_000_000,
            created: "2015-05-15T00:00:00Z",
        }
    }
}

impl Fixture {
    fn registry_dir(&self) -> PathBuf {
        self.root.path().join("registry")
    }

    pub fn registry(&self, crates: &[FakeCrate]) {
        let reg = self.registry_dir();
        for c in crates {
            let dir = reg.join("vendor").join(c.name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            let mut toml = format!(
                "[package]\nname = \"{}\"\nversion = \"{}\"\nedition = \"2021\"\n",
                c.name, c.version
            );
            if c.proc_macro || c.lib_name.is_some() {
                toml += "\n[lib]\n";
            }
            if c.proc_macro {
                toml += "proc-macro = true\n";
            }
            if let Some(lib) = c.lib_name {
                toml += &format!("name = \"{lib}\"\n");
            }
            toml += "\n[dependencies]\n";
            for (dep, optional) in c.deps {
                toml += &format!("{dep} = {{ version = \"1\", optional = {optional} }}\n");
            }
            toml += "\n[features]\n";
            for f in c.features {
                toml += &format!("{f} = []\n");
            }
            for (f, enables) in c.feature_defs {
                let list: Vec<String> = enables.iter().map(|e| format!("\"{e}\"")).collect();
                toml += &format!("{f} = [{}]\n", list.join(", "));
            }
            std::fs::write(dir.join("Cargo.toml"), toml).unwrap();
            std::fs::write(dir.join("src/lib.rs"), c.lib_rs).unwrap();
            std::fs::write(dir.join(".cargo-checksum.json"), r#"{"files":{},"package":null}"#).unwrap();

            let features = c
                .features
                .iter()
                .map(|f| (f.to_string(), serde_json::json!([])))
                .chain(c.feature_defs.iter().map(|(f, e)| (f.to_string(), serde_json::json!(e))))
                .collect::<serde_json::Map<_, _>>();
            let line = serde_json::json!({
                "name": c.name, "vers": c.version, "deps": [], "cksum": "0",
                "features": features, "yanked": false,
            });
            let idx = reg.join("index").join(rustrun::resolve::index_path(c.name));
            std::fs::create_dir_all(idx.parent().unwrap()).unwrap();
            std::fs::write(idx, line.to_string()).unwrap();

            let api = serde_json::json!({ "crate": { "downloads": c.downloads, "created_at": c.created } });
            std::fs::create_dir_all(reg.join("api")).unwrap();
            std::fs::write(reg.join("api").join(format!("{}.json", c.name)), api.to_string()).unwrap();
        }
        // Cargo finds this config from the hidden project's directory, which
        // lives under the cache root.
        let cfg = self.cache.path().join(".cargo");
        std::fs::create_dir_all(&cfg).unwrap();
        let vendor = reg.join("vendor");
        std::fs::write(
            cfg.join("config.toml"),
            format!(
                "[source.crates-io]\nreplace-with = \"fake\"\n\n[source.fake]\ndirectory = {}\n",
                toml::Value::String(vendor.to_str().unwrap().into())
            ),
        )
        .unwrap();
    }

    /// Make the index and API unreachable, keeping the vendored sources.
    pub fn go_offline(&self) {
        let reg = self.registry_dir();
        std::fs::remove_dir_all(reg.join("index")).unwrap();
        std::fs::remove_dir_all(reg.join("api")).unwrap();
    }

    /// A command wired to the fake registry.
    pub fn icmd(&self) -> Command {
        let reg = self.registry_dir();
        let mut cmd = self.cmd();
        cmd.env("RUSTRUN_INDEX", reg.join("index")).env("RUSTRUN_API", reg.join("api"));
        cmd
    }

    pub fn irun(&self, args: &[&str]) -> Output {
        self.icmd().args(args).output().unwrap()
    }
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
