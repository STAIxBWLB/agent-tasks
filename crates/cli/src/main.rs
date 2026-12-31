use anyhow::{Context, Result};
use atask_core::{Change, Clock, Status, Workspace};
use chrono::NaiveDate;
use clap::{Args, CommandFactory, Parser, Subcommand, error::ContextKind};
use std::path::PathBuf;

#[derive(Parser)]
// A fixed bin_name keeps usage lines identical on Windows (no `.exe`).
#[command(version, bin_name = "atask", about = "Edit task notes offline")]
struct Cli {
    /// Workspace root, holding tasks/ and .maru/
    ///
    /// Must contain tasks/ and .maru/; calendar and google need .maru/ only.
    #[arg(long, global = true, default_value = ".")]
    workspace: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Edit {
    /// Workspace-relative task path
    path: String,
    /// SHA-256 returned by list or show
    #[arg(long, alias = "expected-hash")]
    expected_revision: String,
}

#[derive(Subcommand)]
enum Command {
    /// Print the Agent Suite tool manifest.
    Manifest {
        #[arg(long, required = true)]
        json: bool,
    },
    /// Plan or enqueue calendar operations.
    ///
    /// Uses the offline fixture unless workspace.config.yaml selects
    /// `task_management.provider: gws`.
    #[command(verbatim_doc_comment)]
    Calendar {
        #[command(subcommand)]
        command: CalendarCommand,
    },
    /// Inspect or replay the Google outbox.
    ///
    /// With the default offline fixture this never connects to Google. With
    /// `provider: gws` in workspace.config.yaml, drain sends only a task
    /// change with a current approval, and --settle-only sends nothing.
    #[command(verbatim_doc_comment)]
    Google {
        #[command(subcommand)]
        command: GoogleCommand,
    },
    /// List every task note as JSON rows.
    List,
    /// Print one task note's row.
    Show { path: String },
    /// Create a task note.
    Create {
        title: String,
        #[arg(long, default_value = "active")]
        status: Status,
    },
    /// Edit a title or status, checked against the expected revision.
    Update {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        status: Option<Status>,
    },
    /// Move a note to another bucket with its contents intact.
    Move {
        #[command(flatten)]
        edit: Edit,
        bucket: String,
    },
    /// Mark a task done, archive it and record the Today transition.
    Complete {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        day: Option<NaiveDate>,
    },
    /// Restore a completed task to active and record the Today transition.
    Reopen {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        day: Option<NaiveDate>,
    },
    /// Serve task tools over MCP stdio in the selected workspace.
    Mcp,
}

#[derive(Subcommand)]
enum CalendarCommand {
    /// Preview (--dry-run) or enqueue (--simulate) calendar operations.
    ///
    /// With provider: gws only the preview works yet (issue #59).
    // The usage that clap makes repeats the options that were given, also those
    // that do not go together.
    #[command(verbatim_doc_comment, override_usage = "atask calendar sync [OPTIONS]")]
    Sync {
        // `run` refuses it together with --simulate or --plan.
        #[arg(long, required_unless_present_any = ["simulate", "plan"])]
        dry_run: bool,
        /// Enqueue for google drain. Refused with provider: gws
        #[arg(long)]
        simulate: bool,
        /// With --simulate: publish only if the plan still has this fingerprint
        #[arg(long, value_name = "FINGERPRINT")]
        plan: Option<String>,
        #[arg(long)]
        destination: Option<String>,
    },
    /// Say which event belongs to a note, without a call.
    ///
    /// For a note that the ledger gives to more than one event, or whose link
    /// names another one. --dry-run shows its events and their state. "A note
    /// with two events" in docs/live-run.md says how to choose.
    #[command(
        verbatim_doc_comment,
        override_usage = "atask calendar settle <NOTE> --dry-run\n       atask calendar settle <NOTE> --state <HASH> [--keep <EVENT>]\n           [--delete <EVENT>]... [--forget <EVENT>]..."
    )]
    Settle {
        note: String,
        /// Show the events of the note and change nothing
        #[arg(
            long,
            required_unless_present = "state",
            conflicts_with_all = ["keep", "delete", "forget", "state"]
        )]
        dry_run: bool,
        /// The event that stays and that the note links from now on
        #[arg(long, value_name = "EVENT", requires = "state")]
        keep: Option<String>,
        /// An event of the default calendar that the next plan shows as a delete
        #[arg(long, value_name = "EVENT", requires = "state")]
        delete: Vec<String>,
        /// An event that stays in Google Calendar and that atask forgets
        #[arg(long, value_name = "EVENT", requires = "state")]
        forget: Vec<String>,
        /// The state exactly as --dry-run showed it
        #[arg(long, value_name = "HASH")]
        state: Option<String>,
    },
    /// Preview calendar-bridge-v1 operations from fixture pages.
    Bridge {
        #[arg(long,required=true,action=clap::ArgAction::SetTrue)]
        dry_run: bool,
        #[arg(long)]
        destination: Option<String>,
    },
}
#[derive(Subcommand)]
enum GoogleCommand {
    /// List outbox records and their states.
    Status,
    /// Settle receipts, send due records (gws: approved ones, due or not).
    Drain {
        /// Drain only these names from --dry-run (gws needs them).
        #[arg(value_name = "ID=INTENT")]
        names: Vec<String>,
        /// Show the outcome of each record without a call or a write.
        #[arg(long)]
        dry_run: bool,
        /// Make no provider call. Hold each record that needs one.
        #[arg(long)]
        settle_only: bool,
    },
    /// Release one record for the next drain (refused with gws).
    Retry { id: String },
    /// Record that a gws change was applied or its task or event is gone.
    ///
    /// For what you found at the provider after an unknown outcome, or after a
    /// delete that did not find its item.
    #[command(verbatim_doc_comment)]
    Confirm {
        id: String,
        /// The record's intent exactly as google status shows it.
        #[arg(long, value_name = "HASH")]
        intent: String,
        /// The ID of the item the record created, changed or was to delete
        ///
        /// Write --remote-id=ITEM for one that starts with a hyphen.
        // No value is an empty ID, which confirm refuses, so a --help in its
        // place is still the help flag.
        #[arg(long, value_name = "ITEM", num_args = 0..=1, default_missing_value = "")]
        remote_id: String,
    },
    /// Allow one gws call for a task change, as a person's decision.
    ///
    /// Makes no call itself: a drain that names the record within an hour does.
    /// That drain does not wait for the time of an automatic retry.
    /// "Sending one record" in docs/live-run.md says what to check first.
    #[command(verbatim_doc_comment)]
    Approve {
        id: String,
        /// The record's intent exactly as google status shows it.
        #[arg(long, value_name = "HASH")]
        intent: String,
        /// States that you checked: an earlier call left nothing at the provider
        #[arg(long)]
        not_applied: bool,
        /// Create a new task, because the saved one is gone for good
        #[arg(long)]
        new_item: bool,
    },
    /// Give up a change that is neither sent nor confirmed.
    ///
    /// Moves its record out of the outbox to .maru/today/outbox-ended/, without
    /// a receipt. "Ending a record" in docs/live-run.md says what to check first.
    #[command(verbatim_doc_comment)]
    End {
        id: String,
        /// The record's intent exactly as google status shows it.
        #[arg(long, value_name = "HASH")]
        intent: String,
        /// States that you checked: the change left nothing unknown
        ///
        /// Not applied, not needed, or a note or the ledger still names it.
        ///
        /// Or it is a delete whose calendar or list can no longer be reached.
        ///
        /// For the delete of a gone item only if it cannot be confirmed.
        #[arg(long)]
        not_applied: bool,
    },
}

