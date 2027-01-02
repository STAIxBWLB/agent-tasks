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
    /// Only the nested checks use and fill it, and one view shares it.
    pub(crate) on_disk: Arc<crate::outbox::OnDisk>,
}

/// A path as one note. See `Workspace::note_file`.
#[derive(Clone)]
pub(crate) struct NoteFile {
    pub(crate) file: PathBuf,
    there: bool,
    pub(crate) folded: String,
}

impl NoteFile {
    /// The volume says which files are one. About a note that is gone nobody can
    /// ask it, so that one is the same if it could be. A directory is no note.
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.file == other.file || (self.folded == other.folded && !(self.there && other.there))
    }
}

/// Equal for all paths that a volume may take as one: it can ignore case and
/// the Unicode form. The way through upper case joins what lower case keeps
/// apart, such as both forms of a small sigma.
pub(crate) fn folded(path: &str) -> String {
    let chars = path.nfd().flat_map(char::to_lowercase);
    let chars = chars.flat_map(char::to_uppercase);
    chars.flat_map(char::to_lowercase).nfd().collect()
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

    /// To compare this path with others that can be gone, see `NoteFile::same`.
    pub(crate) fn note_file(&self, path: &str) -> NoteFile {
        let file = self.identity(path);
        NoteFile {
            there: file.is_file(),
            file,
            folded: folded(path),
        }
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
        #[cfg(test)]
        crate::outbox::clock::read();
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
    fs::create_dir_all(parent(path)?)?;
    atomic_within(path, bytes, new)
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .context("invalid file path. Choose a file inside a workspace directory")
}

/// The cause of a failed write whose file is in place all the same.
#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct Unsynced;

impl std::fmt::Display for Unsynced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file was written, but its folder could not be synced")
    }
}

/// As `atomic`, but only in a directory that is there.
pub(crate) fn atomic_within(path: &Path, bytes: &[u8], new: bool) -> Result<()> {
    let parent = parent(path)?;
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
    File::open(parent)
        .and_then(|folder| folder.sync_all())
        .context(Unsynced)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The folder can be written but not opened, so only its sync fails.
    #[cfg(unix)]
    #[test]
    fn a_write_says_whether_only_the_sync_of_its_folder_failed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |m| fs::set_permissions(dir.path(), fs::Permissions::from_mode(m)).unwrap();
        mode(0o300);
        if fs::read_dir(dir.path()).is_ok() {
            return; // root opens every folder
        }
        let path = dir.path().join("a");
        let (first, second) = (
            atomic_within(&path, b"1", true).unwrap_err(),
            atomic_within(&path, b"2", true).unwrap_err(),
        );
        mode(0o700);
        assert!(first.is::<Unsynced>(), "{first:#}");
        assert!(!second.is::<Unsynced>(), "{second:#}");
        assert_eq!(fs::read(&path).unwrap(), b"1");
    }

    // Every pair is one file on some volume that is in use.
    #[test]
    fn folded_paths_are_equal_where_a_volume_may_take_them_as_one() {
        for (a, b) in [
            ("tasks/A.md", "tasks/a.md"),
            ("tasks/회의.md", "tasks/회의.md"),
            ("tasks/Größe.md", "tasks/GRÖSSE.MD"),
            ("tasks/ΟΔΟΣ.md", "tasks/οδος.md"),
            ("tasks/οδοσ.md", "tasks/οδος.md"),
        ] {
            let split: String = b.nfd().collect();
            assert_eq!(folded(a), folded(b));
            assert_eq!(folded(a), folded(&split));
        }
        // It also joins paths that a volume can keep apart. "A note with two events"
        // in docs/live-run.md gives the rule, this pair and `Größe.md`.
        assert_eq!(folded("i.md"), folded("ı.md"));
        assert_ne!(folded("tasks/a.md"), folded("tasks/b.md"));
        assert_ne!(folded("tasks/a.md"), folded("calendar/a.md"));
    }

    #[test]
    fn a_directory_does_not_count_as_the_file_of_a_note() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in [".maru", "tasks/A.md"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        let ws = Workspace::open(tmp.path()).unwrap();
        if tmp.path().join("tasks/a.md").exists() {
            return; // one path on this volume
        }
        std::fs::write(tmp.path().join("tasks/a.md"), "").unwrap();
        assert!(ws.note_file("tasks/A.md").same(&ws.note_file("tasks/a.md")));
    }

    /// "Checking for notes with two names" in docs/live-run.md says both.
    #[test]
    fn a_hard_link_is_a_note_of_its_own_until_a_write_parts_the_names() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in [".maru", "tasks", "calendar"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        let (a, b) = (
            tmp.path().join("tasks/a.md"),
            tmp.path().join("calendar/b.md"),
        );
        std::fs::write(&a, "old").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let mut ws = Workspace::open(tmp.path()).unwrap();
        assert!(
            !ws.note_file("tasks/a.md")
                .same(&ws.note_file("calendar/b.md"))
        );
        ws.write_note("tasks/a.md".into(), "old", "new".into(), "changed")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old");
    }
}
