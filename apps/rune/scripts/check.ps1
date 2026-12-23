# Acceptance check: build, render the session list and timeline, and assert the headless trees.
# Fails non-zero when a scene, assertion, or test fails.
param(
  [string]$Out = (Join-Path $env:TEMP "dsh-rune-check")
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
    if ($names -contains "key" -and $Node.key) { [void]$Acc.Keys.Add([string]$Node.key) }
    foreach ($property in $Node.PSObject.Properties) { Get-TreeNodes $property.Value $Acc }
    return
  }
  if ($Node -is [System.Collections.IEnumerable] -and $Node -isnot [string]) {
    foreach ($item in $Node) { Get-TreeNodes $item $Acc }
  }
}

function Read-Tree($Path) {
  if (-not (Test-Path $Path) -or (Get-Item $Path).Length -le 0) { throw "tree missing: $Path" }
  $raw = Get-Content $Path -Raw
  $json = $raw | ConvertFrom-Json
  if ($null -eq $json.accessibility) { throw "accessibility subtree is missing: $Path" }
  $acc = [pscustomobject]@{
    Roles = [System.Collections.Generic.HashSet[string]]::new()
    Texts = [System.Collections.Generic.HashSet[string]]::new()
    Keys = [System.Collections.Generic.HashSet[string]]::new()
  }
  Get-TreeNodes $json.accessibility $acc
  if ($acc.Roles.Count -eq 0) { throw "accessibility subtree has no roles: $Path" }
  [pscustomobject]@{ Raw = $raw; Roles = $acc.Roles; Texts = $acc.Texts; Keys = $acc.Keys }
}

