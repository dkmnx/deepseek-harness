# Slice 4 evidence

Exit criteria: a signed bundle runs P0–P1; sidecar port/token handoff verified per §7 before
packaging; split panes via reused `opencode-feature-panels` (`PanelsHost`) and code/diff views via
`opencode-code-view` where P1 needs them.

Status: **sidecar, sidecar-driven host, `rune bundle`, and the P1 panels foundation with a
subagent panel are done and verified; the remaining P1 views are tracked in the plan's Appendix L.**

## Sidecar verification (plan §7)

Measured against the built CLI `node apps/cli/lib/bin.js web --port 0 --host 127.0.0.1 --no-open`:

| Question     | Result                                                                            |
| ------------ | --------------------------------------------------------------------------------- |
| Startup line | Exactly one stdout line `dsh web: http://127.0.0.1:<os port>/?token=<43 chars>`   |
| Timing       | Line at ~25 s on a fresh home; first successful `$events` ready probe at ~29–35 s |
| Token        | Rotates on every launch; never present in stderr                                  |
| stderr       | ~2.6 KB of non-fatal CUA native-build warnings, no token; drained and discarded   |
| Restart      | Boots in the same home after a forced kill                                        |

The single-file SEA runtime built from the repo's own
`scripts/build-exe-for-python-sdk.ts --targets=node24-win-x64 --skip-build --compress=None` booted
in **8.3 s**: `dist-exe/deepseek-harness-sdk-runtime-win-x64.exe` (288.8 MB), `-rg.exe` (5.2 MB), and
`win-x64/downloads.json` (all gitignored).

`pnpm deploy` was measured and rejected: 645 MB, exit 1 with `ERR_PNPM_IGNORED_BUILDS`, needs
`forceLegacyDeploy` in `pnpm-workspace.yaml` (out of scope), and the partial tree failed to boot.

## Delivered

| Item            | Where                                                                                                                                                                                                                                                      |
| --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Sidecar module  | `src/sidecar.rs`: locate (`DSH_SIDECAR`, beside the binary, `sidecar/`), spawn with `--port 0 --host 127.0.0.1 --no-open`, redacting `Debug` startup value, startup-line parser, credential store write keyed by origin, stderr drain, kill on drop        |
| Host wiring     | `DshState::start` prefers an explicit host/token; otherwise it starts the located sidecar. The parsed origin and token start the existing transport worker, so readiness is the first `$events` `ready` frame and the pre-ready retry loop stays in charge |
| Diagnostics     | `--sidecar-probe [<path>]` starts the sidecar, polls until Ready + Sessions, prints `sessionsLoaded`, `sessions`, and `conn`, and stops the sidecar                                                                                                        |
| Bundle script   | `scripts/bundle.ps1` runs `rune bundle --format win-dir,win-zip --bin-path target/release/dsh-rune.exe` with the sidecar trio as `sidecar/` resources                                                                                                      |

## Proof

- `cargo test` → **66 passed** (adds four sidecar tests: startup-line parse, unrelated lines and
  missing token ignored, fake-sidecar spawn, spawn failure).
- `cargo fmt --check`, `cargo clippy --no-deps -- -D warnings` clean.
- `scripts/check.ps1` → `PASS rune-client: build, tests, list, filtered, timeline, live, composer,
  dock, auth, accessibility`.
- Sidecar probe against the SEA exe: `{"sessionsLoaded":true,"sessions":0,"conn":"Connected",
  "error":""}` in 10.3 s; the child is terminated on drop (no leftover process).
- Token storage: `cmdkey /list` shows the `dsh-rune-sidecar` generic credential.
- Bundle: `rune bundle` (rune CLI built from the pinned rev) produced `win-dir` + a 125,249,266-byte
  `win-zip` (sha256 `f7ef7b407c3…`, identical on a second run) and a receipt; layout is
  `dsh-rune.exe` (84.7 MB) + `sidecar/{deepseek-harness-sdk-runtime-win-x64.exe, -rg.exe, win-x64/downloads.json}`.
- Bundled binary: `dsh-rune-windows-x86_64/dsh-rune.exe --sidecar-probe` auto-located the sidecar,
  returned `{"sessionsLoaded":true,"sessions":0,"conn":"Connected","error":""}` in 11.9 s, and left
  no sidecar process behind.

## P1 panels foundation

`opencode-feature-panels` (pinned git rev) is a dependency; `DshState` implements `opencode_kernel::AppEnv` and `PanelsHost` with the reused side region, the side toggle, and one DSH panel:

- Plugin `dsh-subagents` lists the direct child Sessions of the routed Session (`parentSessionId`), badges their count, and renders pressable rows that select the child.
- Selecting a parent Session opens the tab automatically; the panel also appears through the reused toggle.
- `side` is a `rune::Tracked<SideState>`, so the panels crate's resolved-region cache invalidates when a tab is placed; a plain field left the first empty resolution cached and the strip at zero width.
- Scene `subagents` asserts the tab, the panel body key, and the child row.

`cargo test` now covers 67 cases (the added host test pins tab placement and the resolved entry).

## Limits

- The bundle receipt records `"signed": false` on this machine: `signtool` is present but no code
  signing certificate exists in `CurrentUser\My`. Release signing needs `WINDOWS_SIGN_*` (or
  `WINDOWS_SIGN_CMD`) and `scripts/bundle.ps1 -Sign`.
- P1 views (settings, model selection, permission presets, workspace changes/diff, file actions,
  jobs, goals/plan, subagent tree, split panes) are not implemented yet; see plan Appendix L.
