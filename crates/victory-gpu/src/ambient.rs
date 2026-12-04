//! A stand-in for the indirect light the title traces rays for.
//!
//! With the ray-tracing structure builder off (`crate::pipeline::builder_runs`)
//! the title's rays find nothing. Its program that resolves the diffuse light
//! of its screen probes (`CS_ScreenProbes_TemporalResolve_*`) then leaves the
//! sky's light outdoors, nothing indoors (walls are black where no lamp or
//! sun reaches) and, in blocks of the picture's tiles, what the probes'
//! memory held. Right after that program the light is raised to an estimate
//! and bounded by a multiple of it.
//!
//! That a stand-in can be put there, and in which of the program's images,
//! is beloooo's find (VIctory-Belobug-AMD, 06031237, 4f45ab88, cd9f78ce,
//! GPL-3.0-or-later), which puts a constant there, shaded in creases from the
//! scene's depth. The estimate here is worked out from the frame instead, so
//! it follows the hour, the room and its lamps by itself: the light the
//! visible surfaces send out (the title keeps it for its own screen traces:
//! `CS_CacheScreenSpaceRadiance`, the frame before) is averaged in 64x36
//! cells, and every point gets the mean of the cells weighted by the share of
//! its surroundings they cover, as a directional value (first-order harmonics
//! at 160x90 points, taken between them by depth).
//!
//! What it assumes: what is not on screen sends out what is (with a slow
//! mean of the last seconds, so that turning into a dark corner is not black
//! at once). No occlusion but the creases'.
//!
//! With the builder running the title's rays find something and its traced
//! diffuse light is its own; but while the structures its rays walk are
//! partly wrong, that light flickers and goes black indoors (walls and
//! ceilings under lit lamps). `VICTORY_AMBIENT_RT=<least>[,<most>[,<level>]]` (off by
//! default, [`rt_band`]) keeps the diffuse stand-in on with rays too, and
//! keeps what the resolve left between `least` and `most` times the
//! estimate (at the supplied level, the configured estimate's share, or
//! 0.8). Reflections and the air stay the title's then,
//! and `VICTORY_PROBE_NEUTRAL` does not replace the traced light.
//! From avatarmanz/VIctory-7900XTX 77137b9 and 126acb3 (GPL-3.0-or-later),
//! which ships it at 0.7,1.5.
//!
//! `VICTORY_AMBIENT`:
//! - unset or `0`/`off`: the title's own output.
//! - a number: that share of the estimate (1: all of it).
//! - `constant:<level>`: the constant, as beloooo's fork has it.
//!
//! `VICTORY_PROBE_NEUTRAL=<level>` replaces diffuse screen-probe light with
//! neutral irradiance (positive finite, capped at 2; unset/0: unchanged).
//! This opt-in workaround removes stale flashing colour and valid indirect
//! colour alike. It follows only direct, nonempty diffuse resolves, requires
//! the existing stand-in to be enabled, and does not read depth or UI pixels.
//!
//! `VICTORY_AMBIENT_SHADE=<strength>,<radius in metres>` sets the creases.
//! `VICTORY_AMBIENT_ONCE=1`: one bounce of the title's own light, without the
//! stand-in's light coming back to it ([`once`]).
//!
//! The air of a room is lit by the same probes: without rays they hold the
//! sky's light indoors too, a brown veil at sunset. `VICTORY_AMBIENT_AIR`
//! bounds what the air scatters by a multiple of the light around.
//!
//! Reflections are traced too, at half the picture's size: rays the
//! title's screen-space march resolves (`CS_ResolveScreenSpace`) take the
//! light seen on screen; the others go to the structures, find nothing, and
//! `CS_RayMiss` gives each the sky's light from the sky's cube maps (in a
//! cutscene frame, capture haze2: 10 to 30 against 0.01 to 0.1 for the room
//! the eyes and floors are in, and blue). `VICTORY_AMBIENT_SPECULAR` puts in,
//! right after that program, the same estimate taken along the reflected
//! direction ([`Role::Miss`]); the screen-space resolve that comes next
//! still writes what it found over it.

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};

/// Programs of the title the stand-in follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// Resolves the diffuse light.
    Resolve,
    /// Keeps the light visible surfaces send out.
    Radiance,
    /// Adds the lamps' light to what the air scatters (the last program
    /// that writes that volume before it is summed up along the view).
    Air,
    /// Gives the reflection rays that found nothing the sky's light
    /// (`CS_RayMiss`, not `CS_RayMiss_Volumetrics` nor the screen probes').
    Miss,
    /// Keeps the reflection history (`CS_UpdateHistory`, dispatched indirectly).
    /// Without rays every glossy texel holds the missed ray's sky: glowing eyes
    /// and an oily white sheen on wooden floors indoors (`VICTORY_REFLECT_MOST`).
    Reflect,
    /// Filters the light of transparent surfaces and particles, a 3D volume
    /// before the eye (`CS_SpatialFilterAlpha`; `VICTORY_AMBIENT_ALPHA`).
    Alpha,
}

/// The program's part in this, by its name in the container.
pub(crate) fn role(container: &[u8]) -> Option<Role> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if has(b"CS_ScreenProbes_TemporalResolve") {
        Some(Role::Resolve)
    } else if has(b"CS_CacheScreenSpaceRadiance") {
        Some(Role::Radiance)
    } else if has(b"CS_AccumulateLocalLightInscatteringVolume") {
        Some(Role::Air)
    } else if has(b"CS_UpdateHistory") {
        Some(Role::Reflect)
    } else if has(b"CS_SpatialFilterAlpha") {
        Some(Role::Alpha)
    } else if is_miss(container) {
        Some(Role::Miss)
    } else {
        None
    }
}

/// `CS_RayMiss_` and the eight hex digits of a variant's hash.
fn is_miss(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_RayMiss_";
    container.windows(NAME.len() + 9).any(|w| {
        w.starts_with(NAME) && w[NAME.len()..NAME.len() + 8].iter().all(u8::is_ascii_hexdigit) && w[NAME.len() + 8] == b'_'
    })
}

/// Where the resolve writes the diffuse light (R9G9B9E5 as 32-bit integers)
/// and reads the scene's depth, and where the other writes the light of
/// visible surfaces: root parameter and place in its table, in dwords.
pub(crate) const LIGHT: (u8, u32) = (1, 176);
pub(crate) const DEPTH: (u8, u32) = (0, 464);
pub(crate) const RADIANCE: (u8, u32) = (1, 16);
/// Where the light the air scatters is.
pub(crate) const AIR: (u8, u32) = (1, 32);
/// Where `CS_UpdateHistory` keeps reflections (R32_UINT holding R9G9B9E5;
/// from ProjectLeonida/mandy ce55bf1c).
pub(crate) const REFLECTIONS: (u8, u32) = (1, 40);
/// Where `CS_SpatialFilterAlpha` writes the light of transparent surfaces and
/// particles (3D R11G11B10_FLOAT; from ProjectLeonida/mandy 915f7654).
pub(crate) const ALPHA: (u8, u32) = (1, 24);
/// Where the resolve's 288-byte view constants live (for `VICTORY_AMBIENT_MEMORY`).
pub(crate) const VIEW: (u8, u32) = (1, 0);
/// Where the miss program writes the reflected light (R11G11B10, half the
/// picture's size) and where it reads the depth it is given (a 32-bit depth
/// of the picture's size).
pub(crate) const MISS_LIGHT: (u8, u32) = (1, 104);
pub(crate) const MISS_DEPTH: (u8, u32) = (0, 1000);
/// The miss program's first root constant: which surfaces its rays are of.
pub(crate) const MISS_OPAQUE: u32 = 0;
pub(crate) const MISS_ALPHA: u32 = 1;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Set {
    Off,
    Estimate(f32),
    Constant(f32),
}

fn parse(set: &str) -> Set {
    let set = set.trim();
    let number = |t: &str| t.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0);
    match set.strip_prefix("constant:") {
        Some(level) => number(level).map_or(Set::Off, Set::Constant),
        None => number(set).map_or(Set::Off, Set::Estimate),
    }
}

fn set() -> Set {
    static SET: OnceLock<Set> = OnceLock::new();
    *SET.get_or_init(|| parse(&std::env::var("VICTORY_AMBIENT").unwrap_or_default()))
}

/// Without rays the configured stand-ins run normally. With software rays
/// the opt-in band applies to the diffuse passes alone.
pub(crate) fn on(role: Role) -> bool {
    let any = set() != Set::Off || specular().is_some();
    let band = band_now().is_some();
    if !any && !band {
        return false;
    }
    if crate::hwrt::active() {
        return false;
    }
    runs(role, any, crate::pipeline::builder_runs(), band)
}

fn runs(role: Role, any: bool, builder: bool, band: bool) -> bool {
    if builder {
        band && matches!(role, Role::Resolve | Role::Radiance)
    } else {
        any
    }
}

/// With ray tracing (`VICTORY_AMBIENT_RT=<least>[,<most>[,<level>]]`; unset: off, the
/// title's own light whenever the builder runs): the diffuse light the
/// title's resolve leaves is kept between `least` and `most` times the
/// estimate, its detail inside the band, its swings and black rooms not.
/// An explicit level controls the estimate. The two-field configuration
/// takes the level from `VICTORY_AMBIENT` when it is an estimate.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Band {
    least: f32,
    most: f32,
    level: Option<f32>,
}

/// What `VICTORY_AMBIENT_RT` is when only `VICTORY_AB` names it.
#[cfg(feature = "diagnostics")]
const BAND: Band = Band { least: 0.7, most: 1.5, level: None };

fn parse_band(set: &str) -> Option<Band> {
    if set.trim() == "0" {
        return None;
    }
    let mut parts = set.split(',').map(|p| p.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0));
    let least = parts.next().flatten()?;
    // The top is never under the floor; a missing top is four times, as without rays.
    let most = parts.next().flatten().unwrap_or(4.0).max(least).max(1e-3);
    let level = parts.next().flatten().filter(|v| *v > 0.0);
    Some(Band { least, most, level })
}

fn rt_band() -> Option<Band> {
    static SET: OnceLock<Option<Band>> = OnceLock::new();
    *SET.get_or_init(|| {
        let text = std::env::var("VICTORY_AMBIENT_RT").ok()?;
        let band = parse_band(&text)?;
        tracing::info!(
            least = band.least,
            most = band.most,
            level = band.level.unwrap_or_else(|| band_level(set())),
            "the stand-in keeps the traced indirect light in a band (VICTORY_AMBIENT_RT)"
        );
        Some(band)
    })
}

/// The band now: with `VICTORY_AB` naming `VICTORY_AMBIENT_RT` (diagnostics
/// builds), on and off while the title runs, at its value or 0.7,1.5.
fn band_now() -> Option<Band> {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_AMBIENT_RT") {
        return on.then(|| rt_band().unwrap_or(BAND));
    }
    rt_band()
}

fn band_level(set: Set) -> f32 {
    match set {
        Set::Estimate(level) => level,
        _ => 0.8,
    }
}

/// With rays and a band, the band's; else at least the estimate and at most
/// four times it.
fn bounds_of(band: Option<Band>, builder: bool) -> (f32, f32) {
    match band {
        Some(b) if builder => (b.least, b.most),
        _ => (1.0, 4.0),
    }
}

/// `VICTORY_AMBIENT_SPECULAR=<share>[,<sky>]`: reflections whose rays found
/// nothing take `share` of the estimate along the reflected direction
/// instead of the sky's light; `sky` (0 to 1, 0 if not given) of them stays
/// the title's sky, made no brighter than the estimate. Unset or 0: the
/// title's sky.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Specular {
    share: f32,
    sky: f32,
}

fn parse_specular(set: &str) -> Option<Specular> {
    let mut parts = set.split(',').map(|t| t.trim().parse::<f32>().ok().filter(|v| v.is_finite()));
    let share = parts.next().flatten().filter(|v| *v > 0.0)?;
    let sky = parts.next().flatten().map_or(0.0, |v| v.clamp(0.0, 1.0));
    Some(Specular { share, sky })
}

fn specular() -> Option<Specular> {
    static SET: OnceLock<Option<Specular>> = OnceLock::new();
    *SET.get_or_init(|| parse_specular(&std::env::var("VICTORY_AMBIENT_SPECULAR").unwrap_or_default()))
}

/// Whether the reflections' stand-in prefers the depth plane of the frame's
/// live depth-stencil target over `MISS_DEPTH` (`VICTORY_AMBIENT_MISS_DEPTH=usual`
/// restores the old order; on by default). On Series S interiors, `MISS_DEPTH`
/// can point to an unwritten all-zero texture, causing matte floors, tabletops
/// and glass to reflect the bright sky (ported from readmet3xt-lab/foxhound).
pub(crate) fn miss_frame_depth() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VICTORY_AMBIENT_MISS_DEPTH").is_ok_and(|v| v.trim() == "usual"))
}

/// Whether the reflections' stand-in reads the depth kept by `Role::Resolve`
/// beside the depth available when `CS_RayMiss` runs
/// (`VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH=0` disables; on by default).
fn kept_depth() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH").is_none_or(|v| v != "0"))
}

/// Probe-garbage colour filter (`VICTORY_AMBIENT_FILTER`: 0 none, 1 magenta
/// and deep blue [default], 2 neon green too). Ported from foxhound / xmem.
fn garbage() -> u32 {
    static SET: OnceLock<u32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_FILTER").unwrap_or_default();
        let kinds = set.trim().parse().ok().filter(|v: &u32| *v <= 2).unwrap_or(1);
        if kinds != 1 {
            tracing::info!(
                kinds,
                "probe colours taken as garbage: 0 none, 1 magenta and deep blue, 2 neon green too (VICTORY_AMBIENT_FILTER)"
            );
        }
        kinds
    })
}

/// Close-up room light floor (`VICTORY_AMBIENT_FLOOR=<share>[,<least>[,<max_dist_m>]]`,
/// e.g. `0.6,0.2,8`; off by default, 3 m when no distance is supplied). Prevents close views of indoor walls
/// and characters from darkening to grainy blue when a wall fills the screen
/// (ported from readmet3xt-lab/foxhound).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Floor {
    share: f32,
    least: f32,
    max_dist_m: f32,
}

fn parse_floor(v: Option<&str>) -> Floor {
    let number = |s: Option<&str>| s.and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite() && *v > 0.0);
    let mut parts = v.unwrap_or("").split(',');
    let share = number(parts.next()).map_or(0.0, |v| v.min(1.0));
    let least = number(parts.next()).filter(|_| share > 0.0).map_or(0.0, |v| v.min(4.0));
    let max_dist_m = parts
        .next()
        .and_then(|p| p.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map_or(3.0, |v| v.clamp(2.0, 16.0));
    Floor { share, least, max_dist_m }
}

fn floor_set() -> Floor {
    static SET: OnceLock<Floor> = OnceLock::new();
    *SET.get_or_init(|| parse_floor(std::env::var("VICTORY_AMBIENT_FLOOR").ok().as_deref()))
}

const STATS_BYTES: u64 = 24;

