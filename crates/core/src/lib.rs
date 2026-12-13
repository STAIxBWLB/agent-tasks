//! Offline task notes. All mutations go through one locked, revision-checked path.
mod storage;
mod today;

use anyhow::{Context, Result, ensure};
use atask_frontmatter::Document;
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
pub use storage::Workspace;
use storage::atomic;
use uuid::Uuid;
use walkdir::WalkDir;

pub fn revision(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Active,
    InProgress,
    Done,
    Cancelled,
    Backlog,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::InProgress => "in-progress",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Backlog => "backlog",
        }
    }
    fn bucket(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Done | Self::Cancelled => "archive",
            _ => "active",
        }
    }
    fn read(doc: &Document, bucket: &str) -> Result<Self> {
        let Some(value) = doc.field("status") else {
            return Ok(match bucket {
                "archive" => Self::Done,
                "backlog" => Self::Backlog,
                _ => Self::Active,
            });
        };
        let text = value
            .as_str()
            .context("invalid status")?
            .trim()
            .to_lowercase()
            .replace('_', "-");
        if text == "open" {
            Ok(Self::Active)
        } else {
            text.parse()
        }
    }
}

impl std::str::FromStr for Status {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> Result<Self> {
        [
            Self::Active,
            Self::InProgress,
            Self::Done,
            Self::Cancelled,
            Self::Backlog,
        ]
        .into_iter()
        .find(|s| s.name() == text)
        .context("expected active, in-progress, done, cancelled or backlog")
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub path: String,
    pub task_id: String,
    pub title: String,
    pub status: Status,
    pub revision: String,
}

fn text(doc: &Document, key: &str) -> Option<String> {
    let v = doc.field(key)?;
    if v.is_number() || v.is_bool() {
        return serde_json::to_string(v).ok();
    }
    Some(v.as_str()?.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

const BUCKETS: [&str; 4] = ["active", "backlog", "archive", "calendar"];
fn split(path: &str) -> Result<(&str, &str)> {
    let (bucket, file) = path
        .strip_prefix("tasks/")
        .and_then(|p| p.split_once('/'))
        .context("expected tasks/<bucket>/<file>.md")?;
    ensure!(
        BUCKETS.contains(&bucket)
            && !file.contains(['\\', ':', '\n', '\r'])
            && file
                .split('/')
                .all(|s| !s.is_empty() && !s.starts_with(['.', '_']))
            && file.to_ascii_lowercase().ends_with(".md"),
        "invalid task path"
    );
    Ok((bucket, file))
}

impl Task {
    fn read(path: &str, doc: &Document) -> Result<Self> {
        let (bucket, file) = split(path)?;
        let title = text(doc, "title")
            .or_else(|| text(doc, "name"))
            .or_else(|| {
                doc.body().lines().find_map(|s| {
                    Some(s.trim_start().strip_prefix("# ")?.trim())
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned)
                })
            })
            .unwrap_or_else(|| {
                Path::new(file)
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            });
        Ok(Self {
            path: path.into(),
            task_id: text(doc, "taskId").unwrap_or_else(|| path.into()),
            title,
            status: Status::read(doc, bucket)?,
            revision: revision(doc.raw().as_bytes()),
        })
    }
}

pub enum Change<'a> {
    Update {
        title: Option<&'a str>,
        status: Option<Status>,
    },
    Move(&'a str),
    Complete,
    Reopen,
}

pub struct Clock {
    pub now: DateTime<FixedOffset>,
    pub day: NaiveDate,
}

impl Default for Clock {
    fn default() -> Self {
        let now = Utc::now().fixed_offset();
        Self {
            day: now.date_naive(),
            now,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Policy {
    task_id: String,
    required: bool,
    #[serde(rename = "revision")]
    _revision: String,
    #[serde(rename = "tasksRoot")]
    _root: Option<String>,
}

impl Workspace {
    fn load(&self, path: &str) -> Result<Document> {
        split(path)?;
        Document::parse(&fs::read_to_string(self.checked(path)?)?)
    }
    pub fn show(&self, path: &str) -> Result<Task> {
        Task::read(path, &self.load(path)?)
    }
    pub fn list(&self) -> Result<Vec<Task>> {
        let mut rows = Vec::new();
        for bucket in BUCKETS {
            let dir = self.checked(format!("tasks/{bucket}"))?;
            if !dir.try_exists()? {
                continue;
            }
            for e in WalkDir::new(dir)
                .into_iter()
                .filter_entry(|e| !e.file_name().to_string_lossy().starts_with(['.', '_']))
            {
                let e = e?;
                if e.file_type().is_file()
                    && e.path()
                        .extension()
                        .is_some_and(|s| s.eq_ignore_ascii_case("md"))
                {
                    let p = e
                        .path()
                        .strip_prefix(&self.root)?
                        .to_str()
                        .context("invalid task name")?
                        .replace(std::path::MAIN_SEPARATOR, "/");
                    rows.push(self.show(&p).with_context(|| format!("cannot read {p}"))?);
                }
            }
        }
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(rows)
    }

    pub fn create(&self, title: &str, status: Status) -> Result<Task> {
        ensure!(!title.trim().is_empty(), "empty title");
        ensure!(
            !matches!(status, Status::Done | Status::Cancelled),
            "create an unfinished task first"
        );
        let _lock = self.lock()?;
        let id = Uuid::new_v4().to_string();
        let slug = title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .to_lowercase();
        let stem = if slug.is_empty() {
            "task".into()
        } else {
            slug.chars().take(48).collect::<String>()
        };
        let path = self.destination(&format!(
            "tasks/{}/{}-{stem}.md",
            status.bucket(),
            Utc::now().format("%y%m%d")
        ))?;
        let mut doc = Document::parse("")?;
        doc.patch("taskId", Some(&id))?;
        doc.patch("title", Some(title.trim()))?;
        doc.patch("status", Some(status.name()))?;
        let row = Task::read(&path, &doc)?;
        atomic(&self.checked(&path)?, doc.raw().as_bytes(), true)?;
        Ok(row)
    }

    fn allow_completion(&self, doc: &Document) -> Result<()> {
        const REFUSAL: &str =
            "maruCompletionRequired: review and accept completion in the Maru desktop app";
        // YAML merge keys may supply policy through an alias.
        ensure!(doc.field("<<").is_none(), REFUSAL);
        if let Some(v) = doc.field("maruCompletionRequired") {
            ensure!(v.as_bool() == Some(false), REFUSAL)
        }
        if let Some(v) = doc.field("maruCompletionPolicyRevision") {
            ensure!(
                v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 128),
                REFUSAL
            );
        }
        if let Some(v) = doc.field("taskId") {
            let id = v.as_str().context(REFUSAL)?;
            ensure!(!id.is_empty() && id.trim() == id, REFUSAL);
            let file = self.checked(format!(
                ".maru/task-completion/policies/{}.json",
                revision(id.as_bytes())
            ))?;
            if file.try_exists()? {
                let p: Policy = serde_json::from_slice(&fs::read(file)?).context(REFUSAL)?;
                ensure!(p.task_id == id && !p.required, REFUSAL);
            }
        }
        Ok(())
    }

    pub fn change(
        &self,
        path: &str,
        expected: &str,
        change: Change<'_>,
        clock: &Clock,
    ) -> Result<Task> {
        let _lock = self.lock()?;
        let (bucket, file) = split(path)?;
        let source = self.checked(path)?;
        ensure!(source.try_exists()?, "task conflict: note moved or removed");
        let mut doc = self.load(path)?;
        let before = Task::read(path, &doc)?;
        ensure!(
            before.revision == expected,
            "task conflict: revision changed"
        );
        let mut target = bucket;
        let mut transition = None;
        match change {
            Change::Move(to) => {
                ensure!(BUCKETS.contains(&to), "invalid bucket");
                if to == "archive" && bucket != to && before.status != Status::Cancelled {
                    self.allow_completion(&doc)?;
                }
                ensure!(
                    to == bucket
                        || doc.field("status").is_some()
                        || (to != "archive" && bucket != "archive"),
                    "use complete or reopen for implicit status"
                );
                target = to;
            }
            Change::Update { title, status } => {
                ensure!(
                    title.is_some() || status.is_some(),
                    "provide a title or status"
                );
                if let Some(title) = title {
                    ensure!(!title.trim().is_empty(), "empty title");
                    doc.patch("title", Some(title.trim()))?;
                }
                if let Some(s) = status {
                    ensure!(s != Status::Done, "use complete");
                    ensure!(before.status != Status::Done, "use reopen");
                    doc.patch("status", Some(s.name()))?;
                    target = s.bucket();
                }
            }
            Change::Complete | Change::Reopen => {
                let completing = matches!(change, Change::Complete);
                if completing {
                    self.allow_completion(&doc)?;
                }
                ensure!(
                    completing != (before.status == Status::Done),
                    "task conflict: already in requested state"
                );
                let status = if completing {
                    Status::Done
                } else {
                    Status::Active
                };
                doc.patch("status", Some(status.name()))?;
                doc.patch("done", completing.then_some(clock.day.to_string().as_str()))?;
                doc.patch(
                    "completedAt",
                    completing.then_some(clock.now.to_rfc3339().as_str()),
                )?;
                target = status.bucket();
                transition = Some(status);
            }
        }
        let dest = if target == bucket {
            path.into()
        } else {
            self.destination(&format!("tasks/{target}/{file}"))?
        };
        let final_path = self.checked(&dest)?;
        let row = Task::read(&dest, &doc)?;
        ensure!(
            revision(&fs::read(&source)?) == expected,
            "task conflict: revision changed"
        );
        let pending = if let Some(status) = transition {
            self.prepare(&before, &doc, status, clock)?
        } else {
            None
        };
        if row.revision != before.revision {
            atomic(&source, doc.raw().as_bytes(), false)?;
        }
        if let Some(record) = pending {
            record.ready()?;
        }
        if dest != path {
            fs::create_dir_all(final_path.parent().unwrap())?;
            ensure!(
                !final_path.try_exists()?,
                "task conflict: destination occupied"
            );
            fs::rename(source, final_path)?;
        }
        if let Some(status) = transition {
            self.reflect(&before, &row, status, clock);
        }
        Ok(row)
    }
}
