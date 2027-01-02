# wut

**What is my machine doing, and who is responsible?** The view of
[btop](https://github.com/aristocratos/btop), with its keys, themes and settings, at a
lower cost. One key further, the same in words: one row per app, and who is to blame.
For macOS on Apple Silicon, and Linux on x86_64 and arm64.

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
wut                        # processor, memory, disks, network and processes
wut -a                     # start with apps
wut -t                     # start with temperatures
wut --interval 500         # two refreshes per second, in every view
wut --once                 # one plain-text report, for scripts
```

`tab` goes from one view to the next. Where the window is too small for the first one,
wut starts with apps.

## The view of btop

It looks and works like btop 1.4: the same panels in the same places, the same graphs, and
the same keys and places to click. `?` lists the keys. The code is wut's own, the design is
btop's, by Jakob P. Liljenberg (aristocratos) and contributors.

Whoever has set up btop gets the same here. wut reads `~/.config/btop/btop.conf` and the
themes there, or those that came with btop, and never writes them: what you change with keys
lasts until wut ends. `ctrl-r` reads them again, and a changed theme is noticed without
it. Without btop's settings it is btop's default look, at one refresh per second.

| Key | |
| --- | --- |
| `1` `2` `3` `4`, `5` to `0` | show or hide CPU, memory, network, processes, graphics cards |
| `p` | next preset |
| `↑` `↓`, `enter` | select a process; all about it |
| `←` `→`, `r` | order by another column; the other way round |
| `f` | filter; with `!` in front it is a regular expression |
| `e` | as a tree |
| `t` `k` `s` `N` | end, kill, send any signal, change priority, each after a question |
| `i` `d` | how busy the disks are; no disks |
| `b` `n` | another network interface |
| `+` `-` | 100 ms more or less between refreshes |
| `tab` | apps, then temperatures, and back |
| `m` `?` `q` | menu, help, quit |

With `vim_keys` set, `h` `j` `k` `l` move, and help and kill are `H` and `K`. The mouse
belongs to wut in this view; most terminals select text while shift is held.

Different from btop:

- There is no editor for settings. Change them in btop, or in its file.
- What is not known is `–` and not 0.
- Disks show bytes per second. In btop it is bytes per refresh.
- A core has the temperature of its own sensor, or none. btop hands out the sensors in
  order, which is not the same where some cores share one.
- Not there yet: the battery, details of ZFS, and frequencies other than the first core's.
- Linux: the load of an Intel graphics card and what the CPU draws are only told to programs
  with privileges. btop is often installed with some, wut asks for none.

## Apps

`wut -a`, or `tab` from the view of btop: who is responsible, in words.

![wut on a small server: a build and a video encode start and the top line names them, nginx is opened to show its processes, and ffmpeg is stopped after a question](docs/demo.gif)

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
| `tab` | the next view |
| `space` | pause |
| `+` `-` | refresh faster, slower |
| `?` | help |

Most terminals mark pasted text as such. Then it goes into the filter while you are
typing one, and is ignored otherwise. In a terminal that does not, a paste is as many
key presses: `q` in it quits, `t` switches panes, and only stopping is guarded, by that
half second.

A terminal can stay open and yet stop reading, as when the network under an ssh connection
dies. wut waits for it. Asked to end meanwhile, with `kill` or ctrl-c, it does so after three
or four seconds, without waiting any longer.

## Temperatures

In the list of apps, `t` swaps it for a list of parts: CPU, graphics card, drives,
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
- **Memory**: what a process holds itself. Files and libraries that many programs use are
  not in it, so it is less than RSS. On macOS it is the physical footprint, the figure
  Activity Monitor shows. On Linux it is resident memory without files and shared memory.
  File cache counts as available in the machine's total.
- **Memory of forked processes** (Linux): the workers of gunicorn or php-fpm, or Redis while
  it saves, share memory with the process they were forked from until one of them changes it.
  wut divides that between them, so that an app's total is what the app takes. If you stop
  one worker, less than its figure comes back, as the others still use what it shared. How
  much is shared is read again every 3 seconds while they are at work, or less often if they
  are many or very large. In between you see what was read last. wut does this for each
  process together with those that were forked from it. If the forked ones hold less than 16 MB
  together, what they share is not divided but counted in each. An app that is made of many
  such small groups can be shown with a good deal too much.
- **`~`** before a figure of memory (Linux) means that it is not known exactly. Either the
  app is changing: since the last reading processes came, went, grew or shrank by 16 MB or
  more, or that reading differed from the one before by as much. The mark goes when a reading
  finds the app steady. Or the system does not tell how much is shared, as it does only to
  the owner of a process and to root. Then what is shared is counted in each process, and the
  figure is too high. In the table of `wut --once` the `~` is directly before the number, so
  a script that reads numbers has to take it off first.
- **`–`** means unknown: the system will not say, or (Linux) the process was forked and what
  it holds has not been read yet. That takes up to 3 seconds, or longer with very large
  processes: 8 seconds for eight that share 4 GB. It is never shown as 0.
- **`≥`** before the figure of an app means at least that much: the system will not say
  what some of its processes use, and this is the sum of the others. The table of
  `wut --once` has `>=` there, directly before the number, so a script that reads
  numbers has to take it off first. To make room for it, the CPU, GPU, memory and disk
  columns are each one character wider than up to 0.4.0.
- **short-lived processes** (also with `~`) is CPU time that no visible process used:
  programs that started and finished between two refreshes, as in a build. In a
  container it reads **hidden processes**, because there it is mostly the rest
  of the machine.

### Without root

**macOS** will not hand out the usage of other users' processes, WindowServer
included, the usual way. wut reads their CPU time and memory from the accounts the
kernel keeps of every process, as live as those of your own. Their disk use is only
known per service, so where hidden processes share one (the kernel and `launchd`, for
example) it stays unknown.

**Linux** hides the disk use of other users' processes, how much memory they share if
they were forked (see `~` above), and on AMD and Intel also their GPU use. In a
container root may not see these either, unless the container has the `SYS_PTRACE`
capability. The load of the whole GPU is shown for AMD, and for NVIDIA with its own
driver; Intel's needs root. GPU use per app is shown for those two as well, for Intel
with the `i915` driver (not yet `xe`), and on a Raspberry Pi.

## Cost

In the view of btop, 0.14% of one core at a refresh every two seconds. btop itself takes
0.24% for the same on the same screen: Linux, an i9-14900K, 720 processes, 160×45.

With apps, about 2% of one core at 4 refreshes per second and 1% at one, everything
included, with a thousand processes on an M5 Pro under macOS. `top` takes 8% at one per
second. The title line shows what wut is using right now.

Idle processes are read twice a second, or up to four times when something is using CPU
time that the ones being watched do not explain. In the view of btop
on Linux, where refreshes are further apart, it is at least at every other one.

On Linux, how much memory forked processes share is read on a thread of its own. That takes
up to 1% of a core for each app that forks and is at work, or for each such group in it, so
with many of them it adds up: 20 groups of eight busy processes took 2.4% more. While
a process is read, its own requests for memory have to wait: 9 ms for one with 4 GB.

## License

MIT or Apache-2.0, at your choice.
