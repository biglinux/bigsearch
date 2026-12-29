# big-search daemon design

How the daemon is built and why. How to run and configure it is in the
[README](../../README.md); the socket protocol is described once, in the
`big-indexd-client` rustdoc (`crates/foundation/big-indexd-client`).

Measurements quoted here justify a rule; each names its machine where the
hardware matters. "The notebook" is an i3-2375M with a 5400 rpm disk.

## 1. Scope

A resident, unprivileged daemon that answers two questions over the folders a
person can see:

1. Which files have this in their name: substring and prefix, at interactive
   latency (under 10 ms warm).
2. Which files say this: keyword full-text search over plain text, source code,
   HTML, PDF, OpenDocument and Office Open XML (`odt ods odp docx xlsx pptx`),
   EPUB, saved e-mail (`eml`), RTF and Word 97-2003 (`doc`), ranked.

It stays current in real time, and the code holds only what those two jobs need.

Out of scope, and the reason the daemon is light:

- Hidden folders (`.cache`, `.config`, browser profiles). They hold about 90 %
  of a home folder's files and nearly all of its write churn.
- Rich metadata ontologies (EXIF, ID3, RDF/SPARQL): that is Tracker's job.
- D-Bus, HTTP and any network access.
- Semantic or embedding search, OCR, and the content of audio and video.
- Running as root, and btrfs ioctls for discovery.

### Premises

Measured on one real home folder:

| Fact | Value | Consequence |
|---|---|---|
| Total files | 2,193,804 | indexing the whole home is wasteful |
| Visible files (no hidden, gitignore applied) | 243,209 | the real index target |
| Visible folders | 28,332 | one inotify watch each fits easily |
| `fs.inotify.max_user_watches` | 600,000 | 21x headroom, no sysctl change |
| inotify over visible folders | unprivileged, about 30 MB | chosen over fanotify |
| fanotify over the whole filesystem | 1.8 MB, but root and every write on the system | rejected |
| `pdftotext` over 1316 PDFs, 4 in parallel | 16 s with every core busy | extraction is throttled and never repeated for an unchanged file |
| `plocate` selective query | 1.5 ms | the latency bar for names |

## 2. Shape

One binary: `big-search daemon` is the service and the search and control
subcommands are its clients; `reindex`, `count`, `list` and `config` work on
the files directly. The core is synchronous: standard threads and channels, no
async runtime.

```text
 daemon (user service, unprivileged)
 +------------------------------------------------------------------------+
 | start    watch the folders the last run saved; the first start,        |
 |            changed sources or ignore rules, or `rescan` walk (ignore   |
 |            walker) and reconcile with the state store                  |
 |            ----> name index   state.sqlite                             |
 |                                                                        |
 | running  watcher: one inotify watch per visible folder                 |
 |            250 ms coalescing, then upsert or delete                    |
 |            +--> name index                                             |
 |            +--> content pass: 1-2 workers ----> content index          |
 |            +--> history worker: reflink copies of documents            |
 |          (all of these at idle priority, in their own cgroup)          |
 |                                                                        |
 | queries  socket threads at normal priority read both indexes           |
 +------------------------------------------------------------------------+
        ^  $XDG_RUNTIME_DIR/biglinux/indexd.sock, mode 0600, same UID
        |
   big-search CLI, settings page, other BigLinux programs
```

A query never waits for extraction, and indexing yields the CPU to queries
(section 7).

| Module | Owns |
|---|---|
| `scan.rs`, `scan_roots.rs` | the walk of visible files; resolving configured roots and top-level symlinks |
| `watch.rs` | inotify, coalescing, overflow rescans, segment compaction |
| `mounts.rs` | which mount holds a path, from `/proc/self/mountinfo`; removable and network sources |
| `content.rs` | the background content pass |
| `extract*.rs`, `mime.rs`, `meta.rs`, `prominent.rs` | text, media type and metadata of an untrusted file; the lines it sets as its title |
| `index.rs`, `nosync_dir.rs`, `cjk_tokenizer.rs` | the two tantivy indexes, their analyzers and directory |
| `fold.rs`, `simplified_chinese.rs` | case and script folding; Traditional to Simplified Chinese |
| `query.rs` | name, content and combined search, ranking, page lookup |
| `catalogue.rs` | the `path -> (mtime, size)` catalogue |
| `ipc.rs` | the socket server |
| `throttle.rs` | background priority, the indexer's cgroup, backfill pacing |
| `history.rs`, `origin.rs`, `browser_downloads.rs` | earlier versions and where a file came from |
| `settings.rs`, `config.rs` | configuration and XDG paths |
| `index_cmd.rs`, `config_cmd.rs` | the `daemon` and `reindex` commands, which hold the index writers; the `config` command |

## 3. Indexes

### Two tantivy indexes

The name index holds one document per visible file:

| Field | Indexing | Purpose |
|---|---|---|
| `path` | raw, stored | identity, delete by term, display |
| `name` | 2- and 3-grams of the folded name (`NameGrams`), field norms on | substring and prefix search |
| `source` | stored | the device a hit lives on, kept while it is offline |
| `dir` | raw, one term per ancestor folder | "under this folder" is one posting list |
| `ext` | raw, lowercase | "only this extension" is one posting list |
| `mime` | raw, stored: the type, then `major/*` | type filter, and folders (`inode/directory`) apart from files; from the shared-mime-info globs, reading the first bytes only when no glob matches the name or the heaviest ones name different types |
| `stem` | raw: the whole folded name without extension | the exact name ranks first |
| `mtime_day` | u64 fast field | newest first among equal scores |

The content index holds `path` and `body`. `body` stores no text and keeps
either document lists or term frequencies (`content_index_mode`, `auto` by
default). `auto` chooses only when the content index is created and then keeps
what it holds; setting `basic` or `freqs` to the other detail recreates it.
Keeping the two apart lets a name schema change rebuild only the name index:
the content rows stay unless the content index is empty.

A separate in-RAM name table is not used: measured in isolation it beat the
gram index 8x, but in the daemon it changed no query time, since the engine was
never the bottleneck, and cost 104 MB of RSS.

### No fsync

