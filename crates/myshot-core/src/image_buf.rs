use crate::geometry::Rect;
use crate::{MyShotError, Result};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 32-bit BGRA 图像缓冲（小端序下每像素 [B, G, R, A]，直接兼容 X11 ZPixmap 与 Cairo Format::ARgb32）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgraImage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl BgraImage {
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), (width as usize) * (height as usize) * 4);
        Self { width, height, data }
    }

    pub fn filled(width: u32, height: u32, b: u8, g: u8, r: u8, a: u8) -> Self {
        let len = (width as usize) * (height as usize) * 4;
        let mut data = vec![0u8; len];
        for px in data.chunks_exact_mut(4) {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = a;
        }
        Self { width, height, data }
    }

    pub fn stride(&self) -> usize {
        (self.width as usize) * 4
    }

    #[inline]
    pub fn pixel_rgb(&self, x: i32, y: i32) -> Option<(u8, u8, u8)> {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        Some((self.data[idx + 2], self.data[idx + 1], self.data[idx]))
    }

    pub fn crop(&self, rect: Rect) -> Self {
        let bounds = Rect::new(0, 0, self.width, self.height);
        let clipped = match rect.intersect(&bounds) {
            Some(r) => r,
            None => return Self::filled(1, 1, 0, 0, 0, 255),
        };
        let dst_stride = (clipped.w as usize) * 4;
        let src_stride = self.stride();
        let mut out = vec![0u8; dst_stride * (clipped.h as usize)];
        for row in 0..clipped.h as usize {
            let src_off = ((clipped.y as usize) + row) * src_stride + (clipped.x as usize) * 4;
            let dst_off = row * dst_stride;
            out[dst_off..dst_off + dst_stride]
                .copy_from_slice(&self.data[src_off..src_off + dst_stride]);
        }
        Self::new(clipped.w, clipped.h, out)
    }

    pub fn rotate_90_cw(&self) -> Self {
        let new_w = self.height;
        let new_h = self.width;
        let mut out = vec![0u8; (new_w as usize) * (new_h as usize) * 4];
        for y in 0..self.height as usize {
            for x in 0..self.width as usize {
                let src_idx = (y * (self.width as usize) + x) * 4;
                let dst_x = (self.height as usize) - 1 - y;
                let dst_y = x;
                let dst_idx = (dst_y * (new_w as usize) + dst_x) * 4;
                out[dst_idx..dst_idx + 4].copy_from_slice(&self.data[src_idx..src_idx + 4]);
            }
        }
        Self::new(new_w, new_h, out)
    }

    /// 高质量双线性重采样缩放（用于分数缩放环境下按物理显示器分辨率导出）
    pub fn resize_bilinear(&self, new_w: u32, new_h: u32) -> Self {
        let new_w = new_w.max(1);
        let new_h = new_h.max(1);
        if new_w == self.width && new_h == self.height {
            return self.clone();
        }

        let mut out = vec![0u8; (new_w as usize) * (new_h as usize) * 4];
        let x_ratio = self.width as f64 / new_w as f64;
        let y_ratio = self.height as f64 / new_h as f64;
        let sw = self.width as usize;
        let sh = self.height as usize;

        for dy in 0..new_h as usize {
            let sy = ((dy as f64 + 0.5) * y_ratio - 0.5).clamp(0.0, (sh - 1) as f64);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let fy = sy - y0 as f64;

            for dx in 0..new_w as usize {
                let sx = ((dx as f64 + 0.5) * x_ratio - 0.5).clamp(0.0, (sw - 1) as f64);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let fx = sx - x0 as f64;

                let i00 = (y0 * sw + x0) * 4;
                let i10 = (y0 * sw + x1) * 4;
                let i01 = (y1 * sw + x0) * 4;
                let i11 = (y1 * sw + x1) * 4;

                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                let dst = (dy * (new_w as usize) + dx) * 4;
                for c in 0..4 {
                    let v = self.data[i00 + c] as f64 * w00
                        + self.data[i10 + c] as f64 * w10
                        + self.data[i01 + c] as f64 * w01
                        + self.data[i11 + c] as f64 * w11;
                    out[dst + c] = v.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        Self::new(new_w, new_h, out)
    }

    pub fn encode_png(&self) -> Result<Vec<u8>> {
        let mut rgba = Vec::with_capacity(self.data.len());
        for px in self.data.chunks_exact(4) {
            rgba.push(px[2]); // R
            rgba.push(px[1]); // G
            rgba.push(px[0]); // B
            rgba.push(px[3]); // A
        }
        let mut buf = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut buf, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&rgba)?;
        }
        Ok(buf)
    }

    pub fn decode_png(bytes: &[u8]) -> Result<Self> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf)?;
        let src = &buf[..info.buffer_size()];
        let w = info.width;
        let h = info.height;
        let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);

        match info.color_type {
            png::ColorType::Rgba => {
                for px in src.chunks_exact(4) {
                    bgra.push(px[2]);
                    bgra.push(px[1]);
                    bgra.push(px[0]);
                    bgra.push(px[3]);
                }
            }
            png::ColorType::Rgb => {
                for px in src.chunks_exact(3) {
                    bgra.push(px[2]);
                    bgra.push(px[1]);
                    bgra.push(px[0]);
                    bgra.push(255);
                }
            }
            png::ColorType::GrayscaleAlpha => {
                for px in src.chunks_exact(2) {
                    bgra.push(px[0]);
                    bgra.push(px[0]);
                    bgra.push(px[0]);
                    bgra.push(px[1]);
                }
            }
            png::ColorType::Grayscale => {
                for &g in src {
                    bgra.push(g);
                    bgra.push(g);
                    bgra.push(g);
                    bgra.push(255);
                }
            }
            other => {
                return Err(MyShotError::Other(format!(
                    "不支持的 PNG 颜色类型: {other:?}"
                )));
            }
        }
        Ok(Self::new(w, h, bgra))
    }

    pub fn save_png(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = self.encode_png()?;
        fs::write(path, bytes)?;
        Ok(())
    }

    pub fn load_png(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)?;
        Self::decode_png(&bytes)
    }

    /// 导出 24-bit BMP 字节流（兼容部分只请求 image/bmp 的旧应用粘贴）
    pub fn encode_bmp(&self) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let row_bytes = w * 3;
        let pad = (4 - (row_bytes % 4)) % 4;
        let stride = row_bytes + pad;
        let pixel_size = stride * h;
        let file_size = 54 + pixel_size;

        let mut out = Vec::with_capacity(file_size);
        // BITMAPFILEHEADER (14 bytes)
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        // BITMAPINFOHEADER (40 bytes)
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(self.width as i32).to_le_bytes());
        out.extend_from_slice(&(self.height as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(pixel_size as u32).to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        // Bottom-up BGR rows
        for y in (0..h).rev() {
            let row_start = y * w * 4;
            for x in 0..w {
                let idx = row_start + x * 4;
                out.push(self.data[idx]);
                out.push(self.data[idx + 1]);
                out.push(self.data[idx + 2]);
            }
            for _ in 0..pad {
                out.push(0);
            }
        }
        out
    }
}

