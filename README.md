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
wut --once                 # one plain-text report, for scripts
```

## Reading it

- The top line is the answer in words: what is under strain, and because of whom.
- One row per *app*. Chrome's forty helpers are one row; `enter` opens it.
  Scripts are named after what they run (`node vite`, not `node`).
- Memory and disk have their own rankings beside the CPU table (or below it
  in a narrow window), so there is no need to re-sort to see them.
- Rows below 1% CPU are idle and ordered by memory.

| Key | |
| --- | --- |
| `↑` `↓` | select; rows hold still while you choose |
| `enter` | open or close an app |
| `x` | stop the selection, after asking |
| `/` | filter by name, arguments, user or pid |
| `c` `m` `d` | rank by CPU, memory, disk |
| `a` | one row per app, or per process |
| `space` | pause |
| `+` `-` | refresh faster, slower |
| `?` | help |

## What the numbers mean

- **CPU**: 100% is one core. Always an average over the last second, however fast the screen refreshes.
- **Memory**: what would come back if the process quit. On macOS that is the
  physical footprint, the figure Activity Monitor shows; on Linux it is
  resident minus shared memory. Neither is RSS, which counts shared libraries
  once per process. File cache counts as available in the machine's total.
- **`–`** means the system will not say. It is never shown as 0.
- **short-lived processes** (`~`) is CPU time that no visible process used:
  programs that started and finished between two refreshes, as in a build. In a
  container it reads **hidden processes**, because there it is mostly the rest
  of the machine.

### Without root

**macOS** hides the usage of other users' processes one by one, WindowServer
included. wut reads their CPU and disk use, live, from the totals the kernel
keeps per service. Where a few hidden processes share one total (the kernel and
`launchd`, for example) it is split in the proportions `top` last saw, and their
disk use stays unknown. Their memory comes from a background `top` every ten
seconds.

**Linux** hides only the disk use of other users' processes. GPU load is shown
where the driver publishes it in `/sys`, which is AMD only.

## Cost

About 2% of one core at 4 refreshes per second and 1% at one, everything
included, with a thousand processes on an M5 Pro under macOS. `top` takes 8% at one per
second. The title line shows what wut is using right now.

Idle processes are read once a second, or twice when something is using CPU time
that the ones being watched do not explain.

## License

MIT or Apache-2.0, at your choice.
