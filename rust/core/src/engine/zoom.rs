//! N67CN 3.1.175 LVGL software transform for full-screen opaque snapshots.
//! The guest chooses the frame, pivot, zoom, clipping and composition. Only
//! resample its current tile, leaving other formats and transforms to LVGL.
use super::*;

pub(super) fn configure(uc: &mut Cpu, ud: *mut c_void) {
    add_code(uc, transform, ud, 0xc24a9e4);
}

const PITCH: usize = FRAME_WIDTH * 4;
const IMAGE_BYTES: usize = PITCH * FRAME_HEIGHT;

unsafe extern "C" fn transform(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let s = &mut *data.cast::<EngineState>();
    let lr = s.ops.reg_read(reg::LR);
    if lr != 0xc24f49d || s.ops.reg_read(reg::R3) != FRAME_WIDTH as u64 {
        return;
    }
    let Some(args) = s.read_array::<24>(s.ops.reg_read(reg::SP)) else { return };
    let arg = |n: usize| u32::from_le_bytes(args[n..n + 4].try_into().unwrap()) as u64;
    if arg(0) != FRAME_HEIGHT as u64 || arg(4) != FRAME_WIDTH as u64 || arg(12) != 4 {
        return;
    }
    let Some(desc) = s.read_array::<21>(arg(8)) else { return };
    let Some(area) = s.read_array::<8>(s.ops.reg_read(reg::R1)) else { return };
    let word = |buf: &[u8], n| u16::from_le_bytes([buf[n], buf[n + 1]]) as usize;
    let zoom = word(&desc, 2);
    let (px, py) = (word(&desc, 4), word(&desc, 6));
    if word(&desc, 0) != 0 || !(1..=256).contains(&zoom) || desc[20] & 1 == 0
        || px >= FRAME_WIDTH || py >= FRAME_HEIGHT
    {
        return;
    }
    let (x, y) = (word(&area, 0), word(&area, 2));
    let (right, bottom) = (word(&area, 4), word(&area, 6));
    if x > right || right >= FRAME_WIDTH || y > bottom || bottom >= FRAME_HEIGHT {
        return;
    }
    let (width, height) = (right + 1 - x, bottom + 1 - y);
    let count = width * height;
    if count > FRAME_WIDTH { return; }

    // These three buffers are disjoint PSRAM allocations in the software renderer.
    let range = |addr: u64, size: usize| {
        let start = addr.checked_sub(0x3c00_0000)? as usize;
        let end = start.checked_add(size)?;
        (end <= s.psram.len()).then_some(start..end)
    };
    let Some(src) = range(s.ops.reg_read(reg::R2), IMAGE_BYTES) else { return };
    let Some(dst) = range(arg(16), count * 4) else { return };
    let Some(mask) = range(arg(20), count) else { return };
    let overlaps = |a: &std::ops::Range<usize>, b: &std::ops::Range<usize>| {
        a.start < b.end && b.start < a.end
    };
    if overlaps(&src, &dst) || overlaps(&src, &mask) || overlaps(&dst, &mask) { return; }

    let mut colors = [0; PITCH];
    let mut alpha = [0; FRAME_WIDTH];
    // Outside the source LVGL clears only the mask; preserve the color bytes.
    colors[..count * 4].copy_from_slice(&s.psram[dst.clone()]);
    let image = &s.psram[src];
    let inverse = 65536 / zoom as i32;
    for j in 0..height {
        let sy = (y + j) as i32 * inverse + py as i32 * (256 - inverse);
        for i in 0..width {
            let sx = (x + i) as i32 * inverse + px as i32 * (256 - inverse);
            let n = j * width + i;
            alpha[n] = sample(image, sx, sy, &mut colors[n * 4..n * 4 + 4]);
        }
    }
    s.psram[dst].copy_from_slice(&colors[..count * 4]);
    s.psram[mask].copy_from_slice(&alpha[..count]);
    s.ops.reg_write(reg::PC, lr);
}

// 8.8 source coordinates. This renderer averages the two axis filters, with
// separate rounding on each mix. At the boundary only coverage is filtered.
fn sample(image: &[u8], sx: i32, sy: i32, out: &mut [u8]) -> u8 {
    let (x, y) = (sx >> 8, sy >> 8);
    if !(0..FRAME_WIDTH as i32).contains(&x) || !(0..FRAME_HEIGHT as i32).contains(&y) {
        return 0;
    }
    let axis = |v: i32| {
        let f = v & 255;
        if f < 128 { (-1, (127 - f) * 2) } else { (1, (f - 128) * 2) }
    };
    let (dx, wx) = axis(sx);
    let (dy, wy) = axis(sy);
    let pixel = |x: i32, y: i32| {
        let offset = y as usize * PITCH + x as usize * 4;
        &image[offset..offset + 4]
    };
    let center = pixel(x, y);
    out.copy_from_slice(center);
    if !(0..FRAME_WIDTH as i32).contains(&(x + dx)) { return (254 - wx) as u8; }
    if !(0..FRAME_HEIGHT as i32).contains(&(y + dy)) { return (254 - wy) as u8; }
    let horizontal = pixel(x + dx, y);
    let vertical = pixel(x, y + dy);
    if center != horizontal || center != vertical {
        for c in 0..3 {
            let a = mix_channel(horizontal[c], center[c], wx as u32);
            let b = mix_channel(vertical[c], center[c], wy as u32);
            out[c] = mix_channel(a, b, 127);
        }
        out[3] = 255;
    }
    255
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_tiles_match_firmware_colors_and_coverage() {
        let image: Vec<u8> = (0..IMAGE_BYTES).map(|i| (i * 13 + i / 23) as u8).collect();
        // Reference CRCs from the stock transform on this synthetic texture.
        for (x, y, w, h, zoom, px, py, crc) in [
            (0, 10, 336, 1, 254, 168, 240, 0x60e3f598),
            (0, 240, 336, 1, 254, 168, 240, 0xe764d598),
            (44, 100, 80, 4, 57, 60, 60, 0xb01b30bf),
            (0, 0, 336, 1, 254, 168, 240, 0xb605a8fa),
            (0, 0, 336, 1, 256, 168, 240, 0x2bc76d4d),
            (4, 172, 327, 1, 175, 200, 200, 0xb0b60fc3),
            (0, 478, 336, 1, 255, 168, 240, 0x06199d86),
            (0, 1, 336, 1, 255, 168, 240, 0xae3c2958),
        ] {
            let mut rgba = vec![0x42; (w * h * 4) as usize];
            let mut mask = Vec::new();
            let inverse = 65536 / zoom;
            for (n, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let sx = (x + n as i32 % w - px) * inverse + px * 256;
                let sy = (y + n as i32 / w - py) * inverse + py * 256;
                mask.push(sample(&image, sx, sy, pixel));
            }
            rgba.extend(mask);
            assert_eq!(crc32fast::hash(&rgba), crc);
        }
    }
}
