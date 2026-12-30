#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Command-line interface for trowser.

use std::io::ErrorKind;
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};
use trowser_browser_cdp::discover_browser_binary;
use trowser_cli_schema::{
    BackendArg, Cli, Command, ServerCommand, SessionCommand, TabCloseArgs, TabsCommand,
};
use trowser_client::{ClientError, TrowserClient};
use trowser_config::{BackendSelection, ConfigPaths, TROWSER_DAEMON_READY_FILE_ENV, TrowserConfig};
use trowser_ipc::{BackendPreference, Request, Response, ServerStatus, SettleState, ViewportHint};
use trowser_server::{STOP_TIMEOUT, TrowserServer};
use trowser_session_models::ActionId;
use trowser_terminal::{RenderMode, TerminalRenderOptions, render_plain_text};

mod bmux_interactive;
mod clipboard;
mod console;
mod print;
mod trace;

/// How long the end of the process waits for blocking work, such as a page that keeps its
/// thread busy.
const EXIT_GRACE: Duration = Duration::from_millis(500);

/// How long a page that is read once may go on rendering after its load.
const SETTLE_MS: u32 = 1000;

/// Runs the trowser CLI to its end and returns the exit code.
///
/// # Errors
///
/// Returns an error when the async runtime cannot start or the command fails.
pub fn run_to_exit() -> Result<u8> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run());
    // (Dropping the runtime would wait for all of that work.)
    runtime.shutdown_timeout(EXIT_GRACE);
    result
}

/// Runs the trowser CLI.
///
/// # Errors
///
/// Returns an error when config loading or command execution fails.
async fn run() -> Result<u8> {
    trace::init_trace();
    let cli = parse_cli();
    apply_runtime_override(cli.runtime.as_deref());
    apply_config_override(cli.config.as_ref());

    let paths = ConfigPaths::resolve();
    let mut config = TrowserConfig::load(&paths)?;
    // `--backend` picks the backend of the tabs this command opens; the
    // daemon's own default stays its config.
    let backend = cli.backend.map(backend_preference);
    if let Some(selection) = cli.backend.map(backend_selection) {
        config.browser.backend = selection;
    }

    let command = cli.command.unwrap_or(Command::Interactive);
    // Whoever owns the runtime directory could listen there in the daemon's place. (These two
    // only tell what is where.)
    if !matches!(command, Command::Paths | Command::Doctor) {
        paths.claim_runtime_dir()?;
    }
    match command {
        Command::Open {
            url,
            non_interactive,
        } if non_interactive || cli.json => {
            run_open(&paths, &config, &resolve_url(&url), backend, cli.json).await
        }
        Command::Open {
            url,
            non_interactive: _,
        } => run_bmux_interactive(&paths, &config, Some(resolve_url(&url)), backend).await,
        Command::Interactive => run_bmux_interactive(&paths, &config, None, backend).await,
        Command::Server { command } => run_server(&command, &paths, cli.json).await,
        Command::Session { command } => run_session(&command, &paths, cli.json).await,
        Command::Tabs { command } => run_tabs_command(&command, &paths, &config, cli.json).await,
        Command::Status => run_status(&paths, cli.json).await,
        Command::Follow { link_id } => run_follow(&paths, &config, link_id, cli.json).await,
        Command::Back => {
            run_navigation(
                &paths,
                &config,
                Request::Back {
                    viewport: Some(config_viewport_hint(&config)),
                },
                cli.json,
            )
            .await
        }
        Command::Forward => {
            run_navigation(
                &paths,
                &config,
                Request::Forward {
                    viewport: Some(config_viewport_hint(&config)),
                },
                cli.json,
            )
            .await
        }
        Command::Reload => {
            run_navigation(
                &paths,
                &config,
                Request::Reload {
                    viewport: Some(config_viewport_hint(&config)),
                },
                cli.json,
            )
            .await
        }
        Command::Click { control_id } => {
            run_navigation(
                &paths,
                &config,
                Request::ClickControl { control_id },
                cli.json,
            )
            .await
        }
        Command::Input { control_id, text } => {
            run_navigation(
                &paths,
                &config,
                Request::InputText { control_id, text },
                cli.json,
            )
            .await
        }
        Command::Paths => Ok(run_paths(&paths, cli.json)),
        Command::Doctor => Ok(run_doctor(&config, cli.json)),
        Command::Print(args) => print::run_print(&paths, &config, &args).await,
        Command::Console(args) => console::run_console(&paths, &args, cli.json).await,
        #[cfg(feature = "differential")]
        Command::Diff(args) => run_diff(&config, &args, cli.json).await,
    }
}

/// Parses the command line as [`Cli::parse`] does, with `--version` naming the build flavour
/// and the script engine.
fn parse_cli() -> Cli {
    // One string for the whole process; clap keeps a `&'static str`.
    let version: &'static str =
        Box::leak(trowser_cli_schema::version(native_script_engine()).into_boxed_str());
    let mut command = Cli::command().version(version);
    let matches = command.get_matches_mut();
    Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.format(&mut command).exit())
}

