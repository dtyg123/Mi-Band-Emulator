param(
    [switch]$SkipRust,
    [switch]$Release,
    [switch]$IncludeGuest
)
$ErrorActionPreference = 'Stop'
$gradle = (Get-Command gradle.bat -ErrorAction Stop).Source
if (!$env:ANDROID_HOME) { throw 'Set ANDROID_HOME to the Android SDK directory.' }
if (!$SkipRust) {
    & (Join-Path $PSScriptRoot 'build-android.ps1')
    if ($LASTEXITCODE) { throw "Android Rust build failed: $LASTEXITCODE" }
}
Push-Location (Join-Path $PSScriptRoot 'android')
try {
    $task = if ($Release) { 'assembleRelease' } else { 'assembleDebug' }
    $gradleArgs = @($task, '--no-daemon', '--console=plain')
    if ($IncludeGuest) {
        Write-Warning 'Bundling local guest firmware. Keep this APK private.'
        $gradleArgs += '-PincludeGuest=true'
    }
    & $gradle @gradleArgs
    if ($LASTEXITCODE) { throw "Gradle failed: $LASTEXITCODE" }
    $variant = if ($Release) { 'release' } else { 'debug' }
    $apkDir = Join-Path 'app/build/outputs/apk' $variant
    $apk = Get-ChildItem -LiteralPath $apkDir -Filter '*.apk' -File -ErrorAction SilentlyContinue |
        Sort-Object Name | Select-Object -First 1
    if (!$apk) { throw "Expected APK not found under: $apkDir" }
    $apk.FullName
} finally {
    Pop-Location
}
