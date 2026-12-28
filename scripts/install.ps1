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
$bin = [IO.Directory]::CreateDirectory($bin).FullName
$stage = [IO.Directory]::CreateDirectory((Join-Path $bin ([IO.Path]::GetRandomFileName()))).FullName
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
        throw "Expected one kikidive.exe in $asset."
    }
    $exeSource = $files[0]
    $dllSources = @(Get-ChildItem -LiteralPath $exeSource.DirectoryName -File -Filter '*.dll')
    foreach ($dll in $dllSources) {
        $dllDest = Join-Path $bin $dll.Name
        if ([IO.File]::Exists($dllDest)) {
            [IO.File]::Replace($dll.FullName, $dllDest, (Join-Path $stage ("previous-" + $dll.Name)))
        } else {
            [IO.File]::Move($dll.FullName, $dllDest)
        }
    }
    $destination = Join-Path $bin 'kikidive.exe'
    if ([IO.File]::Exists($destination)) {
        [IO.File]::Replace($exeSource.FullName, $destination, (Join-Path $stage 'previous.exe'))
    } else {
        [IO.File]::Move($exeSource.FullName, $destination)
    }
    Write-Output "Installed $destination (with $($dllSources.Count) runtime DLLs)"
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($userPath -split ';') -notcontains $bin) {
    Write-Warning 'The install directory is not on your user PATH. For this session, run:'
    Write-Output ('$env:Path = ''' + $bin.Replace("'", "''") + ';'' + $env:Path')
}
Write-Output 'Default config path: ~/.kikidive/config.toml'
Write-Output 'Next step: kikidive doctor'
