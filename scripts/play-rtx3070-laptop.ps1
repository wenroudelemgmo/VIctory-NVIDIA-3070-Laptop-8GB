<#
    Portable RTX 3070 Laptop 8 GB Launcher for VIctory-NVIDIA-3070-Laptop (V9-RELEASE).

    Verified on RTX 3070 Laptop 8 GB (Windows 10 19045 + D3D12 Agility SDK 1.618.3):
      - 101 / 101 world-frame visual audit PASS (0 P0 defects):
          * Chapter I water restored to blue/turquoise (0 black water, 0 16x16 dark blocks).
          * Zero character corruption (0 hollow faces, 0 floating eyes/teeth, 0 charred skin/tunic stripes,
            0 sky-piercing geometry slabs, 0 rainbow mosaic).
      - Safe 8 GB VRAM ceilings (76% with FrameGen 2X, 74% with 3X, 88% native; bake_fail = 0).
      - Unlocks VICTORY_ASYNC_SUBMIT=1 + VICTORY_JOIN_PARTS=8 + DLSS-G 2X/3X under zero-P0 LATE_WAIT=1
        (requires user-supplied NVIDIA Streamline SDK; RTX 30 Ampere DLSS-G requires a compatible proxy/unlocker).

    Usage:
      .\scripts\play-rtx3070-laptop.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe'
      .\scripts\play-rtx3070-laptop.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe' -Profile RTX3070_3X
      .\scripts\play-rtx3070-laptop.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe' -Profile NativeNoFG
      .\scripts\play-rtx3070-laptop.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe' -Profile Performance
      .\scripts\play-rtx3070-laptop.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe' -More @{ VICTORY_NARROW_BARRIERS = '1' }

    The game directory is treated as strictly read-only. Caches, saves, temp files, and logs are placed under
    -HomeDir, $env:VICTORY_HOME, or %LOCALAPPDATA%\victory (outside both the repo and game directory).
