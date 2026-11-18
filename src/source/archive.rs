use super::{MAX_SOURCE_BYTES, MergedRevision, Provider, Snapshot, Source, git};
use std::{
    error::Error,
    fs,
    io::{Read, Write},
    path::{Component, Path},
};

impl Snapshot {
    /// Transfer source without repository credentials or Git control files.
    pub fn archive(&self, output: impl Write) -> Result<(), Box<dyn Error>> {
        let mut archive = tar::Builder::new(output);
        archive.follow_symlinks(false);
        let mut entries = fs::read_dir(self.path())?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();
        for path in entries {
            let name = path.file_name().ok_or("source path has no name")?;
            if name == ".git" {
                continue;
            }
            if fs::symlink_metadata(&path)?.is_dir() {
                archive.append_dir_all(name, &path)?;
            } else {
                archive.append_path_with_name(&path, name)?;
            }
        }
        archive.finish()?;
        Ok(())
    }

    /// Import an execution input and independently verify its Git tree. The
    /// caller obtains the expected revision from its authenticated job record.
    pub fn from_archive(
        revision: MergedRevision,
        input: impl Read,
    ) -> Result<Self, Box<dyn Error>> {
        revision.validate()?;
        let directory = tempfile::tempdir()?;
        let mut archive = tar::Archive::new(input.take(MAX_SOURCE_BYTES));
        let mut bytes = 0u64;
        for (count, entry) in archive.entries()?.enumerate() {
            if count >= 100_000 {
                return Err("source archive has too many entries".into());
            }
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            if !safe_path(&path) {
                return Err("source archive contains a forbidden path".into());
            }
            let kind = entry.header().entry_type();
            if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() {
                return Err("unsupported source archive entry".into());
            }
            bytes = bytes
                .checked_add(entry.size())
                .ok_or("source archive size overflow")?;
            if bytes > MAX_SOURCE_BYTES {
                return Err("source archive exceeds worker input allowance".into());
            }
            if !entry.unpack_in(directory.path())? {
                return Err("source archive path escaped worker input".into());
            }
        }
        let source = Source {
            provider: Provider::OurGit,
            tenant_id: revision.tenant_id.clone(),
            project_id: revision.project_id.clone(),
            repository_id: revision.repository_id.clone(),
            remote: directory.path().to_string_lossy().into_owned(),
            branch: revision
                .branch_ref
                .strip_prefix("refs/heads/")
                .ok_or("source is not a branch revision")?
                .into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        };
        git(directory.path(), &["init", "--quiet"], &source, false)?;
        git(
            directory.path(),
            &["add", "--all", "--force", "--", "."],
            &source,
            false,
        )?;
        let tree = git(directory.path(), &["write-tree"], &source, false)?;
        if tree != revision.tree_sha {
            return Err("worker source archive differs from the approved tree".into());
        }
        fs::remove_dir_all(directory.path().join(".git"))?;
        Ok(Self {
            directory,
            revision,
        })
    }
}

fn safe_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| match part {
            Component::Normal(name) => !name.to_string_lossy().eq_ignore_ascii_case(".git"),
            _ => false,
        })
}
