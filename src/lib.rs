//! rustrun: run a standalone Rust script without writing a Cargo.toml.
//!
//! Dependencies may be listed by name in an ordinary Rust comment at the top
//! of the script (`// deps: serde[derive]`), and anything not listed is
//! *inferred* from the compiler's own errors: build, read rustc's JSON
//! diagnostics for missing crates and feature-gated items, add them, rebuild.
//! Versions are derived automatically from crates.io. The generated manifest
//! lives in a cache directory and points Cargo at the original, unmodified
//! script, so compile-time relative paths (`mod`, `include!`, ...) work.
//!
//! Scripts must define `fn main()`. Wrapping code in a synthetic `main` would
//! require compiling a modified copy, which breaks relative imports.

pub mod diagnostics;
pub mod gates;
pub mod header;
pub mod infer;
pub mod manifest;
pub mod project;
pub mod resolve;
pub mod rustc_wrapper;
pub mod safety;

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use diagnostics::{Finding, Message};
use header::{DepSpec, Header};
use infer::{InferredState, normalize};
use resolve::{LazyIndex, ResolvedDep};
use safety::{Approval, Candidate, CratesIo, MetadataSource};

/// Everything the CLI can ask for.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub script: PathBuf,
    pub args: Vec<OsString>,
    pub release: bool,
    /// Print the generated manifest instead of building and running.
    pub print_manifest: bool,
    /// Re-resolve versions of crates without an explicit requirement.
    pub update: bool,
    /// Delete this script's cached project.
    pub clean: bool,
    pub cache_dir: Option<PathBuf>,
    /// Sparse index base URL, or a directory laid out like one.
    pub index: Option<String>,
    /// crates.io API base URL, or a directory of `<crate>.json` files.
    pub api: Option<String>,
    /// Accept inferred crates that pass the safety checks without asking.
    pub yes: bool,
    /// Only use the header; never infer dependencies.
    pub no_infer: bool,
}

/// The script and where its hidden project lives.
struct Script {
    path: PathBuf,
    header: Header,
    project_dir: PathBuf,
}

fn load_script(opts: &Options) -> Result<Script> {
    let path = dunce::canonicalize(&opts.script)
        .with_context(|| format!("cannot find script `{}`", opts.script.display()))?;
    if !path.is_file() {
        bail!("`{}` is not a file", opts.script.display());
    }
    let source = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut header = header::parse(&source)?;
    header.resolve_paths(script_dir(&path));
    let cache_root = cache_root(opts)?;
    let project_dir = project::project_dir(&cache_root, &path);
    std::fs::create_dir_all(&project_dir).with_context(|| format!("creating {}", project_dir.display()))?;
    Ok(Script { path, header, project_dir })
}

/// The cache root, made absolute: Cargo runs from inside it, where a
/// relative path would no longer point at the same place.
fn cache_root(opts: &Options) -> Result<PathBuf> {
    let root = opts.cache_dir.clone().unwrap_or_else(project::default_cache_root);
    std::path::absolute(&root).with_context(|| format!("invalid cache directory `{}`", root.display()))
}

/// Shared, lazily initialised resources for one run.
struct Ctx<'a> {
    opts: &'a Options,
    script: Script,
    index: LazyIndex,
    api: CratesIo,
    rustc: OnceCell<Option<semver::Version>>,
}

impl Ctx<'_> {
    fn rustc(&self) -> Option<&semver::Version> {
        self.rustc.get_or_init(resolve::rustc_version).as_ref()
    }
}

/// The hidden project as written for one build.
struct Prepared {
    manifest_path: PathBuf,
    manifest: String,
    bin_name: String,
    deps: Vec<ResolvedDep>,
}

