//! Verified RAGE 9 engine-level graphics quality controls for
//! `game_scarlett_master.exe` (build `1.0.2.1`, Xbox Series X|S).
//!
//! Ported conceptually from `HSgod/ps5-fpsunlocker-gta6` (`low_shadows` and
//! `low_volumetric`), with every RVA and expected byte sequence independently
//! disassembled and verified against `game_scarlett_master.exe` (`1.0.2.1`):
//!
//! - **`VICTORY_LOW_SHADOWS`** (`0`/unset = stock, `1`/`1280`/`low` = 1280 px
//!   shadow atlas tier [PS5 `low_shadows=1` match], `2`/`1024`/`ultra` = 1024 px
//!   engine default fallback, `1536`/`med` = tier 0, `2048`/`high` = tier 2):
//!   Patches the central `GetShadowMapResolution(out, tier, half_flag, ...)`
//!   helper at `+0x1ce8bb0` (which indexes the `u32[4]` tier table at
//!   `+0x63deff8`: `[1536, 1280, 2048, 4096]`). All four engine callers
//!   (`+0xcc38e6` primary shadow atlas, `+0xcc39e2` secondary half-res atlas,
//!   `+0x5a40f85`, and `CSettingsManager::ApplySettings -> +0x5ad0aae` which
//!   computes `1024.0f / shadow_res` into `+0x84ddbc0`) call `+0x1ce8bb0`, so
//!   patching it once keeps both render-target sizes and shader texel scales
//!   synchronized.
//!
//! - **`VICTORY_LOW_VOLUMETRIC`** (`0`/unset = stock, `1` = 128 px / 7 mips
//!   [PS5 `low_volumetric=1` match]):
//!   Patches the volumetric / reflection map setter at `+0x1c9bea0` (called
//!   from `CSettingsManager::ApplySettings` at `+0x2243605 -> +0x599c810 ->
//!   +0x1c9bea0`). Clearing its `setg al` (`0f 9f c0` -> `90 90 90`) leaves
//!   `eax = 0`, fixing the map resolution (`+0x8551628`) to `128 << 0 = 128`
//!   and mip count (`+0x855162c`) to `7 + 0 = 7` (instead of `256` / `8`).
//!
//! Each setting is OFF by default, compared byte-for-byte before writing, and
//! publishes its outcome in `VICTORY_ENGINE_STATUS_<NAME>` (`Done` / `Differs`
//! / `Failed`) so the F1 menu can report honest status.

use crate::site_patch::{Change, Patched, Site};

/// Shadow map resolution override requested via `VICTORY_LOW_SHADOWS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowPreset {
    /// Custom micro-low (`512` px, `512x2048` 4-cascade atlas): 4x fewer shadow pixels for 8 GB GPUs.
    Micro512,
    /// Custom micro-low (`768` px, `768x3072` 4-cascade atlas): 1.78x fewer shadow pixels than 1024.
    Micro768,
    /// Tier 1 (`1280` px, `1280x5120` 4-cascade atlas): exact PS5 `low_shadows=1`.
    Low1280,
    /// Engine fallback (`1024` px, `1024x4096` 4-cascade atlas): smallest native size.
    UltraLow1024,
    /// Tier 0 (`1536` px).
    Med1536,
    /// Tier 2 (`2048` px).
    High2048,
}

impl ShadowPreset {
    pub fn parse(spec: &str) -> Option<Self> {
        match spec.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "off" | "stock" => None,
            "512" | "micro" => Some(Self::Micro512),
            "768" => Some(Self::Micro768),
            "1" | "low" | "1280" => Some(Self::Low1280),
            "2" | "ultra" | "ultralow" | "1024" => Some(Self::UltraLow1024),
            "med" | "medium" | "1536" => Some(Self::Med1536),
            "high" | "2048" => Some(Self::High2048),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Micro512 => "512px (8 GB micro-low)",
            Self::Micro768 => "768px (8 GB low)",
            Self::Low1280 => "1280px (tier 1)",
            Self::UltraLow1024 => "1024px (ultra-low)",
            Self::Med1536 => "1536px (tier 0)",
            Self::High2048 => "2048px (tier 2)",
        }
    }
}

/// Reads `VICTORY_LOW_SHADOWS`. `None` if unset, `0`, or unrecognized (logged).
pub fn asked_low_shadows() -> Option<ShadowPreset> {
    let spec = std::env::var("VICTORY_LOW_SHADOWS").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let preset = ShadowPreset::parse(trimmed);
    if preset.is_none() {
        eprintln!("VIctory: VICTORY_LOW_SHADOWS={spec}: expected 0 (stock), 1/1280 (low), 2/1024 (ultra-low), 1536, or 2048");
    }
    preset
}

/// Reads `VICTORY_LOW_VOLUMETRIC` (`1` = force 128 px / 7 mips).
pub fn asked_low_volumetric() -> bool {
    std::env::var("VICTORY_LOW_VOLUMETRIC")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "low" | "128"))
}

/// Parses `VICTORY_LOD_SCALE` (`0.05..=1.0`, stock Series S = `0.50`, Series X = `0.75`).
pub fn parse_lod_scale(spec: &str) -> Option<f32> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") || s == "0" {
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "low" => Some(0.25),
        "med" | "medium" => Some(0.35),
        "high" => Some(0.50),
        _ => s.parse::<f32>().ok().filter(|v| v.is_finite() && (0.05..=1.0).contains(v)),
    }
}

/// Reads `VICTORY_LOD_SCALE` (`0.05..=1.0`, `low`/`med`/`high`, or `0`/`off`/`stock`).
pub fn asked_lod_scale() -> Option<f32> {
    let spec = std::env::var("VICTORY_LOD_SCALE").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let val = parse_lod_scale(trimmed);
    if val.is_none() {
        eprintln!("VIctory: VICTORY_LOD_SCALE={spec}: expected 0/stock, low (0.25), med (0.35), or float 0.05..=1.0");
    }
    val
}

/// Parses `VICTORY_SMALL_CULL` (`0.25..=16.0`, stock = `1.0`; higher culls tiny distant objects).
pub fn parse_small_cull(spec: &str) -> Option<f32> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") || s == "0" {
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "med" | "medium" => Some(2.0),
        "high" | "perf" => Some(3.0),
        "max" | "ultra" => Some(4.5),
        _ => s.parse::<f32>().ok().filter(|v| v.is_finite() && (0.25..=16.0).contains(v)),
    }
}

/// Reads `VICTORY_SMALL_CULL` (`0.25..=16.0`, `med`/`high`/`max`, or `0`/`off`/`stock`).
pub fn asked_small_cull() -> Option<f32> {
    let spec = std::env::var("VICTORY_SMALL_CULL").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let val = parse_small_cull(trimmed);
    if val.is_none() {
        eprintln!("VIctory: VICTORY_SMALL_CULL={spec}: expected 0/stock, med (2.0), high (3.0), max (4.5), or float 0.25..=16.0");
    }
    val
}

/// Parses `VICTORY_VEHICLE_LOD_BIAS` (`-2.0..=4.0`, stock = `0.0`).
pub fn parse_vehicle_lod_bias(spec: &str) -> Option<f32> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") || s == "0" {
        return None;
    }
    s.parse::<f32>().ok().filter(|v| v.is_finite() && (-2.0..=4.0).contains(v))
}

/// Reads `VICTORY_VEHICLE_LOD_BIAS` (`-2.0..=4.0` or `0`/`off`/`stock`).
pub fn asked_vehicle_lod_bias() -> Option<f32> {
    let spec = std::env::var("VICTORY_VEHICLE_LOD_BIAS").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let val = parse_vehicle_lod_bias(trimmed);
    if val.is_none() {
        eprintln!("VIctory: VICTORY_VEHICLE_LOD_BIAS={spec}: expected 0/stock or float -2.0..=4.0");
    }
    val
}

/// Parses a RAGE 9 quality tier (`enum.0xaae5818c`: `0=Low, 1=Medium, 2=High, 3=Ultra`).
pub fn parse_quality_tier(spec: &str) -> Option<u32> {
    match spec.trim().to_ascii_lowercase().as_str() {
        "0" | "low" => Some(0),
        "1" | "med" | "medium" => Some(1),
        "2" | "high" => Some(2),
        "3" | "ultra" => Some(3),
        _ => None,
    }
}

/// Reads `VICTORY_VOLUMETRIC_QUALITY` (`0`/`low`, `1`/`med`, `2`/`high`, `3`/`ultra`; unset/`stock`/`off` = untouched).
pub fn asked_volumetric_quality() -> Option<u32> {
    let spec = std::env::var("VICTORY_VOLUMETRIC_QUALITY").ok()?;
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") {
        return None;
    }
    parse_quality_tier(s)
}

