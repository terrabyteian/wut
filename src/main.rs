//! wut: what is my machine doing, and who is responsible?

mod app;
mod args;
mod fast;
mod format;
mod heat;
mod identity;
mod model;
mod monitor;
mod origin;
mod screen;
mod settings;
mod sys;
mod theme;
mod ui;

use std::io::{stdout, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use crossterm::event::{Event, KeyEventKind};

use app::{Action, App, Pace, Pane};
use args::Request;
use model::{Model, View};
use screen::Screen;
use settings::Look;
use sys::{Audience, Collector, Sample, Sensors, Thermometer, Wants};

enum Msg {
    /// While the last field lives, there is no next one: see `Samples`.
    Sample(Box<Sample>, u64, Arc<Unread>),
    Sensors(Sensors),
    /// And when it was read, which can be long before anybody gets to it.
    Input(Event, Instant),
    Failed(String),
}

static STOP: AtomicBool = AtomicBool::new(false);
/// How long it can take to notice that wut has been asked to end.
const LOOK_UP_EVERY: Duration = Duration::from_millis(500);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
    screen::end_soon();
}

fn main() -> Result<()> {
    let args = std::env::args_os().skip(1);
    let cli = match args::parse(args.map(|a| a.to_string_lossy().into_owned())) {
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
    if !cli.once {
        screen::take_alarms(false); // nor will the threads that are started from here on
    }
    let (tx, rx) = mpsc::channel();
    let mut collector = Collector::new()?;
    let host = collector.host();
    let model = Model::new(host.sees_everything);
    let measure = move |wants| {
        collector.want(wants);
        Ok((collector.sample()?, sys::own_cpu_ns()))
    };
    if cli.once {
        let pace = Pace {
            // Rates take two samples, and there are three seconds.
            ms: cli.interval.unwrap_or(app::INTERVAL_MS).min(1000),
            wants: Wants::default(),
        };
        let _wake = collect(measure, pace, tx.clone());
        let _seen = feel(tx, Audience::Everything);
        return once(&rx, model);
    }
    let mut app = App::new(host, cli.interval.unwrap_or(app::INTERVAL_MS));
    app.monitor.take_on(Look::read(), cli.interval);
    app.pane = if cli.temperatures {
        Pane::Heat
    } else if cli.apps || !screen::size().is_ok_and(|s| app.monitor.fits(s)) {
        Pane::Usage
    } else {
        Pane::Monitor
    };
    let wake = collect(measure, app.pace(), tx.clone());
    let seen = feel(tx.clone(), app.audience());
    for s in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: the handler stores to an atomic, and `end_soon` is made for handlers.
        unsafe {
            libc::signal(
                s,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
    std::thread::spawn(move || {
        while let Ok(e) = crossterm::event::read() {
            let quits = matches!(&e, Event::Key(k) if app::always_quits(k));
            if tx.send(Msg::Input(e, Instant::now())).is_err() {
                return;
            }
            if quits {
                screen::end_soon();
            }
        }
        STOP.store(true, Ordering::Relaxed); // no keys to be had; a closed terminal does not end up here
    });
    screen::take_alarms(true);
    let mut screen = Screen::open()?;
    let result = run(&mut screen, app, model, &rx, &wake, &seen);
    drop(screen); // gives the terminal back
    match result {
        // Closing the window is a way to quit.
        Err(e) if e.downcast_ref().is_some_and(screen::is_gone) => Ok(()),
        result => result,
    }
}

/// What keeps the collector from sleeping until the next sample is due.
enum Wake {
    /// Another pace from here on, beginning with a sample right now.
    Pace(Pace),
    /// The sample that was in the way is gone.
    Taken,
}

/// Goes with a sample, and is dropped when that is taken.
struct Unread {
    /// Whether the next one has been due since.
    late: AtomicBool,
    wake: Sender<Wake>,
}

impl Drop for Unread {
    fn drop(&mut self) {
        if *self.late.get_mut() {
            let _ = self.wake.send(Wake::Taken);
        }
    }
}

/// Hands over samples, one at a time.
struct Samples {
    tx: Sender<Msg>,
    wake: Sender<Wake>,
    /// Of the last one, as long as nobody has taken it.
    last: Weak<Unread>,
}

impl Samples {
    /// Sends what `measure` finds, and says whether to go on. Nothing is measured while
    /// the last sample still waits, as it does when the terminal takes no more: they would
    /// pile up. So the oldest is the one that stays, and once it is taken, `Wake::Taken`
    /// asks for a fresh one. No use is lost: counters are cumulative, and rates go by the
    /// time between two samples.
    fn next(&mut self, measure: impl FnOnce() -> Result<(Sample, u64)>) -> bool {
        // If it is taken right now, this is what drops it, and wakes us all the same.
        if let Some(unread) = self.last.upgrade() {
            unread.late.store(true, Ordering::Relaxed);
            return true;
        }
        let unread = Arc::new(Unread {
            late: AtomicBool::new(false),
            wake: self.wake.clone(),
        });
        self.last = Arc::downgrade(&unread);
        let msg = match measure() {
            Ok((s, own)) => Msg::Sample(Box::new(s), own, unread),
            Err(e) => {
                let _ = self.tx.send(Msg::Failed(format!("{e:#}")));
                return false; // wut ends with this
            }
        };
        self.tx.send(msg).is_ok()
    }
}

/// Samples on its own thread, so that drawing does not delay a measurement. Only when a
/// frame takes longer than the interval, there is one measurement to a frame.
/// Say through the returned channel when the pace changes.
fn collect(
    mut measure: impl FnMut(Wants) -> Result<(Sample, u64)> + Send + 'static,
    mut pace: Pace,
    tx: Sender<Msg>,
) -> Sender<Wake> {
    let (wake, woken) = mpsc::channel();
    let mut samples = Samples {
        tx,
        wake: wake.clone(),
        last: Weak::new(),
    };
    std::thread::spawn(move || {
        let mut next = Instant::now();
        // There are no rates before the second sample, so that one comes soon.
        let mut wait = pace.ms.min(250);
        loop {
            if !samples.next(|| measure(pace.wants)) {
                return;
            }
            next += Duration::from_millis(wait);
            wait = pace.ms;
            // After a stall (or sleep), carry on from now instead of catching up.
            next = next.max(Instant::now());
            match woken.recv_timeout(next - Instant::now().min(next)) {
                Ok(Wake::Pace(new)) => {
                    // What nobody has asked for until now takes two readings as well.
                    let more = new.wants != pace.wants;
                    wait = new.ms.min(if more { 250 } else { u64::MAX });
                    pace = new;
                    next = Instant::now();
                }
                Ok(Wake::Taken) => next = Instant::now(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    wake
}

/// Reads the temperatures, also on a thread of its own: some sensors are slow.
/// Say through the returned channel who is looking at them.
fn feel(tx: Sender<Msg>, mut audience: Audience) -> Sender<Audience> {
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let mut thermometer = Thermometer::new();
        while tx.send(Msg::Sensors(thermometer.read(audience))).is_ok() {
            let wait = match audience {
                Audience::Nobody => heat::UNSEEN_EVERY,
                Audience::Main | Audience::Everything => heat::EVERY,
            };
            match told.recv_timeout(wait) {
                Ok(now) => audience = now,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    tell
}

fn draw(screen: &mut Screen, app: &mut App) -> Result<()> {
    screen.take_mouse(app.takes_mouse())?;
    screen.draw(|f| ui::draw(f, app))?;
    app.drawn(Instant::now());
    Ok(())
}

/// Draws the clock again where it is, which costs next to nothing.
fn draw_clock(screen: &mut Screen, app: &mut App) -> Result<()> {
    match app.monitor.clock_area() {
        Some(area) => screen.redraw(area, |f| monitor::draw_clock(f, &app.monitor))?,
        None => draw(screen, app)?,
    }
    Ok(())
}

/// What an event asks for, or nothing if it changes nothing. `read` is when it was read:
/// by the time it is handled, a question may have been up for long enough.
fn input(app: &mut App, event: Event, read: Instant) -> Option<Action> {
    match event {
        Event::Key(k) if k.kind != KeyEventKind::Release => return Some(app.key(k, read)),
        Event::Mouse(m) => return app.mouse(m, read),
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
    wake: &Sender<Wake>,
    seen: &Sender<Audience>,
) -> Result<()> {
    let (mut pace, mut audience) = (app.pace(), app.audience());
    draw(screen, &mut app)?;
    while !STOP.load(Ordering::Relaxed) {
        let clock = app.clock_due().unwrap_or(LOOK_UP_EVERY);
        let mut next = match rx.recv_timeout(clock.min(LOOK_UP_EVERY)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => bail!("measuring stopped unexpectedly"),
        };
        let clock_moved = app.clock_moved();
        let mut redraw = false;
        // Handle everything that is waiting, then draw once.
        while let Some(msg) = next {
            match msg {
                Msg::Sample(s, own, unread) => {
                    drop(unread); // the next one may be measured while this is drawn
                    let at = s.at;
                    app.update(model.sample(*s, own), at);
                    redraw = true;
                }
                Msg::Sensors(s) => model.sensors(s), // drawn with the next sample
                Msg::Failed(e) => bail!(e),
                Msg::Input(event, read) => {
                    let action = input(&mut app, event, read);
                    redraw |= action.is_some();
                    match action.unwrap_or(Action::None) {
                        // The app has gone there by itself.
                        Action::None | Action::Show(_) => {}
                        Action::Quit => return Ok(()),
                        Action::Signal {
                            name,
                            targets,
                            force,
                        } => {
                            let note = stop(&name, &targets, force, sys::signal);
                            app.say(note);
                        }
                        Action::Send { target, signal } => {
                            app.monitor.failed(sys::signal(target, signal).err());
                        }
                        Action::Renice { target, nice } => {
                            app.monitor.failed(sys::renice(target, nice).err());
                        }
                        Action::ForgetExtremes => app.view.heat = model.forget_extremes(),
                        Action::Suspend => screen.suspend()?,
                    }
                }
            }
            next = rx.try_recv().ok();
        }
        if app.pace() != pace {
            pace = app.pace();
            let _ = wake.send(Wake::Pace(pace));
        }
        if app.audience() != audience {
            audience = app.audience();
            let _ = seen.send(audience);
        }
        if redraw {
            draw(screen, &mut app)?;
        } else if clock_moved {
            draw_clock(screen, &mut app)?;
        }
    }
    Ok(())
}

/// Says what came of it. `send` is `sys::signal`, except in tests.
fn stop(
    name: &str,
    targets: &[sys::ProcKey],
    force: bool,
    mut send: impl FnMut(sys::ProcKey, libc::c_int) -> Result<(), String>,
) -> String {
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    let failures: Vec<String> = targets
        .iter()
        .filter_map(|t| send(*t, signal).err())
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
            Ok(Msg::Sample(s, own, _)) => view = model.sample(*s, own),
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
    fn only_one_sample_waits_to_be_read() {
        let (tx, rx) = mpsc::channel();
        let (wake, woken) = mpsc::channel();
        let mut samples = Samples {
            tx: tx.clone(),
            wake,
            last: Weak::new(),
        };
        let mut measured = 0;
        let mut next = |samples: &mut Samples| {
            samples.next(|| {
                measured += 1;
                let sample = model::tests::sample(Instant::now(), 0, 0, vec![]);
                Ok((sample, measured))
            })
        };
        // It is the oldest that stays, and everything else gets through.
        for _ in 0..10 {
            assert!(next(&mut samples));
            tx.send(Msg::Input(Event::FocusGained, Instant::now()))
                .unwrap();
        }
        tx.send(Msg::Failed("x".into())).unwrap();
        let waiting: Vec<Msg> = rx.try_iter().collect();
        let numbers = |waiting: &[Msg]| -> Vec<u64> {
            let number = |m: &Msg| match m {
                Msg::Sample(_, n, _) => Some(*n),
                _ => None,
            };
            waiting.iter().filter_map(number).collect()
        };
        assert_eq!(numbers(&waiting), [1]);
        assert_eq!(waiting.len(), 12);

        // Once it is taken there is a next one, and that is measured then.
        assert!(woken.try_recv().is_err());
        drop(waiting);
        assert!(matches!(woken.try_recv(), Ok(Wake::Taken)));
        assert!(next(&mut samples));
        assert!(next(&mut samples));
        let waiting: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(numbers(&waiting), [2]);
        drop(waiting);
        assert!(woken.try_recv().is_ok());

        // Nobody is woken when none was due, as in ordinary use.
        assert!(next(&mut samples));
        drop(rx.try_recv());
        assert!(woken.try_recv().is_err());

        // Nothing goes on after a failure, which ends wut, or when nobody listens.
        assert!(!samples.next(|| bail!("broken")));
        assert!(matches!(rx.try_recv(), Ok(Msg::Failed(why)) if why == "broken"));
        drop(rx);
        assert!(!next(&mut samples));
    }

    #[test]
    fn a_fresh_sample_follows_when_a_late_one_is_taken() {
        let (tx, rx) = mpsc::channel();
        let measure = |_| Ok((model::tests::sample(Instant::now(), 0, 0, vec![]), 0));
        let second = Duration::from_secs(1);
        // The second sample is due after 250 ms, and any other in an hour.
        let pace = Pace {
            ms: 3_600_000,
            wants: Wants::default(),
        };
        let _wake = collect(measure, pace, tx);
        let Ok(Msg::Sample(_, _, first)) = rx.recv_timeout(10 * second) else {
            panic!("no sample");
        };
        assert!(rx.recv_timeout(second).is_err());
        let taken = Instant::now();
        drop(first);
        let Ok(Msg::Sample(next, ..)) = rx.recv_timeout(10 * second) else {
            panic!("no fresh sample");
        };
        assert!(next.at >= taken);
        // And no more than that one: from here on it goes at the usual pace.
        drop(next);
        assert!(rx.recv_timeout(second).is_err());
    }

    #[test]
    fn another_pane_gets_what_it_shows_at_once() {
        let (tx, rx) = mpsc::channel();
        let measure = |wants: Wants| {
            let mut s = model::tests::sample(Instant::now(), 0, 0, vec![]);
            s.apps = wants.apps;
            Ok((s, 0))
        };
        let pace = |apps| Pace {
            ms: 3_600_000,
            wants: Wants {
                apps,
                ..Wants::default()
            },
        };
        let wake = collect(measure, pace(false), tx);
        let second = Duration::from_secs(1);
        let next = || match rx.recv_timeout(10 * second) {
            Ok(Msg::Sample(s, ..)) => s.apps,
            _ => panic!("no sample"),
        };
        assert_eq!([next(), next()], [false; 2]);
        // Two again, or there would be no rates for an hour.
        wake.send(Wake::Pace(pace(true))).unwrap();
        assert_eq!([next(), next()], [true; 2]);
        assert!(rx.recv_timeout(second).is_err());
        // If only the interval changes, all is known that can be.
        wake.send(Wake::Pace(pace(true))).unwrap();
        assert!(next());
        assert!(rx.recv_timeout(second).is_err());
    }

    #[test]
    fn stopping_says_what_came_of_it() {
        use sys::tests::Sleeper;
        let ((mut a, one), (mut b, two)) = (Sleeper::start(), Sleeper::start());
        let said = stop("x", &[one], false, sys::signal);
        assert_eq!(said, "x: asked to quit");
        a.ended_by();
        // That one is gone. (A pid in use would do as well, but if ever the start were not
        // compared, whoever has it would be killed.)
        let said = stop("x", &[two, one], true, sys::signal);
        assert_eq!(said, "x: 1 of 2 failed: already gone");
        let said = stop("x", &[one], true, sys::signal);
        assert_eq!(said, "x: already gone");
        b.ended_by();
        let ((mut a, one), (mut b, two)) = (Sleeper::start(), Sleeper::start());
        let said = stop("x", &[one, two], true, sys::signal);
        assert_eq!(said, "x: 2 processes killed");
        a.ended_by();
        b.ended_by();
    }

    #[test]
    fn letting_go_of_a_key_is_no_answer() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(app::tests::host(), 250);
        let t = Instant::now();
        app.update(View::of(vec![app::tests::proc(10, "x", 0.5, 1)]), t);
        for c in ['j', 'x'] {
            input(&mut app, Event::Key(KeyCode::Char(c).into()), t);
        }
        ui::tests::screen(&mut app, 80, 24);
        app.drawn(t);
        for c in ['x', 'y'] {
            let (code, none) = (KeyCode::Char(c), KeyModifiers::NONE);
            let up = KeyEvent::new_with_kind(code, none, KeyEventKind::Release);
            let later = t + Duration::from_secs(3);
            assert_eq!(input(&mut app, Event::Key(up), later), None);
            assert!(app.confirm.is_some());
        }
    }

    #[test]
    fn everybody_gets_the_signal_that_was_asked_for() {
        let all = [10, 11, 12].map(|pid| sys::ProcKey { pid, start_us: 7 });
        for (force, signal, verb) in [
            (false, libc::SIGTERM, "asked to quit"),
            (true, libc::SIGKILL, "killed"),
        ] {
            let mut sent = Vec::new();
            let said = stop("x", &all, force, |who, signal| {
                sent.push((who, signal));
                Ok(())
            });
            assert_eq!(sent, all.map(|who| (who, signal)));
            assert_eq!(said, format!("x: 3 processes {verb}"));

            // Also when it fails for some: the others still get it.
            sent.clear();
            let said = stop("x", &all, force, |who, signal| {
                sent.push((who, signal));
                match who.pid {
                    10 => Err("one reason".into()),
                    11 => Err("another".into()),
                    _ => Ok(()),
                }
            });
            assert_eq!(sent, all.map(|who| (who, signal)));
            assert_eq!(said, "x: 2 of 3 failed: one reason");
        }
    }
}
