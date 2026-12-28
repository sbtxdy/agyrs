<#
.SYNOPSIS
    Build once, install and verify Antigravity and Codex by default.
.DESCRIPTION
    Stage and replace bin/agyrs.exe, render mcp_config.json and hooks.json, and sync skills and routing rules.
    -HostTarget selects a single host. -InstallCodex:$false limits Codex to the marketplace.
    -SkipShell selects Antigravity code-only. -Verify checks existing installs without writing.
    -ReadPreviewLines N opts Antigravity read_file into previews. Use 0 to disable.
    This option selects Antigravity unless -HostTarget All is explicit. Custom hooks stay untouched.
    -BinaryPath selects an existing engine. With -Verify its SHA-256 must match the selected installation.
    -ToolLoading lazy removes per-tool eager settings; -ToolLoading eager enables preloading.
#>
[CmdletBinding()]
param(
    [string]$PluginDir = (Join-Path $env:USERPROFILE ".gemini\config\plugins\agyrs"),
    [string]$BinaryPath = "",
    [string]$ShellTools,
    [string]$ShellEagerTools,
    [ValidateSet("eager", "lazy")]
    [string]$ToolLoading,
    [string]$ShellBashPath = "",
    [switch]$ScrubEnv,
    [string]$PreserveEnv = "",
    [switch]$SkipShell,
    [switch]$SkipChecks,
    [switch]$SkipSkills,
    [switch]$SkipRules,
    [switch]$ForceTemplates,
    [switch]$ForceRules,
    [switch]$DryRun,
    [switch]$Verify,
    [ValidateSet("Antigravity", "Codex", "All")]
    [string]$HostTarget = "All",
    [string]$CodexDir = "",
    [switch]$InstallCodex,
    [string]$ReadPreviewLines
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "build-snapshot.ps1")
. (Join-Path $PSScriptRoot "test-guards.ps1")
. (Join-Path $PSScriptRoot "sync-destination.ps1")
. (Join-Path $PSScriptRoot "sync-transaction.ps1")

$ExplicitReadPreview = $PSBoundParameters.ContainsKey('ReadPreviewLines')
if ($ExplicitReadPreview) {
    $count = [uint64]0
    if ($ReadPreviewLines -cnotmatch '\A(?:0|[1-9][0-9]{0,19})\z' -or -not [uint64]::TryParse($ReadPreviewLines, [ref]$count)) {
        throw '-ReadPreviewLines requires a positive decimal integer, or 0 to disable.'
    }
    if ($HostTarget -eq 'Codex') { throw '-ReadPreviewLines applies only to Antigravity.' }
}
if (-not $PSBoundParameters.ContainsKey('HostTarget') -and ($SkipShell -or $SkipSkills -or $ExplicitReadPreview)) {
    $HostTarget = 'Antigravity'
}
if (-not $PSBoundParameters.ContainsKey('InstallCodex')) {
    $InstallCodex = $HostTarget -ne 'Antigravity'
}

$RetiredSkillDirs = @("agyrs-recon", "agyrs-atomic-refactor", "agyrs-cli", "agyrs-shell")

function Test-SameStringSet {
    param([string[]]$A, [string[]]$B)
    if ($A.Count -ne $B.Count) { return $false }
    $set = [Collections.Generic.HashSet[string]]::new($A, [StringComparer]::Ordinal)
    return $set.Count -eq $A.Count -and $set.SetEquals($B)
}

function Resolve-CallerAbsolutePath {
    param(
        [string]$InputPath,
        [string]$BaseDir
    )
    if ([System.IO.Path]::IsPathRooted($InputPath)) {
        return [System.IO.Path]::GetFullPath($InputPath)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $BaseDir $InputPath))
}

function Split-UniqueCsv {
    param([string]$Csv)
    $result = New-Object System.Collections.Generic.List[string]
    $seen = @{}
    foreach ($part in ($Csv -split ',')) {
        $trimmed = $part.Trim()
        if ([string]::IsNullOrEmpty($trimmed)) {
            continue
        }
        if (-not $seen.ContainsKey($trimmed)) {
            $seen[$trimmed] = $true
            $result.Add($trimmed)
        }
    }
    return ,$result.ToArray()
}

function Assert-ValidShellToolNames {
    param(
        [string[]]$Names,
        [string]$ParamName
    )
    foreach ($name in $Names) {
        if ($ValidShellTools -notcontains $name) {
            throw "Unknown agyrs-shell tool '$name' in -$ParamName. Valid tools: $($ValidShellTools -join ', ')"
        }
    }
}

$CallerCwd = (Get-Location).ProviderPath
$PluginDir = Resolve-CallerAbsolutePath -InputPath $PluginDir -BaseDir $CallerCwd
if ($BinaryPath) {
    $BinaryPath = Resolve-CallerAbsolutePath -InputPath $BinaryPath -BaseDir $CallerCwd
    if (-not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
        throw "Expected agyrs binary not found: $BinaryPath"
    }
}
if ($ShellBashPath) {
    $ShellBashPath = Resolve-CallerAbsolutePath -InputPath $ShellBashPath -BaseDir $CallerCwd
}

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot "..")).Path
$CargoTomlPath = Join-Path $RepoRoot "Cargo.toml"
$SourcePluginDir = Join-Path $RepoRoot "plugin"
$SourceManifestPath = Join-Path $SourcePluginDir "plugin.json"
$SourceAssetsDir = Join-Path $SourcePluginDir "assets"
$SourceMcpTemplate = Join-Path $SourcePluginDir "mcp_config.template.json"
$SourceHooksTemplate = Join-Path $SourcePluginDir "hooks.template.json"
$SourceReadPreviewTemplate = Join-Path $SourcePluginDir "hooks.read-preview.template.json"
$SourceRulesDir = Join-Path $SourcePluginDir "rules"
$SourceWindowsRulePath = Join-Path $SourceRulesDir "AGENTS.windows.md"
$SourceWindowsCodeRulePath = Join-Path $SourceRulesDir "AGENTS.windows-code.md"
$SourceLicensePath = Join-Path $RepoRoot "LICENSE"
$SiblingReleaseExe = Join-Path $RepoRoot "agyrs.exe"

$HasCargoToml = Test-Path -LiteralPath $CargoTomlPath -PathType Leaf
$AutoDetectedSiblingBinary = $false
if ($BinaryPath) {
    $ReleaseExe = $BinaryPath
} elseif (-not $HasCargoToml -and (Test-Path -LiteralPath $SiblingReleaseExe -PathType Leaf)) {
    $ReleaseExe = $SiblingReleaseExe
    $AutoDetectedSiblingBinary = $true
} else {
    $targetDir = Get-AgyrsCargoOutputDir $RepoRoot
    $ReleaseExe = Join-Path $targetDir 'release\agyrs.exe'
}

$PluginBinDir = Join-Path $PluginDir "bin"
$TargetExe = Join-Path $PluginBinDir "agyrs.exe"
$TargetManifestPath = Join-Path $PluginDir "plugin.json"
$TargetAssetsDir = Join-Path $PluginDir "assets"
$TargetMcpConfig = Join-Path $PluginDir "mcp_config.json"
$TargetHooksConfig = Join-Path $PluginDir "hooks.json"
$SourceSkillsDir = Join-Path $RepoRoot "skills"
$TargetSkillsDir = Join-Path $PluginDir "skills"
$TargetRulesDir = Join-Path $PluginDir "rules"
$TargetRulesManifest = Join-Path $PluginDir ".rules-sha256"
$TargetInstallManifest = Join-Path $PluginDir ".install-manifest.json"
$VerifyScriptPath = Join-Path $PSScriptRoot "verify-install.mjs"

function Get-FileSha256Hex {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-ConfigField {
    param($Document, [string]$Name)
    if ($null -ne $Document) {
        $field = $Document.PSObject.Properties[$Name]
        if ($null -ne $field) { return $field.Value }
    }
}

function Read-InstallConfig {
    param([string]$Path)
    $json = Get-Content -LiteralPath $Path -Encoding UTF8 -Raw
    try {
        # PowerShell 7 unwraps a one-item array on the pipeline. 5.1 lacks -NoEnumerate.
        if ($json -notmatch '^\s*\{') { throw 'Expected an object.' }
        $doc = $json | ConvertFrom-Json
    } catch {
        # Parser exceptions can include the entire file, including env values.
        throw "Invalid JSON in $Path. Repair or restore the JSON object from backup before syncing."
    }
    return $doc
}

function Get-BytesSha256Hex {
    param([byte[]]$Bytes)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hash = $sha.ComputeHash($Bytes)
        return ([System.BitConverter]::ToString($hash)).Replace('-', '').ToLowerInvariant()
    } finally {
        $sha.Dispose()
    }
}

$OutputEnvKeys = @('AGYRS_OUTPUT_PROFILE', 'AGYRS_OUTPUT_DEDUP', 'AGYRS_READ_EXPAND', 'AGYRS_MAX_INLINE_BYTES')
# These names belonged to retired feature branches.  Keep them in one migration
# list so an upgrade cannot carry stale switches forward from an older config.
$RetiredEnvKeys = @(
    'AGYRS_HOT_RELOAD',
    'AGYRS_INDEX_SHARED',
    'AGYRS_NATIVE_WATCH',
    'AGYRS_INDEX_USN',
    'AGYRS_NATIVE_SCAN',
    'AGYRS_SHELL_DIRECT_SPAWN',
    'AGYRS_SHELL_RISKY',
    'AGYRS_SHELL_REDACT_OUTPUT'
)

function Test-RetiredReloadArg {
    param([AllowNull()][string]$Argument)
    if ([string]::IsNullOrWhiteSpace($Argument)) { return $false }
    $name = ($Argument -split "=", 2)[0]
    return $name -in @('--hot-reload', '--hot-reload-worker')
}

function Invoke-PluginEngine {
    param([string]$Image, [string[]]$Arguments, [string]$HostProfile, $ServerEnv, [string]$StdinText)
    $start = [Diagnostics.ProcessStartInfo]::new($Image)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WorkingDirectory = (Get-Location).ProviderPath
    $start.RedirectStandardInput = $PSBoundParameters.ContainsKey('StdinText')
    $start.RedirectStandardOutput = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    if ($start.PSObject.Properties['ArgumentList']) {
        foreach ($arg in $Arguments) { $start.ArgumentList.Add($arg) }
    } else {
        # Windows PowerShell 5.1. Only flags, tool names and Windows paths are passed here.
        $start.Arguments = ($Arguments | ForEach-Object {
            if ($_.Contains('"')) { throw 'Unexpected quote in engine argument.' }
            '"' + ($_ -replace '(\\+)$', '$1$1') + '"'
        }) -join ' '
    }
    # Use the target registration or the engine defaults, even in a Codex terminal.
    $childEnv = $start.EnvironmentVariables
    foreach ($key in @('AGYRS_IPC_ENDPOINT', 'AGYRS_IPC_TOKEN', 'CODEX_THREAD_ID', 'AGYRS_SESSION_ID')) {
        $childEnv.Remove($key)
    }
    $configuredHost = Get-ConfigField $ServerEnv 'AGYRS_HOST_PROFILE'
    $childEnv['AGYRS_HOST_PROFILE'] = if ($configuredHost) { [string]$configuredHost } else { $HostProfile }
    foreach ($key in @('AGYRS_IPC_DIR', 'AGYRS_PLUGIN_DATA', 'PLUGIN_DATA') + $OutputEnvKeys) {
        $value = [string](Get-ConfigField $ServerEnv $key)
        if ($value) { $childEnv[$key] = $value } else { $childEnv.Remove($key) }
    }

    $process = [Diagnostics.Process]::Start($start)
    try {
        $output = $process.StandardOutput.ReadToEndAsync()
        if ($start.RedirectStandardInput) {
            $bytes = [Text.Encoding]::UTF8.GetBytes($StdinText)
            try { $process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length) }
            finally { $process.StandardInput.Close() }
        }
        $process.WaitForExit()
        return [pscustomobject]@{ ExitCode = $process.ExitCode; Stdout = $output.GetAwaiter().GetResult().Trim() }
    } finally {
        $process.Dispose()
    }
}

