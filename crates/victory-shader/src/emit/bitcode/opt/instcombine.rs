//! [`INST_COMBINE`]: Depth-4 Known-Bits Analysis, Pack/Unpack Peepholes,
//! `v_bfi_b32` Complement Absorption, and `dx.op` Intrinsic Folding.
//!
//! Adapted from GPL-3.0 `Androtim/MiniVI` commit `20be1548a` (Wave 10B M1)
//! and `ReTerryDavis/ReVIctory` commit `91ba68949`.

use super::super::{Bin, Cast, Module, Op, Ty, TypeDef, V, pred};
use super::mask;

impl Module {
    /// Depth-bounded `(known_zero, known_one)` bit analysis for an integer
    /// value `v` of width `bits`. Returned bitmasks are masked to `mask(bits)`
    /// and satisfy `known_zero & known_one == 0`.
    pub(super) fn known_bits(&self, v: V, bits: u32, depth: u32) -> (u64, u64) {
        let all = mask(bits);
        if let Some((_, k)) = self.int_k(v) {
            return ((!k) & all, k & all);
        }
        let V::Inst(i) = v else { return (0, 0) };
        let Some(next) = depth.checked_sub(1) else {
            return (0, 0);
        };
        let inst = &self.insts[i as usize];
        if self.int_bits(inst.ty) != Some(bits) {
            return (0, 0);
        }
        match &inst.op {
            Op::Bin(op, a, b) => match op {
                Bin::And => {
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let (zb, ob) = self.known_bits(*b, bits, next);
                    ((za | zb) & all, (oa & ob) & all)
                }
                Bin::Or => {
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let (zb, ob) = self.known_bits(*b, bits, next);
                    ((za & zb) & all, (oa | ob) & all)
                }
                Bin::Xor => {
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let (zb, ob) = self.known_bits(*b, bits, next);
                    (
                        ((za & zb) | (oa & ob)) & all,
                        ((za & ob) | (oa & zb)) & all,
                    )
                }
                Bin::Add => {
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let (zb, ob) = self.known_bits(*b, bits, next);
                    let pa = (!za) & all;
                    let pb = (!zb) & all;
                    let c_min = oa.wrapping_add(ob) ^ oa ^ ob;
                    let c_max = pa.wrapping_add(pb) ^ pa ^ pb;
                    let known = (za | oa) & (zb | ob) & !(c_max ^ c_min) & all;
                    let sum = oa.wrapping_add(ob);
                    (known & !sum, known & sum)
                }
                Bin::Sub => {
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let (zb, ob) = self.known_bits(*b, bits, next);
                    let pa = (!za) & all;
                    let p_nb = (!ob) & all;
                    let c_min = oa.wrapping_add(zb).wrapping_add(1) ^ oa ^ zb;
                    let c_max = pa.wrapping_add(p_nb).wrapping_add(1) ^ pa ^ p_nb;
                    let known = (za | oa) & (zb | ob) & !(c_max ^ c_min) & all;
                    let sum = oa.wrapping_add(zb).wrapping_add(1);
                    (known & !sum, known & sum)
                }
                Bin::Mul => {
                    let (za, _) = self.known_bits(*a, bits, next);
                    let (zb, _) = self.known_bits(*b, bits, next);
                    let tz = (za.trailing_ones().min(bits) + zb.trailing_ones().min(bits)).min(bits);
                    (if tz == 0 { 0 } else { mask(tz) }, 0)
                }
                Bin::Shl => {
                    let Some((_, s)) = self.int_k(*b) else {
                        return (0, 0);
                    };
                    if s >= u64::from(bits) {
                        return (0, 0);
                    }
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let low = if s == 0 { 0 } else { mask(s as u32) };
                    (((za << s) | low) & all, (oa << s) & all)
                }
                Bin::LShr => {
                    let Some((_, s)) = self.int_k(*b) else {
                        return (0, 0);
                    };
                    if s >= u64::from(bits) {
                        return (0, 0);
                    }
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let high = if s == 0 {
                        0
                    } else {
                        all & !mask(bits - s as u32)
                    };
                    (((za >> s) | high) & all, (oa >> s) & all)
                }
                Bin::AShr => {
                    let Some((_, s)) = self.int_k(*b) else {
                        return (0, 0);
                    };
                    if s >= u64::from(bits) {
                        return (0, 0);
                    }
                    let (za, oa) = self.known_bits(*a, bits, next);
                    let sign = 1u64 << (bits - 1);
                    let high = if s == 0 {
                        0
                    } else {
                        all & !mask(bits - s as u32)
                    };
                    let kz = (za >> s) | if za & sign != 0 { high } else { 0 };
                    let ko = (oa >> s) | if oa & sign != 0 { high } else { 0 };
                    (kz & all, ko & all)
                }
                Bin::URem => {
                    let Some((_, k)) = self.int_k(*b) else {
                        return (0, 0);
                    };
                    if k == 0 {
                        (0, 0)
                    } else if k == 1 {
                        (all, 0)
                    } else {
                        let used_bits = 64 - (k - 1).leading_zeros();
                        (all & !mask(used_bits), 0)
                    }
                }
                _ => (0, 0),
            },
            Op::Cast(op, x) => {
                let Some(from_bits) = self.int_bits(self.type_of(*x)) else {
                    return (0, 0);
                };
                match op {
                    Cast::ZExt => {
                        let (zx, ox) = self.known_bits(*x, from_bits, next);
                        let high = all & !mask(from_bits);
                        ((zx | high) & all, ox & all)
                    }
                    Cast::SExt => {
                        let (zx, ox) = self.known_bits(*x, from_bits, next);
                        let sign = 1u64 << (from_bits - 1);
                        let high = all & !mask(from_bits);
                        let kz = zx | if zx & sign != 0 { high } else { 0 };
                        let ko = ox | if ox & sign != 0 { high } else { 0 };
                        (kz & all, ko & all)
                    }
                    Cast::Trunc => {
                        let (zx, ox) = self.known_bits(*x, from_bits, next);
                        (zx & all, ox & all)
                    }
                    _ => (0, 0),
                }
            }
            Op::Select(_, t, f) => {
                let (zt, ot) = self.known_bits(*t, bits, next);
                let (zf, of) = self.known_bits(*f, bits, next);
                ((zt & zf) & all, (ot & of) & all)
            }
            Op::Call(f, args) if bits == 32 => {
                let name = self.funcs[*f as usize].name.as_str();
                if name == "dx.op.unaryBits.i32"
                    && args.len() == 2
                    && self.int_k(args[0]) == Some((32, 31))
                {
                    ((!0x3Fu64) & all, 0)
                } else if name == "dx.op.binary.i32"
                    && args.len() == 3
                    && self.int_k(args[0]) == Some((32, 40))
                {
                    let k = self
                        .int_k(args[1])
                        .or_else(|| self.int_k(args[2]))
                        .map(|(_, k)| k);
                    match k {
                        Some(0) => (all, 0),
                        Some(k) => {
                            let used_bits = 64 - k.leading_zeros();
                            (all & !mask(used_bits), 0)
                        }
                        None => (0, 0),
                    }
                } else {
                    (0, 0)
                }
            }
            _ => (0, 0),
        }
    }