/// Reads `VICTORY_TREE_QUALITY` (`low`/`0`, `med`/`1`, `high`/`2`, `ultra`/`3`; unset/`stock`/`off` = untouched).
pub fn asked_tree_quality() -> Option<u32> {
    let spec = std::env::var("VICTORY_TREE_QUALITY").ok()?;
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") {
        return None;
    }
    parse_quality_tier(s)
}

/// Reads `VICTORY_TREE_TESS` (`0`/`off` = force `treeTessellationEnabled = false`).
pub fn asked_disable_tree_tess() -> bool {
    std::env::var("VICTORY_TREE_TESS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
}

/// Reads `VICTORY_GRASS_SHADOWS` (`0`/`off`/`low` = force `shadowGrassShadows = Low (0)`).
pub fn asked_disable_grass_shadows() -> bool {
    std::env::var("VICTORY_GRASS_SHADOWS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "low" | "false"))
}

/// Reads `VICTORY_SHADOW_EXTRAS` (`0`/`off` = disable `shadowAlphaTintedShadows` & `shadowParticleShadows`).
pub fn asked_disable_shadow_extras() -> bool {
    std::env::var("VICTORY_SHADOW_EXTRAS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
}

/// Reads `VICTORY_TESS_LOW` (`1`/`on`/`low` = force `tessellation = Low (0)` & `deepsurfaceQuality = Low (0)`).
pub fn asked_tess_low() -> bool {
    std::env::var("VICTORY_TESS_LOW")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "low" | "true"))
}

/// Reads `VICTORY_SHADOW_DIST` (`0`/`min`/`low`/`off` = forces minimum extended shadow
/// distance `[rsi+0x1c4]` and shrinks all 4 shadow cascade distances `[rsi+0xbc]`).
pub fn asked_min_shadow_dist() -> bool {
    std::env::var("VICTORY_SHADOW_DIST")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "min" | "low" | "off"))
}

/// Reads `VICTORY_FOLIAGE_TIER` (`0`/`low`/`off` = forces `[rsi+0x180] = 0` into
/// `sub_145EB78D0`, lowering secondary foliage/tree distance float table tier).
pub fn asked_low_foliage_tier() -> bool {
    std::env::var("VICTORY_FOLIAGE_TIER")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "low" | "off"))
}

/// Reads `VICTORY_ITER_TIER` (`0`/`low`/`off` = forces `[rsi+0x60]=0, [rsi+0xd0]=0` into
/// `sub_1459D8FC0`, cutting iteration-count tier from 100-120 to 40 and 8-10 to 6).
pub fn asked_low_iter_tier() -> bool {
    std::env::var("VICTORY_ITER_TIER")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "low" | "off"))
}

/// Parses `VICTORY_STREAM_POOL_MB` (`1536..=3968` MiB, rounded to 16 MiB; stock Series S = `3977` MiB).
pub fn parse_stream_pool_mb(spec: &str) -> Option<u32> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") || s == "0" {
        return None;
    }
    let mb = s.parse::<u32>().ok()?;
    if !(1536..=3968).contains(&mb) {
        return None;
    }
    Some(mb & !15)
}

/// Reads `VICTORY_STREAM_POOL_MB` (Series S physical streaming pool budget in MiB, `1536..=3968`).
pub fn asked_stream_pool_mb() -> Option<u32> {
    let spec = std::env::var("VICTORY_STREAM_POOL_MB").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let val = parse_stream_pool_mb(trimmed);
    if val.is_none() {
        eprintln!("VIctory: VICTORY_STREAM_POOL_MB={spec}: expected 0/stock or MiB 1536..=3968");
    }
    val
}

/// Parses `VICTORY_WORLD_DIST_SCALE` (`0.20..=1.0`, stock = `1.0`; scales all 3 squared world LOD distances).
pub fn parse_world_dist_scale(spec: &str) -> Option<f32> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") || s == "0" || s == "1" || s == "1.0" {
        return None;
    }
    s.parse::<f32>().ok().filter(|v| v.is_finite() && (0.20..1.0).contains(v))
}

/// Reads `VICTORY_WORLD_DIST_SCALE` (`0.20..1.0`, scales `sub_144FD0680` LOD0/LOD1/LOD2 squared distances).
pub fn asked_world_dist_scale() -> Option<f32> {
    let spec = std::env::var("VICTORY_WORLD_DIST_SCALE").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed == "1" || trimmed == "1.0" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let val = parse_world_dist_scale(trimmed);
    if val.is_none() {
        eprintln!("VIctory: VICTORY_WORLD_DIST_SCALE={spec}: expected 0/1/stock or float 0.20..1.0");
    }
    val
}

/// Parses `VICTORY_SHADOW_CASCADES` (`1..=3`, stock = `4`).
pub fn parse_shadow_cascades(spec: &str) -> Option<u32> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") || s == "0" || s == "4" {
        return None;
    }
    s.parse::<u32>().ok().filter(|&v| (1..=3).contains(&v))
}

/// Reads `VICTORY_SHADOW_CASCADES` (`1..=3`, caps active shadow cascades vs stock `4`).
pub fn asked_shadow_cascades() -> Option<u32> {
    let spec = std::env::var("VICTORY_SHADOW_CASCADES").ok()?;
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed == "4" || trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("stock") {
        return None;
    }
    let val = parse_shadow_cascades(trimmed);
    if val.is_none() {
        eprintln!("VIctory: VICTORY_SHADOW_CASCADES={spec}: expected 0/4/stock or 1..=3");
    }
    val
}

/// Reads `VICTORY_RT_POOL_LOW` (`1`/`on`/`low` = forces native BVH/RT pool tier `0` in `sub_1456F6CC0`).
pub fn asked_rt_pool_low() -> bool {
    std::env::var("VICTORY_RT_POOL_LOW")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "low" | "true"))
}

/// Verified image RVA of the `u32[4]` shadow map resolution table
/// `[1536, 1280, 2048, 4096]` in `game_scarlett_master.exe` `1.0.2.1`.
pub const SHADOW_TABLE_RVA: usize = 0x63deff8;

/// Verified image RVAs written by [`VOLUMETRIC_RES`]:
/// dirty flag (`+0x8554a74`), tier flag (`+0x8551640`), resolution (`+0x8551628`),
/// and mip count (`+0x855162c`).
pub const VOLUMETRIC_DIRTY_RVA: usize = 0x8554a74;
pub const VOLUMETRIC_TIER_RVA: usize = 0x8551640;
pub const VOLUMETRIC_RES_RVA: usize = 0x8551628;
pub const VOLUMETRIC_MIPS_RVA: usize = 0x855162c;

/// Verified image RVAs written by `CSettingsManager::ApplySettings` (`+0x22434a0`)
/// in `game_scarlett_master.exe` `1.0.2.1`:
/// - `LOD_SCALE_GLOBAL_RVA` (`+0xa15e200`): raw `<lodScale>` float (followed by `call +0x5edebc0`
///   which computes `clamp(lodScale, 0, 1) * 950.0 + 50.0` into `+0x6b520b0`).
/// - `SMALL_CULL_GLOBAL_RVA` (`+0x684984c`): `<smallCullThreshold>` float.
/// - `VEHICLE_LOD_BIAS_GLOBAL_RVA` (`+0x8fe0850`): `<vehicleLodBias>` float (written by `+0x5eef340`).
pub const LOD_SCALE_GLOBAL_RVA: usize = 0xa15e200;
pub const SMALL_CULL_GLOBAL_RVA: usize = 0x684984c;
pub const VEHICLE_LOD_BIAS_GLOBAL_RVA: usize = 0x8fe0850;
pub const VEHICLE_LOD_BIAS_SETTER_RVA: usize = 0x5eef340;

/// `+0x1ce8bb0`..`+0x1ce8bd3` (`game_scarlett_master.exe` `1.0.2.1`):
/// `GetShadowMapResolution(out, tier, half_flag, ...)` prologue and tier-table lookup.
pub const SHADOW_RES: Site = Site {
    at: 0x1ce8bb0,
    what: "shadow map resolution tier lookup",
    bytes: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, // push rsi; push rdi; push rbx; sub rsp, 20h
        0xbe, 0x00, 0x04, 0x00, 0x00, // mov esi, 400h (1024 default)
        0x83, 0xfa, 0x03, // cmp edx, 3                   [+12]
        0x77, 0x0d, // ja +0xd (to +0x1ce8bce)      [+15]
        0x89, 0xd0, // mov eax, edx                 [+17]
        0x4c, 0x8d, 0x15, 0x2e, 0x64, 0x6f, 0x04, // lea r10, [+0x63deff8]        [+19]
        0x41, 0x8b, 0x34, 0x82, // mov esi, [r10+rax*4]         [+26]
        0x48, 0x8b, 0x7c, 0x24, 0x60, // mov rdi, [rsp+60h]           [+30]
    ],
};

