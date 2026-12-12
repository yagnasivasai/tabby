use super::remote_child;
use super::sftp_delete::{MAX_DEPTH, MAX_ENTRIES, check_directory, plan_tree};
use anyhow::{Context, Result, ensure};
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use std::path::Path;
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

#[derive(Clone, Default)]
pub struct TransferProgress(std::sync::Arc<std::sync::Mutex<TransferSnapshot>>);

#[derive(Clone, Default)]
pub struct TransferSnapshot {
    pub file: String,
    pub file_bytes: u64,
    pub file_size: Option<u64>,
    pub transferred: u64,
    pub files_completed: u64,
}

impl TransferProgress {
    pub fn snapshot(&self) -> TransferSnapshot {
        self.0.lock().unwrap().clone()
    }

    pub(super) fn begin(&self, file: &str, size: Option<u64>) {
        let mut state = self.0.lock().unwrap();
        state.file = file.into();
        state.file_bytes = 0;
        state.file_size = size;
    }

    pub(super) fn complete(&self) {
        self.0.lock().unwrap().files_completed += 1;
    }
}

pub(super) async fn copy_file(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    progress: &TransferProgress,
) -> Result<u64> {
    let mut bytes = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(bytes);
        }
        writer.write_all(&buffer[..count]).await?;
        bytes += count as u64;
        let mut state = progress.0.lock().unwrap();
        state.file_bytes = bytes;
        state.transferred += count as u64;
    }
}

pub(super) async fn upload_tree(
    session: &SftpSession,
    source: &Path,
    target: &str,
    progress: &TransferProgress,
) -> Result<u64> {
    let root = remote_child(target, filename(source)?)?;
    let mut pending = vec![(source.to_owned(), root, 0)];
    let mut plan = Vec::new();
    while let Some((local, remote, depth)) = pending.pop() {
        let directory = local_kind(&local).await?;
        ensure!(depth != 0 || directory, "Select a local folder");
        if directory {
            let mut entries = fs::read_dir(&local).await?;
            while let Some(entry) = entries.next_entry().await? {
                ensure!(
                    depth < MAX_DEPTH && plan.len() + pending.len() + 1 < MAX_ENTRIES,
                    "SFTP tree exceeds {MAX_ENTRIES} entries or {MAX_DEPTH} levels"
                );
                let path = entry.path();
                let child = remote_child(&remote, filename(&path)?)?;
                pending.push((path, child, depth + 1));
            }
        }
        plan.push((local, remote, directory));
    }

    let mut bytes = 0;
    for (local, remote, directory) in plan {
        ensure!(
            local_kind(&local).await? == directory,
            "Local entry changed type"
        );
        if directory {
            session
                .create_dir(&remote)
                .await
                .with_context(|| format!("Creating {remote}"))?;
        } else {
            let mut reader = fs::File::open(&local).await?;
            let mut writer = session
                .open_with_flags(
                    &remote,
                    OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                )
                .await?;
            progress.begin(&remote, Some(reader.metadata().await?.len()));
            bytes += copy_file(&mut reader, &mut writer, progress).await?;
            writer.close().await?;
            progress.complete();
        }
    }
    Ok(bytes)
}

pub(super) async fn download_tree(
    session: &SftpSession,
    parent: &str,
    name: &str,
    local: &Path,
    progress: &TransferProgress,
) -> Result<u64> {
    let plan = plan_tree(session, parent, name).await?;
    let root = &plan[0].path;
    let local_root = local.join(local_name(name)?);
    let prefix = format!("{root}/");
    let mut paths = Vec::new();
    for entry in plan.iter().filter(|entry| entry.directory || entry.file) {
        let mut target = local_root.clone();
        if entry.path != *root {
            for component in entry
                .path
                .strip_prefix(&prefix)
                .context("SFTP entry is outside the selected folder")?
                .split('/')
            {
                target.push(local_name(component)?);
            }
        }
        paths.push((entry, target));
    }

    let mut bytes = 0;
    for (entry, target) in paths {
        if entry.directory {
            check_directory(session, &entry.path).await?;
            fs::create_dir(&target)
                .await
                .with_context(|| format!("Creating {}", target.display()))?;
        } else {
            let parent = entry
                .path
                .rsplit_once('/')
                .map(|(path, _)| path)
                .context("Missing remote parent")?;
            check_directory(session, if parent.is_empty() { "/" } else { parent }).await?;
            let metadata = session.symlink_metadata(&entry.path).await?;
            ensure!(
                metadata.file_type().is_file() && !metadata.is_symlink(),
                "Remote file changed type"
            );
            let canonical = session.canonicalize(&entry.path).await?;
            ensure!(
                canonical.as_bytes() == entry.path.as_bytes(),
                "Remote file changed path"
            );
            let staged =
                tempfile::NamedTempFile::new_in(target.parent().context("Missing local parent")?)?;
            let mut reader = session.open(&entry.path).await?;
            let mut writer = fs::File::from_std(staged.reopen()?);
            progress.begin(&entry.path, metadata.size);
            bytes += copy_file(&mut reader, &mut writer, progress).await?;
            writer.flush().await?;
            drop(writer);
            reader.close().await?;
            staged.persist_noclobber(target)?;
            progress.complete();
        }
    }
    Ok(bytes)
}

fn filename(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .context("SFTP requires UTF-8 names")
}

pub fn local_name(name: &str) -> Result<&str> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
            && !name.chars().any(char::is_control)
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|number| matches!(
                    number,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )),
        "Cannot save SFTP entry {name:?} as a local file name"
    );
    Ok(name)
}

async fn local_kind(path: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(path).await?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "Folder upload cannot follow Windows reparse points"
        );
    }
    ensure!(
        metadata.is_dir() || metadata.is_file(),
        "Folder upload requires regular files and directories"
    );
    Ok(metadata.is_dir())
}
