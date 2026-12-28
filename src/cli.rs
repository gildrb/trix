use std::ffi::OsString;
use std::path::PathBuf;

use clap::{
    Arg, ArgAction, ArgMatches, Command, CommandFactory, FromArgMatches, Parser, Subcommand,
};
use serde_json::{Value, json};

use crate::{check_name, nixos, source::Source, terminal::Terminal};

#[derive(Parser)]
#[command(name = "trix", about, version)]
pub(crate) struct Cli {
    /// Fetch this branch from origin
    #[arg(long, global = true, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub(crate) branch: Option<String>,
    /// Show diagnostic information on stderr
    #[arg(long, global = true)]
    pub(crate) debug: bool,
    /// Select comma-separated top-level JSON fields
    #[arg(long, global = true, value_delimiter = ',', value_name = "LIST")]
    pub(crate) fields: Vec<String>,
    /// Select a NixOS or nix-darwin configuration
    #[arg(long, global = true, value_parser = host)]
    pub(crate) host: Option<String>,
    /// Print JSON without prompting or granting consent
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Disable terminal colors
    #[arg(long, global = true)]
    pub(crate) no_color: bool,
    /// Disable prompts; false allows prompts on a TTY
    #[arg(long, global = true, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub(crate) non_interactive: Option<bool>,
    /// Use the Git checkout containing the flake
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) repo: Option<PathBuf>,
    /// Use origin (default) or committed checkout HEAD
    #[arg(long, global = true, value_enum)]
    pub(crate) source: Option<Source>,
    #[command(subcommand)]
    pub(crate) action: Action,
}

fn host(value: &str) -> Result<String, String> {
    check_name(value).map_err(|error| error.to_string())?;
    Ok(value.to_owned())
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Compare the active system, profile, checkout and deployment source
    #[command(after_help = "trix status\ntrix status --json --fields deployment,outcome")]
    Status {
        /// Include the full host report
        #[arg(long)]
        details: bool,
    },
    /// Show retained generations without fetching or building
    #[command(after_help = "trix history\ntrix history --json")]
    History,
    /// Check the running generation and declared health probes
    #[command(after_help = "trix verify\ntrix verify --json")]
    Verify,
    /// Build and compare without switching
    #[command(after_help = "trix preview\ntrix preview --source checkout --details")]
    Preview {
        /// Include privileged NixOS dry activation and the full host report
        #[arg(long)]
        details: bool,
    },
    /// Review and confirm the exact generation before activation
    #[command(after_help = "trix switch\ntrix switch --source checkout --yes --json")]
    Switch {
        /// Include the full change report
        #[arg(long)]
        details: bool,
        /// Refuse a different store path than the one reviewed
        #[arg(long, value_name = "PATH")]
        expected: Option<PathBuf>,
        /// Supervise a stateful NixOS change without automatic downgrade
        #[arg(long)]
        stateful: bool,
        /// Consent to activation without a prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Restore a retained generation without fetching or rebuilding
    #[command(
        after_help = "trix history\ntrix rollback --generation 42\ntrix rollback --generation 42 --yes --json"
    )]
    Rollback {
        /// Include the full change report
        #[arg(long)]
        details: bool,
        /// Select a retained generation; required without prompts
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        generation: Option<u64>,
        /// Supervise a stateful NixOS rollback
        #[arg(long)]
        stateful: bool,
        /// Consent to rollback without a prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Prepare a pending generation without activation; notify on macOS
    #[command(after_help = "trix prebuild\ntrix prebuild --json")]
    Prebuild,
    #[command(hide = true)]
    Activate(nixos::Worker),
}

