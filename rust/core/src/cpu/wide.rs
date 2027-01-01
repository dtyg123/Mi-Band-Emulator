//! Thumb-2 integer instructions. `a` is the first halfword in memory.
use super::Cpu;

const C: u32 = 1 << 29;
const Q: u32 = 1 << 27;
const GE: u32 = 0xf << 16;

fn imm12(a: u32, b: u32) -> u32 {
    ((a & 0x400) << 1) | ((b >> 4) & 0x700) | (b & 0xff)
}

fn imm5(b: u32) -> u32 {
    ((b >> 10) & 0x1c) | ((b >> 6) & 3)
}

fn signed(value: u32, bits: u32) -> i32 {
    let shift = 32 - bits;
    ((value << shift) as i32) >> shift
}

fn saturate(value: i64, bits: u32, is_signed: bool) -> i64 {
    if is_signed {
        let limit = 1i64 << (bits - 1);
        value.clamp(-limit, limit - 1)
    } else {
        value.clamp(0, (1i64 << bits) - 1)
    }
}

fn half(value: u32, high: bool) -> i64 {
    (if high { value >> 16 } else { value }) as i16 as i64
}

fn dual_product(x: u32, y: u32, exchange: bool, subtract: bool) -> i64 {
    let low = half(x, false) * half(y, exchange);
    let high = half(x, true) * half(y, !exchange);
    if subtract {
        low - high
    } else {
        low + high
    }
}

impl Cpu {
    pub(super) fn wide(&mut self, pc: u32, a: u32, b: u32) -> Result<(), i32> {
        match a {
            0xea00..=0xebff if b & 0x8000 == 0 => self.wide_alu(a, b, false),
            0xf000..=0xf7ff if b & 0x8000 != 0 => self.wide_branch(pc, a, b),
            0xf000..=0xf7ff if a & 0x200 == 0 => self.wide_alu(a, b, true),
            0xf200..=0xf7ff => self.wide_plain(pc, a, b),
            0xfa00..=0xfaff if b >> 12 == 15 => self.wide_register(a, b),
            0xfb00..=0xfbff => self.wide_multiply(a, b),
            _ => Err(10),
        }
    }

    fn wide_modified_imm(&mut self, imm: u32, set_c: bool) -> Result<u32, i32> {
        let byte = imm & 0xff;
        Ok(match imm >> 8 {
            0 => byte,
            1..=3 if byte == 0 => return Err(10),
            1 => byte * 0x0001_0001,
            2 => byte * 0x0100_0100,
            3 => byte * 0x0101_0101,
            _ => {
                let result = (0x80 | (byte & 0x7f)).rotate_right(imm >> 7);
                if set_c {
                    self.xpsr = (self.xpsr & !C) | ((result >> 2) & C);
                }
                result
            }
        })
    }

    fn wide_shift_imm(&mut self, value: u32, kind: u32, amount: u32, set_c: bool) -> u32 {
        match (kind, amount) {
            (1 | 2, 0) => self.shift(kind, value, 32, set_c),
            (3, 0) => {
                // RRX consumes the old carry before transferring bit 0 to C.
                let result = ((self.carry() as u32) << 31) | (value >> 1);
                if set_c {
                    self.xpsr = (self.xpsr & !C) | ((value & 1) << 29);
                }
                result
            }
            _ => self.shift(kind, value, amount, set_c),
        }
    }