const fn backend_preference(backend: BackendArg) -> BackendPreference {
    match backend {
        BackendArg::Cdp => BackendPreference::Cdp,
        BackendArg::Native => BackendPreference::Native,
        BackendArg::Auto => BackendPreference::Auto,
    }
}

const fn backend_selection(backend: BackendArg) -> BackendSelection {
    match backend {
        BackendArg::Cdp => BackendSelection::Cdp,
        BackendArg::Native => BackendSelection::Native,
        BackendArg::Auto => BackendSelection::Auto,
    }
}

fn apply_runtime_override(runtime: Option<&str>) {
    if let Some(runtime) = runtime
        && !runtime.trim().is_empty()
    {
        // SAFETY: CLI bootstrap before any threads are spawned.
        unsafe { std::env::set_var(trowser_config::TROWSER_RUNTIME_NAME_ENV, runtime) };
    }
}

fn apply_config_override(config: Option<&std::path::PathBuf>) {
    if let Some(config) = config {
        // SAFETY: CLI bootstrap before any threads are spawned.
        unsafe { std::env::set_var(trowser_config::TROWSER_CONFIG_ENV, config) };
    }
}

async fn run_open(
    paths: &ConfigPaths,
    config: &TrowserConfig,
    url: &str,
    backend: Option<BackendPreference>,
    json: bool,
) -> Result<u8> {
    let client = ensure_server(paths).await?;
    let viewport = config_viewport_hint(config);
    let opened = client
        .send(&Request::Open {
            url: url.to_string(),
            viewport: Some(viewport),
            backend,
        })
        .await?;

    let Response::Opened { tab_id } = opened else {
        anyhow::bail!("unexpected open response: {opened:?}");
    };
    settle(&client, Some(tab_id.clone())).await?;

    let snapshot = client
        .send(&Request::Snapshot {
            tab_id,
            viewport: Some(viewport),
        })
        .await?;
    let Response::Snapshot { page } = snapshot else {
        anyhow::bail!("unexpected snapshot response: {snapshot:?}");
    };
    print_page(config, &page, json)?;
    Ok(0)
}

/// Lets a page finish rendering before it is read once. A page that never does is read as it
/// is; one on a backend or a daemon that cannot tell, too.
async fn settle(
    client: &TrowserClient,
    tab_id: Option<trowser_session_models::TabId>,
) -> Result<()> {
    if client.settle(tab_id, SETTLE_MS).await? == Some(SettleState::Running) {
        eprintln!("note: the page keeps changing; this is how it looks now");
    }
    Ok(())
}

async fn run_follow(
    paths: &ConfigPaths,
    config: &TrowserConfig,
    link_id: u32,
    json: bool,
) -> Result<u8> {
    let client = ensure_server(paths).await?;
    let viewport = config_viewport_hint(config);
    let followed = client
        .send(&Request::FollowLink {
            link_id,
            viewport: Some(viewport),
        })
        .await?;
    let Response::Opened { tab_id } = followed else {
        anyhow::bail!("unexpected follow response: {followed:?}");
    };
    settle(&client, Some(tab_id.clone())).await?;

    let snapshot = client
        .send(&Request::Snapshot {
            tab_id,
            viewport: Some(viewport),
        })
        .await?;
    let Response::Snapshot { page } = snapshot else {
        anyhow::bail!("unexpected snapshot response: {snapshot:?}");
    };
    print_page(config, &page, json)?;
    Ok(0)
}

async fn run_navigation(
    paths: &ConfigPaths,
    config: &TrowserConfig,
    request: Request,
    json: bool,
) -> Result<u8> {
    let client = ensure_server(paths).await?;
    let tab_id = navigate(&client, request).await?;
    settle(&client, Some(tab_id.clone())).await?;
    let page = snapshot_tab(&client, tab_id, None).await?;
    print_page(config, &page, json)?;
    Ok(0)
}

async fn run_maybe_navigation(
    paths: &ConfigPaths,
    config: &TrowserConfig,
    request: Request,
    json: bool,
) -> Result<u8> {
    let client = ensure_server(paths).await?;
    match client.send(&request).await? {
        Response::Opened { tab_id } => {
            settle(&client, Some(tab_id.clone())).await?;
            let viewport = Some(config_viewport_hint(config));
            let page = snapshot_tab(&client, tab_id, viewport).await?;
            print_page(config, &page, json)?;
        }
        Response::Ok if json => println!("{}", serde_json::json!({ "ok": true })),
        Response::Ok => println!("ok"),
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected navigation response: {unexpected:?}"),
    }
    Ok(0)
}

fn print_page(
    config: &TrowserConfig,
    page: &trowser_render::SemanticPage,
    json: bool,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(page)?);
    } else {
        if let Some(notice) = &page.notice {
            eprintln!("note: {}. {}", notice.title, notice.detail);
            if notice.retry {
                eprintln!("note: `trowser reload` tries again");
            }
        }
        let rendered = render_plain_text(
            page,
            &TerminalRenderOptions {
                width: plain_text_width(config),
            },
            RenderMode::default(),
        );
        print!("{rendered}");
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "small terminal input loop is clearer while interactive mode is still minimal"
)]
async fn run_bmux_interactive(
    paths: &ConfigPaths,
    config: &TrowserConfig,
    initial_url: Option<String>,
    backend: Option<BackendPreference>,
) -> Result<u8> {
    let client = ensure_server(paths).await?;
    let page = empty_page("Loading browser state…");
    // Boxed: the interactive runtime owns large program and presenter state.
    Box::pin(bmux_interactive::run(
        client,
        config,
        page,
        initial_url,
        backend,
    ))
    .await
}

