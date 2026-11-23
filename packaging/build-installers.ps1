<#
.SYNOPSIS
  Builds the release and packages it three ways into target\installers:
    TTOverlay-<label>-portable.exe   the app itself (one file, no install), run from anywhere
    TTOverlay-<label>.msi            Windows Installer (WiX 3), per-user
    TTOverlay-<label>-setup.exe      setup wizard (Inno Setup 6), per-user by default
.PARAMETER Version
  The app version the installers record, N.N.N (default: Cargo.toml's).
.PARAMETER Label
  What the files are called after "TTOverlay-" (default: the version), e.g. 010-2101459.
.PARAMETER SkipBuild
  Package an existing target\release build.
#>
param(
    [string]$Version = '',
    [string]$Label = '',
    [switch]$SkipBuild
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if (-not $Version) {
        $Version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' |
            Select-Object -First 1).Matches[0].Groups[1].Value
    }
    # MSI versions are three numbers (major < 256, minor < 256, build < 65536).
    $msiVersion = ($Version -replace '[-+].*$', '')
    if ($msiVersion -notmatch '^\d+\.\d+\.\d+$') { throw "Version '$Version' is not N.N.N" }
    if (-not $Label) { $Label = $Version }
    if ($Label -notmatch '^[A-Za-z0-9._-]+$') { throw "Label '$Label' has characters a file name can't use" }
    Write-Host "Packaging TTOverlay $Version as $Label"

    if (-not $SkipBuild) {
        # cargo writes progress to stderr; Windows PowerShell 5 would treat that as an error
        # under 'Stop', so only the exit code decides.
        $ErrorActionPreference = 'Continue'
        cargo build --release --locked 2>&1 | ForEach-Object { "$_" } | Write-Host
        $code = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($code -ne 0) { throw "Release build failed ($code)" }
    }

    # The app (DuckDB is compiled into it: there is no duckdb.dll).
    $stage = Join-Path $root 'target\package\TTOverlay'
    Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $stage -Force | Out-Null
    Copy-Item 'target\release\ttoverlay.exe' $stage
    Copy-Item 'README.md' $stage
    Copy-Item 'assets\tiktok-emojis\LICENSE' (Join-Path $stage 'THIRD-PARTY-EMOJI-LICENSE.txt')

    $out = Join-Path $root 'target\installers'
    Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $out -Force | Out-Null

    # 1. Portable: the single exe, ready to run from anywhere.
    $portable = Join-Path $out "TTOverlay-$Label-portable.exe"
    Copy-Item (Join-Path $stage 'ttoverlay.exe') $portable
    Write-Host "  $portable"

    # 2. MSI (WiX 3: candle + light).
    $wixBin = $env:WIX
    if ($wixBin) { $wixBin = Join-Path $wixBin 'bin' }
    if (-not $wixBin -or -not (Test-Path (Join-Path $wixBin 'candle.exe'))) {
        $found = Get-ChildItem "${env:ProgramFiles(x86)}\WiX Toolset v3*\bin\candle.exe" -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if ($found) { $wixBin = $found.DirectoryName }
    }
    if ($wixBin -and (Test-Path (Join-Path $wixBin 'candle.exe'))) {
        $obj = Join-Path $root 'target\package\ttoverlay.wixobj'
        $ErrorActionPreference = 'Continue'
        & (Join-Path $wixBin 'candle.exe') -nologo -arch x64 "-dVersion=$msiVersion" "-dSourceDir=$stage" `
            "-dAssetsDir=$root\assets" -out $obj 'packaging\ttoverlay.wxs' 2>&1 | ForEach-Object { "$_" } | Write-Host
        $code = $LASTEXITCODE
        if ($code -ne 0) { throw "candle failed ($code)" }
        $msi = Join-Path $out "TTOverlay-$Label.msi"
        # ICE validation needs a Windows Installer service the CI image may not allow; skip it.
        # -spdb: no .wixpdb debug file next to the .msi (it would be uploaded with the release).
        & (Join-Path $wixBin 'light.exe') -nologo -sval -spdb -ext WixUIExtension -cultures:en-us -out $msi $obj 2>&1 |
            ForEach-Object { "$_" } | Write-Host
        $code = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($code -ne 0) { throw "light failed ($code)" }
        Write-Host "  $msi"
    } else {
        Write-Warning 'WiX Toolset 3 not found: skipping the .msi (install it, or set WIX).'
    }

    # 3. Setup .exe (Inno Setup 6).
    $iscc = (Get-Command iscc -ErrorAction SilentlyContinue).Source
    if (-not $iscc) {
        $iscc = @("${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
            "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
    }
    if ($iscc) {
        $ErrorActionPreference = 'Continue'
        & $iscc /Q "/DAppVersion=$msiVersion" "/DFileLabel=$Label" "/DSourceDir=$stage" "/DOutputDir=$out" `
            'packaging\ttoverlay.iss' 2>&1 | ForEach-Object { "$_" } | Write-Host
        $code = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($code -ne 0) { throw "Inno Setup failed ($code)" }
        Write-Host "  $(Join-Path $out "TTOverlay-$Label-setup.exe")"
    } else {
        Write-Warning 'Inno Setup 6 not found: skipping the setup .exe (choco install innosetup).'
    }

    Get-ChildItem $out | Select-Object Name, @{ n = 'MiB'; e = { [math]::Round($_.Length / 1MB, 1) } } |
        Format-Table -AutoSize | Out-String | Write-Host
} finally {
    Pop-Location
}
