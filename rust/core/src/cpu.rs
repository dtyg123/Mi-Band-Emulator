//! Thumb interpreter for the M-profile cores used by the two virtual boards.
//! The board can change the saved register file during a device callback. The
//! interpreter owns the live registers and only synchronizes at those boundaries.
mod bus;
mod float;
mod narrow;
mod transfer;
mod wide;

use bus::Bus;
use std::{cell::Cell, ffi::c_void, ptr, rc::Rc};

pub(crate) mod reg {
    pub const R0: i32 = 0;
    pub const R1: i32 = 1;
    pub const R2: i32 = 2;
    pub const R3: i32 = 3;
    pub const R4: i32 = 4;
    pub const R5: i32 = 5;
    pub const R6: i32 = 6;
    pub const R7: i32 = 7;
    pub const R8: i32 = 8;
    pub const R9: i32 = 9;
    pub const R10: i32 = 10;
    pub const R11: i32 = 11;
    pub const R12: i32 = 12;
    pub const SP: i32 = 13;
    pub const LR: i32 = 14;
    pub const PC: i32 = 15;
    pub const XPSR: i32 = 16;
    pub const FPSCR: i32 = 17;
    pub const PRIMASK: i32 = 18;
    pub const BASEPRI: i32 = 19;
    pub const IPSR: i32 = 20;
    pub const S0: i32 = 21;
    pub const S1: i32 = 22;
    pub const S2: i32 = 23;
    pub const S3: i32 = 24;
    pub const S4: i32 = 25;
    pub const S5: i32 = 26;
    pub const S6: i32 = 27;
    pub const S7: i32 = 28;
    pub const S8: i32 = 29;
    pub const S9: i32 = 30;
    pub const S10: i32 = 31;
    pub const S11: i32 = 32;
    pub const S12: i32 = 33;
    pub const S13: i32 = 34;
    pub const S14: i32 = 35;
    pub const S15: i32 = 36;
    pub const S16: i32 = 37;
    pub const S17: i32 = 38;
    pub const S18: i32 = 39;
    pub const S19: i32 = 40;
    pub const S20: i32 = 41;
    pub const S21: i32 = 42;
    pub const S22: i32 = 43;
    pub const S23: i32 = 44;
    pub const S24: i32 = 45;
    pub const S25: i32 = 46;
    pub const S26: i32 = 47;
    pub const S27: i32 = 48;
    pub const S28: i32 = 49;
    pub const S29: i32 = 50;
    pub const S30: i32 = 51;
    pub const S31: i32 = 52;
}

pub(crate) type CpuHandle = *mut c_void;
type CodeFn = unsafe extern "C" fn(CpuHandle, u64, u32, *mut c_void);
type AccessFn = unsafe extern "C" fn(CpuHandle, i32, u64, u32, i64, *mut c_void);
#[derive(Clone, Copy)]
pub(crate) enum Hook {
    Code(CodeFn),
    Block(CodeFn),
    Read(AccessFn),
    Write(AccessFn),
    Interrupt(unsafe extern "C" fn(CpuHandle, u32, *mut c_void)),
    Fault(unsafe extern "C" fn(CpuHandle, i32, u64, u32, i64, *mut c_void) -> bool),
}

pub(crate) struct CpuOps(Rc<Bus>);
impl CpuOps {
    pub fn reg_read(&self, id: i32) -> u64 {
        let regs = self.0.regs.borrow();
        (match id {
            reg::IPSR => regs[reg::XPSR as usize] & 511,
            _ => regs[id as usize],
        }) as u64
    }
    pub fn reg_write(&self, id: i32, value: u64) {
        let mut regs = self.0.regs.borrow_mut();
        let v = value as u32;
        match id {
            reg::IPSR => regs[16] = (regs[16] & !511) | (v & 511),
            reg::PC => regs[15] = v & !1,
            _ => regs[id as usize] = v,
        }
    }
    pub fn emu_stop(&self) {
        self.0.stop.set(true);
    }
    pub fn mem_read(&self, addr: u64, buf: &mut [u8]) -> Result<(), i32> {
        self.0.read(addr, buf)
    }
    pub fn mem_write(&self, addr: u64, buf: &[u8]) -> Result<(), i32> {
        self.0.write(addr, buf)
    }
}

