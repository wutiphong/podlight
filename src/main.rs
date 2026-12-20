mod app;
mod autoscale;
mod bench;
mod clipboard;
mod config;
mod containers;
mod cost;
mod data;
mod deprecations;
mod describe;
mod doctor;
mod drain;
mod events;
mod explain;
mod gitops;
mod helm;
mod history;
mod k8s;
mod kubeconfig;
mod login;
mod logjson;
mod manifests;
mod mcp;
mod metrics;
mod netpol;
mod notify;
mod prom;
mod pulses;
mod rbac;
mod relations;
mod revdiff;
mod rightsize;
mod theme;
mod timeline;
mod traffic;
mod ui;
mod update;
mod vulns;
mod watch;
mod web;
mod why;
mod workloads;
mod x509;
mod xray;
mod yamlsafe;

use std::{io::stdout, time::Duration};

use anyhow::{Result, bail};
use crossterm::{
    cursor::Hide,
    event::{DisableMouseCapture, Event, EventStream, KeyEventKind},
    execute,
    style::Print,
    terminal::{Clear, ClearType, EnterAlternateScreen, enable_raw_mode},
};
use futures::StreamExt;
use ratatui::{DefaultTerminal, Terminal, prelude::CrosstermBackend};
use tokio::sync::mpsc;

use app::{App, Level, Msg};

const USAGE: &str = "\
podlight - a terminal UI for Kubernetes

USAGE:
    podlight [OPTIONS]          open the terminal UI
    podlight doctor [OPTIONS]   scan for problems, print a report, and exit
    podlight cost [OPTIONS]     print a monthly cost estimate, and exit
    podlight web [OPTIONS]      serve the web UI on 127.0.0.1 (no terminal UI)
    podlight mcp [OPTIONS]      serve MCP tools for AI agents on 127.0.0.1 (no terminal UI)
    podlight mcp --stdio        serve MCP on stdin/stdout, for clients that start it

OPTIONS:
    --context <name>       kubeconfig context to use
    -n, --namespace <ns>   namespace to start in (doctor: namespace to scan)
    -A, --all-namespaces   use all namespaces
    --config <path>        config file (default ~/.config/podlight/config.yaml,
                           or PODLIGHT_CONFIG)
    --readonly             browse only: no edits, deletes, scaling, restarts, shells
                           (also PODLIGHT_READONLY=1)
    -c, --command <cmd>    the first view, as a : command (pods, xray, helm...);
                           overrides the config's start
    -o, --output <fmt>     doctor/cost output: text (default) or json
    --by-namespace         cost: group by namespace instead of workload
    --sample <duration>    cost: average usage over this long (e.g. 30s, 5m),
                           polling metrics-server every 5s, 10s at least
                           (default or 0: one sample)
    --weight <w>           doctor score: kinds (every kind counts the same, default)
                           or objects (every object counts the same)
    --cpu-price <n>        cost per vCPU-hour (default 0.031611, or PODLIGHT_CPU_PRICE)
    --mem-price <n>        cost per GiB-hour (default 0.004237, or PODLIGHT_MEM_PRICE)
    --currency <s>         currency symbol (default $, or PODLIGHT_CURRENCY)
    --web                  also serve the web UI while the terminal UI runs
    --port <n>             web UI port on 127.0.0.1 (default 7777, or any free one)
    --no-open              web UI: print its URL instead of opening a browser
    --mcp                  also serve MCP tools while the terminal UI runs
    --mcp-port <n>         MCP port on 127.0.0.1 (default 7787; podlight mcp: --port too)
    --stdio                podlight mcp: use stdin/stdout instead of HTTP
    --list                 podlight mcp: list the tools (names for mcp.tools in the config)
    -h, --help             show this help
    -V, --version          print the version

doctor exits with status 1 when it finds errors, and 2 when it could not list
anything (no access, or the API server is unreachable), so it can gate CI.

The web UI listens on 127.0.0.1 only and needs the token in the URL it prints.
In the terminal UI, :web starts it and :web stop stops it.

