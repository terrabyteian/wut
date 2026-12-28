# Agent notes for wut

wut is a process monitor: a single-crate Rust binary, TUI plus `--once`.
Default branch is **master** (not main).

## What it is for

One screen that says what the machine is doing and who is responsible, without
hopping around. Weigh every change against that:

- **Readable first.** Words before numbers, one row per app. Two panes, usage and
  temperatures, built the same way; think hard before there is a third.
- **Never invent a number.** What the system will not tell us is `None` in the
  code and `–` on screen, never 0. Estimates are marked `~`.
- **Alone.** wut starts no other program and asks for no privileges.
- **Cheap.** A monitor must not be what it reports. It shows its own CPU use in
  the title line; look at it before and after a change to the collector. A slight
  rise is fine where it makes a number more accurate.

## Layout

- `src/sys/`: the only platform code. `mod.rs` has the types a collector must
  supply; `macos.rs` (with `iokit.rs`, `coalition.rs`, `ledger.rs`) and
  `linux.rs` supply them. A `Thermometer` (`smc.rs`; `hwmon.rs` with `nvml.rs`) reads the sensors
  on a thread of its own; `drm.rs` and `nvml.rs` say whom a graphics card works for on
  Linux, `iokit.rs` on macOS; `unix.rs` is what both do the same way, `quiet.rs`
  decides which idle processes can go unread, `inherit.rs` keeps what a child did to
  the disk from being shown again on its parent (Linux), and `sharing.rs` counts memory
  once that forked processes share (Linux). Wording that differs between
  systems is in `sys::WORDS`.
- `src/args.rs`: the command line, by hand: a library for three flags was a third of
  the program. The binary is about 1 MB; look at its size before adding a dependency.
- `src/identity.rs`: which app a process belongs to, and what to call it.
- `src/origin.rs`: whether the processes of a row are one program: a mark for different
  places, a list for the question before a stop. No I/O either.
- `src/model.rs`: counters to rates, and grouping. `src/heat.rs`: temperatures over
  time. No I/O in either.
- `src/app.rs`, `src/ui.rs`: input and state, then drawing; `src/ui/heat.rs` is the
  temperature pane. `src/screen.rs` puts
  the result on the terminal.

## Conventions

- Tests are inline `mod tests`, except `tests/terminal.rs`, which runs the whole
  program in a terminal of its own. Parsers take text, so they can be tested on
  fixtures; the collectors are also tested against the machine they run on.
- Text from outside (names, paths, arguments) goes through `identity::clean` before
  it is stored: anybody can put escape sequences in a name. The exception is
  `Identity::place`, which is compared byte by byte: only `identity::printable` makes
  text for the screen of it.
- Every `unsafe` block has a `SAFETY:` comment. Clippy has no warnings.
- `Shape` in `src/ui.rs` decides when the screen is narrow (under 80 columns) or tall
  (more height than width); short screens go by their height. From 80×24 up, a screen
  that is not tall is the ordinary one: do not change it for the sake of the others.
  Look at 42×45 and 42×20 too, a phone without and with its keyboard.
- Check a changed number against a second source: `getrusage` or `ps` for CPU,
  `iostat`, `netstat`, `/proc/meminfo`. `top` on macOS under-reads CPU. For the GPU on
  macOS, `ioreg -r -c AGXDeviceUserClient -l`; Metal's own timings include waiting, and
  the driver's `Device Utilization %` starts over whenever anybody reads it.
- From a Mac, `cargo zigbuild --target aarch64-unknown-linux-gnu` compiles the
  Linux side. CI tests all three targets.
- User-visible changes go in `README.md` and in the docs site,
  `terrabyteian/terrabyteian.github.io` under `docs/wut/`. Every release needs
  an entry in `docs/wut/changelog.md` there; the version the site shows comes
  from the newest one.

## Release process

To take a change from the working tree to a release, the docs site and the local
install, the user calls `/release` (`.claude/skills/release/`).

`scripts/release.sh X.Y.Z` is the whole process; `scripts/README.md` has the
mechanics and the recovery steps. Never release by hand, and never edit the
Homebrew formula by hand. Prefer the workflow, which runs the same script on
GitHub runners: `gh workflow run release.yml -f version=X.Y.Z`. Its build job has
no credentials and its publish job builds nothing; keep it that way. Release
notes are generated from commit messages, so write those for a changelog reader.

Archive names are load-bearing: `install.sh` builds its download URL from
`wut-<tag>-<os>-<arch>.tar.gz`.
