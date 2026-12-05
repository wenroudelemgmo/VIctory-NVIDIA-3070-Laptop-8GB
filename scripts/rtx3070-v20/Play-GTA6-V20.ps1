#Requires -Version 7.4
<#
    GTA VI (Xbox Series v1.0.2.1) Launcher for VIctory V20 FINAL (RTX 3070 Laptop 8 GB)
    Branch: rtx3070-v20 | Tag: v20-rtx3070-release | Core Code: bbc3cdfe2 (v20c-rtx3070 + 4-Save Live-World LLVM PGO)

    Verified V20 FINAL Highlights (Intel i7-11700T 35W + NVIDIA RTX 3070 Laptop 8 GB + Windows 10 19045):
      - True 4-Save Live-World LLVM PGO (0228 / 0450 / 2145 / 1449, ~48.4 MB profraw, ThinLTO + CGU=1) + V20-A2/B/C Stack:
        * V20-A2 (7a5180173): Fixed texture queue starvation (fresh_cursor, unclamped character baking, unthrottled catchup_active,
          VICTORY_TEXSPK_PASS_MS=24, VICTORY_HEAP_TEXTURES_PIECE_MS=12, VICTORY_POOL_SMALL=auto + APART=1, OCCLUSION_FAR=1,
          COMING_WAITS=1); cut VRAM ~1.5-1.7 GiB vs V19 (~4.66-4.98 GiB vs ~6.3-6.45 GiB), block_growth_refusals=0, no_room=0.
        * V20-B (faa054908): Full GPU shader compiler wave (VICTORY_SHADER_OPT=8191: SimplifyCFG+guard coalescing, InstCombine+known-bits
          +float Select/PHI webs, native FP16 chains, VICTORY_MOVREL_WATERFALL=1, slot_word/CBV mark_pure, wide flat loads,
          Typed/Structured SRV CSE, Effect::Lanes SIMT soundness guard) + standin_component_mapping + VICTORY_NEUTRAL_ALPHA=0
          (eliminating hair/beard/foliage white cutout flashes cleanly) + sampler_heap make_in.
        * V20-C (bbc3cdfe2): Canonicalized placed-view shapes (eliminating 16.7x VIEWS.shapes leak + RwLock contention),
          exact-name PSO NameGate, skip no-wait GPU join drains (cutting ExecuteCommandLists/fr -55% on 2145: 73.6 -> 33.1,
          -30% on 0228: 42.4 -> 29.9) + late_most=512 (0.0 settles/fr), RAM descriptor metadata shadows, lock-free RESTING
          write-watch bitset, scoped non-narrow copy barriers, and 2-thread async DSP convolution worker pool.
          Verified with 1,341/1,341 RTX 3070 D3D12 hardware unit tests + 19/19 DSP/APU tests + 547/547 policy checks.
      - Independent 6-Save Final Visual QA (V20-diag, 148 PNGs inspected across 1,638 captured frames, 0 P0 blockers):
        * 0228 (Indoor Salon): PASS — spotless steady-state GI/lighting, crisp character/sign textures, 0 flicker.
        * 0450 (Starlet Motel Daylight): PASS WITH MINOR NOTE — 0 P0/P1, 4 true 1-frame consecutive pairs rock-solid.
        * 1449 (Indoor Kitchen & Outdoor Foliage): PASS WITH MINOR NOTE — 0 P0/P1, clean volumetric sunbeam, warm wood, palms & wire mesh.
        * 2346 (Indoor Bedroom Daylight): PASS WITH MINOR NOTE — 0 P0, smooth GI (zero rings/strobe), crisp steady state.
        * 1206 (Night Glass & Close-up Character): PASS WITH MINOR NOTE — 0 P0, ZERO white hairline/beard alpha-card flashes, 0 wrong-atlas.
        * 2145 (Bright Beach & Water): PASS WITH MINOR NOTE — 0 P0, natural sky/water/foliage/face steady state.
      - 305s (5+ Min) Native 1080p Endurance on Newest Save 0228 (DLSS OFF / FG OFF / VRS OFF):
        * Steady 22.2 p50 / 22.0 mean FPS (max 24.1, thermal-soaked min 19.5; fresh warm 25.1 p50 / 26.1 max FPS),
          flat VRAM 4,711 -> 4,721 MiB (+10 MiB over 2.5 min steady, peak 4,847 / 7,250 MiB, 227 MB free in texture blocks),
          0 OOM, 0 crashes, 0 past_budget, 0 no_room, 0 first_refused, 0.0 alloc/s, 0 pipeline failures (early=2,593).

    Two-Launch Rule:
      - If you ever wipe cache-v20-final, launch once to warm PSOs/shaders, exit cleanly, then
        launch a second time for full fluency and zero late-compile hitches.

    Profiles:
      - Native1080p     (default): Series S, Native 1080p, DLSS OFF, FrameGen OFF, VRS OFF (console-retail quality).
      - Native1080pFast          : Series S, Native 1080p, DLSS OFF, FrameGen OFF, VRS Soft.
      - QualityFG2X              : Series S, DLSS Quality (720p) + RTX 30 dlssg-sm86 FG 2X (~46-58+ FPS story play).
      - SmoothFG2X               : Series S, DLSS Balanced (1096x616) + RTX 30 dlssg-sm86 FG 2X.
      - Performance              : Series S, DLSS Performance (952x536 cloud-fixed) + RTX 30 dlssg-sm86 FG 2X.
      - FG3X                     : Series S, DLSS Balanced (1096x616) + RTX 30 dlssg-sm86 FG 3X.
      - SafeV19                  : Verified one-click rollback to untouched V19 FINAL (Play-GTA6-V19.ps1).

    Strict Guarantees:
      - A:\GTA6 LEEK\GTA6.Xbox.v1.0.2.1-CYBERLEEK is strictly READ-ONLY.
      - All runtime logs, caches, saves, and temp files stay under A:\GTA TOOL\VIctory-runtime.
