use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::Submitted;
use crate::cli::{Action, Cli};
use crate::source::Source;
use crate::terminal::{Stream, Terminal, clean};

#[derive(Serialize)]
pub(crate) struct Next {
    command: String,
    argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    when: Option<&'static str>,
}

impl Next {
    fn new(argv: Vec<String>) -> Self {
        let command = argv
            .iter()
            .map(|arg| {
                if arg
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-./_:@+".contains(&c))
                {
                    arg.clone()
                } else {
                    format!("'{}'", arg.replace('\'', "'\\''"))
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            command,
            argv,
            when: None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Blocked {
    Consent,
    Changed,
    Generation,
    Stateful,
    Canceled,
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Consent => "Activation needs approval. Pass --yes only after reviewing the changes.",
            Self::Changed => "The candidate differs from the reviewed store path. Review it again.",
            Self::Generation => "Choose a retained generation with --generation before a non-interactive rollback.",
            Self::Stateful => "Protected units changed. Check backups before using --stateful. Automatic downgrade is disabled.",
            Self::Canceled => "Canceled before activation.",
        })
    }
}

impl std::error::Error for Blocked {}

pub(crate) struct Report<'a> {
    pub(crate) cli: &'a Cli,
    pub(crate) terminal: Terminal,
    pub(crate) interactive: bool,
    pub(crate) details: bool,
    pub(crate) command: String,
    pub(crate) effects: Option<Value>,
    pub(crate) next: Option<Next>,
    pub(crate) partial: bool,
    pub(crate) warnings: Vec<Value>,
}

impl<'a> Report<'a> {
    pub(crate) fn new(cli: &'a Cli) -> Self {
        let agent = [
            "CODEX_THREAD_ID",
            "CLAUDECODE",
            "CURSOR_AGENT",
            "OMP_SESSION_ID",
            "AGENT",
        ]
        .iter()
        .any(|key| env::var_os(key).is_some());
        let interactive = !cli.json
            && !cli.non_interactive.unwrap_or(agent)
            && env::var_os("CI").is_none()
            && io::stdin().is_terminal()
            && io::stderr().is_terminal();
        let details = match cli.action {
            Action::Status { details }
            | Action::Preview { details }
            | Action::Switch { details, .. }
            | Action::Rollback { details, .. } => details,
            Action::History | Action::Prebuild | Action::Verify | Action::Activate(_) => false,
        };
        Self {
            cli,
            terminal: Terminal::new(cli.no_color),
            interactive,
            details,
            command: "trix".into(),
            effects: None,
            next: None,
            partial: false,
            warnings: Vec::new(),
        }
    }

    pub(crate) fn suggest(&self, action: &str, extra: &[&str]) -> Next {
        let mut argv = vec![self.command.clone(), action.to_owned()];
        for (option, value) in [
            ("--host", self.cli.host.as_deref()),
            ("--repo", self.cli.repo.as_deref().and_then(Path::to_str)),
            ("--branch", self.cli.branch.as_deref()),
        ] {
            if let Some(value) = value {
                argv.extend([option.to_owned(), value.to_owned()]);
            }
        }
        if let Some(source) = self.cli.source {
            argv.extend([
                "--source".into(),
                match source {
                    Source::Origin => "origin",
                    Source::Checkout => "checkout",
                }
                .into(),
            ]);
        }
        argv.extend(extra.iter().map(|arg| (*arg).to_owned()));
        Next::new(argv)
    }

    pub(crate) fn progress(&self, text: &str) {
        if !self.cli.json {
            let err = self.terminal.err;
            eprintln!(
                "{}",
                err.progress(&format!("{text}{}", if err.rich { "…" } else { "..." }))
            );
        }
    }

    pub(crate) fn warn(&mut self, reason: &str, message: &str) {
        if self.cli.json {
            self.warnings
                .push(json!({"reason":reason,"message":clean(message)}));
        } else {
            eprintln!("{}", self.terminal.err.warning(message));
        }
    }

    pub(crate) fn confirm(
        &mut self,
        question: &str,
        yes: bool,
        candidate: &crate::generation::Candidate,
        stateful: bool,
    ) -> Result<()> {
        if yes {
            return Ok(());
        }
        if !self.interactive {
            let generation;
            let mut args = vec!["--yes"];
            let action = if let Some(number) = candidate.generation {
                generation = number.to_string();
                args.extend(["--generation", &generation]);
                "rollback"
            } else {
                args.extend([
                    "--expected",
                    candidate
                        .target
                        .to_str()
                        .context("Non-UTF-8 candidate path")?,
                ]);
                "switch"
            };
            if stateful {
                args.push("--stateful");
            }
            let mut next = self.suggest(action, &args);
            next.when = Some("Only after reviewing and approving this activation:");
            self.next = Some(next);
            bail!(Blocked::Consent);
        }
        eprint!("{} ", self.terminal.err.prompt(question));
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            bail!(Blocked::Canceled);
        }
        Ok(())
    }

