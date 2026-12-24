//! What every lane of a console wave holds alike, and where the whole wave stands together.
//!
//! A console wave64 compute program run as two host waves of 32 is exact only if the two
//! halves agree on everything the console has once per wave: its scalar registers, and the way
//! it goes at every branch it takes as one. The halves can only give each other values where
//! both stand (a group barrier must be reached by every thread), so the lowering has to know
//!
//! - which blocks every lane of the console wave runs together ([`Alike::all`]): no branch at
//!   which lanes may part lies between the entry and the block;
//! - which values are the same in every lane of the console wave ([`Alike::holds`]): a scalar
//!   made of such values, a VGPR written lane by lane from them, a load at such an address, a
//!   join of them where the lanes arrive together, a value the halves exchange. The compiler
//!   keeps wave-uniform data in VGPRs and fetches it with `v_readfirstlane`; of such a value
//!   each lane's own copy is the first lane's, and nothing needs exchanging.
//!
//! The two depend on each other (a branch on values alike in every lane is taken by the whole
//! wave; a join is alike only where the lanes arrive together), so they are found together as
//! the greatest fixed point: everything is taken to be alike and the wave to stay together,
//! and whatever a rule does not carry is struck until nothing changes. That is sound because
//! each rule only relies on what happened earlier in the wave's run: the first instruction to
//! make two lanes differ, or the first branch at which lanes part, would have to be one whose
//! rule holds, with everything before it alike.
//!
//! Scalars count too. Structurisation gives every lane its own copy of the scalar registers,
//! and trusts a branch on SCC to go one way for the whole wave. That is not so for a scalar
//! joined behind a branch lanes take differently, or carried out of a loop lanes leave at
//! different rounds, or taken from one host wave only (a wave OR that steers a loop over own
//! bits): a branch on such a scalar counts as one at which lanes may part, so no barrier is
//! put behind it.
//!
//! Also used to remove redundant first-lane reads when a compute wave runs natively.

use std::collections::{HashMap, HashSet};

use super::wave::{self, Shape};
use crate::gfx10::{Fields, Operand};
use crate::ir::{EXEC, Inst, Program, Reg, VCC, Value};
use crate::structure::{Atom, Bool, LaneExit, Structured};

/// A natural loop: its blocks, and its blocks that end in a branch with a way out.
struct Loop {
    header: usize,
    blocks: Vec<bool>,
    exits: Vec<usize>,
}

pub(super) struct Alike {
    /// Values (scalars, SCC, VGPR dwords) alike in every lane of the console wave where they
    /// are written.
    same: HashSet<Value>,
    /// Block writing each value (none: a program input).
    def: HashMap<Value, usize>,
    loops: Vec<Loop>,
    /// Per block: the loops it lies in.
    inside: Vec<Vec<usize>>,
    /// Per loop: every branch out of it is taken by the whole wave.
    left_together: Vec<bool>,
    /// Per block closed by a branch: the whole wave goes one way.
    pub together: Vec<bool>,
    /// Per branch block: the blocks only reached one way from it (its region).
    regions: Vec<(usize, Vec<bool>)>,
    /// Per block: every lane of the console wave that has not ended runs it together.
    pub all: Vec<bool>,
    /// The `v_readfirstlane` results that are the lane's own value (`find`'s `own_reads`).
    own: Vec<Value>,
}

impl Alike {
    /// Whether `v` is the same in every lane of the console wave that reads it in block `at`.
    pub(super) fn holds(&self, v: Value, at: usize) -> bool {
        self.same.contains(&v) && self.one_round(v, at)
    }

    /// Whether the lanes in block `at` all hold `v` from the same round of every loop around
    /// its writer: `at` is in the loop, or the wave leaves the loop together.
    fn one_round(&self, v: Value, at: usize) -> bool {
        match self.def.get(&v) {
            None => true,
            Some(&d) => self.inside[d].iter().all(|&l| self.loops[l].blocks[at] || self.left_together[l]),
        }
    }

