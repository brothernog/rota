//! ROTA's look on the window the title presents to, as the launcher has it:
//! a dark title bar in the launcher's colours, "ROTA" for its text and the
//! launcher's mark (`launcher/icon.py`, drawn again here) for its icon. The
//! native frame stays, so moving, resizing, minimizing, closing and
//! fullscreen work as before. The frame rate is in the overlay and the log,
//! not in the title bar.

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, HICON, ICON_BIG, ICON_SMALL, ICONINFO, PostMessageW, SetWindowTextW,
    WM_SETICON,
};
use windows_sys::core::w;

/// The launcher's colours (`launcher/chrome.py`), as 0x00BBGGRR.
const BAR: u32 = 0x001A_0E0A; // (10, 14, 26)
const TEXT: u32 = 0x00F6_F2F0; // (240, 242, 246)

const TILE: [u8; 3] = [17, 24, 42];
const RING: [u8; 3] = [240, 242, 246];
const DOT: [u8; 3] = [255, 98, 88];

/// Dresses `hwnd` once. Setting the text waits for the window's thread (a
/// title thread, which may not pump for a while), so a thread of ours does
/// it and presenting never waits.
pub(crate) fn dress(hwnd: usize) {
    let _ = std::thread::Builder::new()
        .name("victory-caption".into())
        .spawn(move || {
            let hwnd = hwnd as HWND;
            // Dark mode: Windows 10 2004 and later; the colours: Windows 11
            // (refused before, which leaves the dark bar).
            for (attribute, value) in [
                (DWMWA_USE_IMMERSIVE_DARK_MODE, 1u32),
                (DWMWA_CAPTION_COLOR, BAR),
                (DWMWA_TEXT_COLOR, TEXT),
            ] {
                // SAFETY: a window handle and a 4-byte value.
                unsafe {
                    DwmSetWindowAttribute(hwnd, attribute as u32, (&raw const value).cast(), 4);
                }
            }
            // SAFETY: a window handle and a NUL-terminated text.
            unsafe { SetWindowTextW(hwnd, w!("ROTA")) };
            for (which, size) in [(ICON_BIG, 32), (ICON_SMALL, 16)] {
                if let Some(icon) = icon(size) {
                    // SAFETY: a window handle and an icon of ours, kept for the process.
                    unsafe { PostMessageW(hwnd, WM_SETICON, which as usize, icon as isize) };
                }
            }
        });
}

/// The mark's colour at unit coordinates (0..1, y down); `None` outside the
/// rounded tile.
fn mark(u: f32, v: f32) -> Option<[u8; 3]> {
    let (x, y) = (u - 0.5, 0.5 - v);
    let r = 0.22;
    let (dx, dy) = ((x.abs() - (0.5 - r)).max(0.0), (y.abs() - (0.5 - r)).max(0.0));
    if x.abs().max(y.abs()) > 0.5 || dx * dx + dy * dy > r * r {
        return None;
    }
    let a = 45f32.to_radians();
    let to_dot = (x - 0.28 * a.cos()).hypot(y - 0.28 * a.sin());
    if to_dot < 0.09 {
        return Some(DOT);
    }
    if to_dot >= 0.135 && (x.hypot(y) - 0.28).abs() < 0.05 {
        return Some(RING);
    }
    Some(TILE)
}

/// `size` x `size` BGRA pixels of the mark, top row first, 4x4 supersampled.
fn pixels(size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size * size * 4);
    for py in 0..size {
        for px in 0..size {
            let (mut sum, mut hits) = ([0u32; 3], 0u32);
            for s in 0..16 {
                let u = (px as f32 + ((s % 4) as f32 + 0.5) / 4.0) / size as f32;
                let v = (py as f32 + ((s / 4) as f32 + 0.5) / 4.0) / size as f32;
                if let Some(c) = mark(u, v) {
                    hits += 1;
                    (0..3).for_each(|i| sum[i] += u32::from(c[i]));
                }
            }
            let c = sum.map(|s| s.checked_div(hits).unwrap_or(0) as u8);
            out.extend_from_slice(&[c[2], c[1], c[0], (hits * 255 / 16) as u8]);
        }
    }
    out
}

fn icon(size: usize) -> Option<HICON> {
    let bgra = pixels(size);
    let mask = vec![0u8; size.div_ceil(16) * 2 * size];
    let n = size as i32;
    // SAFETY: bitmaps of the given size from buffers that outlive the calls;
    // the icon copies them, so they are deleted after.
    unsafe {
        let color = CreateBitmap(n, n, 1, 32, bgra.as_ptr().cast());
        let mono = CreateBitmap(n, n, 1, 1, mask.as_ptr().cast());
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mono,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mono);
        (!icon.is_null()).then_some(icon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_has_its_parts() {
        assert_eq!(mark(0.0, 0.0), None, "a rounded corner is outside");
        assert_eq!(mark(0.5, 0.5), Some(TILE), "the middle is tile");
        assert_eq!(mark(0.5, 0.5 + 0.28), Some(RING), "the ring passes below the middle");
        let a = 45f32.to_radians();
        assert_eq!(mark(0.5 + 0.28 * a.cos(), 0.5 - 0.28 * a.sin()), Some(DOT), "the dot, top right");
    }

    #[test]
    fn edges_are_blended() {
        let p = pixels(32);
        assert_eq!(p.len(), 32 * 32 * 4);
        assert_eq!(p[3], 0, "the corner pixel is transparent");
        assert!(p.chunks(4).any(|c| c[3] > 0 && c[3] < 255), "some edge pixel is partly covered");
    }
}