Both indexes and the state store are a cache derived from the filesystem, so
the daemon never calls `fsync` on the indexes (`nosync_dir.rs`). The worst a
forced reboot costs is documents whose commits did not reach the disk. Each
start compares the name index's document count with the catalogue's. A
deficit of up to 1 % of the catalogue (at least 1000 documents) re-adds the
missing name documents (`index::repair_deflated_against_state`); a larger
deficit, or a surplus past 20 % (at least 10,000), recreates the name index and
clears the catalogue, so the start walks every folder. A stale or missing
document whose catalogue row is current, a content document included, needs
`big-search rebuild`, since a rescan compares the disk with the catalogue
only. A torn index fails to open and `index::open_or_create` recreates it.
Measured over ten minutes of near-idle churn, tantivy's syncs were 145 calls to
write a few kilobytes, and 4.07 GB of logical writes landed as 17.9 GB at the
block layer. The directory also watches `meta.json` with inotify instead of
letting tantivy poll it every 500 ms.

### Segments and reads

Queries read through their own index instances mapped `MADV_RANDOM`
(`index::open_for_queries`): on the notebook, with the kernel's read-ahead, the
first query on a cold cache read 35 MB of a 47 MB index whatever it asked for.
The writer keeps read-ahead, which merges need (a build without it took 104 s
instead of 49 s).

