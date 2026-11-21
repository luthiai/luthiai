//! Verify local reviewer image files and stage a VM rootfs tar for sandbox creation.

use crate::config::{ArchiveHash, VmArchive};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("reading VM image input {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("VM image input {0} must be a regular file")]
    NotRegular(PathBuf),
    #[error("VM image input {path} has SHA-256 {actual}, expected {expected}")]
    ChecksumMismatch {
        path: PathBuf,
        expected: ArchiveHash,
        actual: String,
    },
    #[error("copying VM archive {} to {}: {source}", archive.display(), destination.display())]
    Copy {
        archive: PathBuf,
        destination: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("storing verified VM image at {path}: {source}")]
    Store {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("image configuration exceeds 1 MiB")]
    ConfigTooLarge,
    #[error("image configuration contains invalid JSON")]
    InvalidConfig(#[from] serde_json::Error),
    #[error("image configuration has an invalid or duplicate Env entry at index {0}")]
    InvalidEnvironment(usize),
    #[error("image environment exceeds 64 KiB")]
    EnvironmentTooLarge,
}

/// Evidence that the opened VM archive matched its configured checksum.
#[must_use = "pass this evidence to model validation"]
pub struct VerifiedArchive<'a> {
    archive: &'a VmArchive,
}

impl VerifiedArchive<'_> {
    pub fn matches(&self, archive: &VmArchive) -> bool {
        self.archive == archive
    }

    pub(crate) fn environment(&self) -> &BTreeMap<String, String> {
        self.archive.environment()
    }
}

/// Private verified archive and its configured environment for sandbox creation.
pub struct StagedArchive {
    path: PathBuf,
    environment: BTreeMap<String, String>,
}

impl StagedArchive {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }
}

/// Verify the opened file; execution must verify its own private copy again.
pub fn verify_archive(archive: &VmArchive) -> Result<VerifiedArchive<'_>, ArchiveError> {
    verify_file(archive.path(), archive.checksum())?;
    Ok(VerifiedArchive { archive })
}

/// Stage and verify a private copy keyed by its content checksum.
pub fn stage_archive(archive: &VmArchive, directory: &Path) -> Result<StagedArchive, ArchiveError> {
    fs::create_dir_all(directory).map_err(|source| ArchiveError::Store {
        path: directory.to_owned(),
        source,
    })?;
    let metadata = fs::symlink_metadata(directory).map_err(|source| ArchiveError::Store {
        path: directory.to_owned(),
        source,
    })?;
    if !metadata.file_type().is_dir() {
        return Err(ArchiveError::NotRegular(directory.to_owned()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|source| {
            ArchiveError::Store {
                path: directory.to_owned(),
                source,
            }
        })?;
    }
    let parent = fs::canonicalize(directory).map_err(|source| ArchiveError::Store {
        path: directory.to_owned(),
        source,
    })?;
    let path = parent.join(format!("{}.tar", archive.checksum()));
    if !path.exists() {
        let mut temporary = tempfile::Builder::new()
            .prefix(".vm-image-")
            .tempfile_in(&parent)
            .map_err(|source| ArchiveError::Store {
                path: parent.clone(),
                source,
            })?;
        let mut input = open_regular_file(archive.path())?;
        io::copy(&mut input, temporary.as_file_mut())
            .and_then(|_| temporary.as_file_mut().rewind())
            .map_err(|source| ArchiveError::Copy {
                archive: archive.path().to_owned(),
                destination: temporary.path().to_owned(),
                source,
            })?;
        verify_contents(temporary.as_file_mut(), archive.path(), archive.checksum())?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|source| ArchiveError::Store {
                path: temporary.path().to_owned(),
                source,
            })?;
        match temporary.persist_noclobber(&path) {
            Ok(_) => {
                #[cfg(unix)]
                File::open(&parent)
                    .and_then(|file| file.sync_all())
                    .map_err(|source| ArchiveError::Store {
                        path: parent.clone(),
                        source,
                    })?;
            }
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(ArchiveError::Store {
                    path: path.clone(),
                    source: error.error,
                });
            }
        }
    }
    verify_file(&path, archive.checksum())?;
    Ok(StagedArchive {
        path,
        environment: archive.environment().clone(),
    })
}

fn verify_file(path: &Path, expected: &ArchiveHash) -> Result<(), ArchiveError> {
    verify_contents(&mut open_regular_file(path)?, path, expected)
}

pub(crate) fn read_verified_metadata(
    path: &Path,
    expected: &ArchiveHash,
) -> Result<Vec<u8>, ArchiveError> {
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    open_regular_file(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ArchiveError::Read {
            path: path.to_owned(),
            source,
        })?;
    if bytes.len() as u64 > LIMIT {
        return Err(ArchiveError::ConfigTooLarge);
    }
    verify_contents(&mut bytes.as_slice(), path, expected)?;
    Ok(bytes)
}