#>
param(
    [ValidateSet('Native1080p', 'Native1080pFast', 'QualityFG2X', 'SmoothFG2X', 'Performance', 'FG3X', 'SafeV19')]
    [string]$Profile = 'Native1080p',
    [switch]$Benchmark,
    [ValidateRange(30, 1800)]
    [int]$BenchmarkSeconds = 105,
    [string]$SaveSeedDir = ''
)

$ErrorActionPreference = 'Stop'

# One-click Safe Rollback delegates directly to untouched Play-GTA6-V19.ps1
if ($Profile -eq 'SafeV19') {
    $v19Script = Join-Path $PSScriptRoot 'Play-GTA6-V19.ps1'
    if (-not (Test-Path -LiteralPath $v19Script -PathType Leaf)) {
        throw "V19 rollback script missing: $v19Script"
    }
    $v19Args = @{ Profile = 'Native1080p' }
    if ($Benchmark) {
        $v19Args.Benchmark = $true
        $v19Args.BenchmarkSeconds = $BenchmarkSeconds
        if ($SaveSeedDir) { $v19Args.SaveSeedDir = $SaveSeedDir }
    }
    & $v19Script @v19Args
    exit $LASTEXITCODE
}

$runtime = Join-Path $PSScriptRoot 'VIctory-runtime'
$game = 'A:\GTA6 LEEK\GTA6.Xbox.v1.0.2.1-CYBERLEEK'
$titleExe = Join-Path $game 'game_scarlett_master.exe'
$streamlineDir = Join-Path $runtime 'nvidia-sdk\Streamline\bin\x64'
$fidelityfxDir = Join-Path $runtime 'fidelityfx'
$dlssgSource = Join-Path $runtime 'dlssg-sm86-0.4.2'
$temporary = Join-Path $runtime 'tmp\win_temp'
$data = Join-Path $runtime 'data'

$versionLabel = 'V20 FINAL (4-Save LLVM PGO)'
$binDir = Join-Path $runtime 'release-v20'
$cache = Join-Path $runtime 'cache-v20-final'
$runner = Join-Path $binDir 'victory.exe'
$agility = Join-Path $binDir 'D3D12\D3D12Core.dll'
$run = Join-Path $runtime ("play-v20-{0}-{1}" -f $Profile.ToLowerInvariant(), (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))

if (-not (Test-Path -LiteralPath $runner -PathType Leaf)) {
    throw "$versionLabel binary missing: $runner"
}
if (-not (Test-Path -LiteralPath $agility -PathType Leaf)) {
    throw "Agility SDK D3D12Core.dll missing beside victory.exe: $agility"
}
if (-not (Test-Path -LiteralPath $titleExe -PathType Leaf)) {
    throw "Read-only game executable missing: $titleExe"
}
if (Get-Process -Name victory, darner, whiplash-nvidia -ErrorAction SilentlyContinue) {
    throw 'A VIctory process is already running. Close it before starting a new session.'
}

New-Item -Path $run, $temporary, $cache, $data -ItemType Directory -Force | Out-Null

$useDlss = $false
$dlssMode = 'off'
$fgX = 0
$vrsMode = 'off'
$roomPercent = '92'
$softMb = '0'
$keepFreeMb = '512'
$faceHeadroomMb = '128'
$fgReserveMb = '0'
$presentSent = '0'

