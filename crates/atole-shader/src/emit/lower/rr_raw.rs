// Ported from larp-more-better v0.8.1 (GPL-3.0-or-later); the raw reflections are Beer by Foxhound's.
use super::*;
use crate::emit::by_hash::raw_sites::*;

#[derive(Default, Debug, Eq, PartialEq)]
pub(super) struct Sites {
    hash: u64,
    seen: u8,
    keep: u16,
}

impl Sites {
    pub(super) fn current() -> Self {
        let hash = crate::emit::by_hash::current_hash();
        if let Some(raw) = scoped_rr_raw(hash) {
            Self {
                hash,
                seen: 0,
                keep: raw.keep,
            }
        } else {
            Self::default()
        }
    }

    #[inline]
    fn applies(&self, _inst: &Inst) -> bool {
        #[cfg(test)]
        if RESTORE.get().contains(&_inst.machine.offset) {
            return false;
        }
        self.hash != 0
    }

    pub(super) fn verify(&self) -> Result<(), Stop> {
        #[cfg(test)]
        if !RESTORE.get().is_empty() && self.seen == 0 {
            return Ok(());
        }
        let expected = match self.hash {
            MATERIAL => 0xff,
            OPAQUE => 7,
            WATER | WATER_SSR | CULL => 3,
            _ => 0,
        };
        if self.seen != expected {
            return Err(unsupported(0, "missing raw reflection instruction"));
        }
        Ok(())
    }
}

