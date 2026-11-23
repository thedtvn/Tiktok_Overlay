# Kept for older docs: builds the release and every package (zip, .msi, setup .exe).
& (Join-Path (Split-Path -Parent $PSScriptRoot) 'packaging\build-installers.ps1') @args
exit $LASTEXITCODE