async fn follow_and_snapshot(
    client: &TrowserClient,
    link_id: u32,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    let followed = client
        .send(&Request::FollowLink { link_id, viewport })
        .await?;
    let Response::Opened { tab_id } = followed else {
        anyhow::bail!("unexpected follow response: {followed:?}");
    };
    snapshot_tab(client, tab_id, None).await
}

async fn close_active_tab_and_snapshot(
    client: &TrowserClient,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    let active = client.send(&Request::ActiveSnapshot { viewport }).await?;
    let Response::ActiveSnapshot { tab_id, .. } = active else {
        return Ok(empty_page("Press Ctrl-T or o to open a page."));
    };
    match client.send(&Request::CloseTab { tab_id }).await? {
        Response::Opened { tab_id } => snapshot_tab(client, tab_id, viewport).await,
        Response::Ok => Ok(empty_page("Press Ctrl-T or o to open a page.")),
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected close response: {unexpected:?}"),
    }
}

async fn click_and_snapshot(
    client: &TrowserClient,
    control_id: u32,
) -> Result<trowser_render::SemanticPage> {
    navigation_and_snapshot(client, Request::ClickControl { control_id }).await
}

async fn activate_or_follow_link(
    client: &TrowserClient,
    link_id: u32,
    action_id: Option<ActionId>,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    if let Some(action_id) = action_id {
        navigation_and_snapshot(
            client,
            Request::ActivateAction {
                action_id,
                viewport,
            },
        )
        .await
    } else {
        follow_and_snapshot(client, link_id, viewport).await
    }
}

async fn activate_or_click_control(
    client: &TrowserClient,
    control_id: u32,
    action_id: Option<ActionId>,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    if let Some(action_id) = action_id {
        navigation_and_snapshot(
            client,
            Request::ActivateAction {
                action_id,
                viewport,
            },
        )
        .await
    } else {
        click_and_snapshot(client, control_id).await
    }
}

async fn input_and_snapshot(
    client: &TrowserClient,
    control_id: u32,
    text: String,
) -> Result<trowser_render::SemanticPage> {
    navigation_and_snapshot(client, Request::InputText { control_id, text }).await
}

async fn input_control_or_action(
    client: &TrowserClient,
    control_id: u32,
    action_id: Option<ActionId>,
    text: String,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    if let Some(action_id) = action_id {
        navigation_and_snapshot(
            client,
            Request::InputTextAction {
                action_id,
                text,
                viewport,
            },
        )
        .await
    } else {
        input_and_snapshot(client, control_id, text).await
    }
}

/// The page of a tab after `request`, which said how large its page is shown.
async fn navigation_and_snapshot(
    client: &TrowserClient,
    request: Request,
) -> Result<trowser_render::SemanticPage> {
    let tab_id = navigate(client, request).await?;
    snapshot_tab(client, tab_id, None).await
}

async fn navigate(
    client: &TrowserClient,
    request: Request,
) -> Result<trowser_session_models::TabId> {
    let response = client.send(&request).await?;
    match response {
        Response::Opened { tab_id } => Ok(tab_id),
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected navigation response: {unexpected:?}"),
    }
}

/// The page of a tab. In Chromium one that was read for another `viewport` is loaded anew;
/// `None` takes it as it is.
async fn snapshot_tab(
    client: &TrowserClient,
    tab_id: trowser_session_models::TabId,
    viewport: Option<ViewportHint>,
) -> Result<trowser_render::SemanticPage> {
    let snapshot = client.send(&Request::Snapshot { tab_id, viewport }).await?;
    let Response::Snapshot { page } = snapshot else {
        anyhow::bail!("unexpected snapshot response: {snapshot:?}");
    };
    Ok(page)
}

fn empty_page(message: &str) -> trowser_render::SemanticPage {
    trowser_render::SemanticPage::message("", "trowser", &[message])
}

/// Width of plain-text output: the terminal's when stdout is one, capped by
/// the configured maximum.
fn plain_text_width(config: &TrowserConfig) -> u16 {
    use std::io::IsTerminal;
    let terminal = std::io::stdout()
        .is_terminal()
        .then(|| bmux_tui::terminal_io::terminal_size().ok())
        .flatten()
        .map(|size| size.width);
    terminal.map_or(config.render.max_width, |width| {
        width.min(config.render.max_width)
    })
}

/// A URL to open: an existing local file becomes a `file://` URL, anything
/// else is passed to the browser unchanged.
fn resolve_url(input: &str) -> String {
    let path = std::path::Path::new(input);
    if !input.contains("://")
        && path.exists()
        && let Ok(absolute) = std::fs::canonicalize(path)
    {
        return format!("file://{}", absolute.display());
    }
    input.to_string()
}

