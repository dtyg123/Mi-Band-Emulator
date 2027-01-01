use super::Cpu;

const NZCV: u32 = 0xf000_0000;
const AHP: u32 = 1 << 26;
const DN: u32 = 1 << 25;
const FZ: u32 = 1 << 24;
const IDC: u32 = 1 << 7;
const IXC: u32 = 1 << 4;
const UFC: u32 = 1 << 3;
const OFC: u32 = 1 << 2;
const DZC: u32 = 1 << 1;
const IOC: u32 = 1;
const FPSCR_MASK: u32 = NZCV | AHP | DN | FZ | (3 << 22) | IDC | IXC | UFC | OFC | DZC | IOC;
const SIGN: u32 = 1 << 31;
const QUIET: u32 = 1 << 22;
const DEFAULT_NAN: u32 = 0x7fc0_0000;

impl Cpu {
    pub(super) fn float(&mut self, pc: u32, a: u32, b: u32) -> Result<(), i32> {
        match a >> 8 {
            0xec | 0xed if b & 0xe00 == 0xa00 => return self.fp_transfer(pc, a, b),
            0xee if b & 0x10 != 0 => return self.fp_core(a, b),
            0xee | 0xfe if b & 0xf10 == 0xa00 => (),
            _ => return Err(10),
        }
        // A single register number appends the extension bit to the 4-bit field.
        let sd = (((b >> 12) << 1) | ((a >> 6) & 1)) as usize;
        let sn = (((a & 15) << 1) | ((b >> 7) & 1)) as usize;
        let sm = (((b & 15) << 1) | ((b >> 5) & 1)) as usize;
        let (d, n, m) = (self.s[sd], self.s[sn], self.s[sm]);
        let extended = a & 0x1000 != 0;
        let op = (a >> 4) & 0xb;
        let alt = b & 0x40 != 0;
        let mut fp = Fp(self.fpscr);
        let result = match (extended, op) {
            (true, 0..=3) if !alt => {
                let cond = [0, 6, 10, 12][op as usize]; // EQ, VS, GE, GT
                if self.condition(cond) {
                    n
                } else {
                    m
                }
            }
            (true, 8) => fp.minmax(n, m, alt),
            (false, 0 | 1 | 9 | 10) => {
                let acc = if op & 1 != 0 { d ^ SIGN } else { d };
                if op >= 9 {
                    fp.fused(acc, if alt { n ^ SIGN } else { n }, m)
                } else {
                    // VMLA/VMLS round twice, unlike VFMA/VFMS.
                    let product = fp.multiply(n, m);
                    fp.add(acc, if alt { product ^ SIGN } else { product }, false)
                }
            }
            (false, 2) => fp.multiply(n, m) ^ if alt { SIGN } else { 0 },
            (false, 3) => fp.add(n, m, alt),
            (false, 8) if !alt => fp.divide(n, m),
            (false, 11) if b & 0xe0 == 0 => {
                let imm = ((a & 15) << 4) | (b & 15);
                let exp = if imm & 0x40 == 0 {
                    0x4000_0000
                } else {
                    0x3e00_0000
                };
                ((imm & 0x80) << 24) | exp | ((imm & 0x3f) << 19)
            }
            (_, 11) if alt => fp.unary(extended, a & 15, b & 0x80 != 0, d, m, sm as u32)?,
            _ => return Err(10),
        };
        self.s[sd] = result;
        self.fpscr = fp.0;
        Ok(())
    }

    fn fp_core(&mut self, a: u32, b: u32) -> Result<(), i32> {
        let rt = (b >> 12) as usize;
        if a == 0xeef1 && b & 0xfff == 0xa10 {
            if rt == 15 {
                self.xpsr = (self.xpsr & !NZCV) | (self.fpscr & NZCV);
            } else {
                self.r[rt] = self.fpscr & FPSCR_MASK;
            }
            return Ok(());
        }
        if rt == 15 {
            return Err(10);
        }
        if a == 0xeee1 && b & 0xfff == 0xa10 {
            self.fpscr = self.r[rt] & FPSCR_MASK;
            return Ok(());
        }
        let lane = if a & 0xffe0 == 0xee00 && b & 0xf7f == 0xa10 {
            (b >> 7) & 1 // VMOV Sn, Rt
        } else if a & 0xffc0 == 0xee00 && b & 0xfff == 0xb10 {
            (a >> 5) & 1 // VMOV.32 Dn[index], Rt
        } else {
            return Err(10);
        };
        let sn = (2 * (a & 15) + lane) as usize;
        if a & 0x10 != 0 {
            self.r[rt] = self.s[sn];
        } else {
            self.s[sn] = self.r[rt];
        }
        Ok(())
    }

