<#
.SYNOPSIS
    Build once, install and verify Antigravity and Codex by default.
.DESCRIPTION
    Hot-swap bin/agyrs.exe, render mcp_config.json and hooks.json, and sync skills and routing rules.
    -HostTarget selects a single host. -InstallCodex:$false limits Codex to the marketplace.
    -SkipShell selects Antigravity code-only. -Verify checks existing installs without writing.
    -ToolLoading lazy removes per-tool eager settings; -ToolLoading eager enables preloading.
#>
[CmdletBinding()]
param(
    [string]$PluginDir = (Join-Path $env:USERPROFILE ".gemini\config\plugins\agyrs"),
    [string]$BinaryPath = "",
    [string]$ShellTools = "exec,exec_batch,log_read",
    [string]$ShellEagerTools = "exec",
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
    [switch]$NoReload,
    [switch]$DryRun,
    [switch]$Verify,
    [ValidateSet("Antigravity", "Codex", "All")]
    [string]$HostTarget = "All",
    [string]$CodexDir = "",
    [switch]$InstallCodex
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if (-not $PSBoundParameters.ContainsKey('HostTarget') -and ($SkipShell -or $SkipSkills)) {
    $HostTarget = 'Antigravity'
}
if (-not $PSBoundParameters.ContainsKey('InstallCodex')) {
    $InstallCodex = $HostTarget -ne 'Antigravity'
}

$DefaultCodeTools = @(
    "batch_search", "apply_edits", "quick_outline", "read_slices", "checkpoint", "analyze", "rename_symbol", "inspect", "code_actions", "trace", "verify_delta", "changes"
)
$DefaultCodeEagerTools = @("batch_search", "apply_edits", "quick_outline", "read_slices")
$DefaultShellTools = @("exec", "exec_batch", "log_read")
$DefaultShellEagerTools = @("exec")
$ValidShellTools = @(
    "exec", "exec_batch", "log_read",
    "job_start", "job_wait", "job_list", "job_kill"
)
$RetiredSkillDirs = @("agyrs-recon", "agyrs-atomic-refactor", "agyrs-cli", "agyrs-shell")

function Test-SameStringSet {
    param([string[]]$A, [string[]]$B)
    if ($A.Count -ne $B.Count) { return $false }
    foreach ($item in $A) {
        if ($B -cnotcontains $item) { return $false }
    }
    return $true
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
    $ReleaseExe = Join-Path $RepoRoot "target\release\agyrs.exe"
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

function Read-CandidateSchema {
    param([string]$Image, [string[]]$ProbeArgs)
    $originalEncoding = [Console]::OutputEncoding
    try {
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $schema = (& $Image @ProbeArgs) -join ""
        if ($LASTEXITCODE -ne 0 -or -not $schema) { throw "The candidate cannot serve the configured MCP tool selection. Rebuild the binary before syncing." }
        return $schema | ConvertFrom-Json
    } finally {
        [Console]::OutputEncoding = $originalEncoding
    }
}

if ($HostTarget -ne "Antigravity") {
    if (-not $CodexDir) { $CodexDir = Join-Path (Split-Path $RepoRoot -Parent) "agyrs-codex" }
    $CodexDir = Resolve-CallerAbsolutePath -InputPath $CodexDir -BaseDir $CallerCwd
    if ($SkipShell -or $SkipSkills) { throw "Codex requires the full plugin. Use -HostTarget Antigravity for partial sync." }
    . (Join-Path $PSScriptRoot "sync-codex.ps1")
    Test-CodexDestination
    if ($Verify -or $DryRun) {
        Sync-CodexMarketplace
        if ($HostTarget -eq "Codex") { return }
    }
} elseif ($InstallCodex -or $CodexDir) {
    throw "Select -HostTarget Codex or All to use Codex options."
}

function Test-AntigravityInstall {
    if ($HostTarget -eq 'All') {
        $codexEngine = Join-Path $CodexDir 'plugins\agyrs\bin\agyrs.exe'
        if ((Get-FileHash -LiteralPath $TargetExe).Hash -ne (Get-FileHash -LiteralPath $codexEngine).Hash) {
            throw 'Antigravity and Codex have different engine binaries. Run sync-plugin.ps1 to update both.'
        }
    }
    if (-not (Test-Path -LiteralPath $VerifyScriptPath -PathType Leaf)) {
        throw "Install verification script not found: $VerifyScriptPath"
    }
    $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
    if (-not $nodeCmd) {
        throw "Node.js (`node`) is required for -Verify."
    }
    $verifyArgs = @($VerifyScriptPath, "--plugin-dir", $PluginDir)
    if ($HasCargoToml) {
        $verifyArgs += "--check-source"
    }
    if ($SkipShell) {
        $verifyArgs += @("--mode", "code-only")
    }
    & $nodeCmd.Source @verifyArgs
    if ($LASTEXITCODE -ne 0) { throw "Antigravity installation verification failed." }
}

if ($Verify) {
    Test-AntigravityInstall
    return
}
if ($HostTarget -eq 'All' -and -not $DryRun -and -not (Get-Command node -ErrorAction SilentlyContinue)) {
    throw 'Node.js is required to verify the Antigravity installation.'
}

# Validate explicit binary and shell inputs upfront before mutating disk state.
if ($BinaryPath -and -not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
    throw "Expected agyrs binary not found: $BinaryPath"
}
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

function Invoke-Step {
    param(
        [string]$Label,
        [scriptblock]$Action
    )
    Write-Host "==> $Label" -ForegroundColor Cyan
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "Step failed ($LASTEXITCODE): $Label"
    }
}

function ConvertTo-JsonStringContent {
    param([string]$Value)
    return $Value.Replace('\', '\\').Replace('"', '\"')
}

function Write-Utf8NoBom {
    param(
        [string]$Path,
        [string]$Content
    )
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $Content, $utf8NoBom)
}

function Get-FileSha256Hex {
    param([string]$Path)
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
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

function Get-SourceGitInfo {
    param(
        [string]$RootDir,
        [bool]$IsRepo,
        [switch]$TrackedOnly
    )
    $info = [ordered]@{
        kind = if ($IsRepo) { "repo" } else { "archive" }
        git_sha = $null
        git_dirty = $null
    }
    if (-not $IsRepo) {
        return $info
    }
    $gitCmd = Get-Command git -ErrorAction SilentlyContinue
    if (-not $gitCmd) {
        return $info
    }
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $sha = (& $gitCmd.Source -C $RootDir rev-parse --short=12 HEAD 2>$null)
        if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace(($sha -join ""))) {
            $info["git_sha"] = ($sha -join "").Trim()
        }
        $porcelainArgs = @("-C", $RootDir, "status", "--porcelain")
        if ($TrackedOnly) {
            $porcelainArgs += "--untracked-files=no"
        }
        $porcelain = (& $gitCmd.Source @porcelainArgs 2>$null)
        if ($LASTEXITCODE -eq 0) {
            $info["git_dirty"] = -not [string]::IsNullOrWhiteSpace(($porcelain -join ""))
        }
    } catch {
        # Keep null provenance outside git repositories.
    } finally {
        $ErrorActionPreference = $prevPref
    }
    return $info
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

function Get-RuleSyncAction {
    param([string]$Destination, [string]$SourceHash, [hashtable]$PreviousHashes)
    if (-not (Test-Path -LiteralPath $Destination)) { return "create" }
    if (Test-Path -LiteralPath $Destination -PathType Container) { return "replace directory" }
    $installedHash = Get-FileSha256Hex -Path $Destination
    if ($installedHash -eq $SourceHash) { return "unchanged" }
    $name = Split-Path -Leaf $Destination
    if ($PreviousHashes[$name] -eq $installedHash) { return "upgrade default" }
    if ($ForceRules) { return "overwrite customized rule" }
    return "preserve customized rule"
}

function Write-RulesHashManifest {
    param(
        [string]$Path,
        [hashtable]$Hashes
    )
    $lines = @()
    foreach ($name in @($Hashes.Keys | Sort-Object)) {
        $lines += "$($Hashes[$name])  $name"
    }
    $content = if ($lines.Count -gt 0) { ($lines -join "`n") + "`n" } else { "" }
    Write-Utf8NoBom -Path $Path -Content $content
}

function Sync-DirectoryInPlace {
    param(
        [string]$SourceDir,
        [string]$DestDir,
        [string]$SkillText
    )
    # Sync files in place without deleting existing directories that a running host
    # (e.g. Antigravity's ReadDirectoryChangesW watcher) may hold open on Windows.
    [System.IO.Directory]::CreateDirectory($DestDir) | Out-Null
    $expected = @{}
    Get-ChildItem -LiteralPath $SourceDir -Force | ForEach-Object {
        $expected[$_.Name] = $true
        $destChild = Join-Path $DestDir $_.Name
        if ($_.PSIsContainer) {
            if ((Test-Path -LiteralPath $destChild -PathType Leaf)) {
                Remove-Item -LiteralPath $destChild -Force
            }
            Sync-DirectoryInPlace -SourceDir $_.FullName -DestDir $destChild
        } else {
            if ((Test-Path -LiteralPath $destChild -PathType Container)) {
                Remove-Item -LiteralPath $destChild -Recurse -Force
            }
            if ($SkillText -and $_.Name -eq "SKILL.md") {
                Write-Utf8NoBom -Path $destChild -Content $SkillText
            } else {
                Copy-Item -LiteralPath $_.FullName -Destination $destChild -Force
            }
        }
    }
    Get-ChildItem -LiteralPath $DestDir -Force | ForEach-Object {
        if (-not $expected.ContainsKey($_.Name)) {
            Remove-Item -LiteralPath $_.FullName -Recurse -Force
        }
    }
}

function Install-BinaryWithHotSwap {
    param(
        [string]$SourceExe,
        [string]$TargetPath,
        [string]$BinDir
    )
    $leaf = Split-Path -Leaf $TargetPath

    # Best-effort cleanup of stale renamed binaries from prior swaps.
    Get-ChildItem -LiteralPath $BinDir -Filter "$leaf.old.*" -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
    }

    $backupExe = $null
    if (Test-Path -LiteralPath $TargetPath) {
        $stamp = "$(Get-Date -Format 'yyyyMMddHHmmssfff')-$PID"
        $backupExe = Join-Path $BinDir "$leaf.old.$stamp"
        Write-Host "==> Renaming active plugin binary -> $(Split-Path -Leaf $backupExe)" -ForegroundColor Cyan
        Move-Item -LiteralPath $TargetPath -Destination $backupExe -Force
    }

    try {
        Write-Host "==> Copying release binary -> $TargetPath" -ForegroundColor Cyan
        Copy-Item -LiteralPath $SourceExe -Destination $TargetPath -Force
    } catch {
        if ($backupExe -and (Test-Path -LiteralPath $backupExe)) {
            if (Test-Path -LiteralPath $TargetPath) {
                Remove-Item -LiteralPath $TargetPath -Force -ErrorAction SilentlyContinue
            }
            if (-not (Test-Path -LiteralPath $TargetPath)) {
                Move-Item -LiteralPath $backupExe -Destination $TargetPath -Force -ErrorAction SilentlyContinue
            }
        }
        throw
    }

    return $backupExe
}