    fn wide_alu(&mut self, a: u32, b: u32, immediate: bool) -> Result<(), i32> {
        let op = (a >> 5) & 15;
        let flags = a & 16 != 0;
        let n = (a & 15) as usize;
        let d = ((b >> 8) & 15) as usize;
        let m = (b & 15) as usize;
        // Rd=1111 selects TST, TEQ, CMN, CMP; Rn=1111 selects MOV or MVN.
        if (d == 15 && !(flags && matches!(op, 0 | 4 | 8 | 13)))
            || (n == 15 && !matches!(op, 2 | 3))
            || (!immediate && m == 15)
        {
            return Err(10);
        }
        let x = if n == 15 { 0 } else { self.r[n] };
        let kind = (b >> 4) & 3;
        if op == 6 {
            // PKHBT / PKHTB
            if immediate || flags || kind & 1 != 0 {
                return Err(10);
            }
            let y = self.wide_shift_imm(self.r[m], kind, imm5(b), false);
            let keep = if kind == 0 { 0xffff } else { 0xffff_0000 };
            self.wide_write_alu(d, (x & keep) | (y & !keep));
            return Ok(());
        }

        // Arithmetic instructions use the input carry for ADC/SBC and obtain
        // their output carry from the adder, irrespective of the shift.
        let logical_flags = flags && op <= 4;
        let y = if immediate {
            self.wide_modified_imm(imm12(a, b), logical_flags)?
        } else {
            self.wide_shift_imm(self.r[m], kind, imm5(b), logical_flags)
        };
        let result = match op {
            0 => x & y,
            1 => x & !y,
            2 => x | y,
            3 => x | !y,
            4 => x ^ y,
            8 => self.add_carry(x, y, false, flags),
            10 => self.add_carry(x, y, self.carry(), flags),
            11 => self.add_carry(x, !y, self.carry(), flags),
            13 => self.add_carry(x, !y, true, flags),
            14 => self.add_carry(y, !x, true, flags),
            _ => return Err(10),
        };
        if logical_flags {
            self.nz(result);
        }
        self.wide_write_alu(d, result);
        Ok(())
    }

    fn wide_write_alu(&mut self, d: usize, result: u32) {
        // Apply SP alignment only on writeback, after computing the flags.
        match d {
            13 => self.r[13] = result & !3,
            15 => {} // TST, TEQ, CMN, CMP
            _ => self.r[d] = result,
        }
    }

    fn wide_sat_q(&mut self, value: i64, bits: u32, is_signed: bool) -> u32 {
        let result = saturate(value, bits, is_signed);
        if value != result {
            self.xpsr |= Q;
        }
        result as u32
    }

    fn wide_plain(&mut self, pc: u32, a: u32, b: u32) -> Result<(), i32> {
        let n = (a & 15) as usize;
        let d = ((b >> 8) & 15) as usize;
        if d == 15 {
            return Err(10);
        }
        let lsb = imm5(b);
        let field = b & 31;
        let result = match a & 0xfff0 {
            0xf200 | 0xf600 | 0xf2a0 | 0xf6a0 => {
                // ADDW / SUBW include ADR with a word-aligned PC base.
                let base = if n == 15 {
                    pc.wrapping_add(4) & !3
                } else {
                    self.r[n]
                };
                if a & 0x80 == 0 {
                    base.wrapping_add(imm12(a, b))
                } else {
                    base.wrapping_sub(imm12(a, b))
                }
            }
            0xf240 | 0xf640 => ((a & 15) << 12) | imm12(a, b), // MOVW
            0xf2c0 | 0xf6c0 => {
                // MOVT
                (self.r[d] & 0xffff) | ((a & 15) << 28) | (imm12(a, b) << 16)
            }
            _ if b & 0x20 != 0 => return Err(10),
            0xf340 | 0xf3c0 if n != 15 && lsb + field < 32 => {
                let value = self.r[n] >> lsb;
                if a & 0x80 == 0 {
                    signed(value, field + 1) as u32 // SBFX
                } else {
                    value & (u32::MAX >> (31 - field)) // UBFX
                }
            }
            0xf360 if field >= lsb => {
                let mask = (u32::MAX << lsb) & (u32::MAX >> (31 - field));
                let value = if n == 15 { 0 } else { self.r[n] << lsb }; // BFC / BFI
                (self.r[d] & !mask) | (value & mask)
            }
            0xf300 | 0xf320 | 0xf380 | 0xf3a0 if n != 15 => {
                let is_signed = a & 0x80 == 0;
                let bits = field + is_signed as u32;
                let asr = a & 0x20 != 0;
                let x = self.r[n];
                if asr && lsb == 0 {
                    // SSAT16 / USAT16 always take signed input halfwords.
                    if field > 15 {
                        return Err(10);
                    }
                    let lo = self.wide_sat_q(half(x, false), bits, is_signed);
                    let hi = self.wide_sat_q(half(x, true), bits, is_signed);
                    (hi << 16) | (lo & 0xffff)
                } else {
                    let value = self.shift(if asr { 2 } else { 0 }, x, lsb, false);
                    self.wide_sat_q(value as i32 as i64, bits, is_signed)
                }
            }
            _ => return Err(10),
        };
        self.wide_write_alu(d, result);
        Ok(())
    }

