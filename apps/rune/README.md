# DSH Rune client

Native Rune face for DeepSeek Harness. It connects to a running `dsh web` host, lists sessions with
a local filter, follows a selected session through a live assistant fold, renders the reused
OpenCode timeline and composer, and answers approvals and questions through the reused dock. The
sidecar and P1 views come later.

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
the receipt and `accepted`.

## Headless check

```sh
cargo run -- --snap list.png --scene list
cargo run -- --tree list-tree.json --scene list
cargo run -- --list-scenes
pwsh -NoProfile -File scripts/check.ps1   # builds and asserts the tree
```

Scenes: `list` (session rows), `filtered` (a filter query), `session` (the scaffold timeline
fixture with the composer), `live` (a fixture follow snapshot plus a live chunk replayed through
the fold), `tools` (a finished tool call card), `approval` and `question` (the dock faces), and
`auth` (missing token). Pass requires the `--tree` output to contain the expected text, keys, and
roles; a produced PNG alone is not evidence.

## Evidence

- [Slice 0](docs/slice-0-evidence.md)
- [Slice 1](docs/slice-1-evidence.md)
- [Slice 2](docs/slice-2-evidence.md)
- [Slice 3](docs/slice-3-evidence.md)
- [Wire endpoints](docs/wire-endpoints.md)
- [CI job](docs/ci-job.md)
