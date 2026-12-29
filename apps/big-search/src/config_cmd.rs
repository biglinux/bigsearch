//! The `config` subcommand: inspect and edit config.toml from the CLI.

use crate::arguments::{operands, usage_error};
use crate::color::{bold, dim, green, yellow};
use anyhow::{Context, Result};
use big_search::{config, index, settings, terminal_text};
use big_search_config::string_literal;

/// Printed after a change to the file the service reads only when it starts.
const APPLY_HINT: &str = "The service applies it when it restarts, which big-search-config.path does on its own; otherwise run `systemctl --user restart big-search`, or `big-search reindex` while it is stopped. Files already indexed are read again under the new setting only after `big-search rebuild`.";

pub(crate) const USAGE: &str = "\
big-search config

Usage:
  config show
  config path
  config set names-only|content|metadata|follow-symlinks true|false
  config set content-index-mode auto|basic|freqs
  config set extract-max-mb N   (0 = automatic)
  config set text-max-mb|pdf-max-mb N   (0 = no limit)
  config set office-max-mb N   (0 = automatic)
  config set pdf-timeout-secs N
  config set content-cooldown-secs N
  config set symlink-policy personal-local|local-exact
  config set history|origin|origin-browser-history true|false   (earlier versions, where files came from, the download lists of Chromium-based browsers)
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
            seed_template()?;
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

/// Every setting in force, as the file writes it, so a line can be copied into
/// it; what the file does not say follows in a comment.
fn cmd_config_show() {
    let big_search_config::SearchConfig {
        defaults,
        origin,
        history,
        ..
    } = settings::in_force();
    let memory = |bytes: Option<u64>| bytes.map_or_else(|| "unknown".to_owned(), format_bytes);
    println!(
        "{} {}",
        bold("Configuration file:"),
        config::config_file().display()
    );
    println!(
        "{} {}, sized for {} here; the service sizes by its own limit and variables",
        bold("Memory:"),
        memory(settings::total_memory_bytes()),
        memory(settings::effective_memory_bytes()),
    );
    let variables: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with("BIG_SEARCH_"))
        .collect();
    if !variables.is_empty() {
        println!("{} {}", bold("Variables set here:"), variables.join(", "));
    }
    print_defaults(&defaults);

    let big_search_config::Origin {
        enabled,
        browser_history,
    } = origin;
    print_table("[origin]");
    print_setting("enabled", enabled, "");
    print_setting("browser_history", browser_history, "");

    let big_search_config::FileHistory {
        enabled,
        keep_versions,
        keep_days,
        max_total_gib,
        skip_git_repositories,
        respect_gitignore,
    } = history;
    print_table("[history]");
    print_setting("enabled", enabled, "");
    print_setting("keep_versions", keep_versions, "");
    print_setting("keep_days", keep_days, "");
    let budget = if max_total_gib == 0 {
        "a twentieth of the disk, at most 10 GiB"
    } else {
        ""
    };
    print_setting("max_total_gib", max_total_gib, budget);
    print_setting("skip_git_repositories", skip_git_repositories, "");
    print_setting("respect_gitignore", respect_gitignore, "");

    for source in settings::sources().all() {
        print_table("[[source]]");
        print_setting("path", string_literal(&source.path.to_string_lossy()), "");
        print_setting("name", string_literal(&source.name), "");
        print_setting("content", source.content, "");
        print_setting("metadata", source.metadata, "");
        print_setting("removable", source.removable, "");
        print_setting("network", source.network, "");
    }
    for fault in settings::faults() {
        println!("\n{} {}", yellow("Problem:"), terminal_text(fault));
    }
}