/// Resolve versions for `specs` and write the hidden project's manifest.
fn prepare(ctx: &Ctx, specs: &[DepSpec], update: bool, warnings: &mut Vec<String>) -> Result<Prepared> {
    let script = &ctx.script;
    let cache_path = script.project_dir.join("resolved.json");
    let mut cache = resolve::ResolutionCache::load(&cache_path);
    let rustc = if specs.iter().any(|d| d.req.is_none() && d.path.is_none()) { ctx.rustc() } else { None };
    let deps = resolve::resolve(specs, &ctx.index, rustc, &mut cache, update, warnings)?;
    cache.save(&cache_path)?;

    let stem = script.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let dep_names: Vec<&str> = deps.iter().map(|d| d.name.as_str()).collect();
    let name = project::sanitize_name(&stem, &dep_names);
    let manifest = manifest::render(&manifest::ManifestInput {
        package_name: &name,
        bin_name: &name,
        script_path: &script.path,
        edition: script.header.edition.as_deref().unwrap_or(manifest::DEFAULT_EDITION),
        deps: &deps,
    })?;

    let manifest_path = script.project_dir.join("Cargo.toml");
    // Only rewrite when it changed, to keep Cargo's freshness checks cheap.
    if std::fs::read_to_string(&manifest_path).ok().as_deref() != Some(manifest.as_str()) {
        std::fs::write(&manifest_path, &manifest)
            .with_context(|| format!("writing {}", manifest_path.display()))?;
    }
    Ok(Prepared { manifest_path, manifest, bin_name: name, deps })
}

struct BuildOutcome {
    success: bool,
    code: i32,
    messages: Vec<Message>,
    /// Cargo's own (non-JSON) output, e.g. "could not compile".
    stderr: String,
    bin: PathBuf,
}

fn script_dir(script: &Path) -> &Path {
    script.parent().unwrap_or(Path::new("/"))
}

fn build(ctx: &Ctx, p: &Prepared, release: bool) -> Result<BuildOutcome> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target_dir = ctx.script.project_dir.join("target");
    let format = if std::io::stderr().is_terminal() { "json-diagnostic-rendered-ansi" } else { "json" };
    let mut cmd = Command::new(cargo);
    // `cargo rustc` (rather than `build`) so the extra flag reaches only the
    // script's crate: `--force-warn` reports unused (wrongly inferred)
    // dependencies even under `#![deny(warnings)]`, without rebuilding deps.
    cmd.args(["rustc", "--quiet", "--bin", &p.bin_name, "--message-format", format])
        .arg("--manifest-path")
        .arg(&p.manifest_path)
        .arg("--target-dir")
        .arg(&target_dir);
    if release {
        cmd.arg("--release");
    }
    cmd.args(["--", "--force-warn", "unused_crate_dependencies"])
        // Build from the cache dir so the script directory's own
        // `.cargo/config.toml` or workspace never interferes.
        .current_dir(&ctx.script.project_dir)
        // Escape hatch for code that wants the script's location at compile time.
        .env("RUSTRUN_SCRIPT_DIR", script_dir(&ctx.script.path))
        .env("RUSTRUN_SCRIPT_PATH", &ctx.script.path)
        .stdin(Stdio::null());
    // Cargo 1.100+ hides the lint above from us unless rustc runs through our wrapper.
    rustc_wrapper::configure(&mut cmd);
    let out = cmd.output().context("failed to run `cargo` (is it installed and on PATH?)")?;
    let profile = if release { "release" } else { "debug" };
    Ok(BuildOutcome {
        success: out.status.success(),
        code: out.status.code().unwrap_or(101),
        messages: diagnostics::parse_cargo_output(&String::from_utf8_lossy(&out.stdout), &p.bin_name),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        bin: target_dir.join(profile).join(format!("{}{}", p.bin_name, std::env::consts::EXE_SUFFIX)),
    })
}

fn is_unused_lint(m: &Message) -> bool {
    m.diagnostic.code() == Some("unused_crate_dependencies")
}

/// Show a failed build the way cargo would have, plus our own notes.
fn report_failure(script: &Path, out: &BuildOutcome, notes: &[String]) -> i32 {
    eprint!(
        "{}",
        diagnostics::render(&out.messages, &|m| (m.ours && !is_unused_lint(m)) || m.diagnostic.is_error())
    );
    eprint!("{}", out.stderr);
    for n in notes {
        eprintln!("note: {n}");
    }
    if std::fs::read_to_string(script).is_ok_and(|s| !s.contains("fn main")) {
        eprintln!("note: rustrun scripts must define `fn main()`");
    }
    out.code
}

