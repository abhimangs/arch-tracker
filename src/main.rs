mod agentwatch;
mod alerts;
mod config;
mod daemon;
mod demo;
mod desktop;
mod doctor;
mod export;
mod focus;
mod ipc;
mod model;
mod native_host;
mod overlay;
mod report;
mod setup;
mod sources;
mod store;
mod today;
mod tray;
mod util;
mod web;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

/// Local screen-time and activity tracker for KDE Plasma, GNOME, Hyprland, Sway and niri (Wayland).
#[derive(Parser)]
#[command(name = "arch-tracker", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the tracker (normally started by systemd: arch-tracker.service).
    Daemon {
        /// Started by the session's autostart entry: does nothing on a systemd system, where the
        /// user unit starts the tracker (some desktops run autostart entries themselves).
        #[arg(long)]
        autostart: bool,
    },
    /// Show what is being tracked right now and which sources work.
    Status {
        /// Print raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Today's screen time, categories, apps and sites, projects and agents, in the terminal.
    Today {
        /// Another day: YYYY-MM-DD or "yesterday".
        #[arg(long)]
        date: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Pause tracking, e.g. "pause 1h", "pause 30m"; no duration = until "resume".
    Pause { duration: Option<String> },
    /// Resume tracking after a pause.
    Resume,
    /// Unpack the Brave extension and register the native-messaging host.
    Setup,
    /// Check every data source and explain how to fix problems (exits 1 if anything needs fixing).
    Doctor,
    /// Open the dashboard in your browser, signed in (e.g. "open settings").
    Open {
        /// Page: today, apps, agents, claude, trends or settings.
        page: Option<String>,
    },
    /// Write a new database of made-up activity (for screenshots and trying the dashboard).
    #[command(hide = true)]
    Demo {
        /// The new database file to create.
        #[arg(long)]
        db: std::path::PathBuf,
        /// How many days, ending today.
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
    /// Unpacks a Codex pet's sheet into the cache folder (the daemon runs this).
    #[command(hide = true)]
    UnpackPet { name: String, height: u32 },
    /// Read-only dashboard for a database, without tracking (e.g. a copied tracker.db).
    Serve {
        /// Database to show (default: your own tracker.db).
        #[arg(long)]
        db: Option<std::path::PathBuf>,
        /// Port on 127.0.0.1 (default: dashboard port + 1).
        #[arg(long)]
        port: Option<u16>,
    },
    /// The Claude overlay: show (after hiding it with its ×), hide, reset its place, or status.
    Overlay {
        #[arg(value_enum, default_value_t = OverlayAction::Status)]
        action: OverlayAction,
    },
    /// Export raw recorded intervals, e.g. "export --from 2026-11-01 --to 2026-11-22 --format csv".
    Export {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value = "csv")]
        format: String,
    },
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum OverlayAction {
    Show,
    Hide,
    /// Back to the top-right corner.
    Reset,
    Status,
    /// Run the overlay alone in the foreground (for development).
    #[value(hide = true)]
    Run,
}

fn main() {
    // Earlier development builds had Claude Code run "arch-tracker hook"; a leftover entry
    // must never fail Claude: read what it sends and finish at once.
    if std::env::args_os().nth(1).is_some_and(|a| a == "hook") {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        return;
    }
    if let Err(e) = real_main() {
        eprintln!("arch-tracker: {e:#}");
        if e.downcast_ref::<daemon::AlreadyRunning>().is_some() {
            std::process::exit(daemon::ALREADY_RUNNING_EXIT);
        }
        std::process::exit(1);
    }
}

/// systemd is the init system (it starts the tracker through the user unit).
fn systemd_runs_it() -> bool {
    std::path::Path::new("/run/systemd/system").is_dir()
}

fn init_logging(daemon: bool) {
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("arch_tracker=info,warn"));
    let journald = daemon && stderr_is_journal();
    if journald && let Ok(layer) = tracing_journald::layer() {
        tracing_subscriber::registry()
            .with(filter)
            .with(layer)
            .init();
        return;
    }
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();
}

