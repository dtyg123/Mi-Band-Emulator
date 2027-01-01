param([switch]$SkipRust, [switch]$Release)
$ErrorActionPreference = 'Stop'
$gradle = (Get-Command gradle.bat -ErrorAction Stop).Source
if (!$env:ANDROID_HOME) { throw 'Set ANDROID_HOME to the Android SDK directory.' }
if (!$SkipRust) { & (Join-Path $PSScriptRoot 'build-android.ps1') }
Push-Location (Join-Path $PSScriptRoot 'android')
try {
    $task = if ($Release) { 'assembleRelease' } else { 'assembleDebug' }
    & $gradle $task --no-daemon --console=plain
    if ($LASTEXITCODE) { throw "Gradle failed: $LASTEXITCODE" }
    $apk = if ($Release) { 'release/app-release-unsigned.apk' } else { 'debug/app-debug.apk' }
    Get-Item -LiteralPath "app/build/outputs/apk/$apk" | Select-Object -ExpandProperty FullName
} finally {
    Pop-Location
}
