# Roadmap

The design behind dependency inference, including what the compiler can and
can't tell rustrun, is in
[docs/dependency-inference.md](docs/dependency-inference.md).

## Done

- Dependencies named in a comment header, with versions resolved the way
  `cargo add` resolves them
- Multi-file scripts compiled in place, so `mod`, `#[path]` and `include!`
  work relative to the script
- Crates and features inferred from compiler errors, so no header is needed
- Library names that differ from the package name (`use ini` is the
  `rust-ini` package; `md5` vs `md-5`), found by name patterns and settled
  by compile errors
- Feature gates found in a dependency's source (macros, methods and trait
  impls, which rustc gives no hint about)
- Safety checks and approval for inferred crates
- Local path dependencies, `default-features = false` and multi-comparator
  requirements (`>=1.2, <1.5`) in the header

## Ideas

- **Macros used without an import.** `json!` or `lazy_static!` with no `use`
  gets "cannot find macro" from rustc, with no crate named. It would need a
  macro-to-crate table, and some macros are ambiguous (`info!` is in both
  `log` and `tracing`).
- **Platform-specific dependencies.** rustc only reports crates used by code
  switched on for the current platform, so `#[cfg(windows)] use winapi;` is
  never inferred on Linux or macOS. Such scripts need a header to be
  portable, and the header has no `[target]` form yet.
- **Code written for an older major version.** For example, `rand` 0.8 code
  run against 0.9. Retrying older majors automatically is unlikely to work
  well: most API breakage shows up as type and method errors that aren't
  clearly tied to one crate, and each retry compiles another version.
  rustrun could at least suggest the previous major in its note
  (`// deps: rand@0.8`) when a crate doesn't fit the code.

## Considered and dropped

- **Name-similarity checks against popular crates** (`serde_jsno`). LLMs
  rarely misspell real crate names, and a squatted crate is almost always
  new or rarely downloaded, which the existing checks flag. A bundled list of
  popular names would go stale between releases and refuse legitimate new
  crates under `--yes`.