    fn fp_transfer(&mut self, pc: u32, a: u32, b: u32) -> Result<(), i32> {
        let rn = (a & 15) as usize;
        let vd = (b >> 12) as usize;
        let load = a & 0x10 != 0;
        let double = b & 0x100 != 0;
        // D0..D15 alias pairs of S registers even on the single-precision FPU.
        let first =
            |reg: usize, bit: u32| 2 * reg + ((bit & 1) as usize) * if double { 32 } else { 1 };
        if a & 0xffe0 == 0xec40 && b & 0xd0 == 0x10 {
            let sm = first((b & 15) as usize, b >> 5);
            if sm >= 31 || vd == 15 || rn == 15 || (load && vd == rn) {
                return Err(10);
            }
            if load {
                self.r[vd] = self.s[sm];
                self.r[rn] = self.s[sm + 1];
            } else {
                self.s[sm] = self.r[vd];
                self.s[sm + 1] = self.r[rn];
            }
            return Ok(());
        }

        let sd = first(vd, a >> 6);
        let writeback = a & 0x20 != 0;
        let word_count = (b & 255) as usize;
        let delta = (b & 255) << 2;
        let base = if rn == 15 {
            pc.wrapping_add(4) & !3
        } else {
            self.r[rn]
        };
        let end = if a & 0x80 != 0 {
            base.wrapping_add(delta)
        } else {
            base.wrapping_sub(delta)
        };
        let (mut addr, count) = match a & 0x1a0 {
            0x100 | 0x180 if rn != 15 || load => (end, if double { 2 } else { 1 }), // VLDR/VSTR
            0x080 | 0x0a0 if rn != 15 => (base, word_count), // VLDMIA/VSTMIA, VPOP
            0x120 if rn != 15 => (end, word_count),          // VLDMDB/VSTMDB, VPUSH
            _ => return Err(10),
        };
        if count == 0 || sd + count > 32 || (double && count & 1 != 0) {
            return Err(10);
        }
        self.require_alignment(addr, 4, load)?;
        for i in sd..sd + count {
            if load {
                self.s[i] = self.load(addr, 4)?;
            } else {
                self.store(addr, 4, self.s[i])?;
            }
            addr = addr.wrapping_add(4);
        }
        if writeback {
            self.r[rn] = end;
        }
        Ok(())
    }
}

// FPSCR for one instruction. Raw moves and sign changes bypass arithmetic processing.
struct Fp(u32);

impl Fp {
    fn mode(&self) -> u32 {
        (self.0 >> 22) & 3
    }

    fn input(&mut self, bits: u32) -> f32 {
        let x = f32::from_bits(bits);
        if self.0 & FZ != 0 && x.is_subnormal() {
            self.0 |= IDC;
            f32::from_bits(bits & SIGN)
        } else {
            x
        }
    }

    fn invalid(&mut self) -> u32 {
        self.0 |= IOC;
        DEFAULT_NAN
    }

    fn nan(&mut self, operands: &[f32]) -> u32 {
        // A signaling NaN takes precedence over any quiet NaN.
        let mut nans = operands.iter().filter(|x| x.is_nan()).map(|x| x.to_bits());
        let result = if let Some(s) = nans.clone().find(|v| v & QUIET == 0) {
            self.0 |= IOC;
            s | QUIET
        } else {
            nans.next().unwrap_or(DEFAULT_NAN)
        };
        if self.0 & DN != 0 {
            DEFAULT_NAN
        } else {
            result
        }
    }

    // The host supplies nearest-even. The sign of exact - nearest determines
    // the one-ULP correction for the other three FPSCR rounding directions.
    fn rounded(&mut self, nearest: f32, error: f64) -> u32 {
        if error == 0.0 {
            if nearest.is_subnormal() && self.0 & FZ != 0 {
                self.0 |= UFC;
                return nearest.to_bits() & SIGN;
            }
            return nearest.to_bits();
        }
        let negative = nearest.is_sign_negative();
        let tiny = nearest.abs() < f32::MIN_POSITIVE
            || (nearest.abs() == f32::MIN_POSITIVE && negative != error.is_sign_negative());
        if tiny {
            self.0 |= UFC;
            if self.0 & FZ != 0 {
                return nearest.to_bits() & SIGN;
            }
        }
        self.0 |= IXC;
        let value = match self.mode() {
            1 if error > 0.0 => nearest.next_up(),
            2 if error < 0.0 => nearest.next_down(),
            3 if negative && error > 0.0 => nearest.next_up(),
            3 if !negative && error < 0.0 => nearest.next_down(),
            _ => nearest,
        };
        if nearest.is_infinite() || value.is_infinite() {
            self.0 |= OFC;
        }
        value.to_bits()
    }

