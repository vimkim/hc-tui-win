//! Windows native clipboard image reader (`PNG` registered format and `CF_DIB`).

use std::io::Cursor;
use std::time::Duration;

use image::{ImageEncoder, ImageFormat};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW,
};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

use super::{
    ClipboardImage, ClipboardRead, MAX_CLIPBOARD_IMAGE_BYTES, bytes_match_image_signature,
};

const CF_DIB: u32 = 8;
const BI_BITFIELDS: u32 = 3;
const OPEN_RETRIES: usize = 8;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Option<Self> {
        for attempt in 0..OPEN_RETRIES {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Some(Self);
            }
            if attempt + 1 < OPEN_RETRIES {
                std::thread::sleep(OPEN_RETRY_DELAY);
            }
        }
        None
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

pub(super) fn read() -> ClipboardRead {
    let Some(_guard) = ClipboardGuard::open() else {
        return ClipboardRead::Unavailable("Windows clipboard is busy");
    };

    // Prefer the registered "PNG" format when available (preserves alpha and
    // skips BMP re-encoding).
    let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
    let png_fmt = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
    if png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt) } != 0 {
        match read_global_bytes(png_fmt, MAX_CLIPBOARD_IMAGE_BYTES) {
            GlobalRead::Complete(bytes) if bytes_match_image_signature("png", &bytes) => {
                return ClipboardRead::Image(ClipboardImage {
                    bytes,
                    extension: "png",
                });
            }
            GlobalRead::Oversized(prefix) if bytes_match_image_signature("png", &prefix) => {
                return ClipboardRead::TooLarge;
            }
            GlobalRead::Empty | GlobalRead::Complete(_) | GlobalRead::Oversized(_) => {}
        }
    }

    if unsafe { IsClipboardFormatAvailable(CF_DIB) } != 0 {
        match read_global_bytes(CF_DIB, MAX_CLIPBOARD_IMAGE_BYTES * 4) {
            GlobalRead::Complete(dib) => return dib_to_clipboard_read(&dib),
            GlobalRead::Oversized(_) => return ClipboardRead::TooLarge,
            GlobalRead::Empty => {}
        }
    }

    ClipboardRead::None
}

enum GlobalRead {
    Empty,
    Complete(Vec<u8>),
    Oversized(Vec<u8>),
}

fn read_global_bytes(format: u32, max_bytes: usize) -> GlobalRead {
    let handle: HANDLE = unsafe { GetClipboardData(format) };
    if handle.is_null() {
        return GlobalRead::Empty;
    }
    let size = unsafe { GlobalSize(handle) };
    if size == 0 {
        return GlobalRead::Empty;
    }
    let ptr = unsafe { GlobalLock(handle) };
    if ptr.is_null() {
        return GlobalRead::Empty;
    }
    let result = if size > max_bytes {
        let prefix_len = max_bytes.min(64);
        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), prefix_len) };
        GlobalRead::Oversized(slice.to_vec())
    } else {
        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
        GlobalRead::Complete(slice.to_vec())
    };
    unsafe {
        GlobalUnlock(handle);
    }
    result
}

/// Converts a raw Windows `CF_DIB` payload into a PNG `ClipboardRead`.
pub(super) fn dib_to_clipboard_read(dib: &[u8]) -> ClipboardRead {
    let Some(bmp) = wrap_dib_as_bmp(dib) else {
        return ClipboardRead::None;
    };
    let Ok(img) = image::load_from_memory_with_format(&bmp, ImageFormat::Bmp) else {
        return ClipboardRead::None;
    };
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut png = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(Cursor::new(&mut png));
    if encoder
        .write_image(
            rgba.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .is_err()
    {
        return ClipboardRead::None;
    }
    if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return ClipboardRead::TooLarge;
    }
    ClipboardRead::Image(ClipboardImage {
        bytes: png,
        extension: "png",
    })
}

/// Prepends a 14-byte `BITMAPFILEHEADER` to a `BITMAPINFOHEADER` DIB buffer.
fn wrap_dib_as_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?) as usize;
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;

    let palette_entries = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 && bit_count > 0 {
        1usize << bit_count
    } else {
        0
    };
    let masks_bytes = if header_size == 40 && compression == BI_BITFIELDS {
        12
    } else {
        0
    };
    let pixel_offset = 14usize
        .checked_add(header_size)?
        .checked_add(masks_bytes)?
        .checked_add(palette_entries.checked_mul(4)?)?;
    let file_size = 14usize.checked_add(dib.len())?;

    let mut bmp = Vec::with_capacity(file_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(u32::try_from(file_size).ok()?).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(u32::try_from(pixel_offset).ok()?).to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_to_png_encodes_a_2x2_32bit_dib() {
        let mut dib = Vec::with_capacity(40 + 2 * 2 * 4);
        dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
        dib.extend_from_slice(&2i32.to_le_bytes()); // biWidth
        dib.extend_from_slice(&2i32.to_le_bytes()); // biHeight (bottom-up)
        dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
        dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dib.extend_from_slice(&16u32.to_le_bytes()); // biSizeImage
        dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
        dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
        dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
        dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
        // 4 BGRA pixels
        for _ in 0..4 {
            dib.extend_from_slice(&[0x10, 0x80, 0xFF, 0xFF]);
        }

        match dib_to_clipboard_read(&dib) {
            ClipboardRead::Image(img) => {
                assert_eq!(img.extension, "png");
                assert!(bytes_match_image_signature("png", &img.bytes));
            }
            other => panic!("expected PNG image, got {other:?}"),
        }
    }
}