/// `+0x1c9bea0`..`+0x1c9bece` (`game_scarlett_master.exe` `1.0.2.1`):
/// Volumetric / reflection map resolution & mip setter called from
/// `CSettingsManager::ApplySettings` (`+0x2243605 -> +0x599c810 -> +0x1c9bea0`).
pub const VOLUMETRIC_RES: Site = Site {
    at: 0x1c9bea0,
    what: "volumetric/reflection map resolution setter",
    bytes: &[
        0x31, 0xc0, // xor eax, eax
        0x85, 0xc9, // test ecx, ecx
        0xb9, 0x80, 0x00, 0x00, 0x00, // mov ecx, 80h (128)
        0xc6, 0x05, 0xc4, 0x8b, 0x8b, 0x06, 0x01, // mov byte [+0x8554a74], 1
        0x0f, 0x9f, 0xc0, // setg al                      [+16]
        0xc4, 0xe2, 0x79, 0xf7, 0xc9, // shlx ecx, ecx, eax
        0x89, 0x05, 0x82, 0x57, 0x8b, 0x06, // mov [+0x8551640], eax
        0x83, 0xc0, 0x07, // add eax, 7
        0x89, 0x0d, 0x61, 0x57, 0x8b, 0x06, // mov [+0x8551628], ecx
        0x89, 0x05, 0x5f, 0x57, 0x8b, 0x06, // mov [+0x855162c], eax
        0xc3, // ret
    ],
};

/// Replacement bytes for [`SHADOW_RES`] for `preset`.
///
/// Only bytes `12..19` (`cmp edx, 3; ja +0xd; mov eax, edx`) are changed:
/// - Table tiers replace them with `mov edx, <tier>; mov eax, edx`, keeping
///   `edx` valid for the downstream cascade/mip check (`cmp edx, 2`) at `+0x1ce8bf2`.
/// - `UltraLow1024` replaces them with `mov edx, 1; jmp +0xb` (landing on
///   `mov rdi, [rsp+60h]` at byte 30 = `+0x1ce8bce`), keeping `esi = 1024` and
///   `edx = 1`.
pub fn shadow_res_code(preset: ShadowPreset) -> Vec<u8> {
    let mut code = SHADOW_RES.bytes.to_vec();
    match preset {
        ShadowPreset::Micro512 => {
            // mov esi, 0x200 (512) at bytes 7..12; mov edx, 1; jmp +0x0b at bytes 12..19
            code[7..12].copy_from_slice(&[0xbe, 0x00, 0x02, 0x00, 0x00]);
            code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b]);
        }
        ShadowPreset::Micro768 => {
            // mov esi, 0x300 (768) at bytes 7..12; mov edx, 1; jmp +0x0b at bytes 12..19
            code[7..12].copy_from_slice(&[0xbe, 0x00, 0x03, 0x00, 0x00]);
            code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b]);
        }
        ShadowPreset::Med1536 => {
            code[12..19].copy_from_slice(&[0xba, 0x00, 0x00, 0x00, 0x00, 0x89, 0xd0]);
        }
        ShadowPreset::Low1280 => {
            code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0x89, 0xd0]);
        }
        ShadowPreset::High2048 => {
            code[12..19].copy_from_slice(&[0xba, 0x02, 0x00, 0x00, 0x00, 0x89, 0xd0]);
        }
        ShadowPreset::UltraLow1024 => {
            // mov edx, 1 ; jmp +0x0b (19 + 11 = 30 -> +0x1ce8bce)
            code[12..19].copy_from_slice(&[0xba, 0x01, 0x00, 0x00, 0x00, 0xeb, 0x0b]);
        }
    }
    code
}

/// `+0x224360a`..`+0x224361a` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `<lodScale>` (`[rsi+0xd4]`),
/// writing it to `[+0xa15e200]`, and passing `xmm0` to `+0x5edebc0`
/// (`clamp(lodScale, 0, 1) * 950.0 + 50.0 -> [+0x6b520b0]`).
pub const LOD_SCALE: Site = Site {
    at: 0x224360a,
    what: "world LOD scale override",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x86, 0xd4, 0x00, 0x00, 0x00, // vmovss xmm0, [rsi+0xd4]
        0xc5, 0xfa, 0x11, 0x05, 0xe6, 0xab, 0xf1, 0x07, // vmovss [+0xa15e200], xmm0
    ],
};

/// `+0x2243651`..`+0x2243661` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` copying `<smallCullThreshold>` (`[rsi+0x10c]`)
/// into `[+0x684984c]`.
pub const SMALL_CULL: Site = Site {
    at: 0x2243651,
    what: "small-object cull threshold override",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x86, 0x0c, 0x01, 0x00, 0x00, // vmovss xmm0, [rsi+0x10c]
        0xc5, 0xfa, 0x11, 0x05, 0xeb, 0x61, 0x60, 0x04, // vmovss [+0x684984c], xmm0
    ],
};

/// `+0x2243720`..`+0x224372d` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` passing `<vehicleLodBias>` (`[rsi+0x184]`)
/// to `+0x5eef340` (`vmovss [+0x8fe0850], xmm0; ret`).
pub const VEHICLE_LOD_BIAS: Site = Site {
    at: 0x2243720,
    what: "vehicle LOD bias override",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x86, 0x84, 0x01, 0x00, 0x00, // vmovss xmm0, [rsi+0x184]
        0xe8, 0x13, 0xbc, 0xca, 0x03, // call +0x5eef340
    ],
};

/// `+0x22436c7`..`+0x22436d5` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `volumetricsRaymarchQuality` (`[rsi+0x194]`)
/// before `vzeroupper; call +0x5ed7ba0` (writes `[+0x849ad38]`).
pub const VOL_RAYMARCH_CALL: Site = Site {
    at: 0x22436c7,
    what: "volumetrics raymarch quality override",
    bytes: &[
        0x8b, 0x8e, 0x94, 0x01, 0x00, 0x00, // mov ecx, [rsi+0x194]
        0xc5, 0xf8, 0x77, // vzeroupper
        0xe8, 0xcb, 0x44, 0xc9, 0x03, // call +0x5ed7ba0
    ],
};

/// `+0x22436d5`..`+0x22436e0` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `volumetricsLightingQuality` (`[rsi+0x190]`)
/// before `call +0x5ed7bb0` (writes `[+0x849ad3c]`).
pub const VOL_LIGHT_CALL: Site = Site {
    at: 0x22436d5,
    what: "volumetrics lighting quality override",
    bytes: &[
        0x8b, 0x8e, 0x90, 0x01, 0x00, 0x00, // mov ecx, [rsi+0x190]
        0xe8, 0xd0, 0x44, 0xc9, 0x03, // call +0x5ed7bb0
    ],
};

/// `+0x22436e9`..`+0x22436f4` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `treeTessellationEnabled` (`[rsi+0x17c]`)
/// before `call +0x5ebb980` (writes `byte [+0x876fea0]`).
pub const TREE_TESS_CALL: Site = Site {
    at: 0x22436e9,
    what: "tree tessellation override",
    bytes: &[
        0x8a, 0x8e, 0x7c, 0x01, 0x00, 0x00, // mov cl, [rsi+0x17c]
        0xe8, 0x8c, 0x82, 0xc7, 0x03, // call +0x5ebb980
    ],
};

/// `+0x22436f4`..`+0x22436ff` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `shadowGrassShadows` (`[rsi+0x154]`)
/// before `call +0x58cb810`.
pub const SHADOW_GRASS_CALL: Site = Site {
    at: 0x22436f4,
    what: "grass shadows quality override",
    bytes: &[
        0x8b, 0x8e, 0x54, 0x01, 0x00, 0x00, // mov ecx, [rsi+0x154]
        0xe8, 0x11, 0x81, 0x68, 0x03, // call +0x58cb810
    ],
};

/// `+0x22436ff`..`+0x224370a` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `treeQuality` (`[rsi+0x178]`)
/// for the primary tree LOD setter `call +0x5eb7870`.
pub const TREE_QUAL_1_CALL: Site = Site {
    at: 0x22436ff,
    what: "tree quality override (primary)",
    bytes: &[
        0x8b, 0x8e, 0x78, 0x01, 0x00, 0x00, // mov ecx, [rsi+0x178]
        0xe8, 0x66, 0x41, 0xc7, 0x03, // call +0x5eb7870
    ],
};

