#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Files and directories only their owner can read, for what trowser keeps about its user.
//!
//! The modes are those a file or directory is created with, so there is no moment in which
//! others can open it. They apply on Unix; elsewhere the platform's defaults do.

use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Result, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Creates `directory` and the missing ones above it for their owner only (0700).
///
/// Directories that exist keep their modes: whoever made them chose those.
///
/// # Errors
///
/// * A directory cannot be created.
pub fn create_dir_all(directory: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}

/// Creates a new directory in `parent` for its owner only, with a short name of its own.
///
/// # Errors
///
/// * The directory cannot be created.
pub fn create_dir_in(parent: &Path) -> Result<PathBuf> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let directory = parent.join(unique("."));
    builder.create(&directory)?;
    Ok(directory)
}

/// A name no other file of this process has, nor (by its process id) of another one.
fn unique(prefix: &str) -> OsString {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{:x}-{next:x}", std::process::id()).into()
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Opens `file` for appending; created for its owner only (0600) when it is missing.
///
/// # Errors
///
/// * The file cannot be opened.
pub fn append(file: &Path) -> Result<File> {
    options().create(true).append(true).open(file)
}

/// Replaces `file` with one that holds `contents` and only its owner can read (0600),
/// whatever mode the old one had. Its directory is created like [`create_dir_all`] does.
///
/// Readers see the old file or the whole new one.
///
/// # Errors
///
/// * The file or its directory cannot be written; the old file is still there then.
pub fn write(file: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = file.parent() {
        create_dir_all(parent)?;
    }
    let mut name = file.as_os_str().to_owned();
    name.push(".");
    name.push(unique("tmp"));
    let temporary = PathBuf::from(name);
    // (Left by a process with this one's id that was killed while it wrote.)
    let _ = std::fs::remove_file(&temporary);
    // `create_new`: never a file, or what a link points to, that somebody else put there.
    let written = options()
        .create_new(true)
        .write(true)
        .open(&temporary)
        .and_then(|mut new| new.write_all(contents))
        .and_then(|()| std::fs::rename(&temporary, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    use super::{append, create_dir_all, create_dir_in, write};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn names(directory: &Path) -> Vec<String> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// A directory anyone may read and enter.
    fn open_directory(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("trowser-private-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        set_mode(&directory, 0o755);
        directory
    }

    #[test]
    fn what_is_created_is_private_and_what_was_there_is_left_alone() {
        let root = open_directory("created");
        create_dir_all(&root.join("a/b")).unwrap();
        assert_eq!(mode(&root), 0o755);
        assert_eq!(mode(&root.join("a")), 0o700);
        assert_eq!(mode(&root.join("a/b")), 0o700);
        let (one, two) = (create_dir_in(&root).unwrap(), create_dir_in(&root).unwrap());
        assert_ne!(one, two);
        assert_eq!(mode(&one), 0o700);

        let file = root.join("c/file.json");
        write(&file, b"one").unwrap();
        assert_eq!((mode(&root.join("c")), mode(&file)), (0o700, 0o600));
        drop(append(&root.join("log")).unwrap());
        assert_eq!(mode(&root.join("log")), 0o600);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_is_replaced_by_a_private_one() {
        let root = open_directory("replaced");
        let file = root.join("file.json");
        std::fs::write(&file, "old").unwrap();
        set_mode(&file, 0o644);
        // Whoever has the old file open does not see the new contents through it.
        let mut old = std::fs::File::open(&file).unwrap();
        write(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(mode(&file), 0o600);
        let mut seen = String::new();
        std::io::Read::read_to_string(&mut old, &mut seen).unwrap();
        assert_eq!(seen, "old");
        assert_eq!(names(&root), ["file.json"], "nothing is left behind");

        // One that cannot be replaced leaves nothing behind either.
        std::fs::create_dir(root.join("taken")).unwrap();
        assert!(write(&root.join("taken"), b"x").is_err());
        assert_eq!(names(&root).len(), 2);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
