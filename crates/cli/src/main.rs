use anyhow::Result;
use atask_core::{Change, Clock, Status, Workspace};
use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Edit task notes offline")]
struct Cli {
    /// Workspace containing tasks/ and .maru/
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
    List,
    Show {
        path: String,
    },
    Create {
        title: String,
        #[arg(long, default_value = "active")]
        status: Status,
    },
    Update {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        status: Option<Status>,
    },
    Move {
        #[command(flatten)]
        edit: Edit,
        bucket: String,
    },
    Complete {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        day: Option<NaiveDate>,
    },
    Reopen {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        day: Option<NaiveDate>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let workspace = Workspace::open(&cli.workspace)?;
    let change = |edit: Edit, action, day| {
        let mut clock = Clock::default();
        if let Some(day) = day {
            clock.day = day;
        }
        workspace.change(&edit.path, &edit.expected_revision, action, &clock)
    };
    let result = match cli.command {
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
            None,
        ),
        Command::Move { edit, bucket } => change(edit, Change::Move(&bucket), None),
        Command::Complete { edit, day } => change(edit, Change::Complete, day),
        Command::Reopen { edit, day } => change(edit, Change::Reopen, day),
    }?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
