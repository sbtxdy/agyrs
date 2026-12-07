[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet("l1", "l2", "l3", "hygiene")]
    [string]$Level = "l1",

    [Parameter(Position = 1)]
    [string]$Crate = "",

    [switch]$WithE2e,

    [switch]$SkipWslTests,

    [switch]$StrictTools
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $RepoRoot

function Invoke-Step {
    param([string]$Label, [scriptblock]$Action)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Write-Host "==> $Label" -ForegroundColor Cyan
    & $Action
    if ($LASTEXITCODE -ne 0) {
        [Console]::Error.WriteLine("ERROR: Step failed ($Label) with exit code $LASTEXITCODE")
        exit $LASTEXITCODE
    }
    $sw.Stop()
    Write-Host "    OK ($([Math]::Round($sw.Elapsed.TotalSeconds, 2))s)" -ForegroundColor Green
}

function Has-Command([string]$Name) {
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}

$DegradedSteps = [System.Collections.Generic.List[string]]::new()

function Record-Degraded {
    param(
        [string]$Label,
        [string]$Reason,
        [string]$InstallHint
    )
    Write-Host "==> $Label" -ForegroundColor Yellow
    Write-Host "    DEGRADED (skipped): $Reason. Install: $InstallHint" -ForegroundColor Yellow
    $DegradedSteps.Add("$Label ($Reason)")
}

function Run-CrateTests([string]$TargetCrate, [switch]$LibOnly) {
    $hasNextest = Has-Command "cargo-nextest"
    $isBinOnly = (-not (Test-Path -LiteralPath (Join-Path $RepoRoot "crates/$TargetCrate/src/lib.rs")))
    if ($LibOnly) {
        if ($isBinOnly) {
            if ($hasNextest) { cargo nextest run -p $TargetCrate --bins --status-level fail }
            else { cargo test -p $TargetCrate --bins }
        } else {
            if ($hasNextest) { cargo nextest run -p $TargetCrate --lib --status-level fail }
            else { cargo test -p $TargetCrate --lib }
        }
    } else {
        if ($hasNextest) { cargo nextest run -p $TargetCrate --status-level fail }
        else { cargo test -p $TargetCrate }
    }
}

try {
    switch ($Level) {
        "hygiene" {
            Invoke-Step "Repository hygiene & boundary guard" { node scripts/check-hygiene.mjs }
        }
        "l1" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 l1 <crate-name> (e.g. agyrs-search)")
                exit 2
            }
            Invoke-Step "L1 cargo check -p $Crate" { cargo check -p $Crate }
            Invoke-Step "L1 fast unit tests ($Crate)" { Run-CrateTests $Crate -LibOnly }
        }
        "l2" {
            if (-not $Crate) {
                [Console]::Error.WriteLine("Usage: pwsh -File scripts/check.ps1 l2 <crate-name> (e.g. agyrs-search)")
                exit 2
            }
            Invoke-Step "L2 clippy ($Crate)" { cargo clippy -p $Crate --all-targets -- -D warnings }
            Invoke-Step "L2 all tests ($Crate)" { Run-CrateTests $Crate }
            Invoke-Step "L2 rustfmt check ($Crate)" { cargo fmt -p $Crate -- --check }
            Invoke-Step "L2 hygiene guard" { node scripts/check-hygiene.mjs }
        }
        "l3" {
            Invoke-Step "L3 hygiene & boundary guard" { node scripts/check-hygiene.mjs }
            Invoke-Step "L3 workspace rustfmt check" { cargo fmt --all -- --check }
            Invoke-Step "L3 workspace clippy" { cargo clippy --workspace --all-targets -- -D warnings }
            Invoke-Step "L3 agyrs-shell architecture & contract guards" {
                cargo test -p agyrs-shell --test architecture --test contract_snapshot
            }
            Invoke-Step "L3 full workspace tests" {
                if (Has-Command "cargo-nextest") {
                    cargo nextest run --workspace --status-level fail
                } else {
                    cargo test --workspace
                }
            }
            if (Has-Command "cargo-machete") {
                Invoke-Step "L3 unused dependency check (cargo-machete)" { cargo machete }
            } else {
                Record-Degraded `
                    -Label "L3 unused dependency check (cargo-machete)" `
                    -Reason "cargo-machete not found in PATH" `
                    -InstallHint "cargo install cargo-machete --locked"
            }
            if (Has-Command "cargo-deny") {
                Invoke-Step "L3 dependency policy & advisory check (cargo-deny)" { cargo deny check }
            } else {
                Record-Degraded `
                    -Label "L3 dependency policy & advisory check (cargo-deny)" `
                    -Reason "cargo-deny not found in PATH" `
                    -InstallHint "cargo install cargo-deny --locked"
            }
            if ($WithE2e) {
                Invoke-Step "L3 release build" { cargo build --release }
                Invoke-Step "L3 Turn-0 prefix determinism & budget gate" { node scripts/prefix-budget.mjs --bin "./target/release/agyrs.exe" }
                Invoke-Step "L3 code engine black-box E2E (S1-S12)" { node tests/run-blackbox-stress.mjs }
                Invoke-Step "L3 unified E2E and host event validation" { node --test tests/unified-blackbox.mjs tests/antigravity-host.mjs }
                Invoke-Step "L3 Windows shell engine black-box E2E (17 cases)" {
                    $prevShellBin = $env:AGYRS_SHELL_BIN
                    $prevSkipWsl = $env:AGYRS_SHELL_SKIP_WSL_TESTS
                    try {
                        $env:AGYRS_SHELL_BIN = "./target/release/agyrs.exe"
                        if ($SkipWslTests) {
                            $env:AGYRS_SHELL_SKIP_WSL_TESTS = "1"
                        }
                        node --test tests/shell-blackbox/run.mjs
                    } finally {
                        if ($null -eq $prevShellBin) { Remove-Item Env:AGYRS_SHELL_BIN -ErrorAction SilentlyContinue } else { $env:AGYRS_SHELL_BIN = $prevShellBin }
                        if ($null -eq $prevSkipWsl) { Remove-Item Env:AGYRS_SHELL_SKIP_WSL_TESTS -ErrorAction SilentlyContinue } else { $env:AGYRS_SHELL_SKIP_WSL_TESTS = $prevSkipWsl }
                    }
                }
            }
            if ($DegradedSteps.Count -gt 0) {
                Write-Host ""
                Write-Host "SUMMARY: L3 completed with DEGRADED gate(s) ($($DegradedSteps.Count) skipped):" -ForegroundColor Yellow
                foreach ($item in $DegradedSteps) {
                    Write-Host "  - $item" -ForegroundColor Yellow
                }
                if ($StrictTools) {
                    [Console]::Error.WriteLine("ERROR: -StrictTools set and $($DegradedSteps.Count) L3 gate(s) were degraded.")
                    exit 2
                }
            }
        }
    }
} finally {
    Pop-Location
}