The MCP server gives AI agents (Claude Code, IDEs) podlight's features as
tools. Over HTTP it listens on 127.0.0.1 and needs the bearer token it prints
(kept in the state directory, or PODLIGHT_MCP_TOKEN). --readonly hides every
tool that changes the cluster. In the terminal UI, :mcp starts it and shows
each call, :mcp ro starts it read-only, and :mcp stop stops it.
";

struct Args {
    context: Option<String>,
    namespace: Option<String>,
    all: bool,
    /// `-c`: the first view, as a `:` command; wins over the config's `start`.
    command: Option<String>,
    doctor: bool,
    cost: bool,
    by_namespace: bool,
    weight: Option<doctor::Weighting>,
    sample: Option<Duration>,
    readonly: bool,
    config: Option<std::path::PathBuf>,
    json: bool,
    prices: cost::Prices,
    /// `podlight web`: serve the web UI without the TUI.
    web: bool,
    /// `--web`: serve the web UI alongside the TUI.
    with_web: bool,
    port: Option<u16>,
    no_open: bool,
    /// `podlight mcp`: serve MCP without the TUI.
    mcp: bool,
    /// `--mcp`: serve MCP alongside the TUI.
    with_mcp: bool,
    mcp_port: Option<u16>,
    stdio: bool,
    /// `podlight mcp --list`: print the tools.
    list: bool,
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        weight: None,
        sample: None,
        context: None,
        namespace: None,
        all: false,
        command: None,
        doctor: false,
        cost: false,
        by_namespace: false,
        readonly: std::env::var("PODLIGHT_READONLY").is_ok_and(|v| !v.is_empty() && v != "0" && v != "false"),
        config: None,
        json: false,
        prices: cost::Prices::from_env(),
        web: false,
        with_web: false,
        port: None,
        no_open: false,
        mcp: false,
        with_mcp: false,
        mcp_port: None,
        stdio: false,
        list: false,
    };
    let mut it = std::env::args().skip(1).peekable();
    match it.peek().map(String::as_str) {
        Some("doctor") => a.doctor = true,
        Some("cost") => a.cost = true,
        Some("web") => a.web = true,
        Some("mcp") => a.mcp = true,
        _ => {}
    }
    if a.doctor || a.cost || a.web || a.mcp {
        it.next();
    }
    let price = |name: &str, v: String| -> Result<f64> {
        v.parse::<f64>()
            .ok()
            .filter(|p| p.is_finite() && *p >= 0.0)
            .ok_or_else(|| anyhow::anyhow!("{name} must be a non-negative number"))
    };
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| anyhow::anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--context" => a.context = Some(val("--context")?),
            "-n" | "--namespace" => {
                let v = val("--namespace")?;
                a.namespace = Some(k8s::namespace_set(&v).map_err(|e| anyhow::anyhow!("--namespace: {e}"))?);
            }
            "-A" | "--all-namespaces" => a.all = true,
            "-c" | "--command" => a.command = Some(val("--command")?),
            "--by-namespace" => a.by_namespace = true,
            "--sample" => {
                let v = val("--sample")?;
                let (n, unit) = v.split_at(v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len()));
                let n: u64 = n.parse().map_err(|_| anyhow::anyhow!("--sample takes a duration like 30s or 5m"))?;
                let secs = match unit {
                    "s" | "" => n,
                    "m" => n * 60,
                    "h" => n * 3600,
                    _ => bail!("--sample takes a duration like 30s or 5m"),
                };
                // 0 is no sampling; a window under 10s still takes two polls.
                a.sample = (secs > 0).then(|| Duration::from_secs(secs));
            }
            "--weight" => {
                let w = val("--weight")?;
                a.weight = Some(
                    doctor::Weighting::parse(&w).ok_or_else(|| anyhow::anyhow!("--weight must be kinds or objects"))?,
                )
            }
            "--readonly" | "--read-only" => a.readonly = true,
            "--web" => a.with_web = true,
            "--no-open" => a.no_open = true,
            "--mcp" => a.with_mcp = true,
            "--stdio" => a.stdio = true,
            "--list" => a.list = true,
            "--mcp-port" => {
                let v = val("--mcp-port")?;
                a.mcp_port = Some(v.parse().map_err(|_| anyhow::anyhow!("--mcp-port takes a port number, not {v:?}"))?);
            }
            "--port" => {
                let v = val("--port")?;
                a.port = Some(v.parse().map_err(|_| anyhow::anyhow!("--port takes a port number, not {v:?}"))?);
            }
            "--config" => a.config = Some(val("--config")?.into()),
            "--cpu-price" => a.prices.cpu_hour = price("--cpu-price", val("--cpu-price")?)?,
            "--mem-price" => a.prices.mem_gib_hour = price("--mem-price", val("--mem-price")?)?,
            "--currency" => a.prices.currency = val("--currency")?,
            "-o" | "--output" => match val("--output")?.as_str() {
                "json" => a.json = true,
                "text" => a.json = false,
                other => bail!("unknown output format {other:?} (use text or json)"),
            },
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("podlight {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    Ok(a)
}

