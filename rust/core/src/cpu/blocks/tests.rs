use super::*;
use crate::cpu::{reg, CpuHandle, CpuOps, Hook};
use std::ffi::c_void;

fn put(cpu: &Cpu, pc: u64, words: &[u16]) {
    let bytes = words
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect::<Vec<_>>();
    cpu.mem_write(pc, &bytes).unwrap();
}

fn machine(words: &[u16]) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.mem_map(0x1000, 4096);
    put(&cpu, 0x1000, words);
    cpu
}

#[test]
fn lowered_thumb_encodings_match_the_instruction_decoder() {
    let mut slow = machine(&[]);
    let mut fast = machine(&[]);
    // Test every specialized encoding, including both signs of branch offsets,
    // all register combinations and the edge between byte and word offsets.
    for bits in 0..0xe800 {
        let op = Op::decode(bits);
        if matches!(op.kind, Kind::Narrow) {
            continue;
        }
        for seed in [0x1000u32, 0, 0x7fff_ffff, 0xffff_ffff] {
            for cpu in [&mut slow, &mut fast] {
                cpu.r = std::array::from_fn(|i| seed.wrapping_add(i as u32 * 8));
                cpu.r[15] = 0x1084;
                cpu.xpsr = seed | 1 << 24;
                cpu.new_block = false;
                cpu.fault.set(None);
            }
            let expected = slow.narrow(0x1082, bits as u16);
            let actual = op.apply(&mut fast, 0x1082);
            let state = |c: &Cpu| (c.r, c.xpsr, c.new_block, c.fault.get());
            assert_eq!(
                (actual, state(&fast)),
                (expected, state(&slow)),
                "{bits:04x}"
            );
            if matches!(op.kind, Kind::Store) && actual.is_ok() {
                let mut a = [0; 4096];
                let mut b = [0; 4096];
                slow.bus.read(0x1000, &mut a).unwrap();
                fast.bus.read(0x1000, &mut b).unwrap();
                assert!(a == b, "store {bits:04x}");
            }
        }
    }
}

#[test]
fn budgets_preserve_taken_branches_and_straight_line_boundaries() {
    let mut cpu = machine(&[0x3001; 130]);
    assert_eq!(cpu.run_slice(0x1001, 0, 1), 0);
    assert_eq!((cpu.r[0], cpu.r[15]), (64, 0x1080));
    assert_eq!(cpu.run_slice(0x1081, 33, 1), 0);
    assert_eq!((cpu.r[0], cpu.r[15]), (97, 0x10c2));
    put(&cpu, 0x1000, &[0x3001, 0xe7fd]);
    assert_eq!(cpu.run_slice(0x1001, 0, 4), 0);
    assert_eq!((cpu.r[0], cpu.r[15]), (101, 0x1000));
    assert_eq!(cpu.run_slice(0x1001, 0, 0), 0);
    assert_eq!((cpu.r[0], cpu.r[15]), (101, 0x1000));
}

#[test]
fn writes_through_alias_change_the_very_next_instruction() {
    let mut ram = [0u8; 4096];
    let mut cpu = Cpu::new();
    for addr in [0x1000, 0x8000] {
        unsafe { cpu.mem_map_ptr(addr, 4096, ram.as_mut_ptr().cast()) };
    }
    // STRH r0,[r1]; MOVS r2,#1; ADDS r2,#1.
    put(&cpu, 0x1000, &[0x8008, 0x2201, 0x3201]);
    cpu.reg_write(reg::R1, 0x8002);
    cpu.reg_write(reg::R0, 0x222a);
    assert_eq!(cpu.run(0x1001, 3), 0);
    assert_eq!(cpu.r[2], 43);
    // A board write can change the width of an already translated instruction.
    put(&cpu, 0x8000, &[0xf240, 0x027b]);
    assert_eq!(cpu.run(0x1001, 2), 0);
    assert_eq!(cpu.r[2], 124);
    put(&cpu, 0x8002, &[0x0201]);
    assert_eq!(cpu.run(0x1001, 2), 0);
    assert_eq!(cpu.r[2], 2);
    put(&cpu, 0x1000, &[0xa300, 0x3301]); // ADR depends on the virtual PC
    for pc in [0x1000, 0x8000] {
        assert_eq!(cpu.run(pc | 1, 2), 0);
        assert_eq!(cpu.r[3], pc as u32 + 5);
    }
}