/// systemd sets JOURNAL_STREAM=dev:ino for the stream it connected; only trust it if stderr is
/// still that stream (a terminal launched from a systemd scope inherits the variable).
fn stderr_is_journal() -> bool {
    let Some(v) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let v = v.to_string_lossy();
    let Some((dev, ino)) = v.split_once(':') else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(2, &mut st) } != 0 {
        return false;
    }
    dev.parse::<u64>().ok() == Some(st.st_dev) && ino.parse::<u64>().ok() == Some(st.st_ino)
}

fn real_main() -> Result<()> {
    // Browsers start native hosts as "<path> chrome-extension://<id>/" (Chromium family) or
    // "<path> <manifest path> <add-on id>" (Firefox family).
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if let Some(origin) = native_host::origin_from_args(&args) {
        return native_host::run(&origin);
    }
    let cli = Cli::parse();
    if !matches!(cli.cmd, Cmd::Daemon { .. }) {
        // A command whose output goes into `| head` ends quietly when the reader stops, like
        // other command-line tools (Rust ignores SIGPIPE, so the print would panic instead). The
        // daemon keeps ignoring it: a closed socket must not end it.
        // SAFETY: setting a signal's disposition to the default.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match cli.cmd {
        Cmd::Daemon { autostart } => {
            if autostart && systemd_runs_it() {
                return Ok(());
            }
            init_logging(true);
            daemon::run()
        }
        Cmd::Status { json } => {
            let v = block_on(ipc::call(&ipc::Request::Status))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print_status(&v);
            }
            Ok(())
        }
        Cmd::Pause { duration } => {
            let until_ms = match duration.as_deref() {
                None => None,
                Some(d) => match util::parse_duration(d) {
                    // A pause of nothing would end before it began.
                    Some(ms) if ms > 0 => Some(util::now_ms().saturating_add(ms)),
                    Some(_) => bail!("a pause needs a length above zero (try 30m, 1h, 1h30m)"),
                    None => bail!("can't read duration {d:?} (try 30m, 1h, 1h30m)"),
                },
            };
            block_on(ipc::call(&ipc::Request::Pause { until_ms }))?;
            match duration {
                Some(d) => println!("Paused for {d}."),
                None => println!("Paused until you run: arch-tracker resume"),
            }
            Ok(())
        }
        Cmd::Today { date, json } => today::run(date, json),
        Cmd::Setup => setup::run(),
        Cmd::UnpackPet { name, height } => overlay::pets::unpack(&name, height),
        Cmd::Demo { db, days } => demo::run(&db, days.clamp(1, 60)),
        Cmd::Open { page } => {
            let route = page.unwrap_or_else(|| "today".into());
            let v = block_on(ipc::call(
                &serde_json::json!({"cmd": "login_url", "route": route}),
            ))?;
            let Some(url) = v["url"].as_str() else {
                bail!(
                    "{}",
                    v["error"].as_str().unwrap_or("the daemon gave no URL")
                );
            };
            println!("Opening the dashboard…");
            web::auth::open_in_browser(url)
        }
        Cmd::Doctor => block_on(doctor::run()).map(|clear| {
            if !clear {
                std::process::exit(1);
            }
        }),
        Cmd::Serve { db, port } => {
            init_logging(false);
            block_on(serve(db.unwrap_or_else(util::db_path), port))
        }
        Cmd::Export { from, to, format } => {
            let to = to.unwrap_or_else(|| from.clone());
            let format = export::Format::parse(&format)?;
            let range = export::bounds(&from, &to)?;
            let conn = store::open_readonly(&util::db_path())?;
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            match export::write(&conn, range, format, &mut out) {
                // Piped into head or similar: stopping early is fine.
                Err(e) if is_broken_pipe(&e) => Ok(()),
                r => r,
            }
        }
        Cmd::Resume => {
            block_on(ipc::call(&ipc::Request::Resume))?;
            println!("Tracking resumed.");
            Ok(())
        }
        Cmd::Overlay {
            action: OverlayAction::Run,
        } => {
            init_logging(false);
            overlay_run()
        }
        Cmd::Overlay { action } => {
            let action = match action {
                OverlayAction::Show => "show",
                OverlayAction::Hide => "hide",
                OverlayAction::Reset => "reset",
                _ => "status",
            };
            let v = block_on(ipc::call(&ipc::Request::Overlay {
                action: action.into(),
                size: None,
            }))?;
            if let Some(e) = v["error"].as_str() {
                bail!("{e}");
            }
            print_overlay(&v);
            Ok(())
        }
    }
}