    /// The branches on lane masks (by block) to take by the whole wave next: those at which
    /// lanes may part whose regions hold a block of `needs`, and those whose regions hold a
    /// place where a scalar that such a region's branch goes by is made ([`Alike::makers`]).
    ///
    /// A branch on a scalar the lanes do not hold alike is not one the halves can vote on. It
    /// may only be so because the wave does not stand together where the scalar is made (a
    /// first-lane read behind a branch on a lane mask, a wave OR that steers the loop the
    /// branch closes): the branches on lane masks around those places are taken by the wave
    /// first, and the branch is looked at again.
    pub(super) fn branches_around(
        &self,
        p: &Program,
        st: &Structured,
        needs: &[usize],
    ) -> Option<Vec<usize>> {
        let wave_any = |d: usize| st.wave_any.get(d).copied().flatten().is_some();
        let mut out = Vec::new();
        let mut made = vec![false; p.blocks.len()];
        let mut seen = HashSet::new();
        for (d, region) in &self.regions {
            if self.together[*d]
                || !needs
                    .iter()
                    .any(|&b| region.get(b).copied().unwrap_or(false))
            {
                continue;
            }
            if wave_any(*d) {
                out.push(*d);
            } else if let LaneExit::Branch { when, .. } = st.exits[*d] {
                for atom in st.bools.support(when) {
                    if let Atom::Uniform(v) | Atom::Lane(v) = atom
                        && !self.holds(v, *d)
                    {
                        self.makers(p, st, v, &mut made, &mut seen);
                    }
                }
            }
        }
        for (d, region) in &self.regions {
            if !self.together[*d]
                && wave_any(*d)
                && !out.contains(d)
                && region.iter().zip(&made).any(|(&inside, &m)| inside && m)
            {
                out.push(*d);
            }
        }
        Some(out)
    }

    /// Marks in `made` the blocks not every lane runs where the wave would have to stand
    /// together for `v` to be alike, by the rules [`find`] judges values with: a value a
    /// whole-wave section leaves by its shape (a reduction over the wave: the section's
    /// block), any other by [`rule`]: a first-lane or lane read (the halves give it where both
    /// stand), a mask operation whose SCC or number is read as data, the writer of a lane mask
    /// a ballot reads, and the blocks a join is reached from. Through the values not alike that
    /// `v` is made of: operands, not EXEC (it only masks); for a lane mask as an operand, the
    /// lane bits it stands for. What `rule` takes as alike nowhere ([`alike_nowhere`], and a
    /// lane's own first-lane read: a waterfall loop's) marks nothing and is not followed.
    fn makers(
        &self,
        p: &Program,
        st: &Structured,
        v: Value,
        made: &mut [bool],
        seen: &mut HashSet<Value>,
    ) {
        let is_mask = |x: Value| st.masks.contains_key(&x) || st.highs.contains_key(&x);
        let exec = |r: Reg| matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1);
        let mut mark = |b: usize| {
            if !self.all[b] {
                made[b] = true;
            }
        };
        let mut sections: HashMap<usize, HashMap<usize, wave::Section>> = HashMap::new();
        let mut work = vec![v];
        while let Some(v) = work.pop() {
            // (a value once: SSA values have one writer, and a loop's joins lead back to
            // values already followed)
            if !seen.insert(v) {
                continue;
            }
            let Some(&d) = self.def.get(&v) else { continue };
            let block = &p.blocks[d];
            if let Some(phi) = block.phis.iter().find(|ph| ph.value == v) {
                for (&q, &arg) in block.preds.iter().zip(&phi.args) {
                    mark(q);
                    if !self.holds(arg, q) {
                        work.push(arg);
                    }
                }
                continue;
            }
            let Some(i) = block
                .insts
                .iter()
                .position(|i| i.writes.iter().any(|w| w.1 == v))
            else {
                continue;
            };
            let inst = &block.insts[i];
            let mut from = Vec::new();
            // inside a whole-wave section: by what the simulation found the value to be, as
            // `find` judges it (before any rule)
            let in_block = sections.entry(d).or_insert_with(|| wave::sections(p, d));
            if let Some((_, sec)) = in_block.iter().find(|(s, sec)| i > **s && i < sec.end) {
                match sec.shapes.get(&v) {
                    Some(&Shape::Value(x)) => from.push(x),
                    // a reduction over the wave: the halves exchange it where both stand
                    Some(Shape::Active(..) | Shape::ActiveF64(..)) => mark(d),
                    // a constant is alike, any other shape alike nowhere
                    _ => {}
                }
                work.extend(from.into_iter().filter(|&x| !self.holds(x, d)));
                continue;
            }
            if alike_nowhere(inst) {
                continue;
            }
            match (&inst.fields, inst.name()) {
                (Fields::Valu(_), "v_readfirstlane_b32") => {
                    if !self.own.contains(&v) {
                        mark(d);
                    }
                    continue;
                }
                (Fields::Valu(_), "v_readlane_b32") => {
                    mark(d);
                    continue;
                }
                (Fields::Sop { .. }, _)
                    if inst
                        .writes
                        .iter()
                        .any(|&(r, w)| matches!(r, Reg::S(_)) && (is_mask(w) || exec(r))) =>
                {
                    mark(d);
                    continue;
                }
                (Fields::Sop { .. }, _) if super::lower::reads_mask_as_data(st, inst) => {
                    for &(r, x) in &inst.reads {
                        if exec(r) || is_mask(x) {
                            let lo = st.highs.get(&x).copied().unwrap_or(x);
                            if let Some(&w) = self.def.get(&lo) {
                                mark(w);
                            }
                        } else {
                            from.push(x);
                        }
                    }
                }
                _ => {
                    for &(r, x) in inst.reads.iter().filter(|r| !exec(r.0)) {
                        let lo = st.highs.get(&x).copied().unwrap_or(x);
                        match st.masks.get(&lo) {
                            Some(&m) if matches!(r, Reg::S(_)) && is_mask(x) => {
                                from.extend(st.bools.support(m).into_iter().filter_map(
                                    |a| match a {
                                        Atom::Uniform(u) | Atom::Lane(u) => Some(u),
                                        _ => None,
                                    },
                                ));
                            }
                            _ => from.push(x),
                        }
                    }
                }
            }
            work.extend(from.into_iter().filter(|&x| !self.holds(x, d)));
        }
    }
}

