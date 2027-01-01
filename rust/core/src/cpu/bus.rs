//! 32-bit guest address space. An alias maps the same board-owned bytes at
//! multiple addresses. MMIO and tracing are kept off the normal RAM path.
use super::{Cpu, CpuHandle, Hook};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    ptr,
};

const PAGE: usize = 4096;
type Read = unsafe extern "C" fn(CpuHandle, u64, u32, *mut c_void) -> u64;
type Write = unsafe extern "C" fn(CpuHandle, u64, u32, u64, *mut c_void);
#[derive(Clone, Copy)]
struct Device {
    read: Read,
    read_ctx: *mut c_void,
    write: Write,
    write_ctx: *mut c_void,
}

pub(super) struct Bus {
    pub regs: RefCell<[u32; 53]>,
    pub stop: Cell<bool>,
    pages: Box<[Cell<*mut u8>]>,
    // NOR aliases share one backing allocation. Epochs are tracked per
    // physical page so a write does not invalidate unrelated translations.
    flash: Cell<(usize, usize)>,
    flash_epochs: RefCell<Option<Box<[Cell<u64>]>>>,
    owned: RefCell<Vec<Box<[u8]>>>,
    devices: RefCell<HashMap<u32, Device>>,
}

impl Bus {
    pub fn new() -> Self {
        Self {
            regs: RefCell::new([0; 53]),
            stop: Cell::new(false),
            pages: vec![Cell::new(ptr::null_mut()); 1 << 20].into_boxed_slice(),
            flash: Cell::new((0, 0)),
            flash_epochs: Default::default(),
            owned: Default::default(),
            devices: Default::default(),
        }
    }
    #[inline(always)]
    fn page(&self, addr: u32) -> *mut u8 {
        self.pages[(addr >> 12) as usize].get()
    }
    pub(super) fn code_word(&self, pc: u32) -> Option<u32> {
        let page = self.page(pc);
        if page.is_null() || pc & 1 != 0 {
            return None;
        }
        let offset = pc as usize & (PAGE - 1);
        // SAFETY: an aligned halfword always fits; only read four bytes if
        // both halves are in this mapping. No reference survives a callback.
        unsafe {
            let p = page.add(offset);
            if offset == PAGE - 2 {
                let a = u16::from_le(p.cast::<u16>().read_unaligned());
                return (a < 0xe800).then_some(a as u32);
            }
            let pair = u32::from_le(p.cast::<u32>().read_unaligned());
            let a = pair & 0xffff;
            Some(if a < 0xe800 { a } else { pair.rotate_left(16) })
        }
    }
    pub(super) fn code_epoch(&self, pc: u32) -> u64 {
        let page = self.page(pc);
        let (base, len) = self.flash.get();
        let offset = (page as usize).wrapping_sub(base);
        if offset >= len {
            return 0;
        }
        self.flash_epochs
            .borrow()
            .as_ref()
            .map_or(0, |epochs| epochs[offset / PAGE].get())
    }
    #[inline]
    fn writing(&self, page: *mut u8) {
        let (base, len) = self.flash.get();
        let offset = (page as usize).wrapping_sub(base);
        if offset < len {
            if let Some(epoch) = self
                .flash_epochs
                .borrow()
                .as_ref()
                .and_then(|epochs| epochs.get(offset / PAGE))
            {
                epoch.set(
                    epoch
                        .get()
                        .checked_add(1)
                        .expect("NOR page write counter exhausted"),
                );
            }
        }
    }
    // The debugger and board use byte slices, including across page boundaries.
    // Host accesses must not recursively fire guest watchpoints.
    pub fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), i32> {
        self.copy(addr, out.as_mut_ptr(), out.len(), false)
    }
    pub fn write(&self, addr: u64, data: &[u8]) -> Result<(), i32> {
        self.copy(addr, data.as_ptr().cast_mut(), data.len(), true)
    }
    fn copy(
        &self,
        mut addr: u64,
        mut buf: *mut u8,
        mut len: usize,
        write: bool,
    ) -> Result<(), i32> {
        if addr.saturating_add(len as u64) > 1 << 32 {
            return Err(if write { 7 } else { 6 });
        }
        while len > 0 {
            let base = self.page(addr as u32);
            let off = addr as usize & (PAGE - 1);
            let mut n = len.min(PAGE - off);
            // SAFETY: the mapped allocations cover whole pages for the lifetime
            // of the board; n fits both the current page and remaining slice.
            unsafe {
                if !base.is_null() {
                    if write {
                        self.writing(base);
                        ptr::copy(buf, base.add(off), n)
                    } else {
                        ptr::copy(base.add(off), buf, n)
                    }
                } else {
                    let dev = self
                        .devices
                        .borrow()
                        .get(&((addr >> 12) as u32))
                        .copied()
                        .ok_or(if write { 7 } else { 6 })?;
                    n = if n >= 4 {
                        4
                    } else if n >= 2 {
                        2
                    } else {
                        1
                    };
                    if write {
                        let mut data = [0; 8];
                        ptr::copy(buf, data.as_mut_ptr(), n);
                        (dev.write)(
                            ptr::null_mut(),
                            off as u64,
                            n as u32,
                            u64::from_le_bytes(data),
                            dev.write_ctx,
                        );
                    } else {
                        let value = (dev.read)(ptr::null_mut(), off as u64, n as u32, dev.read_ctx);
                        ptr::copy(value.to_le_bytes().as_ptr(), buf, n);
                    }
                }
                buf = buf.add(n);
            }
            addr += n as u64;
            len -= n;
        }
        Ok(())
    }
}