fn print_overlay(v: &serde_json::Value) {
    let o = &v["overlay"];
    let state = if !o["enabled"].as_bool().unwrap_or(false) {
        "switched off in Settings".to_string()
    } else if o["hidden"].as_bool().unwrap_or(false) {
        "hidden (show it with: arch-tracker overlay show, or from the tray menu)".to_string()
    } else if let Some(e) = o["error"].as_str() {
        format!("can't show: {e}")
    } else if o["shown"].as_bool().unwrap_or(false) {
        "on screen".to_string()
    } else {
        "waiting for a Claude session".to_string()
    };
    println!("Overlay  {state}");
    let sessions = v["sessions"].as_array().cloned().unwrap_or_default();
    let live = sessions.iter().filter(|s| s["live"] == true).count();
    let agents: u64 = sessions.iter().filter_map(|s| s["agents"].as_u64()).sum();
    println!(
        "Sessions {} open ({live} with their status from Claude Code){}",
        sessions.len(),
        match agents {
            0 => String::new(),
            1 => ", 1 subagent at work".into(),
            n => format!(", {n} subagents at work"),
        }
    );
    let dirs: Vec<&str> = o["watching"]
        .as_array()
        .map(|a| a.iter().filter_map(|d| d.as_str()).collect())
        .unwrap_or_default();
    if dirs.is_empty() {
        println!(
            "Status   no Claude Code session folder yet (~/.claude/sessions appears once Claude Code runs)"
        );
    } else if let Some(at) = o["last_update_ms"].as_i64().filter(|t| *t > 0) {
        println!(
            "Status   from {}; the last change at {} reached the overlay {} ms after Claude Code wrote it",
            dirs.join(", "),
            clock(at),
            o["delay_ms"].as_i64().unwrap_or(0)
        );
    } else {
        println!("Status   watching {}", dirs.join(", "));
    }
}

/// The overlay alone, in the foreground: Claude Code's status in, Clawd on screen, its messages
/// printed.
fn overlay_run() -> Result<()> {
    let cfg = config::Config::load().unwrap_or_default();
    let mut settings = overlay::Settings::from_config(&cfg.overlay);
    settings.enabled = true;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _handle = overlay::spawn(settings, tx);
    println!("Overlay running (Ctrl+C to stop).");
    while let Some(msg) = rx.blocking_recv() {
        match msg {
            overlay::Out::Sessions(s) => {
                let line: Vec<String> = s
                    .iter()
                    .map(|x| {
                        format!(
                            "{} {:?}{}{}",
                            x.pid,
                            x.state,
                            x.need.map(|n| format!(" ({n:?})")).unwrap_or_default(),
                            match x.agents {
                                0 => String::new(),
                                1 => " +1 agent".into(),
                                n => format!(" +{n} agents"),
                            }
                        )
                    })
                    .collect();
                println!("sessions: [{}]", line.join(", "));
            }
            overlay::Out::Status(st) => println!("status: {}", serde_json::to_string(&st)?),
            overlay::Out::Jump(pid) => println!("jump to {pid}"),
            overlay::Out::OpenDesktop(s) => println!("open in the Claude app: {s}"),
            overlay::Out::OpenCodex(t) => println!("open in the ChatGPT app: {t}"),
            overlay::Out::OpenBackground { id, .. } => println!("open in a terminal: {id}"),
            overlay::Out::Size(px) => println!("size {px}"),
            overlay::Out::OpenSettings => println!("open settings"),
        }
    }
    Ok(())
}

