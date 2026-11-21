//! Operator CLI for PR authorization, review rounds, and draft decisions.

mod draft_commands;
mod gui;
mod gui_diagnostics;
mod gui_runs;
mod preparation_commands;
mod publication_commands;
mod request_commands;
mod review_commands;
mod storage;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use luthiai::{
    Authorization, AuthorizationScope, CommentSource, HeadSha, InputRevision, PrKey, RecordOutcome,
    RefreshOutcome, StateError,
    config::{ModelId, PromptSelection},
    github, round,
};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    version,
    about = "Local GUI and agent CLI for AI pull request reviews",
    long_about = "Record PR requests and lead decisions, prepare and run reviews through an existing OpenShell gateway, and inspect, publish, reject, or recover private drafts."
)]
struct Cli {
    /// Override the per-user state file; keep this private to the lead operator.
    #[arg(long, global = true)]
    state_file: Option<PathBuf>,

    /// Override the platform review configuration file.
    #[arg(long, global = true)]
    config_file: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the local graphical interface and API over HTTP.
    Gui,
    /// Record a PR review request, fetching its current head from GitHub by default.
    Request {
        repository: String,
        pr: u64,
        /// Explicit head SHA; skips the GitHub lookup and records local state only.
        head_sha: Option<String>,
    },
    /// Refresh an existing request's head and author discussion from GitHub.
    Refresh { repository: String, pr: u64 },
    /// Authorize the recorded PR head and input revision the lead inspected.
    Authorize {
        repository: String,
        pr: u64,
        #[arg(long, value_enum)]
        scope: Scope,
        /// Head SHA shown by status; must still be the recorded head.
        #[arg(long, value_name = "HEAD_SHA")]
        head: String,
        /// Input revision shown by status; must still be current.
        #[arg(long, value_name = "REVISION")]
        revision: u64,
    },
    /// Withdraw the lead's authorization for a recorded PR.
    Revoke { repository: String, pr: u64 },
    /// Permanently remove a PR and its saved local review history and files.
    Unmanage { repository: String, pr: u64 },
    /// Show a recorded PR's current head and authorization.
    Status { repository: String, pr: u64 },
    /// Refresh inputs, check exact-head CI, and propose or validate a review model.
    PrepareReview {
        repository: String,
        pr: u64,
        /// Record the lead's model choice; requires --head and --revision.
        #[arg(long)]
        model: Option<String>,
        /// Use a shared prompt ID, or repository for the default project guidance.
        #[arg(long, requires = "model", value_name = "PROMPT_ID")]
        prompt: Option<String>,
        /// Head SHA the lead inspected with prepare-review or status.
        #[arg(long, value_name = "HEAD_SHA")]
        head: Option<String>,
        /// Input revision the lead inspected with prepare-review or status.
        #[arg(long, value_name = "REVISION")]
        revision: Option<u64>,
    },
    /// Inspect the configured OpenShell gateway without changing it.
    Gateway {
        #[command(subcommand)]
        command: GatewayCommand,
    },
    /// Run one prepared, authorized review in the foreground.
    RunReview {
        repository: String,
        pr: u64,
        #[arg(long, value_name = "HEAD_SHA")]
        head: String,
        #[arg(long, value_name = "REVISION")]
        revision: u64,
        /// Review the entire PR even when an earlier published review exists.
        #[arg(long)]
        full_review: bool,
    },
    /// Display a saved private draft and optionally its sensitive review log.
    ShowDraft {
        repository: String,
        pr: u64,
        #[arg(long, value_name = "ROUND_ID")]
        round: String,
        #[arg(long)]
        log: bool,
    },
    /// Reject a private draft locally without posting it.
    RejectDraft {
        repository: String,
        pr: u64,
        #[arg(long, value_name = "ROUND_ID")]
        round: String,
        /// SHA-256 of the exact body displayed by show-draft.
        #[arg(long, value_name = "SHA256")]
        body_hash: String,
    },
    /// Publish the sealed draft as a COMMENT review on its reviewed commit.
    PublishDraft {
        repository: String,
        pr: u64,
        #[arg(long, value_name = "ROUND_ID")]
        round: String,
        #[arg(long, value_name = "SHA256")]
        body_hash: String,
    },
    /// Resolve a reserved or uncertain publication attempt.
    RecoverPublication {
        repository: String,
        pr: u64,
        #[arg(long, value_name = "ROUND_ID")]
        round: String,
        /// Select one matching new GitHub review when recovery finds several.
        #[arg(long, conflicts_with = "confirm_not_posted")]
        review_id: Option<NonZeroU64>,
        /// Record the lead's manual assertion that this attempt did not post.
        #[arg(long, value_name = "ATTEMPT_ID")]
        confirm_not_posted: Option<NonZeroU64>,
    },
    /// Clean up an interrupted review without running the agent again.
    RecoverReview { repository: String, pr: u64 },
    /// List locally recorded review requests.
    List,
    /// Print the absolute path of the config file without reading it.
    ConfigPath,
    /// Show a live GitHub PR, optionally including its code changes.
    GithubPr {
        repository: String,
        pr: u64,
        /// Show check runs and commit statuses for the current PR head.
        #[arg(long)]
        checks: bool,
        /// Show the full PR diff against its base, useful for the first review.
        #[arg(long, conflicts_with = "since")]
        diff: bool,
        /// Show changes after a supplied ancestor head SHA.
        #[arg(long, value_name = "HEAD_SHA")]
        since: Option<String>,
    },
    /// Print the absolute path of the state file without reading it.
    StatePath,
}

