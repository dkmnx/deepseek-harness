# DSH Rune client (Slice 0)

Native Rune face for DeepSeek Harness. This directory holds the Slice 0 work: it compiles the
OpenCode UI crates (`session-view`, `opencode-ui`, `opencode-kernel`, `opencode-kit`) and renders a
DSH-owned transcript through a DSH `TimelineHost` implementation.

It is not a shipped application yet. Transport, session list, composer send, approvals, and the
sidecar come later.

## Build

```sh
cd apps/rune
cargo build --locked
```

The Rune rev is pinned to `591bc516d500b169855c176a50eab40f38c11dec` because the reused crates
inherit it. OpenCode crates are pinned as `git` dependencies at rev
`41cf27661ac641f93ed791face65a9663defc9b3`.

Licenses and copyrights: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Headless check

```sh
cargo run -- --snap slice0.png --scene session
cargo run -- --tree slice0-tree.json --scene session
cargo run -- --list-scenes
pwsh -NoProfile -File scripts/slice0-check.ps1   # builds and asserts the tree
```

Pass requires the `--tree` output to contain the fixture message text; a produced PNG alone is not
evidence.

## Slice 0 evidence

See `docs/slice-0-evidence.md`.
