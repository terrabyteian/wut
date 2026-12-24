//! Who a process is, in terms a person would use.
//!
//! `Google Chrome Helper (Renderer)` ×40 is one answer to "who is using my
//! CPU?", not forty, so every process gets a *group*: the app it belongs to,
//! or the program it runs.

use std::sync::Arc;

/// Resolved once per process image and shared between samples.
#[derive(Debug, Default)]
pub struct Identity {
    /// The app or program this process is part of.
    pub group: Arc<str>,
    /// This process's own name.
    pub name: Arc<str>,
    /// Its arguments.
    pub detail: Arc<str>,
    pub path: String,
    pub user: Arc<str>,
    pub ppid: i32,
}

/// What the OS told us, before interpretation.
pub struct Raw<'a> {
    /// The kernel's short name, truncated to 16 bytes.
    pub comm: &'a str,
    pub path: &'a str,
    pub args: &'a [String],
    /// Path of the process macOS holds responsible for this one.
    pub responsible: Option<&'a str>,
    /// The executable's name, where helpers rename themselves but keep it, as
    /// Firefox's do on Linux.
    pub program: Option<&'a str>,
    pub home: &'a str,
}

/// Arguments can take megabytes. Nobody reads this many bytes of them, and they
/// would be copied for every frame.
const DETAIL: usize = 4096;

/// Returns `(group, name, detail)`.
pub fn describe(raw: &Raw) -> (String, String, String) {
    let exe = basename(raw.path);
    let argv0 = raw.args.first().map(|a| basename(a)).unwrap_or("");
    let name = own_name(raw.comm, exe, argv0);

    let program = raw
        .program
        .filter(|p| !looks_like_version(p))
        .unwrap_or(&name);
    let script = if is_interpreter(program) {
        script(program, raw.args)
    } else {
        None
    };
    let group = match (&script, app_bundle(raw.path)) {
        // Before the bundle check: Homebrew's python lives inside a Python.app.
        (Some(script), _) => format!("{program} {script}"),
        (None, _) if is_interpreter(program) => program.to_string(),
        (None, Some(app)) => app.to_string(),
        (None, None) => raw
            .responsible
            .filter(|_| raw.path.contains(".xpc/"))
            .and_then(app_bundle)
            .map_or_else(|| program.to_string(), str::to_string),
    };

    let mut detail = String::new();
    // Newlines count as spaces.
    for word in raw.args.iter().skip(1).flat_map(|a| a.split_whitespace()) {
        if detail.len() + word.len() > DETAIL {
            detail.push('…');
            break;
        }
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str(word);
    }
    (
        clean(&group),
        clean(&name),
        clean(&shorten_home(&detail, raw.home)),
    )
}

/// Anybody can name a process or a file, so no name reaches the terminal without
/// this. Besides escape sequences it takes out what reverses the text around it.
pub fn clean(s: &str) -> String {
    let turns = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    s.chars()
        .filter(|&c| !c.is_control() && !turns(c))
        .collect()
}

fn shorten_home(s: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find(home) {
        let after = &rest[at + home.len()..];
        // `/home/al` is not where `/home/alice` lives.
        let whole = !after.starts_with(|c: char| c.is_alphanumeric() || "-_.".contains(c));
        out.push_str(&rest[..at]);
        out.push_str(if whole { "~" } else { home });
        rest = after;
    }
    out + rest
}

pub fn basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

fn looks_like_version(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_digit()) && s.contains('.')
}

fn own_name(comm: &str, exe: &str, argv0: &str) -> String {
    // Versioned installs (".../claude/versions/2.1.3") name the file after the
    // version; what the user typed is the useful name.
    let best = if !exe.is_empty() && !looks_like_version(exe) && exe.starts_with(comm) {
        exe // the untruncated form of comm
    } else if looks_like_version(comm) && !argv0.is_empty() {
        argv0
    } else if comm.is_empty() {
        exe
    } else {
        comm
    };
    best.trim_start_matches('-')
        .trim_start_matches("com.apple.")
        .to_string()
}

