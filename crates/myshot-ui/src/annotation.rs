use myshot_core::image_buf::BgraImage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    None,
    Rect,
    Ellipse,
    Arrow,
    Brush,
    Mosaic,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RgbaColor {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

impl RgbaColor {
    pub const fn from_rgb_u8(r: u8, g: u8, b: u8) -> Self {
        Self {
            r: r as f64 / 255.0,
            g: g as f64 / 255.0,
            b: b as f64 / 255.0,
            a: 1.0,
        }
    }

    pub fn to_css_hex(&self) -> String {
        format!(
            "#{:02X}{:02X}{:02X}",
            (self.r * 255.0).round() as u8,
            (self.g * 255.0).round() as u8,
            (self.b * 255.0).round() as u8
        )
    }
}

pub const PRESET_COLORS: [RgbaColor; 8] = [
    RgbaColor::from_rgb_u8(255, 59, 48),  // 红
    RgbaColor::from_rgb_u8(255, 149, 0),  // 橙
    RgbaColor::from_rgb_u8(255, 214, 10), // 黄
    RgbaColor::from_rgb_u8(52, 199, 89),  // 绿
    RgbaColor::from_rgb_u8(0, 180, 255),  // 青蓝
    RgbaColor::from_rgb_u8(175, 82, 222), // 紫
    RgbaColor::from_rgb_u8(255, 255, 255),// 白
    RgbaColor::from_rgb_u8(28, 28, 32),   // 黑
];

/// 所有坐标均为底图图像自身的像素坐标（0..img.width, 0..img.height）
#[derive(Debug, Clone)]
pub enum AnnotationItem {
    Rect {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        color: RgbaColor,
        stroke_width: f64,
    },
    Ellipse {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        color: RgbaColor,
        stroke_width: f64,
    },
    Arrow {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        color: RgbaColor,
        stroke_width: f64,
    },
    Brush {
        points: Vec<(f64, f64)>,
        color: RgbaColor,
        stroke_width: f64,
    },
    Mosaic {
        points: Vec<(f64, f64)>,
        brush_radius: f64,
        block_size: i32,
    },
    Text {
        x: f64,
        y: f64,
        text: String,
        color: RgbaColor,
        font_size_px: f64,
    },
}

#[derive(Debug, Default, Clone)]
pub struct AnnotationStack {
    pub items: Vec<AnnotationItem>,
    pub redo_stack: Vec<AnnotationItem>,
    pub active: Option<AnnotationItem>,
}

impl AnnotationStack {
    pub fn push(&mut self, item: AnnotationItem) {
        self.items.push(item);
        self.redo_stack.clear();
    }

    pub fn commit_active(&mut self) {
        if let Some(item) = self.active.take() {
            let valid = match &item {
                AnnotationItem::Rect { x1, y1, x2, y2, .. }
                | AnnotationItem::Ellipse { x1, y1, x2, y2, .. }
                | AnnotationItem::Arrow { x1, y1, x2, y2, .. } => {
                    (x2 - x1).hypot(y2 - y1) >= 2.0
                }
                AnnotationItem::Brush { points, .. } | AnnotationItem::Mosaic { points, .. } => {
                    !points.is_empty()
                }
                AnnotationItem::Text { text, .. } => !text.trim().is_empty(),
            };
            if valid {
                self.push(item);
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        if let Some(item) = self.items.pop() {
            self.redo_stack.push(item);
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        if let Some(item) = self.redo_stack.pop() {
            self.items.push(item);
            true
        } else {
            false
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.active.is_none()
    }
}

/// 在当前 Cairo 坐标系（原点对应选区左上角，1 单位 = 1 图像像素）上绘制全部标注
pub fn draw_annotations(cr: &cairo::Context, base_img: &BgraImage, stack: &AnnotationStack) {
    draw_annotations_with_offset(cr, base_img, 0, 0, stack);
}

/// 零拷贝绘制标注：直接读取全屏底图 `full_img` 上相对 `(origin_x, origin_y)` 偏移的像素（供马赛克使用）
pub fn draw_annotations_with_offset(
    cr: &cairo::Context,
    full_img: &BgraImage,
    origin_x: i32,
    origin_y: i32,
    stack: &AnnotationStack,
) {
    for item in &stack.items {
        draw_single_item(cr, full_img, origin_x, origin_y, item);
    }
    if let Some(ref active) = stack.active {
        draw_single_item(cr, full_img, origin_x, origin_y, active);
    }
}

fn draw_single_item(
    cr: &cairo::Context,
    full_img: &BgraImage,
    origin_x: i32,
    origin_y: i32,
    item: &AnnotationItem,
) {
    let _ = cr.save();
    match item {
        AnnotationItem::Rect {
            x1,
            y1,
            x2,
            y2,
            color,
            stroke_width,
        } => {
            let x = x1.min(*x2);
            let y = y1.min(*y2);
            let w = (x2 - x1).abs();
            let h = (y2 - y1).abs();
            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.set_line_width(*stroke_width);
            cr.set_line_join(cairo::LineJoin::Round);
            cr.rectangle(x, y, w, h);
            let _ = cr.stroke();
        }

        AnnotationItem::Ellipse {
            x1,
            y1,
            x2,
            y2,
            color,
            stroke_width,
        } => {
            let cx = (x1 + x2) * 0.5;
            let cy = (y1 + y2) * 0.5;
            let rx = ((x2 - x1).abs() * 0.5).max(0.5);
            let ry = ((y2 - y1).abs() * 0.5).max(0.5);
            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.set_line_width(*stroke_width);
            cr.translate(cx, cy);
            cr.scale(rx, ry);
            cr.arc(0.0, 0.0, 1.0, 0.0, std::f64::consts::TAU);
            // 还原缩放避免椭圆线宽变形
            cr.scale(1.0 / rx, 1.0 / ry);
            let _ = cr.stroke();
        }

        AnnotationItem::Arrow {
            x1,
            y1,
            x2,
            y2,
            color,
            stroke_width,
        } => {
            let dx = x2 - x1;
            let dy = y2 - y1;
            let len = dx.hypot(dy);
            if len < 2.0 {
                let _ = cr.restore();
                return;
            }
            let ux = dx / len;
            let uy = dy / len;
            let px = -uy;
            let py = ux;

            let head_len = (stroke_width * 4.4).max(12.0).min(len * 0.60);
            let head_half_w = (head_len * 0.48).max(1.5);
            let neck_half_w = (stroke_width * 0.65).min(head_half_w * 0.6);
            let tail_half_w = (stroke_width * 0.22).min(neck_half_w);

            let bx = x2 - ux * head_len;
            let by = y2 - uy * head_len;

            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.move_to(x1 + px * tail_half_w, y1 + py * tail_half_w);
            cr.line_to(bx + px * neck_half_w, by + py * neck_half_w);
            cr.line_to(bx + px * head_half_w, by + py * head_half_w);
            cr.line_to(*x2, *y2);
            cr.line_to(bx - px * head_half_w, by - py * head_half_w);
            cr.line_to(bx - px * neck_half_w, by - py * neck_half_w);
            cr.line_to(x1 - px * tail_half_w, y1 - py * tail_half_w);
            cr.close_path();
            let _ = cr.fill();
        }

        AnnotationItem::Brush {
            points,
            color,
            stroke_width,
        } => {
            if points.is_empty() {
                let _ = cr.restore();
                return;
            }
            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.set_line_width(*stroke_width);
            cr.set_line_cap(cairo::LineCap::Round);
            cr.set_line_join(cairo::LineJoin::Round);
            cr.move_to(points[0].0, points[0].1);
            if points.len() == 1 {
                cr.line_to(points[0].0 + 0.1, points[0].1 + 0.1);
            } else {
                for &(x, y) in &points[1..] {
                    cr.line_to(x, y);
                }
            }
            let _ = cr.stroke();
        }

        AnnotationItem::Mosaic {
            points,
            brush_radius,
            block_size,
        } => {
            let bs = (*block_size).max(4);
            let max_w = (full_img.width as i32 - origin_x).max(1);
            let max_h = (full_img.height as i32 - origin_y).max(1);
            let mut visited = std::collections::HashSet::<(i32, i32)>::new();
            let r = *brush_radius;

            for &(px, py) in points {
                let bx0 = (((px - r).floor() as i32).max(0)) / bs;
                let bx1 = (((px + r).ceil() as i32).min(max_w - 1)) / bs;
                let by0 = (((py - r).floor() as i32).max(0)) / bs;
                let by1 = (((py + r).ceil() as i32).min(max_h - 1)) / bs;

                for by in by0..=by1 {
                    for bx in bx0..=bx1 {
                        if !visited.insert((bx, by)) {
                            continue;
                        }
                        let x0 = bx * bs;
                        let y0 = by * bs;
                        let x1 = (x0 + bs).min(max_w);
                        let y1 = (y0 + bs).min(max_h);
                        let cx = (x0 + x1) as f64 * 0.5;
                        let cy = (y0 + y1) as f64 * 0.5;
                        if (cx - px).hypot(cy - py) > r + (bs as f64) * 0.5 {
                            continue;
                        }
                        let (mut sr, mut sg, mut sb, mut cnt) = (0u64, 0u64, 0u64, 0u64);
                        for yy in y0..y1 {
                            for xx in x0..x1 {
                                if let Some((rr, gg, bb)) =
                                    full_img.pixel_rgb(origin_x + xx, origin_y + yy)
                                {
                                    sr += rr as u64;
                                    sg += gg as u64;
                                    sb += bb as u64;
                                    cnt += 1;
                                }
                            }
                        }
                        if cnt > 0 {
                            cr.set_source_rgb(
                                (sr / cnt) as f64 / 255.0,
                                (sg / cnt) as f64 / 255.0,
                                (sb / cnt) as f64 / 255.0,
                            );
                            cr.rectangle(x0 as f64, y0 as f64, (x1 - x0) as f64, (y1 - y0) as f64);
                            let _ = cr.fill();
                        }
                    }
                }
            }
        }

        AnnotationItem::Text {
            x,
            y,
            text,
            color,
            font_size_px,
        } => {
            if text.is_empty() {
                let _ = cr.restore();
                return;
            }
            let layout = pangocairo::functions::create_layout(cr);
            let mut desc = pango::FontDescription::from_string("Sans Bold");
            desc.set_absolute_size(*font_size_px * pango::SCALE as f64);
            layout.set_font_description(Some(&desc));
            layout.set_text(text);

            // 轻微暗色阴影提高任意背景上的可读性
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.45);
            cr.move_to(*x + 1.5, *y + 1.5);
            pangocairo::functions::show_layout(cr, &layout);

            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.move_to(*x, *y);
            pangocairo::functions::show_layout(cr, &layout);
        }
    }
    let _ = cr.restore();
}

/// 将矢量标注栈永久烘焙合成到底图上，输出无损 BGRA 图像
pub fn bake_annotations(base_img: &BgraImage, stack: &AnnotationStack) -> BgraImage {
    if stack.is_empty() {
        return base_img.clone();
    }
    let w = base_img.width as i32;
    let h = base_img.height as i32;
    let Ok(mut surface) = cairo::ImageSurface::create_for_data(
        base_img.data.clone(),
        cairo::Format::ARgb32,
        w,
        h,
        w * 4,
    ) else {
        return base_img.clone();
    };
    if let Ok(cr) = cairo::Context::new(&surface) {
        draw_annotations(&cr, base_img, stack);
    }
    surface.flush();
    let result = match surface.data() {
        Ok(data) => {
            let mut out = data.to_vec();
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
            BgraImage::new(base_img.width, base_img.height, out)
        }
        Err(_) => base_img.clone(),
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arrow_short_and_long_never_panics_and_draws() {
        let base = BgraImage::filled(200, 200, 0, 0, 0, 255);
        for len in [2.1, 5.0, 10.0, 20.0, 25.0, 100.0] {
            let mut stack = AnnotationStack::default();
            stack.push(AnnotationItem::Arrow {
                x1: 20.0,
                y1: 50.0,
                x2: 20.0 + len,
                y2: 50.0 + len * 0.3,
                color: PRESET_COLORS[0],
                stroke_width: 8.0,
            });
            let baked = bake_annotations(&base, &stack);
            let painted_pixels = baked
                .data
                .chunks_exact(4)
                .filter(|px| px[2] > 50)
                .count();
            assert!(
                painted_pixels > 0,
                "arrow of len {len} should paint visible pixels"
            );
        }
    }
}
