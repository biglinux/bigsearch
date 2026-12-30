//! The `config` subcommand: inspect and edit config.toml from the CLI.
//! A child module of `main.rs`; `use super::*` supplies its imports and helpers.

use super::*;

/// Printed after a change to the file the service reads only when it starts.
const APPLY_HINT: &str = "The service applies it when it restarts, which big-search-config.path does on its own; otherwise run `systemctl --user restart big-search`, or `big-search reindex` while it is stopped. Files already indexed are read again under the new setting only after `big-search rebuild`.";

/// `config`: inspect and modify the documented config.toml without requiring a text editor.
pub(super) fn cmd_config(tokens: &[String]) -> Result<()> {
    // Only commands that write seed the template: a new file restarts the
    // service through big-search-config.path.
    match tokens.first().map(String::as_str) {
        None | Some("-h") | Some("--help") => {
            print_config_help();
            Ok(())
        }
        Some("path") => {
            // Asked before an edit: the documented template is what opens.
            settings::seed_config_template();
            println!("{}", config::config_file().display());
            Ok(())
        }
        Some("show") => cmd_config_show(),
        Some("set") => {
            if tokens.len() != 3 {
                print_config_help();
                anyhow::bail!("usage: config set KEY VALUE");
            }
            set_config_key(&tokens[1], &tokens[2])?;
            println!("{} {} = {}", green("set"), tokens[1], tokens[2]);
            println!("{}", dim(APPLY_HINT));
            Ok(())
        }
        Some("preset") => {
            if tokens.len() != 2 {
                print_config_help();
                anyhow::bail!("usage: config preset names-only|low-memory|balanced|complete");
            }
            apply_config_preset(&tokens[1])?;
            println!("{} preset {}", green("applied"), tokens[1]);
            println!("{}", dim(APPLY_HINT));
            Ok(())
        }
        Some(other) => {
            print_config_help();
            anyhow::bail!("unknown config command: {other}")
        }
    }
}

pub(super) fn print_config_help() {
    let title = bold("big-search config");
    println!(
        "{title}\n\n{}\n  config show\n  config path\n  config set names-only|content|metadata|follow-symlinks true|false\n  config set content-index-mode auto|basic|freqs   (also content-mode)\n  config set extract-max-mb N   (0 = automatic)\n  config set text-max-mb|pdf-max-mb N   (0 = no limit)\n  config set office-max-mb N   (0 = automatic; also content-max-mb)\n  config set pdf-timeout-secs N\n  config set content-cooldown-secs N   (also cooldown-secs)\n  config set symlink-policy personal-local|local-exact\n  config set history|origin|origin-browser-history true|false   (earlier versions, where files came from, the browsers' download lists)\n  config preset names-only|low-memory|balanced|complete\n\n{}\n  names-only     smallest index: names and paths only\n  low-memory     content on, Basic postings, conservative caps\n  balanced       automatic: Basic when the service may use below 6 GiB, Freqs above\n  complete       Freqs and a larger extraction cap\n",
        cyan("Usage:"),
        cyan("Profiles:"),
    );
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
pub(super) fn cmd_config_show() -> Result<()> {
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
    Ok(())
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

pub(super) fn format_bytes(bytes: u64) -> String {
    if bytes >= (1 << 30) {
        format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= (1 << 20) {
        format!("{} MiB", bytes / (1 << 20))
    } else {
        format!("{bytes} bytes")
    }
}

pub(super) fn input_cap_label(bytes: u64) -> String {
    if bytes == 0 {
        "no input limit".to_string()
    } else {
        format!("{} MiB", bytes / (1 << 20))
    }
}

pub(super) fn set_config_key(key: &str, value: &str) -> Result<()> {
    let normalized = key.replace('_', "-").to_ascii_lowercase();
    match normalized.as_str() {
        "names-only" => set_default_config_value("names_only", parse_bool_value(value)?),
        "content" => set_default_config_value("content", parse_bool_value(value)?),
        "metadata" => set_default_config_value("metadata", parse_bool_value(value)?),
        "follow-symlinks" => set_default_config_value("follow_symlinks", parse_bool_value(value)?),
        "content-index-mode" | "content-mode" => {
            let Some(mode) = settings::ContentIndexMode::parse(value) else {
                anyhow::bail!("content-index-mode must be auto, basic, or freqs");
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
            _ => anyhow::bail!("symlink-policy must be personal-local or local-exact"),
        },
        _ => anyhow::bail!("unknown config key: {key}"),
    }
}

/// The literal to write for a yes/no setting.
///
/// A literal, not a parsed value: what goes into the file is text, and building
/// a `toml::Value` only to print it again would need a TOML parser here.
pub(super) fn parse_bool_value(value: &str) -> Result<String> {
    match settings::parse_bool(value) {
        Some(value) => Ok(value.to_string()),
        None => anyhow::bail!("expected boolean: true|false"),
    }
}

pub(super) fn parse_integer_value(value: &str) -> Result<String> {
    let parsed = value.parse::<i64>().context("integer config value")?;
    if parsed < 0 {
        anyhow::bail!("value must be >= 0");
    }
    Ok(parsed.to_string())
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

pub(super) fn set_default_config_value(key: &str, literal: String) -> Result<()> {
    set_default_config_literals(&[(key, literal)])
}

/// Apply one of the named profiles, defined in `big-search-config` and shared
/// with the settings window.
pub(super) fn apply_config_preset(name: &str) -> Result<()> {
    let Some(preset) = big_search_config::Preset::parse(name) else {
        anyhow::bail!("unknown preset: {name}");
    };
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
pub(super) fn set_default_config_literals(values: &[(&str, String)]) -> Result<()> {
    settings::seed_config_template();
    let pairs: Vec<(&str, &str)> = values
        .iter()
        .map(|(key, literal)| (*key, literal.as_str()))
        .collect();
    big_search_config::set_defaults(&pairs)
        .with_context(|| format!("write {}", config::config_file().display()))
}
