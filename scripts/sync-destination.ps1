# A path string (even a resolved one) cannot distinguish two successive
# directories at the same name. Capture the local file IDs and the resolved
# destination before reading a registration. Pin the chain while publishing.
# Windows PowerShell 5.1 lacks ResolveLinkTarget and directory handles.
if (-not ('AgyrsSyncBoundary' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Text;
using System.Collections.Generic;
using System.ComponentModel;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public sealed class AgyrsSyncBoundary : IDisposable {
    [StructLayout(LayoutKind.Sequential)]
    struct Info {
        public uint Attributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME Created, Accessed, Written;
        public uint Volume, SizeHigh, SizeLow, Links, IdHigh, IdLow;
    }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern SafeFileHandle CreateFile(string path, uint access, FileShare share,
        IntPtr security, FileMode mode, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool GetFileInformationByHandle(SafeFileHandle file, out Info info);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern uint GetFinalPathNameByHandle(SafeFileHandle file, StringBuilder name, uint size, uint flags);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateDirectory(string path, IntPtr security);

    readonly SortedDictionary<string, string> chain = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
    readonly Dictionary<string, string> missingTargets = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
    readonly List<SafeFileHandle> pins = new List<SafeFileHandle>();
    readonly Dictionary<string, SafeFileHandle> created = new Dictionary<string, SafeFileHandle>(StringComparer.OrdinalIgnoreCase);
    public string Root { get; private set; }
    public string Destination { get; private set; }
    public bool Exists { get { return chain[Root] != null; } }

    static Exception Failure(string path, int error) {
        return new IOException("Cannot verify installation directory " + path + ": " + new Win32Exception(error).Message);
    }

    // Open the link itself as well as the directory it redirects to. A link at
    // the install root is never allowed. Existing redirected profiles and
    // volume mount points above it are allowed only when fully resolvable.
    string Identify(string path, bool follow, bool pin, out string resolved) {
        resolved = null;
        var share = pin ? FileShare.ReadWrite : FileShare.ReadWrite | FileShare.Delete;
        // An attributes-only handle does not participate in Windows sharing
        // checks. FILE_LIST_DIRECTORY makes denial of FILE_SHARE_DELETE real.
        var file = CreateFile(path, pin ? 1u : 0u, share, IntPtr.Zero, FileMode.Open,
            0x02000000u | (follow ? 0u : 0x00200000u), IntPtr.Zero);
        try {
            if (file.IsInvalid) {
                int error = Marshal.GetLastWin32Error();
                if (!follow && (error == 2 || error == 3)) return null;
                throw Failure(path, error);
            }
            Info info;
            if (!GetFileInformationByHandle(file, out info)) throw Failure(path, Marshal.GetLastWin32Error());
            var attr = (FileAttributes)info.Attributes;
            if ((attr & FileAttributes.Directory) == 0 || (info.IdHigh | info.IdLow) == 0)
                throw new IOException("Invalid installation directory or missing file identity: " + path);
            var id = String.Format("{0:x8}:{1:x8}{2:x8}", info.Volume, info.IdHigh, info.IdLow);
            if ((attr & FileAttributes.ReparsePoint) != 0 && !follow) {
                if (path.Equals(Root, StringComparison.OrdinalIgnoreCase) ||
                    path.StartsWith(Root + "\\", StringComparison.OrdinalIgnoreCase))
                    throw new IOException("Refusing linked installation directory: " + path);
                id += ">" + Identify(path, true, pin, out resolved);
            } else {
                // A volume GUID also disambiguates aliases through drive mounts.
                var name = new StringBuilder(512);
                uint len = GetFinalPathNameByHandle(file, name, (uint)name.Capacity, 1);
                if (len == 0) len = GetFinalPathNameByHandle(file, name, (uint)name.Capacity, 0);
                if (len >= name.Capacity) {
                    name.EnsureCapacity((int)len + 1);
                    len = GetFinalPathNameByHandle(file, name, (uint)name.Capacity, 1);
                    if (len == 0) len = GetFinalPathNameByHandle(file, name, (uint)name.Capacity, 0);
                }
                if (len == 0 || len >= name.Capacity) throw Failure(path, Marshal.GetLastWin32Error());
                resolved = name.ToString().TrimEnd('\\');
                id += ":" + resolved;
            }
            if (pin) { pins.Add(file); file = null; }
            return id;
        } finally { if (file != null) file.Dispose(); }
    }

    public AgyrsSyncBoundary(string root) {
        Root = root;
        var paths = new Stack<string>();
        for (string p = root; p != null; p = Path.GetDirectoryName(p)) paths.Push(p);
        foreach (string path in paths) {
            string resolved;
            chain.Add(path, Identify(path, false, false, out resolved));
            if (resolved == null) {
                if (Destination == null) throw new IOException("Missing volume for " + root);
                Destination = Path.Combine(Destination, Path.GetFileName(path));
                missingTargets.Add(Destination, path);
            } else Destination = resolved;
        }
    }

    public void WatchDirectory(string path) {
        string resolved;
        string id = Identify(path, false, false, out resolved);
        if (id == null) throw new IOException("Installation directory disappeared: " + path);
        chain.Add(path, id);
    }

    public void CreateChild(string path) {
        if (!path.StartsWith(Root + "\\", StringComparison.OrdinalIgnoreCase))
            throw new IOException("Outside installation root: " + path);
        if (!CreateDirectory(path, IntPtr.Zero)) throw Failure(path, Marshal.GetLastWin32Error());
        string resolved;
        string id = Identify(path, false, true, out resolved);
        if (id == null) throw new IOException("Directory disappeared during sync: " + path);
        chain.Add(path, id);
        created.Add(path, pins[pins.Count - 1]);
    }

    public void RemoveChild(string path) {
        Check();
        // Only a directory created by this transaction can be removed.
        // Directory.Delete fails if another writer left anything inside it.
        created[path].Dispose();
        Directory.Delete(path);
        created.Remove(path);
        chain.Remove(path);
    }

    public void Check() {
        foreach (var pair in chain) {
            string resolved;
            if (Identify(pair.Key, false, false, out resolved) != pair.Value)
                throw new IOException("Installation directory changed during sync: " + pair.Key + " (target " + Root + ")");
        }
    }

    public void Acquire() {
        Check();
        foreach (string path in new List<string>(chain.Keys)) {
            string resolved;
            bool missing = chain[path] == null;
            if (missing && !CreateDirectory(path, IntPtr.Zero)) throw Failure(path, Marshal.GetLastWin32Error());
            string id = Identify(path, false, true, out resolved);
            if (id == null || (missing ? id.Contains(">") : id != chain[path]))
                throw new IOException("Installation directory changed during sync: " + path);
            chain[path] = id;
        }
        Check();
    }

    // Two new installations may have a common, previously missing parent.
    // Match by resolved destination across redirected profiles, but require
    // the peer to re-check the actual file ID through its own spelling.
    public void ShareParents(AgyrsSyncBoundary peer) {
        foreach (var pair in missingTargets) {
            string path;
            if (peer.missingTargets.TryGetValue(pair.Key, out path))
                peer.chain[path] = chain[pair.Value];
        }
        peer.Check();
    }

    public void Dispose() {
        foreach (var file in pins) file.Dispose();
        pins.Clear();
        created.Clear();
    }
}
'@
}

function Get-SyncAttributes {
    param([string]$Path)
    # Test-Path may report a dangling link as missing. Do not follow it,
    # and do not classify access denied or an I/O failure as an empty target.
    try { $attributes = [IO.File]::GetAttributes($Path) }
    catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { return }
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing linked installation entry: $Path"
    }
    return $attributes
}

function Assert-SyncTree {
    param([string]$Path)
    if ((Get-SyncAttributes $Path) -band [IO.FileAttributes]::Directory) {
        foreach ($child in [IO.Directory]::EnumerateFileSystemEntries($Path)) {
            Assert-SyncTree $child
        }
    }
}

function Get-IdentityField {
    param($Document, [string]$Name)
    if ($Document -is [Management.Automation.PSCustomObject]) {
        $field = $Document.PSObject.Properties[$Name]
        # Do not let the pipeline unwrap a one-element array as a string.
        if ($null -ne $field -and $field.Name -ceq $Name) { return ,$field.Value }
    }
}

function Read-SyncIdentity {
    param($Plan, [string]$RelativePath)
    $path = Join-Path $Plan.Root $RelativePath
    Assert-SyncParents $Plan.Root $path
    $attrs = Get-SyncAttributes $path
    if ($attrs -band [IO.FileAttributes]::Directory) { throw "Invalid manifest, expected a regular file: $path" }
    Watch-SyncPath $Plan $path
    if ($null -eq $attrs) { return }
    $document = Read-InstallConfig $path
    Assert-SyncStamp $path $Plan.Expected[$path]
    return $document
}

function Get-AntigravityIdentity {
    param($Plan, [object[]]$Entries)
    $root = $Plan.Root
    foreach ($marker in @('.agents\plugins\marketplace.json', '.codex-plugin\plugin.json')) {
        $path = Join-Path $root $marker
        Assert-SyncParents $root $path
        if ($null -ne (Get-SyncAttributes $path)) {
            throw "Conflicting Codex metadata in Antigravity installation directory: $path"
        }
    }
    $manifest = Read-SyncIdentity $Plan 'plugin.json'
    if ($null -ne $manifest) {
        $name = Get-IdentityField $manifest name
        if ($name -isnot [string] -or $name -cne 'agyrs') {
            throw "Invalid plugin identity in $root\plugin.json (expected agyrs)."
        }
        return 'Antigravity'
    }

    # No manifest means only the exact old layout is eligible. Do not probe
    # unknown executables or infer ownership from a backup filename alone.
    $bin = Join-Path $root 'bin'
    if ([IO.Directory]::Exists($bin)) {
        $images = @(Get-ChildItem -LiteralPath $bin -Force)
        if ($Entries.Count -eq 1 -and $images.Count -gt 0 -and
            -not ($images | Where-Object { $_.PSIsContainer -or $_.Name -notin 'agyrs.exe','agyrs-shell.exe' })) {
            return 'Legacy'
        }
        if ($Entries.Count -eq 2 -and $Entries.Name -contains 'mcp_config.json' -and $images.Count -gt 0 -and
            -not ($images | Where-Object { $_.PSIsContainer -or $_.Name -notmatch '^agyrs\.exe\.old\.(?:\d+(?:-\d+)?|[a-f0-9]{32})$' })) {
            $config = Read-SyncIdentity $Plan 'mcp_config.json'
            $servers = Get-IdentityField $config mcpServers
            $command = Get-IdentityField (Get-IdentityField $servers agyrs) command
            if ($command -is [string] -and [IO.Path]::GetFileName($command) -eq 'agyrs.exe') {
                return 'Interrupted'
            }
        }
    }
    throw "Unknown non-empty Antigravity installation directory: $root. Expected plugin.json for agyrs or a recognized legacy installation."
}

function Get-SyncDestinationKind {
    param($Plan)
    $Plan.Boundary.Check()
    if (-not $Plan.Boundary.Exists) { return 'New' }
    $entries = @(Get-ChildItem -LiteralPath $Plan.Root -Force)
    if (-not $entries.Count) { return 'New' }
    # A failed first install can leave only an executing rollback image at
    # the root. Check its PE metadata without launching the image.
    if (-not ($entries | Where-Object { $_.PSIsContainer -or $_.Name -notmatch '^\.agyrs\.exe\.old\.undo-[0-9a-f]{32}$' })) {
        foreach ($entry in $entries) {
            $null = Get-SyncAttributes $entry.FullName
            $pe = [Diagnostics.FileVersionInfo]::GetVersionInfo($entry.FullName)
            if ($pe.ProductName -cne 'agyrs' -or $pe.OriginalFilename -ine 'agyrs.exe') {
                throw "Invalid retained agyrs image at $($entry.FullName)"
            }
        }
        return 'Interrupted'
    }
    if ($Plan.Marketplace) {
        $null = Get-SyncAttributes (Join-Path $Plan.Root '.agyrs-sync.lock')
        foreach ($name in @('.agents', '.agents\plugins', 'plugins', 'plugins\agyrs', 'plugins\agyrs\.codex-plugin')) {
            $path = Join-Path $Plan.Root $name
            $attrs = Get-SyncAttributes $path
            if ($null -ne $attrs -and -not ($attrs -band [IO.FileAttributes]::Directory)) {
                throw "Invalid Codex installation directory: $path"
            }
        }
        Assert-SyncTree (Join-Path $Plan.Root 'plugins\agyrs')
        return Get-CodexIdentity $Plan $entries
    }
    foreach ($entry in $entries) {
        if ($entry.Name -in 'bin','skills','assets','rules','plugin.json','mcp_config.json','hooks.json',
                'LICENSE','.rules-sha256','.install-manifest.json','.agyrs-sync.lock') {
            Assert-SyncTree $entry.FullName
        }
    }
    return Get-AntigravityIdentity $Plan $entries
}

function Assert-SyncReady {
    param($Plan)
    if ((Get-SyncDestinationKind $Plan) -ne $Plan.Kind) {
        throw "Installation identity changed during sync: $($Plan.Root)"
    }
    foreach ($path in $Plan.Expected.Keys) {
        Assert-SyncParents $Plan.Root $path
        Assert-SyncStamp $path $Plan.Expected[$path]
    }
}

function Connect-SyncPlans {
    param($First, $Second)
    $a = $First.Boundary.Destination.TrimEnd('\') + '\'
    $b = $Second.Boundary.Destination.TrimEnd('\') + '\'
    if ($a.StartsWith($b, [StringComparison]::OrdinalIgnoreCase) -or
        $b.StartsWith($a, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Conflicting installation directories: $($First.Root) and $($Second.Root)"
    }
    $First.Peer = $Second
}
