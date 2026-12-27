<#
.SYNOPSIS
    Verify a packaged agyrs Windows release directory (and optional SHA256SUMS.txt).
.DESCRIPTION
    Use -ListScripts to get the script filenames for packaging. With -PackageDir, check
    the extracted installer files, exact scripts directory contents, PE FileVersionInfo,
    PE DependentLoadFlags, the x64 PE machine type and --build-info target,
    embedded RT_MANIFEST XML (longPathAware, asInvoker, version),
    optional SHA256SUMS.txt formatting and digests, and sandboxed CLI/MCP black-box execution.
#>
[CmdletBinding(DefaultParameterSetName = "Verify")]
param(
    [Parameter(Mandatory, ParameterSetName = "Verify")]
    [string]$PackageDir,

    [Parameter(ParameterSetName = "Verify")]
    [string]$ChecksumsFile = "",

    [Parameter(ParameterSetName = "Verify")]
    [string]$ExpectedVersion = "",

    [Parameter(ParameterSetName = "Verify")]
    [ValidateSet("x86_64-pc-windows-msvc")]
    [string]$ExpectedTarget = "x86_64-pc-windows-msvc",

    [Parameter(Mandatory, ParameterSetName = "ListScripts")]
    [switch]$ListScripts
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$releaseScripts = @(
    "sync-plugin.ps1"
    "sync-codex.ps1"
    "sync-transaction.ps1"
    "sync-destination.ps1"
    "build-snapshot.ps1"
    "test-guards.ps1"
    "verify-install.mjs"
    "verify-antigravity.mjs"
    "antigravity-boundary.mjs"
    "antigravity-rules.mjs"
    "child-env.mjs"
    "verify-release.ps1"
)
if ($ListScripts) {
    return $releaseScripts
}

function Read-PeUInt16 {
    param([byte[]]$Bytes, [int]$Offset)
    if ($Offset -lt 0 -or ($Offset + 2) -gt $Bytes.Length) {
        throw "PE u16 read out of bounds at offset $Offset"
    }
    return [int][System.BitConverter]::ToUInt16($Bytes, $Offset)
}

function Read-PeUInt32 {
    param([byte[]]$Bytes, [int]$Offset)
    if ($Offset -lt 0 -or ($Offset + 4) -gt $Bytes.Length) {
        throw "PE u32 read out of bounds at offset $Offset"
    }
    return [int64][System.BitConverter]::ToUInt32($Bytes, $Offset)
}

function Convert-RvaToFileOffset {
    param(
        [object[]]$Sections,
        [int64]$Rva,
        [int]$ByteCount = 1
    )
    foreach ($sec in $Sections) {
        $span = [Math]::Max($sec.VirtualSize, $sec.RawSize)
        if ($Rva -ge $sec.VirtualAddress -and $Rva -lt ($sec.VirtualAddress + $span)) {
            $delta = $Rva - $sec.VirtualAddress
            if ($delta + $ByteCount -gt $sec.RawSize) {
                throw ("RVA 0x{0:X} exceeds raw section size" -f $Rva)
            }
            return [int]($sec.RawPtr + $delta)
        }
    }
    throw ("RVA 0x{0:X} did not map to any PE section" -f $Rva)
}

function Find-PeRsrcEntry {
    param(
        [byte[]]$Bytes,
        [int]$RsrcBase,
        [int]$DirRelOffset,
        [int]$TargetId
    )
    $dirOff = $RsrcBase + $DirRelOffset
    $numNamed = Read-PeUInt16 -Bytes $Bytes -Offset ($dirOff + 12)
    $numId = Read-PeUInt16 -Bytes $Bytes -Offset ($dirOff + 14)
    $entriesOff = $dirOff + 16 + ($numNamed * 8)
    for ($i = 0; $i -lt $numId; $i++) {
        $entryOff = $entriesOff + ($i * 8)
        $idField = Read-PeUInt32 -Bytes $Bytes -Offset $entryOff
        $offsetField = Read-PeUInt32 -Bytes $Bytes -Offset ($entryOff + 4)
        $id = [int]($idField -band 0xFFFF)
        if ($TargetId -lt 0 -or $id -eq $TargetId) {
            return [PSCustomObject]@{
                Id = $id
                OffsetField = $offsetField
            }
        }
    }
    return $null
}

function Get-EmbeddedManifestXml {
    param([string]$ExePath, [string]$ExpectedTarget)
    [byte[]]$bytes = [System.IO.File]::ReadAllBytes($ExePath)
    if ($bytes.Length -lt 64 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) {
        throw "Invalid PE DOS header (missing MZ) in $ExePath"
    }
    $peOff = [int](Read-PeUInt32 -Bytes $bytes -Offset 0x3C)
    $peSig = Read-PeUInt32 -Bytes $bytes -Offset $peOff
    if ($peSig -ne 0x00004550) {
        throw "Invalid PE signature in $ExePath"
    }

    $coffOff = $peOff + 4
    $machine = Read-PeUInt16 -Bytes $bytes -Offset $coffOff
    if ($machine -ne 0x8664) {
        throw ("PE machine mismatch for {0}: got 0x{1:X4}, expected 0x8664" -f $ExpectedTarget, $machine)
    }
    $numSections = Read-PeUInt16 -Bytes $bytes -Offset ($coffOff + 2)
    $optHeaderSize = Read-PeUInt16 -Bytes $bytes -Offset ($coffOff + 16)
    $optOff = $coffOff + 20
    $magic = Read-PeUInt16 -Bytes $bytes -Offset $optOff

    if ($magic -eq 0x020B) {
        $numDirsOff = $optOff + 108
        $dataDirOff = $optOff + 112
        $flagsOffset = 78 # IMAGE_LOAD_CONFIG_DIRECTORY64.DependentLoadFlags
    } elseif ($magic -eq 0x010B) {
        $numDirsOff = $optOff + 92
        $dataDirOff = $optOff + 96
        $flagsOffset = 54 # IMAGE_LOAD_CONFIG_DIRECTORY32.DependentLoadFlags
    } else {
        throw ("Unsupported PE optional header magic: 0x{0:X}" -f $magic)
    }

    $numDirs = Read-PeUInt32 -Bytes $bytes -Offset $numDirsOff
    if ($numDirs -le 2) {
        throw "PE binary lacks resource directory entry: $ExePath"
    }
    $rsrcRva = Read-PeUInt32 -Bytes $bytes -Offset ($dataDirOff + 16)
    $rsrcSize = Read-PeUInt32 -Bytes $bytes -Offset ($dataDirOff + 20)
    if ($rsrcRva -le 0 -or $rsrcSize -le 0) {
        throw "PE resource table directory is empty: $ExePath"
    }

    $secTableOff = $optOff + $optHeaderSize
    $sections = New-Object System.Collections.Generic.List[object]
    for ($i = 0; $i -lt $numSections; $i++) {
        $base = $secTableOff + ($i * 40)
        $sections.Add([PSCustomObject]@{
            VirtualSize = Read-PeUInt32 -Bytes $bytes -Offset ($base + 8)
            VirtualAddress = Read-PeUInt32 -Bytes $bytes -Offset ($base + 12)
            RawSize = Read-PeUInt32 -Bytes $bytes -Offset ($base + 16)
            RawPtr = Read-PeUInt32 -Bytes $bytes -Offset ($base + 20)
        })
    }

    # IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG is directory 10. Check both sizes before reading the WORD.
    $loadEntry = $dataDirOff + 10 * 8
    if ($numDirs -le 10 -or $loadEntry + 8 -gt $secTableOff) {
        throw "PE binary lacks load configuration directory entry: $ExePath"
    }
    $loadRva = Read-PeUInt32 -Bytes $bytes -Offset $loadEntry
    $loadSize = Read-PeUInt32 -Bytes $bytes -Offset ($loadEntry + 4)
    $requiredSize = $flagsOffset + 2
    if ($loadRva -eq 0 -or $loadSize -lt $requiredSize) {
        throw "PE load configuration directory lacks DependentLoadFlags: $ExePath"
    }
    $loadBase = Convert-RvaToFileOffset -Sections $sections.ToArray() -Rva $loadRva -ByteCount $requiredSize
    if ((Read-PeUInt32 -Bytes $bytes -Offset $loadBase) -lt $requiredSize) {
        throw "PE load configuration structure lacks DependentLoadFlags: $ExePath"
    }
    $flags = Read-PeUInt16 -Bytes $bytes -Offset ($loadBase + $flagsOffset)
    if ($flags -ne 0x800) {
        throw ("PE DependentLoadFlags mismatch in {0}: got 0x{1:X}, expected 0x800" -f $ExePath, $flags)
    }

    $rsrcBase = Convert-RvaToFileOffset -Sections $sections.ToArray() -Rva $rsrcRva
    $highBit = [int64]2147483648

    # Level 1: RT_MANIFEST (24)
    $typeEntry = Find-PeRsrcEntry -Bytes $bytes -RsrcBase $rsrcBase -DirRelOffset 0 -TargetId 24
    if ($null -eq $typeEntry -or $typeEntry.OffsetField -lt $highBit) {
        throw "Missing RT_MANIFEST (type 24) directory in $ExePath"
    }

    # Level 2: Manifest ID (1, or first available ID)
    $typeDirRel = [int]($typeEntry.OffsetField - $highBit)
    $idEntry = Find-PeRsrcEntry -Bytes $bytes -RsrcBase $rsrcBase -DirRelOffset $typeDirRel -TargetId 1
    if ($null -eq $idEntry) {
        $idEntry = Find-PeRsrcEntry -Bytes $bytes -RsrcBase $rsrcBase -DirRelOffset $typeDirRel -TargetId -1
    }
    if ($null -eq $idEntry -or $idEntry.OffsetField -lt $highBit) {
        throw "Missing RT_MANIFEST resource ID directory in $ExePath"
    }

    # Level 3: Language (0x0409, or first available)
    $idDirRel = [int]($idEntry.OffsetField - $highBit)
    $langEntry = Find-PeRsrcEntry -Bytes $bytes -RsrcBase $rsrcBase -DirRelOffset $idDirRel -TargetId 0x0409
    if ($null -eq $langEntry) {
        $langEntry = Find-PeRsrcEntry -Bytes $bytes -RsrcBase $rsrcBase -DirRelOffset $idDirRel -TargetId -1
    }
    if ($null -eq $langEntry -or $langEntry.OffsetField -ge $highBit) {
        throw "Invalid RT_MANIFEST language leaf entry in $ExePath"
    }

    $dataEntryOff = $rsrcBase + [int]$langEntry.OffsetField
    $dataRva = Read-PeUInt32 -Bytes $bytes -Offset $dataEntryOff
    $dataLen = [int](Read-PeUInt32 -Bytes $bytes -Offset ($dataEntryOff + 4))
    $dataFileOff = Convert-RvaToFileOffset -Sections $sections.ToArray() -Rva $dataRva
    if ($dataFileOff + $dataLen -gt $bytes.Length) {
        throw "RT_MANIFEST data slice out of bounds in $ExePath"
    }
    return [System.Text.Encoding]::UTF8.GetString($bytes, $dataFileOff, $dataLen)
}

function Invoke-SandboxedExe {
    param(
        [string]$ExePath,
        [string]$Arguments,
        [string]$WorkingDir,
        [string]$LocalAppDataDir,
        [string]$IpcDir,
        [string]$StdinText = "",
        [int]$TimeoutMs = 15000
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = $Arguments
    $psi.WorkingDirectory = $WorkingDir
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    $psi.Environment["LOCALAPPDATA"] = $LocalAppDataDir
    $psi.Environment["AGYRS_PLUGIN_DATA"] = Join-Path $LocalAppDataDir "data"
    $psi.Environment["AGYRS_IPC_DIR"] = $IpcDir
    [void]$psi.Environment.Remove("AGYRS_IPC_ENDPOINT")
    [void]$psi.Environment.Remove("AGYRS_IPC_TOKEN")

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    if (-not $proc.Start()) {
        throw "Failed to start $ExePath $Arguments"
    }
    try {
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()

        if (-not [string]::IsNullOrEmpty($StdinText)) {
            $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
            [byte[]]$stdinBytes = $utf8NoBom.GetBytes($StdinText)
            $proc.StandardInput.BaseStream.Write($stdinBytes, 0, $stdinBytes.Length)
            $proc.StandardInput.BaseStream.Flush()
        }
        $proc.StandardInput.Close()

        if (-not $proc.WaitForExit($TimeoutMs)) {
            try { $proc.Kill() } catch {}
            throw "Timed out waiting ${TimeoutMs}ms for: $ExePath $Arguments"
        }
        $proc.WaitForExit()

        $stdoutText = $stdoutTask.GetAwaiter().GetResult()
        $stderrText = $stderrTask.GetAwaiter().GetResult()
        return [PSCustomObject]@{
            ExitCode = $proc.ExitCode
            Stdout = $stdoutText
            Stderr = $stderrText
        }
    } finally {
        $proc.Dispose()
    }
}

$resolvedPackageDir = (Resolve-Path -LiteralPath $PackageDir).Path
$exePath = Join-Path $resolvedPackageDir "agyrs.exe"
if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
    throw "Package executable not found: $exePath"
}

# The installer selects a source build when Cargo.toml is present.
if (Test-Path -LiteralPath (Join-Path $resolvedPackageDir "Cargo.toml")) {
    throw "Prebuilt package must omit Cargo.toml"
}
$requiredFiles = @(
    "LICENSE"
    "plugin/plugin.json"
    "plugin/assets/logo.svg"
    "plugin/mcp_config.template.json"
    "plugin/hooks.template.json"
    "plugin/hooks.read-preview.template.json"
    "plugin/rules/AGENTS.windows.md"
    "plugin/rules/AGENTS.windows-code.md"
    "codex/plugin.json"
    "codex/marketplace.json"
    "codex/mcp.json"
    "codex/hooks.json"
    "skills/agyrs-code-intel/SKILL.md"
    "skills/agyrs-edit-shell/SKILL.md"
    foreach ($name in $releaseScripts) { "scripts/$name" }
)
foreach ($relativePath in $requiredFiles) {
    if (-not (Test-Path -LiteralPath (Join-Path $resolvedPackageDir $relativePath) -PathType Leaf)) {
        throw "Missing required package file: $relativePath"
    }
}
$scriptsDir = Join-Path $resolvedPackageDir "scripts"
foreach ($entry in (Get-ChildItem -LiteralPath $scriptsDir -Force)) {
    if ($entry.PSIsContainer -or $releaseScripts -cnotcontains $entry.Name) {
        throw "Unexpected package entry: scripts/$($entry.Name)"
    }
}

$resolvedVersion = $ExpectedVersion.Trim()
if ([string]::IsNullOrWhiteSpace($resolvedVersion)) {
    $pluginJsonPath = Join-Path $resolvedPackageDir "plugin\plugin.json"
    $pluginMeta = (Get-Content -LiteralPath $pluginJsonPath -Raw -Encoding UTF8) | ConvertFrom-Json
    $resolvedVersion = [string]$pluginMeta.version
}
if ($resolvedVersion.StartsWith("v") -or $resolvedVersion.StartsWith("V")) {
    $resolvedVersion = $resolvedVersion.Substring(1)
}
if ([string]::IsNullOrWhiteSpace($resolvedVersion)) {
    throw "Resolved expected version is empty"
}

$verCore = ($resolvedVersion -split '[-+]', 2)[0]
$verParts = $verCore.Split('.')
$maj = if ($verParts.Length -ge 1 -and $verParts[0] -match '^\d+$') { [int]$verParts[0] } else { 0 }
$min = if ($verParts.Length -ge 2 -and $verParts[1] -match '^\d+$') { [int]$verParts[1] } else { 0 }
$pat = if ($verParts.Length -ge 3 -and $verParts[2] -match '^\d+$') { [int]$verParts[2] } else { 0 }
$expectedAsmVersion = "$maj.$min.$pat.0"

# 1. Verify PE FileVersionInfo
$fvi = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($exePath)
if ($fvi.ProductName -cne "agyrs") {
    throw "PE ProductName mismatch: got '$($fvi.ProductName)', expected 'agyrs'"
}
if ($fvi.OriginalFilename -cne "agyrs.exe") {
    throw "PE OriginalFilename mismatch: got '$($fvi.OriginalFilename)', expected 'agyrs.exe'"
}
if ([string]::IsNullOrWhiteSpace($fvi.FileDescription)) {
    throw "PE FileDescription must not be empty"
}
if ($fvi.ProductVersion -cne $resolvedVersion) {
    throw "PE ProductVersion mismatch: got '$($fvi.ProductVersion)', expected '$resolvedVersion'"
}
if ($fvi.FileVersion -cne $resolvedVersion) {
    throw "PE FileVersion mismatch: got '$($fvi.FileVersion)', expected '$resolvedVersion'"
}
if ($fvi.FileMajorPart -ne $maj -or $fvi.FileMinorPart -ne $min -or $fvi.FileBuildPart -ne $pat) {
    throw "PE numeric file version mismatch: got '$($fvi.FileMajorPart).$($fvi.FileMinorPart).$($fvi.FileBuildPart)', expected '$maj.$min.$pat'"
}

# 2. Verify PE load flags and embedded RT_MANIFEST XML
$manifestXml = Get-EmbeddedManifestXml -ExePath $exePath -ExpectedTarget $ExpectedTarget
if ($manifestXml -notmatch '<longPathAware\b[^>]*>true</longPathAware>') {
    throw "Embedded RT_MANIFEST missing <longPathAware ...>true</longPathAware>"
}
if (-not $manifestXml.Contains("asInvoker")) {
    throw "Embedded RT_MANIFEST missing asInvoker execution level"
}
if (-not $manifestXml.Contains($expectedAsmVersion)) {
    throw "Embedded RT_MANIFEST missing assembly version '$expectedAsmVersion'"
}

# 3. Verify optional SHA256SUMS.txt
$checkedSums = 0
if (-not [string]::IsNullOrWhiteSpace($ChecksumsFile)) {
    $resolvedSums = (Resolve-Path -LiteralPath $ChecksumsFile).Path
    $sumDir = [System.IO.Path]::GetDirectoryName($resolvedSums)
    $pkgParentDir = [System.IO.Path]::GetDirectoryName($resolvedPackageDir)
    [byte[]]$sumBytes = [System.IO.File]::ReadAllBytes($resolvedSums)
    if ($sumBytes.Length -ge 3 -and $sumBytes[0] -eq 0xEF -and $sumBytes[1] -eq 0xBB -and $sumBytes[2] -eq 0xBF) {
        throw "Checksums file must not have a UTF-8 BOM: $resolvedSums"
    }
    for ($i = 0; $i -lt ($sumBytes.Length - 1); $i++) {
        if ($sumBytes[$i] -eq 0x0D -and $sumBytes[$i + 1] -eq 0x0A) {
            throw "Checksums file must use LF line endings (found CRLF): $resolvedSums"
        }
    }
    $sumText = [System.Text.Encoding]::UTF8.GetString($sumBytes)
    foreach ($line in ($sumText -split "`n")) {
        if ([string]::IsNullOrWhiteSpace($line)) {
            continue
        }
        if ($line -notmatch '^([0-9a-fA-F]{64}) [ \*](.+)$') {
            throw "Invalid checksum line format in ${resolvedSums}: $line"
        }
        $expectedHash = $Matches[1].ToLowerInvariant()
        $targetRel = $Matches[2]
        $targetPath = Join-Path $sumDir $targetRel
        if (-not (Test-Path -LiteralPath $targetPath -PathType Leaf)) {
            $fallbackPath = Join-Path $pkgParentDir $targetRel
            if (Test-Path -LiteralPath $fallbackPath -PathType Leaf) {
                $targetPath = $fallbackPath
            } else {
                throw "Checksum target file not found: $targetRel (checked $sumDir and $pkgParentDir)"
            }
        }
        $actualHash = (Get-FileHash -LiteralPath $targetPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -cne $expectedHash) {
            throw "SHA256 mismatch for ${targetRel}: expected $expectedHash, got $actualHash"
        }
        $checkedSums += 1
    }
    if ($checkedSums -eq 0) {
        throw "Checksums file contained no checksum entries: $resolvedSums"
    }
}

# 4. Sandboxed black-box CLI + MCP smoke tests
$sandboxRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("agyrs-verify-release-" + [System.Guid]::NewGuid().ToString("N"))
$localAppDataDir = Join-Path $sandboxRoot "localappdata"
$ipcDir = Join-Path $sandboxRoot "ipc"
[void](New-Item -ItemType Directory -Path $localAppDataDir -Force)
[void](New-Item -ItemType Directory -Path $ipcDir -Force)

try {
    $verRun = Invoke-SandboxedExe -ExePath $exePath -Arguments "--version" `
        -WorkingDir $sandboxRoot -LocalAppDataDir $localAppDataDir `
        -IpcDir $ipcDir
    if ($verRun.ExitCode -ne 0) {
        throw "agyrs --version failed (exit $($verRun.ExitCode)): $($verRun.Stderr)"
    }
    if (-not $verRun.Stdout.Contains("agyrs $resolvedVersion")) {
        throw "agyrs --version output mismatch: got '$($verRun.Stdout.Trim())', expected 'agyrs $resolvedVersion'"
    }

    $biRun = Invoke-SandboxedExe -ExePath $exePath -Arguments "--build-info" `
        -WorkingDir $sandboxRoot -LocalAppDataDir $localAppDataDir `
        -IpcDir $ipcDir
    if ($biRun.ExitCode -ne 0) {
        throw "agyrs --build-info failed (exit $($biRun.ExitCode)): $($biRun.Stderr)"
    }
    $biJson = $biRun.Stdout.Trim() | ConvertFrom-Json
    if ([string]$biJson.name -cne "agyrs") {
        throw "agyrs --build-info name mismatch: got '$($biJson.name)'"
    }
    if ([string]$biJson.version -cne $resolvedVersion) {
        throw "agyrs --build-info version mismatch: got '$($biJson.version)', expected '$resolvedVersion'"
    }

    if ([string]$biJson.target -cne $ExpectedTarget) {
        throw "agyrs --build-info target mismatch: got '$($biJson.target)', expected '$ExpectedTarget'"
    }

    $workspace = Join-Path $sandboxRoot "workspace"
    [void](New-Item -ItemType Directory -Path $workspace)
    [System.IO.File]::WriteAllText((Join-Path $workspace "probe.txt"), "agyrs release probe")
    $readRequest = @{
        jsonrpc = "2.0"
        id = 3
        method = "tools/call"
        params = @{
            name = "read_slices"
            arguments = @{ cwd = $workspace; slices = @(@{ path = "probe.txt"; start_line = 1; end_line = 1 }) }
        }
    } | ConvertTo-Json -Compress -Depth 6
    $mcpWire = @(
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"verify-release","version":"1.0"}}}'
        '{"jsonrpc":"2.0","method":"notifications/initialized"}'
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
        $readRequest
    ) -join "`n"
    $mcpWire += "`n"

    $mcpRun = Invoke-SandboxedExe -ExePath $exePath -Arguments "mcp" `
        -WorkingDir $workspace -LocalAppDataDir $localAppDataDir `
        -IpcDir $ipcDir -StdinText $mcpWire
    if ($mcpRun.ExitCode -ne 0) {
        throw "agyrs mcp smoke test failed (exit $($mcpRun.ExitCode)): $($mcpRun.Stderr)"
    }

    $replies = New-Object System.Collections.Generic.List[object]
    foreach ($line in ($mcpRun.Stdout -split "`r?`n")) {
        $trimmed = $line.Trim()
        if ([string]::IsNullOrEmpty($trimmed)) {
            continue
        }
        $replies.Add(($trimmed | ConvertFrom-Json))
    }

    $initReply = $replies | Where-Object { $null -ne $_.PSObject.Properties["id"] -and $_.id -eq 1 } | Select-Object -First 1
    if ($null -eq $initReply -or $null -eq $initReply.PSObject.Properties["result"]) {
        throw "MCP initialize reply missing result: $($mcpRun.Stdout)"
    }

    $toolsReply = $replies | Where-Object { $null -ne $_.PSObject.Properties["id"] -and $_.id -eq 2 } | Select-Object -First 1
    if ($null -eq $toolsReply -or $null -eq $toolsReply.PSObject.Properties["result"]) {
        throw "MCP tools/list reply missing result: $($mcpRun.Stdout)"
    }
    if ($null -eq $toolsReply.result.PSObject.Properties["tools"]) {
        throw "MCP tools/list result missing tools array: $($mcpRun.Stdout)"
    }
    $toolNames = @($toolsReply.result.tools | ForEach-Object { [string]$_.name })
    if ($toolNames.Count -eq 0) {
        throw "MCP tools/list returned empty tools list"
    }
    foreach ($requiredTool in @("batch_search", "exec")) {
        if ($toolNames -cnotcontains $requiredTool) {
            throw "MCP tools/list missing required tool '$requiredTool' (got: $($toolNames -join ', '))"
        }
    }

    $readReply = $replies | Where-Object { $null -ne $_.PSObject.Properties["id"] -and $_.id -eq 3 } | Select-Object -First 1
    # Hosts can return the text in content or structuredContent.
    if ($null -eq $readReply -or $null -eq $readReply.PSObject.Properties["result"] -or $null -eq $readReply.result -or
        ($readReply.result.PSObject.Properties["isError"] -and $readReply.result.isError) -or
        ($readReply.result | ConvertTo-Json -Compress -Depth 6) -cnotmatch "agyrs release probe") {
        throw "MCP read_slices failed to return the probe: $($readReply | ConvertTo-Json -Compress -Depth 6)"
    }

    $sumNote = if ($checkedSums -gt 0) { ", checksums=$checkedSums" } else { "" }
    Write-Output "PASS: verified agyrs $resolvedVersion package at $resolvedPackageDir (tools=$($toolNames.Count)$sumNote)"
} finally {
    if (Test-Path -LiteralPath $sandboxRoot) {
        Remove-Item -LiteralPath $sandboxRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
