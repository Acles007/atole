//! Values that do not depend on where they run, made once: in a compute
//! program that repeats much of its arithmetic in sibling branches (a cell
//! index and its bounds tests, made again on each way through a search tree),
//! every instruction whose value does not depend on where it runs and that
//! cannot trap is placed up, in the block that makes the last of its operands,
//! where [`REUSE`] makes the copies one, then down, in the lowest block that
//! dominates its readers, never into a loop, and not below a call that may
//! read it in another lane.
//!
//! For Radeon cards (`emit::shader_opt`): `CS_ScreenProbes_ActivateRays`
//! (39f0e9aeb156a61c) needed more registers than there are, and AMD's compiler
//! kept the rest in memory: 1.6 ms a frame became 133 on an RX 6600 XT
//! (skuza-oss/vodka #2073).
//! On an RX 7900 GRE it went from 0.72 ms to under 0.12 with it, the
//! frame 0.6 to 0.9 ms faster over eight alternated pairs, and wrote the same
//! (larpcity/larp #6046).
//!
//! Ported from larpcity/larp #6596 (conewaffler, 0c35161f and 115fc66f, via
//! vanya890; GPL-3.0-or-later), to this optimiser's merge walk.
//! Adapted from soothad's eldavier888/vodka@13e6cae via Neutralepflaume (#3586).

mod audit;

use super::{
    Bin, Cast, Const, CseScope, Effect, FIXED, Module, Op, OptConfig, REUSE, Term, V,
    for_each_operand,
};

/// The least share of a program's instructions, in percent, that placing its
/// values must make one with another for the placement to be kept.
pub(super) const MIN_SHARE: usize = 20;

/// The least number of a program's instructions that placing its values must
/// make one with another for it to be kept. A calibration of the authors': six
/// smaller programs reach the share, had no registers in memory, and used
/// more of them with their values held over more of the program.
pub(super) const MIN_MERGED: usize = 3000;

const ACTIVATE_RAYS: u64 = 0x39f0_e9ae_b156_a61c;

impl Module {
    /// Whether instruction `i` gives the same value wherever it runs and
    /// cannot trap there: arithmetic but integer division and remainder (a
    /// divisor a branch kept from zero would no longer be), compares,
    /// selects, field extracts, casts but a float to integer one (not
    /// defined out of range, so it stays behind the branch that guards it)
    /// and the math calls [`Self::is_speculatable_pure_call`] takes. No
    /// memory, no handle, no wave operation, no derivative. A shift by the
    /// width or more has no defined result but does not trap, and each
    /// reader reads it where it read it before.
    fn placeable(&self, effects: &[Effect], i: u32) -> bool {
        if self.class(effects, i) != Effect::Pure {
            return false;
        }
        match &self.insts[i as usize].op {
            Op::Bin(b, ..) => !matches!(b, Bin::UDiv | Bin::SDiv | Bin::URem),
            Op::Cast(c, _) => !matches!(c, Cast::FpToUi | Cast::FpToSi),
            Op::Cmp(..) | Op::Select(..) | Op::Extract(..) => true,
            Op::Call(f, args) => {
                let full = self.funcs[*f as usize].name.as_str();
                full.strip_prefix("dx.op.")
                    .is_some_and(|name| self.is_speculatable_pure_call(name, args))
            }
            _ => false,
        }
    }

    /// Whether a `dx.op.*` call is arithmetic on its arguments alone, safe to
    /// run where the program did not: no resource, input, memory or other
    /// lane, and no trap on any bits.
    fn is_speculatable_pure_call(&self, name: &str, args: &[V]) -> bool {
        let opcode = match args.first() {
            Some(&V::Const(c)) => match self.consts.get(c as usize) {
                Some((_, Const::Int(op))) => Some(*op),
                _ => None,
            },
            _ => None,
        };
        match name.split('.').next().unwrap_or(name) {
            // (the derivatives, 83 to 86, read the lanes beside)
            "unary" => matches!(opcode, Some(6..=30)),
            // FMax, FMin, IMax, IMin, UMax, UMin
            "binary" => matches!(opcode, Some(35..=40)),
            "unaryBits" | "tertiary" | "quaternary" | "isSpecialFloat" | "legacyF16ToF32"
            | "legacyF32ToF16" | "bitcastI16toF16" | "bitcastF16toI16" | "makeDouble"
            | "splitDouble" | "dot2AddHalf" | "dot2" | "dot3" | "dot4" => true,
            _ => false,
        }
    }

    /// Whether the call of `f` reads each operand in the lane that runs it
    /// and in no other, so that an operand may be made in the call's own
    /// block: the math calls of [`Self::is_speculatable_pure_call`], the
    /// reads and writes of memory and of textures at a place or an
    /// explicit level, handles, ray queries, and the wave operations over
    /// the lanes that run the call. Any other call is taken to read other
    /// lanes: a read of a named lane or of the quad, a sample or a level
    /// of detail that takes derivatives, a derivative, and every call not
    /// named here.
    fn reads_own_lane(&self, f: u32, args: &[V]) -> bool {
        let Some(name) = self.funcs[f as usize].name.strip_prefix("dx.op.") else {
            return false;
        };
        if self.is_speculatable_pure_call(name, args) {
            return true;
        }
        let base = name.split('.').next().unwrap_or(name);
        matches!(
            base,
            "bufferLoad"
                | "bufferStore"
                | "rawBufferLoad"
                | "rawBufferStore"
                | "textureLoad"
                | "textureStore"
                | "textureGather"
                | "textureGatherCmp"
                | "sampleLevel"
                | "sampleGrad"
                | "sampleCmpLevelZero"
                | "sampleCmpLevel"
                | "getDimensions"
                | "cbufferLoadLegacy"
                | "createHandle"
                | "createHandleFromHeap"
                | "createHandleFromBinding"
                | "annotateHandle"
                | "atomicBinOp"
                | "atomicCompareExchange"
                | "waveReadLaneFirst"
                | "waveActiveOp"
                | "waveActiveBit"
                | "waveActiveAllEqual"
                | "waveActiveBallot"
                | "waveAllTrue"
                | "waveAnyTrue"
                | "waveAllOp"
                | "wavePrefixOp"
                | "allocateRayQuery"
                | "barrier"
        ) || base.starts_with("rayQuery_")
    }

    /// How many instructions have an effect or are read by one that has,
    /// transitively: what dead-code elimination keeps. The module is left as
    /// it was.
    fn live_count(&mut self) -> usize {
        let saved = (self.insts.clone(), self.blocks.clone());
        let effects = self.effects();
        self.drop_dead_insts(&effects);
        let count = self.blocks.iter().map(|b| b.body.len()).sum();
        (self.insts, self.blocks) = saved;
        count
    }

