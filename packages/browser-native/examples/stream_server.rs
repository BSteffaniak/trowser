//! A local server whose answers take their time, for `tests/drive/stream.drive`.
//!
//! Runs the command it is given, with `{url}` replaced by its address, and ends with it:
//!
//! ```sh
//! cargo build --release -p trowser_browser_native --example stream_server
//! target/release/examples/stream_server trowser --backend native open {url}
//! ```
//!
//! * `/`: `tests/drive/pages/stream.html`
//! * `/chat`: a piece every second, without an end
//! * `/events`: an event stream that ends after every third event, and goes on where it was
//! * `/socket`: a WebSocket that sends back what it gets
//! * `/slow`: an answer that starts two seconds after `/go` was asked for
//! * `/open`: how many connections to `/chat` and `/socket` are open

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use switchy_http_wire::ws::{Decoder, Message, Role, accept_key, encode};

const PAGE: &str = include_str!("../../../tests/drive/pages/stream.html");
const LEFT: &str = "<!doctype html><title>Left</title><h1>Left</h1><p id=open>asking</p><script>\
    setInterval(async () => {\
      const open = await (await fetch('/open')).text();\
      document.getElementById('open').textContent = 'open chats: ' + open;\
    }, 200);</script>";

fn answer(stream: &mut TcpStream, kind: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nconnection: close\r\ncache-control: no-store\r\n\
         content-type: {kind}\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Sends a piece every second until the other side closes.
fn chat(stream: &mut TcpStream) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\n\r\n"
    )?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    for number in 1_u32.. {
        let piece = format!("piece{number}\n");
        write!(stream, "{:x}\r\n{piece}\r\n", piece.len())?;
        // (Nothing more is asked here, so reading only waits, or sees the end.)
        match stream.read(&mut [0]) {
            Ok(0) => break,
            Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Sends the three events after the one with the number `last`.
fn events(stream: &mut TcpStream, last: u32) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: text/event-stream\r\n\r\nretry: 500\n"
    )?;
    for number in last + 1..=last + 3 {
        write!(stream, "id: {number}\ndata: event{number}\n\n")?;
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Sends messages back until the other side closes. `key` is that of its handshake.
fn socket(stream: &mut TcpStream, key: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\
         sec-websocket-accept: {}\r\n\r\n",
        accept_key(key)
    )?;
    let mut decoder = Decoder::new(Role::Server, 1024, 1024);
    let mut buffer = Vec::new();
    loop {
        let (message, taken) = (decoder.decode(&buffer)).map_err(std::io::Error::other)?;
        buffer.drain(..taken);
        if let Some(message) = message {
            let mut out = Vec::new();
            encode(&message, None, &mut out);
            stream.write_all(&out)?;
            if matches!(message, Message::Close(_)) {
                return Ok(());
            }
            continue;
        }
        let mut chunk = [0; 1024];
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

#[derive(Default)]
struct State {
    open_chats: AtomicUsize,
    go: Mutex<bool>,
    went: Condvar,
}

fn serve(mut stream: TcpStream, state: &State) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut line = String::new();
    let mut last_event = 0;
    let mut key = String::new();
    while reader.read_line(&mut line)? > 2 {
        if line.to_ascii_lowercase().starts_with("last-event-id:") {
            last_event = line[14..].trim().parse().unwrap_or_default();
        }
        if line.to_ascii_lowercase().starts_with("sec-websocket-key:") {
            line[18..].trim().clone_into(&mut key);
        }
        line.clear();
    }
    match first.split(' ').nth(1).unwrap_or_default() {
        "/" => answer(&mut stream, "text/html", PAGE),
        "/left" => answer(&mut stream, "text/html", LEFT),
        "/open" => {
            let open = state.open_chats.load(Ordering::SeqCst).to_string();
            answer(&mut stream, "text/plain", &open)
        }
        "/events" => events(&mut stream, last_event),
        "/socket" => {
            state.open_chats.fetch_add(1, Ordering::SeqCst);
            let ended = socket(&mut stream, &key);
            state.open_chats.fetch_sub(1, Ordering::SeqCst);
            ended
        }
        "/slow" => {
            let go = state.go.lock().unwrap();
            drop(state.went.wait_while(go, |go| !*go).unwrap());
            std::thread::sleep(Duration::from_secs(2));
            answer(&mut stream, "text/plain", "arrived")
        }
        "/go" => {
            *state.go.lock().unwrap() = true;
            state.went.notify_all();
            answer(&mut stream, "text/plain", "")
        }
        "/chat" => {
            state.open_chats.fetch_add(1, Ordering::SeqCst);
            let ended = chat(&mut stream);
            state.open_chats.fetch_sub(1, Ordering::SeqCst);
            ended
        }
        _ => write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
        ),
    }
}

fn main() -> std::io::Result<ExitCode> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/", listener.local_addr()?);
    let mut args = std::env::args().skip(1);
    let Some(program) = args.next() else {
        eprintln!("usage: stream_server <command> [argument or {{url}}]...");
        return Ok(ExitCode::FAILURE);
    };
    std::thread::spawn(move || {
        let state = Arc::new(State::default());
        for stream in listener.incoming().flatten() {
            let state = Arc::clone(&state);
            // (A client may go at any time.)
            std::thread::spawn(move || serve(stream, &state).ok());
        }
    });
    let status = Command::new(program)
        .args(args.map(|arg| arg.replace("{url}", &url)))
        .status()?;
    let code = status.code().and_then(|code| u8::try_from(code).ok());
    Ok(code.map_or(ExitCode::FAILURE, ExitCode::from))
}
