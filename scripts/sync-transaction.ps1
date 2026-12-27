# One local installation at a time. Only the invoking process owns the journal.
# Keep recovery files out of assets, skills and the Codex package/cache.
function New-SyncPlan {
    param([string]$Root, [string]$Label, [switch]$Marketplace)
    $id = [guid]::NewGuid().ToString('N')
    if ($Root.Length -gt [IO.Path]::GetPathRoot($Root).Length) {
        $Root = $Root.TrimEnd('\','/')
    }
    $plan = @{
        Root = $Root; Label = $Label; Id = $id
        Boundary = [AgyrsSyncBoundary]::new($Root)
        Peer = $null
        Recovery = Join-Path $Root ".agyrs-rollback-$id"
        Expected = @{}; Directories = @{}
        Items = [Collections.Generic.List[object]]::new()
        Stale = @{}; Marketplace = [bool]$Marketplace
    }
    $plan.Kind = Get-SyncDestinationKind $plan
    return $plan
}

function Get-SyncStamp {
    param([string]$Path)
    $attributes = Get-SyncAttributes $Path
    if ($null -eq $attributes) { return 'missing' }
    if (-not ($attributes -band [IO.FileAttributes]::Directory)) { return Get-FileSha256Hex $Path }
    # Only retired subtrees (or file/directory conflicts) need a tree digest.
    $tree = [Text.StringBuilder]::new()
    foreach ($child in (Get-ChildItem -LiteralPath $Path -Force | Sort-Object Name)) {
        [void]$tree.Append($child.Name.Length).Append(':').Append($child.Name).Append((Get-SyncStamp $child.FullName))
    }
    return 'tree:' + (Get-BytesSha256Hex ([Text.Encoding]::UTF8.GetBytes($tree.ToString())))
}

function Assert-SyncParents {
    param([string]$Root, [string]$Path)
    $parent = [IO.Path]::GetDirectoryName($Path)
    while ($true) {
        if (-not $parent) { throw "Outside installation root: $Path" }
        $null = Get-SyncAttributes $parent
        if ($parent -eq $Root) { break }
        $parent = [IO.Path]::GetDirectoryName($parent)
    }
}

function Watch-SyncPath {
    param($Plan, [string]$Path)
    if (-not $Plan.Expected.ContainsKey($Path)) {
        Assert-SyncParents $Plan.Root $Path
        $Plan.Expected[$Path] = Get-SyncStamp $Path
    }
}

function Assert-SyncStamp {
    param([string]$Path, [string]$Expected)
    if ((Get-SyncStamp $Path) -cne $Expected) {
        throw "$Path changed during sync. Preserving it. Review before retrying."
    }
}

function Add-SyncDirectory {
    param($Plan, [string]$Path)
    if ($Path -eq $Plan.Root -or $Plan.Directories.ContainsKey($Path)) { return }
    if (-not $Path.StartsWith($Plan.Root.TrimEnd('\','/') + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Outside installation root: $Path"
    }
    Add-SyncDirectory $Plan ([IO.Path]::GetDirectoryName($Path))
    $Plan.Directories[$Path] = $true
    if ([IO.Directory]::Exists($Path)) {
        $Plan.Boundary.WatchDirectory($Path)
        return
    }
    Add-SyncItem $Plan $Path -Directory
}

function Add-SyncItem {
    param($Plan, [string]$Path, [string]$Source, [string]$Text, [switch]$Remove,
          [switch]$Directory, [switch]$Image, [string]$Hash)
    if (-not $Directory) { Add-SyncDirectory $Plan ([IO.Path]::GetDirectoryName($Path)) }
    Watch-SyncPath $Plan $Path
    $before = $Plan.Expected[$Path]
    $bytes = $null
    $after = if ($Remove) { 'missing' }
        elseif ($Directory) { 'directory' }
        elseif ($Source) {
            if ($Hash) { $Hash.ToLowerInvariant() } else { Get-FileSha256Hex $Source }
        } else {
            $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
            Get-BytesSha256Hex $bytes
        }
    $index = $Plan.Items.Count
    $backup = Join-Path $Plan.Recovery "$index.old"
    $undo = Join-Path $Plan.Recovery "$index.undo"
    $stage = "$Path.new.$($Plan.Id)"
    if ($Image) {
        if ($before -like 'tree:*') { throw "Expected a binary file at $Path" }
        # A live image may outlast rollback. Keep it outside a newly created
        # bin/ and outside the package copied by the Codex CLI.
        $rootImage = Join-Path $Plan.Root '.agyrs.exe'
        $prefix = if ($Plan.Marketplace) { $rootImage } else { $Path }
        $backup = "$prefix.old.$($Plan.Id)"
        $undo = "$rootImage.old.undo-$($Plan.Id)"
        if (-not $Plan.Marketplace -and -not [IO.File]::Exists("$Path.new.$PID")) { $stage = "$Path.new.$PID" }
        if ([IO.Directory]::Exists($Plan.Root)) {
            foreach ($old in (Get-ChildItem -LiteralPath $Plan.Root -Filter '.agyrs.exe.old.undo-*' -File)) {
                if ($old.Name -match '^\.agyrs\.exe\.old\.undo-[0-9a-f]{32}$') {
                    $Plan.Stale[$old.FullName] = Get-SyncStamp $old.FullName
                }
            }
        }
        if ($before -ne 'missing') {
            $filter = [IO.Path]::GetFileName($prefix) + '.old.*'
            foreach ($old in (Get-ChildItem -LiteralPath ([IO.Path]::GetDirectoryName($prefix)) -Filter $filter -File)) {
                if ($old.Name -match '\.old\.(?:[0-9a-f]{32}|\d{17}-\d+)$') {
                    $Plan.Stale[$old.FullName] = Get-SyncStamp $old.FullName
                }
            }
        }
    }
    # Antigravity intentionally exercises hot-swap even for a same-build repair.
    if ($before -ceq $after -and (-not $Image -or $Plan.Marketplace)) { return }
    $Plan.Items.Add(@{
        Root = $Plan.Root; Path = $Path; Before = $before; After = $after
        Boundary = $Plan.Boundary
        Backup = $backup; Stage = $stage; Undo = $undo
        Image = [bool]$Image; Source = $Source; Bytes = $bytes
        Saved = $false; Published = $false
    })
    $action = if ($Remove) { 'remove' } elseif ($before -eq 'missing') { 'add' } else { 'replace' }
    Write-Host "    $action $Path"
}

function Move-SyncEntry {
    param([string]$From, [string]$To)
    if ([IO.Directory]::Exists($From)) { [IO.Directory]::Move($From, $To) }
    else { [IO.File]::Move($From, $To) }
}

function Publish-SyncItem {
    param($Item)
    $path = $Item.Path
    $Item.Boundary.Check()
    Assert-SyncParents $Item.Root $path
    Assert-SyncParents $Item.Root $Item.Backup
    $hasOld = $Item.Before -ne 'missing'
    $file = $Item.After -notin 'missing','directory'
    $staged = $false
    try {
        if ($file) {
            $out = [IO.File]::Open($Item.Stage, 'CreateNew', 'Write', 'None')
            $staged = $true
            try {
                if ($Item.Source) {
                    $source = [IO.File]::OpenRead($Item.Source)
                    try { $source.CopyTo($out) } finally { $source.Dispose() }
                } else {
                    $out.Write($Item.Bytes, 0, $Item.Bytes.Length)
                }
            } finally { $out.Dispose() }
            Assert-SyncStamp $Item.Stage $Item.After
        }
        $Item.Boundary.Check()
        Assert-SyncParents $Item.Root $path
        Assert-SyncParents $Item.Root $Item.Backup
        Assert-SyncStamp $path $Item.Before
        if ($hasOld -and $file -and -not $Item.Image -and $Item.Before -notlike 'tree:*') {
            # Replace keeps the old ACL. Inspect the actual displaced file too:
            # a writer can win the interval between the check and Replace.
            try { [IO.File]::Replace($Item.Stage, $path, $Item.Backup) }
            catch {
                # ReplaceFile can move the original out before a later step fails.
                $Item.Saved = [IO.File]::Exists($Item.Backup)
                throw
            }
            $Item.Saved = $true
            $Item.Published = $true
            $staged = $false
        } else {
            if ($hasOld) {
                if ($Item.Image) {
                    try { Move-Item -LiteralPath $path -Destination $Item.Backup -ErrorAction Stop }
                    finally { $Item.Saved = [IO.File]::Exists($Item.Backup) }
                } else {
                    Move-SyncEntry $path $Item.Backup
                    $Item.Saved = $true
                }
            }
            if ($file) {
                [IO.File]::Move($Item.Stage, $path)
                $Item.Published = $true
                $staged = $false
            } elseif ($Item.After -eq 'directory') {
                $Item.Boundary.CreateChild($path)
                $Item.Published = $true
            }
        }
        if ($Item.Saved) { Assert-SyncStamp $Item.Backup $Item.Before }
        if ($Item.After -ne 'directory') { Assert-SyncStamp $path $Item.After }
    } finally {
        if ($staged -and [IO.File]::Exists($Item.Stage)) {
            $Item.Boundary.Check()
            Assert-SyncParents $Item.Root $Item.Stage
            Remove-Item -LiteralPath $Item.Stage -Force -ErrorAction SilentlyContinue
        }
    }
}

function Undo-SyncItem {
    param($Item)
    $path = $Item.Path
    $Item.Boundary.Check()
    Assert-SyncParents $Item.Root $path
    Assert-SyncParents $Item.Root $Item.Backup
    Assert-SyncParents $Item.Root $Item.Undo
    # Never displace the current file for a missing or altered backup.
    if ($Item.Saved) { Assert-SyncStamp $Item.Backup $Item.Before }
    if ($Item.Published) {
        if ($Item.After -eq 'directory') {
            # Never remove anything that appeared inside a directory we created.
            $Item.Boundary.RemoveChild($path)
        } else {
            Assert-SyncStamp $path $Item.After
            [IO.File]::Move($path, $Item.Undo)
        }
    }
    $detached = $Item.Published -and $Item.After -ne 'directory'
    try {
        if ($detached) { Assert-SyncStamp $Item.Undo $Item.After }
        if ($Item.Saved) {
            # A publisher may already own the original name. Never overwrite it.
            Move-SyncEntry $Item.Backup $path
        }
    } catch {
        $reason = $_.Exception.Message
        if ($detached) {
            try { [IO.File]::Move($Item.Undo, $path) }
            catch { throw "$reason Displaced file at $($Item.Undo): $($_.Exception.Message)" }
        }
        throw
    }
    if ($detached) {
        # The target has already been restored. An open image can prevent
        # cleanup, but must not be reported as a failed restoration.
        try { [IO.File]::Delete($Item.Undo) }
        catch {
            $kind = if ($Item.Image) { 'old image' } else { 'temporary file' }
            Write-Warning "Retained $kind $($Item.Undo): $($_.Exception.Message)"
        }
    }
}

function Clear-SyncBackups {
    param($Plan)
    foreach ($entry in $Plan.Items) {
        if (-not $entry.Saved) { continue }
        try {
            $Plan.Boundary.Check()
            Assert-SyncParents $Plan.Root $entry.Backup
            Assert-SyncStamp $entry.Backup $entry.Before
            Remove-Item -LiteralPath $entry.Backup -Recurse -Force -ErrorAction Stop
        } catch {
            Write-Warning "Retained backup $($entry.Backup): $($_.Exception.Message)"
        }
    }
    foreach ($old in $Plan.Stale.Keys) {
        try {
            $Plan.Boundary.Check()
            Assert-SyncParents $Plan.Root $old
            Assert-SyncStamp $old $Plan.Stale[$old]
            Remove-Item -LiteralPath $old -Force -ErrorAction Stop
        } catch { Write-Warning "Retained old image $old. $($_.Exception.Message)" }
    }
}

function Invoke-SyncPlan {
    param($Plan, [scriptblock]$Validate, [scriptblock]$AfterCommit)
    try {
        Assert-SyncReady $Plan
        if ($Plan.Peer) { Assert-SyncReady $Plan.Peer }
        $Plan.Boundary.Acquire()
        if ($Plan.Peer) { $Plan.Boundary.ShareParents($Plan.Peer.Boundary) }
        try {
            # Disambiguate useAsync and FileSystemRights overloads on Windows PowerShell.
            $lock = [IO.FileStream]::new(
                (Join-Path $Plan.Root '.agyrs-sync.lock'), [IO.FileMode]::CreateNew,
                [IO.FileAccess]::Write, [IO.FileShare]::None, 1, [IO.FileOptions]::DeleteOnClose)
        } catch {
            throw "$($Plan.Label): failed to acquire sync lock. $($_.Exception.Message)"
        }
        try {
            Invoke-LocalSync $Plan $Validate
            # Serialize CLI readers with cooperating publishers. External failures
            # cannot unwind the already validated local package.
            if ($AfterCommit) { & $AfterCommit }
        } finally { $lock.Dispose() }
    } finally { $Plan.Boundary.Dispose() }
}

function Invoke-LocalSync {
    param($Plan, [scriptblock]$Validate)
    $committed = $false
    $recoveryCreated = $false
    try {
        $Plan.Boundary.Check()
        foreach ($path in $Plan.Expected.Keys) {
            Assert-SyncParents $Plan.Root $path
            Assert-SyncStamp $path $Plan.Expected[$path]
        }
        $Plan.Boundary.CreateChild($Plan.Recovery)
        $recoveryCreated = $true
        foreach ($item in $Plan.Items) {
            if ($item.Path -eq $TargetMcpConfig) { Write-Host "==> Updating MCP configuration -> $($item.Path)" }
            Publish-SyncItem -Item $item
            $Plan.Expected[$item.Path] = $item.After
        }
        $Plan.Boundary.Check()
        & $Validate
        $Plan.Boundary.Check()
        foreach ($path in $Plan.Expected.Keys) {
            Assert-SyncParents $Plan.Root $path
            if ($Plan.Expected[$path] -ne 'directory') { Assert-SyncStamp $path $Plan.Expected[$path] }
        }
        Write-Host "$($Plan.Label): committed"
        Write-Host 'Running MCP sessions are unchanged.'
        $committed = $true
    } catch {
        $failure = $_.Exception.Message
        Write-Host "$($Plan.Label): failed"
        $errors = @()
        for ($i = $Plan.Items.Count - 1; $i -ge 0; $i--) {
            $item = $Plan.Items[$i]
            if (-not ($item.Saved -or $item.Published)) { continue }
            try { Undo-SyncItem $item }
            catch {
                $backup = if ($item.Saved) { $item.Backup } else { 'none (new entry)' }
                $errors += "Cannot restore $($item.Path). Backup: $backup. $($_.Exception.Message)"
            }
        }
        if ($errors.Count) {
            throw "$failure $($errors -join ' ') Check changed or locked paths and recovery files in $($Plan.Recovery) before retrying."
        }
        throw
    } finally {
        try {
            $Plan.Boundary.Check()
            if ($committed) { Clear-SyncBackups $Plan }
            # Only remove an empty recovery directory. Never purge conflicts.
            if ($recoveryCreated) { $Plan.Boundary.RemoveChild($Plan.Recovery) }
        } catch {
            Write-Warning "Recovery files at $($Plan.Recovery): $($_.Exception.Message)"
        }
    }
}