fn floor_line(stats: usize) {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if last.is_some_and(|t| now.duration_since(t).as_secs() < 5) {
        return;
    }
    *last = Some(now);
    let p = stats as *mut u32;
    // SAFETY: mapped host-readable `stats` buffer of at least `STATS_BYTES`.
    let [frames, rose, level, dist, held] = std::array::from_fn(|k| unsafe { p.add(k).read_volatile() });
    // SAFETY: as above.
    unsafe {
        p.write_volatile(0);
        p.add(1).write_volatile(0);
        p.add(4).write_volatile(0);
    }
    if frames > 0 {
        let Floor { share, least, max_dist_m } = floor_set();
        tracing::info!(
            frames,
            rose,
            held,
            level = f32::from_bits(level),
            distance_m = f32::from_bits(dist),
            max_dist_m,
            "ambient floor (VICTORY_AMBIENT_FLOOR={share},{least},{max_dist_m}), last 5 s: in {rose} of {frames} frames it lit a close view; \
             in {held} the view had too little depth to tell (floor held); its level {:.3}, view {:.1} m deep",
            f32::from_bits(level),
            f32::from_bits(dist)
        );
    }
}

/// `VICTORY_AMBIENT_ONCE=1`: the estimate is one bounce of the light the
/// title's own lighting put there, not of the stand-in's too.
///
/// The light the visible surfaces send out (the estimate's source) is that of
/// the frame before, which the stand-in had raised: its own light comes back
/// to it, reflected. With a share `level` of what surfaces send out, and
/// surfaces sending out a share `a` of the light they get (`e` their own),
/// the light settles at `level * e / (1 - level * a)` instead of
/// `level * (a * l + e)`: at 0.8 and walls that send out 0.6, 1.9 times
/// one bounce, more near pale surfaces and lamps (the overexposed rooms).
/// With this switch the raise notes, at the 25 places of each cell that the
/// next keep reads, which share of the light there is the title's own; the
/// keep counts each place's light by that share. Light that is the
/// surface's own (lamps) is counted down as well where the stand-in raised
/// it: shortcut, no albedo to tell the two apart.
fn once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_ONCE").is_some_and(|v| v == "1"))
}

/// The most the air scatters, as a multiple of the light around
/// (`VICTORY_AMBIENT_AIR=<multiple>`; unset or 0: what the title has).
fn air() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_AIR").unwrap_or_default();
        set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0).unwrap_or(0.0)
    })
}

/// Opt-in chromatic probe-garbage scrub (`VICTORY_AMBIENT_CHROMA_SCRUB=1`; off
/// by default): drops acid-green and electric-cyan spikes left by unbuilt or
/// stale screen probes on thin foliage edges while preserving neutral daylight,
/// blue sky, coastal/deep water tones, warm lighting, and natural foliage
/// bounce.
fn chroma_scrub() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| chroma_scrub_for(std::env::var_os("VICTORY_AMBIENT_CHROMA_SCRUB").as_deref()))
}

fn chroma_scrub_for(env: Option<&std::ffi::OsStr>) -> bool {
    env.is_some_and(|v| v == "1")
}

/// Strength and radius of the creases' shade.
fn shade() -> [f32; 2] {
    static SET: OnceLock<[f32; 2]> = OnceLock::new();
    *SET.get_or_init(|| {
        let mut shade = [1.0, 0.6];
        let set = std::env::var("VICTORY_AMBIENT_SHADE").unwrap_or_default();
        for (to, v) in shade.iter_mut().zip(set.split(',')) {
            if let Ok(v) = v.trim().parse() {
                *to = v;
            }
        }
        shade
    })
}

/// Maximum reflection history brightness as a multiple of room light
/// (`VICTORY_REFLECT_MOST=<multiple>`; unset or 0: off). From ProjectLeonida/mandy ce55bf1c.
fn reflect_most() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_REFLECT_MOST")
            .unwrap_or_default()
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        if set > 0.0 {
            tracing::info!(most = set, "reflection history bounded by room light (VICTORY_REFLECT_MOST)");
        }
        set
    })
}

/// Maximum transparent/particle volume brightness as a multiple of room light
/// (`VICTORY_AMBIENT_ALPHA`; defaults to 1.0; 0 or off disables).
fn alpha() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = alpha_from(std::env::var("VICTORY_AMBIENT_ALPHA").ok().as_deref());
        if set > 0.0 {
            tracing::info!(most = set, "transparent/particle light volume bounded by room light (VICTORY_AMBIENT_ALPHA)");
        }
        set
    })
}

fn alpha_from(set: Option<&str>) -> f32 {
    set.unwrap_or("1")
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0)
}

/// Directional camera-frame light memory (`VICTORY_AMBIENT_MEMORY=<share>[,<seconds>]`;
/// unset or 0: off). Keeps 16x16 octahedral directions around the camera so turning toward
/// a bright window or dark floor does not swing the entire room's indirect light.
/// Ported from slaktarn/ReVIctory (GPL-3.0-or-later).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Memory {
    share: f32,
    fade: f32,
}

fn parse_memory(set: &str) -> Option<Memory> {
    let mut parts = set.split(',').map(|p| p.trim().parse::<f32>().ok());
    let share = parts.next().flatten().filter(|v| v.is_finite() && *v > 0.0)?.min(1.0);
    let fade = parts.next().flatten().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(20.0);
    Some(Memory { share, fade })
}

fn memory() -> Option<Memory> {
    static SET: OnceLock<Option<Memory>> = OnceLock::new();
    *SET.get_or_init(|| {
        let memory = parse_memory(&std::env::var("VICTORY_AMBIENT_MEMORY").unwrap_or_default());
        if let Some(m) = memory {
            tracing::info!(
                share = m.share,
                fade = m.fade,
                "the stand-in remembers the light by direction, by the title's camera (VICTORY_AMBIENT_MEMORY)"
            );
        }
        memory
    })
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Camera {
    right: [f32; 3],
    up: [f32; 3],
    away: [f32; 3],
    tan: [f32; 2],
}

/// Decodes the camera frame from the first 60 bytes of the resolve's view constants.
pub(crate) fn camera_from_view(bytes: &[u8]) -> Option<Camera> {
    let w = |i: usize| -> Option<f32> {
        Some(f32::from_le_bytes(bytes.get(i * 4..i * 4 + 4)?.try_into().ok()?))
    };
    let (tx, ty, pa, near, far) = (w(0)?, w(1)?, w(2)?, w(13)?, w(14)?);
    if ![tx, ty, pa, near, far].into_iter().all(f32::is_finite)
        || !(0.01..10.0).contains(&tx)
        || !(0.01..10.0).contains(&ty)
        || !(1e-4..100.0).contains(&near)
        || far <= near * 2.0
        || far >= 1e7
        || (pa - (-near * far / (far - near))).abs() > 0.01 * near
    {
        return None;
    }
    let norm = |v: [f32; 3]| -> Option<[f32; 3]> {
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        (l.is_finite() && l > 1e-4).then(|| v.map(|c| c / l))
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let away = norm([w(6)?, w(9)?, w(12)?])?;
    let right = norm([w(4)? / tx, w(7)? / tx, w(10)? / tx])?;
    let up = norm([w(5)? / ty, w(8)? / ty, w(11)? / ty])?;
    if dot(away, right).abs() > 0.05 || dot(away, up).abs() > 0.05 || dot(right, up).abs() > 0.05 {
        return None;
    }
    let right = norm(std::array::from_fn(|i| right[i] - dot(right, away) * away[i]))?;
    let up = norm(std::array::from_fn(|i| up[i] - dot(up, away) * away[i] - dot(up, right) * right[i]))?;
    Some(Camera { right, up, away, tan: [tx, ty] })
}

static CAMERA: Mutex<Option<(Camera, u64)>> = Mutex::new(None);

pub(crate) fn note_view(bytes: &[u8]) {
    let camera = camera_from_view(bytes);
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::info!(?camera, "the stand-in's memory: the title's camera"));
    if let Some(camera) = camera {
        *CAMERA.lock().unwrap_or_else(|e| e.into_inner()) = Some((camera, crate::host::now_ms()));
    }
}

fn camera() -> Option<Camera> {
    memory()?;
    let (camera, at) = (*CAMERA.lock().unwrap_or_else(|e| e.into_inner()))?;
    (crate::host::now_ms().saturating_sub(at) <= 500).then_some(camera)
}

pub(crate) fn wants_view() -> bool {
    memory().is_some()
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=35, b0), DescriptorTable(SRV(t0, flags=DESCRIPTORS_VOLATILE)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2), UAV(u3), UAV(u4), DescriptorTable(SRV(t1, flags=DESCRIPTORS_VOLATILE))"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; float once;
    uint chroma_scrub;
    float least;
    uint kept;
    uint garbage;
    float floor_least;
    float floor_share;
    float mem_share; float mem_fade; float mem_dt; float mem_jump;
    float rx; float ry; float rz; float ux; float uy; float uz; float fx; float fy; float fz;
    float cam_tx; float cam_ty; uint cam_ok; uint stencil_ready;
};
Texture2D<float> depth : register(t0);
#ifdef STENCIL
Texture2D<uint2> scene_stencil : register(t1);
bool interior_pixel(int2 p) {
    int2 q = clamp(p, int2(0, 0), int2(width, height) - 1);
    return (scene_stencil.Load(int3(q, 0)).g & 8u) != 0u;
}
#endif
// Cells: the light they send out (then, at CELLS, the slow mean), from
// CELLS + 1 on where they are, from SHARES on the share of the title's own
// light at each of the 25 places of a cell the keep reads (x; y: written).
// After FLOOR: directional memory (NOW, HARM[3], AROUND, TALLIED, BINS[256]).
#define SHARES (2 * CELLS + 1)
#define FLOOR (SHARES + 25 * CELLS)
#define MEM (FLOOR + 1)
#define NOW (MEM + 0)
#define HARM (MEM + 1)
#define AROUND (MEM + 4)
#define TALLIED (MEM + 5)
#define BINS (MEM + 16)
#define INTERIOR (BINS + 256)
RWStructuredBuffer<float4> cells : register(u1);
// Three a point: red, green and blue, each a mean and a direction.
RWStructuredBuffer<float4> points : register(u2);
// Scene depth kept by `Role::Resolve` (`keep_depth`) for `Role::Miss` (`kept`).
RWStructuredBuffer<float> depths : register(u3);
// Floor stats for host readback (`VICTORY_AMBIENT_FLOOR`).
RWStructuredBuffer<uint> stats : register(u4);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

// Fraction around a point from the stencil samples retained for this resolve.
float interior_fraction(float2 uv) {
    float2 grid = uv * float2(CX, CY) - 0.5;
    int2 cell = int2(floor(grid));
    float2 f = frac(grid);
    float cover = 0.0;
    [unroll]
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(cell + int2(k & 1, k >> 1), int2(0, 0), int2(CX - 1, CY - 1));
        float w = (k & 1 ? f.x : 1.0 - f.x) * (k >> 1 ? f.y : 1.0 - f.y);
        cover += w * cells[INTERIOR + uint(q.y * CX + q.x)].x;
    }
    return cover;
}

float interior_weight(float2 uv) {
    return smoothstep(0.55, 0.85, interior_fraction(uv));
}

