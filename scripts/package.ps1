<#
.SYNOPSIS
  Builds the release executables and packs them into dist\partition-manager-<version>-windows-x64.zip
  together with README, LICENSE and CHANGELOG, plus a SHA256SUMS.txt.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\package.ps1
#>
param([switch]$SkipBuild, [switch]$SkipTests)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $version = (Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
    if (-not $SkipTests) {
        cargo test --workspace --release -q
        if ($LASTEXITCODE -ne 0) { throw "tests failed" }
    }
    if (-not $SkipBuild) {
        cargo build --release --locked -q -p partition-manager -p partition-manager-gui
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    }

    $name = "partition-manager-$version-windows-x64"
    $dist = [IO.Path]::Combine($root, "dist")
    $stage = [IO.Path]::Combine($dist, $name)
    if ([IO.Directory]::Exists($stage)) { [IO.Directory]::Delete($stage, $true) }
    [IO.Directory]::CreateDirectory($stage) | Out-Null

    foreach ($f in "target\release\partition-manager.exe", "target\release\partition-manager-gui.exe", "README.md", "LICENSE", "CHANGELOG.md") {
        $src = [IO.Path]::Combine($root, $f)
        [IO.File]::Copy($src, [IO.Path]::Combine($stage, [IO.Path]::GetFileName($f)), $true)
    }

    $zip = [IO.Path]::Combine($dist, "$name.zip")
    if ([IO.File]::Exists($zip)) { [IO.File]::Delete($zip) }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory($stage, $zip, [IO.Compression.CompressionLevel]::Optimal, $true)

    $sums = foreach ($f in @($zip) + (Get-ChildItem $stage -Filter *.exe | ForEach-Object FullName)) {
        "{0}  {1}" -f (Get-FileHash $f -Algorithm SHA256).Hash.ToLower(), [IO.Path]::GetFileName($f)
    }
    [IO.File]::WriteAllLines([IO.Path]::Combine($dist, "SHA256SUMS.txt"), [string[]]$sums)

    Write-Host "packaged $zip"
    $sums | ForEach-Object { Write-Host "  $_" }
} finally {
    Pop-Location
}
