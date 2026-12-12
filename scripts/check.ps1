[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet("fast", "l1", "l2", "l3", "hygiene")]
    [string]$Level = "l1",

    [Parameter(Position = 1)]
    [string]$Crate = "",

    [switch]$WithE2e,

    [ValidateSet("release", "drill")]
    [string]$E2eProfile = "release",

    [switch]$StrictTools,

    [switch]$RequireCargoDeny,

    [switch]$Compact
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $RepoRoot

$TotalWatch = [System.Diagnostics.Stopwatch]::StartNew()
$StepIndex = 0
$DegradedSteps = [System.Collections.Generic.List[string]]::new()
$SkippedNotes = [System.Collections.Generic.List[string]]::new()
$LogDir = $null

function Get-ToolVersion([string]$Exe, [string[]]$ToolArgs) {
    $prevEap = $ErrorActionPreference
    try {
        $ErrorActionPreference = "Continue"
        $raw = @(& $Exe @ToolArgs 2>&1)
        $exitCode = $LASTEXITCODE
        if (($null -eq $exitCode -or $exitCode -eq 0) -and $raw.Count -gt 0) {
            $first = ([string]$raw[0]).Trim()
            if ($first) { return $first }
        }
    } catch {
        # Best-effort version probe only.
    } finally {
        $ErrorActionPreference = $prevEap
    }
    return "unknown"
}

function Has-Command([string]$Name) {
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}

function Set-BuildSnapshot {
    if (-not (Has-Command "git")) { return }
    if ([string]::IsNullOrWhiteSpace($env:AGYRS_BUILD_GIT_SHA)) {
        $sha = git --no-optional-locks rev-parse --short=12 HEAD 2>$null
        if ($LASTEXITCODE -eq 0 -and $sha -match '^[0-9a-f]+$') {
            $hostOverrides['AGYRS_BUILD_GIT_SHA'] = $env:AGYRS_BUILD_GIT_SHA
            $env:AGYRS_BUILD_GIT_SHA = $sha
        }
    }
    if ("$env:AGYRS_BUILD_GIT_DIRTY".Trim() -notmatch '^(0|1|true|false|yes|no|unknown)$') {
        $changes = git --no-optional-locks status --porcelain 2>$null
        if ($LASTEXITCODE -eq 0) {
            $hostOverrides['AGYRS_BUILD_GIT_DIRTY'] = $env:AGYRS_BUILD_GIT_DIRTY
            $env:AGYRS_BUILD_GIT_DIRTY = if ($changes) { 'true' } else { 'false' }
        }
    }
}

function Ensure-LogDir {
    if ($null -eq $script:LogDir) {
        $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
        $script:LogDir = Join-Path ([System.IO.Path]::GetTempPath()) "agyrs-check-$stamp-$PID"
        New-Item -ItemType Directory -Path $script:LogDir -Force | Out-Null
    }
    return $script:LogDir
}

function Format-FirstRootCause([string]$LogFile) {
    if (-not (Test-Path -LiteralPath $LogFile)) {
        return @("(no log output captured)")
    }
    $lines = @(Get-Content -LiteralPath $LogFile | ForEach-Object { $_ -replace '\x1b\[[0-9;]*[A-Za-z]', '' })
    if ($lines.Count -eq 0) {
        return @("(empty output)")
    }
    $pattern = '(?-i:^FAIL\b|\bFAILED\b)|(?i:^error(\[[^\]]+\])?:|^ERROR:|AssertionError|panicked at|agyrs hygiene check FAILED|ParseError|\bnot ok\b)'
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match $pattern) {
            $start = [Math]::Max(0, $i - 1)
            $end = [Math]::Min($lines.Count - 1, $i + 12)
            return @($lines[$start..$end])
        }
    }
    $tailStart = [Math]::Max(0, $lines.Count - 15)
    return @($lines[$tailStart..($lines.Count - 1)])
}

