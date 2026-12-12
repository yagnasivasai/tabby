use super::remote_child;
use anyhow::{Context, Result, ensure};
use russh_sftp::client::SftpSession;
use std::collections::HashSet;

pub(super) const MAX_ENTRIES: usize = 4096;
pub(super) const MAX_DEPTH: usize = 64;

pub(super) struct Entry {
    parent: String,
    pub(super) path: String,
    pub(super) directory: bool,
    pub(super) file: bool,
}

pub(super) async fn check_directory(session: &SftpSession, path: &str) -> Result<()> {
    let metadata = session.symlink_metadata(path).await?;
    ensure!(
        metadata.is_dir() && !metadata.is_symlink(),
        "An SFTP path stopped being a directory"
    );
    let actual = session.canonicalize(path).await?;
    ensure!(
        actual.as_bytes() == path.as_bytes(),
        "An SFTP path changed or points through a symbolic link"
    );
    Ok(())
}

pub(super) async fn plan_tree(
    session: &SftpSession,
    parent: &str,
    name: &str,
) -> Result<Vec<Entry>> {
    let canonical = session.canonicalize(parent).await?;
    let parent = std::str::from_utf8(canonical.as_bytes())?.to_owned();
    let root = remote_child(&parent, name)?;
    check_directory(session, &root)
        .await
        .with_context(|| format!("Verifying selected SFTP directory {root}"))?;

    // Plan before mutating anything. Reversing the discovery order ensures
    // each directory is removed after all of its descendants.
    let mut pending = vec![(parent, root.clone(), 0)];
    let mut visited = HashSet::from([root]);
    let mut plan = Vec::new();
    while let Some((parent, path, depth)) = pending.pop() {
        let metadata = session
            .symlink_metadata(&path)
            .await
            .with_context(|| format!("Inspecting {path}"))?;
        let directory = metadata.is_dir() && !metadata.is_symlink();
        if depth == 0 {
            ensure!(directory, "The selected SFTP directory changed");
        }
        if directory {
            check_directory(session, &path).await?;
            for entry in session
                .read_dir(&path)
                .await
                .with_context(|| format!("Listing {path}"))?
            {
                let name = entry.file_name();
                if matches!(name.as_bytes(), b"." | b"..") {
                    continue;
                }
                let child = remote_child(&path, std::str::from_utf8(name.as_bytes())?)?;
                ensure!(
                    depth < MAX_DEPTH && visited.len() < MAX_ENTRIES,
                    "SFTP tree exceeds the maximum of {MAX_ENTRIES} entries or {MAX_DEPTH} levels"
                );
                ensure!(
                    visited.insert(child.clone()),
                    "The SFTP server returned a duplicate directory entry"
                );
                pending.push((path.clone(), child, depth + 1));
            }
        }
        plan.push(Entry {
            parent,
            path,
            directory,
            file: metadata.file_type().is_file() && !metadata.is_symlink(),
        });
    }

    Ok(plan)
}

pub(super) async fn delete_tree(session: &SftpSession, parent: &str, name: &str) -> Result<usize> {
    let plan = plan_tree(session, parent, name).await?;
    let count = plan.len();
    for (removed, entry) in plan.into_iter().rev().enumerate() {
        let result = async {
            check_directory(session, &entry.parent).await?;
            let metadata = session.symlink_metadata(&entry.path).await?;
            let directory = metadata.is_dir() && !metadata.is_symlink();
            ensure!(directory == entry.directory, "An SFTP entry changed type");
            if directory {
                session.remove_dir(&entry.path).await?;
            } else {
                session.remove_file(&entry.path).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        result.with_context(|| {
            format!(
                "Stopped at {} after deleting {removed} of {count} entries",
                entry.path
            )
        })?;
    }
    Ok(count)
}
