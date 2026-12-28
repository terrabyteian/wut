---
name: release
description: Ship the current work on wut end to end - verify, commit, PR, merge once green, release a new version, update the docs site, and upgrade the local install.
argument-hint: "[X.Y.Z]"
disable-model-invocation: true
---

# Shipping a wut release

Calling this skill is the user's go-ahead for every step below: commit, push,
merge, release and publish the site. Don't stop to ask between steps. Do stop,
and say where things stand, if a check fails for a reason you can't fix in the
change itself, or if the working tree holds changes you can't account for.

If a step is already done (the PR is open, the change is merged), start from the
next one. With nothing unmerged, release what is on `master` since the last tag.
If that is nothing either, say so and stop.

## 1. Check the change

- `git fetch`, then `git status` and `git diff`. Work from an up-to-date
  `master`. Commit only what belongs to the change.
- `README.md` and `AGENTS.md` must match it.
- Run the three gates: `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, `cargo test`. CI repeats them on macOS and both Linux
  architectures.
- If the screen changed, run wut in a real terminal and look at it, wide and at
  80x24. If a number changed, compare it with a second source; `AGENTS.md` says
  how.

## 2. PR and merge

- Branch as `feat/…`, `fix/…` or `docs/…`. Commit with a conventional prefix,
  written for a changelog reader: release notes are generated from it.
- The PR body says what changed for a user, then has a `## Testing` section with
  what was run and what was not covered.
- Wait with `gh pr checks <n> --watch --fail-fast`. CI skips a PR that only
  touches `**.md`, so there "no checks reported" is
  expected. For any other PR it means that CI has not started yet.
- Merge with `gh pr merge <n> --delete-branch`: `--squash` for one commit,
  `--rebase` to keep several. No merge commits; the history is linear.
- Update the local `master` with `git pull --ff-only`.

## 3. Release

- **Version:** the argument if there is one. Otherwise patch for fixes and docs,
  minor for a new command, flag, key or changed behaviour. Before 1.0 a breaking
  change is a minor too. Say which you chose and why.
- Start it from `master` with `gh workflow run release.yml -f version=X.Y.Z`,
  find the run with `gh run list --workflow release.yml --limit 1`, and follow it
  with `gh run watch <id> --exit-status` in the background. It checks, builds
  (`build`), then publishes (`publish`), in 5 to 6 minutes; write the site
  changes meanwhile.
- If it fails, look at how far it got before doing anything: `scripts/README.md`
  says how to recover. Nothing is out until the `publish` job has pushed the tag.
  Never start a second release over a pushed tag.
- Then `git pull --ff-only --tags`, and check that `gh release view vX.Y.Z` lists
  the three archives and `SHA256SUMS`.

## 4. Docs site

The site is `terrabyteian/terrabyteian.github.io`, normally checked out beside
this repo as `../terrabyteian.github.io`; clone it to a temporary directory if it
is not there. Pull first. If the checkout has changes that aren't yours, use a
fresh clone and leave it alone.

- Add the version at the top of `docs/wut/changelog.md`, in the form of the
  entries below it. Write what users notice, not what the commits did. The
  version shown on the site comes from this entry.
- Update every page that the change makes wrong or incomplete, not just the
  changelog. Search `docs/wut/` for the commands, keys and behaviour involved.
- If the screen changed, re-record the demo; the site's README says how.
- `uv run zensical build` must pass.
- **Push only once the GitHub release exists**, or the site advertises a version
  nobody can install. Commit as `docs: publish wut vX.Y.Z changelog and …` on
  `main`; pushing deploys. Watch the Pages run, then check that the live
  changelog has the new version.

## 5. Local install

- `which wut` shows where it comes from. For Homebrew: `brew update`, then
  `brew upgrade terrabyteian/tap/wut`. Otherwise use the way it was installed.
- `wut --version` must print the new version.
- A wut that is already open keeps running the old one. Don't close it; tell the
  user to restart it.

## Report

Give links to the PR, the release and the changelog, the version now installed,
and anything skipped or left for the user.
