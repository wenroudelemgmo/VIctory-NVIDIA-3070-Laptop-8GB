//! [`SIMPLIFY_CFG`]: Control-Flow Graph Simplification & Guard Diamond Coalescing.
//!
//! Adapted from GPL-3.0 `Androtim/MiniVI` commit `dc55250f9` (Wave 11A M2).
//!
//! Eliminates empty jump-through forwarding blocks, redundant single-edge
//! chains, trivial empty guard diamonds, negated branches, and adjacent
//! same-guard / complementary-guard diamonds emitted by lane-guarded lowering
//! and dynamic-heap SMEM loads.
//!
//! ## Exact Invariants Preserved
//! - **Never selects `"dx.types.Handle"`** (or any non-scalar aggregate type)
//!   when folding empty guard diamonds or coalescing guards.
//! - **Never creates a critical edge into a loop header or out of a loop**,
//!   preserving DXC dedicated preheaders/exits and `bitcode.rs` AMD empty-latch
//!   folding.
//! - **Never coalesces across `dx.op.barrier`, `dx.op.discard*`,
//!   `Effect::Lanes` / wave / quad / derivative / helper-lane / `calculateLOD`
//!   ops, or implicit-derivative `sample*` ops**, and for complementary-guard
//!   coalescing (`if (g) { T1 } if (!g) { T2 }` -> `if (g) { T1 } else { T2 }`),
//!   forbids reordering `Writes` against `Reads` or `Writes` across lanes of the
//!   same wave.

use std::collections::HashMap;

use super::super::{Bin, Module, Op, Term, Ty, TypeDef, V, for_each_operand, successors};
use super::{Effect, Tree, canonical_cmp, dominates, map_operands, opposite, resolve};

struct CfgLoop {
    blocks: Vec<usize>,
    in_loop: Vec<bool>,
}

impl Module {
    /// Discovers natural loops (single-entry reducible loops via dominating
    /// back-edges) for critical-edge preservation in [`Self::bypass_empty_forwarding_blocks`].
    fn cfg_natural_loops(&self, tree: &Tree) -> Vec<CfgLoop> {
        let n = self.blocks.len();
        let mut latches_by_header: HashMap<usize, Vec<usize>> = HashMap::new();
        for &b in &tree.order {
            for &s in successors(self.blocks[b].term).iter() {
                if dominates(&tree.idom, s, b) {
                    latches_by_header.entry(s).or_default().push(b);
                }
            }
        }
        let mut loops = Vec::with_capacity(latches_by_header.len());
        for (header, latches) in latches_by_header {
            let mut in_loop = vec![false; n];
            in_loop[header] = true;
            let mut work = Vec::new();
            for latch in latches {
                if !in_loop[latch] {
                    in_loop[latch] = true;
                    work.push(latch);
                }
            }
            while let Some(b) = work.pop() {
                for &p in &tree.preds[b] {
                    if !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }
            let blocks = tree
                .order
                .iter()
                .copied()
                .filter(|&b| in_loop[b])
                .collect();
            loops.push(CfgLoop { blocks, in_loop });
        }
        loops
    }

    /// Whether `ty` is a scalar type valid for DXIL `Op::Select` (never
    /// `"dx.types.Handle"` or any aggregate/struct/array/pointer/void).
    fn is_selectable_scalar(&self, ty: Ty) -> bool {
        matches!(
            self.types[ty.0 as usize],
            TypeDef::Int(_) | TypeDef::Float | TypeDef::Double
        )
    }

    /// Whether instruction `i` forbids guard diamond coalescing: barriers,
    /// discards, `Effect::Lanes`, wave/quad/derivative/helper-lane/LOD ops,
    /// implicit-derivative sample ops, or `dx.op.unary.f32` derivative opcodes
    /// (`83..=86`).
    fn blocks_guard_coalescing(&self, effects: &[Effect], i: u32) -> bool {
        if self.class(effects, i) == Effect::Lanes {
            return true;
        }
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        let short = self.funcs[*f as usize]
            .name
            .strip_prefix("dx.op.")
            .unwrap_or(&self.funcs[*f as usize].name);
        short == "barrier"
            || short.starts_with("discard")
            || short.starts_with("wave")
            || short.starts_with("quad")
            || short.starts_with("deriv")
            || short.starts_with("isHelperLane")
            || short.starts_with("calculateLOD")
            || (short.starts_with("sample")
                && !short.starts_with("sampleLevel")
                && !short.starts_with("sampleGrad")
                && !short.starts_with("sampleCmpLevelZero"))
            || (short == "unary.f32"
                && args
                    .first()
                    .and_then(|&v| self.int_k(v))
                    .is_some_and(|(_, code)| (83..=86).contains(&code)))
    }

    /// Whether `i1` values `a` and `b` are exact logical negations (`b == !a`):
    /// either `xor(x, true)` or opposite comparison predicates (including NaN
    /// semantics for IEEE-754 floats via `opposite(0..=15) == 15 - p`).
    fn is_logical_not(&self, a: V, b: V) -> bool {
        let is_xor_true = |cand: V, base: V| -> bool {
            let V::Inst(ci) = cand else { return false };
            let Op::Bin(Bin::Xor, u, v) = self.insts[ci as usize].op else {
                return false;
            };
            (u == base && self.int_k(v) == Some((1, 1)))
                || (v == base && self.int_k(u) == Some((1, 1)))
        };
        if is_xor_true(b, a) || is_xor_true(a, b) {
            return true;
        }
        if let (V::Inst(ai), V::Inst(bi)) = (a, b)
            && let (Op::Cmp(p1, x1, y1), Op::Cmp(p2, x2, y2)) =
                (&self.insts[ai as usize].op, &self.insts[bi as usize].op)
            && ((0..=15).contains(p1) || (super::super::pred::EQ..=super::super::pred::SLE).contains(p1))
            && ((0..=15).contains(p2) || (super::super::pred::EQ..=super::super::pred::SLE).contains(p2))
        {
            return canonical_cmp(*p2, *x2, *y2) == canonical_cmp(opposite(*p1), *x1, *y1);
        }
        false
    }

    /// Computes reachable predecessor lists (once per outgoing edge) for all blocks.
    fn reachable_preds(&self, reached: &[bool]) -> Vec<Vec<usize>> {
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &s in successors(blk.term).iter() {
                preds[s].push(b);
            }
        }
        preds
    }