A cold query pays per segment, about 70 to 100 ms each on a 5400 rpm disk, and
tantivy's merge policy leaves 7 to 12 segments and never merges a large one for
its deletes (the daemon's largest segments held a third of dead documents). So
when a content backfill pass finishes, off battery, each index is merged into
one segment once a tenth of it changed, and otherwise, with five segments or
more, its small segments are joined into one (`watch::compact_when_worth_it`,
`index::worth_compacting`). On the notebook, over 18,000 simulated edits,
joining at three segments wrote less than the default policy (334 against 355
MB) and left at most 2 segments instead of 4: cold queries took 124 to 374 ms
instead of 335 to 655 ms, and 55 to 213 ms right after a full merge. At five,
up to four segments wait between joins, and each join rewrites less often. On
the notebook's own index a full merge took 61 MB to 32 MB and cold queries from
743 to 1041 ms down to 42 to 62 ms.

`reindex` writes both indexes without merges and merges each into one segment
at the end (`index::merge_into_one_segment`): tantivy's policy rewrites the same
documents in every larger merge. On the notebook's corpus this cut CPU time
from 106 to 92 s and disk writes from 148 to 117 MB, and cold queries took a
third to two thirds less time; the run took 91 to 99 s instead of 78 to 79 s,
since the final merge runs alone, and peaked at 145 MB instead of 128 MB. The daemon
keeps tantivy's policy, because its queries run while it indexes.

SQLite FTS5, measured on the same machine and corpus, was 7 to 65x slower on
common terms with a warm cache, slower to build and larger, so the engine is
tantivy.

### Name search

Names are folded once, before the grams (`index::name_text` over
`fold::fold_lower`: precomposed or decomposed accents, Latin through
tantivy's `AsciiFoldingFilter`, ё to е, Greek tonos and final sigma, separators
as spaces and a space at each end). The post-filter reads the same text, so
recall and verification agree.

Hits rank in this order: the whole name without extension, the query as a word
of the name, as the start of a word, anywhere. Within a kind the shorter name
wins (field norms on `name`), and among equal scores the newest (`mtime_day`).
Recency is only a tie-break: as a stronger factor it moved 42 of 165 known-item
queries, as many down as up. One or two letters stand for a whole name or a
whole word ("go" finds GO.pdf, then "Contrato GO.pdf", never Google.pdf);
longer words use 3-grams only. On 165 known-item queries from a real home this
puts the wanted file first in 19 to 25 % of queries, against 15 to 19 %
without these rules, and finds every short-name file, 14 of 15 of which were
missed without them.

### Content queries

The last word is read as typed so far (`query::word_query`): it also matches
the indexed words it begins, most frequent first, within 32 words and 50,000
documents (`MAX_PREFIX_TERMS`, `PREFIX_DOC_BUDGET`), with the exact word
boosted. That serves as-you-type search and Portuguese and Russian suffixes
("relatorio" finds "relatorios", "квартал" finds "квартале"). A tighter budget
(16 words, 10,000 documents) changed no timing and dropped Portuguese words
from short prefixes in a code-heavy home. On the 5400 rpm disk the expansion
cost nothing measurable cold ("zz relatorio" 1013 ms against "relatorio zz"
1019 ms, both dominated by opening the indexes).

Every word also matches its plural or singular by suffix rules on folded words
of four letters or more (`query::inflections`: Portuguese and Spanish -ões,
-ães, -ãos, -ais, -eis, -óis, -uis, -ns, -res, -zes, -ses and -s; English -es
after x, ch and sh), ranked below the word as typed.
Snowball was measured on this index's own 5.5-million-term vocabulary first:
on folded words it joined none of 670 -ões, 421 -ais, 261 -eis and 194 -ns
pairs to their singulars, merged "casa" with "caso", "casado" and "case", and
in Russian did not join "квартал" to "квартале". The rules join every such pair
in both directions, at no cost in latency: "acoes" finds 1509 documents
against 898 without them, "responsaveis" 764 against 367, and "relatorios"
reaches the count ceiling against 363.

Russian and Ukrainian words match their other case endings
(`query::slavic_stem`): the word without its longest noun, adjective or
participle ending that leaves four letters, then the indexed words that are that
stem plus an ending ("кварталы" finds "квартале"). On hunspell lemma groups from
120 Russian catalogs this finds 94 % of the documents holding a form of the
typed word's lemma, against 50 % without, at 0.33 unrelated documents per query
instead of 0.15, mostly kin ("фотограф" finding "фотографии"). Stems that
change inside ("щелчок", "щелчком") stay apart.

An Arabic word still being typed keeps the article the index dropped, so the
last word also begins words without it ("اعادة الات" finds "إعادة الاتصال",
indexed as "اتصال"). That finds 91 % of Arabic as-you-type queries against 41 %;
the rest had one letter after the article.

A query reads only the candidates its page needs when the index answers every
filter, and counts its total from the postings up to a ceiling
(`query::count_capped`). Warm, a name query takes 3 to 5 ms, against 17 to 24 ms
when every candidate is read.

A combined query ranks first the files both indexes found, so it reads the
stored name of every candidate up to the ceiling. It looks each one up in the
content index instead of reading that index's documents (`query::search_both`):
with 5000 candidates on each side, 101 ms on the notebook against 151 ms.

On a cold 5400 rpm disk each read costs about 10 ms, and a page of 50 results
costs about 150 to 200 of them, many to `stat` its files. A result's type
comes from its name, since looking it up in the index took three reads per
result. Reading in parallel threads was slower for content and combined
queries (BFQ waits on each thread's queue in turn), and asking the kernel for
whole index files ahead of the query gained nothing.

### Folding and scripts

Every text is put in NFKC before anything else reads it (`fold::compose`,
used by `fold_lower` and by the content tokenizer, so names, pages, content and
queries agree): Korean syllables written as jamo, kana with a separate voicing
mark (macOS names, some PDFs), halfwidth katakana, Arabic presentation forms,
compatibility ideographs and fullwidth Latin become what people type. It has to
come before the tokenizer, because a jamo sequence is not a Hangul syllable and
would be indexed as one long word instead of bigrams. Text already in NFKC,
nearly all of it, is not copied. On a translation-catalog test in 13 languages
this finds 100 % of Korean NFD documents (0 % without), and of Japanese NFD and
halfwidth documents (79 % and 37 % without), with no other result changed.

Content words are folded at index time like names (`index::ScriptFold` over
`fold::fold_script_into`, then ASCII folding): combining marks, ё, Greek
accents and final sigma, Arabic hamza alef, alef maqsura and Persian yeh,
Persian kaf, ta marbuta as heh, vowel signs, tatweel and the article. The
tokenizer keeps combining marks inside a word, so a decomposed accent does not
split it. Folding at index time means a change to the fold re-indexes content:
the analyzer's name changes with what it emits (`index::BODY`, `index::NGRAM`),
so the on-disk schema differs and the index rebuilds; 88,055 documents took
about 13 minutes on the notebook, part of it under heavy load. `index::BODY`
also changes when extraction does, since a file read once is not read again
until it changes. A 42-query test
in 12 languages finds 41 with folding and the Chinese table below, against 23
without. German "oe" for "ö" stays unfolded: it would make every "oe" in
Portuguese or Dutch match "ö".

CJK, Thai, Lao, Khmer and Myanmar text is written without spaces between words,
so a word tokenizer would index a sentence as one token. The index holds every
character of such a run alone as well as its overlapping bigrams, in content
(`CjkFriendlyTokenizer { unigrams: true }`) and in names (`index::NameGrams`).
Queries of two characters or more ask for bigrams only (`index::BODY_QUERY`).
Indexing single characters finds every document holding a typed character; the
alternative, expanding one typed character to the indexed bigrams it begins
under a cap, found all of them for only 35 to 65 % of queries, and none for a
character that only ends runs. It makes the content index of the 13-language
test 3 % larger.

Traditional Chinese characters are folded to their simplified forms
(`simplified_chinese.rs`: 3079 pairs from ICU's `Traditional-Simplified`
transform taken one character at a time, under the Unicode License v3 in
`LICENSES/Unicode-3.0.txt`), so "会议记录" finds "會議記錄" and back, in names
and content. A character table needs no dictionary: zh_CN and zh_TW message
pairs that differ only in characters are all found across scripts, none
without it. Pairs whose words differ by region (文档/文件, 打印/列印,
音频/音訊) are found 24 % of the time (9 % without); joining those needs a
phrase list, which this does not attempt. Japanese results are unaffected.

### Memory and build

Query readers keep 8 decompressed store blocks per segment instead of
tantivy's 100 (`index::query_reader`), since a query reads only the documents of
its page: 23.6 MB of anonymous memory after the same 60 queries, against 26.2 to
27.0 MB.

tantivy is built with only `mmap` and `lz4-compression`: the stemmer, stopword
lists and columnar zstd go unused, and leaving them out takes the release binary
from 9.1 to 8.1 MB. The doc store's compressor thread lives only while a segment
is written and is spawned by the indexing thread, whose idle policy and cgroup
it inherits.

BigLinux mounts btrfs with `compress-force=zstd`, and every index measurement in
this section ran on it. It stores the content index in 81 of its 120 MB (term
dictionary 75 to 56 MB, postings 43 to 23 MB). Uncompressed (a NOCOW folder,
since `compression=none` does not override `compress-force`), the same index
answered cold queries on the notebook 1 to 36 % slower: reading fewer bytes
beats decompressing whole 128 KB extents. tantivy's own lz4 covers only the doc
store, 1.6 MB of stored paths, so it stays as is.

## 4. Scan

`scan.rs` walks each root with the `ignore` crate's `WalkBuilder`, the walker
behind `fd` and `rg`, with its own filters off: one decision, `scan::Scope`,
judges each entry, and the watcher and a forced reindex ask it about each
folder from below the source holding a path down to the path, so no pass keeps
what another leaves out. Hidden entries are skipped; the effective ignore file,
the built-in defaults followed by the user's `~/.config/big-search/ignore` so
the user's lines win, comes first, so no folder's file brings back what it
leaves out; then the first ignore file with an opinion decides: the `.ignore`
files of the folders above the entry, nearest first, then, inside a work tree
(a folder holding `.git`, or `.jj` for a Jujutsu repository), its `.gitignore`
files, its `info/exclude` and the global excludes file, which git anchors at
the root of the work tree. A `src/` and a `pkg/` side by side next to a
`PKGBUILD` are a makepkg build, extracted sources and staged package, and are
left out unless the effective rules re-include them (`!src/`). makepkg makes
`src/` first: the watcher indexes it, and takes it out when `pkg/` appears. The effective
rules are anchored at
the source holding each entry, so a source nested in another reads
`/Archive/` as its own `Archive`. A source itself is always in scope and
nothing above it is tested: a `.gitignore` above a source speaks only for what
lies below it. The walk reads each folder's files once on the way down; the
watcher reads them only for a path new to the catalogue. The global excludes
file is read once per run, as the effective rules are.
Symlinks are never followed during the walk. With `follow_symlinks` on (off by
default), a symlinked folder at the top of a root is resolved into a root of
its own by `scan_roots::resolve_roots_with_policy`: a target on anything but a
known local filesystem is skipped, and under the default `personal-local`
policy so are operating-system trees and anything under a hidden folder. The
default does not reach a removable or network source, whose links somebody else
may have written: those need `follow_symlinks` of their own. The walk runs at background priority
(section 7).

## 5. Watch

`watch.rs` holds one non-recursive inotify watch per visible folder, so the
hidden and gitignored churn never wakes the daemon.

- Every visible folder is watched. On a home of 133,000 folders, against
  watching only the 32,768 most recently changed, this costs the daemon about
  70 MB more, plus about 1 KB of kernel slab per watch that the memory limit
  cannot reclaim, and a start from the saved list 1.2 s more of CPU (measured).
  A cap would leave changes in the other folders unseen until something read
  them again.
- A new visible folder gets a watch and a scoped rescan, which closes the race
  between its creation and the watch.
- Events are coalesced over 250 ms (`DEBOUNCE`), then reconciled by existence:
  a present path is upserted, a missing one deleted with its whole tree. A
  folder moved away, to the trash included, is one event naming the folder and
  none for what it held, so the tree goes as one `dir` term in the name index
  and one key range in the catalogue, never read into memory; its content
  documents follow through the orphan comparison of the next backfill pass.
- What the inotify thread hears waits in one batch the watcher takes whole,
  one entry per path however often it changes, in memory only: of what a stop
  loses, the next start's catch-up finds what moved a folder, and a file saved
  in place waits for `big-search rescan` or its next save. Past 16,384 paths
  (`MAX_PATHS`) they collapse into their folders, each walked whole, so a
  backup or a recursive copy cannot hold its whole tree in memory. Past 256
  folders (`MAX_FOLDERS`), or when the kernel's own queue overflows, the batch
  is dropped and the watcher rescans every root; the log tells the two apart.
- The inotify thread runs in the indexer's idle class (section 7), so intake
  yields the CPU to queries; under sustained load the kernel's queue may
  overflow into that rescan.

## 6. Extraction

The content pass runs a small pool of extraction workers: 2, or 1 when the
service may use less than 6 GiB of memory or the machine has two logical CPUs
or fewer (`content::default_workers`;
`BIG_SEARCH_CONTENT_WORKERS` overrides it, up to 4). Workers extract
concurrently and a single writer applies the results through a bounded channel,
so workers block when the writer falls behind. A changed file is left alone for
`content_cooldown_secs` (900 s by default) before its text is read again, so a
document being edited is not re-read on every save. Files whose `(mtime, size)`
match the state store are never read again.

| Format | Method |
|---|---|
| plain text, Markdown, source code | read in-process; a NUL in the first 8 KiB marks it binary |
| HTML | the same, then its readable text: scripts, styles and tags dropped, `alt` and `title` text kept, entities decoded |
| PDF | `pdftotext` subprocess |
| `docx odt ods odp pptx xlsx` | in-process `zip` and `quick-xml` |
| EPUB | container, package and spine chapters, read as HTML |
| `eml` | headers and the plain or HTML body: MIME parts, base64, quoted-printable, RFC 2047 (`extract_mail.rs`) |
| RTF | control words, `\'hh` and `\u` escapes, skipped destinations (`extract_rtf.rs`) |
| `doc` | refused past `office_max_mb`; OLE2 through the `antiword` subprocess |

A document that opens as a PDF, an RTF file, a web page or OLE2 goes to that
reader whatever its extension says, except a page under a text extension, which
is indexed as its source. One that declares no type is read as plain text when
the reader of its extension finds nothing (`extract::read_document`).
A zip under `.doc` or `.rtf` goes to the office reader, and the main part an
office archive holds says its format (`extract::office_format`).

When the readers of some formats improve, `content::READERS_VERSION` goes up: the
next start marks the rows of those extensions stale and the paced content pass
reads them again, once, each keeping its old text until then.

Every indexed file is untrusted input. Subprocesses get argv arrays, never a
shell, a null stdin and a capped stdout, with `RLIMIT_AS`, a CPU-time limit and
a wall-clock deadline (`extract_pdf::run_capped`). The text kept per file is
capped by `extract_max_mb`; at 0, the default, the cap follows the memory the
service may use, from 4 MiB under 3 GiB to 32 MiB from 12 GiB. Office archives
are refused past `office_max_mb` (0 chooses 64 or 256 MiB by machine), 4096
entries or 512 slides or sheets; each part's decompressed size is capped,
and so is the markup read from one archive (four extraction caps).
Plain text and PDF have optional size limits (`text_max_mb`, `pdf_max_mb`, 0 by
default), and PDF and Word documents a time budget (`pdf_timeout_secs`, 5 s of
work; section 7).

### PDF through `pdftotext`

`pdftotext -q -- <path> -` runs once per file. On a 1316-PDF corpus from a real
home, 4 in parallel:

| | `pdftotext` | `mutool convert -F text` | `pdf_oxide`, 4 threads |
|---|---|---|---|
| wall time | 16.0 s | 40.4 s | 43 s |
| files with text | 1263 | 1121 | 1263 |
| peak RSS | 158 MB | 690 MB | 1900 MB |
| memory isolation | the process exits | the process exits | accumulates |
| license | GPL, as a subprocess | AGPL, as a subprocess | MIT |

On a clean 200-file subset `mutool` and the in-process `pdf_oxide` look as fast
as or faster than `pdftotext`, and on single normal files `pdf_oxide` matches
it (30 files: 3.0 s against 2.83 s). The real corpus, with OCR scans, encrypted
files, exotic fonts and a 3000-page manual that alone takes 11 s, is where they
part: 200 normal PDFs in parallel took `pdf_oxide` 5.42 s and 226 MB against
4.02 s and 67 MB, and on pathological files it grows to seconds and gigabytes,
while a separate `pdftotext` process degrades on its own and frees everything
on exit. A process per file costs about 8 ms to spawn and gives memory isolation
without a recycled pool. Scans without a text layer, 4 % of the corpus, are
found by name only.

### Office documents, EPUB, mail and RTF in-process

These formats are zip and XML, MIME text or a small markup, so they are read
in-process with no subprocess: `word/document.xml` and its headers, footers,
footnotes and endnotes for docx, `content.xml` for ODF, `xl/sharedStrings.xml`
and the strings worksheets hold themselves (inline strings and text results of
formulas, which streaming writers such as Apache POI's emit instead of shared
ones) for xlsx, `ppt/slides/*.xml` and the speaker notes for pptx. Numeric
cells are left out: dates are stored as day numbers. The
maintained office crates (`undoc`, `text_analysis`, `litchi`) read the same
entries; parsing them here needs fewer dependencies and keeps the zip-bomb caps
in one place. `undoc` lacks ODT, `text_analysis` bundles a PDF path already
covered, and `dotext` is unmaintained. LibreOffice, Tika or a JVM would cost 1
to 2 s of startup per file. An `unzip` and `sed` pipeline took 14 ms per file
against 1.5 ms in-process.

### Word 97-2003 through `antiword`

OLE2 is a compound binary format, not zip and XML. `antiword -m UTF-8.txt -w 0`
runs through the same runner as `pdftotext`. Against `catdoc`, on 19 Word files
and 31 saved by LibreOffice, with LibreOffice's text as reference: `antiword` recall 0.99 and 1.00, accented words
243 of 246 and 10,842 of 10,858; `catdoc` 0.88 and 0.00 (empty on every
LibreOffice file), 188 of 246, and it reads the text as Cyrillic without
`-s cp1252`. Both take 1 to 2 ms a file. `litchi`, a native OLE2 crate, is the
candidate should a crate replace the subprocess.

## 7. Throttle

`throttle::lower_priority` is called by the watcher, the content workers, the
history worker, a foreground reindex and the short-lived thread that starts
the inotify reader (`throttle::spawn_lowered`). It moves the calling thread
into the indexer's cgroup, which has `cpu.idle`, and gives it `SCHED_IDLE`
with a utilization clamp of 512 out of 1024, nice 19 as the fallback, and
`IOPRIO_CLASS_IDLE`; the threads and programs it starts inherit all of it.
The cgroup carries the same clamp (`cpu.uclamp.max`), since the unit's
`RestrictRealtime=yes` refuses `sched_setattr` and the thread then gets
`SCHED_IDLE` through `sched_setscheduler`, without a clamp of its own; the log
says once whether the cgroup's clamp covers it. The query
threads keep a normal program's weight. The goal is that indexing is never the
cause of a perceptible slowdown.

Measured on an i5-13400 (6 P and 4 E cores, SMT, `intel_cpufreq` with
`schedutil`), with a CPU loop in a program's place against the indexer:

| Indexer | Program sharing its core loses |
|---|---|
| nice 19, unit `CPUWeight=20` | 27 % |
| `SCHED_IDLE`, unit `CPUWeight=20` | 32 % |
| unit `CPUWeight=idle` | about 0 to 1 % |
| the indexer's own `cpu.idle` group, unit at its normal weight | 46 % |
| on the core's SMT sibling, any policy | 42 to 50 % |

A thread's policy only counts inside its cgroup, and a group's `cpu.idle` only
against its siblings, so the unit's weight decides against other programs.
Making the whole unit idle costs the searches: with 16 saturated CPUs a 5000-hit
query took 412 to 831 ms instead of 109 to 162 ms. So the indexer gets a group
of its own, in cgroup v2's threaded mode, which lets the threads of one process
sit in different groups. The unit delegates the cpu controller (`Delegate=cpu`,
`DelegateSubgroup=main`, and `ProtectControlGroups=private` so the daemon writes
only inside its own namespace); the process and the query threads stay in
`main`, and `throttle::prepare_idle_cgroup` makes `main/index` threaded with
`cpu.idle`, or the lowest `cpu.weight` before Linux 5.15. With it, on 16
saturated CPUs, the same queries take what they take on an idle machine (77 to
83 ms by name, 14 to 15 ms by content), and `pdftotext` starts in `main/index`.
Started without delegation, from a terminal, the daemon leaves cgroups alone and
the thread policies still apply.

So indexing yields to the daemon's own queries, and the unit as a whole,
indexing included, competes with other programs at its normal CPU weight. A
lower unit weight costs the searches more than it gives back. Measured on the
notebook with 8 CPU loops in another unit and 20,000 new files to index:

| Unit weight | Indexed in | Search median, max |
|---|---|---|
| normal | 11 to 12 s, about 7 % of the machine | 14 to 25 ms, 327 to 549 ms |
| `CPUWeight=20` | 32 s | 22 ms, 2848 ms |
| `CPUWeight=idle` | 202 files in 600 s | 186 ms, 15360 ms |

Without load the files were indexed in 3.6 to 4.8 s and searches took 5 to
8 ms.

On every stop systemd logs "Failed to kill control group …, ignoring: Operation
not supported": the kernel refuses `cgroup.kill` and process listing in a
threaded group. It is harmless: with a child process placed in `main/index`,
the unit still stopped and the child died.

No policy helps against the SMT sibling, since the two share one core. That is
what the backfill's pacing (`throttle::backfill_pace`) is for. It reads the
hardware (`throttle::topology`: physical cores and SMT over the CPUs the process
may use); the scheduler gives each busy program a core of its own while it can,
so the free cores are the cores minus the CPUs the others kept busy during the
batch. Measured on machines simulated with `taskset` on P-core pairs, a CPU loop
in a program's place and two workers flat out in a `cpu.idle` cgroup beside it:

| Machine | Program loses |
|---|---|
| no SMT (2 and 4 cores), program on 1 thread or every core | about 0 % (±10 % noise) |
| SMT, free cores at least the workers | -1 to 8 % |
| SMT, one free core short | 23 to 28 % |
| SMT, no free core | 42 to 49 % at 100 % duty, 17 to 24 % at 50 %, 2 to 12 % at 20 % |

So without SMT the CPU never makes the backfill wait: a worker sharing a CPU
with a program in another unit takes only the unit's share of it, as above. With
SMT it runs at a 20 % duty cycle when the free cores are fewer than its workers,
and rests 30 s when none is free. Memory pressure, its own and others' I/O
pressure (most disk schedulers ignore I/O priority) and battery slow it on any
machine; the duty cycle is 80 % on a calm machine, then 50 %, 20 % and a 30 s
rest. Its own CPU stall is not a signal: at idle priority it only says that
others are busy.

The duty cycle follows the CPU time the service used in a batch, not the
batch's wall time: at idle priority on a busy machine a 250-file batch took
29 s of mostly waiting, and resting four times that would stretch a re-index of
88,000 documents over a night.

The clamp holds the clock below turbo where the frequency driver follows the
scheduler: a CPU loop ran at 4.1 GHz unclamped and 2.3 GHz at 512 (base 2.5)
on a P-core, 3.3 and 1.7 GHz (base 1.8) on an E-core. Drivers that choose
frequencies in hardware (`intel_pstate` or `amd-pstate` in active mode) ignore
it. Since the work runs slower and waits for idle CPU, extraction is bounded by
CPU time (`RLIMIT_CPU`: `pdf_timeout_secs` scaled by 1024/512), not wall-clock
time: a PDF waiting its turn on a busy machine must not be killed and recorded
as having no text. The wall-clock deadline, three times that, only catches hangs
such as a stalled network mount: at each deadline an extractor that ran,
waited for a CPU or read anything gets another, up to its CPU limit.

## 8. State

`catalogue.rs` keeps `namespace, path -> (mtime, size)` in SQLite, a
`WITHOUT ROWID` table keyed by `(namespace, path)`, with separate `name` and
`content` namespaces and a `watch` namespace listing the folders watched. It
drives incremental dedup, delete detection and the reconcile. Writes are
batched in transactions; SQLite runs WAL with `NORMAL` sync. Like the indexes,
the state is derived from the filesystem: rows a crash loses come back with a
reconcile, which `big-search rescan` runs.

A start walks the sources only when no record vouches for the saved folder list.
The record (`watch_fingerprint` and `watch_started` in the `meta` table) holds a
fingerprint of the available sources, the effective ignore rules and the global
git ignore file, and when that run started. The saved list spares a restart the
read of every entry's metadata, the cost that dominates on a hard disk.

A start walks when:

- no record matches: the first start, a changed source set or ignore file, a
  stop while paused, a watch the run could not place, a watcher that stopped on
  an error, a walk or rebuild cut short, `big-search reindex`;
- the clock reads earlier than the last run's start (a clock set back during a
  run moves the record's start back with it at the next save);
- a source that may change where this machine does not see it is available
  (`settings::is_detachable`): one marked removable or network, or one on or
  holding a FAT, exFAT or network mount or a mount under `/run/media`, `/media`
  or `/mnt/usb`. Folder times there need not move, and FAT inode numbers change
  between mounts. A mount in a folder the walk leaves out, such as a network
  share some program mounts under `~/.cache`, does not count: the index shows
  nothing of it.

Otherwise it watches the saved folders, each only as a directory under a kept
folder or as a root, so a symlink put in place of a folder is never followed.
The catch-up then compares:

- a saved folder that is no longer the one watched (another folder renamed into
  its place, by its inode, or a file, a symlink or nothing): it leaves with its
  tree, and what took its place is indexed. One that cannot be read keeps its
  entries and the folders listed below it, and the run is not recorded, so the
  next start walks;
- the direct entries of every folder modified or changed (`ctime`, which
  `cp -a`, `rsync -a` and `tar` cannot set back) since the last run started:
  folders and files created, renamed or deleted while the daemon was stopped.
  A catalogued, watched folder among them only gets its row refreshed, since it
  has a pass of its own; any other folder is walked whole;
- a folder this user could not read: it stays listed without a watch, and once
  made readable (`chmod`, `chown`) its change time puts it in the catch-up, or
  its attribute event reaches the running watcher.

A file rewritten in place changes no folder, an edited `.gitignore` or `.ignore`
inside a source changes no fingerprint, and joining a group changes no folder:
all three wait for `big-search rescan`. A start reads only the folders that
changed, so a login costs what changed and not the size of the home.

Mounts change no folder either. The daemon holds `/proc/self/mountinfo` open and
wakes only when the kernel flags a change on it: a disk mounted or unmounted
in or above a source starts a rescan, unless it sits in a folder the walk
leaves out (a hidden one such as `~/.cache`). A burst of mounts queues one
rescan, not one each: while a rescan waits, further changes ask for none, and
it does not begin the versions pass a person's rescan does. A source that comes
or goes (a removable disk plugged in) changes the roots the daemon started
with, so it exits with status 75 and the unit starts it again
(`RestartForceExitStatus=75`).

That exit and a stop (SIGTERM from the service manager, or SIGINT) wait for the
watcher: after the events already queued, it gathers what the kernel reports
for one more debounce window, applies it, and lets the versions worker note
every save it was sent and keep a version of the last ones, so a document saved
just before a logout keeps its versions where a kill would leave them parked at
the next start. A walk or the start's sync can hold the watcher longer, so the
daemon exits after 5 s without it.

After a failure (a full disk, rules that cannot be read) the next start walks
every source, so the daemon does not exit at once: it answers searches from the
last commit for 5 more minutes and `status` says `failed`. Saves still reach the
versions worker, unless the start itself failed, before the folders were
watched: then they fare as edits made while the service was stopped (section
11). A stop, a mounted source or `systemctl --user restart` ends the wait. A
state database that cannot be opened fails the start and leaves the name index
as it is; only a file that is no database, or whose schema is damaged, has it
built anew.

`sqlite.rs` opens every store, with settings for old machines:
`cache_size=-2048` (2 MiB) and file-backed temporary storage (`SQLITE_TMPDIR`
points at the data folder). `state.sqlite` alone is read through a 64 MiB mmap
window: a disk error under a mapping kills the process, and only its rows can
be read from the sources again.

`history.sqlite` and `origin.sqlite` hold what no walk can bring back, so each
records its format: `user_version` in the first, `schema_version` in the `meta`
table of the second. Opening one brings an older format up to date. A newer
one, met after a downgrade, is left untouched: the program keeps no versions or
origins until it is updated again, and `big-search versions` and
`big-search origin` say why. A change that older builds could not write takes
the next number.

Peak memory does not grow with the catalogue:

- A reconcile (`scan::sync`, overflow and rebuild) records the paths the
  walker emits in a temporary `current_scan_seen` `WITHOUT ROWID` table.
- That table and the catalogue are then read side by side in path order, 2048
  rows at a time (`State::scan_changes_after`). The merge yields each new,
  changed and gone path, so deletion never holds the whole stale set, and
  pending state changes are flushed every 2048 rows.
- The index writer keeps over 1 KB for each delete until its commit. A walk of
  an empty or just cleared index therefore sends none
  (`scan::Unrecorded::Absent`): on a first start they would cost more memory
  than everything else together.
- The roots of offline removable and network sources are marked seen before
  that comparison, so an unplugged device keeps its catalogue.
- The content backfill picks each batch from one of two sources, bounded by
  count and by estimated bytes to read, so expensive PDFs and office files
  cannot take over the memory. The first pass after a start, and any pass
  after a rescan, a rebuild or more than 4096 changes, joins the name and
  content catalogues in SQL, resumed from a cursor
  (`content::pending_catalog_batch_after`): its cost is the catalogue's size,
  about half a second of CPU at a million files, however little changed.
  Every other pass reads only the paths `State::take_changes` listed after the
  watcher persisted them (`content::pending_listed_batch`), so a burst of
  edits costs a lookup per file. Only the files the cooldown or another
  process left unread, by a joining pass too, are listed for the retry; past
  4096 of them the retry joins the catalogues instead. A file whose
  extraction thread panicked is not listed and waits for its next change or
  joining pass. The list lives in memory: a crash loses it, and the next
  start's joining pass finds the same files.
- Content documents of a deleted file go the same way: a listed path the
  catalogue no longer holds loses its document and content row
  (`content::prune_gone_paths`); a deleted folder, or too many deletions to
  list, sets one comparison of every content row with the catalogue at the
  next pass.
- `big-search count` without `--under` reads tantivy's document count.
- PDF page lookup uses the same capped `pdftotext` reader as indexing.

## 9. Queries

The daemon holds warm readers on both indexes and answers on a Unix socket at
`$XDG_RUNTIME_DIR/biglinux/indexd.sock`, mode `0600`, admitting only peers with
its own UID (`SO_PEERCRED`). The protocol is newline-framed JSON, versioned
(`"v"`), with requests tagged by `"cmd"` and replies by `"kind"`; a request line
over 64 KiB is refused. Other BigLinux programs speak it, so its description
lives in the `big-indexd-client` rustdoc. The `big-search` CLI uses that client,
and with no daemon running it searches the indexes in-process, read-only.

The `list` query ("every picture under my home folder") is answered from the
name rows of the catalogue, not from the name index: a read-only connection per
client counts the matches exactly and reads one page newest first through a
partial `(namespace, mtime)` index, so neither the order nor the count needs a
`stat` per file; only the returned page is `stat`ed and typed. The folder is a
path range, the extensions a suffix match. The rows and the name index are
written in the same step, so they hold the same paths; a file deleted since its
row was written is counted until the watcher removes it, and is dropped from
its page. The `largest` query ("large and old files") reads the same rows
largest first. It has no index of its own: SQLite sorts the matches keeping
only the rows up to the requested page, where a size index would cost every
catalogue write. A `mime` or `kind` filter still goes to the name index, which
alone knows types and folders, unordered and capped.

### Environment

These variables override the configuration, for one run or a unit drop-in; the
running service reads them at start. A boolean is `1`, `true`, `yes` or `on`,
or `0`, `false`, `no` or `off`, in any case; any other value is ignored.

| Variable | Overrides |
|---|---|
| `BIG_SEARCH_NAMES_ONLY`, `BIG_SEARCH_CONTENT`, `BIG_SEARCH_META` | `names_only`, `content`, `metadata` |
| `BIG_SEARCH_CONTENT_INDEX_MODE` | `content_index_mode` |
| `BIG_SEARCH_EXTRACT_MAX_MB`, `BIG_SEARCH_TEXT_MAX_MB`, `BIG_SEARCH_PDF_MAX_MB` | `extract_max_mb`, `text_max_mb`, `pdf_max_mb` |
| `BIG_SEARCH_OFFICE_MAX_MB`, `BIG_SEARCH_CONTENT_MAX_MB` (wins) | `office_max_mb` |
| `BIG_SEARCH_PDF_TIMEOUT_SECS`, `BIG_SEARCH_CONTENT_COOLDOWN_SECS` | `pdf_timeout_secs`, `content_cooldown_secs` |
| `BIG_SEARCH_FOLLOW_LINKS` | `follow_symlinks` |
| `BIG_SEARCH_ORIGIN`, `BIG_SEARCH_ORIGIN_WATCH`, `BIG_SEARCH_ORIGIN_BROWSER_HISTORY` | `[origin]` `enabled` (and the watch it starts), `browser_history` |
| `BIG_SEARCH_ORIGIN_XATTR`, `BIG_SEARCH_ORIGIN_QUERY`, `BIG_SEARCH_ORIGIN_MAX_BATCH` | origin from extended attributes, origin in query results, origin paths gathered before a write |
| `BIG_SEARCH_META_SNIFF`, `_AUDIO`, `_VIDEO`, `_IMAGE`, `BIG_SEARCH_META_MAX_MB` | metadata by content type and its read cap (`meta.rs`) |
| `BIG_SEARCH_CONTENT_WORKERS` | extraction workers (up to 4) |
| `BIG_SEARCH_BACKGROUND_WRITER_MB`, `BIG_SEARCH_BULK_WRITER_MB`, `BIG_SEARCH_CONTENT_WRITER_MB` | tantivy writer memory |

Debug builds and tests also read `BIG_SEARCH_CATALOG_CONTENT_BATCH`,
`BIG_SEARCH_DAEMON_CONTENT_BATCH`, `BIG_SEARCH_DAEMON_CONTENT_BATCH_MB`,
`BIG_SEARCH_DAEMON_CONTENT_IDLE_MS` and `BIG_SEARCH_FAILURE_WAIT_MS`, which
shrink batches and waits, and `BIG_SEARCH_KEEP_PRIORITY`, which keeps the indexer at normal priority; a
release build ignores them.

## 10. Dependencies

`apps/big-search/Cargo.toml` is the list: tantivy, `rusqlite` for the state,
origin and history stores, `notify` and `ignore`, `symphonia` for audio and
video durations, `landlock`, and the extractors' parsers. No tokio, no HTTP client, no
D-Bus. `deny.toml` admits crates.io only, and `Cargo.lock` is committed.

## 11. Security model

- Unprivileged user service: no root, no capabilities, no setuid. This is why
  inotify over the visible folders beats fanotify, which needs
  `CAP_SYS_ADMIN`.
- Every path, event and file is untrusted. The walk never follows symlinks;
  configured roots are resolved and checked before anything is indexed.
- A path a client names for the daemon to read (`reindex`, `save_version`, the
  `register_*` targets) is taken only when, with every symlink on the way
  followed, it lands inside a source as resolved when the daemon started, and
  is keyed by where it lands; `..` is refused everywhere. `versions` answers
  for the row kept under the path as spelled or under where it lands: of those
  with versions, the first whose document is there, then one counted missing,
  one behind a link last. A kept key was a real path when written, and a
  symlink put in its place since leads to another document. For that reason
  `save_version` through a path whose own rows `versions` lists, and that
  lands on a file elsewhere, is refused, since the restore that follows could
  write one document's version over another's; with nothing there it proceeds.
  `forget_versions` errs toward erasing: the rows kept under the path as
  spelled and under where it lands, those parked from either, and every row
  recorded for the file where it lands (filesystem, `ino`, birth time),
  whoever they were kept for.
- History follows a document only through what the watcher hears, in the order
  it hears it: a rename moves its rows, a folder's rename the rows below it. A
  heard deletion, or a move out of the watched folders, leaves the row at its
  path until something arrives there. A new file, or one renamed there with no
  row of its own, keeps the row: an editor may delete the original before it
  saves. A document that arrives with its own row parks it, and a folder that
  arrives parks every such row below its path. Without a deletion, a document
  renamed over another takes its versions over: they hold what the rename
  overwrote. A restore can keep its undo at a path before the worker learns of
  the move that brought the document there: that row was used after the
  deletion was heard, so it is joined, not parked. When events were lost, the
  missing sweep runs at once. A heard save keeps the row at the path. Nothing
  hands rows to a file by its identity. A row is parked when its path holds a
  file it does not record that the service cannot have seen arrive: one born
  before the run (checked for every row at a start, before anything heard), or
  one arriving where the row's document was found gone by the missing sweep. A
  row whose key leads through a link put there since (a folder moved to
  another disk) counts as missing, so a file that takes the link's place is
  another document, but never expires while the link is there, whether or not
  that disk is plugged in, and a rename of the link, or of a folder above it,
  or of another link over it, keeps it there. A link is learned of from its
  rename or the hourly sweep: one made and removed, or renamed twice at once,
  before either leaves its rows as those of a deletion. Where a document had
  left both names of a renamed link, the new name lists the last to leave. All
  its versions but the newest stay inside the space budget. Once the link is removed, the grace period runs. A parked row
  has no path, is never listed or given one again, is erased by
  `forget_versions` through the path it was parked from, and expires as a
  missing document's does. So a document moved, or edited, while the service
  was stopped starts a new history where it is; its earlier versions wait,
  parked or at the path it left, until they expire. A pause stops indexing,
  not this: heard saves and renames still reach the versions worker. A folder
  left unwatched (past `max_user_watches`) hears nothing, so its documents
  fare as if edited while stopped. At one path, files are told apart by `ino`
  and birth time; the filesystem is its `f_fsid`, which XFS draws from the
  device number, so it serves only to reach a file's rows under other paths.
  It never keeps a version of a file reached through a folder replaced by a
  link, and checks a reindex again before it reads.
- Versions are optional (`big-search config set history false` starts no
  worker and no thread). A start from the saved folder list does not walk the
  catalogue to give every document its first version: that pass runs after a
  walking start (the first one included), on `big-search rescan`, on resume
  and after an inotify overflow. A document created while the service was
  stopped, or present when versions are turned on, gets its first version at
  the next rescan or its first heard save. One another program holds when its
  version is due is tried again every 3 seconds for a minute. Origin and
  browser downloads are optional the same way (`origin`,
  `origin-browser-history`).
- A recorded origin leaves with its file. When the watcher hears a file deleted
  or moved out of the watched folders and its path is still vacant 5 seconds
  later, the record is deleted, so a new file under that name shows no origin;
  after a rename it follows the file. The wait keeps the record of a file an
  editor deletes and writes again. A file taken back from the trash has lost
  its origin, and one deleted while the service was stopped leaves its record.
- Extraction subprocesses get argv arrays, never `sh -c`. One that fails or
  reaches a limit leaves the file with the text it had written, and never stops
  the daemon; a hang is logged.
- The socket lives in `$XDG_RUNTIME_DIR`, mode `0600`, `AF_UNIX` only, same UID.
- No network, and logs carry paths and counts, never file contents.
- The systemd user unit (`packaging/big-search.service`) runs with
  `ProtectSystem=strict` and `ProtectHome=read-only`; `ReadWritePaths=` holds
  only the data folder (`~/.local/share/big-search`) and the socket folder
  (`%t/biglinux`), both created by `big-search-folders.service`, which the unit
  requires and starts after. A parser compromised by an indexed file must not be
  able to write user units, `.desktop` files or D-Bus service files that run
  outside it. Of the runtime directory it sees only that socket folder and the
  network shares GVfs mounts in `%t/gvfs` (`TemporaryFileSystem=`), so no other
  program's socket, a datagram one included. A share or a disk mounted after the start keeps the
  access it was mounted with: systemd makes read-only what is there when the
  unit starts. So the daemon also restricts itself, and the extractors it
  starts, with Landlock before its first thread: it creates, changes, renames
  and deletes files only in those two folders, the temporary folder and its
  cgroup, a disk mounted later included. A link inside the data folder that
  leads out of it is refused too. Modes, times and extended attributes on a
  disk mounted later stay open, which Landlock does not cover, and a kernel
  without it leaves a warning in the log. The unit also sets
  `ProtectControlGroups=private` (the daemon writes only its own delegated
  subtree), `NoNewPrivileges=yes`, `RestrictAddressFamilies=AF_UNIX`,
  `SystemCallFilter=@system-service` minus `@privileged @mount @reboot @swap
  @obsolete`, `connect` and `io_uring_setup` (no reaching the session bus or
  the user manager, which run commands outside it),
  `MemoryDenyWriteExecute=yes`, `RestrictNamespaces=yes`,
  `LockPersonality=yes` and `PrivateTmp=yes`.
- The daemon never writes `config.toml` or the user ignore file; the CLI seeds
  them.