fn main() -> Result<()> {
    // podlight's own jq process (see `logjson`): no runtime, no arguments to read.
    if std::env::args_os().nth(1).is_some_and(|a| a == logjson::WORKER) {
        logjson::worker();
    }
    podlight()
}

#[tokio::main]
async fn podlight() -> Result<()> {
    let args = parse_args()?;
    // Needs no cluster.
    if args.mcp && args.list {
        for (name, write, description) in mcp::tools::catalog() {
            let first = description.split(". ").next().unwrap_or_default();
            println!("{name:<26} {:<6} {first}", if write { "write" } else { "read" });
        }
        return Ok(());
    }
    history::init(history::default_path());
    let kube = k8s::Kube::connect(args.context).await?;
    let namespace = if args.all { None } else { Some(args.namespace.unwrap_or_else(|| kube.default_ns.clone())) };
    // Only lists take several namespaces; the reports scan one or all.
    if (args.doctor || args.cost) && namespace.as_deref().is_some_and(|n| n.contains(',')) {
        anyhow::bail!("doctor and cost scan one namespace or all (-A), not several");
    }

    if args.doctor {
        let mut report = doctor::run(&kube, namespace.as_deref()).await;
        let config = config::Config::load(args.config.clone().or_else(config::path)).unwrap_or_default();
        report.weigh(args.weight.unwrap_or(config.doctor.weight));
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            use std::io::IsTerminal;
            print!("{}", doctor::render_text(&report, std::io::stdout().is_terminal()));
        }
        if report.scanned_nothing() {
            eprintln!("podlight doctor: could not list anything in the cluster; failing");
        } else if !report.skipped.is_empty() {
            let kinds: Vec<&str> = report.skipped.iter().map(|(k, _)| k.as_str()).collect();
            eprintln!("podlight doctor: not scanned (see report): {}", kinds.join(", "));
        }
        std::process::exit(report.exit_code());
    }
    if args.cost {
        let (averaged, failed) = match args.sample {
            Some(window) => {
                eprintln!("Sampling usage for {}s...", window.as_secs());
                match cost::sample_usage(&kube, namespace.as_deref(), window).await {
                    Ok(a) => (Some(a), None),
                    Err(e) => {
                        eprintln!("Sampling failed ({e}); using one sample");
                        (None, Some(format!("{e:#}")))
                    }
                }
            }
            None => (None, None),
        };
        let mut report = cost::run(&kube, namespace.as_deref(), args.prices, averaged).await;
        // In the JSON too, as the MCP tool reports it (the text has it on stderr).
        if args.json && failed.is_some() {
            report.sampling_error = failed;
        }
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", cost::render_text(&report, args.by_namespace));
        }
        return Ok(());
    }

    let config_path = args.config.or_else(config::path);
    let config = config::Config::load(config_path.clone());
    let web_opts = |config: &Result<config::Config>| web::Options {
        port: args.port.unwrap_or(web::DEFAULT_PORT),
        readonly: args.readonly,
        prices: args.prices.clone(),
        weight: args.weight.unwrap_or(config.as_ref().map(|c| c.doctor.weight).unwrap_or_default()),
        namespace: namespace.clone(),
        config_path: config_path.clone(),
    };
    // The config's mcp section can only make the server stricter, so a broken
    // file stops it from starting rather than being ignored.
    let mcp_opts = |config: &Result<config::Config>, port: Option<u16>| -> Result<mcp::Options> {
        let c = config.as_ref().map_err(|e| anyhow::anyhow!("the config file has an error: {e:#}"))?;
        Ok(mcp::Options {
            port: port.unwrap_or(mcp::DEFAULT_PORT),
            readonly: args.readonly,
            prices: args.prices.clone(),
            weight: args.weight.unwrap_or(c.doctor.weight),
            namespace: namespace.clone(),
            config: Default::default(),
            config_path: config_path.clone(),
        }
        .with_config(&c.mcp, port.is_some()))
    };
    if args.mcp {
        let opts = mcp_opts(&config, args.mcp_port.or(args.port))?;
        if args.stdio {
            // stdout carries the protocol: nothing else may print there.
            return mcp::serve_stdio(kube, opts).await;
        }
        let running = mcp::start(kube, opts).await?;
        println!("podlight MCP server: {} (context {})", running.url, running.context().unwrap_or_default());
        if running.readonly() {
            println!("Read-only: tools that change the cluster are hidden.");
        }
        let (shown, off) = running.tools();
        println!(
            "{shown} tools{}",
            if off > 0 { format!(" ({off} turned off in the config file)") } else { String::new() }
        );
        println!("\nAdd it to Claude Code:\n  {}", running.claude_command());
        println!("\nOther clients:\n{}", running.client_config());
        println!(
            "\nListening on 127.0.0.1 only. Calls go to {}. Press ctrl-c to stop.",
            match mcp::log::file() {
                Some(p) => p.display().to_string(),
                None => "memory only".into(),
            }
        );
        tokio::signal::ctrl_c().await?;
        running.stop();
        return Ok(());
    }
    if args.web {
        let running = web::start(kube, web_opts(&config)).await?;
        println!("podlight web UI: {}", running.url);
        println!("Listening on 127.0.0.1 only. Press ctrl-c to stop.");
        if !args.no_open {
            running.open();
        }
        tokio::signal::ctrl_c().await?;
        running.stop();
        return Ok(());
    }

    // While a child (shell, attach, debug) owns the terminal, ctrl-c sends SIGINT
    // to the whole foreground process group, podlight included. Handling the
    // signal keeps podlight alive; in the TUI, ctrl-c arrives as a key instead.
    #[cfg(unix)]
    let _sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // The config (and its skin) was loaded above, before the first frame is drawn.
    let web = if args.with_web { Some(web::start(kube.clone(), web_opts(&config)).await) } else { None };
    let mcp = match args.with_mcp.then(|| mcp_opts(&config, args.mcp_port)) {
        Some(Ok(opts)) => Some(mcp::start(kube.clone(), opts).await),
        Some(Err(e)) => Some(Err(e)),
        None => None,
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new(kube, tx, namespace);
    app.config_path = config_path;
    match config {
        Ok(c) => {
            if let Some(w) = c.theme_problem() {
                app.flash(Level::Warn, w);
            }
            app.config = c;
        }
        Err(e) => app.flash(Level::Error, format!("Config ignored: {e:#}")),
    }
    app.mouse = app.config.mouse.unwrap_or(false);
    app.set_notify(app.config.notify);
    app.doctor_weight = args.weight.unwrap_or(app.config.doctor.weight);
    app.prices = args.prices;
    app.readonly = args.readonly;
    app.web_port = args.port.unwrap_or(web::DEFAULT_PORT);
    app.mcp_port = args.mcp_port;
    match mcp {
        Some(Ok(running)) => {
            app.flash(Level::Info, format!("MCP server: {} (:mcp shows its calls)", running.url));
            app.set_mcp(running);
        }
        Some(Err(e)) => app.flash(Level::Error, format!("MCP server failed to start: {e:#}")),
        None => {}
    }
    match web {
        Some(Ok(running)) => {
            if !args.no_open {
                running.open();
            }
            app.flash(Level::Info, format!("Web UI: {}", running.url));
            app.web = Some(running);
        }
        Some(Err(e)) => app.flash(Level::Error, format!("Web UI failed to start: {e:#}")),
        None => {}
    }

    app.update_switch = update::Switch::read_at_start(app.config_path.as_deref(), update::now());
    if app.update_switch.is_on() {
        app.check_update();
    }
    // The first view: `-c`, else the config's `start:`, on top of the overview
    // (after the servers' news, so a refusal is the flash shown).
    let start = args.command.clone().filter(|c| !c.trim().is_empty()).or_else(|| app.config.start.clone());
    if let Some(start) = start {
        app.start(&start);
    }

    let mut terminal = ratatui::init();
    // ratatui's hook restores the terminal on a panic, but tokio catches a
    // panic in a background task and the loop goes on drawing over a normal
    // terminal. End the program instead, with the message left readable.
    let restore_and_report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(stdout(), DisableMouseCapture);
        restore_and_report(info);
        std::process::exit(101);
    }));
    let res = run(&mut terminal, &mut app, &mut rx).await;
    let _ = execute!(stdout(), DisableMouseCapture);
    ratatui::restore();
    res
}

