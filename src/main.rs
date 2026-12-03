mod app;
mod k8s;
mod metrics;
mod ui;

use std::{io::stdout, time::Duration};

use anyhow::{Result, bail};
use crossterm::{
    cursor::Hide,
    event::{Event, EventStream, KeyEventKind},
    execute,
    terminal::{Clear, ClearType, EnterAlternateScreen, enable_raw_mode},
};
use futures::StreamExt;
use ratatui::{DefaultTerminal, Terminal, prelude::CrosstermBackend};
use tokio::sync::mpsc;

use app::{App, Level, Msg};

const USAGE: &str = "\
podlight - a terminal UI for Kubernetes

USAGE:
    podlight [OPTIONS]

OPTIONS:
    --context <name>       kubeconfig context to use
    -n, --namespace <ns>   namespace to start in
    -A, --all-namespaces   start in all namespaces
    -c, --command <res>    resource to show first (default: pods)
    -h, --help             show this help
";

struct Args {
    context: Option<String>,
    namespace: Option<String>,
    all: bool,
    command: String,
}

fn parse_args() -> Result<Args> {
    let mut a = Args { context: None, namespace: None, all: false, command: "pods".into() };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| anyhow::anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--context" => a.context = Some(val("--context")?),
            "-n" | "--namespace" => a.namespace = Some(val("--namespace")?),
            "-A" | "--all-namespaces" => a.all = true,
            "-c" | "--command" => a.command = val("--command")?,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let kube = k8s::Kube::connect(args.context).await?;
    let namespace = if args.all { None } else { Some(args.namespace.unwrap_or_else(|| kube.default_ns.clone())) };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new(kube, tx, namespace, &args.command);

    let mut terminal = ratatui::init();
    let res = run(&mut terminal, &mut app, &mut rx).await;
    ratatui::restore();
    res
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, rx: &mut mpsc::UnboundedReceiver<Msg>) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        // The event reader must be dropped while a child process owns the terminal,
        // otherwise it would steal the child's keystrokes.
        let mut events = EventStream::new();
        while app.external.is_none() {
            terminal.draw(|f| ui::draw(f, app))?;
            tokio::select! {
                ev = events.next() => match ev {
                    Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press => app.on_key(k),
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
        }
        drop(events);

        let Some(cmd) = app.external.take() else { continue };
        ratatui::restore();
        let status = tokio::task::block_in_place(|| std::process::Command::new(&cmd[0]).args(&cmd[1..]).status());
        // Re-enter the TUI. Avoid Terminal::clear(): it queries the cursor
        // position, which can time out right after the child exits.
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen, Clear(ClearType::All), Hide)?;
        *terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        match status {
            Err(e) => app.flash(Level::Error, format!("{}: {e}", cmd[0])),
            Ok(s) if !s.success() => app.flash(Level::Warn, format!("command exited with {s}")),
            Ok(_) => {}
        }
        app.tick();
    }
}
