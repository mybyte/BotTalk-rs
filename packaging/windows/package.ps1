<#
.SYNOPSIS
Package the Windows x64 release binary with its model, runtimes and notices.
.DESCRIPTION
Run from rust/ after cargo build --locked --release --bin bottalk.
The output directory receives the standalone executable and windows-packaging.zip
with the launcher source, checksums and notices. Existing outputs are preserved.
.PARAMETER NoticeArchive
Path to the original v1.0.0 windows-packaging.zip. By default the script looks
under dist/release-1.0.0/ and falls back to the public GitHub release.
.PARAMETER ModelDir
Directory with the three verified Voyage files from bottalk fetch-model.
.PARAMETER VcCrtDir
Path to the x64 Microsoft.VC143.CRT directory in the Visual Studio redist.
.PARAMETER DirectML
Path to the signed DirectML.dll from the ONNX Runtime Windows x64 package.
.PARAMETER Output
New standalone EXE path. Defaults to dist/release-<version>/bottalk.exe.
.EXAMPLE
& ..\packaging\windows\package.ps1
#>
[CmdletBinding()]
param(
    [string]$NoticeArchive = '..\dist\release-1.0.0\windows-packaging.zip',
    [string]$ModelDir = "$HOME\.cache\bottalk\voyage-4-nano",
    [string]$VcCrtDir = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\2022\BuildTools\VC\Redist\MSVC\14.44.35112\x64\Microsoft.VC143.CRT",
    [string]$DirectML = "$env:LOCALAPPDATA\ort.pyke.io\dfbin\x86_64-pc-windows-msvc\f7c654b3729cb9e5ad2a36a0c38e5b48e63bf4eed22968931aed33a0ad0b527d\DirectML.dll",
    [string]$Output
)
$ErrorActionPreference = 'Stop'
if (!(Test-Path -LiteralPath 'src\embedding.rs')) { throw 'Run this script from BotTalk rust/' }
$target = (Resolve-Path -LiteralPath 'target').Path
$core = Join-Path $target 'release\bottalk.exe'
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$version = (Select-String -LiteralPath $manifest -Pattern '^version = "([^"]+)"$').Matches.Groups[1].Value
if (!$version -or (& $core --version) -ne "bottalk $version") {
    throw 'Build the matching BotTalk release before packaging'
}
if (!$Output) { $Output = "..\dist\release-$version\bottalk.exe" }
$Output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
if ($Output.StartsWith("$target\", [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Choose an output path outside the Cargo target directory'
}
$dist = Split-Path -Parent $Output
$zip = Join-Path $dist 'windows-packaging.zip'
if ((Test-Path -LiteralPath $Output) -or (Test-Path -LiteralPath $zip)) {
    throw "Choose a new output directory. A release file already exists in $dist"
}

# Keep only the notices from the previous release. Verify that the exact DLLs
# and model files still match that release before reusing its license texts.
$stage = Join-Path $target 'windows-packaging'
$null = [IO.Directory]::CreateDirectory($stage)
if (!$PSBoundParameters.ContainsKey('NoticeArchive') -and !(Test-Path -LiteralPath $NoticeArchive)) {
    $NoticeArchive = Join-Path $stage 'v1.0.0.zip'
    $url = 'https://github.com/mybyte/BotTalk-rs/releases/download/v1.0.0/windows-packaging.zip'
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $NoticeArchive
}
$expected = 'ece4a306c1ed4d8b7eb44c4430162c79efd9c7fc88cfbaa0bba22cdd475c9c73'
if ((Get-FileHash -LiteralPath $NoticeArchive -Algorithm SHA256).Hash -ne $expected) {
    throw 'Unexpected v1.0.0 notice archive hash'
}
$inputDir = Join-Path $stage ([guid]::NewGuid().ToString('N'))
Expand-Archive -LiteralPath $NoticeArchive -DestinationPath $inputDir
$notices = Join-Path $inputDir 'notices'
$index = Join-Path $notices 'NOTICES.txt'
$utf8 = [Text.UTF8Encoding]::new($false)
[IO.File]::WriteAllText($index, [IO.File]::ReadAllText($index).Replace('BotTalk 1.0.0', "BotTalk $version"), $utf8)

$items = [ordered]@{'bottalk.exe' = $core; 'DirectML.dll' = $DirectML}
foreach ($dll in @('msvcp140.dll','msvcp140_1.dll','vcruntime140.dll','vcruntime140_1.dll')) {
    $items[$dll] = Join-Path $VcCrtDir $dll
}
$pinned = @{}
foreach ($line in Get-Content -LiteralPath "$inputDir\windows-content.txt") {
    $size, $hash, $name = $line -split ' ', 3
    $pinned[$name] = $hash
    if ($name.StartsWith('notices/')) { $items[$name] = Join-Path $inputDir $name }
    if ($name.StartsWith('model/')) { $items[$name] = Join-Path $ModelDir (Split-Path -Leaf $name) }
}
$modelPins = Get-Content -Raw -LiteralPath 'src\embedding.rs'
$lines = foreach ($entry in $items.GetEnumerator()) {
    $file = Get-Item -LiteralPath $entry.Value
    $sha = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($entry.Key -notin 'bottalk.exe','notices/NOTICES.txt' -and $sha -ne $pinned[$entry.Key]) {
        throw "Unexpected file for the bundled notices. Check $($entry.Key)"
    }
    if ($entry.Key.StartsWith('model/') -and !$modelPins.Contains($sha)) {
        throw "Model differs from the application pin for $($entry.Key)"
    }
    if ($entry.Key.EndsWith('.dll')) {
        $signature = Get-AuthenticodeSignature -LiteralPath $file.FullName
        if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
            throw "Check the Microsoft signature on $($entry.Key)"
        }
    }
    "$($file.Length) $sha $($entry.Key)"
}
$content = Join-Path $stage 'windows-content.txt'
[IO.File]::WriteAllLines($content, [string[]]$lines, $utf8)

