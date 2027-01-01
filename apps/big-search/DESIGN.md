# Design of big-search

For someone about to change the daemon: what it promises, how a file travels
through it, and the rules that hold the parts together. The
[README](../../README.md) says how to use and configure it, the
[client's README](../../crates/foundation/big-indexd-client/README.md) describes
the socket, and [`src/lib.rs`](src/lib.rs) says what each module owns.

## What it does, and what it leaves out

An unprivileged daemon answers two questions over the folders a person can see:

1. Which files have this in their name? Substring and prefix, a few
   milliseconds once warm.
2. Which files say this? Ranked full-text search over plain text, source code,
   HTML, PDF, OpenDocument, Office Open XML, EPUB, saved e-mail, RTF and Word
   97-2003, plus media tags, picture sizes and the tags given to a file on the
   desktop (`user.xdg.tags`), unless `metadata` is off.

It also keeps earlier versions of documents and remembers where files came from,
since it already hears every save and rename.

Left out, which keeps it light:

- Hidden folders. In one home they held 90 % of 2.2 million files and nearly
  every write.
- The network, D-Bus and any privilege.
- OCR, the content of audio and video, and semantic search.

It must go unnoticed on a dual-core machine with 2 GB of memory and a hard disk,
which is why much of what follows exists.

## Shape

The core is synchronous: threads and channels, no async runtime.

| Thread | Priority | Work |
|---|---|---|
| main | normal | accepts connections on the socket |
| `ipc-conn`, one per connection, up to 16 | normal | answers queries from read-only indexes |
| inotify reader | idle | gathers what the kernel reports into one batch |
| `watcher` | idle | the only writer of the indexes and the catalogue |
| content workers, 1 or 2 | idle | read the text of files |
| `history` | idle | clones documents and thins their versions |
| `mounts`, `stop` | normal | sleep until the mount table changes or a signal comes |

`indexd.lock`, in the data folder, is held by the daemon or by one
`big-search reindex`, never both. Without a daemon the CLI reads the indexes
itself.

## One saved file, followed to a hit

A person saves `~/Documents/contract.odt`:

1. LibreOffice writes a temporary file and renames it over the document. The
   watch on `~/Documents` hears both.
2. The inotify reader adds the path to the pending batch and wakes the watcher,
   which waits 250 ms for the burst to end and takes the whole batch.
3. The watcher asks `scan::Scope` whether the path is in scope, then compares
   the file with its catalogue row. The temporary file is gone, so nothing is
   left of it. The document has a new time and size: its name document is
   replaced, the index is committed, then the row is written.
4. The versions worker is told at once, clones the document after 3 quiet
   seconds and thins the older versions.
5. The content pass finds the row newer than the text it read. It waits until
   the file has rested 15 minutes (`content_cooldown_secs`), so a document being
   edited is not read at every save; a content search ends the wait.
6. A worker opens the file, checks that it is a regular one, reads its first
   bytes to choose a reader, and sends the text to the watcher, which writes it
   to the content index.
7. The query threads see each commit through a watch on the index's
   `meta.json`.

## What is on disk

Everything is in `~/.local/share/big-search`, mode 0700.

| File | Holds | Missing or damaged | Written by a newer version |
|---|---|---|---|
| `index/` | one document per visible path: name grams, ancestor folders, extension, type, day | recreated, then every source is walked | recreated |
| `content-index/` | the words of each document, no text | recreated, every document read again | recreated |
| `state.sqlite` | path, time and size per file (`name`), what was read (`content`), the folders watched (`watch`) | set aside as `*.damaged`, then as above | opened as it is |
| `history.sqlite`, `history/` | versions: their rows and the cloned files | made anew when missing, and the clones left behind expire (Versions); damaged, versions stop, with the reason in the log | left untouched, versions off |
| `origin.sqlite` | where files came from | made anew when missing; damaged, origins stop, with the reason in the log | left untouched, origins off |
| `effective.ignore` | the built-in ignore rules and the user's | written at each start | written at each start |

The first three are a cache of the filesystem. The next two are not: no walk
brings them back, so they carry a format number (`user_version`,
`schema_version`) and a change that older builds cannot write takes the next one.

Rules:

- The indexes are never synced (`nosync_dir.rs`). A power cut may lose the last
  commits. The next start compares counts (`recovery::match_name_index`). Up to
  1,000 missing names, or 1 % of the catalogue if that is more, are added back; a
  larger gap recreates the index and walks. So does a surplus of more than 10,000
  documents that is also over a fifth of the catalogue; a run cut short between
  two commits leaves a smaller one, which is left alone.
- Write in this order: index commit, folder list, catalogue, run record. A stop
  between two of them leaves folders that the next start compares again.
- An index is recreated only when it is damaged, missing, unreadable (`EIO`) or
  of another schema. Any other error of the system fails the start and leaves it
  as it is.
- A change to the terms the analyzers emit, or to what a reader extracts, must
  change the analyzer's name in `analysis.rs`, which is part of the schema and
  recreates the index. A better reader for some formats raises
  `content::READERS_VERSION` instead: only those formats are read again, and the
  files no reader took before.
- A change of tags or permissions shows in neither the size nor the time of a
  file, so its event marks the content row stale and the content pass reads the
  file again. One made while the service is stopped or paused waits until the
  file is saved, or for `big-search rebuild`.
- A batch writes the row of each new document first, marked stale, then commits
  the documents, then writes the real rows: a service killed in between leaves no
  text that a deletion could not find.
- Any other content row without a document means "nothing to read there". Code that
  drops a document's text must write the row, and code that empties the content
  index must first drop its rows.

## Following the disk

**Scope.** `scan::Scope` alone decides what is indexed, for the walk, the
watcher and a forced reindex alike. In order: hidden entries out; the built-in
rules followed by the user's, so the user's win; then the nearest `.ignore`
above the entry; then, inside a git or Jujutsu work tree, its `.gitignore`
files, `info/exclude` and the global excludes. A source is always in scope, and
an ignore file above it does not reach inside. The ignore files of one folder,
those above it included, count up to 256 KiB together. The `src/` and `pkg/`
folders beside a `PKGBUILD` are left out unless a rule brings them back. The
walk follows no symlink; with `follow_symlinks`, a link at the top of a source
becomes a source of its own if `symlink_policy` admits its target and no
configured source holds it: what that source leaves out stays out.

**Watching.** Every visible folder has an inotify watch, at about 1 KB of
kernel memory each. A new folder is watched first and read after, so nothing
created in between is lost. Changes are judged by what exists: a present path is
updated, a missing one leaves with everything below it. Writes to a file that is
still open wait up to 10 seconds for its close or for any other event, so a log or
a download does not have its row written at every batch. A batch past 16,384
paths collapses into their folders, and past 256 folders, or when the kernel's
queue overflows, every source is walked again.
A source inside a hidden folder has no watch above it, so one moved away and back
waits for `big-search rescan`.

**Starting.** A start watches the folders saved by the last run and reads only
those modified since that run began. It walks everything when no record vouches
for the list (first start, changed sources or ignore rules, another disk mounted
on a source, a run that failed or stopped while paused), when the clock went back,
and when a source is removable, on the network or on FAT, where another machine
may have changed it. So a login costs what changed, not the size of the home.
Three things change no folder and wait for `big-search rescan`: a file rewritten
in place while the service was stopped, an edited `.gitignore`, and access gained
by joining a group.

**Mounts.** The daemon sleeps on `/proc/self/mountinfo`. A disk mounted on a
source or inside it starts a walk. A source that comes or goes changes the set the run
started with, so the daemon exits with status 75 and systemd starts it again.
An unplugged source marked `removable` or `network` keeps its entries.

**Stopping.** On SIGTERM the watcher takes what is queued, listens for one more
250 ms, applies it and lets the versions worker note every save. The daemon
leaves after 5 seconds even if a walk holds the watcher.

**Failing.** A failure such as a full disk ends the watcher, not the daemon: it
answers searches from the last commit for 5 minutes and `status` says `failed`,
then it exits for a start that walks. A failure that lasts must not cost a walk
every few seconds.

**Memory.** Nothing grows with the catalogue. The walk records what it saw in a
temporary table, read side by side with the catalogue 2048 rows at a time. An
empty index gets no deletes, which would each take over 1 KB until the commit.
The content pass takes batches bounded by count and by the bytes they read, a
picture's or a video's being its header: each batch ends in a commit. A batch
holds 250 files. In a long pass it doubles, up to 1000, while it takes less than a
second, and returns to 250 past two, because the name of a new file waits for the
batch under way.

## Reading untrusted files

Every indexed file may have been written by someone else.

- `regular_file::open` is the one way to open a document. A path checked earlier
  can be replaced by a FIFO, which would block a worker forever, so the kernel
  checks the type in the same call that opens the file (`openat2` with
  `OPENAT2_REGULAR`). Before Linux 7.2 it takes four calls: open a handle that
  reads nothing, check its type, open the file through it and close it.
  `regular_file::open` also leaves alone a file another program holds a lease on.
- The first bytes choose the reader, then the extension.
- Text that is not UTF-8 is UTF-16 by its first bytes, or Windows-1252 while its
  other bytes come one or two at a time (`extract/decode.rs`). Longer runs are the
  words of another script, which is not guessed: a wrong guess indexes words nobody
  wrote.
- Text kept per file is capped (`extract_max_mb`), and so are an archive's
  size, entries, decompressed parts and total markup, a mail's nesting, an RTF's
  groups and an EPUB's chapters.
- PDF and Word 97-2003 go through `pdftotext` and `antiword`: an argument
  vector, no shell, no input, an address-space limit and a CPU limit
  (`pdf_timeout_secs`, doubled because the indexer's clock is held low). A
  wall-clock deadline only catches a hang: a process that ran, waited for a CPU
  or read anything gets another.
- A page of an office document ends where the program that saved it recorded a
  break. A document without one gives its text and no page numbers.
- What a reader got before its limit is kept. A file whose disk fails, or read
  while the process is short of memory or descriptors, keeps the text indexed
  before: the shortage is retried, the failing disk at the next full pass.

## Answering

**Names** are folded once, by the index and by the query alike
(`analysis::name_text`): NFKC, accents and case removed, Traditional Chinese to
Simplified, separators as spaces. They are indexed as groups of 2 and 3
characters. Hits rank by whole name, whole word, start of a word, then anywhere;
the shorter name first, then the newest file. One or two letters match only a
whole name or word.

**Content** is folded the same way, then cut into words. Scripts written without
spaces are indexed as single characters and overlapping pairs. The last word
typed also matches the words it begins, up to 32 words and 50,000 documents.
Each word also finds its plural or singular (Portuguese, Spanish, English) and
its case endings (Russian, Ukrainian), ranked below the word as typed.

**Both** ranks first the files found by name and by content.

**Lists** ("every PDF under my home") come from the catalogue: they need no index,
and the count is exact. The catalogue knows no types, so a list by type or kind
comes from the name index, in no order and up to 5000 files.

A query reads only the documents its page needs and counts from the index up to
5000. Reads dominate on a cold hard disk, at about 10 ms each, so query readers
map the indexes without read-ahead, and when a content pass ends, off battery, an
index is merged into one segment once a tenth of it changed. `reindex` writes
without merging and merges once at the end.

## Staying out of the way

Indexing threads run in `main/index`, a cgroup inside the unit's own, with
`cpu.idle`, the idle CPU and I/O classes and the clock held below turbo. That
ranks them below the daemon's own query threads. Against other programs the unit
competes at its normal weight, indexing included, because lowering it hurts the
searches more than it helps anyone. On an i3-2375M with 8 busy loops beside it
and 20,000 new files to index:

| `CPUWeight` | Files indexed in | Search, median | Search, slowest |
|---|---|---|---|
| normal (the unit's) | 11 to 12 s | 14 to 25 ms | 327 to 549 ms |
| 20 | 32 s | 22 ms | 2.8 s |
| idle | 202 files in 10 min | 186 ms | 15 s |

No priority helps two threads that share one core, where a program lost 42 to
50 % beside the indexer. So the content pass paces itself (`throttle::pace`): it
works 80 % of the time on a calm machine and 50 % or 20 % as the disk, the
memory or shared cores get busy, 20 % on battery, and rests 30 s when no core is
free or memory is short. Work is counted in CPU time, since waiting for a busy
CPU harms nobody.

The kernel's disk pressure is judged twice. Before each file, the indexer waits
a moment under high pressure if the disks move 32 KiB a second that it did not
read, since on a hard disk its own reads raise that pressure. After each batch,
its own stall and the one other programs cause each have a limit, the others'
lower. The 32 KiB are an amount and not a share, because a program that waits
for small reads beside large ones moves few bytes.

The idle I/O class counts only on a disk that the kernel schedules with BFQ, and
the clock's ceiling only under the `schedutil` governor.

Idle, it sleeps until a file, a mount, a client or a signal wakes it.

systemd logs "Failed to kill control group … Operation not supported" at every
stop. The kernel refuses that operation in a threaded cgroup; the processes end
all the same.

## Versions

A version is a reflink clone, which shares the document's blocks and costs
nothing until the document is saved again. On a filesystem without reflinks no
version is kept: a plain copy of a large file is the cost this avoids.

Versions are kept of office, text and drawing documents
(`history/eligibility.rs`), up to 128 MiB each, outside git work trees unless
configured. A name that marks a password or a key gets none, and a live session,
which nothing outlives, keeps none. A `CACHEDIR.TAG` leaves the store out of
backups that honor it.

They are thinned to one an hour for the last day, one a day for the week, then
one a week. The live file's own version, the one before it, the first ever kept
and the undo of a restore stay beside those slots. The hours take at most half of
`keep_versions`, or a day of work would push out the days before it. Age counts
from the save that replaced a version: the text of a letter untouched for a year
is its only way back once somebody saves over it.

Together they use a twentieth of the disk, at most 10 GiB, and one document at
most a tenth of that: past it only its three newest stay. They stop while the
disk has less than 2 GiB free, or less than 10 times what they cost, and the
ones replaced longest ago are dropped until free space is a quarter above that.
The newest version of a document is not counted: it shares the live file's
blocks, and once that file is deleted it may be the only copy left.

A document's versions belong to a row keyed by its path, and the row follows the
document only through what the watcher hears, in the order it hears it:

- A rename moves the row, and a folder's rename every row below it.
- A deletion leaves the row where it is, since some editors delete a document
  before writing it again: the next file at that path continues it.
- A document that arrives with a row of its own parks the one already there. If
  it overwrote a document that was still there, it takes its versions over: they
  hold what was just lost.
- A save still due when its document is renamed is kept at the new path, at the
  time it was due. One whose file is gone or held by another program is tried
  every 3 s for a minute.
- What happened while the service was stopped was not heard. A file found at a
  row's path that the row does not record, and that is older than this run,
  parks the row.
- A path that leads through a symlink counts as missing but never expires, since
  the disk behind the link may be unplugged.

A **parked** row has no path. It is never listed and never given to another
document; it can be erased through the path it left, and it expires like a
missing document's, after 7 days. Matching rows to files by inode instead would
hand one document's text to another when an inode is reused.

A clone without a row gets one without a path at the next start instead of being
deleted (`history/orphans.rs`): a crash may have come before its row, but a
database that was lost or put back from a backup leaves every clone looking the
same. Nobody can tell its document, so it expires after 7 days, and forgetting
any document erases it, since it may be of that one.

`save_version` refuses a path that lists versions but leads elsewhere through a
link: the restore that follows would write one document over another.
`forget_versions` errs toward erasing: every row under the path as given, under
where it leads, parked from either, or recorded for that same file.

## Origins

A file's origin is recorded when a file manager reports a copy or a move, when a
browser leaves its mark on a download, and, if turned on, from the download lists
of Chromium-based browsers. Those are read in place without a lock, the newest
5,000 downloads of each profile, and a file modified after its download is
skipped. The site is kept, never the address, which can carry
a signed token. The record follows a rename. It is erased once the file has been
gone from its path for 5 seconds, which spares a file that an editor deletes and
writes again. A write the store refuses is tried for about 5 minutes.

## Security

The threats are a hostile document, another account on the machine, and another
program of the same person sending a path it should not.

- **The process.** No root, no capability, no network. The unit mounts the
  system and the home read-only, hides other programs' sockets and filters
  system calls, `connect` included, so a compromised parser can reach neither
  the session bus nor the user manager. `systemd-exposure.json` holds the limit
  each unit may not exceed.
- **Writes.** Landlock lets the daemon and its extractors write only in the data
  folder, the socket's folder, the temporary folder and their cgroup. The unit
  alone would not do: a disk mounted after the start is writable in its sandbox.
- **The socket.** Mode 0600 in `$XDG_RUNTIME_DIR`, same user only
  (`SO_PEERCRED`), with limits on line length, connections and waiting. Without
  a runtime directory the daemon refuses to start, since any account can create a
  name in `/tmp` first.
- **Paths from clients.** The daemon reads one only when, with every link
  followed, it lands inside a source. One with `..` is always refused.
- **Output.** File names are escaped before a terminal shows them. Logs carry
  paths and counts, never the text of a file.
- **Configuration.** The daemon writes neither `config.toml` nor the user's
  ignore file. While the ignore file cannot be read, the rules of the last start
  hold; with none, the start fails, or it would index what the person excluded.

## Choices that were measured

Repeat the measurement before reversing one of these.

| Chosen | Instead of | Because |
|---|---|---|
| inotify on each folder | fanotify | without root it marks folders one by one, for the same kernel memory; with root it reports every write of the system |
| Tantivy | SQLite FTS5 | 7 to 65 times slower on common words, and a larger index |
| name grams in the index | a table of names in memory | 104 MB more memory and the same query time |
| unsynced indexes | Tantivy's syncs | in 10 quiet minutes, 4.07 GB of writes became 17.9 GB on the disk |
| `pdftotext` | `mutool`, `pdf_oxide` | 1316 PDFs took 16 s and 158 MB, against 40 s and 690 MB, 43 s and 1.9 GB |
| `antiword` | `catdoc` | it found no text in the 31 files LibreOffice had saved |
| own suffix rules | Snowball stemming | on unaccented words it joined none of 1546 Portuguese plurals to their singulars |
| merging small segments | Tantivy's merge policy alone | a cold search pays 70 to 100 ms per segment on a 5400 rpm disk |
| fixed rules in `big-docinfo` | a small language model | the model took a minute or more per file on an old dual-core and got dates and kinds wrong |
| every character of Chinese and Japanese text | expanding a typed character to pairs | the expansion missed documents in 35 to 65 % of searches |
