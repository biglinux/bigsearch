//! The grammar of the command line. An argument it does not know is refused by
//! name: read as a word to search for, a mistyped option would pass unnoticed.

use crate::color::ColorChoice;
use anyhow::Result;
use std::ffi::OsString;
use std::path::PathBuf;

/// A command line the program does not understand; it exits with status 2.
#[derive(Debug)]
pub(crate) struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (see `big-search --help`)", self.0)
    }
}

impl std::error::Error for UsageError {}

pub(crate) fn usage_error(message: impl Into<String>) -> anyhow::Error {
    UsageError(message.into()).into()
}

fn unknown_option(token: &str) -> anyhow::Error {
    usage_error(format!(
        "unknown option {token}; put `--` before text that starts with a dash"
    ))
}

fn is_option(token: &str) -> bool {
    token.len() > 1 && token.starts_with('-')
}

/// The arguments as text: the socket carries paths as JSON strings, so a name
/// that is not UTF-8 cannot be asked for.
pub(crate) fn text_arguments(args: impl Iterator<Item = OsString>) -> Result<Vec<String>> {
    args.map(|arg| {
        arg.into_string().map_err(|arg| {
            usage_error(format!(
                "this argument is not valid UTF-8: {}",
                arg.display()
            ))
        })
    })
    .collect()
}

/// Takes the color options out of `args`, which any command accepts before `--`.
pub(crate) fn take_color(args: Vec<String>) -> Result<(ColorChoice, Vec<String>)> {
    let mut choice = ColorChoice::Auto;
    let mut kept = Vec::with_capacity(args.len());
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--" => {
                kept.push(arg);
                kept.extend(args);
                break;
            }
            "--no-color" => {
                choice = ColorChoice::Never;
                continue;
            }
            "--color" => args.next(),
            _ => match arg.strip_prefix("--color=") {
                Some(value) => Some(value.to_owned()),
                None => {
                    kept.push(arg);
                    continue;
                }
            },
        };
        choice = match value.as_deref() {
            Some("auto") => ColorChoice::Auto,
            Some("always") => ColorChoice::Always,
            Some("never") => ColorChoice::Never,
            _ => return Err(usage_error("--color needs auto, always or never")),
        };
    }
    Ok((choice, kept))
}

/// Whether the arguments before a `--` ask for help.
pub(crate) fn asks_for_help(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "-h" || arg == "--help")
}

/// The operands of a command that takes no option. After `--` one may start
/// with a dash.
pub(crate) fn operands(tokens: &[String]) -> Result<Vec<&str>> {
    let mut operands = Vec::with_capacity(tokens.len());
    let mut tokens = tokens.iter().map(String::as_str);
    while let Some(token) = tokens.next() {
        if token == "--" {
            operands.extend(tokens);
            break;
        }
        if is_option(token) {
            return Err(unknown_option(token));
        }
        operands.push(token);
    }
    Ok(operands)
}

/// Refuses the operands of a command that takes none.
pub(crate) fn no_operands(command: &str, tokens: &[String]) -> Result<()> {
    match operands(tokens)?.first() {
        None => Ok(()),
        Some(extra) => Err(usage_error(format!(
            "`big-search {command}` takes no argument: {extra}"
        ))),
    }
}

pub(crate) const SEARCH_OPTIONS: &[&str] = &[
    "-n", "--limit", "--under", "-e", "--ext", "-p", "--pages", "--origin", "-0", "--null",
];
pub(crate) const LIST_OPTIONS: &[&str] = &["-n", "--limit", "--under", "-0", "--null"];
pub(crate) const COUNT_OPTIONS: &[&str] = &["--under"];

/// The options of a search and its words, joined by spaces.
#[derive(Default)]
pub(crate) struct Search {
    pub(crate) limit: Option<usize>,
    pub(crate) pages: bool,
    pub(crate) include_origin: bool,
    /// Paths alone, unescaped, each ended by a NUL.
    pub(crate) null: bool,
    pub(crate) under: Option<String>,
    pub(crate) ext: Vec<String>,
    pub(crate) query: String,
}

/// Reads a search out of `tokens`, with the options in `accepted`. An option's
/// value is the next argument or follows a `=`.
pub(crate) fn parse_search(tokens: &[String], accepted: &[&str]) -> Result<Search> {
    let mut search = Search::default();
    let mut words: Vec<&str> = Vec::new();
    let mut tokens = tokens.iter().map(String::as_str);
    while let Some(token) = tokens.next() {
        if token == "--" {
            words.extend(tokens);
            break;
        }
        if !is_option(token) {
            words.push(token);
            continue;
        }
        let (option, inline) = match token.split_once('=') {
            Some((option, value)) if option.starts_with("--") => (option, Some(value)),
            _ => (token, None),
        };
        if !accepted.contains(&option) {
            return Err(unknown_option(token));
        }
        let mut value = |what: &str| {
            inline
                .or_else(|| tokens.next())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| usage_error(format!("{option} needs {what}")))
        };
        match option {
            "-n" | "--limit" => {
                let count = value("a number")?;
                let count = count
                    .parse()
                    .map_err(|_| usage_error(format!("{option} needs a number, not {count}")))?;
                search.limit = Some(count);
            }
            "--under" => search.under = Some(folder_from_cwd(value("a folder")?)),
            "-e" | "--ext" => {
                let extension = value("an extension")?;
                search
                    .ext
                    .push(extension.trim_start_matches('.').to_ascii_lowercase());
            }
            _ if inline.is_some() => {
                return Err(usage_error(format!("{option} takes no value")));
            }
            "-p" | "--pages" => search.pages = true,
            "--origin" => search.include_origin = true,
            "-0" | "--null" => search.null = true,
            _ => return Err(unknown_option(token)),
        }
    }
    if search.null && (search.pages || search.include_origin) {
        return Err(usage_error(
            "--null prints paths alone, without --pages or --origin",
        ));
    }
    search.query = words.join(" ");
    Ok(search)
}

/// `dir` as an absolute folder, `..` dropping the component before it as `cd`
/// does. Lexical, so the folder of an unplugged disk still names its entries.
fn folder_from_cwd(dir: &str) -> String {
    // No working directory, or one whose name is not UTF-8: as typed.
    let Ok(absolute) = std::path::absolute(dir) else {
        return dir.to_owned();
    };
    let mut folder = PathBuf::new();
    for part in absolute.components() {
        if part == std::path::Component::ParentDir {
            folder.pop();
        } else {
            folder.push(part);
        }
    }
    folder
        .into_os_string()
        .into_string()
        .unwrap_or_else(|_| dir.to_owned())
}

/// `path` as an absolute one, since the service has a working directory of its
/// own. A `..` stays, for the service to refuse.
pub(crate) fn path_from_cwd(path: &str) -> String {
    std::path::absolute(path)
        .ok()
        .and_then(|absolute| absolute.into_os_string().into_string().ok())
        // No working directory, or one whose name is not UTF-8: as typed.
        .unwrap_or_else(|| path.to_owned())
}
