//! Which profiles do without the desktop's keyring.
//!
//! Chromium encrypts a profile's cookies with a key from the keyring, and sends no request
//! before it has that key: with a locked keyring, none at all. Started with
//! `--password-store=basic` it uses a fixed key instead, but deletes the cookies it had
//! encrypted with the keyring's. So only profiles that never saw the keyring are started so: a
//! temporary one, and a kept one that trowser creates, which a marker file in it records.

use std::io::ErrorKind;
use std::path::Path;

/// The marker: written before Chromium first sees the profile, never into one that has
/// anything in it.
const MARKER: &str = "trowser-password-store";
const BASIC: &[u8] = b"basic\n";

/// Creates the kept profile `directory` if it is missing. Returns whether it does without the
/// keyring; when in doubt, it does not.
///
/// # Errors
///
/// * The directory or its marker cannot be written.
pub fn prepare_profile(directory: &Path) -> std::io::Result<bool> {
    trowser_private_files::create_dir_all(directory)?;
    let marker = directory.join(MARKER);
    match std::fs::read(&marker) {
        Ok(store) => return Ok(store == BASIC),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => return Ok(false),
    }
    let is_empty = std::fs::read_dir(directory).is_ok_and(|mut entries| entries.next().is_none());
    if is_empty {
        trowser_private_files::write(&marker, BASIC)?;
    }
    Ok(is_empty)
}

#[cfg(test)]
mod tests {
    use super::{BASIC, MARKER, prepare_profile};

    #[test]
    fn a_new_profile_does_without_the_keyring_from_then_on() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("profiles/new");
        let empty = root.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        for profile in [missing, empty] {
            assert!(prepare_profile(&profile).unwrap());
            // Stopped here, before Chromium ever ran: nothing changes.
            assert!(prepare_profile(&profile).unwrap());
            std::fs::write(profile.join("Local State"), "{}").unwrap();
            assert!(prepare_profile(&profile).unwrap());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let marker = std::fs::metadata(profile.join(MARKER)).unwrap();
                assert_eq!(marker.permissions().mode() & 0o777, 0o600);
            }
        }
    }

    #[test]
    fn a_profile_that_may_have_cookies_keeps_the_keyring() {
        let root = tempfile::tempdir().unwrap();
        // Anything in it will do.
        let used = root.path().join("used");
        std::fs::create_dir(&used).unwrap();
        std::fs::write(used.join("Local State"), "{}").unwrap();
        for _ in 0..2 {
            assert!(!prepare_profile(&used).unwrap());
            assert!(!used.join(MARKER).exists());
        }
        // A marker that says something else, or cannot be read (here: a directory).
        for (name, contents) in [("empty", &b""[..]), ("other", b"basic, perhaps")] {
            let profile = root.path().join(name);
            std::fs::create_dir(&profile).unwrap();
            std::fs::write(profile.join(MARKER), contents).unwrap();
            assert!(!prepare_profile(&profile).unwrap(), "{name}");
            assert_ne!(std::fs::read(profile.join(MARKER)).unwrap(), BASIC);
        }
        let unreadable = root.path().join("unreadable");
        std::fs::create_dir_all(unreadable.join(MARKER)).unwrap();
        assert!(!prepare_profile(&unreadable).unwrap());
    }
}
