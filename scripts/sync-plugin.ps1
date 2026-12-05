<#
.SYNOPSIS
    Install the Windows agyrs plugin and migrate its code and shell MCP entries.
.DESCRIPTION
    Hot-swap bin/agyrs.exe, render the session hook, and sync skills and routing rules.
    -SkipShell selects the code profile. -Verify checks an existing install.
#>
[CmdletBinding()]
param(
    [string]$PluginDir = (Join-Path $env:USERPROFILE ".gemini\config\plugins\agyrs"),
    [string]$BinaryPath = "",
    [string]$ShellTools = "exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill",
    [string]$ShellEagerTools = "exec",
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
    [switch]$Verify
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$DefaultCodeTools = @(
    "batch_search", "apply_edits", "quick_outline",
    "diff_impact", "dep_graph", "read_slices", "checkpoint"
)
$DefaultCodeEagerTools = @("batch_search", "apply_edits")
$DefaultShellEagerTools = @("exec")
$ValidShellTools = @(
    "exec", "exec_batch", "log_read",
    "job_start", "job_wait", "job_list", "job_kill"
)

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
$SourceUnixRulePath = Join-Path $SourceRulesDir "AGENTS.unix.md"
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
$TargetShellExe = Join-Path $PluginBinDir "agyrs-shell.exe"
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

if ($Verify) {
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
    exit $LASTEXITCODE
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
        [string]$DestDir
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
            Copy-Item -LiteralPath $_.FullName -Destination $destChild -Force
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

$CliOnlyDiagnostics = @("doctor", "wsl_doctor", "port_listeners", "file_locks")
$ReadOnlyDeniedTools = @("apply_edits", "checkpoint", "exec", "exec_batch", "job_start", "job_kill")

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
    $workspace = $null
    $readOnly = $false
    $argv = @((Get-ConfigField $Server args) | Where-Object { $null -ne $_ })
    for ($i = 0; $i -lt $argv.Count; $i++) {
        $option, $value = $argv[$i] -split "=", 2
        if ($option -in @("--tools", "--eager-tools", "--profile", "--workspace")) {
            if ($null -eq $value) {
                $i++
                if ($i -ge $argv.Count) { throw "Missing value for $option in mcp_config.json" }
                $value = $argv[$i]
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
    $enabled = @($enabled | Where-Object { $_ -notin $CliOnlyDiagnostics })
    $eager = @($eager | Where-Object { $_ -notin $CliOnlyDiagnostics })
    if ($profile -eq "code") {
        $enabled = @($enabled | Where-Object { $_ -notin $ValidShellTools })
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
    $code = Get-ConfigField $servers code
    $shell = Get-ConfigField $servers shell
    $legacy = $null -ne $code -or $null -ne $shell
    $unified = Get-ConfigField $servers agyrs
    $updatedDefaults = $false
    foreach ($entry in @($unified, $code, $shell)) {
        $envSettings = Get-ConfigField $entry env
        foreach ($oldDefault in @{ AGYRS_MAX_INLINE_BYTES = "16384"; AGYRS_SHELL_DEFAULT_PREVIEW_BYTES = "16384" }.GetEnumerator()) {
            if ((Get-ConfigField $envSettings $oldDefault.Key) -eq $oldDefault.Value) {
                $envSettings.PSObject.Properties[$oldDefault.Key].Value = Get-ConfigField $base.env $oldDefault.Key
                $updatedDefaults = $true
            }
        }
    }
    $override = $ExplicitShellTools -or $ExplicitShellEager -or $ExplicitShellBash -or $ExplicitScrubEnv -or $ExplicitPreserveEnv -or $SkipShell
    $correctCommand = (Get-ConfigField $unified command) -eq $TargetExe
    $existingHotEnv = Get-ConfigField (Get-ConfigField $unified env) AGYRS_HOT_RELOAD
    $existingHotOptOut = ($null -ne $existingHotEnv) -and (([string]$existingHotEnv).Trim().ToLowerInvariant() -in @("0", "false", "no", "off"))
    if ($Existing -and $unified -and -not $legacy -and -not $ReplaceTemplates -and -not $override) {
        # Upgrade only an exact former default allowlist and sync --hot-reload. Preserve custom filters and all other fields.
        $argv = @((Get-ConfigField $unified args) | Where-Object { $null -ne $_ } | ForEach-Object { [string]$_ })
        $index = [Array]::IndexOf($argv, "--tools")
        $updatedSelection = $false
        if ($index -ge 0 -and $index + 1 -lt $argv.Count) {
            $oldCode = "batch_search,apply_edits,quick_outline,diff_impact,dep_graph"
            $oldShell = ",exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill"
            $value = $argv[$index + 1]
            if ($value -ceq $oldCode -or $value -ceq ($oldCode + $oldShell)) {
                $argv[$index + 1] = $value.Replace($oldCode, "$oldCode,read_slices,checkpoint")
                $unified | Add-Member -NotePropertyName args -NotePropertyValue $argv -Force
                $updatedSelection = $true
            }
        }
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
            $kept = @($names | Where-Object { $_ -notin $CliOnlyDiagnostics })
            if ($kept.Count -eq $names.Count) { continue }
            if (-not $kept.Count -and $flag -eq "--tools") {
                throw "The configured MCP tools are now CLI-only diagnostics. Select an MCP tool in mcp_config.json before syncing."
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
        foreach ($name in $CliOnlyDiagnostics) {
            if ($null -ne (Get-ConfigField $settings $name)) {
                $settings.PSObject.Properties.Remove($name)
                $updatedSelection = $true
            }
        }
        if ($correctCommand -and -not $updatedSelection -and -not $updatedDefaults) { return $null }
        $unified | Add-Member -NotePropertyName command -NotePropertyValue $TargetExe -Force
        return ($doc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
    }
    $defaultCode = Read-ToolSelection $base ($DefaultCodeTools + $ValidShellTools) ($DefaultCodeEagerTools + $DefaultShellEagerTools)
    $defaultCode.Enabled = @($defaultCode.Enabled | Where-Object { $_ -notin $ValidShellTools })
    $defaultCode.Eager = @($defaultCode.Eager | Where-Object { $_ -notin $ValidShellTools })
    $codeChoice = Read-ToolSelection $code $defaultCode.Enabled $defaultCode.Eager
    $shellChoice = Read-ToolSelection $shell $ShellToolList $ShellEagerList
    $sourceEntries = @($code, $shell)
    $readOnlyMerged = $false
    if ($Existing -and $unified -and -not $ReplaceTemplates) {
        $current = Read-ToolSelection $unified (@($defaultCode.Enabled) + $ShellToolList) (@($defaultCode.Eager) + $ShellEagerList)
        $codeChoice.Enabled = @($current.Enabled | Where-Object { $_ -in $defaultCode.Enabled -and $current.Profile -ne "shell" })
        $shellChoice.Enabled = @($current.Enabled | Where-Object { $_ -in $ValidShellTools -and $current.Profile -ne "code" })
        $codeChoice.Eager = @($current.Eager | Where-Object { $_ -in $defaultCode.Enabled })
        $shellChoice.Eager = @($current.Eager | Where-Object { $_ -in $ValidShellTools })
        $codeChoice.OtherArgs = @($current.OtherArgs)
        $codeChoice.Workspace = $current.Workspace
        $readOnlyMerged = $current.ReadOnly
        $shellChoice.OtherArgs = @()
        $sourceEntries = @($unified)
        $hasHotReloadFlag = $current.OtherArgs -ccontains "--hot-reload"
        $hasHotArg = $hasHotReloadFlag -or ($current.OtherArgs -ccontains "--hot-reload-worker")
        $hotStateAligned = if ($existingHotOptOut) { -not $hasHotReloadFlag } else { $hasHotArg }
        if ($correctCommand -and $SkipShell -and $current.Profile -eq "code" -and $hotStateAligned -and -not $ExplicitShellTools -and -not $ExplicitShellEager -and -not $ExplicitShellBash -and -not $legacy -and -not $updatedDefaults) { return $null }
    } elseif ($legacy -and -not $ReplaceTemplates) {
        $readOnlyMerged = $codeChoice.ReadOnly -or $shellChoice.ReadOnly
    }
    if ($legacy -and -not $code -and -not $ReplaceTemplates -and -not $unified) { $codeChoice.Enabled = @() }
    if ($legacy -and -not $shell -and -not $ReplaceTemplates -and -not $unified) { $shellChoice.Enabled = @() }
    if ($ExplicitShellTools) { $shellChoice.Enabled = $ShellToolList }
    if ($ExplicitShellEager) { $shellChoice.Eager = $ShellEagerList }
    if ($SkipShell) { $shellChoice.Enabled = @() }
    $enabled = @(@($codeChoice.Enabled) + @($shellChoice.Enabled) | Where-Object { $_ } | Select-Object -Unique)
    $extras = @()
    if (-not $Existing -or $ReplaceTemplates) {
        $extras += @($defaultCode.OtherArgs)
    }
    # Preserve option/value pairs, including repeated directory grants, while deduplicating standalone flags.
    $extras = @(Merge-ExtraArgs (@($extras) + @($codeChoice.OtherArgs) + @($shellChoice.OtherArgs)))
    if ($readOnlyMerged) {
        $enabled = @($enabled | Where-Object { $_ -notin $ReadOnlyDeniedTools })
        if ($extras -notcontains "--read-only") { $extras += "--read-only" }
    }
    if (-not $enabled) { throw "Migrated tool filter has no enabled tools." }
    $eager = @(@($codeChoice.Eager) + @($shellChoice.Eager) | Where-Object { $_ -in $enabled } | Select-Object -Unique)
    $roots = @(@($codeChoice.Workspace, $shellChoice.Workspace) | Where-Object { $_ } | Select-Object -Unique)
    if ($roots.Count -gt 1) { throw "The two legacy MCP entries set different --workspace roots ($($roots -join ', ')). Select a shared workspace in mcp_config.json before migrating." }
    if ($roots.Count) { $extras += @("--workspace", $roots[0]) }
    $hasEnabledShell = @($enabled | Where-Object { $_ -in $ValidShellTools }).Count -gt 0
    $hasEnabledCode = @($enabled | Where-Object { $_ -notin $ValidShellTools }).Count -gt 0
    $profile = if ($SkipShell -or -not $hasEnabledShell) { "code" } elseif (-not $hasEnabledCode) { "shell" } else { "all" }
    $eagerValue = if ($eager.Count) { $eager -join "," } else { "none" }

    $envMap = [ordered]@{}
    if ($profile -ne "code") {
        $envMap["AGYRS_SHELL_COMPACT_DEFAULT"] = "1"
        $envMap["AGYRS_SHELL_STRUCTURED_CONTENT"] = "0"
        $envMap["AGYRS_SHELL_REQUIRE_CWD"] = "1"
        $envMap["AGYRS_SHELL_DEFAULT_PREVIEW_BYTES"] = "9216"
    }
    if ($null -ne (Get-ConfigField $base env)) {
        foreach ($property in $base.env.PSObject.Properties) {
            if ($profile -eq "code" -and $property.Name.StartsWith("AGYRS_SHELL_", [System.StringComparison]::Ordinal)) {
                continue
            }
            $envMap[$property.Name] = $property.Value
        }
    }
    foreach ($entry in $sourceEntries) {
        if ($null -ne (Get-ConfigField $entry env)) {
            foreach ($property in $entry.env.PSObject.Properties) {
                if ($profile -eq "code" -and $property.Name.StartsWith("AGYRS_SHELL_", [System.StringComparison]::Ordinal)) {
                    continue
                }
                $envMap[$property.Name] = $property.Value
            }
        }
    }
    if ($envMap.Contains("AGYRS_SHELL_BASH")) {
        if (-not $envMap.Contains("AGYRS_BASH")) { $envMap["AGYRS_BASH"] = $envMap["AGYRS_SHELL_BASH"] }
        $envMap.Remove("AGYRS_SHELL_BASH")
    }
    if ($ShellBashPath) { $envMap["AGYRS_BASH"] = $ShellBashPath }
    elseif ($profile -ne "code" -and -not $envMap.Contains("AGYRS_BASH") -and (Test-Path -LiteralPath $DefaultGitBash -PathType Leaf)) {
        $envMap["AGYRS_BASH"] = $DefaultGitBash
    }
    if ($profile -eq "code") {
        if ($ExplicitScrubEnv -or $ExplicitPreserveEnv) {
            throw "-ScrubEnv and -PreserveEnv require shell tools (active config uses --profile code; pass -ShellTools or -ForceTemplates to enable shell tools)."
        }
    } else {
        if ($ScrubEnv) {
            $envMap["AGYRS_SHELL_SCRUB_ENV"] = "1"
        } elseif ($ExplicitScrubEnv) {
            if ($envMap.Contains("AGYRS_SHELL_SCRUB_ENV")) {
                $envMap.Remove("AGYRS_SHELL_SCRUB_ENV")
            }
            if (-not $ExplicitPreserveEnv -and $envMap.Contains("AGYRS_SHELL_PRESERVE_ENV")) {
                $envMap.Remove("AGYRS_SHELL_PRESERVE_ENV")
            }
        }
        if ($ExplicitPreserveEnv) {
            $scrubActive = $ScrubEnv -or ($envMap.Contains("AGYRS_SHELL_SCRUB_ENV") -and (([string]$envMap["AGYRS_SHELL_SCRUB_ENV"]).Trim().ToLowerInvariant() -in @("1", "true")))
            if ($PreserveEnvList.Count -gt 0 -and -not $scrubActive) {
                throw "-PreserveEnv requires -ScrubEnv (or an existing AGYRS_SHELL_SCRUB_ENV=1 setting)."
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
    $allDefaultTools = @($DefaultCodeTools + $ValidShellTools)
    $allDefaultEager = @($DefaultCodeEagerTools + $DefaultShellEagerTools)
    $isDefaultAll = ($profile -eq "all") -and (-not $readOnlyMerged) `
        -and (Test-SameStringSet -A $enabled -B $allDefaultTools) `
        -and (Test-SameStringSet -A $eager -B $allDefaultEager)
    $isDefaultCode = ($profile -eq "code") -and (-not $readOnlyMerged) `
        -and (Test-SameStringSet -A $enabled -B $DefaultCodeTools) `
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
    foreach ($entry in $sourceEntries) {
        if ($null -ne $entry) {
            foreach ($property in $entry.PSObject.Properties) {
                if ($property.Name -notin @("command", "args", "env", "tools")) { $server[$property.Name] = $property.Value }
            }
        }
    }
    $toolMap = [ordered]@{}
    foreach ($entry in $sourceEntries) {
        if ($null -ne (Get-ConfigField $entry tools)) {
            foreach ($property in $entry.tools.PSObject.Properties) {
                if ($property.Name -in $enabled) {
                    $metadata = [ordered]@{}
                    foreach ($setting in $property.Value.PSObject.Properties) {
                        if ($setting.Name -ne "eager") { $metadata[$setting.Name] = $setting.Value }
                    }
                    if ($metadata.Count) { $toolMap[$property.Name] = $metadata }
                }
            }
        }
    }
    foreach ($name in $eager) {
        if (-not $toolMap.Contains($name)) { $toolMap[$name] = [ordered]@{} }
        $toolMap[$name]["eager"] = $true
    }
    if ($toolMap.Count) { $server["tools"] = $toolMap }
    $servers.PSObject.Properties.Remove("code")
    $servers.PSObject.Properties.Remove("shell")
    $servers | Add-Member -NotePropertyName agyrs -NotePropertyValue $server -Force
    return ($doc | ConvertTo-Json -Depth 64).Replace("`r`n", "`n") + [char]10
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
    if ($ShellEnabled) {
        $previewBytes = Get-ConfigField $existingEnv AGYRS_SHELL_DEFAULT_PREVIEW_BYTES
        if ($null -eq $previewBytes -or [string]::IsNullOrWhiteSpace([string]$previewBytes)) {
            $hints += "missing AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=9216"
        } elseif (([string]$previewBytes).Trim() -eq "4096") {
            $hints += "legacy AGYRS_SHELL_DEFAULT_PREVIEW_BYTES=4096 (default is now 9216)"
        }
    }
    return $hints
}

function Retire-ShellBinary {
    # Windows permits renaming a mapped executable while its previous MCP session drains.
    if (Test-Path -LiteralPath $TargetShellExe -PathType Leaf) {
        $retired = "$TargetShellExe.old.$(Get-Date -Format yyyyMMddHHmmssfff)-$PID"
        try {
            Move-Item -LiteralPath $TargetShellExe -Destination $retired
        } catch {
            Write-Warning "Could not retire legacy $TargetShellExe`: $_"
        }
    }
    Get-ChildItem -LiteralPath $PluginBinDir -Filter "agyrs-shell.exe.old.*" -File | ForEach-Object {
        Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
    }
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
$existingConfig = if (Test-Path -LiteralPath $TargetMcpConfig -PathType Leaf) {
    Get-Content -LiteralPath $TargetMcpConfig -Raw -Encoding UTF8 | ConvertFrom-Json
}
$renderedConfig = Render-McpConfigJson -Template $template -Existing $existingConfig -ReplaceTemplates:$ForceTemplates
$configDoc = if ($null -ne $renderedConfig) { $renderedConfig | ConvertFrom-Json } else { $existingConfig }
$templateDefaults = Read-ToolSelection $template.mcpServers.agyrs ($DefaultCodeTools + $ValidShellTools) ($DefaultCodeEagerTools + $DefaultShellEagerTools)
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

    $EffectiveRulePath = if ($HasShell -and (Test-Path -LiteralPath $SourceWindowsRulePath -PathType Leaf)) {
        $SourceWindowsRulePath
    } elseif (Test-Path -LiteralPath $SourceWindowsCodeRulePath -PathType Leaf) {
        $SourceWindowsCodeRulePath
    } else {
        $SourceUnixRulePath
    }

    $hookCmdBin = if ($TargetExe -match '\s') { "`"$TargetExe`"" } else { $TargetExe }
    $jsonHookBin = ConvertTo-JsonStringContent -Value $hookCmdBin

    $upgradeDefaultHook = $false
    if (Test-Path -LiteralPath $TargetHooksConfig -PathType Leaf) {
        $previousDefault = [ordered]@{
            "agyrs-snapshot" = [ordered]@{
                SessionStart = @([ordered]@{
                    type = "command"; command = "$hookCmdBin session-start"; timeout = 5
                })
                PostToolUse = @([ordered]@{
                    matcher = "^(edit_file|write_file)$"
                    hooks = @([ordered]@{
                        type = "command"; command = "$hookCmdBin hook-post-tool"; timeout = 2
                    })
                })
            }
        } | ConvertTo-Json -Depth 16 -Compress
        try {
            $existingHook = Get-Content -LiteralPath $TargetHooksConfig -Raw -Encoding UTF8 | ConvertFrom-Json
            $upgradeDefaultHook = ($existingHook | ConvertTo-Json -Depth 64 -Compress) -ceq $previousDefault
        } catch { $upgradeDefaultHook = $false }
    }
    $renderHooks = ((Test-Path -LiteralPath $SourceHooksTemplate) -and ($ForceTemplates -or $upgradeDefaultHook -or -not (Test-Path -LiteralPath $TargetHooksConfig)))

    if ($DryRun) {
        if ($AutoDetectedSiblingBinary) {
            Write-Host "[DryRun] Auto-detected prebuilt sibling binary: $ReleaseExe" -ForegroundColor Yellow
        } elseif (-not $BinaryPath) {
            if (-not $HasCargoToml) {
                throw "Neither Cargo.toml nor prebuilt sibling binary ($SiblingReleaseExe) was found in $RepoRoot. Pass -BinaryPath explicitly."
            }
            if (-not $SkipChecks) {
                Write-Host "[DryRun] Would run cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace" -ForegroundColor Yellow
            }
            $buildCmd = "cargo build --release -p agyrs-app"
            Write-Host "[DryRun] Would run $buildCmd" -ForegroundColor Yellow
        }
        Write-Host "[DryRun] Would swap $ReleaseExe -> $TargetExe" -ForegroundColor Yellow
        if (Test-Path -LiteralPath $TargetShellExe -PathType Leaf) {
            Write-Host "[DryRun] Would retire legacy $TargetShellExe" -ForegroundColor Yellow
        }
        Write-Host "[DryRun] Would sync plugin manifest/assets/LICENSE -> $PluginDir" -ForegroundColor Yellow
        if ($null -ne $renderedConfig) {
            $modeNote = if ($HasShell) { " (unified)" } else { " (code only)" }
            Write-Host "[DryRun] Would render $SourceMcpTemplate$modeNote -> $TargetMcpConfig" -ForegroundColor Yellow
        }
        if ($null -ne $existingConfig -and -not $ForceTemplates) {
            $upgradeHints = @(Get-PreservedMcpUpgradeHints -ConfigDoc $configDoc -ShellEnabled:$HasShell)
            if ($upgradeHints.Count -gt 0) {
                Write-Host "[DryRun] NOTICE: Existing mcp_config.json was preserved without overwriting ($($upgradeHints -join '; ')). Pass -ForceTemplates or update mcp_config.json manually to enable." -ForegroundColor Yellow
            }
        }
        if ($renderHooks) {
            Write-Host "[DryRun] Would render $SourceHooksTemplate -> $TargetHooksConfig" -ForegroundColor Yellow
        }
        if (-not $SkipSkills) {
            Write-Host "[DryRun] Would sync $SourceSkillsDir -> $TargetSkillsDir" -ForegroundColor Yellow
        }
        if (-not $SkipRules) {
            $ruleLabel = Split-Path -Leaf $EffectiveRulePath
            if ($ForceRules) {
                Write-Host "[DryRun] Would sync $ruleLabel -> $(Join-Path $TargetRulesDir 'AGENTS.md') (forcing overwrite of customized rules)" -ForegroundColor Yellow
            } else {
                Write-Host "[DryRun] Would sync $ruleLabel -> $(Join-Path $TargetRulesDir 'AGENTS.md') (preserving customized rules via .rules-sha256)" -ForegroundColor Yellow
            }
        }
        Write-Host "[DryRun] Would write dual-fingerprint install manifest -> $TargetInstallManifest" -ForegroundColor Yellow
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
            Invoke-Step "cargo test --workspace" {
                cargo test --workspace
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
    # The profile flag is specific to the unified host. An older code-only image must fail here.
    $probeArgs = @("--profile", $candidateSelection.Profile)
    if ($candidateSelection.Enabled) { $probeArgs += @("--tools", ($candidateSelection.Enabled -join ",")) }
    if ($candidateSelection.Eager) {
        $probeArgs += @("--eager-tools", ($candidateSelection.Eager -join ","))
    } elseif ($candidateSelection.HasExplicitEager) {
        $probeArgs += @("--eager-tools", "none")
    }
    if ($candidateSelection.ReadOnly) { $probeArgs += "--read-only" }
    $probeArgs += "schema"
    $candidateSchema = (& $ReleaseExe @probeArgs) -join ""
    if ($LASTEXITCODE -ne 0 -or -not $candidateSchema) { throw "The candidate cannot serve the configured MCP tool selection." }
    $null = $candidateSchema | ConvertFrom-Json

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
            Write-Host "NOTICE: Existing mcp_config.json was preserved without overwriting ($($upgradeHints -join '; ')). Pass -ForceTemplates or update mcp_config.json manually to enable." -ForegroundColor Yellow
        }
    }
    if ($previousExe) { Remove-Item -LiteralPath $previousExe -Force -ErrorAction SilentlyContinue }
    Retire-ShellBinary

    if (Test-Path -LiteralPath $SourceManifestPath) {
        Copy-Item -LiteralPath $SourceManifestPath -Destination $TargetManifestPath -Force
    }
    if (Test-Path -LiteralPath $SourceLicensePath) {
        Copy-Item -LiteralPath $SourceLicensePath -Destination (Join-Path $PluginDir "LICENSE") -Force
    }
    if (Test-Path -LiteralPath $SourceAssetsDir) {
        Sync-DirectoryInPlace -SourceDir $SourceAssetsDir -DestDir $TargetAssetsDir
    }

    if ($renderHooks) {
        Write-Host "==> Rendering hooks.json -> $TargetHooksConfig" -ForegroundColor Cyan
        $rendered = (Get-Content -LiteralPath $SourceHooksTemplate -Raw -Encoding UTF8).Replace("__AGYRS_BIN_CMD__", $jsonHookBin)
        Write-Utf8NoBom -Path $TargetHooksConfig -Content $rendered
    }

    if (-not $SkipSkills -and (Test-Path -LiteralPath $SourceSkillsDir)) {
        Write-Host "==> Syncing skills/ -> $TargetSkillsDir" -ForegroundColor Cyan
        [System.IO.Directory]::CreateDirectory($TargetSkillsDir) | Out-Null
        $sourceSkillNames = @{}
        Get-ChildItem -LiteralPath $SourceSkillsDir -Directory | ForEach-Object {
            if ((-not $HasShell) -and ($_.Name -eq "agyrs-shell")) {
                return
            }
            $sourceSkillNames[$_.Name] = $true
            $destSkill = Join-Path $TargetSkillsDir $_.Name
            Sync-DirectoryInPlace -SourceDir $_.FullName -DestDir $destSkill
        }
        Get-ChildItem -LiteralPath $TargetSkillsDir -Directory | ForEach-Object {
            if (-not $sourceSkillNames.ContainsKey($_.Name)) {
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

        if (-not (Test-Path -LiteralPath $destRule)) {
            Copy-Item -LiteralPath $EffectiveRulePath -Destination $destRule -Force
            $newHashes[$ruleName] = $srcHash
        } elseif (Test-Path -LiteralPath $destRule -PathType Container) {
            Remove-Item -LiteralPath $destRule -Recurse -Force
            Copy-Item -LiteralPath $EffectiveRulePath -Destination $destRule -Force
            $newHashes[$ruleName] = $srcHash
        } else {
            $dstHash = Get-FileSha256Hex -Path $destRule
            if ($dstHash -eq $srcHash) {
                $newHashes[$ruleName] = $srcHash
            } elseif ($ForceRules) {
                Write-Host "    Overwriting rule (-ForceRules): $ruleName" -ForegroundColor DarkYellow
                Copy-Item -LiteralPath $EffectiveRulePath -Destination $destRule -Force
                $newHashes[$ruleName] = $srcHash
            } elseif ($oldHashes.ContainsKey($ruleName) -and $oldHashes[$ruleName] -eq $dstHash) {
                Write-Host "    Upgrading unmodified default rule: $ruleName" -ForegroundColor Cyan
                Copy-Item -LiteralPath $EffectiveRulePath -Destination $destRule -Force
                $newHashes[$ruleName] = $srcHash
            } else {
                Write-Host "    Preserving customized rule: $ruleName (pass -ForceRules to overwrite)" -ForegroundColor Yellow
                $RulesCustomized = $true
                if ($oldHashes.ContainsKey($ruleName)) {
                    $newHashes[$ruleName] = $oldHashes[$ruleName]
                }
            }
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

    Write-Host "Plugin sync completed cleanly." -ForegroundColor Green
} finally {
    Pop-Location
}
