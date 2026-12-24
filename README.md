# ruv: a fast Rust build tool and cargo alternative

**ruv builds, checks, runs and tests Rust projects, and never compiles the same thing twice.** It reads your normal `Cargo.toml` and `Cargo.lock`, works with stable Rust, and doesn't call cargo.

```console
$ ruv run
● Finished 0 built, 234 reused 8ms
```

- **One build store for all your projects.** If any project on your PC has compiled a crate with the same version, features and flags, the next one uses it. That includes git worktrees and copies of the same project.
- **It builds when you save.** A small daemon checks your code, and builds it if there are no errors. By the time you type `ruv run`, it's usually done.
- **Hot reload.** `ruv run hot` swaps changed functions into the running program. No macros, no hooks, no changes to your code.
- **Parallel tests.** All test programs run at the same time, and `ruv test changed` only runs what changed since it last passed.
- **Quick linking.** Dependencies are linked once into a shared library, so an edit only links your own code.

> [!WARNING]
> ruv is new and has mostly been used on its author's projects. Keep cargo around, and please [report](https://github.com/111citex/ruv/issues) what doesn't work.

## How fast is it? ruv vs cargo

Measured on a wgpu game with 234 build steps, on a Ryzen 5 5500 with 12 threads. Both used mold and the same flags, without sccache.

| | cargo | ruv | |
|---|---|---|---|
| Build, nothing changed | 430 ms | **12 ms** | 36x |
| Second project with the same dependencies | 31.2 s | **1.5 s** | 21x |
| Check, nothing changed | 139–164 ms | **7 ms** | ~20x |
| Add a crate (`serde`) | 599 ms | **47 ms** | 13x |
| Check after an edit | 180 ms | **49 ms** | 3.7x |
| Clippy after an edit | 225 ms | **69 ms** | 3.3x |
| Build after an edit | ~490 ms | **~170–285 ms** | ~2–3x |
| First build, from nothing | 21.0 s | **20.7 s** | about the same |
| First `--release` build | **35.1 s** | 36.1 s | cargo wins |

Tests, on a small project with 12 test files:

| | `cargo test` | `ruv test` | `ruv test changed` |
|---|---|---|---|
| Nothing changed | 962 ms | **206 ms** | **3 ms** |
| One test edited | 1045 ms | **267 ms** | **126 ms** |
| Library edited | 1385 ms | **607 ms** | 601 ms |

rustc does nearly all the work in a first build, and ruv uses the same rustc. ruv wins by not doing work again, and by doing it before you ask. These are times from one PC, so yours will differ.

## Install

You need Linux on x86-64 and a recent stable Rust from [rustup](https://rustup.rs). [mold](https://github.com/rui314/mold) and clang are optional, but edits link faster with them.

```sh
cargo install --git https://github.com/111citex/ruv
```

Then use it in any Rust project:

```sh
ruv run
```

## Commands

| Command | What it does |
|---|---|
| `ruv build`, `run`, `check`, `clippy` | Like cargo's. `--release`, `-p`, `--features`, `--workspace` and others work the same |
| `ruv run hot` | Runs the program, and swaps in functions you change |
| `ruv test [NAME]` | Runs all tests, or those with NAME in their name |
| `ruv test changed` | Only tests that changed since they passed |
| `ruv add`, `remove`, `update` | Changes dependencies, and compiles new ones in the background |
| `ruv configure [GOAL]` | Sets your profile for a goal: `fastest`, `smooth`, `debug`, or `small --release` |
| `ruv configure undo` | Puts it back |
| `ruv why [NAME]` | Says why something was built again |
| `ruv clean old`, `clean full` | Deletes old builds, or all builds of this project |
| `ruv nuke` | Deletes everything ruv has built. It asks first, twice |

## Hot reload

```sh
ruv run hot
```

Change a function and save. The first time, hold Enter for 5 seconds to allow swapping, and after that it happens on every save. Press `u` to undo, `r` to restart and `q` to quit.

Some changes need a restart, and ruv tells you when: a struct with different fields, a function with other arguments, `main()` itself, or files the program only reads at the start, like shaders. Swapping code in a running program can crash it, so it's for development only.

## Configuration

Everything works without it. Settings go into `ruv-config.toml` in your project, or `~/.config/ruv/config.toml` for all projects. These are the defaults:

```toml
[daemon]
enabled = true
build_after_check = true   # build in the background once the code has no errors
idle_minutes = 30

[share]
folders = true             # share your own crates between copies and worktrees

[prelink]
dev = true
release = false

[memory]
limit = "30%"              # RAM for builds of your edits, which spares your SSD

[hot]
hold = "once"              # "auto" swaps without asking
hold_seconds = 5

[appearance]
theme = "lagoon"           # or dusk, moss, ember, mono
```

The store is in `~/.cache/ruv` and stays under 20 GB. Set `RUV_MAX_GB` to change that.

### Zed and rust-analyzer

Errors show up faster if your editor checks with ruv. In Zed's `settings.json`:

```json
{
  "lsp": {
    "rust-analyzer": {
      "initialization_options": {
        "check": {
          "overrideCommand": ["ruv", "clippy", "--workspace", "--all-targets", "--message-format=json"]
        }
      }
    }
  }
}
```

Other editors with rust-analyzer have the same setting, `rust-analyzer.check.overrideCommand`.

## What doesn't work yet

- Windows, macOS, and processors other than x86-64
- Downloading new dependencies from git
- `cargo doc`, `cargo publish`, and building for other platforms

You can use cargo for those in the same project. ruv keeps its files in `target/ruv` and doesn't touch cargo's.

## Questions

**How does ruv make Rust compile faster?**
It doesn't make rustc itself faster. It works out what really changed by content instead of file times, reuses everything else from the store, starts the most blocking crates first, and builds when you save.

**Is it a drop-in replacement for cargo?**
For building, checking, running and testing, that's the goal. It reads the same files, and its build plans are compared with cargo's. See above for what's missing.

**Does it download prebuilt crates?**
No. Everything is compiled on your PC from the sources on crates.io, and their checksums are verified.

**Does it need nightly Rust?**
No, ruv only uses stable features.

**Why are dependencies built again after a Rust update?**
Crates compiled by one version of rustc can't be used by another.

## License

Copyright (C) 2026 Mohamed A.

Licensed under the [Apache License 2.0](LICENSE). If you share ruv or something based on it, keep the [NOTICE](NOTICE) file with it.
