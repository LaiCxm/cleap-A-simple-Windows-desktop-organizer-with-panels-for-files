use std::{ffi::c_void, ptr, slice};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, SIZE},
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
};

pub(crate) const DESKTOP_SURFACE_TINT: [u32; 3] = [32, 42, 56];

pub(crate) fn on_matte(matte: u8, rgb: [u32; 3], alpha: u32) -> u32 {
    let [r, g, b] =
        rgb.map(|channel| (channel * alpha + u32::from(matte) * (255 - alpha) + 127) / 255);
    r | (g << 8) | (b << 16)
}

pub(crate) fn desktop_surface(matte: u8, receiving_drop: bool) -> u32 {
    on_matte(
        matte,
        DESKTOP_SURFACE_TINT,
        if receiving_drop { 165 } else { 85 },
    )
}

pub struct Frame {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: *mut u32,
    size: SIZE,
}

impl Frame {
    fn new(reference: HDC, width: i32, height: i32) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(reference);
            if dc.is_null() {
                return None;
            }
            let mut pixels: *mut c_void = ptr::null_mut();
            let bitmap =
                CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut pixels, ptr::null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return None;
            }
            Some(Self {
                dc,
                bitmap,
                previous,
                pixels: pixels.cast(),
                size: SIZE {
                    cx: width,
                    cy: height,
                },
            })
        }
    }

    pub fn render(
        reference: HDC,
        width: i32,
        height: i32,
        mut paint: impl FnMut(HDC, u8),
    ) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let black = Self::new(reference, width, height)?;
        let white = Self::new(reference, width, height)?;
        paint(black.dc, 0);
        paint(white.dc, 255);
        // GDI does not populate the DIB's alpha channel for text and brushes.
        // The difference between black and white composites gives the coverage.
        unsafe {
            GdiFlush();
            let len = width as usize * height as usize;
            let black_pixels = slice::from_raw_parts_mut(black.pixels, len);
            let white_pixels = slice::from_raw_parts(white.pixels, len);
            for (black, &white) in black_pixels.iter_mut().zip(white_pixels) {
                *black = premultiplied(*black, white);
            }
        }
        Some(black)
    }

    pub fn present(&self, hwnd: HWND) -> bool {
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                ptr::null_mut(),
                ptr::null(),
                &self.size,
                self.dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            ) != 0
        }
    }

    pub fn size(&self) -> SIZE {
        self.size
    }

    pub fn has_large_artwork(&self, minimum: i32) -> bool {
        let mut bounds = [self.size.cx, self.size.cy, 0, 0];
        for (i, &pixel) in self.pixels().iter().enumerate() {
            if pixel >> 24 < 16 {
                continue;
            }
            let x = i as i32 % self.size.cx;
            let y = i as i32 / self.size.cx;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x + 1);
            bounds[3] = bounds[3].max(y + 1);
        }
        (bounds[2] - bounds[0]).max(bounds[3] - bounds[1]) > minimum
    }

    fn pixels(&self) -> &[u32] {
        unsafe { slice::from_raw_parts(self.pixels, (self.size.cx * self.size.cy) as usize) }
    }

    pub fn resized(&self, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let result = Self::new(ptr::null_mut(), width, height)?;
        let source = self.pixels();
        let pixels = unsafe { slice::from_raw_parts_mut(result.pixels, (width * height) as usize) };
        for (y, row) in pixels.chunks_exact_mut(width as usize).enumerate() {
            let (top, bottom) = sample_interval(y as i32, self.size.cy, height);
            for (x, pixel) in row.iter_mut().enumerate() {
                let (left, right) = sample_interval(x as i32, self.size.cx, width);
                let mut sum = [0.0; 4];
                for sy in top.floor() as usize..bottom.ceil() as usize {
                    let wy = overlap(top, bottom, sy);
                    for sx in left.floor() as usize..right.ceil() as usize {
                        let weight = wy * overlap(left, right, sx);
                        let sample = source[sy * self.size.cx as usize + sx];
                        for (channel, total) in sum.iter_mut().enumerate() {
                            *total += weight * ((sample >> (channel * 8)) & 255) as f32;
                        }
                    }
                }
                let area = (right - left) * (bottom - top);
                *pixel = sum.iter().enumerate().fold(0, |value, (channel, total)| {
                    value | (((total / area).round() as u32) << (channel * 8))
                });
            }
        }
        Some(result)
    }

    pub fn blend_at(&self, dc: HDC, x: i32, y: i32) -> bool {
        let SIZE { cx, cy } = self.size;
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        unsafe { GdiAlphaBlend(dc, x, y, cx, cy, self.dc, 0, 0, cx, cy, blend) != 0 }
    }
}

fn sample_interval(pixel: i32, source: i32, destination: i32) -> (f32, f32) {
    let scale = source as f32 / destination as f32;
    if source >= destination {
        (pixel as f32 * scale, ((pixel + 1) as f32 * scale).min(source as f32))
    } else {
        // A one-pixel footprint centered on the sample gives linear interpolation.
        let start = ((pixel as f32 + 0.5) * scale - 0.5).clamp(0.0, (source - 1) as f32);
        (start, start + 1.0)
    }
}

fn overlap(start: f32, end: f32, pixel: usize) -> f32 {
    end.min((pixel + 1) as f32) - start.max(pixel as f32)
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn premultiplied(black: u32, white: u32) -> u32 {
    let coverage = [0, 8, 16]
        .into_iter()
        .map(|shift| {
            let dark = (black >> shift) & 255;
            let light = (white >> shift) & 255;
            255 - light.saturating_sub(dark)
        })
        .max()
        .unwrap();
    black & 0x00ff_ffff | coverage << 24
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_and_foreground_keep_independent_opacity() {
        assert_eq!(premultiplied(0, 0xf3f3f3), 0x0c00_0000);
        assert_eq!(premultiplied(0xfafcfe, 0xfafcfe), 0xfffa_fcfe);
        assert_eq!(premultiplied(0x808080, 0xffffff), 0x8080_8080);
    }

    #[test]
    fn icon_scaling_preserves_premultiplied_color_at_transparent_edges() {
        let source = Frame::render(ptr::null_mut(), 2, 1, |dc, matte| unsafe {
            let matte = u32::from(matte) * 0x010101;
            SetPixelV(dc, 0, 0, 0x000000ff);
            SetPixelV(dc, 1, 0, matte);
        })
        .unwrap();
        let smaller = source.resized(1, 1).unwrap();
        assert_eq!(smaller.pixels(), &[0x8080_0000]);
        let larger = source.resized(3, 1).unwrap();
        assert_eq!(larger.pixels(), &[0xffff_0000, 0x8080_0000, 0]);
    }
}
