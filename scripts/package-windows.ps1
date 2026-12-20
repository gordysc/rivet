# Builds the Windows desktop package (a zip archive) in target/package/.
#
# Run this script on Windows. It creates an unsigned zip with rivet.exe and license notices.
$ErrorActionPreference = 'Stop'

if ($env:OS -ne 'Windows_NT') {
    [Console]::Error.WriteLine("Build the Windows package on Windows.")
    exit 1
}

$root = (git rev-parse --show-toplevel).Trim()
Set-Location $root

$version = $env:RIVET_VERSION
if ([string]::IsNullOrWhiteSpace($version)) {
    $inPkg = $false
    foreach ($line in Get-Content Cargo.toml) {
        if ($line -match '^\[workspace\.package\]') { $inPkg = $true; continue }
        if ($line -match '^\[') { $inPkg = $false }
        if ($inPkg -and $line -match '^version\s*=\s*"([^"]+)"') {
            $version = $Matches[1]
            break
        }
    }
}
$version = $version.TrimStart('v')
if ([string]::IsNullOrWhiteSpace($version)) {
    [Console]::Error.WriteLine("Could not read the version from Cargo.toml.")
    exit 1
}

$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    'ARM64' { 'arm64' }
    default { 'x86_64' }
}

$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
$cargoArgs = @('build', '--release', '--locked', '-p', 'rivet')
if (-not [string]::IsNullOrWhiteSpace($env:RIVET_PACKAGE_FEATURES)) {
    $cargoArgs += @('--features', $env:RIVET_PACKAGE_FEATURES)
}
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

$bin = Join-Path $target 'release\rivet.exe'
if (-not (Test-Path $bin)) {
    [Console]::Error.WriteLine("Expected the built binary at $bin.")
    exit 1
}

$outDir = Join-Path $target 'package'
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

$zipName = "rivet-$version-windows-$arch"
$stage = Join-Path ([System.IO.Path]::GetTempPath()) ("rivet-pkg-" + [System.Guid]::NewGuid().ToString('N'))
$bundleDir = Join-Path $stage $zipName
try {
    New-Item -ItemType Directory -Force -Path $bundleDir | Out-Null
    Copy-Item $bin (Join-Path $bundleDir 'rivet.exe')
    Copy-Item 'scripts\register-rivet-scheme.ps1' (Join-Path $bundleDir 'register-rivet-scheme.ps1')
    Copy-Item 'LICENSE' (Join-Path $bundleDir 'LICENSE')
    Copy-Item 'THIRD_PARTY_NOTICES.md' (Join-Path $bundleDir 'THIRD_PARTY_NOTICES.md')
    Copy-Item 'README.md' (Join-Path $bundleDir 'README.md')

    $zipOut = Join-Path (Resolve-Path $outDir) "$zipName.zip"
    if (Test-Path $zipOut) { Remove-Item -Force $zipOut }
    Compress-Archive -Path $bundleDir -DestinationPath $zipOut -CompressionLevel Optimal
    Write-Output $zipOut
} finally {
    if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
}
