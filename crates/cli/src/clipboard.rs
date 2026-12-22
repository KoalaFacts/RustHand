//! The image on the clipboard, for pasting a screenshot into a message.

use rusthand_runtime::images::image_mime;

/// The clipboard's image as PNG bytes, when there is one.
pub fn image() -> Option<Vec<u8>> {
    os::image().filter(|data| image_mime(data) == Some("image/png"))
}

/// Run a program for its output.
#[cfg(unix)]
fn output(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = std::process::Command::new(program);
    command.args(args);
    let done = crate::gitrun::run_command(command, std::time::Duration::from_secs(10)).ok()?;
    (done.ok && !done.stdout.is_empty()).then_some(done.stdout)
}

/// macOS: osascript writes the PNG, or the TIFF that sips converts.
#[cfg(target_os = "macos")]
mod os {
    use super::output;

    pub fn image() -> Option<Vec<u8>> {
        let dir = std::env::temp_dir().join(format!("rusthand-clip-{}", rusthand_runtime::util::uuid4_hex()));
        std::fs::create_dir(&dir).ok()?;
        rusthand_runtime::brand::make_private(&dir);
        let read = |class: &str, name: &str| {
            let path = dir.join(name);
            let script = format!(
                "set f to (open for access POSIX file \"{}\" with write permission)\ntry\nwrite (the clipboard as «class \
                 {class}») to f\nend try\nclose access f",
                path.display()
            );
            let _ = output("osascript", &["-e", &script]);
            std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 0).then_some(path)
        };
        let found = read("PNGf", "clip.png").or_else(|| {
            let (tiff, png) = (read("TIFF", "clip.tiff")?, dir.join("converted.png"));
            output("sips", &["-s", "format", "png", tiff.to_str()?, "--out", png.to_str()?]);
            Some(png)
        });
        let data = found.and_then(|path| std::fs::read(path).ok());
        let _ = std::fs::remove_dir_all(dir);
        data
    }
}

/// Linux: wl-paste on Wayland, xclip on X11.
#[cfg(all(unix, not(target_os = "macos")))]
mod os {
    use super::output;

    pub fn image() -> Option<Vec<u8>> {
        let offers = |kinds: Option<Vec<u8>>| {
            String::from_utf8_lossy(&kinds.unwrap_or_default()).split_whitespace().any(|kind| kind == "image/png")
        };
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if wayland && offers(output("wl-paste", &["--list-types"])) {
            return output("wl-paste", &["--type", "image/png"]);
        }
        let get = |kind: &str| output("xclip", &["-selection", "clipboard", "-t", kind, "-o"]);
        offers(get("TARGETS")).then(|| get("image/png")).flatten()
    }
}

/// Windows: the PNG that browsers and most tools offer, else the bitmap every program can.
#[cfg(windows)]
mod os {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_DIB: u32 = 8;

    struct Open;

    impl Open {
        /// Another program may hold it for a moment.
        fn new() -> Option<Open> {
            for _ in 0..10 {
                // SAFETY: no window is named; closed when this is dropped.
                if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                    return Some(Open);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            None
        }

        fn read(&self, format: u32) -> Option<Vec<u8>> {
            // SAFETY: the clipboard is open while self lives, so the block stays; it is read within its size, and
            // unlocked after.
            unsafe {
                let block = GetClipboardData(format);
                if block.is_null() {
                    return None;
                }
                let start = GlobalLock(block) as *const u8;
                if start.is_null() {
                    return None;
                }
                let data = std::slice::from_raw_parts(start, GlobalSize(block)).to_vec();
                GlobalUnlock(block);
                Some(data)
            }
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: opened by new().
            unsafe { CloseClipboard() };
        }
    }