    /// [`Self::place_values`] and the merge that follows it, kept only where
    /// they make at least `least_share` percent ([`MIN_SHARE`]) of the program's instructions
    /// one with another, and at least `least_merged` of them ([`MIN_MERGED`]).
    /// A program below either is put back as it was (instructions, blocks and
    /// constants are all that changes up to there). Returns whether the module changed.
    pub(super) fn place_shared_values(
        &mut self,
        passes: u32,
        cfg: OptConfig,
        least_merged: usize,
        least_share: usize,
    ) -> bool {
        if passes & REUSE == 0 || self.blocks.len() < 2 {
            return false;
        }
        // Retain the shared masks measured on the RX 6600 for ActivateRays.
        // Other RDNA 2 programs keep masks local during motion and reuse.
        let hash = crate::emit::by_hash::current_hash();
        let local_masks = crate::emit::host_is_rdna2() && hash != ACTIVATE_RAYS;
        let cfg = OptConfig {
            cse: if local_masks { CseScope::LocalLaneMasks } else { CseScope::AllCrossBlock },
            ..cfg
        };
        // Even if every instruction were live, a smaller program cannot
        // reach the threshold. Avoid cloning it for the exact count.
        if self.blocks.iter().map(|b| b.body.len()).sum::<usize>() < least_merged {
            return false;
        }
        let before = self.live_count();
        if before < least_merged {
            return false;
        }
        let saved = (self.insts.clone(), self.blocks.clone());
        let constants = self.consts.len();
        // For ActivateRays, measured Radeon gains outweigh the SSA pressure estimate.
        let peak = (hash != ACTIVATE_RAYS).then(|| self.peak_live_scalars());
        if !self.place_values(passes, cfg) {
            return false;
        }
        self.merge(passes & (REUSE | FIXED), cfg);
        let merged = before.saturating_sub(self.live_count());
        if merged >= least_merged && merged * 100 >= before * least_share {
            // Compare exactly the placement and reuse pass. Only report it
            // if it also survives the pressure check after final folding.
            let audit = crate::emit::PLACEMENT_AUDIT.with_borrow(|sink| {
                sink.as_ref().map(|_| self.check_placement(&saved.0, &saved.1, passes))
            });
            self.merge(passes, cfg);
            let pressure = peak.map(|before| (before, self.peak_live_scalars()));
            if let Some((before, after)) = pressure.filter(|(before, after)| after > before) {
                crate::emit::PLACEMENT_SKIP.set(Some((
                    hash,
                    crate::emit::PlacementSkip::Pressure { before, after },
                )));
            } else {
                if let Some(result) = audit {
                    crate::emit::PLACEMENT_AUDIT.with_borrow_mut(|sink| sink.as_mut().unwrap().push(result));
                }
                return true;
            }
        }
        (self.insts, self.blocks) = saved;
        for made in self.consts.drain(constants..) {
            self.const_ids.remove(&made);
        }
        false
    }

