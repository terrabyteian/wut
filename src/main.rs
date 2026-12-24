//! wut: what is my machine doing, and who is responsible?

mod app;
mod fast;
mod format;
mod heat;
mod identity;
mod model;
mod screen;
mod sys;
mod ui;

use std::io::{stdout, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::Parser;
use crossterm::event::{Event, KeyEventKind};

use app::{Action, App, Pane};
use model::{Model, View};
use screen::Screen;
use sys::{Collector, Sample, Sensors, Thermometer, TopReading};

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
    /// Start with temperatures, fans and power (`t` switches)
    #[arg(short, long)]
    temperatures: bool,
}

enum Msg {
    Sample(Box<Sample>, u64),
    Top(TopReading),
    Sensors(Sensors),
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
    let seen = feel(tx.clone(), cli.temperatures || cli.once);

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
    let mut screen = Screen::open()?;
    let mut app = App::new(host, cli.interval);
    if cli.temperatures {
        app.pane = Pane::Heat;
    }
    let result = run(&mut screen, app, model, &rx, &pace, &seen);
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

/// Reads the temperatures, also on a thread of its own: some sensors are slow.
/// Say through the returned channel whether anybody is looking at them.
fn feel(tx: Sender<Msg>, mut seen: bool) -> Sender<bool> {
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let mut thermometer = Thermometer::new();
        while tx.send(Msg::Sensors(thermometer.read(seen))).is_ok() {
            let wait = if seen {
                heat::EVERY
            } else {
                heat::UNSEEN_EVERY
            };
            match told.recv_timeout(wait) {
                Ok(now) => seen = now,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    tell
}

fn run(
    screen: &mut Screen,
    mut app: App,
    mut model: Model,
    rx: &mpsc::Receiver<Msg>,
    pace: &Sender<u64>,
    seen: &Sender<bool>,
) -> Result<()> {
    screen.draw(|f| ui::draw(f, &mut app))?;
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
                Msg::Sensors(s) => model.sensors(s), // drawn with the next sample
                Msg::Failed(e) => bail!(e),
                Msg::Input(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                    let pane = app.pane;
                    let action = app.key(k);
                    if app.pane != pane {
                        let _ = seen.send(app.pane == Pane::Heat);
                    }
                    match action {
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
                        Action::ForgetExtremes => app.view.heat = model.forget_extremes(),
                        Action::Suspend => screen.suspend()?,
                    }
                    redraw = true;
                }
                Msg::Input(Event::Resize(..)) => redraw = true,
                Msg::Input(_) => {}
            }
            next = rx.try_recv().ok();
        }
        if redraw {
            screen.draw(|f| ui::draw(f, &mut app))?;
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
            Ok(Msg::Sensors(s)) => model.sensors(s),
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
    for p in &v.heat.parts {
        let limit = p
            .limit
            .map_or(String::new(), |l| format!(", limit {l:.0} C"));
        let watts = p.watts.map_or(String::new(), |w| format!(", {w:.0} W"));
        writeln!(
            out,
            "heat     {}: {:.0} C{limit}{watts}",
            p.name, p.heat.now
        )?;
    }
    for f in &v.heat.fans {
        let speed = match (f.rpm, f.speed) {
            (Some(rpm), _) => format!("{rpm:.0} rpm"),
            (None, Some(speed)) => format!("{:.0}%", speed * 100.0),
            (None, None) => "-".into(),
        };
        writeln!(out, "fan      {}: {speed}", f.name)?;
    }
    if let Some(w) = v.heat.watts {
        writeln!(out, "power    {w:.1} W")?;
    }
    writeln!(
        out,
        "\n{:>8} {:>8} {:>10} {:>5}  APP",
        "CPU", "MEMORY", "DISK", "PROCS"
    )?;
    let mut groups: Vec<_> = v.groups.iter().collect();
    groups.sort_by(|a, b| b.cpu.unwrap_or(0.0).total_cmp(&a.cpu.unwrap_or(0.0)));
    for g in groups {
        let cpu = g.cpu.map_or("-".into(), percent);
        let memory = g.memory.map_or("-".into(), bytes);
        let disk = g.disk.map_or("-".into(), |d| format!("{}/s", decimal(d)));
        writeln!(
            out,
            "{cpu:>8} {memory:>8} {disk:>10} {:>5}  {}",
            g.alive, g.name
        )?;
    }
    Ok(())
}
