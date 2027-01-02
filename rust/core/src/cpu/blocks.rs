//! Per-board Thumb block dispatcher. Lower common operations to small, portable
//! records; the full decoders still own complex instructions. Nothing in the
//! cache is a host code address, data pointer, register value or device result.
use super::Cpu;

#[cfg(test)]
mod tests;

const SLOTS: usize = 8192;
const LENGTH: usize = 16;
// Preserve the board's existing time base even when a page, a hook, or the
// end of a cache entry splits one straight-line run into several fragments.
const STRAIGHT_LINE: usize = 64;

#[derive(Clone, Copy, Default)]
enum Kind {
    #[default]
    Narrow,
    Wide,
    Transfer,
    Float,
    Set,
    Move,
    Compare,
    CompareReg,
    Add,
    Sub,
    StackAddress,
    StackAdjust,
    Load,
    Store,
    Literal,
    Conditional,
    Jump,
    WideJump,
    Zero,
}

#[derive(Clone, Copy, Default)]
struct Op {
    bits: u32,
    kind: Kind,
    dst: u8,
    src: u8,
    arg: u8,
}

impl Op {
    fn decode(bits: u32) -> Self {
        use Kind::*;
        let rd = (bits & 7) as u8;
        let rn = ((bits >> 3) & 7) as u8;
        let rt = ((bits >> 8) & 7) as u8;
        let byte = bits as u8;
        let (kind, dst, src, arg) = match bits {
            0x2000..=0x27ff => (Set, rt, 0, byte),
            0x2800..=0x2fff => (Compare, rt, 0, byte),
            0x3000..=0x37ff => (Add, rt, rt, byte),
            0x3800..=0x3fff => (Sub, rt, rt, byte),
            0x1c00..=0x1dff => (Add, rd, rn, ((bits >> 6) & 7) as u8),
            0x1e00..=0x1fff => (Sub, rd, rn, ((bits >> 6) & 7) as u8),
            0x4280..=0x42bf => (CompareReg, rd, rn, 0),
            0x4600..=0x46ff => {
                let d = rd | ((bits >> 4) & 8) as u8;
                let s = ((bits >> 3) & 15) as u8;
                if d == 13 || d == 15 || s == 15 {
                    (Narrow, 0, 0, 0)
                } else {
                    (Move, d, s, 0)
                }
            }
            0x4800..=0x4fff => (Literal, rt, 0, byte),
            0x6000..=0x8fff => {
                let k = if bits & 0x800 == 0 { Store } else { Load };
                let size = match bits >> 12 {
                    6 => 4,
                    7 => 1,
                    _ => 2,
                };
                (k, rd, rn, ((bits >> 6) & 31) as u8 * size)
            }
            0x9000..=0x9fff => (if bits & 0x800 == 0 { Store } else { Load }, rt, 13, byte),
            0xa800..=0xafff => (StackAddress, rt, 13, byte),
            0xb000..=0xb0ff => (StackAdjust, 13, 13, byte),
            0xb100..=0xbbff if bits & 0xf500 == 0xb100 => {
                (Zero, rd, 0, (((bits >> 3) & 64) | ((bits >> 2) & 62)) as u8)
            }
            0xd000..=0xddff => (Conditional, ((bits >> 8) & 15) as u8, 0, byte),
            0xe000..=0xe7ff => (Jump, 0, 0, 0),
            0..=0xffff => (Narrow, 0, 0, 0),
            // B.W and BL encode a signed 24-bit displacement in halfwords.
            // Store it in the three operand bytes, retaining the original word
            // for live code validation and diagnostics.
            _ if bits & 0xf800_9000 == 0xf000_9000 => {
                let sign = (bits >> 26) & 1;
                let i1 = 1 ^ sign ^ ((bits >> 13) & 1);
                let i2 = 1 ^ sign ^ ((bits >> 11) & 1);
                let disp = (sign << 23) | (i1 << 22) | (i2 << 21)
                    | (((bits >> 16) & 0x3ff) << 11) | (bits & 0x7ff);
                let [lo, mid, hi, _] = disp.to_le_bytes();
                (WideJump, lo, mid, hi)
            }
            _ => {
                let k = match bits >> 16 {
                    0xe800..=0xe9ff | 0xf800..=0xf9ff => Transfer,
                    0xec00..=0xefff | 0xfc00..=0xffff => Float,
                    _ => Wide,
                };
                (k, 0, 0, 0)
            }
        };
        Self {
            bits,
            kind,
            dst,
            src,
            arg,
        }
    }