switch ($Profile) {
    'Native1080p'     { $useDlss = $false; $dlssMode = 'off';         $fgX = 0; $vrsMode = 'off';  $roomPercent = '92'; $softMb = '0'; $keepFreeMb = '512'; $faceHeadroomMb = '128'; $fgReserveMb = '0';   $presentSent = '0' }
    'Native1080pFast' { $useDlss = $false; $dlssMode = 'off';         $fgX = 0; $vrsMode = 'soft'; $roomPercent = '92'; $softMb = '0'; $keepFreeMb = '512'; $faceHeadroomMb = '128'; $fgReserveMb = '0';   $presentSent = '0' }
    'QualityFG2X'     { $useDlss = $true;  $dlssMode = 'quality';     $fgX = 2; $vrsMode = 'off';  $roomPercent = '92'; $softMb = '0'; $keepFreeMb = '512'; $faceHeadroomMb = '128'; $fgReserveMb = '450'; $presentSent = '1' }
    'SmoothFG2X'      { $useDlss = $true;  $dlssMode = 'balanced';    $fgX = 2; $vrsMode = 'off';  $roomPercent = '92'; $softMb = '0'; $keepFreeMb = '512'; $faceHeadroomMb = '128'; $fgReserveMb = '450'; $presentSent = '1' }
    'Performance'     { $useDlss = $true;  $dlssMode = 'performance'; $fgX = 2; $vrsMode = 'off';  $roomPercent = '92'; $softMb = '0'; $keepFreeMb = '512'; $faceHeadroomMb = '128'; $fgReserveMb = '450'; $presentSent = '1' }
    'FG3X'            { $useDlss = $true;  $dlssMode = 'balanced';    $fgX = 3; $vrsMode = 'off';  $roomPercent = '92'; $softMb = '0'; $keepFreeMb = '512'; $faceHeadroomMb = '128'; $fgReserveMb = '512'; $presentSent = '1' }
}