/// Take the mouse or give it back to the terminal. Only clicks and the wheel
/// are asked for (1000, in the SGR encoding 1006), not every move, which
/// would redraw the screen on each one.
fn capture_mouse(on: bool) -> Result<()> {
    if on {
        execute!(stdout(), Print("\x1b[?1000h\x1b[?1006h"))?;
    } else {
        execute!(stdout(), DisableMouseCapture)?;
    }
    Ok(())
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, rx: &mut mpsc::UnboundedReceiver<Msg>) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut mouse = false;
    loop {
        // The event reader must be dropped while a child process owns the terminal,
        // otherwise it would steal the child's keystrokes.
        let mut events = EventStream::new();
        while app.external.is_none() {
            if app.mouse != mouse {
                capture_mouse(app.mouse)?;
                mouse = app.mouse;
            }
            terminal.draw(|f| ui::draw(f, app))?;
            tokio::select! {
                ev = events.next() => match ev {
                    Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press => app.on_key(k),
                    Some(Ok(Event::Mouse(m))) => app.on_mouse(m),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => return Ok(()),
                },
                Some(msg) = rx.recv() => {
                    app.on_msg(msg);
                    while let Ok(m) = rx.try_recv() {
                        app.on_msg(m);
                    }
                }
                _ = tick.tick() => app.tick(),
            }
            if app.should_quit {
                return Ok(());
            }
            app.sync_metrics_scope();
            app.sync_notify();
            app.sync_details();
            app.sync_jq();
        }
        drop(events);

        let Some(cmd) = app.external.take() else { continue };
        // The child gets the terminal's own mouse; it is taken again after.
        if mouse {
            capture_mouse(false)?;
            mouse = false;
            // A click's release may still be waiting: it must not reach the child as typed text.
            while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
                let _ = crossterm::event::read();
            }
        }
        ratatui::restore();
        let status = tokio::task::block_in_place(|| std::process::Command::new(&cmd[0]).args(&cmd[1..]).status());
        // Re-enter the TUI. Avoid Terminal::clear(): it queries the cursor
        // position, which can time out right after the child exits.
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen, Clear(ClearType::All), Hide)?;
        *terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        let ok = matches!(&status, Ok(s) if s.success());
        let result = match &status {
            Ok(s) if s.success() => "ok".to_string(),
            Ok(s) => s.to_string(),
            Err(e) => e.to_string(),
        };
        history::add_command(&app.kube.context, &cmd, &result);
        match status {
            Err(e) => app.flash(Level::Error, format!("{}: {e}", cmd[0])),
            Ok(s) if !s.success() => app.flash(Level::Warn, format!("command exited with {s}")),
            Ok(_) => {}
        }
        app.external_done(ok);
        app.tick();
    }
}
