# Third-party notices

This directory reuses OpenCode desktop UI crates and Rune through pinned dependencies.

## Rune

Reused by the current build: `rune`, `rune-kit-core` (manifest name `rune-kit`), `rune-knobs`,
`rune-theme-opencode`, plus their `rune-*` dependencies.

- Upstream: https://github.com/anomalyco/rune
- Rev: `591bc516d500b169855c176a50eab40f38c11dec`; every crate from this repository shares that rev
- Copyright (c) 2026 Anomaly
- License: MIT (text below)

## OpenCode desktop crates

Reused by the current build: `session-view`, `opencode-ui`, `opencode-kernel`, `opencode-kit`,
`opencode-runtime`, `rune-parts`, `net-trust`, `browser-policy`, `harness-log`, `opencode-i18n`.
Planned for later: `opencode-feature-panels` (split panes), `opencode-code-view` /
`opencode-pickers` (P1).

- Upstream: https://github.com/anomalyco/opencode (`packages/desktop/`)
- Rev: `41cf27661ac641f93ed791face65a9663defc9b3`; every crate from this repository shares that rev
- Copyright (c) 2026 Anomaly
- The repository root license also carries: Copyright (c) 2025 opencode
- License: MIT (text below)

## MIT License

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
