//! wut: what is my machine doing, and who is responsible?

mod app;
mod args;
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
use crossterm::event::{Event, KeyEventKind};

use app::{Action, App, Pane};
use args::Request;
use model::{Model, View};
use screen::Screen;
use sys::{Collector, Sample, Sensors, Thermometer};

enum Msg {
    Sample(Box<Sample>, u64),
    Sensors(Sensors),
    /// And when it was read, which can be long before anybody gets to it.
    Input(Event, Instant),
    Failed(String),
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn main() -> Result<()> {
    let args = std::env::args_os().skip(1);
    let mut cli = match args::parse(args.map(|a| a.to_string_lossy().into_owned())) {
        Ok(Request::Run(args)) => args,
        Ok(Request::Help) => {
            let _ = write!(stdout(), "{}", args::HELP);
            return Ok(());
        }
        Ok(Request::Version) => {
            let _ = writeln!(stdout(), "wut {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Err(why) => {
            eprintln!("error: {why}\n\nFor more information, try '--help'.");
            std::process::exit(2);
        }
    };
    if !cli.once && !stdout().is_terminal() {
        bail!("wut needs a terminal; use --once for plain output");
    }
    if cli.once {
        // Rates take two samples, and there are three seconds.
        cli.interval = cli.interval.min(1000);
    }
    let (tx, rx) = mpsc::channel();
    let collector = Collector::new()?;
    let host = collector.host();
    let model = Model::new(host.sees_everything);
    let pace = collect(collector, cli.interval, tx.clone());
    let seen = feel(tx.clone(), cli.temperatures || cli.once);

    if cli.once {
        return once(&rx, model);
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
            if tx.send(Msg::Input(e, Instant::now())).is_err() {
                return;
            }
        }
        STOP.store(true, Ordering::Relaxed); // no keys to be had; a closed terminal does not end up here
    });
    let mut screen = Screen::open()?;
    let mut app = App::new(host, cli.interval);
    if cli.temperatures {
        app.pane = Pane::Heat;
    }
    let result = run(&mut screen, app, model, &rx, &pace, &seen);
    drop(screen); // gives the terminal back
    match result {
        // Closing the window is a way to quit.
        Err(e) if e.downcast_ref().is_some_and(screen::is_gone) => Ok(()),
        result => result,
    }
}

