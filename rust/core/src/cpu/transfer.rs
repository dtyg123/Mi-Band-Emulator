use super::Cpu;

impl Cpu {
    // Multiple, doubleword, exclusive and FP transfers require alignment even
    // when normal single loads/stores and TBH allow unaligned Normal memory.
    #[inline]
    pub(super) fn require_alignment(&self, addr: u32, size: usize, load: bool) -> Result<(), i32> {
        if addr & (size as u32 - 1) != 0 {
            self.fault.set(Some(addr));
            return Err(if load { 16 } else { 17 }); // unaligned read / write
        }
        Ok(())
    }

    pub(super) fn transfer(&mut self, pc: u32, a: u32, b: u32) -> Result<(), i32> {
        let rn = (a & 15) as usize;
        let rt = (b >> 12) as usize;
        let load = a & 0x10 != 0;
        let next = pc.wrapping_add(4);
        let base = if rn == 15 { next & !3 } else { self.r[rn] };
        match a & 0xfff0 {
            0xf800..=0xf9f0 => self.transfer_single(a, b, base),
            0xe880..=0xe8b0 | 0xe900..=0xe930 => self.transfer_multiple(a, b),
            0xe8d0 if b & 0xffe0 == 0xf000 => {
                // TBB/TBH use the byte immediately after the instruction as PC.
                let rm = (b & 15) as usize;
                if rm == 15 {
                    return Err(10);
                }
                let table = if rn == 15 { next } else { base };
                let shift = (b >> 4) & 1;
                let addr = table.wrapping_add(self.r[rm] << shift);
                let offset = self.load(addr, 1 << shift)?;
                self.branch(next.wrapping_add(offset << 1));
                Ok(())
            }
            0xe840 | 0xe850 | 0xe8c0 | 0xe8d0 => self.transfer_exclusive(a, b),
            0xe860 | 0xe870 | 0xe8e0 | 0xe8f0 | 0xe940..=0xe970 | 0xe9c0..=0xe9f0 => {
                // LDRD/STRD: the two transfer registers need not be consecutive.
                let rt2 = ((b >> 8) & 15) as usize;
                let writeback = a & 0x20 != 0;
                if rt == 15
                    || rt2 == 15
                    || (load && rt == rt2)
                    || (rn == 15 && (!load || writeback))
                    || (writeback && (rn == rt || rn == rt2))
                {
                    return Err(10);
                }
                let offset = (b & 255) << 2;
                let end = if a & 0x80 != 0 {
                    base.wrapping_add(offset)
                } else {
                    base.wrapping_sub(offset)
                };
                let addr = if a & 0x100 != 0 { end } else { base };
                self.require_alignment(addr, 4, load)?;
                if load {
                    self.r[rt] = self.load(addr, 4)?;
                    self.r[rt2] = self.load(addr.wrapping_add(4), 4)?;
                } else {
                    self.store(addr, 4, self.r[rt])?;
                    self.store(addr.wrapping_add(4), 4, self.r[rt2])?;
                }
                if writeback {
                    self.r[rn] = end;
                }
                Ok(())
            }
            _ => Err(10),
        }
    }

    fn transfer_single(&mut self, a: u32, b: u32, base: u32) -> Result<(), i32> {
        let rn = (a & 15) as usize;
        let rt = (b >> 12) as usize;
        let load = a & 0x10 != 0;
        let signed = a & 0x100 != 0;
        let size = 1 << ((a >> 5) & 3);
        if size > 4 || (signed && (!load || size == 4)) || (!load && (rn == 15 || rt == 15)) {
            return Err(10);
        }

        let mut writeback = None;
        let addr = if a & 0x80 != 0 {
            base.wrapping_add(b & 0xfff)
        } else if rn == 15 {
            base.wrapping_sub(b & 0xfff)
        } else if b & 0x800 != 0 {
            // P/U/W also encode the unprivileged positive-offset *T forms.
            let pre = b & 0x400 != 0;
            let offset = b & 255;
            let end = if b & 0x200 != 0 {
                base.wrapping_add(offset)
            } else {
                base.wrapping_sub(offset)
            };
            if b & 0x100 != 0 {
                if rn == rt {
                    return Err(10);
                }
                writeback = Some(end);
            } else if !pre {
                return Err(10);
            }
            if pre {
                end
            } else {
                base
            }
        } else if b & 0xfc0 == 0 && b & 15 != 15 {
            base.wrapping_add(self.r[(b & 15) as usize] << ((b >> 4) & 3))
        } else {
            return Err(10);
        };
        if rt == 15 && size != 4 {
            // PLD, PLDW and PLI are hints; even an MMIO read would be observable.
            return if writeback.is_none() { Ok(()) } else { Err(10) };
        }
        if load {
            if rt == 15 {
                self.require_alignment(addr, 4, true)?;
            }
            let data = self.load(addr, size)?;
            if let Some(end) = writeback {
                self.r[rn] = end;
            }
            if rt == 15 {
                self.branch(data);
            } else {
                self.r[rt] = match (signed, size) {
                    (true, 1) => data as i8 as u32,
                    (true, 2) => data as i16 as u32,
                    _ => data,
                };
            }
        } else {
            self.store(addr, size, self.r[rt])?;
            if let Some(end) = writeback {
                self.r[rn] = end;
            }
        }
        Ok(())
    }

