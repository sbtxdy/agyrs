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

    [switch]$Compact,

    [Alias('agyrs-bin')]
    [string]$AgyrsBin = $env:AGYRS_BIN
)

$ErrorActionPreference = "Stop"
if ($WithE2e -and $Level -ne "l3") {
    [Console]::Error.WriteLine("Error: -WithE2e requires l3. Run pwsh -File scripts/check.ps1 l3 -WithE2e.")
    exit 2
}
. (Join-Path $PSScriptRoot "build-snapshot.ps1")
. (Join-Path $PSScriptRoot "test-guards.ps1")
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
if ($AgyrsBin) { $AgyrsBin = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($AgyrsBin) }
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

function Inspect-StepSummary([string]$Label, [string]$LogFile, [switch]$RequireNodeSummary, [string]$RustTestRunner, [string]$RequirePattern = "", [string]$RerunHint = "") {
    function Stop-InvalidCheckSummary([string]$Reason) {
        [Console]::Error.WriteLine("ERROR: Step '$Label' $Reason. Log: $LogFile")
        if ($RerunHint) { [Console]::Error.WriteLine("Rerun: $RerunHint") }
        exit 4
    }
    $raw = if (Test-Path -LiteralPath $LogFile) { Get-Content -LiteralPath $LogFile -Raw }
    if ($raw) {
        $raw = $raw -replace '\x1b\[[0-9;]*[A-Za-z]', ''
    }
    if ($RequireNodeSummary) {
        $passCounts = @()
        if ($raw) {
            $passCounts = [regex]::Matches($raw, '(?m)^# pass (\d+)\r?$')
        }
        if ($passCounts.Count -eq 0) {
            Stop-InvalidCheckSummary "is missing the Node TAP pass count"
        }
        $passed = 0
        foreach ($count in $passCounts) {
            $passed += [long]$count.Groups[1].Value
        }
        $emptyFiles = [regex]::Matches($raw, '(?m)^1\.\.0\r?\n# Subtest: ([^\r\n]+)\r?\nok \d+ - \1\r?$').Count
        if ($passed -le $emptyFiles) {
            Stop-InvalidCheckSummary "passed 0 Node tests"
        }
        if ($raw -match '(?m)^# fail [1-9]\d*\r?$') {
            Stop-InvalidCheckSummary "reported failed Node tests"
        }
        if ($raw -match '(?m)^# skipped (\d+)\r?$' -and [int]$Matches[1] -gt 0) {
            $SkippedNotes.Add("${Label}: $($Matches[1]) skipped")
        }
    } else {
        if ($RequirePattern -and (-not $raw -or $raw -notmatch $RequirePattern)) {
            Stop-InvalidCheckSummary "is missing required output pattern '$RequirePattern'"
        }
        try {
            foreach ($note in (Get-RustTestNotes -Text $raw -Runner $RustTestRunner)) {
                $SkippedNotes.Add("${Label}: $note")
            }
        } catch {
            Stop-InvalidCheckSummary $_.Exception.Message
        }
    }
    if (-not $raw) { return }
    if ($Compact -and $Label -match 'hygiene') {
        foreach ($notice in [regex]::Matches($raw, '(?m)^\[maintenance\] [^\r\n]+')) {
            Write-Host $notice.Value -ForegroundColor Yellow
        }
    }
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
        [string]$RustTestRunner,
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

    Inspect-StepSummary -Label $Label -LogFile $logFile -RequireNodeSummary:$RequireNodeSummary -RustTestRunner $RustTestRunner -RequirePattern $RequirePattern -RerunHint $RerunHint
    if (-not $Compact) {
        Write-Host "    OK ($([Math]::Round($sw.Elapsed.TotalSeconds, 2))s)" -ForegroundColor Green
    }
}

function Test-HygieneBinaryStale([string]$BinaryPath) {
    $cratesDir = Join-Path $RepoRoot 'crates'
    if (-not (Test-Path -LiteralPath $cratesDir -PathType Container)) { return $false }
    $binTicks = [System.IO.File]::GetLastWriteTimeUtc($BinaryPath).Ticks
    $rootManifest = Join-Path $RepoRoot 'Cargo.toml'
    if ((Test-Path -LiteralPath $rootManifest -PathType Leaf) -and
        ([System.IO.File]::GetLastWriteTimeUtc($rootManifest).Ticks -gt $binTicks)) {
        return $true
    }
    foreach ($file in [System.IO.Directory]::EnumerateFiles($cratesDir, '*', [System.IO.SearchOption]::AllDirectories)) {
        if (($file.EndsWith('.rs', [System.StringComparison]::OrdinalIgnoreCase) -or
             $file.EndsWith('\Cargo.toml', [System.StringComparison]::OrdinalIgnoreCase) -or
             $file.EndsWith('/Cargo.toml', [System.StringComparison]::OrdinalIgnoreCase)) -and
            ([System.IO.File]::GetLastWriteTimeUtc($file).Ticks -gt $binTicks)) {
            return $true
        }
    }
    $skillsDir = Join-Path $RepoRoot 'skills'
    if (Test-Path -LiteralPath $skillsDir -PathType Container) {
        foreach ($file in [System.IO.Directory]::EnumerateFiles($skillsDir, 'SKILL.md', [System.IO.SearchOption]::AllDirectories)) {
            if ([System.IO.File]::GetLastWriteTimeUtc($file).Ticks -gt $binTicks) {
                return $true
            }
        }
    }
    return $false
}