impl Lower<'_> {
    fn raw_read(&mut self, at: usize, reg: Reg) -> Result<V, Why> {
        let value = self
            .x
            .p
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find(|i| i.machine.offset == at)
            .and_then(|i| i.read(reg))
            .ok_or("raw reflection operand")?;
        self.i32_of(value)
    }

    fn raw_constant(&mut self, at: usize, byte: i32) -> Result<V, Why> {
        let (b, i, mut load) = self
            .x
            .p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| {
                let i = block.insts.iter().position(|i| i.machine.offset == at)?;
                Some((b, i, block.insts[i].clone()))
            })
            .ok_or("raw reflection constants")?;
        let Fields::Smem { offset, .. } = &mut load.fields else {
            return Err("raw reflection scalar load");
        };
        *offset = byte;
        let before = self.capture.replace(Vec::new());
        let result = self.smem(&load, (b, i));
        let taken = std::mem::replace(&mut self.capture, before).unwrap_or_default();
        result?;
        match taken[..] {
            [word] => Ok(word),
            _ => Err("raw reflection constant size"),
        }
    }

    pub(super) fn raw_cycle(&mut self, inst: &Inst, r: V) -> Result<V, Why> {
        if !self.raw.applies(inst) {
            return Ok(r);
        }
        if self.raw.hash != OPAQUE || inst.machine.offset != 0x1930 || inst.name() != "v_and_or_b32"
        {
            return Ok(r);
        }
        let frame = self.raw_read(0x19dc, Reg::S(56))?;
        self.raw.seen |= 4;
        let c = self.cur;
        let m = &mut self.s.m;
        let (three, seven, mask) = (m.i32(3), m.i32(7), m.i32(127));
        let phase = m.bin(c, Bin::LShr, frame, three);
        let phase = m.bin(c, Bin::And, phase, seven);
        let [sx, sy] = [37, 89].map(|step| m.i32(step));
        let ox = m.bin(c, Bin::Mul, phase, sx);
        let oy = m.bin(c, Bin::Mul, phase, sy);
        let x = m.bin(c, Bin::Add, r, ox);
        let x = m.bin(c, Bin::And, x, mask);
        let y = m.bin(c, Bin::LShr, r, seven);
        let y = m.bin(c, Bin::Add, y, oy);
        let y = m.bin(c, Bin::And, y, mask);
        let y = m.bin(c, Bin::Shl, y, seven);
        Ok(m.bin(c, Bin::Or, y, x))
    }

    fn raw_water_xy(&mut self, inst: &Inst, table: usize) -> Result<(V, V), Why> {
        let load = self
            .x
            .p
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find(|i| i.machine.offset == table && i.name() == "buffer_load_format_x")
            .ok_or("water ray table")?;
        let word = inst
            .reads
            .iter()
            .find(|r| matches!(r.0, Reg::V(_)))
            .filter(|r| load.writes.contains(r))
            .ok_or("water ray word")?
            .1;
        let index = load
            .reads
            .iter()
            .find(|r| matches!(r.0, Reg::V(_)))
            .ok_or("water ray index")?
            .1;
        let (word, index) = (self.i32_of(word)?, self.i32_of(index)?);
        let Val::I32(group) = self.compute_id("groupId.i32", 94, 0) else {
            return Err("water ray group");
        };
        let thread = self.s.op(
            self.s.entry,
            "flattenedThreadIdInGroup.i32",
            Attr::ReadNone,
            self.s.t.i32,
            96,
            &[],
        );
        let c = self.cur;
        let m = &mut self.s.m;
        let (golden, eight) = (m.i32(0x9e37_79b9), m.i32(8));
        let x = m.bin(c, Bin::Mul, word, golden);
        let x = m.bin(c, Bin::Add, x, index);
        let y = m.bin(c, Bin::Shl, group, eight);
        let y = m.bin(c, Bin::Add, y, thread);
        Ok((x, y))
    }

    pub(super) fn raw_ray(&mut self, inst: &Inst, r: V) -> Result<V, Why> {
        if !self.raw.applies(inst) {
            return Ok(r);
        }
        let Some(pass) = prepass(self.raw.hash) else {
            return Ok(r);
        };
        let Some(channel) = pass.cvt.iter().position(|&at| at == inst.machine.offset) else {
            return Ok(r);
        };
        if inst.name() != ["v_cvt_f32_ubyte0", "v_cvt_f32_ubyte1"][channel] {
            return Err("raw reflection byte conversion");
        }
        let (x, y) = if self.raw.hash == OPAQUE {
            let x = self.raw_read(0x328, Reg::V(10))?;
            let y = self.raw_read(0x328, Reg::V(11))?;
            let attempt = self.raw_read(0x1a90, Reg::S(15))?;
            let c = self.cur;
            let sixteen = self.s.m.i32(16);
            let attempt = self.s.m.bin(c, Bin::Shl, attempt, sixteen);
            (self.s.m.bin(c, Bin::Xor, x, attempt), y)
        } else {
            self.raw_water_xy(inst, pass.table)?
        };
        let frame = self.raw_read(pass.frame.0, Reg::S(pass.frame.1))?;
        let render = self.raw_constant(pass.constants, 0x308)?;
        let c = self.cur;
        self.raw.seen |= 1 << channel;
        let f32t = self.s.t.f32;
        let m = &mut self.s.m;
        let sixteen = m.i32(16);
        let frame = m.bin(c, Bin::Shl, frame, sixteen);
        let z = m.bin(c, Bin::Xor, render, frame);
        let (mul, add) = (m.i32(1_664_525), m.i32(1_013_904_223));
        let mut v = [x, y, z].map(|a| {
            let a = m.bin(c, Bin::Mul, a, mul);
            m.bin(c, Bin::Add, a, add)
        });
        for round in 0..2 {
            for (i, j, k) in [(0, 1, 2), (1, 2, 0), (2, 0, 1)] {
                let p = m.bin(c, Bin::Mul, v[j], v[k]);
                v[i] = m.bin(c, Bin::Add, v[i], p);
            }
            if round == 0 {
                v = v.map(|a| {
                    let s = m.bin(c, Bin::LShr, a, sixteen);
                    m.bin(c, Bin::Xor, a, s)
                });
            }
        }
        let eight = m.i32(8);
        let bits = m.bin(c, Bin::LShr, v[channel], eight);
        let u = m.cast(c, Cast::UiToFp, bits, f32t);
        let scale = m.f32((256.0f32 / 16_777_216.0).to_bits());
        let half = m.f32((-0.5f32).to_bits());
        let u = m.bin(c, Bin::Mul, u, scale);
        Ok(m.bin(c, Bin::Add, u, half))
    }

    pub(super) fn raw_compare(&mut self, inst: &Inst, r: V) -> Result<V, Why> {
        if !self.raw.applies(inst) {
            return Ok(r);
        }
        if self.raw.hash == CULL && inst.machine.offset == 0xa4c && inst.name() == "v_cmpx_ne_u32" {
            return self.raw_cull(r);
        }
        if self.raw.hash == MATERIAL
            && inst.name() == "v_cmp_gt_f32"
            && let Some(site) = DITHER.iter().position(|&at| inst.machine.offset == at)
        {
            let term = self.fsrc(inst, 0)?;
            let one = self.s.m.f32(1.0f32.to_bits());
            self.raw.seen |= 1 << site;
            return Ok(self.s.m.cmp(self.cur, pred::OGE, term, one));
        }
        Ok(r)
    }

    fn raw_count(&mut self) -> Result<V, Why> {
        let layer = self.raw_read(0x38, Reg::S(6))?;
        let c = self.cur;
        let m = &mut self.s.m;
        let mask = m.i32(u32::from(self.raw.keep));
        let (zero, two, three, seven) = (m.i32(0), m.i32(2), m.i32(3), m.i32(7));
        let valid = m.cmp(c, pred::IULT, layer, three);
        let index = m.bin(c, Bin::And, layer, three);
        let shift = m.bin(c, Bin::Shl, index, two);
        let code = m.bin(c, Bin::LShr, mask, shift);
        let code = m.bin(c, Bin::And, code, seven);
        Ok(m.select(c, valid, code, zero))
    }

    pub(super) fn raw_tag(&mut self, inst: &Inst, r: V) -> Result<V, Why> {
        if !self.raw.applies(inst) {
            return Ok(r);
        }
        if self.raw.hash != CULL || inst.machine.offset != 0xb94 || inst.name() != "v_cndmask_b32" {
            return Ok(r);
        }
        self.raw.seen |= 2;
        if [0, 4, 8]
            .iter()
            .all(|shift| (self.raw.keep >> shift) & 7 <= 4)
        {
            return Ok(r);
        }
        let count = self.raw_count()?;
        let v21 = self.raw_read(0xa3c, Reg::V(21))?;
        let c = self.cur;
        let m = &mut self.s.m;
        let [one, two, three, four, five, six] = [1, 2, 3, 4, 5, 6].map(|n| m.i32(n));
        let adaptive = m.cmp(c, pred::IUGT, count, four);
        let low = m.cmp(c, pred::EQ, count, five);
        let medium = m.cmp(c, pred::EQ, count, six);
        let tier = m.bin(c, Bin::Sub, v21, one);
        let tier = m.bin(c, Bin::And, tier, three);
        let cap = m.cmp(c, pred::IUGT, tier, two);
        let capped = m.select(c, cap, two, tier);
        let plus = m.bin(c, Bin::Add, capped, one);
        let tag = m.select(c, low, capped, tier);
        let tag = m.select(c, medium, plus, tag);
        let clear = m.i32(!0x0300_0000);
        let shift = m.i32(24);
        let base = m.bin(c, Bin::And, r, clear);
        let tag = m.bin(c, Bin::Shl, tag, shift);
        let tagged = m.bin(c, Bin::Or, base, tag);
        Ok(m.select(c, adaptive, tagged, r))
    }

    fn raw_cull(&mut self, r: V) -> Result<V, Why> {
        let count = self.raw_count()?;
        self.raw.seen |= 1;
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let override_active = self.s.m.cmp(c, pred::NE, count, zero);
        if [0, 4, 8]
            .iter()
            .all(|shift| matches!((self.raw.keep >> shift) & 7, 0 | 4))
        {
            let yes = self.s.m.bool(true);
            return Ok(self.s.m.select(c, override_active, yes, r));
        }
        let px = self.raw_read(0x19c, Reg::V(2))?;
        let py = self.raw_read(0x1a0, Reg::V(3))?;
        let v21 = self.raw_read(0xa3c, Reg::V(21))?;
        let frame = self.raw_constant(0x9a8, 0x308)?;
        let c = self.cur;
        let m = &mut self.s.m;
        let [one, two, three, four, five, six, seven, fifteen, sixteen] =
            [1, 2, 3, 4, 5, 6, 7, 15, 16].map(|n| m.i32(n));
        let is_adapt_lo = m.cmp(c, pred::EQ, count, five);
        let is_adapt_med = m.cmp(c, pred::EQ, count, six);
        let is_adapt_hi = m.cmp(c, pred::EQ, count, seven);
        let is_adapt_sub = m.bin(c, Bin::Or, is_adapt_lo, is_adapt_med);
        let bx = m.bin(c, Bin::LShr, px, one);
        let by = m.bin(c, Bin::LShr, py, one);
        let cyc4 = m.bin(c, Bin::LShr, frame, two);
        let cyc16 = m.bin(c, Bin::LShr, frame, four);
        let cycle = m.select(c, is_adapt_sub, cyc16, cyc4);
        let bx_hi = m.bin(c, Bin::Shl, bx, sixteen);
        let coord = m.bin(c, Bin::Or, bx_hi, by);
        let k_golden = m.i32(0x9e37_79b9);
        let k_tag = m.i32(0x424c_4b53);
        let k_super_tag = m.i32(0x5355_5052);
        let k_mul1 = m.i32(0x21f0_aaad);
        let k_mul2 = m.i32(0xf35a_2d97);
        let mask16 = m.i32(0xffff);
        let seventeen = m.i32(17);
        let eighteen = m.i32(18);
        let lx = m.bin(c, Bin::And, px, one);
        let ly = m.bin(c, Bin::And, py, one);
        let sbx = m.bin(c, Bin::LShr, bx, one);
        let sby = m.bin(c, Bin::LShr, by, one);
        let sbx_hi = m.bin(c, Bin::Shl, sbx, sixteen);
        let scoord = m.bin(c, Bin::Or, sbx_hi, sby);
        let slx = m.bin(c, Bin::And, bx, one);
        let sly = m.bin(c, Bin::And, by, one);
        let mut s4_perm = |coord: V, cyc: V, tag: V, lx: V, ly: V| {
            let mut rng = m.bin(c, Bin::Xor, coord, k_golden);
            for mix in [cyc, tag] {
                let l6 = m.bin(c, Bin::Shl, rng, six);
                let r2 = m.bin(c, Bin::LShr, rng, two);
                let sum = m.bin(c, Bin::Add, mix, l6);
                let sum = m.bin(c, Bin::Add, sum, r2);
                rng = m.bin(c, Bin::Xor, rng, sum);
            }
            let s1 = m.bin(c, Bin::LShr, rng, sixteen);
            rng = m.bin(c, Bin::Xor, rng, s1);
            rng = m.bin(c, Bin::Mul, rng, k_mul1);
            let s2 = m.bin(c, Bin::LShr, rng, fifteen);
            rng = m.bin(c, Bin::Xor, rng, s2);
            rng = m.bin(c, Bin::Mul, rng, k_mul2);
            let s3 = m.bin(c, Bin::LShr, rng, fifteen);
            let h = m.bin(c, Bin::Xor, rng, s3);
            let h_lo = m.bin(c, Bin::And, h, mask16);
            let h_x3 = m.bin(c, Bin::Mul, h_lo, three);
            let pairing = m.bin(c, Bin::LShr, h_x3, sixteen);
            let p_is_0 = m.cmp(c, pred::EQ, pairing, zero);
            let p_is_1 = m.cmp(c, pred::EQ, pairing, one);
            let diag = m.bin(c, Bin::Xor, lx, ly);
            let hi_raw = m.select(c, p_is_1, lx, diag);
            let hi_raw = m.select(c, p_is_0, ly, hi_raw);
            let lo_raw = m.select(c, p_is_0, lx, ly);
            let b16 = m.bin(c, Bin::LShr, h, sixteen);
            let b16 = m.bin(c, Bin::And, b16, one);
            let hi = m.bin(c, Bin::Xor, hi_raw, b16);
            let hi_is_0 = m.cmp(c, pred::EQ, hi, zero);
            let b17 = m.bin(c, Bin::LShr, h, seventeen);
            let b18 = m.bin(c, Bin::LShr, h, eighteen);
            let flip_lo = m.select(c, hi_is_0, b17, b18);
            let flip_lo = m.bin(c, Bin::And, flip_lo, one);
            let lo = m.bin(c, Bin::Xor, lo_raw, flip_lo);
            let hi_shl = m.bin(c, Bin::Shl, hi, one);
            m.bin(c, Bin::Or, hi_shl, lo)
        };
        let quarter = s4_perm(coord, cycle, k_tag, lx, ly);
        let super_q = s4_perm(scoord, cycle, k_super_tag, slx, sly);
        let tier_raw = m.bin(c, Bin::Sub, v21, one);
        let adapt_tier = m.bin(c, Bin::And, tier_raw, three);
        let hi_count = m.bin(c, Bin::Add, adapt_tier, one);
        let eff_c4 = m.select(c, is_adapt_hi, hi_count, count);
        let f_step = m.bin(c, Bin::Mul, frame, eff_c4);
        let slot_raw = m.bin(c, Bin::Sub, quarter, f_step);
        let slot = m.bin(c, Bin::And, slot_raw, three);
        let sub4 = m.cmp(c, pred::IULT, slot, eff_c4);
        let f_par = m.bin(c, Bin::And, frame, one);
        let f_par2 = m.bin(c, Bin::Shl, f_par, one);
        let s8_raw = m.bin(c, Bin::Sub, super_q, f_par2);
        let s8 = m.bin(c, Bin::And, s8_raw, three);
        let s8_ok = m.cmp(c, pred::IULT, s8, two);
        let f_half = m.bin(c, Bin::LShr, frame, one);
        let q8_raw = m.bin(c, Bin::Sub, quarter, f_half);
        let q8 = m.bin(c, Bin::And, q8_raw, three);
        let q8_ok = m.cmp(c, pred::EQ, q8, zero);
        let sub8 = m.bin(c, Bin::And, s8_ok, q8_ok);
        let s16_raw = m.bin(c, Bin::Sub, super_q, frame);
        let s16 = m.bin(c, Bin::And, s16_raw, three);
        let s16_ok = m.cmp(c, pred::EQ, s16, zero);
        let q16_raw = m.bin(c, Bin::Sub, quarter, cyc4);
        let q16 = m.bin(c, Bin::And, q16_raw, three);
        let q16_ok = m.cmp(c, pred::EQ, q16, zero);
        let sub16 = m.bin(c, Bin::And, s16_ok, q16_ok);
        let q4_raw = m.bin(c, Bin::Sub, quarter, frame);
        let q4 = m.bin(c, Bin::And, q4_raw, three);
        let sub_q = m.cmp(c, pred::EQ, q4, zero);
        let f_dbl = m.bin(c, Bin::Shl, frame, one);
        let h4_raw = m.bin(c, Bin::Sub, quarter, f_dbl);
        let h4 = m.bin(c, Bin::And, h4_raw, three);
        let sub_h = m.cmp(c, pred::IULT, h4, two);
        let cap_lo = m.cmp(c, pred::IUGT, adapt_tier, two);
        let tag_lo = m.select(c, cap_lo, two, adapt_tier);
        let cap_med = m.cmp(c, pred::IUGT, hi_count, three);
        let tag_med = m.select(c, cap_med, three, hi_count);
        let tag = m.select(c, is_adapt_med, tag_med, tag_lo);
        let tag_is_1 = m.cmp(c, pred::EQ, tag, one);
        let tag_is_2 = m.cmp(c, pred::EQ, tag, two);
        let tag_is_3 = m.cmp(c, pred::EQ, tag, three);
        let sub_adapt = m.select(c, tag_is_1, sub8, sub16);
        let sub_adapt = m.select(c, tag_is_2, sub_q, sub_adapt);
        let sub_adapt = m.select(c, tag_is_3, sub_h, sub_adapt);
        let traced = m.select(c, is_adapt_sub, sub_adapt, sub4);
        Ok(m.select(c, override_active, traced, r))
    }
}

