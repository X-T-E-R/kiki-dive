$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$version = if ($env:KIKIDIVE_VERSION) { $env:KIKIDIVE_VERSION } else { 'latest' }
$repo = 'https://github.com/X-T-E-R/kiki-dive'
$base = if ($env:KIKIDIVE_BASE_URL) {
    $env:KIKIDIVE_BASE_URL.TrimEnd('/')
} elseif ($version -eq 'latest') {
    "$repo/releases/latest/download"
} else {
    "$repo/releases/download/$version"
}
$bin = if ($env:KIKIDIVE_INSTALL_DIR) {
    $env:KIKIDIVE_INSTALL_DIR
} else {
    Join-Path $env:USERPROFILE '.kikidive\bin'
}
$asset = 'kikidive-x86_64-pc-windows-msvc.zip'

# R7-01: Install every release into an immutable versioned private directory first
# (`<releasesRoot>\<releaseId>` containing kikidive.exe, runtime DLLs, and
# `assets\scrcpy-server-v4.0.jar`), verify completeness, and switch the command
# entrypoint atomically without copying DLLs into a shared bin directory or
# leaving a half-mixed version on failure.
function Test-IsReparsePoint([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return $false }
    $item = Get-Item -LiteralPath $Path -Force
    return [bool]($item.Attributes -band [IO.FileAttributes]::ReparsePoint)
}

function Get-ReparseTarget([string]$Path) {
    if (-not (Test-IsReparsePoint $Path)) { return $null }
    $item = Get-Item -LiteralPath $Path -Force
    $t = $item.Target
    if ($t -is [Array]) { return $t[0] }
    return $t
}