    fn wide_register(&mut self, a: u32, b: u32) -> Result<(), i32> {
        let op = (a >> 4) & 15;
        let sub = (b >> 4) & 15;
        let n = (a & 15) as usize;
        let d = ((b >> 8) & 15) as usize;
        let m = (b & 15) as usize;
        if d == 15 || m == 15 || (n == 15 && !matches!((op, sub), (0..=5, 8..=11))) {
            return Err(10);
        }
        let x = if n == 15 { 0 } else { self.r[n] };
        let y = self.r[m];
        self.r[d] = match (op, sub) {
            (0..=7, 0) => self.shift(op >> 1, x, y & 0xff, op & 1 != 0),
            (0..=5, 8..=11) => {
                let v = y.rotate_right((sub & 3) * 8);
                match op {
                    0 => x.wrapping_add(v as i16 as u32), // SXTAH
                    1 => x.wrapping_add(v & 0xffff),      // UXTAH
                    2 | 3 => {
                        // SXTAB16 / UXTAB16: no carry between the two sums.
                        let extend = |v: u32| {
                            if op == 2 {
                                v as i8 as u16
                            } else {
                                v as u8 as u16
                            }
                        };
                        let lo = (x as u16).wrapping_add(extend(v));
                        let hi = ((x >> 16) as u16).wrapping_add(extend(v >> 16));
                        ((hi as u32) << 16) | lo as u32
                    }
                    4 => x.wrapping_add(v as i8 as u32), // SXTAB
                    _ => x.wrapping_add(v & 0xff),       // UXTAB
                }
            }
            (8, 8..=11) => {
                // QADD, QDADD, QSUB, QDSUB use Rm as the left operand.
                let mut right = x as i32 as i64;
                if sub & 1 != 0 {
                    right = self.wide_sat_q(2 * right, 32, true) as i32 as i64;
                }
                let left = y as i32 as i64;
                let result = if sub & 2 == 0 {
                    left + right
                } else {
                    left - right
                };
                self.wide_sat_q(result, 32, true)
            }
            (9, 8) if n == m => y.swap_bytes(),
            (9, 9) if n == m => y.swap_bytes().rotate_left(16),
            (9, 10) if n == m => y.reverse_bits(),
            (9, 11) if n == m => (y as u16).swap_bytes() as i16 as u32,
            (10, 8) => {
                // SEL
                let mut mask = 0;
                for lane in 0..4 {
                    if self.xpsr & (1 << (16 + lane)) != 0 {
                        mask |= 0xff << (8 * lane);
                    }
                }
                (x & mask) | (y & !mask)
            }
            (11, 8) if n == m => y.leading_zeros(),
            (8..=10 | 12..=14, 0..=2 | 4..=6) => self.wide_parallel(x, y, op, sub),
            _ => return Err(10),
        };
        Ok(())
    }

