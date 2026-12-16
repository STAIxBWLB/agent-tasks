use anyhow::Result;
use atask_core::{Change, Clock, Status, Workspace};
use chrono::{NaiveDate, Utc};
use clap::{Args, Parser, Subcommand};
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
    /// `provider: gws` in workspace.config.yaml, drain runs the real client.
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
}

#[derive(Subcommand)]
enum CalendarCommand {
    /// Preview (--dry-run) or enqueue (--simulate) calendar operations.
    Sync {
        #[arg(
            long,
            required_unless_present = "simulate",
            conflicts_with = "simulate"
        )]
        dry_run: bool,
        /// Enqueue; google drain sends it
        #[arg(long)]
        simulate: bool,
        #[arg(long)]
        destination: Option<String>,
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
    /// Settle receipts, then send due records.
    Drain,
    /// Release one record for the next drain.
    Retry { id: String },
}

// CLI Output Standard v1: failures print one `atask: <what>: <why>` line on
// stderr (each cause joined with ": ") and exit 1. Usage errors stay with
// clap, which exits 2. stdout carries only the JSON result.
fn main() -> std::process::ExitCode {
    match run(Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("atask: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let workspace = match &cli.command {
        Command::Manifest { json } => {
            debug_assert!(*json);
            let manifest = serde_json::json!({
                "name": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
            });
            println!("{manifest}");
            return Ok(());
        }
        Command::Calendar { .. } | Command::Google { .. } => {
            Workspace::open_fixture(&cli.workspace)?
        }
        _ => Workspace::open(&cli.workspace)?,
    };
    // Only Today transitions need a logical day. Explicit --day wins;
    // otherwise use the desktop's, refusing before any write when its
    // settings cannot be read. Other edits never consult the settings.
    let today = |day: Option<NaiveDate>| -> Result<Clock> {
        match day {
            Some(day) => Ok(Clock {
                day,
                ..Clock::default()
            }),
            None => {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                Clock::logical(&workspace, home.as_deref(), Utc::now().fixed_offset())
            }
        }
    };
    let change = |edit: Edit, action, clock: Clock| {
        workspace.change(&edit.path, &edit.expected_revision, action, &clock)
    };
    let result = match cli.command {
        Command::Manifest { .. } => unreachable!("handled before opening the workspace"),
        Command::Calendar { command } => {
            let plan = match command {
                CalendarCommand::Sync {
                    simulate,
                    destination,
                    ..
                } => serde_json::to_value(
                    workspace.calendar_sync(destination.as_deref(), simulate)?,
                )?,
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
                GoogleCommand::Drain => serde_json::to_value(workspace.drain()?)?,
                GoogleCommand::Retry { id } => {
                    workspace.retry(&id)?;
                    serde_json::json!({"requeued":id})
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
