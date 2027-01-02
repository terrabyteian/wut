//! The command line. A few flags do not need a library, which was a third of the
//! program.

use std::ops::RangeInclusive;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Args {
    /// Milliseconds between refreshes, if they are to be the same in every view.
    pub interval: Option<u64>,
    pub once: bool,
    pub apps: bool,
    pub temperatures: bool,
}

#[derive(PartialEq, Debug)]
pub enum Request {
    Run(Args),
    Help,
    Version,
}

const INTERVAL: RangeInclusive<u64> = 50..=10_000;

pub const HELP: &str = "\
What is my machine doing, and who is responsible?

Usage: wut [OPTIONS]

Options:
  -i, --interval <MS>  Milliseconds between refreshes, 50 to 10000 [default: 250,
                       or what btop is set to in the view that looks like it]
      --once           Measure for three seconds, print one plain-text report and exit
  -a, --apps           Start with who is using what, summed up by app
  -t, --temperatures   Start with temperatures, fans and power
  -h, --help           Print help
  -V, --version        Print version
";

/// `args` is what comes after the name of the program.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Request, String> {
    let mut out = Args {
        interval: None,
        once: false,
        apps: false,
        temperatures: false,
    };
    let mut rest = args.into_iter();
    while let Some(arg) = rest.next() {
        // `-ti100` is `-t -i 100`, and `--interval=100` is `--interval 100`.
        let (mut flag, mut more) = (arg.as_str(), "");
        let mut value = None;
        if let Some((name, v)) = arg.split_once('=').filter(|_| arg.starts_with("--")) {
            (flag, value) = (name, Some(v.to_string()));
        }
        let mut letters = arg.strip_prefix('-').filter(|l| !l.starts_with('-'));
        loop {
            if let Some(l) = letters.filter(|l| !l.is_empty()) {
                let end = l.chars().next().map_or(0, char::len_utf8);
                (flag, more) = l.split_at(end);
            }
            match flag {
                "h" | "--help" if value.is_none() => return Ok(Request::Help),
                "V" | "--version" if value.is_none() => return Ok(Request::Version),
                "t" | "--temperatures" if value.is_none() => out.temperatures = true,
                "a" | "--apps" if value.is_none() => out.apps = true,
                "--once" if value.is_none() => out.once = true,
                "i" | "--interval" => {
                    let attached = Some(more.trim_start_matches('=')).filter(|m| !m.is_empty());
                    let text = value
                        .take()
                        .or(attached.map(str::to_string))
                        .or_else(|| rest.next())
                        .ok_or("--interval needs a number of milliseconds")?;
                    let number = text.parse().ok().filter(|n| INTERVAL.contains(n));
                    out.interval = Some(number.ok_or_else(|| {
                        let (from, to) = (INTERVAL.start(), INTERVAL.end());
                        format!("--interval must be {from} to {to} milliseconds, not {text:?}")
                    })?);
                    more = "";
                }
                _ => return Err(format!("unexpected argument {arg:?}")),
            }
            if more.is_empty() {
                break;
            }
            letters = Some(more);
        }
    }
    Ok(Request::Run(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &str) -> Result<Request, String> {
        parse(line.split_whitespace().map(str::to_string))
    }

    #[test]
    fn every_way_to_write_a_flag() {
        let run = |interval, once, temperatures| {
            Ok(Request::Run(Args {
                interval,
                once,
                apps: false,
                temperatures,
            }))
        };
        for (line, want) in [
            ("", run(None, false, false)),
            ("--once", run(None, true, false)),
            ("-t --interval 100", run(Some(100), false, true)),
            ("--interval=100 --temperatures", run(Some(100), false, true)),
            ("-i 50", run(Some(50), false, false)),
            ("-i10000", run(Some(10_000), false, false)),
            ("-i=300", run(Some(300), false, false)),
            ("-ti100 --once", run(Some(100), true, true)),
            (
                "-a",
                Ok(Request::Run(Args {
                    interval: None,
                    once: false,
                    apps: true,
                    temperatures: false,
                })),
            ),
            ("-t -h", Ok(Request::Help)),
            ("--help", Ok(Request::Help)),
            ("-V", Ok(Request::Version)),
            ("--version", Ok(Request::Version)),
        ] {
            assert_eq!(read(line), want, "{line:?}");
        }
    }

    #[test]
    fn mistakes_are_named() {
        for (line, about) in [
            ("--interval", "needs a number"),
            ("-i", "needs a number"),
            ("-i 49", "not \"49\""),
            ("-i 10001", "50 to 10000"),
            ("-i -5", "not \"-5\""),
            ("--interval=", "not \"\""),
            ("--interval=fast", "not \"fast\""),
            ("--once=yes", "--once=yes"),
            ("--nonsense", "--nonsense"),
            ("-x", "-x"),
            ("-tx", "-tx"),
            ("-té", "-té"),
            ("-", "\"-\""),
            ("--", "\"--\""),
            ("chrome", "chrome"),
        ] {
            let why = read(line).expect_err(line);
            assert!(why.contains(about), "{line:?}: {why}");
        }
    }

    #[test]
    fn help_names_the_real_limits() {
        assert!(HELP.contains(&format!("{} to {}", INTERVAL.start(), INTERVAL.end())));
    }
}