    fn wide_parallel(&mut self, x: u32, y: u32, op: u32, sub: u32) -> u32 {
        let bits = if op & 3 == 0 { 8 } else { 16 };
        let exchange = op & 3 == 2;
        let is_signed = sub & 4 == 0;
        let mode = sub & 3; // plain, saturating, halving
        let mask = (1u32 << bits) - 1;
        let lane = |v: u32| {
            if is_signed {
                signed(v, bits) as i64
            } else {
                (v & mask) as i64
            }
        };
        let mut result = 0;
        let mut ge = 0;
        for i in 0..(32 / bits) {
            let left = lane(x >> (bits * i));
            let right = lane(y >> (bits * (i ^ exchange as u32)));
            // ASX subtracts in the low half; SAX subtracts in the high half.
            let subtract = (op & 4 != 0) ^ (exchange && i == 0);
            let value = if subtract { left - right } else { left + right };
            let out = match mode {
                1 => saturate(value, bits, is_signed),
                2 => value >> 1,
                _ => {
                    let good = if is_signed || subtract {
                        value >= 0
                    } else {
                        value > mask as i64
                    };
                    if good {
                        ge |= (if bits == 8 { 1 } else { 3 }) << (16 + i * (bits / 8));
                    }
                    value
                }
            };
            result |= (out as u32 & mask) << (bits * i);
        }
        // Parallel saturating instructions preserve Q and GE.
        if mode == 0 {
            self.xpsr = (self.xpsr & !GE) | ge;
        }
        result
    }

    fn wide_multiply(&mut self, a: u32, b: u32) -> Result<(), i32> {
        let op = (a >> 4) & 15;
        let sub = (b >> 4) & 15;
        let n = (a & 15) as usize;
        let d = ((b >> 8) & 15) as usize;
        let m = (b & 15) as usize;
        let ra = ((b >> 12) & 15) as usize;
        if d == 15 || n == 15 || m == 15 {
            return Err(10);
        }
        let x = self.r[n];
        let y = self.r[m];
        let product = || (x as i32 as i64) * (y as i32 as i64);
        let half_product = || half(x, sub & 2 != 0) * half(y, sub & 1 != 0);
        if matches!(op, 8 | 10 | 12..=14) {
            // Long operations encode RdLo in Ra and RdHi in Rd.
            if ra == 15 || ra == d {
                return Err(10);
            }
            let lo = self.r[ra] as u64;
            let hi = self.r[d] as u64;
            let acc = (hi << 32) | lo;
            let unsigned = || x as u64 * y as u64;
            let result = match (op, sub) {
                (8, 0) => product() as u64,                    // SMULL
                (10, 0) => unsigned(),                         // UMULL
                (12, 0) => acc.wrapping_add(product() as u64), // SMLAL
                (12, 8..=11) => acc.wrapping_add(half_product() as u64),
                (12 | 13, 12 | 13) => {
                    acc.wrapping_add(dual_product(x, y, sub == 13, op == 13) as u64)
                }
                (14, 0) => acc.wrapping_add(unsigned()), // UMLAL
                (14, 6) => unsigned() + lo + hi,         // UMAAL
                _ => return Err(10),
            };
            self.r[ra] = result as u32;
            self.r[d] = (result >> 32) as u32;
            return Ok(());
        }

        let acc = if ra == 15 { 0 } else { self.r[ra] };
        self.r[d] = match (op, sub) {
            (0, 0) => acc.wrapping_add(x.wrapping_mul(y)), // MUL / MLA
            (0, 1) if ra != 15 => acc.wrapping_sub(x.wrapping_mul(y)), // MLS
            (1, 0..=3) | (2..=4, 0 | 1) => {
                let term = match op {
                    1 => half_product(),
                    3 => ((x as i32 as i64) * half(y, sub != 0)) >> 16,
                    _ => dual_product(x, y, sub != 0, op == 4),
                };
                let result = term + acc as i32 as i64;
                if result != result as i32 as i64 {
                    self.xpsr |= Q;
                }
                result as u32
            }
            (5 | 6, 0 | 1) if op == 5 || ra != 15 => {
                // SMMUL / SMMLA / SMMLS, with optional rounding before truncation.
                let base = (acc as i64) << 32;
                let result = if op == 5 {
                    base.wrapping_add(product())
                } else {
                    base.wrapping_sub(product())
                };
                (result.wrapping_add((sub as i64) << 31) >> 32) as u32
            }
            (7, 0) => {
                // USAD8 / USADA8
                let mut sum = acc;
                for shift in [0, 8, 16, 24] {
                    sum = sum.wrapping_add(((x >> shift) & 255).abs_diff((y >> shift) & 255));
                }
                sum
            }
            (9, 15) if ra == 15 => {
                if y == 0 {
                    0
                } else {
                    (x as i32).wrapping_div(y as i32) as u32
                }
            }
            (11, 15) if ra == 15 => x.checked_div(y).unwrap_or(0),
            _ => return Err(10),
        };
        Ok(())
    }

