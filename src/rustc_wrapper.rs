//! rustrun as its own `RUSTC_WORKSPACE_WRAPPER`, so rustc's
//! `unused_crate_dependencies` warnings reach us on every Cargo version.
//!
//! Since 1.100, Cargo passes `--json=...,unused-externs-silent` to rustc.
//! rustc then sends unused dependencies to Cargo as a private report
//! instead of a warning, and Cargo doesn't forward that report, so
//! `--force-warn unused_crate_dependencies` produces nothing and wrongly
//! inferred crates are never pruned. Cargo runs a workspace wrapper only
//! for the script's own crate. Ours removes `unused-externs-silent` and
//! runs rustc, so the ordinary warning appears in Cargo's JSON output again.

use std::ffi::{OsStr, OsString};
use std::process::{Command, ExitCode};

/// Set on the `cargo` we spawn. Its value is the path of rustc, or of a
/// workspace wrapper the user had already configured.
const ACTIVE: &str = "RUSTRUN_AS_RUSTC_WRAPPER";
const INNER: &str = "RUSTRUN_INNER_WORKSPACE_WRAPPER";
const CARGO_VAR: &str = "RUSTC_WORKSPACE_WRAPPER";

/// Make `cmd` (a cargo build) run rustc through this executable.
pub fn configure(cmd: &mut Command) {
    let Ok(exe) = std::env::current_exe() else { return };
    // Keep a wrapper the user configured: ours runs it in place of rustc.
    let inner = std::env::var_os(CARGO_VAR).filter(|v| !v.is_empty()).unwrap_or_default();
    cmd.env(CARGO_VAR, exe).env(ACTIVE, "1").env(INNER, inner);
}

/// If cargo started this process as the wrapper, run rustc and return its
/// exit code. Call this first in `main`.
pub fn run_if_wrapper() -> Option<ExitCode> {
    std::env::var_os(ACTIVE)?;
    let mut args = std::env::args_os().skip(1);
    let rustc = args.next()?;
    let inner = std::env::var_os(INNER).filter(|v| !v.is_empty());
    let mut cmd = match inner {
        Some(w) => {
            let mut c = Command::new(w);
            c.arg(rustc);
            c
        }
        None => Command::new(rustc),
    };
    cmd.args(args.map(|a| strip_silent(&a)));
    // Anything rustc starts (proc macros run in-process, but linkers etc.)
    // should not see these.
    cmd.env_remove(ACTIVE).env_remove(INNER);
    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or(101),
        Err(e) => {
            eprintln!("rustrun: failed to run rustc: {e}");
            101
        }
    };
    Some(ExitCode::from(u8::try_from(code).unwrap_or(101)))
}

/// `--json=a,unused-externs-silent,b` → `--json=a,b`. Other arguments are unchanged.
fn strip_silent(arg: &OsStr) -> OsString {
    let Some(list) = arg.to_str().and_then(|s| s.strip_prefix("--json=")) else {
        return arg.to_owned();
    };
    let kept: Vec<&str> = list.split(',').filter(|k| *k != "unused-externs-silent").collect();
    format!("--json={}", kept.join(",")).into()
}

#[cfg(test)]
mod tests {
    use super::strip_silent;

    fn s(a: &str) -> String {
        strip_silent(a.as_ref()).into_string().unwrap()
    }

    #[test]
    fn removes_only_the_silent_flag() {
        assert_eq!(
            s("--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent"),
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat"
        );
        assert_eq!(s("--json=unused-externs-silent,artifacts"), "--json=artifacts");
        assert_eq!(s("--json=artifacts"), "--json=artifacts");
        assert_eq!(s("--error-format=json"), "--error-format=json");
        assert_eq!(s("unused-externs-silent"), "unused-externs-silent");
    }
}