float3 unpack(uint v) {
    return float3(v & 511, (v >> 9) & 511, (v >> 18) & 511) * exp2(float(v >> 27) - 24.0);
}
uint pack(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float top = max(c.r, max(c.g, c.b));
    int e = clamp(int(floor(log2(max(top, 1e-9)))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    if (top * scale >= 511.5) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9) | (m.b << 18) | (uint(e) << 27);
}

float3 octa(float2 e) {
    float3 v = float3(e, 1.0 - abs(e.x) - abs(e.y));
    if (v.z < 0.0) v.xy = (1.0 - abs(v.yx)) * float2(v.x >= 0.0 ? 1.0 : -1.0, v.y >= 0.0 ? 1.0 : -1.0);
    return v;
}
float3x3 cam_turn() {
    return float3x3(rx, ux, fx, ry, uy, fy, rz, uz, fz);
}
bool to_cell(float3 d, out float2 c) {
    c = 0.0;
    if (d.z <= 0.05) return false;
    c = float2((d.x / d.z / cam_tx + 1.0) * 0.5 * CX - 0.5, (1.0 - d.y / d.z / cam_ty) * 0.5 * CY - 0.5);
    return all(c >= -0.5) && all(c <= float2(CX, CY) - 0.5);
}
float3 remembered(float3 found, float3 all, float3 n) {
    if (mem_share <= 0.0 || cells[AROUND].a < 1.0) return found;
    float4 r = cells[HARM], g = cells[HARM + 1], b = cells[HARM + 2];
    float3 m = float3(r.w, g.w, b.w);
    float3 lit = m + 2.0 * float3(dot(r.xyz, n), dot(g.xyz, n), dot(b.xyz, n));
    lit = clamp(lit, 0.1 * m, 3.0 * m);
    float here = clamp(dot(all, LUMA) / max(dot(cells[NOW].rgb, LUMA), 1e-5), 0.25, 4.0);
    return lerp(found, lit * here, mem_share);
}

// The point seen at a texel, in metres from the eye (x right, y up, z away).
float3 seen(int2 p, float2 size) {
    int2 q = clamp(p, int2(0, 0), int2(size) - 1);
    float d = depth.Load(int3(q, 0));
    if (kept) d = max(d, depths[uint(q.y) * width + uint(q.x)]);
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

float finite_nonneg(float x) {
    uint bits = asuint(x);
    return ((bits & 0x7f800000u) == 0x7f800000u || x < 0.0) ? 0.0 : x;
}

float3 finite_nonneg3(float3 v) {
    return float3(finite_nonneg(v.r), finite_nonneg(v.g), finite_nonneg(v.b));
}

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = finite_nonneg3(radiance[p]);
        // Lamps and glints count, but not for everything.
#ifdef CLEAN
        c = min(c, float3(30.0, 30.0, 30.0));
#endif
        c /= max(1.0, dot(c, LUMA) / 20.0);
        // Not the stand-in's own light, reflected (`once`).
        float4 share = cells[SHARES + (at.y * CX + at.x) * 25 + y * 5 + x];
        sum += once > 0.0 && share.y > 0.0 ? c * saturate(share.x) : c;
    }
    cells[at.y * CX + at.x] = float4(sum / 25.0, 1.0);
}
groupshared float3 g_mean[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void mean(uint gi : SV_GroupIndex) {
    float3 sum = 0;
    for (uint i = gi; i < CELLS; i += 64) sum += cells[i].rgb;
    g_mean[gi] = sum;
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 32; s > 0; s >>= 1) {
        if (gi < s) g_mean[gi] += g_mean[gi + s];
        GroupMemoryBarrierWithGroupSync();
    }
    if (gi == 0) {
        float4 was = cells[CELLS];
        float3 now = g_mean[0] / CELLS;
        float3 updated = was.a > 0.0 ? lerp(was.rgb, now, follow) : now;
#ifdef CLEAN
        updated = min(updated, 2.0);
#endif
        cells[CELLS] = float4(updated, 1.0);
        cells[NOW] = float4(now, 1.0);
        if (floor_share > 0.0 && kept != 0 && width > 0 && height > 0) {
            float2 size = float2(width, height);
            float zsum = 0.0;
            uint zn = 0, there = 0;
            for (uint y = 0; y < 9; y++) for (uint x = 0; x < 16; x++) {
                int2 q = clamp(int2((float2(x, y) + 0.5) * size / float2(16, 9)), int2(0, 0), int2(size) - 1);
                float d = depths[uint(q.y) * width + uint(q.x)];
                float z = min(near / max(d, 1e-7), 1000.0);
                if (z > 0.0) { zsum += min(z, 50.0); zn++; }
                if (z < 50.0) there++;
            }
            float dist = zn > 0 ? zsum / zn : 50.0;
            float4 fl = cells[FLOOR];
            // Cap the floor reference to indoor-plausible luminance (<= 1.0 luma) and
            // gently relax while close so a hard cut from bright outdoor sun into an
            // indoor close-up cannot wash out the room.
            float3 capped_now = updated;
            float now_luma = dot(capped_now, LUMA);
            if (now_luma > 1.0) capped_now *= (1.0 / now_luma);
            bool unknown = there < 36 && fl.a >= 0.0 && any(fl.rgb != 0.0);
            float max_dist_m = air;
            float3 f = unknown ? fl.rgb : fl.a < 0.0 || dist >= max_dist_m || all(fl.rgb == 0.0) ? capped_now : max(lerp(fl.rgb, capped_now, 0.02), capped_now);
            float close = unknown ? fl.a : saturate((max_dist_m - dist) / max(2.0, max_dist_m * 0.5));
            cells[FLOOR] = float4(f, close);
            InterlockedAdd(stats[0], 1);
            if (unknown) InterlockedAdd(stats[4], 1);
            if (close > 0.0 && dot(f, LUMA) * floor_share > dot(updated, LUMA)) InterlockedAdd(stats[1], 1);
            stats[2] = asuint(dot(f, LUMA));
            stats[3] = asuint(dist);
        }
    }
}
groupshared float4 ga[256];
groupshared float4 gb[256];
groupshared float4 gc[256];
groupshared float4 gd[256];
void mem_reduce(uint t) {
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 128; s > 0; s >>= 1) {
        if (t < s) {
            ga[t] += ga[t + s];
            gb[t] += gb[t + s];
            gc[t] += gc[t + s];
            gd[t] += gd[t + s];
        }
        GroupMemoryBarrierWithGroupSync();
    }
}
float3 between_cells(float2 c) {
    c = clamp(c, float2(0.0, 0.0), float2(CX - 1, CY - 1));
    int2 a = int2(floor(c));
    int2 b = min(a + 1, int2(CX - 1, CY - 1));
    float2 f = c - float2(a);
    float3 p = cells[a.y * CX + a.x].rgb, q = cells[a.y * CX + b.x].rgb;
    float3 r = cells[b.y * CX + a.x].rgb, s = cells[b.y * CX + b.x].rgb;
    return lerp(lerp(p, q, f.x), lerp(r, s, f.x), f.y);
}
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void remember(uint t : SV_GroupIndex) {
    float3x3 world = cam_turn();
    float4 around = cells[AROUND];
    bool started = around.a >= 1.0;
    float2 o = (float2(t % 16, t / 16) + 0.5) / 16.0 * 2.0 - 1.0;
    float3 dw = normalize(octa(o));
    float3 lit = 0;
    float on = 0;
    for (uint i = 0; i < 9; i++) {
        float2 at;
        float3 dv = mul(normalize(octa(o + (float2(i % 3, i / 3) - 1.0) * (2.0 / 48.0))), world);
        if (to_cell(dv, at)) {
            lit += between_cells(at);
            on += 1.0;
        }
    }
    bool is_seen = on >= 5.0;
    lit = is_seen ? lit / on : 0.0;
    float4 bin = cells[BINS + t];
    bool is_kept = bin.a >= 1.0 && bin.a < 1.0 + mem_fade;
    ga[t] = is_seen ? float4(lit, 1.0) : 0.0;
    gb[t] = is_seen && is_kept ? float4(dot(lit, LUMA), dot(bin.rgb, LUMA), 1.0, 0.0) : 0.0;
    gc[t] = 0;
    gd[t] = 0;
    mem_reduce(t);
    float4 shown = ga[0];
    float3 pair = gb[0].xyz;
    GroupMemoryBarrierWithGroupSync();
    float a = max(pair.x, 1e-5), b = max(pair.y, 1e-5);
    bool jumped = !started || (mem_jump > 0.0 && pair.z >= 3.0 && max(a / b, b / a) > mem_jump);
    if (is_seen) {
        bin = float4(bin.a >= 1.0 && !jumped ? lerp(bin.rgb, lit, follow) : lit, 1.0);
    } else if (jumped) {
        bin = 0.0;
    } else if (bin.a >= 1.0) {
        bin.a += mem_dt;
    }
    cells[BINS + t] = bin;
    float3 p = octa(o);
    float lately = bin.a >= 1.0 ? exp(-(bin.a - 1.0) / max(mem_fade, 0.1)) : 0.0;
    float wt = lately / pow(length(p), 3.0);
    ga[t] = float4(bin.rgb * wt, wt);
    gb[t] = float4(bin.r * wt * dw, 0.0);
    gc[t] = float4(bin.g * wt * dw, 0.0);
    gd[t] = float4(bin.b * wt * dw, 0.0);
    mem_reduce(t);
    if (t == 0) {
        float whole = ga[0].w;
        float3 now = cells[NOW].rgb;
        float3 m = whole > 1e-6 ? ga[0].rgb / whole : now;
        whole = max(whole, 1e-6);
        cells[HARM] = float4(mul(gb[0].xyz / whole, world), m.r);
        cells[HARM + 1] = float4(mul(gc[0].xyz / whole, world), m.g);
        cells[HARM + 2] = float4(mul(gd[0].xyz / whole, world), m.b);
        float age = jumped ? 0.001 : (started ? around.a - 1.0 : 0.0) + mem_dt;
        cells[AROUND] = float4(m, 1.0 + age);
        cells[CELLS] = float4(m, 1.0);
        float4 was = cells[TALLIED];
        cells[TALLIED] = float4(shown.w, was.y + (jumped && started ? 1.0 : 0.0), 0.0, 0.0);
    }
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float2 center = (float2(at.xy) + 0.5) * size / float2(CX, CY);
    float3 p = seen(int2(center), size);
    uint cell = at.y * CX + at.x;
    cells[CELLS + 1 + cell] = float4(p, p.z * p.z);
#ifdef STENCIL
    float cover = 0.0;
    [unroll]
    for (int y = -1; y <= 1; y++) {
        [unroll]
        for (int x = -1; x <= 1; x++) {
            int2 q = int2(center + float2(x, y) * size / float2(CX * 3, CY * 3));
            cover += interior_pixel(q) ? (1.0 / 9.0) : 0.0;
        }
    }
    cells[INTERIOR + cell] = float4(p.z < 900.0 ? cover : 0.0, 0, 0, 0);
#endif
}
#endif

#ifdef GATHER
groupshared float4 g_pos[128];
groupshared float4 g_col[128];
[RootSignature(RS)]
[numthreads(16, 8, 1)]
void gather(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    bool valid = (at.x < PX && at.y < PY);
    float2 size = float2(width, height);
    float3 p = valid ? seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size) : float3(0.0, 0.0, 1.0);
#ifdef STENCIL
    float interior = (valid && p.z < 900.0 && interior_pixel(int2((float2(at.xy) + 0.5) * size / float2(PX, PY))))
        ? interior_weight((float2(at.xy) + 0.5) / float2(PX, PY)) : 0.0;
#endif
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float r2_q = 0.25 * r2;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    // CELLS = 64 * 36 = 2304 = 18 * 128 exact tiles; 128x less global bandwidth.
    for (uint base = 0; base < CELLS; base += 128) {
        g_pos[gi] = cells[CELLS + 1 + base + gi];
        g_col[gi] = cells[base + gi];
#ifdef STENCIL
        g_col[gi].w = cells[INTERIOR + base + gi].x;
#endif
        GroupMemoryBarrierWithGroupSync();
        if (valid) {
            [unroll(8)]
            for (uint j = 0; j < 128; j++) {
                float4 c = g_pos[j];
                float3 L = g_col[j].rgb;
                float3 d = c.xyz - p;
                float dd = dot(d, d);
                float w = c.w / (dd + r2);
#ifdef STENCIL
                // Near a doorway the old estimate fades back in smoothly.
                w *= lerp(1.0, lerp(0.05, 1.0, g_col[j].w), interior);
#endif
                float3 wdir = d * (w * rsqrt(dd + r2_q));
                whole += w;
                toward += wdir;
                light += w * L;
                red += L.r * wdir;
                green += L.g * wdir;
                blue += L.b * wdir;
            }
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (!valid) return;
    float inv_whole = 1.0 / max(whole, 1e-6);
    light *= inv_whole;
    toward *= inv_whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red * inv_whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green * inv_whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue * inv_whole - light.b * toward, light.b);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
// No more than a multiple of the light around: of the room as the last
// seconds showed it, and of the surface seen in this direction (towards a
// window the air outside may be as bright as the sky is).
[RootSignature(RS)]
[numthreads(8, 8, 2)]
void clear_air(uint3 at : SV_DispatchThreadID) {
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
    uint at0 = (q.y * PX + q.x) * 3;
    float3 seen_there = finite_nonneg3(float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w));
    float far = float(at.z) / float(d);
    float cap = air * lerp(dot(finite_nonneg3(cells[CELLS].rgb), LUMA), dot(seen_there, LUMA), far);
#ifdef CLEAN
    cap = min(cap, 0.5);
#endif
    float3 raw = scattered[at];
    bool bad = any((asuint(raw) & 0x7f800000u) == 0x7f800000u) || any(raw < 0.0);
    float3 c = bad ? finite_nonneg3(raw) : raw;
    float has = dot(c, LUMA);
    if (has > cap) {
        float weight = stencil_ready ? interior_weight((float2(at.xy) + 0.5) / float2(w, h)) : 1.0;
        scattered[at] = lerp(c, c * (cap / max(has, 1e-6)), weight);
    } else if (bad) {
        scattered[at] = c;
    }
}
#endif

#ifdef ALPHA
RWTexture3D<float3> alpha_light : register(u0);
groupshared uint gs_sky_cells[64];
groupshared float gs_alpha_sky;

// Effective brightness matching `LUMA` on neutral/warm hues while avoiding
// under-counting saturated blue/violet sky misses.
float energy(float3 c) {
    return max(dot(c, LUMA), 0.65 * max(c.r, max(c.g, c.b)));
}

// Bound transparent surfaces and particles in their 32x16x64 volume
// (`CS_SpatialFilterAlpha`): without RT structures, missed rays fill indoor
// dust/smoke/glass with bright blue sky radiance (`VICTORY_AMBIENT_ALPHA`).
// Ported from `lobomfz/VIctory-xmem` PR #186 + `ReTerryDavis/ReVIctory`
// `40b5f9c` (GPL-3.0).
[RootSignature(RS)]
[numthreads(8, 4, 2)]
void bound_alpha(uint3 at : SV_DispatchThreadID, uint gi : SV_GroupIndex) {
    uint sky_cnt = 0u;
    for (uint i = gi; i < CELLS; i += 64u) {
        if (cells[CELLS + 1 + i].z > 900.0) {
            sky_cnt += 1u;
        }
    }
    gs_sky_cells[gi] = sky_cnt;
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 32u; s > 0u; s >>= 1u) {
        if (gi < s) {
            gs_sky_cells[gi] += gs_sky_cells[gi + s];
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (gi == 0u) {
        gs_alpha_sky = smoothstep(0.03, 0.15, float(gs_sky_cells[0]) / float(CELLS));
    }
    GroupMemoryBarrierWithGroupSync();

    uint w, h, d;
    alpha_light.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    float3 c = alpha_light[at];
    if (any(isnan(c)) || any(isinf(c))) {
        alpha_light[at] = 0.0;
        return;
    }
    c = max(c, 0.0);
    float has = energy(c);
    if (has <= 0.0) return;

    float2 uv = (float2(at.xy) + 0.5) / float2(w, h);
    float2 g = uv * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float3 seen_there = 0;
    for (int k = 0; k < 4; k++) {
        int2 pt = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float bw = (k & 1 ? f.x : 1.0 - f.x) * (k >> 1 ? f.y : 1.0 - f.y);
        uint at0 = uint(pt.y * PX + pt.x) * 3u;
        seen_there += bw * float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
    }

    // Out of doors (open sky seen in the frame), any froxel column that sees
    // sky behind trees/foliage is open air, not a dark indoor room: do not let
    // shadowed tree silhouettes clamp sky froxels into 32x16 rectangular blocks.
    float2 cg = uv * float2(CX, CY) - 0.5;
    int2 c0 = int2(round(cg));
    float sky_w = 0.0, tot_w = 0.0;
    for (int dy = -1; dy <= 1; dy++) {
        for (int dx = -1; dx <= 1; dx++) {
            int2 cell = clamp(c0 + int2(dx, dy), int2(0, 0), int2(CX, CY) - 1);
            float wt = (dx == 0 && dy == 0) ? 2.0 : ((dx == 0 || dy == 0) ? 1.0 : 0.5);
            if (cells[CELLS + 1 + uint(cell.y * CX + cell.x)].z > 900.0) {
                sky_w += wt;
            }
            tot_w += wt;
        }
    }
    float local_sky = sky_w / max(tot_w, 1.0);

    float far = (float(at.z) + 0.5) / float(d);
    float3 slow = max(cells[CELLS].rgb, 0.0);
    float3 near_room = dot(slow, LUMA) > dot(seen_there, LUMA) ? seen_there : slow;
    float3 est = lerp(near_room, seen_there, far);
    float est_luma = max(dot(est, LUMA), 0.0);
    float cap = air * est_luma;

    float sky_open = local_sky * max(far, gs_alpha_sky);
    float tree_open = (local_sky > 0.0 && gs_alpha_sky > 0.0)
        ? smoothstep(0.02, 0.12, local_sky) * gs_alpha_sky
        : 0.0;
    float open = max(sky_open, tree_open);
    float top = lerp(cap, max(has, cap), open);
    if (has > top) {
        float scale = top / max(has, 1e-6);
        float3 clamped = c * scale;
        // When heavily clamped (sky miss indoors), shift the sky's blue/red
        // tint toward the room's own ambient hue without ever brightening past
        // the clamped luminance (`energy(c)` exceeds `LUMA` on saturated sky).
        if (est_luma > 1e-5) {
            float target_luma = min(top, dot(clamped, LUMA));
            float3 room_tint = est * (target_luma / est_luma);
            clamped = lerp(clamped, room_tint, saturate(1.0 - scale));
        }
        float weight = stencil_ready ? interior_weight(uv) : 1.0;
        alpha_light[at] = lerp(c, clamped, weight);
    }
}
#endif

#ifdef REFLECT
RWTexture2D<float3> reflected : register(u0);
// Each texel of the reflections' image (half the picture's size): the light
// the points around send along the reflected direction, as `raise` takes it
// along the normal; `level` is the share, `constant` the share of the
// title's sky kept, made no brighter than that.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void reflect_light(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float2 size = float2(width, height);
    int2 p = int2((float2(at.xy) + 0.5) * size / float2(w, h));
    float3 c = seen(p, size);
    // Nothing is reflected by the sky.
    if (c.z >= 999.0) return;
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    float3 v = normalize(c);
    float3 ray = v - 2.0 * dot(v, n) * n;
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float wgt = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += wgt * points[at0];
        sg += wgt * points[at0 + 1];
        sb += wgt * points[at0 + 2];
        sum += wgt;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    // Radiance from the first moments: three times the direction's share
    // for an even spread of directions, a little less for a smooth image.
    float3 found = all + 2.0 * float3(dot(sr.xyz, ray), dot(sg.xyz, ray), dot(sb.xyz, ray)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level;
    if (floor_share > 0.0) found = max(found, cells[FLOOR].rgb * floor_share * saturate(cells[FLOOR].a) * level);
    found = finite_nonneg3(found);
    float3 was = finite_nonneg3(reflected[at.xy]);
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    reflected[at.xy] = lerp(found, was, constant);
}
#endif

#ifdef BOUND
RWTexture2D<float3> reflected : register(u0);
// The same image where the scene's depth was not among the program's tables
// (no point, no normal, so no reflected direction): each texel takes the
// light the points around the surface seen there hold, whatever its
// direction, and the room's slow mean before any point was gathered
// (`strength`: 1 once they were). `level` and `constant` as above.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void bound_light(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float3 found = cells[CELLS].rgb;
    if (strength > 0.0) {
        uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
        uint at0 = (q.y * PX + q.x) * 3;
        float3 seen_there = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
        found = lerp(seen_there, found, 0.2);
    }
    found *= level;
    found = finite_nonneg3(found);
    float3 was = finite_nonneg3(reflected[at.xy]);
    if (chroma_scrub != 0) {
        if (was.g > 2.5 * max(was.r, was.b) && was.g > 0.02) was = 0.0;
        if (was.r < 0.35 * min(was.g, was.b) && max(was.g, was.b) > 0.02) was = 0.0;
    }
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    reflected[at.xy] = lerp(found, was, constant);
}
#endif