/// Run the script's binary in the *caller's* working directory, so runtime
/// relative paths behave exactly as they would for any other program.
fn exec(bin: &Path, script: &Path, args: &[OsString]) -> Result<i32> {
    let mut cmd = Command::new(bin);
    cmd.args(args).env("RUSTRUN_SCRIPT_PATH", script).env("RUSTRUN_SCRIPT_DIR", script_dir(script));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(err).with_context(|| format!("failed to execute {}", bin.display()))
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().with_context(|| format!("failed to execute {}", bin.display()))?;
        Ok(status.code().unwrap_or(1))
    }
}

/// Does `feature` exist on the version of `spec` we would use? Only needed
/// for the feature table; rustc's own "gated behind" notes are always right.
fn feature_exists(ctx: &Ctx, spec: &DepSpec, feature: &str) -> Result<bool> {
    if let Some(path) = &spec.path {
        return Ok(resolve::local_package(path)?.features.contains(feature));
    }
    let Some((_, entries)) = resolve::find(&ctx.index, &spec.name)? else { return Ok(false) };
    let req = spec.req.as_deref().map(semver::VersionReq::parse).transpose()?;
    let sel = resolve::select_version(&entries, req.as_ref(), ctx.rustc())?;
    Ok(sel.entry.available_features().contains(feature))
}

/// Every package that might provide the library `ident`, best first:
/// crates without safety concerns before flagged ones, then by downloads,
/// with the same-name crate winning ties. See [`infer::package_variants`].
fn package_options(ctx: &Ctx, ident: &str, is_dep: &dyn Fn(&str) -> bool) -> Result<Vec<Candidate>> {
    let today = safety::today();
    let mut options: Vec<Candidate> = Vec::new();
    for variant in infer::package_variants(ident) {
        let Some((package, entries)) = resolve::find(&ctx.index, &variant)? else { continue };
        if options.iter().any(|o| o.package == package) || is_dep(&package) {
            continue;
        }
        let version = resolve::select_version(&entries, None, ctx.rustc())?.version.to_string();
        let info = ctx.api.info(&package);
        let mut concerns = safety::assess(&package, &info, today);
        // The spelling in the code matters for typo checks too (`colections`).
        if let Some(module) = safety::std_lookalike(ident)
            && !concerns.contains(&safety::Concern::StdLookalike { module })
        {
            concerns.push(safety::Concern::StdLookalike { module });
        }
        let downloads = info.ok().flatten().map(|i| i.downloads);
        options.push(Candidate {
            ident: ident.to_string(),
            package,
            version,
            downloads,
            concerns,
            alternatives: Vec::new(),
        });
    }
    options.sort_by_key(|o| {
        (
            !o.concerns.is_empty(),
            std::cmp::Reverse(o.downloads.unwrap_or(0)),
            normalize(&o.package) != normalize(ident),
        )
    });
    Ok(options)
}

/// The packages tried for one identifier in this run, with how many of the
/// code's `ident::` paths each failed to provide.
#[derive(Default)]
struct SwapHistory {
    tried: Vec<(String, usize)>,
    /// Alternatives are exhausted and the best fit was chosen.
    settled: bool,
}

