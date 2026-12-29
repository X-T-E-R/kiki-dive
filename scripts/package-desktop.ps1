# Builds the Windows desktop app and lays it out ready to run:
#
#   dist\kiki-dive-<version>-windows-x64\
#     kiki-dive.exe            and the speech libraries it loads at start
#     kikidive.exe             console launcher for kiki-dive.exe --cli
#     bin\voice-transcribe.exe and the libraries of the transcription worker
#   dist\kiki-dive-<version>-windows-x64.zip
#
# Needs Visual Studio's C++ tools, CMake and libclang. CARGO_TARGET_DIR and
# CARGO_PROFILE_RELEASE_* are honored.
param(
    [string]$Out = '',
    # Ships an existing build instead of building one.
    [switch]$NoBuild,
    [string]$Profile = 'release'
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Out) { $Out = Join-Path $repo 'dist' }
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
$workerDir = Join-Path $repo 'workers\voice-transcribe'
$workerTarget = Join-Path $target 'voice-transcribe'
$profileDir = if ($Profile -eq 'dev') { 'debug' } else { $Profile }

function Invoke-Cargo([string[]]$Arguments) {
    # PowerShell 5.1 takes a native program's stderr for errors.
    $ErrorActionPreference = 'Continue'
    & cargo @Arguments
    if ($LASTEXITCODE -ne 0) { throw "cargo $($Arguments -join ' ') failed ($LASTEXITCODE)" }
}

if (-not $NoBuild) {
    Push-Location $repo
    try {
        Invoke-Cargo @('build', '--locked', '--profile', $Profile, '-p', 'kiki-dive', '-p', 'kikidive-shim')
        $previous = $env:CARGO_TARGET_DIR
        $env:CARGO_TARGET_DIR = $workerTarget
        # Its C++ sources are UTF-8; on a Chinese or Japanese Windows cl reads them as
        # the system's code page and stops at the first character that is not.
        $flags = $env:CL
        $env:CL = "/utf-8 $flags".Trim()
        try {
            Invoke-Cargo @('build', '--locked', '--profile', $Profile, '--manifest-path', (Join-Path $workerDir 'Cargo.toml'))
        } finally {
            $env:CARGO_TARGET_DIR = $previous
            $env:CL = $flags
        }
    } finally { Pop-Location }
}

$version = (Select-String -Path (Join-Path $repo 'apps\kiki-dive\Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$name = "kiki-dive-$version-windows-x64"
$stage = Join-Path $Out $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'bin') | Out-Null

$built = Join-Path $target $profileDir
Copy-Item (Join-Path $built 'kiki-dive.exe') $stage
Copy-Item (Join-Path $built 'kikidive-shim.exe') (Join-Path $stage 'kikidive.exe')
# Loaded at process start: without any of them the app does not open.
foreach ($library in 'onnxruntime.dll', 'onnxruntime_providers_shared.dll', 'sherpa-onnx-c-api.dll',
    'sherpa-onnx-cxx-api.dll', 'piper_phonemize_core.dll', 'piper_phonemize_cxx_api.dll') {
    Copy-Item (Join-Path $built $library) $stage
}
$worker = Join-Path $workerTarget $profileDir
Copy-Item (Join-Path $worker 'voice-transcribe.exe') (Join-Path $stage 'bin')
# Its build leaves its libraries beside it; those in the source folder are only there
# after the build that made them.
Copy-Item (Join-Path $worker 'transcribe.dll'), (Join-Path $worker 'ggml*.dll') (Join-Path $stage 'bin')
if (-not (Test-Path (Join-Path $stage 'bin\ggml-cpu-*.dll'))) { throw "The transcription libraries are not in $worker." }

# The C++ runtime beside each executable, for computers without it.
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products * -property installationPath
$crt = Get-ChildItem (Join-Path $vs 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT') -Directory | Sort-Object FullName | Select-Object -Last 1
$openmp = Get-ChildItem (Join-Path $vs 'VC\Redist\MSVC\*\x64\Microsoft.VC*.OpenMP') -Directory | Sort-Object FullName | Select-Object -Last 1
if (-not $crt) { throw 'The C++ redistributable files were not found in Visual Studio.' }
foreach ($place in $stage, (Join-Path $stage 'bin')) {
    Copy-Item (Join-Path $crt.FullName 'msvcp140*.dll') $place
    Copy-Item (Join-Path $crt.FullName 'vcruntime140*.dll') $place
}
if ($openmp) { Copy-Item (Join-Path $openmp.FullName '*.dll') (Join-Path $stage 'bin') }

foreach ($notice in 'LICENSE-MIT', 'LICENSE-APACHE', 'NOTICE', 'THIRD_PARTY_LICENSES') {
    Copy-Item -Recurse (Join-Path $repo $notice) $stage
}
# R7-01: Bundle verified scrcpy-server v4.0 JAR at <exe_dir>\assets\scrcpy-server-v4.0.jar
# so clean desktop installs resolve native Android streaming directly.
$scrcpyJar = Join-Path $repo 'crates\cua-devices-android\assets\scrcpy-server-v4.0.jar'
if (-not (Test-Path -LiteralPath $scrcpyJar)) {
    throw "Missing required Android scrcpy asset: $scrcpyJar"
}
$assetsStage = Join-Path $stage 'assets'
New-Item -ItemType Directory -Force -Path $assetsStage | Out-Null
Copy-Item -LiteralPath $scrcpyJar -Destination (Join-Path $assetsStage 'scrcpy-server-v4.0.jar') -Force
$scrcpyLicense = Join-Path $repo 'crates\cua-devices-android\assets\scrcpy-server-LICENSE'
if (Test-Path -LiteralPath $scrcpyLicense) {
    Copy-Item -LiteralPath $scrcpyLicense -Destination (Join-Path $assetsStage 'scrcpy-server-LICENSE') -Force
}
$zip = "$stage.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $stage -DestinationPath $zip
Get-ChildItem $stage -Recurse -File | ForEach-Object { '{0,12:N0}  {1}' -f $_.Length, $_.FullName.Substring($stage.Length + 1) }
"$zip  sha256 $((Get-FileHash $zip -Algorithm SHA256).Hash.ToLower())"