    /// Strips incoming edges from unreachable blocks out of all reachable PHIs
    /// and clears unreachable block contents.
    fn strip_unreachable_phi_edges(&mut self) {
        let reached = self.reached();
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if !reached[b] {
                blk.phis.clear();
                blk.body.clear();
                blk.term = None;
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (b, blk) in blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| from < reached.len() && reached[from]);
                }
            }
        }
    }

    /// [`SIMPLIFY_CFG`]: runs CFG simplifications and guard diamond coalescing
    /// to a bounded fixpoint. Returns whether anything changed.
    pub(super) fn simplify_cfg_full(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        self.strip_unreachable_phi_edges();
        let mut any_changed = false;
        for _ in 0..16 {
            let mut changed = false;
            changed |= self.collapse_same_target_cond_br();
            changed |= self.invert_negated_cond_br();
            changed |= self.merge_single_pred_blocks();
            changed |= self.fold_empty_guard_diamonds();
            changed |= self.bypass_empty_forwarding_blocks();
            changed |= self.coalesce_guard_diamonds();
            if !changed {
                break;
            }
            self.strip_unreachable_phi_edges();
            any_changed = true;
        }
        any_changed
    }

    /// Transform 1: `CondBr(c, T, T) -> Br(T)`, deduplicating `(v, b)` in `T`'s PHIs.
    fn collapse_same_target_cond_br(&mut self) -> bool {
        let reached = self.reached();
        let mut changed = false;
        for b in 0..self.blocks.len() {
            if !reached[b] {
                continue;
            }
            let Some(Term::CondBr(_, t, f)) = self.blocks[b].term else {
                continue;
            };
            if t != f {
                continue;
            }
            let all_agree = self.blocks[t].phis.iter().all(|&p| {
                let Op::Phi(incoming) = &self.insts[p as usize].op else {
                    return false;
                };
                let mut first = None;
                for &(v, from) in incoming {
                    if from == b {
                        match first {
                            None => first = Some(v),
                            Some(prev) if prev == v => {}
                            Some(_) => return false,
                        }
                    }
                }
                true
            });
            if !all_agree {
                continue;
            }
            self.blocks[b].term = Some(Term::Br(t));
            for &p in &self.blocks[t].phis {
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    let mut kept_b = false;
                    incoming.retain(|&(_, from)| {
                        if from == b {
                            if kept_b {
                                return false;
                            }
                            kept_b = true;
                        }
                        true
                    });
                }
            }
            changed = true;
        }
        changed
    }

    /// Transform 2: `CondBr(xor(c, true), t, f) -> CondBr(c, f, t)`.
    fn invert_negated_cond_br(&mut self) -> bool {
        let reached = self.reached();
        let mut changed = false;
        for b in 0..self.blocks.len() {
            if !reached[b] {
                continue;
            }
            let Some(Term::CondBr(mut c, mut t, mut f)) = self.blocks[b].term else {
                continue;
            };
            if t == f {
                continue;
            }
            let mut flipped = false;
            while let V::Inst(ci) = c
                && let Op::Bin(Bin::Xor, a, b_op) = self.insts[ci as usize].op
            {
                if self.int_k(b_op) == Some((1, 1)) {
                    c = a;
                    std::mem::swap(&mut t, &mut f);
                    flipped = true;
                } else if self.int_k(a) == Some((1, 1)) {
                    c = b_op;
                    std::mem::swap(&mut t, &mut f);
                    flipped = true;
                } else {
                    break;
                }
            }
            if flipped {
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
                changed = true;
            }
        }
        changed
    }

    /// Transform 3: Single-Pred / Single-Succ Merge (`A -> B`).
    fn merge_single_pred_blocks(&mut self) -> bool {
        let reached = self.reached();
        let mut preds = self.reachable_preds(&reached);
        let mut dead = vec![false; self.blocks.len()];
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut any_repl = false;
        let mut changed = false;

        for a in 0..self.blocks.len() {
            if !reached[a] || dead[a] {
                continue;
            }
            while let Some(Term::Br(b)) = self.blocks[a].term {
                if b == a || b == 0 || dead[b] || preds[b].as_slice() != [a] {
                    break;
                }
                let mut phi_vals = Vec::with_capacity(self.blocks[b].phis.len());
                let mut phis_ok = true;
                for &p in &self.blocks[b].phis {
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        phis_ok = false;
                        break;
                    };
                    let mut val = None;
                    for &(v, from) in incoming {
                        if from != a {
                            phis_ok = false;
                            break;
                        }
                        match val {
                            None => val = Some(v),
                            Some(prev) if prev == v => {}
                            Some(_) => {
                                phis_ok = false;
                                break;
                            }
                        }
                    }
                    let Some(v) = val else {
                        phis_ok = false;
                        break;
                    };
                    let resolved = resolve(&repl, v);
                    if resolved == V::Inst(p) {
                        phis_ok = false;
                        break;
                    }
                    phi_vals.push((p, resolved));
                }
                if !phis_ok {
                    break;
                }

                for (p, v) in phi_vals {
                    repl[p as usize] = Some(v);
                    any_repl = true;
                }
                self.blocks[b].phis.clear();
                let b_body = std::mem::take(&mut self.blocks[b].body);
                self.blocks[a].body.extend(b_body);
                let b_term = self.blocks[b].term.take();
                self.blocks[a].term = b_term;
                dead[b] = true;

                let succs = successors(b_term);
                for (si, &s) in succs.iter().enumerate() {
                    if si > 0 && succs[..si].contains(&s) {
                        continue;
                    }
                    for pred_entry in &mut preds[s] {
                        if *pred_entry == b {
                            *pred_entry = a;
                        }
                    }
                    for &phi in &self.blocks[s].phis {
                        if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                            for (_, from) in incoming {
                                if *from == b {
                                    *from = a;
                                }
                            }
                        }
                    }
                }
                changed = true;
            }
        }

        if any_repl {
            let (blocks, insts) = (&mut self.blocks, &mut self.insts);
            for (b, blk) in blocks.iter_mut().enumerate() {
                if !reached[b] || dead[b] {
                    continue;
                }
                for &i in blk.phis.iter().chain(&blk.body) {
                    map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
                }
                if let Some(Term::CondBr(c, t, f)) = blk.term {
                    blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
                }
            }
        }
        changed
    }

    /// Transform 4: Empty Guard Diamond -> `Select`.
    fn fold_empty_guard_diamonds(&mut self) -> bool {
        let reached = self.reached();
        let mut preds = self.reachable_preds(&reached);
        let mut dead = vec![false; self.blocks.len()];
        let mut changed = false;

        for p in 0..self.blocks.len() {
            if !reached[p] || dead[p] {
                continue;
            }
            let Some(Term::CondBr(c, t, f)) = self.blocks[p].term else {
                continue;
            };
            if t == f {
                continue;
            }
            let is_empty_single = |b: usize, preds: &[Vec<usize>], dead: &[bool]| -> Option<usize> {
                if b == 0 || b == p || dead[b] || preds[b].as_slice() != [p] {
                    return None;
                }
                if !self.blocks[b].phis.is_empty() || !self.blocks[b].body.is_empty() {
                    return None;
                }
                match self.blocks[b].term {
                    Some(Term::Br(target)) if target != b => Some(target),
                    _ => None,
                }
            };

            let shape = match (
                is_empty_single(t, &preds, &dead),
                is_empty_single(f, &preds, &dead),
            ) {
                (Some(j1), Some(j2)) if j1 == j2 => Some((j1, t, f, t, Some(f))),
                (Some(j1), _) if j1 == f => Some((f, t, p, t, None)),
                (_, Some(j2)) if j2 == t => Some((t, p, f, f, None)),
                _ => None,
            };
            let Some((j, true_pred, false_pred, drop1, drop2)) = shape else {
                continue;
            };
            if dead[j] {
                continue;
            }

            let mut phi_pairs: Vec<(u32, V, V)> = Vec::with_capacity(self.blocks[j].phis.len());
            let mut ok = true;
            for &phi in &self.blocks[j].phis {
                let ty = self.insts[phi as usize].ty;
                if self.is_handle_ty(ty) {
                    ok = false;
                    break;
                }
                let Op::Phi(incoming) = &self.insts[phi as usize].op else {
                    ok = false;
                    break;
                };
                let vt = incoming
                    .iter()
                    .find(|&&(_, from)| from == true_pred)
                    .map(|&(v, _)| v);
                let vf = incoming
                    .iter()
                    .find(|&&(_, from)| from == false_pred)
                    .map(|&(v, _)| v);
                let (Some(vt), Some(vf)) = (vt, vf) else {
                    ok = false;
                    break;
                };
                if vt != vf && !self.is_selectable_scalar(ty) {
                    ok = false;
                    break;
                }
                phi_pairs.push((phi, vt, vf));
            }
            if !ok {
                continue;
            }

            for (phi, vt, vf) in phi_pairs {
                let merged = if vt == vf {
                    vt
                } else {
                    self.select(p, c, vt, vf)
                };
                if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                    incoming.retain(|&(_, from)| from != drop1 && Some(from) != drop2 && from != p);
                    incoming.push((merged, p));
                }
            }
            self.blocks[p].term = Some(Term::Br(j));
            self.blocks[drop1].term = None;
            dead[drop1] = true;
            if let Some(d2) = drop2 {
                self.blocks[d2].term = None;
                dead[d2] = true;
            }
            preds[j].retain(|&x| x != drop1 && Some(x) != drop2 && x != p);
            preds[j].push(p);
            changed = true;
        }
        changed
    }

    /// Transform 5: Safe Empty Forwarding Block Bypass (`P -> B -> T`).
    fn bypass_empty_forwarding_blocks(&mut self) -> bool {
        let tree = self.dominator_tree();
        let n = self.blocks.len();
        let mut is_header = vec![false; n];
        for &b in &tree.order {
            if tree.preds[b]
                .iter()
                .any(|&p| dominates(&tree.idom, b, p) || tree.number[b] <= tree.number[p])
            {
                is_header[b] = true;
            }
        }
        let loops = self.cfg_natural_loops(&tree);
        let mut loops_of: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (li, lp) in loops.iter().enumerate() {
            for &b in &lp.blocks {
                loops_of[b].push(li);
            }
        }
        let exits_any_loop = |p: usize, t: usize| -> bool {
            loops_of[p].iter().any(|&li| !loops[li].in_loop[t])
        };

        let mut pred_count: Vec<usize> = tree.preds.iter().map(Vec::len).collect();
        let mut changed = false;

        for &p in &tree.order {
            for arm in 0..2usize {
                let (b, other_opt) = match (arm, self.blocks[p].term) {
                    (0, Some(Term::Br(b))) => (b, None),
                    (0, Some(Term::CondBr(_, t, f))) => (t, Some(f)),
                    (1, Some(Term::CondBr(_, t, f))) => (f, Some(t)),
                    _ => continue,
                };
                if b == 0
                    || b == p
                    || !self.blocks[b].phis.is_empty()
                    || !self.blocks[b].body.is_empty()
                {
                    continue;
                }
                let Some(Term::Br(target)) = self.blocks[b].term else {
                    continue;
                };
                if target == b {
                    continue;
                }
                let other_is_target = other_opt == Some(target);
                if other_is_target && !self.blocks[target].phis.is_empty() {
                    continue;
                }
                let is_cond_split = other_opt.is_some_and(|other| other != b && !other_is_target);
                if is_header[target] && (is_cond_split || pred_count[b] > 1) {
                    continue;
                }
                if is_cond_split
                    && (tree.number[target] <= tree.number[b] || exits_any_loop(p, target))
                {
                    continue;
                }
                let mut b_vals = Vec::with_capacity(self.blocks[target].phis.len());
                let mut phis_ok = true;
                for &phi in &self.blocks[target].phis {
                    let Op::Phi(incoming) = &self.insts[phi as usize].op else {
                        phis_ok = false;
                        break;
                    };
                    if let Some(&(v, _)) = incoming.iter().find(|&&(_, from)| from == b) {
                        b_vals.push((phi, v));
                    } else {
                        phis_ok = false;
                        break;
                    }
                }
                if !phis_ok {
                    continue;
                }

                self.blocks[p].term = match (arm, self.blocks[p].term) {
                    (0, Some(Term::Br(_))) => Some(Term::Br(target)),
                    (0, Some(Term::CondBr(c, _, f))) => Some(Term::CondBr(c, target, f)),
                    (1, Some(Term::CondBr(c, t, _))) => Some(Term::CondBr(c, t, target)),
                    (_, term) => term,
                };
                pred_count[b] -= 1;
                if pred_count[b] == 0 {
                    for (phi, _) in b_vals {
                        if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                            for (_, from) in incoming {
                                if *from == b {
                                    *from = p;
                                }
                            }
                        }
                    }
                    self.blocks[b].term = None;
                } else {
                    pred_count[target] += 1;
                    for (phi, v) in b_vals {
                        if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                            incoming.push((v, p));
                        }
                    }
                }
                changed = true;
            }
        }
        changed
    }

    /// Transform 6: Adjacent Same-Guard & Complementary-Guard Diamond Coalescing.
    fn coalesce_guard_diamonds(&mut self) -> bool {
        let reached = self.reached();
        let preds = self.reachable_preds(&reached);
        let effects = self.effects();

        let mut total_uses = vec![0u32; self.insts.len()];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(u) = v {
                        total_uses[u as usize] += 1;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), _, _)) = blk.term {
                total_uses[c as usize] += 1;
            }
        }

        let mut touched = vec![false; self.blocks.len()];
        let mut changed = false;

        'outer: for p in 0..self.blocks.len() {
            if !reached[p] || touched[p] {
                continue;
            }
            let Some(Term::CondBr(g1, s1, s2)) = self.blocks[p].term else {
                continue;
            };
            if s1 == s2 {
                continue;
            }

            for (t1, j1, p1_t1) in [(s1, s2, true), (s2, s1, false)] {
                if t1 == 0
                    || j1 == 0
                    || t1 == p
                    || j1 == p
                    || touched[t1]
                    || touched[j1]
                    || preds[t1].as_slice() != [p]
                    || !self.blocks[t1].phis.is_empty()
                    || self.blocks[t1].term != Some(Term::Br(j1))
                    || preds[j1].len() != 2
                    || !((preds[j1][0] == p && preds[j1][1] == t1)
                        || (preds[j1][0] == t1 && preds[j1][1] == p))
                {
                    continue;
                }
                let Some(Term::CondBr(g2, u1, u2)) = self.blocks[j1].term else {
                    continue;
                };
                if u1 == u2 {
                    continue;
                }

                for (t2, j2, p2_t2) in [(u1, u2, true), (u2, u1, false)] {
                    if t2 == 0
                        || t2 == p
                        || t2 == t1
                        || t2 == j1
                        || j2 == p
                        || j2 == t1
                        || j2 == j1
                        || j2 == t2
                        || touched[t2]
                        || touched[j2]
                        || preds[t2].as_slice() != [j1]
                        || !self.blocks[t2].phis.is_empty()
                        || self.blocks[t2].term != Some(Term::Br(j2))
                    {
                        continue;
                    }

                    let same_cond = g1 == g2;
                    let opp_cond = !same_cond && self.is_logical_not(g1, g2);
                    if !same_cond && !opp_cond {
                        continue;
                    }
                    let is_same_guard =
                        (same_cond && p1_t1 == p2_t2) || (opp_cond && p1_t1 != p2_t2);

                    let j1_g2_inst: Option<u32> = if self.blocks[j1].body.is_empty() {
                        None
                    } else if !is_same_guard && self.blocks[j1].body.len() == 1 {
                        let gi = self.blocks[j1].body[0];
                        if V::Inst(gi) != g2
                            || !matches!(
                                self.insts[gi as usize].op,
                                Op::Cmp(..) | Op::Bin(Bin::Xor, ..)
                            )
                        {
                            continue;
                        }
                        let mut uses_j1_phi = false;
                        for_each_operand(&self.insts[gi as usize].op, |v| {
                            if let V::Inst(u) = v
                                && (u == gi || self.blocks[j1].phis.contains(&u))
                            {
                                uses_j1_phi = true;
                            }
                        });
                        if uses_j1_phi {
                            continue;
                        }
                        Some(gi)
                    } else {
                        continue;
                    };

                    if self.blocks[t1]
                        .body
                        .iter()
                        .any(|&i| self.blocks_guard_coalescing(&effects, i))
                        || self.blocks[t2]
                            .body
                            .iter()
                            .any(|&i| self.blocks_guard_coalescing(&effects, i))
                    {
                        continue;
                    }

                    if !is_same_guard {
                        let mut w1 = false;
                        let mut r1 = false;
                        for &i in &self.blocks[t1].body {
                            match self.class(&effects, i) {
                                Effect::Writes => w1 = true,
                                Effect::Reads => r1 = true,
                                _ => {}
                            }
                        }
                        let mut w2 = false;
                        let mut r2 = false;
                        for &i in &self.blocks[t2].body {
                            match self.class(&effects, i) {
                                Effect::Writes => w2 = true,
                                Effect::Reads => r2 = true,
                                _ => {}
                            }
                        }
                        if (w1 && (w2 || r2)) || (w2 && (w1 || r1)) {
                            continue;
                        }
                    }

                    if self.blocks[j1]
                        .phis
                        .iter()
                        .chain(&self.blocks[j2].phis)
                        .any(|&phi| self.is_handle_ty(self.insts[phi as usize].ty))
                    {
                        continue;
                    }

                    let mut j1_phis: HashMap<u32, (V, V)> =
                        HashMap::with_capacity(self.blocks[j1].phis.len());
                    let mut phis_ok = true;
                    for &phi in &self.blocks[j1].phis {
                        let Op::Phi(incoming) = &self.insts[phi as usize].op else {
                            phis_ok = false;
                            break;
                        };
                        if incoming.len() != 2 {
                            phis_ok = false;
                            break;
                        }
                        let vt1 = incoming.iter().find(|&&(_, b)| b == t1).map(|&(v, _)| v);
                        let vp = incoming.iter().find(|&&(_, b)| b == p).map(|&(v, _)| v);
                        let (Some(vt1), Some(vp)) = (vt1, vp) else {
                            phis_ok = false;
                            break;
                        };
                        j1_phis.insert(phi, (vt1, vp));
                    }
                    if !phis_ok {
                        continue;
                    }

                    for &phi in &self.blocks[j2].phis {
                        let Op::Phi(incoming) = &self.insts[phi as usize].op else {
                            phis_ok = false;
                            break;
                        };
                        let has_j1 = incoming.iter().any(|&(_, b)| b == j1);
                        let has_t2 = incoming.iter().any(|&(_, b)| b == t2);
                        if !has_j1 || !has_t2 {
                            phis_ok = false;
                            break;
                        }
                    }
                    if !phis_ok {
                        continue;
                    }

                    let mut local_uses: HashMap<u32, u32> = HashMap::new();
                    for &i in &self.blocks[t2].body {
                        for_each_operand(&self.insts[i as usize].op, |v| {
                            if let V::Inst(u) = v
                                && j1_phis.contains_key(&u)
                            {
                                *local_uses.entry(u).or_insert(0) += 1;
                            }
                        });
                    }
                    for &phi in &self.blocks[j2].phis {
                        if let Op::Phi(incoming) = &self.insts[phi as usize].op {
                            for &(v, from) in incoming {
                                if (from == j1 || from == t2)
                                    && let V::Inst(u) = v
                                    && j1_phis.contains_key(&u)
                                {
                                    *local_uses.entry(u).or_insert(0) += 1;
                                }
                            }
                        }
                    }

                    let j2_only_from_pair = preds[j2].len() == 2
                        && ((preds[j2][0] == j1 && preds[j2][1] == t2)
                            || (preds[j2][0] == t2 && preds[j2][1] == j1));
                    let mut move_to_j2 = Vec::new();
                    for &phi in &self.blocks[j1].phis {
                        let loc = local_uses.get(&phi).copied().unwrap_or(0);
                        if loc < total_uses[phi as usize] {
                            if !j2_only_from_pair {
                                phis_ok = false;
                                break;
                            }
                            move_to_j2.push(phi);
                        }
                    }
                    if !phis_ok {
                        continue;
                    }

                    if let Some(gi) = j1_g2_inst
                        && total_uses[gi as usize] > 1
                    {
                        self.blocks[p].body.push(gi);
                    }

                    for &i in &self.blocks[t2].body {
                        map_operands(&mut self.insts[i as usize].op, |v| {
                            if let V::Inst(u) = v
                                && let Some(&(vt1, vp)) = j1_phis.get(&u)
                            {
                                return if is_same_guard { vt1 } else { vp };
                            }
                            v
                        });
                    }

                    for &phi in &self.blocks[j2].phis {
                        if let Op::Phi(incoming) = &mut self.insts[phi as usize].op {
                            for (v, from) in incoming {
                                if *from == j1 {
                                    if let V::Inst(u) = *v
                                        && let Some(&(vt1, vp)) = j1_phis.get(&u)
                                    {
                                        *v = if is_same_guard { vp } else { vt1 };
                                    }
                                    *from = if is_same_guard { p } else { t1 };
                                } else if *from == t2
                                    && let V::Inst(u) = *v
                                    && let Some(&(vt1, vp)) = j1_phis.get(&u)
                                {
                                    *v = if is_same_guard { vt1 } else { vp };
                                }
                            }
                        }
                    }

                    for phi in move_to_j2 {
                        let (vt1, vp) = j1_phis[&phi];
                        let edges = if is_same_guard {
                            vec![(vt1, t2), (vp, p)]
                        } else {
                            vec![(vt1, t1), (vp, t2)]
                        };
                        self.insts[phi as usize].op = Op::Phi(edges);
                        self.blocks[j2].phis.push(phi);
                    }

                    if is_same_guard {
                        self.blocks[p].term = Some(if p1_t1 {
                            Term::CondBr(g1, t1, j2)
                        } else {
                            Term::CondBr(g1, j2, t1)
                        });
                        self.blocks[t1].term = Some(Term::Br(t2));
                    } else {
                        self.blocks[p].term = Some(if p1_t1 {
                            Term::CondBr(g1, t1, t2)
                        } else {
                            Term::CondBr(g1, t2, t1)
                        });
                        self.blocks[t1].term = Some(Term::Br(j2));
                    }
                    self.blocks[j1].phis.clear();
                    self.blocks[j1].body.clear();
                    self.blocks[j1].term = None;

                    for b in [p, t1, j1, t2, j2] {
                        touched[b] = true;
                    }
                    changed = true;
                    continue 'outer;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Kit, kit, run};
    use super::super::{ALL, DEAD, SIMPLIFY_CFG};
    use super::super::super::{Attr, Bin, Op, Term, V, pred};

    #[test]
    fn simplify_cfg_branch_inversion_same_target_collapse_and_linear_merge() {
        let Kit {
            mut m,
            b: b0,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let (k0, k1, k2, k5) = (m.i32(0), m.i32(1), m.i32(2), m.i32(5));
        let tr = m.bool(true);

        let x = m.call(b0, load_input, vec![k0, k0]);
        let c = m.cmp(b0, pred::NE, x, k0);
        let nc = m.bin(b0, Bin::Xor, c, tr);
        let b_true = m.new_block();
        let b_false = m.new_block();
        let b_chain = m.new_block();
        let join = m.new_block();
        m.terminate(b0, Term::CondBr(nc, b_true, b_false));

        let v1 = m.bin(b_true, Bin::Add, x, k1);
        m.terminate(b_true, Term::Br(b_chain));
        let p_chain = m.phi(b_chain, i32t);
        m.set_phi(p_chain, vec![(v1, b_true)]);
        let v1b = m.bin(b_chain, Bin::Add, p_chain, k2);
        m.terminate(b_chain, Term::CondBr(c, join, join));

        let v2 = m.bin(b_false, Bin::Add, x, k5);
        m.terminate(b_false, Term::Br(join));

        let res = m.phi(join, i32t);
        m.set_phi(res, vec![(v1b, b_chain), (v1b, b_chain), (v2, b_false)]);
        m.call(join, writes, vec![k0, res]);
        m.terminate(join, Term::Ret);

        let before0 = run(&m, &[0]);
        let before7 = run(&m, &[7]);

        m.optimise(SIMPLIFY_CFG | DEAD);

        assert!(matches!(
            m.blocks[b0].term,
            Some(Term::CondBr(cond, t, f)) if cond == c && t == b_false && f == b_true
        ));
        assert!(matches!(m.blocks[b_true].term, Some(Term::Br(t)) if t == join));
        assert!(m.blocks[b_chain].term.is_none());
        let V::Inst(res_i) = res else { unreachable!() };
        let Op::Phi(ref inc) = m.insts[res_i as usize].op else {
            unreachable!()
        };
        assert_eq!(inc.len(), 2);
        assert_eq!(run(&m, &[0]), before0);
        assert_eq!(run(&m, &[7]), before7);
        m.write();
    }

    #[test]
    fn simplify_cfg_empty_guard_diamond_to_select_and_skips_dx_types_handle() {
        let Kit {
            mut m,
            b: p,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let (k0, k1, k9) = (m.i32(0), m.i32(1), m.i32(9));
        let x = m.call(p, load_input, vec![k0, k0]);
        let y = m.call(p, load_input, vec![k1, k0]);
        let c = m.cmp(p, pred::NE, x, k0);
        let empty_b = m.new_block();
        let join = m.new_block();
        m.terminate(p, Term::CondBr(c, empty_b, join));
        m.terminate(empty_b, Term::Br(join));
        let phi = m.phi(join, i32t);
        m.set_phi(phi, vec![(y, empty_b), (k9, p)]);
        m.call(join, writes, vec![k0, phi]);
        m.terminate(join, Term::Ret);

        let before0 = run(&m, &[0, 42]);
        let before1 = run(&m, &[3, 42]);

        m.optimise(SIMPLIFY_CFG);

        assert!(matches!(m.blocks[p].term, Some(Term::Ret)));
        assert!(m.blocks[p].body.iter().any(|&i| matches!(
            m.insts[i as usize].op,
            Op::Select(cond, vt, vf) if cond == c && vt == y && vf == k9
        )));
        assert_eq!(run(&m, &[0, 42]), before0);
        assert_eq!(run(&m, &[3, 42]), before1);
        m.write();

        // HARD INVARIANT: empty guard diamond with `"dx.types.Handle"` PHI MUST NOT fold to Select.
        let Kit {
            mut m,
            b: p,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let i8t = m.int(8);
        let i8p = m.ptr(i8t);
        let handle_ty = m.named_struct("dx.types.Handle", vec![i8p]);
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let f_h_ty = m.func_ty(handle_ty, vec![i32t]);
        let f_use_ty = m.func_ty(i32t, vec![handle_ty]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let make_h = m.function("dx.op.createHandleFromHeap", f_h_ty, Some(Attr::ReadNone), false);
        let use_h = m.function("dx.op.rawBufferLoad.i32", f_use_ty, Some(Attr::ReadOnly), false);
        let (k0, k1) = (m.i32(0), m.i32(1));
        let x = m.call(p, load_input, vec![k0, k0]);
        let h1 = m.call(p, make_h, vec![k0]);
        let h2 = m.call(p, make_h, vec![k1]);
        let c = m.cmp(p, pred::NE, x, k0);
        let empty_b = m.new_block();
        let join = m.new_block();
        m.terminate(p, Term::CondBr(c, empty_b, join));
        m.terminate(empty_b, Term::Br(join));
        let h_phi = m.phi(join, handle_ty);
        m.set_phi(h_phi, vec![(h1, empty_b), (h2, p)]);
        let loaded = m.call(join, use_h, vec![h_phi]);
        m.call(join, writes, vec![k0, loaded]);
        m.terminate(join, Term::Ret);

        m.optimise(ALL);

        for blk in &m.blocks {
            for &i in &blk.body {
                if matches!(m.insts[i as usize].op, Op::Select(..)) {
                    assert!(
                        !m.is_handle_ty(m.insts[i as usize].ty),
                        "SimplifyCFG must NEVER select dx.types.Handle"
                    );
                }
            }
        }
        assert!(matches!(m.blocks[p].term, Some(Term::CondBr(..))));
        m.write();
    }

    #[test]
    fn simplify_cfg_coalesces_adjacent_same_and_complementary_guard_diamonds_with_safety_guards() {
        // 1. Same-guard diamond coalescing.
        let Kit {
            mut m,
            b: p,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let (k0, k1, k2, k7) = (m.i32(0), m.i32(1), m.i32(2), m.i32(7));
        let x = m.call(p, load_input, vec![k0, k0]);
        let g = m.cmp(p, pred::NE, x, k0);
        let t1 = m.new_block();
        let j1 = m.new_block();
        let t2 = m.new_block();
        let j2 = m.new_block();
        m.terminate(p, Term::CondBr(g, t1, j1));
        let a1 = m.bin(t1, Bin::Add, x, k1);
        m.call(t1, writes, vec![k0, a1]);
        m.terminate(t1, Term::Br(j1));
        let r1 = m.phi(j1, i32t);
        m.set_phi(r1, vec![(a1, t1), (k7, p)]);
        m.terminate(j1, Term::CondBr(g, t2, j2));
        let a2 = m.bin(t2, Bin::Add, r1, k2);
        m.call(t2, writes, vec![k1, a2]);
        m.terminate(t2, Term::Br(j2));
        let r2 = m.phi(j2, i32t);
        m.set_phi(r2, vec![(a2, t2), (r1, j1)]);
        let sum = m.bin(j2, Bin::Add, r2, r1);
        m.call(j2, writes, vec![k2, sum]);
        m.terminate(j2, Term::Ret);

        let before0 = run(&m, &[0]);
        let before5 = run(&m, &[5]);
        m.optimise(SIMPLIFY_CFG);
        assert!(m.blocks[j1].term.is_none());
        assert!(m.blocks[t2].term.is_none());
        assert_eq!(run(&m, &[0]), before0);
        assert_eq!(run(&m, &[5]), before5);
        m.write();

        // 2. Complementary dynamic SMEM diamond collapses into if/else.
        let Kit {
            mut m,
            b: p,
            reads,
            writes,
            ..
        } = kit();
        let i32t = m.int(32);
        let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
        let load_input = m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
        let cbuf = m.function("dx.op.cbufferLoadLegacy.i32", f_in_ty, Some(Attr::ReadOnly), false);
        let (k0, k1) = (m.i32(0), m.i32(1));
        let stride = m.call(p, load_input, vec![k0, k0]);
        let addr = m.call(p, load_input, vec![k1, k0]);
        let is_buf = m.cmp(p, pred::NE, stride, k0);
        let t1 = m.new_block();
        let j1 = m.new_block();
        let t2 = m.new_block();
        let j2 = m.new_block();
        m.terminate(p, Term::CondBr(is_buf, t1, j1));
        let v_raw = m.call(t1, reads, vec![addr, k0]);
        m.terminate(t1, Term::Br(j1));
        let raw_phi = m.phi(j1, i32t);
        m.set_phi(raw_phi, vec![(v_raw, t1), (k0, p)]);
        let is_cbuf = m.cmp(j1, pred::EQ, stride, k0);
        m.terminate(j1, Term::CondBr(is_cbuf, t2, j2));
        let v_cbuf = m.call(t2, cbuf, vec![addr, k1]);
        m.terminate(t2, Term::Br(j2));
        let both_phi = m.phi(j2, i32t);
        m.set_phi(both_phi, vec![(v_cbuf, t2), (raw_phi, j1)]);
        m.call(j2, writes, vec![k0, both_phi]);
        m.terminate(j2, Term::Ret);

        let before0 = run(&m, &[0, 7]);
        let before1 = run(&m, &[16, 7]);
        m.optimise(SIMPLIFY_CFG | DEAD);
        assert!(matches!(
            m.blocks[p].term,
            Some(Term::CondBr(cond, t, f)) if cond == is_buf && t == t1 && f == t2
        ));
        assert!(m.blocks[j1].term.is_none());
        assert_eq!(run(&m, &[0, 7]), before0);
        assert_eq!(run(&m, &[16, 7]), before1);
        m.write();

        // 3. Cross-lane / implicit-deriv sample safety guard rejects coalescing.
        let blocked_ops: &[(&str, Option<Attr>, u32)] = &[
            ("dx.op.quadReadLaneAt.i32", Some(Attr::NoUnwind), 122),
            ("dx.op.waveReadLaneAt.i32", Some(Attr::NoUnwind), 117),
            ("dx.op.sample.f32", Some(Attr::ReadOnly), 60),
            ("dx.op.unary.f32", Some(Attr::ReadNone), 83),
            ("dx.op.calculateLOD", Some(Attr::ReadOnly), 81),
            ("dx.op.isHelperLane", Some(Attr::ReadNone), 221),
        ];
        for &(op_name, attr, opcode) in blocked_ops {
            for same_guard in [true, false] {
                let Kit {
                    mut m,
                    b: p,
                    writes,
                    ..
                } = kit();
                let i32t = m.int(32);
                let f_in_ty = m.func_ty(i32t, vec![i32t, i32t]);
                let load_input =
                    m.function("dx.op.loadInput.i32", f_in_ty, Some(Attr::ReadNone), false);
                let op_fn = m.function(op_name, f_in_ty, attr, false);
                let (k0, k1, op_k) = (m.i32(0), m.i32(1), m.i32(opcode));
                let x = m.call(p, load_input, vec![k0, k0]);
                let g1 = m.cmp(p, pred::NE, x, k0);
                let t1 = m.new_block();
                let j1 = m.new_block();
                let t2 = m.new_block();
                let j2 = m.new_block();
                m.terminate(p, Term::CondBr(g1, t1, j1));
                let v1 = m.bin(t1, Bin::Add, x, k1);
                m.terminate(t1, Term::Br(j1));
                let p1 = m.phi(j1, i32t);
                m.set_phi(p1, vec![(v1, t1), (k0, p)]);
                let g2 = if same_guard {
                    g1
                } else {
                    m.cmp(j1, pred::EQ, x, k0)
                };
                m.terminate(j1, Term::CondBr(g2, t2, j2));
                let v2 = m.call(t2, op_fn, vec![op_k, p1]);
                m.terminate(t2, Term::Br(j2));
                let p2 = m.phi(j2, i32t);
                m.set_phi(p2, vec![(v2, t2), (p1, j1)]);
                m.call(j2, writes, vec![k0, p2]);
                m.terminate(j2, Term::Ret);
                m.optimise(SIMPLIFY_CFG);
                assert!(
                    matches!(m.blocks[j1].term, Some(Term::CondBr(..))),
                    "{op_name} (same_guard={same_guard}) MUST NOT coalesce"
                );
                m.write();
            }
        }
    }
}