async fn serve(db: std::path::PathBuf, port: Option<u16>) -> Result<()> {
    if !db.exists() {
        bail!("no database at {}", db.display());
    }
    let cfg = config::Config::load().unwrap_or_default();
    // Next to the live dashboard's port, never on it.
    let port = port.unwrap_or(match cfg.dashboard.port {
        u16::MAX => u16::MAX - 1,
        p => p + 1,
    });
    let status =
        serde_json::json!({"viewer": true, "version": env!("CARGO_PKG_VERSION"), "db": db});
    let shared = std::sync::Arc::new(std::sync::Mutex::new(daemon::Shared {
        status,
        config: cfg,
        ..Default::default()
    }));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let web = web::Web::new(shared, tx, db.clone(), true)?;
    web.listen(port).await?;
    println!(
        "Read-only dashboard for {} (Ctrl+C to stop). Sign in once with:\n  {}",
        db.display(),
        web.login_url("today")?
    );
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(f)
}

/// The readable form of "arch-tracker status" (--json prints everything).
fn print_status(v: &serde_json::Value) {
    let flag = |p: &str| v.pointer(p).and_then(|x| x.as_bool()).unwrap_or(false);
    let num = |p: &str| v.pointer(p).and_then(|x| x.as_i64());
    let watching = v
        .get("media_visible")
        .and_then(|m| m.as_array())
        .is_some_and(|m| !m.is_empty());
    let state = if flag("/paused") {
        match num("/paused_until_ms") {
            Some(ms) => format!("Paused until {}", clock(ms)),
            None => "Paused until you resume".into(),
        }
    } else if flag("/locked") {
        "Locked".into()
    } else if flag("/suspended") {
        "Suspended".into()
    } else if flag("/idle/input_idle") && watching {
        "Watching".into()
    } else if flag("/mic") {
        "In a call".into()
    } else if flag("/idle/input_idle") {
        "No input".into()
    } else {
        "Active".into()
    };
    println!("State    {state}");
    println!("Focus    {}", describe_focus(v.get("focus")));
    if let Some(today) = today_line() {
        println!("Today    {today}");
    }
    println!("Sources");
    let src = |p: &str| v.pointer(&format!("/sources/{p}"));
    let desktop = src("kwin/desktop")
        .and_then(|d| d.as_str())
        .unwrap_or("KDE Plasma");
    let windows = if src("kwin/supported").and_then(|s| s.as_bool()) == Some(false) {
        format!("can't be read on {desktop} (see arch-tracker doctor)")
    } else if flag("/sources/kwin/ok") {
        let n = num("/sources/kwin/windows").unwrap_or(0);
        format!("ok, {n} from {desktop}")
    } else if flag("/sources/kwin/waiting") {
        format!("none reported by {desktop} yet (see arch-tracker doctor if this stays)")
    } else if desktop == "KDE Plasma" {
        "not reporting windows (the tracker reloads its KWin script; see arch-tracker doctor)"
            .into()
    } else {
        format!("{desktop} is not reporting windows (see arch-tracker doctor)")
    };
    println!("  windows    {windows}");
    let idle = if flag("/sources/idle/ok") {
        let v = num("/sources/idle/protocol_version").unwrap_or(0);
        format!("ok, ext-idle-notify v{v}")
    } else {
        let e = src("idle/error").and_then(|e| e.as_str()).unwrap_or("");
        let e = if e.is_empty() { "not available" } else { e };
        format!("error: {e} (idle time is counted)")
    };
    println!("  idle       {idle}");
    let logind = if flag("/sources/logind/ok") {
        "ok"
    } else {
        "not connected (lock and suspend are not seen)"
    };
    println!("  logind     {logind}");
    let ext: Vec<&serde_json::Value> = src("browser_extension")
        .and_then(|e| e.as_array())
        .map(|a| {
            a.iter()
                .filter(|c| c["alive"].as_bool() == Some(true))
                .collect()
        })
        .unwrap_or_default();
    let browser = if !ext.is_empty() {
        let sum = |k: &str| ext.iter().filter_map(|c| c[k].as_i64()).sum::<i64>();
        format!(
            "extension connected, {} windows, {} tabs",
            sum("windows"),
            sum("tabs")
        )
    } else if let Some(tabs) = src("plasma_browser_integration").and_then(|p| p["tabs"].as_i64()) {
        format!("extension not connected; Plasma Browser Integration fallback, {tabs} tabs")
    } else {
        "extension not connected".into()
    };
    println!("  browser    {browser}");
    let version = v.get("version").and_then(|x| x.as_str()).unwrap_or("?");
    match num("/started_ms") {
        Some(ms) => println!("arch-tracker {version}, running since {}", clock(ms)),
        None => println!("arch-tracker {version}"),
    }
}

