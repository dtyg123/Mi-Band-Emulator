//! Thumb 16-bit instructions. The dispatcher has advanced R15 by two bytes
//! and checked the current IT condition, but has not advanced ITSTATE yet.

use super::Cpu;

impl Cpu {
    pub(super) fn narrow(&mut self, pc: u32, op: u16) -> Result<(), i32> {
        let op = u32::from(op);
        let rd = (op & 7) as usize;
        let rn = ((op >> 3) & 7) as usize;
        let rt = ((op >> 8) & 7) as usize;
        let imm8 = op & 0xff;
        let pc4 = pc.wrapping_add(4);
        // Implicit S suffixes disappear in an IT block. CMP, CMN and TST
        // have explicit flag effects and are handled separately below.
        let flags = self.it == 0;
        // A PC write may only finish an IT block. Reject early branches
        // before they can change LR, load registers or advance the stack.
        let can_write_pc = self.it & 7 == 0;

        match op {
            0x0000..=0x17ff => {
                // LSL #0 aliases MOVS; the zero field means 32 for LSR/ASR.
                let kind = op >> 11;
                let imm = (op >> 6) & 31;
                let count = if kind != 0 && imm == 0 { 32 } else { imm };
                self.r[rd] = self.shift(kind, self.r[rn], count, flags);
            }
            0x1800..=0x1fff => {
                // ADD/SUB Rd, Rn, Rm|#imm3
                let field = (op >> 6) & 7;
                let rhs = if op & 0x400 == 0 {
                    self.r[field as usize]
                } else {
                    field
                };
                let sub = op & 0x200 != 0;
                self.r[rd] = self.add_carry(self.r[rn], if sub { !rhs } else { rhs }, sub, flags);
            }
            0x2000..=0x27ff => {
                self.r[rt] = imm8;
                if flags {
                    self.nz(imm8);
                }
            }
            0x2800..=0x2fff => {
                self.add_carry(self.r[rt], !imm8, true, true);
            }
            0x3000..=0x37ff => self.r[rt] = self.add_carry(self.r[rt], imm8, false, flags),
            0x3800..=0x3fff => self.r[rt] = self.add_carry(self.r[rt], !imm8, true, flags),
            0x4000..=0x43ff => self.narrow_alu((op >> 6) & 15, rd, self.r[rn], flags),
            0x4400..=0x47ff => {
                // Only literal loads and ADR align PC to a word boundary.
                let dst = rd | ((op >> 4) & 8) as usize;
                let src = ((op >> 3) & 15) as usize;
                let lhs = if dst == 15 { pc4 } else { self.r[dst] };
                let rhs = if src == 15 { pc4 } else { self.r[src] };
                match op >> 8 {
                    0x44 | 0x46 => {
                        if dst == 15 && !can_write_pc {
                            return Err(10);
                        }
                        let value = if op & 0x200 == 0 {
                            if dst == 15 && src == 15 {
                                return Err(10);
                            }
                            lhs.wrapping_add(rhs)
                        } else {
                            rhs
                        };
                        if dst == 15 {
                            self.branch(value);
                        } else if dst == 13 {
                            self.r[13] = value & !3;
                        } else {
                            self.r[dst] = value;
                        }
                    }
                    0x45 => {
                        if (dst < 8 && src < 8) || dst == 15 || src == 15 {
                            return Err(10);
                        }
                        self.add_carry(lhs, !rhs, true, true);
                    }
                    _ => {
                        // BX/BLX. Read the target before writing LR for BLX LR.
                        let link = op & 0x80 != 0;
                        if !can_write_pc || op & 7 != 0 || (link && src == 15) {
                            return Err(10);
                        }
                        if link {
                            self.r[14] = pc.wrapping_add(2) | 1;
                        }
                        self.branch(rhs);
                    }
                }
            }
            0x4800..=0x4fff => {
                let addr = (pc4 & !3).wrapping_add(imm8 << 2);
                self.r[rt] = self.load(addr, 4)?;
            }
            0x5000..=0x5fff => {
                let rm = ((op >> 6) & 7) as usize;
                let addr = self.r[rn].wrapping_add(self.r[rm]);
                match (op >> 9) & 7 {
                    0 => self.store(addr, 4, self.r[rd])?,
                    1 => self.store(addr, 2, self.r[rd] & 0xffff)?,
                    2 => self.store(addr, 1, self.r[rd] & 0xff)?,
                    3 => self.r[rd] = self.load(addr, 1)? as i8 as u32,
                    4 => self.r[rd] = self.load(addr, 4)?,
                    5 => self.r[rd] = self.load(addr, 2)?,
                    6 => self.r[rd] = self.load(addr, 1)?,
                    _ => self.r[rd] = self.load(addr, 2)? as i16 as u32,
                }
            }
            0x6000..=0x8fff => {
                // Word, byte and halfword offsets are scaled by access size.
                let (bytes, mask) = match op >> 12 {
                    6 => (4, u32::MAX),
                    7 => (1, 0xff),
                    _ => (2, 0xffff),
                };
                let addr = self.r[rn].wrapping_add(((op >> 6) & 31) * bytes);
                if op & 0x800 == 0 {
                    self.store(addr, bytes as usize, self.r[rd] & mask)?;
                } else {
                    self.r[rd] = self.load(addr, bytes as usize)?;
                }
            }
            0x9000..=0x9fff => {
                let addr = self.r[13].wrapping_add(imm8 << 2);
                if op & 0x800 == 0 {
                    self.store(addr, 4, self.r[rt])?;
                } else {
                    self.r[rt] = self.load(addr, 4)?;
                }
            }
            0xa000..=0xafff => {
                let base = if op & 0x800 == 0 {
                    pc4 & !3
                } else {
                    self.r[13]
                };
                self.r[rt] = base.wrapping_add(imm8 << 2);
            }
            0xb000..=0xb0ff => {
                let amount = (op & 0x7f) << 2;
                self.r[13] = if op & 0x80 == 0 {
                    self.r[13].wrapping_add(amount)
                } else {
                    self.r[13].wrapping_sub(amount)
                };
            }
            0xb100..=0xb1ff | 0xb300..=0xb3ff | 0xb900..=0xb9ff | 0xbb00..=0xbbff
                if self.it == 0 =>
            {
                // CBZ/CBNZ: imm6 is split between bit 9 and bits 7:3.
                if (self.r[rd] != 0) == (op & 0x800 != 0) {
                    let offset = ((op >> 3) & 0x40) | ((op >> 2) & 0x3e);
                    self.branch(pc4.wrapping_add(offset));
                }
            }
            0xb200..=0xb2ff => {
                let value = self.r[rn];
                self.r[rd] = match (op >> 6) & 3 {
                    0 => value as i16 as u32,
                    1 => value as i8 as u32,
                    2 => value & 0xffff,
                    _ => value & 0xff,
                };
            }
            0xb400..=0xb5ff | 0xbc00..=0xbdff => {
                // PUSH adds LR, POP adds PC to the low-register list.
                let pop = op & 0x800 != 0;
                if pop && op & 0x100 != 0 && !can_write_pc {
                    return Err(10);
                }
                let extra = if pop { 15 } else { 14 };
                let list = imm8 | (((op >> 8) & 1) << extra);
                self.narrow_multiple(13, list, pop)?;
            }
            0xb661..=0xb663 | 0xb671..=0xb673 if self.it == 0 => {
                // Handler mode is privileged regardless of CONTROL.nPRIV.
                let exception = self.xpsr & 0x1ff;
                if exception == 0 && self.read_sys(20) & 1 != 0 {
                    return Ok(());
                }
                let disable = (op >> 4) & 1;
                if op & 2 != 0 {
                    self.write_sys(16, disable); // PRIMASK
                }
                // Reset, NMI and HardFault cannot raise FAULTMASK.
                if op & 1 != 0 && (disable == 0 || !matches!(exception, 1..=3)) {
                    self.write_sys(19, disable); // FAULTMASK
                }
            }
            0xba00..=0xbaff => {
                let value = self.r[rn];
                self.r[rd] = match (op >> 6) & 3 {
                    0 => value.swap_bytes(),
                    1 => value.swap_bytes().rotate_left(16),
                    2 => return Err(10),
                    _ => (value as u16).swap_bytes() as i16 as u32,
                };
            }
            0xbe00..=0xbeff => self.interrupt(7), // BKPT
            0xbf00..=0xbfff => {
                let mask = op & 15;
                // With a zero mask this is a hint (NOP/YIELD/WFE/WFI/SEV
                // or a reserved hint). There is no scheduler or event latch.
                if mask != 0 {
                    let cond = imm8 >> 4;
                    if self.it != 0 || cond == 15 || (cond == 14 && !mask.is_power_of_two()) {
                        return Err(10);
                    }
                    self.it = imm8 as u8;
                }
            }
            0xc000..=0xcfff => self.narrow_multiple(rt, imm8, op & 0x800 != 0)?,
            0xd000..=0xddff if self.it == 0 => {
                if self.condition((op >> 8) & 15) {
                    let offset = (imm8 as i8 as u32) << 1;
                    self.branch(pc4.wrapping_add(offset));
                }
            }
            0xdf00..=0xdfff => self.interrupt(2), // SVC
            0xe000..=0xe7ff if can_write_pc => {
                // Shift imm11's sign bit to bit 15, then extend imm11:0.
                let offset = ((op << 5) as i16 >> 4) as u32;
                self.branch(pc4.wrapping_add(offset));
            }
            _ => return Err(10), // UDF, unallocated encodings or a wide prefix
        }
        Ok(())
    }

