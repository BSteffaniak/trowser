//! What the daemon keeps about its user is for the user only, whatever the umask.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::harness::{Daemon, trowser, wait_until};

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Everything below `directory`.
fn all_below(directory: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all.extend(all_below(&path));
        }
        all.push(path);
    }
    all
}

/// A site that sets a cookie to keep; returns its address.
fn cookie_site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let _ = client.read(&mut [0; 4096]);
            let body = "<title>Cookie</title><p>set</p>";
            let _ = write!(
                client,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                 Set-Cookie: secret=1; Max-Age=3600\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Runs `trowser` with `args` in `root` under a umask that takes nothing away.
fn permissive(root: &Path, args: &[&str]) -> Command {
    let plain = trowser(root);
    let mut command = Command::new("sh");
    command
        .args(["-c", "umask 0; exec \"$0\" \"$@\""])
        .arg(plain.get_program())
        .args(args)
        .stdin(Stdio::null());
    for (name, value) in plain.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

#[test]
fn files_are_private_whatever_the_umask() {
    let site = cookie_site();
    let (root, process) = {
        let root = std::env::temp_dir().join(format!("trw-priv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Made by the user, with the modes they chose.
        std::fs::create_dir_all(root.join("state/profiles/default")).unwrap();
        for directory in ["state", "state/profiles", "state/profiles/default"] {
            set_mode(&root.join(directory), 0o755);
        }
        std::fs::write(
            root.join("config.toml"),
            "[browser]\nbackend = \"native\"\n",
        )
        .unwrap();
        // Left by an older trowser.
        let cookies = root.join("state/profiles/default/cookies.json");
        std::fs::write(&cookies, "{}").unwrap();
        set_mode(&cookies, 0o644);
        let process = permissive(&root, &["server", "start", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        (root, process)
    };
    let daemon = Daemon { root, process };
    wait_until("the daemon answers", || {
        daemon
            .run(&["status"])
            .is_some_and(|out| out.status.success())
    });
    let opened = daemon.run(&["open", "--non-interactive", &site]).unwrap();
    assert!(opened.status.success(), "{opened:?}");

    let state = daemon.root.join("state");
    let cookies = state.join("profiles/default/cookies.json");
    assert!(
        std::fs::read_to_string(&cookies)
            .unwrap()
            .contains("secret")
    );
    let theirs = [state.join("profiles"), state.join("profiles/default")];
    for path in &theirs {
        assert_eq!(mode(path), 0o755, "{} is the user's", path.display());
    }
    let mut kinds = Vec::new();
    for directory in [state, daemon.root.join("run")] {
        for path in all_below(&directory) {
            if theirs.contains(&path) {
                continue;
            }
            assert_eq!(mode(&path) & 0o077, 0, "{}", path.display());
            kinds.push(path.file_name().unwrap().to_str().unwrap().to_string());
        }
    }
    for expected in ["cookies.json", "session.json", "trowser.sock", "daemon.pid"] {
        assert!(kinds.iter().any(|kind| kind == expected), "{kinds:?}");
    }
    assert_eq!(mode(&daemon.root.join("run")), 0o700);
}

#[test]
fn a_daemon_started_in_the_background_is_private_too() {
    let root = std::env::temp_dir().join(format!("trw-privbg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();
    let started = permissive(&root, &["server", "start"]).output().unwrap();
    let modes: Vec<_> = ["run", "log"]
        .iter()
        .flat_map(|name| {
            let mut all = all_below(&root.join(name));
            all.push(root.join(name));
            all
        })
        .map(|path| (mode(&path), path))
        .collect();
    let stopped = trowser(&root).args(["server", "stop"]).output().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(started.status.success(), "{started:?}");
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(
        modes.iter().any(|(_, path)| path.ends_with("daemon.log")),
        "{modes:?}"
    );
    for (mode, path) in modes {
        assert_eq!(mode & 0o077, 0, "{}", path.display());
    }
}
