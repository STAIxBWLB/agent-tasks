use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

pub struct Workspace {
    pub(crate) root: PathBuf,
}

impl Workspace {
    pub fn open(root: &Path) -> Result<Self> {
        let workspace = Self {
            root: root.canonicalize().context("workspace not found")?,
        };
        for name in ["tasks", ".maru"] {
            ensure!(
                workspace.checked(name)?.is_dir(),
                "expected workspace directory {name}"
            );
        }
        Ok(workspace)
    }

    /// All cooperating writers take the same OS lock before reading a revision.
    pub fn lock(&self) -> Result<File> {
        let dir = self.checked(".maru")?;
        #[cfg(unix)]
        let file = File::open(dir)?;
        #[cfg(not(unix))]
        let file = {
            ensure!(dir.is_dir(), "missing state directory");
            File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(self.checked(".maru/atask.lock")?)?
        };
        file.lock().context("cannot lock workspace")?;
        Ok(file)
    }

    // Check every existing component, including dangling links and state paths.
    pub(crate) fn checked(&self, relative: impl AsRef<Path>) -> Result<PathBuf> {
        let mut path = self.root.clone();
        for part in relative.as_ref().components() {
            let Component::Normal(name) = part else {
                bail!("invalid workspace path")
            };
            path.push(name);
            match fs::symlink_metadata(&path) {
                Ok(meta) => ensure!(meta.is_dir() || meta.is_file(), "unsafe workspace path"),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(path)
    }

    pub(crate) fn destination(&self, relative: &str) -> Result<String> {
        let candidate = self.checked(relative)?;
        if !candidate.try_exists()? {
            return Ok(relative.into());
        }
        let (stem, ext) = relative.rsplit_once('.').context("missing extension")?;
        for i in 2..1000 {
            let name = format!("{stem}-{i}.{ext}");
            if !self.checked(&name)?.try_exists()? {
                return Ok(name);
            }
        }
        bail!("task destination occupied")
    }
}

pub(crate) fn atomic(path: &Path, bytes: &[u8], new: bool) -> Result<()> {
    let parent = path.parent().context("invalid file path")?;
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    if !new {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "expected regular file");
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