    fn narrow_alu(&mut self, kind: u32, rd: usize, rhs: u32, flags: bool) {
        let lhs = self.r[rd];
        match kind {
            2..=4 => self.r[rd] = self.shift(kind - 2, lhs, rhs & 0xff, flags),
            5 => self.r[rd] = self.add_carry(lhs, rhs, self.carry(), flags), // ADC
            6 => self.r[rd] = self.add_carry(lhs, !rhs, self.carry(), flags), // SBC
            7 => self.r[rd] = self.shift(3, lhs, rhs & 0xff, flags),
            8 => self.nz(lhs & rhs),                                // TST
            9 => self.r[rd] = self.add_carry(0, !rhs, true, flags), // RSB #0
            10 => {
                self.add_carry(lhs, !rhs, true, true); // CMP
            }
            11 => {
                self.add_carry(lhs, rhs, false, true); // CMN
            }
            _ => {
                let value = match kind {
                    0 => lhs & rhs,
                    1 => lhs ^ rhs,
                    12 => lhs | rhs,
                    13 => lhs.wrapping_mul(rhs),
                    14 => lhs & !rhs,
                    15 => !rhs,
                    _ => unreachable!(),
                };
                self.r[rd] = value;
                if flags {
                    self.nz(value);
                }
            }
        }
    }

