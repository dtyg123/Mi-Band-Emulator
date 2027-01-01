param(
    [ValidateSet('aarch64-linux-android','armv7-linux-androideabi')]
    [string]$Target = 'aarch64-linux-android',
    [switch]$Check
)
$ErrorActionPreference = 'Stop'
$ndk = $env:ANDROID_NDK_HOME
if (!$ndk -and $env:ANDROID_HOME) {
    $ndk = Get-ChildItem (Join-Path $env:ANDROID_HOME 'ndk') -Directory |
        Where-Object { $_.Name -as [version] } |
        Sort-Object { [version]$_.Name } -Descending |
        Select-Object -First 1 -ExpandProperty FullName
}
if (!$ndk) { throw 'Set ANDROID_NDK_HOME or install the NDK under ANDROID_HOME/ndk.' }
$triple = if ($Target -eq 'aarch64-linux-android') { $Target } else { 'armv7a-linux-androideabi' }
$clang = Join-Path $ndk "toolchains\llvm\prebuilt\windows-x86_64\bin\${triple}24-clang.cmd"
if (!(Test-Path -LiteralPath $clang -PathType Leaf)) { throw "Missing NDK linker: $clang" }
Push-Location $PSScriptRoot
try {
    if ($Check) { cargo check --locked -p n67-android --target $Target }
    else {
        $linker = 'target.' + $Target + '.linker=' + (ConvertTo-Json $clang -Compress)
        cargo build --locked -p n67-android --release --target $Target --config $linker
    }
    if ($LASTEXITCODE) { throw "Cargo failed: $LASTEXITCODE" }
} finally {
    Pop-Location
}
