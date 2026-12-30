//! `big-docinfo`: suggests a name for a document from what it says, and renames the
//! file when asked.
//!
//! Text comes out of the file the way the search service extracts it, with the same
//! limits; the service need not be running. `rename` never replaces an existing file.

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use big_docinfo::{DocInfo, Hints, analyze};
use gettextrs::{gettext, pgettext};

const USAGE: &str = "usage: big-docinfo [--json | --name] FILE | big-docinfo rename FILE NAME";
/// Longest file name most Linux file systems accept, in bytes.
const NAME_MAX: usize = 255;

const LOCALE_DIR: &str = "/usr/share/locale";

fn main() -> ExitCode {
    // SAFETY: called once, before any thread exists that could read the locale.
    unsafe { gettextrs::setlocale(gettextrs::LocaleCategory::LcAll, "") };
    // Without a catalog every message stays in English, the source language.
    let _ = gettextrs::bindtextdomain("big-docinfo", LOCALE_DIR);
    let _ = gettextrs::textdomain("big-docinfo");
    // An error is one sentence for the person reading the dialog: the cause and what to
    // do, without a path or an error chain.
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    // A file name is bytes: one from an old FAT stick may not be UTF-8.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd, file, name] if cmd == "rename" => {
            let Some(name) = name.to_str() else {
                bail!(gettext(
                    "This name has characters a file name cannot hold. Choose another name."
                ));
            };
            rename(Path::new(file), name)?;
        }
        [flag, file] if flag == "--json" => describe(Path::new(file), Output::Json)?,
        [flag, file] if flag == "--name" => describe(Path::new(file), Output::Name)?,
        [file] if file.as_bytes().first() != Some(&b'-') => {
            describe(Path::new(file), Output::Text)?;
        }
        _ => {
            eprintln!("{USAGE}");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

enum Output {
    Text,
    Json,
    Name,
}

fn describe(path: &Path, output: Output) -> Result<()> {
    let Some(file) = big_search::extract::described(path) else {
        // Extraction gives no cause: opening the file tells an unreadable one from a
        // type without text. A FIFO is not opened, which would wait for its writer.
        let opened = std::fs::metadata(path).and_then(|found| {
            if found.is_file() {
                std::fs::File::open(path)?;
            }
            Ok(())
        });
        bail!(match opened {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                gettext("This file is no longer there: it was moved or deleted.")
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                gettext("You do not have permission to read this file.")
            }
            Err(_) => gettext("This file could not be read."),
            Ok(()) => gettext(
                "This file has no readable text: its type is not supported, or it is a scanned PDF.",
            ),
        });
    };
    let ext = extension(path);
    let hints = Hints {
        declared_title: file.declared_title.as_deref(),
        prominent: &file.prominent,
    };
    let analysis = analyze(&file.text, ext, &hints);
    let kept = analysis.suggested_name.is_none();
    let free = match &analysis.suggested_name {
        Some(name) => free_name(path, name, ext),
        None => path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
    };
    match output {
        Output::Json => {
            let value = serde_json::json!({
                "kind": analysis.kind,
                "date": analysis.date,
                "entity": analysis.entity,
                "title": analysis.title,
                "highlights": analysis.highlights,
                "suggested_name": analysis.suggested_name,
                "free_name": free,
                "kept_name": kept,
            });
            println!("{value}");
        }
        Output::Name => println!("{free}"),
        Output::Text => print_report(&analysis, &free, kept),
    }
    Ok(())
}

/// The analysis as the dialog shows it, one translated field a line.
fn print_report(analysis: &DocInfo, free: &str, kept: bool) {
    let show = |label: &str, value: Option<&str>| {
        println!(
            "{label}: {}",
            big_search::terminal_text(value.unwrap_or("—"))
        );
    };
    show(
        &pgettext("document field", "Kind"),
        analysis.kind.map(kind_label).as_deref(),
    );
    show(
        &pgettext("document field", "Date"),
        analysis.date.as_deref(),
    );
    show(
        &pgettext("document field", "Entity"),
        analysis.entity.as_deref(),
    );
    show(
        &pgettext("document field", "Title"),
        analysis.title.as_deref(),
    );
    if kept {
        println!(
            "{}",
            gettext("No kind or title found in this document; the current name stays.")
        );
    }
    show(&pgettext("document field", "Name"), Some(free));
}