#ifdef GUARD_REFLECT
RWTexture2D<uint> kept_refl : register(u0);
// ProjectLeonida/mandy ce55bf1c: bound reflection history to a multiple of room
// light (`air` root constant) and desaturate extreme sky-miss hues on glossy
// indoor surfaces (wooden floors, character eyes).
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void guard_reflect(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    float3 c = finite_nonneg3(unpack(kept_refl[at.xy]));
    float y = dot(c, LUMA);
    float cap = air * max(dot(finite_nonneg3(cells[CELLS].rgb), LUMA), 0.05);
    if (y <= cap) return;
    float peak = max(c.r, max(c.g, c.b));
    c = lerp(c, y.xxx, saturate((peak / max(y, 1e-6) - 2.0) * 0.5));
    c *= cap / y;
    kept_refl[at.xy] = pack(c);
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void keep_depth(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    depths[at.y * width + at.x] = depth.Load(int3(at.xy, 0));
}
#if defined(DESPIKE) && !defined(CLEAN)
groupshared float s_was_luma[8][8];
#endif
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void raise(uint3 at : SV_DispatchThreadID, uint3 gt : SV_GroupThreadID) {
    int2 p = int2(at.xy);
    bool in_bounds = (at.x < width && at.y < height);
    float3 was = float3(0.0, 0.0, 0.0);
    if (in_bounds) {
        was = unpack(light[p]);
        was = (isnan(was) || isinf(was)) ? 0.0 : max(was, 0.0);
        // Magenta/violet garbage the probes' memory held (green far under red and
        // blue): dropped, as VIctory-Belobug-AMD does (ambient.rs, "Filter magenta
        // garbage probes"). Seen on an RTX 5080 as a purple-blue glow on a lit
        // sheet of paper in the prison cell; not an AMD-only fault.
        if (garbage >= 1 && was.g < 0.5 * min(was.r, was.b) && max(was.r, was.b) > 0.02) was = 0.0;
        // And the bluer kind of it (blue over 2.5x green and over red): left as
        // a faint violet by the line above. The sky's light keeps green above
        // 0.4x blue, sunsets keep blue low, so neither is touched.
        if (garbage >= 1 && was.b > 2.5 * was.g && was.b > was.r && was.b > 0.02) was = 0.0;
        if (garbage >= 2 && was.g > 1.8 * max(was.r, was.b) && was.g > 0.05) was = 0.0;
        if (chroma_scrub != 0) {
            // Opt-in chromatic probe-garbage scrub (`VICTORY_AMBIENT_CHROMA_SCRUB=1`):
            // acid-green (> 2.5x max(r, b)) and electric-cyan (r < 0.35 * min(g, b))
            // spikes left by unbuilt/stale screen probes on thin foliage edges.
            // Daylight, blue sky, coastal/deep water tones, warm sunset/lamp light,
            // and natural foliage bounce stay within these channel ratios.
            if (was.g > 2.5 * max(was.r, was.b) && was.g > 0.02) was = 0.0;
            if (was.r < 0.35 * min(was.g, was.b) && max(was.g, was.b) > 0.02) was = 0.0;
        }
    }
#if defined(DESPIKE) && !defined(CLEAN)
    // Race-free in-group LDS load: every thread reads only its own `light[p]`
    // before any thread writes `light[p]`, avoiding cross-group RAW races and
    // extra UAV texture loads. All 64 threads participate before any early return.
    s_was_luma[gt.y][gt.x] = dot(was, LUMA);
    GroupMemoryBarrierWithGroupSync();
#endif
    float2 size = float2(width, height);
    if (!in_bounds) return;
    float3 c = seen(p, size);
    // Skip distant sky pixels (>900 m) to avoid unnecessary neighbor depth/gather
    // work and leave sky diffuse output untouched (ReVIctory 40b5f9c, GPL-3.0).
    if (c.z > 900.0) {
        if (once > 0.0) {
            float2 gc = (float2(p) + 0.5) / size * float2(CX, CY);
            uint2 cell = min(uint2(gc), uint2(CX - 1, CY - 1));
            uint2 k = min(uint2((gc - float2(cell)) * 5.0), uint2(4, 4));
            uint2 q = uint2((float2(cell) + (float2(k) + 0.5) / 5.0) * size / float2(CX, CY));
            if (q.x == uint(p.x) && q.y == uint(p.y)) {
                cells[SHARES + (cell.y * CX + cell.x) * 25 + k.y * 5 + k.x] = float4(1.0, 0.0, 0.0, 0.0);
            }
        }
        return;
    }
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    // How open it is (as in beloooo's cd9f78ce).
    float open = 1.0;
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int N = 12;
        float inv_r2 = 1.0 / max(radius * radius, 1e-6);
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float sa, ca;
            sincos(a, sa, ca);
            float2 o = float2(ca, sa) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) * rsqrt(vv + 1e-6) * saturate(1.0 - vv * inv_r2);
        }
        open = saturate(1.0 - strength * 2.0 * sum / N);
    }
    float3 found;
    if (constant > 0.0) {
        found = float3(1.0, 0.98, 0.94) * constant * open;
        light[p] = pack(found);
        return;
    }
    // Between the four points around, those at its own depth first; which
    // four is dithered a little.
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float w = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += w * points[at0];
        sg += w * points[at0 + 1];
        sb += w * points[at0 + 2];
        sum += w;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    found = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found = clamp(found, 0.2 * all, 2.5 * all);
    found = remembered(found, all, n);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level * open;
    float close = saturate(cells[FLOOR].a);
#ifdef STENCIL
    if (floor_share > 0.0 && interior_pixel(p) && c.z < 14.0) {
        float confidence = interior_weight((float2(p) + 0.5) / size);
        // Keep the original floor on bright surfaces. Only extend the falloff
        // in dark interiors and taper it to zero at the extended distance.
        float dark = 1.0 - smoothstep(0.10, 0.28, max(dot(was, LUMA), dot(found, LUMA)));
        float extended = 0.5 * (1.0 - smoothstep(7.0, 14.0, c.z));
        close = max(close, confidence * dark * extended);
    }
#endif
    if (floor_share > 0.0) found = max(found, cells[FLOOR].rgb * floor_share * close * level * open);
    if (floor_share > 0.0 && floor_least > 0.0)
        found = max(found, float3(1.0, 0.98, 0.94) * floor_least * close * open);
    found = (isnan(found) || isinf(found)) ? 0.0 : max(found, 0.0);
    // What the program left counts as far as it can be true: the sky's light
    // outdoors, not the blocks of other memory.
    float top = max(dot(found, LUMA) * most, 1e-6);
    float has = dot(was, LUMA);
    was *= min(1.0, top / max(has, 1e-6));
#if defined(DESPIKE) && !defined(CLEAN)
    // Race-free in-group 8-neighbor upper-median (r4, 4th largest of 8 at dist 2..4
    // strictly inside the 8x8 group): suppresses 1x1..3x3 stale indoor probe flecks
    // even on dim auto-exposed walls (floor 1e-4), while preserving broad lit walls,
    // straight/diagonal edges (>=5 matching neighbors), lamps, and dark shadows
    // without cross-group RAW races or keep() temporal brightness pulsing.
    float cur = dot(was, LUMA);
    uint gx = gt.x;
    uint gy = gt.y;
    uint xa = (gx >= 2u) ? (gx - 2u) : (gx + 4u);
    uint xb = (gx <= 5u) ? (gx + 2u) : (gx - 4u);
    uint ya = (gy >= 2u) ? (gy - 2u) : (gy + 4u);
    uint yb = (gy <= 5u) ? (gy + 2u) : (gy - 4u);
    float r0 = s_was_luma[ya][xa];
    float r1 = s_was_luma[ya][gx];
    float r2 = s_was_luma[ya][xb];
    float r3 = s_was_luma[gy][xa];
    float r4 = s_was_luma[gy][xb];
    float r5 = s_was_luma[yb][xa];
    float r6 = s_was_luma[yb][gx];
    float r7 = s_was_luma[yb][xb];
    #define CSWAP(a, b) { float lo = min(a, b); float hi = max(a, b); a = lo; b = hi; }
    CSWAP(r0, r1); CSWAP(r2, r3); CSWAP(r4, r5); CSWAP(r6, r7);
    CSWAP(r0, r2); CSWAP(r1, r3); CSWAP(r4, r6); CSWAP(r5, r7);
    CSWAP(r1, r2); CSWAP(r5, r6);
    CSWAP(r0, r4); CSWAP(r1, r5); CSWAP(r2, r6); CSWAP(r3, r7);
    CSWAP(r2, r4); CSWAP(r3, r5);
    CSWAP(r1, r2); CSWAP(r3, r4); CSWAP(r5, r6);
    #undef CSWAP
    float fluma = dot(found, LUMA);
    float ref_luma = max(r4, fluma);
    if (cur > max(ref_luma * 1.55, 1e-4)) {
        was *= (ref_luma * 1.20) / max(cur, 1e-6);
    }
#endif
    // Never under `least` times the estimate (1 without rays; the band's with them).
#ifdef CLEAN
    // Without ray tracing, stale probe tiles stay on near indoor surfaces and faces
    // through `max(was, found)`; take the estimate up close and blend `was` back in
    // past 100 m (fully by 250 m) for outdoor sky light (`VICTORY_AMBIENT_CLEAN=1`).
    float sky = saturate((c.z - 100.0) / 150.0);
    float3 now = lerp(found * least, max(was, found * least), sky);
#else
    float3 now = max(was, found * least);
#endif
    light[p] = pack(now);
    if (once > 0.0) {
        // At the places the next keep reads, the share of the light that is
        // the title's own.
        float2 gc = (float2(p) + 0.5) / size * float2(CX, CY);
        uint2 cell = min(uint2(gc), uint2(CX - 1, CY - 1));
        uint2 k = min(uint2((gc - float2(cell)) * 5.0), uint2(4, 4));
        uint2 q = uint2((float2(cell) + (float2(k) + 0.5) / 5.0) * size / float2(CX, CY));
        if (q.x == uint(p.x) && q.y == uint(p.y)) {
            float share = dot(was, LUMA) / max(dot(now, LUMA), 1e-6);
            cells[SHARES + (cell.y * CX + cell.x) * 25 + k.y * 5 + k.x] = float4(share, 1.0, 0.0, 0.0);
        }
    }
}
#endif
"#;

/// The passes' root constants (the `Set` cbuffer of [`SOURCE`]), and the
/// places in them of the band's top and floor (`most`, `least`).
const WORDS: usize = 35;
const MOST: usize = 9;
/// Air, alpha, or reflection parameter, or the distance knee for `mean`.
const ROLE_PARAMETER: usize = 10;
const LEAST: usize = 13;

/// Bytes of the cells' buffer, points' buffer, and kept-depth buffer.
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (3 * CELLS + 1 + 25 * CELLS + 1 + 16 + 256) * 16;
const POINT_BYTES: u64 = 160 * 90 * 48;
/// Kept depth buffer: one float per texel up to 2560x1440.
const DEPTH_BYTES: u64 = 2560 * 1440 * 4;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    remember: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    raise: ID3D12PipelineState,
    stencil: Option<[ID3D12PipelineState; 3]>,
    keep_depth: ID3D12PipelineState,
    air: ID3D12PipelineState,
    alpha: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    guard_reflect: ID3D12PipelineState,
    /// `None`: it did not compile (the others stand all the same).
    bound: Option<ID3D12PipelineState>,
    cells: ID3D12Resource,
    points: ID3D12Resource,
    depths: ID3D12Resource,
    /// Floor stats buffer and optional host-readable pointer (`VICTORY_AMBIENT_FLOOR`).
    stats: (ID3D12Resource, Option<usize>),
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

/// Opt-in near-surface indoor probe fix & lamp/cell/air clamps (`VICTORY_AMBIENT_CLEAN=1`).
fn clean() -> &'static str {
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_CLEAN").is_some_and(|v| v == "1")) {
        "#define CLEAN\n"
    } else {
        ""
    }
}

const DESPIKE_DEFINE: &str = "#define DESPIKE\n";