if (-not ('KikiDiveJunctionNative' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

public static class KikiDiveJunctionNative {
    private const uint GENERIC_WRITE = 0x40000000;
    private const uint FILE_SHARE_READ = 0x00000001;
    private const uint FILE_SHARE_WRITE = 0x00000002;
    private const uint FILE_SHARE_DELETE = 0x00000004;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000;
    private const uint FSCTL_SET_REPARSE_POINT = 0x000900A4;
    private const uint IO_REPARSE_TAG_MOUNT_POINT = 0xA0000003;

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateFileW(
        string lpFileName,
        uint dwDesiredAccess,
        uint dwShareMode,
        IntPtr lpSecurityAttributes,
        uint dwCreationDisposition,
        uint dwFlagsAndAttributes,
        IntPtr hTemplateFile
    );

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool DeviceIoControl(
        IntPtr hDevice,
        uint dwIoControlCode,
        byte[] lpInBuffer,
        int nInBufferSize,
        IntPtr lpOutBuffer,
        int nOutBufferSize,
        out uint lpBytesReturned,
        IntPtr lpOverlapped
    );

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool MoveFileExW(string source, string destination, uint flags);

    public static void PublishEntry(string source, string destination) {
        const uint MOVEFILE_REPLACE_EXISTING = 1;
        if (!MoveFileExW(source, destination, MOVEFILE_REPLACE_EXISTING)) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    public static void RetargetInPlace(string linkPath, string targetPath) {
        string fullTarget = Path.GetFullPath(targetPath);
        string subName = @"\??\" + fullTarget;
        byte[] subBytes = Encoding.Unicode.GetBytes(subName);
        byte[] printBytes = Encoding.Unicode.GetBytes(fullTarget);
        int pathBufLen = subBytes.Length + 2 + printBytes.Length + 2;
        int reparseDataLen = 8 + pathBufLen;
        byte[] buf = new byte[8 + reparseDataLen];

        BitConverter.GetBytes(IO_REPARSE_TAG_MOUNT_POINT).CopyTo(buf, 0);
        BitConverter.GetBytes((ushort)reparseDataLen).CopyTo(buf, 4);
        BitConverter.GetBytes((ushort)0).CopyTo(buf, 6);
        BitConverter.GetBytes((ushort)0).CopyTo(buf, 8);
        BitConverter.GetBytes((ushort)subBytes.Length).CopyTo(buf, 10);
        BitConverter.GetBytes((ushort)(subBytes.Length + 2)).CopyTo(buf, 12);
        BitConverter.GetBytes((ushort)printBytes.Length).CopyTo(buf, 14);
        subBytes.CopyTo(buf, 16);
        printBytes.CopyTo(buf, 16 + subBytes.Length + 2);

        IntPtr handle = CreateFileW(
            linkPath,
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            IntPtr.Zero,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            IntPtr.Zero
        );
        if (handle == new IntPtr(-1)) {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Failed to open junction for in-place retarget: " + linkPath);
        }
        try {
            uint returned;
            if (!DeviceIoControl(handle, FSCTL_SET_REPARSE_POINT, buf, buf.Length, IntPtr.Zero, 0, out returned, IntPtr.Zero)) {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "FSCTL_SET_REPARSE_POINT failed for junction: " + linkPath);
            }
        } finally {
            CloseHandle(handle);
        }
    }
}
'@
}

function Set-DirectoryJunction([string]$LinkPath, [string]$TargetPath) {
    $parent = Split-Path -Parent $LinkPath
    if ($parent) { [IO.Directory]::CreateDirectory($parent) | Out-Null }
    $fullTarget = [IO.Path]::GetFullPath($TargetPath)
    if (Test-Path -LiteralPath $LinkPath) {
        if (-not (Test-IsReparsePoint $LinkPath)) {
            throw "Refusing to replace non-junction directory $LinkPath"
        }
        # Single-step kernel reparse-point update: `$LinkPath` never disappears during upgrade.
        [KikiDiveJunctionNative]::RetargetInPlace($LinkPath, $fullTarget)
        return
    }
    $tempLink = Join-Path $parent ('.kikidive-link-' + [IO.Path]::GetRandomFileName())
    New-Item -ItemType Junction -Path $tempLink -Target $fullTarget | Out-Null
    try {
        [IO.Directory]::Move($tempLink, $LinkPath)
    } catch {
        if (Test-Path -LiteralPath $tempLink) {
            try { [IO.Directory]::Delete($tempLink, $false) } catch {}
        }
        throw
    }
}

function Build-SharedBinLauncherExe([string]$OutputPath, [string]$StageDir) {
    $launcherSource = @'
using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;

internal static class KikiDiveLauncher {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr GetCommandLineW();

    private static string ExtractRawArguments() {
        string raw = Marshal.PtrToStringUni(GetCommandLineW()) ?? string.Empty;
        int i = 0;
        int n = raw.Length;
        while (i < n && char.IsWhiteSpace(raw[i])) i++;
        if (i < n && raw[i] == '"') {
            i++;
            while (i < n && raw[i] != '"') i++;
            if (i < n && raw[i] == '"') i++;
        } else {
            while (i < n && !char.IsWhiteSpace(raw[i])) i++;
        }
        while (i < n && char.IsWhiteSpace(raw[i])) i++;
        return i < n ? raw.Substring(i) : string.Empty;
    }

    private static int Main(string[] args) {
        string selfDir = AppDomain.CurrentDomain.BaseDirectory;
        string targetExe = Path.Combine(selfDir, ".kikidive-releases", "current", "kikidive.exe");
        if (!File.Exists(targetExe)) {
            Console.Error.WriteLine("kikidive launcher error: target binary not found at " + targetExe);
            return 127;
        }
        var psi = new ProcessStartInfo {
            FileName = targetExe,
            Arguments = ExtractRawArguments(),
            UseShellExecute = false,
            WorkingDirectory = Environment.CurrentDirectory
        };
        using (var proc = Process.Start(psi)) {
            if (proc == null) {
                Console.Error.WriteLine("kikidive launcher error: failed to start " + targetExe);
                return 1;
            }
            proc.WaitForExit();
            return proc.ExitCode;
        }
    }
}
'@
    $csc64 = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
    $csc32 = Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\csc.exe'
    $csc = if (Test-Path -LiteralPath $csc64) { $csc64 } elseif (Test-Path -LiteralPath $csc32) { $csc32 } else { $null }
    if ($csc) {
        $srcFile = Join-Path $StageDir 'kikidive_launcher.cs'
        [IO.File]::WriteAllText($srcFile, $launcherSource, [Text.Encoding]::UTF8)
        $compileOut = & $csc /nologo /optimize+ /target:exe ("/out:$OutputPath") $srcFile 2>&1
        if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $OutputPath)) {
            throw "Failed to build kikidive.exe launcher via csc.exe: $($compileOut -join ' ')"
        }
        return
    }
    Add-Type -TypeDefinition $launcherSource -OutputAssembly $OutputPath -OutputType ConsoleApplication
    if (-not (Test-Path -LiteralPath $OutputPath)) {
        throw "Failed to build kikidive.exe launcher at $OutputPath"
    }
}

