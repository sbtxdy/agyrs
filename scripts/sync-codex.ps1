# Environment switches retired by v6. The Codex template must never expose
# them, even when a caller inherited an older registration.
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

function Test-CustomCodexHooks {
    param([string]$Hooks, [string]$Template)
    if ($ForceTemplates -or -not (Test-Path -LiteralPath $Hooks -PathType Leaf)) { return $false }
    $hash = (Get-FileHash -LiteralPath $Hooks -Algorithm SHA256).Hash
    # Upgrade only byte-exact managed Python, unphased and phased launcher templates (LF or CRLF).
    $managed = @(
        (Get-FileHash -LiteralPath $Template -Algorithm SHA256).Hash
        'c2f29edc77e504348f228d1393dd65be60f3483af7fa00672c01d7e3d282ff22'
        '6e895b8b1083be73a55a0d303545ddaa5081887ed0193f1cfa93b17f7e158e5c'
        '07a1366dce8c6df4c57705645fb7ff3a79612dd245c11aa87e3f329f97aeccdc'
        '9ba1bf6f4175920abb81e28fce51da24a4ce8fa3c4c8fd6ec93593a56602bdc6'
        '392bcf5d18deaf1ee89de5eecc78b2e5b4adcbf4d9fd5b4a9797447abef7ae65'
        '2fea0c7ef60c2fe61ecf4e0a201dc18acf72d2e5054bc1f4e52c8208a67ab28e'
    )
    return $hash -notin $managed
}

function Get-CodexSemVerMatch {
    param([string]$Version)
    # Windows PowerShell 5.1 has no [semver]. Numeric identifiers cannot
    # start with zero, except in build metadata.
    $number = '(?:0|[1-9][0-9]*)'
    $part = "(?:$number|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    $metadata = '[0-9A-Za-z-]+'
    return [regex]::Match($Version, "\A($number)\.($number)\.($number)(?:-$part(?:\.$part)*)?(?:\+$metadata(?:\.$metadata)*)?\z")
}

function Get-CodexIdentity {
    param($Plan, [object[]]$Entries)
    $root = $Plan.Root
    if ($Entries.Name -contains 'plugin.json' -or $Entries.Name -contains '.codex-plugin') {
        throw "Conflicting plugin and marketplace roots at $root"
    }
    $market = Read-SyncIdentity $Plan '.agents\plugins\marketplace.json'
    if ($null -ne $market) {
        $plugins = Get-IdentityField $market plugins
        $name = Get-IdentityField $market name
        if ($name -isnot [string] -or $name -cne 'agyrs-local' -or
            $plugins -isnot [array] -or $plugins.Count -ne 1) {
            throw "Use a dedicated agyrs-local marketplace directory: $root"
        }
        $plugin = Get-IdentityField $plugins[0] name
        $source = Get-IdentityField $plugins[0] source
        $kind = Get-IdentityField $source source
        $path = Get-IdentityField $source path
        if ($plugin -isnot [string] -or $plugin -cne 'agyrs' -or $kind -isnot [string] -or $kind -cne 'local' -or
            $path -isnot [string] -or $path -cne './plugins/agyrs') {
            throw "Invalid agyrs marketplace identity or source path in $root\.agents\plugins\marketplace.json"
        }
    }
    $manifest = Read-SyncIdentity $Plan 'plugins\agyrs\.codex-plugin\plugin.json'
    if ($null -ne $manifest) {
        $name = Get-IdentityField $manifest name
        $version = Get-IdentityField $manifest version
        if ($name -isnot [string] -or $name -cne 'agyrs' -or $version -isnot [string] -or
            -not (Get-CodexSemVerMatch $version).Success) {
            throw "Invalid plugin name or version in $root\plugins\agyrs\.codex-plugin\plugin.json"
        }
    } elseif ($null -eq $market) {
        throw "Unknown non-empty Codex marketplace directory: $root"
    } else {
        $package = Join-Path $root 'plugins\agyrs'
        if ([IO.Directory]::Exists($package) -and (Get-ChildItem -LiteralPath $package -Force | Select-Object -First 1)) {
            throw "Missing agyrs plugin identity in non-empty directory: $package"
        }
    }
    return 'Codex'
}

