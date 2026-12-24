# wut

**What is my machine doing, and who is responsible?** One screen, readable at a
glance, no tabs. macOS on Apple Silicon for now.

```sh
cargo run --release        # or: cargo install --path .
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

- **CPU**: 100% is one core. Always an average over the last second , however fast the screen refreshes.
- **Memory**: physical footprint, the figure Activity Monitor shows, not RSS.
  The machine's total is apps + wired + compressed; file cache counts as
  available.
- **`–`** means macOS will not say. It is never shown as 0.
- **short-lived processes** (`~`) is CPU time that no visible process used:
  programs that started and finished between two refreshes, as in a build.

Without root, macOS hides the usage of other users' processes one by one,
WindowServer included. wut reads their CPU and disk use, live, from the totals
the kernel keeps per service. Where a few hidden processes share one total (the
kernel and `launchd`, for example) it is split in the proportions `top` last
saw, and their disk use stays unknown. Their memory comes from a background
`top` every ten seconds.

## Cost

About 3% of one core at 4 refreshes per second and 1% at one, everything
included, with a thousand processes on an M5 Pro. `top` takes 8% at one per
second. The title line shows what wut is using right now.