function Read-CandidateSchema {
    param([string]$Image, [string[]]$ProbeArgs, [string]$HostProfile, $ServerEnv)
    $result = Invoke-PluginEngine $Image $ProbeArgs $HostProfile $ServerEnv
    if ($result.ExitCode -ne 0 -or -not $result.Stdout) { throw "The candidate cannot serve the configured MCP tool selection. Rebuild the binary before syncing." }
    return $result.Stdout | ConvertFrom-Json
}

function Read-ToolManifest {
    param([string]$Image)
    $probe = Invoke-PluginEngine $Image @('schema', '--manifest') 'generic' $null
    if ($probe.ExitCode -ne 0 -or -not $probe.Stdout) {
        throw "Cannot read schema --manifest from $Image. Rebuild agyrs or pass -BinaryPath with a compatible engine."
    }
    $catalog = $probe.Stdout | ConvertFrom-Json
    if ($catalog.schema_version -ne 1 -or -not $catalog.tools.Count) { throw 'Unsupported agyrs schema --manifest.' }
    if ($catalog.inline_max_bytes.antigravity -notmatch '^[1-9][0-9]*$') {
        throw 'Invalid Antigravity inline byte limit in agyrs schema --manifest.'
    }
    if (@($catalog.tools | Where-Object {
        $_.default_eager -isnot [bool] -or $_.codex_eager -isnot [bool]
    }).Count) { throw 'Invalid eager flags in agyrs schema --manifest.' }
    $names = @($catalog.tools.name)
    # Earlier v1 engines used the full catalog for Codex. Never broaden an explicit list.
    if (-not $catalog.PSObject.Properties['codex_default_tools']) {
        $catalog | Add-Member -NotePropertyName codex_default_tools -NotePropertyValue $names
    }
    $codexDefaults = $catalog.codex_default_tools
    if ($codexDefaults -isnot [array] -or -not $codexDefaults.Count -or
        $codexDefaults.Count -ne @($codexDefaults | Select-Object -Unique).Count -or
        @($codexDefaults | Where-Object { $_ -isnot [string] -or $names -cnotcontains $_ }).Count) {
        throw 'Invalid codex_default_tools in agyrs schema --manifest.'
    }
    $code = @($catalog.tools | Where-Object engine -eq 'code' | ForEach-Object name)
    $shell = @($catalog.tools | Where-Object engine -eq 'shell' | ForEach-Object name)
    $denied = @($catalog.tools | Where-Object { -not $_.read_only } | ForEach-Object name)
    if ($names.Count -ne @($names | Select-Object -Unique).Count -or
        -not (Test-SameStringSet $catalog.profiles.'code+verify' $code) -or
        @($catalog.profiles.code | Where-Object { $code -cnotcontains $_ }).Count -or
        @($catalog.default_unified_shell_tools | Where-Object { $shell -cnotcontains $_ }).Count -or
        -not (Test-SameStringSet $catalog.profiles.shell $shell) -or
        -not (Test-SameStringSet $catalog.profiles.all ($code + $catalog.default_unified_shell_tools)) -or
        -not (Test-SameStringSet $catalog.read_only_denied_tools $denied) -or
        @($catalog.cli_only_tools | Where-Object { $_ -in $names }).Count -or
        @($catalog.ipc_only_code_tools | Where-Object { $_ -notin $catalog.cli_only_tools }).Count) {
        throw 'Inconsistent tool profiles or permissions in agyrs schema --manifest.'
    }
    # Check the lists against individual flags before the installer uses either host's defaults.
    $eager = @($catalog.tools | Where-Object default_eager | ForEach-Object name)
    $expected = [ordered]@{
        default_eager_tools = @($eager | Where-Object { $catalog.profiles.all -ccontains $_ })
        code_eager_tools = @($eager | Where-Object { $catalog.profiles.code -ccontains $_ })
        shell_eager_tools = @($eager | Where-Object { $shell -ccontains $_ })
        codex_eager_tools = @($catalog.tools | Where-Object { $_.codex_eager -and $codexDefaults -ccontains $_.name } | ForEach-Object name)
    }
    foreach ($field in $expected.Keys) {
        $list = $catalog.PSObject.Properties[$field]
        if ($null -eq $list -or $list.Name -cne $field -or $list.Value -isnot [array] -or -not $list.Value.Count -or
            @($list.Value | Where-Object { $_ -isnot [string] }).Count -or
            -not (Test-SameStringSet $list.Value $expected[$field])) {
            throw "Inconsistent $field in agyrs schema --manifest."
        }
    }
    return $catalog
}

