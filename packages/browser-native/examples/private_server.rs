//! A program on this computer that pages from the internet ask, for `tests/drive/private.drive`.
//!
//! Runs the command it is given with itself as the proxy, so that it is also the internet, and
//! ends with it:
//!
//! ```sh
//! cargo build --release -p trowser_browser_native --example private_server
//! target/release/examples/private_server trowser --backend native open http://stranger.test/
//! ```
//!
//! * Every page, whatever its host: asks the program, says what it got, and links to
//!   `http://friend.test/`
//! * `/secret` without the proxy: the program's answer, which all may read, and how often it was
//!   asked

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};

fn page(host: &str, address: &str) -> String {
    format!(
        "<!doctype html><title>{host}</title><h1>{host}</h1><p id=answer>asking</p>\
         <p><a href=\"http://friend.test/\">Friend</a></p><script>\
         setTimeout(() => fetch('http://{address}/secret').then((r) => r.text(), (e) => e.message)\
           .then((text) => {{ document.getElementById('answer').textContent = 'answer: ' + text; }}), 300);\
         </script>"
    )
}

fn serve(mut stream: TcpStream, address: &str, asked: &AtomicUsize) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    // A proxy gets whole URLs.
    let target = first.split(' ').nth(1).unwrap_or_default();
    let (kind, body) = if let Some(url) = target.strip_prefix("http://") {
        let host = url.split('/').next().unwrap_or_default();
        ("text/html", page(host, address))
    } else {
        let count = asked.fetch_add(1, Ordering::SeqCst) + 1;
        ("text/plain", format!("secret {count}"))
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nconnection: close\r\naccess-control-allow-origin: *\r\n\
         content-type: {kind}\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn main() -> std::io::Result<ExitCode> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?.to_string();
    let mut args = std::env::args().skip(1);
    let Some(program) = args.next() else {
        eprintln!("usage: private_server <command> [argument]...");
        return Ok(ExitCode::FAILURE);
    };
    let proxy = format!("http://{address}");
    std::thread::spawn(move || {
        let asked = AtomicUsize::new(0);
        for stream in listener.incoming().flatten() {
            // (A client may go at any time.)
            serve(stream, &address, &asked).ok();
        }
    });
    let status = Command::new(program)
        .args(args)
        .env("http_proxy", proxy)
        .env("no_proxy", "127.0.0.1")
        .status()?;
    let code = status.code().and_then(|code| u8::try_from(code).ok());
    Ok(code.map_or(ExitCode::FAILURE, ExitCode::from))
}