$environment = [ordered]@{
    TEMP = $temporary
    TMP = $temporary
    VICTORY_GAME_DIR = $game
    VICTORY_CACHE_DIR = $cache
    VICTORY_DATA_DIR = $data
    VICTORY_FIDELITYFX_DIR = $fidelityfxDir
    VICTORY_LOG = 'warn,victory_gpu::host=info,victory_gpu::host::gaps=info,victory_gpu::shadow=info,victory_gpu::compilemem=info,victory_gpu::memguard=info,victory_gpu::residency=info,victory_gpu::streamline=info,victory_gpu::pool=info,victory_gpu::resource=info,victory_gpu::draw=info,victory_gpu::ambient=info,victory_gpu::descriptor=info,victory_gpu::descriptor::host=info,victory_gpu::pipeline=info,victory_gpu::heap_twin=info,victory_gpu::askcost=info,victory_gpu::queue::behind=info,victory_gpu::texture=info,victory_gpu::vrs=info,victory_gpu::shader_cache=info,victory_gpu::dxr=info,victory_hle::modules::dstorage=info,victory_hle::modules::xmem=info,victory_hle::modules::title_free=info,victory_hle::modules::apu=info,victory_hle::modules::dsp=info,victory_hle::modules::audio=info,victory_loader::cbv_align=info,victory_loader::write_sites=info,victory_loader::rt_preset=info,victory_loader=info,victory_gpu::port=info,victory_gpu::land=info'

    # Core V20 async submission, split sender, prelude & host-buffer retention (0.0 allocators/s)
    VICTORY_THIN = '1'
    VICTORY_THIN_THREADS = '8'
    VICTORY_THIN_COALESCE = '1'
    VICTORY_THIN_BAKE = '2'
    VICTORY_ASYNC_SUBMIT = '1'
    VICTORY_SUBMIT_SPLIT = '1'
    VICTORY_JOIN_PARTS = '16'
    VICTORY_PARTS_ONE_CALL = '0'
    VICTORY_DYNAMIC_CHUNK = '256'
    VICTORY_PRELUDE_SHARED = '1'
    VICTORY_KEEP_HOST_BUFFERS = '1'
    VICTORY_FORWARD_PLACED = '1'
    VICTORY_RELAY = '2'
    VICTORY_LATE_WAIT = '3'
    VICTORY_LATE_WAIT_LISTS = '512'
    VICTORY_COMING_WAITS = '1'
    VICTORY_OCCLUSION_FAR = '1'
    VICTORY_SWEEP_AHEAD = '1'
    VICTORY_SWEEP_ASYNC = '1'
    VICTORY_SWEEP_FREE_ASIDE = '1'
    VICTORY_PRESENT_QUEUE = '0'
    VICTORY_PRESENT_SENT = $presentSent
    VICTORY_PRESENT_RELEASE = '2'
    VICTORY_RELAY_COPY = '1'
    VICTORY_FETCH_CHECK = '1'
    VICTORY_WIDE_BACK = '1'
    VICTORY_WIDE_MERGE = '1'
    VICTORY_WIDE_CHUNK = '4'
    VICTORY_WIDE_SUB = '1'
    VICTORY_WAIT_SPIN = '50'
    VICTORY_SCRATCH_ANY_SIZE = '1'
    VICTORY_UPLOAD_POOL_MB = '128'
    VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'
    VICTORY_CARD_STEPS = '2'
    VICTORY_CARD_ALL = '0'
    VICTORY_CARD_AWAKE = '0'
    VICTORY_CARD_BUFFERS_MIN_KB = '1'
    VICTORY_CARD_BUFFERS_MB = '1536'
    VICTORY_CARD_LARGE_RESERVE_MB = '256'
    VICTORY_CARD_WINDOWS_MB = '512'
    VICTORY_CARD_WINDOWS_IDLE_MS = '30000'
    VICTORY_CARD_WINDOWS_LATE = '0'
    VICTORY_CARD_WINDOWS_PERCENT = '90'
    VICTORY_WINDOWS_BAR_MB = '0'
    VICTORY_CARD_CPU_FILE = '1'
    VICTORY_CARD_LAZY_STAGING = '0'
    VICTORY_WC_BAR = '1'
    VICTORY_LAZY_COMPARE_MB = '64'
    VICTORY_LAZY_NARROW = '1'
    VICTORY_INDIRECT_WINDOW = '1'
    VICTORY_INDIRECT_BATCH = '2'
    VICTORY_UPLOAD_AHEAD = '1'
    VICTORY_SHOW_AFTER = '1'
    VICTORY_MAP_THREADS = '1'
    VICTORY_TEXSPK_PASS_MS = '24'
    VICTORY_HEAP_TEXTURES_PIECE_MS = '12'
    VICTORY_PASSES_HOT = '1'
    VICTORY_HELPER_PRIORITY = '1'
    VICTORY_WC_NO_BACK = '1'
    VICTORY_WC_NO_BACK_MIN_KB = '1024'
    VICTORY_UNIFIED_BACK = 'wc,coherent,cpu-only,unknown'
    VICTORY_WC_PIECES = '2'
    VICTORY_WC_NO_BACK_PC = '1'
    VICTORY_WC_NO_BACK_MIN_BYTES = '1024'
    VICTORY_UNIFIED_ALIAS = '1'
    VICTORY_GPU_RO_SKIP = '1'
    VICTORY_SHADOW_BARRIERS = '0'
    VICTORY_NARROW_BARRIERS = '1'
    VICTORY_GPU_DETILE = '1'
    VICTORY_PLACED_CONSTANTS = '1'
    VICTORY_BURY_ASIDE = '1'
    VICTORY_BURY_LAG = '64'
    VICTORY_LANDED_LAG = '0'
    VICTORY_LAND_SKIP = '1'
    VICTORY_LAND_BATCH = '0'
    VICTORY_LAND_CAPTURE = '1'
    VICTORY_LAND_REST_MS = '50'
    VICTORY_DYNAMIC_WAIT = '1'
    VICTORY_TEXBACK_ASYNC = '1'
    VICTORY_DYNAMIC_SMALL_HIGH = '1'
    VICTORY_SOFT_VIEWS = 'copies'
    VICTORY_ASK_FIRST = '1'
    VICTORY_WATCH_UNLOCKED_PROTECT = '1'
    VICTORY_GUARDS_LOCKFREE = '1'
    VICTORY_GUARD_BATCH = '1'
    VICTORY_SETTLE_UNLOCKED = '1'
    VICTORY_FLUSH_SIFT = '1'
    VICTORY_FRONT_SIFT = '1'
    VICTORY_MEMORY_NO_WAIT = '1'
    VICTORY_ROOT_SAME = '1'
    VICTORY_ALIAS_DIRECT = '1'
    VICTORY_TEXTURE_LOOK_ONCE = '1'
    VICTORY_TEXTURE_READ_AHEAD = '1'
    VICTORY_STAGING_NO_ZERO = '1'
    VICTORY_SEND_COPIED_FIND = '1'
    VICTORY_FILES_BUFFERED = '1'
    VICTORY_ALIAS_TARGETS = '0'
    VICTORY_LAZY_LAND = '0'
    VICTORY_LAZY_FETCH = '0'
    VICTORY_HEAP_SYNC_FIRST = '1'
    VICTORY_SYNC_IN_PLACE = '1'
    VICTORY_SPANS_QUICK = '1'
    VICTORY_SYNC_FINE = '1'
    VICTORY_HEAP_SYNC_AT_SUBMIT = '1'
    VICTORY_HEAP_SWEEP_SPACED = '0'
    VICTORY_SUBMIT_DIRTY_PAGES = '1'

    # Verified V20 CPU/GPU/Shader/Audio/Streaming wins (6-save Final Visual QA PASS)
    VICTORY_OFF_LINE = '1'
    VICTORY_UAV_FOLD = '1'
    VICTORY_LDS_BATCH = '1'
    VICTORY_LDS_LOCKSTEP = '1'
    VICTORY_WAIT_SHARE = '1'
    VICTORY_QUIET_WAITS = '0'
    VICTORY_MESH_AMPLIFY = '0'
    VICTORY_QUIET_BACK = '1'
    VICTORY_SECTION_MB = '0'
    VICTORY_QUICK_FIND_WINDOWS = '1'
    VICTORY_PLACED_SHARDS = '1'
    VICTORY_PLACED_SEEN = '1'
    VICTORY_VIEWS_SHARDED = '1'
    VICTORY_SHADOW_SHARDED = '1'
    VICTORY_INDEX_HEAP_SPANS = '1'
    VICTORY_PAGE_ASK = '1'
    VICTORY_RESIDENCY_HIGH = '1'
    VICTORY_RESIDENCY_PRIORITY = '1'
    VICTORY_COMPILE_MEMORY = '0'
    VICTORY_TABLE_SAME = '1'
    VICTORY_HOIST_LOADS = '1'
    VICTORY_BASE_REUSE = '1'
    VICTORY_FAULT_NOTE_ONCE = '1'
    VICTORY_WATER_ALL_WRITE = '1'
    VICTORY_WATER_LOCAL_PLAIN = '1'
    VICTORY_CARD_BATCH = '1'
    VICTORY_STEPS_GATHER = '1'
    VICTORY_REFRESH_GATHER = '1'
    VICTORY_UNDER_FUSED = '1'
    VICTORY_DUE_INDEX = '1'
    VICTORY_TAKE_BLOCKS = '1'
    VICTORY_PLACED_TITLE = '1'
    VICTORY_FILL_TITLE = '2'
    VICTORY_STATE_CACHE = '1'
    VICTORY_HEAP_SKIP = '1'
    VICTORY_HEAP_CACHE = '1'
    VICTORY_COMING_AT_SUBMIT = '1'
    VICTORY_NOT_ZEROED = '1'
    VICTORY_SEND_PREWARM = '1'
    VICTORY_QUEUE_HIGH = '1'
    VICTORY_GPU_PRIO = 'high'
    VICTORY_RAW_KEYS = '1'
    VICTORY_STORE_BESIDE = '1'
    VICTORY_COPY_BESIDE = '1'
    VICTORY_VRS = $vrsMode
    VICTORY_HEAP_WINDOWS_USED = '1'
    VICTORY_EARLY_YIELD = '1'
    VICTORY_TITLE_PRIORITY_MOST = '1'
    VICTORY_TITLE_PRIORITY_MAX = '0'
    VICTORY_TITLE_AFFINITY = 'free'
    VICTORY_APU_PRIORITY = '1'
    VICTORY_XMA_PRIORITY = '2'
    VICTORY_DSP_ASYNC = '1'
    VICTORY_DSP_THREADS = '2'
    VICTORY_DS_HOLD = '1'
    VICTORY_DSTORAGE_CACHE = '1'
    VICTORY_DSTORAGE_CACHE_MB = '1024'
    VICTORY_BVH_STUB = '1'
    VICTORY_SPARE_BLOCKS = '4'
    VICTORY_SPARE_WARM_MB = '128'
    VICTORY_COMPARE_ON_SENDER = '1'
    VICTORY_GROUP_WAITS = 'ended'
    VICTORY_RANGE_MEMO = '1'
    VICTORY_MAP_ONCE = '1'
    VICTORY_UNIFORM_LOADS = '1'
    VICTORY_SHOW_UPLOADED = '1'
    VICTORY_THIN_UPLOAD_ORDER = '1'
    VICTORY_MERGE_PARTS = '0'
    VICTORY_COPY_FILTER = '1'
    VICTORY_CARD_POOL = '1'
    VICTORY_PARTIAL_WRITTEN = '1'
    VICTORY_TITLE_SPANS = '1'
    VICTORY_HEAP_TWIN = '1'
    VICTORY_CBV_ALIGN = '0'
    VICTORY_WRITE_SITES = 'auto'
    VICTORY_NONCOHERENT_NO_BACK = '1'
    VICTORY_ASK_JOIN_COST = '1'
    VICTORY_ALIAS_SHARE = '1'
    VICTORY_TITLE_FREE = '1'
    VICTORY_LEGACY_MUL = 'data'
    VICTORY_EXACT64 = '1'
    VICTORY_WAVE_RETIRE = '0'
    VICTORY_LIST_LAZY = '1'
    VICTORY_FFX_RENDER_ALIGN = '8'
    VICTORY_STAND_EARLY = '1'
    VICTORY_KEEP_GPU_WRITTEN = '1'
    VICTORY_MESH_ONE_DIM = '1'
    VICTORY_OPT_INTERP_LIVE = '1'
    VICTORY_LONG_FRAMES = '0'

    # 8 GB RTX 3070 texture streaming pool (V20: ~4.7-5.0 GiB steady, 0 refusals, KEEP_SHOWN=checked)
    VICTORY_TEXTURE_POOL = '1'
    VICTORY_POOL_GATE = '1'
    VICTORY_POOL_BLOCK_MB = '16'
    VICTORY_TEXTURE_BLOCK_MB = '16'
    VICTORY_POOL_REST_MS = '1500'
    VICTORY_POOL_FIT = 'best'
    VICTORY_EVICT_ORDER = 'block'
    VICTORY_RIPE_BLOCKS = '0'
    VICTORY_LEVELS_ON_DEMAND = '0'
    VICTORY_POOL_SMALL = 'auto'
    VICTORY_POOL_SMALL_APART = '1'
    VICTORY_TABLED_REREAD = '1'
    VICTORY_QUEUE_HOST_TEXTURES = '0'
    VICTORY_PRELUDE_UPLOADS = '1'
    VICTORY_PRELUDE_RECHECK = '1'
    VICTORY_SHOW_NEW_LATER = '0'
    VICTORY_KEEP_SHOWN = 'checked'
    VICTORY_TEXTURE_NO_WAIT = '0'
    VICTORY_TEXTURE_CATCHUP = '1'
    VICTORY_TEXTURE_STAGE_MS = '24'
    VICTORY_TEXTURE_HASH_BACKOFF = '1'
    VICTORY_TEXTURE_COMPACT = '1'
    VICTORY_RELEASE_STALE_SLOTS = '1'
    VICTORY_SHARED_PRESSURE = '1'
    VICTORY_COPY_THROUGH = '1'
    VICTORY_PARTLY_CLAMP = '1'
    VICTORY_TEX_PARK = '0'
    VICTORY_FILL_FREE_PIECES = '1'
    VICTORY_COMPACT_SPARSE = '1'
    VICTORY_DEAD_RT_FAST = '1'
    VICTORY_TEXTURE_SAFE_SHOW = '1'
    VICTORY_ANTI_FLICKER = '1'
    VICTORY_QUEUE_SNAPSHOT = '1'
    VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS = '6000'
    VICTORY_SLOT_EVICT = '0'
    VICTORY_SAMPLED_MARKS = '0'
    VICTORY_SAMPLED_EVICT = '0'
    VICTORY_ALLOCATOR_TRIM = '1'
    VICTORY_BUDGET_PACK = '1'
    VICTORY_WATCH_LARGE_XMEM = '0'
    VICTORY_WAIT_RESIDENT = 'textures'
    VICTORY_TEXTURE_SOFT_MB = $softMb
    VICTORY_TEXTURE_ROOM_PERCENT = $roomPercent
    VICTORY_TEXTURE_KEEP_FREE_MB = $keepFreeMb
    VICTORY_FACE_HEADROOM_MB = $faceHeadroomMb

    # V20-B full shader compiler wave & clean console-retail lighting (NO aggressive RT/ray-binning skips!)
    VICTORY_SHADER_OPT = '8191'
    VICTORY_MOVREL_WATERFALL = '1'
    VICTORY_NATIVE_FP16 = '1'
    VICTORY_FAST_MATH = '1'
    VICTORY_KILL_QUADS = '1'
    VICTORY_PIPELINE_COMPUTE_WAIT = '1'
    VICTORY_PIPELINE_COMPUTE_WAIT_MS = '250'
    VICTORY_SCREEN_WAIT_MS = '250'
    VICTORY_PIPELINE_WAIT_ALL = '0'
    VICTORY_PIPELINE_PIECES = '0'
    VICTORY_PIPELINE_BOOK = '1'
    VICTORY_PIPELINE_WORKERS = '4'
    VICTORY_PIPELINE_NOW_FIRST = '1'
    VICTORY_PIPELINE_MOST_DROPPED = '1'
    VICTORY_PIPELINE_QUICK_FIRST = '1'
    VICTORY_MEMORY_FLOOR_MB = '0'
    VICTORY_LIBRARY_SAVE_MADE = '250'
    VICTORY_LIBRARY_SAVE_BUSY_S = '30'
    VICTORY_SAMPLER_ORDER = '1'
    VICTORY_LEAVE_OUT = '02384a60fda6f2d0,731a39171b568298'
    VICTORY_SKIP_PIPELINES = '02384a60fda6f2d0,731a39171b568298'
    VICTORY_WATER_LIGHT = '1'
    VICTORY_BVH_MISS = '1'
    VICTORY_NAN_SCRUB = '1'
    VICTORY_NAN_SCRUB_INF = '1'
    VICTORY_NAN_SCRUB_STORE_INF = '1'
    VICTORY_NAN_EXACT = '1'
    VICTORY_EARLY_DEPTH = '1'
    VICTORY_GRAY_WAITING = '1'
    VICTORY_NEUTRAL_ALPHA = '0'
    VICTORY_AMBIENT = '0.85'
    VICTORY_AMBIENT_AIR = '1.5'
    VICTORY_AMBIENT_SPECULAR = '1'
    VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH = '1'
    VICTORY_AMBIENT_CLEAN = '0'
    VICTORY_AMBIENT_DESPIKE = '1'
    VICTORY_AMBIENT_FLOOR = '0.6,0.25,8.0'
    VICTORY_AMBIENT_FILTER = '2'
    VICTORY_REFLECT_MOST = '0.5'
    VICTORY_AMBIENT_ALPHA = '1'
    VICTORY_AMBIENT_MEMORY = '0'
    VICTORY_AMBIENT_PROBE_OUTLIERS = '0'
    VICTORY_AMBIENT_CHROMA_SCRUB = '0'
    VICTORY_AMBIENT_SETTLE = '250,3,0.35'
    VICTORY_AMBIENT_LEAN = '4'
    VICTORY_AMBIENT_ASIDE = '1'
    VICTORY_TEARING = '1'
    VICTORY_LOW_VOLUMETRIC = '0'
    VICTORY_RT_PRESET = 'nort'
    VICTORY_HW_RT = '0'
    VICTORY_BVH_BUILDER = '0'
    VICTORY_RT_SKIP_DEAD = '0'
    VICTORY_RT_SKIP_SKIN_HAIR = '0'
    VICTORY_RT_SKIP_BVH_ONLY = '0'
    VICTORY_SKIP_RT_TRACE = '0'
    VICTORY_RT_SKIP_GATHER_COPY = '0'
    VICTORY_PORT_CONSTANTS = '0'
    VICTORY_PORT_L0 = '0'
    VICTORY_CARD_METER = '0'
}