#[derive(Subcommand)]
enum GatewayCommand {
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum Scope {
    OneRound,
    PrCycle,
}

impl From<Scope> for AuthorizationScope {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::OneRound => Self::OneRound,
            Scope::PrCycle => Self::PrCycle,
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let Cli {
        state_file,
        config_file,
        command,
    } = cli;
    match command {
        Command::Gui => gui::run(state_file, config_file)?,
        Command::Request {
            repository,
            pr,
            head_sha,
        } => {
            let state_file = storage::resolve_path(state_file)?;
            let key = PrKey::new(repository, pr)?;
            let head_sha = head_sha.map(HeadSha::new).transpose()?;
            let (head_sha, outcome) =
                request_commands::record_request(&state_file, &key, head_sha, |key| {
                    Ok(github::GithubClient::new()?
                        .pull_request(key)?
                        .head_sha()
                        .clone())
                })?;
            match outcome {
                RecordOutcome::New => println!("Recorded {key}; awaiting lead authorization."),
                RecordOutcome::Unchanged => println!("{key} already has this head SHA."),
                RecordOutcome::HeadChangedAuthorizationReset => {
                    println!("Updated {key}; one-round authorization was cleared.")
                }
                RecordOutcome::HeadChangedAuthorizationPreserved => {
                    println!("Updated {key}; authorization is unchanged.")
                }
            }
            println!("  head: {head_sha}");
        }
        Command::Refresh { repository, pr } => {
            let state_file = storage::resolve_path(state_file)?;
            let key = PrKey::new(repository, pr)?;
            let outcome = request_commands::refresh(&state_file, &key)?;
            match outcome {
                RefreshOutcome::Unchanged => println!("{key}: inputs unchanged."),
                RefreshOutcome::Updated {
                    head_changed,
                    discussion_changed,
                    authorization_cleared,
                } => {
                    let mut changes = Vec::new();
                    if head_changed {
                        changes.push("head changed");
                    }
                    if discussion_changed {
                        changes.push("author discussion changed or established");
                    }
                    println!("{key}: {}.", changes.join(", "));
                    if authorization_cleared {
                        println!("  one-round authorization was cleared.");
                    }
                }
            }
        }
        Command::Authorize {
            repository,
            pr,
            scope,
            head,
            revision,
        } => {
            let state_file = storage::resolve_path(state_file)?;
            let key = PrKey::new(repository, pr)?;
            let inspected_head = HeadSha::new(head)?;
            let inspected_revision = InputRevision::new(revision)?;
            let scope = AuthorizationScope::from(scope);
            request_commands::authorize(
                &state_file,
                &key,
                &inspected_head,
                inspected_revision,
                scope,
            )?;
            println!("{key}: {}.", Authorization::from(scope));
        }
        Command::Revoke { repository, pr } => {
            let state_file = storage::resolve_path(state_file)?;
            let key = PrKey::new(repository, pr)?;
            request_commands::revoke(&state_file, &key)?;
            println!("{key}: {}.", Authorization::AwaitingLead);
        }
        Command::Unmanage { repository, pr } => {
            let state_file = storage::resolve_path(state_file)?;
            let key = PrKey::new(repository, pr)?;
            request_commands::unmanage(&state_file, &key)?;
            println!("{key}: management stopped; local review history and files deleted.");
        }
        Command::Status { repository, pr } => {
            let state_file = storage::resolve_path(state_file)?;
            let key = PrKey::new(repository, pr)?;
            let state = storage::load(&state_file)?;
            let request = state
                .get(&key)
                .ok_or_else(|| StateError::RequestNotFound(key.clone()))?;
            println!("{}", request.key());
            println!("  head: {}", request.head_sha());
            println!("  revision: {}", request.revision());
            match request.discussion() {
                Some(discussion) => println!(
                    "  author discussion: {} issue comments, {} review comments, {} review bodies",
                    discussion.count(CommentSource::IssueComment),
                    discussion.count(CommentSource::ReviewComment),
                    discussion.count(CommentSource::Review)
                ),
                None => println!("  author discussion: not yet observed"),
            }
            println!("  state: {}", request.authorization());
            if let Some(validation) = request.model_validation() {
                println!(
                    "  model choice: {} via {} (recheck configuration with prepare-review)",
                    validation.model(),
                    validation.agent()
                );
                println!("  review prompt: {}", validation.prompt_selection());
            }
            if let Some(round) = state.latest_round(&key) {
                println!("  latest round: {} ({})", round.id(), round.status());
                println!("  round prompt: {}", round.prompt_selection());
                if let Some(task) = round.task() {
                    match task.scope() {
                        luthiai::prompt_builder::ReviewScope::Full => {
                            println!("  review scope: full PR")
                        }
                        luthiai::prompt_builder::ReviewScope::Incremental { since, review_id } => {
                            println!(
                                "  review scope: incremental since {since} (published review {review_id})"
                            );
                        }
                    }
                }
                if round.cleanup_pending() {
                    println!("  cleanup pending: run recover-review");
                }
                if matches!(
                    round.status(),
                    luthiai::review::RoundStatus::Publishing
                        | luthiai::review::RoundStatus::PublicationUnknown
                ) {
                    println!(
                        "  publication recovery: luthiai recover-publication {} {} --round {}",
                        key.repository(),
                        key.number(),
                        round.id()
                    );
                }
            }
        }
        Command::PrepareReview {
            repository,
            pr,
            model,
            prompt,
            head,
            revision,
        } => {
            let selection = match (model, head, revision) {
                (None, None, None) => None,
                (Some(model), Some(head), Some(revision)) => Some(
                    round::ModelSelection::new(
                        ModelId::new(model)?,
                        HeadSha::new(head)?,
                        InputRevision::new(revision)?,
                    )
                    .with_prompt(
                        prompt
                            .map(PromptSelection::try_from)
                            .transpose()?
                            .unwrap_or_default(),
                    ),
                ),
                _ => anyhow::bail!("--model, --head, and --revision must be supplied together"),
            };
            run_prepare(
                state_file,
                config_file,
                PrKey::new(repository, pr)?,
                selection,
            )?;
        }
        Command::Gateway {
            command: GatewayCommand::Status,
        } => {
            review_commands::gateway_status(config_file)?;
        }
        Command::RunReview {
            repository,
            pr,
            head,
            revision,
            full_review,
        } => {
            let mode = if full_review {
                luthiai::prompt_builder::ReviewMode::Full
            } else {
                luthiai::prompt_builder::ReviewMode::Auto
            };
            review_commands::run_review(
                state_file,
                config_file,
                repository,
                pr,
                head,
                revision,
                mode,
            )?;
        }
        Command::ShowDraft {
            repository,
            pr,
            round,
            log,
        } => {
            publication_commands::show_draft(state_file, repository, pr, round, log)?;
        }
        Command::RejectDraft {
            repository,
            pr,
            round,
            body_hash,
        } => {
            publication_commands::reject_draft(state_file, repository, pr, round, body_hash)?;
        }
        Command::PublishDraft {
            repository,
            pr,
            round,
            body_hash,
        } => {
            publication_commands::publish_draft(
                state_file,
                config_file,
                repository,
                pr,
                round,
                body_hash,
            )?;
        }
        Command::RecoverPublication {
            repository,
            pr,
            round,
            review_id,
            confirm_not_posted,
        } => {
            publication_commands::recover_publication(
                state_file,
                repository,
                pr,
                round,
                review_id,
                confirm_not_posted,
            )?;
        }
        Command::RecoverReview { repository, pr } => {
            review_commands::recover_review(state_file, config_file, repository, pr)?;
        }
        Command::List => {
            let state_file = storage::resolve_path(state_file)?;
            let state = storage::load(&state_file)?;
            let mut requests = state.requests().iter().collect::<Vec<_>>();
            requests.sort_by_key(|request| (request.key().repository(), request.key().number()));
            if requests.is_empty() {
                println!("No review requests recorded.");
            }
            for request in requests {
                println!(
                    "{}  {}  {}",
                    request.key(),
                    request.head_sha(),
                    request.authorization()
                );
            }
        }
        Command::GithubPr {
            repository,
            pr,
            checks,
            diff,
            since,
        } => {
            let key = PrKey::new(repository, pr)?;
            let since = since.map(HeadSha::new).transpose()?;
            let client = github::GithubClient::new()?;
            let pull = client.pull_request(&key)?;
            let changes = if diff || since.is_some() {
                Some(client.diff_for_pull(&key, &pull, since.as_ref())?)
            } else {
                None
            };
            let checks = if checks {
                Some(client.checks_for_pull(&key, &pull)?)
            } else {
                None
            };
            println!("GitHub PR {key}");
            println!("  title: {}", escape_terminal_field(pull.title()));
            println!("  author: {}", pull.author());
            println!("  state: {}", pull.state());
            println!("  draft: {}", if pull.draft() { "yes" } else { "no" });
            println!("  head: {}", pull.head_sha());
            println!(
                "  url: https://github.com/{}/pull/{}",
                key.repository(),
                key.number()
            );
            if let Some(report) = checks {
                println!(
                    "  reported checks: {} ({} check runs, {} commit statuses)",
                    report.summary(),
                    report.check_runs().len(),
                    report.commit_statuses().len()
                );
                let mut runs = report.check_runs().iter().collect::<Vec<_>>();
                runs.sort_by(|left, right| left.name.cmp(&right.name));
                for run in runs {
                    println!(
                        "    check run: {} — {}, conclusion: {}",
                        escape_terminal_field(&run.name),
                        run.status.as_str(),
                        run.conclusion
                            .map_or("none", |conclusion| conclusion.as_str())
                    );
                }
                let mut statuses = report.commit_statuses().iter().collect::<Vec<_>>();
                statuses.sort_by(|left, right| left.context.cmp(&right.context));
                for status in statuses {
                    println!(
                        "    commit status: {} — {}",
                        escape_terminal_field(&status.context),
                        status.state.as_str()
                    );
                }
            }
            if let Some(changes) = changes {
                match since {
                    Some(previous_head) => {
                        println!("\nChanges since {previous_head}:")
                    }
                    None => println!("\nFull PR diff against base {}:", pull.base_sha()),
                }
                if changes.is_empty() {
                    println!("(no changes)");
                } else {
                    let safe_changes = escape_diff_for_terminal(&changes);
                    print!("{safe_changes}");
                    if !safe_changes.ends_with('\n') {
                        println!();
                    }
                }
            }
        }
        Command::StatePath => {
            let state_file = storage::resolve_path(state_file)?;
            println!("{}", state_file.display());
        }
        Command::ConfigPath => {
            let config_file = storage::resolve_config_path(config_file)?;
            println!("{}", config_file.display());
        }
    }
    Ok(())
}

fn run_prepare(
    state_override: Option<PathBuf>,
    config_override: Option<PathBuf>,
    key: PrKey,
    selection: Option<round::ModelSelection>,
) -> Result<()> {
    let state_file = storage::resolve_path(state_override)?;
    let config_file = storage::resolve_config_path(config_override)?;
    let report =
        preparation_commands::prepare(&state_file, &config_file, &key, selection.as_ref(), None)?;
    let request = report.request();
    let preparation = report.preparation();
    let resolved = report.resolved();
    println!("{key}");
    println!("  head: {}", request.head_sha());
    println!("  revision: {}", request.revision());
    println!("  authorization: {}", request.authorization());
    println!("  checks: {}", report.checks());
    if !report.ignored_ci_checks().is_empty() {
        println!(
            "  ignored CI checks (configured): {}",
            report
                .ignored_ci_checks()
                .iter()
                .map(|check| format!("{:?}", check.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!("  review prompt: {}", report.prompt_selection());
    write_prompt_change_notice(
        &mut std::io::stdout().lock(),
        report.previous_prompt(),
        report.prompt_selection(),
        report.prompts(),
    )?;
    println!(
        "  available prompts: {}",
        report
            .prompts()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("  proposed model: {}", preparation.proposed_model());
    if preparation.proposal_matches_coauthor() {
        println!("  proposal matches a PR co-author hint; no different model is configured");
    }
    if let Some(validated) = preparation.validated_model() {
        println!("  validated model: {validated}");
    }
    if let Some(requested) = &selection {
        println!("  requested model: {}", requested.model());
    }
    println!("  resolved agent: {}", resolved.agent());
    println!("  runner kind: {}", resolved.runner_kind().as_str());
    println!("  model provider: {}", resolved.model_provider());
    println!("  prompt SHA-256: {}", resolved.prompt_sha256());
    println!("  runner SHA-256: {}", resolved.runner_sha256());
    match resolved.image() {
        luthiai::config::ReviewImage::VmArchive(archive) => {
            println!("  VM archive: {}", archive.path().display());
            println!("  archive SHA-256: {}", archive.checksum());
            println!(
                "  archive environment SHA-256: {}",
                archive.environment_checksum()
            );
        }
        luthiai::config::ReviewImage::OciImage(image) => {
            println!("  OCI image: {}", image.reference());
            println!("  OCI metadata: {}", image.config_path().display());
            println!("  metadata SHA-256: {}", image.config_checksum());
        }
    }
    println!("  readiness: {}", preparation.readiness());
    Ok(())
}

fn write_prompt_change_notice(
    output: &mut impl std::io::Write,
    previous: Option<&PromptSelection>,
    current: &PromptSelection,
    available: &[PromptSelection],
) -> std::io::Result<()> {
    let Some(previous) = previous.filter(|previous| *previous != current) else {
        return Ok(());
    };
    writeln!(
        output,
        "  note: review prompt changed from {previous} to {current}."
    )?;
    if available.contains(previous) {
        writeln!(
            output,
            "  add --prompt {previous} when confirming to restore the previous prompt."
        )?;
    }
    Ok(())
}

pub(crate) fn escape_terminal_controls(value: &str) -> String {
    let mut rendered = String::with_capacity(value.len());
    for character in value.chars() {
        if character == '\n' || character == '\t' {
            rendered.push(character);
        } else if character.is_control()
            || matches!(
                character,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        {
            rendered.extend(character.escape_default());
        } else {
            rendered.push(character);
        }
    }
    rendered
}

fn escape_diff_for_terminal(value: &str) -> String {
    escape_terminal_controls(&value.replace("\r\n", "\n"))
}

fn escape_terminal_field(value: &str) -> String {
    escape_terminal_controls(value).replace(['\n', '\t'], " ")
}

#[cfg(test)]
mod tests {
    use super::{
        escape_diff_for_terminal, escape_terminal_controls, escape_terminal_field,
        write_prompt_change_notice,
    };
    use luthiai::config::PromptSelection;

    #[test]
    fn request_accepts_an_omitted_or_explicit_head() {
        use clap::Parser;
        let head = "a".repeat(40);
        for explicit in [false, true] {
            let mut args = vec!["luthiai", "request", "owner/repo", "42"];
            if explicit {
                args.push(&head);
            }
            let parsed = super::Cli::try_parse_from(args).unwrap();
            let super::Command::Request { head_sha, .. } = parsed.command else {
                panic!("wrong command");
            };
            assert_eq!(head_sha.as_deref(), explicit.then_some(head.as_str()));
        }
    }

    #[test]
    fn reconfirming_without_prompt_reports_the_change_and_restore_option() {
        use clap::Parser;
        let head = "a".repeat(40);
        let parsed = super::Cli::try_parse_from([
            "luthiai",
            "prepare-review",
            "owner/repo",
            "42",
            "--model",
            "model-alpha",
            "--head",
            &head,
            "--revision",
            "2",
        ])
        .unwrap();
        let super::Command::PrepareReview {
            model,
            prompt,
            head,
            revision,
            ..
        } = parsed.command
        else {
            panic!("wrong command");
        };
        assert!(prompt.is_none());
        let selection = luthiai::round::ModelSelection::new(
            luthiai::config::ModelId::new(model.unwrap()).unwrap(),
            luthiai::HeadSha::new(head.unwrap()).unwrap(),
            luthiai::InputRevision::new(revision.unwrap()).unwrap(),
        );
        let saved = PromptSelection::try_from("github-actions".to_owned()).unwrap();
        let available = [PromptSelection::Repository, saved.clone()];
        let mut output = Vec::new();
        write_prompt_change_notice(
            &mut output,
            Some(&saved),
            selection.prompt_selection(),
            &available,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "  note: review prompt changed from github-actions to repository.\n  add --prompt github-actions when confirming to restore the previous prompt.\n"
        );
    }

    #[test]
    fn removed_saved_prompt_reports_the_change_without_a_restore_option() {
        let saved = PromptSelection::try_from("github-actions".to_owned()).unwrap();
        let mut output = Vec::new();
        write_prompt_change_notice(
            &mut output,
            Some(&saved),
            &PromptSelection::Repository,
            &[PromptSelection::Repository],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "  note: review prompt changed from github-actions to repository.\n"
        );
    }

    #[test]
    fn unchanged_or_missing_saved_prompt_has_no_change_notice() {
        let shared = PromptSelection::try_from("github-actions".to_owned()).unwrap();
        let available = [PromptSelection::Repository, shared.clone()];
        for current in &available {
            for previous in [None, Some(current)] {
                let mut output = Vec::new();
                write_prompt_change_notice(&mut output, previous, current, &available).unwrap();
                assert!(output.is_empty());
            }
        }
    }

    #[test]
    fn full_review_is_an_explicit_cli_override() {
        use clap::Parser;
        for full in [false, true] {
            let head = "a".repeat(40);
            let mut args = vec![
                "luthiai",
                "run-review",
                "owner/repo",
                "42",
                "--head",
                &head,
                "--revision",
                "2",
            ];
            if full {
                args.push("--full-review");
            }
            let parsed = super::Cli::try_parse_from(args).unwrap();
            let super::Command::RunReview { full_review, .. } = parsed.command else {
                panic!("wrong command");
            };
            assert_eq!(full_review, full);
        }
    }

    #[test]
    fn code_changes_cannot_control_the_terminal() {
        assert_eq!(
            escape_terminal_controls("+text\u{1b}[31m\n+other\u{202e}\tend\r"),
            "+text\\u{1b}[31m\n+other\\u{202e}\tend\\r"
        );
        assert_eq!(
            escape_terminal_field("a\n\u{1b}[31m\tjob"),
            "a \\u{1b}[31m job"
        );
        assert_eq!(
            escape_diff_for_terminal("+first\r\n+second\r\n+stray\rtail\n"),
            "+first\n+second\n+stray\\rtail\n"
        );
    }
}