// Keep discovery outside Action: nothing below dispatch can run for help or version.
fn command() -> Command {
    Cli::command()
        .bin_name("trix")
        .subcommand_required(false)
        .arg_required_else_help(false)
        .disable_help_subcommand(true)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .color(clap::ColorChoice::Never)
        .arg(
            Arg::new("help")
                .short('h')
                .long("help")
                .global(true)
                .action(ArgAction::SetTrue)
                .help("Show command help"),
        )
        .arg(
            Arg::new("version")
                .short('v')
                .short_alias('V')
                .long("version")
                .global(true)
                .action(ArgAction::SetTrue)
                .help("Print the version"),
        )
        .subcommand(
            Command::new("help")
                .about("Find commands and inspect their options")
                .arg(
                    Arg::new("command")
                        .value_name("COMMAND")
                        .conflicts_with("all"),
                )
                .arg(
                    Arg::new("all")
                        .long("all")
                        .action(ArgAction::SetTrue)
                        .help("Show every public command"),
                )
                .subcommand_precedence_over_arg(true)
                .subcommand(
                    Command::new("search")
                        .disable_help_flag(true)
                        .about("Search command names, summaries and examples offline")
                        .arg(Arg::new("query").value_name("QUERY"))
                        .after_help("trix help search generation"),
                )
                .after_help(
                    "trix help switch\ntrix help search generation\ntrix help --all --json",
                ),
        )
        .mut_subcommands(|child| child.disable_help_flag(true).disable_help_subcommand(true))
}

fn usage(json: bool, message: impl std::fmt::Display) -> u8 {
    let message = crate::terminal::clean(&message.to_string());
    let message = message.trim().trim_start_matches("error: ");
    if json {
        eprintln!(
            "{}",
            json!({
                "status": "action_required",
                "reason": "usage_error",
                "message": message.lines().next().unwrap_or_default(),
                "next": [{"command": "trix --help", "argv": ["trix", "--help"]}],
            })
        );
    } else {
        eprintln!("Error: {message}\n\n    trix --help");
    }
    2
}

// clap discards partial matches on error. Keep only the command path and
// presentation flags, never arguments for execution. A late --json still counts.
fn recover(root: &mut Command, args: Vec<OsString>, error: clap::Error) -> Result<ArgMatches, u8> {
    let mut discovery = vec!["trix"];
    let mut json = false;
    let args = clap_lex::RawArgs::new(args);
    let mut cursor = args.cursor();
    args.next_os(&mut cursor);
    while let Some(arg) = args.next(&mut cursor) {
        if arg.is_escape() {
            break;
        }
        let Ok(value) = arg.to_value() else {
            continue;
        };
        if let Some((Ok(name), None)) = arg.to_long() {
            let Some(option) = root
                .get_arguments()
                .find(|arg| arg.get_long() == Some(name))
            else {
                continue;
            };
            if option.get_action().takes_values() {
                if !option.is_require_equals_set()
                    && args
                        .peek(&cursor)
                        .is_some_and(|next| !next.is_long() && !next.is_short())
                {
                    args.next_os(&mut cursor);
                }
            } else if option.get_id() == "json" {
                json = true;
            } else {
                discovery.push(value);
            }
        } else if arg.is_short() || visible(root).any(|child| child.get_name() == value) {
            discovery.push(value);
        }
    }
    if error.kind() != clap::error::ErrorKind::InvalidSubcommand {
        if json {
            discovery.push("--json");
        }
        if let Ok(matches) = root.try_get_matches_from_mut(discovery)
            && (matches.get_flag("help") || matches.get_flag("version"))
        {
            return Ok(matches);
        }
    }
    Err(usage(json, error))
}

