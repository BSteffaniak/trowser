#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `trowser-flavour`: builds the `trowser` binary as a release flavour with
//! [`bmux_build_flavour`], trained on trowser's own pages.
//!
//! ```text
//! cargo run -p trowser_flavour -- [--flavour speed|lean|plain] [--strict] [--install PATH]
//!     [--keep-symbols] [-- EXTRA CARGO ARGS]
//! cargo run -p trowser_flavour -- check speed EXE
//! ```
//!
//! `check speed` checks that an executable applied its profile (its hot text).
//!
//! * `speed` (the default, or `$TROWSER_FLAVOUR`): profile-guided optimization.
//! * `lean`: hot-code ordering, for a smaller resident executable (Linux).
//! * `plain`: an ordinary release build, and the fallback when the others cannot be made
//!   (with a warning; `--strict` fails instead).
//!
//! The training runs the binary being built, headless, through its own daemon: every page of
//! `tests/fixtures/pages`, `tests/corpus`, `tests/drive/pages` and `tests/training` (framework
//! pages using `bmux_html`'s vendored React, Vue, Chart.js, D3 and Mermaid bundles) is printed
//! (`trowser --backend native print`) and opened (`open --non-interactive`), each page with a
//! fresh profile and daemon, which is stopped cleanly so it writes its profile. The pages'
//! scripts run on the engine the build has: `bmux_js`, unless the extra cargo arguments
//! choose another. `--version` and `trowser doctor` report that engine and the flavour the
//! build became.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use bmux_build_flavour::{Flavour, Options};

const USAGE: &str = "usage: trowser-flavour [--flavour speed|lean|plain] [--strict] \
                     [--install PATH] [--keep-symbols] [-- EXTRA CARGO ARGS] | check speed EXE";

/// The bundles the training pages load, by the name they use, from `bmux_html`'s
/// `tests/libraries`.
const BUNDLES: &[(&str, &str)] = &[
    ("react.js", "react-18.3.1.production.min.js"),
    ("react-dom.js", "react-dom-18.3.1.production.min.js"),
    ("vue.js", "vue-3.5.13.global.prod.js"),
    ("chart.js", "chart-4.4.1.umd.js"),
    ("d3.js", "d3-7.9.0.min.js"),
    ("mermaid.js", "mermaid-10.9.1.min.js"),
];

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("trowser-flavour: {e}");
            ExitCode::FAILURE
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn run(args: &[String]) -> Result<(), String> {
    if let [command, kind, exe] = args
        && command == "check"
        && kind == "speed"
    {
        let bytes = std::fs::read(exe).map_err(|e| format!("{exe}: {e}"))?;
        let summary = bmux_build_flavour::check_speed(&bytes)?;
        println!("profile applied: {summary}");
        return Ok(());
    }
    let root = workspace_root()
        .canonicalize()
        .map_err(|e| format!("workspace root: {e}"))?;
    let (flags, extra) = args
        .iter()
        .position(|a| a == "--")
        .map_or((args, &[][..]), |at| (&args[..at], &args[at + 1..]));
    let mut cargo_args: Vec<String> = [
        "build",
        "--locked",
        "--release",
        "-p",
        "trowser_cli",
        "--bin",
        "trowser",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    cargo_args.extend(extra.iter().cloned());
    let mut options = Options::new(cargo_args);
    options.dir.clone_from(&root);
    options.label_env = "TROWSER_BUILD_FLAVOUR".to_string();
    options.profdata = std::env::var_os("LLVM_PROFDATA").map(PathBuf::from);
    if let Ok(name) = std::env::var("TROWSER_FLAVOUR")
        && !name.is_empty()
    {
        options.flavour = Flavour::parse(&name)
            .ok_or_else(|| format!("TROWSER_FLAVOUR={name}: unknown flavour"))?;
    }
    let mut install = None;
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--flavour" => {
                let name = flags.next().ok_or("--flavour needs a value")?;
                options.flavour =
                    Flavour::parse(name).ok_or_else(|| format!("unknown flavour {name}"))?;
            }
            "--strict" => options.strict = true,
            "--keep-symbols" => options.keep_symbols = true,
            "--install" => {
                install = Some(PathBuf::from(
                    flags.next().ok_or("--install needs a value")?,
                ));
            }
            other => return Err(format!("unknown option {other}\n{USAGE}")),
        }
    }
    if options.flavour != Flavour::Plain {
        options.train = training(&root)?;
    }
    let mut log = |line: &str| eprintln!("trowser-flavour: {line}");
    let outcome = bmux_build_flavour::build(&options, &mut log).map_err(|e| e.to_string())?;
    let mut path = outcome.executable;
    if let Some(install) = install {
        if let Some(parent) = install.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // Replace rather than overwrite: the old file may be running.
        let _ = std::fs::remove_file(&install);
        std::fs::copy(&path, &install).map_err(|e| format!("{}: {e}", install.display()))?;
        path = install;
    }
    eprintln!("trowser-flavour: built {}", outcome.label);
    println!("{}", path.display());
    Ok(())
}

