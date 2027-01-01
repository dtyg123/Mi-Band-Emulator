#requires -Version 7.2
<#
  pwsh -NoProfile -File .\rust\p67-smoke.ps1 -Bin .\p67\vela_ap.bin -Zip .\p67\update.zip
  可用 -Exe 指定其他 release 程序，默认测试 Cargo 的发布构建。慢机可增大 -Seconds。
  可用 -Bin 指定与 vela_resource.bin 同目录的 AP，-Zip 指定原包。缺省只临时打包这两个文件。
  两条路径均须通过首帧、启动、固件看门狗、定时退出和末段进度检查。首帧像素一致性仅供参考。
  退出码 0=通过，1=失败。默认清理本次工作目录；-KeepLogs 保留日志及两张首帧。
#>
[CmdletBinding()]
param(
    [string]$Exe = (Join-Path $PSScriptRoot 'target\release\n67sim.exe'),
    [Parameter(Mandatory)][string]$Bin,
    [string]$GuestDir = (Join-Path $PSScriptRoot '..\guest'),
    [string]$Zip,
    [ValidateRange(32,240)][int]$Seconds = 62,
    [string]$FrameDir,
    [switch]$KeepLogs
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$Exe = (Get-Item -LiteralPath $Exe).FullName
$guest = (Get-Item -LiteralPath $GuestDir).FullName
if (!(Test-Path -LiteralPath "$guest\data\ota\app\vela_ap.bin" -PathType Leaf)) { throw "缺少 $guest 的 AP" }
$root = Join-Path $env:TEMP ('p67-smoke-' + [guid]::NewGuid().ToString('N'))

function New-FirmwareZip([string]$Path) {
    $ap = Get-Item -LiteralPath $Bin
    $archive = [IO.Compression.ZipFile]::Open($Path,[IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($name in 'vela_ap.bin','vela_resource.bin') {
            $src = if ($name -eq 'vela_ap.bin') { $ap.FullName } else { Join-Path $ap.DirectoryName $name }
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive,$src,$name,[IO.Compression.CompressionLevel]::Fastest)
        }
    } finally { $archive.Dispose() }
}

function Read-FirstFrame([string]$Path) {
    if (!(Test-Path -LiteralPath $Path -PathType Leaf)) { throw '没有首帧 PNG' }
    $bmp = [Drawing.Bitmap]::new($Path)
    try {
        if ($bmp.Width -ne 336 -or $bmp.Height -ne 480) { throw "首帧尺寸异常 $($bmp.Size)" }
        $data = $bmp.LockBits([Drawing.Rectangle]::new(0,0,336,480),[Drawing.Imaging.ImageLockMode]::ReadOnly,[Drawing.Imaging.PixelFormat]::Format24bppRgb)
        try {
            $rgb = [byte[]]::new(336*480*3)
            [Runtime.InteropServices.Marshal]::Copy($data.Scan0,$rgb,0,$rgb.Length)
        } finally { $bmp.UnlockBits($data) }
        # 启动淡入时首帧可能很暗；至少一处像素与左上角不同。
        $i = 3
        while ($i -lt $rgb.Length -and $rgb[$i] -eq $rgb[$i%3]) { $i++ }
        if ($i -eq $rgb.Length) { throw '纯色首帧' }
        return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($rgb))
    } finally { $bmp.Dispose() }
}

function Invoke-Desktop([string]$Work, [string]$Image) {
    $si = [Diagnostics.ProcessStartInfo]::new($Exe)
    $si.WorkingDirectory = $Work
    $si.UseShellExecute = $false
    $si.RedirectStandardOutput = $si.RedirectStandardError = $true
    $si.StandardOutputEncoding = $si.StandardErrorEncoding = [Text.Encoding]::UTF8
    $si.ArgumentList.Add((Get-Item -LiteralPath $Image).FullName)
    foreach ($key in @($si.Environment.Keys)) {
        if ($key -match '^(N67|P67)_') { [void]$si.Environment.Remove($key) }
    }
    $tmp = (New-Item -ItemType Directory -Path "$Work\tmp").FullName
    $si.Environment['TMP'] = $si.Environment['TEMP'] = $si.Environment['TMPDIR'] = $tmp
    $si.Environment['N67_AUTOCLOSE_MS'] = [string]($Seconds*1000)
    $si.Environment['N67_TEMPORARY'] = '1'
    $si.Environment['N67_DUMP_FRAME'] = "$Work\first.png"
    $si.Environment['N67_DUMP_FRAME_AFTER'] = '1'
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $proc = [Diagnostics.Process]::Start($si)
    try {
        $stdout = $proc.StandardOutput.ReadToEndAsync()
        $stderr = $proc.StandardError.ReadToEndAsync()
        $timeout = !$proc.WaitForExit(($Seconds+15)*1000)
        if ($timeout -and !$proc.HasExited) { $proc.Kill(); $proc.WaitForExit() }
        $watch.Stop()
        $out = $stdout.GetAwaiter().GetResult()
        $err = $stderr.GetAwaiter().GetResult()
        if ($KeepLogs) {
            [IO.File]::WriteAllText("$Work\stdout.log",$out)
            [IO.File]::WriteAllText("$Work\stderr.log",$err)
        }
        return @{ Out=$out; Err=$err; RC=$proc.ExitCode; Timeout=$timeout; Elapsed=$watch.Elapsed.TotalSeconds }
    } finally {
        if (!$proc.HasExited) { $proc.Kill(); $proc.WaitForExit() }
        $proc.Dispose()
    }
}