/// Opt-in 3x3 LDS isolated probe firefly despike without raising dark shadows
/// (`VICTORY_AMBIENT_DESPIKE=1`).
fn despike() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::value_is_on(std::env::var_os("VICTORY_AMBIENT_DESPIKE").as_deref()))
}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    let mut root: Option<ID3D12RootSignature> = None;
    let despike = if despike() { DESPIKE_DEFINE } else { "" };
    let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let code = crate::host::compile(&format!("#define {part}\n{}{despike}{SOURCE}", clean()), entry, s!("cs_5_1"))?;
        // SAFETY: the root signature is inside the shader; plain creations.
        unsafe {
            if root.is_none() {
                root = Some(device.CreateRootSignature(0, &code)?);
            }
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            device.CreateComputePipelineState(&desc)
        }
    };
    let keep = pipeline("KEEP", s!("keep"))?;
    let mean = pipeline("KEEP", s!("mean"))?;
    let remember = pipeline("KEEP", s!("remember"))?;
    let place = pipeline("PLACE", s!("place"))?;
    let gather = pipeline("GATHER", s!("gather"))?;
    let raise = pipeline("RAISE", s!("raise"))?;
    let keep_depth = pipeline("RAISE", s!("keep_depth"))?;
    let air = pipeline("AIR", s!("clear_air"))?;
    let alpha = pipeline("ALPHA", s!("bound_alpha"))?;
    let reflect = pipeline("REFLECT", s!("reflect_light"))?;
    let guard_reflect = pipeline("GUARD_REFLECT", s!("guard_reflect"))?;
    let bound = pipeline("BOUND", s!("bound_light"))
        .inspect_err(|e| tracing::warn!(error = %e, "no stand-in for reflections without the scene's depth"))
        .ok();
    let stencil = (|| -> windows::core::Result<_> {
        Ok([pipeline("PLACE\n#define STENCIL", s!("place"))?,
            pipeline("GATHER\n#define STENCIL", s!("gather"))?,
            pipeline("RAISE\n#define STENCIL", s!("raise"))?])
    })().inspect_err(|e| tracing::warn!(error = %e, "no stencil-aware ambient passes")).ok();
    let made = |bytes| buffer(bytes).ok_or_else(windows::core::Error::empty);
    Ok(Pass {
        root: root.ok_or_else(windows::core::Error::empty)?,
        keep,
        mean,
        remember,
        place,
        gather,
        raise,
        stencil,
        keep_depth,
        air,
        alpha,
        reflect,
        guard_reflect,
        bound,
        cells: made(CELL_BYTES)?,
        points: made(POINT_BYTES)?,
        depths: made(DEPTH_BYTES)?,
        stats: (made(STATS_BYTES)?, None),
    })
}

static PASS: OnceLock<Option<Pass>> = OnceLock::new();

fn build() -> Option<Pass> {
    let host = host()?;
    let mut pass = make(&host.device, |bytes| host.uav_buffer(bytes))
        .inspect_err(|e| tracing::warn!(error = %e, "no stand-in for the indirect light"))
        .ok()?;
    if let Some((buffer, data)) = host.shared_buffer(STATS_BYTES) {
        // SAFETY: freshly mapped buffer of at least `STATS_BYTES`.
        unsafe { std::ptr::write_bytes(data, 0, STATS_BYTES as usize) };
        pass.stats = (buffer, Some(data as usize));
    }
    Some(pass)
}

/// Whether the passes are made by a thread of ours and left out until they
/// are (`VICTORY_AMBIENT_ASIDE=1`). Made by the list thread that first wants
/// them, the seven creations took the driver as long as the title's own
/// pipelines in a run with an empty cache, tens of seconds; the list threads
/// behind it waited too, the submission they were translating stood at the
/// head of the line, and the present behind it with the title's thread in it
/// past the title's 30 s watchdog.
fn aside() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_ASIDE").is_some_and(|v| v == "1"))
}

fn pass() -> Option<&'static Pass> {
    if !aside() {
        return PASS.get_or_init(build).as_ref();
    }
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| {
        let made = std::thread::Builder::new()
            .name("victory-ambient".into())
            .spawn(|| {
                let began = std::time::Instant::now();
                PASS.get_or_init(build);
                tracing::info!(
                    ms = began.elapsed().as_millis() as u64,
                    "the passes of the stand-in for the indirect light are made"
                );
            });
        if let Err(e) = made {
            tracing::warn!(error = %e, "no thread to make the stand-in for the indirect light");
            let _ = PASS.set(None);
        }
    });
    PASS.get()?.as_ref()
}

/// For the light of a mirror's view ([`crate::mirror`]): what the resolve's
/// stand-in gives a room, to be given to the mirror's view too. The cells
/// (their last one the slow mean of the light the picture sends out) and the
/// points (each colour's light at a place of the picture, in `w`), both
/// buffers in the unordered access state; the share of the estimate and the
/// constant. `None` while the stand-in is off or has kept no frame yet.
pub(crate) fn around() -> Option<(&'static ID3D12Resource, &'static ID3D12Resource, f32, f32)> {
    let (level, constant) = match set() {
        Set::Off => return None,
        Set::Estimate(level) => (level, 0.0),
        Set::Constant(level) => (0.0, level),
    };
    if constant == 0.0 && !KEPT.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let pass = pass()?;
    Some((&pass.cells, &pass.points, level, constant))
}

fn uav_barrier(list: &ID3D12GraphicsCommandList) {
    let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
    // SAFETY: an open list; the barrier names no resource.
    unsafe { crate::barstat::rb(list, &[barrier]) };
}

fn uav_barrier_for(list: &ID3D12GraphicsCommandList, resource: &ID3D12Resource) {
    let barrier = crate::host::uav_barrier(resource);
    // SAFETY: an open list and a live host buffer kept by the list.
    unsafe { crate::barstat::rb(list, &[barrier]) };
}

fn parse_neutral(value: &str) -> Option<f32> {
    value.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0).map(|v| v.min(2.0))
}

pub(crate) fn neutral_level() -> Option<f32> {
    static LEVEL: OnceLock<Option<f32>> = OnceLock::new();
    *LEVEL.get_or_init(|| parse_neutral(&std::env::var("VICTORY_PROBE_NEUTRAL").unwrap_or_default()))
}

fn neutral_image(role: Role, desc: &D3D12_RESOURCE_DESC) -> bool {
    role == Role::Resolve
        && desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.Format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT
        && desc.SampleDesc.Count == 1
        && desc.DepthOrArraySize == 1
        && desc.Width > 0 && desc.Width <= u64::from(u32::MAX) && desc.Height > 0
}

/// A default UAV uses mip zero; explicit views must name a 2D R32_UINT
/// mip-zero colour plane so full-resource dispatch bounds are valid.
pub(crate) fn neutral_uav(words: Option<&[u32; 10]>) -> bool {
    words.is_none_or(|d| crate::resource::pc_format(d[0]) == 42 && d[1] == 4 && d[4] == 0 && d[5] == 0)
}

const NEUTRAL_SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=3, b0), DescriptorTable(UAV(u0))"
cbuffer Params : register(b0) { float level; uint width; uint height; };
RWTexture2D<uint> light : register(u0);
uint pack(float3 c) {
    float peak = max(c.r, max(c.g, c.b));
    int exponent = max(-16, int(floor(log2(max(peak, 1e-9))))) + 1;
    float scale = exp2(float(exponent - 9));
    uint3 m = uint3(floor(c / scale + 0.5));
    if (max(m.r, max(m.g, m.b)) > 511) {
        exponent++; scale *= 2; m = uint3(floor(c / scale + 0.5));
    }
    return (uint(exponent + 15) << 27) | m.r | (m.g << 9) | (m.b << 18);
}
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void neutral(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    light[at.xy] = pack(float3(1.0, 0.98, 0.94) * level);
}
"#;

struct NeutralPass {
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

fn make_neutral(device: &ID3D12Device) -> windows::core::Result<NeutralPass> {
    let code = crate::host::compile(NEUTRAL_SOURCE, s!("neutral"), s!("cs_5_1"))?;
    // SAFETY: the shader contains its root signature; the code lives through creation.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        Ok(NeutralPass { root, pipeline: device.CreateComputePipelineState(&desc)? })
    }
}

/// Replaces only the diffuse probe UAV, before materials and the UI are composed.
/// Called after a direct nonempty dispatch, even when no matching depth exists.
pub(crate) fn neutral_after(list: &HostList, role: Role, desc: &D3D12_RESOURCE_DESC, image: D3D12_GPU_DESCRIPTOR_HANDLE) -> bool {
    let Some(level) = neutral_level().filter(|_| neutral_image(role, desc)) else { return false };
    // With rays (here only with `VICTORY_AMBIENT_RT`'s band, [`on`]) the
    // band's keep and raise run instead: the traced light is kept, not replaced.
    if crate::pipeline::rays_found() {
        return false;
    }
    static PASS: OnceLock<Option<NeutralPass>> = OnceLock::new();
    let Some(pass) = PASS.get_or_init(|| {
        make_neutral(&host()?.device)
            .inspect_err(|error| tracing::warn!(%error, "neutral probe replacement unavailable"))
            .ok()
    }) else { return false };
    let words = [level.to_bits(), desc.Width as u32, desc.Height];
    let l = &list.list;
    // SAFETY: the title just wrote this UAV; its heap remains set and its
    // lifetime is held by the title's dispatch. No depth descriptor is bound.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, 3, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, image);
        l.SetPipelineState(&pass.pipeline);
        l.Dispatch((desc.Width as u32).div_ceil(8), desc.Height.div_ceil(8), 1);
        uav_barrier(l);
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::info!(level, "neutral probe replacement recorded (VICTORY_PROBE_NEUTRAL)"));
    true
}