    pub fn image() -> Option<Vec<u8>> {
        let name: Vec<u16> = "PNG\0".encode_utf16().collect();
        // SAFETY: a name that ends in a zero.
        let png = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
        let clipboard = Open::new()?;
        let ready = clipboard.read(png).filter(|data| rusthand_runtime::images::image_mime(data) == Some("image/png"));
        ready.or_else(|| super::png_of_bitmap(&clipboard.read(CF_DIB)?))
    }
}

/// A PNG of a Windows bitmap as the clipboard holds it: a BITMAPINFOHEADER, perhaps colour masks, and rows of 24 or 32
/// bits a pixel. Screenshots are such; other kinds give nothing.
#[cfg_attr(not(windows), allow(dead_code))]
fn png_of_bitmap(dib: &[u8]) -> Option<Vec<u8>> {
    const MOST_PIXELS: usize = 200_000_000;
    let long = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let short = |at: usize| Some(u16::from_le_bytes(dib.get(at..at + 2)?.try_into().ok()?));
    let header = long(0)? as usize;
    let (width, height) = (long(4)? as i32, long(8)? as i32);
    let (bits, compression, colours) = (short(14)?, long(16)?, long(32)? as usize);
    let rows = height.unsigned_abs() as usize;
    let columns =
        usize::try_from(width).ok().filter(|w| *w > 0 && rows > 0 && w.saturating_mul(rows) <= MOST_PIXELS)?;
    // plain rows, or masks that say the same order of colours (blue, green, red)
    let masks = compression == 3;
    if header < 40 || !matches!(bits, 24 | 32) || !(compression == 0 || masks && bits == 32) {
        return None;
    }
    if masks && [long(40)?, long(44)?, long(48)?] != [0x00ff_0000, 0x0000_ff00, 0x0000_00ff] {
        return None;
    }
    let after = if masks && header == 40 { 12 } else { 0 };
    let start = header.checked_add(after)?.checked_add(colours.checked_mul(4)?)?;
    let size = usize::from(bits / 8);
    let stride = (columns * size).next_multiple_of(4);
    let pixels = dib.get(start..start.checked_add(stride.checked_mul(rows)?)?)?;
    let mut out = Vec::with_capacity(columns * rows * 3);
    for i in 0..rows {
        // rows go from the bottom up unless the height is negative
        let row = if height > 0 { rows - 1 - i } else { i };
        let row = &pixels[row * stride..][..columns * size];
        out.extend(row.chunks_exact(size).flat_map(|p| [p[2], p[1], p[0]]));
    }
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, columns as u32, rows as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().ok()?.write_image_data(&out).ok()?;
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(width: i32, height: i32, bits: u16, masks: bool, pixels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in [40, width, height] {
            out.extend(n.to_le_bytes());
        }
        out.extend(1u16.to_le_bytes());
        out.extend(bits.to_le_bytes());
        for n in [if masks { 3u32 } else { 0 }, 0, 0, 0, 0, 0] {
            out.extend(n.to_le_bytes());
        }
        if masks {
            for mask in [0x00ff_0000u32, 0xff00, 0xff] {
                out.extend(mask.to_le_bytes());
            }
        }
        out.extend(pixels);
        out
    }

    /// The size and the pixels of a PNG.
    fn decoded(data: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(data)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        (info.width, info.height, pixels)
    }

    #[test]
    fn a_bitmap_becomes_a_png_the_right_way_up() {
        // one red pixel over one blue one; the lower row comes first, and rows are filled up to four bytes
        let png = png_of_bitmap(&bitmap(1, 2, 24, false, &[255, 0, 0, 0, 0, 0, 255, 0])).unwrap();
        assert_eq!(image_mime(&png), Some("image/png"));
        assert_eq!(decoded(&png), (1, 2, vec![255, 0, 0, 0, 0, 255]));
        for masks in [false, true] {
            let png = png_of_bitmap(&bitmap(2, -1, 32, masks, &[1, 2, 3, 0, 4, 5, 6, 0])).unwrap();
            assert_eq!(decoded(&png), (2, 1, vec![3, 2, 1, 6, 5, 4]));
        }
    }

    #[test]
    fn what_is_no_whole_bitmap_gives_nothing() {
        let whole = bitmap(1, 2, 24, false, &[0; 8]);
        for end in 0..whole.len() {
            assert_eq!(png_of_bitmap(&whole[..end]), None, "{end}");
        }
        for odd in [bitmap(1, 1, 8, false, &[0; 4]), bitmap(0, 1, 24, false, &[]), bitmap(-1, 1, 24, false, &[0; 4])] {
            assert_eq!(png_of_bitmap(&odd), None);
        }
        assert_eq!(png_of_bitmap(&bitmap(i32::MAX, i32::MIN, 32, false, &[0; 4])), None);
    }
}