if ([int]$fgReserveMb -gt 0) {
    $environment.VICTORY_FRAMEGEN_RESERVE_MB = $fgReserveMb
}

if ($useDlss -and (Test-Path -LiteralPath (Join-Path $streamlineDir 'sl.interposer.dll') -PathType Leaf)) {
    $environment.VICTORY_STREAMLINE_DIR = $streamlineDir
    $environment.VICTORY_DLSS = '1'
    $environment.VICTORY_DLSS_MODE = $dlssMode
    if ($fgX -gt 0) {
        $environment.VICTORY_FRAMEGEN = '1'
        $environment.VICTORY_FRAMEGEN_X = [string]$fgX
        $environment.VICTORY_DLSSG_PROXY = '1'
    } else {
        $environment.VICTORY_FRAMEGEN = '0'
        $environment.VICTORY_DLSSG_PROXY = '0'
    }
} else {
    $environment.VICTORY_DLSS = '0'
    $environment.VICTORY_FRAMEGEN = '0'
    $environment.VICTORY_DLSSG_PROXY = '0'
}

# Manage RTX 30 series Ampere DLSS-G proxy (dlssg-sm86-0.4.2: version.dll + dlssg_sm86.ini + dlssg_sm86\)
$proxyDll = Join-Path $binDir 'version.dll'
$proxyIni = Join-Path $binDir 'dlssg_sm86.ini'
$proxyDir = Join-Path $binDir 'dlssg_sm86'
$proxyBackend = Join-Path $proxyDir 'backend\sm86_backend.dll'
$proxyKernels = Join-Path $proxyDir 'kernels\fg_kernels.dll'
$proxyRuntime = Join-Path $proxyDir 'runtime\nvngx_dlssg.dll'

