<#
.SYNOPSIS
  Builds the release and packages it three ways into target\installers:
    TTOverlay-<version>-portable.zip   ttoverlay.exe + duckdb.dll, unzip and run
    TTOverlay-<version>.msi            Windows Installer (WiX 3), per-user
    TTOverlay-<version>-setup.exe      setup wizard (Inno Setup 6), per-user by default
.PARAMETER Version
  Version for file names and installers (default: Cargo.toml's). MSI needs N.N.N.
.PARAMETER SkipBuild
  Package an existing target\release build.
#>
param(
    [string]$Version = '',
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
    Write-Host "Packaging TTOverlay $Version"

    if (-not $SkipBuild) {
        # cargo writes progress to stderr; Windows PowerShell 5 would treat that as an error
        # under 'Stop', so only the exit code decides.
        $ErrorActionPreference = 'Continue'
        cargo build --release --locked 2>&1 | ForEach-Object { "$_" } | Write-Host
        $code = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($code -ne 0) { throw "Release build failed ($code)" }
    }

    # The app and the DuckDB runtime it was built against.
    $stage = Join-Path $root 'target\package\TTOverlay'
    Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $stage -Force | Out-Null
    Copy-Item 'target\release\ttoverlay.exe' $stage
    $dll = Get-ChildItem 'target\release\build\libduckdb-sys-*\out\duckdb.dll' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $dll) { $dll = Get-ChildItem 'target\duckdb-download\*\*\duckdb.dll' | Select-Object -First 1 }
    if (-not $dll) { throw 'duckdb.dll from the build was not found' }
    Copy-Item $dll.FullName (Join-Path $stage 'duckdb.dll')
    Copy-Item 'README.md' $stage
    Copy-Item 'assets\tiktok-emojis\LICENSE' (Join-Path $stage 'THIRD-PARTY-EMOJI-LICENSE.txt')

    $out = Join-Path $root 'target\installers'
    Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $out -Force | Out-Null

    # 1. Portable zip.
    $zip = Join-Path $out "TTOverlay-$Version-portable.zip"
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -CompressionLevel Optimal
    Write-Host "  $zip"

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
        $msi = Join-Path $out "TTOverlay-$Version.msi"
        # ICE validation needs a Windows Installer service the CI image may not allow; skip it.
        & (Join-Path $wixBin 'light.exe') -nologo -sval -ext WixUIExtension -cultures:en-us -out $msi $obj 2>&1 |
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
        & $iscc /Q "/DAppVersion=$Version" "/DSourceDir=$stage" "/DOutputDir=$out" 'packaging\ttoverlay.iss' 2>&1 |
            ForEach-Object { "$_" } | Write-Host
        $code = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        if ($code -ne 0) { throw "Inno Setup failed ($code)" }
        Write-Host "  $(Join-Path $out "TTOverlay-$Version-setup.exe")"
    } else {
        Write-Warning 'Inno Setup 6 not found: skipping the setup .exe (choco install innosetup).'
    }

    Get-ChildItem $out | Select-Object Name, @{ n = 'MiB'; e = { [math]::Round($_.Length / 1MB, 1) } } |
        Format-Table -AutoSize | Out-String | Write-Host
} finally {
    Pop-Location
}