/// The analysis of `p` as `st` structures it. `own_reads`: `v_readfirstlane` results that are
/// the lane's own value by another rule (a waterfall loop's descriptor dwords), which differ
/// from lane to lane. `None` with an indirect exit.
pub(super) fn find(p: &Program, st: &Structured, own_reads: &[Value]) -> Option<Alike> {
    let n = p.blocks.len();
    let regions = super::lower::branch_regions(st, true)?;
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut index = vec![usize::MAX; n];
    for (k, &b) in order.iter().enumerate() {
        index[b] = k;
    }
    let idom = crate::ir::idoms(&p.blocks, &order, &index);
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            break true;
        }
        let d = idom.get(b).copied().unwrap_or(usize::MAX);
        if d == b || d == usize::MAX {
            break false;
        }
        b = d;
    };
    let succ = |b: usize| -> Vec<usize> {
        match st.exits[b] {
            LaneExit::Jump(t) => vec![t],
            LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
            LaneExit::End | LaneExit::Indirect => Vec::new(),
        }
    };
    let reached = |b: usize| index[b] != usize::MAX;
    // ---- loops ----
    let mut loops: Vec<Loop> = Vec::new();
    for &h in &order {
        let mut work: Vec<usize> = p.blocks[h].preds.iter().copied().filter(|&q| reached(q) && dominates(h, q)).collect();
        if work.is_empty() {
            continue;
        }
        let mut blocks = vec![false; n];
        blocks[h] = true;
        while let Some(b) = work.pop() {
            if !blocks[b] {
                blocks[b] = true;
                work.extend(p.blocks[b].preds.iter().copied().filter(|&q| reached(q)));
            }
        }
        let exits = (0..n)
            .filter(|&b| blocks[b] && matches!(st.exits[b], LaneExit::Branch { .. }) && succ(b).iter().any(|&t| !blocks[t]))
            .collect();
        loops.push(Loop { header: h, blocks, exits });
    }
    let inside: Vec<Vec<usize>> = (0..n).map(|b| (0..loops.len()).filter(|&l| loops[l].blocks[b]).collect()).collect();
    // ---- the blocks between a join and its dominator ----
    // (from the dominator on without passing the join, and from which the join is reached
    // without passing the dominator: where the lanes arriving at the join may have parted)
    let between = |b: usize| -> Vec<usize> {
        let d = idom[b];
        if d == usize::MAX || d == b {
            return Vec::new();
        }
        let mut fwd = vec![false; n];
        let mut work = vec![d];
        while let Some(x) = work.pop() {
            if fwd[x] || x == b {
                continue;
            }
            fwd[x] = true;
            work.extend(succ(x));
        }
        let mut back = vec![false; n];
        let mut work: Vec<usize> = p.blocks[b].preds.clone();
        while let Some(x) = work.pop() {
            if back[x] || !reached(x) {
                continue;
            }
            back[x] = true;
            if x != d {
                work.extend(p.blocks[x].preds.iter().copied());
            }
        }
        (0..n).filter(|&x| fwd[x] && back[x]).collect()
    };
    let joins: HashMap<usize, Vec<usize>> =
        (0..n).filter(|&b| reached(b) && !p.blocks[b].phis.is_empty()).map(|b| (b, between(b))).collect();
    // ---- everything alike until a rule says otherwise ----
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let mut def: HashMap<Value, usize> = HashMap::new();
    let mut same: HashSet<Value> = HashSet::new();
    for &(reg, v) in &p.inputs {
        // (the wave's scalars on entry; not the lanes' thread ids)
        if matches!(reg, Reg::S(c) if c != EXEC && c != EXEC + 1) {
            same.insert(v);
        }
    }
    let sections: Vec<HashMap<usize, wave::Section>> = (0..n).map(|b| wave::sections(p, b)).collect();
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            def.insert(phi.value, b);
            if reached(b) && !matches!(phi.reg, Reg::S(c) if c == EXEC || c == EXEC + 1) && !is_mask(phi.value) {
                same.insert(phi.value);
            }
        }
        for inst in &block.insts {
            for &(reg, w) in &inst.writes {
                def.insert(w, b);
                // A lane mask is no number. One a compare wrote stands for the lanes' own bits
                // of the compare (`Atom::Lane`), alike when what it compares is.
                let compare = matches!(inst.fields, Fields::Valu(_)) && matches!(reg, Reg::S(_)) && is_mask(w);
                if reached(b) && (compare || !is_mask(w)) && !matches!(reg, Reg::S(c) if c == EXEC || c == EXEC + 1) {
                    same.insert(w);
                }
            }
        }
    }
    let mut a = Alike {
        same,
        def,
        left_together: vec![true; loops.len()],
        loops,
        inside,
        together: vec![true; n],
        regions,
        all: vec![true; n],
        own: own_reads.to_vec(),
    };
    loop {
        // the branches the whole wave takes one way, and where it stands together
        let bool_alike = |a: &Alike, b: Bool, at: usize| {
            st.bools.support(b).iter().all(|atom| match *atom {
                Atom::Uniform(v) | Atom::Lane(v) => a.holds(v, at),
                _ => false,
            })
        };
        let together: Vec<bool> = (0..n)
            .map(|b| match st.exits[b] {
                LaneExit::Branch { when, .. } => st.wide.contains(&b) || bool_alike(&a, when, b),
                _ => true,
            })
            .collect();
        a.together = together;
        a.left_together = a.loops.iter().map(|l| l.exits.iter().all(|&e| a.together[e])).collect();
        let mut all = vec![true; n];
        for (d, region) in &a.regions {
            if !a.together[*d] {
                for b in (0..n).filter(|&b| region[b]) {
                    all[b] = false;
                }
            }
        }
        a.all = all;
        let mut struck: Vec<Value> = Vec::new();
        for &b in &order {
            let block = &p.blocks[b];
            // joins: every lane arrives by the same edge, with a value alike on it
            if !block.phis.is_empty() {
                let lp = a.loops.iter().position(|l| l.header == b);
                let latches = block.preds.iter().filter(|&&q| reached(q) && dominates(b, q)).count();
                let arrive = match lp {
                    Some(l) => {
                        let lo = &a.loops[l];
                        let entries = block.preds.iter().filter(|&&q| reached(q)).count() - latches;
                        let inner = latches <= 1
                            || (0..n).all(|x| !lo.blocks[x] || a.together[x]);
                        let outer = entries <= 1 || joins[&b].iter().all(|&x| lo.blocks[x] || a.together[x]);
                        inner && outer
                    }
                    None => joins[&b].iter().all(|&x| a.together[x]),
                };
                for phi in &block.phis {
                    if !a.same.contains(&phi.value) {
                        continue;
                    }
                    let ok = arrive
                        && block.preds.iter().zip(&phi.args).all(|(&q, &arg)| !reached(q) || a.holds(arg, q));
                    if !ok {
                        struck.push(phi.value);
                    }
                }
            }
            for (i, inst) in block.insts.iter().enumerate() {
                if !inst.writes.iter().any(|w| a.same.contains(&w.1)) {
                    continue;
                }
                // inside a whole-wave section: by what the simulation found the value to be
                if let Some((_, sec)) = sections[b].iter().find(|(s, sec)| i > **s && i < sec.end) {
                    for &(_, w) in &inst.writes {
                        let ok = match sec.shapes.get(&w) {
                            Some(&Shape::K(_)) => true,
                            Some(&Shape::Value(v)) => a.holds(v, b),
                            // a reduction over the wave: the halves exchange it where both stand
                            Some(&Shape::Active(..) | &Shape::ActiveF64(..)) => a.all[b],
                            _ => false,
                        };
                        if !ok && a.same.contains(&w) {
                            struck.push(w);
                        }
                    }
                    continue;
                }
                let (numbers, bits) = rule(p, st, &a, b, i, inst, own_reads, &bool_alike);
                for &(reg, w) in &inst.writes {
                    let compare = matches!(inst.fields, Fields::Valu(_)) && matches!(reg, Reg::S(_)) && is_mask(w);
                    let ok = if compare { bits } else { numbers };
                    if !ok && a.same.contains(&w) {
                        struck.push(w);
                    }
                }
            }
        }
        if struck.is_empty() {
            return Some(a);
        }
        for v in struck {
            a.same.remove(&v);
        }
    }
}