/// One inference step after a failed build. Returns whether anything
/// changed (if not, the failure is final).
#[allow(clippy::too_many_arguments)]
fn infer_round(
    ctx: &Ctx,
    state: &mut InferredState,
    specs: &[DepSpec],
    prepared: &Prepared,
    out: &BuildOutcome,
    tried: &mut BTreeSet<String>,
    history: &mut std::collections::BTreeMap<String, SwapHistory>,
    notes: &mut Vec<String>,
) -> Result<bool> {
    // A spec as written plus the package it resolved to (`proc_macro2` → `proc-macro2`).
    let spec_for = |name: &str| -> Option<&DepSpec> {
        let n = normalize(name);
        specs
            .iter()
            .zip(&prepared.deps)
            .find(|(s, d)| normalize(&s.name) == n || normalize(&d.name) == n)
            .map(|(s, _)| s)
    };
    let found = diagnostics::findings(&out.messages, &|n: &str| spec_for(n).is_some());
    let mut progressed = false;
    let mut featured = BTreeSet::new();
    let mut enable = |state: &mut InferredState, spec: &DepSpec, feature: &str, why: &str| {
        if !spec.features.iter().any(|f| f == feature) && state.add_feature(&spec.name, feature) {
            eprintln!("rustrun: enabling feature `{feature}` of `{}` ({why})", spec.name);
            featured.insert(normalize(&spec.name));
            return true;
        }
        false
    };

    // 1. Features: they never need approval. Sources, most reliable first:
    //    rustc's own "gated behind" note; the dependency's source code
    //    (macros, methods and trait impls, which rustc is silent about); and
    //    last, the hand-written table.
    let dep_names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
    let needs_source =
        found.iter().any(|f| matches!(f, Finding::MissingItem { .. } | Finding::MissingImpl { .. }));
    let sources = if needs_source {
        gates::packages(&prepared.manifest_path, &ctx.script.project_dir).unwrap_or_else(|e| {
            notes.push(format!("couldn't read dependency sources to look for feature gates: {e:#}"));
            Default::default()
        })
    } else {
        Default::default()
    };
    // `(spec, package source)` for each dependency we can read.
    let readable: Vec<(&DepSpec, &gates::Package)> = specs
        .iter()
        .zip(&prepared.deps)
        .filter_map(|(s, d)| Some((s, sources.get(&normalize(&d.name))?)))
        .collect();
    // `(spec, feature, explanation)` for every gate the sources reveal.
    let from_source = |query: &gates::Query, only: Option<&str>| -> Vec<(&DepSpec, String, String)> {
        let mut out = Vec::new();
        for (spec, pkg) in &readable {
            if only.is_some_and(|o| spec_for(o).map(|s| &s.name) != Some(&spec.name)) {
                continue;
            }
            for feature in gates::features_for(pkg, query).unwrap_or_default() {
                out.push((*spec, feature, format!("gated in {}'s source", pkg.name)));
            }
        }
        out
    };
    for f in &found {
        match f {
            Finding::GatedFeature { krate, feature } => {
                if let Some(spec) = spec_for(krate) {
                    progressed |= enable(state, spec, feature, "rustc: the item is gated behind it");
                }
            }
            Finding::MissingImpl { trait_, self_ty } => {
                let q = gates::Query::Impl { trait_: trait_.clone(), self_ty: self_ty.clone() };
                for (spec, feature, why) in from_source(&q, None) {
                    progressed |= enable(state, spec, &feature, &why);
                }
            }
            Finding::MissingItem { qualifier, item, root, kind } => {
                let query = match kind {
                    diagnostics::ItemKind::Macro => {
                        gates::Query::Item { name: item.clone(), macro_only: true }
                    }
                    diagnostics::ItemKind::Method { self_ty } => {
                        gates::Query::Method { name: item.clone(), self_ty: self_ty.clone() }
                    }
                    diagnostics::ItemKind::Any => {
                        gates::Query::Item { name: item.clone(), macro_only: false }
                    }
                };
                // Reached through a dependency (`tokio::main`): search only it.
                // Through a local path: no dependency can help, except for
                // methods, whose type may come from anywhere.
                let root_dep = root.as_deref().filter(|r| spec_for(r).is_some());
                let is_method = matches!(kind, diagnostics::ItemKind::Method { .. });
                let search = root.is_none() || root_dep.is_some() || is_method;
                let only = if is_method { None } else { root_dep };
                let found_gates = if search { from_source(&query, only) } else { Vec::new() };
                if !found_gates.is_empty() {
                    for (spec, feature, why) in found_gates {
                        progressed |= enable(state, spec, &feature, &why);
                    }
                    continue;
                }
                for (dep, feature) in infer::table_features(qualifier.as_deref(), item, &dep_names) {
                    let Some(spec) = spec_for(&dep) else { continue };
                    if feature_exists(ctx, spec, &feature)? {
                        progressed |= enable(state, spec, &feature, "from rustrun's feature table");
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Swaps: an inferred crate doesn't fit the code. Either its library
    //    isn't actually called `ident` (rustc still can't find `ident`), or
    //    it lacks items the code uses through `ident::` and no feature
    //    explains that. Move on to the next approved alternative.
    //
    //    The same errors also come from a typo (`md5::compte`) or code
    //    written for an older version of the *right* crate. So every crate
    //    tried gets a score (how many `ident::` paths it fails to provide),
    //    and once the alternatives run out we go back to the best-scoring
    //    one. The final errors are then about the most plausible crate.
    let mut swapped_idents = BTreeSet::new();
    for (key, ident) in state
        .crates
        .iter()
        .filter(|(_, c)| c.inferred)
        .filter_map(|(k, c)| Some((k.clone(), c.ident.clone()?)))
        .collect::<Vec<_>>()
    {
        if featured.contains(&normalize(&key)) {
            continue;
        }
        let i = normalize(&ident);
        let unresolved =
            found.iter().any(|f| matches!(f, Finding::MissingCrate { name } if normalize(name) == i));
        let missing_items = found
            .iter()
            .filter(|f| matches!(f, Finding::MissingItem { root: Some(r), .. } if normalize(r) == i))
            .count();
        if !unresolved && missing_items == 0 {
            continue;
        }
        swapped_idents.insert(i);
        let score = if unresolved { usize::MAX } else { missing_items };
        let h = history.entry(ident.clone()).or_default();
        if h.settled {
            continue;
        }
        let why =
            if unresolved { "its library isn't named" } else { "it doesn't have what the code uses from" };
        match state.swap(&key) {
            Some(next) => {
                eprintln!("rustrun: `{key}` doesn't fit ({why} `{ident}`); trying `{next}` instead");
                h.tried.push((key, score));
                progressed = true;
            }
            None if h.tried.is_empty() => {}
            None => {
                h.tried.push((key.clone(), score));
                h.settled = true;
                // Fewest problems wins; ties go to the earlier (higher-ranked) choice.
                let best = h
                    .tried
                    .iter()
                    .enumerate()
                    .min_by_key(|(n, (_, s))| (*s, *n))
                    .map(|(_, (p, _))| p.clone());
                let best = best.expect("tried is non-empty");
                let tried: Vec<String> = h.tried.iter().map(|(p, _)| format!("`{p}`")).collect();
                if best != key {
                    eprintln!("rustrun: no alternative fits `{ident}` better; going back to `{best}`");
                    state.replace_inferred(&key, &best, &ident);
                    progressed = true;
                }
                notes.push(format!(
                    "tried {} for `{ident}`, and none provides everything the code uses from `{ident}`. \
                     The errors above are against `{best}`, the closest fit: check the code for a \
                     misspelled name, or pin the version it was written for (`// deps: {best}@<version>`). \
                     If `{best}` is the wrong crate, name the right one in the header.",
                    tried.join(", ")
                ));
            }
        }
    }

    // 3. New crates, which need approval.
    let mut candidates = Vec::new();
    for f in &found {
        let Finding::MissingCrate { name } = f else { continue };
        if swapped_idents.contains(&normalize(name)) {
            continue;
        }
        if spec_for(name).is_some() {
            notes.push(format!(
                "`{name}` is a dependency, but rustc can't find a library by that name; \
                 its crate may use a different library name"
            ));
            continue;
        }
        if ctx.script.header.exclude.iter().any(|e| normalize(e) == normalize(name)) {
            notes.push(format!("not inferring `{name}`: excluded by `!{name}` in the header"));
            continue;
        }
        if !tried.insert(normalize(name)) {
            continue;
        }
        let mut options = package_options(ctx, name, &|p: &str| spec_for(p).is_some())?;
        if options.is_empty() {
            notes.push(format!(
                "`{name}` is not a local item, and there is no crate by that name on crates.io"
            ));
            continue;
        }
        let mut chosen = options.remove(0);
        // Only alternatives that pass the safety checks may be tried later.
        chosen.alternatives = options
            .into_iter()
            .filter(|o| o.concerns.is_empty())
            .map(|o| safety::Alternative { package: o.package, version: o.version, downloads: o.downloads })
            .collect();
        candidates.push(chosen);
    }

    // 4. Approval.
    if !candidates.is_empty() {
        let mode = if ctx.opts.yes {
            Approval::Yes
        } else if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
            Approval::Ask
        } else {
            Approval::Refuse
        };
        let accepted =
            safety::approve(candidates, mode, &mut std::io::stdin().lock(), &mut std::io::stderr())?;
        for c in accepted {
            let alternatives = c.alternatives.iter().map(|a| a.package.clone()).collect();
            state.add_crate_for(&c.package, &c.ident, alternatives);
            progressed = true;
        }
    }
    Ok(progressed)
}

/// The whole pipeline. Returns the process exit code.
pub fn run(opts: &Options) -> Result<i32> {
    if opts.clean {
        let script = dunce::canonicalize(&opts.script)
            .with_context(|| format!("cannot find script `{}`", opts.script.display()))?;
        let root = cache_root(opts)?;
        let dir = project::project_dir(&root, &script);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
        }
        return Ok(0);
    }

    let ctx = Ctx {
        opts,
        script: load_script(opts)?,
        index: LazyIndex::new(opts.index.as_deref().unwrap_or(resolve::DEFAULT_INDEX)),
        api: CratesIo::new(opts.api.as_deref().unwrap_or(safety::DEFAULT_API)),
        rustc: OnceCell::new(),
    };
    let infer = !opts.no_infer;
    let state_path = ctx.script.project_dir.join("inferred.json");
    let mut state = if infer { InferredState::load(&state_path) } else { InferredState::default() };
    state.reconcile(&ctx.script.header);

    let mut seen_warnings = BTreeSet::new();
    let mut tried = BTreeSet::new();
    let mut history = std::collections::BTreeMap::new();
    let mut notes = Vec::new();
    let mut update = opts.update;
    for round in 1..=infer::MAX_ROUNDS {
        let specs = state.merged_specs(&ctx.script.header);
        let mut warnings = Vec::new();
        let prepared = prepare(&ctx, &specs, update, &mut warnings)?;
        update = false;
        for w in warnings {
            if seen_warnings.insert(w.clone()) {
                eprintln!("warning: {w}");
            }
        }
        if opts.print_manifest {
            print!("{}", prepared.manifest);
            return Ok(0);
        }

        let out = build(&ctx, &prepared, opts.release)?;
        if out.success {
            if infer {
                // Drop inferred crates the script turned out not to use.
                let mut pruned = Vec::new();
                for f in diagnostics::findings(&out.messages, &|_| false) {
                    if let Finding::UnusedCrate { name } = f
                        && let Some(key) = state.remove_inferred(&name)
                    {
                        pruned.push(key);
                    }
                }
                if !pruned.is_empty() {
                    eprintln!("rustrun: removing unused inferred dependencies: {}", pruned.join(", "));
                    // The binary we just built is fine to run; the next run
                    // rebuilds without the extra crates.
                    prepare(&ctx, &state.merged_specs(&ctx.script.header), false, &mut Vec::new())?;
                }
                state.settle();
                state.save(&state_path)?;
            }
            eprint!("{}", diagnostics::render(&out.messages, &|m| m.ours && !is_unused_lint(m)));
            return exec(&out.bin, &ctx.script.path, &opts.args);
        }

        if !infer || round == infer::MAX_ROUNDS {
            return Ok(report_failure(&ctx.script.path, &out, &notes));
        }
        if !infer_round(&ctx, &mut state, &specs, &prepared, &out, &mut tried, &mut history, &mut notes)? {
            return Ok(report_failure(&ctx.script.path, &out, &notes));
        }
        state.save(&state_path)?;
    }
    unreachable!("the last round always returns")
}
