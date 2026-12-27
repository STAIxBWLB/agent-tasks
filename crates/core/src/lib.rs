//! Offline task notes. All mutations go through one locked, revision-checked path.
mod bridge;
pub mod calendar;
pub mod outbox;
mod provider;
mod simulation;
mod storage;
mod today;

use anyhow::{Context, Result, ensure};
use atask_frontmatter::Document;
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveTime, Timelike, Utc};
use chrono_tz::Tz;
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
    fn explicit(doc: &Document) -> Option<Self> {
        let text = doc
            .field("status")?
            .as_str()?
            .trim()
            .to_lowercase()
            .replace('_', "-");
        if text == "open" {
            Some(Self::Active)
        } else {
            text.parse().ok()
        }
    }

    fn read(doc: &Document, bucket: &str) -> Self {
        Self::explicit(doc).unwrap_or(match bucket {
            "archive" => Self::Done,
            "backlog" => Self::Backlog,
            _ => Self::Active,
        })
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
        .with_context(|| {
            format!(
                "invalid status {text:?}. Choose active, in-progress, done, cancelled or backlog"
            )
        })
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
fn check_bucket(bucket: &str) -> Result<()> {
    ensure!(
        BUCKETS.contains(&bucket),
        "invalid bucket {bucket:?}. Choose {}",
        BUCKETS.join(", ")
    );
    Ok(())
}

fn split(path: &str) -> Result<(&str, &str)> {
    let (bucket, file) = path
        .strip_prefix("tasks/")
        .and_then(|p| p.split_once('/'))
        .with_context(|| {
            format!("invalid task path {path:?}. Use tasks/<bucket>/<file>.md from atask list")
        })?;
    check_bucket(bucket)?;
    ensure!(
        !file.contains(['\\', ':', '\n', '\r'])
            && file
                .split('/')
                .all(|s| !s.is_empty() && !s.starts_with(['.', '_']))
            && file.to_ascii_lowercase().ends_with(".md"),
        "invalid task path {path:?}. Use a visible Markdown file from atask list without parent segments or backslashes"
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
            status: Status::read(doc, bucket),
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

/// The desktop's Today logical day: the civil date of `now - day_start` in
/// the configured time zone (Maru `logical_day`, src-tauri/src/today.rs).
pub fn logical_day(now: DateTime<Tz>, day_start: NaiveTime) -> NaiveDate {
    (now.naive_local() - Duration::seconds(day_start.num_seconds_from_midnight() as i64)).date()
}

const PASS_DAY: &str = "Pass --day YYYY-MM-DD to choose the logical day explicitly";

impl Clock {
    /// CLI and MCP transitions resolve the day before any write. An explicit
    /// day bypasses settings, including on platforms without an implicit day.
    pub fn for_day(ws: &Workspace, day: Option<NaiveDate>) -> Result<Self> {
        if let Some(day) = day {
            return Ok(Self {
                day,
                ..Self::default()
            });
        }
        let home = std::env::var_os("HOME");
        Self::logical(
            ws,
            home.as_deref().map(Path::new),
            Utc::now().fixed_offset(),
        )
    }

    /// Resolve an implicit day only for the supported desktop settings subset.
    /// The caller supplies HOME directly so an empty value cannot trigger a
    /// fallback to another profile. Explicit days bypass this path entirely.
    pub fn logical(
        ws: &Workspace,
        home: Option<&Path>,
        now: DateTime<FixedOffset>,
    ) -> Result<Self> {
        let (tz, day_start) = today_settings(ws, home)?;
        Ok(Self {
            day: logical_day(now.with_timezone(&tz), day_start),
            now,
        })
    }
}

fn read_setting(path: &Path, name: &str) -> Result<String> {
    let metadata = fs::metadata(path)
        .map_err(|e| anyhow::anyhow!("cannot inspect {name}: {e}. {PASS_DAY}"))?;
    // Opening a special file such as a FIFO could block the transition.
    ensure!(
        metadata.is_file(),
        "{name} is not a regular file. {PASS_DAY}"
    );
    fs::read_to_string(path).map_err(|e| anyhow::anyhow!("cannot read {name}: {e}. {PASS_DAY}"))
}

fn workspace_setting(ws: &Workspace, name: &str) -> Result<Option<String>> {
    let path = ws
        .checked(name)
        .with_context(|| format!("cannot inspect {name}. {PASS_DAY}"))?;
    if !path
        .try_exists()
        .with_context(|| format!("cannot inspect {name}. {PASS_DAY}"))?
    {
        return Ok(None);
    }
    read_setting(&path, name).map(Some)
}

// Maru 6c66d26 maru_dir.rs:801-817,968-979 merges this overlay last.
// A non-object can also replace a whole subtree and erase a global setting.
fn check_workspace_state(ws: &Workspace) -> Result<()> {
    const STATE: &str = ".maru/workspace-state.json";
    let Some(raw) = workspace_setting(ws, STATE)? else {
        return Ok(());
    };
    let state: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("{STATE} is not valid JSON. {PASS_DAY}"))?;
    ensure!(state.is_object(), "{STATE} must be an object. {PASS_DAY}");
    if let Some(tasks) = state.get("tasks") {
        ensure!(
            tasks.is_object() && tasks.get("timezone").is_none() && tasks.get("today").is_none(),
            "{STATE} may override desktop Today settings. {PASS_DAY}"
        );
    }
    Ok(())
}

fn today_settings(ws: &Workspace, home: Option<&Path>) -> Result<(Tz, NaiveTime)> {
    ensure!(
        cfg!(any(target_os = "macos", target_os = "linux")),
        "automatic Today settings are supported only on macOS and Linux. {PASS_DAY}"
    );
    let home = home.filter(|h| h.is_absolute()).with_context(|| {
        format!("HOME must be a nonempty absolute path to locate ~/.maru/settings.json. {PASS_DAY}")
    })?;
    let dir = home.join(".maru");
    let raw = read_setting(&dir.join("settings.json"), "~/.maru/settings.json")?;
    // Search permission can allow a known file to be read even if its
    // directory is unreadable. Probe each ancestor without listing entries.
    for parent in dir.ancestors() {
        fs::read_dir(parent).map_err(|e| {
            anyhow::anyhow!(
                "cannot read directory {} for ~/.maru/settings.json: {e}. {PASS_DAY}",
                parent.display()
            )
        })?;
    }
    check_workspace_state(ws)?;
    let settings: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("~/.maru/settings.json is not valid JSON. {PASS_DAY}"))?;
    let tasks = &settings["tasks"];
    let day_start = tasks["today"]["dayStart"]
        .as_str()
        .and_then(parse_hhmm)
        .with_context(|| {
            format!(
                "tasks.today.dayStart in ~/.maru/settings.json is missing or not HH:MM. {PASS_DAY}"
            )
        })?;
    let name = match workspace_timezone(ws)? {
        Some(name) => name,
        None => tasks["timezone"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .with_context(|| {
                format!("tasks.timezone in ~/.maru/settings.json is missing. {PASS_DAY}")
            })?,
    };
    let tz = name.parse::<Tz>().map_err(|_| {
        anyhow::anyhow!("the configured Today time zone is not an IANA time zone. {PASS_DAY}")
    })?;
    Ok((tz, day_start))
}

// The shape Maru 6c66d26 requires to load workspace.config.yaml
// (src-tauri/src/workspace.rs WorkspaceConfig). Reject a present file if
// any required field fails, even when the timezone alone looks usable.
#[derive(Deserialize, Serialize)]
struct DesktopConfig {
    version: u32,
    #[serde(default)]
    owner: Option<DesktopOwner>,
    paths: DesktopPaths,
    #[serde(default)]
    ssot: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    skills: std::collections::BTreeMap<String, serde_yaml::Value>,
    #[serde(default)]
    inbox: std::collections::BTreeMap<String, serde_yaml::Value>,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, serde_yaml::Value>,
}

#[derive(Deserialize, Serialize)]
struct DesktopPaths {
    #[serde(default)]
    primary: Option<String>,
    #[serde(default)]
    vault: Option<String>,
    #[serde(default)]
    mirror: Option<String>,
    #[serde(default)]
    private: Option<serde_yaml::Value>,
    #[serde(default)]
    public: Option<serde_yaml::Value>,
}

#[derive(Deserialize, Serialize)]
struct DesktopOwner {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    affiliation: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    emails: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    github: Option<String>,
}

fn workspace_timezone(ws: &Workspace) -> Result<Option<String>> {
    let Some(raw) = workspace_setting(ws, "workspace.config.yaml")? else {
        return Ok(None);
    };
    let config = serde_yaml::from_str::<DesktopConfig>(&raw).map_err(|_| {
        anyhow::anyhow!("workspace.config.yaml does not match the desktop schema. {PASS_DAY}")
    })?;
    // The desktop sends the whole config to the frontend as JSON. A YAML
    // mapping with a complex key anywhere can prevent that handoff.
    let config = serde_json::to_value(config).with_context(|| {
        format!("workspace.config.yaml cannot be represented as desktop JSON. {PASS_DAY}")
    })?;
    // settings.ts:879-892 validates the preferred provider before *any*
    // workspace override applies. A present mso key wins even when null.
    if let Some(providers) = config.get("io").and_then(|io| io.get("providers")) {
        for key in ["mso", "outlook"] {
            if let Some(provider) = providers.get(key) {
                ensure!(
                    provider.is_object(),
                    "io.providers.{key} in workspace.config.yaml must be a mapping. {PASS_DAY}"
                );
                break;
            }
        }
    }
    // Detect the desktop's aliases in precedence order (settings.ts:1085-1107).
    // Only the canonical override is in the CLI's supported settings subset.
    let Some((section, table)) = ["task_management", "tasks"]
        .iter()
        .find_map(|key| config.get(*key).filter(|v| v.is_object()).map(|v| (key, v)))
    else {
        return Ok(None);
    };
    let Some((key, value)) = ["timezone", "time_zone", "tz"]
        .iter()
        .find_map(|key| table.get(key).map(|v| (key, v)))
    else {
        return Ok(None);
    };
    ensure!(
        *section == "task_management" && *key == "timezone",
        "{section}.{key} in workspace.config.yaml is an unsupported time zone alias. {PASS_DAY}"
    );
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Some(s.to_owned()))
        .with_context(|| {
            format!("{section}.{key} in workspace.config.yaml is empty or not text. {PASS_DAY}")
        })
}

// Strict HH:MM with two ASCII digits each, as the desktop's
// TODAY_HHMM_PATTERN and parse_day_start.
fn parse_hhmm(value: &str) -> Option<NaiveTime> {
    let (hour, minute) = value.trim().split_once(':')?;
    let digits = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(hour) || !digits(minute) {
        return None;
    }
    NaiveTime::from_hms_opt(hour.parse().ok()?, minute.parse().ok()?, 0)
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
        let raw = fs::read_to_string(self.checked(path)?).with_context(|| {
            format!("cannot read {path:?}. Check its path with atask list and verify read access")
        })?;
        Document::parse(&raw).with_context(|| {
            format!("cannot parse {path:?}. Repair the YAML frontmatter before editing")
        })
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
                let e = match e {
                    Ok(entry) => entry,
                    Err(error) => {
                        eprintln!(
                            "skipping unreadable entry: {error}. Check the path and read permissions"
                        );
                        continue;
                    }
                };
                if e.file_type().is_file()
                    && e.path()
                        .extension()
                        .is_some_and(|s| s.eq_ignore_ascii_case("md"))
                {
                    let relative = e.path().strip_prefix(&self.root)?;
                    let Some(name) = relative.to_str() else {
                        eprintln!(
                            "skipping {relative:?}: invalid UTF-8 path. Rename it using UTF-8"
                        );
                        continue;
                    };
                    let p = name.replace(std::path::MAIN_SEPARATOR, "/");
                    match self.show(&p) {
                        Ok(row) => rows.push(row),
                        Err(error) => eprintln!("skipping {p:?}: {error:#}"),
                    }
                }
            }
        }
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(rows)
    }

    pub fn create(&self, title: &str, status: Status) -> Result<Task> {
        ensure!(
            !title.trim().is_empty(),
            "empty title. Supply a non-empty title containing visible text"
        );
        ensure!(
            !matches!(status, Status::Done | Status::Cancelled),
            "cannot create a {} task. Choose active, in-progress or backlog first",
            status.name()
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
        atomic(&self.checked(&path)?, doc.raw().as_bytes(), true).with_context(|| {
            format!("cannot create task note {path:?}. Check directory permissions and run atask list before retrying")
        })?;
        Ok(row)
    }

    // The desktop rebinds the path even for inactive claims. Only it can
    // safely update the claim and its lifecycle under the identity lock.
    fn ensure_unclaimed(&self, doc: &Document) -> Result<()> {
        let Some(id) = text(doc, "taskId") else {
            return Ok(());
        };
        if id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            let claim = self.checked(format!(".maru/task-execution/{id}.json"))?;
            ensure!(
                !claim.try_exists()?,
                "task {id} has a desktop execution claim, so only the desktop app (Maru) may change its note. With provider gws keep the app closed and leave the claim and every record as they are until the person decides: see \"While a live record is not settled\" in docs/live-run.md"
            );
        }
        Ok(())
    }

    // For a check whose error has the person change this note. The claim comes
    // first, because only the desktop app may change a claimed note.
    fn claim_first(&self, doc: &Document, checked: Result<()>) -> Result<()> {
        checked.or_else(|error| self.ensure_unclaimed(doc).and(Err(error)))
    }

    // The same for a note that the check knows by its path. One that cannot be
    // read shows no claim, and nobody can edit it as it is.
    fn claim_first_at(&self, path: &str, checked: Result<()>) -> Result<()> {
        checked.or_else(|error| {
            let raw = match self.projected(path) {
                Some(text) => Some(text.clone()),
                None => self
                    .checked(path)
                    .ok()
                    .and_then(|p| fs::read_to_string(p).ok()),
            };
            match raw.and_then(|raw| Document::parse(&raw).ok()) {
                Some(doc) => self.claim_first(&doc, Err(error)),
                None => Err(error),
            }
        })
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
            let id = v.as_str().context("invalid taskId type. Check the original identity and quote it as a YAML string in the note")?;
            ensure!(
                !id.is_empty() && id.trim() == id,
                "invalid taskId. Verify the original identity and use a non-empty string without surrounding whitespace"
            );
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
        ensure!(
            source.try_exists()?,
            "task conflict: note {path:?} moved or removed. Run atask list to locate it"
        );
        let mut doc = self.load(path)?;
        let before = Task::read(path, &doc)?;
        ensure!(
            before.revision == expected,
            "task conflict: revision changed for {path:?}. Run atask show again and use the new revision"
        );
        self.ensure_unclaimed(&doc)?;
        let mut target = bucket;
        let mut transition = None;
        match change {
            Change::Move(to) => {
                check_bucket(to)?;
                if to == "archive" && bucket != to && before.status != Status::Cancelled {
                    self.allow_completion(&doc)?;
                }
                ensure!(
                    to == bucket
                        || Status::explicit(&doc).is_some()
                        || (to != "archive" && bucket != "archive"),
                    "moving this note would change its implicit completion status. Use complete or reopen instead"
                );
                target = to;
            }
            Change::Update { title, status } => {
                ensure!(
                    title.is_some() || status.is_some(),
                    "no edit requested. Provide --title or --status"
                );
                if let Some(title) = title {
                    ensure!(
                        !title.trim().is_empty(),
                        "empty title. Supply a non-empty title containing visible text"
                    );
                    doc.patch("title", Some(title.trim()))?;
                }
                if let Some(s) = status {
                    ensure!(
                        s != Status::Done,
                        "done requires a completion transition. Please use complete to set the completion dates"
                    );
                    ensure!(
                        before.status != Status::Done,
                        "this task is done. Please use reopen to clear completion dates before changing its status"
                    );
                    doc.patch("status", Some(s.name()))?;
                    if s != before.status {
                        target = s.bucket();
                    }
                }
            }
            Change::Complete | Change::Reopen => {
                let completing = matches!(change, Change::Complete);
                if completing {
                    self.allow_completion(&doc)?;
                }
                ensure!(
                    completing != (before.status == Status::Done),
                    "task conflict: current status is {}. Run atask show again. Complete requires an unfinished task and reopen requires done",
                    before.status.name()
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
            revision(
                &fs::read(&source)
                    .with_context(|| format!("cannot recheck {path:?}. Run atask show again"))?
            ) == expected,
            "task conflict: revision changed for {path:?}. Run atask show again and use the new revision"
        );
        // A failed sync can follow a successful replacement. Describe the
        // attempted step without promising rollback or a particular location.
        let failure = |step: &str| {
            format!(
                "cannot {step} for {path:?} (target {dest:?}). Changes may be partial. \
                 Run atask list to locate the note, check its status and revision with atask show, \
                 and inspect .maru/today/outbox before retrying"
            )
        };
        let pending = if let Some(status) = transition {
            self.prepare(&before, &doc, status, clock)
                .with_context(|| failure("prepare outbox record"))?
        } else {
            None
        };
        if row.revision != before.revision {
            atomic(&source, doc.raw().as_bytes(), false)
                .with_context(|| failure("write task note"))?;
        }
        if let Some(record) = pending {
            record
                .ready()
                .with_context(|| failure("mark outbox record ready"))?;
        }
        if dest != path {
            fs::create_dir_all(final_path.parent().unwrap())
                .with_context(|| failure("create destination directory"))?;
            ensure!(
                !final_path
                    .try_exists()
                    .with_context(|| failure("check destination"))?,
                "task conflict: destination is occupied. {}",
                failure("move task note")
            );
            fs::rename(source, final_path).with_context(|| failure("move task note"))?;
        }
        if let Some(status) = transition {
            self.reflect(&before, &row, status, clock);
        }
        Ok(row)
    }
}