/// The training commands: one per page, each in a fresh profile with its own daemon.
fn training(root: &Path) -> Result<Vec<String>, String> {
    let pages_dir = training_pages(root)?;
    let mut pages = Vec::new();
    for dir in [
        root.join("tests/fixtures/pages"),
        root.join("tests/corpus"),
        root.join("tests/drive/pages"),
        pages_dir,
    ] {
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut found: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "html"))
            .collect();
        found.sort();
        pages.extend(found);
    }
    let config = root.join("tests/drive/config.toml");
    Ok(pages
        .iter()
        .map(|page| page_command(page, &config))
        .collect())
}

/// Prints and opens `page` with a daemon of its own, then stops the daemon and waits for it
/// to exit (an instrumented daemon writes its profile as it exits).
fn page_command(page: &Path, config: &Path) -> String {
    let page = shell_quote(&page.to_string_lossy());
    let config = shell_quote(&config.to_string_lossy());
    format!(
        "d=$(mktemp -d /tmp/trowser-flavour.XXXXXX) || exit 1
export TROWSER_RUNTIME_DIR=\"$d\" TROWSER_DATA_DIR=\"$d/data\" TROWSER_STATE_DIR=\"$d/state\" \
TROWSER_CONFIG={config}
timeout 300 \"$BIN\" --backend native print {page} --format text --out \"$d/page.txt\"
printed=$?
timeout 300 \"$BIN\" --backend native open --non-interactive {page} >/dev/null
opened=$?
pid=$(cat \"$d\"/*/daemon.pid 2>/dev/null)
\"$BIN\" server stop >/dev/null 2>&1
if [ -n \"$pid\" ]; then
  i=0
  while kill -0 \"$pid\" 2>/dev/null && [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
fi
rm -rf \"$d\"
[ $printed -eq 0 ] && [ $opened -eq 0 ]"
    )
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `tests/training`'s pages beside the bundles they load, in the target directory.
fn training_pages(root: &Path) -> Result<PathBuf, String> {
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let dir = target.join("flavour/training");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let source = root.join("tests/training");
    for entry in std::fs::read_dir(&source).map_err(|e| format!("{}: {e}", source.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if let Some(name) = path.file_name() {
            std::fs::copy(&path, dir.join(name)).map_err(|e| e.to_string())?;
        }
    }
    let libraries = bmux_html_dir(root)?.join("tests/libraries");
    for (name, file) in BUNDLES {
        let from = libraries.join(file);
        std::fs::copy(&from, dir.join(name)).map_err(|e| format!("{}: {e}", from.display()))?;
    }
    Ok(dir)
}

/// The `bmux_html` package's directory (its git checkout), from `cargo metadata`.
fn bmux_html_dir(root: &Path) -> Result<PathBuf, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(root)
        .args(["metadata", "--locked", "--format-version", "1"])
        .output()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata failed: {}", out.status));
    }
    let metadata: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))?;
    metadata["packages"]
        .as_array()
        .and_then(|packages| {
            packages
                .iter()
                .find(|p| p["name"] == "bmux_html")
                .and_then(|p| p["manifest_path"].as_str())
        })
        .and_then(|manifest| Path::new(manifest).parent().map(Path::to_path_buf))
        .ok_or_else(|| "bmux_html is not in cargo metadata".to_string())
}

#[cfg(test)]
mod tests {
    use super::{page_command, shell_quote};
    use std::path::Path;

    #[test]
    fn quotes_paths_for_the_shell() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn a_page_command_prints_opens_and_stops_its_daemon() {
        let command = page_command(Path::new("/p/a.html"), Path::new("/c.toml"));
        assert!(command.contains("print '/p/a.html'"));
        assert!(command.contains("open --non-interactive '/p/a.html'"));
        assert!(command.contains("server stop"));
    }
}