function Inspect-StepSummary([string]$Label, [string]$LogFile, [switch]$RequireNodeSummary, [switch]$RequireRustTestSummary, [string]$RequirePattern = "") {
    $raw = if (Test-Path -LiteralPath $LogFile) { Get-Content -LiteralPath $LogFile -Raw }
    if ($raw) {
        $raw = $raw -replace '\x1b\[[0-9;]*[A-Za-z]', ''
    }
    if ($RequireNodeSummary) {
        if (-not $raw -or $raw -notmatch '(?m)^# pass (\d+)\r?$') {
            [Console]::Error.WriteLine("ERROR: Step '$Label' is missing the Node TAP pass count. Log: $LogFile")
            exit 4
        }
        if ([int]$Matches[1] -eq 0) {
            [Console]::Error.WriteLine("ERROR: Step '$Label' passed 0 Node tests. Log: $LogFile")
            exit 4
        }
        if ($raw -match '(?m)^# skipped (\d+)\r?$' -and [int]$Matches[1] -gt 0) {
            $SkippedNotes.Add("${Label}: $($Matches[1]) skipped")
        }
    } else {
        if ($RequirePattern -and (-not $raw -or $raw -notmatch $RequirePattern)) {
            [Console]::Error.WriteLine("ERROR: Step '$Label' is missing required output pattern '$RequirePattern'. Log: $LogFile")
            exit 4
        }
        if (-not $raw) {
            if ($RequireRustTestSummary) {
                [Console]::Error.WriteLine("ERROR: Step '$Label' is missing Rust test summary output. Log: $LogFile")
                exit 4
            }
            return
        }
        $nextestMatches = [regex]::Matches($raw, 'Summary \[[^\]]+\]\s+(\d+)\s+tests? run:\s+(\d+)\s+passed(?:\s*\([^)\r\n]*\))?(?:,\s*(?:[^,\r\n]*,\s*)*(\d+)\s+skipped)?')
        foreach ($m in $nextestMatches) {
            $run = [int]$m.Groups[1].Value
            $passed = [int]$m.Groups[2].Value
            $skipped = if ($m.Groups[3].Success) { [int]$m.Groups[3].Value } else { 0 }
            if ($run -eq 0 -or $passed -eq 0) {
                [Console]::Error.WriteLine("ERROR: Step '$Label' executed 0 passing nextest tests (run=$run, passed=$passed, skipped=$skipped). Log: $LogFile")
                exit 4
            }
            if ($skipped -gt 0) {
                $SkippedNotes.Add("${Label}: $skipped skipped")
            }
        }
        if ($nextestMatches.Count -eq 0) {
            $cargoTestMatches = [regex]::Matches($raw, 'test result:\s+(?:ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;')
            if ($cargoTestMatches.Count -gt 0) {
                $totalPassed = 0
                $totalIgnored = 0
                foreach ($cm in $cargoTestMatches) {
                    $totalPassed += [int]$cm.Groups[1].Value
                    $totalIgnored += [int]$cm.Groups[3].Value
                }
                if ($totalPassed -eq 0) {
                    [Console]::Error.WriteLine("ERROR: Step '$Label' executed 0 passing cargo tests (ignored=$totalIgnored). Log: $LogFile")
                    exit 4
                }
                if ($totalIgnored -gt 0) {
                    $SkippedNotes.Add("${Label}: $totalIgnored ignored")
                }
            } elseif ($RequireRustTestSummary) {
                [Console]::Error.WriteLine("ERROR: Step '$Label' is missing Rust test summary output. Log: $LogFile")
                exit 4
            }
        }
    }
    if (-not $raw) { return }
    $skipTagMatches = [regex]::Matches($raw, '(?m)^\s*\[SKIP\]\s+')
    if ($skipTagMatches.Count -gt 0) {
        $SkippedNotes.Add("${Label}: $($skipTagMatches.Count) env-skipped ([SKIP])")
    }
}

function Test-PowerShellSyntax {
    $psFiles = Get-ChildItem -LiteralPath (Join-Path $RepoRoot "scripts") -Filter "*.ps1" -File
    $parseFailures = [System.Collections.Generic.List[string]]::new()
    foreach ($file in $psFiles) {
        $tokens = $null
        $errors = $null
        [void][System.Management.Automation.Language.Parser]::ParseFile($file.FullName, [ref]$tokens, [ref]$errors)
        foreach ($err in $errors) {
            $ext = $err.Extent
            $parseFailures.Add("$($file.Name):$($ext.StartLineNumber):$($ext.StartColumnNumber): $($err.Message)")
        }
    }
    if ($parseFailures.Count -gt 0) {
        foreach ($msg in $parseFailures) {
            Write-Output "ParseError: $msg"
        }
        $global:LASTEXITCODE = 1
        return
    }
    Write-Output "PowerShell AST syntax OK ($($psFiles.Count) script(s))."
    $global:LASTEXITCODE = 0
}

