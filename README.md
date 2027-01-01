# BigSearch (big-search)

Find files by name and content, kept current as they change, light on old hardware.

- **Find a file by part of its name**, in milliseconds, accents and case aside.
- **Find a document by what it says:** plain text, source code, HTML, PDF,
  OpenDocument, Microsoft Office, EPUB, saved e-mail and RTF, in any script,
  Chinese, Japanese and Thai included.
- **Find music by its artist, a picture by its size** and any file by the tags
  you gave it.
- **Get back an earlier version** of a document you saved over, on Btrfs and XFS.
- **See where a file came from:** the site of a download, the disk of a copy.
- **Keep the computer to yourself.** Indexing runs at idle priority, slows down on
  battery or when the disk is busy, and sleeps until a file changes.

BigSearch is a user service with a command line. It needs no root and never
uses the network. Hidden files and whatever a `.gitignore` excludes are left out.
Other programs search through its Unix socket.

## Install

On BigLinux and other systems with the BigLinux repositories:

```sh
sudo pacman -S big-search
systemctl --user enable --now big-search.service
```

The first run reads your home folder in the background; file names can be
searched first. `big-search status` shows how far it is.

`sudo pacman -S big-docinfo` adds "Suggest a name…" to Dolphin's menu for
documents.

After an update, restart the service to run the new version:

```sh
systemctl --user restart big-search
```

### Build from source

You need Linux with systemd, Rust 1.100.0 (rustup picks it up from
`rust-toolchain.toml`), SQLite 3, pkgconf and shared-mime-info, plus poppler to
read PDF files and antiword for Word 97-2003 files. If you add one of those two
later, `big-search rebuild` reads the documents it was missing for.

```sh
cargo build --release
install -Dm755 target/release/big-search ~/.local/bin/big-search
install -Dm644 -t ~/.config/systemd/user apps/big-search/packaging/big-search.service \
    apps/big-search/packaging/big-search-folders.service \
    apps/big-search/packaging/big-search-config.path \
    apps/big-search/packaging/big-search-config.service
systemctl --user enable --now big-search.service
```

On Arch-based systems, `cd pkgbuild && makepkg -si` builds and installs the
`big-search` and `big-docinfo` packages from this checkout instead.

## Use

```sh
big-search contract                       # file names
big-search content invoice 2026           # file contents
big-search both report -n 20              # both, without duplicates
big-search contract --ext pdf --under ~/Documents
big-search contract -0 | xargs -0 ls -l   # every path as it is, for a program

big-search status                         # what the service is doing
big-search pause                          # stop indexing; searches still answer
big-search resume
big-search rescan                         # look for changes it did not hear
big-search rebuild                        # read every folder again
big-search origin ~/Downloads/file.zip    # where a file came from
```

A search takes these options:

| Option | Effect |
|---|---|
| `--under DIR` | only inside this folder |
| `-e`, `--ext EXT` | only this extension; may repeat |
| `-n`, `--limit N` | at most N results |
| `-p`, `--pages` | show which pages or slides match |
| `--origin` | show where each file came from |
| `-0`, `--null` | paths alone, each ended by a NUL byte |

`--color auto|always|never` and `--no-color` go with any command; `NO_COLOR` and
`CLICOLOR` are honored. The exit status is 0 on success, a search with no hits
included, 1 on an error and 2 on a command line it does not understand.
`big-search --help` lists the remaining commands.

Without the service, searches read the index directly.

Plain text is read as UTF-8, UTF-16 or, for the languages of Western Europe,
Windows-1252 and Latin-1. In a file of any other old encoding, such as
Windows-1250 or KOI8-R, only words written in plain A to Z are found.

The service hears files as they change, and at its start finds those created,
renamed or deleted while it was stopped. A file edited in place while it was
stopped needs `big-search rescan`.

### Get an earlier version back

On disks that can share blocks between files (Btrfs, XFS), BigSearch keeps a copy
of a document each time you save it. List the copies, newest first, then copy the
one you want beside the document:

```sh
big-search versions ~/Documents/report.odt
cp PATH_FROM_THE_LIST ~/Documents/report-earlier.odt
```

The copies thin out with age: one for each hour of the last day, one a day for a
week, then one a week, for 30 days. A document has about ten, at most half of them
from the last day, and the one before your last save is always among them.
Together the copies use at most a twentieth of the disk and never over 10 GiB.
The copies of a deleted document are kept for 7 days, and its last one does not
count toward that limit.
Office, text and drawing files up to 128 MiB are covered; documents in a git
repository are left to git.