const fn config_viewport_hint(config: &TrowserConfig) -> ViewportHint {
    ViewportHint {
        width_cells: config.render.max_width,
        height_cells: 40,
        scroll_row: None,
    }
}

async fn run_session(command: &SessionCommand, paths: &ConfigPaths, json: bool) -> Result<u8> {
    let client = ensure_server(paths).await?;
    let request = match command {
        SessionCommand::Save => Request::SaveSession,
        SessionCommand::Restore => Request::RestoreSession,
        SessionCommand::Clear => Request::ClearSession,
    };
    let response = client.send(&request).await?;
    match response {
        Response::Ok => {
            if json {
                println!("{}", serde_json::json!({ "ok": true }));
            } else {
                println!("ok");
            }
        }
        Response::Opened { tab_id } => {
            if json {
                println!("{}", serde_json::json!({ "active_tab": tab_id.as_str() }));
            } else {
                println!("restored session; active tab {}", tab_id.as_str());
            }
        }
        Response::Error { message } => anyhow::bail!(message),
        unexpected => anyhow::bail!("unexpected session response: {unexpected:?}"),
    }
    Ok(0)
}

async fn run_tabs_command(
    command: &TabsCommand,
    paths: &ConfigPaths,
    config: &TrowserConfig,
    json: bool,
) -> Result<u8> {
    match command {
        TabsCommand::List => run_tabs(paths, json).await,
        TabsCommand::Switch { tab_id } => {
            run_navigation(
                paths,
                config,
                Request::SwitchTab {
                    tab_id: trowser_session_models::TabId::new(tab_id.as_str()),
                },
                json,
            )
            .await
        }
        TabsCommand::Close(args) => run_tab_close(args, paths, config, json).await,
        TabsCommand::CloseAll => run_close_all_tabs(paths, json).await,
        TabsCommand::Next => run_navigation(paths, config, Request::NextTab, json).await,
        TabsCommand::Previous => run_navigation(paths, config, Request::PreviousTab, json).await,
    }
}

async fn run_tab_close(
    args: &TabCloseArgs,
    paths: &ConfigPaths,
    config: &TrowserConfig,
    json: bool,
) -> Result<u8> {
    match (args.all, args.tab_id.as_ref()) {
        (true, None) => run_close_all_tabs(paths, json).await,
        (true, Some(_)) => anyhow::bail!("use either a tab id or --all, not both"),
        (false, Some(tab_id)) => {
            run_maybe_navigation(
                paths,
                config,
                Request::CloseTab {
                    tab_id: trowser_session_models::TabId::new(tab_id.as_str()),
                },
                json,
            )
            .await
        }
        (false, None) => anyhow::bail!("missing tab id; pass a tab id or --all"),
    }
}

async fn run_close_all_tabs(paths: &ConfigPaths, json: bool) -> Result<u8> {
    let client = ensure_server(paths).await?;
    let outcome = close_all_tabs(&client).await?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "closed_tabs": outcome.closed_tabs,
                "active_tab": outcome.active_tab.as_deref(),
            })
        );
    } else {
        let noun = if outcome.closed_tabs.len() == 1 {
            "tab"
        } else {
            "tabs"
        };
        println!("closed {} {noun}", outcome.closed_tabs.len());
    }

    Ok(0)
}

struct CloseAllTabsOutcome {
    closed_tabs: Vec<String>,
    active_tab: Option<String>,
}

async fn close_all_tabs(client: &TrowserClient) -> Result<CloseAllTabsOutcome> {
    let response = client.send(&Request::ListTabs).await?;
    let Response::Tabs(snapshot) = response else {
        anyhow::bail!("unexpected tabs response: {response:?}");
    };
    let mut closed_tabs = Vec::with_capacity(snapshot.tabs.len());

    for tab in snapshot.tabs {
        let tab_id = tab.id;
        let tab_id_text = tab_id.as_str().to_string();
        match client.send(&Request::CloseTab { tab_id }).await? {
            Response::Ok | Response::Opened { .. } => closed_tabs.push(tab_id_text),
            unexpected => anyhow::bail!("unexpected close response: {unexpected:?}"),
        }
    }

    let active_tab = current_active_tab(client).await?;
    Ok(CloseAllTabsOutcome {
        closed_tabs,
        active_tab,
    })
}

async fn current_active_tab(client: &TrowserClient) -> Result<Option<String>> {
    let response = client.send(&Request::ListTabs).await?;
    let Response::Tabs(snapshot) = response else {
        anyhow::bail!("unexpected tabs response: {response:?}");
    };
    Ok(snapshot
        .active_tab
        .map(|tab_id| tab_id.as_str().to_string()))
}

