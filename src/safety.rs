//! Safety checks before installing an *inferred* crate.
//!
//! Crate names that appear in LLM-written code are an attack surface
//! ("slopsquatting"): an attacker publishes a crate under a name models tend
//! to hallucinate, and build scripts and proc macros run arbitrary code at
//! compile time. Crates written in the header are the user's explicit
//! choice and are not checked. Crates rustrun *infers* must be approved:
//!
//! * interactively, after the list (with any concerns) is shown, or
//! * with `--yes`, which only accepts crates with **no** concerns. A
//!   flagged crate is never added automatically; listing it in
//!   `// deps:` is the explicit opt-in.
//!
//! Concerns: few downloads, recently published, a name that looks like a
//! typo of a `std` module, or metadata that couldn't be fetched.

use std::cell::{Cell, OnceCell};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

pub const DEFAULT_API: &str = "https://crates.io/api/v1";
/// All-time downloads below which an inferred crate is flagged.
pub const MIN_DOWNLOADS: u64 = 10_000;
/// Crates first published fewer than this many days ago are flagged.
pub const MIN_AGE_DAYS: i64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CrateInfo {
    pub downloads: u64,
    /// RFC 3339 timestamp; only the date part is used.
    pub created_at: String,
}

pub trait MetadataSource {
    /// `Ok(None)` if crates.io has no such crate.
    fn info(&self, name: &str) -> Result<Option<CrateInfo>>;
}

/// The crates.io web API, or a directory of `<name>.json` files in the same
/// shape (for tests and offline mirrors).
pub struct CratesIo {
    base: String,
    agent: OnceCell<ureq::Agent>,
    last_request: Cell<Option<Instant>>,
}

#[derive(Deserialize)]
struct ApiResponse {
    #[serde(rename = "crate")]
    krate: CrateInfo,
}

impl CratesIo {
    pub fn new(base: &str) -> Self {
        CratesIo {
            base: base.trim_end_matches('/').into(),
            agent: OnceCell::new(),
            last_request: Cell::new(None),
        }
    }

    fn is_http(&self) -> bool {
        self.base.starts_with("http://") || self.base.starts_with("https://")
    }
}

impl MetadataSource for CratesIo {
    fn info(&self, name: &str) -> Result<Option<CrateInfo>> {
        if !self.is_http() {
            let path = PathBuf::from(&self.base).join(format!("{name}.json"));
            return match std::fs::read_to_string(&path) {
                Ok(text) => Ok(Some(serde_json::from_str::<ApiResponse>(&text)?.krate)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
            };
        }
        // crates.io's crawler policy: at most one request per second.
        if let Some(last) = self.last_request.get() {
            let wait = Duration::from_secs(1).saturating_sub(last.elapsed());
            std::thread::sleep(wait);
        }
        self.last_request.set(Some(Instant::now()));
        let agent = self.agent.get_or_init(|| {
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(30)))
                .user_agent(concat!(
                    "rustrun/",
                    env!("CARGO_PKG_VERSION"),
                    " (https://github.com/CyrusD123/rustrun)"
                ))
                .build()
                .into()
        });
        // `?include=` skips the (large) version list.
        let url = format!("{}/crates/{name}?include=", self.base);
        match agent.get(&url).call() {
            Ok(mut resp) => {
                let text = resp.body_mut().read_to_string()?;
                Ok(Some(
                    serde_json::from_str::<ApiResponse>(&text)
                        .context("unexpected crates.io response")?
                        .krate,
                ))
            }
            Err(ureq::Error::StatusCode(404)) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to query {url}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Concern {
    FewDownloads(u64),
    RecentlyPublished { days: i64 },
    StdLookalike { module: &'static str },
    Unverified(String),
}

impl std::fmt::Display for Concern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Concern::FewDownloads(n) => write!(f, "only {n} downloads"),
            Concern::RecentlyPublished { days } if *days <= 0 => write!(f, "published today"),
            Concern::RecentlyPublished { days } => write!(f, "first published {days} days ago"),
            Concern::StdLookalike { module } => write!(f, "looks like a typo of `std::{module}`"),
            Concern::Unverified(why) => write!(f, "couldn't check crates.io metadata ({why})"),
        }
    }
}