    /// [`INST_COMBINE`]: additional exact simplifications beyond [`FOLD`]:
    /// depth-4 known-bits folds, `v_bfi_b32` complement absorption, 16-bit
    /// half-word pack/unpack peepholes, and `dx.op` call folds (`IMax`/`IMin`/
    /// `UMax`/`UMin`, `Countbits`/`Firstbit*`, `Saturate`, `FAbs`, `legacyF16ToF32`).
    pub(super) fn simplify_instcombine(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                let bits = self.int_bits(ty)?;
                let all = mask(bits);
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                // `v_bfi_b32` equal-arm `Or(And(m, a), And(~m, a)) -> a` and
                // `Or(m, And(~m, b)) -> Or(m, b)`.
                if op == Bin::Or {
                    if let (V::Inst(la), V::Inst(rb)) = (a, b)
                        && let (&Op::Bin(Bin::And, p1, q1), &Op::Bin(Bin::And, p2, q2)) =
                            (&self.insts[la as usize].op, &self.insts[rb as usize].op)
                    {
                        for (m1, v1) in [(p1, q1), (q1, p1)] {
                            for (m2, v2) in [(p2, q2), (q2, p2)] {
                                if v1 == v2 && self.is_complement(m1, m2, bits, all) {
                                    return Some(v1);
                                }
                            }
                        }
                    }
                    for (other, cand_and) in [(a, b), (b, a)] {
                        if let V::Inst(ai) = cand_and
                            && let Op::Bin(Bin::And, p, q) = self.insts[ai as usize].op
                        {
                            if self.is_complement(other, p, bits, all) {
                                self.insts[i as usize].op = Op::Bin(Bin::Or, other, q);
                                *changed = true;
                                return None;
                            }
                            if self.is_complement(other, q, bits, all) {
                                self.insts[i as usize].op = Op::Bin(Bin::Or, other, p);
                                *changed = true;
                                return None;
                            }
                        }
                    }
                }
                // Depth-4 known-bits simplifications on `And` and `Or` with constants.
                if op == Bin::And
                    && let Some((x, m)) = match (ka, kb) {
                        (None, Some(m)) => Some((a, m)),
                        (Some(m), None) => Some((b, m)),
                        _ => None,
                    }
                {
                    let (zx, ox) = self.known_bits(x, bits, 4);
                    if (m & !zx) & all == 0 {
                        return Some(self.k(ty, bits, 0));
                    }
                    if (m | zx) & all == all {
                        return Some(x);
                    }
                    if ((zx | !m) | (ox & m)) & all == all {
                        return Some(self.k(ty, bits, ox & m));
                    }
                }
                if op == Bin::Or
                    && let Some((x, m)) = match (ka, kb) {
                        (None, Some(m)) => Some((a, m)),
                        (Some(m), None) => Some((b, m)),
                        _ => None,
                    }
                {
                    let (zx, ox) = self.known_bits(x, bits, 4);
                    if (m & !ox) & all == 0 {
                        return Some(x);
                    }
                    if (m | ox) & all == all {
                        return Some(self.k(ty, bits, all));
                    }
                    if ((zx & !m) | (ox | m)) & all == all {
                        return Some(self.k(ty, bits, ox | m));
                    }
                }
                let (kz, ko) = self.known_bits(V::Inst(i), bits, 4);
                if (kz | ko) & all == all {
                    return Some(self.k(ty, bits, ko));
                }
                None
            }
            Op::Cmp(p, a, b) if (pred::EQ..=pred::SLE).contains(&p) => {
                let op_bits = self.int_bits(self.type_of(a))?;
                let op_all = mask(op_bits);
                let (za, oa) = self.known_bits(a, op_bits, 4);
                let (zb, ob) = self.known_bits(b, op_bits, 4);
                let disjoint = ((oa & zb) | (za & ob)) & op_all != 0;
                let a_min = oa;
                let a_max = (!za) & op_all;
                let b_min = ob;
                let b_max = (!zb) & op_all;
                let decided = match p {
                    pred::EQ if disjoint => Some(false),
                    pred::NE if disjoint => Some(true),
                    pred::IULT if a_max < b_min => Some(true),
                    pred::IULT if a_min >= b_max => Some(false),
                    pred::IULE if a_max <= b_min => Some(true),
                    pred::IULE if a_min > b_max => Some(false),
                    pred::IUGT if a_min > b_max => Some(true),
                    pred::IUGT if a_max <= b_min => Some(false),
                    pred::IUGE if a_min >= b_max => Some(true),
                    pred::IUGE if a_max < b_min => Some(false),
                    _ => None,
                };
                decided.map(|h| self.bool(h))
            }
            Op::Cast(Cast::Trunc, x) if self.int_bits(ty) == Some(16) => {
                // Pack/unpack peepholes for 16-bit half-word pairs packed in i32:
                // 1) `Trunc(Or(lo, Shl(hi, 16)), i16)` -> `Trunc(lo, i16)`
                // 2) `Trunc(LShr(Or(lo16, Shl(ZExt|SExt(hi: i16), 16)), 16), i16)` -> `hi`
                let V::Inst(xi) = x else { return None };
                match self.insts[xi as usize].op {
                    Op::Bin(Bin::Or, a, b) => {
                        let is_hi_shift = |v: V| {
                            matches!(v, V::Inst(s) if matches!(
                                self.insts[s as usize].op,
                                Op::Bin(Bin::Shl, _, sh) if self.int_k(sh).is_some_and(|k| k.1 >= 16)
                            ))
                        };
                        if is_hi_shift(b) {
                            self.insts[i as usize].op = Op::Cast(Cast::Trunc, a);
                            *changed = true;
                            return None;
                        }
                        if is_hi_shift(a) {
                            self.insts[i as usize].op = Op::Cast(Cast::Trunc, b);
                            *changed = true;
                            return None;
                        }
                        None
                    }
                    Op::Bin(Bin::LShr, src, sh) if self.int_k(sh).is_some_and(|k| k.1 == 16) => {
                        let V::Inst(oi) = src else { return None };
                        let Op::Bin(Bin::Or, a, b) = self.insts[oi as usize].op else {
                            return None;
                        };
                        let is_lo16 = |v: V| {
                            if let Some((_, k)) = self.int_k(v) {
                                return (k >> 16) == 0;
                            }
                            let V::Inst(vi) = v else { return false };
                            match self.insts[vi as usize].op {
                                Op::Cast(Cast::ZExt, inner) => {
                                    self.int_bits(self.type_of(inner)).is_some_and(|b| b <= 16)
                                }
                                Op::Bin(Bin::And, x, y) => self
                                    .int_k(x)
                                    .or_else(|| self.int_k(y))
                                    .is_some_and(|k| (k.1 >> 16) == 0),
                                _ => false,
                            }
                        };
                        let shl16_of_i16 = |v: V| -> Option<V> {
                            let V::Inst(si) = v else { return None };
                            let Op::Bin(Bin::Shl, val, s) = self.insts[si as usize].op else {
                                return None;
                            };
                            if !self.int_k(s).is_some_and(|k| k.1 == 16) {
                                return None;
                            }
                            let V::Inst(zi) = val else { return None };
                            if let Op::Cast(Cast::ZExt | Cast::SExt, inner) =
                                self.insts[zi as usize].op
                                && self.type_of(inner) == ty
                            {
                                return Some(inner);
                            }
                            None
                        };
                        if is_lo16(a) && let Some(hi) = shl16_of_i16(b) {
                            return Some(hi);
                        }
                        if is_lo16(b) && let Some(hi) = shl16_of_i16(a) {
                            return Some(hi);
                        }
                        None
                    }
                    _ => None,
                }
            }
            Op::Call(..) => self.simplify_call_instcombine(i, ty, changed),
            _ => None,
        }
    }

    fn simplify_call_instcombine(&mut self, i: u32, ty: Ty, changed: &mut bool) -> Option<V> {
        let (f, argc, a0, a1, a2) = match &self.insts[i as usize].op {
            Op::Call(f, args) => match *args.as_slice() {
                [x0, x1] => (*f, 2usize, x0, x1, V::Global(0)),
                [x0, x1, x2] => (*f, 3usize, x0, x1, x2),
                _ => return None,
            },
            _ => return None,
        };
        let code = self.int_k(a0)?.1;
        let name = self.funcs[f as usize].name.as_str();

        // Float / FP16 unary call folds (`Saturate`, `FAbs`, `legacyF16ToF32`).
        if argc == 2 {
            match code {
                // `Saturate(Saturate(x)) -> Saturate(x)` (op 7).
                7 if name.starts_with("dx.op.unary.") => {
                    if let V::Inst(xi) = a1
                        && let Op::Call(_, ref inner) = self.insts[xi as usize].op
                        && inner
                            .first()
                            .and_then(|v| self.int_k(*v))
                            .is_some_and(|k| k.1 == 7)
                    {
                        return Some(a1);
                    }
                    return None;
                }
                // `FAbs(FAbs(x)) -> FAbs(x)`, `FAbs(Saturate(x)) -> Saturate(x)` (op 6).
                6 if name.starts_with("dx.op.unary.") => {
                    if let V::Inst(xi) = a1
                        && let Op::Call(_, ref inner) = self.insts[xi as usize].op
                        && inner
                            .first()
                            .and_then(|v| self.int_k(*v))
                            .is_some_and(|k| matches!(k.1, 6 | 7))
                    {
                        return Some(a1);
                    }
                    return None;
                }
                // `legacyF16ToF32(ZExt(Bitcast(h: half, i16), i32)) -> FpExt(h, f32)` (op 131).
                131 if name == "dx.op.legacyF16ToF32" => {
                    if let V::Inst(zi) = a1
                        && let Op::Cast(Cast::ZExt, b) = self.insts[zi as usize].op
                        && let V::Inst(bi) = b
                        && let Op::Cast(Cast::Bitcast, h) = self.insts[bi as usize].op
                        && matches!(self.types[self.type_of(h).0 as usize], TypeDef::Half)
                    {
                        self.insts[i as usize].op = Op::Cast(Cast::FpExt, h);
                        *changed = true;
                    }
                    return None;
                }
                _ => {}
            }
        }

        if self.int_bits(ty) != Some(32) {
            return None;
        }
        if name == "dx.op.binary.i32" && argc == 3 && matches!(code, 37..=40) {
            let (a, b) = (a1, a2);
            let eval = |x: u32, y: u32| -> u32 {
                match code {
                    37 => (x as i32).max(y as i32) as u32,
                    38 => (x as i32).min(y as i32) as u32,
                    39 => x.max(y),
                    _ => x.min(y),
                }
            };
            if a == b {
                return Some(a);
            }
            let ka = self.int_k(a).map(|(_, v)| v as u32);
            let kb = self.int_k(b).map(|(_, v)| v as u32);
            if let (Some(x), Some(y)) = (ka, kb) {
                return Some(self.k(ty, 32, u64::from(eval(x, y))));
            }
            let (ident, absorb) = match code {
                37 => (i32::MIN as u32, i32::MAX as u32),
                38 => (i32::MAX as u32, i32::MIN as u32),
                39 => (0u32, u32::MAX),
                _ => (u32::MAX, 0u32),
            };
            if let Some(x) = ka {
                if x == ident {
                    return Some(b);
                }
                if x == absorb {
                    return Some(a);
                }
            }
            if let Some(y) = kb {
                if y == ident {
                    return Some(a);
                }
                if y == absorb {
                    return Some(b);
                }
            }
            if let Some((var, kv, k)) = match (ka, kb) {
                (Some(k), None) => Some((b, a, k)),
                (None, Some(k)) => Some((a, b, k)),
                _ => None,
            } {
                if matches!(code, 39 | 40) {
                    let (zv, ov) = self.known_bits(var, 32, 4);
                    let vmin = ov as u32;
                    let vmax = (!zv) as u32;
                    if code == 40 {
                        if vmax <= k {
                            return Some(var);
                        }
                        if vmin >= k {
                            return Some(kv);
                        }
                    } else {
                        if vmin >= k {
                            return Some(var);
                        }
                        if vmax <= k {
                            return Some(kv);
                        }
                    }
                }
                let inner_const = if let V::Inst(inner) = var
                    && let Op::Call(f2, ref args2) = self.insts[inner as usize].op
                    && f2 == f
                    && args2.len() == 3
                    && self.int_k(args2[0]) == Some((32, code))
                {
                    let (x2, y2) = (args2[1], args2[2]);
                    match (self.int_k(x2), self.int_k(y2)) {
                        (Some((32, k1)), None) => Some((y2, k1 as u32)),
                        (None, Some((32, k1))) => Some((x2, k1 as u32)),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some((orig, k1)) = inner_const {
                    let combined = eval(k1, k);
                    if combined == k1 {
                        return Some(var);
                    }
                    let kc = self.k(ty, 32, u64::from(combined));
                    self.insts[i as usize].op = Op::Call(f, vec![a0, orig, kc]);
                    *changed = true;
                    return None;
                }
            }
            for (inner_v, other) in [(a, b), (b, a)] {
                if let V::Inst(inner) = inner_v
                    && let Op::Call(f2, ref args2) = self.insts[inner as usize].op
                    && f2 == f
                    && args2.len() == 3
                    && self.int_k(args2[0]) == Some((32, code))
                    && (args2[1] == other || args2[2] == other)
                {
                    return Some(inner_v);
                }
            }
            return None;
        }
        if name == "dx.op.unaryBits.i32"
            && argc == 2
            && let Some((32, x)) = self.int_k(a1)
        {
            let u = x as u32;
            let r = match code {
                31 => u.count_ones(),
                32 => {
                    if u == 0 {
                        u32::MAX
                    } else {
                        u.trailing_zeros()
                    }
                }
                33 => {
                    if u == 0 {
                        u32::MAX
                    } else {
                        u.leading_zeros()
                    }
                }
                34 => {
                    if u == 0 || u == u32::MAX {
                        u32::MAX
                    } else if (u as i32) < 0 {
                        (!u).leading_zeros()
                    } else {
                        u.leading_zeros()
                    }
                }
                _ => return None,
            };
            return Some(self.k(ty, 32, u64::from(r)));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Kit, kit, run};
    use super::super::{DEAD, FOLD, INST_COMBINE, REUSE};
    use super::super::super::{Attr, Bin, Cast, Op, Term, pred};

    #[test]
    fn instcombine_known_bits_bfi_umin_and_pack_unpack_fold() {
        let Kit {
            mut m,
            b,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let i16t = m.int(16);
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let f_bin_ty = m.func_ty(i32t, vec![i32t, i32t, i32t]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let bin_i32 = m.function("dx.op.binary.i32", f_bin_ty, Some(Attr::ReadNone), false);
        let (k0, k1, k2, k3, k16, k40) = (
            m.i32(0),
            m.i32(1),
            m.i32(2),
            m.i32(3),
            m.i32(16),
            m.i32(40),
        );
        let kmask = m.i32(0xFF);
        let k1000 = m.i32(1000);
        let x = m.call(b, load_input, vec![k0, k0]);
        let y = m.call(b, load_input, vec![k1, k0]);

        // 1. Known-bits: `(x & 0xFF) < 1000` is always true, and `UMin(x & 0xFF, 1000) -> x & 0xFF`.
        let low8 = m.bin(b, Bin::And, x, kmask);
        let always_lt = m.cmp(b, pred::IULT, low8, k1000);
        let z_lt = m.cast(b, Cast::ZExt, always_lt, i32t);
        let clamped = m.call(b, bin_i32, vec![k40, low8, k1000]);

        // 2. `v_bfi_b32` equal-arm: `(y & x) | (~y & x) -> x`.
        let kall = m.i32(u32::MAX);
        let not_y = m.bin(b, Bin::Xor, y, kall);
        let left = m.bin(b, Bin::And, y, x);
        let right = m.bin(b, Bin::And, not_y, x);
        let bfi = m.bin(b, Bin::Or, left, right);

        // 3. 16-bit half-word pack/unpack: `Trunc(LShr(Or(ZExt(lo16), Shl(ZExt(hi16), 16)), 16), i16) -> hi16`.
        let lo16 = m.cast(b, Cast::Trunc, x, i16t);
        let hi16 = m.cast(b, Cast::Trunc, y, i16t);
        let z_lo = m.cast(b, Cast::ZExt, lo16, i32t);
        let z_hi = m.cast(b, Cast::ZExt, hi16, i32t);
        let sh_hi = m.bin(b, Bin::Shl, z_hi, k16);
        let packed = m.bin(b, Bin::Or, z_lo, sh_hi);
        let un_hi = m.bin(b, Bin::LShr, packed, k16);
        let tr_hi = m.cast(b, Cast::Trunc, un_hi, i16t);
        let out_hi = m.cast(b, Cast::ZExt, tr_hi, i32t);

        m.call(b, writes, vec![k0, z_lt]);
        m.call(b, writes, vec![k1, clamped]);
        m.call(b, writes, vec![k2, bfi]);
        m.call(b, writes, vec![k3, out_hi]);
        m.terminate(b, Term::Ret);

        let before = run(&m, &[0x1234_5678, 0xABCD_0042]);
        m.optimise(FOLD | INST_COMBINE | REUSE | DEAD);
        assert_eq!(run(&m, &[0x1234_5678, 0xABCD_0042]), before);
        assert!(
            !m.blocks[b]
                .body
                .iter()
                .any(|&id| matches!(m.insts[id as usize].op, Op::Cmp(..))),
            "known-bits must fold (x & 0xFF) < 1000"
        );
        assert!(
            !m.blocks[b]
                .body
                .iter()
                .any(|&id| matches!(m.insts[id as usize].op, Op::Bin(Bin::LShr, ..))),
            "pack/unpack must recover hi16 without LShr"
        );
        m.write();
    }

    #[test]
    fn instcombine_promotes_float_select_and_phi_webs() {
        let Kit {
            mut m,
            b,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let f32t = m.float();
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let (k0, k1) = (m.i32(0), m.i32(1));
        let cond_raw = m.call(b, load_input, vec![k0, k0]);
        let f_raw = m.call(b, load_input, vec![k1, k0]);
        let cond = m.cmp(b, pred::NE, cond_raw, k0);
        let f0 = m.cast(b, Cast::Bitcast, f_raw, f32t);
        let fone = m.f32(1.0f32.to_bits());
        let f1 = m.bin(b, Bin::Add, f0, fone);
        let i1 = m.cast(b, Cast::Bitcast, f1, i32t);
        let k_f1 = m.i32(0x3F80_0000);
        let sel_i = m.select(b, cond, i1, k_f1);
        let sel_f = m.cast(b, Cast::Bitcast, sel_i, f32t);
        let ftwo = m.f32(2.0f32.to_bits());
        let f2 = m.bin(b, Bin::Mul, sel_f, ftwo);
        let out_i = m.cast(b, Cast::Bitcast, f2, i32t);
        m.call(b, writes, vec![k0, out_i]);
        m.terminate(b, Term::Ret);

        m.optimise(FOLD | INST_COMBINE | DEAD);
        assert!(
            m.blocks[b]
                .body
                .iter()
                .any(|&id| matches!(m.insts[id as usize].op, Op::Select(..))
                    && m.insts[id as usize].ty == f32t),
            "Select in float web must promote from i32 to f32"
        );
        m.write();
    }
}