    // PUSH is the only decrement-before form. All four instructions transfer
    // the lowest register at the lowest address and write back after success.
    fn narrow_multiple(&mut self, base: usize, mut list: u32, load: bool) -> Result<(), i32> {
        if list == 0 {
            return Err(10);
        }
        let bytes = list.count_ones() * 4;
        let push = base == 13 && !load;
        let writeback = !load || list & (1 << base) == 0;
        let mut addr = self.r[base];
        if push {
            addr = addr.wrapping_sub(bytes);
        }
        let start = addr;
        while list != 0 {
            let reg = list.trailing_zeros() as usize;
            list &= list - 1;
            if load {
                let value = self.load(addr, 4)?;
                if reg == 15 {
                    // PC is always last in POP. Commit SP before the branch.
                    self.r[13] = addr.wrapping_add(4);
                    self.branch(value);
                    return Ok(());
                }
                self.r[reg] = value;
            } else {
                self.store(addr, 4, self.r[reg])?;
            }
            addr = addr.wrapping_add(4);
        }
        if writeback {
            self.r[base] = if push { start } else { addr };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Cpu;

    const PC: u32 = 0x1002; // distinguishes PC+4 from Align(PC+4, 4)

    fn run(cpu: &mut Cpu, op: u16) {
        cpu.r[15] = PC + 2;
        cpu.narrow(PC, op).unwrap();
    }

    #[test]
    fn add_sub_carry_borrow_and_signed_overflow() {
        let mut cpu = Cpu::new();
        cpu.r[1] = i32::MAX as u32;
        run(&mut cpu, 0x1c48); // ADDS r0, r1, #1
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0x8000_0000, 9));
        run(&mut cpu, 0x3801); // SUBS r0, #1
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0x7fff_ffff, 3));
        run(&mut cpu, 0x4148); // ADCS r0, r1
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (u32::MAX, 9));
        run(&mut cpu, 0x3001);
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0, 6));
        run(&mut cpu, 0x1a40); // SUBS r0, r0, r1
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0x8000_0001, 8));
        run(&mut cpu, 0x4188); // SBCS r0, r1 with a borrow
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (1, 3));
    }

    #[test]
    fn register_alu_encodings_and_non_writing_comparisons() {
        let mut cpu = Cpu::new();
        let a = 0x8000_0003;
        let expected = [
            1,
            0x8000_0002,
            6,
            0x4000_0001,
            0xc000_0001,
            0x8000_0005,
            0x8000_0002,
            0xc000_0001,
            a,
            u32::MAX,
            a,
            a,
            a,
            a,
            0x8000_0002,
            0xffff_fffe,
        ];
        for (kind, result) in expected.into_iter().enumerate() {
            cpu.r[0] = a;
            cpu.r[1] = 1;
            cpu.xpsr |= 1 << 29;
            run(&mut cpu, 0x4008 | ((kind as u16) << 6));
            assert_eq!(cpu.r[0], result, "ALU opcode {kind}");
        }
        cpu.r[0] = 0x8000_0001;
        cpu.r[1] = 2;
        run(&mut cpu, 0x4348); // MULS r0, r1
        assert_eq!(cpu.r[0], 2);
    }

    #[test]
    fn immediate_and_register_shift_zero_and_word_width() {
        let mut cpu = Cpu::new();
        cpu.r[1] = 0x8000_0001;
        run(&mut cpu, 0x0808); // LSRS r0, r1, #32
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0, 6));
        run(&mut cpu, 0x0008); // MOVS r0, r1 preserves C
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0x8000_0001, 10));
        run(&mut cpu, 0x1008); // ASRS r0, r1, #32
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (u32::MAX, 10));
        cpu.r[1] = 0x100;
        run(&mut cpu, 0x4088); // LSLS r0, r1 uses only the low byte
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (u32::MAX, 10));
        cpu.r[1] = 0x120;
        run(&mut cpu, 0x4088);
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0, 6));
        run(&mut cpu, 0x41c8); // RORS by 32 takes C from bit 31
        assert_eq!((cpu.r[0], cpu.xpsr >> 28), (0, 4));
    }

    #[test]
    fn it_suppresses_implicit_flags_but_keeps_comparisons() {
        let mut cpu = Cpu::new();
        cpu.xpsr = 0x3900_0000;
        run(&mut cpu, 0xbf0c); // ITE EQ; outer dispatch normally advances ITSTATE
        assert_eq!(cpu.it, 0x0c);
        cpu.r[1] = 2;
        for op in [0x2000, 0x3001, 0x3801, 0x0048, 0x4048, 0x4148] {
            run(&mut cpu, op);
            assert_eq!(cpu.xpsr, 0x3900_0000, "op {op:04x}");
            assert_eq!(cpu.it, 0x0c);
        }
        cpu.r[0] = 2;
        run(&mut cpu, 0x2802); // CMP r0, #2
        assert_eq!(cpu.xpsr, 0x6900_0000);
        run(&mut cpu, 0x4208); // TST r0, r1
        assert_eq!(cpu.xpsr, 0x2900_0000);
        run(&mut cpu, 0x42c8); // CMN r0, r1
        assert_eq!(cpu.xpsr, 0x0900_0000);
    }

    #[test]
    fn high_register_pc_reads_and_link_register_alias() {
        let mut cpu = Cpu::new();
        run(&mut cpu, 0x46f8); // MOV r8, pc
        assert_eq!(cpu.r[8], PC + 4);
        run(&mut cpu, 0x44f8); // ADD r8, pc
        assert_eq!(cpu.r[8], 2 * (PC + 4));
        run(&mut cpu, 0xa303); // ADR r3, #12
        assert_eq!(cpu.r[3], 0x1010);
        cpu.r[14] = 0x2041;
        run(&mut cpu, 0x47f0); // BLX lr
        assert_eq!((cpu.r[15], cpu.r[14]), (0x2040, (PC + 2) | 1));
        run(&mut cpu, 0x4770); // BX lr
        assert_eq!(cpu.r[15], PC + 2);
        cpu.r[1] = 0x1235;
        run(&mut cpu, 0x468f); // MOV pc, r1
        assert_eq!(cpu.r[15], 0x1234);
        run(&mut cpu, 0x468d); // MOV sp, r1
        assert_eq!(cpu.r[13], 0x1234);
    }

    #[test]
    fn branch_displacements_and_zero_tests() {
        let mut cpu = Cpu::new();
        cpu.xpsr |= 1 << 30;
        for (op, target) in [
            (0xd080, PC + 4 - 256), // BEQ, most negative displacement
            (0xd17f, PC + 2),       // BNE not taken
            (0xe400, PC + 4 - 2048),
            (0xe3ff, PC + 4 + 2046),
            (0xe7fe, PC),
            (0xb3fa, PC + 4 + 126), // CBZ r2
            (0xbbfa, PC + 2),       // CBNZ r2
        ] {
            run(&mut cpu, op);
            assert_eq!(cpu.r[15], target, "op {op:04x}");
        }
        cpu.r[2] = 1;
        run(&mut cpu, 0xbbfa);
        assert_eq!(cpu.r[15], PC + 4 + 126);
        cpu.r[15] = 0;
        cpu.narrow(0xffff_fffe, 0xe7fe).unwrap();
        assert_eq!(cpu.r[15], 0xffff_fffe);
    }

    #[test]
    fn stack_relative_arithmetic_preserves_flags() {
        let mut cpu = Cpu::new();
        cpu.r[13] = 0x100;
        cpu.xpsr = 0xf900_0000;
        run(&mut cpu, 0xb0ff); // SUB sp, #508
        assert_eq!(cpu.r[13], 0xffff_ff04);
        run(&mut cpu, 0xabff); // ADD r3, sp, #1020
        assert_eq!(cpu.r[3], 0x300);
        run(&mut cpu, 0xb07f);
        assert_eq!((cpu.r[13], cpu.xpsr), (0x100, 0xf900_0000));
    }

    #[test]
    fn register_offset_stores_and_signed_loads() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x1000);
        cpu.r[1] = 0xffff_fffc;
        cpu.r[2] = 0x1108;
        cpu.r[0] = 0x1122_3344;
        run(&mut cpu, 0x5088); // STR r0, [r1, r2]
        cpu.r[0] = 0x5566_8088;
        run(&mut cpu, 0x5288); // STRH
        cpu.r[0] = 0xab81;
        run(&mut cpu, 0x5488); // STRB
        assert_eq!(cpu.load(0x1104, 4).unwrap(), 0x1122_8081);
        for (op, expected) in [
            (0x5688, 0xffff_ff81), // LDRSB
            (0x5888, 0x1122_8081), // LDR
            (0x5a88, 0x8081),      // LDRH
            (0x5c88, 0x81),        // LDRB
            (0x5e88, 0xffff_8081), // LDRSH
        ] {
            run(&mut cpu, op);
            assert_eq!(cpu.r[0], expected, "op {op:04x}");
        }
    }

    #[test]
    fn scaled_immediate_stack_and_literal_addresses() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x1000);
        cpu.r[1] = 0x1100;
        cpu.r[13] = 0x1100;
        for (store, addr, bytes, expected) in [
            (0x67c8, 0x117c, 4, 0xdead_beef),
            (0x77c8, 0x111f, 1, 0xef),
            (0x87c8, 0x113e, 2, 0xbeef),
            (0x90ff, 0x14fc, 4, 0xdead_beef),
        ] {
            cpu.r[0] = 0xdead_beef;
            run(&mut cpu, store);
            assert_eq!(cpu.load(addr, bytes).unwrap(), expected);
            cpu.r[0] = 0;
            run(&mut cpu, store | 0x800);
            assert_eq!(cpu.r[0], expected);
        }
        cpu.store(0x1010, 4, 0x1234_5678).unwrap();
        run(&mut cpu, 0x4b03); // LDR r3, [pc, #12]
        assert_eq!(cpu.r[3], 0x1234_5678);
    }

    #[test]
    fn push_pop_orders_registers_and_branches_on_pc() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x1000);
        cpu.r[13] = 0x1200;
        cpu.r[0] = 10;
        cpu.r[2] = 20;
        cpu.r[14] = 0x4321;
        run(&mut cpu, 0xb505); // PUSH {r0, r2, lr}
        assert_eq!(cpu.r[13], 0x11f4);
        assert_eq!(cpu.load(0x11f4, 4).unwrap(), 10);
        assert_eq!(cpu.load(0x11f8, 4).unwrap(), 20);
        assert_eq!(cpu.load(0x11fc, 4).unwrap(), 0x4321);
        run(&mut cpu, 0xbd0a); // POP {r1, r3, pc}
        assert_eq!((cpu.r[1], cpu.r[3]), (10, 20));
        assert_eq!((cpu.r[13], cpu.r[15]), (0x1200, 0x4320));

        cpu.r[13] = 0x1ffc;
        assert!(cpu.narrow(PC, 0xbd01).is_err()); // PC would be outside RAM
        assert_eq!((cpu.r[13], cpu.r[15]), (0x1ffc, 0x4320));
    }

    #[test]
    fn multiple_load_writeback_depends_on_base_in_list() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x1000);
        cpu.r[0] = 10;
        cpu.r[2] = 20;
        cpu.r[7] = 30;
        cpu.r[4] = 0x1100;
        run(&mut cpu, 0xc485); // STMIA r4!, {r0, r2, r7}
        assert_eq!(cpu.r[4], 0x110c);
        cpu.r[4] = 0x1100;
        run(&mut cpu, 0xcc4a); // LDMIA r4!, {r1, r3, r6}
        assert_eq!((cpu.r[1], cpu.r[3], cpu.r[6]), (10, 20, 30));
        assert_eq!(cpu.r[4], 0x110c);
        cpu.r[4] = 0x1100;
        run(&mut cpu, 0xcc91); // LDMIA r4, {r0, r4, r7}
        assert_eq!((cpu.r[0], cpu.r[4], cpu.r[7]), (10, 20, 30));
    }

    #[test]
    fn sign_extension_and_byte_reversal() {
        let mut cpu = Cpu::new();
        cpu.r[1] = 0x1234_80ef;
        for (op, result) in [
            (0xb208, 0xffff_80ef),
            (0xb248, 0xffff_ffef),
            (0xb288, 0x80ef),
            (0xb2c8, 0xef),
            (0xba08, 0xef80_3412),
            (0xba48, 0x3412_ef80),
            (0xbac8, 0xffff_ef80),
        ] {
            run(&mut cpu, op);
            assert_eq!(cpu.r[0], result, "op {op:04x}");
        }
    }

    #[test]
    fn interrupt_masks_and_hints() {
        let mut cpu = Cpu::new();
        run(&mut cpu, 0xb673); // CPSID if
        assert_eq!((cpu.read_sys(16), cpu.read_sys(19)), (1, 1));
        run(&mut cpu, 0xb662); // CPSIE i
        assert_eq!((cpu.read_sys(16), cpu.read_sys(19)), (0, 1));
        run(&mut cpu, 0xb661); // CPSIE f
        assert_eq!(cpu.read_sys(19), 0);
        cpu.write_sys(20, 1); // Unprivileged Thread mode
        run(&mut cpu, 0xb673);
        assert_eq!((cpu.read_sys(16), cpu.read_sys(19)), (0, 0));
        cpu.xpsr |= 2; // NMI handler
        run(&mut cpu, 0xb673);
        assert_eq!((cpu.read_sys(16), cpu.read_sys(19)), (1, 0));
        for op in [0xbf00, 0xbf10, 0xbf20, 0xbf30, 0xbf40] {
            run(&mut cpu, op);
            assert_eq!(cpu.it, 0);
        }
    }

    #[test]
    fn invalid_encodings_do_not_succeed_silently() {
        let mut cpu = Cpu::new();
        for op in [
            0xb400, 0xbc00, 0xba80, 0xbff8, 0xc000, 0xc800, 0xde00, 0xe800,
        ] {
            assert_eq!(cpu.narrow(PC, op), Err(10), "op {op:04x}");
        }
        run(&mut cpu, 0xbf08);
        for op in [0xbf18, 0xb100, 0xb672, 0xd000] {
            assert_eq!(cpu.narrow(PC, op), Err(10), "op {op:04x}");
        }
        run(&mut cpu, 0xe7fe); // Last slot permits an unconditional branch.
        assert_eq!(cpu.r[15], PC);
        cpu.it = 0x0c;
        for op in [0x4487, 0x4687, 0x4770, 0x47f0, 0xbd01, 0xe7fe] {
            assert_eq!(cpu.narrow(PC, op), Err(10), "op {op:04x}");
        }
        assert_eq!((cpu.r[13], cpu.r[14], cpu.r[15]), (0, 0, PC));
    }
}