function ConvertTo-CheckPathLiteral([string]$Path) {
    $escaped = [System.Management.Automation.Language.CodeGeneration]::EscapeSingleQuotedStringContent($Path)
    return "'$escaped'"
}

function Get-NodeRerunHint([string]$Command, [string]$E2eBinary) {
    # The standalone runners have different defaults. Pin the same engine in a child shell.
    $binding = if ($E2eBinary) {
        "`$env:AGYRS_UNIFIED_BIN = `$env:AGYRS_SHELL_BIN = $(ConvertTo-CheckPathLiteral $E2eBinary)"
    } else {
        "`$env:AGYRS_BIN = $(ConvertTo-CheckPathLiteral $env:AGYRS_BIN)"
    }
    return "pwsh -NoProfile -Command { $binding; $Command; exit `$LASTEXITCODE }"
}

function Invoke-HygieneStep([string]$Label) {
    $binary = $AgyrsBin
    if (-not $binary) {
        $targetDir = Get-AgyrsCargoOutputDir $RepoRoot.Path
        $newestTicks = [long]-1
        foreach ($profile in @('release', 'debug', 'drill')) {
            $candidate = Join-Path $targetDir "$profile/agyrs.exe"
            if (Test-Path -LiteralPath $candidate -PathType Leaf) {
                $ticks = [System.IO.File]::GetLastWriteTimeUtc($candidate).Ticks
                if ($ticks -gt $newestTicks) {
                    $newestTicks = $ticks
                    $binary = $candidate
                }
            }
        }
        if ($binary -and (Test-HygieneBinaryStale $binary)) {
            $binary = $null
        }
    }
    if (-not $binary) {
        # Bootstrap a clean checkout or refresh a stale local binary. The Node guard only consumes an existing binary.
        if ($Level -eq 'hygiene') { Set-BuildSnapshot -RootDir $RepoRoot -Previous $hostOverrides }
        Invoke-Step 'Build hygiene manifest provider' { cargo build --locked -p agyrs-app } 'cargo build --locked -p agyrs-app'
        $binary = Join-Path $targetDir 'debug/agyrs.exe'
    }
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) { throw "Hygiene binary not found: $binary" }
    $hostOverrides['AGYRS_BIN'] = $env:AGYRS_BIN
    $env:AGYRS_BIN = $binary
    Invoke-Step $Label { node scripts/check-hygiene.mjs --agyrs-bin $binary } "node scripts/check-hygiene.mjs --agyrs-bin $(ConvertTo-CheckPathLiteral $binary)"
}
function Invoke-NodeTestStep([string]$Label, [string]$TestFile, [string]$E2eBinary) {
    $hint = Get-NodeRerunHint "node --test --test-reporter=tap $TestFile" $E2eBinary
    Invoke-Step $Label { node --test --test-reporter=tap $TestFile } $hint -RequireNodeSummary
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

function Get-RustTestArguments {
    if ($testRunner -eq 'nextest') { 'nextest', 'run' } else { 'test' }
    if ($Level -eq 'l3') {
        '--locked', '--workspace'
    } else {
        '-p', $Crate
        if ($Level -in 'fast', 'l1') {
            if (Test-Path -LiteralPath (Join-Path $RepoRoot "crates/$Crate/src/lib.rs")) { '--lib' } else { '--bins' }
        }
    }
    if ($testRunner -eq 'nextest') { '--status-level', 'fail', '--success-output', 'final' }
    else { '--', '--show-output' }
}

$RustcVer = Get-ToolVersion "rustc" @("--version")
$NodeVer = Get-ToolVersion "node" @("--version")
$testRunner = if (Has-Command "cargo-nextest") { 'nextest' } else { 'test' }
$rustTestArgs = @(Get-RustTestArguments)
if (-not $Compact) {
    Write-Host "Toolchain: $RustcVer | node $NodeVer" -ForegroundColor DarkGray
}

$hostOverrides = @{}
try {
    if ($Level -ne "hygiene") { Set-BuildSnapshot -RootDir $RepoRoot -Previous $hostOverrides }
    Clear-TestHostEnvironment -Previous $hostOverrides
    switch ($Level) {
        "hygiene" {
            Invoke-HygieneStep "Repository hygiene & boundary guard"
            Invoke-Step "PowerShell AST syntax preflight" { Test-PowerShellSyntax } "pwsh -File scripts/check.ps1 hygiene"
            Invoke-NodeTestStep "Offline hygiene gate self-tests" "tests/hygiene-gates.mjs"
        }
        "fast" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 fast <crate-name> (unit tests only; use l3 for -WithE2e)")
                exit 2
            }
            Invoke-Step "Fast unit tests ($Crate)" { cargo @rustTestArgs } "cargo $rustTestArgs" -RustTestRunner $testRunner
        }
        "l1" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 l1 <crate-name> (e.g. agyrs-search)")
                exit 2
            }
            Invoke-Step "L1 cargo check -p $Crate" { cargo check -p $Crate } "cargo check -p $Crate"
            Invoke-Step "L1 fast unit tests ($Crate)" { cargo @rustTestArgs } "cargo $rustTestArgs" -RustTestRunner $testRunner
        }
        "l2" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 l2 <crate-name> (e.g. agyrs-search)")
                exit 2
            }
            Invoke-Step "L2 clippy ($Crate)" { cargo clippy -p $Crate --all-targets -- -D warnings } "cargo clippy -p $Crate --all-targets -- -D warnings"
            Invoke-Step "L2 all tests ($Crate)" { cargo @rustTestArgs } "cargo $rustTestArgs" -RustTestRunner $testRunner
            Invoke-Step "L2 rustfmt check ($Crate)" { cargo fmt -p $Crate -- --check } "cargo fmt -p $Crate -- --check"
            Invoke-HygieneStep "L2 hygiene guard"
            Invoke-Step "L2 PowerShell AST syntax preflight" { Test-PowerShellSyntax } "pwsh -File scripts/check.ps1 hygiene"
        }
        "l3" {
            if ($WithE2e) {
                $e2eBin = Join-Path (Get-AgyrsCargoOutputDir $RepoRoot.Path) "$E2eProfile/agyrs.exe"
                Invoke-Step "L3 $E2eProfile build (--locked -p agyrs-app)" { cargo build --locked --profile $E2eProfile -p agyrs-app } "cargo build --locked --profile $E2eProfile -p agyrs-app"
                if (-not $AgyrsBin) { $AgyrsBin = $e2eBin }
            }
            Invoke-HygieneStep "L3 hygiene & boundary guard"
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
                    cargo @rustTestArgs
                } finally {
                    if (-not $hadReqEnv) {
                        Remove-Item Env:AGYRS_REQUIRE_ENV_TESTS -ErrorAction SilentlyContinue
                    } else {
                        $env:AGYRS_REQUIRE_ENV_TESTS = $prevReqEnv
                    }
                }
            } "cargo $rustTestArgs" -RustTestRunner $testRunner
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
                $binLiteral = ConvertTo-CheckPathLiteral $e2eBin
                Invoke-Step "L3 Turn-0 prefix determinism & budget gate" { node scripts/prefix-budget.mjs --bin $e2eBin } "node scripts/prefix-budget.mjs --bin $binLiteral"
                Invoke-Step "L3 code engine black-box E2E (S1-S12)" { node tests/run-blackbox-stress.mjs --bin $e2eBin } "node tests/run-blackbox-stress.mjs --bin $binLiteral" -RequirePattern '(?m)^PASS:\s+all\s+\d+'
                $prevUnifiedBin = $env:AGYRS_UNIFIED_BIN
                $prevShellBin = $env:AGYRS_SHELL_BIN
                try {
                    $env:AGYRS_UNIFIED_BIN = $e2eBin
                    $env:AGYRS_SHELL_BIN = $e2eBin
                    Invoke-NodeTestStep "L3 unified E2E" "tests/unified-blackbox.mjs" $e2eBin
                    Invoke-Step "L3 behavior contracts" { node tests/behavior.mjs } "node tests/behavior.mjs --bin $binLiteral" -RequirePattern '"ok"\s*:\s*true\s*}\s*$'
                    Invoke-NodeTestStep "L3 workflow contracts" "tests/workflow-contracts.mjs" $e2eBin
                    $passedGroup = '"results"\s*:\s*\[\s*\{[\s\S]*?"firstPassRate"\s*:\s*1\s*[,}]'
                    $workflowHint = Get-NodeRerunHint "node tests/phase1-workflows.mjs" $e2eBin
                    Invoke-Step "L3 coding and terminal workflows" { node tests/phase1-workflows.mjs } $workflowHint -RequirePattern ($passedGroup + '[\s\S]*?"terminal"\s*:\s*\{\s*' + $passedGroup)
                    Invoke-NodeTestStep "L3 host event validation" "tests/antigravity-host.mjs" $e2eBin
                    Invoke-NodeTestStep "L3 Windows shell engine black-box E2E" "tests/shell-blackbox/run.mjs" $e2eBin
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
    Restore-EnvironmentOverrides $hostOverrides
    Pop-Location
}
