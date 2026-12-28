#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! CLI schema for trowser.

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// The release build flavour this binary was built as (`speed`, `lean`, `plain`, or `plain
/// (fallback from …)`), as `trowser-flavour` (packages/flavour) labels its builds; `None` for
/// an ordinary cargo build.
#[must_use]
pub fn build_flavour() -> Option<&'static str> {
    option_env!("TROWSER_BUILD_FLAVOUR").filter(|flavour| !flavour.is_empty())
}

/// What `trowser --version` prints after `trowser `: the package version, then in parentheses
/// the build flavour of a flavour build and the engine page scripts run on, as in
/// `0.1.0 (speed, bmux_js)`.
#[must_use]
pub fn version(script_engine: Option<&str>) -> String {
    describe_version(build_flavour(), script_engine)
}

fn describe_version(flavour: Option<&str>, script_engine: Option<&str>) -> String {
    let version = env!("CARGO_PKG_VERSION");
    match (flavour, script_engine) {
        (Some(flavour), Some(engine)) => format!("{version} ({flavour}, {engine})"),
        (Some(only), None) | (None, Some(only)) => format!("{version} ({only})"),
        (None, None) => version.to_string(),
    }
}

/// Top-level trowser CLI.
#[derive(Debug, Clone, Parser)]
#[command(name = "trowser", version)]
#[command(about = "Experimental daemon-backed terminal web browser")]
pub struct Cli {
    /// Override config file path.
    #[arg(long, env = "TROWSER_CONFIG")]
    pub config: Option<PathBuf>,
    /// Select an isolated runtime name.
    #[arg(long, env = "TROWSER_RUNTIME_NAME")]
    pub runtime: Option<String>,
    /// Output machine-readable JSON when supported.
    #[arg(long, global = true)]
    pub json: bool,
    /// Browser backend for tabs this command opens: `cdp`, `native`, or
    /// `auto` (native with a CDP fallback). Defaults to the config's
    /// `browser.backend` (`auto`).
    #[arg(long, global = true, value_enum)]
    pub backend: Option<BackendArg>,
    /// Command to run. With no command, trowser opens interactive terminal browser mode.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Top-level trowser commands.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Open a URL in interactive trowser mode by default.
    Open {
        /// URL to open.
        url: String,
        /// Render once to stdout and exit instead of entering interactive mode.
        #[arg(long)]
        non_interactive: bool,
    },
    /// Start interactive terminal browser mode.
    Interactive,
    /// Manage the trowser daemon.
    Server {
        /// Server command.
        #[command(subcommand)]
        command: ServerCommand,
    },
    /// Manage persisted trowser sessions.
    Session {
        /// Session command.
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Print daemon/client status.
    Status,
    /// Follow a numbered link from the active page.
    Follow {
        /// Link id to follow.
        link_id: u32,
    },
    /// Navigate the active tab backward.
    Back,
    /// Navigate the active tab forward.
    Forward,
    /// Load the active tab's page again, trying Chromium again if it failed.
    Reload,
    /// Click/activate a numbered form control.
    Click {
        /// Control id to click.
        control_id: u32,
    },
    /// Input text into a numbered form control.
    Input {
        /// Control id to fill.
        control_id: u32,
        /// Text to input.
        text: String,
    },
    /// Manage browser tabs.
    Tabs {
        /// Tabs command.
        #[command(subcommand)]
        command: TabsCommand,
    },
    /// Print resolved paths.
    Paths,
    /// Print terminal capability information.
    Doctor,
    /// Print the active tab (or a URL, opened on the native backend) as pages:
    /// `@media print` styles, `@page` sizes and margins, page breaks.
    Print(PrintArgs),
    /// Show what the pages of a tab logged, and the errors nobody caught.
    Console(ConsoleArgs),
    /// Compare the native engine against Chromium on pages (DOM, computed
    /// styles, box geometry, semantic blocks). A development tool, built
    /// only with the CLI's `differential` feature.
    #[cfg(feature = "diff")]
    Diff(DiffArgs),
}

/// Arguments for `trowser console`.
#[derive(Debug, Clone, Args)]
pub struct ConsoleArgs {
    /// Tab id to read; the active tab without it.
    #[arg(long)]
    pub tab: Option<String>,
    /// Leave out messages less severe than this.
    #[arg(long, value_enum, default_value_t = ConsoleLevelArg::Debug)]
    pub level: ConsoleLevelArg,
    /// Forget the messages instead of showing them.
    #[arg(long, conflicts_with = "level")]
    pub clear: bool,
}

/// How severe a console message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ConsoleLevelArg {
    /// Everything.
    Debug,
    /// `console.log` and `console.info`.
    Info,
    /// Warnings.
    Warn,
    /// Errors.
    Error,
}

