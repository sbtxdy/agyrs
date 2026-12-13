function Test-CustomCodexHooks {
    param([string]$Hooks, [string]$Template)
    if ($ForceTemplates -or -not (Test-Path -LiteralPath $Hooks -PathType Leaf)) { return $false }
    $hash = (Get-FileHash -LiteralPath $Hooks -Algorithm SHA256).Hash
    # Upgrade only byte-exact managed Python and unphased Rust templates (LF or CRLF).
    $managed = @(
        (Get-FileHash -LiteralPath $Template -Algorithm SHA256).Hash
        'c2f29edc77e504348f228d1393dd65be60f3483af7fa00672c01d7e3d282ff22'
        '6e895b8b1083be73a55a0d303545ddaa5081887ed0193f1cfa93b17f7e158e5c'
        '07a1366dce8c6df4c57705645fb7ff3a79612dd245c11aa87e3f329f97aeccdc'
        '9ba1bf6f4175920abb81e28fce51da24a4ce8fa3c4c8fd6ec93593a56602bdc6'
    )
    return $hash -notin $managed
}

function Test-CodexDestination {
    $market = Join-Path $CodexDir ".agents\plugins\marketplace.json"
    $hooks = Join-Path $CodexDir 'plugins\agyrs\hooks\hooks.json'
    $template = Join-Path $RepoRoot 'codex\hooks.json'
    if (Test-CustomCodexHooks $hooks $template) {
        Write-Warning "Preserving existing Codex hooks at $hooks; pass -ForceTemplates to replace them."
    }
    if (Test-Path -LiteralPath $market) {
        $existing = Get-Content -LiteralPath $market -Encoding UTF8 -Raw | ConvertFrom-Json
        if ($existing.name -ne 'agyrs-local' -or $existing.plugins.Count -ne 1 -or $existing.plugins[0].name -ne 'agyrs') {
            throw "Use a dedicated agyrs-local marketplace directory: $CodexDir"
        }
    }
    if ($InstallCodex) {
        if (-not (Get-Command codex -ErrorAction SilentlyContinue)) {
            throw 'Codex CLI is required. For Antigravity only, use -HostTarget Antigravity.'
        }
        $marketOutput = codex plugin marketplace list --json
        if ($LASTEXITCODE -ne 0) { throw "Cannot list Codex marketplaces." }
        $markets = $marketOutput | ConvertFrom-Json
        $registered = $markets.marketplaces | Where-Object name -eq 'agyrs-local'
        if ($registered -and $registered.root.TrimEnd('\') -ne $CodexDir.TrimEnd('\')) {
            throw "agyrs-local is registered at $($registered.root). Use -CodexDir to match."
        }
        $script:CodexRegistered = [bool]$registered
        if ($Verify -and -not $registered) { throw 'Codex marketplace agyrs-local is not registered.' }
    }
}

function Test-CodexInstall {
    param([string]$Package, [string]$PackageVersion, [string[]]$ManagedFiles, [switch]$Probe)
    $output = codex plugin list --marketplace agyrs-local --json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot list installed Codex plugins.' }
    $installed = ($output | ConvertFrom-Json).installed | Where-Object name -eq 'agyrs'
    if (-not $installed -or $installed.version -ne $PackageVersion -or $installed.source.path -ne $Package) {
        if ($Probe) { return $false }
        throw "Expected Codex plugin $PackageVersion from $Package."
    }
    $codexHome = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $HOME '.codex' }
    $cache = Join-Path $codexHome "plugins\cache\agyrs-local\agyrs\$PackageVersion"
    foreach ($path in $ManagedFiles) {
        $cached = Join-Path $cache $path.Substring($Package.Length + 1)
        if (-not (Test-Path -LiteralPath $cached -PathType Leaf) -or
            (Get-FileHash -LiteralPath $cached).Hash -ne (Get-FileHash -LiteralPath $path).Hash) {
            if ($Probe) { return $false }
            throw "Missing or out of date Codex plugin cache file: $cached"
        }
    }
    if (-not $installed.enabled) { Write-Warning 'The installed Codex plugin is disabled.' }
    Write-Host "Codex install verify PASSED ($PackageVersion)"
    if ($Probe) { return $true }
}

