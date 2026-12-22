# Slice 0 evidence

Status: **passed** on `x86_64-pc-windows-msvc` (2026-12-22).

## Pin set

| Item     | Value                                                                                                             |
| -------- | ----------------------------------------------------------------------------------------------------------------- |
| Rust     | `1.99.1` (`rust-toolchain.toml`; `x86_64-pc-windows-msvc`)                                                        |
| Rune     | `591bc516d500b169855c176a50eab40f38c11dec` (git)                                                                  |
| OpenCode | `41cf27661ac641f93ed791face65a9663defc9b3` (git)                                                                  |
| Manifest | `Cargo.toml`; `Cargo.lock` records `git+https://github.com/anomalyco/opencode?rev=41cf…` for all 11 reused crates |

## Review findings fixed

1. **Path dependencies (C1).** All four OpenCode crates are `git` dependencies at the pinned rev;
   `Cargo.lock` records the source for each, so the build is reproducible and the CI job can run it.
2. **`net-trust` needs the rustls `ring` feature.** `crates/net-trust/src/lib.rs` calls
   `rustls::crypto::ring::default_provider()` while its manifest declares rustls with
   `default-features = false, features = ["std"]`. OpenCode enables `ring` by unification, so the
   root adds `rustls = { version = "0.23", default-features = false, features = ["ring", "std"] }`.
   No upstream source is patched. The provider is deprecated upstream; replacing it belongs to the
   packaging work.
3. **The theme does not bundle `OpenMono`.** `AppSpec::families` uses
   `rune_theme_opencode::FAMILIES` (`("Inter", "IBM Plex Mono")`).
4. **Fixture drift was silent.** Every `Transcript::apply` result is asserted, and the execution
   event carries `executionEventID`, so a dropped event fails instead of shrinking the transcript.
5. **P0 API checks were missing.** `src/p0_apis.rs` compile-checks `LiveText`, `text_input` +
   `on_submit`, `virtual_rows`, `rune::credentials`, and `rune::prefs`; the check adds a `--script`
   smoke.
6. **CI was only a note.** `windows-rune` is installed in `.github/workflows/ci-windows.yml` and is
   part of `windows-checks-passed`.

## Build

```text
cd apps/rune
cargo build --locked
Finished `dev` profile [unoptimized] target(s) in 24.27s
```

This is a warm rebuild after the git fetch resolved 11 OpenCode crates at `41cf2766…` and rewrote
`Cargo.lock`; the cold compile of those crates is part of the same run. The latest run finished in
28.89s. The reused crates then
compiled unchanged from source (`session-view`, `opencode-ui`, `opencode-kernel`, `opencode-kit`,
`opencode-runtime`, `rune-parts`, `net-trust`, `browser-policy`, `harness-log`, `opencode-i18n`).
Upstream warnings only (`net-trust` deprecated `ring` provider; `session-view` private-interface
warning).

## Acceptance check

```text
pwsh -NoProfile -File scripts/slice0-check.ps1
PASS slice0: build, snap, tree, script, fixture text, accessibility, timeline role
```

The script prints the host triple and cargo version, runs `cargo build --locked`, `cargo fmt --check`,
`cargo clippy --no-deps -- -D warnings`, `--list-scenes`, `--snap`, `--tree`, and a `--script` smoke,
then parses the tree and fails when the fixture text, the accessibility subtree, or the timeline
`scroll-view` role is missing. The assistant fixture text is asserted through accessibility node
`name`/`text` values, not only the raw document. `cargo fmt --check` and clippy pass for this crate.

The `--script` step is a flag-acceptance smoke (an empty event list); it proves the app accepts the
script flag and still renders, not that input replay works. The composer work covers input replay.
The host triple is printed, not asserted, so an arm64 Windows runner can still pass.

`--tree` assertions:

| Check                                                 | Result                |
| ----------------------------------------------------- | --------------------- |
| Fixture user text ("Refactor the gateway retry loop") | present               |
| Fixture assistant text ("ConnectionController")       | present               |
| Accessibility subtree                                 | present with roles    |
| Timeline role                                         | `scroll-view` present |

Artifacts (generated, not committed): `%TEMP%\dsh-rune-slice0\slice0.png`, `slice0-tree.json`.

## CI

`windows-rune` (`windows rune / build & reuse check`) runs on the Windows failover runner
under `pwsh`, with `dtolnay/rust-toolchain@1.99.1` plus `clippy,rustfmt` components and
`Swatinem/rust-cache@v2`, and is required by `windows-checks-passed`. The job adds one Windows worker
lane, so `scripts/ci-workflow.spec.ts` raises the PR ceiling from 21 to 22 and lists the job in the
blocking and aggregate needs (the spec is part of this registration). Decision record:
`docs/ci-job.md`.

## Deferred work

- `dock::permission::sync`, `dock::question::poll`, `dock::morph`, and `dock::question_key`.
- `session_view::forget_sessions` and `opencode_kit::model::retain_user_messages` teardown, once
  sessions can be removed.
- The baseline builder (`Vec<Message>` for `Transcript::new`/`merge_from`).