    fn sum(&mut self, x: f64, y: f64, nearest: f32) -> u32 {
        if nearest.is_nan() {
            return self.invalid();
        }
        if x.is_infinite() || y.is_infinite() {
            return nearest.to_bits();
        }
        if x == -y && x.is_sign_negative() != y.is_sign_negative() && self.mode() == 2 {
            return SIGN;
        }
        // Subtract from the larger operand first: even a very small addend
        // matters for directed rounding and would disappear in (x + y) - r.
        let (hi, lo) = if x.abs() >= y.abs() { (x, y) } else { (y, x) };
        self.rounded(nearest, (hi - nearest as f64) + lo)
    }

    fn add(&mut self, n: u32, m: u32, subtract: bool) -> u32 {
        let (x, y) = (self.input(n), self.input(m));
        if x.is_nan() || y.is_nan() {
            return self.nan(&[x, y]);
        }
        // VSUB propagates the original NaN operand before applying the sign.
        let y = if subtract { -y } else { y };
        self.sum(x as f64, y as f64, x + y)
    }

    fn multiply(&mut self, n: u32, m: u32) -> u32 {
        let (x, y) = (self.input(n), self.input(m));
        if x.is_nan() || y.is_nan() {
            return self.nan(&[x, y]);
        }
        let value = x * y;
        if value.is_nan() {
            return self.invalid();
        }
        if x.is_infinite() || y.is_infinite() {
            return value.to_bits();
        }
        self.rounded(value, (x as f64) * (y as f64) - value as f64)
    }

    fn fused(&mut self, d: u32, n: u32, m: u32) -> u32 {
        let (acc, x, y) = (self.input(d), self.input(n), self.input(m));
        if (x == 0.0 && y.is_infinite()) || (y == 0.0 && x.is_infinite()) {
            return self.invalid();
        }
        if acc.is_nan() || x.is_nan() || y.is_nan() {
            return self.nan(&[acc, x, y]);
        }
        self.sum((x as f64) * (y as f64), acc as f64, x.mul_add(y, acc))
    }

    fn divide(&mut self, n: u32, m: u32) -> u32 {
        let (x, y) = (self.input(n), self.input(m));
        if x.is_nan() || y.is_nan() {
            return self.nan(&[x, y]);
        }
        let value = x / y;
        if value.is_nan() {
            return self.invalid();
        }
        if x.is_infinite() || y.is_infinite() {
            return value.to_bits();
        }
        if y == 0.0 {
            self.0 |= DZC;
            return value.to_bits();
        }
        let residual = x as f64 - (y as f64) * (value as f64);
        self.rounded(value, if y < 0.0 { -residual } else { residual })
    }

    fn sqrt(&mut self, m: u32) -> u32 {
        let x = self.input(m);
        if x.is_nan() {
            return self.nan(&[x]);
        }
        if x < 0.0 {
            return self.invalid();
        }
        if x.is_infinite() {
            return m;
        }
        let value = x.sqrt();
        self.rounded(value, x as f64 - (value as f64) * (value as f64))
    }

    fn minmax(&mut self, n: u32, m: u32, min: bool) -> u32 {
        let (x, y) = (self.input(n), self.input(m));
        if x.is_nan() && n & QUIET != 0 && !y.is_nan() {
            return y.to_bits();
        }
        if y.is_nan() && m & QUIET != 0 && !x.is_nan() {
            return x.to_bits();
        }
        if x.is_nan() || y.is_nan() {
            return self.nan(&[x, y]);
        }
        // total_cmp distinguishes -0 from +0.
        if x.total_cmp(&y).is_lt() == min {
            x.to_bits()
        } else {
            y.to_bits()
        }
    }

    fn compare(&mut self, d: u32, m: u32, signal: bool) {
        let (x, y) = (self.input(d), self.input(m));
        let flags = if x.is_nan() || y.is_nan() {
            if signal || (x.is_nan() && d & QUIET == 0) || (y.is_nan() && m & QUIET == 0) {
                self.0 |= IOC;
            }
            3
        } else if x < y {
            8
        } else if x == y {
            6
        } else {
            2
        };
        self.0 = (self.0 & !NZCV) | (flags << 28);
    }