$binParent = Split-Path -Parent $bin
if ($binParent) { [IO.Directory]::CreateDirectory($binParent) | Out-Null }
$binExists = Test-Path -LiteralPath $bin
# An existing directory, including a legacy install, belongs to the user. Only
# retarget a bin junction whose target is one of our sibling release directories.
$binTarget = Get-ReparseTarget $bin
$useBinJunction = (-not $binExists) -or ($binTarget -and
    ([IO.Path]::GetDirectoryName($binTarget) -eq [IO.Path]::GetFullPath((Join-Path $binParent 'releases'))))
if ($useBinJunction) {
    $releasesRoot = [IO.Directory]::CreateDirectory((Join-Path $binParent 'releases')).FullName
} else {
    $bin = (Get-Item -LiteralPath $bin -Force).FullName
    $releasesRoot = [IO.Directory]::CreateDirectory((Join-Path $bin '.kikidive-releases')).FullName
}

$stage = [IO.Directory]::CreateDirectory((Join-Path $releasesRoot ('.stage-' + [IO.Path]::GetRandomFileName()))).FullName
$releaseDir = $null
$activated = $false
try {
    $archive = Join-Path $stage $asset
    $manifest = Join-Path $stage 'SHA256SUMS'
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $archive
    Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $manifest
    $pattern = '^([0-9a-fA-F]{64})\s+\*?(?:\./)?' + [regex]::Escape($asset) + '$'
    $expected = @(foreach ($line in Get-Content -LiteralPath $manifest) {
        if ($line -cmatch $pattern) { $Matches[1] }
    })
    if ($expected.Count -ne 1) { throw "Missing or invalid SHA256SUMS entry for $asset." }
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash
    if ($hash -ne $expected[0]) { throw "SHA256 mismatch for $asset." }
    Write-Output "SHA256 verified: $asset"

    $unpacked = Join-Path $stage 'unpacked'
    Expand-Archive -LiteralPath $archive -DestinationPath $unpacked
    $files = @(Get-ChildItem -LiteralPath $unpacked -Recurse -File -Filter 'kikidive.exe')
    if ($files.Count -ne 1 -or $files[0].Length -eq 0) {
        throw "Expected one non-empty kikidive.exe in $asset."
    }
    $exeSource = $files[0]
    $payloadSrcDir = $exeSource.DirectoryName

    # Assemble the complete immutable versioned directory before touching any live entrypoint.
    $safeVersion = ($version -replace '[^A-Za-z0-9._-]', '_')
    $releaseId = "$safeVersion-$((Get-Date).ToUniversalTime().ToString('yyyyMMddHHmmss'))-$([IO.Path]::GetRandomFileName().Split('.')[0])"
    $stagedRelease = Join-Path $stage 'release'
    [IO.Directory]::CreateDirectory($stagedRelease) | Out-Null

    Copy-Item -LiteralPath $exeSource.FullName -Destination (Join-Path $stagedRelease 'kikidive.exe') -Force
    $dllSources = @(Get-ChildItem -LiteralPath $payloadSrcDir -File -Filter '*.dll')
    foreach ($dll in $dllSources) {
        Copy-Item -LiteralPath $dll.FullName -Destination (Join-Path $stagedRelease $dll.Name) -Force
    }
    $assetsSrcDir = Join-Path $payloadSrcDir 'assets'
    $bundledAssets = 0
    if (Test-Path -LiteralPath $assetsSrcDir) {
        Copy-Item -LiteralPath $assetsSrcDir -Destination (Join-Path $stagedRelease 'assets') -Recurse -Force
        $bundledAssets = @(Get-ChildItem -LiteralPath (Join-Path $stagedRelease 'assets') -Recurse -File).Count
    }
    foreach ($notice in 'LICENSE-MIT', 'LICENSE-APACHE', 'NOTICE', 'THIRD_PARTY_LICENSES') {
        $noticePath = Join-Path $payloadSrcDir $notice
        if (Test-Path -LiteralPath $noticePath) {
            Copy-Item -LiteralPath $noticePath -Destination (Join-Path $stagedRelease $notice) -Recurse -Force
        }
    }

    # Verify the staged release binary exists and is non-empty before moving into releasesRoot.
    $stagedExe = Join-Path $stagedRelease 'kikidive.exe'
    if (-not (Test-Path -LiteralPath $stagedExe) -or (Get-Item -LiteralPath $stagedExe).Length -eq 0) {
        throw 'Staged kikidive.exe verification failed.'
    }

    $releaseDir = Join-Path $releasesRoot $releaseId
    [IO.Directory]::Move($stagedRelease, $releaseDir)

    if ($useBinJunction) {
        Set-DirectoryJunction -LinkPath $bin -TargetPath $releaseDir
        $activated = $true
        $installedEntry = Join-Path $bin 'kikidive.exe'
    } else {
        # Shared `$bin` directory: NEVER place DLLs into `$bin`. Point `.kikidive-releases\current`
        # to `$releaseDir` (in-place when already a junction) and atomically place a tiny native
        # `kikidive.exe` launcher so both `Get-Command kikidive` and plugin `probeDiveCliBinary`
        # resolve the new version while keeping foreign tools untouched.
        $currentLink = Join-Path $releasesRoot 'current'
        $prevCurrent = Get-ReparseTarget $currentLink
        $exeDest = Join-Path $bin 'kikidive.exe'
        $shimTmp = Join-Path $stage 'kikidive.exe'
        Build-SharedBinLauncherExe -OutputPath $shimTmp -StageDir $stage

        Set-DirectoryJunction -LinkPath $currentLink -TargetPath $releaseDir
        try {
            [KikiDiveJunctionNative]::PublishEntry($shimTmp, $exeDest)
            $activated = $true
            $installedEntry = $exeDest
        } catch {
            if ($prevCurrent) {
                try { Set-DirectoryJunction -LinkPath $currentLink -TargetPath $prevCurrent } catch {}
            } elseif (Test-IsReparsePoint $currentLink) {
                try { [IO.Directory]::Delete($currentLink, $false) } catch {}
            }
            throw
        }
    }

    Write-Output "Installed $installedEntry -> $releaseDir (with $($dllSources.Count) runtime DLLs, $bundledAssets bundled assets)"
} finally {
    if (-not $activated -and $releaseDir -and (Test-Path -LiteralPath $releaseDir)) {
        try { Remove-Item -LiteralPath $releaseDir -Recurse -Force } catch {}
    }
    if (Test-Path -LiteralPath $stage) {
        try { Remove-Item -LiteralPath $stage -Recurse -Force } catch {}
    }
}

$binDisplay = (Get-Item -LiteralPath $bin -Force).FullName
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($userPath -split ';') -notcontains $binDisplay) {
    Write-Warning 'The install directory is not on your user PATH. For this session, run:'
    Write-Output ('$env:Path = ''' + $binDisplay.Replace("'", "''") + ';'' + $env:Path')
}
Write-Output 'Default config path: ~/.kikidive/config.toml'
Write-Output 'Next step: kikidive doctor --no-hud'
