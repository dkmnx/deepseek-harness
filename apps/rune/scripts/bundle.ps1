# Builds the Windows portable bundle with the single-file DSH sidecar.
#
# Prerequisites:
#   - rune CLI: pass -RuneCli, or install `rune` on PATH (built from the pinned rev).
#   - sidecar: run the repo's single-file builder first:
#       pnpm exec tsx scripts/build-exe-for-python-sdk.ts --targets=node24-win-x64 --skip-build --compress=None
#   - app binary: cargo build --release (apps/rune/target/release/dsh-rune.exe)
#
# Signing is a release-environment concern: pass -Sign with WINDOWS_SIGN_* (or WINDOWS_SIGN_CMD) set.
param(
  [string]$RuneCli = "",
  [string]$DistExe = "",
  [string]$Out = (Join-Path $env:TEMP "dsh-rune-bundle"),
  [string]$Formats = "win-dir,win-zip",
  [switch]$Sign
)

$ErrorActionPreference = "Stop"
$app = Split-Path -Parent $PSScriptRoot
$repo = Split-Path -Parent (Split-Path -Parent $app)

if (-not $RuneCli) {
  $RuneCli = (Get-Command rune -ErrorAction SilentlyContinue).Source
  if (-not $RuneCli) { throw "pass -RuneCli or put the rune CLI on PATH (pinned rev 591bc51)" }
}
if (-not $DistExe) { $DistExe = Join-Path $repo "dist-exe" }

$sea = Join-Path $DistExe "deepseek-harness-sdk-runtime-win-x64.exe"
$rg = Join-Path $DistExe "deepseek-harness-sdk-runtime-win-x64-rg.exe"
$res = Join-Path $DistExe "win-x64"
foreach ($path in @($sea, $rg, $res)) {
  if (-not (Test-Path $path)) {
    throw "missing sidecar input: $path (run scripts/build-exe-for-python-sdk.ts --targets=node24-win-x64)"
  }
}
$bin = Join-Path $app "target\release\dsh-rune.exe"
if (-not (Test-Path $bin)) { throw "missing $bin (run cargo build --release in apps/rune)" }

$bundleArgs = @(
  "bundle",
  "--manifest-path", (Join-Path $app "Cargo.toml"),
  "--bin-path", $bin,
  "--name", "DSH Rune",
  "--id", "dev.deepseek.dsh-rune",
  "--version", "0.0.1",
  "--format", $Formats,
  "-o", $Out,
  "--resource", "${sea}:sidecar\deepseek-harness-sdk-runtime-win-x64.exe",
  "--resource", "${rg}:sidecar\deepseek-harness-sdk-runtime-win-x64-rg.exe",
  "--resource", "${res}:sidecar\win-x64"
)
if ($Sign) { $bundleArgs += "--sign" }

& $RuneCli @bundleArgs
if ($LASTEXITCODE -ne 0) { throw "rune bundle failed" }

$receipt = Join-Path $Out "dsh-rune.bundle.json"
if (-not (Test-Path $receipt)) { throw "bundle receipt missing: $receipt" }
Write-Output "bundle written to $Out"
Get-Content $receipt | Select-Object -First 4
