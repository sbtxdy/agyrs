# Cargo adds a target subdirectory for explicit triples, even for the host architecture.
function Get-AgyrsCargoOutputDir([string]$RootDir) {
    $dir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    if (-not [IO.Path]::IsPathRooted($dir)) { $dir = Join-Path $RootDir $dir }
    if ($env:CARGO_BUILD_TARGET) {
        if ($env:CARGO_BUILD_TARGET -cne 'x86_64-pc-windows-msvc') {
            throw 'Unsupported CARGO_BUILD_TARGET. Clear it or set it to x86_64-pc-windows-msvc.'
        }
        $dir = Join-Path $dir $env:CARGO_BUILD_TARGET
    }
    return [IO.Path]::GetFullPath($dir)
}

function Get-SourceGitInfo {
    param(
        [string]$RootDir,
        [bool]$IsRepo = $true,
        [switch]$TrackedOnly
    )
    $info = [ordered]@{
        kind = if ($IsRepo) { "repo" } else { "archive" }
        git_sha = $null
        git_dirty = $null
    }
    if (-not $IsRepo -or -not (Get-Command git -ErrorAction SilentlyContinue)) {
        return $info
    }

    $ErrorActionPreference = "Continue"
    $sha = git --no-optional-locks -C $RootDir rev-parse --short=12 HEAD 2>$null
    if ($LASTEXITCODE -eq 0 -and $sha -match '^[0-9a-f]+$') {
        $info.git_sha = $sha
    }
    $statusArgs = @("status", "--porcelain")
    if ($TrackedOnly) { $statusArgs += "--untracked-files=no" }
    $changes = git --no-optional-locks -C $RootDir @statusArgs 2>$null
    if ($LASTEXITCODE -eq 0) {
        $info.git_dirty = [bool]$changes
    }
    return $info
}

function Set-BuildSnapshot {
    param([string]$RootDir, [hashtable]$Previous, [switch]$TrackedOnly)

    $needSha = [string]::IsNullOrWhiteSpace($env:AGYRS_BUILD_GIT_SHA)
    $needDirty = "$env:AGYRS_BUILD_GIT_DIRTY".Trim() -notmatch '^(0|1|true|false|yes|no|unknown)$'
    if (-not $needSha -and -not $needDirty) { return }

    $info = Get-SourceGitInfo -RootDir $RootDir -TrackedOnly:$TrackedOnly
    if ($needSha -and $info.git_sha) {
        $Previous['AGYRS_BUILD_GIT_SHA'] = $env:AGYRS_BUILD_GIT_SHA
        $env:AGYRS_BUILD_GIT_SHA = $info.git_sha
    }
    if ($needDirty -and $null -ne $info.git_dirty) {
        $Previous['AGYRS_BUILD_GIT_DIRTY'] = $env:AGYRS_BUILD_GIT_DIRTY
        $env:AGYRS_BUILD_GIT_DIRTY = if ($info.git_dirty) { 'true' } else { 'false' }
    }
}

function Restore-EnvironmentOverrides([hashtable]$Previous) {
    foreach ($key in $Previous.Keys) {
        if ($null -eq $Previous[$key]) {
            Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($key, $Previous[$key])
        }
    }
}