    fn unary(
        &mut self,
        extended: bool,
        op: u32,
        bit7: bool,
        d: u32,
        m: u32,
        imm5: u32,
    ) -> Result<u32, i32> {
        if extended {
            // VRINT{A,N,P,M} and VCVT{A,N,P,M} carry their rounding mode.
            let mode = [4, 0, 1, 2][(op & 3) as usize];
            return match op {
                8..=11 if !bit7 => Ok(self.integral(m, mode, false)),
                12..=15 => {
                    let x = self.input(m);
                    Ok(self.integer(x as f64, bit7, 32, mode))
                }
                _ => Err(10),
            };
        }
        Ok(match op {
            0 => {
                if bit7 {
                    m & !SIGN
                } else {
                    m
                }
            } // VABS/VMOV
            1 => {
                if bit7 {
                    self.sqrt(m)
                } else {
                    m ^ SIGN
                }
            }
            2 => self.expand_half((m >> if bit7 { 16 } else { 0 }) & 0xffff),
            3 => {
                let half = self.narrow_half(m);
                if bit7 {
                    (d & 0xffff) | (half << 16)
                } else {
                    (d & 0xffff_0000) | half
                }
            }
            4 | 5 if op == 4 || imm5 == 0 => {
                self.compare(d, if op == 4 { m } else { 0 }, bit7);
                d
            }
            6 => self.integral(m, if bit7 { 3 } else { self.mode() }, false),
            7 if !bit7 => self.integral(m, self.mode(), true),
            8 => {
                let x = if bit7 { m as i32 as f64 } else { m as f64 };
                self.rounded(x as f32, x - (x as f32) as f64)
            }
            12 | 13 => {
                let x = self.input(m);
                self.integer(x as f64, op == 13, 32, if bit7 { 3 } else { self.mode() })
            }
            10 | 11 | 14 | 15 => {
                // Fixed-point VCVT reuses the destination as its source.
                let width = if bit7 { 32 } else { 16 };
                if imm5 > width {
                    return Err(10);
                }
                let scale = (1u64 << (width - imm5)) as f64;
                let signed = op & 1 == 0;
                if op >= 14 {
                    let x = self.input(d);
                    self.integer((x as f64) * scale, signed, width, 3)
                } else {
                    let raw = match (signed, width) {
                        (true, 16) => d as i16 as f64,
                        (false, 16) => d as u16 as f64,
                        (true, _) => d as i32 as f64,
                        _ => d as f64,
                    };
                    let x = raw / scale;
                    let value = x as f32;
                    if value as f64 != x {
                        self.0 |= IXC;
                    }
                    value.to_bits()
                }
            }
            _ => return Err(10),
        })
    }

    fn round(x: f64, mode: u32) -> f64 {
        match mode {
            0 => x.round_ties_even(),
            1 => x.ceil(),
            2 => x.floor(),
            3 => x.trunc(),
            _ => x.round(), // ties away from zero
        }
    }

    fn integral(&mut self, m: u32, mode: u32, exact: bool) -> u32 {
        let x = self.input(m);
        if x.is_nan() {
            return self.nan(&[x]);
        }
        let value = Self::round(x as f64, mode) as f32;
        if exact && value != x {
            self.0 |= IXC;
        }
        value.to_bits()
    }

    fn integer(&mut self, x: f64, signed: bool, width: u32, mode: u32) -> u32 {
        if x.is_nan() {
            self.0 |= IOC;
            return 0;
        }
        let limit = 1i64 << (width - u32::from(signed));
        let min = if signed { -limit } else { 0 } as f64;
        let max = (limit - 1) as f64;
        let rounded = Self::round(x, mode);
        if rounded < min || rounded > max {
            self.0 |= IOC;
        } else if rounded != x {
            self.0 |= IXC;
        }
        rounded.clamp(min, max) as i64 as u32
    }

    fn expand_half(&mut self, bits: u32) -> u32 {
        let sign = (bits & 0x8000) << 16;
        let exp = (bits >> 10) & 31;
        let frac = bits & 0x3ff;
        if exp == 0 {
            return sign | ((frac as f32) / 16_777_216.0).to_bits();
        }
        if exp == 31 && self.0 & AHP == 0 {
            let value = sign | 0x7f80_0000 | (frac << 13);
            if frac != 0 {
                return self.nan(&[f32::from_bits(value)]);
            }
            return value;
        }
        sign | ((exp + 112) << 23) | (frac << 13)
    }