async fn run_server(command: &ServerCommand, paths: &ConfigPaths, json: bool) -> Result<u8> {
    let config = TrowserConfig::load(paths)?;
    let server = TrowserServer::new(paths.clone(), config);
    match command {
        ServerCommand::Start { foreground } => {
            if !foreground {
                return run_server_start_background(paths, json).await;
            }
            refuse_beside_older_daemon(paths).await?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "server": "start",
                        "foreground": true,
                        "socket": paths.server_socket_path(),
                    })
                );
            } else {
                println!(
                    "trowser daemon listening on {}",
                    paths.server_socket_path().display()
                );
            }
            server.run_foreground().await?;
        }
        ServerCommand::Stop => run_server_stop(paths, json).await?,
        ServerCommand::Status => {
            run_status(paths, json).await?;
        }
    }
    Ok(0)
}

async fn ensure_server(paths: &ConfigPaths) -> Result<TrowserClient> {
    let client = TrowserClient::new(paths.clone());
    match client.send(&Request::Status).await {
        Ok(_) => Ok(client),
        Err(error) if should_recover_daemon(&error) => {
            let _ = terminate_daemon(paths).await?;
            remove_stale_runtime_files(paths)?;
            run_server_start_background(paths, false).await?;
            Ok(TrowserClient::new(paths.clone()))
        }
        Err(error) => Err(error.into()),
    }
}

fn should_recover_daemon(error: &ClientError) -> bool {
    match error {
        ClientError::Connect { .. } => true,
        ClientError::Io(error) => matches!(
            error.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
        ),
        ClientError::Encode(_)
        | ClientError::Server(_)
        | ClientError::Timeout(_)
        | ClientError::TransportUnavailable { .. } => false,
    }
}

fn remove_stale_socket(paths: &ConfigPaths) -> Result<()> {
    remove_if_present(&paths.server_socket_path())
}

fn remove_stale_pid_file(paths: &ConfigPaths) -> Result<()> {
    remove_if_present(&paths.daemon_pid_path())
}

/// Removes a runtime file. A daemon that is exiting removes its own at the same time, so one
/// that is gone already is no error.
fn remove_if_present(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn remove_stale_runtime_files(paths: &ConfigPaths) -> Result<()> {
    remove_stale_socket(paths)?;
    remove_stale_pid_file(paths)
}

async fn run_server_start_background(paths: &ConfigPaths, json: bool) -> Result<u8> {
    refuse_beside_older_daemon(paths).await?;
    remove_stale_socket(paths)?;
    trowser_private_files::create_dir_all(&paths.runtime_dir())?;
    trowser_private_files::create_dir_all(&paths.log_dir())?;

    let ready_file = paths.runtime_dir().join("daemon.ready");
    if ready_file.exists() {
        std::fs::remove_file(&ready_file)?;
    }

    let log_path = paths.log_dir().join("daemon.log");
    let log = trowser_private_files::append(&log_path)?;
    let log_for_stderr = log.try_clone()?;

    let exe = std::env::current_exe()?;
    let mut command = ProcessCommand::new(exe);
    command
        .arg("server")
        .arg("start")
        .arg("--foreground")
        .env(TROWSER_DAEMON_READY_FILE_ENV, &ready_file)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_for_stderr));
    let mut child = command.spawn()?;
    let startup_deadline = Instant::now() + Duration::from_secs(10);

    loop {
        if ready_file.exists() {
            let client = TrowserClient::new(paths.clone());
            if tokio::time::timeout(Duration::from_secs(2), client.send(&Request::Status))
                .await
                .is_ok_and(|result| result.is_ok())
            {
                report_server_started(paths, &log_path, json);
                return Ok(0);
            }
            if let Err(error) = child.kill() {
                eprintln!("failed to kill unhealthy trowser daemon: {error}");
            }
            anyhow::bail!(
                "trowser daemon wrote readiness file but failed health check; log: {}",
                log_path.display()
            );
        }

        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "trowser daemon exited during startup with status {status}; log: {}",
                log_path.display()
            );
        }

        if Instant::now() >= startup_deadline {
            if let Err(error) = child.kill() {
                eprintln!("failed to kill timed-out trowser daemon: {error}");
            }
            remove_stale_runtime_files(paths)?;
            anyhow::bail!(
                "timed out waiting for trowser daemon startup; log: {}",
                log_path.display()
            );
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn report_server_started(paths: &ConfigPaths, log_path: &std::path::Path, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "server": "started",
                "socket": paths.server_socket_path(),
                "log": log_path,
            })
        );
    } else {
        eprintln!("trowser daemon started");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopOutcome {
    Stopped,
    NotRunning,
}

/// The paths of a daemon that an older version started in the runtime directory it had, if one
/// answers there.
async fn older_daemon(paths: &ConfigPaths) -> Option<ConfigPaths> {
    #[cfg(unix)]
    {
        let older = paths.older_runtime()?;
        let answer = TrowserClient::new(older.clone())
            .send(&Request::Status)
            .await;
        (!matches!(answer, Err(ClientError::Connect { .. }))).then_some(older)
    }
    #[cfg(not(unix))]
    {
        let _ = paths;
        None
    }
}

/// Fails while a daemon of an older version runs: a second one would write the same session and
/// want the same Chromium profile.
async fn refuse_beside_older_daemon(paths: &ConfigPaths) -> Result<()> {
    if let Some(older) = older_daemon(paths).await {
        anyhow::bail!(
            "a daemon of an older trowser still runs in {}; stop it with `trowser server stop`",
            older.runtime_dir().display()
        );
    }
    Ok(())
}

async fn run_server_stop(paths: &ConfigPaths, json: bool) -> Result<()> {
    let outcome = match older_daemon(paths).await {
        Some(older) => {
            let outcome = request_shutdown_or_terminate(&older).await?;
            if paths.server_socket_path().exists() {
                request_shutdown_or_terminate(paths).await?;
            }
            outcome
        }
        None => request_shutdown_or_terminate(paths).await?,
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "server": match outcome {
                    StopOutcome::Stopped => "stopped",
                    StopOutcome::NotRunning => "not_running",
                }
            })
        );
    } else {
        match outcome {
            StopOutcome::Stopped => println!("trowser daemon stopped"),
            StopOutcome::NotRunning => {
                println!(
                    "trowser daemon is not running in {}",
                    paths.runtime_dir().display()
                );
                eprintln!(
                    "note: to stop one in another runtime directory, name it with \
                     TROWSER_RUNTIME_DIR or --runtime"
                );
            }
        }
    }
    Ok(())
}

