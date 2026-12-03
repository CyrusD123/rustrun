# Contributing

```console
$ cargo test                               # unit + offline integration tests
$ cargo test --test network -- --ignored   # tests against real crates.io
```

CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
both test commands on Linux, macOS and Windows.

The offline tests never touch the network. `RUSTRUN_INDEX` and `RUSTRUN_API`
point them at a fake sparse index and fake crates.io metadata, and a vendored
directory source supplies crate sources Cargo can compile.

## Where things are

| Where                    | What it covers                                                        |
|--------------------------|-----------------------------------------------------------------------|
| `src/header.rs`          | header grammar, comment styles, shebangs, paths, `!name`, error messages |
| `src/diagnostics.rs`     | reading rustc's JSON errors, tested against captured real output in `tests/fixtures/diagnostics/` |
| `src/infer.rs`           | saved inference state, merging with the header, package-name variants, the fallback feature table |
| `src/gates.rs`           | finding `cfg(feature)` gates in a dependency's source (`syn`), including wrapper macros and negative gates |
| `src/safety.rs`          | crates.io metadata, slopsquatting checks, approval                     |
| `src/resolve.rs`         | index layout, yanked / pre-release / MSRV selection, features, caching, local path packages |
| `src/manifest.rs`        | generated TOML, path escaping                                          |
| `src/project.rs`         | cache layout, package-name sanitizing                                  |
| `src/rustc_wrapper.rs`   | keeps the `unused_crate_dependencies` lint visible on Cargo 1.100+     |
| `tests/local_imports.rs` | `mod`, `#[path]`, `include!`, `include_str!`, symlinks, cwd semantics, rebuilds |
| `tests/cli.rs`           | args, exit codes, errors, path dependencies, version resolution against a fake on-disk index |
| `tests/infer.rs`         | the whole inference loop against fake crates Cargo really compiles: rounds, features, approval, pruning |
| `tests/network.rs`       | real crates, features and inference against crates.io (`#[ignore]`d by default) |

The design of dependency inference is in
[docs/dependency-inference.md](docs/dependency-inference.md), and planned
work is in [ROADMAP.md](ROADMAP.md).
