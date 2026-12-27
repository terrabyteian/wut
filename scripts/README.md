# Release process

`scripts/release.sh` is the whole process.

## Prerequisites (one-time setup)

```bash
brew install zig gh            # zig cc drives the Linux cross-builds; gh talks to GitHub
cargo install cargo-zigbuild
rustup target add aarch64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
gh auth login                  # if not already authenticated
```

## Cutting a release

```bash
scripts/release.sh 0.2.0
```

From a clean checkout of the default branch that is not behind origin, the
script:

1. Refuses to run if the tag or GitHub release already exists.
2. Bumps `version` in `Cargo.toml` and refreshes `Cargo.lock`.
3. Runs `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`
   (`--skip-checks` bypasses them).
4. Builds darwin-arm64 natively and both Linux targets with `cargo zigbuild`,
   packaging each as `dist/wut-v0.2.0-<os>-<arch>.tar.gz`, then writes
   `dist/SHA256SUMS` covering the three archives (with `sha256sum`, or
   `shasum -a 256` if that is missing) and checks it against them.
5. Only then commits the bump (`chore: bump version to 0.2.0`), creates the
   annotated tag `v0.2.0`, pushes branch + tag, and creates the GitHub
   release with `--generate-notes` and the three archives plus `SHA256SUMS`
   attached.
6. Verifies the release has exactly those four assets.
7. Regenerates `Formula/wut.rb` in the Homebrew tap (`TAP_REPO` in the
   config block) from `SHA256SUMS` and pushes it, so
   `brew install terrabyteian/tap/wut` picks up the new version.

If anything fails before step 5 the version bump is reverted and nothing has
been pushed. Release notes come from commit messages, so write them for a
reader of the changelog.

### In two halves

The same process can be run as two commands, which is what CI does:

```bash
scripts/release.sh --build-only 0.2.0     # steps 1-4; needs no credentials
scripts/release.sh --publish-only 0.2.0   # steps 5-7; needs only git and gh
```

`--build-only` leaves the checkout as it was. Next to the archives and
`SHA256SUMS` it puts the bumped `Cargo.toml` and `Cargo.lock` in `dist/`, and
`COMMIT`, the commit it built from. It looks for an existing tag but not for an
existing GitHub release, which takes a login; `--publish-only` looks for both.

`--publish-only` publishes the archives in `dist/` as they are and builds
nothing. It refuses, before it changes anything outside the checkout, if
`dist/` holds a file too many or too few, if it was built from another commit
than `HEAD`, or if `SHA256SUMS` does not match the archives. It makes the
version bump itself, without cargo, and refuses if the `Cargo.toml` and
`Cargo.lock` in `dist/` are not byte for byte the same.

## Releasing from CI

`.github/workflows/release.yml` runs this same script on GitHub runners, so a
release does not need the maintainer's machine. It is started by hand and
takes the version as input:

```bash
gh workflow run release.yml -f version=0.2.0                  # the real thing
gh workflow run release.yml -f version=0.2.0 -f dry_run=true  # checks + builds only
```

It must be run from the default branch. The bump commit and tag are pushed as
`github-actions[bot]`. The workflow adds nothing to the process. Once the CI
job has passed on all three systems, two jobs run one half of the script each:

| Job | Runs | Credentials |
|-----|------|-------------|
| `build` (macOS) | installs the prerequisites above, `--build-only` | none: a token that can only read, not kept in the checkout |
| `publish` (Linux) | `--publish-only` on the build job's `dist/` | `contents: write` on this repo, and the tap's deploy key |

They are apart because a build runs code from every dependency, and tools
installed on the spot. Any of it could use a credential within its reach to
push to `master` or rewrite the tap. So never give the build job a secret or
write access, and never build, install tools or restore a cache in the publish
job.

A dry run is the build job alone. It refuses a version that is already tagged,
like the real thing.

### If a run fails

First see whether the tag is out: `git ls-remote --tags origin vX.Y.Z` prints a
line if it is. The error does not tell you: a rerun works on the commit the run
started from, so it stops with `local master is behind origin/master — pull
first` both when somebody else pushed and when the run itself pushed the bump.

**The tag is not out:** nothing is published. If the cause was a passing one,
`gh run rerun <id> --failed` picks up where it stopped; the publish job uses the
archives already built, which are kept for 7 days. Two errors need more:

- `local master is behind origin/master`: `master` has moved on since the run
  started. Start a new run.
- `dist/Cargo.lock is not this commit's Cargo.lock with only wut's version
  changed` (or `Cargo.toml`): the build changed more than the version. Compare:
  `gh run download <id> -n dist -D /tmp/dist`, then
  `diff Cargo.lock /tmp/dist/Cargo.lock` at the commit in `/tmp/dist/COMMIT`. If
  a newer cargo rewrote the lockfile, run `cargo update --workspace` with that
  cargo, commit the result to `master` and start a new run. If you cannot
  explain the difference, don't release: something in the build altered it.

**The tag is out:** don't rerun, and don't start a new run for that version
(`tag vX.Y.Z already exists`). What to do depends on what is missing:

| Missing | Recover with |
|---------|--------------|
| the GitHub release | `gh release create vX.Y.Z --verify-tag --title "wut vX.Y.Z" --generate-notes`, then the next row for its assets |
| some or all of its four assets | `git checkout vX.Y.Z`, then `scripts/release.sh --assets-only vX.Y.Z` (see below); it updates the formula too |
| only the formula in the tap | `scripts/release.sh --tap-only vX.Y.Z` |

### Rehearsing a change to the workflow

A dry run never reaches the publish job; only a real release does. So after
changing the workflow or the script:

1. Dry-run the next version, then rerun all of it (`gh run rerun <id>`), to see
   that the artifact can be uploaded a second time.
2. `gh run download <id> -n dist -D /tmp/dist` should give seven files: three
   archives, `SHA256SUMS`, `Cargo.toml`, `Cargo.lock` and `COMMIT`. In there,
   `shasum -a 256 -c SHA256SUMS` should pass.
3. Make the first real release a patch version and watch it. Afterwards
   `git fetch && git show origin/master` should change two version lines and
   nothing else, and the release's `SHA256SUMS` should be what the build job
   printed.

## Homebrew tap

The formula lives in [`terrabyteian/homebrew-tap`](https://github.com/terrabyteian/homebrew-tap)
as `Formula/wut.rb`. It is generated, never hand-edited: it installs the
prebuilt release archives (darwin-arm64, linux-arm64, linux-x86_64), refuses
Intel Macs via `depends_on arch: :arm64`, and its test runs `wut --version`.
The text comes from `update_tap` in `release.sh`; `FORMULA_DESC` in the config
block is its `desc` (keep it under 80 characters, with no leading article and
without the formula name, or `brew audit` complains).

It is pushed as the last step of a release and of `--assets-only` (rebuilt
archives change the hashes), unless the tag is not the latest release: fixing
up an old one never downgrades the formula. If that push fails the GitHub release is
already out; republish just the formula from the release's own `SHA256SUMS`:

```bash
scripts/release.sh --tap-only v0.2.0
```

Locally the push uses your normal git credentials for github.com. In CI the
job token cannot write to another repo, so the publish job pushes over SSH with
a write deploy key on the tap repo; its private half is the
`TAP_DEPLOY_KEY` Actions secret on this repo. To rotate it:

```bash
ssh-keygen -t ed25519 -N '' -f tap_key
gh repo deploy-key add tap_key.pub --repo terrabyteian/homebrew-tap --allow-write --title "wut release workflow"
gh secret set TAP_DEPLOY_KEY --repo terrabyteian/wut < tap_key
rm tap_key tap_key.pub   # then delete the old key under the tap's Settings -> Deploy keys
```

To check a formula change: `brew audit --strict --online --tap terrabyteian/tap`
and `brew reinstall terrabyteian/tap/wut && brew test terrabyteian/tap/wut`.

## Dry run

```bash
scripts/release.sh --dry-run          # checks + builds at the current version
scripts/release.sh --dry-run 0.2.0    # same, exercising the bump; reverted on exit
```

Both leave the archives and `SHA256SUMS` in `dist/` for inspection.

## Re-publishing assets for an existing tag

If a release exists but its archives or checksums are wrong or missing:

```bash
scripts/release.sh --assets-only v0.2.0
```

Rebuilds the three archives, regenerates `SHA256SUMS`, and uploads all four
with `--clobber`. A rebuilt archive never matches the old checksums, so the
two are always replaced together. Does not touch git. Run it from a clean checkout of the tag itself (`git checkout v0.2.0`):
it refuses to build any other commit, since the archives would then not match
the release they are attached to. Combine with `--dry-run` to only rebuild into `dist/`.

## Artifact naming

Asset names are load-bearing: `install.sh` reconstructs
`wut-<tag>-<os>-<arch>.tar.gz` to build its download URL, and fetches
`SHA256SUMS` from the same release. Never rename release assets by hand.

| File | Target |
|------|--------|
| `wut-vX.Y.Z-darwin-arm64.tar.gz` | `aarch64-apple-darwin` |
| `wut-vX.Y.Z-linux-x86_64.tar.gz` | `x86_64-unknown-linux-gnu` |
| `wut-vX.Y.Z-linux-arm64.tar.gz` | `aarch64-unknown-linux-gnu` |
| `SHA256SUMS` | SHA-256 of each archive above, `<hash>  <file>` per line |

Each archive contains the binary plus `LICENSE-MIT` and `LICENSE-APACHE`. No darwin-x86_64 build is
shipped, so Intel Macs are not supported.

## Checksum verification in install.sh

`install.sh` downloads `SHA256SUMS` from the release it is installing and
checks the archive against it before unpacking:

- Checksum file present: the archive must be listed with a matching hash, or
  the install aborts. A present-but-mismatching file is always fatal.
- Any failure fetching it, a missing file included, is fatal.

It hashes with `sha256sum`, falling back to `shasum -a 256`, and aborts if
neither is installed.