/// Arguments for `trowser print`.
#[derive(Debug, Clone, Args)]
pub struct PrintArgs {
    /// Page to open and print (on the native backend); the active tab without it.
    pub url: Option<String>,
    /// Output: `text` (pages as plain text, separated by form feeds) or `png` (one
    /// image per page).
    #[arg(long, value_enum, default_value_t = PrintFormat::Text)]
    pub format: PrintFormat,
    /// Where to write: a file for `text` (stdout without it), a path stem for `png`
    /// (`STEM-1.png`, `STEM-2.png`, ...; required).
    #[arg(long, short)]
    pub out: Option<PathBuf>,
    /// Paper size where `@page` rules leave it `auto`.
    #[arg(long, value_enum, default_value_t = PaperArg::A4)]
    pub paper: PaperArg,
    /// Pixels per CSS px for `png`, in percent.
    #[arg(long, default_value_t = 100)]
    pub scale: u16,
}

/// `trowser print` output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PrintFormat {
    /// Plain text pages, separated by form feeds.
    Text,
    /// One PNG image per page.
    Png,
}

/// Paper sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PaperArg {
    /// ISO A4 (210 x 297 mm).
    A4,
    /// US Letter (8.5 x 11 in).
    Letter,
}

/// Arguments for `trowser diff`.
#[cfg(feature = "diff")]
#[derive(Debug, Clone, Args)]
pub struct DiffArgs {
    /// Pages to compare: URLs or local HTML files.
    #[arg(required = true, num_args = 1..)]
    pub targets: Vec<String>,
    /// Layout viewport in CSS pixels, as `WIDTHxHEIGHT`.
    #[arg(long, default_value = "1024x768", value_parser = parse_viewport)]
    pub viewport: (u32, u32),
    /// Largest geometry difference that still matches, in CSS pixels.
    #[arg(long, default_value_t = 1.0)]
    pub geometry_tolerance: f64,
    /// Mismatches listed per category per page.
    #[arg(long, default_value_t = 20)]
    pub max_mismatches: usize,
    /// How long timers may run after load before inspecting, in milliseconds.
    #[arg(long, default_value_t = 100)]
    pub settle_ms: u32,
    /// Chromium binary (defaults to the config's `browser.binary`, then `PATH`).
    #[arg(long)]
    pub chromium: Option<PathBuf>,
    /// Do not run page scripts on the native backend.
    #[arg(long)]
    pub no_native_scripts: bool,
}

/// Parse `WIDTHxHEIGHT`.
///
/// # Errors
///
/// * The value is not two positive integers separated by `x`.
#[cfg(feature = "diff")]
pub fn parse_viewport(value: &str) -> Result<(u32, u32), String> {
    let (width, height) = value
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("expected WIDTHxHEIGHT, got {value:?}"))?;
    let parse = |part: &str| {
        part.trim()
            .parse::<u32>()
            .ok()
            .filter(|size| *size > 0)
            .ok_or_else(|| format!("expected WIDTHxHEIGHT, got {value:?}"))
    };
    Ok((parse(width)?, parse(height)?))
}

/// Tabs commands.
#[derive(Debug, Clone, Subcommand)]
pub enum TabsCommand {
    /// List daemon tabs.
    List,
    /// Switch to a tab.
    Switch {
        /// Tab id to activate.
        tab_id: String,
    },
    /// Close a tab, or all tabs with `--all`.
    Close(TabCloseArgs),
    /// Close all tabs.
    CloseAll,
    /// Switch to the next tab.
    Next,
    /// Switch to the previous tab.
    Previous,
}

/// Arguments for closing tabs.
#[derive(Debug, Clone, Args)]
pub struct TabCloseArgs {
    /// Tab id to close. Omit when using `--all`.
    pub tab_id: Option<String>,
    /// Close all tabs.
    #[arg(long)]
    pub all: bool,
}

/// Session commands.
#[derive(Debug, Clone, Subcommand)]
pub enum SessionCommand {
    /// Save the current session snapshot.
    Save,
    /// Restore the persisted session snapshot.
    Restore,
    /// Clear the persisted session snapshot.
    Clear,
}

/// Daemon commands.
#[derive(Debug, Clone, Subcommand)]
pub enum ServerCommand {
    /// Start the daemon.
    Start {
        /// Run in the foreground instead of daemonizing.
        #[arg(long)]
        foreground: bool,
    },
    /// Stop the daemon.
    Stop,
    /// Print daemon status.
    Status,
}