    fn narrow_half(&mut self, bits: u32) -> u32 {
        let x = self.input(bits);
        let sign = (bits >> 16) & 0x8000;
        let alternative = self.0 & AHP != 0;
        if !x.is_finite() {
            if alternative {
                self.0 |= IOC;
                return sign | if x.is_nan() { 0 } else { 0x7fff };
            }
            if x.is_nan() {
                let nan = self.nan(&[x]);
                return ((nan >> 16) & 0x8000) | 0x7c00 | ((nan >> 13) & 0x3ff);
            }
            return sign | 0x7c00;
        }
        // Subnormals use the same step, 2^-24, as the first normal bin.
        let exponent = (((bits >> 23) & 255) as i32 - 127).max(-14);
        let step = f64::from_bits(((exponent - 10 + 1023) as u64) << 52);
        let scaled = x as f64 / step;
        let rounded = Self::round(scaled, self.mode());
        let magnitude = ((exponent + 14) as u32) * 1024 + rounded.abs() as u32;
        if alternative && magnitude >= 0x8000 {
            self.0 |= IOC;
            return sign | 0x7fff;
        }
        if !alternative && magnitude >= 0x7c00 {
            self.0 |= OFC | IXC;
            let infinity = match self.mode() {
                1 => sign == 0,
                2 => sign != 0,
                3 => false,
                _ => true,
            };
            return sign | if infinity { 0x7c00 } else { 0x7bff };
        }
        if rounded != scaled {
            self.0 |= IXC;
            if scaled.abs() < 1024.0 {
                self.0 |= UFC;
            }
        }
        sign | magnitude
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_transfers_only_nzcv() {
        let mut cpu = Cpu::new();
        cpu.s[1] = (-2.0f32).to_bits();
        cpu.xpsr = 0x7100_0007;
        cpu.float(0, 0xeef5, 0x0a40).unwrap(); // vcmp.f32 s1,#0
        cpu.float(0, 0xeef1, 0xfa10).unwrap(); // vmrs apsr_nzcv,fpscr
        assert_eq!(cpu.xpsr, 0x8100_0007);
    }

    #[test]
    fn fused_multiply_add_rounds_once() {
        let mut cpu = Cpu::new();
        cpu.s[0] = (-1.0f32).to_bits();
        cpu.s[2] = 0x3f80_0001;
        cpu.s[4] = 0x3f7f_fffe;
        cpu.float(0, 0xeea1, 0x0a02).unwrap();
        assert_eq!(cpu.s[0], 0xa880_0000); // -(2^-23)^2
        cpu.s[0] = (-1.0f32).to_bits();
        cpu.float(0, 0xee01, 0x0a02).unwrap();
        assert_eq!(cpu.s[0], 0);
        assert_ne!(cpu.fpscr & IXC, 0);
    }

    #[test]
    fn directed_rounding_preserves_tiny_addend() {
        let mut fp = Fp(1 << 22);
        assert_eq!(fp.add(0x3f80_0000, 1, false), 0x3f80_0001);
        assert_ne!(fp.0 & IXC, 0);
        fp.0 = FZ;
        assert_eq!(fp.add(0x3f80_0000, 1, false), 0x3f80_0000);
        assert_eq!(fp.0, FZ | IDC);
    }

    #[test]
    fn fpscr_and_nan_propagation() {
        let mut cpu = Cpu::new();
        cpu.r[0] = u32::MAX;
        cpu.float(0, 0xeee1, 0x0a10).unwrap(); // VMSR FPSCR,r0
        cpu.float(0, 0xeef1, 0x1a10).unwrap(); // VMRS r1,FPSCR
        assert_eq!(cpu.r[1], 0xf7c0_009f);
        cpu.fpscr = 0;
        cpu.s[2] = 1.0f32.to_bits();
        cpu.s[4] = 0x7f80_0012;
        cpu.float(0, 0xee31, 0x0a42).unwrap(); // VSUB.F32 s0,s2,s4
        assert_eq!((cpu.s[0], cpu.fpscr), (0x7fc0_0012, IOC));
    }

    #[test]
    fn fp_stack_uses_pairs_of_words() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 4096);
        cpu.r[13] = 0x1ffe;
        assert_eq!(cpu.float(0, 0xed2d, 0x8b04), Err(17));
        assert_eq!(cpu.r[13], 0x1ffe);
        cpu.r[13] = 0x1ffc;
        cpu.s[16..20].copy_from_slice(&[1, 2, 3, 4]);
        cpu.float(0, 0xed2d, 0x8b04).unwrap(); // VPUSH {d8-d9}
        assert_eq!(cpu.r[13], 0x1fec);
        cpu.float(0, 0xecbd, 0x0a04).unwrap(); // VPOP {s0-s3}
        assert_eq!(cpu.r[13], 0x1ffc);
        assert_eq!(&cpu.s[..4], &[1, 2, 3, 4]);
    }
}