function Get-ConfigField {
    param($Document, [string]$Name)
    if ($null -ne $Document) {
        $field = $Document.PSObject.Properties[$Name]
        if ($null -ne $field) { return $field.Value }
    }
}

$CliOnlyTools = @("doctor", "port_listeners", "file_locks", "diff_impact", "dep_graph", "affected_tests", "symbol_refs", "repo_map", "pack_context", "diagnostics", "semantic_refs", "lsp_status")
$ReadOnlyDeniedTools = @("apply_edits", "checkpoint", "rename_symbol", "code_actions", "exec", "exec_batch", "job_start", "job_kill")

function Read-ToolSelection {
    param($Server, [string[]]$DefaultTools, [string[]]$DefaultEager)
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
    $enabled = @($enabled | Where-Object { $_ -notin $CliOnlyTools })
    $eager = @($eager | Where-Object { $_ -notin $CliOnlyTools })
    if ($profile -in @("code", "code+verify")) {
        $enabled = @($enabled | Where-Object { $_ -notin $ValidShellTools })
        if ($profile -eq "code") { $enabled = @($enabled | Where-Object { $_ -ne "verify_delta" }) }
    } elseif ($profile -eq "shell") {
        $enabled = @($enabled | Where-Object { $_ -in $ValidShellTools })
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
    $existingHotEnv = Get-ConfigField (Get-ConfigField $unified env) AGYRS_HOT_RELOAD
    $existingHotOptOut = ($null -ne $existingHotEnv) -and (([string]$existingHotEnv).Trim().ToLowerInvariant() -in @("0", "false", "no", "off"))
    if ($Existing -and $unified -and -not $ReplaceTemplates -and -not $override) {
        # Preserve existing unified mcpServers.agyrs; only strip CLI-only diagnostic names and sync --hot-reload.
        $argv = @((Get-ConfigField $unified args) | Where-Object { $null -ne $_ } | ForEach-Object { [string]$_ })
        $updatedSelection = $false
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
            $kept = @($names | Where-Object { $_ -notin $CliOnlyTools })
            if ($kept.Count -eq $names.Count) { continue }
            if (-not $kept.Count -and $flag -eq "--tools") {
                throw "The configured MCP tools are now CLI-only. Select an MCP tool in mcp_config.json before syncing."
            }
            $value = if ($kept.Count) { $kept -join "," } else { "none" }
            $argv[$i] = if ($inline) { "$flag=$value" } else { $value }
            $unified | Add-Member -NotePropertyName args -NotePropertyValue $argv -Force
            $updatedSelection = $true
        }
        if ($existingHotOptOut -and ($argv -ccontains "--hot-reload")) {
            $argv = @($argv | Where-Object { $_ -cne "--hot-reload" })
            $unified | Add-Member -NotePropertyName args -NotePropertyValue $argv -Force
            $updatedSelection = $true
        } elseif (-not $existingHotOptOut -and ($argv -cnotcontains "--hot-reload") -and ($argv -cnotcontains "--hot-reload-worker")) {
            $ipcIndex = [Array]::IndexOf($argv, "--ipc")
            if ($ipcIndex -ge 0) {
                $prefix = if ($ipcIndex -gt 0) { @($argv[0..($ipcIndex - 1)]) } else { @() }
                $suffix = @($argv[$ipcIndex..($argv.Count - 1)])
                $argv = @($prefix + "--hot-reload" + $suffix)
            } else {
                $argv = @($argv + "--hot-reload")
            }
            $unified | Add-Member -NotePropertyName args -NotePropertyValue $argv -Force
            $updatedSelection = $true
        }
        $settings = Get-ConfigField $unified tools
        foreach ($name in $CliOnlyTools) {
            if ($null -ne (Get-ConfigField $settings $name)) {
                $settings.PSObject.Properties.Remove($name)
                $updatedSelection = $true
            }
        }
        if ($correctCommand -and -not $updatedSelection) { return $null }
        $unified | Add-Member -NotePropertyName command -NotePropertyValue $TargetExe -Force
        return ($doc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
    }
    $defaultCode = Read-ToolSelection $base ($DefaultCodeTools + $DefaultShellTools) ($DefaultCodeEagerTools + $DefaultShellEagerTools)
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
        $hasHotReloadFlag = $current.OtherArgs -ccontains "--hot-reload"
        $hasHotArg = $hasHotReloadFlag -or ($current.OtherArgs -ccontains "--hot-reload-worker")
        $hotStateAligned = if ($existingHotOptOut) { -not $hasHotReloadFlag } else { $hasHotArg }
        if ($correctCommand -and $SkipShell -and $current.Profile -eq "code" -and $hotStateAligned -and -not $ExplicitShellTools -and -not $ExplicitShellEager -and -not $ExplicitShellBash) { return $null }
    }
    if ($ExplicitShellTools) { $shellChoice.Enabled = $ShellToolList }
    if ($ExplicitShellEager) { $shellChoice.Eager = $ShellEagerList }
    if ($SkipShell) {
        $shellChoice.Enabled = @()
        $codeChoice.Enabled = @($codeChoice.Enabled | Where-Object { $_ -ne "verify_delta" })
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
        if ("verify_delta" -in $enabled) { "code+verify" } else { "code" }
    } elseif (-not $hasEnabledCode) { "shell" } else { "all" }
    $eagerValue = if ($eager.Count) { $eager -join "," } else { "none" }

    $envMap = [ordered]@{}
    if ($hasEnabledShell) {
        $envMap["AGYRS_SHELL_COMPACT_DEFAULT"] = "1"
        $envMap["AGYRS_SHELL_STRUCTURED_CONTENT"] = "0"
        $envMap["AGYRS_SHELL_REQUIRE_CWD"] = "0"
        $envMap["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"] = "10200"
        $envMap["AGYRS_SHELL_SCRUB_ENV"] = "0"
    }
    if ($null -ne (Get-ConfigField $base env)) {
        foreach ($property in $base.env.PSObject.Properties) {
            if (-not $hasEnabledShell -and $property.Name.StartsWith("AGYRS_SHELL_", [System.StringComparison]::Ordinal)) {
                continue
            }
            $envMap[$property.Name] = $property.Value
        }
    }
    if ($null -ne (Get-ConfigField $sourceEntry env)) {
        foreach ($property in $sourceEntry.env.PSObject.Properties) {
            if (-not $hasEnabledShell -and $property.Name.StartsWith("AGYRS_SHELL_", [System.StringComparison]::Ordinal)) {
                continue
            }
            $envMap[$property.Name] = $property.Value
        }
    }
    if ($ReplaceTemplates) {
        $existingDirs = Get-ConfigField (Get-ConfigField $unified env) AGYRS_READ_ONLY_DIRS
        if ($null -ne $existingDirs) { $envMap["AGYRS_READ_ONLY_DIRS"] = $existingDirs }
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

    $hotEnvVal = if ($envMap.Contains("AGYRS_HOT_RELOAD")) { ([string]$envMap["AGYRS_HOT_RELOAD"]).Trim().ToLowerInvariant() } else { "" }
    $hotOptOut = $hotEnvVal -in @("0", "false", "no", "off")
    $extrasWithoutHotReload = @($extras | Where-Object { $_ -cne "--hot-reload" })
    $allDefaultTools = @($DefaultCodeTools + $DefaultShellTools)
    $allDefaultEager = @($DefaultCodeEagerTools + $DefaultShellEagerTools)
    $isDefaultAll = ($profile -eq "all") -and (-not $readOnlyMerged) `
        -and (Test-SameStringSet -A $enabled -B $allDefaultTools) `
        -and (Test-SameStringSet -A $eager -B $allDefaultEager)
    $isDefaultCode = ($profile -eq "code") -and (-not $readOnlyMerged) `
        -and (Test-SameStringSet -A $enabled -B @($DefaultCodeTools | Where-Object { $_ -ne "verify_delta" })) `
        -and (Test-SameStringSet -A $eager -B $DefaultCodeEagerTools)
    if ($isDefaultAll) {
        $coreArgs = @()
    } elseif ($isDefaultCode) {
        $coreArgs = @("--profile", "code")
    } else {
        $coreArgs = @("--profile", $profile, "--tools", ($enabled -join ","), "--eager-tools", $eagerValue)
    }
    if (-not $hotOptOut -and ($extras -cnotcontains "--hot-reload-worker")) {
        $coreArgs += "--hot-reload"
    }
    $argsList = $coreArgs + $extrasWithoutHotReload

    $server = [ordered]@{ command = $TargetExe; args = $argsList; env = $envMap }
    if ($null -ne $sourceEntry) {
        foreach ($property in $sourceEntry.PSObject.Properties) {
            if ($property.Name -notin @("command", "args", "env", "tools")) { $server[$property.Name] = $property.Value }
        }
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
        $hints += "legacy AGYRS_MAX_INLINE_BYTES=16384 (default is now 10200)"
    }
    if ($ShellEnabled) {
        $previewBytes = Get-ConfigField $existingEnv AGYRS_SHELL_DEFAULT_PREVIEW_BYTES
        if ($null -eq $previewBytes -or [string]::IsNullOrWhiteSpace([string]$previewBytes)) {
            $hints += "missing AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=10200"
        } elseif (([string]$previewBytes).Trim() -in @("4096", "16384")) {
            $trimmedPreview = ([string]$previewBytes).Trim()
            $hints += "legacy AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=$trimmedPreview (default is now 10200)"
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
$DefaultGitBash = "C:\Program Files\Git\usr\bin\bash.exe"
$template = Get-Content -LiteralPath $SourceMcpTemplate -Raw -Encoding UTF8 | ConvertFrom-Json
$existingConfig = if ($HostTarget -ne "Codex" -and (Test-Path -LiteralPath $TargetMcpConfig -PathType Leaf)) {
    $existingJson = Get-Content -LiteralPath $TargetMcpConfig -Raw -Encoding UTF8
    $existingJson | ConvertFrom-Json
}
# The renderer updates its input in place. Keep the installed entry for the preview.
$beforeEntry = if ($DryRun -and $null -ne $existingConfig) {
    Get-ConfigField (Get-ConfigField ($existingJson | ConvertFrom-Json) mcpServers) agyrs
}
$renderedConfig = Render-McpConfigJson -Template $template -Existing $existingConfig -ReplaceTemplates:$ForceTemplates
$configDoc = if ($null -ne $renderedConfig) { $renderedConfig | ConvertFrom-Json } else { $existingConfig }
$templateDefaults = Read-ToolSelection $template.mcpServers.agyrs ($DefaultCodeTools + $DefaultShellTools) ($DefaultCodeEagerTools + $DefaultShellEagerTools)
if ($PSBoundParameters.ContainsKey("ToolLoading")) {
    $selection = Read-ToolSelection $configDoc.mcpServers.agyrs $templateDefaults.Enabled $templateDefaults.Eager
    Set-ToolLoading $configDoc.mcpServers.agyrs $selection $ToolLoading
    $renderedConfig = ($configDoc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
}
$candidateSelection = Read-ToolSelection $configDoc.mcpServers.agyrs $templateDefaults.Enabled $templateDefaults.Eager
$HasShell = ($candidateSelection.Profile -ne "code") -and (@($candidateSelection.Enabled | Where-Object { $_ -in $ValidShellTools }).Count -gt 0)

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

    $EffectiveRulePath = if ($HasShell) {
        $SourceWindowsRulePath
    } else {
        $SourceWindowsCodeRulePath
    }

    $hookCmdBin = if ($TargetExe -match '\s') { "`"$TargetExe`"" } else { $TargetExe }
    $jsonHookBin = ConvertTo-JsonStringContent -Value $hookCmdBin
    $defaultHooks = if (Test-Path -LiteralPath $SourceHooksTemplate -PathType Leaf) {
        (Get-Content -LiteralPath $SourceHooksTemplate -Raw -Encoding UTF8).Replace("__AGYRS_BIN_CMD__", $jsonHookBin)
    }
    $renderHooks = ($null -ne $defaultHooks -and ($ForceTemplates -or -not (Test-Path -LiteralPath $TargetHooksConfig)))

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
            $upgradeHints = @(Get-PreservedMcpUpgradeHints -ConfigDoc $configDoc -ShellEnabled:$HasShell)
            if ($upgradeHints.Count -gt 0) {
                $hintNames = $upgradeHints -replace '=.*$', ''
                Write-Host "[DryRun] NOTICE: Review preserved settings ($($hintNames -join '; '))." -ForegroundColor Yellow
            }
        }
        if ($renderHooks) {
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
        } elseif (Test-Path -LiteralPath $EffectiveRulePath -PathType Leaf) {
            $destRule = Join-Path $TargetRulesDir "AGENTS.md"
            $action = Get-RuleSyncAction $destRule (Get-FileSha256Hex $EffectiveRulePath) (Read-RulesHashManifest $TargetRulesManifest)
            Write-Host "[DryRun] Rule action: $action ($destRule)"
            if (Test-Path -LiteralPath $TargetRulesDir -PathType Container) {
                Get-ChildItem -LiteralPath $TargetRulesDir | Where-Object { $_.Name -ne "AGENTS.md" } | ForEach-Object {
                    Write-Host "[DryRun] Would remove stale rule entry: $($_.FullName)"
                }
            }
        }
        Write-Host "[DryRun] Would write dual-fingerprint install manifest -> $TargetInstallManifest" -ForegroundColor Yellow
        if ($HostTarget -eq 'All') { Write-Host '[DryRun] Would verify Antigravity and compare both engines' }
        return
    }

    if ($AutoDetectedSiblingBinary) {
        Write-Host "==> Auto-detected prebuilt binary: $ReleaseExe" -ForegroundColor Cyan
    } elseif (-not $BinaryPath) {
        if (-not $HasCargoToml) {
            throw "Neither Cargo.toml nor prebuilt sibling binary ($SiblingReleaseExe) was found in $RepoRoot. Pass -BinaryPath explicitly."
        }
        if (-not $SkipChecks) {
            Invoke-Step "cargo clippy --workspace --all-targets -- -D warnings" {
                cargo clippy --workspace --all-targets -- -D warnings
            }
            if (Get-Command "cargo-nextest" -ErrorAction SilentlyContinue) {
                Invoke-Step "cargo nextest run --workspace" {
                    cargo nextest run --workspace --status-level fail --success-output final
                }
            } else {
                Invoke-Step "cargo test --workspace" {
                    cargo test --workspace
                }
            }
        }

        $buildGit = Get-SourceGitInfo -RootDir $RepoRoot -IsRepo $HasCargoToml -TrackedOnly
        $prevBuildSha = $env:AGYRS_BUILD_GIT_SHA
        $prevBuildDirty = $env:AGYRS_BUILD_GIT_DIRTY
        $injectedBuildSha = $false
        $injectedBuildDirty = $false
        try {
            if (-not $prevBuildSha -and $buildGit.git_sha) {
                $env:AGYRS_BUILD_GIT_SHA = $buildGit.git_sha
                $injectedBuildSha = $true
            }
            if (-not $prevBuildDirty -and $null -ne $buildGit.git_dirty) {
                $env:AGYRS_BUILD_GIT_DIRTY = if ($buildGit.git_dirty) { "true" } else { "false" }
                $injectedBuildDirty = $true
            }
            Invoke-Step "cargo build --release -p agyrs-app" {
                cargo build --release -p agyrs-app
            }
        } finally {
            if ($injectedBuildSha) {
                Remove-Item Env:AGYRS_BUILD_GIT_SHA -ErrorAction SilentlyContinue
            }
            if ($injectedBuildDirty) {
                Remove-Item Env:AGYRS_BUILD_GIT_DIRTY -ErrorAction SilentlyContinue
            }
        }
    }

    if (-not (Test-Path -LiteralPath $ReleaseExe -PathType Leaf)) {
        throw "Expected release binary not found: $ReleaseExe"
    }

    # Check the input image and its actual tool filters before replacing an installed image.
    $candidateVersion = (& $ReleaseExe --version) -join " "
    $pluginVersion = (Get-Content -LiteralPath $SourceManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json).version
    if ($LASTEXITCODE -ne 0 -or $candidateVersion.Trim() -ne "agyrs $pluginVersion") {
        throw "The candidate binary version does not match plugin.json ($pluginVersion)."
    }
    if ($HostTarget -eq "Codex") {
        Sync-CodexMarketplace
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
    $probe = Read-CandidateSchema $ReleaseExe $probeArgs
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

    [System.IO.Directory]::CreateDirectory($PluginBinDir) | Out-Null

    $previousExe = Install-BinaryWithHotSwap -SourceExe $ReleaseExe -TargetPath $TargetExe -BinDir $PluginBinDir
    if ($null -ne $renderedConfig) {
        Write-Host "==> Updating MCP configuration -> $TargetMcpConfig" -ForegroundColor Cyan
        $pending = "$TargetMcpConfig.tmp.$PID"
        $savedConfig = "$TargetMcpConfig.old.$PID"
        try {
            Write-Utf8NoBom -Path $pending -Content $renderedConfig
            if (Test-Path -LiteralPath $TargetMcpConfig -PathType Leaf) {
                [System.IO.File]::Replace($pending, $TargetMcpConfig, $savedConfig)
            } else {
                [System.IO.File]::Move($pending, $TargetMcpConfig)
            }
        } catch {
            if ($previousExe) {
                Move-Item -LiteralPath $previousExe -Destination $TargetExe -Force
            } else {
                Remove-Item -LiteralPath $TargetExe -Force
            }
            if ((Test-Path -LiteralPath $savedConfig) -and -not (Test-Path -LiteralPath $TargetMcpConfig)) {
                Move-Item -LiteralPath $savedConfig -Destination $TargetMcpConfig
            }
            throw
        } finally {
            if (Test-Path -LiteralPath $pending) { Remove-Item -LiteralPath $pending -Force }
        }
        if (Test-Path -LiteralPath $savedConfig) { Remove-Item -LiteralPath $savedConfig -Force }
    }
    if ($null -ne $existingConfig -and -not $ForceTemplates) {
        $upgradeHints = @(Get-PreservedMcpUpgradeHints -ConfigDoc $configDoc -ShellEnabled:$HasShell)
        if ($upgradeHints.Count -gt 0) {
            Write-Host "NOTICE: Existing mcp_config.json was preserved without overwriting ($($upgradeHints -join '; ')). Review mcp_config.json manually or pass -ForceTemplates to restore defaults." -ForegroundColor Yellow
        }
    }
    if ($previousExe) { Remove-Item -LiteralPath $previousExe -Force -ErrorAction SilentlyContinue }

    if (Test-Path -LiteralPath $SourceManifestPath) {
        Copy-Item -LiteralPath $SourceManifestPath -Destination $TargetManifestPath -Force
    }
    if (Test-Path -LiteralPath $SourceLicensePath) {
        Copy-Item -LiteralPath $SourceLicensePath -Destination (Join-Path $PluginDir "LICENSE") -Force
    }
    if (Test-Path -LiteralPath $SourceAssetsDir) {
        Sync-DirectoryInPlace -SourceDir $SourceAssetsDir -DestDir $TargetAssetsDir
    }

    $hooksCustomized = $false
    if ($renderHooks) {
        Write-Host "==> Rendering hooks.json -> $TargetHooksConfig" -ForegroundColor Cyan
        Write-Utf8NoBom -Path $TargetHooksConfig -Content $defaultHooks
    } elseif (Test-Path -LiteralPath $TargetHooksConfig -PathType Leaf) {
        $installedHooks = Get-Content -LiteralPath $TargetHooksConfig -Raw -Encoding UTF8
        $hooksCustomized = ($installedHooks -replace "\r\n", "`n") -cne ($defaultHooks -replace "\r\n", "`n")
        $hookHints = @(Get-PreservedHooksUpgradeHints -HooksPath $TargetHooksConfig)
        if ($hookHints.Count -gt 0) {
            Write-Host "NOTICE: Existing hooks.json was preserved without overwriting ($($hookHints -join '; ')). Pass -ForceTemplates or update hooks.json manually to enable." -ForegroundColor Yellow
        }
    }

    if (-not $SkipSkills -and (Test-Path -LiteralPath $SourceSkillsDir)) {
        Write-Host "==> Syncing skills/ -> $TargetSkillsDir" -ForegroundColor Cyan
        [System.IO.Directory]::CreateDirectory($TargetSkillsDir) | Out-Null
        foreach ($name in $sourceSkills.Keys) {
            $destSkill = Join-Path $TargetSkillsDir $name
            Sync-DirectoryInPlace -SourceDir (Join-Path $SourceSkillsDir $name) -DestDir $destSkill -SkillText $sourceSkills[$name]
        }
        Get-ChildItem -LiteralPath $TargetSkillsDir -Directory | ForEach-Object {
            if (-not $sourceSkills.ContainsKey($_.Name) -or ($RetiredSkillDirs -contains $_.Name)) {
                Write-Host "    Removing stale skill: $($_.Name)" -ForegroundColor DarkYellow
                Remove-Item -LiteralPath $_.FullName -Recurse -Force
            }
        }
    }

    $RulesCustomized = $false
    if (-not $SkipRules -and (Test-Path -LiteralPath $EffectiveRulePath -PathType Leaf)) {
        Write-Host "==> Syncing rules/ -> $TargetRulesDir" -ForegroundColor Cyan
        [System.IO.Directory]::CreateDirectory($TargetRulesDir) | Out-Null
        $oldHashes = Read-RulesHashManifest -Path $TargetRulesManifest
        $newHashes = @{}
        $ruleName = "AGENTS.md"
        $destRule = Join-Path $TargetRulesDir $ruleName
        $srcHash = Get-FileSha256Hex -Path $EffectiveRulePath

        $action = Get-RuleSyncAction $destRule $srcHash $oldHashes
        if ($action -eq "preserve customized rule") {
            Write-Host "    Preserving customized rule: $ruleName (pass -ForceRules to overwrite)" -ForegroundColor Yellow
            $RulesCustomized = $true
            if ($oldHashes.ContainsKey($ruleName)) { $newHashes[$ruleName] = $oldHashes[$ruleName] }
        } else {
            if ($action -eq "replace directory") { Remove-Item -LiteralPath $destRule -Recurse -Force }
            if ($action -ne "unchanged") {
                if ($action -eq "upgrade default") {
                    Write-Host "    Upgrading unmodified default rule: $ruleName" -ForegroundColor Cyan
                } elseif ($action -eq "overwrite customized rule") {
                    Write-Host "    Overwriting rule (-ForceRules): $ruleName" -ForegroundColor DarkYellow
                }
                Copy-Item -LiteralPath $EffectiveRulePath -Destination $destRule -Force
            }
            $newHashes[$ruleName] = $srcHash
        }

        Get-ChildItem -LiteralPath $TargetRulesDir | ForEach-Object {
            if ($_.Name -ne $ruleName) {
                Write-Host "    Removing stale rule entry: $($_.Name)" -ForegroundColor DarkYellow
                Remove-Item -LiteralPath $_.FullName -Recurse -Force
            }
        }
        Write-RulesHashManifest -Path $TargetRulesManifest -Hashes $newHashes
    } elseif ($SkipRules) {
        $destRule = Join-Path $TargetRulesDir "AGENTS.md"
        if (Test-Path -LiteralPath $destRule -PathType Leaf) {
            if (Test-Path -LiteralPath $EffectiveRulePath -PathType Leaf) {
                $dstNorm = Get-NormalizedFileSha256Hex -Path $destRule
                $srcNorm = Get-NormalizedFileSha256Hex -Path $EffectiveRulePath
                if ($dstNorm -ne $srcNorm) {
                    $RulesCustomized = $true
                }
            } elseif (Test-Path -LiteralPath $TargetInstallManifest -PathType Leaf) {
                try {
                    $prevManifest = Get-Content -LiteralPath $TargetInstallManifest -Raw -Encoding UTF8 | ConvertFrom-Json
                    if ($prevManifest.rules_customized -eq $true) {
                        $RulesCustomized = $true
                    }
                } catch {}
            }
        }
    }

    Write-Host "==> Running smoke checks against installed binary" -ForegroundColor Cyan
    $ver = (& $TargetExe --version) -join " "
    if ($LASTEXITCODE -ne 0) {
        throw "Smoke check failed: agyrs --version exited with $LASTEXITCODE"
    }
    $ver = $ver.Trim()
    Write-Host "    $ver" -ForegroundColor Green
    $codeBuildInfo = Try-GetBinaryBuildInfo -ExePath $TargetExe

    $null = & $TargetExe snapshot $RepoRoot --max-bytes 1200
    if ($LASTEXITCODE -ne 0) {
        throw "Smoke check failed: agyrs snapshot exited with $LASTEXITCODE"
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
        hooks_customized = $hooksCustomized
        managed_files = $bundleFp.files
    }
    $manifestJson = ($installManifestObj | ConvertTo-Json -Depth 10).Replace("`r`n", "`n") + "`n"
    Write-Utf8NoBom -Path $TargetInstallManifest -Content $manifestJson
    Write-Host "==> Wrote install manifest -> $TargetInstallManifest (bundle=$($bundleFp.bundle_sha256.Substring(0, 12)))" -ForegroundColor Cyan

    if (-not $NoReload) {
        $newExeSha = $binariesMap.agyrs.sha256
        $reloadRaw = (& $TargetExe reload --plugin-dir $PluginDir --expected-sha256 $newExeSha --json) -join ""
        $reloadCode = $LASTEXITCODE
        $reloadJson = $null
        if ($reloadRaw) {
            try { $reloadJson = $reloadRaw | ConvertFrom-Json } catch {}
        }
        if ($reloadJson) {
            $reloadStatus = [string](Get-ConfigField $reloadJson "status")
            $reloadMatched = Get-ConfigField $reloadJson "matched"
            $reloadResults = @(Get-ConfigField $reloadJson "results" | Where-Object { $null -ne $_ })
            $resetSessions = @($reloadResults | Where-Object { (Get-ConfigField $_ "checkpoints_reset") -eq $true }).Count
            $hasCheckpointReset = ((Get-ConfigField $reloadJson "checkpoints_reset") -eq $true) -or ($resetSessions -gt 0)
            switch ($reloadStatus) {
                "none" {
                    Write-Host "    No active --hot-reload supervisor detected (changes take effect on next session)." -ForegroundColor DarkGray
                }
                "reloaded" {
                    Write-Host "==> Hot-reloaded $reloadMatched active MCP session(s)" -ForegroundColor Green
                }
                "deferred" {
                    Write-Host "==> Hot-reload deferred for active job(s)/call(s); will swap automatically when idle." -ForegroundColor Yellow
                }
                "unchanged" {
                    Write-Host "==> Active MCP worker already matches installed binary SHA-256." -ForegroundColor Cyan
                }
                default {
                    Write-Warning "Hot-reload reported status='$reloadStatus' (exit=$reloadCode); restart host if needed: $reloadRaw"
                }
            }
            if ($hasCheckpointReset) {
                $scope = if ($resetSessions -gt 0) { " in $resetSessions session(s)" } else { "" }
                Write-Warning "Hot-reload cleared active in-memory checkpoints$scope (in-memory edit snapshots are not preserved across worker replacement)."
            }
        } elseif ($reloadCode -ne 0) {
            Write-Warning "Hot-reload check exited with $reloadCode; restart host if needed."
        }
    }

    if ($HostTarget -eq "All") {
        Sync-CodexMarketplace
        Test-AntigravityInstall
    }
    Write-Host "Plugin sync completed cleanly." -ForegroundColor Green
} finally {
    Pop-Location
}
