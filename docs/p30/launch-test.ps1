# Starts the game with the program in this folder, in its window, and waits for it to end. Started by
# series-x.cmd (the game sees an Xbox Series X) and series-s.cmd (which passes -SeriesS); both hand on
# -Intro, which keeps the game's intro video.
#
# The game's folder is read from game-dir.txt (configure.cmd writes it), the frame-rate cap and the
# stream budget from options.ini, both in the package's folder, at each launch. The shader cache, the
# game's saves and settings, and the log stay there too: cache\, data\, logs\play.log (written anew at
# each launch).
param([switch]$Intro, [switch]$SeriesS)
$ErrorActionPreference = 'Stop'
$bin = $PSScriptRoot
$here = Split-Path -Parent $bin

$gameFile = Join-Path $here 'game-dir.txt'
if (-not (Test-Path $gameFile)) { throw 'no game-dir.txt: run configure.cmd first' }
$gameDir = (Get-Content $gameFile -TotalCount 1).Trim()
$title = Join-Path $gameDir 'game_scarlett_master.exe'
if (-not (Test-Path $title)) { throw "no game at ${title}: run configure.cmd again" }

# options.ini: `key = value` lines, `;` starts a comment. A key left out keeps the value below.
$ini = Join-Path $here 'options.ini'
$opt = @{ frame_rate = '60'; stream_budget = 'default' }
if (Test-Path $ini) {
    foreach ($line in Get-Content $ini) {
        $t = ($line -replace '[;#].*$', '').Trim()
        if (-not $t) { continue }
        $k, $v = $t -split '=', 2 | ForEach-Object { $_.Trim().ToLowerInvariant() }
        if ($null -eq $v -or -not $opt.ContainsKey($k)) { throw "${ini}: not an option: $line" }
        $opt[$k] = $v
    }
}
if ($opt['frame_rate'] -notin '30', '40', '60') {
    throw "${ini}: frame_rate is 30, 40 or 60, not $($opt['frame_rate'])"
}
if ($opt['stream_budget'] -notmatch '^(default|[1-9][0-9]{0,6})$') {
    throw "${ini}: stream_budget is default or a number of MB (as 2000), not $($opt['stream_budget'])"
}

