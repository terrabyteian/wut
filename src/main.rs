//! wut: what is my machine doing, and who is responsible?

mod app;
mod fast;
mod format;
mod identity;
mod model;
mod sys;
mod ui;

use std::io::{stdout, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::Parser;
use crossterm::event::{Event, KeyEventKind};

use app::{Action, App};
use model::{group, Model, View};
use sys::{Collector, Sample, TopReading};

/// What is my machine doing, and who is responsible?
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Milliseconds between refreshes
    #[arg(short, long, default_value_t = 250, value_parser = clap::value_parser!(u64).range(50..=10_000))]
    interval: u64,
    /// Measure for three seconds, print one plain-text report and exit
    #[arg(long)]
    once: bool,
}

enum Msg {
    Sample(Box<Sample>, u64),
    Top(TopReading),
    Input(Event),
    Failed(String),
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if !cli.once && !stdout().is_terminal() {
        bail!("wut needs a terminal; use --once for plain output");
    }
    let (tx, rx) = mpsc::channel();
    let collector = Collector::new()?;
    let host = collector.host();
    let model = Model::new(host.sees_everything);
    // Even as root: only `top` can tell the kernel and launchd apart.
    let top = tx.clone();
    let every = if cli.once { 2 } else { 10 };
    sys::helper::watch_top(every, move |r| top.send(Msg::Top(r)).is_ok());
    let pace = collect(collector, cli.interval, tx.clone());