/// Browser backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// Chromium via Chrome `DevTools` Protocol.
    #[value(alias = "chromium-cdp")]
    Cdp,
    /// trowser's own engine (`bmux_html`) in the daemon.
    Native,
    /// Native (unless `browser.sites` sends the site to CDP), reopening on
    /// CDP when the native engine cannot load or render the page.
    Auto,
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{BackendArg, Cli, Command, ConsoleLevelArg, TabsCommand, describe_version};

    #[test]
    fn version_names_the_build_flavour_and_the_script_engine() {
        let package = env!("CARGO_PKG_VERSION");
        assert_eq!(
            describe_version(Some("speed"), Some("bmux_js")),
            format!("{package} (speed, bmux_js)")
        );
        assert_eq!(
            describe_version(Some("lean"), None),
            format!("{package} (lean)")
        );
        assert_eq!(
            describe_version(None, Some("bmux_js")),
            format!("{package} (bmux_js)")
        );
        assert_eq!(describe_version(None, None), package);
    }

    #[test]
    fn parses_backend_flag_anywhere() {
        let cli = Cli::try_parse_from(["trowser", "--backend", "native", "open", "x.html"])
            .expect("parse command");
        assert_eq!(cli.backend, Some(BackendArg::Native));
        let cli = Cli::try_parse_from(["trowser", "open", "x.html", "--backend", "auto"])
            .expect("parse command");
        assert_eq!(cli.backend, Some(BackendArg::Auto));
        let cli = Cli::try_parse_from(["trowser", "--backend", "chromium-cdp", "status"])
            .expect("parse command");
        assert_eq!(cli.backend, Some(BackendArg::Cdp));
        assert!(Cli::try_parse_from(["trowser", "--backend", "gecko", "status"]).is_err());
        assert_eq!(
            Cli::try_parse_from(["trowser", "status"]).unwrap().backend,
            None
        );
    }

    #[test]
    fn parses_tabs_list_command() {
        let cli = Cli::try_parse_from(["trowser", "tabs", "list"]).expect("parse command");

        let Some(Command::Tabs {
            command: TabsCommand::List,
        }) = cli.command
        else {
            panic!("expected tabs list command");
        };
    }

    #[test]
    fn parses_tabs_close_all_flag() {
        let cli =
            Cli::try_parse_from(["trowser", "tabs", "close", "--all"]).expect("parse command");

        let Some(Command::Tabs {
            command: TabsCommand::Close(args),
        }) = cli.command
        else {
            panic!("expected tabs close command");
        };
        assert!(args.all);
        assert!(args.tab_id.is_none());
    }

    #[test]
    fn parses_tabs_close_all_command() {
        let cli = Cli::try_parse_from(["trowser", "tabs", "close-all"]).expect("parse command");

        let Some(Command::Tabs {
            command: TabsCommand::CloseAll,
        }) = cli.command
        else {
            panic!("expected tabs close-all command");
        };
    }

    #[test]
    fn parses_console_command() {
        let parse = |args: &[&str]| {
            let args = ["trowser", "console"].iter().chain(args);
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Some(Command::Console(args)) => (args, cli.json),
                other => panic!("expected console command, not {other:?}"),
            })
        };
        let (args, json) = parse(&[]).expect("parse command");
        assert!(args.tab.is_none() && !args.clear && !json);
        assert_eq!(args.level, ConsoleLevelArg::Debug);
        let (args, json) = parse(&["--tab", "tab-1", "--level", "warn", "--json"]).unwrap();
        assert_eq!((args.tab.as_deref(), json), (Some("tab-1"), true));
        assert_eq!(args.level, ConsoleLevelArg::Warn);
        assert!(parse(&["--clear"]).unwrap().0.clear);
        assert!(parse(&["--clear", "--level", "warn"]).is_err());
    }

    #[cfg(feature = "diff")]
    #[test]
    fn parses_diff_command() {
        let cli = Cli::try_parse_from([
            "trowser",
            "diff",
            "a.html",
            "https://example.com/",
            "--viewport",
            "800x600",
            "--json",
        ])
        .expect("parse command");
        assert!(cli.json);
        let Some(Command::Diff(args)) = cli.command else {
            panic!("expected diff command");
        };
        assert_eq!(args.targets, ["a.html", "https://example.com/"]);
        assert_eq!(args.viewport, (800, 600));
        assert!((args.geometry_tolerance - 1.0).abs() < f64::EPSILON);
        assert!(Cli::try_parse_from(["trowser", "diff"]).is_err());
        assert!(Cli::try_parse_from(["trowser", "diff", "a.html", "--viewport", "0x5"]).is_err());
    }

    #[cfg(not(feature = "diff"))]
    #[test]
    fn diff_is_absent_by_default() {
        assert!(Cli::try_parse_from(["trowser", "diff", "a.html"]).is_err());
    }

    #[test]
    fn rejects_legacy_tab_command() {
        assert!(Cli::try_parse_from(["trowser", "tab", "list"]).is_err());
    }

    #[test]
    fn rejects_legacy_top_level_tab_commands() {
        assert!(Cli::try_parse_from(["trowser", "switch", "tab-0"]).is_err());
        assert!(Cli::try_parse_from(["trowser", "close", "tab-0"]).is_err());
        assert!(Cli::try_parse_from(["trowser", "next-tab"]).is_err());
        assert!(Cli::try_parse_from(["trowser", "previous-tab"]).is_err());
    }
}