function Test-Progress([string]$Out) {
    # 每 5 秒一组累计值。轮询次数和重复的看门狗日志都不能独自证明固件有进展。
    $samples = @(foreach ($block in ($Out -split '(?m)^boot_completed true\r?\n' | Select-Object -Skip 1)) {
        if ($block -notmatch '(?m)^steps (\d+) pc \S+ base 0xc0c0000\b') { continue }
        $steps = [long]$Matches[1]
        if ($block -notmatch '(?m)^Framebuffer base \S+ frames (\d+) ') { continue }
        $frames = [long]$Matches[1]
        if ($block -notmatch '(?m)^timer IRQs (\d+) PSRAM reads \d+ switches (\d+) ') { continue }
        [pscustomobject]@{ Steps=$steps; Frames=$frames; IRQ=[long]$Matches[1]; Switches=[long]$Matches[2] }
    })
    $tail = @($samples | Select-Object -Last 3)
    $ok = $samples.Count -ge [Math]::Floor(($Seconds-1)/5) -and $tail.Count -eq 3 -and $tail[-1].Frames -gt 1
    for ($i=1; $i -lt $tail.Count; $i++) {
        $prev,$next = $tail[$i-1],$tail[$i]
        # 静止页面不要求每个间隔都重绘；要求步数、任务切换以及中断或画面持续前进。
        if ($next.Steps -le $prev.Steps -or $next.Switches -le $prev.Switches -or
            ($next.IRQ -le $prev.IRQ -and $next.Frames -le $prev.Frames)) { $ok = $false }
    }
    $series = ($tail | ForEach-Object { "$($_.Steps)/$($_.IRQ)/$($_.Switches)/$($_.Frames)" }) -join ' -> '
    Write-Host "  progress=$ok samples=$($samples.Count) steps/IRQ/switches/frames: $series"
    return $ok
}