function Sync-CodexMarketplace {
    $source = Join-Path $RepoRoot "codex"
    $package = Join-Path $CodexDir "plugins\agyrs"
    $market = Join-Path $CodexDir ".agents\plugins\marketplace.json"
    $marketSource = Join-Path $source "marketplace.json"
    $manifest = Join-Path $package ".codex-plugin\plugin.json"
    $engine = Join-Path $package "bin\agyrs.exe"
    $tools = ($DefaultCodeTools + $ValidShellTools) -join ','
    $utf8 = [Text.UTF8Encoding]::new($false)
    $version = (Get-Content -LiteralPath $SourceManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json).version
    if ($DryRun -and -not $Verify) {
        if (Test-Path -LiteralPath $ReleaseExe -PathType Leaf) {
            $dryRunVersion = & $ReleaseExe --version
            if ($LASTEXITCODE -ne 0 -or $dryRunVersion.Trim() -ne "agyrs $version") { throw "Unexpected Codex binary version: $dryRunVersion" }
            $dryRunSchema = & $ReleaseExe --tools $tools schema
            if ($LASTEXITCODE -ne 0 -or -not $dryRunSchema) { throw "Unsupported Codex tool selection." }
            $null = $dryRunSchema | ConvertFrom-Json
        }
        Write-Host "[DryRun] Would sync $ReleaseExe and shared skills to $package"
        if ($InstallCodex) { Write-Host "[DryRun] Would install and verify the Codex plugin from $CodexDir" }
        return
    }
    $expectedBinary = if ($BinaryPath) { $BinaryPath } elseif (Test-Path -LiteralPath $ReleaseExe -PathType Leaf) { $ReleaseExe } elseif ($HostTarget -eq 'All' -and (Test-Path -LiteralPath $TargetExe -PathType Leaf)) { $TargetExe } else { "" }
    if ($Verify -and $expectedBinary -and -not (Test-Path -LiteralPath $expectedBinary -PathType Leaf)) {
        throw "Codex verification binary not found: $expectedBinary"
    }
    if ($Verify -and -not $expectedBinary) {
        Write-Warning "No external engine binary is available; verifying the installed version and package files only."
    }
    $image = if ($Verify) { $engine } else { $ReleaseExe }
    $actual = & $image --version
    if ($LASTEXITCODE -ne 0 -or $actual.Trim() -ne "agyrs $version") { throw "Unexpected Codex binary version: $actual" }
    $schema = Read-CandidateSchema $image @('--tools', $tools, 'schema', '--skills') -HostProfile 'codex'
    $renderedSkills = [ordered]@{}
    foreach ($name in @('agyrs-code-intel', 'agyrs-edit-shell')) {
        $sourcePath = Join-Path (Join-Path $SourceSkillsDir $name) 'SKILL.md'
        $sourceText = [IO.File]::ReadAllText($sourcePath).Replace("`r`n", "`n")
        $sourceHash = [BitConverter]::ToString(
            [Security.Cryptography.SHA256]::Create().ComputeHash($utf8.GetBytes($sourceText))
        ).Replace('-', '').ToLowerInvariant()
        $skill = if ($schema.skills -and $schema.skills.PSObject.Properties[$name]) {
            $schema.skills.PSObject.Properties[$name].Value
        } else {
            $null
        }
        if (-not $skill -or $skill.source_sha256 -ne $sourceHash -or $null -eq $skill.text) {
            throw "Codex skill source mismatch: $sourcePath. Rebuild the binary before syncing."
        }
        $renderedSkills[(Join-Path $package "skills\$name\SKILL.md")] = ([string]$skill.text).Replace("`r`n", "`n")
    }

    $files = [ordered]@{
        $market = $marketSource
        (Join-Path $package 'LICENSE') = $SourceLicensePath
        (Join-Path $package 'assets\logo.svg') = Join-Path $SourceAssetsDir 'logo.svg'
        (Join-Path $package '.mcp.json') = Join-Path $source 'mcp.json'
        (Join-Path $package 'hooks\codex_hook.py') = Join-Path $source 'codex_hook.py'
    }
    $codexHooks = Join-Path $package 'hooks\hooks.json'
    $hookTemplate = Join-Path $source 'hooks.json'
    $preserveHooks = Test-CustomCodexHooks $codexHooks $hookTemplate
    if (-not $preserveHooks) {
        $hookHelp = & $image hook-codex --help
        if ($LASTEXITCODE -ne 0 -or $hookHelp -notcontains 'Usage: agyrs hook-codex [EVENT]') {
            throw 'The managed Codex hooks require an agyrs binary with hook-codex event support.'
        }
    }
    $binarySource = if ($Verify -and $expectedBinary) { $expectedBinary } elseif ($Verify) { $engine } else { $image }
    $files[$engine] = $binarySource
    $files[$codexHooks] = if ($preserveHooks) { $codexHooks } else { $hookTemplate }
    foreach ($skill in (Get-ChildItem -LiteralPath $SourceSkillsDir -Recurse -File | Sort-Object FullName)) {
        $relative = $skill.FullName.Substring($RepoRoot.Length + 1)
        $dest = Join-Path $package $relative
        if (-not $renderedSkills.Contains($dest)) {
            $files[$dest] = $skill.FullName
        }
    }
    $launcher = [IO.File]::ReadAllText((Join-Path $source 'start-mcp.cmd.in')).Replace('__TOOLS__', $tools) -replace '\r?\n', "`r`n"
    $template = [IO.File]::ReadAllText((Join-Path $source 'plugin.json'))
    $hashes = [ordered]@{}
    foreach ($path in $files.Keys) {
        $hashes[$path] = (Get-FileHash -LiteralPath $files[$path] -Algorithm SHA256).Hash
    }
    $identity = ($hashes.Values -join '') + ($renderedSkills.Values -join '') + $launcher + $template
    $digest = [Security.Cryptography.SHA256]::Create().ComputeHash($utf8.GetBytes($identity))
    $suffix = [BitConverter]::ToString($digest, 0, 6).Replace('-', '').ToLowerInvariant()
    $versionMatch = [regex]::Match($version, '^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$')
    if (-not $versionMatch.Success) { throw "Unsupported engine SemVer: $version" }
    $major = [int]$versionMatch.Groups[1].Value
    $minor = [int]$versionMatch.Groups[2].Value
    $patch = [int]$versionMatch.Groups[3].Value
    $series = '{0}.{1}.{2}-local' -f $major, $minor, ($patch + 1)
    $previous = if (Test-Path -LiteralPath $manifest) {
        (Get-Content -LiteralPath $manifest -Raw -Encoding UTF8 | ConvertFrom-Json).version
    }
    $revision = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    if ($previous -match ('^' + [regex]::Escape($series) + '\.(\d+)\.h([a-f0-9]+)$')) {
        $revision = if ($Matches[2] -eq $suffix) { [long]$Matches[1] } else { [Math]::Max($revision, [long]$Matches[1] + 1) }
    }
    $packageVersion = "$series.$revision.h$suffix"
    $generated = [ordered]@{
        (Join-Path $package 'bin\start-mcp.cmd') = $launcher
        $manifest = $template.Replace('__VERSION__', $packageVersion)
    }
    foreach ($path in $renderedSkills.Keys) {
        $generated[$path] = $renderedSkills[$path]
    }
    $null = $generated[$manifest] | ConvertFrom-Json
    foreach ($path in $files.Keys) {
        if ((Test-Path -LiteralPath $path -PathType Leaf) -and (Get-FileHash -LiteralPath $path).Hash -eq $hashes[$path]) { continue }
        if ($Verify) { throw "Missing or out of date: $path" }
        if ($path -eq $codexHooks) { continue }
        $parent = Split-Path $path -Parent
        [IO.Directory]::CreateDirectory($parent) | Out-Null
        if ($path -eq $engine) {
            $null = Install-BinaryWithHotSwap -SourceExe $image -TargetPath $engine -BinDir $parent
        } else {
            Copy-Item -LiteralPath $files[$path] -Destination $path -Force
        }
    }
    foreach ($path in $generated.Keys) {
        if ($Verify) {
            if (-not (Test-Path -LiteralPath $path -PathType Leaf) -or [IO.File]::ReadAllText($path) -cne $generated[$path]) { throw "Out of date: $path" }
        } else {
            [IO.Directory]::CreateDirectory((Split-Path $path -Parent)) | Out-Null
            [IO.File]::WriteAllText($path, $generated[$path], $utf8)
        }
    }
    # Activate the new hook commands only after both the engine and launcher are ready.
    if (-not $Verify -and -not $preserveHooks -and
        (-not (Test-Path -LiteralPath $codexHooks -PathType Leaf) -or
         (Get-FileHash -LiteralPath $codexHooks).Hash -ne $hashes[$codexHooks])) {
        Copy-Item -LiteralPath $hookTemplate -Destination $codexHooks -Force
    }
    Write-Host "Codex marketplace $packageVersion at $CodexDir"
    if (-not $InstallCodex) { return }
    $managed = @($files.Keys | Where-Object { $_ -ne $market }) + @($generated.Keys)
    if (-not $Verify) {
        if (-not $script:CodexRegistered) {
            codex plugin marketplace add $CodexDir
            if ($LASTEXITCODE -ne 0) { throw "Codex marketplace registration failed." }
        } elseif (Test-CodexInstall -Package $package -PackageVersion $packageVersion -ManagedFiles $managed -Probe) {
            Write-Host 'Codex cache matches. Skipping reinstall.'
            return
        }
        codex plugin add agyrs@agyrs-local
        if ($LASTEXITCODE -ne 0) { throw "Codex plugin installation failed." }
    }
    Test-CodexInstall -Package $package -PackageVersion $packageVersion -ManagedFiles $managed
}