function Test-CodexDestination {
    $hooks = Join-Path $CodexDir 'plugins\agyrs\hooks\hooks.json'
    $template = Join-Path $RepoRoot 'codex\hooks.json'
    if (Test-CustomCodexHooks $hooks $template) {
        Write-Warning "Preserving existing Codex hooks at $hooks; pass -ForceTemplates to replace them."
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

function Assert-CodexDirectLaunch {
    param([string]$Image)
    # Older builds have the same help text but silently accept a missing patch body.
    $event = @{
        hook_event_name = 'PreToolUse'
        tool_name = 'apply_patch'
        tool_input = $null
        cwd = $RepoRoot
    } | ConvertTo-Json -Compress
    $reply = Invoke-PluginEngine $Image @('hook-codex', 'PreToolUse') 'codex' -StdinText $event
    # S11 checks the Codex envelope. Probe the event-specific decision here.
    $response = $reply.Stdout | ConvertFrom-Json
    $decisions = @($response.PSObject.Properties | Where-Object {
        (Get-ConfigField $_.Value 'hookEventName') -ceq 'PreToolUse'
    })
    if ($reply.ExitCode -ne 0 -or $decisions.Count -ne 1 -or
        (Get-ConfigField $decisions[0].Value 'permissionDecision') -cne 'deny' -or
        (Get-ConfigField $decisions[0].Value 'permissionDecisionReason') -cnotmatch 'tool_input\.command') {
        throw 'Codex direct launch requires an engine that rejects missing apply_patch input. Rebuild agyrs before syncing.'
    }
}

function Get-CodexHookTrustDrift {
    param([string]$CodexHomeDir, [string]$Cache)
    $config = Join-Path $CodexHomeDir 'config.toml'
    if (-not (Test-Path -LiteralPath $config -PathType Leaf)) {
        return 'unknown (no config.toml trust records; check /hooks)'
    }
    # Only recognize the per-event tables written by Codex. Its trust hashes include
    # host-specific inputs and cannot be compared with a SHA-256 of hooks.json.
    $records = @{}
    $event = $null
    foreach ($line in [IO.File]::ReadLines($config)) {
        if ($line -match '^\s*\[') {
            $event = $null
            if ($line -cmatch '^\s*\[hooks\.state\."agyrs@agyrs-local:hooks/hooks\.json:(\w+):0:0"\]\s*(?:#.*)?$') {
                $event = $Matches[1]
                $records[$event] = @{}
            }
        } elseif ($event -and $line -cmatch '^\s*(trusted_hash|trusted_content_hash)\s*=\s*"sha256:([0-9a-f]{64})"\s*(?:#.*)?$') {
            $records[$event][$Matches[1]] = $Matches[2]
        }
    }
    $events = @('session_start', 'user_prompt_submit', 'pre_tool_use', 'post_tool_use')
    $missing = @($events | Where-Object { -not $records[$_] -or $records[$_].Count -ne 2 })
    if ($missing.Count) { return "incomplete (could not confirm saved hashes for $($missing -join ', '); check /hooks)" }
    $contents = @($events | ForEach-Object { $records[$_]['trusted_content_hash'] } | Sort-Object -Unique)
    if ($contents.Count -ne 1) { return 'suspected (inconsistent trusted_content_hash values; check /hooks)' }
    $hooks = Join-Path $Cache 'hooks\hooks.json'
    if (-not (Test-Path -LiteralPath $hooks -PathType Leaf)) { return 'unknown (cached hooks missing)' }
    $configTime = [IO.File]::GetLastWriteTimeUtc($config)
    if ([IO.File]::GetCreationTimeUtc($hooks) -gt $configTime -or [IO.File]::GetLastWriteTimeUtc($hooks) -gt $configTime) {
        return 'possible (cached hooks created or modified after config.toml; check /hooks)'
    }
    return 'unknown (4 saved records; confirm trust for the current commands in /hooks)'
}

function Resolve-CodexReceiptDirectory {
    param([string]$Path)
    # Resolve ancestor junctions before walking .git boundaries. Windows PowerShell
    # 5.1 exposes Target as a collection and lacks DirectoryInfo.ResolveLinkTarget.
    $dir = [IO.DirectoryInfo]::new($Path)
    $suffix = ''
    $seen = @{}
    while ($dir.Parent) {
        if ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            $target = (Get-Item -LiteralPath $dir.FullName -Force).Target
            if (-not $target -or $seen.ContainsKey($dir.FullName)) { return }
            $seen[$dir.FullName] = $true
            $dir = [IO.DirectoryInfo]::new([IO.Path]::Combine($dir.Parent.FullName, @($target)[0]))
            continue
        }
        $suffix = [IO.Path]::Combine($dir.Name, $suffix)
        $dir = $dir.Parent
    }
    return [IO.DirectoryInfo]::new([IO.Path]::Combine($dir.FullName, $suffix))
}

function ConvertTo-CodexReceiptPath {
    param([string]$Path)
    # short_path_hash strips the Win32 verbatim prefix and folds only ASCII letters.
    $plain = $Path.Replace('\', '/').TrimEnd('/') -replace '^//\?/UNC/', '//' -replace '^//\?/', ''
    return [regex]::Replace($plain, '[A-Z]', { param($m) $m.Value.ToLowerInvariant() })
}

function Get-CodexPatchReceipt {
    param([string]$Cache)
    # Only the caller's Codex thread can supply attribution. Never guess from the
    # newest checkpoint across threads, or forward this identity to Antigravity.
    $thread = ([string]$env:CODEX_THREAD_ID).Trim()
    if (-not $thread -or $thread -match '\p{Cc}') { return }
    $data = Join-Path $env:LOCALAPPDATA 'agyrs-codex\data'
    if ($env:AGYRS_PLUGIN_DATA -match '^[a-zA-Z]:[\\/]') { $data = $env:AGYRS_PLUGIN_DATA }
    # A hook can be scoped to the caller directory or its enclosing Git workspace.
    # Stop at the first .git marker, including a linked worktree's .git file.
    $caller = Resolve-CodexReceiptDirectory $CallerCwd
    if (-not $caller) { return }
    $workspaces = @($caller.FullName)
    $parent = $caller
    while ($parent -and -not (Test-Path -LiteralPath (Join-Path $parent.FullName '.git'))) {
        $parent = $parent.Parent
    }
    if ($parent -and $parent.FullName -ne $caller.FullName) { $workspaces += $parent.FullName }
    $threadKey = (Get-BytesSha256Hex ([Text.Encoding]::UTF8.GetBytes($thread))).Substring(0, 16)
    $hooks = Join-Path $Cache 'hooks\hooks.json'
    if (-not (Test-Path -LiteralPath $hooks -PathType Leaf)) { return }
    $cacheTime = [Math]::Max(
        ([DateTimeOffset][IO.File]::GetCreationTimeUtc($hooks)).ToUnixTimeMilliseconds(),
        ([DateTimeOffset][IO.File]::GetLastWriteTimeUtc($hooks)).ToUnixTimeMilliseconds())
    foreach ($workspace in $workspaces) {
        # Match short_path_hash / short_str_hash and the persisted journal record format.
        $root = ConvertTo-CodexReceiptPath $workspace
        $workspaceKey = (Get-BytesSha256Hex ([Text.Encoding]::UTF8.GetBytes($root))).Substring(0, 16)
        $dir = Join-Path $data "checkpoints\$workspaceKey\$threadKey"
        $metaPath = Join-Path $dir 'meta.json'
        if (-not (Test-Path -LiteralPath $metaPath -PathType Leaf)) { continue }
        $raw = [IO.File]::ReadAllText($metaPath)
        $meta = $raw | ConvertFrom-Json
        $latest = [long]$meta.latest
        if ($meta.version -ne 1 -or $latest -lt $meta.floor) { return }
        # A later MCP edit can follow a valid patch. Bound the search like ReadJournal::since.
        $floor = [Math]::Max([long]$meta.floor, $latest - 32)
        $discarded = @(Get-ConfigField $meta discarded)
        $hook = $null
        for ($id = $latest; $id -gt $floor; $id--) {
            if ($id -in $discarded) { continue }
            $tx = 't{0:000}' -f $id
            $record = [IO.File]::ReadAllText((Join-Path $dir "$tx.json")) | ConvertFrom-Json
            if ($record.id -ne $id -or $record.time_ms -gt $meta.updated_at_ms) { return }
            if ($record.time_ms -lt $cacheTime) { break }
            if ($record.source -cne 'hook' -or (Get-ConfigField $record hook_batch) -cnotmatch '^[a-f0-9]{64}$' -or
                -not $record.changes.Count) { continue }
            $hook = $record
            break
        }
        if ($raw -cne [IO.File]::ReadAllText($metaPath)) { return }
        # A stable edit-only journal at the caller must not hide a hook in the Git root.
        if (-not $hook) { continue }
        if ((ConvertTo-CodexReceiptPath $hook.root) -cne $root) {
            return [pscustomobject]@{ Trigger = 'unverified (workspace differs)'; Owner = "mismatch ($tx workspace differs)" }
        }
        return [pscustomobject]@{
            Trigger = "observed ($tx hook batch in journal, loaded plugin version unverified)"
            Owner = "matched ($tx in caller workspace and thread journal)"
        }
    }
}

function Write-CodexChecks {
    param([string]$Consistency, $Enabled, [string]$Trust = 'unknown (installation unavailable)', [string]$Cache)
    $enabledState = if ($Enabled -is [bool]) { $Enabled.ToString().ToLowerInvariant() } else { 'unknown (no plugin list evidence)' }
    $trigger = 'unverified (no matching recent hook receipt available)'
    $owner = 'unverified (requires a patch receipt for the caller workspace and thread)'
    if ($Cache) {
        try {
            $receipt = Get-CodexPatchReceipt $Cache
            if ($receipt) {
                $trigger = $receipt.Trigger
                $owner = $receipt.Owner
            }
        } catch {
            $trigger = 'unverified (checkpoint evidence unavailable)'
        }
    }
    Write-Host "Codex installation consistency: $Consistency"
    Write-Host "Codex plugin enabled: $enabledState"
    Write-Host "Codex hook trust drift: $Trust"
    Write-Host "Codex hook trigger: $trigger"
    Write-Host "Codex transaction ownership: $owner"
}

function Test-CodexInstall {
    param([string]$Package, [string]$PackageVersion, [string[]]$ManagedFiles, [string]$CustomHooks, [switch]$Probe)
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
    $consistency = "passed ($PackageVersion, source and cache match)"
    if ($CustomHooks) {
        # User-owned hooks are compared separately so a mismatch never causes an automatic reinstall.
        $cachedHooks = Join-Path $cache 'hooks\hooks.json'
        $difference = if (-not (Test-Path -LiteralPath $cachedHooks -PathType Leaf)) {
            'custom hooks missing from the installed cache'
        } elseif ((Get-FileHash -LiteralPath $cachedHooks).Hash -ne (Get-FileHash -LiteralPath $CustomHooks).Hash) {
            'custom hooks differ from the installed cache'
        }
        if ($difference) {
            $consistency = "managed files match ($PackageVersion), $difference"
            Write-Warning "Compare $CustomHooks with $cachedHooks before reinstalling. Back up custom changes and review /hooks in a new Codex session."
        }
    }
    $enabled = Get-ConfigField $installed 'enabled'
    if ($enabled -is [bool] -and -not $enabled) { Write-Warning 'The installed Codex plugin is disabled.' }
    try {
        $trust = Get-CodexHookTrustDrift $codexHome $cache
    } catch {
        $trust = 'unknown (unable to inspect Codex trust records; check /hooks)'
    }
    Write-CodexChecks $consistency $enabled $trust $cache
    if ($Probe) { return $true }
}

function Read-CodexCandidate {
    param([string]$Image, [switch]$Skills)
    # A source-only dry run can validate the template before the candidate exists.
    $catalog = $null
    $tools = '__TOOLS__'
    if ($Image) {
        Assert-CodexDirectLaunch $Image
        $catalog = Read-ToolManifest $Image
        $tools = $catalog.codex_default_tools -join ','
    }
    $mcp = [IO.File]::ReadAllText((Join-Path $RepoRoot 'codex\mcp.json')).Replace('__TOOLS__', $tools)
    $server = ($mcp | ConvertFrom-Json).mcpServers.agyrs
    $allowedArgs = @("mcp --ipc --tools $tools")
    if ($server.command -cne './bin/agyrs.exe' -or ($server.args -join ' ') -cnotin $allowedArgs -or
        @($server.env_vars | Where-Object { $_ -in $RetiredEnvKeys }).Count -gt 0 -or $server.env_vars -cnotcontains 'CODEX_HOME' -or
        $server.startup_timeout_sec -ne 30 -or $server.tool_timeout_sec -ne 180 -or $server.env.AGYRS_HOST_PROFILE -cne 'codex') {
        throw 'Unexpected Codex MCP launch configuration in codex/mcp.json.'
    }
    $schema = $null
    if ($Image) {
        # Resolve only the output settings passed by Codex. Keep the package independent of this process.
        $probeEnv = @{ AGYRS_HOST_PROFILE = $server.env.AGYRS_HOST_PROFILE }
        foreach ($key in $OutputEnvKeys) {
            $value = Get-ConfigField $server.env $key
            if ($null -eq $value -and $key -in $server.env_vars) {
                $value = [Environment]::GetEnvironmentVariable($key)
            }
            if ($null -ne $value) { $probeEnv[$key] = $value }
        }
        $probeArgs = @('--tools', $tools, 'schema')
        if ($Skills) { $probeArgs += '--skills' }
        $schema = Read-CandidateSchema $Image $probeArgs 'codex' ([pscustomobject]$probeEnv)
    }
    return [pscustomobject]@{ Mcp = $mcp; Schema = $schema; ToolManifest = $catalog }
}

function Sync-CodexMarketplace {
    param($Candidate, [scriptblock]$BeforePublish)
    $source = Join-Path $RepoRoot "codex"
    $package = Join-Path $CodexDir "plugins\agyrs"
    $market = Join-Path $CodexDir ".agents\plugins\marketplace.json"
    $marketSource = Join-Path $source "marketplace.json"
    $manifest = Join-Path $package ".codex-plugin\plugin.json"
    $engine = Join-Path $package "bin\agyrs.exe"
    $utf8 = [Text.UTF8Encoding]::new($false)
    $version = (Get-Content -LiteralPath $SourceManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json).version
    if ($DryRun -and -not $Verify) {
        if ($BinaryPath) {
            $dryRunVersion = & $ReleaseExe --version
            if ($LASTEXITCODE -ne 0 -or $dryRunVersion.Trim() -ne "agyrs $version") { throw "Unexpected Codex binary version: $dryRunVersion" }
        }
        $null = Read-CodexCandidate $BinaryPath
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
    if ($Verify) {
        Assert-SyncReady $marketPlan
        if (-not [IO.File]::Exists($manifest) -or -not [IO.File]::Exists($market) -or -not [IO.File]::Exists($engine)) {
            throw "Codex plugin not installed or missing managed files at $CodexDir"
        }
    }
    $actual = & $image --version
    if ($LASTEXITCODE -ne 0 -or $actual.Trim() -ne "agyrs $version") { throw "Unexpected Codex binary version: $actual" }
    if ($Verify) { $Candidate = Read-CodexCandidate $image -Skills }
    $mcp = $Candidate.Mcp
    $schema = $Candidate.Schema
    $renderedSkills = [ordered]@{}
    foreach ($name in @('agyrs-code-intel', 'agyrs-edit-shell')) {
        $sourcePath = Join-Path (Join-Path $SourceSkillsDir $name) 'SKILL.md'
        $sourceText = [IO.File]::ReadAllText($sourcePath).Replace("`r`n", "`n")
        $sourceHash = Get-BytesSha256Hex $utf8.GetBytes($sourceText)
        $skill = Get-ConfigField $schema.skills $name
        if (-not $skill -or $skill.source_sha256 -ne $sourceHash -or $null -eq $skill.text) {
            throw "Codex skill source mismatch: $sourcePath. Rebuild the binary before syncing."
        }
        $renderedSkills[(Join-Path $package "skills\$name\SKILL.md")] = ([string]$skill.text).Replace("`r`n", "`n")
    }

    $files = [ordered]@{
        $market = $marketSource
        (Join-Path $package 'LICENSE') = $SourceLicensePath
        (Join-Path $package 'assets\logo.svg') = Join-Path $SourceAssetsDir 'logo.svg'
    }
    $codexHooks = Join-Path $package 'hooks\hooks.json'
    $hookTemplate = Join-Path $source 'hooks.json'
    $preserveHooks = Test-CustomCodexHooks $codexHooks $hookTemplate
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
    $template = [IO.File]::ReadAllText((Join-Path $source 'plugin.json'))
    $hashes = [ordered]@{}
    foreach ($path in $files.Keys) {
        $hashes[$path] = (Get-FileHash -LiteralPath $files[$path] -Algorithm SHA256).Hash
    }
    # User-managed Codex hooks are preserved during verification. Keep the package
    # identity tied to the managed hook template so customizing hooks cannot make a
    # byte-identical package manifest appear stale on the next verify.
    $identityHashes = [ordered]@{}
    foreach ($path in $files.Keys) {
        $identityHashes[$path] = if ($path -eq $codexHooks -and $preserveHooks) {
            (Get-FileHash -LiteralPath $hookTemplate -Algorithm SHA256).Hash
        } else {
            $hashes[$path]
        }
    }
    $identity = ($identityHashes.Values -join '') + ($renderedSkills.Values -join '') + $mcp + $template
    $suffix = (Get-BytesSha256Hex $utf8.GetBytes($identity)).Substring(0, 12)
    $versionMatch = Get-CodexSemVerMatch $version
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
        (Join-Path $package '.mcp.json') = $mcp
        $manifest = $template.Replace('__VERSION__', $packageVersion)
    }
    foreach ($path in $renderedSkills.Keys) {
        $generated[$path] = $renderedSkills[$path]
    }
    $null = $generated[$manifest] | ConvertFrom-Json
    if ($Verify) {
        foreach ($path in $files.Keys) {
            if (-not (Test-Path -LiteralPath $path -PathType Leaf) -or (Get-FileHash -LiteralPath $path).Hash -ne $hashes[$path]) {
                throw "Missing or out of date: $path"
            }
        }
        foreach ($path in $generated.Keys) {
            if (-not (Test-Path -LiteralPath $path -PathType Leaf) -or [IO.File]::ReadAllText($path) -cne $generated[$path]) { throw "Out of date: $path" }
        }
    } else {
        Write-Host '==> Codex managed files'
        if ($hashes[$engine] -ne $candidateHash) { throw "Candidate binary changed during sync: $image" }
        foreach ($path in $files.Keys) {
            if ($path -in $market, $codexHooks) { continue }
            Add-SyncItem $marketPlan $path -Source $files[$path] -Hash $hashes[$path] -Image:($path -eq $engine)
        }
        foreach ($path in $generated.Keys) {
            if ($path -ne $manifest) { Add-SyncItem $marketPlan $path -Text $generated[$path] }
        }
        # Expose hooks, package version and marketplace only after their dependencies.
        if (-not $preserveHooks) {
            Add-SyncItem $marketPlan $codexHooks -Source $hookTemplate -Hash $hashes[$codexHooks]
        }
        Add-SyncItem $marketPlan $manifest -Text $generated[$manifest]
        Add-SyncItem $marketPlan $market -Source $marketSource -Hash $hashes[$market]
        # Finish planning and checking both hosts before publishing either.
        if ($BeforePublish) { & $BeforePublish }
        Invoke-SyncPlan $marketPlan {
            $diskVersion = & $engine --version
            if ($LASTEXITCODE -ne 0 -or $diskVersion.Trim() -ne "agyrs $version") {
                throw "Unexpected Codex binary version: $diskVersion"
            }
            if ($HostTarget -eq 'All') { Assert-SyncStamp $TargetExe $candidateHash }
        } -AfterCommit {
            Complete-CodexInstall
        }
        return
    }
    Complete-CodexInstall
}

function Complete-CodexInstall {
    Write-Host "Codex marketplace $packageVersion at $CodexDir"
    if (-not $InstallCodex) {
        if ($Verify) { Write-CodexChecks 'marketplace only (installed cache unchecked)' $null 'unknown (marketplace only)' }
        else { Write-Host 'Codex CLI: skipped. Registration and installed cache unchanged.' }
        return
    }
    $managed = @($files.Keys | Where-Object {
            $_ -ne $market -and -not ($preserveHooks -and $_ -eq $codexHooks)
        }) + @($generated.Keys)
    $install = @{ Package = $package; PackageVersion = $packageVersion; ManagedFiles = $managed }
    if ($preserveHooks) { $install.CustomHooks = $codexHooks }
    if ($Verify) {
        Test-CodexInstall @install
        return
    }
    # Registration and the CLI cache are external to local file recovery.
    try {
        if ($script:CodexRegistered -and (Test-CodexInstall @install -Probe)) {
            Write-Host 'Codex managed files match. Skipping reinstall.'
        } else {
            if (-not $script:CodexRegistered) {
                codex plugin marketplace add $CodexDir
                if ($LASTEXITCODE -ne 0) { throw "Codex marketplace registration failed." }
                Write-Host 'Codex CLI: marketplace registered'
            }
            codex plugin add agyrs@agyrs-local
            if ($LASTEXITCODE -ne 0) { throw "Codex plugin installation failed." }
            Test-CodexInstall @install
        }
        Write-Host 'Codex CLI: verified'
    } catch {
        Write-Host 'Codex CLI: failed. Marketplace committed. Retry with -HostTarget Codex.'
        throw
    }
}
