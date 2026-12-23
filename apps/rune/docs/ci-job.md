# Slice 0 CI registration decision

The Rune crate is outside pnpm's workspace, so no pre-existing gate saw it. AC 1 requires a named
job that builds and tests it.

Decision:

- Job: `windows-rune` in `.github/workflows/ci-windows.yml`, named
  `windows rune / build & reuse check`; it is in `windows-checks-passed`'s `needs`.
- Runner: the same Windows failover expression as `windows-build` (Blacksmith 16 vCPU, the
  self-hosted pool, or `dsh-windows-2025-16core`), under native `pwsh`.
- Toolchain: `dtolnay/rust-toolchain@1.99.1` with `components: clippy,rustfmt`, plus
  `Swatinem/rust-cache@v2` scoped to `apps/rune`.
- Command: `pwsh -NoProfile -File scripts/check.ps1`, which runs `cargo build --locked`,
  `cargo test`, `cargo fmt --check`, `cargo clippy --no-deps -- -D warnings`, then renders and
  asserts the `list`, `filtered`, `session`, `live`, `tools`, `approval`, `question`, and `auth`
  scenes and runs a `--script` smoke.
- Concurrency budget: the job adds one Windows worker lane, so the documented PR ceiling rises from
  21 to 22 in `scripts/ci-workflow.spec.ts` (title, both `toBeLessThanOrEqual` assertions, the
  blocking list, and the aggregate `needs` list). The implemented Agent Note
  `.agents/notes/implemented/process/2026-12-02-pr-ci-job-concurrency.md` and its `.zh.md` pair carry
  the same fact, and the pair's `.i18n.yaml` record is regenerated. That spec and note update are
  part of this registration.
- Vendor gate: `apps/rune/vendor/` does not exist. A future vendored crate must pass
  `scripts/verify-repository-references.ts` unless that script's exclusion list is extended; no
  exclusion is added now.