/// Whether instruction `i` of block `b` writes numbers alike in every lane of the console
/// wave, and (a compare, a carry) lane bits alike in every lane, given what is alike so far.
#[allow(clippy::too_many_arguments)]
fn rule(
    p: &Program,
    st: &Structured,
    a: &Alike,
    b: usize,
    i: usize,
    inst: &Inst,
    own_reads: &[Value],
    bool_alike: &dyn Fn(&Alike, Bool, usize) -> bool,
) -> (bool, bool) {
    let name = inst.name();
    let is_mask = |v: Value| st.masks.contains_key(&v) || st.highs.contains_key(&v);
    let exec = |r: Reg| matches!(r, Reg::S(c) if c == EXEC || c == EXEC + 1);
    // a lane mask as an operand: every lane's bit of it alike
    let mask_alike = |v: Value| {
        let lo = st.highs.get(&v).copied().unwrap_or(v);
        st.masks.get(&lo).is_some_and(|&m| bool_alike(a, m, b))
    };
    // every register the instruction reads as an operand (not EXEC, which masks it, nor the
    // old value of a VGPR it writes, which only lanes outside EXEC keep)
    let operands = || {
        let regs = crate::ir::operand_reads(p, inst);
        inst.reads.iter().filter(|r| regs.contains(&r.0) && !exec(r.0)).all(|&(reg, x)| match reg {
            Reg::S(_) if is_mask(x) => mask_alike(x),
            _ => a.holds(x, b),
        })
    };
    // lanes outside EXEC keep the old value: alike only if every lane is outside or none is,
    // and the old value is alike too
    let guard = || match st.guards[b][i] {
        None => true,
        Some(g) => {
            bool_alike(a, g, b)
                && inst.writes.iter().filter(|w| matches!(w.0, Reg::V(_))).all(|w| inst.read(w.0).is_none_or(|old| a.holds(old, b)))
        }
    };
    match &inst.fields {
        Fields::Sop { .. } => {
            let masky = inst.writes.iter().any(|&(r, w)| matches!(r, Reg::S(_)) && (is_mask(w) || exec(r)));
            if masky {
                // SCC of a mask operation as data is "some lane of the wave has it": the halves
                // exchange it where both stand
                (a.all[b], false)
            } else if super::lower::reads_mask_as_data(st, inst) {
                // a ballot: the halves exchange it where the mask is written, if both stand
                // there
                let ok = inst.reads.iter().all(|&(reg, x)| {
                    if exec(reg) || is_mask(x) {
                        let lo = st.highs.get(&x).copied().unwrap_or(x);
                        a.def.get(&lo).is_none_or(|&d| a.all[d])
                    } else {
                        a.holds(x, b)
                    }
                });
                (ok, false)
            } else {
                (inst.reads.iter().all(|&(_, x)| a.holds(x, b)), false)
            }
        }
        Fields::Smem { .. } => (inst.reads.iter().all(|&(_, x)| a.holds(x, b)), false),
        Fields::Valu(v) => {
            match name {
                "v_readfirstlane_b32" if v.dpp.is_none() && v.sdwa.is_none() => {
                    if inst.writes.iter().any(|w| own_reads.contains(&w.1)) {
                        return (false, false);
                    }
                    // of a value alike in every lane, the lane's own; else the halves
                    // exchange the first lane's where both stand
                    let src = match v.src.first() {
                        Some(&Operand::Vector { reg, .. }) => inst.read(Reg::V(reg)),
                        _ => None,
                    };
                    return (src.is_some_and(|x| a.holds(x, b)) || a.all[b], false);
                }
                // the lane that holds it gives it to both halves where both stand
                "v_readlane_b32" => return (a.all[b], false),
                _ => {}
            }
            if alike_nowhere(inst) {
                return (false, false);
            }
            let accumulator = match name {
                "v_fmac_f32" | "v_mac_f32" | "v_mac_legacy_f32" => {
                    matches!(v.dst, Some(Operand::Vector { reg, .. })
                        if inst.read(Reg::V(reg)).is_some_and(|x| a.holds(x, b)))
                }
                _ => true,
            };
            let lane_bit = if name == "v_cndmask_b32" || name.contains("_co_ci_") {
                matches!(v.src.get(2), Some(Operand::Scalar { code, .. })
                    if inst.read(Reg::S(*code)).is_some_and(mask_alike))
            } else if name.starts_with("v_div_fmas_") {
                inst.read(Reg::S(VCC)).is_some_and(mask_alike)
            } else {
                true
            };
            let ops = accumulator && lane_bit && operands();
            (ops && guard(), ops)
        }
        // a load at an address alike in every lane reads one value
        Fields::Buffer { .. } | Fields::Image { .. } if !alike_nowhere(inst) => {
            (operands() && guard(), false)
        }
        _ => (false, false),
    }
}

