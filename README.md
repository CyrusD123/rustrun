# rustrun

[![crates.io](https://img.shields.io/crates/v/rustrun.svg)](https://crates.io/crates/rustrun)
[![CI](https://github.com/CyrusD123/rustrun/actions/workflows/ci.yml/badge.svg)](https://github.com/CyrusD123/rustrun/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/crates/l/rustrun.svg)](#license)

Run a single Rust file like a script, without creating a Cargo project or
writing a `Cargo.toml`. rustrun works out the dependencies from the code.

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
$ rustrun point.rs
rustrun: this script uses crates that aren't in its header:
  + serde 1.0.229, 1838.3M downloads
  + serde_json 1.0.154, 1746.3M downloads
Add them? [y/N] y
rustrun: enabling feature `derive` of `serde` (gated in serde's source)
{"x":1,"y":2}
```

- **No manifest needed.** rustrun builds the script, reads the compiler's
  errors for missing crates and disabled features, adds them, and builds
  again. What it learns is saved, so later runs start right away.
- **Relative paths keep working.** The script is compiled where it is, so
  `mod helper;`, `#[path]`, `include!` and `include_str!` resolve next to it.
- **Careful with new crates.** Inferred crates are checked against crates.io
  and need your approval. Suspicious ones are never added automatically.
- **An optional header** pins versions, sets features, or points at local
  crates, in an ordinary Rust comment.

## Install

```console
$ cargo install rustrun
```

rustrun drives your existing Rust toolchain, so `cargo` must be on your
`PATH`. It works on Linux, macOS and Windows.

## Usage

```console
$ rustrun script.rs arg1 arg2
```

Everything after the script's name is passed to the script, and the
script's exit code becomes rustrun's. On Unix, a script that starts with
`#!/usr/bin/env rustrun` can also be made executable and run directly:

```console
$ chmod +x script.rs
$ ./script.rs
```

Scripts need a normal `fn main()`. (Wrapping top-level code in a generated
`main` would mean compiling an edited copy of the script, which would break
relative imports.)

The first run builds the script and its dependencies. Later runs reuse the
build and only recompile when the script changes.

## The header

You don't need a header, but you can add one to choose versions and
features yourself, use a local crate, or add a crate that the safety checks
flag. It's an **ordinary Rust comment** at the top of the file, so the
script stays valid Rust and is compiled exactly as written:

```rust
// deps: rand, regex
// deps: serde[derive, rc]
// deps: tokio@1[-default, macros, rt]
// deps: semver@>=1.0.20, <1.1
// deps: helpers@../helpers
// edition: 2024
```

This asks for:

- the newest suitable versions of `rand` and `regex`,
- `serde` with features `derive` and `rc`,
- `tokio` version `1`, with its default features off and `macros` and `rt`
  on,
- `semver` between `1.0.20` and `1.1`,
- the local crate in `../helpers`, relative to the script.

`edition:` sets the [Rust edition](https://doc.rust-lang.org/edition-guide/)
(default: 2024).

| Form             | Meaning                                                               |
|------------------|-----------------------------------------------------------------------|
| `name`           | the newest suitable version from crates.io                            |
| `name@REQ`       | the Cargo version requirement `REQ`, as written (`0.8`, `=1.2.3`, `~0.4`, `>=1.2, <1.5`) |
| `name@PATH`      | the local crate in directory `PATH` (`../helpers`, `./vendor/x`, `~/libs/y`) |
| `name[a, b]`     | turn on features `a` and `b`                                          |
| `name[-default]` | turn off default features (combine them: `name[-default, a]`)         |
| `!name`          | never infer `name` (overrides a wrong guess)                          |

Details:

- **Where the header ends.** rustrun only reads the leading comment block:
  an optional shebang, blank lines, comments, and `#![...]` attributes
  before the first line of code. `//`, `//!`, `///` and `/* ... */` all
  work, and `deps:` can be repeated on several lines.
- **Commas.** Commas separate entries, except that a comma followed by a
  comparator (`<`, `>`, `=`, `~`, `^`, `*` or a digit) continues the version
  requirement, since no crate name starts with one.
  `semver@>=1.0.20, <1.1, rand` is two entries.
- **Paths.** A path is anything after `@` that starts with `.`, `/` or `~/`,
  or contains `/` or `\`. Relative paths are relative to the script's
  directory. Double-quote a path or requirement that contains `,`, `[` or
  `@`: `name@"../odd, dir"`.
- **Renaming a local crate.** With a path, `name` is what your code calls the
  crate. If the package there has a different name, rustrun renames it for
  you, so `// deps: utils@../my-helpers` lets the code write `use utils::...`.
- **Repeated crates.** If a crate appears more than once, its features are
  merged, and `-default` anywhere wins. Two different versions or paths for
  the same crate are an error.
- **`_` and `-`.** A name like `proc_macro2` is fine: rustrun tries both
  spellings and uses the real crates.io name (`proc-macro2`).
- **No trailing comments.** A header line can't end with a second `//`
  comment, because everything after `deps:` or `edition:` is read as the
  value.

### How versions are chosen

For each dependency without `@REQ`, rustrun reads the crate's entry in the
crates.io sparse index (the same data `cargo add` uses) and picks the newest
version that is:

1. not yanked,
2. stable (a pre-release is used only if nothing else has been published),
3. compatible with your `rustc`, based on the crate's `rust-version`. If no
   version qualifies, rustrun uses the newest one and prints a warning.

It also checks the requested features against that version and lists the
available ones if a name is misspelled.

The chosen version is saved with the script's build. Later runs need no
network access and stay on that version (along with the saved `Cargo.lock`)
until you pass `--update`.

## Multi-file scripts and relative paths

Tools like rust-script copy your script into a hidden project, so
compile-time relative paths stop working there. rustrun also generates its
`Cargo.toml` in a hidden cache directory, but points the binary target back
at your **original file**:

```toml
[[bin]]
name = "point"
path = "/home/you/scripts/point.rs"
```

So all of these work unchanged, relative to the script's real location:

```rust
mod helper;                              // ./helper.rs or ./helper/mod.rs
#[path = "../shared/common.rs"] mod common;
include!("generated.rs");
const DATA: &str = include_str!("data/input.txt");
```

The program runs in **your** working directory, so runtime paths such as
`File::open("input.txt")` resolve the way you'd expect. Symlinked scripts
are resolved to the real file first, and rustrun never writes anything next
to your script.

To find files next to the script at run time, whatever the working
directory, use these environment variables. They're also set at compile
time, for `env!(...)`:

| Variable              | Value                                                  |
|-----------------------|--------------------------------------------------------|
| `RUSTRUN_SCRIPT_PATH` | the script's absolute path, symlinks resolved (`/home/you/scripts/report.rs`) |
| `RUSTRUN_SCRIPT_DIR`  | the directory that contains it (`/home/you/scripts`)   |

For example, `cd ~/data && rustrun ~/scripts/report.rs` runs in `~/data`,
but `RUSTRUN_SCRIPT_DIR` is `~/scripts`. Don't use `CARGO_MANIFEST_DIR` to
find files: it points at the hidden project.

## Safety

Installing crates named in LLM-written code is risky. An attacker can
publish a crate under a name models tend to invent ("slopsquatting"), and
build scripts and proc macros run arbitrary code at compile time. So
inferred crates are never added silently. Each one is checked against
crates.io and flagged if it:

- has fewer than 10,000 downloads,
- was first published less than 30 days ago,
- looks like a one-letter typo of a `std` module (`colections`), or
- couldn't be checked (for example, crates.io was unreachable).

Then:

| How you run it            | Crates with no flags      | Flagged crates                       |
|---------------------------|---------------------------|--------------------------------------|
| In a terminal             | asks `Add them? [y/N]`    | asks you to type `yes`               |
| `--yes` / `RUSTRUN_YES=1` | added                     | **refused**: list them in the header |
| No terminal, no `--yes`   | refused, with the header line to paste | refused                 |

Crates you list in the header are your explicit choice and aren't checked.
Approved crates are remembered, so you're only asked once per script.

## Using rustrun from an AI agent

Agents usually run commands without a terminal, so rustrun can't ask them
to approve crates. Instructions for an agent:

- **Run scripts with `rustrun --yes script.rs`**, or set `RUSTRUN_YES=1`.
  Without it, rustrun stops before adding any inferred crate.
- **Don't write a `Cargo.toml`.** Write the script with a normal `fn main()`
  and let rustrun work out the dependencies.
- **If rustrun refuses a crate or can't infer one, add a header and re-run.**
  rustrun's output says what to add. When it refuses a crate, it prints the
  exact line to paste at the top of the script:

  | rustrun says                                             | Add to the header                                 |
  |----------------------------------------------------------|---------------------------------------------------|
  | `refusing to add flagged crates` … `// deps: some_crate` | that line, **only if** the crate is really the one you meant; a flagged name may be a typo or a malicious look-alike |
  | `no crate by that name on crates.io`                     | nothing: fix the name in the code, or use the real package name (`// deps: rust-ini` for `use ini`) |
  | errors from a crate it added that you didn't mean        | `// deps: !wrong_crate`, plus the right one       |
  | errors because the code targets an older API             | a version pin, e.g. `// deps: rand@0.8`           |
  | a std-module name you meant as a crate (`use time::…`)   | `// deps: time`                                   |

  Header lines are plain comments, so they also show a reviewer exactly
  which crates the script uses.

## How inference works

1. **Build** the script with the dependencies known so far.
2. **Read the errors** (`--message-format=json`):
   - *Missing crates* come from E0432/E0433, "you might be missing a crate
     named `x`". rustc reports every missing crate from one compile.
   - *Crates needed only by macro output* come from E0463. For example,
     `serde_derive`'s generated code needs `serde`. These appear one round
     later.
   - *Missing features* come from rustc's note "the item is gated behind the
     `fs` feature". That covers ordinary items (modules, functions, types)
     in any crate.
   - rustc gives no hint for **macros** (`#[derive(Serialize)]`,
     `#[tokio::main]`), **methods** (`Uuid::new_v4`) or **trait impls**
     (`Version: Serialize` needs semver's `serde` feature). For those,
     rustrun reads the dependency's source, which Cargo has already
     downloaded. It finds where the item is defined, re-exported or
     implemented, and collects the `#[cfg(feature = ...)]` gates on the way,
     including ones applied by wrapper macros like tokio's `cfg_rt! { ... }`.
     A small built-in table is the fallback.
3. **Pick a package for each missing crate.** The name in the code is a
   *library* name, which isn't always the package name. rustrun also looks
   up `rust-X`, `X-rs`, `X-rust`, and `md-5` for `md5`, then ranks them:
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
a macro-generated item or a glob import is never mistaken for a crate. The
full design is in
[docs/dependency-inference.md](https://github.com/CyrusD123/rustrun/blob/main/docs/dependency-inference.md).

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

- rustrun's options go **before** the script. Everything after it goes to
  the script, even things that look like rustrun flags
  (`rustrun s.rs --release` passes `--release` to `s.rs`).
- `--print-manifest` shows the header's dependencies plus everything
  inferred so far. It doesn't build, so it doesn't infer anything new.
- Each script gets its own project under `<cache>/projects/<name>-<hash>`,
  keyed on its full path, so two `main.rs` files in different directories
  never clash. The default cache is your OS cache directory, e.g.
  `~/.cache/rustrun` or `~/Library/Caches/rustrun`.

## Contributing

See [CONTRIBUTING.md](https://github.com/CyrusD123/rustrun/blob/main/CONTRIBUTING.md)
for running the tests and finding your way around the code, and
[ROADMAP.md](https://github.com/CyrusD123/rustrun/blob/main/ROADMAP.md) for
what's planned.

## License

Licensed under either of
[Apache License 2.0](https://github.com/CyrusD123/rustrun/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/CyrusD123/rustrun/blob/main/LICENSE-MIT),
at your option.