    fn wide_branch(&mut self, pc: u32, a: u32, b: u32) -> Result<(), i32> {
        let base = pc.wrapping_add(4);
        let s = (a >> 10) & 1;
        let j1 = (b >> 13) & 1;
        let j2 = (b >> 11) & 1;
        let low = (b & 0x7ff) << 1;
        let offset = match b & 0xd000 {
            0x8000 => {
                let cond = (a >> 6) & 15;
                if cond >= 14 {
                    return self.wide_system(a, b);
                }
                if !self.condition(cond) {
                    return Ok(());
                }
                // B<c>.W uses J2:J1 directly, in this order.
                signed(
                    (s << 20) | (j2 << 19) | (j1 << 18) | ((a & 63) << 12) | low,
                    21,
                )
            }
            0x9000 | 0xd000 => {
                let i1 = 1 ^ j1 ^ s;
                let i2 = 1 ^ j2 ^ s;
                if b & 0x4000 != 0 {
                    self.r[14] = base | 1; // BL
                }
                signed(
                    (s << 24) | (i1 << 23) | (i2 << 22) | ((a & 0x3ff) << 12) | low,
                    25,
                )
            }
            _ => return Err(10), // BLX immediate requires ARM state.
        };
        self.branch(base.wrapping_add(offset as u32));
        Ok(())
    }