/// `+0x2243715`..`+0x2243720` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `treeQuality` (`[rsi+0x178]`)
/// for the secondary tree LOD setter `call +0x5ebb990`.
pub const TREE_QUAL_2_CALL: Site = Site {
    at: 0x2243715,
    what: "tree quality override (secondary)",
    bytes: &[
        0x8b, 0x8e, 0x78, 0x01, 0x00, 0x00, // mov ecx, [rsi+0x178]
        0xe8, 0x70, 0x82, 0xc7, 0x03, // call +0x5ebb990
    ],
};

/// `+0x5ad0a73`..`+0x5ad0a93` (`game_scarlett_master.exe` `1.0.2.1`):
/// Inside shadow settings apply (`+0x5ad09f0`), loading `shadowAlphaTintedShadows`
/// (`[rsi+0x150]`) and `shadowParticleShadows` (`[rsi+0x159]`).
pub const SHADOW_ALPHA_PARTICLE: Site = Site {
    at: 0x5ad0a73,
    what: "alpha-tinted & particle shadows override",
    bytes: &[
        0x8a, 0x8e, 0x50, 0x01, 0x00, 0x00, // mov cl, [rsi+0x150]
        0xe8, 0xf2, 0x4e, 0x53, 0xfa, // call +0x5970
        0x88, 0x05, 0xa1, 0xc3, 0xa0, 0x02, // mov byte [+0x84dce25], al
        0x45, 0x31, 0xc9, // xor r9d, r9d
        0x8a, 0x86, 0x59, 0x01, 0x00, 0x00, // mov al, [rsi+0x159]
        0x88, 0x05, 0xa1, 0xc3, 0xa0, 0x02, // mov byte [+0x84dce34], al
    ],
};

/// `+0x2243738`..`+0x2243749` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `tessellation` (`[rsi+0x80]`) and
/// `deepsurfaceQuality` (`[rsi+0xb8]`) before `call +0x2607a00`.
pub const TESS_DEEPSURF_CALL: Site = Site {
    at: 0x2243738,
    what: "tessellation & deepsurface quality override",
    bytes: &[
        0x8b, 0x8e, 0x80, 0x00, 0x00, 0x00, // mov ecx, [rsi+0x80]
        0x8b, 0x96, 0xb8, 0x00, 0x00, 0x00, // mov edx, [rsi+0xb8]
        0xe8, 0xb7, 0x42, 0x3c, 0x00, // call +0x2607a00
    ],
};

/// `+0x5ad09fd`..`+0x5ad0a05` (`game_scarlett_master.exe` `1.0.2.1`):
/// `ShadowSettingsApply` loading extended shadow distance `[rsi+0x1c4]` into `xmm0`.
pub const SHADOW_DIST_EXT: Site = Site {
    at: 0x5ad09fd,
    what: "extended shadow distance override",
    bytes: &[0xc5, 0xfa, 0x10, 0x86, 0xc4, 0x01, 0x00, 0x00],
};

/// `+0x5ad0a66`..`+0x5ad0a6e` (`game_scarlett_master.exe` `1.0.2.1`):
/// `ShadowSettingsApply` loading 4-cascade shadow distance scale `[rsi+0xbc]` into `xmm0`.
pub const SHADOW_DIST_CASCADES: Site = Site {
    at: 0x5ad0a66,
    what: "4-cascade shadow distance override",
    bytes: &[0xc5, 0xfa, 0x10, 0x86, 0xbc, 0x00, 0x00, 0x00],
};

/// `+0x224370a`..`+0x2243715` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `[rsi+0x180]` before `call +0x5eb78d0`.
pub const FOLIAGE_LOD_TIER: Site = Site {
    at: 0x224370a,
    what: "foliage distance tier override",
    bytes: &[
        0x8b, 0x8e, 0x80, 0x01, 0x00, 0x00, // mov ecx, [rsi+0x180]
        0xe8, 0xbb, 0x41, 0xc7, 0x03, // call +0x5eb78d0
    ],
};

/// `+0x2243767`..`+0x2243775` (`game_scarlett_master.exe` `1.0.2.1`):
/// `CSettingsManager::ApplySettings` loading `[rsi+0x60]` & `[rsi+0xd0]` before `call +0x59d8fc0`.
pub const SUBSYSTEM_ITER_TIER: Site = Site {
    at: 0x2243767,
    what: "subsystem iteration-count tier override",
    bytes: &[
        0x8b, 0x4e, 0x60, // mov ecx, [rsi+0x60]
        0x8b, 0x96, 0xd0, 0x00, 0x00, 0x00, // mov edx, [rsi+0xd0]
        0xe8, 0x4b, 0x58, 0x79, 0x03, // call +0x59d8fc0
    ],
};

/// Verified image RVA of `ymmword_147453E20 + 4` (`[LOD0, LOD1, LOD2, cat1]` float table).
pub const WORLD_LOD_TABLE_RVA: usize = 0x7453e24;

/// Verified image RVA of `dword_1484DCE38` (active shadow cascade count, stock `4`).
pub const SHADOW_CASCADE_COUNT_GLOBAL_RVA: usize = 0x84dce38;

/// `+0x24796d3`..`+0x24796e6` (`game_scarlett_master.exe` `1.0.2.1`):
/// `sub_142479690` setting Series S `qword_149C3E060` (main 64 KiB physical streaming pool, stock `0xF8900000` = 3977 MiB).
pub const STREAM_POOL_BUDGET_SS: Site = Site {
    at: 0x24796d3,
    what: "Series S physical streaming pool budget",
    bytes: &[
        0x41, 0xb9, 0x00, 0x00, 0x90, 0xf8, // mov r9d, 0F8900000h (3977 MiB)
        0x48, 0x0f, 0x45, 0xd0, // cmovnz rdx, rax
        0xb8, 0x00, 0x00, 0x40, 0x06, // mov eax, 6400000h (100 MiB)
        0x4d, 0x0f, 0x45, 0xd9, // cmovnz r11, r9
    ],
};

/// `+0x4fd06cb`..`+0x4fd070c` (`game_scarlett_master.exe` `1.0.2.1`):
/// `sub_144FD0680` writing the 3 squared world LOD threshold distances (`LOD0`, `LOD1`, `LOD2`) into `[rdi]->[0..12]`.
pub const WORLD_LOD_DIST_SCALE: Site = Site {
    at: 0x4fd06cb,
    what: "master squared world LOD distance multiplier",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x0d, 0x51, 0x37, 0x48, 0x02, // vmovss xmm1, [+0x7453e24]
        0x48, 0x8b, 0x07, // mov rax, [rdi]
        0xc5, 0xf2, 0x59, 0xc9, // vmulss xmm1, xmm1, xmm1
        0xc5, 0xf2, 0x59, 0xc8, // vmulss xmm1, xmm1, xmm0
        0xc5, 0xfa, 0x11, 0x08, // vmovss [rax], xmm1
        0xc5, 0xfa, 0x10, 0x0d, 0x3e, 0x37, 0x48, 0x02, // vmovss xmm1, [+0x7453e28]
        0xc5, 0xf2, 0x59, 0xc9, // vmulss xmm1, xmm1, xmm1
        0xc5, 0xf2, 0x59, 0xc8, // vmulss xmm1, xmm1, xmm0
        0xc5, 0xfa, 0x11, 0x48, 0x04, // vmovss [rax+4], xmm1
        0xc5, 0xfa, 0x10, 0x0d, 0x2d, 0x37, 0x48, 0x02, // vmovss xmm1, [+0x7453e2c]
        0xc5, 0xf2, 0x59, 0xc9, // vmulss xmm1, xmm1, xmm1
        0xc5, 0xf2, 0x59, 0xc0, // vmulss xmm0, xmm1, xmm0
        0xc5, 0xfa, 0x11, 0x40, 0x08, // vmovss [rax+8], xmm0
    ],
};

/// `+0x5705b63`..`+0x5705b6d` (`game_scarlett_master.exe` `1.0.2.1`):
/// `sub_145705920` initializing active shadow cascade count `dword_1484DCE38 = 4`.
pub const SHADOW_CASCADE_COUNT: Site = Site {
    at: 0x5705b63,
    what: "active shadow cascade count",
    bytes: &[
        0xc7, 0x05, 0xcb, 0x72, 0xdd, 0x02, 0x04, 0x00, 0x00, 0x00, // mov dword ptr [+0x84dce38], 4
    ],
};