    /// Places every [`Self::placeable`] instruction once, between its
    /// operands and its readers. First up, to the block that makes the
    /// last of its operands (never into a loop it was not in): the same
    /// arithmetic made again in sibling branches then stands in one block,
    /// and the merge makes it one value. Then down, to the lowest block
    /// that dominates every reader, or the one above that in the fewest
    /// loops (never into a loop the upper place was not in): a value one
    /// branch reads is made in that branch and crosses no other block.
    /// What a call reads does not go down unless the call is known to
    /// read its operands in its own lane alone ([`Self::reads_own_lane`]):
    /// a read of another lane (`waveReadLaneAt`, the quad reads) and a
    /// call that takes a derivative of its operand (`sample`,
    /// `sampleCmp`, `calculateLOD`, the derivatives) read it in lanes
    /// that may not run the reader's block, and those have the value only
    /// where every lane made it.
    ///
    /// Exact: only moves, of instructions whose value does not depend on
    /// where they run and that cannot trap; each stays below its operands
    /// and above its readers, so every reader gets the value it got.
    /// After C. Click, "Global code motion / global value numbering"
    /// (PLDI 1995). Returns whether anything moved.
    fn place_values(&mut self, passes: u32, cfg: OptConfig) -> bool {
        let effects = self.effects();
        let n = self.blocks.len();
        let tree = self.dominator_tree();
        // Per block: the natural loops it is in, one bit each.
        let mut loops = vec![0u64; n];
        let mut count = 0u32;
        for &h in &tree.order {
            let mut stack: Vec<usize> = tree.preds[h]
                .iter()
                .copied()
                .filter(|&p| Self::dominates(&tree.idom, h, p))
                .collect();
            if stack.is_empty() {
                continue;
            }
            if count == u64::BITS {
                crate::emit::PLACEMENT_SKIP.set(Some((
                    crate::emit::by_hash::current_hash(),
                    crate::emit::PlacementSkip::LoopLimit,
                )));
                return false;
            }
            let bit = 1u64 << count;
            count += 1;
            loops[h] |= bit;
            while let Some(b) = stack.pop() {
                if loops[b] & bit == 0 {
                    loops[b] |= bit;
                    stack.extend(&tree.preds[b]);
                }
            }
        }
        // Of the instructions that stand in a block: one dropped before may
        // name a function that is gone.
        let mut placeable = vec![false; self.insts.len()];
        for &b in &tree.order {
            for &i in &self.blocks[b].body {
                placeable[i as usize] = self.placeable(&effects, i)
                    && !(cfg.cse == CseScope::LocalLaneMasks && self.is_lane_mask(i));
            }
        }
        let block_of = |m: &Self| {
            let mut def_block = vec![usize::MAX; m.insts.len()];
            for &b in &tree.order {
                for &i in m.blocks[b].phis.iter().chain(&m.blocks[b].body) {
                    def_block[i as usize] = b;
                }
            }
            def_block
        };
        // Up: to the block of the operand made last.
        let mut def_block = block_of(self);
        let mut changed = false;
        for &b in &tree.order[1..] {
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut keep = Vec::with_capacity(body.len());
            for i in body {
                let mut target = None::<usize>;
                let mut ok = placeable[i as usize];
                if ok {
                    for_each_operand(&self.insts[i as usize].op, |v| {
                        if let V::Inst(d) = v {
                            let db = def_block[d as usize];
                            if db == usize::MAX {
                                ok = false;
                            } else if target.is_none_or(|t| tree.depth[db] > tree.depth[t]) {
                                target = Some(db);
                            }
                        }
                    });
                }
                match target {
                    Some(to) if ok && to != b && loops[to] & !loops[b] == 0 => {
                        def_block[i as usize] = to;
                        // After everything there: its operands, and what
                        // moved up before it.
                        self.blocks[to].body.push(i);
                        changed = true;
                    }
                    _ => keep.push(i),
                }
            }
            self.blocks[b].body = keep;
        }
        // Equal instructions that now stand in one block, or one above the
        // other, are one.
        if changed {
            self.merge(passes & (REUSE | FIXED), cfg);
        }
        // Down: per instruction, the instructions that read it, and the
        // blocks that read it at their end (a branch, or a join of a block
        // below).
        let mut def_block = block_of(self);
        let mut readers: Vec<Vec<u32>> = vec![Vec::new(); self.insts.len()];
        let mut ends: Vec<Vec<usize>> = vec![Vec::new(); self.insts.len()];
        let mut stays = vec![false; self.insts.len()];
        for &b in &tree.order {
            for &p in &self.blocks[b].phis {
                if let Op::Phi(incoming) = &self.insts[p as usize].op {
                    for &(v, from) in incoming {
                        if let V::Inst(d) = v {
                            ends[d as usize].push(from);
                        }
                    }
                }
            }
            for &i in &self.blocks[b].body {
                let across = matches!(&self.insts[i as usize].op, Op::Call(f, args)
                    if !self.reads_own_lane(*f, args));
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(d) = v {
                        readers[d as usize].push(i);
                        if across {
                            stays[d as usize] = true;
                        }
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(c), ..)) = self.blocks[b].term {
                ends[c as usize].push(b);
            }
        }
        // Blocks from the bottom, instructions from the end: a reader has
        // its new place before what it reads looks for its own.
        for &b in tree.order.iter().rev() {
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut keep = Vec::with_capacity(body.len());
            for &i in body.iter().rev() {
                let mut low = None::<usize>;
                // (an instruction the merge made is not looked at)
                let mut ok = placeable.get(i as usize) == Some(&true) && !stays[i as usize];
                if ok {
                    let read_in = readers[i as usize].iter().map(|&r| def_block[r as usize]);
                    for u in ends[i as usize].iter().copied().chain(read_in) {
                        if u == usize::MAX || tree.idom[u] == usize::MAX {
                            ok = false;
                            break;
                        }
                        low = Some(low.map_or(u, |l| tree.common(l, u)));
                    }
                }
                let Some(low) = low.filter(|_| ok) else {
                    keep.push(i);
                    continue;
                };
                // From there up to the old place: the lowest block in the
                // fewest loops.
                let (mut best, mut at) = (low, low);
                while at != b {
                    let up = tree.idom[at];
                    if up == at {
                        // The old place is not above the readers: it stays.
                        best = b;
                        break;
                    }
                    at = up;
                    if loops[at].count_ones() < loops[best].count_ones() {
                        best = at;
                    }
                }
                if best == b || loops[best] & !loops[b] != 0 {
                    keep.push(i);
                } else {
                    def_block[i as usize] = best;
                    // That block is done: the value goes first there,
                    // before its readers and before the readers that came
                    // down ahead of it.
                    self.blocks[best].body.insert(0, i);
                    changed = true;
                }
            }
            keep.reverse();
            self.blocks[b].body = keep;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::pr3145_tests::{Kit, kit};
    use super::super::{Attr, CseScope, MODULE, OptConfig, pred};
    use super::*;

    fn config(m: &Module) -> OptConfig {
        let profile = crate::emit::by_hash::current_opt_profile();
        OptConfig {
            cse: CseScope::AllCrossBlock,
            ..m.opt_config_for(MODULE, profile)
        }
    }

    /// The block whose body holds `v` (`usize::MAX`: none).
    fn values_block_of(m: &Module, v: V) -> usize {
        let V::Inst(id) = v else { return usize::MAX };
        (0..m.blocks.len())
            .find(|&b| m.blocks[b].body.contains(&id))
            .unwrap_or(usize::MAX)
    }

    /// `m` after [`Module::place_values`] and the merge that follows
    /// it, whatever share of it they make one.
    fn values_placed(mut m: Module) -> Module {
        let cfg = config(&m);
        m.place_values(REUSE, cfg);
        m.merge(REUSE, cfg);
        let effects = m.effects();
        m.drop_dead_insts(&effects);
        m
    }

    /// Runs `m` from its entry with every load reading `input`, and gives
    /// what the stores wrote, in order. Integer code only; a value read
    /// before it is made and a division by zero panic.
    fn values_run(m: &Module, input: u32) -> Vec<u32> {
        let mut val: HashMap<u32, u32> = HashMap::new();
        let mut stored = Vec::new();
        let (mut at, mut from) = (0usize, usize::MAX);
        for _ in 0..10_000 {
            let get = |val: &HashMap<u32, u32>, v: V| match v {
                V::Inst(i) => *val
                    .get(&i)
                    .unwrap_or_else(|| panic!("%{i} read before it was made")),
                _ => m.int_value(v).expect("an integer constant") as u32,
            };
            let joined: Vec<(u32, u32)> = m.blocks[at]
                .phis
                .iter()
                .map(|&p| {
                    let Op::Phi(incoming) = &m.insts[p as usize].op else {
                        panic!("a join")
                    };
                    let way = incoming
                        .iter()
                        .find(|x| x.1 == from)
                        .expect("a value for the way in");
                    (p, get(&val, way.0))
                })
                .collect();
            val.extend(joined);
            for &i in &m.blocks[at].body {
                let r = match &m.insts[i as usize].op {
                    Op::Load(_) => input,
                    Op::Store(_, v) => {
                        stored.push(get(&val, *v));
                        continue;
                    }
                    Op::Bin(op, a, b) => {
                        let (a, b) = (get(&val, *a), get(&val, *b));
                        match op {
                            Bin::Add => a.wrapping_add(b),
                            Bin::Mul => a.wrapping_mul(b),
                            Bin::And => a & b,
                            Bin::Or => a | b,
                            Bin::Xor => a ^ b,
                            Bin::UDiv => a.checked_div(b).expect("a division by zero ran"),
                            other => panic!("not evaluated: {other:?}"),
                        }
                    }
                    Op::Cmp(p, a, b) => {
                        let (a, b) = (get(&val, *a), get(&val, *b));
                        u32::from(match *p {
                            pred::NE => a != b,
                            pred::EQ => a == b,
                            pred::IUGT => a > b,
                            pred::IULT => a < b,
                            other => panic!("predicate {other}"),
                        })
                    }
                    other => panic!("not evaluated: {other:?}"),
                };
                val.insert(i, r);
            }
            from = at;
            at = match m.blocks[at].term {
                Some(Term::Br(t)) => t,
                Some(Term::CondBr(c, t, f)) => {
                    if get(&val, c) != 0 {
                        t
                    } else {
                        f
                    }
                }
                _ => return stored,
            };
        }
        panic!("the module did not end");
    }

    struct ValuesTree {
        m: Module,
        /// `x + 1` in the two siblings.
        plus: [V; 2],
        /// The product of the loop's count one sibling alone reads.
        product: V,
        /// The division one sibling guards.
        quotient: V,
        /// What the latch makes of values from before the loop.
        before_loop: V,
        /// What the latch makes of the loop's count.
        in_loop: V,
        blocks: [usize; 7],
    }

    /// A search tree in a loop, as the console code has it. The entry reads
    /// `x`; the header counts `i` to 3; `test` makes a product of `i` that
    /// only `left` reads and branches on `x`'s low bit; `left` and `right`
    /// each make `x + 1` again (and `wide` more times a sum `x + 2`,
    /// `x + 3`, ... and its square, which they store), and `right`
    /// divides by `x` (it runs only where `x`
    /// is odd, so not zero); the latch stores what they joined plus a sum
    /// of `x` made in the loop; the exit stores `i`.
    fn values_tree(wide: u32) -> ValuesTree {
        let mut k = kit();
        let i32t = k.m.int(32);
        let ptr = k.m.global("varying", i32t, 3);
        let entry = k.b;
        let [header, test, left, right, latch, exit] = [(); 6].map(|()| k.m.new_block());
        let (zero, one, three, seven) = (k.m.i32(0), k.m.i32(1), k.m.i32(3), k.m.i32(7));
        let x = k.m.load(entry, ptr);
        k.m.terminate(entry, Term::Br(header));
        let i = k.m.phi(header, i32t);
        let more = k.m.cmp(header, pred::IULT, i, three);
        k.m.terminate(header, Term::CondBr(more, test, exit));
        let product = k.m.bin(test, Bin::Mul, i, seven);
        let low = k.m.bin(test, Bin::And, x, one);
        let odd = k.m.cmp(test, pred::NE, low, zero);
        k.m.terminate(test, Term::CondBr(odd, right, left));
        let side = |k: &mut Kit, b: usize| {
            let plus = k.m.bin(b, Bin::Add, x, one);
            for n in 0..wide {
                let step = k.m.i32(2 + n);
                let more = k.m.bin(b, Bin::Add, x, step);
                let twice = k.m.bin(b, Bin::Mul, more, more);
                k.m.store(b, ptr, twice);
            }
            plus
        };
        let plus_l = side(&mut k, left);
        let sum_l = k.m.bin(left, Bin::Add, plus_l, product);
        k.m.terminate(left, Term::Br(latch));
        let plus_r = side(&mut k, right);
        let quotient = k.m.bin(right, Bin::UDiv, seven, x);
        let sum_r = k.m.bin(right, Bin::Add, plus_r, quotient);
        k.m.terminate(right, Term::Br(latch));
        let joined = k.m.phi(latch, i32t);
        k.m.set_phi(joined, vec![(sum_l, left), (sum_r, right)]);
        let before_loop = k.m.bin(latch, Bin::Xor, x, three);
        let in_loop = k.m.bin(latch, Bin::Add, before_loop, i);
        let out = k.m.bin(latch, Bin::Add, joined, in_loop);
        k.m.store(latch, ptr, out);
        let next = k.m.bin(latch, Bin::Add, i, one);
        k.m.terminate(latch, Term::Br(header));
        k.m.set_phi(i, vec![(zero, entry), (next, latch)]);
        k.m.store(exit, ptr, i);
        k.m.terminate(exit, Term::Ret);
        ValuesTree {
            m: k.m,
            plus: [plus_l, plus_r],
            product,
            quotient,
            before_loop,
            in_loop,
            blocks: [entry, header, test, left, right, latch, exit],
        }
    }

    /// The `x + 1` both siblings make becomes one instruction above the
    /// loop its operand is outside of; the product one sibling reads goes
    /// down into it; a division stays behind its branch; what reads only
    /// values from before the loop is made before the loop and does not go
    /// back into it; what reads the loop's count stays in the loop.
    #[test]
    fn values_are_placed_once_between_their_operands_and_their_readers() {
        let t = values_tree(0);
        let [entry, _header, _test, left, right, latch, _exit] = t.blocks;
        let m = values_placed(t.m);
        let made: Vec<usize> = t
            .plus
            .iter()
            .map(|&v| values_block_of(&m, v))
            .filter(|&b| b != usize::MAX)
            .collect();
        assert_eq!(made, [entry], "one x + 1, above the loop");
        assert_eq!(
            values_block_of(&m, t.product),
            left,
            "read by one sibling: made there"
        );
        assert_eq!(
            values_block_of(&m, t.quotient),
            right,
            "a division stays behind its branch"
        );
        assert_eq!(
            values_block_of(&m, t.before_loop),
            entry,
            "not back into the loop"
        );
        assert_eq!(
            values_block_of(&m, t.in_loop),
            latch,
            "reads the loop's count"
        );
        m.write();
    }

    /// Placement is exact: for every input the stores write what they
    /// wrote without it. The division by `x` never runs where `x` is even
    /// (zero included), and no value is read before it is made.
    #[test]
    fn value_placement_stores_what_the_module_stored() {
        for wide in [0, 6] {
            let plain = values_tree(wide).m;
            let placed = values_placed(values_tree(wide).m);
            for input in (0..64).chain([u32::MAX, u32::MAX - 1, 0x8000_0000, 12345]) {
                let want = values_run(&plain, input);
                assert_eq!(
                    want.len(),
                    4 + 3 * wide as usize,
                    "three rounds and the exit"
                );
                assert_eq!(
                    values_run(&placed, input),
                    want,
                    "input {input}, wide {wide}"
                );
            }
        }
    }

    #[test]
    fn only_a_sixty_fifth_loop_reports_the_skipped_program() {
        let _hash = crate::emit::by_hash::enter_hash(123);
        for count in [64, 65] {
            let mut k = kit();
            let mut at = k.b;
            let cond = k.m.bool(true);
            for _ in 0..count {
                let next = k.m.new_block();
                k.m.terminate(at, Term::CondBr(cond, at, next));
                at = next;
            }
            k.m.terminate(at, Term::Ret);
            let cfg = config(&k.m);
            assert!(!k.m.place_values(REUSE, cfg));
            let skip = (count > 64).then_some((123, crate::emit::PlacementSkip::LoopLimit));
            assert_eq!(crate::emit::take_placement_skip(), skip);
            assert_eq!(crate::emit::take_placement_skip(), None);
        }
    }

    // Split into pairs. The left arm reads a pre-branch value from the
    // opposite arm, the right arm reads its partner. Model availability
    // of the source in all lanes, even where DXIL leaves an inactive
    // lane read undefined. Each pair also reads the other's group stores.
    fn random_group(mut seed: u32) -> Module {
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let Kit { mut m, b, .. } = kit();
        let ty = m.int(32);
        let void = m.void();
        let array = m.array(4, ty);
        let group = m.global("group", array, 3);
        let index_ty = m.func_ty(ty, vec![ty]);
        let read_ty = m.func_ty(ty, vec![ty, ty, ty]);
        let fence_ty = m.func_ty(void, vec![ty, ty]);
        for fty in [index_ty, read_ty, fence_ty] {
            m.ptr(fty);
        }
        let index = m.function("dx.op.waveGetLaneIndex", index_ty, Some(Attr::ReadNone), false);
        let read = m.function("dx.op.waveReadLaneAt.i32", read_ty, Some(Attr::NoUnwind), false);
        let fence = m.function("dx.op.barrier", fence_ty, Some(Attr::NoDuplicate), false);
        let (zero, one, end) = (m.i32(0), m.i32(1), m.i32(4));
        let (op, at, sync, mode) = (m.i32(111), m.i32(117), m.i32(80), m.i32(9));
        let lane = m.call(b, index, vec![op]);
        let bit = 1 << (next() % 2);
        let (split, pair) = (m.i32(bit), m.i32(3 ^ bit));
        let peer = m.bin(b, Bin::Xor, lane, pair);
        let other = m.bin(b, Bin::Xor, lane, split);
        let own_ptr = m.element(b, group, lane);
        let other_ptr = m.element(b, group, other);
        let initial = m.i32(next());
        let initial = m.bin(b, Bin::Add, lane, initial);
        let [header, left, right, latch, exit] = [(); 5].map(|()| m.new_block());
        m.terminate(b, Term::Br(header));
        let round = m.phi(header, ty);
        let x = m.phi(header, ty);
        let rotated = m.bin(header, Bin::Xor, lane, round);
        let masked = m.bin(header, Bin::And, rotated, split);
        let cond = m.cmp(header, pred::EQ, masked, zero);
        let salt = m.i32(next() | 1);
        let source = m.bin(header, Bin::Mul, x, salt);
        m.terminate(header, Term::CondBr(cond, left, right));
        for branch in [left, right] {
            let shared = m.bin(branch, Bin::Add, x, salt);
            let mut value = if branch == left {
                m.call(branch, read, vec![at, source, other])
            } else {
                m.call(branch, read, vec![at, x, peer])
            };
            for _ in 0..(2 + next() % 8) {
                let op = [Bin::Add, Bin::Xor, Bin::Mul, Bin::Or][(next() % 4) as usize];
                let rhs = if next() & 1 == 0 { shared } else { m.i32(next()) };
                value = m.bin(branch, op, value, rhs);
            }
            value = m.bin(branch, Bin::Xor, value, shared);
            m.store(branch, own_ptr, value);
            m.terminate(branch, Term::Br(latch));
        }
        m.call(latch, fence, vec![sync, mode]);
        let received = m.load(latch, other_ptr);
        m.call(latch, fence, vec![sync, mode]);
        let inc = m.bin(latch, Bin::Add, round, one);
        let again = m.cmp(latch, pred::IULT, inc, end);
        m.terminate(latch, Term::CondBr(again, header, exit));
        m.set_phi(round, vec![(zero, b), (inc, latch)]);
        m.set_phi(x, vec![(initial, b), (received, latch)]);
        m.store(exit, own_ptr, received);
        m.terminate(exit, Term::Ret);
        m
    }

    fn run_group(m: &Module) -> Vec<[u32; 4]> {
        let mut values = vec![[None; 4]; m.insts.len()];
        let mut group = [0; 4];
        let mut trace = Vec::new();
        let mut pc = [0; 4];
        let mut from = [usize::MAX; 4];
        // Blocks are numbered in execution order, except the common
        // backedge. Both arms therefore reach the latch before it runs.
        for _ in 0..64 {
            let b = *pc.iter().min().unwrap();
            if b == usize::MAX {
                trace.push(group);
                return trace;
            }
            let active = pc.map(|at| at == b);
            let get = |vs: &[[Option<u32>; 4]], lane: usize, v: V| match v {
                V::Inst(i) => vs[i as usize][lane].expect("undefined lane value"),
                _ => m.int_value(v).unwrap() as u32,
            };
            let block = &m.blocks[b];
            let mut joined = Vec::new();
            for &id in &block.phis {
                let Op::Phi(edges) = &m.insts[id as usize].op else { unreachable!() };
                for lane in 0..4 {
                    if active[lane] {
                        let edge = edges.iter().find(|e| e.1 == from[lane]).unwrap();
                        joined.push((id, lane, get(&values, lane, edge.0)));
                    }
                }
            }
            for (id, lane, n) in joined {
                values[id as usize][lane] = Some(n);
            }
            for &id in &block.body {
                let mut result = [None; 4];
                for lane in 0..4 {
                    if !active[lane] {
                        continue;
                    }
                    let read = |v| get(&values, lane, v);
                    let n = match &m.insts[id as usize].op {
                        Op::Gep(_, _, indices) => read(indices[1]),
                        Op::Load(p) => group[read(*p) as usize],
                        Op::Store(p, x) => {
                            group[read(*p) as usize] = read(*x);
                            continue;
                        }
                        Op::Bin(op, a, b) => {
                            let (a, b) = (read(*a), read(*b));
                            match op {
                                Bin::Add => a.wrapping_add(b),
                                Bin::Mul => a.wrapping_mul(b),
                                Bin::And => a & b,
                                Bin::Or => a | b,
                                Bin::Xor => a ^ b,
                                _ => unreachable!(),
                            }
                        }
                        Op::Cmp(pred::EQ, a, b) => u32::from(read(*a) == read(*b)),
                        Op::Cmp(pred::IULT, a, b) => u32::from(read(*a) < read(*b)),
                        Op::Call(f, args) => match m.funcs[*f as usize].name.as_str() {
                            "dx.op.waveGetLaneIndex" => lane as u32,
                            "dx.op.waveReadLaneAt.i32" => {
                                let peer = read(args[2]) as usize;
                                assert_ne!(peer, lane);
                                assert_eq!(active.iter().filter(|&&on| on).count(), 2);
                                get(&values, peer, args[1])
                            }
                            "dx.op.barrier" => {
                                assert_eq!(active, [true; 4]);
                                if lane == 0 {
                                    trace.push(group);
                                }
                                continue;
                            }
                            _ => unreachable!(),
                        },
                        other => panic!("unexpected group instruction {other:?}"),
                    };
                    result[lane] = Some(n);
                }
                values[id as usize] = result;
            }
            for lane in 0..4 {
                if active[lane] {
                    from[lane] = b;
                    pc[lane] = match block.term.unwrap() {
                        Term::Br(t) => t,
                        Term::CondBr(c, t, f) => if get(&values, lane, c) != 0 { t } else { f },
                        Term::Ret => usize::MAX,
                    };
                }
            }
        }
        panic!("group did not finish")
    }

    // Model the bad sink that results from treating waveReadLaneAt as
    // reading only its own lane. The opposite pair never makes the product.
    fn sink_group_source(m: &mut Module) {
        let Some(Term::Br(header)) = m.blocks[0].term else { unreachable!() };
        let Some(Term::CondBr(_, left, _)) = m.blocks[header].term else { unreachable!() };
        let source = m.blocks[left].body.iter().find_map(|&id| {
            let Op::Call(_, args) = &m.insts[id as usize].op else { return None };
            let V::Inst(source) = args[1] else { return None };
            Some(source)
        }).unwrap();
        assert!(m.blocks[header].body.contains(&source));
        m.blocks[header].body.retain(|&id| id != source);
        m.blocks[left].body.insert(0, source);
    }

    #[test]
    #[should_panic(expected = "undefined lane value")]
    fn opposite_pair_must_have_computed_the_wave_source() {
        let mut m = random_group(1);
        sink_group_source(&mut m);
        run_group(&m);
    }

    #[test]
    fn placement_preserves_random_four_lane_exchanges_and_group_memory() {
        for seed in 1..=400 {
            let plain = random_group(seed);
            let placed = values_placed(random_group(seed));
            let expected = run_group(&plain);
            assert_eq!(expected.len(), 9);
            assert_ne!(plain.write(), placed.write(), "no placement for seed {seed}");
            assert_eq!(run_group(&placed), expected, "seed {seed}");
        }
    }

    #[test]
    fn symbolic_placement_checks_loop_edges_reads_and_lane_availability() {
        let mut m = random_group(7);
        let (insts, blocks) = (m.insts.clone(), m.blocks.clone());
        let cfg = config(&m);
        assert!(m.place_values(REUSE | FIXED, cfg));
        m.merge(REUSE | FIXED, cfg);
        m.check_placement(&insts, &blocks, REUSE | FIXED).unwrap();

        let mut moved = random_group(7);
        sink_group_source(&mut moved);
        let err = moved.check_placement(&insts, &blocks, REUSE | FIXED).unwrap_err();
        assert!(err.contains("waveReadLaneAt"), "{err}");

        let mut bad = random_group(7);
        let zero = bad.i32(0);
        let phi = bad.blocks[1].phis[1];
        let Op::Phi(edges) = &mut bad.insts[phi as usize].op else { unreachable!() };
        edges[1].0 = zero;
        assert!(bad.check_placement(&insts, &blocks, REUSE | FIXED).is_err());

        let mut bad = random_group(7);
        let load = bad.insts.iter_mut().find(|i| matches!(i.op, Op::Load(_))).unwrap();
        load.op = Op::Load(zero);
        assert!(bad.check_placement(&insts, &blocks, REUSE | FIXED).is_err());

        let mut bad = random_group(7);
        let store = bad.insts.iter_mut().find(|i| matches!(i.op, Op::Store(..))).unwrap();
        let Op::Store(_, value) = &mut store.op else { unreachable!() };
        *value = zero;
        assert!(bad.check_placement(&insts, &blocks, REUSE | FIXED).is_err());

        let mut bad = random_group(7);
        bad.blocks[4].body.swap(0, 1); // read before the barrier
        assert!(bad.check_placement(&insts, &blocks, REUSE | FIXED).is_err());

        let mut bad = random_group(7);
        let Some(Term::CondBr(c, _, _)) = &mut bad.blocks[1].term else { unreachable!() };
        *c = zero;
        assert!(bad.check_placement(&insts, &blocks, REUSE | FIXED).is_err());
    }

    #[test]
    fn audit_accepts_reused_table_and_constant_reads_but_rejects_changed_addresses() {
        use crate::emit::shader::{SLOT_TABLES, Shader};

        for host_table in [true, false] {
            let mut s = Shader::new(false);
            let entry = s.entry;
            let end = s.m.new_block();
            let zero = s.m.i32(0);
            let four = s.m.i32(4);
            let (name, ret, code, args) = if host_table {
                let h = s.root_srv_handle(SLOT_TABLES);
                let args = vec![h, zero, s.m.undef(s.t.i32), s.m.i8(1), four];
                ("rawBufferLoad.f32", s.t.res_ret, 139, args)
            } else {
                let h = s.user_data_handle();
                ("cbufferLoadLegacy.i32", s.t.cbuf_ret, 59, vec![h, zero])
            };
            let first = s.op(entry, name, Attr::ReadOnly, ret, code, &args);
            s.m.terminate(entry, Term::Br(end));
            let second = s.op(end, name, Attr::ReadOnly, ret, code, &args);
            let ptr = s.m.global("result", ret, 3);
            s.m.store(end, ptr, second);
            s.m.terminate(end, Term::Ret);
            let (mut insts, blocks) = (s.m.insts.clone(), s.m.blocks.clone());
            let cfg = config(&s.m);
            s.m.merge(REUSE, cfg);
            assert_eq!(values_block_of(&s.m, first), entry);
            assert_eq!(values_block_of(&s.m, second), usize::MAX);
            s.m.check_placement(&insts, &blocks, REUSE).unwrap();

            let V::Inst(id) = second else { unreachable!() };
            let Op::Call(_, args) = &mut insts[id as usize].op else { unreachable!() };
            args[2] = four;
            assert!(s.m.check_placement(&insts, &blocks, REUSE).is_err());

            // Even matching duplicates cannot hide a changed surviving read.
            let V::Inst(id) = first else { unreachable!() };
            let Op::Call(_, args) = &mut insts[id as usize].op else { unreachable!() };
            args[2] = four;
            assert!(s.m.check_placement(&insts, &blocks, REUSE).is_err());
        }
    }

    #[test]
    fn audit_requires_fixed_and_a_read_only_buffer_for_buffer_reuse() {
        for written in [false, true] {
            let Kit { mut m, b, reads, writes, .. } = kit();
            let end = m.new_block();
            let ty = m.int(32);
            let ptr = m.global("result", ty, 3);
            let zero = m.i32(0);
            let first = m.call(b, reads, vec![zero, zero]);
            m.terminate(b, Term::Br(end));
            if written {
                m.call(end, writes, vec![zero, first]);
            }
            let second = m.call(end, reads, vec![zero, zero]);
            m.store(end, ptr, second);
            m.terminate(end, Term::Ret);
            let (insts, blocks) = (m.insts.clone(), m.blocks.clone());
            // Force the same substitution even when the write forbids it.
            let V::Inst(id) = second else { unreachable!() };
            m.blocks[end].body.retain(|&i| i != id);
            let mut replacements = vec![None; insts.len()];
            replacements[id as usize] = Some(first);
            m.rewrite_values(&replacements);
            assert_eq!(m.check_placement(&insts, &blocks, REUSE | FIXED).is_ok(), !written);
            assert!(m.check_placement(&insts, &blocks, REUSE).is_err());
        }
    }

    #[test]
    fn audit_allows_sinking_only_inputs_consumed_by_active_lanes() {
        for (name, opcode, allowed) in [
            ("dx.op.waveReadLaneFirst.i32", 118, true),
            ("dx.op.waveActiveOp.i32", 119, true),
            ("dx.op.waveReadLaneAt.i32", 117, false),
            ("dx.op.quadReadLaneAt.i32", 122, false),
            ("dx.op.unary.f32", 83, false),
        ] {
            let Kit { mut m, b, .. } = kit();
            let ty = m.int(32);
            let ptr = m.global("varying", ty, 3);
            let (zero, one, code) = (m.i32(0), m.i32(1), m.i32(opcode));
            let x = m.load(b, ptr);
            let input = m.bin(b, Bin::Add, x, one);
            let cond = m.cmp(b, pred::NE, x, zero);
            let (arm, end) = (m.new_block(), m.new_block());
            m.terminate(b, Term::CondBr(cond, arm, end));
            let mut args = vec![code, input];
            match opcode {
                117 | 122 => args.push(zero),
                119 => args.extend([zero, zero]),
                _ => {}
            }
            let fty = m.func_ty(ty, vec![ty; args.len()]);
            let f = m.function(name, fty, Some(Attr::NoUnwind), false);
            let value = m.call(arm, f, args);
            m.store(arm, ptr, value);
            m.terminate(arm, Term::Br(end));
            m.terminate(end, Term::Ret);
            let (insts, blocks) = (m.insts.clone(), m.blocks.clone());
            let V::Inst(id) = input else { unreachable!() };
            m.blocks[b].body.retain(|&i| i != id);
            m.blocks[arm].body.insert(0, id);
            assert_eq!(m.check_placement(&insts, &blocks, REUSE).is_ok(), allowed, "{name}");

            // Even for an active-lane reduction the input expression must match.
            m.insts[id as usize].op = Op::Bin(Bin::Add, x, zero);
            assert!(m.check_placement(&insts, &blocks, REUSE).is_err(), "{name}");
        }
    }

    #[test]
    fn offline_audit_reports_only_retained_placements() {
        let mut m = shared_sum();
        let cfg = config(&m);
        let (_, checks) = crate::emit::audit_placement(|| {
            assert!(!m.place_shared_values(MODULE, cfg, 2, 0));
            assert!(m.place_shared_values(MODULE, cfg, 1, 0));
        });
        assert_eq!(checks, [Ok(())]);
    }

    #[test]
    fn local_mask_placement_prevents_both_motion_and_reuse_across_blocks() {
        for scope in [CseScope::LocalLaneMasks, CseScope::AllCrossBlock] {
            let Kit { mut m, b, .. } = kit();
            let ty = m.int(32);
            let ptr = m.global("input", ty, 3);
            let x = m.load(b, ptr);
            let (zero, one) = (m.i32(0), m.i32(1));
            let p = m.cmp(b, pred::EQ, x, zero);
            let q = m.cmp(b, pred::IUGT, x, one);
            let branch = m.bin(b, Bin::Or, p, q);
            let arms = [m.new_block(), m.new_block()];
            m.terminate(b, Term::CondBr(branch, arms[0], arms[1]));
            let masks = arms.map(|arm| {
                let duplicate = m.bin(arm, Bin::Or, p, q);
                let sibling = m.bin(arm, Bin::And, p, q);
                let sum = m.bin(arm, Bin::Add, x, one);
                let a = m.select(arm, duplicate, sum, x);
                let z = m.select(arm, sibling, a, zero);
                m.store(arm, ptr, z);
                m.terminate(arm, Term::Ret);
                [duplicate, sibling]
            });
            let cfg = OptConfig { cse: scope, ..config(&m) };
            assert!(m.place_values(REUSE, cfg));
            m.merge(REUSE, cfg);
            let effects = m.effects();
            m.drop_dead_insts(&effects);
            for (arm, pair) in arms.into_iter().zip(masks) {
                for mask in pair {
                    assert_eq!(values_block_of(&m, mask) == arm, scope == CseScope::LocalLaneMasks);
                }
            }
        }
    }

    fn shared_sum() -> Module {
        let mut k = kit();
        let ty = k.m.int(32);
        let ptr = k.m.global("varying", ty, 3);
        let x = k.m.load(k.b, ptr);
        let zero = k.m.i32(0);
        let one = k.m.i32(1);
        let cond = k.m.cmp(k.b, pred::NE, x, zero);
        let [left, right] = [(); 2].map(|()| k.m.new_block());
        k.m.terminate(k.b, Term::CondBr(cond, left, right));
        for b in [left, right] {
            let sum = k.m.bin(b, Bin::Add, x, one);
            k.m.store(b, ptr, sum);
            k.m.terminate(b, Term::Ret);
        }
        k.m
    }

    #[test]
    fn placement_accepts_equal_pressure_only_with_enough_sharing() {
        // One of six instructions saved, with x replaced by x + 1 at the branch.
        for (least, share, keep) in [(1, 16, true), (2, 0, false), (1, 17, false)] {
            let mut m = shared_sum();
            let cfg = config(&m);
            let peak = m.peak_live_scalars();
            assert_eq!(m.place_shared_values(MODULE, cfg, least, share), keep);
            assert_eq!(m.peak_live_scalars(), peak);
            for x in [0, 1, u32::MAX] {
                assert_eq!(values_run(&m, x), values_run(&shared_sum(), x));
            }
            assert_eq!(m.write() != shared_sum().write(), keep);
        }
    }

    #[test]
    fn lifting_many_sums_across_a_loop_rolls_back_even_with_enough_sharing() {
        let mut m = values_tree(40).m;
        let mut trial = values_placed(values_tree(40).m);
        let before = m.live_count();
        let merged = before - trial.live_count();
        assert!(merged >= 40 && merged * 100 >= before * MIN_SHARE);
        assert!(trial.peak_live_scalars() > m.peak_live_scalars());
        let cfg = config(&m);
        let _hash = crate::emit::by_hash::enter_hash(ACTIVATE_RAYS ^ 1);
        assert!(!m.place_shared_values(MODULE, cfg, 40, MIN_SHARE));
        assert_eq!(m.write(), values_tree(40).m.write());
        let (hash, crate::emit::PlacementSkip::Pressure { before, after }) =
            crate::emit::take_placement_skip().unwrap()
        else {
            panic!("missing pressure rollback");
        };
        assert_eq!(hash, ACTIVATE_RAYS ^ 1);
        assert!(after > before);

        let _measured = crate::emit::by_hash::enter_hash(ACTIVATE_RAYS);
        assert!(!m.place_shared_values(MODULE, cfg, MIN_MERGED, MIN_SHARE));
        assert!(m.place_shared_values(MODULE, cfg, 40, MIN_SHARE));
        assert_eq!(m.peak_live_scalars(), after);
        assert_eq!(crate::emit::take_placement_skip(), None);
    }

    /// A value does not go up into a loop it was not in. The exit of a
    /// loop makes `i * 7` of the loop's count; a read of another lane
    /// reads it, so it would not come down again. It stays in the exit,
    /// not in the header that makes `i`.
    #[test]
    fn value_placement_does_not_move_a_value_up_into_a_loop() {
        let mut k = kit();
        let i32t = k.m.int(32);
        let ptr = k.m.global("varying", i32t, 3);
        let at_ty = k.m.func_ty(i32t, vec![i32t, i32t, i32t]);
        k.m.ptr(at_ty);
        let read_at = k.m.function(
            "dx.op.waveReadLaneAt.i32",
            at_ty,
            Some(Attr::NoUnwind),
            false,
        );
        let entry = k.b;
        let [header, body, exit] = [(); 3].map(|()| k.m.new_block());
        let (zero, one, three, seven, code) =
            (k.m.i32(0), k.m.i32(1), k.m.i32(3), k.m.i32(7), k.m.i32(117));
        k.m.terminate(entry, Term::Br(header));
        let i = k.m.phi(header, i32t);
        let more = k.m.cmp(header, pred::IULT, i, three);
        k.m.terminate(header, Term::CondBr(more, body, exit));
        k.m.store(body, ptr, i);
        let next = k.m.bin(body, Bin::Add, i, one);
        k.m.terminate(body, Term::Br(header));
        k.m.set_phi(i, vec![(zero, entry), (next, body)]);
        let product = k.m.bin(exit, Bin::Mul, i, seven);
        let read = k.m.call(exit, read_at, vec![code, product, zero]);
        k.m.store(exit, ptr, read);
        k.m.terminate(exit, Term::Ret);
        let m = values_placed(k.m);
        assert_eq!(values_block_of(&m, product), exit);
        m.write();
    }

    /// Two loops, and a product of the first loop's count read in the body
    /// of the second. `nested` false: the first loop's header leaves
    /// straight into the second loop's header; the product stays in the
    /// first header and does not go down into the second loop, which it
    /// was not in. `nested` true: the second loop is inside the first,
    /// behind a block of the first alone; the product goes down to that
    /// block, the lowest above its reader in the fewest loops, and not
    /// into the inner loop.
    #[test]
    fn value_placement_does_not_move_a_value_down_into_a_loop() {
        for nested in [false, true] {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr = k.m.global("varying", i32t, 3);
            let entry = k.b;
            let [outer, between, inner, inner_body, outer_latch, exit] =
                [(); 6].map(|()| k.m.new_block());
            let (zero, one, three, seven) = (k.m.i32(0), k.m.i32(1), k.m.i32(3), k.m.i32(7));
            k.m.terminate(entry, Term::Br(outer));
            let i = k.m.phi(outer, i32t);
            let product = k.m.bin(outer, Bin::Mul, i, seven);
            let more = k.m.cmp(outer, pred::IULT, i, three);
            // The first loop's own block: its whole body, or the way to the
            // inner loop.
            k.m.store(between, ptr, i);
            let next = k.m.bin(outer_latch, Bin::Add, i, one);
            k.m.terminate(outer_latch, Term::Br(outer));
            k.m.set_phi(i, vec![(zero, entry), (next, outer_latch)]);
            let j = k.m.phi(inner, i32t);
            let again = k.m.cmp(inner, pred::IULT, j, three);
            let sum = k.m.bin(inner_body, Bin::Add, product, j);
            k.m.store(inner_body, ptr, sum);
            let next_j = k.m.bin(inner_body, Bin::Add, j, one);
            k.m.terminate(inner_body, Term::Br(inner));
            k.m.terminate(exit, Term::Ret);
            if nested {
                // outer -> between -> inner <-> inner_body; inner -> outer_latch -> outer.
                k.m.terminate(outer, Term::CondBr(more, between, exit));
                k.m.terminate(between, Term::Br(inner));
                k.m.set_phi(j, vec![(zero, between), (next_j, inner_body)]);
                k.m.terminate(inner, Term::CondBr(again, inner_body, outer_latch));
            } else {
                // outer <-> between -> outer_latch; outer -> inner <-> inner_body; inner -> exit.
                k.m.terminate(outer, Term::CondBr(more, between, inner));
                k.m.terminate(between, Term::Br(outer_latch));
                k.m.set_phi(j, vec![(zero, outer), (next_j, inner_body)]);
                k.m.terminate(inner, Term::CondBr(again, inner_body, exit));
            }
            let m = values_placed(k.m);
            let want = if nested { between } else { outer };
            assert_eq!(values_block_of(&m, product), want, "nested {nested}");
            m.write();
        }
    }

    /// What depends on where it runs or can trap stays in its block: a read
    /// of memory, a wave operation, a float to integer cast, a derivative,
    /// and arithmetic that reads one of them.
    #[test]
    fn value_placement_keeps_reads_wave_operations_and_unsafe_casts_in_place() {
        let mut k = kit();
        let (i32t, f32t) = (k.m.int(32), k.m.float());
        let ptr = k.m.global("varying", i32t, 3);
        let first_ty = k.m.func_ty(i32t, vec![i32t, i32t]);
        k.m.ptr(first_ty);
        let first = k.m.function(
            "dx.op.waveReadLaneFirst.i32",
            first_ty,
            Some(Attr::ReadOnly),
            false,
        );
        let unary_ty = k.m.func_ty(f32t, vec![i32t, f32t]);
        k.m.ptr(unary_ty);
        let unary =
            k.m.function("dx.op.unary.f32", unary_ty, Some(Attr::ReadNone), false);
        let entry = k.b;
        let [then, other, end] = [(); 3].map(|()| k.m.new_block());
        let (zero, one) = (k.m.i32(0), k.m.i32(1));
        let (code_first, code_abs, code_ddx) = (k.m.i32(118), k.m.i32(6), k.m.i32(83));
        let x = k.m.load(entry, ptr);
        let as_float = k.m.cast(entry, Cast::Bitcast, x, f32t);
        let c = k.m.cmp(entry, pred::NE, x, zero);
        k.m.terminate(entry, Term::CondBr(c, then, other));
        let read = k.m.call(then, k.reads, vec![x, one]);
        let lane = k.m.call(then, first, vec![code_first, x]);
        let to_int = k.m.cast(then, Cast::FpToUi, as_float, i32t);
        let slope = k.m.call(then, unary, vec![code_ddx, as_float]);
        let abs = k.m.call(then, unary, vec![code_abs, as_float]);
        let abs_bits = k.m.cast(then, Cast::Bitcast, abs, i32t);
        let slope_bits = k.m.cast(then, Cast::Bitcast, slope, i32t);
        let sum = k.m.bin(then, Bin::Add, read, lane);
        let sum = k.m.bin(then, Bin::Add, sum, to_int);
        let sum = k.m.bin(then, Bin::Add, sum, abs_bits);
        let sum = k.m.bin(then, Bin::Add, sum, slope_bits);
        k.m.store(then, ptr, sum);
        k.m.terminate(then, Term::Br(end));
        // The other side makes the same cast, derivative and absolute value.
        let to_int_other = k.m.cast(other, Cast::FpToUi, as_float, i32t);
        let slope_other = k.m.call(other, unary, vec![code_ddx, as_float]);
        let slope_other_bits = k.m.cast(other, Cast::Bitcast, slope_other, i32t);
        let abs_other = k.m.call(other, unary, vec![code_abs, as_float]);
        let other_bits = k.m.cast(other, Cast::Bitcast, abs_other, i32t);
        let sum_other = k.m.bin(other, Bin::Add, other_bits, to_int_other);
        let sum_other = k.m.bin(other, Bin::Add, sum_other, slope_other_bits);
        k.m.store(other, ptr, sum_other);
        k.m.terminate(other, Term::Br(end));
        k.m.terminate(end, Term::Ret);
        let m = values_placed(k.m);
        for (v, what) in [
            (read, "a read"),
            (lane, "a wave operation"),
            (to_int, "a float to integer cast"),
            (slope, "a derivative"),
            (slope_bits, "what reads the derivative"),
        ] {
            assert_eq!(values_block_of(&m, v), then, "{what} stays");
        }
        // Not one instruction above the branch for the two sides either.
        for (v, what) in [
            (to_int_other, "the other side's cast"),
            (slope_other, "the other side's derivative"),
        ] {
            assert_eq!(values_block_of(&m, v), other, "{what} stays");
        }
        let abs_at: Vec<usize> = [abs, abs_other]
            .iter()
            .map(|&v| values_block_of(&m, v))
            .filter(|&b| b != usize::MAX)
            .collect();
        assert_eq!(
            abs_at,
            [entry],
            "the absolute value both sides make is one, above them"
        );
        m.write();
    }

    /// A call that takes a derivative of its operand reads it in the lanes
    /// beside it, as a lane read does, and so may any call not known to
    /// read its own lane alone.
    /// The lowering makes `sampleCmp` and `calculateLOD` in a compute
    /// program too (only `sample` and `sampleBias` become `sampleLevel`
    /// outside a pixel program), so the compute-only rule does not keep
    /// their operands above a per-lane branch.
    #[test]
    fn value_placement_keeps_what_a_derivative_reads_above_the_branch() {
        for (name, code) in [
            ("dx.op.calculateLOD.f32", 81),
            ("dx.op.sampleCmp.f32", 64),
            ("dx.op.sample.f32", 60),
            ("dx.op.sampleBias.f32", 61),
            ("dx.op.unary.f32", 83),
            ("dx.op.unary.f32", 86),
        ] {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr = k.m.global("varying", i32t, 3);
            let fty = k.m.func_ty(i32t, vec![i32t, i32t]);
            k.m.ptr(fty);
            let takes = k.m.function(name, fty, Some(Attr::ReadOnly), false);
            let entry = k.b;
            let [then, end] = [(); 2].map(|()| k.m.new_block());
            let (zero, one, seven, code) = (k.m.i32(0), k.m.i32(1), k.m.i32(7), k.m.i32(code));
            let x = k.m.load(entry, ptr);
            let coord = k.m.bin(entry, Bin::Mul, x, seven);
            let low = k.m.bin(entry, Bin::And, x, one);
            let c = k.m.cmp(entry, pred::NE, low, zero);
            k.m.terminate(entry, Term::CondBr(c, then, end));
            let read = k.m.call(then, takes, vec![code, coord]);
            k.m.store(then, ptr, read);
            k.m.terminate(then, Term::Br(end));
            k.m.terminate(end, Term::Ret);
            let m = values_placed(k.m);
            assert_eq!(values_block_of(&m, coord), entry, "{name} {code:?}");
        }
    }

    /// What a read of another lane reads does not go down: the product is
    /// made above a per-lane branch, by every lane, and read below it from
    /// a lane that may not have taken the branch. The same product read by
    /// this lane's own arithmetic goes down to its reader.
    #[test]
    fn value_placement_keeps_what_another_lane_reads_above_the_branch() {
        for across in [true, false] {
            let mut k = kit();
            let i32t = k.m.int(32);
            let ptr = k.m.global("varying", i32t, 3);
            let at_ty = k.m.func_ty(i32t, vec![i32t, i32t, i32t]);
            k.m.ptr(at_ty);
            let read_at = k.m.function(
                "dx.op.waveReadLaneAt.i32",
                at_ty,
                Some(Attr::NoUnwind),
                false,
            );
            let entry = k.b;
            let [then, end] = [(); 2].map(|()| k.m.new_block());
            let (zero, one, seven, code) = (k.m.i32(0), k.m.i32(1), k.m.i32(7), k.m.i32(117));
            let x = k.m.load(entry, ptr);
            let product = k.m.bin(entry, Bin::Mul, x, seven);
            let low = k.m.bin(entry, Bin::And, x, one);
            let c = k.m.cmp(entry, pred::NE, low, zero);
            k.m.terminate(entry, Term::CondBr(c, then, end));
            let read = if across {
                k.m.call(then, read_at, vec![code, product, zero])
            } else {
                k.m.bin(then, Bin::Add, product, one)
            };
            k.m.store(then, ptr, read);
            k.m.terminate(then, Term::Br(end));
            k.m.terminate(end, Term::Ret);
            let m = values_placed(k.m);
            let want = if across { entry } else { then };
            assert_eq!(values_block_of(&m, product), want, "across {across}");
            m.write();
        }
    }
}
