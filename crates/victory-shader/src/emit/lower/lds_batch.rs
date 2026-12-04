//! Keep one split-wave meeting for a run of same-half LDS accesses.
//!
//! Adapted from Darner 229c01475. A lane executes an access only if both
//! its block reach and its instruction guard hold. If these imply an
//! unmodified comparison of the incoming thread ID with a constant, every
//! participating thread is in the proven half. The other half can run up
//! to the next meeting without touching LDS in the run. The original
//! console group barrier is lowered independently.

use std::collections::HashMap;

use crate::gfx10::{Fields, Operand};
use crate::io::{Input, Io};
use crate::ir::{Program, Reg};
use crate::structure::{Bool, Meets, Structured};

pub(super) fn on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_ON.get() {
        return on;
    }
    // The build script includes this switch in the translation fingerprint.
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LDS_BATCH").is_none_or(|v| v != "0"))
}

#[cfg(test)]
thread_local! {
    static TEST_ON: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Identifies the half within each console wave for pair meetings. With
/// group meetings, require a 1-D group and identify the actual host wave so
/// a run cannot join accesses by different waves with the same half index.
pub(super) fn one_half(
    p: &Program,
    st: &Structured,
    io: &Io,
    threads: [u32; 3],
    pairs: bool,
) -> HashMap<(usize, usize), u32> {
    let mut out = HashMap::new();
    let [width, height, depth] = threads;
    if !p.wave64 || width == 0 || !width.is_multiple_of(64) || !pairs && (height != 1 || depth != 1) {
        return out;
    }
    let Some(&(_, v0)) = p.inputs.iter().find(|(r, _)| *r == Reg::V(0)) else {
        return out;
    };
    if !io.inputs.contains(&(v0, Input::ThreadIdInGroup(0))) {
        return out;
    }

    let mut tests: Vec<(Bool, u32)> = Vec::new();
    for inst in p.blocks.iter().flat_map(|b| &b.insts) {
        let Fields::Valu(v) = &inst.fields else { continue };
        if !matches!(inst.name(), "v_cmp_eq_u32" | "v_cmp_eq_i32")
            || v.dpp.is_some() || v.sdwa.is_some() || v.neg != 0 || v.abs != 0 || v.opsel != 0
        {
            continue;
        }
        let constant = |op: Operand| match op {
            Operand::Const(c) => crate::resource::inline(c),
            Operand::Literal(x) => Some(x),
            _ => None,
        };
        let thread = |op| matches!(op, Operand::Vector { reg: 0, dwords: 1 }) && inst.read(Reg::V(0)) == Some(v0);
        let k = match v.src.as_slice() {
            [a, b] if thread(*b) => constant(*a),
            [a, b] if thread(*a) => constant(*b),
            _ => None,
        };
        let Some(k) = k.filter(|&k| k < width) else { continue };
        let Some(Operand::Scalar { code, .. }) = v.dst else { continue };
        let Some(low) = inst.write(Reg::S(code)) else { continue };
        let Some(&bit) = st.masks.get(&low) else { continue };
        tests.push((bit, if pairs { k % 64 / 32 } else { k / 32 }));
    }
    if tests.is_empty() {
        return out;
    }

    let mut meets = Meets::default();
    for (b, block) in p.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let name = inst.name();
            if !matches!(inst.fields, Fields::Ds { gds: false, .. })
                || name.starts_with("ds_swizzle") || name.contains("permute") || name == "ds_nop"
            {
                continue;
            }
            let reach = (st.reach[b], true);
            let guard = st.guards[b][i].map(|g| (g, true));
            for &(bit, half) in &tests {
                let absent = (bit, false);
                let with_guard = [reach, guard.unwrap_or(reach), absent];
                if !st.bools.meet_seen(&with_guard, &mut meets) {
                    out.insert((b, i), half);
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{ComputeIo, HwStage, NativeProgram, StageIo};

    fn program(first: u32, second: Option<u32>, group_barrier: bool) -> NativeProgram {
        let mut words = vec![
            0x7E02_0280, // v_mov_b32 v1, 0 (same LDS address in both stores)
            0x7D84_0080 + first, // v_cmp_eq_u32 vcc, first, v0
            0xBE8C_246A, // s_and_saveexec_b64 s[12:13], vcc
            0xD834_0000, 0x0000_0001, // ds_write_b32 v1, v0
            0xBEFE_040C, // s_mov_b64 exec, s[12:13]
        ];
        if group_barrier {
            words.push(0xBF8A_0000);
        }
        if let Some(second) = second {
            words.extend([0x7D84_0080 + second, 0xBE8C_246A]);
        }
        words.extend([0xD834_0000, 0x0000_0001]);
        if second.is_some() {
            words.push(0xBEFE_040C);
        }
        words.extend([0xBF8A_0000, 0xBF81_0000]); // s_barrier, s_endpgm
        NativeProgram {
            stage: HwStage::Cs,
            wave64: true,
            vgprs: 16,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo { rsrc2: 1 << 15, threads: [64, 1, 1] }),
            code: words.into_iter().flat_map(u32::to_le_bytes).collect(),
        }
    }

    #[test]
    fn proves_only_accesses_guarded_by_incoming_thread_id() {
        let native = program(33, None, false);
        let p = crate::ir::build(&native.code, true, native.vgprs).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let io = crate::io::raise(&p, &native).unwrap();
        let proven = one_half(&p, &st, &io, [64, 1, 1], false);
        assert_eq!(proven.values().copied().collect::<Vec<_>>(), [1]);
        assert!(one_half(&p, &st, &io, [96, 1, 1], true).is_empty());
        assert!(one_half(&p, &st, &io, [64, 2, 1], false).is_empty());
        assert!(one_half(&p, &st, &Io::default(), [64, 1, 1], false).is_empty());
    }

    fn barriers(native: &NativeProgram, enabled: bool) -> u32 {
        use super::super::{Parts, TEST_HOST_WAVE, lower};
        let p = crate::ir::build(&native.code, true, native.vgprs).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        let io = crate::io::raise(&p, native).unwrap();
        let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let prev_wave = TEST_HOST_WAVE.replace(Some(32));
        let prev_batch = TEST_ON.replace(Some(enabled));
        let lowered = crate::emit::with_shader_opt(0, || lower(&Parts {
            native, p: &p, st: &st, io: &io, res: &res,
            inputs: Vec::new(), outputs: Vec::new(), prims: Vec::new(), mesh_stride: 0,
        }));
        TEST_ON.set(prev_batch);
        TEST_HOST_WAVE.set(prev_wave);
        let lowered = lowered.unwrap();
        assert_eq!(lowered.wave_size, Some(32));
        lowered.group_barriers
    }

    #[test]
    fn lowering_batches_same_half_and_keeps_original_group_barriers() {
        assert!(crate::emit::SWITCHES.split(',').any(|name| name == "VICTORY_LDS_BATCH"));
        for (first, second) in [(0, 1), (32, 33)] {
            let native = program(first, Some(second), false);
            assert_eq!(barriers(&native, false), 3);
            assert_eq!(barriers(&native, true), 2);
        }
        for native in [program(0, Some(32), false), program(0, None, false), program(0, Some(1), true)] {
            assert_eq!(barriers(&native, true), barriers(&native, false));
        }
    }
}
