//! Float output sanitization for colour exports and compute image stores.

use super::*;

/// `VICTORY_NAN_SCRUB`: `0` (unset or anything else, default off), `1`
/// (scrub pixel color outputs and float / known-float-pattern compute image
/// stores), or `2` (scrub every 32-bit `image_store` as float, to diagnose
/// non-float bit patterns).
///
/// Ported from upstream GPL-3.0 shader translator patches (`voidopcode/vilocity`
/// 598050b / 767369a, `felicienradio/cold-project-vi` ec62312, and
/// `aki-runtime` 01f6f31 by Aki-Developer).
fn nan_scrub_mode() -> u8 {
    #[cfg(test)]
    if let Some(mode) = TEST_NAN_SCRUB.get() {
        return mode;
    }
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_NAN_SCRUB").ok().as_deref().map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    })
}

fn nan_scrub() -> bool {
    nan_scrub_mode() != 0
}

/// Whether [`Lower::scrub_nan`] holds an infinity at the largest finite
/// half-float of its sign (`65504.0`) instead of zeroing it (default on;
/// `VICTORY_NAN_SCRUB_INF=0` zeros infinities too).
fn nan_scrub_holds_infinity() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_NAN_SCRUB_INF.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NAN_SCRUB_INF").is_none_or(|v| v != "0"))
}

/// Whether float [`image_store`](Lower::scrub_nan_stored) keeps infinities as
/// written (default on, matching compute distance/extinction sentinels) while
/// still scrubbing NaN to `0.0` (`VICTORY_NAN_SCRUB_STORE_INF=0` clamps infinities).
fn nan_scrub_stores_keep_infinity() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_NAN_SCRUB_STORE_INF.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NAN_SCRUB_STORE_INF").is_none_or(|v| v != "0"))
}

/// Whether NaN/Inf classification uses integer bit tests (default on so host
/// fast-math optimizers cannot fold `fcmp uno` away; `VICTORY_NAN_EXACT=0`
/// falls back to `fcmp uno`/`oeq`).
fn nan_exact() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_NAN_EXACT.get() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NAN_EXACT").is_none_or(|v| v != "0"))
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_NAN_SCRUB: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_NAN_SCRUB_INF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_NAN_SCRUB_STORE_INF: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_NAN_EXACT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

const HALF_MAX_BITS: u32 = 65504.0f32.to_bits();

impl<'a> Lower<'a> {
    /// Scrubs `NaN` (to `0.0`) and optionally infinities (to signed `65504.0`
    /// or `0.0`) on known float outputs (`VICTORY_NAN_SCRUB`).
    ///
    /// Ported from upstream GPL-3.0 shader translator patches (`voidopcode/vilocity`
    /// 598050b / 767369a, `felicienradio/cold-project-vi` ec62312, and
    /// `aki-runtime` 01f6f31 by Aki-Developer).
    pub(super) fn scrub_nan(&mut self, f: V) -> V {
        if !nan_scrub() {
            return f;
        }
        let c = self.cur;
        let zero = self.s.m.f32(0.0f32.to_bits());
        let bits = self.as_int(f);
        let mag_mask = self.s.m.i32(0x7FFF_FFFF);
        let abs_bits = self.s.m.bin(c, Bin::And, bits, mag_mask);
        let inf_bits = self.s.m.i32(0x7F80_0000);
        if !nan_scrub_holds_infinity() {
            let bad = if nan_exact() {
                self.s.m.cmp(c, pred::IUGE, abs_bits, inf_bits)
            } else {
                let a = self.unary(6, f);
                let inf = self.s.m.f32(0x7F80_0000);
                let is_nan = self.s.m.cmp(c, pred::UNO, f, f);
                let is_inf = self.s.m.cmp(c, pred::OEQ, a, inf);
                self.s.m.bin(c, Bin::Or, is_nan, is_inf)
            };
            return self.s.m.select(c, bad, zero, f);
        }
        let nan = if nan_exact() {
            self.is_nan_f32(f)
        } else {
            self.s.m.cmp(c, pred::UNO, f, f)
        };
        let infinite = if nan_exact() {
            self.s.m.cmp(c, pred::EQ, abs_bits, inf_bits)
        } else {
            let a = self.unary(6, f);
            let inf = self.s.m.f32(0x7F80_0000);
            self.s.m.cmp(c, pred::OEQ, a, inf)
        };
        let held = self.signed_half_max(bits);
        let x = self.s.m.select(c, infinite, held, f);
        self.s.m.select(c, nan, zero, x)
    }

    /// [`Self::scrub_nan`] for float values written by `image_store`: NaN
    /// becomes `0.0`, while infinities stay intact by default so volumetric and
    /// distance sentinels keep working (`VICTORY_NAN_SCRUB_STORE_INF`).
    pub(super) fn scrub_nan_stored(&mut self, f: V) -> V {
        if !nan_scrub() {
            return f;
        }
        if !nan_scrub_stores_keep_infinity() {
            return self.scrub_nan(f);
        }
        let c = self.cur;
        let nan = if nan_exact() {
            self.is_nan_f32(f)
        } else {
            self.s.m.cmp(c, pred::UNO, f, f)
        };
        let zero = self.s.m.f32(0.0f32.to_bits());
        self.s.m.select(c, nan, zero, f)
    }

    /// Scrubs only canonical float NaN/Inf bit patterns (`0x7FC0_0000`,
    /// `0xFFC0_0000`, `0x7FFF_FFFF`, and optionally `+/-Inf`) on 32-bit values
    /// stored through `image_store` when not proven float in `self.floats`.
    /// Preserves all-ones `0xFFFF_FFFF` integer bitmasks (`VICTORY_NAN_SCRUB=1`).
    pub(super) fn scrub_nan_bits(&mut self, f: V) -> V {
        match nan_scrub_mode() {
            0 => return f,
            2 => return self.scrub_nan_stored(f),
            _ => {}
        }
        let c = self.cur;
        let bits = self.as_int(f);
        let mag_mask = self.s.m.i32(0x7FFF_FFFF);
        let abs_bits = self.s.m.bin(c, Bin::And, bits, mag_mask);
        let quiet = self.s.m.i32(0x7FC0_0000);
        let ones = self.s.m.i32(0x7FFF_FFFF);
        let is_quiet = self.s.m.cmp(c, pred::EQ, abs_bits, quiet);
        let is_ones = self.s.m.cmp(c, pred::EQ, bits, ones);
        let zero = self.s.m.f32(0.0f32.to_bits());
        let nan = self.s.m.bin(c, Bin::Or, is_quiet, is_ones);
        if nan_scrub_stores_keep_infinity() {
            return self.s.m.select(c, nan, zero, f);
        }
        let inf = self.s.m.i32(0x7F80_0000);
        let is_inf = self.s.m.cmp(c, pred::EQ, abs_bits, inf);
        if !nan_scrub_holds_infinity() {
            let bad = self.s.m.bin(c, Bin::Or, is_inf, nan);
            return self.s.m.select(c, bad, zero, f);
        }
        let held = self.signed_half_max(bits);
        let x = self.s.m.select(c, is_inf, held, f);
        self.s.m.select(c, nan, zero, x)
    }

    fn signed_half_max(&mut self, bits: V) -> V {
        let c = self.cur;
        let sign_mask = self.s.m.i32(0x8000_0000);
        let half = self.s.m.i32(HALF_MAX_BITS);
        let sign = self.s.m.bin(c, Bin::And, bits, sign_mask);
        let held = self.s.m.bin(c, Bin::Or, sign, half);
        self.as_float(held)
    }
}