function Set-DlssgIni([string]$iniPath, [int]$enabled, [int]$logLevel) {
    $content = @"
[General]
Enabled=$enabled

[FrameGeneration]
Engine=DLSS
MaxGeneratedFrames=3

[DLSSG]
Optimized=1
Preset=A

[Logging]
Level=$logLevel
Directory=dlssg_sm86\logs

[Runtime]
Mode=Bundled

[SuperResolution]
Mode=Off
"@
    Set-Content -LiteralPath $iniPath -Value $content -Encoding Ascii
}

if ($fgX -gt 0) {
    if (Test-Path -LiteralPath $dlssgSource -PathType Container) {
        $srcDll = Join-Path $dlssgSource 'version.dll'
        if (-not (Test-Path -LiteralPath $proxyDll -PathType Leaf) -and (Test-Path -LiteralPath $srcDll -PathType Leaf)) {
            Copy-Item -LiteralPath $srcDll -Destination $proxyDll -Force
        }
        $srcSubdir = Join-Path $dlssgSource 'dlssg_sm86'
        if ((-not (Test-Path -LiteralPath $proxyBackend -PathType Leaf) -or
             -not (Test-Path -LiteralPath $proxyKernels -PathType Leaf) -or
             -not (Test-Path -LiteralPath $proxyRuntime -PathType Leaf)) -and
            (Test-Path -LiteralPath $srcSubdir -PathType Container)) {
            Copy-Item -LiteralPath $srcSubdir -Destination $binDir -Recurse -Force
        }
    }
    if (-not (Test-Path -LiteralPath $proxyDll -PathType Leaf)) {
        Write-Warning "RTX 30 series DLSS-G proxy missing: $proxyDll (expected from $dlssgSource). DLSS FrameGen will be refused on RTX 30."
    } else {
        Set-DlssgIni -iniPath $proxyIni -enabled 1 -logLevel 2
    }
} elseif (Test-Path -LiteralPath $proxyDll -PathType Leaf) {
    Set-DlssgIni -iniPath $proxyIni -enabled 0 -logLevel 1
}