pub(crate) struct Cpu {
    r: [u32; 16],
    s: [u32; 32],
    xpsr: u32,
    fpscr: u32,
    it: u8,
    sys: [u32; 24],
    exclusive: Option<u32>,
    bus: Rc<Bus>,
    flags: Box<[u8]>,
    code: std::collections::HashMap<u32, Vec<(CodeFn, *mut c_void)>>,
    block: Option<(CodeFn, *mut c_void)>,
    hooks: Vec<(Hook, *mut c_void, u32, u32)>,
    new_block: bool,
    instruction: u32,
    fault: Cell<Option<u32>>,
}

impl Cpu {
    pub fn new() -> Self {
        Self {
            r: [0; 16],
            s: [0; 32],
            xpsr: 1 << 24,
            fpscr: 0,
            it: 0,
            sys: [0; 24],
            exclusive: None,
            bus: Rc::new(Bus::new()),
            flags: vec![0; 1 << 20].into_boxed_slice(),
            code: Default::default(),
            block: None,
            hooks: Vec::new(),
            new_block: true,
            instruction: 0,
            fault: Cell::new(None),
        }
    }
    pub fn ops(&self) -> CpuOps {
        CpuOps(self.bus.clone())
    }
    pub fn reg_read(&self, id: i32) -> u64 {
        self.ops().reg_read(id)
    }
    pub fn reg_write(&self, id: i32, v: u64) {
        self.ops().reg_write(id, v)
    }
    pub fn mem_write(&self, addr: u64, buf: &[u8]) -> Result<(), i32> {
        self.bus.write(addr, buf)
    }
    pub fn hook_add(&mut self, hook: Hook, ud: *mut c_void, begin: u64, end: u64) {
        let lo = begin as u32;
        let hi = end as u32;
        match hook {
            Hook::Code(cb) => {
                assert_eq!(lo, hi);
                self.code.entry(lo).or_default().push((cb, ud));
                self.flags[lo as usize >> 12] |= 1;
            }
            Hook::Block(cb) => self.block = Some((cb, ud)),
            _ => {
                if matches!(hook, Hook::Read(_) | Hook::Write(_)) {
                    for f in &mut self.flags[(lo as usize >> 12)..=(hi as usize >> 12)] {
                        *f |= if matches!(hook, Hook::Read(_)) { 2 } else { 4 };
                    }
                }
                self.hooks.push((hook, ud, lo, hi));
            }
        }
    }
    fn save_regs(&self) {
        let mut regs = self.bus.regs.borrow_mut();
        regs[..16].copy_from_slice(&self.r);
        regs[16] = self.status();
        regs[17] = self.fpscr;
        regs[18] = self.sys[16];
        regs[19] = self.sys[17];
        regs[21..].copy_from_slice(&self.s);
    }
    fn restore_regs(&mut self) {
        let regs = self.bus.regs.borrow();
        self.r.copy_from_slice(&regs[..16]);
        self.xpsr = (regs[16] & !0x0600_fc00) | 1 << 24;
        self.it = (((regs[16] >> 8) & 0xfc) | ((regs[16] >> 25) & 3)) as u8;
        self.fpscr = regs[17];
        self.sys[16] = regs[18];
        self.sys[17] = regs[19];
        self.s.copy_from_slice(&regs[21..]);
    }
    fn status(&self) -> u32 {
        self.xpsr | ((self.it as u32 & 0xfc) << 8) | ((self.it as u32 & 3) << 25)
    }
    fn interrupt(&mut self, number: u32) {
        self.exclusive = None;
        self.save_regs();
        for &(h, ud, _, _) in &self.hooks {
            if let Hook::Interrupt(cb) = h {
                unsafe { cb(ptr::null_mut(), number, ud) }
            }
        }
        self.restore_regs();
        self.new_block = true;
    }
    fn read_sys(&self, id: u32) -> u32 {
        match id {
            0..=7 => {
                self.status()
                    & (if id & 4 == 0 { 0xf80f_0000 } else { 0 }
                        | if id & 1 != 0 { 511 } else { 0 }
                        | if id & 2 != 0 { 0x0700_fc00 } else { 0 })
            }
            8 | 9 if id == 8 + ((self.sys[20] >> 1) & 1) => self.r[13],
            18 => self.sys[17],
            _ => self.sys.get(id as usize).copied().unwrap_or(0),
        }
    }
    fn write_sys(&mut self, id: u32, v: u32) {
        match id {
            0..=3 => self.xpsr = (self.xpsr & !0xf80f_0000) | (v & 0xf80f_0000),
            8 | 9 if id == 8 + ((self.sys[20] >> 1) & 1) => self.r[13] = v & !3,
            16 | 19 => self.sys[id as usize] = v & 1,
            17 => self.sys[17] = v & 255,
            18 => {
                if self.sys[17] == 0 || (v != 0 && v < self.sys[17]) {
                    self.sys[17] = v & 255
                }
            }
            20 => {
                let from = 8 + ((self.sys[20] as usize >> 1) & 1);
                let to = 8 + ((v as usize >> 1) & 1);
                if from != to {
                    self.sys[from] = self.r[13];
                    self.r[13] = self.sys[to];
                }
                self.sys[20] = v & 15;
            }
            _ => {
                if let Some(reg) = self.sys.get_mut(id as usize) {
                    *reg = v
                }
            }
        }
    }
    #[inline]
    fn branch(&mut self, target: u32) {
        self.r[15] = target & !1;
        self.new_block = true;
    }
    #[inline]
    fn condition(&self, c: u32) -> bool {
        let flags = self.xpsr;
        let n = flags >> 31 != 0;
        let z = flags & (1 << 30) != 0;
        let v = flags & (1 << 28) != 0;
        let pass = match c >> 1 {
            0 => z,
            1 => self.carry(),
            2 => n,
            3 => v,
            4 => self.carry() && !z,
            5 => n == v,
            6 => !z && n == v,
            _ => return true,
        };
        pass ^ (c & 1 != 0)
    }
    #[inline]
    fn carry(&self) -> bool {
        self.xpsr & (1 << 29) != 0
    }
    #[inline]
    fn nz(&mut self, v: u32) {
        self.xpsr = (self.xpsr & 0x3fff_ffff) | (v & 0x8000_0000) | (((v == 0) as u32) << 30);
    }
    #[inline]
    fn nzcv(&mut self, v: u32, c: bool, overflow: bool) {
        self.nz(v);
        self.xpsr = (self.xpsr & !0x3000_0000) | ((c as u32) << 29) | ((overflow as u32) << 28);
    }
    #[inline]
    fn add_carry(&mut self, a: u32, b: u32, carry: bool, flags: bool) -> u32 {
        let sum = a as u64 + b as u64 + carry as u64;
        let v = sum as u32;
        if flags {
            self.nzcv(v, sum >> 32 != 0, ((a ^ v) & (b ^ v)) >> 31 != 0);
        }
        v
    }
    #[inline]
    fn shift(&mut self, kind: u32, v: u32, n: u32, flags: bool) -> u32 {
        let (result, c) = match (kind, n) {
            (_, 0) => (v, self.carry()),
            (0, 1..=32) => (v.checked_shl(n).unwrap_or(0), (v >> (32 - n)) & 1 != 0),
            (1, 1..=32) => (v.checked_shr(n).unwrap_or(0), (v >> (n - 1)) & 1 != 0),
            (2, _) => (
                ((v as i32) >> n.min(31)) as u32,
                (v >> (n - 1).min(31)) & 1 != 0,
            ),
            (3, _) => {
                let x = v.rotate_right(n);
                (x, x >> 31 != 0)
            }
            _ => (0, false),
        };
        if flags {
            self.nz(result);
            self.xpsr = (self.xpsr & !(1 << 29)) | ((c as u32) << 29);
        }
        result
    }
    pub fn strerror(&self, err: i32) -> String {
        if let Some(addr) = self.fault.get() {
            return format!("访存失败 {addr:#010x}，类型 {err}");
        }
        format!("未支持的 Thumb 指令 {:08x}", self.instruction)
    }
    pub fn run(&mut self, begin: u64, count: usize) -> i32 {
        self.restore_regs();
        self.branch(begin as u32);
        self.bus.stop.set(false);
        self.fault.set(None);
        let result = self.execute(count);
        self.save_regs();
        result.err().unwrap_or(0)
    }
    fn execute(&mut self, count: usize) -> Result<(), i32> {
        let mut remaining = if count == 0 { usize::MAX } else { count };
        let mut sequential = 0;
        while remaining != 0 && !self.bus.stop.get() {
            let pc = self.r[15];
            if pc == 0 {
                break;
            }
            if self.new_block || sequential == 64 {
                self.new_block = false;
                sequential = 0;
                if let Some((cb, ud)) = self.block {
                    // The board's time slice counter only calls emu_stop.
                    unsafe { cb(ptr::null_mut(), pc as u64, 0, ud) }
                    if self.bus.stop.get() {
                        break;
                    }
                }
            }
            remaining -= 1;
            sequential += 1;
            let a = self.fetch(pc)? as u32;
            let bytes = if a >= 0xe800 { 4 } else { 2 };
            let it = self.it;
            let take = it == 0 || self.condition((it >> 4) as u32);
            if take && self.flags[pc as usize >> 12] & 1 != 0 {
                if let Some(cbs) = self.code.get(&pc) {
                    self.save_regs();
                    for &(cb, ud) in cbs {
                        unsafe { cb(ptr::null_mut(), pc as u64, bytes, ud) }
                    }
                    self.restore_regs();
                    if self.r[15] != pc || self.bus.stop.get() {
                        self.new_block = true;
                        continue;
                    }
                }
            }
            // A failed fetch must leave PC on the faulting instruction. Fetch the
            // entire instruction even when its IT condition suppresses execution.
            let b = if bytes == 4 {
                self.fetch(pc.wrapping_add(2))? as u32
            } else {
                0
            };
            self.r[15] = pc.wrapping_add(bytes);
            if take {
                let result = if bytes == 2 {
                    self.instruction = a;
                    self.narrow(pc, a as u16)
                } else {
                    self.instruction = (a << 16) | b;
                    match a {
                        0xe800..=0xe9ff | 0xf800..=0xf9ff => self.transfer(pc, a, b),
                        0xec00..=0xefff | 0xfc00..=0xffff => self.float(pc, a, b),
                        _ => self.wide(pc, a, b),
                    }
                };
                if let Err(e) = result {
                    self.r[15] = pc;
                    return Err(e);
                }
            }
            if it != 0 {
                self.it = if it & 7 == 0 {
                    0
                } else {
                    (it & 0xe0) | ((it << 1) & 31)
                };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_state_survives_yield_and_skips_a_wide_instruction() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 4096);
        // MOVS r0,#0; ITE EQ; MOVEQ r1,#7; MOVWNE r1,#123; ADDS r1,#1.
        let program = [0x2000u16, 0xbf0c, 0x2107, 0xf240, 0x017b, 0x3101];
        let bytes: Vec<_> = program.into_iter().flat_map(u16::to_le_bytes).collect();
        cpu.mem_write(0x1000, &bytes).unwrap();
        assert_eq!(cpu.run(0x1001, 3), 0);
        assert_eq!(cpu.reg_read(reg::PC), 0x1006);
        assert_eq!(cpu.reg_read(reg::R1), 7);
        assert_eq!(cpu.run(0x1007, 2), 0);
        assert_eq!(cpu.reg_read(reg::R1), 8);
        assert_eq!(cpu.reg_read(reg::PC), 0x100c);
        assert_eq!(cpu.it, 0);
    }

    #[test]
    fn split_fetch_can_resume_when_the_next_page_becomes_available() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 4096);
        cpu.mem_write(0x1ffe, &0xf240u16.to_le_bytes()).unwrap();
        assert_eq!(cpu.run(0x1fff, 1), 8);
        assert_eq!(cpu.reg_read(reg::PC), 0x1ffe);
        assert_eq!(cpu.fault.get(), Some(0x2000));
        cpu.mem_map(0x2000, 4096);
        cpu.mem_write(0x2000, &0x017bu16.to_le_bytes()).unwrap();
        assert_eq!(cpu.run(0x1fff, 1), 0);
        assert_eq!(cpu.reg_read(reg::R1), 123);
        assert_eq!(cpu.fault.get(), None);
    }

    #[test]
    fn svc_receives_the_return_address_and_can_switch_contexts() {
        unsafe extern "C" fn switch(_: CpuHandle, number: u32, data: *mut c_void) {
            let ops = &*data.cast::<CpuOps>();
            ops.reg_write(reg::R1, ops.reg_read(reg::PC));
            ops.reg_write(reg::R2, number.into());
            ops.reg_write(reg::PC, 0x1101);
        }
        let mut cpu = Cpu::new();
        let mut ops = cpu.ops();
        cpu.mem_map(0x1000, 4096);
        cpu.mem_write(0x1000, &0xdf00u16.to_le_bytes()).unwrap();
        cpu.mem_write(0x1100, &0x3201u16.to_le_bytes()).unwrap();
        cpu.hook_add(
            Hook::Interrupt(switch),
            ptr::from_mut(&mut ops).cast(),
            1,
            0,
        );
        assert_eq!(cpu.run(0x1001, 2), 0);
        assert_eq!(cpu.reg_read(reg::R1), 0x1002);
        assert_eq!(cpu.reg_read(reg::R2), 3);
        assert_eq!(cpu.reg_read(reg::PC), 0x1102);
    }
}