fn print_defaults(defaults: &big_search_config::Defaults) {
    let &big_search_config::Defaults {
        content,
        metadata,
        names_only,
        content_index_mode,
        extract_max_mb,
        text_max_mb,
        office_max_mb,
        pdf_max_mb,
        pdf_timeout_secs,
        content_cooldown_secs,
        follow_symlinks,
        symlink_policy,
    } = defaults;
    let automatic = |set: u64, bytes: u64| {
        if set == 0 {
            format!("{} here", format_bytes(bytes))
        } else {
            String::new()
        }
    };
    let unlimited = |set: u64| if set == 0 { "no limit" } else { "" };
    print_table("[defaults]");
    print_setting("content", content, "");
    print_setting("metadata", metadata, "");
    print_setting("names_only", names_only, "");
    print_setting(
        "content_index_mode",
        string_literal(content_index_mode.as_str()),
        &content_index_detail(),
    );
    print_setting(
        "extract_max_mb",
        extract_max_mb,
        &automatic(extract_max_mb, settings::extract_max_bytes() as u64),
    );
    print_setting("text_max_mb", text_max_mb, unlimited(text_max_mb));
    print_setting(
        "office_max_mb",
        office_max_mb,
        &automatic(office_max_mb, settings::office_max_input_bytes()),
    );
    print_setting("pdf_max_mb", pdf_max_mb, unlimited(pdf_max_mb));
    print_setting("pdf_timeout_secs", pdf_timeout_secs, "");
    print_setting("content_cooldown_secs", content_cooldown_secs, "");
    print_setting("follow_symlinks", follow_symlinks, "");
    print_setting(
        "symlink_policy",
        string_literal(symlink_policy.as_str()),
        "",
    );
}

fn print_table(header: &str) {
    println!("\n{}", bold(header));
}

fn print_setting(key: &str, value: impl std::fmt::Display, note: &str) {
    if note.is_empty() {
        println!("{key} = {value}");
    } else {
        println!("{key} = {value}  {}", dim(&format!("# {note}")));
    }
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

fn set_config_key(key: &str, value: &str) -> Result<()> {
    let normalized = key.replace('_', "-").to_ascii_lowercase();
    match normalized.as_str() {
        "names-only" => set_default_config_value("names_only", parse_bool_value(value)?),
        "content" => set_default_config_value("content", parse_bool_value(value)?),
        "metadata" => set_default_config_value("metadata", parse_bool_value(value)?),
        "follow-symlinks" => set_default_config_value("follow_symlinks", parse_bool_value(value)?),
        "content-index-mode" => {
            if settings::ContentIndexMode::parse(value).is_none() {
                return Err(usage_error(
                    "content-index-mode must be auto, basic or freqs",
                ));
            }
            set_default_config_value("content_index_mode", string_literal(value))
        }
        "extract-max-mb" => set_default_config_value("extract_max_mb", parse_integer_value(value)?),
        "text-max-mb" => set_default_config_value("text_max_mb", parse_integer_value(value)?),
        "office-max-mb" => set_default_config_value("office_max_mb", parse_integer_value(value)?),
        "pdf-max-mb" => set_default_config_value("pdf_max_mb", parse_integer_value(value)?),
        "pdf-timeout-secs" => {
            set_default_config_value("pdf_timeout_secs", parse_integer_value(value)?)
        }
        "content-cooldown-secs" => {
            set_default_config_value("content_cooldown_secs", parse_integer_value(value)?)
        }
        "history" => set_table_flag(big_search_config::set_history, "enabled", value),
        "origin" => set_table_flag(big_search_config::set_origin, "enabled", value),
        "origin-browser-history" => {
            set_table_flag(big_search_config::set_origin, "browser_history", value)
        }
        "symlink-policy" => {
            if settings::SymlinkPolicy::parse(value).is_none() {
                return Err(usage_error(
                    "symlink-policy must be personal-local or local-exact",
                ));
            }
            set_default_config_value("symlink_policy", string_literal(value))
        }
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

/// The documented file, written before the first change so the change lands in it.
fn seed_template() -> Result<()> {
    settings::seed_config_template()
        .with_context(|| format!("write {}", config::config_file().display()))
}

/// Write a yes/no key into the `[history]` or `[origin]` table of the file.
fn set_table_flag(
    write: fn(&[(&str, &str)]) -> std::io::Result<()>,
    key: &str,
    value: &str,
) -> Result<()> {
    let literal = parse_bool_value(value)?;
    seed_template()?;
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
    seed_template()?;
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
    seed_template()?;
    let pairs: Vec<(&str, &str)> = values
        .iter()
        .map(|(key, literal)| (*key, literal.as_str()))
        .collect();
    big_search_config::set_defaults(&pairs)
        .with_context(|| format!("write {}", config::config_file().display()))
}
