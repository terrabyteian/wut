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
        script(raw.args)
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

    let detail = if raw.args.len() > 1 {
        // Arguments can contain newlines and escapes; never let them reach the terminal.
        raw.args[1..]
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    (
        clean(&group),
        clean(&name),
        clean(&shorten_home(&detail, raw.home)),
    )
}

pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn shorten_home(s: &str, home: &str) -> String {
    if home.len() > 1 {
        s.replace(home, "~")
    } else {
        s.to_string()
    }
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

/// The program an interpreter is running: the first argument that is not a flag.
fn script(args: &[String]) -> Option<String> {
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-m" => return rest.next().cloned(),
            // Inline code has no name worth showing.
            "-c" | "-e" | "-p" | "-lc" | "-ic" | "-cl" => return None,
            "-jar" => continue,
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