#[cfg(test)]
thread_local! {
    static RESTORE: std::cell::Cell<&'static [usize]> = const { std::cell::Cell::new(&[]) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::{translate, translate_rr_raw};

    #[test]
    fn rr_raw_sites_are_inert_outside_the_scope() {
        for hash in RR_RAW {
            let _hash = crate::emit::by_hash::enter_hash(hash);
            assert_eq!(Sites::current(), Sites::default(), "{hash:016x}");
            with_rr_raw(RrRaw::default(), || assert_eq!(Sites::current().hash, hash));
            assert_eq!(Sites::current(), Sites::default(), "{hash:016x}");
        }
    }

    #[test]
    fn rr_raw_restoring_only_the_named_sites_reproduces_stock() {
        let dir = std::env::var_os("LARP_CORPUS_DXBC_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "./shader-corpus".into());
        if !dir.is_dir() {
            assert!(
                std::env::var("LARP_RR_RAW_REQUIRE").as_deref() != Ok("1")
                    && std::env::var_os("LARP_CORPUS_DXBC_DIR").is_none(),
                "missing title corpus at {}",
                dir.display()
            );
            eprintln!("Skipping raw site comparison without the title corpus");
            return;
        }
        if crate::emit::shader_opt() != 0 {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .env("LARP_SHADER_OPT", "0")
                .arg("rr_raw_restoring_only_the_named_sites_reproduces_stock")
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            return;
        }
        let sites: [(u64, &'static [usize]); 5] = [
            (OPAQUE, &[0x1930, 0x1ab8, 0x1abc]),
            (WATER, &[0x6e8, 0x6ec]),
            (WATER_SSR, &[0x818, 0x81c]),
            (CULL, &[0xa4c, 0xb94]),
            (
                MATERIAL,
                &[
                    0x334c, 0x3408, 0x34b8, 0x3730, 0x37dc, 0x3a68, 0x3b14, 0x3bc4,
                ],
            ),
        ];
        crate::with_translation_setting(&TEST_HOST_WAVE32, Some(true), || {
                for (h, offsets) in sites {
                    let bytes = std::fs::read(dir.join(format!("{h:016x}.dxbc"))).unwrap();
                    let stock = translate(&bytes).unwrap();
                    let restored = |list| {
                        crate::with_translation_setting(&RESTORE, list, || {
                            translate_rr_raw(&bytes, RrRaw { keep: 0x744 })
                        })
                    };
                    let same = |s: &crate::emit::HostShader| s.dxil == stock.dxil;
                    assert!(
                        same(&restored(offsets).unwrap()),
                        "unrelated edit in {h:016x}"
                    );
                    assert!(!same(&restored(&[]).unwrap()), "no change in {h:016x}");
                    if h == MATERIAL {
                        let shifted: &'static [usize] = &[
                            0x3350, 0x3408, 0x34b8, 0x3730, 0x37dc, 0x3a68, 0x3b14, 0x3bc4,
                        ];
                        assert!(restored(shifted).is_err(), "missed material compare");
                    }
                }
        });
    }
}