/// Outermost `.app`, so helpers nested inside an app count towards it.
/// Developer tools shipped inside Xcode are programs, not "Xcode".
fn app_bundle(path: &str) -> Option<&str> {
    let end = path.find(".app/")?;
    if path[end..].starts_with(".app/Contents/Developer/") {
        return None;
    }
    path[..end].rsplit('/').next()
}

fn is_interpreter(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("python")
        || [
            "node", "bun", "deno", "ruby", "perl", "java", "php", "bash", "dash", "ash", "sh",
            "zsh", "fish",
        ]
        .contains(&n.as_str())
}

/// The program an interpreter is running: the first argument that is neither a flag
/// nor belongs to one.
fn script(interpreter: &str, args: &[String]) -> Option<String> {
    let language = interpreter.to_ascii_lowercase();
    // Flags that announce inline code, also as one of several (`-lc`), and
    // flags that are followed by a value.
    let (code, valued): (&[char], &[&str]) = match language.as_str() {
        "java" => (
            &[],
            &[
                "-cp",
                "-classpath",
                "--class-path",
                "-p",
                "--module-path",
                "--add-modules",
            ],
        ),
        "node" | "bun" | "deno" => (
            &['e', 'p'],
            &[
                "-r",
                "--require",
                "--import",
                "--loader",
                "-C",
                "--conditions",
            ],
        ),
        "perl" => (&['e', 'E'], &["-I"]),
        "ruby" => (&['e'], &["-I", "-r"]),
        "php" => (&['r'], &["-d", "-c"]),
        l if l.starts_with("python") => (&['c'], &["-W", "-X"]),
        _ => (&['c'], &["-o", "+o", "-O", "+O"]), // shells
    };
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-m" => return rest.next().cloned(),
            "-jar" => continue,
            "run" if ["bun", "deno"].contains(&&*language) => continue,
            a if valued.contains(&a) => {
                rest.next();
            }
            // Inline code has no name worth showing.
            "--eval" | "--print" => return None,
            a if !a.starts_with("--")
                && a.strip_prefix('-').is_some_and(|f| {
                    (f.ends_with(code) || f.starts_with(code))
                        && f.chars().all(|c| c.is_ascii_alphabetic())
                }) =>
            {
                return None
            }
            a if a.starts_with('-') || a.is_empty() => continue,
            a => {
                let file = basename(a);
                let generic = ["index", "main", "cli", "__main__", "start", "bin"];
                let stem = file.split('.').next().unwrap_or(file);
                let parent = a
                    .rsplit('/')
                    .skip(1)
                    .find(|d| !["", "dist", "bin", "src", "lib", "build", "."].contains(d));
                return Some(match parent {
                    Some(dir) if generic.contains(&stem) => dir.to_string(),
                    _ => file.to_string(),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(comm: &str, path: &str, args: &[&str], responsible: Option<&str>) -> (String, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (group, name, _) = describe(&Raw {
            comm,
            path,
            args: &args,
            responsible,
            program: None,
            home: "/Users/me",
        });
        (group, name)
    }

    #[test]
    fn helpers_belong_to_the_outermost_app() {
        let path = "/Applications/Google Chrome.app/Contents/Frameworks/X.framework/Helpers/Google Chrome Helper (GPU).app/Contents/MacOS/Google Chrome Helper (GPU)";
        let (group, name) = who("Google Chrome He", path, &[path], None);
        assert_eq!(group, "Google Chrome");
        assert_eq!(name, "Google Chrome Helper (GPU)");
    }

    #[test]
    fn system_xpc_services_count_towards_the_app_they_serve() {
        let web = "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.WebContent.xpc/Contents/MacOS/com.apple.WebKit.WebContent";
        let safari = "/Applications/Safari.app/Contents/MacOS/Safari";
        assert_eq!(who("com.apple.WebKit", web, &[], Some(safari)).0, "Safari");
        assert_eq!(
            who("com.apple.WebKit", web, &[], None).0,
            "WebKit.WebContent"
        );
        // A shell is not "part of" the terminal that started it.
        assert_eq!(
            who("cargo", "/usr/bin/cargo", &["cargo"], Some(safari)).0,
            "cargo"
        );
    }

    #[test]
    fn interpreters_are_named_after_what_they_run() {
        let py = "/opt/homebrew/Python.app/Contents/MacOS/Python";
        assert_eq!(
            who("Python", py, &["python3", "-u", "/x/train.py"], None).0,
            "Python train.py"
        );
        assert_eq!(
            who("Python", py, &["python3", "-m", "http.server"], None).0,
            "Python http.server"
        );
        assert_eq!(
            who(
                "node",
                "/bin/node",
                &["node", "/x/vite/dist/index.js"],
                None
            )
            .0,
            "node vite"
        );
        assert_eq!(who("zsh", "/bin/zsh", &["-zsh"], None).0, "zsh");
        assert_eq!(
            who("node", "/bin/node", &["node", "-e", "x y"], None).0,
            "node"
        );
    }

    #[test]
    fn version_named_binaries_use_the_command_name() {
        let path = "/Users/me/.local/share/claude/versions/2.1.3";
        assert_eq!(who("2.1.3", path, &["claude"], None).1, "claude");
        assert_eq!(who("claude", path, &["claude"], None).1, "claude");
    }

    #[test]
    fn detail_drops_control_characters_and_shortens_home() {
        let args = vec!["x".into(), "a\n\x1b[31mb".into(), "/Users/me/f".into()];
        let raw = Raw {
            comm: "x",
            path: "/bin/x",
            args: &args,
            responsible: None,
            program: None,
            home: "/Users/me",
        };
        assert_eq!(describe(&raw).2, "a [31mb ~/f");
        assert_eq!(clean("a\u{202e}gpj.exe\u{9b}2J"), "agpj.exe2J");
        for (text, want) in [
            ("/Users/me", "~"),
            ("-I/Users/me/x:/Users/me", "-I~/x:~"),
            ("/Users/mercy/x /Users/me-2", "/Users/mercy/x /Users/me-2"),
        ] {
            assert_eq!(shorten_home(text, "/Users/me"), want);
        }
        assert_eq!(shorten_home("/a", "/"), "/a");
    }

    #[test]
    fn endless_arguments_are_cut() {
        let args = vec!["x".to_string(), "y ".repeat(1 << 20)];
        let raw = Raw {
            comm: "x",
            path: "",
            args: &args,
            responsible: None,
            program: None,
            home: "",
        };
        let detail = describe(&raw).2;
        assert!(detail.len() < DETAIL + 8 && detail.ends_with("y…"));
    }

    #[test]
    fn values_and_inline_code_are_not_taken_for_the_script() {
        for (command, want) in [
            (
                "java -Xmx1g -cp lib/a.jar:lib/b.jar com.shop.Main",
                "java com.shop.Main",
            ),
            ("java -jar /srv/app.jar", "java app.jar"),
            ("python3 -W ignore /x/train.py", "python3 train.py"),
            ("python3 -O /x/train.py", "python3 train.py"),
            ("node -r dotenv/config /srv/api.js", "node api.js"),
            ("bash -o pipefail /x/deploy.sh", "bash deploy.sh"),
            ("bash -euc make/all", "bash"),
            ("sh -cl make/all", "sh"),
            ("deno run -A /x/server.ts", "deno server.ts"),
            ("perl -ne print/x/", "perl"),
            ("php -d memory_limit=-1 artisan", "php artisan"),
            ("ruby -Ilib /x/server.rb", "ruby server.rb"),
            ("node --eval x/y", "node"),
        ] {
            let args: Vec<&str> = command.split(' ').collect();
            assert_eq!(who(args[0], "", &args, None).0, want, "{command}");
        }
    }

    #[test]
    fn helpers_that_rename_themselves_stay_with_their_program() {
        let named = |comm, program, args: &[String]| {
            let raw = Raw {
                comm,
                path: "/usr/lib/x",
                args,
                responsible: None,
                program: Some(program),
                home: "",
            };
            let (group, name, _) = describe(&raw);
            (group, name)
        };
        let got = named("Isolated Web Co", "firefox", &[]);
        assert_eq!(got, ("firefox".into(), "Isolated Web Co".into()));
        let args = ["node".to_string(), "/srv/api/server.js".to_string()];
        assert_eq!(named("MainThread", "node", &args).0, "node server.js");
    }
}
