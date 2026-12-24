//! Pages that render after their load, read once: `open --non-interactive` and `print` let
//! them settle first.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use trowser_ipc::{Request, Response, SettleState, decode_request, decode_response};
use trowser_session_models::TabId;

use crate::harness::{Daemon, SOON, files_below};

const NATIVE: &str = "[browser]\nbackend = \"native\"\n";

/// A page showing "early" until `script` calls `show(text)`.
fn page(script: &str) -> String {
    format!(
        "<title>Late</title><p id=out>early</p><script>\
         const show = (text) => {{ document.getElementById('out').textContent = text; }};\
         {script}</script>"
    )
}

/// Changes forever.
const ENDLESS: &str = "let n = 0; setInterval(() => show('tick ' + ++n), 20);";

/// Standard output and error of a command that ends well.
pub fn output(daemon: &Daemon, args: &[&str]) -> (String, String) {
    let output = daemon.run(args).unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

pub fn socket(root: &Path) -> PathBuf {
    files_below(&root.join("run"))
        .into_iter()
        .find(|name| name.ends_with(".sock"))
        .expect("the daemon's socket")
        .into()
}

fn read_message(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut len = [0; 4];
    stream.read_exact(&mut len).ok()?;
    let mut bytes = vec![0; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn write_message(stream: &mut UnixStream, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(bytes).unwrap();
}

/// What the daemon at `socket` answers to `request`.
pub fn ask(socket: &Path, request: &Request) -> Option<Response> {
    let mut stream = UnixStream::connect(socket).unwrap();
    write_message(&mut stream, &trowser_ipc::encode_request(request).unwrap());
    read_message(&mut stream).map(|bytes| decode_response(&bytes).unwrap())
}

/// Asks the daemon at `socket` to settle its first tab, for longer than a command would.
fn settle(socket: &Path) -> Option<Response> {
    let request = Request::Settle {
        tab_id: Some(TabId::new("tab-0")),
        max_wait_ms: 9000,
    };
    ask(socket, &request)
}

#[test]
fn work_put_off_until_after_the_load_is_read() {
    let daemon = Daemon::start("settle", NATIVE);
    // As React's scheduler does: a message to itself, then the next part of the work.
    let message = "const { port1, port2 } = new MessageChannel(); let part = 0;\
                   port1.onmessage = () => { if (++part < 3) port2.postMessage(0);\
                   else show('rendered'); }; port2.postMessage(0);";
    for (name, script) in [
        ("message.html", message),
        ("timer.html", "setTimeout(() => show('rendered'), 50);"),
        (
            "chain.html",
            "setTimeout(() => setTimeout(() => show('rendered'), 60), 60);",
        ),
        (
            "frame.html",
            "requestAnimationFrame(() => requestAnimationFrame(() => show('rendered')));",
        ),
    ] {
        let page = daemon.page(name, &page(script));
        for command in [&["open", "--non-interactive", &page][..], &["print", &page]] {
            let (text, note) = output(&daemon, command);
            assert!(
                text.contains("rendered") && !text.contains("early"),
                "{name}: {text}"
            );
            assert_eq!(note, "", "{name}");
        }
    }
}

#[test]
fn a_page_is_not_waited_for_longer_than_it_is_worth() {
    let daemon = Daemon::start("bound", NATIVE);
    let far = daemon.page("far.html", &page("setTimeout(() => show('late'), 60000);"));
    let (text, note) = output(&daemon, &["open", "--non-interactive", &far]);
    assert!(text.contains("early"), "{text}");
    assert_eq!(note, "");
    // A page that never stops is read as it is, and that is no failure.
    let frames =
        "const f = () => { show('frame ' + performance.now()); requestAnimationFrame(f); }; f();";
    for (name, script) in [("interval.html", ENDLESS), ("frames.html", frames)] {
        let page = daemon.page(name, &page(script));
        let started = Instant::now();
        let (text, note) = output(&daemon, &["open", "--non-interactive", &page]);
        assert!(!text.contains("early"), "{name}: {text}");
        assert!(note.contains("keeps changing"), "{name}: {note}");
        assert!(started.elapsed() < SOON, "{name}");
    }
}

/// Opens an endless page, settles it from a thread of its own, runs `end` meanwhile, and
/// returns the answer and how long after `end` began it came.
fn while_settling(
    daemon: &mut Daemon,
    end: impl FnOnce(&mut Daemon),
) -> (Option<Response>, Duration) {
    let page = daemon.page("endless.html", &page(ENDLESS));
    output(daemon, &["open", "--non-interactive", &page]);
    let socket = socket(&daemon.root);
    let settling = std::thread::spawn(move || {
        let answer = settle(&socket);
        (answer, Instant::now())
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(!settling.is_finished());
    let started = Instant::now();
    end(daemon);
    let (answer, answered) = settling.join().unwrap();
    (answer, answered.saturating_duration_since(started))
}

/// Well under what is left of a settling's 9 seconds.
const AT_ONCE: Duration = Duration::from_secs(4);

fn refused(answer: Option<Response>, why: &str) {
    let Some(Response::Error { message }) = answer else {
        panic!("{answer:?}");
    };
    assert!(message.contains(why), "{message}");
}

#[test]
fn others_are_served_while_a_page_settles() {
    let mut daemon = Daemon::start("others", NATIVE);
    let mut served = Duration::MAX;
    let (answer, answered) = while_settling(&mut daemon, |daemon| {
        let started = Instant::now();
        let good = daemon.page("good.html", "<title>Good</title><p>fine</p>");
        let (text, _) = output(daemon, &["open", "--non-interactive", &good]);
        assert!(text.contains("fine"), "{text}");
        assert!(output(daemon, &["tabs", "list"]).0.contains("Late"));
        served = started.elapsed();
    });
    assert!(served < answered, "{served:?} {answered:?}");
    assert!(
        matches!(
            answer,
            Some(Response::Settled {
                state: SettleState::Running,
                ..
            })
        ),
        "{answer:?}"
    );
}

#[test]
fn closing_the_tab_or_the_daemon_ends_the_wait() {
    let mut daemon = Daemon::start("closes", NATIVE);
    let (answer, answered) = while_settling(&mut daemon, |daemon| {
        output(daemon, &["tabs", "close", "tab-0"]);
    });
    refused(answer, "closed while its page settled");
    assert!(answered < AT_ONCE, "{answered:?}");

    for signal in [false, true] {
        let name = if signal { "sigterm" } else { "stops" };
        let mut daemon = Daemon::start(name, NATIVE);
        let (answer, answered) = while_settling(&mut daemon, |daemon| {
            if signal {
                daemon.signal();
            } else {
                output(daemon, &["server", "stop"]);
            }
            assert_eq!(daemon.ended(SOON).code(), Some(0));
        });
        refused(answer, "stopping");
        assert!(answered < AT_ONCE, "{name}: {answered:?}");
    }
}

#[test]
fn a_page_stopped_at_a_bound_is_not_run_again() {
    // Over the memory bound while it loads: its timer never runs.
    let memory = "setInterval(() => show('ran'), 1); const kept = [];\
                  for (;;) kept.push(new Array(1000).fill(kept.length));";
    // Over the turn budget in its timer: the third time in a row stops its scripts.
    let turns = "setInterval(() => { for (;;); }, 1);";
    for (name, bound, script) in [
        ("memory", "script_memory_mb = 16", memory),
        ("turns", "script_turn_ms = 200", turns),
    ] {
        let daemon = Daemon::start(name, &format!("{NATIVE}[resources]\n{bound}\n"));
        let page = daemon.page("bounded.html", &page(script));
        let (text, note) = output(&daemon, &["open", "--non-interactive", &page]);
        assert!(text.contains("early"), "{name}: {text}");
        // (QuickJS ends only the script that fills its heap, and runs on.)
        let stopped = cfg!(feature = "native-scripts") || name != "memory";
        assert_eq!(
            note.contains("scripts were stopped"),
            stopped,
            "{name}: {note}"
        );
        // Stopped, it has nothing due: not one of its turns is tried again. (Else it settles
        // for changing nothing.)
        let answer = settle(&socket(&daemon.root));
        let Some(Response::Settled { state, waited_ms }) = answer else {
            panic!("{name}: {answer:?}");
        };
        assert_eq!(state, SettleState::Settled, "{name}");
        assert!(!stopped || waited_ms < 200, "{name}: {waited_ms}");
    }
}

/// A stand-in for another daemon in front of `daemon`: passes everything on but `Settle`,
/// which it answers with `answer` before it drops the connection. Returns where its clients
/// look for it and how often it was asked to settle.
fn front(daemon: &Daemon, name: &str, answer: &'static [u8]) -> (PathBuf, Arc<AtomicUsize>) {
    let behind = socket(&daemon.root);
    let root = daemon.root.join(name);
    let place = root
        .join("run")
        .join(behind.strip_prefix(daemon.root.join("run")).unwrap());
    std::fs::create_dir_all(place.parent().unwrap()).unwrap();
    std::fs::write(root.join("config.toml"), NATIVE).unwrap();
    let listener = UnixListener::bind(&place).unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let Some(request) = read_message(&mut client) else {
                continue;
            };
            if matches!(decode_request(&request), Ok(Request::Settle { .. })) {
                count.fetch_add(1, Ordering::SeqCst);
                client.write_all(answer).unwrap();
                continue;
            }
            let mut server = UnixStream::connect(&behind).unwrap();
            write_message(&mut server, &request);
            if let Some(response) = read_message(&mut server) {
                write_message(&mut client, &response);
            }
        }
    });
    (root, asked)
}

#[test]
fn only_a_daemon_that_drops_the_request_leaves_the_page_as_it_was() {
    let daemon = Daemon::start("old", NATIVE);
    let page = daemon.page(
        "late.html",
        &page("setTimeout(() => show('rendered'), 20);"),
    );
    let run = |root: &Path| {
        crate::harness::trowser(root)
            .args(["open", "--non-interactive", &page])
            .output()
            .unwrap()
    };
    let (old, asked) = front(&daemon, "o", &[]);
    let opened = run(&old);
    assert!(opened.status.success(), "{opened:?}");
    assert!(String::from_utf8_lossy(&opened.stdout).contains("early"));
    assert_eq!(String::from_utf8_lossy(&opened.stderr), "");
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    // An answer that breaks off is a failure like any other.
    let (broken, asked) = front(&daemon, "b", &[0, 0]);
    let opened = run(&broken);
    assert_eq!(opened.status.code(), Some(1), "{opened:?}");
    assert!(String::from_utf8_lossy(&opened.stderr).contains("daemon I/O failed"));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}
