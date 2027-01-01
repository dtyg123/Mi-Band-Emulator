//! Typed FFI bindings for Unicorn, loaded at runtime from a prebuilt shared
//! library (`unicorn.dll`, `libunicorn.so` or `libunicorn.dylib`) via
//! libloading. Keeping the C core as a runtime dependency means no C toolchain
//! is required to build, and the library simply travels next to the executable.

use libloading::Library;
use std::ffi::{c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub type UcHandle = *mut c_void;

// ---- architecture / mode / prot (mirror unicorn headers) ----
pub const UC_ARCH_ARM: i32 = 1;
pub const UC_MODE_THUMB: i32 = 0x10;
pub const UC_MODE_MCLASS: i32 = 0x20;
pub const UC_PROT_ALL: u32 = 7;

// ---- hook types ----
pub const UC_HOOK_INTR: i32 = 1;
pub const UC_HOOK_CODE: i32 = 4;
pub const UC_HOOK_BLOCK: i32 = 8;
pub const UC_HOOK_MEM_UNMAPPED: i32 = 0x70;
pub const UC_HOOK_MEM_READ: i32 = 0x400;
pub const UC_HOOK_MEM_WRITE: i32 = 0x800;

// ---- control types ----
pub const UC_CTL_CPU_MODEL: u32 = 0x7;
pub const UC_CPU_ARM_CORTEX_M33: i32 = 0xb;

// ---- ARM register ids (from unicorn arm_const) ----
pub mod reg {
    pub const R0: i32 = 0x42;
    pub const R1: i32 = 0x43;
    pub const R2: i32 = 0x44;
    pub const R3: i32 = 0x45;
    pub const R4: i32 = 0x46;
    pub const R5: i32 = 0x47;
    pub const R6: i32 = 0x48;
    pub const R7: i32 = 0x49;
    pub const R8: i32 = 0x4a;
    pub const R9: i32 = 0x4b;
    pub const R10: i32 = 0x4c;
    pub const R11: i32 = 0x4d;
    pub const R12: i32 = 0x4e;
    pub const SP: i32 = 0xc;
    pub const LR: i32 = 0xa;
    pub const PC: i32 = 0xb;
    pub const CPSR: i32 = 0x3;
    pub const XPSR: i32 = 0x78;
    pub const FPSCR: i32 = 0x6;
    pub const PRIMASK: i32 = 0x7b;
    pub const BASEPRI: i32 = 0x7c;
    pub const IPSR: i32 = 0x72;
    pub const APSR_NZCVQ: i32 = 0x7f;
    pub const S0: i32 = 0x4f;
    pub const S1: i32 = 0x50;
    pub const S2: i32 = 0x51;
    pub const S3: i32 = 0x52;
    pub const S4: i32 = 0x53;
    pub const S5: i32 = 0x54;
    pub const S6: i32 = 0x55;
    pub const S7: i32 = 0x56;
    pub const S8: i32 = 0x57;
    pub const S9: i32 = 0x58;
    pub const S10: i32 = 0x59;
    pub const S11: i32 = 0x5a;
    pub const S12: i32 = 0x5b;
    pub const S13: i32 = 0x5c;
    pub const S14: i32 = 0x5d;
    pub const S15: i32 = 0x5e;
    pub const S16: i32 = 0x5f;
    pub const S17: i32 = 0x60;
    pub const S18: i32 = 0x61;
    pub const S19: i32 = 0x62;
    pub const S20: i32 = 0x63;
    pub const S21: i32 = 0x64;
    pub const S22: i32 = 0x65;
    pub const S23: i32 = 0x66;
    pub const S24: i32 = 0x67;
    pub const S25: i32 = 0x68;
    pub const S26: i32 = 0x69;
    pub const S27: i32 = 0x6a;
    pub const S28: i32 = 0x6b;
    pub const S29: i32 = 0x6c;
    pub const S30: i32 = 0x6d;
    pub const S31: i32 = 0x6e;
}

type FnOpen = unsafe extern "C" fn(i32, i32, *mut *mut c_void) -> i32;
type FnClose = unsafe extern "C" fn(UcHandle) -> i32;
type FnMemMap = unsafe extern "C" fn(UcHandle, u64, u64, u32) -> i32;
type FnMemUnmap = unsafe extern "C" fn(UcHandle, u64, u64) -> i32;
type FnMemMapPtr = unsafe extern "C" fn(UcHandle, u64, u64, u32, *mut c_void) -> i32;
type FnMemRead = unsafe extern "C" fn(UcHandle, u64, *mut u8, u64) -> i32;
type FnMemWrite = unsafe extern "C" fn(UcHandle, u64, *const u8, u64) -> i32;
type FnRegRead = unsafe extern "C" fn(UcHandle, i32, *mut c_void) -> i32;
type FnRegWrite = unsafe extern "C" fn(UcHandle, i32, *const c_void) -> i32;
type FnMmioMap = unsafe extern "C" fn(
    UcHandle,
    u64,
    u64,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
) -> i32;
type FnHookAdd = unsafe extern "C" fn(
    UcHandle,
    *mut *mut c_void,
    i32,
    *mut c_void,
    *mut c_void,
    u64,
    u64,
) -> i32;
type FnEmuStart = unsafe extern "C" fn(UcHandle, u64, u64, u64, usize) -> i32;
type FnEmuStop = unsafe extern "C" fn(UcHandle) -> i32;
type FnCtl = unsafe extern "C" fn(UcHandle, u32, u64) -> i32;
type FnStrerror = unsafe extern "C" fn(i32) -> *const std::os::raw::c_char;

struct Api {
    _library: Library,
    open: FnOpen,
    close: FnClose,
    mem_map: FnMemMap,
    mem_unmap: FnMemUnmap,
    mem_map_ptr: FnMemMapPtr,
    mem_read: FnMemRead,
    mem_write: FnMemWrite,
    reg_read: FnRegRead,
    reg_write: FnRegWrite,
    mmio_map: FnMmioMap,
    hook_add: FnHookAdd,
    emu_start: FnEmuStart,
    emu_stop: FnEmuStop,
    ctl: FnCtl,
    strerror: FnStrerror,
}

/// A live Unicorn engine plus its resolved API.
pub struct Unicorn {
    api: &'static Api,
    pub handle: UcHandle,
}

/// A cheap, copyable view of a live Unicorn handle. Callbacks use this instead
/// of borrowing the owning `Unicorn`, which keeps re-entrant FFI callbacks from
/// aliasing the mutable borrow held by `emu_start`.
#[derive(Clone, Copy)]
pub struct UcOps {
    api: &'static Api,
    handle: UcHandle,
}

impl Unicorn {
    /// Load the shared library from `dll_path` and open an ARM Cortex-M33 engine
    /// (Thumb, M-class).
    pub fn open(dll_path: &Path) -> Unicorn {
        // Keep a single resolved table per library for the process lifetime.
        // Handles, hooks, mapped RAM and translation caches are per board.
        static TABLES: Mutex<Vec<(PathBuf, &'static Api)>> = Mutex::new(Vec::new());
        let path = dll_path.canonicalize().unwrap_or_else(|_| dll_path.to_owned());
        let mut tables = TABLES.lock().unwrap_or_else(|e| e.into_inner());
        let api = match tables.iter().find(|(p, _)| p == &path) {
            Some((_, api)) => *api,
            None => {
                let api: &'static Api = Box::leak(Box::new(Self::load_api(dll_path)));
                tables.push((path, api));
                api
            }
        };
        drop(tables);
        Self::open_with(api)
    }

    fn load_api(dll_path: &Path) -> Api {
        unsafe {
            let lib = Library::new(dll_path).unwrap_or_else(|e| {
                panic!("failed to load {}: {}", dll_path.display(), e)
            });
            let get = |name: &[u8]| -> *mut c_void {
                *lib.get::<*mut c_void>(name)
                    .unwrap_or_else(|e| panic!("missing symbol {:?}: {}", name, e))
            };
            Api {
                open: std::mem::transmute(get(b"uc_open\0")),
                close: std::mem::transmute(get(b"uc_close\0")),
                mem_map: std::mem::transmute(get(b"uc_mem_map\0")),
                mem_unmap: std::mem::transmute(get(b"uc_mem_unmap\0")),
                mem_map_ptr: std::mem::transmute(get(b"uc_mem_map_ptr\0")),
                mem_read: std::mem::transmute(get(b"uc_mem_read\0")),
                mem_write: std::mem::transmute(get(b"uc_mem_write\0")),
                reg_read: std::mem::transmute(get(b"uc_reg_read\0")),
                reg_write: std::mem::transmute(get(b"uc_reg_write\0")),
                mmio_map: std::mem::transmute(get(b"uc_mmio_map\0")),
                hook_add: std::mem::transmute(get(b"uc_hook_add\0")),
                emu_start: std::mem::transmute(get(b"uc_emu_start\0")),
                emu_stop: std::mem::transmute(get(b"uc_emu_stop\0")),
                ctl: std::mem::transmute(get(b"uc_ctl\0")),
                strerror: std::mem::transmute(get(b"uc_strerror\0")),
                _library: lib,
            }
        }
    }

    /// A power cycle needs a fresh CPU and translation cache, but the same DLL/SO.
    pub fn fresh(&self) -> Self {
        Self::open_with(self.api)
    }

    fn open_with(api: &'static Api) -> Self {
        let mut handle: UcHandle = std::ptr::null_mut();
        let err = unsafe { (api.open)(UC_ARCH_ARM, UC_MODE_THUMB | UC_MODE_MCLASS, &mut handle) };
        if err != 0 {
            panic!("uc_open failed: {}", err);
        }
        Unicorn { api, handle }
    }

    pub fn strerror(&self, err: i32) -> String {
        self.ops().strerror(err)
    }

    pub fn ctl_set_cpu_model(&mut self, model: i32) {
        let err = unsafe { (self.api.ctl)(self.handle, UC_CTL_CPU_MODEL, model as u64) };
        if err != 0 {
            panic!("uc_ctl cpu_model failed: {} ({})", err, self.strerror(err));
        }
    }

    pub fn mem_map(&mut self, addr: u64, size: u64, perms: u32) {
        let err = unsafe { (self.api.mem_map)(self.handle, addr, size, perms) };
        if err != 0 {
            panic!(
                "mem_map({:#x}) failed: {} ({})",
                addr,
                err,
                self.strerror(err)
            );
        }
    }

    pub fn mem_unmap(&mut self, addr: u64, size: u64) {
        let err = unsafe { (self.api.mem_unmap)(self.handle, addr, size) };
        if err != 0 {
            panic!(
                "mem_unmap({:#x}) failed: {} ({})",
                addr,
                err,
                self.strerror(err)
            );
        }
    }

    /// Map an existing host buffer at `addr` (aliased regions share one buffer).
    pub fn mem_map_ptr(&mut self, addr: u64, size: u64, perms: u32, ptr: *mut c_void) {
        let err = unsafe { (self.api.mem_map_ptr)(self.handle, addr, size, perms, ptr) };
        if err != 0 {
            panic!(
                "mem_map_ptr({:#x}) failed: {} ({})",
                addr,
                err,
                self.strerror(err)
            );
        }
    }

    pub fn mem_read(&self, addr: u64, buf: &mut [u8]) -> Result<(), i32> {
        self.ops().mem_read(addr, buf)
    }

    pub fn mem_write(&self, addr: u64, bytes: &[u8]) -> Result<(), i32> {
        self.ops().mem_write(addr, bytes)
    }

    pub fn reg_read(&self, id: i32) -> u64 {
        self.ops().reg_read(id)
    }

    pub fn reg_write(&self, id: i32, value: u64) {
        self.ops().reg_write(id, value)
    }

    pub fn mmio_map(
        &mut self,
        addr: u64,
        size: u64,
        read_cb: *mut c_void,
        read_ud: *mut c_void,
        write_cb: *mut c_void,
        write_ud: *mut c_void,
    ) {
        let err = unsafe {
            (self.api.mmio_map)(
                self.handle,
                addr,
                size,
                read_cb,
                read_ud,
                write_cb,
                write_ud,
            )
        };
        if err != 0 {
            panic!(
                "mmio_map({:#x}) failed: {} ({})",
                addr,
                err,
                self.strerror(err)
            );
        }
    }

    pub fn hook_add(
        &mut self,
        hook_type: i32,
        cb: *mut c_void,
        ud: *mut c_void,
        begin: u64,
        end: u64,
    ) -> u64 {
        let mut id: u64 = 0;
        let err = unsafe {
            (self.api.hook_add)(
                self.handle,
                &mut id as *mut u64 as *mut *mut c_void,
                hook_type,
                cb,
                ud,
                begin,
                end,
            )
        };
        if err != 0 {
            panic!(
                "hook_add(type={}) failed: {} ({})",
                hook_type,
                err,
                self.strerror(err)
            );
        }
        id
    }

    pub fn emu_start(&mut self, begin: u64, until: u64, timeout: u64, count: usize) -> i32 {
        unsafe { (self.api.emu_start)(self.handle, begin, until, timeout, count) }
    }

    pub fn emu_stop(&mut self) {
        self.ops().emu_stop()
    }

    /// Return a callback-safe view valid until the owning engine is closed.
    pub fn ops(&self) -> UcOps {
        UcOps {
            api: self.api,
            handle: self.handle,
        }
    }

    pub fn close(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.close)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

impl Drop for Unicorn {
    fn drop(&mut self) {
        self.close();
    }
}

impl UcOps {
    pub fn strerror(&self, err: i32) -> String {
        unsafe {
            let p = (self.api.strerror)(err);
            if p.is_null() {
                format!("err {}", err)
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    pub fn mem_read(&self, addr: u64, buf: &mut [u8]) -> Result<(), i32> {
        let err =
            unsafe { (self.api.mem_read)(self.handle, addr, buf.as_mut_ptr(), buf.len() as u64) };
        if err == 0 {
            Ok(())
        } else {
            Err(err)
        }
    }

    pub fn mem_write(&self, addr: u64, bytes: &[u8]) -> Result<(), i32> {
        let err =
            unsafe { (self.api.mem_write)(self.handle, addr, bytes.as_ptr(), bytes.len() as u64) };
        if err == 0 {
            Ok(())
        } else {
            Err(err)
        }
    }

    pub fn reg_read(&self, id: i32) -> u64 {
        let mut v: u64 = 0;
        let err =
            unsafe { (self.api.reg_read)(self.handle, id, &mut v as *mut u64 as *mut c_void) };
        if err != 0 {
            panic!("reg_read({}) failed: {} ({})", id, err, self.strerror(err));
        }
        v
    }

    pub fn reg_write(&self, id: i32, value: u64) {
        let err =
            unsafe { (self.api.reg_write)(self.handle, id, &value as *const u64 as *const c_void) };
        if err != 0 {
            panic!("reg_write({}) failed: {} ({})", id, err, self.strerror(err));
        }
    }

    pub fn emu_stop(&self) {
        unsafe { (self.api.emu_stop)(self.handle) };
    }
}