async fn request_shutdown_or_terminate(paths: &ConfigPaths) -> Result<StopOutcome> {
    let client = TrowserClient::new(paths.clone());
    // (Read now: the daemon removes the file before its process ends.)
    let pid = read_pid_file(paths)?;
    match client.send(&Request::Shutdown).await {
        Ok(Response::Ok) => {
            if let Some(pid) = pid {
                // Stopped means gone, not only out of reach: its profile and its Chromium
                // would be in the way of the next daemon.
                if !wait_for_pid_exit(pid, STOP_TIMEOUT).await && is_its_daemon(paths, pid)? {
                    terminate_pid(pid).await?;
                }
                remove_stale_runtime_files(paths)?;
                Ok(StopOutcome::Stopped)
            } else if wait_for_daemon_shutdown(paths, Duration::from_secs(2)).await {
                remove_stale_runtime_files(paths)?;
                Ok(StopOutcome::Stopped)
            } else {
                terminate_daemon(paths).await
            }
        }
        Ok(response) => anyhow::bail!("unexpected shutdown response: {response:?}"),
        Err(error) if should_recover_daemon(&error) => terminate_daemon(paths).await,
        Err(error) => Err(error.into()),
    }
}

async fn wait_for_daemon_shutdown(paths: &ConfigPaths, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !paths.server_socket_path().exists() {
            return true;
        }

        let client = TrowserClient::new(paths.clone());
        if let Err(error) = client.send(&Request::Status).await
            && should_recover_daemon(&error)
        {
            return true;
        }

        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Ends the daemon of the runtime directory in `paths` that did not stop when asked. Never
/// another one: without proof of which process it is, none is touched.
async fn terminate_daemon(paths: &ConfigPaths) -> Result<StopOutcome> {
    let outcome = if let Some(pid) = daemon_pid(paths).await? {
        terminate_pid(pid).await?;
        StopOutcome::Stopped
    } else {
        StopOutcome::NotRunning
    };
    remove_stale_runtime_files(paths)?;
    Ok(outcome)
}

/// The process of the daemon in `paths`: the one that listens at its socket, else the one its
/// pid file names.
async fn daemon_pid(paths: &ConfigPaths) -> Result<Option<u32>> {
    let written = read_pid_file(paths)?;
    let Some(listener) = TrowserClient::new(paths.clone()).listener().await else {
        return match written {
            Some(pid) if is_its_daemon(paths, pid)? => Ok(Some(pid)),
            _ => Ok(None),
        };
    };
    let socket = paths.server_socket_path();
    #[cfg(unix)]
    if listener.user != trowser_private_files::user_id() {
        anyhow::bail!(
            "the daemon at {} does not stop and belongs to user {}, who has to end it",
            socket.display(),
            listener.user
        );
    }
    match listener.pid {
        Some(pid) => Ok(Some(pid)),
        None => anyhow::bail!(
            "the daemon at {} does not stop, and the system does not tell which process it is; \
             find it (`lsof {0}`) and end it yourself",
            socket.display()
        ),
    }
}

/// How much later than its pid file a daemon may seem to have started: the times come from
/// different clocks.
const START_TOLERANCE: Duration = Duration::from_secs(60);

/// Whether process `pid`, which the pid file in `paths` names, is the daemon that wrote it. A
/// daemon that was killed leaves the file, and its number goes to another process in time.
fn is_its_daemon(paths: &ConfigPaths, pid: u32) -> Result<bool> {
    if !process_exists(pid) {
        return Ok(false);
    }
    let Ok(written) = std::fs::metadata(paths.daemon_pid_path()).and_then(|file| file.modified())
    else {
        return Ok(false);
    };
    let output = ProcessCommand::new("ps")
        .args(["-ww", "-o", "uid=,etime=,command=", "-p", &pid.to_string()])
        .output()?;
    let line = String::from_utf8_lossy(&output.stdout);
    let Some(process) = parse_process(&line) else {
        if !process_exists(pid) {
            return Ok(false);
        }
        anyhow::bail!(
            "cannot tell whether process {pid} is the daemon of {}; if it is, end it yourself \
             (`kill {pid}`)",
            paths.runtime_dir().display()
        );
    };
    #[cfg(unix)]
    if process.user != trowser_private_files::user_id() {
        return Ok(false);
    }
    let started = std::time::SystemTime::now() - process.age;
    Ok(is_daemon_command(process.command) && started <= written + START_TOLERANCE)
}

/// A line of `ps -o uid=,etime=,command=`.
#[derive(Debug, PartialEq, Eq)]
struct Process<'a> {
    user: u32,
    age: Duration,
    command: &'a str,
}