/// `+0x56f6cce`..`+0x56f6cdd` (`game_scarlett_master.exe` `1.0.2.1`):
/// `sub_1456F6CC0` forwarding `CSettingsManager[+0xA8]` (BVH/RT pool tier) to `sub_140BFB0B0 -> sub_14325E740`.
pub const RT_BVH_POOL_TIER: Site = Site {
    at: 0x56f6cce,
    what: "BVH/RT pool quality tier override",
    bytes: &[
        0x8b, 0x88, 0xa8, 0x00, 0x00, 0x00, // mov ecx, [rax+0xA8]
        0x48, 0x83, 0xc4, 0x28, // add rsp, 28h
        0xe9, 0xd3, 0x43, 0x50, 0xfb, // jmp +0xbfb0b0
    ],
};

/// Replacement bytes for [`STREAM_POOL_BUDGET_SS`]: sets `r9d = mb << 20` (16 MiB-aligned).
pub fn stream_pool_budget_ss_code(mb: u32) -> Vec<u8> {
    let bytes = (mb & !15) << 20;
    let mut code = STREAM_POOL_BUDGET_SS.bytes.to_vec();
    code[2..6].copy_from_slice(&bytes.to_le_bytes());
    code
}

/// Replacement bytes for [`WORLD_LOD_DIST_SCALE`] (`65` bytes, AVX1 vectorized):
/// scales `xmm0` by `scale^2`, then computes `[rax+0..12] = [LOD0, LOD1, LOD2]^2 * xmm0`
/// using one `vmovups` from [`WORLD_LOD_TABLE_RVA`] (`+0x7453e24`), preserving `rax = [rdi]`.
pub fn world_lod_dist_scale_code(scale: f32) -> Vec<u8> {
    world_lod_dist_scale_code_with_disp(
        scale,
        (WORLD_LOD_TABLE_RVA as i64 - (WORLD_LOD_DIST_SCALE.at + 26) as i64) as i32,
    )
}

fn world_lod_dist_scale_code_with_disp(scale: f32, table_disp: i32) -> Vec<u8> {
    let scale_sq = scale * scale;
    let mut code = Vec::with_capacity(WORLD_LOD_DIST_SCALE.bytes.len());
    code.push(0xb8); // mov eax, imm32 (scale^2)                     [0..5]
    code.extend_from_slice(&scale_sq.to_bits().to_le_bytes());
    code.extend_from_slice(&[0xc5, 0xf9, 0x6e, 0xc8]); // vmovd xmm1, eax [5..9]
    code.extend_from_slice(&[0xc5, 0xfa, 0x59, 0xc1]); // vmulss xmm0, xmm0, xmm1 [9..13]
    code.extend_from_slice(&[0xc5, 0xf8, 0xc6, 0xc0, 0x00]); // vshufps xmm0, xmm0, xmm0, 0 [13..18]
    code.extend_from_slice(&[0xc5, 0xf8, 0x10, 0x0d]); // vmovups xmm1, [rip+disp] [18..26]
    code.extend_from_slice(&table_disp.to_le_bytes());
    code.extend_from_slice(&[0xc5, 0xf0, 0x59, 0xc9]); // vmulps xmm1, xmm1, xmm1 [26..30]
    code.extend_from_slice(&[0xc5, 0xf0, 0x59, 0xc8]); // vmulps xmm1, xmm1, xmm0 [30..34]
    code.extend_from_slice(&[0x48, 0x8b, 0x07]); // mov rax, [rdi]                [34..37]
    code.extend_from_slice(&[0xc5, 0xf8, 0x13, 0x08]); // vmovlps [rax], xmm1     [37..41]
    code.extend_from_slice(&[0xc4, 0xe3, 0x79, 0x17, 0x48, 0x08, 0x02]); // vextractps [rax+8], xmm1, 2 [41..48]
    code.resize(WORLD_LOD_DIST_SCALE.bytes.len(), 0x90); // 17x nop -> 65B
    code
}

/// Replacement bytes for [`SHADOW_CASCADE_COUNT`]: writes `count` (`1..=3`) instead of `4`.
pub fn shadow_cascade_count_code(count: u32) -> Vec<u8> {
    let mut code = SHADOW_CASCADE_COUNT.bytes.to_vec();
    code[6..10].copy_from_slice(&count.to_le_bytes());
    code
}

/// Replacement bytes for [`RT_BVH_POOL_TIER`]: replaces `mov ecx, [rax+0xA8]` with `xor ecx, ecx; 4x nop`.
pub fn rt_bvh_pool_low_code() -> Vec<u8> {
    let mut code = RT_BVH_POOL_TIER.bytes.to_vec();
    code[0..6].copy_from_slice(&[0x31, 0xc9, 0x90, 0x90, 0x90, 0x90]);
    code
}

/// Replacement bytes for [`VOLUMETRIC_RES`]: NOPs out `setg al` (`+16..+19`)
/// so `eax` remains `0`, fixing resolution to `128` and mip count to `7`.
pub fn low_volumetric_code() -> Vec<u8> {
    let mut code = VOLUMETRIC_RES.bytes.to_vec();
    code[16..19].copy_from_slice(&[0x90, 0x90, 0x90]);
    code
}

/// Replacement bytes for [`LOD_SCALE`] (`16` bytes, self-contained):
/// `mov eax, imm32; mov [+0xa15e200], eax; vmovd xmm0, eax; nop`.
/// Updates both `[+0xa15e200]` and `xmm0` for the following `call +0x5edebc0`.
pub fn lod_scale_code(scale: f32) -> Vec<u8> {
    let disp = (LOD_SCALE_GLOBAL_RVA as i64 - (LOD_SCALE.at + 5 + 6) as i64) as i32;
    let mut code = Vec::with_capacity(16);
    code.push(0xb8); // mov eax, imm32
    code.extend_from_slice(&scale.to_bits().to_le_bytes());
    code.extend_from_slice(&[0x89, 0x05]); // mov dword ptr [rip+disp], eax
    code.extend_from_slice(&disp.to_le_bytes());
    code.extend_from_slice(&[0xc5, 0xf9, 0x6e, 0xc0]); // vmovd xmm0, eax
    code.push(0x90); // nop
    code
}

/// Replacement bytes for [`SMALL_CULL`] (`16` bytes, self-contained):
/// `mov dword ptr [+0x684984c], imm32; 6x nop`.
pub fn small_cull_code(threshold: f32) -> Vec<u8> {
    let disp = (SMALL_CULL_GLOBAL_RVA as i64 - (SMALL_CULL.at + 10) as i64) as i32;
    let mut code = Vec::with_capacity(16);
    code.extend_from_slice(&[0xc7, 0x05]); // mov dword ptr [rip+disp], imm32
    code.extend_from_slice(&disp.to_le_bytes());
    code.extend_from_slice(&threshold.to_bits().to_le_bytes());
    code.extend_from_slice(&[0x90; 6]);
    code
}

/// Replacement bytes for [`VEHICLE_LOD_BIAS`] (`13` bytes, self-contained):
/// `mov dword ptr [+0x8fe0850], imm32; 3x nop`.
pub fn vehicle_lod_bias_code(bias: f32) -> Vec<u8> {
    let disp = (VEHICLE_LOD_BIAS_GLOBAL_RVA as i64 - (VEHICLE_LOD_BIAS.at + 10) as i64) as i32;
    let mut code = Vec::with_capacity(13);
    code.extend_from_slice(&[0xc7, 0x05]); // mov dword ptr [rip+disp], imm32
    code.extend_from_slice(&disp.to_le_bytes());
    code.extend_from_slice(&bias.to_bits().to_le_bytes());
    code.extend_from_slice(&[0x90; 3]);
    code
}

/// Replaces a 6-byte `mov ecx, [rsi+off]` prefix in a `Site` with
/// `mov ecx, tier; nop` (`b9 <u32> 90`), preserving the trailing call.
pub fn replace_ecx_imm(site: &Site, tier: u32) -> Vec<u8> {
    let mut code = site.bytes.to_vec();
    code[0] = 0xb9; // mov ecx, imm32
    code[1..5].copy_from_slice(&tier.to_le_bytes());
    code[5] = 0x90; // nop
    code
}

/// Replaces the 6-byte `mov cl, [rsi+0x17c]` prefix of [`TREE_TESS_CALL`] with
/// `mov cl, 0; 4x nop`.
pub fn disable_tree_tess_code() -> Vec<u8> {
    let mut code = TREE_TESS_CALL.bytes.to_vec();
    code[0..6].copy_from_slice(&[0xb1, 0x00, 0x90, 0x90, 0x90, 0x90]);
    code
}

/// Forces `shadowAlphaTintedShadows = 0` (`mov cl, 0`) and
/// `shadowParticleShadows = 0` (`mov al, 0`) inside [`SHADOW_ALPHA_PARTICLE`].
pub fn disable_shadow_extras_code() -> Vec<u8> {
    let mut code = SHADOW_ALPHA_PARTICLE.bytes.to_vec();
    code[0..6].copy_from_slice(&[0xb1, 0x00, 0x90, 0x90, 0x90, 0x90]);
    code[20..26].copy_from_slice(&[0xb0, 0x00, 0x90, 0x90, 0x90, 0x90]);
    code
}

