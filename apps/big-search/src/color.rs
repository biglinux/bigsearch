//! Color in the program's own output, never in a file name it prints.

use std::io::IsTerminal;
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub(crate) enum ColorChoice {
    Auto,
    Always,
    Never,
}

struct Colored {
    stdout: bool,
    stderr: bool,
}

static COLORED: OnceLock<Colored> = OnceLock::new();

/// Settles which streams get color; until then none does.
pub(crate) fn choose(choice: ColorChoice) {
    let colored = |terminal: bool| match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => wanted_by_environment().unwrap_or(terminal),
    };
    COLORED.get_or_init(|| Colored {
        stdout: colored(std::io::stdout().is_terminal()),
        stderr: colored(std::io::stderr().is_terminal()),
    });
}

/// What `NO_COLOR`, `CLICOLOR_FORCE` and `CLICOLOR` ask for, in that order;
/// `None` leaves it to the terminal.
fn wanted_by_environment() -> Option<bool> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if set("NO_COLOR").is_some() {
        Some(false)
    } else if set("CLICOLOR_FORCE").is_some_and(|value| value != "0") {
        Some(true)
    } else if set("CLICOLOR").is_some_and(|value| value == "0") {
        Some(false)
    } else {
        None
    }
}

fn paint(text: &str, code: &str) -> String {
    painted(text, code, COLORED.get().is_some_and(|on| on.stdout))
}

fn painted(text: &str, code: &str, colored: bool) -> String {
    if colored {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub(crate) fn bold(text: &str) -> String {
    paint(text, "1")
}

pub(crate) fn dim(text: &str) -> String {
    paint(text, "2")
}

pub(crate) fn cyan(text: &str) -> String {
    paint(text, "36")
}

pub(crate) fn green(text: &str) -> String {
    paint(text, "32")
}

pub(crate) fn yellow(text: &str) -> String {
    paint(text, "33")
}

/// Prints a note beside the results, on stderr.
pub(crate) fn print_note(text: &str) {
    let colored = COLORED.get().is_some_and(|on| on.stderr);
    eprintln!("{}", painted(text, "2", colored));
}

/// Prints a help text: its first line in bold, its headings in color.
pub(crate) fn print_help(text: &str) {
    for (number, line) in text.lines().enumerate() {
        if number == 0 {
            println!("{}", bold(line));
        } else if line.ends_with(':') && !line.starts_with(' ') {
            println!("{}", cyan(line));
        } else {
            println!("{line}");
        }
    }
}