fn parse_process(line: &str) -> Option<Process<'_>> {
    let (user, rest) = line.trim().split_once(char::is_whitespace)?;
    let (age, command) = rest.trim_start().split_once(char::is_whitespace)?;
    // [[days-]hours:]minutes:seconds
    let (days, time) = age.split_once('-').unwrap_or(("0", age));
    let mut seconds = 0;
    for part in time.split(':') {
        seconds = seconds * 60 + part.parse::<u64>().ok()?;
    }
    Some(Process {
        user: user.parse().ok()?,
        age: Duration::from_secs(days.parse::<u64>().ok()? * 86400 + seconds),
        command: command.trim(),
    })
}

/// (Whatever the program is called: it may be a renamed copy.)
fn is_daemon_command(command: &str) -> bool {
    command.contains(" server start") && command.contains(" --foreground")
}

fn read_pid_file(paths: &ConfigPaths) -> Result<Option<u32>> {
    let pid_file = paths.daemon_pid_path();
    if !pid_file.exists() {
        return Ok(None);
    }

    let contents = std::fs::read_to_string(&pid_file)?;
    if let Some(pid) = parse_pid(contents.trim()) {
        Ok(Some(pid))
    } else {
        std::fs::remove_file(pid_file)?;
        Ok(None)
    }
}

fn parse_pid(value: &str) -> Option<u32> {
    let pid = value.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

async fn terminate_pid(pid: u32) -> Result<()> {
    send_signal(pid, "TERM")?;
    // (The daemon saves its state and closes its Chromium first.)
    if wait_for_pid_exit(pid, STOP_TIMEOUT).await {
        return Ok(());
    }

    send_signal(pid, "KILL")?;
    if wait_for_pid_exit(pid, Duration::from_secs(2)).await {
        return Ok(());
    }

    anyhow::bail!("failed to stop trowser daemon process {pid}")
}

fn send_signal(pid: u32, signal: &str) -> Result<()> {
    let status = ProcessCommand::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() || !process_exists(pid) {
        return Ok(());
    }
    anyhow::bail!("failed to send SIG{signal} to trowser daemon process {pid}")
}

async fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !process_exists(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether process `pid` runs. One that ended but whose parent has not asked for its status
/// yet (an interactive trowser that started the daemon) does not.
fn process_exists(pid: u32) -> bool {
    let pid = pid.to_string();
    let known = ProcessCommand::new("kill")
        .args(["-0", &pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    known
        && !ProcessCommand::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| output.stdout.trim_ascii_start().starts_with(b"Z"))
}

async fn run_status(paths: &ConfigPaths, json: bool) -> Result<u8> {
    let client = TrowserClient::new(paths.clone());
    let older = older_daemon(paths).await;
    if let Some(older) = &older {
        eprintln!(
            "note: a daemon of an older trowser runs in {}; `trowser server stop` stops it",
            older.runtime_dir().display()
        );
    }
    let response = match (client.send(&Request::Status).await, older) {
        (Err(ClientError::Connect { .. }), Some(older)) => {
            TrowserClient::new(older).send(&Request::Status).await?
        }
        (response, _) => response?,
    };
    let Response::Status(status) = response else {
        anyhow::bail!("unexpected status response: {response:?}");
    };
    print_status(&status, json)?;
    Ok(0)
}

async fn run_tabs(paths: &ConfigPaths, json: bool) -> Result<u8> {
    let client = TrowserClient::new(paths.clone());
    let response = client.send(&Request::ListTabs).await?;
    let Response::Tabs(snapshot) = response else {
        anyhow::bail!("unexpected tabs response: {response:?}");
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
    } else if snapshot.tabs.is_empty() {
        println!("no tabs");
    } else {
        for tab in &snapshot.tabs {
            let marker = if tab.active { "*" } else { " " };
            let lifecycle = if tab.sleeping { " sleeping" } else { "" };
            println!(
                "{marker} {}{lifecycle} {} {}",
                tab.id.as_str(),
                tab.title,
                tab.url
            );
        }
    }

    Ok(0)
}

fn print_status(status: &ServerStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(status)?);
    } else {
        println!("trowser {} ({})", status.version, status.runtime_name);
    }
    Ok(())
}

fn run_paths(paths: &ConfigPaths, json: bool) -> u8 {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "config_dir": paths.config_dir(),
                "config_file": paths.config_file(),
                "runtime_dir": paths.runtime_dir(),
                "data_dir": paths.data_dir(),
                "state_dir": paths.state_dir(),
                "log_dir": paths.log_dir(),
                "server_socket": paths.server_socket_path(),
                "daemon_pid": paths.daemon_pid_path(),
            })
        );
    } else {
        println!("config: {}", paths.config_file().display());
        println!("runtime: {}", paths.runtime_dir().display());
        println!("data: {}", paths.data_dir().display());
        println!("state: {}", paths.state_dir().display());
        println!("logs: {}", paths.log_dir().display());
        println!("socket: {}", paths.server_socket_path().display());
        println!("pid: {}", paths.daemon_pid_path().display());
    }
    0
}

