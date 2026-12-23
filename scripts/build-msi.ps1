param(
    [string]$Version
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $root
$wixVersion = "7.0.1"

if ([string]::IsNullOrWhiteSpace($Version)) {
    $metadata = cargo metadata --format-version 1 --no-deps | ConvertFrom-Json
    $Version = $metadata.packages[0].version
}
$Version = $Version.TrimStart("v")
if ($Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "MSI version must be numeric major.minor.patch, got '$Version'."
}

$outputDir = Join-Path $root "target\msi"
$payloadDir = Join-Path $outputDir "payload"
$exePath = Join-Path $root "target\release\invoice-rename-ocr.exe"
$archivePath = Join-Path $outputDir "pdfium-win-x64.tgz"
$pdfiumUrl = "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium%2F7543/pdfium-win-x64.tgz"
$msiPath = Join-Path $outputDir "invoice-rename-ocr-v$Version-x64.msi"

New-Item -ItemType Directory -Force -Path $payloadDir | Out-Null

cargo build --release --locked
if ($LASTEXITCODE -ne 0) {
    throw "Release build failed."
}
Copy-Item -LiteralPath $exePath -Destination $payloadDir -Force
Copy-Item -LiteralPath (Join-Path $root "assets\invoice-rename-ocr.ico") -Destination $payloadDir -Force

curl.exe -L --fail --retry 3 $pdfiumUrl -o $archivePath
if ($LASTEXITCODE -ne 0) {
    throw "Failed to download the Windows x64 PDFium runtime."
}
tar.exe -xzf $archivePath -C $payloadDir --strip-components=1 "bin/pdfium.dll"
if ($LASTEXITCODE -ne 0) {
    throw "Failed to extract pdfium.dll."
}
tar.exe -xzf $archivePath -C $payloadDir "LICENSE"
if ($LASTEXITCODE -ne 0) {
    throw "Failed to extract the PDFium license."
}

$wixCommand = Get-Command wix -ErrorAction SilentlyContinue
if ($wixCommand) {
    $wixPath = $wixCommand.Source
} else {
    $wixPath = Join-Path $env:USERPROFILE ".dotnet\tools\wix.exe"
}
if (-not (Test-Path $wixPath)) {
    throw "WiX was not found. Install it with: dotnet tool install --global wix --version $wixVersion"
}

$installedWixVersion = & $wixPath --version
if ($LASTEXITCODE -ne 0 -or $installedWixVersion -notmatch [regex]::Escape($wixVersion)) {
    throw "WiX $wixVersion is required; found '$installedWixVersion'. Update it with: dotnet tool update --global wix --version $wixVersion"
}

& $wixPath extension add -acceptEula wix7 --global "WixToolset.UI.wixext/$wixVersion"
if ($LASTEXITCODE -ne 0) {
    throw "Failed to install the WiX standard UI extension."
}

& $wixPath build -acceptEula wix7 -arch x64 -culture zh-CN -ext WixToolset.UI.wixext -d "Version=$Version" -d "PayloadDir=$payloadDir" -o $msiPath (Join-Path $root "installer\Package.wxs")
if ($LASTEXITCODE -ne 0) {
    throw "WiX failed to build the MSI."
}

Write-Output "Created $msiPath"