// CLI Output Standard v1: failures print one `atask: <what>: <why>` line on
// stderr (each cause joined with ": ") and exit 1. Usage errors stay with
// clap, which exits 2. MCP reserves stdout for its JSON-RPC stream.
fn main() -> std::process::ExitCode {
    let cli = Cli::try_parse().unwrap_or_else(|mut error| {
        // clap offers the nearest option, also one that `calendar sync` refuses
        // beside the others or with provider: gws. `calendar` offers them too.
        if error
            .get(ContextKind::Usage)
            .is_some_and(|usage| usage.to_string().contains(" calendar "))
        {
            error.remove(ContextKind::SuggestedArg);
            error.remove(ContextKind::Suggested);
        }
        error.exit()
    });
    match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("atask: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    // The own messages of clap would lead a reader of gws to --simulate, or to a
    // usage that is refused too.
    if let Command::Calendar {
        command:
            CalendarCommand::Sync {
                dry_run,
                simulate,
                plan,
                ..
            },
    } = &cli.command
    {
        let refusal = if *dry_run && *simulate {
            Some("--dry-run and --simulate do not go together")
        } else if plan.is_some() && !simulate {
            Some("--plan goes only with --simulate")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            Cli::command()
                .error(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!("{refusal}. --simulate publishes a plan with the offline fixture. With provider: gws nothing is published yet (issue #59). For a preview, use --dry-run without --simulate and --plan"),
                )
                .exit();
        }
    }
    let workspace = match &cli.command {
        Command::Manifest { json } => {
            debug_assert!(*json);
            let manifest = atask_mcp::manifest();
            println!("{manifest}");
            return Ok(());
        }
        Command::Mcp => return atask_mcp::run(&cli.workspace),
        // Every refusal of a statement says so, also one before it is read.
        Command::Calendar {
            command: CalendarCommand::Settle { state: Some(_), .. },
        } => Workspace::open_fixture(&cli.workspace).context("nothing was changed")?,
        Command::Calendar { .. } | Command::Google { .. } => {
            Workspace::open_fixture(&cli.workspace)?
        }
        _ => Workspace::open(&cli.workspace)?,
    };
    let today = |day| Clock::for_day(&workspace, day);
    let change = |edit: Edit, action, clock: Clock| {
        workspace.change(&edit.path, &edit.expected_revision, action, &clock)
    };
    let result = match cli.command {
        Command::Manifest { .. } | Command::Mcp => {
            unreachable!("handled before opening the workspace")
        }
        Command::Calendar { command } => {
            let plan = match command {
                CalendarCommand::Sync {
                    simulate,
                    plan,
                    destination,
                    ..
                } => serde_json::to_value(workspace.calendar_sync(
                    destination.as_deref(),
                    simulate,
                    plan.as_deref(),
                )?)?,
                CalendarCommand::Settle {
                    note,
                    keep,
                    delete,
                    forget,
                    state,
                    ..
                } => match state {
                    None => workspace.note_events(&note)?,
                    Some(state) => workspace.settle_note_events(
                        &note,
                        keep.as_deref(),
                        &delete,
                        &forget,
                        &state,
                    )?,
                },
                CalendarCommand::Bridge { destination, .. } => {
                    workspace.calendar_bridge(destination.as_deref())?
                }
            };
            println!("{plan}");
            return Ok(());
        }
        Command::Google { command } => {
            let response = match command {
                GoogleCommand::Status => serde_json::to_value(workspace.status()?)?,
                GoogleCommand::Drain {
                    names,
                    dry_run: true,
                    settle_only,
                } => serde_json::to_value(workspace.drain_view(&names, settle_only)?)?,
                GoogleCommand::Drain {
                    names, settle_only, ..
                } => serde_json::to_value(workspace.drain(&names, settle_only)?)?,
                GoogleCommand::Retry { id } => {
                    workspace.retry(&id)?;
                    serde_json::json!({"requeued":id})
                }
                GoogleCommand::Confirm {
                    id,
                    intent,
                    remote_id,
                } => {
                    workspace.confirm_applied(&id, &intent, &remote_id)?;
                    serde_json::json!({"confirmed":id,"remoteId":remote_id})
                }
                GoogleCommand::Approve {
                    id,
                    intent,
                    not_applied,
                    new_item,
                } => {
                    let name = workspace.approve(&id, &intent, not_applied, new_item)?;
                    serde_json::json!({"approved":id,"name":name})
                }
                GoogleCommand::End {
                    id,
                    intent,
                    not_applied,
                } => {
                    let file = workspace.end(&id, &intent, not_applied)?;
                    serde_json::json!({"ended":id,"recordFile":file})
                }
            };
            println!("{response}");
            return Ok(());
        }
        Command::List => {
            println!("{}", serde_json::to_string(&workspace.list()?)?);
            return Ok(());
        }
        Command::Show { path } => workspace.show(&path),
        Command::Create { title, status } => workspace.create(&title, status),
        Command::Update {
            edit,
            title,
            status,
        } => change(
            edit,
            Change::Update {
                title: title.as_deref(),
                status,
            },
            Clock::default(),
        ),
        Command::Move { edit, bucket } => change(edit, Change::Move(&bucket), Clock::default()),
        Command::Complete { edit, day } => change(edit, Change::Complete, today(day)?),
        Command::Reopen { edit, day } => change(edit, Change::Reopen, today(day)?),
    }?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
