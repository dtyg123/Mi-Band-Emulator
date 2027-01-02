//! 32-bit guest address space. An alias maps the same board-owned bytes at
//! multiple addresses. MMIO and tracing are kept off the normal RAM path.
use super::{Cpu, CpuHandle, Hook};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::HashMap,
    ffi::c_void,
    ptr,
};

const PAGE: usize = 4096;
// Split the 20-bit page number in half. Unmapped 4 MiB regions need only
// a directory entry; reading an unmapped address never creates a table.
const TABLE_LEN: usize = 1 << 10;
type PageTable = [Cell<*mut u8>; TABLE_LEN];
// Anonymous mappings share this read-only page until their first write.
static ZERO_PAGE: [u8; PAGE] = [0; PAGE];
// Erased flash shares this read-only page until its first program; only the
// firmware image itself stays resident, so the chip tail costs no memory.
static FF_PAGE: [u8; PAGE] = [0xff; PAGE];

fn page_range(addr: u64, size: u64) -> std::ops::Range<usize> {
    assert_eq!((addr | size) & 4095, 0);
    let end = addr.saturating_add(size);
    assert!(end <= 1 << 32);
    // The exclusive end can be 4 GiB, even on a 32-bit host.
    (addr >> 12) as usize..(end >> 12) as usize
}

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
    tables: Box<[OnceCell<Box<PageTable>>]>,
    // NOR aliases share one backing allocation. Epochs are tracked per
    // physical page so a write does not invalidate unrelated translations.
    flash: Cell<(usize, usize)>,
    flash_epochs: OnceCell<Box<[Cell<u64>]>>,
    // Keyed by guest page number. Rehashing moves only the Vec headers;
    // buffers are never resized and are released after clearing their slots.
    owned: RefCell<HashMap<usize, Vec<u8>>>,
    devices: RefCell<HashMap<u32, Device>>,
}