/// Top-level `std` modules long enough for a one-edit typo to be telling.
const STD_MODULES: &[&str] = &[
    "alloc",
    "array",
    "ascii",
    "backtrace",
    "borrow",
    "boxed",
    "cell",
    "char",
    "clone",
    "collections",
    "convert",
    "default",
    "error",
    "ffi",
    "fmt",
    "future",
    "hash",
    "hint",
    "iter",
    "marker",
    "mem",
    "net",
    "num",
    "ops",
    "option",
    "panic",
    "path",
    "pin",
    "prelude",
    "primitive",
    "process",
    "ptr",
    "result",
    "slice",
    "str",
    "string",
    "sync",
    "task",
    "thread",
    "time",
    "vec",
];

/// Optimal-string-alignment distance (Levenshtein plus adjacent swaps).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// A name one edit away from a `std` module (`colections`), for names of at
/// least five characters so short real crates (`envy`, `syn`) aren't flagged.
pub fn std_lookalike(name: &str) -> Option<&'static str> {
    if name.len() < 5 {
        return None;
    }
    let n = name.to_ascii_lowercase();
    STD_MODULES.iter().copied().find(|m| edit_distance(&n, m) == 1)
}

/// Days since 1970-01-01 for a `YYYY-MM-DD...` string (proleptic Gregorian).
pub fn days_from_date(s: &str) -> Option<i64> {
    let mut it = s.get(..10)?.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

pub fn today() -> i64 {
    let secs =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    (secs / 86_400) as i64
}

pub fn assess(name: &str, info: &Result<Option<CrateInfo>>, today: i64) -> Vec<Concern> {
    let mut out = Vec::new();
    if let Some(module) = std_lookalike(name) {
        out.push(Concern::StdLookalike { module });
    }
    match info {
        Ok(Some(info)) => {
            if info.downloads < MIN_DOWNLOADS {
                out.push(Concern::FewDownloads(info.downloads));
            }
            match days_from_date(&info.created_at) {
                Some(created) if today - created < MIN_AGE_DAYS => {
                    out.push(Concern::RecentlyPublished { days: today - created })
                }
                Some(_) => {}
                None => out.push(Concern::Unverified(format!("bad date `{}`", info.created_at))),
            }
        }
        Ok(None) => out.push(Concern::Unverified("not found by the crates.io API".into())),
        Err(e) => out.push(Concern::Unverified(format!("{e:#}"))),
    }
    out
}

/// An inferred crate awaiting approval.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The identifier rustc couldn't resolve.
    pub ident: String,
    /// The crates.io package it maps to.
    pub package: String,
    pub version: String,
    pub downloads: Option<u64>,
    pub concerns: Vec<Concern>,
    /// Other packages (without concerns) that might provide `ident`, tried
    /// in order if this one turns out not to fit the code. Approving the
    /// candidate approves these too, so they're listed.
    pub alternatives: Vec<Alternative>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternative {
    pub package: String,
    pub version: String,
    pub downloads: Option<u64>,
}

impl Candidate {
    fn describe(&self) -> String {
        let mut s = format!("{} {}", self.package, self.version);
        if self.ident != self.package {
            s += &format!(" (for `{}`)", self.ident);
        }
        if let Some(d) = self.downloads {
            s += &format!(", {} downloads", human(d));
        }
        for c in &self.concerns {
            s += &format!("\n      ⚠ {c}");
        }
        for a in &self.alternatives {
            s += &format!("\n      or, if it doesn't fit the code: {} {}", a.package, a.version);
            if let Some(d) = a.downloads {
                s += &format!(", {} downloads", human(d));
            }
        }
        s
    }
}

fn human(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{}K", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// `--yes`: accept crates without concerns; refuse flagged ones.
    Yes,
    /// Ask on the terminal.
    Ask,
    /// No terminal and no `--yes`: refuse.
    Refuse,
}

/// Decide which candidates to add. Returns the approved list, or an error
/// explaining what the user needs to do.
pub fn approve(
    candidates: Vec<Candidate>,
    mode: Approval,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<Vec<Candidate>> {
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let list =
        |cs: &[Candidate]| cs.iter().map(|c| format!("  + {}", c.describe())).collect::<Vec<_>>().join("\n");
    let header_hint = |cs: &[Candidate]| {
        let names: Vec<_> = cs.iter().map(|c| c.package.as_str()).collect();
        format!("// deps: {}", names.join(", "))
    };
    match mode {
        Approval::Refuse => bail!(
            "this script uses crates that aren't in its header:\n{}\n\
             Re-run with --yes (or RUSTRUN_YES=1) to add them, or list them in the header:\n  {}",
            list(&candidates),
            header_hint(&candidates)
        ),
        Approval::Yes => {
            let flagged: Vec<Candidate> =
                candidates.iter().filter(|c| !c.concerns.is_empty()).cloned().collect();
            if !flagged.is_empty() {
                bail!(
                    "refusing to add flagged crates automatically:\n{}\n\
                     If you trust them, list them in the header:\n  {}",
                    list(&flagged),
                    header_hint(&flagged)
                );
            }
            writeln!(output, "rustrun: adding inferred dependencies:\n{}", list(&candidates))?;
            Ok(candidates)
        }
        Approval::Ask => {
            let flagged = candidates.iter().any(|c| !c.concerns.is_empty());
            writeln!(
                output,
                "rustrun: this script uses crates that aren't in its header:\n{}",
                list(&candidates)
            )?;
            if flagged {
                write!(output, "Some of these look suspicious. Type `yes` to add them anyway: ")?;
            } else {
                write!(output, "Add them? [y/N] ")?;
            }
            output.flush()?;
            let mut answer = String::new();
            input.read_line(&mut answer)?;
            let answer = answer.trim().to_ascii_lowercase();
            let ok = if flagged { answer == "yes" } else { answer == "y" || answer == "yes" };
            if !ok {
                bail!(
                    "not adding inferred dependencies (you can list them in the header instead:\n  {})",
                    header_hint(&candidates)
                );
            }
            Ok(candidates)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(downloads: u64, created: &str) -> Result<Option<CrateInfo>> {
        Ok(Some(CrateInfo { downloads, created_at: created.into() }))
    }

    #[test]
    fn dates() {
        assert_eq!(days_from_date("1970-01-01"), Some(0));
        assert_eq!(days_from_date("2000-03-01T00:00:00Z"), Some(11_017));
        assert_eq!(days_from_date("2026-11-29"), Some(20_786));
        assert_eq!(days_from_date("2024-02-29"), Some(19_782));
        assert_eq!(days_from_date("nope"), None);
        assert_eq!(days_from_date("2024-13-01"), None);
    }

    #[test]
    fn edit_distances() {
        assert_eq!(edit_distance("colections", "collections"), 1);
        assert_eq!(edit_distance("thraed", "thread"), 1); // swap
        assert_eq!(edit_distance("serde", "serde"), 0);
        assert_eq!(edit_distance("", "abc"), 3);
    }

    #[test]
    fn std_lookalikes() {
        assert_eq!(std_lookalike("colections"), Some("collections"));
        assert_eq!(std_lookalike("thraed"), Some("thread"));
        assert_eq!(std_lookalike("proces"), Some("process"));
        // Plurals are one edit away too, and are flagged on purpose.
        assert_eq!(std_lookalike("paths"), Some("path"));
        // Real crates that are near std names but short, or not one edit away.
        for ok in ["envy", "syn", "rand", "regex", "serde", "tokio", "chrono", "times2"] {
            assert_eq!(std_lookalike(ok), None, "{ok}");
        }
    }

    #[test]
    fn assessment() {
        let today = days_from_date("2026-11-29").unwrap();
        assert!(assess("serde", &info(1_800_000_000, "2014-12-05T00:00:00Z"), today).is_empty());
        assert_eq!(
            assess("shady", &info(12, "2026-11-28T10:00:00Z"), today),
            vec![Concern::FewDownloads(12), Concern::RecentlyPublished { days: 1 }]
        );
        assert_eq!(
            assess("colections", &info(50_000, "2020-01-01"), today),
            vec![Concern::StdLookalike { module: "collections" }]
        );
        assert!(matches!(assess("x", &Ok(None), today)[..], [Concern::Unverified(_)]));
        assert!(matches!(assess("x", &Err(anyhow::anyhow!("offline")), today)[..], [Concern::Unverified(_)]));
    }

    fn cand(name: &str, concerns: Vec<Concern>) -> Candidate {
        Candidate {
            ident: name.into(),
            package: name.into(),
            version: "1.0.0".into(),
            downloads: Some(5_000_000),
            concerns,
            alternatives: vec![],
        }
    }

    fn run(cs: Vec<Candidate>, mode: Approval, typed: &str) -> (Result<Vec<String>>, String) {
        let mut out = Vec::new();
        let res = approve(cs, mode, &mut typed.as_bytes(), &mut out)
            .map(|v| v.into_iter().map(|c| c.package).collect());
        (res, String::from_utf8(out).unwrap())
    }

    #[test]
    fn yes_accepts_clean_and_refuses_flagged() {
        let (res, out) = run(vec![cand("rand", vec![])], Approval::Yes, "");
        assert_eq!(res.unwrap(), ["rand"]);
        assert!(out.contains("rand 1.0.0, 5.0M downloads"), "{out}");

        let (res, _) =
            run(vec![cand("rand", vec![]), cand("shady", vec![Concern::FewDownloads(3)])], Approval::Yes, "");
        let err = format!("{:#}", res.unwrap_err());
        assert!(
            err.contains("shady") && err.contains("only 3 downloads") && err.contains("// deps: shady"),
            "{err}"
        );
        assert!(!err.contains("+ rand"), "only flagged crates are listed: {err}");
    }

    #[test]
    fn alternatives_are_listed() {
        let mut c = cand("md-5", vec![]);
        c.ident = "md5".into();
        c.alternatives = vec![Alternative {
            package: "md5".into(),
            version: "0.8.0".into(),
            downloads: Some(204_000_000),
        }];
        let (_, out) = run(vec![c], Approval::Yes, "");
        assert!(out.contains("md-5 1.0.0 (for `md5`)"), "{out}");
        assert!(out.contains("or, if it doesn't fit the code: md5 0.8.0, 204.0M downloads"), "{out}");
    }

    #[test]
    fn refuse_explains_how_to_proceed() {
        let (res, _) = run(vec![cand("rand", vec![])], Approval::Refuse, "");
        let err = format!("{:#}", res.unwrap_err());
        assert!(err.contains("--yes") && err.contains("// deps: rand"), "{err}");
    }

    #[test]
    fn interactive_prompt() {
        assert_eq!(run(vec![cand("rand", vec![])], Approval::Ask, "y\n").0.unwrap(), ["rand"]);
        assert!(run(vec![cand("rand", vec![])], Approval::Ask, "\n").0.is_err());
        assert!(run(vec![cand("rand", vec![])], Approval::Ask, "").0.is_err()); // EOF
        // Flagged crates need the full word.
        let flagged = || vec![cand("shady", vec![Concern::FewDownloads(3)])];
        assert!(run(flagged(), Approval::Ask, "y\n").0.is_err());
        let (res, out) = run(flagged(), Approval::Ask, "yes\n");
        assert_eq!(res.unwrap(), ["shady"]);
        assert!(out.contains("⚠ only 3 downloads") && out.contains("Type `yes`"), "{out}");
    }

    #[test]
    fn local_metadata_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.json"),
            r#"{"crate":{"downloads":7,"created_at":"2020-01-01T00:00:00Z","extra":1}}"#,
        )
        .unwrap();
        let api = CratesIo::new(dir.path().to_str().unwrap());
        assert_eq!(
            api.info("demo").unwrap(),
            Some(CrateInfo { downloads: 7, created_at: "2020-01-01T00:00:00Z".into() })
        );
        assert_eq!(api.info("missing").unwrap(), None);
    }
}