/// Whether [`rule`] takes what `inst` writes as alike nowhere, whatever else is alike and
/// wherever the wave stands. [`Alike::makers`] neither marks nor follows such a value.
fn alike_nowhere(inst: &Inst) -> bool {
    let name = inst.name();
    match &inst.fields {
        Fields::Sop { .. } | Fields::Smem { .. } => false,
        Fields::Valu(v) => {
            let reads_lane_state = v.src.iter().any(|o| match *o {
                Operand::Scalar { code, .. } => code == EXEC || code == EXEC + 1,
                Operand::Const(251 | 252 | 254) => true,
                _ => false,
            });
            !matches!(name, "v_readfirstlane_b32" | "v_readlane_b32")
                && (v.dpp.is_some()
                    || v.sdwa.is_some()
                    || name.starts_with("v_mbcnt")
                    || name.starts_with("v_cmpx")
                    || name.starts_with("v_interp")
                    || name.starts_with("v_movrel")
                    || matches!(name, "v_swap_b32" | "v_swaprel_b32")
                    || name.contains("lane")
                    || reads_lane_state)
        }
        Fields::Buffer { .. } => !name.starts_with("buffer_load_"),
        Fields::Image { .. } => !matches!(
            name,
            "image_load"
                | "image_load_mip"
                | "image_sample_lz"
                | "image_sample_lz_o"
                | "image_sample_l"
                | "image_sample_c_lz"
                | "image_sample_d"
                | "image_sample_d_cl"
                | "image_gather4_lz"
                | "image_gather4_lz_o"
                | "image_gather4_l"
                | "image_gather4_l_o"
        ),
        _ => true,
    }
}

#[cfg(test)]
#[test]
fn scalar_math_propagates_through_vgprs_without_marking_lane_inputs_uniform() {
    let code: Vec<_> = [
        0xD504_0089u32, 0x0000_160F, // v_sub_f32 v137, s15, s11
        0xD504_008A, 0x0000_1789, // v_sub_f32 v138, v137, s11
        0x7E18_058A, // v_readfirstlane_b32 s12, v138
        0xD504_008B, 0x0000_1700, // v_sub_f32 v139, v0, s11
        0xD52B_008B, 0x0000_160F, // v_fmac_f32 v139, s15, s11
        0x7E1A_058B, // v_readfirstlane_b32 s13, v139
        0xBF81_0000, // s_endpgm
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    let program = crate::ir::build(&code, false, 140).unwrap();
    let structured = crate::structure::structure(&program).unwrap();
    let alike = find(&program, &structured, &[]).unwrap();
    let insts = &program.blocks[0].insts;
    assert!(alike.holds(insts[2].read(Reg::V(138)).unwrap(), 0));
    assert!(!alike.holds(insts[5].read(Reg::V(139)).unwrap(), 0));
}