    #[inline(always)]
    fn apply(self, cpu: &mut Cpu, pc: u32) -> Result<(), i32> {
        use Kind::*;
        let d = self.dst as usize;
        let s = self.src as usize;
        let imm = u32::from(self.arg);
        let bits = self.bits;
        cpu.instruction = bits;
        match self.kind {
            Narrow => return cpu.narrow(pc, bits as u16),
            Wide => return cpu.wide(pc, bits >> 16, bits & 0xffff),
            Transfer => return cpu.transfer(pc, bits >> 16, bits & 0xffff),
            Float => return cpu.float(pc, bits >> 16, bits & 0xffff),
            Set => {
                cpu.r[d] = imm;
                cpu.nz(imm);
            }
            Move => cpu.r[d] = cpu.r[s],
            Compare => {
                cpu.add_carry(cpu.r[d], !imm, true, true);
            }
            CompareReg => {
                cpu.add_carry(cpu.r[d], !cpu.r[s], true, true);
            }
            Add => cpu.r[d] = cpu.add_carry(cpu.r[s], imm, false, true),
            Sub => cpu.r[d] = cpu.add_carry(cpu.r[s], !imm, true, true),
            StackAddress => cpu.r[d] = cpu.r[13].wrapping_add(imm << 2),
            StackAdjust => {
                let delta = (imm & 0x7f) << 2;
                cpu.r[13] = if imm & 0x80 == 0 {
                    cpu.r[13].wrapping_add(delta)
                } else {
                    cpu.r[13].wrapping_sub(delta)
                };
            }
            Literal => cpu.r[d] = cpu.load((pc.wrapping_add(4) & !3).wrapping_add(imm << 2), 4)?,
            Load | Store => {
                let (width, offset, mask) = match bits >> 12 {
                    7 => (1, imm, 255),
                    8 => (2, imm, 65535),
                    9 => (4, imm << 2, u32::MAX),
                    _ => (4, imm, u32::MAX),
                };
                let addr = cpu.r[s].wrapping_add(offset);
                if matches!(self.kind, Load) {
                    cpu.r[d] = cpu.load(addr, width)?;
                } else {
                    cpu.store(addr, width, cpu.r[d] & mask)?;
                }
            }
            Conditional => {
                if cpu.condition(d as u32) {
                    cpu.branch(pc.wrapping_add(4).wrapping_add((imm as i8 as u32) << 1));
                }
            }
            Jump => cpu.branch(
                pc.wrapping_add(4)
                    .wrapping_add(((bits << 5) as i16 >> 4) as u32),
            ),
            WideJump => {
                let base = pc.wrapping_add(4);
                if bits & 0x4000 != 0 {
                    cpu.r[14] = base | 1;
                }
                let disp = i32::from_le_bytes([0, self.dst, self.src, self.arg]) >> 7;
                cpu.branch(base.wrapping_add_signed(disp));
            }
            Zero => {
                if (cpu.r[d] != 0) == (bits & 0x800 != 0) {
                    cpu.branch(pc.wrapping_add(4 + imm));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Block {
    epoch: u64,
    start: u32,
    flash_page: u16,
    len: u8,
    ops: [Op; LENGTH],
}

impl Block {
    #[cold]
    fn translate(&mut self, cpu: &Cpu, start: u32) {
        self.start = start;
        // Mappings invalidate the dispatcher. A cached physical page number
        // remains valid until then, including for aliased NOR windows.
        // Use live word checks for any page too large for this compact index.
        self.epoch = if let Some(index) = cpu.bus.flash_page(start).and_then(|p| u16::try_from(p).ok()) {
            self.flash_page = index;
            cpu.bus.flash_epoch(usize::from(index)).get()
        } else {
            0
        };
        self.len = 0;
        let mut pc = start;
        let hooks = cpu.flags[start as usize >> 12] & 1 != 0;
        for slot in &mut self.ops {
            if pc >> 12 != start >> 12 || (hooks && cpu.code.contains_key(&pc)) {
                break;
            }
            let Some(bits) = cpu.bus.code_word(pc) else {
                break;
            };
            *slot = Op::decode(bits);
            self.len += 1;
            // End lookahead at common control transfers. All other PC writes
            // and changes to IT state are also checked at retirement.
            if matches!(bits, 0x4700..=0x47ff | 0xbd00..=0xbfff | 0xd000..=0xe7ff)
                || matches!(slot.kind, Kind::Zero)
                || bits & 0xf800_8000 == 0xf000_8000
            {
                break;
            }
            pc = pc.wrapping_add(if bits > 0xffff { 4 } else { 2 });
        }
    }
}

#[derive(Default)]
pub(super) struct Dispatcher {
    slots: Box<[Block]>,
    populated: bool,
}

impl Dispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn release(&mut self) {
        self.slots = Box::default();
        self.populated = false;
    }

    pub fn invalidate(&mut self) {
        // Board setup installs many mappings and hooks before the first slice.
        if !std::mem::take(&mut self.populated) || self.slots.is_empty() {
            return;
        }
        for slot in &mut self.slots {
            slot.start = 0;
        }
    }

    pub fn execute(&mut self, cpu: &mut Cpu, count: usize, mut budget: usize) -> Result<(), i32> {
        if self.slots.is_empty() {
            self.slots = vec![Block::default(); SLOTS].into_boxed_slice();
        }
        self.populated = true;
        let bus = cpu.bus.clone();
        let mut left = if count == 0 { usize::MAX } else { count };
        let mut sequential = 0;
        while left != 0 && !cpu.bus.stop.get() && cpu.r[15] != 0 {
            if cpu.new_block || sequential == STRAIGHT_LINE {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                sequential = 0;
                cpu.new_block = false;
            }
            let start = cpu.r[15];
            let index = ((start >> 1) ^ (start >> 14)) as usize & (SLOTS - 1);
            let slot = &mut self.slots[index];
            if cpu.it != 0 || left == 1 {
                left -= 1;
                sequential += 1;
                cpu.single(start)?;
                continue;
            }
            if slot.start != start {
                slot.translate(cpu, start);
            }
            if slot.len == 0 {
                left -= 1;
                sequential += 1;
                cpu.single(start)?;
                continue;
            }
            let limit = (slot.len as usize)
                .min(left)
                .min(STRAIGHT_LINE - sequential);
            // Translation never crosses a page. Resolve the cell once, but
            // read it after every op so even a store via an alias is visible.
            let epoch = (slot.epoch != 0).then(|| bus.flash_epoch(slot.flash_page as usize));
            let mut retired = 0;
            for &op in &slot.ops[..limit] {
                let pc = cpu.r[15];
                let valid = if let Some(epoch) = epoch {
                    epoch.get() == slot.epoch
                } else {
                    bus.code_word(pc) == Some(op.bits)
                };
                if !valid {
                    slot.start = 0;
                    break;
                }
                let next = pc.wrapping_add(if op.bits > 0xffff { 4 } else { 2 });
                cpu.r[15] = next;
                if let Err(err) = op.apply(cpu, pc) {
                    cpu.r[15] = pc;
                    return Err(err);
                }
                retired += 1;
                if cpu.new_block || cpu.r[15] != next || cpu.it != 0 || cpu.bus.stop.get() {
                    break;
                }
            }
            left -= retired;
            sequential += retired;
        }
        Ok(())
    }
}
