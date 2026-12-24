//! What the daemon keeps about its user is for the user only, whatever the umask.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::harness::{Daemon, SOON, trowser, wait_until};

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
    // Left by an older trowser, readable by all.
    std::fs::create_dir(root.join("log")).unwrap();
    set_mode(&root.join("log"), 0o700);
    std::fs::write(root.join("log/daemon.log"), "before\n").unwrap();
    set_mode(&root.join("log/daemon.log"), 0o644);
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

/// Runs `trowser` in `root` as if `root/tmp` were `/tmp` and nothing named a runtime directory.
fn homeless(root: &Path, args: &[&str]) -> Command {
    let mut command = permissive(root, args);
    command
        .env("TMPDIR", root.join("tmp"))
        .env_remove("TROWSER_RUNTIME_DIR")
        .env_remove("XDG_RUNTIME_DIR");
    command
}

/// A directory with an empty configuration and a `tmp` for everybody.
fn shared_place(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("trw-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    set_mode(&root.join("tmp"), 0o1777);
    std::fs::write(root.join("config.toml"), "").unwrap();
    root
}

fn runtime_root(root: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt as _;
    let uid = std::fs::metadata(root).unwrap().uid();
    root.join(format!("tmp/trowser-{uid}"))
}

fn text(output: &std::process::Output) -> String {
    let bytes = [&output.stdout[..], &output.stderr[..]].concat();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn without_a_runtime_directory_the_user_gets_a_private_one() {
    let root = shared_place("home");
    let own = runtime_root(&root);
    let process = homeless(&root, &["server", "start", "--foreground"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let daemon = Daemon { root, process };
    wait_until("the daemon answers", || {
        let status = homeless(&daemon.root, &["status"]).output().unwrap();
        status.status.success()
    });
    assert_eq!(mode(&own), 0o700);
    assert!(own.join("default/trowser.sock").exists());

    // Opened up since then, nothing in it is trusted any more: not even to stop the daemon.
    set_mode(&own, 0o755);
    for args in [&["status"][..], &["tabs", "list"], &["server", "stop"]] {
        let refused = homeless(&daemon.root, args).output().unwrap();
        assert!(!refused.status.success(), "{args:?}");
        assert!(text(&refused).contains("others have access"), "{refused:?}");
    }
}

#[test]
fn a_runtime_directory_that_may_be_somebody_elses_is_refused() {
    let root = shared_place("squat");
    let own = runtime_root(&root);
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    set_mode(&elsewhere, 0o700);
    std::os::unix::fs::symlink(&elsewhere, &own).unwrap();
    for args in [
        &["server", "start", "--foreground"][..],
        &["server", "start"],
        &["open", "--non-interactive", "http://127.0.0.1:9/"],
    ] {
        let refused = homeless(&root, args).output().unwrap();
        assert!(!refused.status.success(), "{args:?}");
        let message = text(&refused);
        for part in [
            "symbolic link",
            own.to_str().unwrap(),
            "TROWSER_RUNTIME_DIR",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
    }
    assert!(all_below(&elsewhere).is_empty());
    // These start nothing, and help to find out.
    let paths = homeless(&root, &["paths"]).output().unwrap();
    assert!(text(&paths).contains(own.to_str().unwrap()), "{paths:?}");

    // A place the user named is theirs to choose.
    for variable in ["TROWSER_RUNTIME_DIR", "XDG_RUNTIME_DIR"] {
        let link = root.join(variable);
        set_mode(&elsewhere, 0o755);
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let command = |args: &[&str]| {
            let mut command = homeless(&root, args);
            command.env(variable, &link);
            command.output().unwrap()
        };
        let started = command(&["server", "start"]);
        assert!(started.status.success(), "{variable}: {started:?}");
        let stopped = command(&["server", "stop"]);
        assert!(stopped.status.success(), "{variable}: {stopped:?}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_daemon_of_an_older_version_is_not_missed() {
    let root = shared_place("older");
    // As an older version did.
    let process = homeless(&root, &["server", "start", "--foreground"])
        .env("TROWSER_RUNTIME_DIR", root.join("tmp/trowser"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut daemon = Daemon { root, process };
    let run = |root: &Path, args: &[&str]| homeless(root, args).output().unwrap();
    wait_until("the older daemon answers", || {
        run(&daemon.root, &["status"]).status.success()
    });
    let status = run(&daemon.root, &["server", "status"]);
    assert!(text(&status).contains("older trowser"), "{status:?}");
    let started = run(&daemon.root, &["server", "start"]);
    assert!(!started.status.success());
    assert!(text(&started).contains("server stop"), "{started:?}");

    // One in a directory that others can change is not believed.
    let theirs = daemon.root.join("tmp/trowser");
    set_mode(&theirs, 0o777);
    assert!(!run(&daemon.root, &["status"]).status.success());
    set_mode(&theirs, 0o755);

    let stopped = run(&daemon.root, &["server", "stop"]);
    assert!(text(&stopped).contains("daemon stopped"), "{stopped:?}");
    assert_eq!(daemon.ended(SOON).code(), Some(0));
}