fn verify_contents(
    reader: &mut impl Read,
    path: &Path,
    expected: &ArchiveHash,
) -> Result<(), ArchiveError> {
    let mut digest = Sha256::new();
    io::copy(reader, &mut digest).map_err(|source| ArchiveError::Read {
        path: path.to_owned(),
        source,
    })?;
    let actual = format!("{:x}", digest.finalize());
    if actual != expected.as_str() {
        return Err(ArchiveError::ChecksumMismatch {
            path: path.to_owned(),
            expected: expected.clone(),
            actual,
        });
    }
    Ok(())
}

fn open_regular_file(path: &Path) -> Result<File, ArchiveError> {
    let read_error = |source| ArchiveError::Read {
        path: path.to_owned(),
        source,
    };
    if !fs::symlink_metadata(path)
        .map_err(read_error)?
        .file_type()
        .is_file()
    {
        return Err(ArchiveError::NotRegular(path.to_owned()));
    }
    let file = open_no_follow(path).map_err(read_error)?;
    if !file.metadata().map_err(read_error)?.file_type().is_file() {
        return Err(ArchiveError::NotRegular(path.to_owned()));
    }
    Ok(file)
}

fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO swapped in after the metadata check must not block open.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open the reparse point itself so file.metadata() can reject it.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_regular_archive_and_rejects_changed_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.tar");
        fs::write(&path, b"archive bytes").unwrap();
        let checksum = ArchiveHash::new(format!("{:x}", Sha256::digest(b"archive bytes"))).unwrap();
        let environment =
            BTreeMap::from([("CLAUDE_CODE_EXECUTABLE".into(), "/usr/bin/claude".into())]);
        let archive = VmArchive::new(path.clone(), checksum, environment).unwrap();
        assert!(verify_archive(&archive).unwrap().matches(&archive));
        let staged = stage_archive(&archive, &dir.path().join("private")).unwrap();
        assert_eq!(
            staged.environment().get("CLAUDE_CODE_EXECUTABLE").unwrap(),
            "/usr/bin/claude"
        );
        assert_eq!(fs::read(staged.path()).unwrap(), b"archive bytes");
        fs::write(&path, b"changed bytes").unwrap();
        assert!(matches!(
            verify_archive(&archive),
            Err(ArchiveError::ChecksumMismatch { .. })
        ));
        assert!(matches!(
            stage_archive(&archive, &dir.path().join("new-cache")),
            Err(ArchiveError::ChecksumMismatch { path: changed, .. }) if changed == path
        ));
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            verify_archive(&archive),
            Err(ArchiveError::Read { .. })
        ));
    }

    #[test]
    fn rechecks_cached_bytes_and_uses_current_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.tar");
        let cache = dir.path().join("private");
        fs::write(&path, b"archive bytes").unwrap();
        let checksum = ArchiveHash::new(format!("{:x}", Sha256::digest(b"archive bytes"))).unwrap();
        let first = VmArchive::new(path.clone(), checksum.clone(), BTreeMap::new()).unwrap();
        let first_staged = stage_archive(&first, &cache).unwrap();
        let environment = BTreeMap::from([("PATH".into(), "/usr/bin".into())]);
        let second = VmArchive::new(path, checksum, environment.clone()).unwrap();
        assert!(!verify_archive(&first).unwrap().matches(&second));
        let second_staged = stage_archive(&second, &cache).unwrap();
        assert_eq!(first_staged.path(), second_staged.path());
        assert_eq!(second_staged.environment(), &environment);
        fs::write(second_staged.path(), b"changed bytes").unwrap();
        assert!(matches!(
            stage_archive(&second, &cache),
            Err(ArchiveError::ChecksumMismatch { path, .. }) if path == second_staged.path()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_archive() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.tar");
        let link = dir.path().join("reviewer.tar");
        fs::write(&target, b"archive bytes").unwrap();
        symlink(&target, &link).unwrap();
        let archive = VmArchive::new(
            link,
            ArchiveHash::new("a".repeat(64)).unwrap(),
            BTreeMap::new(),
        )
        .unwrap();
        assert!(open_no_follow(archive.path()).is_err());
        assert!(matches!(
            verify_archive(&archive),
            Err(ArchiveError::NotRegular(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn opening_archive_swapped_for_fifo_does_not_block() {
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.tar");
        fs::write(&path, b"archive bytes").unwrap();
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_file());

        fs::remove_file(&path).unwrap();
        let output = Command::new("mkfifo").arg(&path).output().unwrap();
        assert!(output.status.success(), "{output:?}");

        let (sender, receiver) = mpsc::channel();
        let opener = std::thread::spawn(move || {
            let result = open_no_follow(&path).and_then(|file| file.metadata());
            let _ = sender.send(result);
        });
        let metadata = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("opening a FIFO must not wait for a writer")
            .unwrap();
        opener.join().unwrap();
        assert!(!metadata.file_type().is_file());
    }
}