`big-search forget-versions FILE` erases the copies of a file, and
`big-search config set history false` turns this off.

## Configuration

```sh
big-search config show                    # the settings in force
big-search config preset low-memory       # names-only | low-memory | balanced | complete
big-search config set metadata false      # leave out artists, picture sizes and file tags
```

The settings are in `~/.config/big-search/config.toml`. `big-search config path`
writes the file with every key explained, if there is none, and prints where it
is. The service applies a change two seconds after the file is saved. A changed
setting covers the files read from then on; `big-search rebuild` reads the others
again.

Without a `[[source]]` in that file, BigSearch indexes your home folder. Add
one for each other disk or folder; one marked `removable` or `network` stays in
the search while it is unplugged. For a folder created after the service started,
run `systemctl --user restart big-search`.

To leave out more folders, write them in `~/.config/big-search/ignore`, in
gitignore syntax. A line starting with `!` brings back something BigSearch skips
on its own, such as `node_modules/` or `target/`.

The service aims to stay below 512 MB of memory (`MemoryHigh`) and never passes
768 MB (`MemoryMax`). It sizes itself by the lower limit: it reads 4 MiB of text
per file and office documents up to 64 MiB. To allow more, raise
`MemoryHigh` and `MemoryMax` with `systemctl --user edit big-search`, or set
`extract_max_mb`, up to 128, and `office_max_mb`.

### Environment variables

These override the configuration for one command, or for the service in a unit
drop-in. A boolean is `1`, `true`, `yes` or `on`, or the opposite.

| Variable | Setting it overrides |
|---|---|
| `BIG_SEARCH_NAMES_ONLY`, `BIG_SEARCH_CONTENT`, `BIG_SEARCH_META` | `names_only`, `content`, `metadata` |
| `BIG_SEARCH_CONTENT_INDEX_MODE` | `content_index_mode` |
| `BIG_SEARCH_EXTRACT_MAX_MB`, `BIG_SEARCH_TEXT_MAX_MB`, `BIG_SEARCH_OFFICE_MAX_MB`, `BIG_SEARCH_PDF_MAX_MB` | `extract_max_mb`, `text_max_mb`, `office_max_mb`, `pdf_max_mb` |
| `BIG_SEARCH_PDF_TIMEOUT_SECS`, `BIG_SEARCH_CONTENT_COOLDOWN_SECS` | `pdf_timeout_secs`, `content_cooldown_secs` |
| `BIG_SEARCH_FOLLOW_LINKS` | `follow_symlinks` |
| `BIG_SEARCH_ORIGIN`, `BIG_SEARCH_ORIGIN_BROWSER_HISTORY` | `enabled` and `browser_history` in `[origin]` |
| `BIG_SEARCH_CONTENT_WORKERS` | none: how many files are read at once, up to 4 |

## Your data

The indexes, the versions and the origins are in `~/.local/share/big-search/`,
readable by you alone. The socket is `$XDG_RUNTIME_DIR/biglinux/indexd.sock`, and
answers only programs you run.

The indexes can be rebuilt at any time. The earlier versions cannot: deleting that
folder deletes them.

## Repository layout

| Path | Contents |
|---|---|
| [`apps/big-search`](apps/big-search) | The service and the command line. [DESIGN.md](apps/big-search/DESIGN.md) says how they work and why. |
| [`crates/foundation/big-indexd-client`](crates/foundation/big-indexd-client) | The socket: its format, and a small client for other programs. |
| [`crates/foundation/big-search-config`](crates/foundation/big-search-config) | Reads and writes `config.toml` without losing your comments. |
| [`apps/big-docinfo`](apps/big-docinfo) | The `big-docinfo` command: suggests a file name for a document from what it says. |
| [`crates/foundation/big-docinfo`](crates/foundation/big-docinfo) | Reads a document's kind, date, author and key sentences from its text, without a model. |

`cargo build` compiles only `big-search`; add `--workspace` for the rest.
BigDesktop uses the client and the configuration crate, and holds the settings
window.

## Help

Report a problem at
[github.com/biglinux/bigsearch/issues](https://github.com/biglinux/bigsearch/issues);
[CONTRIBUTING.md](CONTRIBUTING.md#reporting-a-problem) says what to include.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) says how to build, test and send a change.
Report security issues as described in [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE). The table that turns Traditional Chinese into Simplified comes
from Unicode data, under [LICENSES/Unicode-3.0.txt](LICENSES/Unicode-3.0.txt).
The packages install the licenses of the crates compiled into the programs;
`scripts/third-party-notices.py` writes them for anyone else who ships a binary.
