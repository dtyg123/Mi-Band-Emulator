param([switch]$Test)
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    if ($Test) { cargo test --locked --release }
    else { cargo build --locked --release }
    if ($LASTEXITCODE) { throw "Cargo failed: $LASTEXITCODE" }
} finally {
    Pop-Location
}
