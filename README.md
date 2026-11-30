# rustrun

Run a standalone Rust file without creating a Cargo project or writing a
`Cargo.toml`.

```rust
#!/usr/bin/env rustrun
use serde::Serialize;

#[derive(Serialize)]
struct Point { x: i32, y: i32 }

fn main() {
    println!("{}", serde_json::to_string(&Point { x: 1, y: 2 }).unwrap());
}
```

```console
$ rustrun --yes point.rs
rustrun: adding inferred dependencies:
  + serde 1.0.229, 1808.2M downloads
  + serde_json 1.0.154, 1715.9M downloads
rustrun: enabling feature `derive` of `serde`
{"x":1,"y":2}
```

No header or `Cargo.toml` is needed. rustrun **infers dependencies from the
compiler's own errors**: it builds the script, reads rustc's diagnostics for
crates it couldn't find and for items behind a disabled feature, adds them,
and builds again. Versions are picked the way `cargo add` picks them. What
it learns is saved, so the next run starts with the full dependency set.

You can still list dependencies in an [optional header](#the-header), for
example to pin a version or to use a crate the safety checks flag.

## How inference works

1. **Build** the script with the dependencies known so far.
2. **Read the errors** (`--message-format=json`):
   - *Missing crates* come from E0432/E0433, "you might be missing a crate
     named `x`". rustc reports every missing crate from one compile.
   - *Crates needed only by macro output* come from E0463, for example
     `serde_derive`'s generated code needs `serde`. These appear one round
     later.
   - *Missing features* come from rustc's note "the item is gated behind the
     `fs` feature". That covers ordinary items (modules, functions, types)
     in any crate.
   - rustc gives no hint for **macros** (`#[derive(Serialize)]`,
     `#[tokio::main]`), **methods** (`Uuid::new_v4`) or **trait impls**
     (`Version: Serialize` needs semver's `serde` feature). For those,
     rustrun reads the dependency's source, which Cargo already downloaded.
     It finds where the item is defined, re-exported or implemented, and
     collects the `#[cfg(feature = ...)]` gates on the way, including ones
     applied by wrapper macros like tokio's `cfg_rt! { ... }`. A small
     built-in table is the fallback.
3. **Pick a package for each missing crate.** The name in the code is a
   *library* name, which isn't always the package name. rustrun also looks
   up `rust-X`, `X-rs` and `X-rust`, and `md-5` for `md5`, then ranks them:
   crates with no safety concerns first, then by downloads. So `use ini`
   gets the `rust-ini` package. If the choice doesn't fit, it swaps to the
   next one and rebuilds. "Doesn't fit" means rustc still can't find the
   library, or the code uses items the crate doesn't have (`md5::compute`
   exists in `md5`, not in `md-5`). A typo or an old API looks the same, so
   rustrun counts how many of the code's `md5::…` paths each crate is
   missing. If no alternative does better, it goes back to the best one and
   shows the errors against that crate.
4. **Check and approve new crates** (see [Safety](#safety)). The list shows
   any alternatives too, since approving a crate approves them. Features of
   crates you already depend on are added without asking.
5. **Rebuild.** Most scripts settle in 1–3 rounds, capped at 8.
6. After a successful build, rustc's `unused_crate_dependencies` lint
   removes inferred crates the script turned out not to use. Crates you
   listed in the header are never removed.

Because rustc does real name resolution and macro expansion, a local module,
a macro-generated item or a glob import is never mistaken for a crate.

### Safety

Installing crates named in LLM-written code is risky. An attacker can
publish a crate under a name models tend to invent ("slopsquatting"), and
build scripts and proc macros run arbitrary code at compile time. So
inferred crates are never added silently. Each one is checked against
crates.io metadata and flagged if it:

- has fewer than 10,000 downloads,
- was first published less than 30 days ago,
- looks like a one-letter typo of a `std` module (`colections`), or
- couldn't be checked (for example, crates.io was unreachable).

Then:

| How you run it            | Crates with no flags      | Flagged crates                      |
|---------------------------|---------------------------|-------------------------------------|
| In a terminal             | asks `Add them? [y/N]`    | asks you to type `yes`              |
| `--yes` / `RUSTRUN_YES=1` | added                     | **refused**: list them in the header |
| No terminal, no `--yes`   | refused, with the header line to paste | refused               |

Crates you list in the header are your explicit choice and aren't checked.
Approved crates are remembered, so you're only asked once.

## Using rustrun from an AI agent

Agents usually run commands without a terminal, so rustrun can't ask them
to approve crates. Instructions for an agent:

- **Run scripts with `rustrun --yes script.rs`**, or set `RUSTRUN_YES=1`.
  Without it, rustrun stops before adding any inferred crate.
- **Don't write a `Cargo.toml`.** Write the script with a normal `fn main()`
  and let rustrun work out the dependencies.
- **If rustrun refuses a crate or can't infer one, add a header and re-run.**
  rustrun's output says what to add, and when it refuses a crate it prints
  the exact line to paste at the top of the script:

  | rustrun says                                            | Add to the header                                 |
  |---------------------------------------------------------|---------------------------------------------------|
  | `refusing to add flagged crates` … `// deps: some_crate` | that line, **only if** the crate is really the one you meant; a flagged name may be a typo or a malicious look-alike |
  | `no crate by that name on crates.io`                    | nothing: fix the name in the code, or use the real package name (`// deps: rust-ini` for `use ini`) |
  | errors from a crate it added that you didn't mean        | `// deps: !wrong_crate`, plus the right one       |
  | errors because the code targets an older API             | a version pin, e.g. `// deps: rand@0.8`           |
  | a std-module name you meant as a crate (`use time::…`)   | `// deps: time`                                   |

  Header lines are plain comments, so they also show a reviewer exactly
  which crates the script uses.

## Install

```console
$ cargo install --path .
```

## The header

The header is an **ordinary Rust comment**, so the file stays valid Rust and
is compiled exactly as written. rustrun only reads the leading comment block:
the optional shebang, blank lines, comments, and `#![...]` attributes that come
before the first line of code.

```rust
// deps: rand, regex
// deps: serde[derive, rc]
// deps: tokio@1[macros, rt]
// edition: 2024
```

This asks for the newest suitable versions of `rand` and `regex`, `serde`
with two features turned on, and `tokio` with version requirement `1` plus
features. `edition:` sets the
[Rust edition](https://doc.rust-lang.org/edition-guide/) the script is
compiled with (default: 2024). A header line can't end with a second `//`
comment: everything after `deps:` or `edition:` is read as part of the value.

| Form          | Meaning                                                               |
|---------------|-----------------------------------------------------------------------|
| `name`        | resolve the newest suitable version from crates.io                    |
| `name@REQ`    | use the Cargo requirement `REQ` as-is (`0.8`, `=1.2.3`, `~0.4`, `>=1`) |
| `name[a, b]`  | turn on features `a` and `b`                                          |
| `!name`       | never infer `name` (overrides a wrong guess)                          |

- Separate entries with commas. You can repeat `deps:` on several lines, and
  `//`, `//!`, `///` and `/* ... */` comments all work.
- If a crate appears more than once, its features are merged. Two different
  version requirements for the same crate are an error.
- `use proc_macro2` style names are accepted. rustrun tries both `_` and `-`
  and writes the real crates.io name (`proc-macro2`).

### How versions are chosen

For each dependency without `@REQ`, rustrun reads the crate's entry in the
crates.io sparse index (the same data `cargo add` uses). It picks the newest
version that is:

1. not yanked,
2. stable (a pre-release is used only if nothing else has been published),
3. compatible with your `rustc`, based on the crate's `rust-version`. If no
   version qualifies, rustrun uses the newest one and prints a warning.

It also checks the requested features against that version and lists the
available features if one is misspelled.

The resolved version is saved in the script's cache. Later runs need no
network access and stay on that version (along with the cached `Cargo.lock`)
until you pass `--update`.

## Multi-file scripts and relative paths

This is the main difference from rust-script. rust-script copies your script
into a hidden project, so compile-time relative paths stop working. It needs
`include!(concat!(env!("RUST_SCRIPT_BASE_PATH"), "/module.rs"))` to get around
this.

rustrun also generates its `Cargo.toml` in a hidden cache directory, but the
binary target points back at your **original file**:

```toml
[[bin]]
name = "point"
path = "/home/you/scripts/point.rs"
```

rustc compiles the file where it is, so all of these work unchanged, relative
to the script's real location:

```rust
mod helper;                              // ./helper.rs or ./helper/mod.rs
#[path = "../shared/common.rs"] mod common;
include!("generated.rs");
const DATA: &str = include_str!("data/input.txt");
```

The program runs in **your** working directory, so runtime paths such as
`File::open("input.txt")` resolve the way you'd expect. Scripts that are
symlinks are resolved to the real file first. rustrun never writes anything
next to your script.

To find files next to the script **at run time** from any working directory,
use these environment variables:

- `RUSTRUN_SCRIPT_PATH` is the script's absolute path, with symlinks resolved
  (`/home/you/scripts/report.rs`)
- `RUSTRUN_SCRIPT_DIR` is the folder that contains it (`/home/you/scripts`)

They are *not* the working directory. If you run
`cd ~/data && rustrun ~/scripts/report.rs`, the cwd is `~/data`, but
`RUSTRUN_SCRIPT_DIR` is `~/scripts`. They are also set at compile time for
`env!(...)`. Don't use `CARGO_MANIFEST_DIR` to find files: it points at the
hidden cache project.

### Scripts must have `fn main()`

Wrapping top-level code in a generated `main` would mean compiling an edited
**copy** of the script, and that would break the relative imports above. So
rustrun requires a normal `fn main()`.

## Command line

```text
rustrun [OPTIONS] <SCRIPT> [ARGS]...

      --release         build with optimizations
      --print-manifest  print the generated Cargo.toml instead of running
      --update          re-resolve versions of crates without an explicit @REQ
      --clean           delete this script's cached project
  -y, --yes             add inferred crates that pass the safety checks without
                        asking (env: RUSTRUN_YES)
      --no-infer        use only the header; don't infer dependencies
                        (env: RUSTRUN_NO_INFER)
      --cache-dir DIR   where generated projects live (env: RUSTRUN_CACHE_DIR)
```

`--print-manifest` shows the header's dependencies plus everything inferred
so far. It doesn't build, so it doesn't infer anything new.

Everything after `SCRIPT` goes to the script, including things that look like
rustrun flags (`rustrun s.rs --release` passes `--release` to `s.rs`). The
script's exit code becomes rustrun's exit code.

Each script gets its own project under `<cache>/projects/<name>-<hash>`,
keyed on its full path. Two `main.rs` files in different directories never
clash. The default cache is your OS cache directory, e.g.
`~/.cache/rustrun` or `~/Library/Caches/rustrun`.

## Development

```console
$ cargo test                               # unit + offline integration tests
$ cargo test --test network -- --ignored   # tests against real crates.io
```

| Where                   | What it covers                                                        |
|-------------------------|-----------------------------------------------------------------------|
| `src/header.rs`         | header grammar, comment styles, shebangs, `!name`, error messages      |
| `src/diagnostics.rs`    | reading rustc's JSON errors, tested against captured real output in `tests/fixtures/diagnostics/` |
| `src/infer.rs`          | saved inference state, merging with the header, package-name variants, the fallback feature table |
| `src/gates.rs`          | finding `cfg(feature)` gates in a dependency's source (`syn`), including wrapper macros and negative gates |
| `src/safety.rs`         | crates.io metadata, slopsquatting checks, approval                     |
| `src/resolve.rs`        | index layout, yanked / pre-release / MSRV selection, features, caching |
| `src/manifest.rs`       | generated TOML, path escaping                                          |
| `src/project.rs`        | cache layout, package-name sanitizing                                  |
| `tests/local_imports.rs`| `mod`, `#[path]`, `include!`, `include_str!`, symlinks, cwd semantics, rebuilds |
| `tests/cli.rs`          | args, exit codes, errors, version resolution against a fake on-disk index |
| `tests/infer.rs`        | the whole inference loop against fake crates Cargo really compiles: rounds, features, approval, pruning |
| `tests/network.rs`      | real crates, features and inference against crates.io (`#[ignore]`d by default) |

The offline tests never touch the network. `RUSTRUN_INDEX` and `RUSTRUN_API`
point them at a fake sparse index and fake crates.io metadata, and a vendored
directory source supplies crate sources Cargo can compile.

## Roadmap

- [x] **First pass:** names in a comment header, versions resolved
      automatically, multi-file scripts compiled in place
- [x] Infer crates and features from compiler errors, so no header is
      needed (design: [docs/dependency-inference.md](docs/dependency-inference.md))
- [x] Library names that differ from the package name (`use ini` is the
      `rust-ini` package; `md5` vs `md-5`), found by name patterns and
      settled by compile errors
- [x] Find feature gates in a dependency's source (macros, methods and
      trait impls, which rustc gives no hint about)
- [ ] Retry an older major version when code was written against an old API
- [ ] Typosquat checks against popular crate names (not only `std` modules)
- [ ] Local path dependencies, `default-features = false`, multi-comparator
      requirements (`>=1.2, <1.5`, which can't be written in the header yet
      because commas separate entries)
- [ ] Publish on crates.io

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