pub fn runtime_dir() -> Result<PathBuf> {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("myshot");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn write_temp_png(prefix: &str, png_bytes: &[u8]) -> Result<PathBuf> {
    let dir = runtime_dir()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let path = dir.join(format!("{prefix}_{pid}_{nanos}.png"));
    fs::write(&path, png_bytes)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_png_roundtrip_crop_rotate() {
        let mut img = BgraImage::filled(10, 6, 10, 20, 30, 255);
        // Set pixel (2, 1) to RGB(200, 100, 50)
        let idx = (1 * 10 + 2) * 4;
        img.data[idx] = 50;
        img.data[idx + 1] = 100;
        img.data[idx + 2] = 200;
        img.data[idx + 3] = 255;

        let png = img.encode_png().unwrap();
        let decoded = BgraImage::decode_png(&png).unwrap();
        assert_eq!(decoded, img);
        assert_eq!(decoded.pixel_rgb(2, 1), Some((200, 100, 50)));

        let cropped = decoded.crop(Rect::new(2, 1, 4, 3));
        assert_eq!(cropped.width, 4);
        assert_eq!(cropped.height, 3);
        assert_eq!(cropped.pixel_rgb(0, 0), Some((200, 100, 50)));

        let rot = cropped.rotate_90_cw();
        assert_eq!(rot.width, 3);
        assert_eq!(rot.height, 4);
        assert_eq!(rot.pixel_rgb(2, 0), Some((200, 100, 50)));
    }
}