function Test-Image([string]$Kind, [string]$Path) {
    if ([IO.Path]::GetExtension($Path) -ne ".$Kind") { throw "错误的 $Kind 路径：$Path" }
    $work = (New-Item -ItemType Directory -Path "$root\$Kind").FullName
    $link = Join-Path $work 'guest'
    Write-Host "[$Kind] $Path"
    # 桌面程序按 cwd\guest 定位 boot.log。每条路径单独隔离，不覆盖项目日志。
    New-Item -ItemType Junction -Path $link -Target $guest | Out-Null
    try { $run = Invoke-Desktop $work $Path }
    finally { [IO.Directory]::Delete($link) }
    $issues = [Collections.Generic.List[string]]::new()
    $hash = $null
    try {
        $hash = Read-FirstFrame "$work\first.png"
        if ($FrameDir) { Copy-Item -LiteralPath "$work\first.png" -Destination "$FrameDir\P67-$Kind.png" }
        if ($run.Out -notmatch '帧已转储: [^\r\n]+\(第 1 帧\)') { $issues.Add('未确认抓取第 1 帧') }
        Write-Host "  first=336x480 non-solid SHA256=$hash"
    } catch { $issues.Add($_.Exception.Message) }
    $boot = if (Test-Path -LiteralPath "$work\boot.log") { [IO.File]::ReadAllText("$work\boot.log") } else { '' }
    $version = $boot -match 'Software Version\s*:\s*3\.101\.042\b'
    $app = $boot -match 'miwear app build timestamp|miwear_startup_anim_configure_init'
    $wd = [regex]::Matches($boot,'wd_expiration: WDOG').Count
    $feeds = [regex]::Matches($boot,'miwear wdt cb:\d+-([1-9]\d*)=')
    $checks = [regex]::Matches($boot,'Watch CT verify PASS').Count
    Write-Host "  boot=3.101.042:$version miwear:$app wd_expiration=$wd miwear_wdt=$($feeds.Count) verified=$checks"
    if ($run.Out -notmatch 'P67CN 3\.101\.042.*ROMFS' -or $run.Out -notmatch '引擎就绪') { $issues.Add('导入或启动未确认') }
    if (!$version -or !$app) { $issues.Add('boot.log 缺少版本或应用启动标记') }
    if ($boot -notmatch 'pair view switch to \[0\]') { $issues.Add('固件未进入语言选择页') }
    if ($wd -or $boot -match 'Watch CT verify FAIL' -or $checks -lt 2 -or $feeds.Count -lt 2 -or
        [long]$feeds[-1].Groups[1].Value -le [long]$feeds[0].Groups[1].Value) { $issues.Add('固件看门狗未持续更新或验证失败') }
    if ($boot -match 'ESD check Reset TP|\[LVGL\] \[Error\]') { $issues.Add('触控重置或绘制错误') }
    $combined = $run.Err + "`n" + $run.Out + "`n" + $boot
    $reason = 'auto-close'
    if ($run.Timeout) { $reason = 'timeout' }
    elseif ($combined -match '(?im)Bluetooth transport asserts skipped\s+[1-9]\d*\b') { $reason = 'Bluetooth transport assertion' }
    elseif ($combined -match 'miwear_init\.c[\s:(),=]*(?:line\s*[:=]?\s*)?139\b') { $reason = 'ASSERT miwear_init.c:139' }
    elseif ($combined -match '(?im)(模拟器引擎错误|引擎线程异常|导入失败|固件准备失败|emu_start failed|panicked at|\bpanic\b|\bassert(?:ion)?\b|hardfault|^error:)[^\r\n]{0,160}') { $reason = $Matches[0] }
    elseif ($run.RC -ne 0) { $reason = 'nonzero exit' }
    elseif ($run.Elapsed -lt ($Seconds-0.15)) { $reason = 'early exit' }
    Write-Host ('  exit={0} elapsed={1:F2}s reason={2}' -f $run.RC,$run.Elapsed,$reason)
    if ($reason -ne 'auto-close') { $issues.Add($reason) }
    if (!(Test-Progress $run.Out)) { $issues.Add('持续推进证据不足') }
    if ($issues.Count) { Write-Host "[FAIL] $Kind $($issues -join '；')" } else { Write-Host "[PASS] $Kind" }
    return @{ Hash=$hash; Passed=($issues.Count -eq 0) }
}

Write-Host "P67 smoke: $Exe  SHA256=$((Get-FileHash -LiteralPath $Exe).Hash)  ${Seconds}s/case"
$results = @{}
$generated = Join-Path $root 'P67.zip'
New-Item -ItemType Directory -Path $root | Out-Null
try {
    foreach ($kind in 'BIN','ZIP') {
        try {
            $path = if ($kind -eq 'BIN') { $Bin } elseif ($Zip) { $Zip } else { New-FirmwareZip $generated; $generated }
            $results[$kind] = Test-Image $kind $path
        } catch { Write-Host "[FAIL] $kind $($_.Exception.Message)" }
    }
    $same = $results.Count -eq 2 -and $results.BIN.Hash -and $results.BIN.Hash -eq $results.ZIP.Hash
    Write-Host "BIN/ZIP first-frame pixels equal=$same"
    $passed = $results.Count -eq 2 -and $results.BIN.Passed -and $results.ZIP.Passed
} finally {
    if (Test-Path -LiteralPath $generated) { Remove-Item -LiteralPath $generated -Force }
    foreach ($kind in 'BIN','ZIP') {
        if (Test-Path -LiteralPath "$root\$kind\guest") { throw "目录联接未断开，停止清理：$root" }
        if (Test-Path -LiteralPath "$root\$kind\tmp") { Remove-Item -LiteralPath "$root\$kind\tmp" -Recurse -Force }
    }
    if ($KeepLogs) { Write-Host "Logs: $root" } else { Remove-Item -LiteralPath $root -Recurse -Force }
}
if (!$passed) { exit 1 }
exit 0