/// Forces `tessellation = 0` (`mov ecx, 0`) and `deepsurfaceQuality = 0`
/// (`mov edx, 0`) in [`TESS_DEEPSURF_CALL`].
pub fn tess_low_code() -> Vec<u8> {
    let mut code = TESS_DEEPSURF_CALL.bytes.to_vec();
    code[0..6].copy_from_slice(&[0xb9, 0x00, 0x00, 0x00, 0x00, 0x90]);
    code[6..12].copy_from_slice(&[0xba, 0x00, 0x00, 0x00, 0x00, 0x90]);
    code
}

#[cfg(windows)]
fn record_status(env_name: &str, result: Patched) {
    let status = match result {
        Patched::Done => "Done",
        Patched::Differs => "Differs",
        Patched::Failed(_) => "Failed",
    };
    // SAFETY: called single-threaded at startup before title execution.
    unsafe {
        std::env::set_var(env_name, status);
    }
}

/// Applies all asked RAGE 9 engine-level settings patches transactionally,
/// logging each result and publishing `VICTORY_ENGINE_STATUS_*` for the F1 UI.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its
/// code yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize) {
    if let Some(preset) = asked_low_shadows() {
        let changes = [Change {
            site: &SHADOW_RES,
            code: shadow_res_code(preset),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_LOW_SHADOWS", done);
        let offset = format!("{:#x}", SHADOW_RES.at);
        match done {
            Patched::Done => tracing::info!(site = %offset, preset = preset.label(), "engine: low shadows patched"),
            Patched::Differs => tracing::warn!(site = %offset, "engine: low shadows not patched (bytes differ; another build?)"),
            Patched::Failed(why) => tracing::warn!(site = %offset, why, "engine: low shadows not patched"),
        }
        println!("engine         {} ({}) at title+{offset}: {done:?}", SHADOW_RES.what, preset.label());
    }

    if asked_low_volumetric() {
        let changes = [Change {
            site: &VOLUMETRIC_RES,
            code: low_volumetric_code(),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_LOW_VOLUMETRIC", done);
        let offset = format!("{:#x}", VOLUMETRIC_RES.at);
        match done {
            Patched::Done => tracing::info!(site = %offset, "engine: low volumetric patched (128px / 7 mips)"),
            Patched::Differs => tracing::warn!(site = %offset, "engine: low volumetric not patched (bytes differ; another build?)"),
            Patched::Failed(why) => tracing::warn!(site = %offset, why, "engine: low volumetric not patched"),
        }
        println!("engine         {} (128px / 7 mips) at title+{offset}: {done:?}", VOLUMETRIC_RES.what);
    }

    if let Some(scale) = asked_lod_scale() {
        let changes = [Change {
            site: &LOD_SCALE,
            code: lod_scale_code(scale),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_LOD_SCALE", done);
        let offset = format!("{:#x}", LOD_SCALE.at);
        let dist_m = scale.clamp(0.0, 1.0) * 950.0 + 50.0;
        match done {
            Patched::Done => tracing::info!(site = %offset, scale, dist_m, "engine: world LOD scale patched"),
            Patched::Differs => tracing::warn!(site = %offset, "engine: LOD scale not patched (bytes differ; another build?)"),
            Patched::Failed(why) => tracing::warn!(site = %offset, why, "engine: LOD scale not patched"),
        }
        println!("engine         {} ({scale:.2} -> {dist_m:.0}m) at title+{offset}: {done:?}", LOD_SCALE.what);
    }

    if let Some(threshold) = asked_small_cull() {
        let changes = [Change {
            site: &SMALL_CULL,
            code: small_cull_code(threshold),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_SMALL_CULL", done);
        let offset = format!("{:#x}", SMALL_CULL.at);
        match done {
            Patched::Done => tracing::info!(site = %offset, threshold, "engine: small-object cull threshold patched"),
            Patched::Differs => tracing::warn!(site = %offset, "engine: small-object cull not patched (bytes differ; another build?)"),
            Patched::Failed(why) => tracing::warn!(site = %offset, why, "engine: small-object cull not patched"),
        }
        println!("engine         {} ({threshold:.2}) at title+{offset}: {done:?}", SMALL_CULL.what);
    }

    if let Some(bias) = asked_vehicle_lod_bias() {
        let changes = [Change {
            site: &VEHICLE_LOD_BIAS,
            code: vehicle_lod_bias_code(bias),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_VEHICLE_LOD_BIAS", done);
        let offset = format!("{:#x}", VEHICLE_LOD_BIAS.at);
        match done {
            Patched::Done => tracing::info!(site = %offset, bias, "engine: vehicle LOD bias patched"),
            Patched::Differs => tracing::warn!(site = %offset, "engine: vehicle LOD bias not patched (bytes differ; another build?)"),
            Patched::Failed(why) => tracing::warn!(site = %offset, why, "engine: vehicle LOD bias not patched"),
        }
        println!("engine         {} ({bias:.2}) at title+{offset}: {done:?}", VEHICLE_LOD_BIAS.what);
    }

    if let Some(tier) = asked_volumetric_quality() {
        let changes = [
            Change {
                site: &VOL_RAYMARCH_CALL,
                code: replace_ecx_imm(&VOL_RAYMARCH_CALL, tier),
            },
            Change {
                site: &VOL_LIGHT_CALL,
                code: replace_ecx_imm(&VOL_LIGHT_CALL, tier),
            },
        ];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_VOLUMETRIC_QUALITY", done);
        println!("engine         volumetrics raymarch+lighting tier ({tier}) at title+{:#x}: {done:?}", VOL_RAYMARCH_CALL.at);
    }

    if asked_disable_tree_tess() {
        let changes = [Change {
            site: &TREE_TESS_CALL,
            code: disable_tree_tess_code(),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_TREE_TESS", done);
        println!("engine         {} (off) at title+{:#x}: {done:?}", TREE_TESS_CALL.what, TREE_TESS_CALL.at);
    }

    if let Some(tier) = asked_tree_quality() {
        let changes = [
            Change {
                site: &TREE_QUAL_1_CALL,
                code: replace_ecx_imm(&TREE_QUAL_1_CALL, tier),
            },
            Change {
                site: &TREE_QUAL_2_CALL,
                code: replace_ecx_imm(&TREE_QUAL_2_CALL, tier),
            },
        ];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_TREE_QUALITY", done);
        println!("engine         tree quality tier ({tier}) at title+{:#x}: {done:?}", TREE_QUAL_1_CALL.at);
    }

    if asked_disable_grass_shadows() {
        let changes = [Change {
            site: &SHADOW_GRASS_CALL,
            code: replace_ecx_imm(&SHADOW_GRASS_CALL, 0),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_GRASS_SHADOWS", done);
        println!("engine         {} (low/off) at title+{:#x}: {done:?}", SHADOW_GRASS_CALL.what, SHADOW_GRASS_CALL.at);
    }

    if asked_disable_shadow_extras() {
        let changes = [Change {
            site: &SHADOW_ALPHA_PARTICLE,
            code: disable_shadow_extras_code(),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_SHADOW_EXTRAS", done);
        println!("engine         {} (off) at title+{:#x}: {done:?}", SHADOW_ALPHA_PARTICLE.what, SHADOW_ALPHA_PARTICLE.at);
    }

    if asked_tess_low() {
        let changes = [Change {
            site: &TESS_DEEPSURF_CALL,
            code: tess_low_code(),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_TESS_LOW", done);
        println!("engine         {} (low) at title+{:#x}: {done:?}", TESS_DEEPSURF_CALL.what, TESS_DEEPSURF_CALL.at);
    }

    if asked_min_shadow_dist() {
        let zero_xmm0 = vec![0xc5, 0xf8, 0x57, 0xc0, 0x90, 0x90, 0x90, 0x90]; // vxorps xmm0, xmm0, xmm0; 4x nop
        let changes = [
            Change { site: &SHADOW_DIST_EXT, code: zero_xmm0.clone() },
            Change { site: &SHADOW_DIST_CASCADES, code: zero_xmm0 },
        ];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_SHADOW_DIST", done);
        println!("engine         shadow extended+4-cascade distance (min) at title+{:#x}: {done:?}", SHADOW_DIST_EXT.at);
    }

    if asked_low_foliage_tier() {
        let changes = [Change {
            site: &FOLIAGE_LOD_TIER,
            code: replace_ecx_imm(&FOLIAGE_LOD_TIER, 0),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_FOLIAGE_TIER", done);
        println!("engine         {} (0/low) at title+{:#x}: {done:?}", FOLIAGE_LOD_TIER.what, FOLIAGE_LOD_TIER.at);
    }

    if asked_low_iter_tier() {
        let mut code = SUBSYSTEM_ITER_TIER.bytes.to_vec();
        code[0..9].copy_from_slice(&[0x31, 0xc9, 0x31, 0xd2, 0x90, 0x90, 0x90, 0x90, 0x90]); // xor ecx,ecx; xor edx,edx; 5x nop
        let changes = [Change { site: &SUBSYSTEM_ITER_TIER, code }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_ITER_TIER", done);
        println!("engine         {} (0/low) at title+{:#x}: {done:?}", SUBSYSTEM_ITER_TIER.what, SUBSYSTEM_ITER_TIER.at);
    }

    if let Some(mb) = asked_stream_pool_mb() {
        let changes = [Change {
            site: &STREAM_POOL_BUDGET_SS,
            code: stream_pool_budget_ss_code(mb),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_STREAM_POOL_MB", done);
        println!("engine         {} ({mb} MiB) at title+{:#x}: {done:?}", STREAM_POOL_BUDGET_SS.what, STREAM_POOL_BUDGET_SS.at);
    }

    if let Some(scale) = asked_world_dist_scale() {
        let changes = [Change {
            site: &WORLD_LOD_DIST_SCALE,
            code: world_lod_dist_scale_code(scale),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_WORLD_DIST_SCALE", done);
        println!(
            "engine         {} ({scale:.2}x dist / {:.2}x area) at title+{:#x}: {done:?}",
            WORLD_LOD_DIST_SCALE.what,
            scale * scale,
            WORLD_LOD_DIST_SCALE.at
        );
    }

    if let Some(cascades) = asked_shadow_cascades() {
        let changes = [Change {
            site: &SHADOW_CASCADE_COUNT,
            code: shadow_cascade_count_code(cascades),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_SHADOW_CASCADES", done);
        println!("engine         {} ({cascades} vs stock 4) at title+{:#x}: {done:?}", SHADOW_CASCADE_COUNT.what, SHADOW_CASCADE_COUNT.at);
    }

    if asked_rt_pool_low() {
        let changes = [Change {
            site: &RT_BVH_POOL_TIER,
            code: rt_bvh_pool_low_code(),
        }];
        // SAFETY: the caller's promise.
        let done = unsafe { crate::site_patch::apply_set(base, size, &changes) };
        record_status("VICTORY_ENGINE_STATUS_RT_POOL_LOW", done);
        println!("engine         {} (tier 0) at title+{:#x}: {done:?}", RT_BVH_POOL_TIER.what, RT_BVH_POOL_TIER.at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rip_target(site: &Site, disp_end: usize) -> usize {
        let disp = i32::from_le_bytes(site.bytes[disp_end - 4..disp_end].try_into().unwrap());
        ((site.at + disp_end) as i64 + i64::from(disp)) as usize
    }

    #[test]
    fn parse_shadow_presets() {
        assert_eq!(ShadowPreset::parse("0"), None);
        assert_eq!(ShadowPreset::parse("off"), None);
        assert_eq!(ShadowPreset::parse("1"), Some(ShadowPreset::Low1280));
        assert_eq!(ShadowPreset::parse("1280"), Some(ShadowPreset::Low1280));
        assert_eq!(ShadowPreset::parse("2"), Some(ShadowPreset::UltraLow1024));
        assert_eq!(ShadowPreset::parse("1024"), Some(ShadowPreset::UltraLow1024));
        assert_eq!(ShadowPreset::parse("1536"), Some(ShadowPreset::Med1536));
        assert_eq!(ShadowPreset::parse("2048"), Some(ShadowPreset::High2048));
        assert_eq!(ShadowPreset::parse("bogus"), None);
    }

    #[test]
    fn shadow_site_geometry_and_replacements() {
        assert_eq!(SHADOW_RES.bytes.len(), 35);
        // `ja +0x0d` at 15..17 lands at byte 30 (`mov rdi, [rsp+60h]`).
        assert_eq!(SHADOW_RES.bytes[15], 0x77);
        assert_eq!(17 + usize::from(SHADOW_RES.bytes[16]), 30);
        // `lea r10, [rip+disp]` at 19..26 points to SHADOW_TABLE_RVA.
        assert_eq!(&SHADOW_RES.bytes[19..22], &[0x4c, 0x8d, 0x15]);
        assert_eq!(rip_target(&SHADOW_RES, 26), SHADOW_TABLE_RVA);
        assert_eq!(&SHADOW_RES.bytes[30..35], &[0x48, 0x8b, 0x7c, 0x24, 0x60]);

        let low = shadow_res_code(ShadowPreset::Low1280);
        assert_eq!(low.len(), SHADOW_RES.bytes.len());
        assert_eq!(&low[..12], &SHADOW_RES.bytes[..12]);
        assert_eq!(&low[12..19], &[0xba, 0x01, 0x00, 0x00, 0x00, 0x89, 0xd0]);
        assert_eq!(&low[19..], &SHADOW_RES.bytes[19..]);

        let ultra = shadow_res_code(ShadowPreset::UltraLow1024);
        assert_eq!(ultra.len(), SHADOW_RES.bytes.len());
        assert_eq!(ultra[17], 0xeb);
        assert_eq!(19 + usize::from(ultra[18]), 30, "short jmp lands on mov rdi, [rsp+60h]");
        assert_eq!(&ultra[19..], &SHADOW_RES.bytes[19..]);
    }

    #[test]
    fn volumetric_site_geometry_and_replacement() {
        assert_eq!(VOLUMETRIC_RES.bytes.len(), 46);
        // `mov byte [rip+disp], 1` ends at byte 16, disp is 11..15, next rip is 16.
        let dirty_disp = i32::from_le_bytes(VOLUMETRIC_RES.bytes[11..15].try_into().unwrap());
        assert_eq!((VOLUMETRIC_RES.at + 16) as i64 + i64::from(dirty_disp), VOLUMETRIC_DIRTY_RVA as i64);
        assert_eq!(&VOLUMETRIC_RES.bytes[16..19], &[0x0f, 0x9f, 0xc0]);
        assert_eq!(rip_target(&VOLUMETRIC_RES, 30), VOLUMETRIC_TIER_RVA);
        assert_eq!(rip_target(&VOLUMETRIC_RES, 39), VOLUMETRIC_RES_RVA);
        assert_eq!(rip_target(&VOLUMETRIC_RES, 45), VOLUMETRIC_MIPS_RVA);
        assert_eq!(VOLUMETRIC_RES.bytes[45], 0xc3);

        let patched = low_volumetric_code();
        assert_eq!(patched.len(), VOLUMETRIC_RES.bytes.len());
        assert_eq!(&patched[..16], &VOLUMETRIC_RES.bytes[..16]);
        assert_eq!(&patched[16..19], &[0x90, 0x90, 0x90]);
        assert_eq!(&patched[19..], &VOLUMETRIC_RES.bytes[19..]);
    }

    #[test]
    fn stage14_lod_small_cull_and_vehicle_lod_sites() {
        assert_eq!(parse_lod_scale("0"), None);
        assert_eq!(parse_lod_scale("low"), Some(0.25));
        assert_eq!(parse_lod_scale("0.35"), Some(0.35));
        assert_eq!(parse_small_cull("stock"), None);
        assert_eq!(parse_small_cull("high"), Some(3.0));
        assert_eq!(parse_small_cull("2.5"), Some(2.5));
        assert_eq!(parse_vehicle_lod_bias("0"), None);
        assert_eq!(parse_vehicle_lod_bias("0.5"), Some(0.5));

        assert_eq!(LOD_SCALE.bytes.len(), 16);
        assert_eq!(rip_target(&LOD_SCALE, 16), LOD_SCALE_GLOBAL_RVA);
        let lod = lod_scale_code(0.35);
        assert_eq!(lod.len(), 16);
        assert_eq!(lod[0], 0xb8);
        assert_eq!(f32::from_bits(u32::from_le_bytes(lod[1..5].try_into().unwrap())), 0.35);
        let lod_disp = i32::from_le_bytes(lod[7..11].try_into().unwrap());
        assert_eq!((LOD_SCALE.at + 11) as i64 + i64::from(lod_disp), LOD_SCALE_GLOBAL_RVA as i64);

        assert_eq!(SMALL_CULL.bytes.len(), 16);
        assert_eq!(rip_target(&SMALL_CULL, 16), SMALL_CULL_GLOBAL_RVA);
        let sc = small_cull_code(2.5);
        assert_eq!(sc.len(), 16);
        let sc_disp = i32::from_le_bytes(sc[2..6].try_into().unwrap());
        assert_eq!((SMALL_CULL.at + 10) as i64 + i64::from(sc_disp), SMALL_CULL_GLOBAL_RVA as i64);
        assert_eq!(f32::from_bits(u32::from_le_bytes(sc[6..10].try_into().unwrap())), 2.5);

        assert_eq!(VEHICLE_LOD_BIAS.bytes.len(), 13);
        assert_eq!(rip_target(&VEHICLE_LOD_BIAS, 13), VEHICLE_LOD_BIAS_SETTER_RVA);
        let vb = vehicle_lod_bias_code(0.5);
        assert_eq!(vb.len(), 13);
        let vb_disp = i32::from_le_bytes(vb[2..6].try_into().unwrap());
        assert_eq!((VEHICLE_LOD_BIAS.at + 10) as i64 + i64::from(vb_disp), VEHICLE_LOD_BIAS_GLOBAL_RVA as i64);
        assert_eq!(f32::from_bits(u32::from_le_bytes(vb[6..10].try_into().unwrap())), 0.5);
    }

    /// Optional golden check against a real title PE when `VICTORY_TITLE_EXE`
    /// is set in the environment: confirms both sites match byte-for-byte.
    #[test]
    fn golden_title_exe_bytes_if_present() {
        let Ok(path) = std::env::var("VICTORY_TITLE_EXE") else {
            return;
        };
        let pe = std::fs::read(&path).expect("read VICTORY_TITLE_EXE");
        let pe_off = u32::from_le_bytes(pe[0x3c..0x40].try_into().unwrap()) as usize;
        let num_sec = u16::from_le_bytes(pe[pe_off + 6..pe_off + 8].try_into().unwrap()) as usize;
        let opt_size = u16::from_le_bytes(pe[pe_off + 20..pe_off + 22].try_into().unwrap()) as usize;
        let sec_base = pe_off + 24 + opt_size;
        let rva_to_off = |rva: usize| -> usize {
            for i in 0..num_sec {
                let s = sec_base + i * 40;
                let vs = u32::from_le_bytes(pe[s + 8..s + 12].try_into().unwrap()) as usize;
                let va = u32::from_le_bytes(pe[s + 12..s + 16].try_into().unwrap()) as usize;
                let raw = u32::from_le_bytes(pe[s + 20..s + 24].try_into().unwrap()) as usize;
                if rva >= va && rva < va + vs {
                    return raw + (rva - va);
                }
            }
            panic!("RVA {rva:#x} not found in PE sections");
        };

        for site in [
            &SHADOW_RES,
            &VOLUMETRIC_RES,
            &LOD_SCALE,
            &SMALL_CULL,
            &VEHICLE_LOD_BIAS,
            &VOL_RAYMARCH_CALL,
            &VOL_LIGHT_CALL,
            &TREE_TESS_CALL,
            &SHADOW_GRASS_CALL,
            &TREE_QUAL_1_CALL,
            &TREE_QUAL_2_CALL,
            &SHADOW_ALPHA_PARTICLE,
            &TESS_DEEPSURF_CALL,
            &SHADOW_DIST_EXT,
            &SHADOW_DIST_CASCADES,
            &FOLIAGE_LOD_TIER,
            &SUBSYSTEM_ITER_TIER,
            &STREAM_POOL_BUDGET_SS,
            &WORLD_LOD_DIST_SCALE,
            &SHADOW_CASCADE_COUNT,
            &RT_BVH_POOL_TIER,
        ] {
            let off = rva_to_off(site.at);
            assert_eq!(
                &pe[off..off + site.bytes.len()],
                site.bytes,
                "site {} at {:#x} mismatched real PE",
                site.what,
                site.at
            );
        }
        let tbl_off = rva_to_off(SHADOW_TABLE_RVA);
        let tiers: [u32; 4] = [
            u32::from_le_bytes(pe[tbl_off..tbl_off + 4].try_into().unwrap()),
            u32::from_le_bytes(pe[tbl_off + 4..tbl_off + 8].try_into().unwrap()),
            u32::from_le_bytes(pe[tbl_off + 8..tbl_off + 12].try_into().unwrap()),
            u32::from_le_bytes(pe[tbl_off + 12..tbl_off + 16].try_into().unwrap()),
        ];
        assert_eq!(tiers, [1536, 1280, 2048, 4096]);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn pool_lod_cascade_sites_geometry_and_live_avx_exec() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };

        assert_eq!(ShadowPreset::parse("512"), Some(ShadowPreset::Micro512));
        assert_eq!(ShadowPreset::parse("768"), Some(ShadowPreset::Micro768));
        assert_eq!(parse_stream_pool_mb("2560"), Some(2560));
        assert_eq!(parse_stream_pool_mb("2570"), Some(2560));
        assert_eq!(parse_stream_pool_mb("512"), None);
        assert_eq!(parse_world_dist_scale("0.60"), Some(0.60));
        assert_eq!(parse_world_dist_scale("1.0"), None);
        assert_eq!(parse_shadow_cascades("2"), Some(2));
        assert_eq!(parse_shadow_cascades("4"), None);

        assert_eq!(STREAM_POOL_BUDGET_SS.bytes.len(), 19);
        assert_eq!(stream_pool_budget_ss_code(2560).len(), 19);
        assert_eq!(
            u32::from_le_bytes(stream_pool_budget_ss_code(2560)[2..6].try_into().unwrap()),
            2560u32 << 20
        );

        assert_eq!(SHADOW_CASCADE_COUNT.bytes.len(), 10);
        let sc_disp = i32::from_le_bytes(SHADOW_CASCADE_COUNT.bytes[2..6].try_into().unwrap());
        assert_eq!((SHADOW_CASCADE_COUNT.at + 10) as i64 + i64::from(sc_disp), SHADOW_CASCADE_COUNT_GLOBAL_RVA as i64);
        assert_eq!(shadow_cascade_count_code(2)[6..10], 2u32.to_le_bytes());

        assert_eq!(RT_BVH_POOL_TIER.bytes.len(), 15);
        assert_eq!(rt_bvh_pool_low_code().len(), 15);

        assert_eq!(WORLD_LOD_DIST_SCALE.bytes.len(), 65);
        assert_eq!(rip_target(&WORLD_LOD_DIST_SCALE, 8), WORLD_LOD_TABLE_RVA);
        assert_eq!(rip_target(&WORLD_LOD_DIST_SCALE, 31), WORLD_LOD_TABLE_RVA + 4);
        assert_eq!(rip_target(&WORLD_LOD_DIST_SCALE, 52), WORLD_LOD_TABLE_RVA + 8);

        let real_code = world_lod_dist_scale_code(0.60);
        assert_eq!(real_code.len(), 65);
        let disp = i32::from_le_bytes(real_code[22..26].try_into().unwrap());
        assert_eq!((WORLD_LOD_DIST_SCALE.at + 26) as i64 + i64::from(disp), WORLD_LOD_TABLE_RVA as i64);

        // Execute the exact AVX1 replacement stub on this CPU against mock LOD floats.
        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
            assert!(!mem.is_null());
            let table_off: usize = 0x100;
            let lod_table: [f32; 4] = [0.5, 1.25, 2.5, 99.0];
            std::ptr::copy_nonoverlapping(lod_table.as_ptr().cast::<u8>(), mem.add(table_off), 16);

            let mut fn_bytes: Vec<u8> = vec![
                0x57, // push rdi
                0x48, 0x89, 0xd7, // mov rdi, rdx
            ];
            let stub_start = fn_bytes.len();
            let rel_disp = (table_off as i64 - (stub_start + 26) as i64) as i32;
            fn_bytes.extend_from_slice(&world_lod_dist_scale_code_with_disp(0.60, rel_disp));
            fn_bytes.extend_from_slice(&[0x5f, 0xc3]); // pop rdi; ret

            std::ptr::copy_nonoverlapping(fn_bytes.as_ptr(), mem, fn_bytes.len());
            let f: extern "system" fn(f32, *mut *mut f32) -> *mut f32 = std::mem::transmute(mem);

            let mut out = [0.0f32; 4];
            let mut out_ptr = out.as_mut_ptr();
            let ret = f(1000.0, &mut out_ptr);
            assert_eq!(ret, out.as_mut_ptr());
            let expected = [0.5f32 * 0.5 * 360.0, 1.25 * 1.25 * 360.0, 2.5 * 2.5 * 360.0];
            for i in 0..3 {
                assert!((out[i] - expected[i]).abs() < 1e-3, "lane {i}: got {}, want {}", out[i], expected[i]);
            }
            assert_eq!(out[3], 0.0, "must not clobber past [rax+8]");
            VirtualFree(mem.cast(), 0, MEM_RELEASE);
        }
    }
}
