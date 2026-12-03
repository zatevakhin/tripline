//! Reads the Git revision that `verify` compares with.

use gix::objs::tree::EntryKind;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) struct BaseRevision {
    repo: gix::Repository,
    /// The revision's root tree.
    tree: gix::ObjectId,
    /// The repository's working tree.
    pub(crate) workdir: PathBuf,
    /// The workspace directory, relative to the working tree.
    pub(crate) dir: PathBuf,
    /// The revision as given, such as `main`.
    pub(crate) name: String,
}

impl BaseRevision {
    /// Opens `revision` in the repository that contains the workspace of `lockfile`.
    pub(crate) fn open(lockfile: &Path, revision: &str) -> Result<Self, String> {
        let dir = lockfile
            .parent()
            .ok_or("tripline.lock has no parent directory")?;
        let repo = gix::discover(dir)
            .map_err(|error| format!("{}: not in a Git repository: {error}", dir.display()))?;
        let canonical = |path: &Path| {
            fs::canonicalize(path).map_err(|error| format!("{}: {error}", path.display()))
        };
        let workdir = canonical(
            repo.workdir()
                .ok_or("the Git repository has no working tree")?,
        )?;
        let relative = canonical(dir)?
            .strip_prefix(&workdir)
            .map_err(|_| format!("{} is outside the Git working tree", dir.display()))?
            .to_path_buf();
        let tree = repo
            .rev_parse_single(revision)
            .map_err(|error| format!("cannot resolve `{revision}`: {error}"))?
            .object()
            .and_then(|object| object.peel_to_tree())
            .map_err(|error| format!("`{revision}` is not a commit: {error}"))?
            .id;
        Ok(Self {
            repo,
            tree,
            workdir,
            dir: relative,
            name: revision.to_owned(),
        })
    }

    /// Reads a regular file, given relative to the working tree. Returns `None`
    /// if the revision doesn't have it.
    pub(crate) fn read(&self, path: &Path) -> Result<Option<Vec<u8>>, String> {
        let error = |error: gix::Error| format!("{}:{}: {error}", self.name, path.display());
        let tree = self.repo.find_tree(self.tree).map_err(error)?;
        let Some(entry) = tree.lookup_entry_by_path(path).map_err(error)? else {
            return Ok(None);
        };
        if !matches!(
            entry.mode().kind(),
            EntryKind::Blob | EntryKind::BlobExecutable
        ) {
            return Err(format!(
                "{}:{} is not a regular file",
                self.name,
                path.display()
            ));
        }
        Ok(Some(entry.object().map_err(error)?.detach().data))
    }

    /// Returns the regular files in the workspace directory whose names match
    /// `wanted`, with their paths relative to the working tree.
    pub(crate) fn files(
        &self,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
        let error = |error: gix::Error| format!("{}: {error}", self.name);
        let mut root = self.tree;
        if !self.dir.as_os_str().is_empty() {
            let tree = self.repo.find_tree(self.tree).map_err(error)?;
            match tree.lookup_entry_by_path(&self.dir).map_err(error)? {
                Some(entry) if entry.mode().kind() == EntryKind::Tree => {
                    root = entry.oid().to_owned();
                }
                _ => return Ok(Vec::new()),
            }
        }

        let mut files = Vec::new();
        let mut pending = vec![(self.dir.clone(), root)];
        while let Some((dir, id)) = pending.pop() {
            let tree = self.repo.find_tree(id).map_err(error)?;
            for entry in tree.iter() {
                let entry = entry.map_err(error)?;
                // Rust tooling needs UTF-8 paths anyway.
                let Ok(name) = std::str::from_utf8(entry.filename()) else {
                    continue;
                };
                match entry.mode().kind() {
                    EntryKind::Tree => pending.push((dir.join(name), entry.oid().to_owned())),
                    EntryKind::Blob | EntryKind::BlobExecutable if wanted(name) => {
                        let mut blob =
                            self.repo.find_blob(entry.oid().to_owned()).map_err(error)?;
                        files.push((dir.join(name), blob.take_data()));
                    }
                    _ => {}
                }
            }
        }
        Ok(files)
    }
}