function Invoke-Step {
    param(
        [string]$Label,
        [scriptblock]$Action,
        [string]$RerunHint = "",
        [switch]$RequireNodeSummary,
        [switch]$RequireRustTestSummary,
        [string]$RequirePattern = ""
    )
    $script:StepIndex += 1
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $global:LASTEXITCODE = 0

    $dir = Ensure-LogDir
    $slug = ($Label.ToLowerInvariant() -replace '[^a-z0-9]+', '-').Trim('-')
    $logFile = Join-Path $dir ("{0:D2}-{1}.log" -f $script:StepIndex, $slug)

    if (-not $Compact) {
        Write-Host "==> $Label" -ForegroundColor Cyan
    }

    $prevEap = $ErrorActionPreference
    try {
        $ErrorActionPreference = "Continue"
        if ($Compact) {
            & $Action *>&1 | Out-File -FilePath $logFile -Encoding utf8
        } else {
            & $Action *>&1 | Tee-Object -FilePath $logFile
        }
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    $sw.Stop()

    if ($exitCode -ne 0) {
        if ($Compact) {
            $secs = [Math]::Round($sw.Elapsed.TotalSeconds, 2)
            [Console]::Error.WriteLine("FAIL check.ps1 $Level at step `"$Label`" (exit $exitCode, ${secs}s)")
            if ($RerunHint) {
                [Console]::Error.WriteLine("Rerun: $RerunHint")
            }
            [Console]::Error.WriteLine("Log: $logFile")
            [Console]::Error.WriteLine("First root cause:")
            foreach ($line in (Format-FirstRootCause $logFile)) {
                [Console]::Error.WriteLine("  $line")
            }
        } else {
            [Console]::Error.WriteLine("ERROR: Step failed ($Label) with exit code $exitCode")
            if ($RerunHint) {
                [Console]::Error.WriteLine("Rerun: $RerunHint")
            }
        }
        exit $exitCode
    }

    Inspect-StepSummary -Label $Label -LogFile $logFile -RequireNodeSummary:$RequireNodeSummary -RequireRustTestSummary:$RequireRustTestSummary -RequirePattern $RequirePattern
    if (-not $Compact) {
        Write-Host "    OK ($([Math]::Round($sw.Elapsed.TotalSeconds, 2))s)" -ForegroundColor Green
    }
}

function Invoke-NodeTestStep([string]$Label, [string]$TestFile) {
    Invoke-Step $Label { node --test --test-reporter=tap $TestFile } "node --test --test-reporter=tap $TestFile" -RequireNodeSummary
}

function Record-Degraded {
    param(
        [string]$Label,
        [string]$Reason,
        [string]$InstallHint
    )
    if (-not $Compact) {
        Write-Host "==> $Label" -ForegroundColor Yellow
        Write-Host "    DEGRADED (skipped): $Reason. Install: $InstallHint" -ForegroundColor Yellow
    }
    $DegradedSteps.Add("$Label ($Reason)")
}

function Run-CrateTests([string]$TargetCrate, [switch]$LibOnly) {
    $hasNextest = Has-Command "cargo-nextest"
    $isBinOnly = (-not (Test-Path -LiteralPath (Join-Path $RepoRoot "crates/$TargetCrate/src/lib.rs")))
    if ($LibOnly) {
        if ($isBinOnly) {
            if ($hasNextest) { cargo nextest run -p $TargetCrate --bins --status-level fail --success-output final }
            else { cargo test -p $TargetCrate --bins -- --show-output }
        } else {
            if ($hasNextest) { cargo nextest run -p $TargetCrate --lib --status-level fail --success-output final }
            else { cargo test -p $TargetCrate --lib -- --show-output }
        }
    } else {
        if ($hasNextest) { cargo nextest run -p $TargetCrate --status-level fail --success-output final }
        else { cargo test -p $TargetCrate -- --show-output }
    }
}

$RustcVer = Get-ToolVersion "rustc" @("--version")
$NodeVer = Get-ToolVersion "node" @("--version")
if (-not $Compact) {
    Write-Host "Toolchain: $RustcVer | node $NodeVer" -ForegroundColor DarkGray
}

$hostOverrides = @{}
try {
    if ($Level -ne "hygiene") { Set-BuildSnapshot }
    if ($Level -in @("l2", "l3")) {
        foreach ($key in @("AGYRS_HOST_PROFILE", "AGYRS_MAX_INLINE_BYTES", "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES")) {
            $hostOverrides[$key] = [Environment]::GetEnvironmentVariable($key)
            [Environment]::SetEnvironmentVariable($key, $null)
        }
    }
    switch ($Level) {
        "hygiene" {
            Invoke-Step "Repository hygiene & boundary guard" { node scripts/check-hygiene.mjs } "node scripts/check-hygiene.mjs"
            Invoke-Step "PowerShell AST syntax preflight" { Test-PowerShellSyntax } "pwsh -File scripts/check.ps1 hygiene"
            Invoke-NodeTestStep "Offline hygiene gate self-tests" "tests/hygiene-gates.mjs"
        }
        "fast" {
            if (-not $Crate -or $WithE2e) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 fast <crate-name> (unit tests only; use l3 for -WithE2e)")
                exit 2
            }
            Invoke-Step "Fast unit tests ($Crate)" { Run-CrateTests $Crate -LibOnly } "pwsh -File scripts/check.ps1 fast $Crate" -RequireRustTestSummary
        }
        "l1" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 l1 <crate-name> (e.g. agyrs-search)")
                exit 2
            }
            Invoke-Step "L1 cargo check -p $Crate" { cargo check -p $Crate } "cargo check -p $Crate"
            Invoke-Step "L1 fast unit tests ($Crate)" { Run-CrateTests $Crate -LibOnly } "cargo nextest run -p $Crate --lib" -RequireRustTestSummary
        }
        "l2" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 l2 <crate-name> (e.g. agyrs-search)")
                exit 2
            }
            Invoke-Step "L2 clippy ($Crate)" { cargo clippy -p $Crate --all-targets -- -D warnings } "cargo clippy -p $Crate --all-targets -- -D warnings"
            Invoke-Step "L2 all tests ($Crate)" { Run-CrateTests $Crate } "cargo nextest run -p $Crate" -RequireRustTestSummary
            Invoke-Step "L2 rustfmt check ($Crate)" { cargo fmt -p $Crate -- --check } "cargo fmt -p $Crate -- --check"
            Invoke-Step "L2 hygiene guard" { node scripts/check-hygiene.mjs } "node scripts/check-hygiene.mjs"
            Invoke-Step "L2 PowerShell AST syntax preflight" { Test-PowerShellSyntax } "pwsh -File scripts/check.ps1 hygiene"
        }
        "l3" {
            Invoke-Step "L3 hygiene & boundary guard" { node scripts/check-hygiene.mjs } "node scripts/check-hygiene.mjs"
            Invoke-Step "L3 PowerShell AST syntax preflight" { Test-PowerShellSyntax } "pwsh -File scripts/check.ps1 hygiene"
            Invoke-NodeTestStep "L3 offline hygiene gate self-tests" "tests/hygiene-gates.mjs"
            Invoke-Step "L3 workspace rustfmt check" { cargo fmt --all -- --check } "cargo fmt --all -- --check"
            Invoke-Step "L3 workspace clippy (--locked)" { cargo clippy --locked --workspace --all-targets -- -D warnings } "cargo clippy --locked --workspace --all-targets -- -D warnings"
            Invoke-Step "L3 full workspace tests (--locked, incl. architecture & contract_snapshot)" {
                $hadReqEnv = Test-Path Env:AGYRS_REQUIRE_ENV_TESTS
                $prevReqEnv = $env:AGYRS_REQUIRE_ENV_TESTS
                try {
                    if ([string]::IsNullOrWhiteSpace($env:AGYRS_REQUIRE_ENV_TESTS)) {
                        $env:AGYRS_REQUIRE_ENV_TESTS = "1"
                    }
                    if (Has-Command "cargo-nextest") {
                        cargo nextest run --locked --workspace --status-level fail --success-output final
                    } else {
                        cargo test --locked --workspace -- --show-output
                    }
                } finally {
                    if (-not $hadReqEnv) {
                        Remove-Item Env:AGYRS_REQUIRE_ENV_TESTS -ErrorAction SilentlyContinue
                    } else {
                        $env:AGYRS_REQUIRE_ENV_TESTS = $prevReqEnv
                    }
                }
            } "cargo test --locked --workspace" -RequireRustTestSummary
            if (Has-Command "cargo-machete") {
                Invoke-Step "L3 unused dependency check (cargo-machete)" { cargo machete } "cargo machete"
            } else {
                Record-Degraded `
                    -Label "L3 unused dependency check (cargo-machete)" `
                    -Reason "cargo-machete not found in PATH" `
                    -InstallHint "cargo install cargo-machete --locked"
            }
            if (Has-Command "cargo-deny") {
                Invoke-Step "L3 dependency policy & advisory check (cargo-deny)" { cargo deny check } "cargo deny check"
            } elseif ($RequireCargoDeny) {
                [Console]::Error.WriteLine("ERROR: -RequireCargoDeny set and cargo-deny was not found in PATH.")
                exit 2
            } else {
                Record-Degraded `
                    -Label "L3 dependency policy & advisory check (cargo-deny)" `
                    -Reason "cargo-deny not found in PATH" `
                    -InstallHint "cargo install cargo-deny --locked"
            }
            if ($WithE2e) {
                $e2eBin = Join-Path $RepoRoot "target/$E2eProfile/agyrs.exe"
                Invoke-Step "L3 $E2eProfile build (--locked -p agyrs-app)" { cargo build --locked --profile $E2eProfile -p agyrs-app } "cargo build --locked --profile $E2eProfile -p agyrs-app"
                Invoke-Step "L3 Turn-0 prefix determinism & budget gate" { node scripts/prefix-budget.mjs --bin $e2eBin } "node scripts/prefix-budget.mjs --bin $e2eBin"
                Invoke-Step "L3 code engine black-box E2E (S1-S12)" { node tests/run-blackbox-stress.mjs --bin $e2eBin } "node tests/run-blackbox-stress.mjs --bin $e2eBin" -RequirePattern '(?m)^PASS:\s+all\s+\d+'
                $prevUnifiedBin = $env:AGYRS_UNIFIED_BIN
                $prevShellBin = $env:AGYRS_SHELL_BIN
                try {
                    $env:AGYRS_UNIFIED_BIN = $e2eBin
                    $env:AGYRS_SHELL_BIN = $e2eBin
                    Invoke-NodeTestStep "L3 unified E2E" "tests/unified-blackbox.mjs"
                    Invoke-NodeTestStep "L3 workflow contracts" "tests/workflow-contracts.mjs"
                    Invoke-Step "L3 Phase 1 coding tasks" { node tests/phase1-workflows.mjs } "node tests/phase1-workflows.mjs"
                    Invoke-NodeTestStep "L3 host event validation" "tests/antigravity-host.mjs"
                    Invoke-NodeTestStep "L3 Windows shell engine black-box E2E" "tests/shell-blackbox/run.mjs"
                } finally {
                    $env:AGYRS_UNIFIED_BIN = $prevUnifiedBin
                    $env:AGYRS_SHELL_BIN = $prevShellBin
                }
            }
            if ($DegradedSteps.Count -gt 0) {
                if (-not $Compact) {
                    Write-Host ""
                    Write-Host "SUMMARY: L3 completed with DEGRADED gate(s) ($($DegradedSteps.Count) skipped):" -ForegroundColor Yellow
                    foreach ($item in $DegradedSteps) {
                        Write-Host "  - $item" -ForegroundColor Yellow
                    }
                }
                if ($StrictTools) {
                    [Console]::Error.WriteLine("ERROR: -StrictTools set and $($DegradedSteps.Count) L3 gate(s) were degraded.")
                    exit 2
                }
            }
        }
    }

    $TotalWatch.Stop()
    if ($Compact) {
        $modeTag = if ($WithE2e) { "$Level+e2e" } else { $Level }
        if ($Crate) { $modeTag = "$modeTag($Crate)" }
        $totalSecs = [Math]::Round($TotalWatch.Elapsed.TotalSeconds, 2)
        Write-Host "PASS check.ps1 $modeTag ($StepIndex steps, ${totalSecs}s) | $RustcVer | node $NodeVer | degraded=$($DegradedSteps.Count) | logs=$LogDir"
        if ($DegradedSteps.Count -gt 0) {
            Write-Host "  DEGRADED: $($DegradedSteps -join '; ')"
        }
        if ($SkippedNotes.Count -gt 0) {
            Write-Host "  SKIPPED: $($SkippedNotes -join '; ')"
        }
    } elseif ($SkippedNotes.Count -gt 0) {
        Write-Host "SKIPPED: $($SkippedNotes -join '; ')" -ForegroundColor Yellow
    }
} finally {
    foreach ($key in $hostOverrides.Keys) {
        [Environment]::SetEnvironmentVariable($key, $hostOverrides[$key])
    }
    Pop-Location
}