/// Samples on its own thread, so a slow terminal never delays a measurement.
/// Send a new interval through the returned channel to change pace.
fn collect(mut collector: Collector, mut interval: u64, tx: Sender<Msg>) -> Sender<u64> {
    let (pace, paces) = mpsc::channel();
    std::thread::spawn(move || {
        let mut next = Instant::now();
        // There are no rates before the second sample, so that one comes soon.
        let mut wait = interval.min(250);
        loop {
            let msg = match collector.sample() {
                Ok(s) => Msg::Sample(Box::new(s), sys::own_cpu_ns()),
                Err(e) => Msg::Failed(format!("{e:#}")),
            };
            if tx.send(msg).is_err() {
                return;
            }
            next += Duration::from_millis(wait);
            wait = interval;
            // After a stall (or sleep), carry on from now instead of catching up.
            next = next.max(Instant::now());
            match paces.recv_timeout(next - Instant::now().min(next)) {
                Ok(ms) => {
                    (interval, wait) = (ms, ms);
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

fn draw(screen: &mut Screen, app: &mut App) -> Result<()> {
    screen.draw(|f| ui::draw(f, app))?;
    app.drawn(Instant::now());
    Ok(())
}

/// What an event asks for, or nothing if it changes nothing. `read` is when it was read:
/// by the time it is handled, a question may have been up for long enough.
fn input(app: &mut App, event: Event, read: Instant) -> Option<Action> {
    match event {
        Event::Key(k) if k.kind != KeyEventKind::Release => return Some(app.key(k, read)),
        Event::Paste(text) => app.paste(&text),
        Event::Resize(..) => {}
        _ => return None,
    }
    Some(Action::None)
}

fn run(
    screen: &mut Screen,
    mut app: App,
    mut model: Model,
    rx: &mpsc::Receiver<Msg>,
    pace: &Sender<u64>,
    seen: &Sender<bool>,
) -> Result<()> {
    draw(screen, &mut app)?;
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
                Msg::Sensors(s) => model.sensors(s), // drawn with the next sample
                Msg::Failed(e) => bail!(e),
                Msg::Input(event, read) => {
                    let pane = app.pane;
                    let action = input(&mut app, event, read);
                    if app.pane != pane {
                        let _ = seen.send(app.pane == Pane::Heat);
                    }
                    redraw |= action.is_some();
                    match action.unwrap_or(Action::None) {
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
                }
            }
            next = rx.try_recv().ok();
        }
        if redraw {
            draw(screen, &mut app)?;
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
        "\n{:>9} {:>8} {:>9} {:>11} {:>5}  APP",
        "CPU", "GPU", "MEMORY", "DISK", "PROCS"
    )?;
    let mut groups: Vec<_> = v.groups.iter().collect();
    groups.sort_by(|a, b| b.cpu.unwrap_or(0.0).total_cmp(&a.cpu.unwrap_or(0.0)));
    // Plain text, like the "-" for what is unknown.
    let sum = |known: Option<String>, partial: bool| {
        let least = if partial { ">=" } else { "" };
        known.map_or("-".into(), |k| format!("{least}{k}"))
    };
    for g in groups {
        let cpu = sum(g.cpu.map(percent), g.partial.cpu);
        let gpu = sum(g.gpu.map(percent), g.partial.gpu);
        let memory = match g.memory {
            Some(m) if g.memory_estimated => format!("~{}", bytes(m)),
            m => sum(m.map(bytes), g.partial.memory),
        };
        let disk = g.disk.map(|d| format!("{}/s", decimal(d)));
        let disk = sum(disk, g.partial.disk);
        writeln!(
            out,
            "{cpu:>9} {gpu:>8} {memory:>9} {disk:>11} {:>5}  {}",
            g.alive, g.name
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Proc, Remark, Tone};
    use std::sync::Arc;

    fn text(v: &View) -> String {
        let mut out = Vec::new();
        report(v, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_report_leaves_out_what_is_unknown() {
        let mut unknown = app::tests::proc(7, "secret", 0.0, 0);
        (unknown.cpu, unknown.gpu) = (None, None);
        (unknown.memory, unknown.disk) = (None, None);
        let mut busy: Proc = app::tests::proc(8, "busy", 1.5, 100);
        busy.gpu = Some(0.25);
        let mut v = View::of(vec![unknown, busy]);
        v.cores = vec![0.75; 2];
        let calm = |text: &str| Remark {
            tone: Tone::Calm,
            text: text.into(),
        };
        v.verdict = vec![calm("one"), calm("two")];
        let t = text(&v);
        assert!(t.starts_with("one · two\n\ncpu      75.0% (1.5 of 2 cores)\n"));
        for absent in ["gpu", "disk ", "network", "heat", "fan", "power"] {
            assert!(!t.contains(absent), "{absent} in\n{t}");
        }
        let rows: Vec<Vec<&str>> = t
            .lines()
            .rev()
            .take(2)
            .map(|l| l.split_whitespace().collect())
            .collect();
        assert_eq!(
            rows[1],
            ["150.0%", "25.0%", "100", "MB", "0", "B/s", "1", "busy"]
        );
        assert_eq!(rows[0], ["-", "-", "-", "-", "1", "secret"]);
    }

    #[test]
    fn the_report_marks_a_sum_that_leaves_somebody_out() {
        let mut known = app::tests::proc(7, "svc", 0.5, 100);
        (known.gpu, known.disk) = (Some(0.25), Some(2e6));
        let mut other = app::tests::proc(8, "svc", 0.0, 0);
        (other.cpu, other.gpu) = (None, None);
        (other.memory, other.disk) = (None, None);
        other.withheld = model::PerFigure {
            cpu: true,
            gpu: true,
            memory: true,
            disk: true,
        };
        let row = |known: &Proc| {
            let t = text(&View::of(vec![known.clone(), other.clone()]));
            let words = t.lines().last().unwrap().split_whitespace();
            words.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(row(&known), ">=50.0% >=25.0% >=100 MB >=2.0 MB/s 2 svc");
        known.gpu = None;
        assert_eq!(row(&known), ">=50.0% - >=100 MB >=2.0 MB/s 2 svc");
    }

    #[test]
    fn the_report_marks_memory_that_may_be_counted_twice() {
        let mut procs = vec![
            app::tests::proc(7, "svc", 0.5, 99 << 10),
            app::tests::proc(8, "svc", 0.0, 512),
        ];
        procs[0].memory_estimated = true;
        procs[1].withheld.memory = true;
        let t = text(&View::of(procs));
        let row = t.lines().last().unwrap();
        // In its column, with room to spare for the largest there is.
        assert_eq!(&row[19..28], " ~99.5 GB", "{t}");
    }

    #[test]
    fn the_report_has_everything_that_is_known() {
        let mut part = heat::tests::part(sys::Kind::Cpu, "CPU", Some(95.0), &[("a", 61.0)]);
        part.watts = Some(88.0);
        let fan = |name: &str, rpm, speed| sys::Fan {
            name: name.into(),
            rpm,
            speed,
        };
        let sensors = Sensors {
            parts: vec![part],
            fans: vec![
                fan("rear", Some(812.0), None),
                fan("card", None, Some(0.45)),
                fan("odd", None, None),
            ],
            watts: Some(120.0),
            missing: None,
        };
        let v = View {
            gpu: Some(sys::Gpu {
                busy: 0.4,
                ..sys::Gpu::default()
            }),
            disk: Some((12e6, 340.0)),
            net: Some((0.0, 5e3)),
            heat: Arc::new(heat::Memory::default().take(sensors, Instant::now())),
            ..View::default()
        };
        let t = text(&v);
        for line in [
            "gpu      40.0%",
            "disk     read 12 MB/s, write 340 B/s",
            "network  down 0 B/s, up 5.0 KB/s",
            "heat     CPU: 61 C, limit 95 C, 88 W",
            "fan      rear: 812 rpm",
            "fan      card: 45%",
            "fan      odd: -",
            "power    120.0 W",
        ] {
            assert!(t.lines().any(|l| l == line), "no {line:?} in\n{t}");
        }
    }

    #[test]
    fn a_key_counts_from_when_it_was_read() {
        use crossterm::event::KeyCode;
        let key = |c| Event::Key(KeyCode::Char(c).into());
        let ms = Duration::from_millis;
        let mut app = App::new(app::tests::host(), 250);
        app.update(
            View::of(vec![app::tests::proc(10, "x", 0.5, 1)]),
            Instant::now(),
        );
        // The question has been up for a long time by now, but not when `y` was pressed.
        let drawn = Instant::now() - ms(5000);
        input(&mut app, key('j'), drawn);
        input(&mut app, key('x'), drawn);
        ui::tests::screen(&mut app, 80, 24);
        app.drawn(drawn);
        let early = input(&mut app, key('y'), drawn + ms(100));
        assert_eq!(early, Some(Action::None));
        let answer = input(&mut app, key('y'), drawn + ms(1000));
        assert!(matches!(answer, Some(Action::Signal { .. })));
        assert_eq!(input(&mut app, Event::FocusGained, drawn), None);
    }

    #[test]
    fn stopping_says_what_came_of_it() {
        let start = || {
            let child = std::process::Command::new("/bin/sleep").arg("60").spawn();
            let child = child.unwrap();
            let pid = child.id() as i32;
            let start_us = sys::started(pid).unwrap();
            (child, sys::ProcKey { pid, start_us })
        };
        let gone = sys::ProcKey {
            pid: std::process::id() as i32,
            start_us: 1,
        };
        let ((mut a, one), (mut b, two)) = (start(), start());
        assert_eq!(stop("x", &[one], false), "x: asked to quit");
        assert_eq!(
            stop("x", &[two, gone], true),
            "x: 1 of 2 failed: already gone"
        );
        assert_eq!(stop("x", &[gone], true), "x: already gone");
        a.wait().unwrap();
        b.wait().unwrap();
        let ((mut a, one), (mut b, two)) = (start(), start());
        assert_eq!(stop("x", &[one, two], true), "x: 2 processes killed");
        a.wait().unwrap();
        b.wait().unwrap();
    }
}