# Only the launcher links the static CRT. Reset the caller's build environment.
$buildEnv = @{
    CARGO_TARGET_DIR = $target
    CARGO_INCREMENTAL = '0'
    CARGO_PROFILE_DEV_DEBUG = '0'
    CARGO_PROFILE_TEST_DEBUG = '0'
    RUSTFLAGS = '-C target-feature=+crt-static'
    BOTTALK_BUNDLE_MANIFEST = $content
}
$original = @{}
try {
    foreach ($key in $buildEnv.Keys) {
        $original[$key] = [Environment]::GetEnvironmentVariable($key)
        [Environment]::SetEnvironmentVariable($key, $buildEnv[$key])
    }
    cargo build --manifest-path $manifest --locked --target x86_64-pc-windows-msvc --release
    if ($LASTEXITCODE -ne 0) { throw 'Launcher compilation failed' }
} finally {
    foreach ($key in $original.Keys) { [Environment]::SetEnvironmentVariable($key, $original[$key]) }
}

$launcher = Join-Path $target 'x86_64-pc-windows-msvc\release\bottalk-windows-launcher.exe'
$null = [IO.Directory]::CreateDirectory($dist)
$dest = [IO.File]::Open($Output, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
try {
    foreach ($path in (@($launcher) + @($items.Values))) {
        $stream = [IO.File]::OpenRead((Resolve-Path -LiteralPath $path).Path)
        try { $stream.CopyTo($dest) } finally { $stream.Dispose() }
    }
} finally { $dest.Dispose() }
$sources = @($manifest, "$PSScriptRoot\Cargo.lock", "$PSScriptRoot\src", "$PSScriptRoot\README.md",
             $PSCommandPath, $notices, $content)
Compress-Archive -LiteralPath $sources -DestinationPath $zip
Get-FileHash -LiteralPath $Output,$zip -Algorithm SHA256