fn run_doctor(config: &TrowserConfig, json: bool) -> u8 {
    let image_caps = bmux_image::host_caps::detect_from_env();
    let image_protocols = format!("{image_caps:?}");
    let browser = discover_browser_binary(config.browser.binary.as_ref());
    let script_engine = native_script_engine();
    if json {
        println!(
            "{}",
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "build_flavour": trowser_cli_schema::build_flavour().unwrap_or("plain"),
                "browser_backend": config.browser.backend.as_str(),
                "native_engine": cfg!(feature = "native"),
                "native_scripts": script_engine.is_some(),
                "native_script_engine": script_engine,
                "semantic_first": config.render.semantic_first,
                "terminal_images": image_protocols,
                "chromium_binary": browser.binary.as_ref(),
            })
        );
    } else {
        println!(
            "build: trowser {}, {} build",
            env!("CARGO_PKG_VERSION"),
            trowser_cli_schema::build_flavour().unwrap_or("plain")
        );
        println!("backend: {}", config.browser.backend);
        match (cfg!(feature = "native"), script_engine) {
            (true, Some(engine)) => {
                println!("native engine: built in, with page scripts on {engine}");
            }
            (true, None) => println!("native engine: built in, without page scripts"),
            (false, _) => println!("native engine: not in this build (auto uses Chromium)"),
        }
        println!("semantic first: {}", config.render.semantic_first);
        println!("terminal images: {image_protocols}");
        match &browser.binary {
            Some(path) => println!("chromium binary: {}", path.display()),
            None => println!("chromium binary: not found"),
        }
    }
    0
}

/// The engine native tabs run page scripts on in this build: `bmux_js` with
/// `native-scripts` (even when `native-scripts-quickjs` is on too), `quickjs`
/// with `native-scripts-quickjs` alone, `None` without page scripts.
const fn native_script_engine() -> Option<&'static str> {
    if cfg!(feature = "native-scripts") {
        Some("bmux_js")
    } else if cfg!(feature = "native-scripts-quickjs") {
        Some("quickjs")
    } else {
        None
    }
}

/// `trowser diff`: load pages through Chromium and the native backend and
/// report how far the native engine is from Chromium. Exits 1 when a page
/// could not be compared.
#[cfg(feature = "differential")]
async fn run_diff(
    config: &TrowserConfig,
    args: &trowser_cli_schema::DiffArgs,
    json: bool,
) -> Result<u8> {
    use trowser_differential::{CompareOptions, RunConfig};

    let request = trowser_differential::InspectRequest {
        viewport_width_px: args.viewport.0,
        viewport_height_px: args.viewport.1,
        settle_ms: args.settle_ms,
        ..trowser_differential::InspectRequest::default()
    };
    let run_config = RunConfig {
        chromium: args
            .chromium
            .clone()
            .or_else(|| config.browser.binary.clone()),
        request,
        options: CompareOptions {
            geometry_tolerance_px: args.geometry_tolerance,
            max_mismatches: args.max_mismatches,
            ..CompareOptions::default()
        },
        native_scripts: !args.no_native_scripts,
    };
    let report = trowser_differential::run(&run_config, &args.targets).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.to_text());
    }
    Ok(u8::from(!report.failures.is_empty()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Process, is_daemon_command, parse_pid, parse_process};

    #[test]
    fn parses_valid_positive_pid() {
        assert_eq!(parse_pid("1234"), Some(1234));
        assert_eq!(parse_pid("0"), None);
        assert_eq!(parse_pid("not-a-pid"), None);
    }

    #[test]
    fn processes_are_parsed_with_their_age() {
        let command = "/tmp/a b/trowser server start --foreground";
        for (age, seconds) in [("00:07", 7), ("02:01:00", 7260), ("3-00:00:01", 259_201)] {
            assert_eq!(
                parse_process(&format!(" 1000   {age} {command}\n")),
                Some(Process {
                    user: 1000,
                    age: Duration::from_secs(seconds),
                    command,
                })
            );
        }
        for line in ["", "1000 00:07", "me 00:07 trowser", "1000 now trowser"] {
            assert_eq!(parse_process(line), None, "{line}");
        }
    }

    #[test]
    fn only_a_foreground_server_is_a_daemon() {
        assert!(is_daemon_command("/x/renamed server start --foreground"));
        assert!(!is_daemon_command("/x/trowser server stop"));
        assert!(!is_daemon_command("/x/trowser open server start"));
    }
}