impl Bus {
    pub fn new() -> Self {
        Self {
            regs: RefCell::new([0; 53]),
            stop: Cell::new(false),
            tables: (0..TABLE_LEN).map(|_| OnceCell::new()).collect(),
            flash: Cell::new((0, 0)),
            flash_epochs: Default::default(),
            owned: Default::default(),
            devices: Default::default(),
        }
    }
    #[inline(always)]
    fn page(&self, addr: u32) -> *mut u8 {
        let index = (addr >> 12) as usize;
        self.tables[index / TABLE_LEN]
            .get()
            .map_or(ptr::null_mut(), |table| table[index % TABLE_LEN].get())
    }
    fn mapping_slot(&self, index: usize) -> &Cell<*mut u8> {
        let table = self.tables[index / TABLE_LEN]
            .get_or_init(|| Box::new(std::array::from_fn(|_| Cell::new(ptr::null_mut()))));
        &table[index % TABLE_LEN]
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
    #[inline]
    pub(super) fn flash_page(&self, pc: u32) -> Option<usize> {
        let page = self.page(pc);
        let (base, len) = self.flash.get();
        let offset = (page as usize).wrapping_sub(base);
        (offset < len).then_some(offset / PAGE)
    }
    #[inline]
    pub(super) fn flash_epoch(&self, index: usize) -> &Cell<u64> {
        &self.flash_epochs.get().expect("mapped NOR")[index]
    }
    #[cfg(test)]
    pub(super) fn code_epoch(&self, pc: u32) -> u64 {
        self.flash_page(pc).map_or(0, |i| self.flash_epoch(i).get())
    }
    #[cold]
    fn materialize(&self, addr: u32, erased: bool) -> *mut u8 {
        let index = (addr >> 12) as usize;
        let mut owned = self.owned.borrow_mut();
        let data = owned
            .entry(index)
            .or_insert_with(|| if erased { vec![0xff; PAGE] } else { vec![0; PAGE] });
        let page = data.as_mut_ptr();
        self.mapping_slot(index).set(page);
        page
    }
    #[inline]
    fn writable_page(&self, addr: u32, page: *mut u8) -> *mut u8 {
        if ptr::eq(page, ZERO_PAGE.as_ptr()) {
            return self.materialize(addr, false);
        }
        if ptr::eq(page, FF_PAGE.as_ptr()) {
            return self.materialize(addr, true);
        }
        let (base, len) = self.flash.get();
        let offset = (page as usize).wrapping_sub(base);
        if offset < len {
            if let Some(epoch) = self
                .flash_epochs
                .get()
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
        page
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
            // SAFETY: each mapping covers a full page until unmapped. No page
            // pointer is reused across a device callback or after unmapping.
            unsafe {
                if !base.is_null() {
                    if write {
                        let base = self.writable_page(addr as u32, base);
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
    /// Guest bytes beyond `flash.len()` up to `sparse_total` per window are
    /// served from a shared erased (0xff) page and materialized on first write.
    pub unsafe fn map_flash(&mut self, windows: &[u64], flash: &mut [u8], sparse_total: u64) {
        assert_eq!(flash.len() % PAGE, 0);
        assert_eq!(self.bus.flash.get().1, 0);
        assert!(sparse_total >= flash.len() as u64);
        let data = flash.as_mut_ptr();
        self.bus.flash.set((data as usize, flash.len()));
        let epochs = (0..flash.len() / PAGE).map(|_| Cell::new(1)).collect();
        assert!(self.bus.flash_epochs.set(epochs).is_ok());
        self.blocks.invalidate();
        // Map every real NOR alias before installing sparse erased tails. An
        // alias can overlap a prior window's tail; the real flash mapping must
        // win in that overlap while unrelated existing mappings still fail.
        for &base in windows {
            for (i, index) in page_range(base, flash.len() as u64).enumerate() {
                let slot = self.bus.mapping_slot(index);
                let page = data.cast::<u8>().add(i * PAGE);
                let current = slot.get();
                assert!(current.is_null() || ptr::eq(current, FF_PAGE.as_ptr()) || current == page);
                slot.set(page);
            }
        }
        for &base in windows {
            let tail = sparse_total - flash.len() as u64;
            if tail == 0 {
                continue;
            }
            assert_eq!(tail % PAGE as u64, 0);
            for index in page_range(base + flash.len() as u64, tail) {
                let slot = self.bus.mapping_slot(index);
                if slot.get().is_null() {
                    slot.set(FF_PAGE.as_ptr().cast_mut());
                } else {
                    assert!(ptr::eq(slot.get(), FF_PAGE.as_ptr())
                        || (self.bus.flash.get().0..self.bus.flash.get().0 + self.bus.flash.get().1)
                            .contains(&(slot.get() as usize)));
                }
            }
        }
    }
    pub fn mem_map(&mut self, addr: u64, size: u64) {
        let range = page_range(addr, size);
        self.blocks.invalidate();
        for index in range {
            let slot = self.bus.mapping_slot(index);
            assert!(slot.get().is_null());
            slot.set(ZERO_PAGE.as_ptr().cast_mut());
        }
    }
    /// The caller owns `size` bytes and must keep the allocation pinned and
    /// accessible until the board is reset or dropped. Execution is single-threaded.
    pub unsafe fn mem_map_ptr(&mut self, addr: u64, size: u64, data: *mut c_void) {
        let range = page_range(addr, size);
        assert!(size <= isize::MAX as u64);
        assert!(!data.is_null());
        self.blocks.invalidate();
        for (i, index) in range.enumerate() {
            let slot = self.bus.mapping_slot(index);
            assert!(slot.get().is_null());
            slot.set(data.cast::<u8>().add(i * PAGE));
        }
    }
    pub fn mem_unmap(&mut self, addr: u64, size: u64) {
        assert_eq!(size, PAGE as u64);
        let index = page_range(addr, size).start;
        if let Some(table) = self.bus.tables[index / TABLE_LEN].get() {
            table[index % TABLE_LEN].set(ptr::null_mut());
        }
        self.bus.owned.borrow_mut().remove(&index);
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
        assert_eq!(size, PAGE as u64);
        let index = page_range(addr, size).start;
        assert!(self.bus.page(addr as u32).is_null());
        self.bus.devices.borrow_mut().insert(
            index as u32,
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
                (true, Hook::ObserveWrite(observe)) => {
                    unsafe { observe(addr, n, ud) };
                    continue;
                }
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
        let page = self.bus.writable_page(addr, page);
        // SAFETY: as in load; writable_page has detached any shared zero page.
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
    fn page_tables_follow_mappings_across_directory_boundaries() {
        let mut cpu = Cpu::new();
        let boundary = (TABLE_LEN * PAGE) as u32;
        assert!(cpu.bus.page(boundary).is_null());
        assert!(cpu.bus.tables.iter().all(|t| t.get().is_none()));
        cpu.mem_map(u64::from(boundary) - PAGE as u64, (2 * PAGE) as u64);
        assert_eq!(cpu.bus.tables.iter().filter(|t| t.get().is_some()).count(), 2);
        cpu.mem_write(u64::from(boundary - 1), &[5, 9]).unwrap();
        assert_eq!(cpu.load(boundary - 1, 2), Ok(0x0905));
        cpu.mem_unmap(u64::from(boundary), PAGE as u64);
        assert!(cpu.bus.page(boundary).is_null());
        assert_eq!(cpu.load(boundary - 1, 1), Ok(5));
        cpu.mem_map(u64::from(boundary), PAGE as u64);
        assert_eq!(cpu.load(boundary, 1), Ok(0));
    }

    #[test]
    fn anonymous_pages_stay_sparse_through_the_last_guest_byte() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0, 1u64 << 32);
        assert_eq!(cpu.fetch(0x1000), Ok(0));
        assert_eq!(cpu.bus.code_word(0x2000), Some(0));
        assert_eq!(cpu.load(0xffff_fffc, 4), Ok(0));
        assert_eq!(cpu.store(u32::MAX, 2, 0xffff), Err(7));
        assert_eq!(cpu.mem_write(1u64 << 32, &[1]), Err(7));
        assert!(cpu.bus.owned.borrow().is_empty());

        cpu.store(u32::MAX, 1, 0xaa).unwrap();
        cpu.store(u32::MAX - 1, 1, 0xbb).unwrap();
        assert_eq!(cpu.load(0xffff_fffc, 4), Ok(0xaabb_0000));
        assert_eq!(cpu.load(0xfffc, 4), Ok(0));
        assert_eq!(cpu.load(0, 1), Ok(0));
        assert_eq!(cpu.bus.owned.borrow().len(), 1);
    }

    #[test]
    fn guest_and_host_writes_detach_each_crossed_page() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x5000);
        cpu.store(0x1fff, 4, 0x4433_2211).unwrap();
        assert_eq!(cpu.bus.owned.borrow().len(), 2);
        cpu.ops().mem_write(0x3fff, &[0xaa, 0xbb]).unwrap();
        assert_eq!(cpu.bus.owned.borrow().len(), 4);
        assert_eq!(cpu.load(0x1fff, 4), Ok(0x4433_2211));
        assert_eq!(cpu.load(0x3ffe, 4), Ok(0x00bb_aa00));
        assert_eq!(cpu.load(0x5000, 4), Ok(0));
    }

    #[test]
    fn unmap_releases_only_the_detached_page_and_remap_starts_zeroed() {
        let mut cpu = Cpu::new();
        cpu.mem_map(0x1000, 0x3000);
        cpu.mem_write(0x1fff, &[1, 2]).unwrap();
        cpu.mem_unmap(0x2000, 4096);
        cpu.mem_unmap(0x3000, 4096);
        assert_eq!(cpu.bus.owned.borrow().len(), 1);
        assert_eq!(cpu.load(0x2000, 1), Err(6));
        assert_eq!(cpu.store(0x3000, 1, 3), Err(7));
        cpu.mem_map(0x2000, 0x2000);
        assert_eq!(cpu.load(0x1fff, 2), Ok(1));
        assert_eq!(cpu.load(0x3000, 1), Ok(0));
        assert_eq!(cpu.bus.owned.borrow().len(), 1);
    }

    #[test]
    fn write_observer_counts_only_in_range_guest_stores_without_syncing_registers() {
        unsafe fn count(_: u32, size: usize, ctx: *mut c_void) {
            *ctx.cast::<usize>() += size;
        }
        let mut cpu = Cpu::new();
        let mut bytes = 0usize;
        cpu.mem_map(0x1000, PAGE as u64);
        cpu.hook_add(Hook::ObserveWrite(count), ptr::from_mut(&mut bytes).cast(), 0x1004, 0x1007);
        cpu.r[0] = 123;
        cpu.store(0x1000, 4, 7).unwrap();
        cpu.store(0x1004, 2, 42).unwrap();
        cpu.store(0x1007, 1, 9).unwrap();
        cpu.mem_write(0x1006, &[3]).unwrap();
        assert_eq!(cpu.load(0x1004, 4), Ok(0x0903_002a));
        assert_eq!(bytes, 3);
        assert_eq!(cpu.reg_read(crate::cpu::reg::R0), 0);
        assert_eq!(cpu.r[0], 123);
    }

    #[test]
    fn watchpoint_can_detach_the_page_before_the_guest_write() {
        unsafe extern "C" fn write(
            _: CpuHandle,
            _: i32,
            addr: u64,
            _: u32,
            _: i64,
            ctx: *mut c_void,
        ) {
            let ops = &*ctx.cast::<crate::cpu::CpuOps>();
            let _ = ops.mem_write(addr + 1, &[0xbb]);
        }
        let mut cpu = Cpu::new();
        let mut ops = cpu.ops();
        cpu.hook_add(
            Hook::Write(write),
            ptr::from_mut(&mut ops).cast(),
            0x1000,
            0x1001,
        );
        cpu.mem_map(0x1000, 4096);
        cpu.store(0x1000, 1, 0xaa).unwrap();
        assert_eq!(cpu.load(0x1000, 2), Ok(0xbbaa));
        assert_eq!(cpu.bus.owned.borrow().len(), 1);
    }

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
    fn erased_flash_tail_is_sparse_and_reads_ff_until_programmed() {
        let mut flash = vec![0x11; PAGE];
        let mut cpu = Cpu::new();
        unsafe { cpu.map_flash(&[0x10000], &mut flash, 0x10000 + 64 * PAGE as u64) };
        // Reads beyond the resident image return the erased value.
        assert_eq!(cpu.load(0x10000 + PAGE as u32 + 8, 1), Ok(0xff));
        assert!(cpu.bus.owned.borrow().is_empty());
        // Programming the erased tail materializes one writable page.
        cpu.store(0x10000 + PAGE as u32 + 2, 2, 0x005a).unwrap();
        assert_eq!(cpu.bus.owned.borrow().len(), 1);
        assert_eq!(cpu.load(0x10000 + PAGE as u32, 4), Ok(0x005a_ffff));
        assert_eq!(cpu.load(0x10000 + PAGE as u32 + 4, 1), Ok(0xff));
        // The resident image and its aliases are untouched.
        assert_eq!(cpu.load(0x10000, 1), Ok(0x11));
        cpu.store(0x10000 + 3 * PAGE as u32, 1, 0x22).unwrap();
        assert_eq!(cpu.bus.owned.borrow().len(), 2);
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
        cpu.mem_map(0x4000, 4096);
        cpu.mem_unmap(0x4000, 4096);
        cpu.mmio_map(0x4000, 4096, read, ctx, write, ctx);
        cpu.store(0x4004, 2, 0xff001234).unwrap();
        assert!(cpu.bus.owned.borrow().is_empty());
        assert_eq!(cpu.load(0x4010, 4), Ok(0x1234 + 4 + 2 + 16 + 4));
        assert_eq!(cpu.load(0x5000, 1), Err(6));
    }
}