function ConvertTo-JsonStringContent {
    param([string]$Value)
    return $Value.Replace('\', '\\').Replace('"', '\"')
}

function Get-RenderedHooks {
    param([string]$Lines, [string]$Eol = "`n")
    $text = [IO.File]::ReadAllText($SourceHooksTemplate).Replace("`r`n", "`n")
    if ($Lines -ne '0') {
        # Join the two known objects as text. Only the optional top-level
        # group changes, including on Windows PowerShell 5.1.
        $fragment = [IO.File]::ReadAllText($SourceReadPreviewTemplate).Replace("`r`n", "`n")
        $fragment = $fragment.Replace('__AGYRS_READ_PREVIEW_LINES__', $Lines)
        $text = $text.Substring(0, $text.LastIndexOf('}')).TrimEnd() + ",`n" + $fragment.Substring(1).TrimStart("`n")
    }
    $hookCmdBin = if ($TargetExe -match '\s') { "`"$TargetExe`"" } else { $TargetExe }
    $jsonHookBin = ConvertTo-JsonStringContent -Value $hookCmdBin
    return $text.Replace('__AGYRS_BIN_CMD__', $jsonHookBin).Replace("`n", $Eol)
}

function Get-AntigravityHookPlan {
    $exists = Test-Path -LiteralPath $TargetHooksConfig
    $plan = @{ Render = $false; Customized = $false; Previous = $null; Text = $null }
    if (-not $ExplicitReadPreview -and -not (Test-Path -LiteralPath $SourceHooksTemplate -PathType Leaf)) {
        $plan.Customized = $exists
        return $plan
    }
    $current = '0'
    $eol = "`n"
    if ($exists -and ($ExplicitReadPreview -or -not $ForceTemplates)) {
        # Match the entire rendered file. A recognisable group or manifest
        # flag alone must never grant permission to replace user changes.
        $installed = [Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes($TargetHooksConfig))
        if ($installed.Contains("`r`n")) { $eol = "`r`n" }
        if ($installed -cmatch ' hook-post-tool --preview-lines ([1-9][0-9]{0,19})"') { $current = $Matches[1] }
        $plan.Previous = $installed
        $plan.Customized = ($current -ne '0' -and -not (Test-Path -LiteralPath $SourceReadPreviewTemplate -PathType Leaf)) -or
            -not $installed.Equals((Get-RenderedHooks $current $eol), [StringComparison]::Ordinal)
        if ($ExplicitReadPreview -and $plan.Customized) {
            throw "Custom hooks.json preserved at $TargetHooksConfig. Manually merge only agyrs-read-preview from $SourceReadPreviewTemplate (use the JSON-escaped binary command from agyrs-invalidate for __AGYRS_BIN_CMD__ and the line count for __AGYRS_READ_PREVIEW_LINES__), or remove that group to disable."
        }
    }
    if ($ExplicitReadPreview) {
        $plan.Text = Get-RenderedHooks $ReadPreviewLines $eol
        $plan.Render = -not $exists -or $current -cne $ReadPreviewLines
        if ($Verify -and $plan.Render) {
            throw "Antigravity read_file preview mismatch. Expected -ReadPreviewLines $ReadPreviewLines in $TargetHooksConfig."
        }
        if ($DryRun) { Write-Host "[DryRun] Antigravity read_file preview: -ReadPreviewLines $ReadPreviewLines (0 disables)." }
    } elseif ($ForceTemplates -or -not $exists) {
        $plan.Text = Get-RenderedHooks '0'
        $plan.Render = $true
    }
    return $plan
}

function Test-ReadPreviewEngine {
    param([string]$Image)
    if (-not $ExplicitReadPreview -or $ReadPreviewLines -eq '0') { return }
    $sample = '{"hookEventName":"PostToolUse","toolCall":{"name":"read_file","args":{"Path":"probe.rs"}},"result":"Showing lines 1-2 of 2\n1: first\n2: second"}'
    $reply = Invoke-PluginEngine $Image @('hook-post-tool', '--preview-lines', '1') 'antigravity' $null $sample
    if ($reply.ExitCode -ne 0 -or -not $reply.Stdout -or
        (Get-ConfigField ($reply.Stdout | ConvertFrom-Json) 'overwriteResult') -notlike 'Showing lines 1-1 of 2*') {
        throw 'This agyrs engine does not support read_file previews. Rebuild before enabling -ReadPreviewLines.'
    }
}

function Assert-AntigravityVerifyTarget {
    if ($agPlan.Kind -eq 'New') { throw "Antigravity plugin not installed at $PluginDir" }
    if ($HostTarget -eq 'All') {
        # Keep the legacy engine mismatch diagnostic without launching either
        # binary before both targets are known to be complete installations.
        $codexEngine = Join-Path $CodexDir 'plugins\agyrs\bin\agyrs.exe'
        Watch-SyncPath $agPlan $TargetExe
        Watch-SyncPath $marketPlan $codexEngine
        if ([IO.File]::Exists($TargetExe) -and [IO.File]::Exists($codexEngine) -and
            $agPlan.Expected[$TargetExe] -ne $marketPlan.Expected[$codexEngine]) {
            throw 'Antigravity and Codex have different engine binaries. Run sync-plugin.ps1 to update both.'
        }
    }
    if ($agPlan.Kind -ne 'Antigravity') {
        throw "Missing Antigravity plugin manifest at $PluginDir. Complete the upgrade before verification."
    }
    if (-not [IO.File]::Exists($TargetExe)) { throw "Missing Antigravity engine at $TargetExe" }
}

# Identity and containment are prerequisites in every mode. No installation
# directory, sync lock or recovery area has been created at this point.
if ($HostTarget -ne 'Codex') {
    $agPlan = New-SyncPlan $PluginDir 'Antigravity local'
    foreach ($path in @($TargetManifestPath, $TargetHooksConfig, $TargetMcpConfig, $TargetInstallManifest)) {
        Watch-SyncPath $agPlan $path
    }
}
if ($HostTarget -ne "Antigravity") {
    if (-not $CodexDir) {
        if ($env:LOCALAPPDATA -notmatch '^(?:[a-z]:[\\/]|\\\\[^\\]+\\[^\\]+)') {
            throw 'Set LOCALAPPDATA to an absolute path or specify -CodexDir.'
        }
        $CodexDir = Join-Path $env:LOCALAPPDATA 'agyrs\codex-marketplace'
    }
    $CodexDir = Resolve-CallerAbsolutePath -InputPath $CodexDir -BaseDir $CallerCwd
    if ($SkipShell -or $SkipSkills) { throw "Codex requires the full plugin. Use -HostTarget Antigravity for partial sync." }
    . (Join-Path $PSScriptRoot "sync-codex.ps1")
    try {
        $marketPlan = New-SyncPlan $CodexDir 'Codex marketplace' -Marketplace
        if ($HostTarget -eq 'All') { Connect-SyncPlans $agPlan $marketPlan }
        foreach ($name in @('.agents\plugins\marketplace.json', 'plugins\agyrs\hooks\hooks.json', 'plugins\agyrs\.codex-plugin\plugin.json')) {
            Watch-SyncPath $marketPlan (Join-Path $CodexDir $name)
        }
        if ($Verify -and $marketPlan.Kind -ne 'Codex') { throw "Codex plugin not installed at $CodexDir" }
        if ($Verify -and $HostTarget -eq 'All') { Assert-AntigravityVerifyTarget }
        Test-CodexDestination
        if ($Verify -or $DryRun) {
            Sync-CodexMarketplace
            if ($HostTarget -eq "Codex") { return }
        }
    } catch {
        if ($Verify) { Write-CodexChecks 'failed' $null }
        throw
    }
} elseif ($InstallCodex -or $CodexDir) {
    throw "Select -HostTarget Codex or All to use Codex options."
}
if ($HostTarget -ne 'Codex') {
    if ($Verify -and $HostTarget -eq 'Antigravity') { Assert-AntigravityVerifyTarget }
    if ($ExplicitReadPreview -or -not $Verify) { $hooksPlan = Get-AntigravityHookPlan }
}

function Test-AntigravityInstall {
    param([switch]$LocalOnly)
    if (-not $LocalOnly) { Assert-SyncReady $agPlan }
    if ($HostTarget -eq 'All' -and -not $LocalOnly) { Assert-SyncReady $marketPlan }
    if (-not (Test-Path -LiteralPath $VerifyScriptPath -PathType Leaf)) {
        throw "Install verification script not found: $VerifyScriptPath"
    }
    $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
    if (-not $nodeCmd) {
        throw "Node.js (`node`) is required for -Verify."
    }
    $verifyArgs = @($VerifyScriptPath, "--plugin-dir", $PluginDir)
    if ($BinaryPath -or $AutoDetectedSiblingBinary) {
        $verifyArgs += @("--binary-path", $ReleaseExe)
    }
    if ($HasCargoToml) {
        $verifyArgs += "--check-source"
    }
    if ($SkipShell) {
        $verifyArgs += @("--mode", "code-only")
    }
    & $nodeCmd.Source @verifyArgs
    if ($LASTEXITCODE -ne 0) { throw "Antigravity installation verification failed." }
    if ($ExplicitReadPreview) {
        if (-not [IO.File]::ReadAllText($TargetHooksConfig).Equals($hooksPlan.Text, [StringComparison]::Ordinal)) {
            throw 'Antigravity hooks.json changed during verification.'
        }
        Test-ReadPreviewEngine $TargetExe
        Write-Host "Verified Antigravity read_file preview: -ReadPreviewLines $ReadPreviewLines (0 disables)."
    }
}

if ($Verify) {
    Test-AntigravityInstall
    return
}
if ($HostTarget -eq 'All' -and -not $DryRun -and -not (Get-Command node -ErrorAction SilentlyContinue)) {
    throw 'Node.js is required to verify the Antigravity installation.'
}


function Invoke-Step {
    param(
        [string]$Label,
        [scriptblock]$Action,
        [ValidateSet('nextest', 'test')][string]$RustTestRunner
    )
    Write-Host "==> $Label" -ForegroundColor Cyan
    if ($RustTestRunner) {
        $testOutput = @()
        & $Action 2>&1 | Tee-Object -Variable testOutput
    } else {
        & $Action
    }
    if ($LASTEXITCODE -ne 0) {
        throw "Step failed ($LASTEXITCODE): $Label"
    }
    if ($RustTestRunner) {
        $plain = ($testOutput -join "`n") -replace '\x1b\[[0-9;]*[A-Za-z]', ''
        try {
            foreach ($note in (Get-RustTestNotes -Text $plain -Runner $RustTestRunner)) {
                Write-Host "SKIPPED: ${Label}: $note" -ForegroundColor Yellow
            }
        } catch {
            throw "Step '$Label' $($_.Exception.Message)."
        }
    }
}

function Test-IsNormalizedTextFile {
    param([string]$Path)
    $leaf = [System.IO.Path]::GetFileName($Path)
    if ($leaf -eq "LICENSE" -or $leaf -eq "README") {
        return $true
    }
    $ext = [System.IO.Path]::GetExtension($Path).ToLowerInvariant()
    $textExts = @(
        ".md", ".json", ".txt", ".toml", ".yml", ".yaml",
        ".sh", ".bash", ".ps1", ".py", ".js", ".mjs", ".cjs", ".ts", ".rs", ".svg"
    )
    return ($textExts -contains $ext)
}

function Get-NormalizedFileSha256Hex {
    param([string]$Path)
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    if ((Test-IsNormalizedTextFile -Path $Path) -and ([System.Array]::IndexOf($bytes, [byte]13) -ge 0)) {
        $buf = New-Object byte[] $bytes.Length
        $w = 0
        for ($i = 0; $i -lt $bytes.Length; $i++) {
            if ($bytes[$i] -eq 13 -and ($i + 1) -lt $bytes.Length -and $bytes[$i + 1] -eq 10) {
                continue
            }
            $buf[$w] = $bytes[$i]
            $w++
        }
        $trimmed = New-Object byte[] $w
        [System.Buffer]::BlockCopy($buf, 0, $trimmed, 0, $w)
        return Get-BytesSha256Hex -Bytes $trimmed
    }
    return Get-BytesSha256Hex -Bytes $bytes
}

function Get-RelativePosixPath {
    param(
        [string]$BaseDir,
        [string]$FullPath
    )
    $baseNorm = $BaseDir.TrimEnd('\', '/') + [System.IO.Path]::DirectorySeparatorChar
    if ($FullPath.StartsWith($baseNorm, [System.StringComparison]::OrdinalIgnoreCase)) {
        return $FullPath.Substring($baseNorm.Length).Replace('\', '/')
    }
    return $FullPath.Replace('\', '/')
}

function Collect-ManagedFileFingerprints {
    param([string]$InstallDir)
    $map = @{}
    $topFiles = @("plugin.json", "LICENSE")
    foreach ($name in $topFiles) {
        $p = Join-Path $InstallDir $name
        if (Test-Path -LiteralPath $p -PathType Leaf) {
            $map[$name] = Get-NormalizedFileSha256Hex -Path $p
        }
    }
    $ruleFile = Join-Path $InstallDir "rules\AGENTS.md"
    if (Test-Path -LiteralPath $ruleFile -PathType Leaf) {
        $map["rules/AGENTS.md"] = Get-NormalizedFileSha256Hex -Path $ruleFile
    }
    foreach ($sub in @("assets", "skills")) {
        $subDir = Join-Path $InstallDir $sub
        if (-not (Test-Path -LiteralPath $subDir -PathType Container)) {
            continue
        }
        Get-ChildItem -LiteralPath $subDir -Recurse -File -Force | ForEach-Object {
            $rel = Get-RelativePosixPath -BaseDir $InstallDir -FullPath $_.FullName
            $map[$rel] = Get-NormalizedFileSha256Hex -Path $_.FullName
        }
    }
    $sortedKeys = [string[]]@($map.Keys)
    [System.Array]::Sort($sortedKeys, [System.StringComparer]::Ordinal)
    $ordered = [ordered]@{}
    $sb = New-Object System.Text.StringBuilder
    foreach ($k in $sortedKeys) {
        $h = $map[$k]
        $ordered[$k] = $h
        [void]$sb.Append("$k  $h`n")
    }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    $bundleSha = Get-BytesSha256Hex -Bytes ($utf8.GetBytes($sb.ToString()))
    return @{
        files = $ordered
        bundle_sha256 = $bundleSha
    }
}

function Try-GetBinaryBuildInfo {
    param([string]$ExePath)
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $raw = & $ExePath --build-info 2>$null
        if ($LASTEXITCODE -ne 0) {
            return $null
        }
        $joined = ($raw -join "`n").Trim()
        if ([string]::IsNullOrWhiteSpace($joined)) {
            return $null
        }
        return ($joined | ConvertFrom-Json)
    } catch {
        return $null
    } finally {
        $ErrorActionPreference = $prevPref
    }
}

function Read-RulesHashManifest {
    param([string]$Path)
    $hashes = @{}
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return $hashes
    }
    foreach ($line in @(Get-Content -LiteralPath $Path -Encoding UTF8)) {
        if ([string]::IsNullOrWhiteSpace($line)) {
            continue
        }
        $m = [regex]::Match($line, '^([0-9a-fA-F]{64})\s+(.+)$')
        if ($m.Success) {
            $hashes[$m.Groups[2].Value] = $m.Groups[1].Value.ToLowerInvariant()
        }
    }
    return $hashes
}

function Get-RenderedRule {
    param([string]$Path, $Selection)
    # Each tool bullet declares its requirements at the start of the line.
    # Remove whole bullets, retaining the template's original line endings.
    $pattern = '(?m)^- `([a-z_]+)`(?: \+ `([a-z_]+)`)?[^\n]*(?:\n|\z)'
    $text = [regex]::Replace([IO.File]::ReadAllText($Path), $pattern, {
        param($bullet)
        foreach ($part in $bullet.Groups[1], $bullet.Groups[2]) {
            if ($part.Success -and $part.Value -notin $Selection.Enabled) { return '' }
        }
        return $bullet.Value
    })
    $jobs = @($Selection.Enabled | Where-Object { $_ -like 'job_*' } | Sort-Object -Unique | ForEach-Object { '`' + $_ + '`' })
    if ($jobs.Count) {
        $text += "`nAvailable background job tools include $($jobs -join ', ').`n"
    }
    if ($Selection.ReadOnly) {
        $text += "`n**Read-only MCP** is active. Respect these restrictions in host tools too.`n"
    }
    return $text
}

function Get-RuleSyncAction {
    param([string]$Destination, [string]$SourceHash, [hashtable]$PreviousHashes)
    if (-not (Test-Path -LiteralPath $Destination)) { return "create" }
    if (Test-Path -LiteralPath $Destination -PathType Container) { return "replace directory" }
    $installedHash = Get-FileSha256Hex -Path $Destination
    if ($installedHash -eq $SourceHash) { return "unchanged" }
    $name = Split-Path -Leaf $Destination
    if ($PreviousHashes[$name] -eq $installedHash) { return "upgrade default" }
    # Older installations without a baseline can still prove exact ownership.
    # These are the 6.1.0 unified and code-only templates in LF and CRLF form.
    if (-not $PreviousHashes.ContainsKey($name) -and $installedHash -in @(
        '2c5f35cda0d3ad7c0db869c78c27a71f8b340f8b2cd579cbfac07f4873819614'
        '27f17552a9c036ff3a5b79f32dad20907bc2bfb4dc60b85c9a1fc3c5e9192348'
        '2ee42eed1481b58810c1a47b2dd1e6374afaa63574cda7bf90d7ba46a3262032'
        'dd29733b4eb2f3aaf84a58b531418250d16d66ce638086e132ec5f158470f319'
    )) { return "upgrade default" }
    if ($ForceRules) { return "overwrite customized rule" }
    return "preserve customized rule"
}

function Add-RulesHashManifest {
    param(
        [string]$Path,
        [hashtable]$Hashes
    )
    $lines = @()
    foreach ($name in @($Hashes.Keys | Sort-Object)) {
        $lines += "$($Hashes[$name])  $name"
    }
    $content = if ($lines.Count -gt 0) { ($lines -join "`n") + "`n" } else { "" }
    Add-SyncItem $agPlan $Path -Text $content
}

function Add-ManagedDirectory {
    param([string]$SourceDir, [string]$DestDir, [string]$SkillText)
    # Retain existing directories held by host file watchers.
    Add-SyncDirectory $agPlan $DestDir
    $expected = @{}
    foreach ($child in (Get-ChildItem -LiteralPath $SourceDir -Force)) {
        $expected[$child.Name] = $true
        $dest = Join-Path $DestDir $child.Name
        if ($child.PSIsContainer) {
            Add-ManagedDirectory $child.FullName $dest
        } elseif ($SkillText -and $child.Name -eq "SKILL.md") {
            Add-SyncItem $agPlan $dest -Text $SkillText
        } else {
            Add-SyncItem $agPlan $dest -Source $child.FullName
        }
    }
    if ([IO.Directory]::Exists($DestDir)) {
        foreach ($child in (Get-ChildItem -LiteralPath $DestDir -Force)) {
            if (-not $expected.ContainsKey($child.Name)) {
                Add-SyncItem $agPlan $child.FullName -Remove
            }
        }
    }
}


function Read-ToolSelection {
    param($Server, [string[]]$DefaultTools = $ToolManifest.profiles.all, [string[]]$DefaultEager = $ToolManifest.default_eager_tools)
    $enabled = @($DefaultTools)
    $eager = @($DefaultEager)
    $hasExplicitTools = $false
    $hasExplicitEager = $false
    $toolSettings = Get-ConfigField $Server tools
    if ($null -ne $toolSettings) {
        $eager = @($toolSettings.PSObject.Properties | Where-Object { (Get-ConfigField $_.Value eager) -eq $true } | ForEach-Object { $_.Name })
    }
    $profile = "all"
    $remaining = @()
    $readOnlyArgs = @()
    $workspace = $null
    $readOnly = $false
    $argv = @((Get-ConfigField $Server args) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $argv.Count; $i++) {
        $option, $value = $argv[$i] -split "=", 2
        if ($option -in @("--tools", "--eager-tools", "--profile", "--workspace", "--read-only-dir", "--writable-dir")) {
            if ($null -eq $value) {
                $i++
                if ($i -ge $argv.Count) { throw "Missing value for $option in mcp_config.json" }
                $value = $argv[$i]
            }
            if ($option -in @("--read-only-dir", "--writable-dir")) {
                $remaining += @($option, $value)
                if ($option -eq "--read-only-dir") { $readOnlyArgs += @($option, $value) }
            }
            if ($option -eq "--workspace") { $workspace = $value }
            if ($option -eq "--profile") { $profile = $value }
            if ($option -eq "--tools") {
                $enabled = [string[]](Split-UniqueCsv $value)
                $hasExplicitTools = $true
            }
            if ($option -eq "--eager-tools") {
                $eager = if ($value -ne "none") { Split-UniqueCsv $value } else { @() }
                $hasExplicitEager = $true
            }
        } elseif ($option -eq "--read-only") {
            $readOnly = $true
        } elseif ($option -ne "mcp") {
            $remaining += $argv[$i]
        }
    }
    $enabled = @($enabled | Where-Object { $_ -notin $RemovedMcpTools })
    $eager = @($eager | Where-Object { $_ -notin $RemovedMcpTools })
    if ($profile -in @("code", "code+verify")) {
        $enabled = @($enabled | Where-Object { $_ -notin $ValidShellTools })
        if ($profile -eq "code") { $enabled = @($enabled | Where-Object { $_ -in $ToolManifest.profiles.code }) }
    } elseif ($profile -eq "shell") {
        # Without --tools the shell profile includes opt-in jobs omitted by "all".
        if ($hasExplicitTools) {
            $enabled = @($enabled | Where-Object { $_ -in $ValidShellTools })
        } else {
            $enabled = @($ToolManifest.profiles.shell)
        }
    }
    if ($readOnly) {
        $enabled = @($enabled | Where-Object { $_ -notin $ReadOnlyDeniedTools })
        $eager = @($eager | Where-Object { $_ -notin $ReadOnlyDeniedTools })
    }
    if ($hasExplicitTools -or $enabled.Count -gt 0) {
        $eager = @($eager | Where-Object { $_ -in $enabled })
    }
    return @{
        Enabled = $enabled
        Eager = $eager
        OtherArgs = $remaining
        ReadOnlyArgs = $readOnlyArgs
        Profile = $profile
        ReadOnly = $readOnly
        Workspace = $workspace
        HasExplicitTools = $hasExplicitTools
        HasExplicitEager = $hasExplicitEager
    }
}

# Restore quick_outline only for the stock registrations that omitted it.
# Leave explicit selections, read-only profiles and custom tool metadata alone.
function Test-PreviousEagerDefaults($Server) {
    $settings = Get-ConfigField $Server tools
    if ($null -eq $settings -or $null -ne $settings.PSObject.Properties["quick_outline"]) { return $false }
    $selection = Read-ToolSelection $Server
    if ($selection.HasExplicitTools -or $selection.HasExplicitEager -or $selection.ReadOnly) { return $false }
    $defaults = switch ($selection.Profile) {
        "all" { $ToolManifest.default_eager_tools }
        "code" { $ToolManifest.code_eager_tools }
        default { return $false }
    }
    if ($defaults -cnotcontains "quick_outline") { return $false }
    $entries = @($settings.PSObject.Properties)
    $previous = @($defaults | Where-Object { $_ -cne "quick_outline" })
    if (-not (Test-SameStringSet -A @($entries | ForEach-Object Name) -B $previous)) { return $false }
    foreach ($entry in $entries) {
        $flag = Get-ConfigField $entry.Value eager
        if ($flag -isnot [bool] -or -not $flag -or @($entry.Value.PSObject.Properties).Count -ne 1) { return $false }
    }
    return $true
}

function Merge-ExtraArgs {
    param([object[]]$ArgList)
    $valueFlags = @("--writable-dir", "--read-only-dir")
    $seenFlags = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    $seenPairs = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    $merged = @()
    for ($i = 0; $i -lt $ArgList.Count; $i++) {
        $item = [string]$ArgList[$i]
        if (-not $item) { continue }
        if ($item -in $valueFlags -and ($i + 1) -lt $ArgList.Count) {
            $val = [string]$ArgList[$i + 1]
            $pairKey = "$item`0$val"
            if ($seenPairs.Add($pairKey)) {
                $merged += @($item, $val)
            }
            $i++
            continue
        }
        $flag, $inlineVal = $item -split "=", 2
        if ($null -ne $inlineVal -and $flag -in $valueFlags) {
            $pairKey = "$flag`0$inlineVal"
            if ($seenPairs.Add($pairKey)) {
                $merged += $item
            }
            continue
        }
        if ($seenFlags.Add($item)) {
            $merged += $item
        }
    }
    return $merged
}

function Update-PreservedMcpEnvironment {
    param($Server)
    $changed = $false
    $settings = Get-ConfigField $Server env
    if ($null -ne $settings) {
        foreach ($property in @($settings.PSObject.Properties)) {
            if ($property.Name -in $RetiredEnvKeys) {
                $settings.PSObject.Properties.Remove($property.Name)
                $changed = $true
            }
        }
        $legacy = $settings.PSObject.Properties['AGYRS_SHELL_BASH']
        if ($null -ne $legacy) {
            # Match bash_override: a blank canonical value still falls back to the alias.
            if ([string]::IsNullOrWhiteSpace((Get-ConfigField $settings AGYRS_BASH))) {
                $settings | Add-Member -NotePropertyName AGYRS_BASH -NotePropertyValue $legacy.Value -Force
            }
            $settings.PSObject.Properties.Remove('AGYRS_SHELL_BASH')
            $changed = $true
        }
    }
    # Read the property directly so PowerShell cannot unwrap a one-element array.
    $forwarded = $Server.PSObject.Properties['env_vars']
    if ($null -ne $forwarded -and $forwarded.Value -is [array]) {
        $kept = @($forwarded.Value | Where-Object { $_ -notin $RetiredEnvKeys })
        if ($kept.Count -ne $forwarded.Value.Count) {
            $forwarded.Value = $kept
            $changed = $true
        }
    }
    return $changed
}

function Render-McpConfigJson {
    param($Template, $Existing, [switch]$ReplaceTemplates)
    $doc = if ($Existing) { $Existing } else { $Template }
    if ($null -eq (Get-ConfigField $doc mcpServers)) {
        $doc | Add-Member -NotePropertyName mcpServers -NotePropertyValue ([pscustomobject]@{}) -Force
    }
    $servers = $doc.mcpServers
    $base = $Template.mcpServers.agyrs
    $unified = Get-ConfigField $servers agyrs
    $override = $ExplicitShellTools -or $ExplicitShellEager -or $ExplicitShellBash -or $ExplicitScrubEnv -or $ExplicitPreserveEnv -or $SkipShell
    $correctCommand = (Get-ConfigField $unified command) -eq $TargetExe
    if ($Existing -and $unified -and -not $ReplaceTemplates) {
        # Clean the persisted selection before any profile-specific early return.
        $argv = @((Get-ConfigField $unified args) | Where-Object { $null -ne $_ } | ForEach-Object { [string]$_ })
        $updatedSelection = Update-PreservedMcpEnvironment $unified
        for ($i = 0; $i -lt $argv.Count; $i++) {
            $flag, $csv = $argv[$i] -split "=", 2
            if ($flag -notin @("--tools", "--eager-tools")) { continue }
            $inline = $null -ne $csv
            if (-not $inline) {
                $i++
                if ($i -ge $argv.Count) { throw "Missing value for $flag in mcp_config.json" }
                $csv = $argv[$i]
            }
            $names = [string[]](Split-UniqueCsv $csv)
            $kept = @($names | Where-Object { $_ -notin $RemovedMcpTools })
            if ($kept.Count -eq $names.Count) { continue }
            if (-not $kept.Count -and $flag -eq "--tools") {
                if ($ExplicitShellTools) { continue }
                if ($names -contains 'job_write') {
                    throw "job_write is retired. Select supported tools in mcp_config.json before syncing. Use job_start with one-shot stdin for input."
                }
                if ($names -contains 'repo_map') {
                    throw "repo_map is retired. Select supported tools in mcp_config.json before syncing. Use analyze(action:'task_context') with dep_graph and quick_outline instead."
                }
                throw "The configured MCP tools are now CLI-only. Select an MCP tool in mcp_config.json before syncing."
            }
            $value = if ($kept.Count) { $kept -join "," } else { "none" }
            $argv[$i] = if ($inline) { "$flag=$value" } else { $value }
            $unified | Add-Member -NotePropertyName args -NotePropertyValue $argv -Force
            $updatedSelection = $true
        }
        $retiredArgs = @($argv | Where-Object { -not (Test-RetiredReloadArg ([string]$_)) })
        if ($retiredArgs.Count -ne $argv.Count) {
            $argv = $retiredArgs
            $unified | Add-Member -NotePropertyName args -NotePropertyValue $argv -Force
            $updatedSelection = $true
        }
        $settings = Get-ConfigField $unified tools
        foreach ($name in $RemovedMcpTools) {
            if ($null -ne $settings -and $null -ne $settings.PSObject.Properties[$name]) {
                $settings.PSObject.Properties.Remove($name)
                $updatedSelection = $true
            }
        }
        if (Test-PreviousEagerDefaults $unified) {
            $settings | Add-Member -NotePropertyName quick_outline -NotePropertyValue ([pscustomobject]@{ eager = $true })
            $updatedSelection = $true
        }
        if (-not $override) {
            if ($correctCommand -and -not $updatedSelection) { return $null }
            $unified | Add-Member -NotePropertyName command -NotePropertyValue $TargetExe -Force
            return ($doc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
        }
    }
    $null = Update-PreservedMcpEnvironment $base
    $defaultCode = Read-ToolSelection $base
    $defaultCode.Enabled = @($defaultCode.Enabled | Where-Object { $_ -notin $ValidShellTools })
    $defaultCode.Eager = @($defaultCode.Eager | Where-Object { $_ -notin $ValidShellTools })
    $codeChoice = @{
        Enabled = @($defaultCode.Enabled)
        Eager = @($defaultCode.Eager)
        OtherArgs = @()
        Workspace = $null
    }
    $shellChoice = @{
        Enabled = @($ShellToolList)
        Eager = @($ShellEagerList)
    }
    $sourceEntry = $null
    $readOnlyMerged = $false
    if ($Existing -and $unified -and $ReplaceTemplates) {
        # Tool defaults may change on upgrade. Keep the anchor and access restrictions.
        $current = Read-ToolSelection $unified @() @()
        $readOnlyMerged = $current.ReadOnly
        $codeChoice.OtherArgs = $current.ReadOnlyArgs
        $codeChoice.Workspace = $current.Workspace
    } elseif ($Existing -and $unified) {
        $current = Read-ToolSelection $unified (@($defaultCode.Enabled) + $ShellToolList) (@($defaultCode.Eager) + $ShellEagerList)
        $codeChoice.Enabled = @($current.Enabled | Where-Object { $_ -in $defaultCode.Enabled -and $current.Profile -ne "shell" })
        $shellChoice.Enabled = @($current.Enabled | Where-Object { $_ -in $ValidShellTools -and $current.Profile -ne "code" })
        $codeChoice.Eager = @($current.Eager | Where-Object { $_ -in $defaultCode.Enabled })
        $shellChoice.Eager = @($current.Eager | Where-Object { $_ -in $ValidShellTools })
        $codeChoice.OtherArgs = @($current.OtherArgs)
        $codeChoice.Workspace = $current.Workspace
        $readOnlyMerged = $current.ReadOnly
        $sourceEntry = $unified
        if ($correctCommand -and -not $updatedSelection -and $SkipShell -and $current.Profile -eq "code" -and
            -not $ExplicitShellTools -and -not $ExplicitShellEager -and -not $ExplicitShellBash) {
            return $null
        }
    }
    if ($ExplicitShellTools) { $shellChoice.Enabled = $ShellToolList }
    if ($ExplicitShellEager) { $shellChoice.Eager = $ShellEagerList }
    if ($SkipShell) {
        $shellChoice.Enabled = @()
        $codeChoice.Enabled = @($codeChoice.Enabled | Where-Object { $_ -in $ToolManifest.profiles.code })
    }
    $enabled = @(@($codeChoice.Enabled) + @($shellChoice.Enabled) | Where-Object { $_ } | Select-Object -Unique)
    $extras = @()
    if (-not $Existing -or $ReplaceTemplates) {
        $extras += @($defaultCode.OtherArgs)
    }
    # Preserve option/value pairs, including repeated directory grants, while deduplicating standalone flags.
    $extras = @(Merge-ExtraArgs (@($extras) + @($codeChoice.OtherArgs)))
    if ($readOnlyMerged) {
        $enabled = @($enabled | Where-Object { $_ -notin $ReadOnlyDeniedTools })
        if ($extras -notcontains "--read-only") { $extras += "--read-only" }
    }
    if (-not $enabled) { throw "Configured tool filter has no enabled tools." }
    $eager = @(@($codeChoice.Eager) + @($shellChoice.Eager) | Where-Object { $_ -in $enabled } | Select-Object -Unique)
    if ($codeChoice.Workspace) { $extras += @("--workspace", $codeChoice.Workspace) }
    $hasEnabledShell = @($enabled | Where-Object { $_ -in $ValidShellTools }).Count -gt 0
    $hasEnabledCode = @($enabled | Where-Object { $_ -notin $ValidShellTools }).Count -gt 0
    $profile = if (-not $hasEnabledShell) {
        if (@($enabled | Where-Object { $_ -notin $ToolManifest.profiles.code }).Count) { "code+verify" } else { "code" }
    } elseif (-not $hasEnabledCode) { "shell" } else { "all" }
    $eagerValue = if ($eager.Count) { $eager -join "," } else { "none" }

    $envMap = [ordered]@{}
    if ($hasEnabledShell) {
        $envMap["AGYRS_SHELL_COMPACT_DEFAULT"] = "1"
        $envMap["AGYRS_SHELL_STRUCTURED_CONTENT"] = "0"
        $envMap["AGYRS_SHELL_REQUIRE_CWD"] = "0"
        $envMap["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"] = $DefaultInlineBytes
        $envMap["AGYRS_SHELL_SCRUB_ENV"] = "0"
    }
    foreach ($entry in @($base, $sourceEntry)) {
        $settings = Get-ConfigField $entry env
        if ($null -eq $settings) { continue }
        foreach ($property in $settings.PSObject.Properties) {
            if (-not $hasEnabledShell -and $property.Name.StartsWith("AGYRS_SHELL_", [System.StringComparison]::Ordinal)) {
                continue
            }
            $envMap[$property.Name] = $property.Value
        }
    }
    if ($ReplaceTemplates) {
        # Relative --read-only-dir values use AGYRS_WORKSPACE unless --workspace overrides it.
        $existingEnv = Get-ConfigField $unified env
        foreach ($name in @("AGYRS_WORKSPACE", "AGYRS_READ_ONLY_DIRS")) {
            $value = Get-ConfigField $existingEnv $name
            if ($null -ne $value) { $envMap[$name] = $value }
        }
    }
    if ($ShellBashPath) { $envMap["AGYRS_BASH"] = $ShellBashPath }
    elseif ($hasEnabledShell -and -not $envMap.Contains("AGYRS_BASH") -and (Test-Path -LiteralPath $DefaultGitBash -PathType Leaf)) {
        $envMap["AGYRS_BASH"] = $DefaultGitBash
    }
    if (-not $hasEnabledShell) {
        if ($ExplicitScrubEnv -or $ExplicitPreserveEnv) {
            throw "-ScrubEnv and -PreserveEnv require shell tools (active config uses --profile code; pass -ShellTools or -ForceTemplates to enable shell tools)."
        }
    } else {
        if ($ScrubEnv) {
            $envMap["AGYRS_SHELL_SCRUB_ENV"] = "1"
        } elseif ($ExplicitScrubEnv) {
            $envMap["AGYRS_SHELL_SCRUB_ENV"] = "0"
            if (-not $ExplicitPreserveEnv -and $envMap.Contains("AGYRS_SHELL_PRESERVE_ENV")) {
                $envMap.Remove("AGYRS_SHELL_PRESERVE_ENV")
            }
        }
        if ($ExplicitPreserveEnv) {
            $scrubActive = $ScrubEnv -or ($envMap.Contains("AGYRS_SHELL_SCRUB_ENV") -and (([string]$envMap["AGYRS_SHELL_SCRUB_ENV"]).Trim().ToLowerInvariant() -in @("1", "true", "yes", "on")))
            if ($PreserveEnvList.Count -gt 0 -and -not $scrubActive) {
                throw "-PreserveEnv requires AGYRS_SHELL_SCRUB_ENV=1 (pass -ScrubEnv to re-enable)."
            }
            if ($PreserveEnvList.Count -gt 0) {
                $envMap["AGYRS_SHELL_PRESERVE_ENV"] = ($PreserveEnvList -join ",")
            } elseif ($envMap.Contains("AGYRS_SHELL_PRESERVE_ENV")) {
                $envMap.Remove("AGYRS_SHELL_PRESERVE_ENV")
            }
        }
    }

    $extrasWithoutRetiredReload = @($extras | Where-Object { -not (Test-RetiredReloadArg ([string]$_)) })
    $isDefaultAll = ($profile -eq "all") -and (-not $readOnlyMerged) `
        -and (Test-SameStringSet -A $enabled -B $ToolManifest.profiles.all) `
        -and (Test-SameStringSet -A $eager -B $ToolManifest.default_eager_tools)
    $isDefaultCode = ($profile -eq "code") -and (-not $readOnlyMerged) `
        -and (Test-SameStringSet -A $enabled -B $ToolManifest.profiles.code) `
        -and (Test-SameStringSet -A $eager -B $DefaultCodeEagerTools)
    if ($isDefaultAll) {
        $coreArgs = @()
    } elseif ($isDefaultCode) {
        $coreArgs = @("--profile", "code")
    } else {
        $coreArgs = @("--profile", $profile, "--tools", ($enabled -join ","), "--eager-tools", $eagerValue)
    }
    $argsList = $coreArgs + $extrasWithoutRetiredReload

    $server = [ordered]@{ command = $TargetExe; args = $argsList; env = $envMap }
    if ($null -ne $sourceEntry) {
        foreach ($property in $sourceEntry.PSObject.Properties) {
            if ($property.Name -notin @("command", "args", "env", "tools")) { $server[$property.Name] = $property.Value }
        }
    } elseif ($ReplaceTemplates) {
        # Relative workspace paths and unanchored --read-only-dir values use the launch directory.
        $workingDirectory = Get-ConfigField $unified cwd
        if ($null -ne $workingDirectory) { $server["cwd"] = $workingDirectory }
    }
    $toolMap = [ordered]@{}
    if ($null -ne (Get-ConfigField $sourceEntry tools)) {
        foreach ($property in $sourceEntry.tools.PSObject.Properties) {
            if ($property.Name -in $enabled) {
                $metadata = [ordered]@{}
                foreach ($setting in $property.Value.PSObject.Properties) {
                    if ($setting.Name -ne "eager") { $metadata[$setting.Name] = $setting.Value }
                }
                if ($metadata.Count) { $toolMap[$property.Name] = $metadata }
            }
        }
    }
    foreach ($name in $eager) {
        if (-not $toolMap.Contains($name)) { $toolMap[$name] = [ordered]@{} }
        $toolMap[$name]["eager"] = $true
    }
    if ($toolMap.Count) { $server["tools"] = $toolMap }
    $servers | Add-Member -NotePropertyName agyrs -NotePropertyValue $server -Force
    return ($doc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
}

# Reconfigure only tool loading. Keep profile, access restrictions, other servers and custom arguments.
function Set-ToolLoading {
    param($Server, $Selection, [string]$Mode)
    $settings = Get-ConfigField $Server tools
    $argsList = @((Get-ConfigField $Server args) | Where-Object { $null -ne $_ })
    $keptArgs = for ($i = 0; $i -lt $argsList.Count; $i++) {
        if ($argsList[$i] -eq "--eager-tools") { $i++; continue }
        if ($argsList[$i] -like "--eager-tools=*") { continue }
        $argsList[$i]
    }
    if ($Mode -eq "lazy") {
        if ($null -ne $settings) {
            foreach ($tool in $settings.PSObject.Properties) {
                if (@($tool.Value.PSObject.Properties | Where-Object Name -ne "eager").Count) {
                    throw "Lazy loading omits the tools block. Review custom settings for '$($tool.Name)' in mcp_config.json before switching."
                }
            }
        }
        $Server.PSObject.Properties.Remove("tools")
        $eagerNames = @()
    } else {
        $eagerNames = @($Selection.Eager | Where-Object { $_ })
        if (-not $eagerNames.Count) {
            $eagerNames = @($DefaultCodeEagerTools + $ShellEagerList | Where-Object { $_ -in $Selection.Enabled })
        }
        if ($null -eq $settings) { $settings = [pscustomobject]@{} }
        foreach ($tool in @($settings.PSObject.Properties)) {
            if ($tool.Name -notin $eagerNames -and $null -ne $tool.Value) {
                $tool.Value.PSObject.Properties.Remove("eager")
                if (-not @($tool.Value.PSObject.Properties).Count) { $settings.PSObject.Properties.Remove($tool.Name) }
            }
        }
        foreach ($name in $eagerNames) {
            $entry = Get-ConfigField $settings $name
            if ($null -eq $entry) {
                $entry = [pscustomobject]@{}
                $settings | Add-Member -NotePropertyName $name -NotePropertyValue $entry -Force
            }
            $entry | Add-Member -NotePropertyName eager -NotePropertyValue $true -Force
        }
        if (@($settings.PSObject.Properties).Count) {
            $Server | Add-Member -NotePropertyName tools -NotePropertyValue $settings -Force
        } else {
            $Server.PSObject.Properties.Remove("tools")
        }
    }
    $value = if ($eagerNames.Count) { $eagerNames -join "," } else { "none" }
    $Server | Add-Member -NotePropertyName args -NotePropertyValue (@($keptArgs | Where-Object { $null -ne $_ }) + @("--eager-tools", $value)) -Force
}

# Compare parsed JSON properties so absent fields, nulls and single-item arrays stay distinct.
function Get-ConfigFieldChanges {
    param($Before, $After, [string]$Prefix = "mcpServers.agyrs")
    $names = @(
        if ($null -ne $Before) { $Before.PSObject.Properties | ForEach-Object { $_.Name } }
        if ($null -ne $After) { $After.PSObject.Properties | ForEach-Object { $_.Name } }
    ) | Sort-Object -Unique
    foreach ($name in $names) {
        $old = if ($null -ne $Before) { $Before.PSObject.Properties[$name] }
        $new = if ($null -ne $After) { $After.PSObject.Properties[$name] }
        $field = "$Prefix.$name"
        $oldValue = if ($null -ne $old) { ,$old.Value }
        $newValue = if ($null -ne $new) { ,$new.Value }
        $oldJson = if ($null -eq $old) { "<absent>" } else { ConvertTo-Json -InputObject $oldValue -Compress -Depth 64 }
        $newJson = if ($null -eq $new) { "<absent>" } else { ConvertTo-Json -InputObject $newValue -Compress -Depth 64 }
        if ($oldJson -ceq $newJson) { continue }

        $oldObject = $oldValue -is [pscustomobject]
        $newObject = $newValue -is [pscustomobject]
        if ($Prefix -ne "mcpServers.agyrs.env" -and ($oldObject -or $newObject) -and
            ($oldObject -or $null -eq $old) -and ($newObject -or $null -eq $new)) {
            if (($oldObject -and @($oldValue.PSObject.Properties).Count) -or
                ($newObject -and @($newValue.PSObject.Properties).Count)) {
                Get-ConfigFieldChanges -Before $oldValue -After $newValue -Prefix $field
                continue
            }
        }

        $change = if ($null -eq $old) { "add" } elseif ($null -eq $new) { "remove" } else { "change" }
        $detail = if ($Prefix -eq "mcpServers.agyrs.env" -or $field -eq "mcpServers.agyrs.env") {
            " (redacted)"
        } elseif ($field -in @("mcpServers.agyrs.command", "mcpServers.agyrs.args") -or $field -like "mcpServers.agyrs.tools.*.eager") {
            " ($oldJson -> $newJson)"
        } else { "" }
        "$change $field$detail"
    }
}

function Get-PreservedMcpUpgradeHints {
    param($ConfigDoc, [bool]$ShellEnabled)
    $hints = @()
    $servers = Get-ConfigField $ConfigDoc mcpServers
    $agyrsEntry = Get-ConfigField $servers agyrs
    if ($null -eq $agyrsEntry) {
        return $hints
    }
    $existingArgs = @((Get-ConfigField $agyrsEntry args) | Where-Object { $null -ne $_ } | ForEach-Object { [string]$_ })
    $existingEnv = Get-ConfigField $agyrsEntry env
    $ipcEnvRaw = Get-ConfigField $existingEnv AGYRS_SESSION_IPC
    $ipcEnabledByEnv = ($null -ne $ipcEnvRaw) -and (([string]$ipcEnvRaw).Trim().ToLowerInvariant() -in @("1", "true", "yes", "on"))
    if (($existingArgs -cnotcontains "--ipc") -and (-not $ipcEnabledByEnv)) {
        $hints += "missing --ipc"
    }
    $maxInlineBytes = Get-ConfigField $existingEnv AGYRS_MAX_INLINE_BYTES
    if ($null -ne $maxInlineBytes -and ([string]$maxInlineBytes).Trim() -eq "16384") {
        $hints += "legacy AGYRS_MAX_INLINE_BYTES=16384 (default is now $DefaultInlineBytes)"
    }
    if ($ShellEnabled) {
        $previewBytes = Get-ConfigField $existingEnv AGYRS_SHELL_DEFAULT_PREVIEW_BYTES
        if ($null -eq $previewBytes -or [string]::IsNullOrWhiteSpace([string]$previewBytes)) {
            $hints += "missing AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=$DefaultInlineBytes"
        } elseif (([string]$previewBytes).Trim() -in @("4096", "16384")) {
            $trimmedPreview = ([string]$previewBytes).Trim()
            $hints += "legacy AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=$trimmedPreview (default is now $DefaultInlineBytes)"
        }
        $scrubRaw = Get-ConfigField $existingEnv AGYRS_SHELL_SCRUB_ENV
        if ($null -eq $scrubRaw -or [string]::IsNullOrWhiteSpace([string]$scrubRaw)) {
            $hints += "missing AGYRS_SHELL_SCRUB_ENV=0"
        }
        if ($null -ne (Get-ConfigField $existingEnv AGYRS_SHELL_REDACT_OUTPUT)) {
            $hints += "AGYRS_SHELL_REDACT_OUTPUT is ignored; configure output redaction in the host"
        }
    }
    return $hints
}

function Test-HookEventConfigured {
    param($Node, [string]$EventName)
    if ($null -eq $Node) { return $false }
    if ($Node -is [System.Collections.IDictionary]) {
        foreach ($k in $Node.Keys) {
            if ($k -ceq $EventName -and @($Node[$k] | Where-Object { $null -ne $_ }).Count -gt 0) {
                return $true
            }
            if (Test-HookEventConfigured -Node $Node[$k] -EventName $EventName) {
                return $true
            }
        }
    } elseif ($Node -is [pscustomobject]) {
        foreach ($prop in $Node.PSObject.Properties) {
            if ($prop.Name -ceq $EventName -and @($prop.Value | Where-Object { $null -ne $_ }).Count -gt 0) {
                return $true
            }
            if (Test-HookEventConfigured -Node $prop.Value -EventName $EventName) {
                return $true
            }
        }
    } elseif ($Node -is [System.Collections.IEnumerable] -and -not ($Node -is [string])) {
        foreach ($item in $Node) {
            if (Test-HookEventConfigured -Node $item -EventName $EventName) {
                return $true
            }
        }
    }
    return $false
}

function Get-PreservedHooksUpgradeHints {
    param([string]$HooksPath)
    $missing = @()
    if (-not (Test-Path -LiteralPath $HooksPath -PathType Leaf)) {
        return $missing
    }
    try {
        $hooksDoc = Get-Content -LiteralPath $HooksPath -Raw -Encoding UTF8 | ConvertFrom-Json
    } catch {
        return @("unparseable JSON")
    }
    foreach ($hookEvent in @("SessionStart", "PreToolUse", "PostToolUse", "PreInvocation")) {
        if (-not (Test-HookEventConfigured -Node $hooksDoc -EventName $hookEvent)) {
            $missing += "missing $hookEvent"
        }
    }
    return $missing
}

$ExplicitShellTools = $PSBoundParameters.ContainsKey("ShellTools")
$ExplicitShellEager = $PSBoundParameters.ContainsKey("ShellEagerTools")
$ExplicitShellBash = $PSBoundParameters.ContainsKey("ShellBashPath")
$ExplicitScrubEnv = $PSBoundParameters.ContainsKey("ScrubEnv")
$ExplicitPreserveEnv = $PSBoundParameters.ContainsKey("PreserveEnv")
$PreserveEnvList = Split-UniqueCsv -Csv $PreserveEnv
if ($SkipShell -and ($ExplicitScrubEnv -or $ExplicitPreserveEnv)) {
    throw "-ScrubEnv and -PreserveEnv apply to agyrs-shell and cannot be combined with -SkipShell."
}

Push-Location -LiteralPath $RepoRoot
try {
    if ($HasCargoToml) {
        $cargoRaw = Get-Content -LiteralPath $CargoTomlPath -Raw -Encoding UTF8
        $wsVerMatch = [regex]::Match($cargoRaw, '(?ms)\[workspace\.package\][^\[]*?^\s*version\s*=\s*"([^"]+)"')
        if (-not $wsVerMatch.Success) {
            throw "Could not parse [workspace.package] version from $CargoTomlPath"
        }
        $cargoVer = $wsVerMatch.Groups[1].Value

        if (Test-Path -LiteralPath $SourceManifestPath) {
            $srcManifest = Get-Content -LiteralPath $SourceManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
            $srcName = [string]$srcManifest.name
            if ($srcName -ne "agyrs") {
                throw "Plugin name mismatch: $SourceManifestPath has name '$srcName' (expected 'agyrs')."
            }
            $srcVer = [string]$srcManifest.version
            if ($cargoVer -ne $srcVer) {
                throw "Version mismatch: Cargo.toml has '$cargoVer' but $SourceManifestPath has '$srcVer'. Align both before syncing."
            }
            Write-Host "==> Verified Cargo.toml & plugin/plugin.json identity & version alignment ($srcName $cargoVer)" -ForegroundColor Cyan
        }
    }

    # A clean source checkout must build the candidate before resolving its tool defaults.
    if (-not $DryRun) {
        if ($AutoDetectedSiblingBinary) {
            Write-Host "==> Auto-detected prebuilt binary: $ReleaseExe" -ForegroundColor Cyan
        } elseif (-not $BinaryPath) {
            if (-not $HasCargoToml) {
                throw "Neither Cargo.toml nor prebuilt sibling binary ($SiblingReleaseExe) was found in $RepoRoot. Pass -BinaryPath explicitly."
            }
            $buildOverrides = @{}
            try {
                Set-BuildSnapshot -RootDir $RepoRoot -Previous $buildOverrides -TrackedOnly
                if (-not $SkipChecks) {
                    Clear-TestHostEnvironment -Previous $buildOverrides
                    Invoke-Step "cargo clippy --workspace --all-targets -- -D warnings" {
                        cargo clippy --workspace --all-targets -- -D warnings
                    }
                    if (Get-Command "cargo-nextest" -ErrorAction SilentlyContinue) {
                        Invoke-Step "cargo nextest run --workspace" {
                            cargo nextest run --workspace --status-level fail --success-output final
                        } -RustTestRunner nextest
                    } else {
                        Invoke-Step "cargo test --workspace" {
                            cargo test --workspace
                        } -RustTestRunner test
                    }
                }
                Invoke-Step "cargo build --release -p agyrs-app" {
                    cargo build --release -p agyrs-app
                }
            } finally {
                Restore-EnvironmentOverrides $buildOverrides
            }
        }

        if (-not (Test-Path -LiteralPath $ReleaseExe -PathType Leaf)) {
            throw "Expected release binary not found: $ReleaseExe"
        }

        # Check the input image and its actual tool filters before replacing an installed image.
        $candidateHash = Get-FileSha256Hex $ReleaseExe
        $candidateVersion = (& $ReleaseExe --version) -join " "
        $pluginVersion = (Get-Content -LiteralPath $SourceManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json).version
        if ($LASTEXITCODE -ne 0 -or $candidateVersion.Trim() -ne "agyrs $pluginVersion") {
            throw "The candidate binary version does not match plugin.json ($pluginVersion)."
        }
        # In dual-host mode reject an incompatible engine before replacing either installation.
        if ($HostTarget -ne 'Antigravity') { $codexCandidate = Read-CodexCandidate $ReleaseExe -Skills }
        if ($HasCargoToml -and -not $SkipChecks) {
            Invoke-Step 'Repository hygiene & boundary guard' {
                node scripts/check-hygiene.mjs --agyrs-bin $ReleaseExe
            }
        }
    } elseif (-not (Test-Path -LiteralPath $ReleaseExe -PathType Leaf)) {
        if (-not $HasCargoToml) { throw "Expected release binary not found: $ReleaseExe" }
        Write-Host '[DryRun] Would build agyrs-app before reading schema --manifest. Pass -BinaryPath to preview tool selection.'
        return
    }

    $ToolManifest = if (-not $DryRun -and $HostTarget -ne 'Antigravity') {
        $codexCandidate.ToolManifest
    } else {
        Read-ToolManifest $ReleaseExe
    }
    $DefaultInlineBytes = [string]$ToolManifest.inline_max_bytes.antigravity
    $DefaultCodeTools = @($ToolManifest.profiles.'code+verify')
    $DefaultCodeEagerTools = @($ToolManifest.code_eager_tools)
    $DefaultShellTools = @($ToolManifest.default_unified_shell_tools)
    $DefaultShellEagerTools = @($ToolManifest.shell_eager_tools)
    $ValidShellTools = @($ToolManifest.profiles.shell)
    $CliOnlyTools = @($ToolManifest.cli_only_tools)
    $RemovedMcpTools = $CliOnlyTools + @('job_write', 'repo_map')
    $ReadOnlyDeniedTools = @($ToolManifest.read_only_denied_tools)
    if (-not $ExplicitShellTools) { $ShellTools = $DefaultShellTools -join ',' }
    if (-not $ExplicitShellEager) { $ShellEagerTools = $DefaultShellEagerTools -join ',' }

    # Validate shell inputs before replacing either installation.
    $ShellToolList = Split-UniqueCsv -Csv $ShellTools
    if ($PSBoundParameters.ContainsKey("ShellTools") -and $ShellToolList.Count -eq 0) {
        throw "-ShellTools requires at least one valid tool name (got '$ShellTools'). Valid tools: $($ValidShellTools -join ', ')"
    }
    Assert-ValidShellToolNames -Names $ShellToolList -ParamName "ShellTools"

    $ShellEagerTrimmed = $ShellEagerTools.Trim()
    $ShellEagerList = @()
    if ($ShellEagerTrimmed -and ($ShellEagerTrimmed.ToLowerInvariant() -ne "none")) {
        $ShellEagerList = Split-UniqueCsv -Csv $ShellEagerTrimmed
        Assert-ValidShellToolNames -Names $ShellEagerList -ParamName "ShellEagerTools"
        if ($ShellToolList.Count -gt 0) {
            if ($PSBoundParameters.ContainsKey("ShellEagerTools")) {
                foreach ($eagerName in $ShellEagerList) {
                    if ($ShellToolList -notcontains $eagerName) {
                        throw "Tool '$eagerName' in -ShellEagerTools is not included in -ShellTools ($($ShellToolList -join ','))"
                    }
                }
            } else {
                $ShellEagerList = @($ShellEagerList | Where-Object { $ShellToolList -contains $_ })
            }
        }
    }

    $DefaultGitBash = "C:\Program Files\Git\usr\bin\bash.exe"
    $template = Get-Content -LiteralPath $SourceMcpTemplate -Raw -Encoding UTF8 | ConvertFrom-Json
    $existingConfig = if ($HostTarget -ne "Codex" -and (Test-Path -LiteralPath $TargetMcpConfig)) {
        $installed = Read-InstallConfig $TargetMcpConfig
        $parent = $installed
        foreach ($name in @('mcpServers', 'agyrs')) {
            $field = $parent.PSObject.Properties[$name]
            if ($null -eq $field) { break }
            if ($field.Value -isnot [System.Management.Automation.PSCustomObject]) {
                throw "Invalid $TargetMcpConfig. Repair or restore the '$name' object from backup before syncing."
            }
            $parent = $field.Value
        }
        $installed
    }
    # The renderer edits the document in place. Keep the original for preview and upgrade hints.
    $preservedConfig = if ($null -ne $existingConfig -and ($DryRun -or -not $ForceTemplates)) {
        $existingConfig | ConvertTo-Json -Depth 64 | ConvertFrom-Json
    }
    $beforeEntry = if ($DryRun) {
        Get-ConfigField (Get-ConfigField $preservedConfig mcpServers) agyrs
    }
    $renderedConfig = Render-McpConfigJson -Template $template -Existing $existingConfig -ReplaceTemplates:$ForceTemplates
    $configDoc = if ($null -ne $renderedConfig) { $renderedConfig | ConvertFrom-Json } else { $existingConfig }
    $candidateSelection = Read-ToolSelection $configDoc.mcpServers.agyrs
    if ($PSBoundParameters.ContainsKey("ToolLoading")) {
        Set-ToolLoading $configDoc.mcpServers.agyrs $candidateSelection $ToolLoading
        $renderedConfig = ($configDoc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
        $candidateSelection = Read-ToolSelection $configDoc.mcpServers.agyrs
    }
    $serverEnv = Get-ConfigField $configDoc.mcpServers.agyrs 'env'
    $HasShell = ($candidateSelection.Profile -ne "code") -and (@($candidateSelection.Enabled | Where-Object { $_ -in $ValidShellTools }).Count -gt 0)
    $EffectiveRulePath = if ($HasShell -or $candidateSelection.Enabled -contains 'verify_delta') {
        $SourceWindowsRulePath
    } else {
        $SourceWindowsCodeRulePath
    }

    $ruleName = 'AGENTS.md'
    $destRule = Join-Path $TargetRulesDir $ruleName
    $hasRuleTemplate = Test-Path -LiteralPath $EffectiveRulePath -PathType Leaf
    if ($hasRuleTemplate -and $HostTarget -ne 'Codex') {
        $ruleText = Get-RenderedRule $EffectiveRulePath $candidateSelection
        $ruleHash = Get-BytesSha256Hex ([Text.Encoding]::UTF8.GetBytes($ruleText))
        if (-not $SkipRules) {
            Watch-SyncPath $agPlan $destRule
            Watch-SyncPath $agPlan $TargetRulesManifest
            $ruleAction = Get-RuleSyncAction $destRule $ruleHash (Read-RulesHashManifest $TargetRulesManifest)
        }
    }

    Test-ReadPreviewEngine $ReleaseExe

    if ($DryRun) {
        if ($AutoDetectedSiblingBinary) {
            Write-Host "[DryRun] Auto-detected prebuilt sibling binary: $ReleaseExe" -ForegroundColor Yellow
        } elseif (-not $BinaryPath) {
            if (-not $HasCargoToml) {
                throw "Neither Cargo.toml nor prebuilt sibling binary ($SiblingReleaseExe) was found in $RepoRoot. Pass -BinaryPath explicitly."
            }
            if (-not $SkipChecks) {
                $testCmd = if (Get-Command "cargo-nextest" -ErrorAction SilentlyContinue) {
                    "cargo nextest run --workspace --status-level fail --success-output final"
                } else {
                    "cargo test --workspace"
                }
                Write-Host "[DryRun] Would run cargo clippy --workspace --all-targets -- -D warnings && $testCmd" -ForegroundColor Yellow
            }
            $buildCmd = "cargo build --release -p agyrs-app"
            Write-Host "[DryRun] Would run $buildCmd" -ForegroundColor Yellow
        }
        Write-Host "[DryRun] Would swap $ReleaseExe -> $TargetExe" -ForegroundColor Yellow
        Write-Host "[DryRun] Would sync plugin manifest/assets/LICENSE -> $PluginDir" -ForegroundColor Yellow
        $changes = @(Get-ConfigFieldChanges -Before $beforeEntry -After $configDoc.mcpServers.agyrs)
        if ($null -ne $renderedConfig -and ($null -eq $beforeEntry -or $changes.Count -gt 0 -or $ForceTemplates)) {
            $modeNote = if ($HasShell) { " (unified)" } else { " (code only)" }
            Write-Host "[DryRun] Would render $SourceMcpTemplate$modeNote -> $TargetMcpConfig" -ForegroundColor Yellow
        }
        if ($changes.Count) {
            foreach ($change in $changes) { Write-Host "[DryRun] $change" }
        } else {
            Write-Host "[DryRun] mcpServers.agyrs unchanged"
        }
        if ($null -ne $existingConfig -and -not $ForceTemplates) {
            $upgradeHints = @(Get-PreservedMcpUpgradeHints -ConfigDoc $preservedConfig -ShellEnabled:$HasShell)
            if ($upgradeHints.Count -gt 0) {
                $hintNames = $upgradeHints -replace '=.*$', ''
                Write-Host "[DryRun] NOTICE: Review settings from the existing registration ($($hintNames -join '; '))." -ForegroundColor Yellow
            }
        }
        if ($hooksPlan.Render) {
            Write-Host "[DryRun] Would render $SourceHooksTemplate -> $TargetHooksConfig" -ForegroundColor Yellow
        } elseif (Test-Path -LiteralPath $TargetHooksConfig -PathType Leaf) {
            $hookHints = @(Get-PreservedHooksUpgradeHints -HooksPath $TargetHooksConfig)
            if ($hookHints.Count -gt 0) {
                Write-Host "[DryRun] NOTICE: Existing hooks.json was preserved without overwriting ($($hookHints -join '; ')). Pass -ForceTemplates to enable." -ForegroundColor Yellow
            }
        }
        if (-not $SkipSkills) {
            Write-Host "[DryRun] Would sync $SourceSkillsDir -> $TargetSkillsDir" -ForegroundColor Yellow
            if ((Test-Path -LiteralPath $SourceSkillsDir -PathType Container) -and (Test-Path -LiteralPath $TargetSkillsDir -PathType Container)) {
                $previewSourceSkills = @{}
                foreach ($tool in $candidateSelection.Enabled) {
                    if ($tool -in $DefaultCodeTools) { $previewSourceSkills['agyrs-code-intel'] = $true }
                    if ($tool -in $ValidShellTools -or $tool -in $ReadOnlyDeniedTools) { $previewSourceSkills['agyrs-edit-shell'] = $true }
                }
                if (-not $previewSourceSkills.Count) { throw "No active skills in the candidate profile." }
                Get-ChildItem -LiteralPath $TargetSkillsDir -Directory | ForEach-Object {
                    if (-not $previewSourceSkills.ContainsKey($_.Name) -or ($RetiredSkillDirs -contains $_.Name)) {
                        Write-Host "[DryRun] Would remove stale skill: $($_.Name)"
                    }
                }
            }
        }
        if ($SkipRules) {
            Write-Host "[DryRun] Skip rules (-SkipRules)"
        } elseif ($hasRuleTemplate) {
            Write-Host "[DryRun] Rule action: $ruleAction ($destRule)" -ForegroundColor Yellow
            Write-Host "[DryRun] Rule SHA-256 for selected tools: $ruleHash"
            if (Test-Path -LiteralPath $TargetRulesDir -PathType Container) {
                Get-ChildItem -LiteralPath $TargetRulesDir | Where-Object { $_.Name -ne "AGENTS.md" } | ForEach-Object {
                    Write-Host "[DryRun] Would remove stale rule entry: $($_.FullName)"
                }
            }
        }
        Write-Host "[DryRun] Would write dual-fingerprint install manifest -> $TargetInstallManifest" -ForegroundColor Yellow
        Assert-SyncReady $agPlan
        if (Test-Path -LiteralPath $TargetExe -PathType Leaf) {
            $disk = [Diagnostics.FileVersionInfo]::GetVersionInfo($TargetExe)
            if ($disk.ProductName -ceq 'agyrs' -and $disk.ProductVersion) {
                Write-Host "[DryRun] Antigravity disk version: agyrs $($disk.ProductVersion)"
            } else {
                Write-Warning '[DryRun] Antigravity disk version unknown.'
            }
        } else {
            Write-Host '[DryRun] Antigravity disk version: missing.'
        }
        if ($HostTarget -eq 'All') { Write-Host '[DryRun] Would verify Antigravity and compare both engines' }
        return
    }

    if ($HostTarget -eq "Codex") {
        Sync-CodexMarketplace -Candidate $codexCandidate
        return
    }
    # The profile flag is specific to the unified host. An older code-only image must fail here.
    $probeArgs = @("--profile", $candidateSelection.Profile)
    if ($candidateSelection.HasExplicitTools) { $probeArgs += @("--tools", ($candidateSelection.Enabled -join ",")) }
    if ($candidateSelection.Eager) {
        $probeArgs += @("--eager-tools", ($candidateSelection.Eager -join ","))
    } elseif ($candidateSelection.HasExplicitEager) {
        $probeArgs += @("--eager-tools", "none")
    }
    if ($candidateSelection.ReadOnly) { $probeArgs += "--read-only" }
    $probeArgs += "schema"
    if (-not $SkipSkills) { $probeArgs += "--skills" }
    $probe = Read-CandidateSchema $ReleaseExe $probeArgs 'antigravity' $serverEnv
    $sourceSkills = @{}
    if (-not $SkipSkills) {
        foreach ($name in @("agyrs-code-intel", "agyrs-edit-shell")) {
            $skill = Get-ConfigField $probe.skills $name
            $sourcePath = Join-Path (Join-Path $SourceSkillsDir $name) "SKILL.md"
            if (-not $skill -or $skill.source_sha256 -ne (Get-NormalizedFileSha256Hex $sourcePath)) {
                throw "Candidate skill source mismatch: $sourcePath. Rebuild the binary before syncing."
            }
            if ($null -ne $skill.text) { $sourceSkills[$name] = $skill.text }
        }
        if (-not $sourceSkills.Count) { throw "No active skills in the candidate profile." }
    }

    Write-Host '==> Antigravity managed files'
    Add-SyncItem $agPlan $TargetExe -Source $ReleaseExe -Image -Hash $candidateHash
    if ($null -ne $renderedConfig) {
        Add-SyncItem $agPlan $TargetMcpConfig -Text $renderedConfig
    }
    if ($null -ne $existingConfig -and -not $ForceTemplates) {
        $upgradeHints = @(Get-PreservedMcpUpgradeHints -ConfigDoc $preservedConfig -ShellEnabled:$HasShell)
        if ($upgradeHints.Count -gt 0) {
            Write-Host "NOTICE: Review settings from the previous mcp_config.json ($($upgradeHints -join '; ')). Check the current file or pass -ForceTemplates to restore defaults." -ForegroundColor Yellow
        }
    }

    if (Test-Path -LiteralPath $SourceManifestPath) {
        Add-SyncItem $agPlan $TargetManifestPath -Source $SourceManifestPath
    }
    if (Test-Path -LiteralPath $SourceLicensePath) {
        Add-SyncItem $agPlan (Join-Path $PluginDir "LICENSE") -Source $SourceLicensePath
    }
    if (Test-Path -LiteralPath $SourceAssetsDir) {
        Add-ManagedDirectory -SourceDir $SourceAssetsDir -DestDir $TargetAssetsDir
    }

    if (-not $hooksPlan.Render -and (Test-Path -LiteralPath $TargetHooksConfig -PathType Leaf)) {
        $hookHints = @(Get-PreservedHooksUpgradeHints -HooksPath $TargetHooksConfig)
        if ($hookHints.Count -gt 0) {
            Write-Host "NOTICE: Existing hooks.json was preserved without overwriting ($($hookHints -join '; ')). Pass -ForceTemplates or update hooks.json manually to enable." -ForegroundColor Yellow
        }
    }

    if (-not $SkipSkills -and (Test-Path -LiteralPath $SourceSkillsDir)) {
        Write-Host "==> Syncing skills/ -> $TargetSkillsDir" -ForegroundColor Cyan
        Add-SyncDirectory $agPlan $TargetSkillsDir
        foreach ($name in $sourceSkills.Keys) {
            $destSkill = Join-Path $TargetSkillsDir $name
            Add-ManagedDirectory -SourceDir (Join-Path $SourceSkillsDir $name) -DestDir $destSkill -SkillText $sourceSkills[$name]
        }
        if ([IO.Directory]::Exists($TargetSkillsDir)) {
            Get-ChildItem -LiteralPath $TargetSkillsDir -Directory | ForEach-Object {
                if (-not $sourceSkills.ContainsKey($_.Name) -or ($RetiredSkillDirs -contains $_.Name)) {
                    Write-Host "    Removing stale skill: $($_.Name)" -ForegroundColor DarkYellow
                    Add-SyncItem $agPlan $_.FullName -Remove
                }
            }
        }
    }

    $RulesCustomized = $false
    if (-not $SkipRules -and $hasRuleTemplate) {
        Write-Host "==> Syncing rules/ -> $TargetRulesDir" -ForegroundColor Cyan
        Add-SyncDirectory $agPlan $TargetRulesDir
        if ($ruleAction -eq "preserve customized rule") {
            Write-Host "    Preserving customized rule: $ruleName (pass -ForceRules to overwrite)" -ForegroundColor Yellow
            $RulesCustomized = $true
        } else {
            if ($ruleAction -ne "unchanged") {
                if ($ruleAction -eq "upgrade default") {
                    Write-Host "    Upgrading unmodified default rule: $ruleName" -ForegroundColor Cyan
                } elseif ($ruleAction -eq "overwrite customized rule") {
                    Write-Host "    Overwriting rule (-ForceRules): $ruleName" -ForegroundColor DarkYellow
                }
                Add-SyncItem $agPlan $destRule -Text $ruleText
            }
            Add-RulesHashManifest -Path $TargetRulesManifest -Hashes @{ $ruleName = $ruleHash }
        }

        if ([IO.Directory]::Exists($TargetRulesDir)) {
            Get-ChildItem -LiteralPath $TargetRulesDir | ForEach-Object {
                if ($_.Name -ne $ruleName) {
                    Write-Host "    Removing stale rule entry: $($_.Name)" -ForegroundColor DarkYellow
                    Add-SyncItem $agPlan $_.FullName -Remove
                }
            }
        }
    }

    # Hooks become live only after all their dependencies have been published.
    if ($hooksPlan.Render) {
        Add-SyncItem $agPlan $TargetHooksConfig -Text $hooksPlan.Text
    }
    Write-Host "    finalize $TargetInstallManifest"
    $validateAntigravity = {
        Write-Host "==> Running smoke checks against installed binary" -ForegroundColor Cyan
        $ver = (& $TargetExe --version) -join " "
        if ($LASTEXITCODE -ne 0) {
            throw "Smoke check failed: agyrs --version exited with $LASTEXITCODE"
        }
        $ver = $ver.Trim()
        Write-Host "Antigravity disk version: $ver"
        $codeBuildInfo = Try-GetBinaryBuildInfo -ExePath $TargetExe

        $snapshot = Invoke-PluginEngine $TargetExe @('snapshot', $RepoRoot, '--max-bytes', '1200') 'antigravity' $serverEnv
        if ($snapshot.ExitCode -ne 0) {
            throw "Smoke check failed: agyrs snapshot exited with $($snapshot.ExitCode)"
        }

        $pluginVerForManifest = $null
        if (Test-Path -LiteralPath $TargetManifestPath -PathType Leaf) {
            try {
                $pluginVerForManifest = [string](Get-Content -LiteralPath $TargetManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json).version
            } catch {
                $pluginVerForManifest = $null
            }
        }
        $binariesMap = [ordered]@{
            agyrs = [ordered]@{
                path = "bin/agyrs.exe"
                sha256 = Get-FileSha256Hex -Path $TargetExe
                bytes = (Get-Item -LiteralPath $TargetExe).Length
                version = $ver
                build_info = $codeBuildInfo
            }
        }
        if ($SkipRules) {
            # No rule write depends on the planning-time contents. Freeze the files
            # only while recording their actual state in the installation manifest.
            Watch-SyncPath $agPlan $destRule
            if (Test-Path -LiteralPath $destRule -PathType Leaf) {
                if ($hasRuleTemplate) {
                    Watch-SyncPath $agPlan $TargetRulesManifest
                    $action = Get-RuleSyncAction $destRule $ruleHash (Read-RulesHashManifest $TargetRulesManifest)
                    $RulesCustomized = $action -in 'preserve customized rule','overwrite customized rule'
                } elseif (Test-Path -LiteralPath $TargetInstallManifest -PathType Leaf) {
                    $previous = Get-Content -LiteralPath $TargetInstallManifest -Raw -Encoding UTF8 | ConvertFrom-Json
                    $RulesCustomized = (Get-ConfigField $previous rules_customized) -eq $true
                }
            }
        }
        $bundleFp = Collect-ManagedFileFingerprints -InstallDir $PluginDir
        $installManifestObj = [ordered]@{
            schema_version = 1
            plugin_name = "agyrs"
            plugin_version = $pluginVerForManifest
            mode = if ($HasShell) { "unified" } else { "code-only" }
            synced_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
            source = Get-SourceGitInfo -RootDir $RepoRoot -IsRepo $HasCargoToml
            binaries = $binariesMap
            bundle_sha256 = $bundleFp.bundle_sha256
            rules_customized = $RulesCustomized
            rules_skipped = [bool]$SkipRules
            hooks_customized = $hooksPlan.Customized
            managed_files = $bundleFp.files
        }
        $manifestJson = ($installManifestObj | ConvertTo-Json -Depth 10).Replace("`r`n", "`n") + "`n"
        # Only the installed image can supply the final smoke check and fingerprints.
        $priorCount = $agPlan.Items.Count
        Add-SyncItem $agPlan $TargetInstallManifest -Text $manifestJson
        if ($agPlan.Items.Count -gt $priorCount) {
            $manifestItem = $agPlan.Items[$priorCount]
            Publish-SyncItem -Item $manifestItem
            $agPlan.Expected[$TargetInstallManifest] = $manifestItem.After
        }
        Write-Host "==> Wrote install manifest -> $TargetInstallManifest (bundle=$($bundleFp.bundle_sha256.Substring(0, 12)))" -ForegroundColor Cyan
        if ($HostTarget -eq "All") { Test-AntigravityInstall -LocalOnly }
    }
    if ($HostTarget -eq "All") {
        Sync-CodexMarketplace -Candidate $codexCandidate -BeforePublish {
            Invoke-SyncPlan $agPlan $validateAntigravity
        }
    } else {
        Invoke-SyncPlan $agPlan $validateAntigravity
    }
} finally {
    Pop-Location
}