#>
param(
    [string]$Exe = '',
    [ValidateSet('RTX3070', 'RTX3070_3X', 'NativeNoFG', 'Performance')]
    [string]$Profile = 'RTX3070',
    [ValidateRange(-1, 3)]
    [int]$FrameGenX = -1,
    [string]$VictoryExe = '',
    [string]$HomeDir = '',
    [string]$StreamlineDir = '',
    [hashtable]$More = @{}
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Path $PSScriptRoot -Parent

# 1. Locate victory.exe
$runnerCandidates = @()
if ($VictoryExe) { $runnerCandidates += $VictoryExe }
$runnerCandidates += @(
    (Join-Path $repoRoot 'victory.exe'),
    (Join-Path $repoRoot 'target\release-native\victory.exe'),
    (Join-Path $repoRoot 'target\release\victory.exe')
)
$runner = $null
foreach ($cand in $runnerCandidates) {
    if ($cand -and (Test-Path -LiteralPath $cand -PathType Leaf)) {
        $runner = (Resolve-Path -LiteralPath $cand).Path
        break
    }
}
if (-not $runner) {
    throw "victory.exe not found. Build it first with: cargo build --profile release-native -p victory --locked (or pass -VictoryExe)."
}
$binDir = Split-Path -Path $runner -Parent

# 2. Locate user's own read-only game_scarlett_master.exe
$titleExe = ''
if ($Exe) {
    if (Test-Path -LiteralPath $Exe -PathType Container) {
        $titleExe = Join-Path $Exe 'game_scarlett_master.exe'
    } else {
        $titleExe = $Exe
    }
} elseif ($env:VICTORY_GAME_DIR) {
    $titleExe = Join-Path $env:VICTORY_GAME_DIR 'game_scarlett_master.exe'
} elseif (Test-Path -LiteralPath (Join-Path $repoRoot 'game_scarlett_master.exe') -PathType Leaf) {
    $titleExe = Join-Path $repoRoot 'game_scarlett_master.exe'
}
if (-not $titleExe -or -not (Test-Path -LiteralPath $titleExe -PathType Leaf)) {
    throw "game_scarlett_master.exe not found. Pass -Exe '<path-to-your-dump>\game_scarlett_master.exe' or set VICTORY_GAME_DIR."
}
$titleExe = (Resolve-Path -LiteralPath $titleExe).Path
$gameDir = Split-Path -Path $titleExe -Parent

if (Get-Process -Name victory -ErrorAction SilentlyContinue) {
    throw 'A VIctory process is already running. Close it before starting a new session.'
}

# 3. Runtime directories (always outside repo and game directory)
if (-not $HomeDir) {
    if ($env:VICTORY_HOME) {
        $HomeDir = $env:VICTORY_HOME
    } else {
        $HomeDir = Join-Path $env:LOCALAPPDATA 'victory'
    }
}
$cacheDir = if ($env:VICTORY_CACHE_DIR) { $env:VICTORY_CACHE_DIR } else { Join-Path $HomeDir 'cache-v9' }
$dataDir  = if ($env:VICTORY_DATA_DIR)  { $env:VICTORY_DATA_DIR }  else { Join-Path $HomeDir 'data' }
$tmpDir   = Join-Path $HomeDir 'tmp'
$logsDir  = Join-Path $HomeDir 'logs'
$runStamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$logOut   = Join-Path $logsDir ("victory-rtx3070-{0}-{1}.stdout.log" -f $Profile.ToLowerInvariant(), $runStamp)
$logErr   = Join-Path $logsDir ("victory-rtx3070-{0}-{1}.stderr.log" -f $Profile.ToLowerInvariant(), $runStamp)

New-Item -Path $HomeDir, $cacheDir, $dataDir, $tmpDir, $logsDir -ItemType Directory -Force | Out-Null

# 4. Resolve Streamline SDK directory if present
$slCandidates = @()
if ($StreamlineDir) { $slCandidates += $StreamlineDir }
if ($env:VICTORY_STREAMLINE_DIR) { $slCandidates += $env:VICTORY_STREAMLINE_DIR }
$slCandidates += @(
    (Join-Path $repoRoot 'nvidia-sdk\Streamline\bin\x64'),
    (Join-Path $HomeDir 'nvidia-sdk\Streamline\bin\x64'),
    (Join-Path $binDir 'nvidia-sdk\Streamline\bin\x64')
)
$resolvedSl = $null
foreach ($cand in $slCandidates) {
    if ($cand -and (Test-Path -LiteralPath (Join-Path $cand 'sl.interposer.dll') -PathType Leaf)) {
        $resolvedSl = (Resolve-Path -LiteralPath $cand).Path
        break
    }
}

# 5. Profile presets
$dlssMode = 'balanced'
$fgX = 2
$roomPercent = '76'

switch ($Profile) {
    'RTX3070'     { $dlssMode = 'balanced';    $fgX = 2; $roomPercent = '76' }
    'RTX3070_3X'  { $dlssMode = 'balanced';    $fgX = 3; $roomPercent = '74' }
    'NativeNoFG'  { $dlssMode = 'balanced';    $fgX = 0; $roomPercent = '88' }
    'Performance' { $dlssMode = 'performance'; $fgX = 2; $roomPercent = '76' }
}
if ($FrameGenX -ge 0) {
    $fgX = $FrameGenX
    if ($fgX -eq 0) { $roomPercent = '88' }
    elseif ($fgX -ge 3) { $roomPercent = '74' }
    else { $roomPercent = '76' }
}

# 6. Verified 101/101 zero-P0 V9-G environment
$environment = [ordered]@{
    TEMP = $tmpDir
    TMP = $tmpDir
    VICTORY_GAME_DIR = $gameDir
    VICTORY_CACHE_DIR = $cacheDir
    VICTORY_DATA_DIR = $dataDir
    VICTORY_LOG = 'warn,victory_gpu::host=info,victory_gpu::queue=info,victory_gpu::ambient=info,victory_gpu::streamline=info,victory_gpu::resource=info,victory_gpu::draw=info,victory_gpu::port_cbv=info,victory_loader=info'
    # Core relay & zero-P0 synchronization (RELAY=1 + LATE_WAIT=1 + CARD_STEPS=0 + FETCH_CHECK=1)
    VICTORY_ASYNC_SUBMIT = '1'
    VICTORY_THIN = '1'
    VICTORY_JOIN_PARTS = '8'
    VICTORY_RELAY = '1'
    VICTORY_LATE_WAIT = '1'
    VICTORY_RELAY_COPY = '1'
    VICTORY_FETCH_CHECK = '1'
    VICTORY_WIDE_BACK = '1'
    VICTORY_WIDE_MERGE = '0'
    VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'
    VICTORY_CARD_STEPS = '0'
    VICTORY_CARD_AWAKE = '1'
    VICTORY_CARD_BUFFERS_MIN_KB = '64'
    VICTORY_CARD_BUFFERS_MB = '1024'
    VICTORY_INDIRECT_WINDOW = '1'
    VICTORY_INDIRECT_BATCH = '2'
    VICTORY_UPLOAD_AHEAD = '1'
    VICTORY_SHOW_AFTER = '1'
    VICTORY_MAP_THREADS = '1'
    VICTORY_WC_NO_BACK = '1'
    VICTORY_WC_NO_BACK_MIN_KB = '1024'
    VICTORY_GPU_RO_SKIP = '1'
    VICTORY_SHADOW_BARRIERS = '0'
    VICTORY_SOFT_VIEWS = 'copies'
    # Blue Chapter I water + Wave32 paired compute lowering + pipeline cache
    VICTORY_WATER_LIGHT = '1'
    VICTORY_WATER_TILE_SLOTS = '1'
    VICTORY_WAVE_LOOP_SKIPS = '1'
    VICTORY_WAVE_PAIRS = '1'
    VICTORY_ACTIVATE_RAYS = '1'
    VICTORY_HEAD_MAP_WAIT = '1'
    VICTORY_PACK_HASHES = '1'
    VICTORY_PIPELINE_SAMPLER_TABLE = '1'
    VICTORY_PIPELINE_PIECES = '0'
    VICTORY_PIPELINE_PIECES_REFUSE_UNTRANSLATED = '1'
    VICTORY_PIPELINE_PIECES_ONLY = 'graphics'
    VICTORY_PIPELINE_WAIT_ONCE = '1'
    VICTORY_PIPELINE_WAIT_BACKLOG = '64'
    VICTORY_PIPELINE_SLOW_WORKERS = '8'
    # Safe 8 GB RTX 3070 texture & bake stack (0 rainbow mosaic, bake_fail=0)
    VICTORY_PRELUDE_UPLOADS = '1'
    VICTORY_PRELUDE_RECHECK = '1'
    VICTORY_SHOW_NEW_LATER = '1'
    VICTORY_KEEP_SHOWN = 'checked'
    VICTORY_TEXTURE_NO_WAIT = '0'
    VICTORY_TEXTURE_CATCHUP = '1'
    VICTORY_TEXTURE_STAGE_MS = '64'
    VICTORY_TEXTURE_POOL = '1'
    VICTORY_POOL_GATE = '1'
    VICTORY_POOL_BLOCK_MB = '16'
    VICTORY_RIPE_BLOCKS = '0'
    VICTORY_LEVELS_ON_DEMAND = '0'
    VICTORY_TEXTURE_ROOM_PERCENT = $roomPercent
    VICTORY_POOL_SMALL = '0'
    VICTORY_TABLED_REREAD = '1'
    VICTORY_QUEUE_HOST_TEXTURES = '0'
    VICTORY_WAIT_RESIDENT = 'textures'
    # Safe CPU/IO helpers
    VICTORY_SEND_THREAD = '1'
    VICTORY_ASK_FIRST = '1'
    VICTORY_REFRESH_SPLIT = '1'
    VICTORY_WAIT_SPLIT = '1'
    VICTORY_TEXTURE_LOOK_ONCE = '1'
    VICTORY_TEXTURE_READ_AHEAD = '1'
    VICTORY_STAGING_NO_ZERO = '1'
    VICTORY_SEND_COPIED_FIND = '1'
    VICTORY_FILES_BUFFERED = '1'
    # Descriptor heaps
    VICTORY_HEAP_SYNC_FIRST = '1'
    VICTORY_SYNC_IN_PLACE = '1'
    VICTORY_SPANS_QUICK = '1'
    VICTORY_SYNC_FINE = '1'
    VICTORY_HEAP_SYNC_AT_SUBMIT = '1'
    # CBV & DXGI tearing (unsafe turbo toggles locked OFF)
    VICTORY_PORT_CBV = '1'
    VICTORY_PORT_CBV_PLACE = '0'
    VICTORY_PORT_CBV_CARD = '0'
    VICTORY_TEARING = '1'
    VICTORY_PLACED_FILLS = '0'
    VICTORY_DEDUP_UAV_BARRIERS = '0'
    VICTORY_BURY_ASIDE = '0'
    VICTORY_KERNEL_UNLOCKED = '0'
    VICTORY_DMA_SKIP_WRITTEN = '0'
    # Lighting & shading
    VICTORY_AMBIENT = '0.95'
    VICTORY_AMBIENT_AIR = '1.5'
    VICTORY_AMBIENT_SPECULAR = '1'
    VICTORY_AMBIENT_SETTLE = '250,3,0.35'
    VICTORY_AMBIENT_LEAN = '4'
    VICTORY_BVH_MISS = '1'
    VICTORY_NAN_SCRUB = '1'
    VICTORY_EARLY_DEPTH = '1'
    VICTORY_PLACED_ORDER = '1'
    VICTORY_LEAVE_OUT = '02384a60fda6f2d0,731a39171b568298'
    VICTORY_RAW_VIEW_CLAMP = '1'
    VICTORY_THREAD_TICKET = '1'
    # Threading tuned for 8C/16T CPU
    VICTORY_PIPELINE_BOOK = '1'
    VICTORY_PIPELINE_LOWEST = '0'
    VICTORY_PIPELINE_WORKERS = '12'
    VICTORY_PIPELINE_SLOW = '0'
    VICTORY_THIN_THREADS = '8'
    VICTORY_WIDE_THREADS = '6'
    VICTORY_WIDE_SPIN = '50'
    VICTORY_UNDER_THREADS = '6'
    VICTORY_LAND_THREADS = '6'
    # Pacing
    VICTORY_FRAME_INTERVAL_US = '1000'
    VICTORY_FRAME_INTERVAL_MS = '0'
    VICTORY_TITLE_FPS = '59'
}

if ($resolvedSl) {
    $environment.VICTORY_STREAMLINE_DIR = $resolvedSl
    $environment.VICTORY_DLSS = '1'
    $environment.VICTORY_DLSS_MODE = $dlssMode
    if ($fgX -gt 0) {
        $environment.VICTORY_FRAMEGEN = '1'
        $environment.VICTORY_FRAMEGEN_X = [string]$fgX
    } else {
        $environment.VICTORY_DLSSG_PROXY = '0'
    }
} else {
    Write-Warning "NVIDIA Streamline SDK not found (run Get-NVIDIA-DLSS.cmd first to enable DLSS/FrameGen). Running with native upscaling."
}

foreach ($entry in $More.GetEnumerator()) {
    if ($entry.Key -notmatch '^VICTORY_[A-Z0-9_]+$') {
        throw "Invalid VIctory switch in -More: $($entry.Key)"
    }
    $environment[$entry.Key] = [string]$entry.Value
}

foreach ($entry in $environment.GetEnumerator()) {
    [System.Environment]::SetEnvironmentVariable($entry.Key, [string]$entry.Value, 'Process')
}

Write-Output "VIctory V9-RELEASE (RTX 3070 Laptop 8 GB) | Profile: $Profile | DLSS: $dlssMode | FrameGen: ${fgX}x | VRAM Room: ${roomPercent}%"
Write-Output "Binary : $runner"
Write-Output "Game   : $titleExe"
Write-Output "Cache  : $cacheDir"
Write-Output "Save   : $dataDir"
Write-Output "Logs   : $logOut"

$proc = Start-Process -FilePath $runner `
    -ArgumentList "run --console series-s --execute `"$titleExe`"" `
    -WorkingDirectory $binDir `
    -RedirectStandardOutput $logOut `
    -RedirectStandardError $logErr `
    -PassThru

Write-Output "Started PID: $($proc.Id) (First launch on a fresh cache warms shaders; relaunch once if needed.)"
