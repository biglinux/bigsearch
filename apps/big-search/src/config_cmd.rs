//! The `config` subcommand: inspect and edit config.toml from the CLI.

use crate::arguments::{operands, usage_error};
use crate::color::{bold, dim, green, yellow};
use anyhow::{Context, Result};
use big_search::{config, index, settings, terminal_text};

/// Printed after a change to the file the service reads only when it starts.
const APPLY_HINT: &str = "The service applies it when it restarts, which big-search-config.path does on its own; otherwise run `systemctl --user restart big-search`, or `big-search reindex` while it is stopped. Files already indexed are read again under the new setting only after `big-search rebuild`.";

pub(crate) const USAGE: &str = "\
big-search config

Usage:
  config show
  config path
  config set names-only|content|metadata|follow-symlinks true|false
  config set content-index-mode auto|basic|freqs   (also content-mode)
  config set extract-max-mb N   (0 = automatic)
  config set text-max-mb|pdf-max-mb N   (0 = no limit)
  config set office-max-mb N   (0 = automatic; also content-max-mb)
  config set pdf-timeout-secs N
  config set content-cooldown-secs N   (also cooldown-secs)
  config set symlink-policy personal-local|local-exact
  config set history|origin|origin-browser-history true|false   (earlier versions, where files came from, the browsers' download lists)
  config preset names-only|low-memory|balanced|complete

Profiles:
  names-only     smallest index: names and paths only
  low-memory     content on, Basic postings, conservative caps
  balanced       automatic: Basic when the service may use below 6 GiB, Freqs above
  complete       Freqs and a larger extraction cap";

/// `config`: inspect and change config.toml without a text editor. Only what
/// writes a setting or names the file seeds the template: a new file restarts
/// the service through big-search-config.path.
pub(crate) fn cmd_config(tokens: &[String]) -> Result<()> {
    match operands(tokens)?.as_slice() {
        [] => crate::color::print_help(USAGE),
        ["path"] => {
            settings::seed_config_template();
            println!("{}", config::config_file().display());
        }
        ["show"] => cmd_config_show(),
        ["set", key, value] => {
            set_config_key(key, value)?;
            println!("{} {key} = {value}", green("set"));
            println!("{}", dim(APPLY_HINT));
        }
        ["preset", name] => {
            apply_config_preset(name)?;
            println!("{} preset {name}", green("applied"));
            println!("{}", dim(APPLY_HINT));
        }
        ["set", ..] => return Err(usage_error("usage: big-search config set KEY VALUE")),
        ["preset", ..] => {
            return Err(usage_error(
                "usage: big-search config preset names-only|low-memory|balanced|complete",
            ));
        }
        ["path" | "show", ..] => {
            return Err(usage_error(
                "`config path` and `config show` take no argument",
            ));
        }
        [other, ..] => return Err(usage_error(format!("unknown config command: {other}"))),
    }
    Ok(())
}

/// The choices in the file this build does not know, which read as defaults.
fn print_unknown_choices() {
    match std::fs::read_to_string(config::config_file()) {
        Ok(text) => {
            for choice in big_search_config::unknown_choices(&text) {
                println!(
                    "{} {} is not a known value; read as the default",
                    yellow("Unknown:"),
                    terminal_text(&choice)
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => println!("{} {error}", yellow("Unreadable:")),
    }
}

// shape: declares a view: one line per effective setting.
fn cmd_config_show() {
    let requested = settings::content_index_mode().as_str();
    let effective = content_index_detail();
    let ram = settings::total_memory_bytes()
        .map(format_bytes)
        .unwrap_or_else(|| "unknown".to_string());
    let profile = if settings::names_only() {
        yellow("names only")
    } else {
        green("names and content")
    };
    println!(
        "{} {}",
        bold("Configuration file:"),
        config::config_file().display()
    );
    println!("{} {ram}", bold("Total RAM:"));
    let capacity = settings::effective_memory_bytes()
        .map(format_bytes)
        .unwrap_or_else(|| "unknown (conservative limits)".to_owned());
    println!(
        "{} {capacity} here; the service sizes by its own memory limit",
        bold("Memory sized for:")
    );
    println!("{} {profile}", bold("Effective profile:"));
    println!(
        "{} requested={requested}, effective={effective}",
        bold("Content index mode:"),
    );
    println!(
        "{} {}",
        bold("Text kept per file:"),
        settings::extract_max_mb_label()
    );
    println!(
        "{} {}",
        bold("Text input limit:"),
        input_cap_label(settings::text_max_input_bytes())
    );
    println!(
        "{} {}",
        bold("Office input limit:"),
        input_cap_label(settings::office_max_input_bytes())
    );
    println!(
        "{} {}",
        bold("PDF input limit:"),
        input_cap_label(settings::pdf_max_input_bytes())
    );
    println!("{} {}s", bold("PDF timeout:"), settings::pdf_timeout_secs());
    println!(
        "{} BIG_SEARCH_* variables override these; DESIGN.md lists them",
        bold("Environment:"),
    );
    print_unknown_choices();
}

/// The posting detail the content index on disk holds, which `auto` keeps
/// whatever this shell's memory would choose; when there is none to reuse,
/// the detail a new one would get.
fn content_index_detail() -> String {
    let dir = config::content_index_dir();
    if !dir.join("meta.json").exists() {
        return new_content_index_detail();
    }
    match index::open_read_only(&dir) {
        Ok(content_index) => match index::stored_content_mode(&content_index) {
            Some(mode) => format!("{}, from the content index on disk", mode.as_str()),
            None => new_content_index_detail(),
        },
        Err(error) => format!("unknown, the content index is unreadable: {error:#}"),
    }
}

fn new_content_index_detail() -> String {
    format!(
        "{} for a new content index",
        settings::resolved_content_index_mode().as_str()
    )
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes >= (1 << 30) {
        format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= (1 << 20) {
        format!("{} MiB", bytes / (1 << 20))
    } else {
        format!("{bytes} bytes")
    }
}

fn input_cap_label(bytes: u64) -> String {
    if bytes == 0 {
        "no input limit".to_string()
    } else {
        format!("{} MiB", bytes / (1 << 20))
    }
}

fn set_config_key(key: &str, value: &str) -> Result<()> {
    let normalized = key.replace('_', "-").to_ascii_lowercase();
    match normalized.as_str() {
        "names-only" => set_default_config_value("names_only", parse_bool_value(value)?),
        "content" => set_default_config_value("content", parse_bool_value(value)?),
        "metadata" => set_default_config_value("metadata", parse_bool_value(value)?),
        "follow-symlinks" => set_default_config_value("follow_symlinks", parse_bool_value(value)?),
        "content-index-mode" | "content-mode" => {
            let Some(mode) = settings::ContentIndexMode::parse(value) else {
                return Err(usage_error(
                    "content-index-mode must be auto, basic, or freqs",
                ));
            };
            set_default_config_value(
                "content_index_mode",
                big_search_config::string_literal(mode.as_str()),
            )
        }
        "extract-max-mb" => set_default_config_value("extract_max_mb", parse_integer_value(value)?),
        "text-max-mb" => set_default_config_value("text_max_mb", parse_integer_value(value)?),
        "office-max-mb" | "content-max-mb" => {
            set_default_config_value("office_max_mb", parse_integer_value(value)?)
        }
        "pdf-max-mb" => set_default_config_value("pdf_max_mb", parse_integer_value(value)?),
        "pdf-timeout-secs" => {
            set_default_config_value("pdf_timeout_secs", parse_integer_value(value)?)
        }
        "content-cooldown-secs" | "cooldown-secs" => {
            set_default_config_value("content_cooldown_secs", parse_integer_value(value)?)
        }
        "history" => set_table_flag(big_search_config::set_history, "enabled", value),
        "origin" => set_table_flag(big_search_config::set_origin, "enabled", value),
        "origin-browser-history" => {
            set_table_flag(big_search_config::set_origin, "browser_history", value)
        }
        "symlink-policy" => match value {
            "personal-local" | "local-exact" => {
                set_default_config_value("symlink_policy", big_search_config::string_literal(value))
            }
            _ => Err(usage_error(
                "symlink-policy must be personal-local or local-exact",
            )),
        },
        _ => Err(usage_error(format!("unknown config key: {key}"))),
    }
}

fn parse_bool_value(value: &str) -> Result<String> {
    settings::parse_bool(value)
        .map(|value| value.to_string())
        .ok_or_else(|| usage_error(format!("{value} is neither true nor false")))
}

fn parse_integer_value(value: &str) -> Result<String> {
    // The file keeps integers as TOML does, in 64 bits with a sign.
    value
        .parse::<i64>()
        .ok()
        .filter(|parsed| *parsed >= 0)
        .map(|parsed| parsed.to_string())
        .ok_or_else(|| usage_error(format!("{value} is not a whole number from 0 up")))
}

/// Write a yes/no key into the `[history]` or `[origin]` table of the file.
fn set_table_flag(
    write: fn(&[(&str, &str)]) -> std::io::Result<()>,
    key: &str,
    value: &str,
) -> Result<()> {
    let literal = parse_bool_value(value)?;
    settings::seed_config_template();
    write(&[(key, literal.as_str())])
        .with_context(|| format!("write {}", config::config_file().display()))
}

fn set_default_config_value(key: &str, literal: String) -> Result<()> {
    set_default_config_literals(&[(key, literal)])
}

/// Apply one of the named profiles, defined in `big-search-config` and shared
/// with the settings window.
fn apply_config_preset(name: &str) -> Result<()> {
    let preset = big_search_config::Preset::parse(name)
        .ok_or_else(|| usage_error(format!("unknown preset: {name}")))?;
    settings::seed_config_template();
    big_search_config::apply_preset(preset)
        .with_context(|| format!("write {}", config::config_file().display()))
}

/// Write settings into `[defaults]`, keeping the person's comments and layout.
///
/// The rewriting itself lives in `big-search-config`, which the desktop's
/// settings window uses too: one description of the file, so the two ways of
/// changing it cannot disagree about what a line means. That crate replaces
/// the file through a rename.
fn set_default_config_literals(values: &[(&str, String)]) -> Result<()> {
    settings::seed_config_template();
    let pairs: Vec<(&str, &str)> = values
        .iter()
        .map(|(key, literal)| (*key, literal.as_str()))
        .collect();
    big_search_config::set_defaults(&pairs)
        .with_context(|| format!("write {}", config::config_file().display()))
}