/// "Brave, github.com" / "kitty, nvim in ~/p/x" / "Editor, notes.md", at most 72 characters.
fn describe_focus(f: Option<&serde_json::Value>) -> String {
    let Some(f) = f.filter(|f| f.is_object()) else {
        return "nothing focused".into();
    };
    let s = |k: &str| f[k].as_str().unwrap_or("").to_string();
    let mut bits = vec![s("app_name")];
    let private = f["private"].as_bool().unwrap_or(false);
    if private {
        bits.push("private window".into());
    } else if !s("host").is_empty() {
        bits.push(s("host"));
    }
    if !s("program").is_empty() {
        bits.push(if s("project").is_empty() {
            s("program")
        } else {
            format!("{} in {}", s("program"), s("project"))
        });
    } else if s("host").is_empty() && !private && !s("title").is_empty() {
        bits.push(s("title"));
    }
    let text = bits
        .into_iter()
        .filter(|b| !b.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    truncate(&text, 72)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Today's totals, read from the database (what the dashboard shows).
fn today_line() -> Option<String> {
    let cfg = config::Config::load().unwrap_or_default();
    let conn = store::open_readonly(&util::db_path()).ok()?;
    let r = report::build_day(&conn, &cfg, &util::local_date(util::now_ms())).ok()?;
    let t = &r.totals;
    Some(format!(
        "{} on screen ({} active, {} watching, {} in calls)",
        hm(t.screen),
        hm(t.times.active),
        hm(t.times.passive),
        hm(t.times.call)
    ))
}

fn hm(secs: i64) -> String {
    let (h, m) = (secs / 3600, secs / 60 % 60);
    match (h, m) {
        (0, 0) => format!("{secs}s"),
        (0, _) => format!("{m}m"),
        _ => format!("{h}h {m:02}m"),
    }
}

/// Local "HH:MM", with the date when it isn't today.
fn clock(ms: i64) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms) else {
        return "?".into();
    };
    let z = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    if util::local_date(ms) == util::local_date(util::now_ms()) {
        z.strftime("%H:%M").to_string()
    } else {
        z.strftime("%Y-%m-%d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_is_described_without_private_details() {
        let f = serde_json::json!({"app_name": "Browser", "host": "example.org", "title": "A page",
            "private": false, "program": "", "project": ""});
        assert_eq!(describe_focus(Some(&f)), "Browser, example.org");
        let f = serde_json::json!({"app_name": "Browser", "host": "", "title": "",
            "private": true, "program": "", "project": ""});
        assert_eq!(describe_focus(Some(&f)), "Browser, private window");
        let f = serde_json::json!({"app_name": "Terminal", "host": "", "title": "x",
            "private": false, "program": "nvim", "project": "~/p/demo"});
        assert_eq!(describe_focus(Some(&f)), "Terminal, nvim in ~/p/demo");
        let long = "t".repeat(200);
        let f = serde_json::json!({"app_name": "Editor", "title": long});
        assert_eq!(describe_focus(Some(&f)).chars().count(), 72);
        assert_eq!(
            describe_focus(Some(&serde_json::Value::Null)),
            "nothing focused"
        );
        assert_eq!(hm(42), "42s");
        assert_eq!(hm(3 * 60), "3m");
        assert_eq!(hm(3600 + 5 * 60), "1h 05m");
    }
}
