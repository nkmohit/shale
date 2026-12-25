# Install the pinned WiX Toolset into a private directory and print the path of
# its executable.
#
# Usage:
#   $wix = & packaging/scripts/install-pinned-wix.ps1 -Destination <dir>
#
# The MSI that WiX emits is Authenticode-signed as Shale, so the package is
# checked against a pinned SHA-512 digest before any of it runs, and a WiX that
# is already installed on the machine is never used.
param(
  [Parameter(Mandatory = $true)]
  [string]$Destination
)

$ErrorActionPreference = "Stop"

$version = "5.0.2"
$sha512 = "cfe7eed5d79371a57e4d10a8e3ee87ac9e3c49d9e3fb27908e3312b53237196ecdc4510f6a49d809dc6b7f4a84be0757ae361d8cb9e464a0ac352a934cea3638"
$utilExtSha512 = "ca4887333df3f54972d4aba2a6f1d0866e1c36d6cce89800df9dc86b2aab7534cb9c71203ba51a8bdc364ffd48697760c63ad0e8f8df11a890e2460c79d378df"

New-Item -ItemType Directory -Force -Path $Destination | Out-Null
$Destination = (Resolve-Path -LiteralPath $Destination).Path
$feed = Join-Path $Destination "feed"
$toolPath = Join-Path $Destination "bin"
$utilExtDir = Join-Path $Destination "util-ext"
New-Item -ItemType Directory -Force -Path $feed | Out-Null

$package = Join-Path $feed "wix.$version.nupkg"
Invoke-WebRequest -Uri "https://api.nuget.org/v3-flatcontainer/wix/$version/wix.$version.nupkg" -OutFile $package
$actual = (Get-FileHash -LiteralPath $package -Algorithm SHA512).Hash
if ($actual -ne $sha512) {
  throw "wix.$version.nupkg SHA-512 mismatch: expected $sha512, got $actual"
}

$utilPackage = Join-Path $feed "wixtoolset.util.wixext.$version.nupkg"
Invoke-WebRequest -Uri "https://api.nuget.org/v3-flatcontainer/wixtoolset.util.wixext/$version/wixtoolset.util.wixext.$version.nupkg" -OutFile $utilPackage
$actualUtil = (Get-FileHash -LiteralPath $utilPackage -Algorithm SHA512).Hash
if ($actualUtil -ne $utilExtSha512) {
  throw "wixtoolset.util.wixext.$version.nupkg SHA-512 mismatch: expected $utilExtSha512, got $actualUtil"
}
if (Test-Path -LiteralPath $utilExtDir) {
  Remove-Item -LiteralPath $utilExtDir -Recurse -Force
}
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::ExtractToDirectory($utilPackage, $utilExtDir)

# Restrict NuGet to the directory that holds only the verified package, so
# nothing can be resolved from nuget.org or a runner-provided feed.
$nugetConfig = Join-Path $Destination "nuget.config"
@"
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="verified" value="$feed" />
  </packageSources>
</configuration>
"@ | Set-Content -LiteralPath $nugetConfig -Encoding utf8

# Out-Host keeps installer output out of this script's return value.
dotnet tool install wix --version $version --tool-path $toolPath --configfile $nugetConfig | Out-Host
if ($LASTEXITCODE -ne 0) { throw "Failed to install WiX Toolset $version (exit $LASTEXITCODE)" }

$wix = Join-Path $toolPath "wix.exe"
# `wix --version` prints the version followed by "+<commit>".
$reported = ([string](& $wix --version)).Trim()
if ($LASTEXITCODE -ne 0) { throw "wix --version failed (exit $LASTEXITCODE)" }
if (($reported -split '\+')[0] -ne $version) {
  throw "Expected WiX Toolset $version, got '$reported'"
}
Write-Host "Using pinned WiX Toolset $reported"
$wix