    pub(crate) fn receipt(&self, verb: &str, host: &str, generation: Option<u64>, path: &Path) {
        if self.cli.json {
            return;
        }
        let destination = match generation {
            Some(number) => format!("{host} · generation {number}"),
            None => host.to_owned(),
        };
        eprintln!("{}", self.terminal.err.success(verb, &destination));
        if !io::stdout().is_terminal() || !self.interactive {
            println!("{}", path.display());
        }
    }

    fn guidance(&self, next: &Next) {
        let err = self.terminal.err;
        let label = match next.argv.get(1).map(String::as_str) {
            Some("verify") => "Check the running system:",
            Some("history") => "List retained generations:",
            Some("preview") => "Review the changes:",
            Some("switch") => "Review and switch:",
            Some("-u") => "Inspect the deployment log:",
            _ => "Inspect the current state:",
        };
        eprintln!(
            "\n{}\n{}",
            err.progress(next.when.unwrap_or(label)),
            err.command(&next.command)
        );
    }

    pub(crate) fn finish(self, result: Result<Value>) -> u8 {
        match result {
            Ok(mut doc) if self.cli.json => {
                if let Some(next) = self.next {
                    doc["next"] = json!([next]);
                }
                if !self.warnings.is_empty() {
                    doc["warnings"] = Value::Array(self.warnings);
                }
                if !self.cli.fields.is_empty()
                    && let Some(map) = doc.as_object_mut()
                {
                    map.retain(|key, _| self.cli.fields.contains(key));
                }
                if io::stdout().is_terminal() {
                    println!("{doc:#}");
                } else {
                    println!("{doc}");
                }
                0
            }
            Ok(_) => {
                if let Some(next) = &self.next
                    && env::var_os("TRIX_GUIDANCE_DISABLED").is_none()
                {
                    self.guidance(next);
                }
                0
            }
            Err(error) => self.failure(error),
        }
    }

    fn failure(mut self, error: anyhow::Error) -> u8 {
        let mut data = json!({});
        if let Some(effects) = self.effects.take() {
            data["effects"] = effects;
        }
        let (reason, code) = match error.downcast_ref::<Blocked>() {
            Some(Blocked::Consent) => ("confirmation_required", 2),
            Some(Blocked::Changed) => ("effects_changed", 2),
            Some(Blocked::Stateful) => ("stateful_required", 2),
            Some(Blocked::Generation) => ("missing_generation", 2),
            Some(Blocked::Canceled) => ("canceled", 130),
            None => {
                if let Some(Submitted(unit)) = error.downcast_ref::<Submitted>() {
                    self.next = Some(Next::new(vec![
                        "journalctl".into(),
                        "-u".into(),
                        unit.clone(),
                        "-b".into(),
                    ]));
                    data["service"] = json!(unit);
                    ("unknown_outcome", 1)
                } else if self.partial {
                    ("partial_activation", 1)
                } else {
                    ("operation_failed", 1)
                }
            }
        };
        let message = clean(&format!("{error:#}"));
        if self.cli.json {
            let mut doc = json!({"status":if code == 2 {"action_required"} else {"error"},"reason":reason,"message":message,"data":data});
            if code == 2 {
                doc["userActionRequired"] = json!(true);
            }
            if let Some(next) = self.next {
                doc["next"] = json!([next]);
            }
            if !self.warnings.is_empty() {
                doc["warnings"] = Value::Array(self.warnings);
            }
            eprintln!("{doc}");
        } else {
            let err = self.terminal.err;
            if code == 130 {
                eprintln!("{}", err.progress(&message));
            } else {
                eprintln!("{}", err.error(&message));
            }
            if let Some(next) = &self.next {
                self.guidance(next);
            }
        }
        code
    }
}

pub(crate) fn list(stream: Stream, label: &str, items: &[String], details: bool) -> String {
    let mut lines = Vec::new();
    let count = if details {
        items.len()
    } else {
        items.len().min(5)
    };
    for (index, item) in items.iter().take(count).enumerate() {
        lines.push(stream.row(if index == 0 { label } else { "" }, item));
    }
    if items.len() > count {
        lines.push(stream.row("", &format!("and {} more", items.len() - count)));
    }
    lines.join("\n")
}