    fn wide_system(&mut self, a: u32, b: u32) -> Result<(), i32> {
        let id = b & 0xff;
        let d = ((b >> 8) & 15) as usize;
        let exception = self.xpsr & 0x1ff;
        let unprivileged = exception == 0 && self.read_sys(20) & 1 != 0;
        match (a, b) {
            (0xf3ef, 0x8000..=0x8fff) if d != 15 => {
                self.r[d] = match id {
                    // SYSm[1] requests EPSR, which reads as zero even in xPSR.
                    0..=7 => self.read_sys(id & !2),
                    8..=19 if unprivileged => 0,
                    20 if exception != 0 => self.read_sys(id) & !2, // Handler uses MSP
                    _ => self.read_sys(id),
                };
            }
            (0xf380..=0xf38e, 0x8000..=0x8fff) if b & 0x300 == 0 => {
                let value = self.r[(a & 15) as usize];
                let mask = (b >> 10) & 3;
                if id < 4 && mask != 0 {
                    // The APSR aliases allow independent NZCVQ and GE writes.
                    let fields = match mask {
                        1 => GE,
                        2 => 0xf800_0000,
                        _ => 0xf800_0000 | GE,
                    };
                    self.xpsr = (self.xpsr & !fields) | (value & fields);
                } else if mask != 2 {
                    return Err(10);
                } else if !unprivileged {
                    match id {
                        8 | 9 => self.write_sys(id, value & !3), // Also align inactive SP
                        18 => self.write_sys(id, value & 0xff),  // Compare only BASEPRI_MAX[7:0]
                        19 if matches!(exception, 1..=3) && value & 1 != 0 => {}
                        20 if exception != 0 => {
                            // Handler mode cannot change Thread mode's SPSEL.
                            self.write_sys(id, (value & !2) | (self.read_sys(id) & 2));
                        }
                        _ => self.write_sys(id, value),
                    }
                }
            }
            // Hints (including wait/event hints) and barriers in a sequential core.
            (0xf3af, 0x8000..=0x80ff) | (0xf3bf, 0x8f40..=0x8f6f) => {}
            (0xf3bf, 0x8f2f) => self.exclusive = None, // CLREX
            _ => return Err(10),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifts_and_modified_immediates_use_the_correct_carry() {
        let mut cpu = Cpu::new();
        cpu.wide(0, 0xf05f, 0x4200).unwrap(); // MOVS.W r2, #0x80000000
        assert_eq!(cpu.r[2], 0x8000_0000);
        assert!(cpu.carry());
        cpu.r[1] = 4;
        cpu.wide(0, 0xeb51, 0x0032).unwrap(); // ADCS.W r0, r1, r2, RRX
        assert_eq!(cpu.r[0], 0xc000_0005);
        assert!(!cpu.carry());
        cpu.wide(0, 0xea5f, 0x0012).unwrap(); // LSRS.W r0, r2, #32
        assert_eq!(cpu.r[0], 0);
        assert_eq!(cpu.xpsr >> 28, 6);
        cpu.wide(0, 0xf05f, 0x30ab).unwrap(); // MOVS.W r0, #0xabababab
        assert_eq!(cpu.r[0], 0xabab_abab);
        assert!(cpu.carry());
    }

    #[test]
    fn immediate_fields_and_pc_alignment() {
        let mut cpu = Cpu::new();
        cpu.wide(0, 0xf241, 0x2034).unwrap(); // MOVW
        cpu.wide(0, 0xf6ca, 0x30cd).unwrap(); // MOVT
        assert_eq!(cpu.r[0], 0xabcd_1234);
        cpu.wide(0, 0xf36f, 0x005e).unwrap(); // BFC r0, #1, #30
        assert_eq!(cpu.r[0], 0x8000_0000);
        cpu.wide(0, 0xf340, 0x011f).unwrap(); // SBFX r1, r0, #0, #32
        assert_eq!(cpu.r[1], 0x8000_0000);
        assert_eq!(cpu.wide(0, 0xf3c1, 0x721f), Err(10));
        cpu.wide(0x1002, 0xf20f, 0x0008).unwrap(); // ADR.W
        assert_eq!(cpu.r[0], 0x100c);
    }

    #[test]
    fn stack_writes_are_word_aligned_even_for_inactive_psp() {
        let mut cpu = Cpu::new();
        cpu.r[13] = 0x2000;
        cpu.wide(0, 0xf10d, 0x0d07).unwrap(); // ADD.W sp, sp, #7
        assert_eq!(cpu.r[13], 0x2004);
        cpu.wide(0, 0xf2ad, 0x0d01).unwrap(); // SUBW sp, sp, #1
        assert_eq!(cpu.r[13], 0x2000);
        cpu.r[1] = 0x3003;
        cpu.wide(0, 0xf381, 0x8809).unwrap(); // MSR PSP, r1
        cpu.wide(0, 0xf3ef, 0x8209).unwrap(); // MRS r2, PSP
        assert_eq!((cpu.r[13], cpu.r[2]), (0x2000, 0x3000));
    }

    #[test]
    fn parallel_flags_select_bytes_and_saturation_is_sticky() {
        let mut cpu = Cpu::new();
        cpu.r[1] = 0xff10_80ff;
        cpu.r[3] = 0x0101_8000;
        cpu.wide(0, 0xfa81, 0xf043).unwrap(); // UADD8
        assert_eq!(cpu.r[0], 0x0011_00ff);
        assert_eq!(cpu.xpsr & GE, 0x000a_0000);
        cpu.r[4] = 0x1122_3344;
        cpu.r[5] = 0x5566_7788;
        cpu.wide(0, 0xfaa4, 0xf085).unwrap(); // SEL
        assert_eq!(cpu.r[0], 0x1166_3388);
        cpu.wide(0, 0xfa81, 0xf053).unwrap(); // UQADD8 preserves Q and GE
        assert_eq!(cpu.r[0], 0xff11_ffff);
        assert_eq!(cpu.xpsr & (GE | Q), 0x000a_0000);
        cpu.wide(0, 0xf321, 0x0207).unwrap(); // SSAT16 r2, #8, r1
        assert_eq!(cpu.r[2], 0xff80_ff80);
        cpu.r[1] = 0;
        cpu.wide(0, 0xf301, 0x0007).unwrap(); // SSAT r0, #8, r1
        assert_ne!(cpu.xpsr & Q, 0);
    }

    #[test]
    fn multiply_accumulate_and_division_edges() {
        let mut cpu = Cpu::new();
        cpu.r[1] = 0x8000_8000;
        cpu.r[3] = 0x8000_8000;
        cpu.wide(0, 0xfb21, 0xf003).unwrap(); // SMUAD
        assert_eq!(cpu.r[0], 0x8000_0000);
        assert_ne!(cpu.xpsr & Q, 0);
        cpu.r[..4].fill(u32::MAX);
        cpu.wide(0, 0xfbe1, 0x0263).unwrap(); // UMAAL
        assert_eq!((cpu.r[2], cpu.r[0]), (u32::MAX, u32::MAX));
        cpu.r[1] = 0x8000_0000;
        cpu.wide(0, 0xfb91, 0xf0f3).unwrap(); // SDIV INT_MIN / -1
        assert_eq!(cpu.r[0], 0x8000_0000);
        cpu.r[3] = 0;
        cpu.wide(0, 0xfbb1, 0xf0f3).unwrap(); // UDIV by zero, DIV_0_TRP clear
        assert_eq!(cpu.r[0], 0);
    }

    #[test]
    fn branch_displacements_and_system_masks() {
        let mut cpu = Cpu::new();
        cpu.wide(0x1002, 0xf040, 0xa001).unwrap(); // BNE.W, J1=1, J2=0
        assert_eq!(cpu.r[15], 0x41008);
        cpu.wide(0x1002, 0xf7ff, 0xfffc).unwrap(); // BL -8
        assert_eq!((cpu.r[15], cpu.r[14]), (0xffe, 0x1007));
        cpu.r[1] = u32::MAX;
        cpu.wide(0, 0xf381, 0x8400).unwrap(); // MSR APSR_g, r1
        cpu.r[1] = C;
        cpu.wide(0, 0xf381, 0x8800).unwrap(); // MSR APSR_nzcvq, r1
        cpu.wide(0, 0xf3ef, 0x8200).unwrap(); // MRS r2, APSR
        assert_eq!(cpu.r[2], C | GE);
        cpu.write_sys(17, 0x80);
        cpu.r[1] = 0x140;
        cpu.wide(0, 0xf381, 0x8812).unwrap(); // MSR BASEPRI_MAX, r1
        assert_eq!(cpu.read_sys(17), 0x40);
        cpu.exclusive = Some(0x1000);
        cpu.wide(0, 0xf3bf, 0x8f2f).unwrap(); // CLREX
        assert_eq!(cpu.exclusive, None);
        assert_eq!(cpu.wide(0, 0xf7f0, 0xa000), Err(10)); // UDF.W
    }

    #[test]
    fn system_access_in_unprivileged_thread_and_nmi() {
        let mut cpu = Cpu::new();
        cpu.r[13] = 0x2000;
        cpu.r[1] = 1;
        cpu.wide(0, 0xf381, 0x8814).unwrap(); // MSR CONTROL, r1: drop privilege
        cpu.wide(0, 0xf3ef, 0x8208).unwrap(); // MRS r2, MSP
        assert_eq!(cpu.r[2], 0);
        cpu.wide(0, 0xf381, 0x8810).unwrap(); // MSR PRIMASK, r1
        cpu.wide(0, 0xf380, 0x8814).unwrap(); // MSR CONTROL, r0
        assert_eq!((cpu.read_sys(16), cpu.read_sys(20)), (0, 1));

        cpu.xpsr |= C | 2; // NMI is privileged, but cannot raise FAULTMASK.
        cpu.it = 0x18;
        cpu.wide(0, 0xf3ef, 0x8203).unwrap(); // MRS r2, xPSR hides T and IT
        assert_eq!(cpu.r[2], C | 2);
        cpu.wide(0, 0xf381, 0x8810).unwrap(); // MSR PRIMASK, r1
        cpu.wide(0, 0xf381, 0x8813).unwrap(); // MSR FAULTMASK, r1
        assert_eq!((cpu.read_sys(16), cpu.read_sys(19)), (1, 0));
        cpu.r[1] = 2;
        cpu.wide(0, 0xf381, 0x8814).unwrap(); // Handler cannot switch to PSP.
        assert_eq!((cpu.read_sys(20) & 2, cpu.r[13]), (0, 0x2000));
    }
}