# Only these switches: none taken over from the shell this is started in.
Get-ChildItem env:LARP_* | ForEach-Object { Remove-Item "env:$($_.Name)" }
$env:LARP_CACHE_DIR = Join-Path $here 'cache'
$env:LARP_DATA_DIR = Join-Path $here 'data'
$env:LARP_FRAME_RATE = $opt['frame_rate']
$env:LARP_DLSS_PATH = Join-Path $bin 'dlss'
$env:LARP_FSR_PATH = Join-Path $bin 'fsr'
$env:LARP_DS_TRIGGERS = '1'
$env:LARP_PROMPTS = 'auto'
$env:LARP_TRAINER = '1'
# 5120x1440 native 32:9 output (matches the monitor, no black bars).
$env:LARP_RESOLUTION = '5120x1440'
# 32:9 HUD: the interface laid out over the whole screen (larp's experimental virtual HUD), minimap at the left edge.
$env:LARP_EXPERIMENTAL_VIRTUAL_HUD = '1'
$env:LARP_HUD_PLACEMENT = 'screen edges'
# Loading screens at 16:9 (the HUD stays 32:9 in the world)
# Quick-time events: the mouse also drives the right stick; the camera ignores the stick (no double turn).
$env:LARP_MOUSE_STICK_ECHO = '1'
# Logs HUD components as they appear / go away, to find the quick-time event's one for LARP_QTE_HUD.
# benchmark: off  $env:LARP_HUD_LOG = '1'
# TEMPORARY (map cursor / loading screen check): presented frames saved as PNG in logs\capture
# benchmark: off  $env:LARP_CAPTURE = Join-Path (Split-Path $PSScriptRoot -Parent) 'logs\capture'
# Quick-time event HUD hashes (from the HUD log): while one shows, the mouse steers the right stick.
# $env:LARP_QTE_HUD = '0x00000000'
# Project 30 performance set: every optimization on together (operator's choice, 2026-12-07).
# Submit-thread bookkeeping (opt/desc)
$env:LARP_STEP_SUMMARY = '1'
$env:LARP_BATCH_LAST_HIT = '1'
$env:LARP_STEP_PLAN_SKIP = '1'
$env:LARP_ASK_SPANS_AT_RECORD = '1'
$env:LARP_PIPELINE_NAME_ONCE = '1'
$env:LARP_BARRIER_COALESCE = '1'
# Intel CPU: rewrite the Xbox's AMD-only wait / memory-clear instructions; background workers on E-cores (opt/mem)
# AMD Ryzen: not needed (Intel-only workaround)  $env:LARP_PATCH_WAITS = '1'
# AMD Ryzen: not needed (Intel-only workaround)  $env:LARP_PATCH_ZERO_LOOPS = '1'
# AMD Ryzen: not needed (Intel-only workaround)  $env:LARP_BACKGROUND_APART = '1'
# Frame chain
$env:LARP_FRAME_POLL_CATCHUP = '1'
$env:LARP_CHAIN_PRIORITY = 'above'
# 9950X3D test (run L4): the game may use all 16 physical cores, not only the 8 cache cores
# Run L11: the title's own console placement, each console processor one host core (0-7 V-Cache CCD, 8-13 other CCD)
$env:LARP_CORES = 'title'
# Run L5: each recording thread queues game-memory copies under its own lock, merged in capture order at submit
$env:LARP_FEED_SHARDS = '1'
# Reflex boost: the card held at its highest clock (no picture change)
$env:LARP_REFLEX = 'boost'
# Stutter log: every frame over 50 ms says where larp's threads waited in it (measurement only)
$env:LARP_SPIKE_MS = '34'
# $env:LARP_CARD_TIMES = '1'
# $env:LARP_CARD_TIMES_EVERY = '16'   # card time per pass, sampled 1 frame in 16 (L25 measurement)
$env:LARP_SCENARIO_MARKS = '1'   # aim/phone/flick marks in play.log (L29 scenario run)
$env:LARP_HEAP_PASS_AHEAD = '1'   # L34: heap pass looks ahead on its own thread (structural; '0' reverts)
# $env:LARP_HEAP_SLOT_KINDS = '1'   # L34: answered (~0 same-word records)
$env:LARP_PROCESS_PRIORITY = 'above'   # L35: above-normal priority class (structural; remove to revert)
$env:LARP_NO_HOTKEYS = '1'              # L36: other apps' hot keys ignored while the game is active (input only)
$env:LARP_MOD_WINDOWS_QUIET = '1'       # L36: ViceHook's overlay thread answers sent messages while it sleeps
$x = Join-Path $bin 'bench.env'   # test rig: NAME=value lines, over the set above
if (Test-Path $x) { foreach ($l in Get-Content $x) { if ($l -match '^\s*(LARP_\w+)\s*=\s*(.*?)\s*$') { Set-Item "env:$($Matches[1])" $Matches[2] } } }
$env:LARP_DSTORAGE_BUFFER_POOL = '1'    # L36: mip read buffers' pages pooled (zeroed) instead of new pages
# Memory bookkeeping
$env:LARP_TILE_COALESCE = '1'
$env:LARP_BURY_IN_PLACE = '1'
# Existing larp switches judged safe for this PC (128 GB RAM)
$env:LARP_TEXTURE_AT_CACHE = '1'
$env:LARP_DESCRIPTOR_STRIPES = '1'
$env:LARP_KEEP_GRAPHICS_PIPELINES = '1'
# To go back to stock behaviour, comment out the lines above (backup: launch.ps1.pre-allopt.bak).
# Optional: uncomment to enable MFGUnlocker (DLSS FG on RTX 30-series) or HDR10 output:
# $env:LARP_MFG_UNLOCKER = '1'
# $env:LARP_HDR = '1'

$logs = Join-Path $here 'logs'
New-Item -ItemType Directory -Force $env:LARP_CACHE_DIR, $env:LARP_DATA_DIR, $logs | Out-Null
$log = Join-Path $logs 'play.log'
Set-Location $here
$args_ = @('run', "`"$title`"", '--execute')
if ($SeriesS) { $args_ += @('--console', 'series-s') }
if ($opt['stream_budget'] -ne 'default') { $args_ += @('--stream-budget', $opt['stream_budget']) }
$args_ += '--'
if (-not $Intro) { $args_ += '-skipToIIS' }
# LarpCity build line
$buildFile = Join-Path $here 'BUILD.txt'
if (Test-Path -LiteralPath $buildFile) { Write-Host ((Get-Content -LiteralPath $buildFile -TotalCount 1) + ' - official builds: github.com/larpcity/larp/releases') }
Write-Host "game: $title, as an Xbox Series $(if ($SeriesS) { 'S' } else { 'X' })"
Write-Host "options.ini: $($opt['frame_rate']) frames a second, stream budget $($opt['stream_budget'])"
Write-Host "log:  $log"
$p = Start-Process -FilePath (Join-Path $bin 'larp.exe') -ArgumentList $args_ -NoNewWindow -PassThru `
    -RedirectStandardOutput $log -RedirectStandardError "$log.err"
$null = $p.Handle
$p.WaitForExit()
Get-Content "$log.err" | Add-Content $log
Remove-Item -LiteralPath "$log.err"
Write-Host "exit $($p.ExitCode)"
exit $p.ExitCode
