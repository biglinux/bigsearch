# Contributing

Bug reports, fixes and measurements from real machines are all welcome, in
English or Portuguese.

## Reporting a problem

Say what you ran, what you expected and what happened, plus the commit or
version, the distribution and the filesystem the indexed files live on. For
indexing problems, `big-search status` and the service log
(`journalctl --user -u big-search`) usually tell most of the story. Leave out
file names and contents you would not want public.

## Building and testing

You need Rust 1.100.0 (rustup picks it up from `rust-toolchain.toml`), SQLite 3,
pkgconf, gettext, poppler, antiword, attr and shared-mime-info.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
scripts/check.py
```

The integration tests start real daemons in temporary directories; they need
no running session and touch nothing under your home. The tests of earlier
versions need a disk with reflinks (Btrfs, XFS) and pass without running on any
other, unless `HISTORY_TESTS_REQUIRED` is set.

CI runs the same four commands. `scripts/check.py` covers what the compiler does
not and names the tool that is missing. It reads three files that hold limits a
change may not pass without saying why:

- `deny.toml`: advisories, licenses and sources of the dependencies.
- `approved-crates.txt`: every crate name `Cargo.lock` may hold. A new name is
  checked on crates.io (owner, repository, a typo of a known crate) before it
  joins the list.
- `systemd-exposure.json`: the highest `systemd-analyze --user security
  --offline=yes` score each unit may reach.

`sgconfig.yml` and `rules/` are [ast-grep](https://ast-grep.github.io) rules
for this tree: `ast-grep scan` refuses a call that bypasses the function owning
it, such as reading `HOME` or `XDG_CONFIG_HOME` outside `big_search_config`,
and a value formatted into SQL. An exception carries `ast-grep-ignore` and its
reason on the line above.

A function long enough to read in stages, kept whole on purpose, carries a
`// shape:` line saying why: it declares a view (one line per setting) or maps
fields one by one.

`apps/big-search/dev/` has a long-running leak probe (`stress.sh`) and an
adversarial-input probe (`security-probe.sh`); `apps/big-search/fuzz/` has the
fuzz targets for the document parsers. Run them when you change extraction or
the watcher.

## Changes

- Keep a pull request to one change. Formatting and refactoring go in their
  own commits, apart from behavior.
- Add a test that fails without the fix.
- A change that claims to be faster or lighter should say how it was measured:
  the corpus, the machine and the numbers before and after.
- The daemon must stay usable on a dual-core machine with 2 GB of RAM. New
  dependencies, threads, timers and caches need a reason.
- Commit subjects are short and say what changed (`watch: pace the content
  backfill by the machine's load`); the body says why.

By submitting a change you agree to license it under the MIT license.

## Comments

- Write a comment for what the name, the type and the test do not say: an order
  that matters, a lock, a trust boundary, a kernel or library behavior. Two
  sentences are enough; an explanation that needs more belongs in `DESIGN.md`.
- State the rule in force. The story of the bug, the earlier version of the code
  and the machine it was measured on belong in the commit message.
- Name the hazard, not the wrong alternative: "Checked before the chmod, which
  would follow a planted link."

## Words

One term per thing, in code, messages and documents:

| Term | Meaning |
|---|---|
| service | what `big-search daemon` runs, as the user unit `big-search.service` |
| source | a folder the service indexes, with everything below it |
| catalogue | the paths found in the sources, with their times and sizes (`state.sqlite`) |
| name index, content index | the search indexes over file names and over document text |
| version | an earlier copy of a document, kept when it was saved again |
| origin | where a file came from: a download, a copy, another device |
| parked | said of a document's versions when nothing is at its path any more |

## Releasing

1. Set the version, the date as `YY.M.D`, in `[workspace.package]` of
   `Cargo.toml` and in `pkgver` of `pkgbuild/PKGBUILD`, reset `pkgrel` to 1 and
   run `cargo check` to update `Cargo.lock`. `scripts/check.py` compares them.
2. Merge to `main` once CI passes.
3. Build the package from `main`. The build service tags the commit
   `pkgver-pkgrel`, the tag the recipe fetches outside a checkout. A second build
   of one version raises `pkgrel`.
4. Write the release notes on that tag. An "Upgrading" paragraph names every
   setting, command and variable that changed or went.