    if cli.once {
        let result = once(&rx, model);
        sys::helper::stop();
        return result;
    }
    for s in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(
                s,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
    std::thread::spawn(move || {
        while let Ok(e) = crossterm::event::read() {
            if tx.send(Msg::Input(e)).is_err() {
                return;
            }
        }
        STOP.store(true, Ordering::Relaxed); // the terminal is gone
    });
    let mut terminal = ratatui::init();
    let result = run(
        &mut terminal,
        App::new(host, cli.interval),
        model,
        &rx,
        &pace,
    );
    ratatui::restore();
    sys::helper::stop();
    result
}

/// Samples on its own thread, so a slow terminal never delays a measurement.
/// Send a new interval through the returned channel to change pace.
fn collect(mut collector: Collector, mut interval: u64, tx: Sender<Msg>) -> Sender<u64> {
    let (pace, paces) = mpsc::channel();
    std::thread::spawn(move || {
        let mut next = Instant::now();
        loop {
            let msg = match collector.sample() {
                Ok(s) => Msg::Sample(Box::new(s), sys::own_cpu_ns()),
                Err(e) => Msg::Failed(format!("{e:#}")),
            };
            if tx.send(msg).is_err() {
                return;
            }
            next += Duration::from_millis(interval);
            // After a stall (or sleep), carry on from now instead of catching up.
            next = next.max(Instant::now());
            match paces.recv_timeout(next - Instant::now().min(next)) {
                Ok(ms) => {
                    interval = ms;
                    next = Instant::now();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    pace
}

fn run(
    terminal: &mut ratatui::DefaultTerminal,
    mut app: App,
    mut model: Model,
    rx: &mpsc::Receiver<Msg>,
    pace: &Sender<u64>,
) -> Result<()> {
    terminal.draw(|f| ui::draw(f, &mut app))?;
    while !STOP.load(Ordering::Relaxed) {
        let mut next = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => bail!("measuring stopped unexpectedly"),
        };
        let mut redraw = false;
        // Handle everything that is waiting, then draw once.
        while let Some(msg) = next {
            match msg {
                Msg::Sample(s, own) => {
                    let at = s.at;
                    app.update(model.sample(*s, own), at);
                    redraw = true;
                }
                Msg::Top(r) => model.top(r),
                Msg::Failed(e) => bail!(e),
                Msg::Input(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                    match app.key(k) {
                        Action::None => {}
                        Action::Quit => return Ok(()),
                        Action::Interval(ms) => {
                            let _ = pace.send(ms);
                        }
                        Action::Signal {
                            name,
                            targets,
                            force,
                        } => {
                            let note = stop(&name, &targets, force);
                            app.say(note);
                        }
                        Action::Suspend => {
                            ratatui::restore();
                            // SAFETY: stops this process until the shell resumes it.
                            unsafe { libc::raise(libc::SIGTSTP) };
                            *terminal = ratatui::init();
                        }
                    }
                    redraw = true;
                }
                Msg::Input(Event::Resize(..)) => redraw = true,
                Msg::Input(_) => {}
            }
            next = rx.try_recv().ok();
        }
        if redraw {
            terminal.draw(|f| ui::draw(f, &mut app))?;
        }
    }
    Ok(())
}

fn stop(name: &str, targets: &[sys::ProcKey], force: bool) -> String {
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    let failures: Vec<String> = targets
        .iter()
        .filter_map(|t| sys::signal(*t, signal).err())
        .collect();
    let verb = if force { "killed" } else { "asked to quit" };
    match (failures.first(), targets.len()) {
        (None, 1) => format!("{name}: {verb}"),
        (None, n) => format!("{name}: {n} processes {verb}"),
        (Some(why), 1) => format!("{name}: {why}"),
        (Some(why), n) => format!("{name}: {} of {n} failed: {why}", failures.len()),
    }
}

fn once(rx: &mpsc::Receiver<Msg>, mut model: Model) -> Result<()> {
    let mut view = View::default();
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Msg::Sample(s, own)) => view = model.sample(*s, own),
            Ok(Msg::Top(r)) => model.top(r),
            Ok(Msg::Failed(e)) => bail!(e),
            _ => {}
        }
    }
    // A closed pipe (`wut --once | head`) is not an error worth reporting.
    let _ = report(&view, &mut stdout().lock());
    Ok(())
}

fn report(v: &View, out: &mut impl Write) -> std::io::Result<()> {
    use format::{bytes, decimal, percent};
    let remarks: Vec<&str> = v.verdict.iter().map(|r| r.text.as_str()).collect();
    writeln!(out, "{}\n", remarks.join(" · "))?;
    let m = &v.memory;
    writeln!(
        out,
        "cpu      {} ({:.1} of {} cores)",
        percent(v.cpu()),
        v.busy_cores(),
        v.cores.len()
    )?;
    writeln!(
        out,
        "load     {:.2} {:.2} {:.2}",
        v.load[0], v.load[1], v.load[2]
    )?;
    writeln!(
        out,
        "memory   {} of {}, swap {}",
        bytes(m.used()),
        bytes(m.total),
        bytes(m.swap_used)
    )?;
    if let Some(g) = v.gpu {
        writeln!(out, "gpu      {}", percent(g.busy))?;
    }
    if let Some((r, w)) = v.disk {
        writeln!(
            out,
            "disk     read {}/s, write {}/s",
            decimal(r),
            decimal(w)
        )?;
    }
    if let Some((d, u)) = v.net {
        writeln!(out, "network  down {}/s, up {}/s", decimal(d), decimal(u))?;
    }
    writeln!(
        out,
        "\n{:>8} {:>8} {:>10} {:>5}  APP",
        "CPU", "MEMORY", "DISK", "PROCS"
    )?;
    let mut groups = group(&v.procs);
    groups.sort_by(|a, b| b.cpu.unwrap_or(0.0).total_cmp(&a.cpu.unwrap_or(0.0)));
    for g in groups {
        let cpu = g.cpu.map_or("-".into(), percent);
        let memory = g.memory.map_or("-".into(), bytes);
        let disk = g.disk.map_or("-".into(), |d| format!("{}/s", decimal(d)));
        writeln!(
            out,
            "{cpu:>8} {memory:>8} {disk:>10} {:>5}  {}",
            g.alive(),
            g.name
        )?;
    }
    Ok(())
}