pub(crate) fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Cli, u8> {
    let args: Vec<_> = args.into_iter().collect();
    let bare = args.len() == 1;
    let mut root = command();
    let mut matches = match root.try_get_matches_from_mut(&args) {
        Ok(matches) => matches,
        Err(error) => recover(&mut root, args, error)?,
    };
    let json = matches.get_flag("json");
    let help = matches.get_flag("help");
    if !help && matches.get_flag("version") {
        let version = env!("CARGO_PKG_VERSION");
        if json {
            println!("{}", json!({"version": version}));
        } else {
            println!("{version}");
        }
        return Err(0);
    }
    let name = matches.subcommand_name();
    if bare || help || name == Some("help") {
        root.build();
        return Err(discover(&root, &matches, json));
    }
    let Some(name) = name else {
        return Err(usage(json, "Provide a command. See trix --help."));
    };
    let allowed = result_fields(name);
    let cli = Cli::from_arg_matches_mut(&mut matches).map_err(|error| usage(json, error))?;
    if !cli.fields.is_empty() {
        if !json {
            return Err(usage(false, "--fields requires --json"));
        }
        if let Some(field) = cli
            .fields
            .iter()
            .find(|field| !allowed.contains(&field.as_str()))
        {
            return Err(usage(
                true,
                format!(
                    "Invalid field {field:?}. Choose from: {}",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(cli)
}

fn result_fields(name: &str) -> &'static [&'static str] {
    match name {
        "history" => &["generations", "pagination"],
        "status" => &[
            "deployment",
            "outcome",
            "source",
            "checks",
            "details",
            "warnings",
            "next",
        ],
        "verify" => &["deployment", "outcome", "checks", "warnings", "next"],
        "preview" | "switch" => &[
            "deployment",
            "outcome",
            "source",
            "changes",
            "warnings",
            "next",
        ],
        "rollback" => &["deployment", "outcome", "changes", "warnings", "next"],
        "prebuild" => &["deployment", "outcome", "source", "warnings", "next"],
        "search" => &["commands"],
        _ => &[],
    }
}

fn visible(command: &Command) -> impl Iterator<Item = &Command> {
    command
        .get_subcommands()
        .filter(|child| !child.is_hide_set())
}

fn commands(root: &Command) -> impl Iterator<Item = &Command> {
    visible(root).flat_map(|child| std::iter::once(child).chain(visible(child)))
}

fn path(command: &Command) -> &str {
    command.get_bin_name().unwrap_or(command.get_name())
}

fn examples(command: &Command) -> String {
    command
        .get_after_help()
        .map(ToString::to_string)
        .unwrap_or_default()
}

fn discover(root: &Command, matches: &ArgMatches, json: bool) -> u8 {
    let out = Terminal::new(matches.get_flag("no_color")).out;
    let mut command = root;
    let mut all = false;
    if let Some((name, args)) = matches.subcommand() {
        let Some(child) = visible(root).find(|child| child.get_name() == name) else {
            return usage(json, format!("Unknown command {name:?}"));
        };
        command = child;
        if name == "help" {
            if let Some((_, search)) = args.subcommand() {
                if !matches.get_flag("help") {
                    let Some(query) = search
                        .get_one::<String>("query")
                        .filter(|q| !q.trim().is_empty())
                    else {
                        return usage(json, "Provide a search term: trix help search <QUERY>");
                    };
                    return search_commands(root, query, json);
                }
                if let Some(search) = child.find_subcommand("search") {
                    command = search;
                }
            } else if let Some(topic) = args.get_one::<String>("command") {
                let Some(target) = visible(root).find(|child| child.get_name() == topic) else {
                    return usage(json, format!("Unknown command {topic:?}. See trix --help."));
                };
                command = target;
            } else if !matches.get_flag("help") {
                command = root;
                all = args.get_flag("all");
            }
        }
    }
    if all {
        let commands = std::iter::once(root).chain(commands(root));
        if json {
            println!(
                "{}",
                json!({"commands": commands.map(document).collect::<Vec<_>>()})
            );
        } else {
            for command in commands {
                human(command, out);
            }
        }
    } else if json {
        println!("{}", document(command));
    } else {
        human(command, out);
    }
    0
}

fn search_commands(root: &Command, query: &str, json: bool) -> u8 {
    let needle = query.to_lowercase();
    let commands = commands(root)
        .filter(|child| {
            path(child).contains(&needle)
                || about(child).to_lowercase().contains(&needle)
                || examples(child).to_lowercase().contains(&needle)
        })
        .take(10);
    if json {
        println!(
            "{}",
            json!({"commands": commands.map(summary).collect::<Vec<_>>() })
        );
    } else {
        let mut commands = commands.peekable();
        if commands.peek().is_none() {
            println!("No commands match {query:?}.");
        }
        for command in commands {
            println!("{:<16} {}", path(command), about(command));
        }
    }
    0
}

fn about(command: &Command) -> String {
    command
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default()
}

fn summary(command: &Command) -> Value {
    json!({"path": path(command), "summary": about(command)})
}

fn document(command: &Command) -> Value {
    let mut doc = summary(command);
    let mut options = Vec::new();
    let mut arguments = Vec::new();
    for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
        let hint = value_hint(arg);
        let kind = match arg.get_id().as_str() {
            "generation" => "integer",
            "non_interactive" => "boolean",
            _ if !arg.get_action().takes_values() => "boolean",
            _ => "string",
        };
        let item = json!({
            "name": arg.get_long().unwrap_or(arg.get_id().as_str()),
            "short": arg.get_short(), "type": kind, "valueHint": hint,
            "default": arg.get_default_values().first().and_then(|value| value.to_str()),
            "values": arg.get_possible_values().iter().map(|value| value.get_name()).collect::<Vec<_>>(),
            "repeatable": matches!(arg.get_action(), ArgAction::Append), "deprecated": false,
            "global": arg.is_global_set(), "summary": arg.get_help().map(ToString::to_string),
        });
        if arg.is_positional() {
            arguments.push(item);
        } else {
            options.push(item);
        }
    }
    doc["arguments"] = Value::Array(arguments);
    doc["options"] = Value::Array(options);
    doc["subcommands"] = json!(visible(command).map(summary).collect::<Vec<_>>());
    doc["examples"] = json!(examples(command).lines().collect::<Vec<_>>());
    doc["lifecycle"] = json!("stable");
    let mut schema = serde_json::Map::new();
    for &field in result_fields(command.get_name()) {
        let kind = match field {
            "next" | "warnings" | "generations" | "commands" => "array",
            "outcome" => "string",
            "details" => "string|null",
            _ => "object",
        };
        schema.insert(field.to_owned(), json!({"type": kind, "secret": false, "required": !matches!(field, "warnings" | "next")}));
    }
    doc["resultSchema"] = Value::Object(schema);
    doc
}

fn value_hint(arg: &Arg) -> Option<&str> {
    if !arg.get_action().takes_values() {
        return None;
    }
    arg.get_value_names()?.first().map(|name| name.as_str())
}

fn human(command: &Command, out: crate::terminal::Stream) {
    let bold = if out.color {
        anstyle::Style::new().bold()
    } else {
        anstyle::Style::new()
    };
    let prefix = if out.rich { "▲ " } else { "" };
    let suffix = match command.get_name() {
        "trix" => " <COMMAND>",
        "help" => " [COMMAND]",
        "search" => " <QUERY>",
        _ => "",
    };
    println!(
        "{bold}{prefix}{}{bold:#}{suffix} [options]\n{}",
        path(command),
        about(command)
    );
    let root = command.get_name() == "trix";
    let mut group = "";
    for child in visible(command) {
        let title = match child.get_name() {
            "status" | "history" | "verify" => "Inspect",
            "help" | "search" => "Discover",
            _ => "Deploy",
        };
        if title != group {
            println!("\n{}", out.heading(&format!("{title}:")));
            group = title;
        }
        println!("  {bold}{:<10}{bold:#} {}", child.get_name(), about(child));
    }
    let mut options: Vec<_> = command
        .get_arguments()
        .filter(|arg| !arg.is_positional() && !arg.is_hide_set() && (root || !arg.is_global_set()))
        .collect();
    options.sort_by(|left, right| left.get_long().cmp(&right.get_long()));
    if !options.is_empty() {
        let title = if root { "Global Options" } else { "Options" };
        println!("\n{}", out.heading(&format!("{title}:")));
        for arg in options {
            let short = arg
                .get_short()
                .map(|short| format!("-{short}, "))
                .unwrap_or_default();
            let name = format!("{short}--{}", arg.get_long().unwrap_or_default());
            let hint = if arg.get_id() == "non_interactive" {
                "[=BOOL]".to_owned()
            } else {
                value_hint(arg)
                    .map(|name| format!(" <{name}>"))
                    .unwrap_or_default()
            };
            let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
            let width = name.len() + hint.len();
            print!("  {bold}{name}{bold:#}{hint}");
            if width > 25 || help.len() > 51 {
                println!("\n    {help}");
            } else {
                println!("{:padding$}{help}", "", padding = 27 - width);
            }
        }
    }
    if !root {
        println!("\n{} See trix --help", out.heading("Global Options:"));
    }
    if let Some(examples) = command.get_after_help() {
        println!("\n{}", out.heading("Examples:"));
        for line in examples.to_string().lines() {
            println!("{}", out.command(line));
        }
    }
    println!(
        "\n{} {}",
        out.heading("Learn more:"),
        env!("CARGO_PKG_REPOSITORY")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_parse_offline() {
        let mut root = command();
        root.build();
        for item in commands(&root) {
            for example in examples(item).lines() {
                if let Err(error) = command().try_get_matches_from(example.split_whitespace()) {
                    panic!("{example}: {error}");
                }
            }
        }
    }
}
