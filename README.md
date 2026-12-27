# wut

**What is my machine doing, and who is responsible?** One screen, readable at a
glance, no tabs. For macOS on Apple Silicon, and Linux on x86_64 and arm64.

![wut on a small server: a build and a video encode start and the top line names them, nginx is opened to show its processes, and ffmpeg is stopped after a question](docs/demo.gif)

Docs: <https://terrabyteian.github.io/wut/>

## Install

```sh
brew install terrabyteian/tap/wut
```

Or without Homebrew, into `~/.local/bin`, checked against the release's
SHA-256 sums:

```sh
curl -fsSL https://raw.githubusercontent.com/terrabyteian/wut/master/install.sh | sh
```

Or from source: `cargo install --git https://github.com/terrabyteian/wut`.
The Linux binaries need glibc, so on Alpine build from source.

## Use

```sh
wut                        # live, 4 refreshes per second
wut --interval 100         # faster
wut -t                     # start with temperatures
wut --once                 # one plain-text report, for scripts
```

## Reading it

- The top line is the answer in words: what is under strain, and because of whom.
- One row per *app*. Chrome's forty helpers are one row; `enter` opens it.
  Scripts are named after what they run (`node vite`, not `node`).
- `≠` after the number of processes: programs of the same name in different places share
  the row, like two copies of an app or two versions side by side. An app and its helpers
  are in one place. A script is where its interpreter is, so two `node server.js` are not
  told apart, nor are containers with different programs at the same path. A process whose
  place the system does not tell sets no mark.
- In a wide window there is a column for the user: that of the busiest process in the row,
  and `+2` after it means two more.
- Memory and disk have their own rankings beside the CPU table (or below it
  in a narrow window), so there is no need to re-sort to see them.
- It fits a phone held upright, or a small pane, from 30×6. Where there is height
  but no width, details move to a second line; where there is neither, the names and
  what they are ranked by stay longest. Select a row for the rest of it.
- Rows below 1% CPU are idle and ordered by memory.

| Key | |
| --- | --- |
| `↑` `↓` | select; rows hold still while you choose |
| `enter` | open or close an app |
| `x` | stop the selection, after asking; if that is several users or places, the question says so, and lists them where there is room; the answer counts once the question has been up for half a second |
| `/` | filter by name, arguments, user or pid |
| `c` `g` `m` `d` | rank by CPU, GPU, memory, disk |
| `a` | one row per app, or per process |
| `t` | temperatures, and back |
| `space` | pause |
| `+` `-` | refresh faster, slower |
| `?` | help |

Most terminals mark pasted text as such. Then it goes into the filter while you are
typing one, and is ignored otherwise. In a terminal that does not, a paste is as many
key presses: `q` in it quits, `t` switches panes, and only stopping is guarded, by that
half second.

## Temperatures

`t` swaps the list of apps for a list of parts: CPU, graphics card, drives,
battery and whatever else the machine reports. Each has its temperature now, the
lowest and highest since wut started, its limit, what it draws, and the last four
minutes as a graph. That is the sensor closest to its own limit, or where none has a
limit, the hottest. `enter` shows every sensor of a part, `r` starts lowest and
highest again. Fans are listed beside them, and so are the apps that keep the CPU
busy, since that is usually why it is warm.

A part near the limit it reports also shows up in the top line of the usage screen.

- **macOS** reports everything but limits. Apple does not say which core a sensor
  sits on, so its sensors have the names the hardware gives them.
- **Linux** shows what the drivers publish in `/sys/class/hwmon`, and NVIDIA cards
  through the library that comes with their driver. What the CPU draws needs root.
  Spinning disks are only asked while the temperatures are on screen, as asking can
  keep them from spinning down.

## What the numbers mean

- **CPU**: 100% is one core. Always an average over the last second, however fast the screen refreshes.
- **GPU**: 100% is a whole graphics processor. Also an average over the last second. The
  column is only there where the system says whom the GPU works for. On macOS the GPU line at the
  top is what they add up to. On Linux it is the driver's own figure, which can differ.
- **Memory**: what would come back if the process quit. On macOS that is the
  physical footprint, the figure Activity Monitor shows; on Linux it is
  resident minus shared memory. Neither is RSS, which counts shared libraries
  once per process. File cache counts as available in the machine's total.
- **`–`** means the system will not say. It is never shown as 0.
- **`≥`** before the figure of an app means at least that much: the system will not say
  what some of its processes use, and this is the sum of the others. The table of
  `wut --once` has `>=` there, directly before the number, so a script that reads
  numbers has to take it off first. To make room for it, the CPU, GPU, memory and disk
  columns are each one character wider than up to 0.4.0.
- **short-lived processes** (`~`) is CPU time that no visible process used:
  programs that started and finished between two refreshes, as in a build. In a
  container it reads **hidden processes**, because there it is mostly the rest
  of the machine.

### Without root

**macOS** will not hand out the usage of other users' processes, WindowServer
included, the usual way. wut reads their CPU time and memory from the accounts the
kernel keeps of every process, as live as those of your own. Their disk use is only
known per service, so where hidden processes share one (the kernel and `launchd`, for
example) it stays unknown.

**Linux** hides the disk use of other users' processes, and on AMD and Intel also their
GPU use. The load of the whole GPU is shown for AMD, and for NVIDIA with its own driver;
Intel's needs root. GPU use per app is shown for those two as well, for Intel with the
`i915` driver (not yet `xe`), and on a Raspberry Pi.

## Cost

About 2% of one core at 4 refreshes per second and 1% at one, everything
included, with a thousand processes on an M5 Pro under macOS. `top` takes 8% at one per
second. The title line shows what wut is using right now.

Idle processes are read twice a second, or up to four times when something is using CPU
time that the ones being watched do not explain.

## License

MIT or Apache-2.0, at your choice.