impl Cpu {
    /// Map one firmware image through its board aliases. The caller keeps the
    /// allocation pinned and routes all subsequent writes through this bus.
    pub unsafe fn map_flash(&mut self, windows: &[u64], flash: &mut [u8]) {
        assert_eq!(flash.len() % PAGE, 0);
        assert_eq!(self.bus.flash.get().1, 0);
        let data = flash.as_mut_ptr();
        self.bus.flash.set((data as usize, flash.len()));
        self.bus.flash_epochs.replace(Some(
            (0..flash.len() / PAGE)
                .map(|_| Cell::new(1))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ));
        for &base in windows {
            self.mem_map_ptr(base, flash.len() as u64, data.cast());
        }
    }
    pub fn mem_map(&mut self, addr: u64, size: u64) {
        let mut buf = vec![0; size as usize].into_boxed_slice();
        unsafe { self.mem_map_ptr(addr, size, buf.as_mut_ptr().cast()) };
        self.bus.owned.borrow_mut().push(buf);
    }
    /// The caller owns `size` bytes and must keep the allocation pinned and
    /// accessible until the board is reset or dropped. Execution is single-threaded.
    pub unsafe fn mem_map_ptr(&mut self, addr: u64, size: u64, data: *mut c_void) {
        assert_eq!((addr | size) & 4095, 0);
        assert!(addr.saturating_add(size) <= 1 << 32);
        assert!(!data.is_null());
        self.blocks.invalidate();
        for delta in (0..size as usize).step_by(PAGE) {
            let slot = &self.bus.pages[(addr as usize + delta) >> 12];
            assert!(slot.get().is_null());
            slot.set(data.cast::<u8>().add(delta));
        }
    }
    pub fn mem_unmap(&mut self, addr: u64, size: u64) {
        assert_eq!(addr & 4095, 0);
        assert_eq!(size, 4096);
        self.bus.pages[addr as usize >> 12].set(ptr::null_mut());
        self.blocks.invalidate();
    }
    pub fn mmio_map(
        &mut self,
        addr: u64,
        size: u64,
        read: Read,
        read_ctx: *mut c_void,
        write: Write,
        write_ctx: *mut c_void,
    ) {
        assert_eq!(size, 4096);
        assert_eq!(addr & 4095, 0);
        assert!(self.bus.page(addr as u32).is_null());
        self.bus.devices.borrow_mut().insert(
            (addr >> 12) as u32,
            Device {
                read,
                read_ctx,
                write,
                write_ctx,
            },
        );
    }
    #[cold]
    fn unmapped(&self, addr: u32, n: usize, err: i32) -> i32 {
        self.fault.set(Some(addr));
        for &(h, ud, _, _) in &self.hooks {
            if let Hook::Fault(cb) = h {
                unsafe {
                    cb(ptr::null_mut(), err + 13, addr as u64, n as u32, 0, ud);
                }
            }
        }
        err
    }
    #[inline(always)]
    pub(super) fn fetch(&self, addr: u32) -> Result<u16, i32> {
        let page = self.bus.page(addr);
        if page.is_null() || addr & 1 != 0 {
            return Err(self.unmapped(addr, 2, 8));
        }
        // Thumb fetches are halfword-aligned, never spanning two pages.
        Ok(u16::from_le(unsafe {
            page.add(addr as usize & 4095)
                .cast::<u16>()
                .read_unaligned()
        }))
    }
    fn watch(&mut self, addr: u32, n: usize, write: bool, value: u32) {
        // Copy the hook before restoring the CPU state changed by the callback.
        for index in 0..self.hooks.len() {
            let (h, ud, lo, hi) = self.hooks[index];
            if !(lo..=hi).contains(&addr) {
                continue;
            }
            let cb = match (write, h) {
                (true, Hook::Write(cb)) | (false, Hook::Read(cb)) => cb,
                _ => continue,
            };
            self.save_regs();
            let current = self.r[15].wrapping_sub(if self.instruction > 65535 { 4 } else { 2 });
            self.bus.regs.borrow_mut()[15] = current;
            unsafe {
                cb(
                    ptr::null_mut(),
                    if write { 17 } else { 16 },
                    addr as u64,
                    n as u32,
                    value as i64,
                    ud,
                )
            }
            if self.bus.regs.borrow()[15] == current {
                self.bus.regs.borrow_mut()[15] = self.r[15];
            }
            self.restore_regs();
        }
    }
    #[inline]
    pub(super) fn load(&mut self, addr: u32, n: usize) -> Result<u32, i32> {
        if self.flags[addr as usize >> 12] & 2 != 0 {
            self.watch(addr, n, false, 0)
        }
        let page = self.bus.page(addr);
        let off = addr as usize & 4095;
        if page.is_null() || off + n > PAGE {
            let mut b = [0; 4];
            self.bus
                .read(addr as u64, &mut b[..n])
                .map_err(|e| self.unmapped(addr, n, e))?;
            return Ok(u32::from_le_bytes(b));
        }
        // SAFETY: addr is mapped and the access fits in its page.
        unsafe {
            let p = page.add(off);
            Ok(match n {
                1 => *p as u32,
                2 => u16::from_le(p.cast::<u16>().read_unaligned()) as u32,
                4 => u32::from_le(p.cast::<u32>().read_unaligned()),
                _ => unreachable!(),
            })
        }
    }
    #[inline]
    pub(super) fn store(&mut self, addr: u32, n: usize, v: u32) -> Result<(), i32> {
        if self.flags[addr as usize >> 12] & 4 != 0 {
            self.watch(addr, n, true, v)
        }
        let page = self.bus.page(addr);
        let off = addr as usize & 4095;
        if page.is_null() || off + n > PAGE {
            return self
                .bus
                .write(addr as u64, &v.to_le_bytes()[..n])
                .map_err(|e| self.unmapped(addr, n, e));
        }
        // SAFETY: as in load; the board runs on a single worker.
        unsafe {
            let p = page.add(off);
            match n {
                1 => *p = v as u8,
                2 => p.cast::<u16>().write_unaligned((v as u16).to_le()),
                4 => p.cast::<u32>().write_unaligned(v.to_le()),
                _ => unreachable!(),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_share_unaligned_accesses_across_pages() {
        let mut ram = vec![0u8; PAGE * 2];
        let mut cpu = Cpu::new();
        let data = ram.as_mut_ptr().cast();
        for base in [0x1000, 0x8000] {
            // The backing buffer outlives the CPU and is never resized.
            unsafe { cpu.mem_map_ptr(base, ram.len() as u64, data) };
        }
        cpu.store(0x1fff, 4, 0x12345678).unwrap();
        assert_eq!(cpu.load(0x8fff, 4), Ok(0x12345678));
        cpu.mem_unmap(0x9000, PAGE as u64);
        assert_eq!(cpu.load(0x8fff, 4), Err(6));
        assert_eq!(cpu.load(0x2000, 2), Ok(0x3456));
    }

    #[test]
    fn peripheral_callbacks_get_page_offsets_and_access_widths() {
        unsafe extern "C" fn read(_: CpuHandle, off: u64, n: u32, ctx: *mut c_void) -> u64 {
            *ctx.cast::<u64>() + off + u64::from(n)
        }
        unsafe extern "C" fn write(_: CpuHandle, off: u64, n: u32, v: u64, ctx: *mut c_void) {
            *ctx.cast::<u64>() = v + off + u64::from(n);
        }
        let mut register = 0u64;
        let ctx = ptr::from_mut(&mut register).cast();
        let mut cpu = Cpu::new();
        cpu.mmio_map(0x4000, 4096, read, ctx, write, ctx);
        cpu.store(0x4004, 2, 0xff001234).unwrap();
        assert_eq!(cpu.load(0x4010, 4), Ok(0x1234 + 4 + 2 + 16 + 4));
        assert_eq!(cpu.load(0x5000, 1), Err(6));
    }
}
