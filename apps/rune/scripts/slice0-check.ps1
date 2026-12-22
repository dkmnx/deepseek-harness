# Acceptance check: build, render, and assert the headless tree.
# Fails non-zero when the fixture text, accessibility subtree, timeline role, or script smoke fails.
param(
  [string]$Out = (Join-Path $env:TEMP "dsh-rune-slice0")
)

$ErrorActionPreference = "Stop"
$app = Split-Path -Parent $PSScriptRoot

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
  $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
  $cargoBin = Join-Path $cargoHome "bin"
  if (Test-Path (Join-Path $cargoBin "cargo.exe")) {
    $env:PATH = "$cargoBin;$env:PATH"
  } else {
    throw "cargo is not on PATH (install the 1.99.1 toolchain)"
  }
}

function Get-TreeNodes($Node, $Acc) {
  if ($null -eq $Node) { return }
  if ($Node -is [System.Management.Automation.PSCustomObject]) {
    $names = $Node.PSObject.Properties.Name
    if ($names -contains "role") { [void]$Acc.Roles.Add([string]$Node.role) }
    if ($names -contains "text") { [void]$Acc.Texts.Add([string]$Node.text) }
    if ($names -contains "name") { [void]$Acc.Texts.Add([string]$Node.name) }
    foreach ($property in $Node.PSObject.Properties) { Get-TreeNodes $property.Value $Acc }
    return
  }
  if ($Node -is [System.Collections.IEnumerable] -and $Node -isnot [string]) {
    foreach ($item in $Node) { Get-TreeNodes $item $Acc }
  }
}

Push-Location $app
try {
  $hostLine = (& rustc -vV) | Where-Object { $_ -like "host:*" }
  # Printed, not asserted: an arm64 Windows runner should still pass.
  Write-Output $hostLine
  Write-Output (& cargo -V)

  New-Item -ItemType Directory -Force -Path $Out | Out-Null
  $png = Join-Path $Out "slice0.png"
  $tree = Join-Path $Out "slice0-tree.json"
  $script = Join-Path $Out "slice0-script.json"
  Remove-Item $png, $tree, $script -ErrorAction SilentlyContinue

  cargo build --locked
  if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

  cargo fmt --check
  if ($LASTEXITCODE -ne 0) { throw "cargo fmt --check failed" }

  cargo clippy --no-deps -- -D warnings
  if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed" }

  $exe = Join-Path $app "target\debug\dsh-rune.exe"
  if (-not (Test-Path $exe)) { throw "binary missing at $exe" }

  $scenes = & $exe --list-scenes
  if ($LASTEXITCODE -ne 0) { throw "list-scenes failed" }
  if (($scenes | Out-String) -notmatch "session") { throw "scene 'session' is not listed" }

  & $exe --snap $png --scene session
  if ($LASTEXITCODE -ne 0) { throw "snap failed" }
  if (-not (Test-Path $png) -or (Get-Item $png).Length -le 0) { throw "snap wrote no image" }

  & $exe --tree $tree --scene session
  if ($LASTEXITCODE -ne 0) { throw "tree failed" }
  if (-not (Test-Path $tree) -or (Get-Item $tree).Length -le 0) { throw "tree wrote no file" }

  # Flag-acceptance smoke: an empty event list proves `--script` is accepted and the app still
  # renders. Input replay is covered separately.
  '{"events":[]}' | Set-Content -Path $script -NoNewline
  & $exe --script $script --scene session
  if ($LASTEXITCODE -ne 0) { throw "script smoke failed" }

  $raw = Get-Content $tree -Raw
  if ($raw -notmatch "Refactor the gateway retry loop") { throw "fixture user text missing from tree" }
  if ($raw -notmatch "ConnectionController") { throw "fixture assistant text missing from tree" }

  $json = $raw | ConvertFrom-Json
  if ($null -eq $json.accessibility) { throw "accessibility subtree is missing" }
  $acc = [pscustomobject]@{ Roles = [System.Collections.Generic.HashSet[string]]::new(); Texts = [System.Collections.Generic.HashSet[string]]::new() }
  Get-TreeNodes $json.accessibility $acc
  if ($acc.Roles.Count -eq 0) { throw "accessibility subtree has no roles" }
  if (-not $acc.Roles.Contains("scroll-view")) { throw "timeline scroll-view role missing" }
  if (-not ($acc.Texts | Where-Object { $_ -like "*ConnectionController*" })) {
    throw "fixture assistant text missing from accessibility nodes"
  }

  Write-Output "PASS slice0: build, snap, tree, script, fixture text, accessibility, timeline role"
  Write-Output "artifacts: $Out"
}
finally {
  Pop-Location
}