#[test]
fn page_tail_does_not_speculate_a_fault_or_reuse_a_second_mapping() {
    let mut cpu = machine(&[]);
    put(&cpu, 0x1ffa, &[0x2000, 0x3001]);
    put(&cpu, 0x1ffe, &[0xf240]);
    assert_eq!(cpu.run(0x1ffb, 2), 0);
    assert_eq!((cpu.fault.get(), cpu.r[15]), (None, 0x1ffe));
    assert_eq!(cpu.run(0x1ffb, 3), 8);
    assert_eq!((cpu.fault.get(), cpu.r[15]), (Some(0x2000), 0x1ffe));
    for value in [7, 99] {
        cpu.mem_map(0x2000, 4096);
        put(&cpu, 0x2000, &[0x0100 + value, 0x3101]);
        assert_eq!(cpu.run(0x1ffb, 4), 0);
        assert_eq!(cpu.r[1], u32::from(value) + 1);
        cpu.mem_unmap(0x2000, 4096);
    }
    cpu.mem_unmap(0x1000, 4096);
    assert_eq!(cpu.run(0x1ffb, 2), 8);
    assert_eq!(cpu.fault.get(), Some(0x1ffa));
}

#[test]
fn flash_aliases_share_page_epochs_but_other_pages_stay_valid() {
    let mut cpu = Cpu::new();
    let mut flash = vec![0; 8192];
    unsafe { cpu.map_flash(&[0x1000, 0x8000], &mut flash) };

    let page0 = cpu.bus.code_epoch(0x1001);
    let page1 = cpu.bus.code_epoch(0x2001);
    assert_eq!(page0, 1);
    assert_eq!(page1, 1);

    cpu.mem_write(0x8000, &[0xaa]).unwrap();
    assert_ne!(cpu.bus.code_epoch(0x1001), page0);
    assert_eq!(cpu.bus.code_epoch(0x2001), page1);

    cpu.mem_write(0x9000, &[0xbb]).unwrap();
    assert_ne!(cpu.bus.code_epoch(0x2001), page1);
}

#[test]
fn installing_a_hook_in_a_hot_block_stops_before_the_instruction() {
    unsafe extern "C" fn stop(_: CpuHandle, _: u64, bytes: u32, data: *mut c_void) {
        let ops = &*data.cast::<CpuOps>();
        ops.reg_write(reg::R3, u64::from(bytes));
        ops.emu_stop();
    }
    let mut cpu = machine(&[0x2001, 0xf240, 0x007b, 0x3001]);
    assert_eq!(cpu.run(0x1001, 3), 0);
    assert_eq!(cpu.r[0], 124);
    let mut ops = cpu.ops();
    cpu.hook_add(
        Hook::Code(stop),
        (&mut ops as *mut CpuOps).cast(),
        0x1002,
        0x1002,
    );
    assert_eq!(cpu.run(0x1001, 3), 0);
    assert_eq!((cpu.r[0], cpu.r[3], cpu.r[15]), (1, 4, 0x1002));
}

#[test]
fn device_reads_are_live_and_fetch_never_calls_the_device() {
    unsafe extern "C" fn read(_: CpuHandle, _: u64, _: u32, ctx: *mut c_void) -> u64 {
        let reads = &mut *ctx.cast::<u64>();
        *reads += 1;
        *reads
    }
    unsafe extern "C" fn write(_: CpuHandle, _: u64, _: u32, _: u64, _: *mut c_void) {}
    let mut reads = 0u64;
    let mut cpu = machine(&[0x6808, 0x3001]);
    cpu.mmio_map(
        0x3000,
        4096,
        read,
        (&mut reads as *mut u64).cast(),
        write,
        std::ptr::null_mut(),
    );
    cpu.reg_write(reg::R1, 0x3000);
    for i in 1..=3 {
        assert_eq!(cpu.run(0x1001, 2), 0);
        assert_eq!((reads, cpu.r[0]), (i, i as u32 + 1));
    }
    assert_eq!(cpu.run(0x3001, 2), 8);
    assert_eq!(reads, 3);
}

#[test]
fn exceptions_keep_the_failing_pc_and_allow_a_patched_retry() {
    let mut cpu = machine(&[0x2007, 0x680a, 0x3201]);
    cpu.reg_write(reg::R1, 0x4000);
    assert_eq!(cpu.run(0x1001, 3), 6);
    assert_eq!(
        (cpu.r[0], cpu.r[15], cpu.fault.get()),
        (7, 0x1002, Some(0x4000))
    );
    put(&cpu, 0x1002, &[0xde00]);
    assert_eq!(cpu.run(0x1001, 3), 10);
    assert_eq!((cpu.r[15], cpu.instruction), (0x1002, 0xde00));
    put(&cpu, 0x1002, &[0x2207]);
    assert_eq!(cpu.run(0x1003, 2), 0);
    assert_eq!(cpu.r[2], 8);
}
