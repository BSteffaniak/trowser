#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Files and directories only their owner can read, for what trowser keeps about its user.
//!
//! The modes are those a file or directory is created with, so there is no moment in which
//! others can open it. They apply on Unix; elsewhere the platform's defaults do.

use std::ffi::OsString;
#[cfg(unix)]
use std::fs::Metadata;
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

/// The user this process acts as.
#[cfg(unix)]
#[must_use]
pub fn user_id() -> u32 {
    // SAFETY: takes nothing, cannot fail and has no effect.
    unsafe { libc::geteuid() }
}

/// Creates `directory`, at a place where others can create files too, for its owner only
/// (0700); or makes sure that the one that is there is such a directory.
///
/// # Errors
///
/// * What is there is no directory (a symbolic link is none), another user's, or open to
///   others.
/// * The directory cannot be created.
pub fn claim_dir(directory: &Path) -> Result<()> {
    if let Some(parent) = directory.parent() {
        create_dir_all(parent)?;
    }
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(directory) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
        // (Also when it was just created: whoever owns it, only they can replace it.)
        _ => {}
    }
    let found = std::fs::symlink_metadata(directory)?;
    #[cfg(unix)]
    let objection = objection(&found, user_id(), 0o077);
    #[cfg(not(unix))]
    let objection = (!found.is_dir()).then(|| "it is not a directory".to_string());
    objection.map_or(Ok(()), |objection| {
        Err(std::io::Error::other(format!(
            "{} cannot be trusted: {objection}",
            directory.display()
        )))
    })
}

/// Whether `directory` is there, a real directory of this user's, and nobody else can change
/// what is in it.
#[cfg(unix)]
#[must_use]
pub fn is_own_dir(directory: &Path) -> bool {
    std::fs::symlink_metadata(directory)
        .is_ok_and(|found| objection(&found, user_id(), 0o022).is_none())
}

/// Why `found` is not a directory of `user`'s that gives others none of the rights in
/// `denied`.
#[cfg(unix)]
fn objection(found: &Metadata, user: u32, denied: u32) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    if found.is_symlink() {
        Some("it is a symbolic link".to_string())
    } else if !found.is_dir() {
        Some("it is not a directory".to_string())
    } else if found.uid() != user {
        Some(format!("it belongs to user {}, not {user}", found.uid()))
    } else if found.mode() & denied != 0 {
        Some(format!(
            "others have access to it (mode {:03o})",
            found.mode() & 0o777
        ))
    } else {
        None
    }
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

/// Opens `file` for appending; created for its owner only (0600) when it is missing, and made
/// so when it is there and this user's.
///
/// # Errors
///
/// * The file cannot be opened.
pub fn append(file: &Path) -> Result<File> {
    let file = options().create(true).append(true).open(file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let found = file.metadata()?;
        if found.is_file() && found.uid() == user_id() && found.mode() & 0o077 != 0 {
            // (Not every file system has modes: no reason to do without the file.)
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(file)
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

    use super::{
        append, claim_dir, create_dir_all, create_dir_in, is_own_dir, objection, user_id, write,
    };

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
        // A log is private, also one that was not.
        for _ in 0..2 {
            let mut log = append(&root.join("log")).unwrap();
            std::io::Write::write_all(&mut log, b"line\n").unwrap();
            assert_eq!(mode(&root.join("log")), 0o600);
            set_mode(&root.join("log"), 0o644);
        }
        assert_eq!(std::fs::read(root.join("log")).unwrap(), b"line\nline\n");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_a_private_directory_of_ones_own_is_claimed() {
        let root = open_directory("claimed");
        let new = root.join("new");
        for _ in 0..2 {
            claim_dir(&new).unwrap();
            assert_eq!(mode(&new), 0o700);
        }
        let refused = |path: &Path, why: &str| {
            let error = claim_dir(path).unwrap_err().to_string();
            assert!(
                error.contains(why) && error.contains(path.to_str().unwrap()),
                "{error}"
            );
        };
        // As good as the one it points to is now, a link can point elsewhere later.
        std::os::unix::fs::symlink(&new, root.join("link")).unwrap();
        refused(&root.join("link"), "symbolic link");
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
        refused(&root.join("dangling"), "symbolic link");
        assert!(!root.join("gone").exists());
        std::fs::write(root.join("file"), "").unwrap();
        refused(&root.join("file"), "not a directory");
        for open in [0o755, 0o710, 0o701, 0o777] {
            set_mode(&new, open);
            refused(&new, &format!("mode {open:o}"));
            assert_eq!(mode(&new), open, "left as it is");
        }
        let found = std::fs::symlink_metadata(&new).unwrap();
        let theirs = objection(&found, user_id() + 1, 0).unwrap();
        assert!(theirs.contains("belongs to user"), "{theirs}");

        set_mode(&new, 0o755);
        assert!(is_own_dir(&new), "others can only read it");
        set_mode(&new, 0o775);
        assert!(!is_own_dir(&new) && !is_own_dir(&root.join("link")));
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