    fn transfer_multiple(&mut self, a: u32, list: u32) -> Result<(), i32> {
        let rn = (a & 15) as usize;
        let load = a & 0x10 != 0;
        let writeback = a & 0x20 != 0;
        let count = list.count_ones();
        if rn == 15
            || count < 2
            || list & 0x2000 != 0
            || list & 0xc000 == 0xc000
            || (!load && list & 0x8000 != 0)
            || (writeback && list & (1 << rn) != 0)
        {
            return Err(10);
        }
        let base = self.r[rn];
        let (start, end) = if a & 0x100 == 0 {
            (base, base.wrapping_add(4 * count)) // IA, including POP
        } else {
            let start = base.wrapping_sub(4 * count); // DB, including PUSH
            (start, start)
        };
        self.require_alignment(start, 4, load)?;
        let mut addr = start;
        let mut regs = list;
        let mut target = None;
        while regs != 0 {
            let i = regs.trailing_zeros() as usize;
            regs &= regs - 1;
            if load {
                let value = self.load(addr, 4)?;
                if i == 15 {
                    target = Some(value);
                } else {
                    self.r[i] = value;
                }
            } else {
                self.store(addr, 4, self.r[i])?;
            }
            addr = addr.wrapping_add(4);
        }
        if writeback {
            self.r[rn] = end;
        }
        if let Some(pc) = target {
            self.branch(pc);
        }
        Ok(())
    }

    fn transfer_exclusive(&mut self, a: u32, b: u32) -> Result<(), i32> {
        let rn = (a & 15) as usize;
        let rt = (b >> 12) as usize;
        let load = a & 0x10 != 0;
        if rn == 15 || rt == 15 {
            return Err(10);
        }
        let base = self.r[rn];
        let (addr, size, rd, exclusive) = if a & 0x80 == 0 {
            // Word LDREX/STREX have an immediate scaled by four.
            (base.wrapping_add((b & 255) << 2), 4, (b >> 8) & 15, true)
        } else {
            // LDREXB/H, STREXB/H and acquire/release LDA[EX], STL[EX].
            let op = (b >> 4) & 15;
            if b & 0xf00 != 0xf00 || !matches!(op, 4 | 5 | 8..=10 | 12..=14) {
                return Err(10);
            }
            (base, 1 << (op & 3), b & 15, op & 4 != 0)
        };
        let rd = rd as usize;
        if (load || !exclusive) && rd != 15
            || (!load && exclusive && (rd == 15 || rd == rn || rd == rt))
        {
            return Err(10);
        }
        self.require_alignment(addr, size, load)?;
        if load {
            self.r[rt] = self.load(addr, size)?;
            if exclusive {
                self.exclusive = Some(addr);
            }
        } else if !exclusive {
            self.store(addr, size, self.r[rt])?;
        } else {
            let success = self.exclusive.take() == Some(addr);
            if success {
                self.store(addr, size, self.r[rt])?;
            }
            self.r[rd] = u32::from(!success);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Cpu;

    #[test]
    fn alignment_depends_on_transfer_kind() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x2000);
        cpu.r[1] = 0x1fff;
        cpu.r[2] = 0x1234_80ff;
        cpu.transfer(0, 0xf8c1, 0x2000).unwrap(); // unaligned STR across pages
        cpu.transfer(0, 0xf9b1, 0x3000).unwrap(); // LDRSH
        assert_eq!(cpu.r[3], 0xffff_80ff);
        assert_eq!(cpu.transfer(0, 0xe8b1, 0x000c), Err(16)); // LDMIA!
        assert_eq!(cpu.transfer(0, 0xe9c1, 0x2300), Err(17)); // STRD
        assert_eq!(cpu.transfer(0, 0xe8d1, 0x2f5f), Err(16)); // LDREXH
        assert_eq!(cpu.r[1], 0x1fff);
        assert_eq!(cpu.exclusive, None);
        cpu.r[1] = 0x1004; // doubleword transfers need only word alignment
        cpu.transfer(0, 0xe9c1, 0x2300).unwrap();
        cpu.transfer(0, 0xe8f1, 0x4502).unwrap(); // LDRD r4,r5,[r1],#8
        assert_eq!((cpu.r[4], cpu.r[5], cpu.r[1]), (cpu.r[2], cpu.r[3], 0x100c));
    }

    #[test]
    fn stack_and_table_branches_use_the_correct_pc() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 4096);
        cpu.r[13] = 0x2000;
        cpu.r[14] = 0x1235;
        cpu.r[8] = 0x42;
        cpu.transfer(0, 0xe92d, 0x4100).unwrap(); // PUSH.W {r8,lr}
        assert_eq!(cpu.r[13], 0x1ff8);
        cpu.r[8] = 0;
        cpu.transfer(0, 0xe8bd, 0x8100).unwrap(); // POP.W {r8,pc}
        assert_eq!((cpu.r[8], cpu.r[13], cpu.r[15]), (0x42, 0x2000, 0x1234));
        cpu.r[2] = 3;
        cpu.store(0x1009, 1, 0x80).unwrap();
        cpu.transfer(0x1002, 0xe8df, 0xf002).unwrap(); // TBB [pc,r2]
        assert_eq!(cpu.r[15], 0x1106);
        cpu.r[1] = 0x1011;
        cpu.store(0x1017, 2, 0x807f).unwrap();
        cpu.transfer(0x1002, 0xe8d1, 0xf012).unwrap(); // TBH [r1,r2,LSL #1]
        assert_eq!(cpu.r[15], 0x11104);
    }

    #[test]
    fn failed_strex_consumes_reservation_without_storing() {
        let mut cpu = Cpu::new();
        cpu.r[1] = 0x2000_0000;
        cpu.exclusive = Some(cpu.r[1]);
        cpu.transfer(0, 0xe841, 0x2301).unwrap(); // strex r3,r2,[r1,#4]
        assert_eq!(cpu.r[3], 1);
        assert_eq!(cpu.exclusive, None);
    }
}