/// How a kind reads in the dialog.
fn kind_label(kind: &str) -> String {
    match kind {
        "nota_fiscal" => pgettext("document kind", "Invoice"),
        "recibo" => pgettext("document kind", "Receipt"),
        "fatura_boleto" => pgettext("document kind", "Bill or payment slip"),
        "extrato" => pgettext("document kind", "Statement"),
        "contrato" => pgettext("document kind", "Contract"),
        "ata" => pgettext("document kind", "Minutes"),
        "ato_normativo" => pgettext("document kind", "Law, decree or ordinance"),
        "edital" => pgettext("document kind", "Public notice"),
        "parecer" => pgettext("document kind", "Opinion or expert report"),
        "relatorio" => pgettext("document kind", "Report"),
        "oficio_carta" => pgettext("document kind", "Official letter or letter"),
        "email" => pgettext("document kind", "Email"),
        "declaracao_certidao" => pgettext("document kind", "Declaration or certificate"),
        "curriculo" => pgettext("document kind", "Résumé"),
        "manual" => pgettext("document kind", "Manual"),
        "artigo" => pgettext("document kind", "Article"),
        "orcamento" => pgettext("document kind", "Quote"),
        "anotacoes" => pgettext("document kind", "Notes"),
        "saude" => pgettext("document kind", "Health document"),
        other => other.to_owned(),
    }
}

fn extension(path: &Path) -> &str {
    path.extension().and_then(|e| e.to_str()).unwrap_or("")
}

/// `name` if no other file in the folder has it, else `name (2)`, `name (3)`…
/// before the extension, as the file manager numbers copies.
fn free_name(path: &Path, name: &str, ext: &str) -> String {
    let dir = path.parent().unwrap_or(Path::new("."));
    let taken = |candidate: &str| {
        let target = dir.join(candidate);
        target.exists() && !same_file(&target, path)
    };
    if !taken(name) {
        return name.to_owned();
    }
    let stem = name
        .strip_suffix(&format!(".{ext}"))
        .filter(|_| !ext.is_empty())
        .unwrap_or(name);
    let dotted = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    (2..1000)
        .map(|n| format!("{stem} ({n}){dotted}"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| name.to_owned())
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// Renames `path` to `name` in the same folder, adding back an extension the new name
/// lost. An existing file is never replaced.
fn rename(path: &Path, name: &str) -> Result<()> {
    // The dialog shows a name that stays with its control characters escaped.
    let current = path.file_name().unwrap_or_default().to_string_lossy();
    if name == big_search::terminal_text(&current) {
        return Ok(());
    }
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        bail!(
            // Translators: keep {name} as written; it is the name the person typed.
            gettext("“{name}” cannot be a file name. Use a name without slashes.")
                .replace("{name}", name)
        );
    }
    let ext = extension(path);
    let mut name = name.to_owned();
    if !ext.is_empty()
        && !name
            .to_lowercase()
            .ends_with(&format!(".{}", ext.to_lowercase()))
    {
        name = format!("{name}.{ext}");
    }
    if name.len() > NAME_MAX {
        bail!(gettext("This name is too long. Use a shorter name."));
    }
    let target: PathBuf = path.parent().unwrap_or(Path::new(".")).join(&name);
    if same_file(&target, path) {
        return Ok(());
    }
    rename_noreplace(path, &target, &name)?;
    println!("{}", target.display());
    Ok(())
}

fn rename_noreplace(from: &Path, to: &Path, name: &str) -> Result<()> {
    let c_from = CString::new(from.as_os_str().as_bytes())?;
    let c_to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call, and
    // AT_FDCWD makes relative paths resolve exactly as `std::fs` would.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            c_from.as_ptr(),
            libc::AT_FDCWD,
            c_to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) => {
            bail!(
                gettext(
                    // Translators: keep {name} as written; it is the name the person typed.
                    "A file named “{name}” already exists in this folder. Choose another name."
                )
                .replace("{name}", name)
            )
        }
        // File systems without RENAME_NOREPLACE: a hard link also refuses to replace,
        // then the old name goes. Where links are impossible too, the rename is
        // refused.
        Some(libc::EINVAL | libc::ENOSYS) => {
            std::fs::hard_link(from, to).with_context(|| {
                gettext("This disk cannot rename without risking another file. Rename it in the file manager.")
            })?;
            std::fs::remove_file(from)?;
            Ok(())
        }
        // Translators: keep {error} as written; the system fills in why.
        _ => bail!(gettext("Could not rename: {error}.").replace("{error}", &err.to_string())),
    }
}