Push-Location $app
try {
  $hostLine = (& rustc -vV) | Where-Object { $_ -like "host:*" }
  # Printed, not asserted: an arm64 Windows runner should still pass.
  Write-Output $hostLine
  Write-Output (& cargo -V)

  New-Item -ItemType Directory -Force -Path $Out | Out-Null
  $listPng = Join-Path $Out "list.png"
  $listTree = Join-Path $Out "list-tree.json"
  $sessionPng = Join-Path $Out "session.png"
  $sessionTree = Join-Path $Out "session-tree.json"
  $authTree = Join-Path $Out "auth-tree.json"
  $filteredTree = Join-Path $Out "filtered-tree.json"
  $liveTree = Join-Path $Out "live-tree.json"
  $approvalTree = Join-Path $Out "approval-tree.json"
  $questionTree = Join-Path $Out "question-tree.json"
  $toolsTree = Join-Path $Out "tools-tree.json"
  $subagentsTree = Join-Path $Out "subagents-tree.json"
  $jobsTree = Join-Path $Out "jobs-tree.json"
  $settingsTree = Join-Path $Out "settings-tree.json"
  $settingsEditTree = Join-Path $Out "settings-edit-tree.json"
  $changesTree = Join-Path $Out "changes-tree.json"
  $script = Join-Path $Out "script.json"
  Remove-Item $listPng, $listTree, $filteredTree, $sessionPng, $sessionTree, $authTree, $liveTree, $approvalTree, $questionTree, $toolsTree, $subagentsTree, $jobsTree, $settingsTree, $settingsEditTree, $changesTree, $script -ErrorAction SilentlyContinue

  cargo build --locked
  if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

  cargo test
  if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }

  cargo fmt --check
  if ($LASTEXITCODE -ne 0) { throw "cargo fmt --check failed" }

  cargo clippy --no-deps -- -D warnings
  if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed" }

  $exe = Join-Path $app "target\debug\dsh-rune.exe"
  if (-not (Test-Path $exe)) { throw "binary missing at $exe" }

  $scenes = (& $exe --list-scenes) | Out-String
  if ($LASTEXITCODE -ne 0) { throw "list-scenes failed" }
  foreach ($scene in @("list", "session", "live", "filtered", "auth", "tools", "subagents", "jobs", "changes", "settings", "settings-edit", "approval", "question")) {
    if ($scenes -notmatch "(?m)^\s*$scene\s*$") { throw "scene '$scene' is not listed" }
  }

  & $exe --snap $listPng --scene list
  if ($LASTEXITCODE -ne 0) { throw "list snap failed" }
  if (-not (Test-Path $listPng) -or (Get-Item $listPng).Length -le 0) { throw "list snap wrote no image" }
  & $exe --tree $listTree --scene list
  if ($LASTEXITCODE -ne 0) { throw "list tree failed" }
  $list = Read-Tree $listTree
  if ($list.Raw -notmatch "Sessions") { throw "session list heading missing from tree" }
  if (-not ($list.Texts | Where-Object { $_ -like "*fixture*" })) { throw "fixture rows missing from the list tree" }

  & $exe --tree $filteredTree --scene filtered
  if ($LASTEXITCODE -ne 0) { throw "filtered tree failed" }
  $filtered = Read-Tree $filteredTree
  if (-not ($filtered.Texts | Where-Object { $_ -like "*alpha*" })) { throw "filtered row missing" }
  if ($filtered.Texts | Where-Object { $_ -like "*beta*" }) { throw "filter did not hide the beta row" }

  & $exe --snap $sessionPng --scene session
  if ($LASTEXITCODE -ne 0) { throw "session snap failed" }
  & $exe --tree $sessionTree --scene session
  if ($LASTEXITCODE -ne 0) { throw "session tree failed" }
  $session = Read-Tree $sessionTree
  if ($session.Raw -notmatch "Refactor the gateway retry loop") { throw "timeline prompt missing" }
  if (-not ($session.Texts | Where-Object { $_ -like "*ConnectionController*" })) {
    throw "timeline assistant text missing from accessibility nodes"
  }
  if (-not $session.Roles.Contains("scroll-view")) { throw "timeline scroll-view role missing" }
  if (-not $session.Keys.Contains("composer")) { throw "composer missing from the session tree" }
  if (-not $session.Keys.Contains("submit")) { throw "composer submit missing from the session tree" }

  & $exe --tree $liveTree --scene live
  if ($LASTEXITCODE -ne 0) { throw "live tree failed" }
  $live = Read-Tree $liveTree
  if ($live.Raw -notmatch "Explain the retry backoff") { throw "live prompt missing" }
  if (-not ($live.Texts | Where-Object { $_ -like "*Only a revoked cookie halts*" })) {
    throw "streamed assistant text missing from the live tree"
  }
  if (-not $live.Roles.Contains("scroll-view")) { throw "live timeline scroll-view role missing" }

  & $exe --tree $changesTree --scene changes
  if ($LASTEXITCODE -ne 0) { throw "changes tree failed" }
  $changes = Read-Tree $changesTree
  if (-not ($changes.Texts | Where-Object { $_ -like "*Turn 2*" })) { throw "changes turn header missing" }
  if (-not ($changes.Texts | Where-Object { $_ -like "*src/main.rs*" })) { throw "changed file row missing" }
  if (-not ($changes.Texts | Where-Object { $_ -like "*+let jitter = true*" })) { throw "changed file diff missing" }
  if (-not $changes.Keys.Contains("changes-diff")) { throw "changes diff panel missing" }

  & $exe --tree $settingsTree --scene settings
  if ($LASTEXITCODE -ne 0) { throw "settings tree failed" }
  $settings = Read-Tree $settingsTree
  if (-not ($settings.Texts | Where-Object { $_ -like "*agent-default-model*" })) { throw "settings namespace missing" }
  if (-not ($settings.Texts | Where-Object { $_ -like "*deepseek-chat*" })) { throw "settings value missing" }
  if (-not $settings.Keys.Contains("settings-ns-connection")) { throw "settings row missing" }
  if (-not $settings.Keys.Contains("settings-value")) { throw "settings value panel missing" }

  & $exe --tree $settingsEditTree --scene settings-edit
  if ($LASTEXITCODE -ne 0) { throw "settings-edit tree failed" }
  $edit = Read-Tree $settingsEditTree
  if (-not $edit.Keys.Contains("settings-edit")) { throw "settings editor missing" }
  if (-not $edit.Keys.Contains("settings-save")) { throw "settings save action missing" }
  if (-not $edit.Keys.Contains("settings-cancel")) { throw "settings cancel action missing" }
  if (-not ($edit.Texts | Where-Object { $_ -like "*Save*" })) { throw "settings save label missing" }

  & $exe --tree $jobsTree --scene jobs
  if ($LASTEXITCODE -ne 0) { throw "jobs tree failed" }
  $jobs = Read-Tree $jobsTree
  if (-not ($jobs.Texts | Where-Object { $_ -like "*Jobs*" })) { throw "jobs tab missing" }
  if (-not ($jobs.Texts | Where-Object { $_ -like "*cargo test*" })) { throw "running job row missing" }
  if (-not ($jobs.Texts | Where-Object { $_ -like "*exit 0*" })) { throw "settled job state missing" }
  if (-not $jobs.Keys.Contains("dsh-jobs-ses_alpha_fixture")) { throw "jobs panel body missing" }
  if (-not $jobs.Keys.Contains("kill-bash-1")) { throw "job stop action missing" }

  & $exe --tree $subagentsTree --scene subagents
  if ($LASTEXITCODE -ne 0) { throw "subagents tree failed" }
  $subagents = Read-Tree $subagentsTree
  if (-not ($subagents.Texts | Where-Object { $_ -like "*Subagents*" })) { throw "subagent tab missing" }
  if (-not $subagents.Keys.Contains("dsh-subagents-ses_alpha_fixture")) { throw "subagent panel body missing" }
  if (-not $subagents.Keys.Contains("ses_child_fixture")) { throw "subagent row missing" }

  & $exe --tree $toolsTree --scene tools
  if ($LASTEXITCODE -ne 0) { throw "tools tree failed" }
  $tools = Read-Tree $toolsTree
  if (-not ($tools.Texts | Where-Object { $_ -like "*Ran 1 command*" })) { throw "tool card summary missing" }
  if (-not ($tools.Texts | Where-Object { $_ -like "*Running the tests now*" })) { throw "tool turn text missing" }

  & $exe --tree $approvalTree --scene approval
  if ($LASTEXITCODE -ne 0) { throw "approval tree failed" }
  $approval = Read-Tree $approvalTree
  if (-not ($approval.Texts | Where-Object { $_ -like "*Allow once*" })) { throw "approval dock missing Allow once" }
  if (-not ($approval.Texts | Where-Object { $_ -like "*Run the test suite*" })) { throw "approval dock missing the request reason" }
  if (-not ($approval.Texts | Where-Object { $_ -like "*Request 1 of 1*" })) { throw "pending counter missing" }
  if (-not $approval.Keys.Contains("dsh-delegate")) { throw "delegate action missing" }

  & $exe --tree $questionTree --scene question
  if ($LASTEXITCODE -ne 0) { throw "question tree failed" }
  $question = Read-Tree $questionTree
  if (-not ($question.Texts | Where-Object { $_ -like "*Which target should the build use*" })) { throw "question dock missing the question" }
  if (-not ($question.Texts | Where-Object { $_ -like "*release*" })) { throw "question dock missing an option" }

  & $exe --tree $authTree --scene auth
  if ($LASTEXITCODE -ne 0) { throw "auth tree failed" }
  $auth = Read-Tree $authTree
  if (-not ($auth.Texts | Where-Object { $_ -like "*DSH_TOKEN*" })) { throw "token-required banner missing" }

  # Flag-acceptance smoke: an empty event list proves `--script` is accepted and the app still
  # renders. Input replay is covered separately.
  '{"events":[]}' | Set-Content -Path $script -NoNewline
  & $exe --script $script --scene list
  if ($LASTEXITCODE -ne 0) { throw "script smoke failed" }

  Write-Output "PASS rune-client: build, tests, list, filtered, timeline, live, composer, dock, subagents, jobs, changes, settings, auth, accessibility"
  Write-Output "artifacts: $Out"
}
finally {
  Pop-Location
}
