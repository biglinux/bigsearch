# big-docinfo

Reads a document and suggests a file name from what it says: its kind, date,
entity and title. The Dolphin action "Suggest a name…" (`packaging/suggest-name`)
shows the suggestion and renames the file only when the person confirms.

```sh
big-docinfo FILE                # what it found, one field per line, then the name
big-docinfo --name FILE         # only the suggested name, free in that folder
big-docinfo --json FILE         # kind, date, entity, title, highlights,
                                # suggested_name, free_name, kept_name
big-docinfo rename FILE NAME    # rename, keeping the extension; never replaces a file
```

`free_name` is the suggestion with ` (2)`, ` (3)`… added when the folder
already holds that name. When the document says too little, `suggested_name` is
null, `kept_name` is true and `free_name` is the current name. `rename` refuses
a name that holds a path, and the names `.` and `..`.

| Exit status | Meaning |
|---|---|
| 0 | done |
| 1 | the file has no readable text, the rename was refused, or another error; the message says which |
| 2 | the arguments name no command |

Messages, report labels and the Dolphin action follow the desktop language
through gettext (domain `big-docinfo`, catalogs in `po/`). After changing a
message, run `po/update.sh` to refresh `po/big-docinfo.pot` and merge it into
every catalog.