/// Whether the light of a frame has been kept: the estimate has something
/// to begin with.
static KEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Frame number, packed depth dimensions, and depth descriptor handle for which
/// `place`+`gather` already ran, so two passes reading the EXACT same depth view
/// in one frame share one `points` pass without cross-contaminating distinct
/// depth buffers (e.g. an unwritten `MISS_DEPTH` vs the live scene depth).
static GATHERED_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static GATHERED_DEPTH_SIZE: AtomicU64 = AtomicU64::new(0);
static GATHERED_DEPTH_PTR: AtomicU64 = AtomicU64::new(0);
/// Packed size and frame number of the scene depth kept by `keep_depth`.
static DEPTH_KEPT: AtomicU64 = AtomicU64::new(0);
static DEPTH_KEPT_IN: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_AMBIENT_SPECULAR_BOUND=1` (off by default): a dispatch of the miss
/// program whose tables hold the rays' image and no depth of the picture is
/// followed all the same, by [`without_depth`].
///
/// Why: in the title's first minutes (the office of the opening, sessions
/// 2026-11-28 00:37 and 00:45) the place of the depth held a 1x1 texture and
/// no table entry was a depth of twice the image's size, so the stand-in ran
/// in no frame for about three minutes: 241 to 570 dispatches every ten
/// seconds left with the sky's light, in a room a hundred times darker. Skin,
/// glasses and eyes mirrored the sky.
fn bound_asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_SPECULAR_BOUND").is_some_and(|v| v == "1"))
}

/// What the passes read and write, as views in the heap the list has set.
pub(crate) struct Views {
    /// The image the title's program just wrote.
    pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The scene's depth, for [`Role::Resolve`].
    pub(crate) depth: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// Optional scene stencil plane (`Texture2D<uint2>`) matching `depth_size`.
    pub(crate) stencil: Option<D3D12_GPU_DESCRIPTOR_HANDLE>,
    /// The size of the image, and how many slices it has.
    pub(crate) size: [u32; 2],
    pub(crate) slices: u32,
    /// The size of the depth (the image's but for [`Role::Miss`]).
    pub(crate) depth_size: [u32; 2],
}

/// For the line every ten seconds: what the stand-in for reflections did.
struct Said {
    /// Dispatches of the miss program it followed, frames they were in,
    /// and those it left as they were: of water, and before a frame's
    /// light was kept (or no tables).
    ran: AtomicU64,
    frames: AtomicU64,
    water: AtomicU64,
    not_ready: AtomicU64,
    /// Those followed without a depth ([`without_depth`]).
    bound: AtomicU64,
    last_frame: AtomicU64,
    /// Bit 0 opaque surfaces, 1 alpha, 2 water, 3 others.
    layers: AtomicU64,
}

static SAID_MISS: Said = Said {
    ran: AtomicU64::new(0),
    frames: AtomicU64::new(0),
    water: AtomicU64::new(0),
    not_ready: AtomicU64::new(0),
    bound: AtomicU64::new(0),
    last_frame: AtomicU64::new(u64::MAX),
    layers: AtomicU64::new(0),
};

/// Miss dispatches of layers not followed since the last line (`(layer, count)`).
static LEFT_LAYERS: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
const LEFT_LAYERS_MOST: usize = 16;
static LEFT_OTHERS: AtomicU64 = AtomicU64::new(0);

/// Extra layers followed besides opaque/alpha (`VICTORY_AMBIENT_SPECULAR_LAYERS=<csv>`).
pub(crate) fn follows_layer(layer: u32) -> bool {
    static LAYERS: OnceLock<Vec<u32>> = OnceLock::new();
    LAYERS
        .get_or_init(|| {
            std::env::var("VICTORY_AMBIENT_SPECULAR_LAYERS")
                .unwrap_or_default()
                .split(',')
                .filter_map(|s| {
                    let s = s.trim();
                    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => s.parse().ok(),
                    }
                })
                .collect()
        })
        .contains(&layer)
}

/// What came of a dispatch of the miss program, counted for the line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum MissNote {
    Ran(u32),
    Left(u32),
    NotReady,
    /// Followed without a depth ([`without_depth`]).
    Bound,
}

/// Counts what came of a dispatch of the miss program; every ten seconds an
/// info line says it, so a run shows that the stand-in ran and where.
pub(crate) fn note_miss(note: MissNote) {
    use AtomicOrdering::Relaxed;
    if specular().is_none() {
        return;
    }
    let s = &SAID_MISS;
    match note {
        MissNote::Ran(layer) => {
            s.ran.fetch_add(1, Relaxed);
            s.layers.fetch_or(1 << layer.min(3), Relaxed);
            let frame = crate::frame::current();
            if s.last_frame.swap(frame, Relaxed) != frame {
                s.frames.fetch_add(1, Relaxed);
            }
        }
        MissNote::Left(layer) => {
            s.water.fetch_add(1, Relaxed);
            let mut left = LEFT_LAYERS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = left.iter_mut().find(|(l, _)| *l == layer) {
                entry.1 += 1;
            } else if left.len() >= LEFT_LAYERS_MOST {
                LEFT_OTHERS.fetch_add(1, Relaxed);
            } else {
                tracing::info!(
                    layer = format_args!("{layer:#x}"),
                    "a miss dispatch of a layer the reflections' stand-in does not follow (VICTORY_AMBIENT_SPECULAR_LAYERS follows it)"
                );
                left.push((layer, 1));
            }
        }
        MissNote::NotReady => {
            s.not_ready.fetch_add(1, Relaxed);
        }
        MissNote::Bound => {
            s.bound.fetch_add(1, Relaxed);
        }
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let Some(since) = *last else {
        *last = Some(now);
        return;
    };
    if now.duration_since(since).as_secs_f32() < 10.0 {
        return;
    }
    *last = Some(now);
    let layers = s.layers.swap(0, Relaxed);
    let named: Vec<&str> = [(1, "opaque"), (2, "alpha"), (4, "water"), (8, "other")]
        .iter()
        .filter(|(bit, _)| layers & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    let by_layer: Vec<String> = {
        let mut left = LEFT_LAYERS.lock().unwrap_or_else(|e| e.into_inner());
        let mut said: Vec<String> = left.iter().filter(|(_, n)| *n > 0).map(|(l, n)| format!("{n} of layer {l:#x}")).collect();
        let others = LEFT_OTHERS.swap(0, Relaxed);
        if others > 0 {
            said.push(format!("{others} of other values"));
        }
        for entry in left.iter_mut() {
            entry.1 = 0;
        }
        said
    };
    let Specular { share, sky } = specular().unwrap_or(Specular { share: 0.0, sky: 0.0 });
    tracing::info!(
        "a stand-in for reflections (VICTORY_AMBIENT_SPECULAR={share},{sky}) in the last {:.0} s: \
         {} frames, {} dispatches of CS_RayMiss followed (surfaces: {}), each by an estimate along \
         the reflected direction put in right after it (before CS_ResolveScreenSpace); {} of layers it does not \
         follow ({}) and {} before a frame's light was kept left as the title had them; {} without a depth among their tables \
         given the light around instead, whatever its direction (VICTORY_AMBIENT_SPECULAR_BOUND=1: now {})",
        now.duration_since(since).as_secs_f32(),
        s.frames.swap(0, Relaxed),
        s.ran.swap(0, Relaxed),
        if named.is_empty() { "none".to_owned() } else { named.join(", ") },
        s.water.swap(0, Relaxed),
        if by_layer.is_empty() { "-".to_owned() } else { by_layer.join(", ") },
        s.not_ready.swap(0, Relaxed),
        s.bound.swap(0, Relaxed),
        if bound_asked() { "on" } else { "off" },
    );
}

/// After a dispatch of the miss program whose tables hold the rays' image
/// (`views.image`) and no depth of the picture, in `list` with the program's
/// view heap set ([`bound_asked`]). No point and no normal can be had, so no
/// reflected direction: every texel takes the light the points gathered
/// around the surface seen there (last frame's, by its place on screen), and
/// the room's slow mean before any were gathered. The screen-space resolve
/// that comes next still writes what it found over it, as after [`after`].
/// Replaces the list's compute root signature and pipeline; false if it
/// recorded nothing (the switch is off, or no frame's light was kept yet).
pub(crate) fn without_depth(list: &HostList, views: &Views) -> bool {
    use std::sync::atomic::Ordering;
    let Some(Specular { share, sky }) = specular() else {
        return false;
    };
    if !bound_asked() || !KEPT.load(Ordering::Relaxed) {
        return false;
    }
    let Some(pass) = pass() else {
        return false;
    };
    let Some(bound) = &pass.bound else {
        return false;
    };
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::info!(
            size = ?views.size,
            share,
            sky,
            "a stand-in for reflections without the scene's depth (VICTORY_AMBIENT_SPECULAR_BOUND=1)"
        );
    });
    list.keep(&pass.cells);
    list.keep(&pass.points);
    list.keep(&pass.depths);
    list.keep(&pass.stats.0);
    let gathered = if gathered_points_fresh(GATHERED_FRAME.load(Ordering::Acquire), crate::frame::current()) {
        1.0f32
    } else {
        0.0
    };
    let mut words = [0u32; WORDS];
    for (to, v) in words.iter_mut().zip([share, sky, gathered]) {
        *to = v.to_bits();
    }
    words[12] = u32::from(chroma_scrub());
    let l = &list.list;
    // SAFETY: an open list with the heap of the view set; the title's program
    // has just written the image through this view, so its texture is in the
    // state the view needs; the pass reads no depth (the table is given the
    // image's view, as the keep is: `draw.rs`); buffers the list keeps.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, WORDS as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, views.image);
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(5, pass.depths.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(6, pass.stats.0.GetGPUVirtualAddress());
        l.SetPipelineState(bound);
        l.Dispatch(views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
        uav_barrier(l);
    }
    true
}

/// The depthless reflection pass may use this or the previous frame's
/// points; when older it uses the current room mean.
fn gathered_points_fresh(gathered: u64, frame: u64) -> bool {
    gathered != u64::MAX && frame.checked_sub(gathered).is_some_and(|age| age <= 1)
}

/// After the title's program of that role, in `list` with the program's view
/// heap set. Replaces the list's compute root signature and pipeline; false
/// if it recorded nothing.
pub(crate) fn after(list: &HostList, role: Role, views: &Views) -> bool {
    use std::sync::atomic::Ordering;
    let Some(pass) = pass() else {
        return false;
    };
    // The share of the estimate, and the constant (for reflections: the
    // share of the title's sky kept); the keep runs for either stand-in.
    let set = set();
    let rt_band = band_now().filter(|_| !crate::hwrt::active() && crate::pipeline::builder_runs());
    let diffuse = matches!(role, Role::Radiance | Role::Resolve);
    let set = match rt_band {
        Some(band) if diffuse => Set::Estimate(band.level.unwrap_or_else(|| band_level(set))),
        Some(_) => return false,
        None => set,
    };
    let (level, constant) = match (role, set, specular()) {
        (Role::Miss, _, Some(s)) => (s.share, s.sky),
        (Role::Miss, _, None) => return false,
        (Role::Radiance, Set::Off, Some(_)) => (0.0, 0.0),
        (_, Set::Off, _) => return false,
        (_, Set::Estimate(level), _) => (level, 0.0f32),
        (_, Set::Constant(level), _) => (0.0, level),
    };
    let estimate = role == Role::Miss || constant == 0.0;
    if role != Role::Radiance && estimate && !KEPT.load(Ordering::Relaxed) {
        if role == Role::Miss {
            note_miss(MissNote::NotReady);
        }
        return false;
    }
    if role == Role::Air && (constant > 0.0 || air() == 0.0) {
        return false;
    }
    if role == Role::Alpha && (constant > 0.0 || alpha() == 0.0) {
        return false;
    }
    if role == Role::Reflect && (constant > 0.0 || reflect_most() == 0.0) {
        return false;
    }
    static SAID: Mutex<[u8; 6]> = Mutex::new([0; 6]);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        let n = &mut said[role as usize];
        if *n < 2 {
            *n += 1;
            tracing::info!(?role, size = ?views.size, level, constant, "a stand-in for the indirect light");
        }
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    list.keep(&pass.depths);
    list.keep(&pass.stats.0);
    let frame = crate::frame::current();
    let size_word = (u64::from(views.depth_size[0]) << 32) | u64::from(views.depth_size[1]);
    let kept_packed = DEPTH_KEPT.load(Ordering::Relaxed);
    let kept_recent = kept_packed != 0 && frame.wrapping_sub(DEPTH_KEPT_IN.load(Ordering::Relaxed)) <= 4;
    let kept = match role {
        Role::Miss => {
            kept_depth()
                && kept_packed == size_word
                && frame.wrapping_sub(DEPTH_KEPT_IN.load(Ordering::Relaxed)) <= 2
        }
        // In `Role::Radiance`, `t0` is bound to radiance (not depth); `mean` samples
        // the real scene depth kept in `depths` (`u3`) at `DEPTH_KEPT`'s dimensions.
        Role::Radiance => kept_recent,
        _ => false,
    };
    let (depth_w, depth_h) = if role == Role::Radiance {
        if kept_recent {
            ((kept_packed >> 32) as u32, kept_packed as u32)
        } else {
            (0, 0)
        }
    } else {
        (views.depth_size[0], views.depth_size[1])
    };
    let [strength, radius] = shade();
    let floats = [level, constant, strength, radius, 0.1, 0.45];
    let mut words = [0u32; WORDS];
    for (to, v) in words.iter_mut().zip(floats) {
        *to = v.to_bits();
    }
    let (least, most) = bounds_of(rt_band, rt_band.is_some());
    let Floor { share: floor_share, least: floor_least, max_dist_m } = if pass.stats.1.is_some() {
        floor_set()
    } else {
        Floor { share: 0.0, least: 0.0, max_dist_m: 3.0 }
    };
    words[6] = depth_w;
    words[7] = depth_h;
    words[8] = 0.04f32.to_bits();
    words[MOST] = most.to_bits();
    words[ROLE_PARAMETER] = match role {
        // mean runs only in Radiance, where the air/alpha/reflect passes do not.
        Role::Radiance => max_dist_m,
        Role::Alpha => alpha(),
        Role::Reflect => reflect_most(),
        _ => air(),
    }
    .to_bits();
    words[11] = if once() { 1.0f32 } else { 0.0 }.to_bits();
    words[12] = u32::from(chroma_scrub());
    words[LEAST] = least.to_bits();
    words[14] = u32::from(kept);
    words[15] = garbage();
    words[16] = floor_least.to_bits();
    words[17] = floor_share.to_bits();
    let mem_cam = if let Some(mem) = memory() {
        static LAST_MS: AtomicU64 = AtomicU64::new(0);
        let now_ms = crate::host::now_ms();
        let dt = if role == Role::Radiance {
            let prev = LAST_MS.swap(now_ms, Ordering::Relaxed);
            if prev == 0 { 1.0 / 30.0 } else { (now_ms.saturating_sub(prev) as f32 / 1000.0).clamp(0.001, 0.5) }
        } else {
            1.0 / 30.0
        };
        words[18] = mem.share.to_bits();
        words[19] = mem.fade.to_bits();
        words[20] = dt.to_bits();
        words[21] = 3.5f32.to_bits();
        if let Some(cam) = camera() {
            words[22] = cam.right[0].to_bits();
            words[23] = cam.right[1].to_bits();
            words[24] = cam.right[2].to_bits();
            words[25] = cam.up[0].to_bits();
            words[26] = cam.up[1].to_bits();
            words[27] = cam.up[2].to_bits();
            words[28] = cam.away[0].to_bits();
            words[29] = cam.away[1].to_bits();
            words[30] = cam.away[2].to_bits();
            words[31] = cam.tan[0].to_bits();
            words[32] = cam.tan[1].to_bits();
            words[33] = 1;
            true
        } else {
            false
        }
    } else {
        false
    };
    static STENCIL_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    let stencil = views.stencil.zip(pass.stencil.as_ref())
        .filter(|_| role == Role::Resolve && constant == 0.0);
    if role == Role::Resolve && stencil.is_none() {
        STENCIL_FRAME.store(u64::MAX, Ordering::Release);
    }
    words[34] = u32::from(STENCIL_FRAME.load(Ordering::Acquire) == frame);
    let l = &list.list;
    // SAFETY: an open list with the heap of the views set; the title's
    // program has just used both views, so their textures are in the states
    // these views need; buffers the list keeps.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, WORDS as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, views.depth);
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(5, pass.depths.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(6, pass.stats.0.GetGPUVirtualAddress());
        let run_scoped = |pso: &ID3D12PipelineState, x, y, z, res: &ID3D12Resource| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier_for(l, res);
        };
        let run_global = |pso: &ID3D12PipelineState, x, y, z| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier(l);
        };
        if let Some((handle, _)) = stencil {
            l.SetComputeRootDescriptorTable(7, handle);
        }
        let depth_key = views.depth.ptr ^ (u64::from(kept) << 63) ^ (u64::from(stencil.is_some()) << 62);
        let need_gather = || {
            let gathered = GATHERED_FRAME.load(Ordering::Acquire);
            gathered == u64::MAX
                || gathered != frame
                || GATHERED_DEPTH_SIZE.load(Ordering::Relaxed) != size_word
                || GATHERED_DEPTH_PTR.load(Ordering::Relaxed) != depth_key
        };
        let gather = || {
            let (place, gather) = stencil.map_or((&pass.place, &pass.gather), |(_, pso)| (&pso[0], &pso[1]));
            run_scoped(place, 8, 9, 1, &pass.cells);
            run_scoped(gather, 10, 12, 1, &pass.points);
            STENCIL_FRAME.store(if stencil.is_some() { frame } else { u64::MAX }, Ordering::Release);
            GATHERED_DEPTH_SIZE.store(size_word, Ordering::Relaxed);
            GATHERED_DEPTH_PTR.store(depth_key, Ordering::Relaxed);
            GATHERED_FRAME.store(frame, Ordering::Release);
        };
        match role {
            Role::Radiance => {
                run_scoped(&pass.keep, 8, 9, 1, &pass.cells);
                run_scoped(&pass.mean, 1, 1, 1, &pass.cells);
                if mem_cam {
                    run_scoped(&pass.remember, 1, 1, 1, &pass.cells);
                }
                KEPT.store(true, Ordering::Relaxed);
                if floor_share > 0.0
                    && let Some(data) = pass.stats.1
                {
                    floor_line(data);
                }
            }
            Role::Alpha => {
                run_global(&pass.alpha, views.size[0].div_ceil(8), views.size[1].div_ceil(4), views.slices.div_ceil(2));
            }
            Role::Air => {
                run_global(&pass.air, views.size[0].div_ceil(8), views.size[1].div_ceil(8), views.slices.div_ceil(2));
            }
            Role::Reflect => {
                run_global(&pass.guard_reflect, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
            Role::Resolve => {
                if constant == 0.0 && need_gather() {
                    gather();
                }
                let raise = stencil.map_or(&pass.raise, |(_, pso)| &pso[2]);
                run_global(raise, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
                if u64::from(views.depth_size[0]) * u64::from(views.depth_size[1]) * 4 <= DEPTH_BYTES {
                    run_scoped(
                        &pass.keep_depth,
                        views.depth_size[0].div_ceil(8),
                        views.depth_size[1].div_ceil(8),
                        1,
                        &pass.depths,
                    );
                    DEPTH_KEPT.store(size_word, Ordering::Relaxed);
                    DEPTH_KEPT_IN.store(frame, Ordering::Relaxed);
                }
            }
            Role::Miss => {
                if need_gather() {
                    gather();
                }
                run_global(&pass.reflect, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambient_alpha_defaults_on_and_respects_explicit_values() {
        assert_eq!(alpha_from(None), 1.0);
        assert_eq!(alpha_from(Some("1")), 1.0);
        assert_eq!(alpha_from(Some("12")), 12.0);
        for off in ["0", "off", "inf", "-1"] {
            assert_eq!(alpha_from(Some(off)), 0.0);
        }
    }

    #[test]
    fn despike_is_opt_in() {
        use crate::switch::value_is_on;
        use std::ffi::OsStr;

        assert!(!value_is_on(None));
        assert!(!value_is_on(Some(OsStr::new("0"))));
        assert!(value_is_on(Some(OsStr::new("1"))));
    }

    /// Every pass compiles: one that did not would take the stand-in away
    /// at the first frame (and the one without a depth, itself alone).
    #[test]
    fn the_passes_compile() {
        let passes = [
            ("KEEP", s!("keep")),
            ("KEEP", s!("mean")),
            ("KEEP", s!("remember")),
            ("PLACE", s!("place")),
            ("GATHER", s!("gather")),
            ("RAISE", s!("raise")),
            ("RAISE", s!("keep_depth")),
            ("PLACE\n#define STENCIL", s!("place")),
            ("GATHER\n#define STENCIL", s!("gather")),
            ("RAISE\n#define STENCIL", s!("raise")),
            ("ALPHA", s!("bound_alpha")),
            ("AIR", s!("clear_air")),
            ("REFLECT", s!("reflect_light")),
            ("GUARD_REFLECT", s!("guard_reflect")),
            ("BOUND", s!("bound_light")),
        ];
        for (part, entry) in passes {
            for extra in ["", DESPIKE_DEFINE, "#define CLEAN\n", "#define CLEAN\n#define DESPIKE\n"] {
                let code = crate::host::compile(&format!("#define {part}\n{extra}{SOURCE}"), entry, s!("cs_5_1"));
                assert!(code.is_ok(), "{part} ({extra:?}): {:?}", code.err());
            }
        }
    }

    #[test]
    fn neutral_probe_settings_and_image_scope() {
        for value in ["", "0", "off", "-1", "nan", "inf", "constant:0.3"] {
            assert_eq!(parse_neutral(value), None, "{value}");
        }
        assert_eq!(parse_neutral(" 0.3 "), Some(0.3));
        assert_eq!(parse_neutral("100"), Some(2.0));
        assert!(neutral_uav(None));
        let mut view = [0u32; 10];
        view[0] = 42;
        view[1] = 4;
        assert!(neutral_uav(Some(&view)));
        for (word, value) in [(0, 26), (1, 5), (4, 1), (5, 1)] {
            let mut invalid = view;
            invalid[word] = value;
            assert!(!neutral_uav(Some(&invalid)));
        }
        let image = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
            Width: 1280, Height: 720, DepthOrArraySize: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        assert!(neutral_image(Role::Resolve, &image));
        for role in [Role::Radiance, Role::Air, Role::Miss, Role::Reflect, Role::Alpha] {
            assert!(!neutral_image(role, &image));
        }
        for bad in [
            D3D12_RESOURCE_DESC { Width: 0, ..image },
            D3D12_RESOURCE_DESC { DepthOrArraySize: 2, ..image },
            D3D12_RESOURCE_DESC { Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R11G11B10_FLOAT, ..image },
            D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D, ..image },
        ] {
            assert!(!neutral_image(Role::Resolve, &bad));
        }
    }

    #[test]
    fn roles_memory_and_camera_decode_match_expectations() {
        assert_eq!(role(b"..CS_UpdateHistory_1234.."), Some(Role::Reflect));
        assert_eq!(role(b"..CS_SpatialFilterAlpha_08e7839f.."), Some(Role::Alpha));
        assert_eq!(role(b"..CS_VarianceFilterAlpha_b92710bc.."), None);
        assert_eq!(parse_memory("0.5,15"), Some(Memory { share: 0.5, fade: 15.0 }));
        assert_eq!(parse_memory("0.6"), Some(Memory { share: 0.6, fade: 20.0 }));
        assert_eq!(parse_memory("0"), None);
        assert_eq!(parse_memory(""), None);
        // Identity perspective camera: right=(1,0,0), up=(0,1,0), away=(0,0,1), tx=0.8, ty=0.45, near=0.1, far=1000.
        let mut words = [0.0f32; 15];
        words[0] = 0.8;
        words[1] = 0.45;
        words[2] = -0.1 * 1000.0 / (1000.0 - 0.1);
        words[4] = 0.8;
        words[8] = 0.45;
        words[12] = 1.0;
        words[13] = 0.1;
        words[14] = 1000.0;
        let bytes: Vec<u8> = words.iter().flat_map(|f| f.to_le_bytes()).collect();
        let cam = camera_from_view(&bytes).expect("valid perspective camera");
        assert!((cam.right[0] - 1.0).abs() < 1e-5);
        assert!((cam.up[1] - 1.0).abs() < 1e-5);
        assert!((cam.away[2] - 1.0).abs() < 1e-5);
        assert!((cam.tan[0] - 0.8).abs() < 1e-5);
        assert!((cam.tan[1] - 0.45).abs() < 1e-5);
    }

    #[test]
    fn neutral_probe_replaces_colour_without_depth_and_preserves_bounds() {
        use crate::indirect::tests::WarpHarness;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};

        let mut gpu = WarpHarness::new().expect("a D3D12 WARP adapter");
        let pass = make_neutral(&gpu.device).unwrap();
        let (initial, initial_bytes, _) = gpu.shared_buffer(256);
        let (readback, readback_bytes, _) = gpu.shared_buffer(256);
        // Synthetic RGB9E5: ~0.6 gray, bright gray, saturated RGB and magenta.
        // These catch both accidental luminance caps and colour rejection.
        let gray = (15u32 << 27) | 307 | (307 << 9) | (307 << 18);
        let bright = (19u32 << 27) | 256 | (256 << 9) | (256 << 18);
        let red = (19u32 << 27) | 256;
        let green = (19u32 << 27) | (256 << 9);
        let blue = (19u32 << 27) | (256 << 18);
        let magenta = red | blue;
        let sentinel = 0xdeadbeef;
        // SAFETY: live mapped buffers and D3D12 objects, all kept until the
        // submitted command list completes. No depth descriptor exists here.
        unsafe {
            std::ptr::copy_nonoverlapping([0, gray, bright, red, green, blue, magenta, sentinel].as_ptr(), initial_bytes.cast(), 8);
            let mut texture = None;
            gpu.device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 8, Height: 1, DepthOrArraySize: 1, MipLevels: 1,
                    Format: DXGI_FORMAT_R32_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST, None, &mut texture,
            ).unwrap();
            let texture: ID3D12Resource = texture.unwrap();
            let heap: ID3D12DescriptorHeap = gpu.device.CreateDescriptorHeap(
                &D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, ..Default::default()
                },
            ).unwrap();
            gpu.device.CreateUnorderedAccessView(
                &texture, None::<&ID3D12Resource>, None, heap.GetCPUDescriptorHandleForHeapStart(),
            );
            let placed = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(r),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R32_UINT, Width: 8, Height: 1, Depth: 1, RowPitch: 256,
                        },
                    },
                },
            };
            let image = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&texture),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let l = &gpu.list;
            l.CopyTextureRegion(&image, 0, 0, 0, &placed(&initial), None);
            crate::barstat::rb(l, &[crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            l.SetDescriptorHeaps(&[Some(heap.clone())]);
            l.SetComputeRootSignature(&pass.root);
            let mut words = [0u32; 3];
            words[0] = 0.3f32.to_bits();
            words[1] = 7;
            words[2] = 1;
            l.SetComputeRoot32BitConstants(0, 3, words.as_ptr().cast(), 0);
            l.SetComputeRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
            l.SetPipelineState(&pass.pipeline);
            l.Dispatch(1, 1, 1);
            crate::barstat::rb(l, &[crate::host::transition(&texture, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            l.CopyTextureRegion(&placed(&readback), 0, 0, 0, &image, None);
            gpu.submit_and_wait();
            let pixels = std::slice::from_raw_parts(readback_bytes.cast::<u32>(), 8);
            let rgb = |v: u32| {
                let scale = 2.0f32.powi((v >> 27) as i32 - 24);
                [v & 511, (v >> 9) & 511, (v >> 18) & 511].map(|n| n as f32 * scale)
            };
            let neutral = |pixel| {
                for (value, wanted) in rgb(pixel).iter().zip([0.3, 0.294, 0.282]) {
                    assert!((value - wanted).abs() < 0.002, "neutral ambient {:?}", rgb(pixel));
                }
            };
            for pixel in &pixels[..7] { neutral(*pixel); }
            assert_eq!(pixels[7], sentinel, "pixels outside the declared size stay intact");
            eprintln!("depth-free ambient readback: {:?}", rgb(pixels[0]));
        }
    }

    #[test]
    fn settings() {
        assert_eq!(parse(""), Set::Off);
        assert_eq!(parse("off"), Set::Off);
        assert_eq!(parse("0"), Set::Off);
        assert_eq!(parse("0.8"), Set::Estimate(0.8));
        assert_eq!(parse("constant:0.3"), Set::Constant(0.3));
        assert_eq!(parse("constant:nan"), Set::Off);
    }

    #[test]
    fn specular_settings() {
        assert_eq!(parse_specular(""), None);
        assert_eq!(parse_specular("0"), None);
        assert_eq!(parse_specular("off"), None);
        assert_eq!(parse_specular("1"), Some(Specular { share: 1.0, sky: 0.0 }));
        assert_eq!(parse_specular("0.6, 0.25"), Some(Specular { share: 0.6, sky: 0.25 }));
        assert_eq!(parse_specular("0.6,7"), Some(Specular { share: 0.6, sky: 1.0 }));
        assert_eq!(parse_specular("0.6,x"), Some(Specular { share: 0.6, sky: 0.0 }));
    }

    #[test]
    fn the_floor_switch_is_a_share_or_off() {
        let f = |share, least| Floor { share, least, max_dist_m: 3.0 };
        assert_eq!(parse_floor(None), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("0.6")), f(0.6, 0.0));
        assert_eq!(parse_floor(Some(" 0 ")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("off")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("2")), f(1.0, 0.0));
        assert_eq!(parse_floor(Some("0.6,0.3")), f(0.6, 0.3));
        assert_eq!(parse_floor(Some("0.6, 9")), f(0.6, 4.0));
        assert_eq!(parse_floor(Some("0,0.3")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("0.6,x")), f(0.6, 0.0));
    }

    #[test]
    fn the_band_with_rays() {
        assert_eq!(parse_band("0.7,1.5"), Some(Band { least: 0.7, most: 1.5, level: None }));
        assert_eq!(parse_band(" 1 , 1 "), Some(Band { least: 1.0, most: 1.0, level: None }));
        // The top is never under the floor; a missing top is four times.
        assert_eq!(parse_band("2,1"), Some(Band { least: 2.0, most: 2.0, level: None }));
        assert_eq!(parse_band("0.7"), Some(Band { least: 0.7, most: 4.0, level: None }));
        assert_eq!(parse_band("0,0"), Some(Band { least: 0.0, most: 1e-3, level: None }));
        assert_eq!(parse_band("0"), None);
        assert_eq!(parse_band("0.5,2.0,0.7"), Some(Band { least: 0.5, most: 2.0, level: Some(0.7) }));
        assert_eq!(parse_band(""), None);
        assert_eq!(parse_band("x,1"), None);
        assert_eq!(parse_band("-1,1"), None);
        let band = parse_band("0.7,1.5");
        // With rays, the band's; without (or no band), the old bounds.
        assert_eq!(bounds_of(band, true), (0.7, 1.5));
        assert_eq!(bounds_of(band, false), (1.0, 4.0));
        assert_eq!(bounds_of(None, true), (1.0, 4.0));
        assert_eq!(bounds_of(None, false), (1.0, 4.0));
    }

    #[test]
    fn only_diffuse_is_bounded_with_software_rays() {
        let all = [Role::Resolve, Role::Radiance, Role::Air, Role::Miss, Role::Reflect, Role::Alpha];
        for role in all {
            assert!(runs(role, true, false, false));
            assert!(!runs(role, false, false, true));
            assert!(!runs(role, true, true, false));
            assert_eq!(runs(role, false, true, true), matches!(role, Role::Resolve | Role::Radiance));
        }
    }

    #[test]
    fn depthless_reflections_accept_only_recent_gathered_points() {
        assert!(!gathered_points_fresh(u64::MAX, 42));
        assert!(gathered_points_fresh(42, 42));
        assert!(gathered_points_fresh(41, 42));
        assert!(!gathered_points_fresh(40, 42));
        assert!(!gathered_points_fresh(43, 42));
    }

    #[test]
    fn stencil_aware_floor_extends_only_confident_dark_interiors() {
        let smoothstep = |lo: f32, hi: f32, v: f32| {
            let t = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let boost = |bit: bool, fraction, distance, luma| {
            if !bit { return 0.0; }
            smoothstep(0.55, 0.85, fraction) * (1.0 - smoothstep(0.10, 0.28, luma))
                * 0.5 * (1.0 - smoothstep(7.0, 14.0, distance))
        };
        assert!(boost(true, 0.9, 8.7, 0.08) > boost(true, 0.9, 11.4, 0.08));
        assert!(boost(true, 0.9, 11.4, 0.08) > 0.0);
        assert_eq!(boost(false, 1.0, 8.7, 0.08), 0.0);
        assert_eq!(boost(true, 0.4, 8.7, 0.08), 0.0);
        assert_eq!(boost(true, 1.0, 8.7, 0.30), 0.0);
        assert_eq!(boost(true, 1.0, 14.0, 0.08), 0.0);
    }

    #[test]
    fn floor_defaults_to_three_metres_and_accepts_a_clamped_knee() {
        assert_eq!(parse_floor(Some("0.6,0.25")), Floor { share: 0.6, least: 0.25, max_dist_m: 3.0 });
        assert_eq!(parse_floor(Some("0.6,0.25,8")), Floor { share: 0.6, least: 0.25, max_dist_m: 8.0 });
        assert_eq!(parse_floor(Some("0.6,,1")).max_dist_m, 2.0);
        assert_eq!(parse_floor(Some("0.6,,20")).max_dist_m, 16.0);
        assert_eq!(parse_floor(Some("0.6,,NaN")).max_dist_m, 3.0);
    }

    /// The root signature, the cbuffer and the words written agree, and the
    /// band's top and floor go where the cbuffer has `most` and `least`.
    #[test]
    fn the_constants_agree() {
        assert!(SOURCE.contains(&format!("RootConstants(num32BitConstants={WORDS}, b0)")));
        let start = SOURCE.find("cbuffer Set").expect("the cbuffer");
        let block = &SOURCE[start..start + SOURCE[start..].find("};").expect("its end")];
        let block = &block[block.find('{').expect("its start") + 1..];
        let names: Vec<&str> =
            block.split(';').map(str::trim).filter(|d| !d.is_empty()).map(|d| d.rsplit(' ').next().unwrap_or(d)).collect();
        assert_eq!(names.len(), WORDS, "{names:?}");
        assert_eq!((names[MOST], names[ROLE_PARAMETER], names[LEAST]), ("most", "air", "least"), "{names:?}");
    }

    #[test]
    fn roles_by_name() {
        assert_eq!(role(b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), Some(Role::Resolve));
        assert_eq!(role(b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
        assert_eq!(role(b"CS_AccumulateLocalLightInscatteringVolume_7e2f5eef"), Some(Role::Air));
        assert_eq!(role(b"CS_TemporalResolve"), None);
        assert_eq!(role(b"..CS_RayMiss_de6b91a6_Wrapped.."), Some(Role::Miss));
        assert_eq!(role(b"..CS_RayMiss_Volumetrics_3c5d8c00_Wrapped.."), None);
        assert_eq!(role(b"..CS_ScreenProbe_RayMiss_80a88544_Wrapped.."), None);
    }

    /// The keep and raise as they act on the light, frame after frame, for
    /// surfaces that send out `a` of the light they get and the title's own
    /// light `title` on each (`VICTORY_AMBIENT_ONCE`'s model): the light it
    /// settles at on each surface.
    fn settle(level: f32, a: f32, title: &[f32], once: bool) -> Vec<f32> {
        let mut light = title.to_vec();
        let mut share = vec![1.0f32; title.len()];
        for _ in 0..500 {
            // Keep: what the surfaces sent out (the frame before), counted by
            // the share of the title's own light there with `once`.
            let sent: f32 = light
                .iter()
                .zip(&share)
                .map(|(l, s)| a * l * if once { *s } else { 1.0 })
                .sum::<f32>()
                / title.len() as f32;
            // Raise: never below the title's own light.
            for (i, t) in title.iter().enumerate() {
                light[i] = t.max(level * sent);
                share[i] = t / light[i].max(1e-6);
            }
        }
        light
    }

    /// Without it the stand-in's own light comes back to it: a lit wall and a
    /// dark one settle at `level a t / 2 / (1 - level a / 2)` on the dark one,
    /// a third more than one bounce at walls that send out 0.6, three
    /// quarters more at 0.9. With it, one bounce of the title's light.
    #[test]
    fn once_is_one_bounce_of_the_titles_light() {
        for a in [0.6f32, 0.9] {
            let one_bounce = 0.8 * a * 1.0 / 2.0;
            let fed = settle(0.8, a, &[1.0, 0.0], false)[1];
            let once = settle(0.8, a, &[1.0, 0.0], true)[1];
            assert!(
                (fed - one_bounce / (1.0 - 0.8 * a / 2.0)).abs() < 1e-4,
                "a={a}: fed back {fed}"
            );
            assert!((once - one_bounce).abs() < 1e-4, "a={a}: once {once}");
            assert!(fed > 1.3 * once);
        }
        // Where the title's light is above the estimate nothing changes.
        assert_eq!(settle(0.8, 0.6, &[1.0, 1.0], true), vec![1.0, 1.0]);
    }

    /// A single NaN, Inf, or negative channel is scrubbed without zeroing
    /// the remaining valid channels.
    #[test]
    fn scrub_channel_keeps_valid_channels() {
        let scrub = |v: [f32; 3]| -> [f32; 3] {
            v.map(|c| if c.is_nan() || c.is_infinite() { 0.0 } else { c.max(0.0) })
        };
        assert_eq!(scrub([f32::NAN, 0.4, 0.8]), [0.0, 0.4, 0.8]);
        assert_eq!(scrub([0.3, f32::INFINITY, 0.7]), [0.3, 0.0, 0.7]);
        assert_eq!(scrub([0.2, -0.5, 0.9]), [0.2, 0.0, 0.9]);
    }

    /// The passes compile with the system's compiler and the host takes them.
    #[test]
    fn the_passes_build() {
        let Some(host) = host() else {
            return;
        };
        make(&host.device, |bytes| host.uav_buffer(bytes)).expect("the passes");
    }

    fn pack_rgb9e5(c: [f32; 3]) -> u32 {
        let c = c.map(|v| v.clamp(0.0, 65408.0));
        let top = c[0].max(c[1]).max(c[2]);
        let mut e = (top.max(1e-9).log2().floor() as i32 + 16).clamp(0, 31);
        let mut scale = ((24 - e) as f32).exp2();
        if top * scale >= 511.5 {
            e = (e + 1).min(31);
            scale = ((24 - e) as f32).exp2();
        }
        let m = c.map(|v| ((v * scale + 0.5) as u32).min(511));
        m[0] | (m[1] << 9) | (m[2] << 18) | ((e as u32) << 27)
    }

    fn unpack_rgb9e5(v: u32) -> [f32; 3] {
        let scale = (((v >> 27) as f32) - 24.0).exp2();
        [
            (v & 511) as f32 * scale,
            ((v >> 9) & 511) as f32 * scale,
            ((v >> 18) & 511) as f32 * scale,
        ]
    }

    #[test]
    fn chroma_scrub_is_opt_in() {
        use std::ffi::OsStr;
        let s = OsStr::new;
        assert!(!chroma_scrub_for(None));
        assert!(!chroma_scrub_for(Some(s(""))));
        assert!(!chroma_scrub_for(Some(s("0"))));
        assert!(!chroma_scrub_for(Some(s("off"))));
        assert!(chroma_scrub_for(Some(s("1"))));
    }

    /// Runs the compiled `RAISE` compute shader on D3D12 hardware and WARP in
    /// both default (scrub off) and opt-in (`VICTORY_AMBIENT_CHROMA_SCRUB=1`)
    /// modes, proving:
    /// - default mode keeps existing magenta/violet probe filtering verbatim
    ///   while leaving acid-green/electric-cyan untouched;
    /// - opt-in mode additionally scrubs acid-green and electric-cyan spikes;
    /// - neutral daylight, blue sky, coastal/deep water tones, warm sunset/lamp
    ///   lighting, and natural/deep foliage bounce are preserved in both modes.
    #[test]
    fn raise_opt_in_chroma_scrub_filters_spikes_and_preserves_scene_tones_on_hardware_and_warp() {
        use crate::host::transition;
        use crate::indirect::tests::WarpHarness;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC,
        };
        use windows::core::Interface;

        let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
        if debug {
            let _ = host();
        }

        // Spatial estimate `found` is uniform (0.2, 0.2, 0.2), `most = 4.0`,
        // so `top = 0.8`. Every input below has luminance < 0.75 so the
        // luminance cap alone would NOT reject any of them.
        // Columns: (name, input rgb, scrubbed_when_off, scrubbed_when_on).
        let inputs: [(&str, [f32; 3], bool, bool); 12] = [
            ("magenta_garbage", [0.70, 0.05, 0.70], true, true),
            ("violet_garbage", [0.10, 0.10, 0.80], true, true),
            ("acid_green_garbage", [0.05, 0.70, 0.05], false, true),
            ("electric_cyan_garbage", [0.02, 0.60, 0.70], false, true),
            ("neutral_daylight", [0.55, 0.54, 0.52], false, false),
            ("blue_sky", [0.25, 0.42, 0.75], false, false),
            ("coastal_water", [0.22, 0.48, 0.56], false, false),
            ("deep_water", [0.16, 0.36, 0.58], false, false),
            ("warm_sunset", [0.75, 0.45, 0.22], false, false),
            ("warm_lamp", [0.78, 0.52, 0.28], false, false),
            ("natural_foliage_bounce", [0.28, 0.52, 0.24], false, false),
            ("deep_foliage_bounce", [0.24, 0.56, 0.22], false, false),
        ];

        let mut ran = 0;
        for (label, software) in [("hardware", false), ("warp", true)] {
            let Some(mut harness) = WarpHarness::on(software) else {
                eprintln!("no {label} D3D12 device; skipped");
                continue;
            };
            let pass = make(&harness.device, |bytes| Some(harness.default_uav(bytes)))
                .expect("ambient passes build");

            // SAFETY: plain D3D12 resource/descriptor creation and mapped buffers.
            unsafe {
                if let Ok(queue) = harness.device.cast::<ID3D12InfoQueue>() {
                    queue.ClearStoredMessages();
                }
                let make_buf = |heap_type, width, state| -> ID3D12Resource {
                    let mut res: Option<ID3D12Resource> = None;
                    harness
                        .device
                        .CreateCommittedResource(
                            &D3D12_HEAP_PROPERTIES {
                                Type: heap_type,
                                ..Default::default()
                            },
                            D3D12_HEAP_FLAG_NONE,
                            &D3D12_RESOURCE_DESC {
                                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                                Width: width,
                                Height: 1,
                                DepthOrArraySize: 1,
                                MipLevels: 1,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                                ..Default::default()
                            },
                            state,
                            None,
                            &mut res,
                        )
                        .unwrap();
                    res.unwrap()
                };
                let make_tex = |format, flags| -> ID3D12Resource {
                    let mut res: Option<ID3D12Resource> = None;
                    harness
                        .device
                        .CreateCommittedResource(
                            &D3D12_HEAP_PROPERTIES {
                                Type: D3D12_HEAP_TYPE_DEFAULT,
                                ..Default::default()
                            },
                            D3D12_HEAP_FLAG_NONE,
                            &D3D12_RESOURCE_DESC {
                                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                                Width: 12,
                                Height: 1,
                                DepthOrArraySize: 1,
                                MipLevels: 1,
                                Format: format,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Flags: flags,
                                ..Default::default()
                            },
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut res,
                        )
                        .unwrap();
                    res.unwrap()
                };

                let light = make_tex(
                    DXGI_FORMAT_R32_UINT,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                );
                let depth = make_tex(DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_NONE);
                let up_light = make_buf(
                    D3D12_HEAP_TYPE_UPLOAD,
                    256,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                let up_depth = make_buf(
                    D3D12_HEAP_TYPE_UPLOAD,
                    256,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                let up_cells = make_buf(
                    D3D12_HEAP_TYPE_UPLOAD,
                    CELL_BYTES,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                let up_points = make_buf(
                    D3D12_HEAP_TYPE_UPLOAD,
                    POINT_BYTES,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                let readback = make_buf(
                    D3D12_HEAP_TYPE_READBACK,
                    256,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );

                let mut ptr = std::ptr::null_mut();
                up_light.Map(0, None, Some(&mut ptr)).unwrap();
                for (i, &(_, rgb, _, _)) in inputs.iter().enumerate() {
                    ptr.cast::<u32>().add(i).write(pack_rgb9e5(rgb));
                }
                up_light.Unmap(0, None);

                up_depth.Map(0, None, Some(&mut ptr)).unwrap();
                for i in 0..12usize {
                    ptr.cast::<f32>().add(i).write(0.1);
                }
                up_depth.Unmap(0, None);

                up_cells.Map(0, None, Some(&mut ptr)).unwrap();
                std::ptr::write_bytes(ptr.cast::<u8>(), 0, CELL_BYTES as usize);
                let mean_at = ptr.cast::<f32>().add((CELLS as usize) * 4);
                std::ptr::copy_nonoverlapping([0.2f32, 0.2, 0.2, 1.0].as_ptr(), mean_at, 4);
                up_cells.Unmap(0, None);

                up_points.Map(0, None, Some(&mut ptr)).unwrap();
                let floats = ptr.cast::<f32>();
                let count = (POINT_BYTES / 16) as usize;
                for i in 0..count {
                    std::ptr::copy_nonoverlapping(
                        [0.0f32, 0.0, 0.0, 0.2].as_ptr(),
                        floats.add(i * 4),
                        4,
                    );
                }
                up_points.Unmap(0, None);

                let heap: ID3D12DescriptorHeap = harness
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        ..Default::default()
                    })
                    .unwrap();
                let step = harness
                    .device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize;
                let cpu0 = heap.GetCPUDescriptorHandleForHeapStart();
                let cpu1 = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: cpu0.ptr + step,
                };
                harness.device.CreateShaderResourceView(&depth, None, cpu0);
                harness.device.CreateUnorderedAccessView(
                    &light,
                    None::<&ID3D12Resource>,
                    None,
                    cpu1,
                );
                let gpu0 = heap.GetGPUDescriptorHandleForHeapStart();
                let gpu1 = D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: gpu0.ptr + step as u64,
                };

                let placed = |resource: &ID3D12Resource, format| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(resource),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: format,
                                Width: 12,
                                Height: 1,
                                Depth: 1,
                                RowPitch: 256,
                            },
                        },
                    },
                };
                let sub = |resource: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(resource),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: 0,
                    },
                };

                // Upload depth, cells, and points once.
                harness.list.CopyTextureRegion(
                    &sub(&depth),
                    0,
                    0,
                    0,
                    &placed(&up_depth, DXGI_FORMAT_R32_FLOAT),
                    None,
                );
                harness.list.CopyBufferRegion(&pass.cells, 0, &up_cells, 0, CELL_BYTES);
                harness.list.CopyBufferRegion(&pass.points, 0, &up_points, 0, POINT_BYTES);
                crate::barstat::rb(&harness.list, &[
                    transition(
                        &depth,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    ),
                    transition(
                        &pass.cells,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                    transition(
                        &pass.points,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                    transition(
                        &pass.depths,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                    transition(
                        &pass.stats.0,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                ]);
                harness.submit_and_wait();

                for scrub_on in [false, true] {
                    let list = &harness.list;
                    list.CopyTextureRegion(
                        &sub(&light),
                        0,
                        0,
                        0,
                        &placed(&up_light, DXGI_FORMAT_R32_UINT),
                        None,
                    );
                    crate::barstat::rb(list, &[transition(
                        &light,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    )]);

                    // RS: SRV(t0)=depth, UAV(u0)=light, UAV(u1)=cells, UAV(u2)=points, UAV(u3)=depths, UAV(u4)=stats.
                    let mut words = [0u32; WORDS];
                    words[0] = 1.0f32.to_bits(); // level
                    words[1] = 0.0f32.to_bits(); // constant
                    words[2] = 0.0f32.to_bits(); // strength
                    words[3] = 0.6f32.to_bits(); // radius
                    words[4] = 0.1f32.to_bits(); // near
                    words[5] = 0.45f32.to_bits(); // tan_y
                    words[6] = 12; // width
                    words[7] = 1; // height
                    words[8] = 0.04f32.to_bits(); // follow
                    words[9] = 4.0f32.to_bits(); // most
                    words[10] = 0.0f32.to_bits(); // air
                    words[11] = 0.0f32.to_bits(); // once
                    words[12] = u32::from(scrub_on); // chroma_scrub
                    words[LEAST] = 1.0f32.to_bits(); // least (without rays)
                    words[14] = 0; // kept
                    words[15] = 1; // garbage filter (magenta + blue)

                    list.SetDescriptorHeaps(&[Some(heap.clone())]);
                    list.SetComputeRootSignature(&pass.root);
                    list.SetPipelineState(&pass.raise);
                    list.SetComputeRoot32BitConstants(0, WORDS as u32, words.as_ptr().cast(), 0);
                    list.SetComputeRootDescriptorTable(1, gpu0);
                    list.SetComputeRootDescriptorTable(2, gpu1);
                    list.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(5, pass.depths.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(6, pass.stats.0.GetGPUVirtualAddress());
                    list.Dispatch(2, 1, 1);

                    crate::barstat::rb(list, &[transition(
                        &light,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    list.CopyTextureRegion(
                        &placed(&readback, DXGI_FORMAT_R32_UINT),
                        0,
                        0,
                        0,
                        &sub(&light),
                        None,
                    );
                    crate::barstat::rb(list, &[transition(
                        &light,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    harness.submit_and_wait();

                    readback.Map(0, None, Some(&mut ptr)).unwrap();
                    let got = std::slice::from_raw_parts(ptr.cast::<u32>(), 12);
                    for (i, &(name, input_rgb, scrub_off, scrub_when_on)) in
                        inputs.iter().enumerate()
                    {
                        let out_rgb = unpack_rgb9e5(got[i]);
                        let should_scrub = if scrub_on { scrub_when_on } else { scrub_off };
                        let want = if should_scrub {
                            [0.2, 0.2, 0.2]
                        } else {
                            input_rgb.map(|c| c.max(0.2))
                        };
                        for ch in 0..3 {
                            assert!(
                                (out_rgb[ch] - want[ch]).abs() < 0.015,
                                "{label} scrub={scrub_on} pixel {i} ({name}) ch {ch}: got {out_rgb:?}, want {want:?}"
                            );
                        }
                    }
                    readback.Unmap(0, None);
                }

                if let Ok(queue) = harness.device.cast::<ID3D12InfoQueue>() {
                    let mut severities = [
                        D3D12_MESSAGE_SEVERITY_CORRUPTION,
                        D3D12_MESSAGE_SEVERITY_ERROR,
                    ];
                    let filter = D3D12_INFO_QUEUE_FILTER {
                        AllowList: D3D12_INFO_QUEUE_FILTER_DESC {
                            NumSeverities: severities.len() as u32,
                            pSeverityList: severities.as_mut_ptr(),
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    queue.PushRetrievalFilter(&filter).unwrap();
                    assert_eq!(
                        queue.GetNumStoredMessagesAllowedByRetrievalFilter(),
                        0,
                        "{label}: D3D12 debug layer errors"
                    );
                    queue.PopRetrievalFilter();
                } else {
                    assert!(
                        !debug,
                        "{label}: expected D3D12 info queue under VICTORY_D3D12_DEBUG=1"
                    );
                }
            }
            ran += 1;
        }
        assert!(ran > 0, "no D3D12 device available for ambient chroma test");
    }
}
