# DSH Rune client

Native Rune face for DeepSeek Harness. It connects to a running `dsh web` host, lists sessions with
a local filter, follows a selected session through a live assistant fold, renders the reused
OpenCode timeline and composer, and answers approvals and questions through the reused dock. A
bundled single-file sidecar starts automatically when no host is provisioned. P1 views come later.

## Build

```sh
cd apps/rune
cargo build --locked
```

The Rune rev is pinned to `591bc516d500b169855c176a50eab40f38c11dec` because the reused crates
inherit it. OpenCode crates are pinned as `git` dependencies at rev
`41cf27661ac641f93ed791face65a9663defc9b3`.

Licenses and copyrights: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Run

Start the host (`pnpm dsh web`) and pass its printed token:

```sh
$env:DSH_TOKEN = "<token from the dsh web startup line>"
cargo run
```

Options: `--host <url>` (default `http://127.0.0.1:3080`) or `DSH_HOST`, and `--token-stdin` to
read one token line from stdin. There is no `--token` flag; a token in argv would leak into process
listings and shell history.

Diagnostics: `cargo run -- --sessions` connects once, prints the session list as JSON, and exits.
`cargo run -- --follow <sessionId>` opens the event generation and then one `session/follow`
stream, prints the snapshot cursor, event type counts, and the adapter's message, part, and dropped
counts, and exits. `cargo run -- --create <cwd>` prints a new session id, and
`cargo run -- --send <sessionId> <text>` uploads a small file and sends a prompt with it, printing
the receipt and `accepted`. `cargo run -- --sidecar-probe [<path>]` starts a sidecar (the given path,
`DSH_SIDECAR`, or the executable beside the binary), waits for the first session list, prints
whether it loaded, and stops the child. `cargo run -- --jobs-probe <sessionId>` opens `job/list`
and prints the row count from the first frame. `cargo run -- --settings-probe` prints the settings
namespaces and whether the profile is writable, and
`cargo run -- --settings-write-probe <ns> <json>` merges one patch and prints the new revision. `cargo run -- --changes-probe <sessionId>` reads the latest `workspace/changes` event and prints the summary totals, file count, and first comparison shape.

## Sidecar

When neither `DSH_TOKEN` nor `--host` is supplied, the app looks for the single-file host runtime
(`deepseek-harness-sdk-runtime-<platform>-<arch>[.exe]`) beside its own executable or under
`sidecar/`, and honours `DSH_SIDECAR`. It runs `web --port 0 --host 127.0.0.1 --no-open`, parses the
one `dsh web: <url>?token=…` stdout line, stores the token in the OS credential store under
`dsh-rune-sidecar` keyed by origin, and starts on the parsed origin. The line is never logged, and
closing the app terminates the child. Build the runtime with the repository's single-file builder;
`scripts/bundle.ps1` packages it with the app.

## Headless check

```sh
cargo run -- --snap list.png --scene list
cargo run -- --tree list-tree.json --scene list
cargo run -- --list-scenes
pwsh -NoProfile -File scripts/check.ps1   # builds and asserts the tree
```

## Bundle

Build the single-file sidecar with the repository's `scripts/build-exe-for-python-sdk.ts`, then run
`pwsh -NoProfile -File scripts/bundle.ps1 -RuneCli <rune.exe>`. It packages `target/release/dsh-rune.exe`
with `sidecar/`, writes a portable directory plus a zip, and prints the receipt. Add `-Sign` with
`WINDOWS_SIGN_*` set for a signed release build.

## Headless scenes

Scenes: `list` (session rows), `filtered` (a filter query), `session` (the scaffold timeline
fixture with the composer), `live` (a fixture follow snapshot plus a live chunk replayed through
the fold), `tools` (a finished tool call card), `subagents`, `jobs`, `changes`, and `settings` (the reused side
panel with a child Session, background jobs, a turn's changed files, and the settings namespaces), `approval` and `question` (the dock faces), and `auth` (missing
token). Pass requires the `--tree` output to contain the expected text, keys, and
roles; a produced PNG alone is not evidence.

## Evidence

- [Slice 0](docs/slice-0-evidence.md)
- [Slice 1](docs/slice-1-evidence.md)
- [Slice 2](docs/slice-2-evidence.md)
- [Slice 3](docs/slice-3-evidence.md)
- [Slice 4](docs/slice-4-evidence.md)
- [Wire endpoints](docs/wire-endpoints.md)
- [CI job](docs/ci-job.md)