if ($Benchmark) {
    $environment.VICTORY_DATA_DIR = Join-Path $run 'data'
    $benchmarkTitle = Join-Path $environment.VICTORY_DATA_DIR '7952987A'
    New-Item -Path $benchmarkTitle -ItemType Directory -Force | Out-Null
    $seedRoot = if ($SaveSeedDir) { $SaveSeedDir } else { Join-Path $runtime 'save-backup-20261205-0228\7952987A' }
    foreach ($folder in @('saves', 'storage')) {
        $seed = Join-Path $seedRoot $folder
        if (Test-Path -LiteralPath $seed -PathType Container) {
            Copy-Item -LiteralPath $seed -Destination $benchmarkTitle -Recurse -Force
        }
    }
    $environment.VICTORY_KEYS = '18:Enter,24:Enter,31:Enter,38:Enter,48:Enter,60:Enter,75:Enter'
}

$plain = @{}
foreach ($k in $environment.Keys) { $plain[$k] = [string]$environment[$k] }
$environment | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $run 'env.json')

$stdoutLog = Join-Path $run 'stdout.log'
$stderrLog = Join-Path $run 'stderr.log'
$windowStyle = if ($Benchmark) { 'Minimized' } else { 'Normal' }
$proc = Start-Process -FilePath $runner -ArgumentList "run --console series-s --execute `"$titleExe`"" `
    -WorkingDirectory $binDir -Environment $plain `
    -RedirectStandardOutput $stdoutLog `
    -RedirectStandardError $stderrLog `
    -WindowStyle $windowStyle -PassThru

Write-Output "VIctory $versionLabel | Profile: $Profile | DLSS: $dlssMode | FrameGen: ${fgX}x | VRS: $vrsMode | SHADER_OPT: 8191 | NEUTRAL_ALPHA: 0 | DSP_ASYNC: 2t | Room: ${roomPercent}% | KeepFree: ${keepFreeMb}MB | FGReserve: ${fgReserveMb}MB | PID: $($proc.Id)"
Write-Output "Binary: $runner | Cache: $cache | Save: $($environment.VICTORY_DATA_DIR) | Logs: $run"

if ($Benchmark) {
    try {
        if ($proc.WaitForExit($BenchmarkSeconds * 1000)) {
            Write-Output "Game exited early during benchmark: code=$($proc.ExitCode)"
            exit $proc.ExitCode
        }
        Write-Output "Benchmark smoke reached ${BenchmarkSeconds}s cleanly."
    } finally {
        if (-not $proc.HasExited) {
            try { $null = $proc.CloseMainWindow() } catch { }
            if (-not $proc.WaitForExit(5000)) {
                try { Stop-Process -Id $proc.Id -Force -ErrorAction Stop } catch { }
            }
            try { $proc.WaitForExit(5000) | Out-Null } catch { }
        }
        $left = @(Get-Process -Name victory, darner, whiplash-nvidia -ErrorAction SilentlyContinue)
        if ($left.Count -gt 0) {
            $left | ForEach-Object { try { Stop-Process -Id $_.Id -Force -ErrorAction Stop } catch { } }
            Start-Sleep -Milliseconds 1000
            $left = @(Get-Process -Name victory, darner, whiplash-nvidia -ErrorAction SilentlyContinue)
        }
        if ($fgX -gt 0 -and (Test-Path -LiteralPath $proxyDll -PathType Leaf)) {
            Set-DlssgIni -iniPath $proxyIni -enabled 0 -logLevel 1
            Write-Output "DLSSG_INI_RESET=Enabled=0"
        }
        if ($left.Count -gt 0) { throw "victory.exe still running: $($left.Id -join ',')" }
        Write-Output "VICTORY_PROCS=0"
    }

    if (Test-Path -LiteralPath $stderrLog -PathType Leaf) {
        $text = Get-Content -LiteralPath $stderrLog -Raw
        $oom = ([regex]::Matches($text, 'E_OUTOFMEMORY|0x8007000E')).Count
        $crashes = ([regex]::Matches($text, 'unhandled exception|0x887A0005|0x887A0006|0x80070057')).Count
        $pastBudget = ([regex]::Matches($text, 'past budget|past its budget')).Count
        $noRoom = ([regex]::Matches($text, 'no room')).Count
        Write-Output "BENCH_HEALTH oom=$oom crashes=$crashes past_budget=$pastBudget no_room=$noRoom"
        Select-String -LiteralPath $stderrLog -Pattern 'rt preset|streamline|frame generation|DLSS|audio DSP: convolution|pipeline failures|ms/frame|host command allocators' | Select-Object -Last 14 | ForEach-Object { Write-Output ("  LOG: " + $_.Line) }
    }
}
