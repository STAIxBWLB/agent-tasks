use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tempfile::NamedTempFile;
use unicode_normalization::UnicodeNormalization;

pub struct Workspace {
    pub(crate) root: PathBuf,
    /// Note text a preview reads in place of the file, because replay would
    /// write it first. The key is the note's `identity`, not the path a record
    /// names it by. Always empty outside a preview.
    projected: BTreeMap<PathBuf, String>,
    /// A preview runs the code that writes, and nothing it saves reaches disk.
    pub(crate) preview: bool,
    /// The checks behind an offered approval run here. A reason they come across
    /// offers none itself, or two records that wait for each other never end.
    pub(crate) nested: bool,
    /// The links of every note on disk, if a preview has read them all. Only
    /// the nested checks use it: the preview may have projected other links.
    pub(crate) links: Option<crate::calendar::Links>,
    /// For the nested checks too. They fill it, and one view shares it.
    pub(crate) on_disk: Arc<crate::outbox::OnDisk>,
}

impl Workspace {
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_dirs(root, &["tasks", ".maru"])
    }

    /// A calendar fixture can omit a note root. The ledger determines
    /// whether that omission would invalidate a deletion.
    pub fn open_fixture(root: &Path) -> Result<Self> {
        let ws = Self::open_dirs(root, &[".maru"])?;
        // An explicit provider is validated when the provider opens.
        if crate::simulation::explicit_provider(&ws)?.is_some() {
            return Ok(ws);
        }
        ensure!(
            ws.checked("atask-fixture.json")?.is_file(),
            "offline simulation only. Select an isolated workspace with atask-fixture.json"
        );
        Ok(ws)
    }

    fn open_dirs(root: &Path, dirs: &[&str]) -> Result<Self> {
        let workspace = Self {
            root: root.canonicalize().with_context(|| {
                format!("workspace {} not found. Check --workspace", root.display())
            })?,
            projected: BTreeMap::new(),
            preview: false,
            nested: false,
            links: None,
            on_disk: Arc::default(),
        };
        for name in dirs {
            ensure!(
                workspace.checked(name)?.is_dir(),
                "missing workspace directory {name}. Select a workspace containing tasks/ and .maru/ with --workspace"
            );
        }
        Ok(workspace)
    }

    /// The same workspace for one replay, on copies when it is a preview.
    pub(crate) fn replay(&self, preview: bool) -> Self {
        Self {
            root: self.root.clone(),
            projected: BTreeMap::new(),
            preview,
            nested: self.nested,
            links: None,
            on_disk: Arc::default(),
        }
    }

    /// One value for every path that names the same file, such as another case
    /// on a case-insensitive volume.
    pub(crate) fn identity(&self, path: &str) -> PathBuf {
        self.checked(path)
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .unwrap_or_else(|| self.root.join(path))
    }

    /// Whether two paths may name one note. Only the volume knows which spellings
    /// it takes for the same file, and it cannot tell for a file that is gone.
    /// Then paths that differ only in case or normalization count as one.
    pub(crate) fn may_be_one(&self, a: &str, b: &str) -> bool {
        if a == b || self.identity(a) == self.identity(b) {
            return true;
        }
        let gone = |path: &str| !self.root.join(path).exists();
        (gone(a) || gone(b)) && self.folded(a) == self.folded(b)
    }

    // The nearest folder that exists still has one identity.
    fn folded(&self, path: &str) -> String {
        let full = self.root.join(path);
        let known = (full.ancestors())
            .find_map(|dir| Some((dir.canonicalize().ok()?, full.strip_prefix(dir).ok()?)));
        let full = known.map_or(full.clone(), |(dir, rest)| dir.join(rest));
        let lower = full.to_string_lossy().nfd().collect::<String>();
        lower.to_lowercase().nfd().collect()
    }

    /// What a preview would have written to this note before now.
    pub(crate) fn projected(&self, path: &str) -> Option<&String> {
        if self.projected.is_empty() {
            return None;
        }
        self.projected.get(&self.identity(path))
    }

    /// Publish a note edit planned from `old`, or project it in a preview.
    pub(crate) fn write_note(
        &mut self,
        path: String,
        old: &str,
        new: String,
        changed: &'static str,
    ) -> Result<()> {
        if self.preview {
            self.projected.insert(self.identity(&path), new);
            return Ok(());
        }
        let file = self.checked(&path)?;
        ensure!(fs::read_to_string(&file)? == old, changed);
        atomic(&file, new.as_bytes(), false)
    }

    /// All cooperating writers take the same OS lock before reading a revision.
    pub fn lock(&self) -> Result<File> {
        let dir = self.checked(".maru")?;
        ensure!(
            dir.is_dir(),
            "missing state directory .maru/. Check --workspace before retrying"
        );
        #[cfg(unix)]
        let file = File::open(dir);
        #[cfg(not(unix))]
        let file = {
            File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(self.checked(".maru/atask.lock")?)
        };
        let file = file.context(
            "cannot open workspace lock. Check permissions on .maru/ and verify --workspace",
        )?;
        file.lock().context("cannot acquire workspace lock. Check permissions on .maru/ and verify the filesystem supports file locking")?;
        Ok(file)
    }

    // Check every existing component, including dangling links and state paths.
    pub(crate) fn checked(&self, relative: impl AsRef<Path>) -> Result<PathBuf> {
        let mut path = self.root.clone();
        for part in relative.as_ref().components() {
            let Component::Normal(name) = part else {
                bail!(
                    "invalid workspace path {:?}. Use a relative path without parent segments",
                    relative.as_ref()
                )
            };
            path.push(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) => ensure!(
                    meta.is_dir() || meta.is_file(),
                    "unsafe workspace path {}. Use regular files and directories without symbolic links",
                    path.display()
                ),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "cannot inspect {}. Check parent directories and read permissions",
                            path.display()
                        )
                    });
                }
            }
        }
        Ok(path)
    }

    pub(crate) fn destination(&self, relative: &str) -> Result<String> {
        let candidate = self.checked(relative)?;
        if !candidate.try_exists()? {
            return Ok(relative.into());
        }
        let (stem, ext) = relative
            .rsplit_once('.')
            .context("missing task extension. Use a .md file")?;
        for i in 2..1000 {
            let name = format!("{stem}-{i}.{ext}");
            if !self.checked(&name)?.try_exists()? {
                return Ok(name);
            }
        }
        bail!(
            "task destination occupied for {relative:?}. Free a name in the destination bucket and retry"
        )
    }
}

pub(crate) fn atomic(path: &Path, bytes: &[u8], new: bool) -> Result<()> {
    let parent = path
        .parent()
        .context("invalid file path. Choose a file inside a workspace directory")?;
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    if !new {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file(),
            "expected regular file at {}. Choose a regular file inside the workspace without symbolic links",
            path.display()
        );
        temp.as_file().set_permissions(meta.permissions())?;
    }
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    if new {
        temp.persist_noclobber(path)?;
    } else {
        temp.persist(path)?;
    }
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}
