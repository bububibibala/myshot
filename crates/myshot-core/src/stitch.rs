use crate::image_buf::BgraImage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StitchStatus {
    /// 首帧初始化
    Initialized { height: u32 },
    /// 画面未变化或微小抖动，跳过
    NoChange,
    /// 成功向下拼接新增像素行
    Appended { added_px: u32, total_height: u32 },
    /// 检测到向上回滚，已忽略
    IgnoredUpward,
    /// 画面发生明显变化但找不到足够重叠区（用户滚动过快），提醒稍向上回滚
    ScrolledTooFast,
}

/// 纯手动纵向滚动拼接引擎：
/// - 自动识别并剔除固定顶栏（Sticky Header）与固定底栏（Sticky Footer）
/// - 水平下采样粗搜 + 精确 MAD 验证重叠区，避免误拼和重影
/// - 完成时将尾帧底栏补回，输出完整无缝长图
pub struct VerticalStitcher {
    width: u32,
    frame_height: u32,
    /// 已拼接的累积主体像素（包含首帧顶栏，不含最终底栏）
    stitched_rows: Vec<u8>,
    stitched_height: u32,
    /// 上一次成功拼接的锚点帧
    anchor: BgraImage,
    /// 最近一次采样的完整帧（用于最终补回底栏）
    last_frame: BgraImage,
    /// 已锁定的固定顶栏与底栏高度
    sticky_top: u32,
    sticky_bottom: u32,
    sticky_locked: bool,
    max_total_height: u32,
}

impl VerticalStitcher {
    pub fn new(first_frame: BgraImage) -> Self {
        let width = first_frame.width;
        let frame_height = first_frame.height;
        Self {
            width,
            frame_height,
            stitched_rows: first_frame.data.clone(),
            stitched_height: frame_height,
            anchor: first_frame.clone(),
            last_frame: first_frame,
            sticky_top: 0,
            sticky_bottom: 0,
            sticky_locked: false,
            max_total_height: 30_000,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn current_height(&self) -> u32 {
        self.stitched_height
    }

    /// 获取当前实时拼接结果预览快照（用于旁侧缩略图渲染）
    pub fn snapshot(&self) -> BgraImage {
        BgraImage::new(self.width, self.stitched_height, self.stitched_rows.clone())
    }

    /// 推送新采样帧，返回拼接结果状态
    pub fn push_frame(&mut self, frame: BgraImage) -> StitchStatus {
        if frame.width != self.width || frame.height != self.frame_height {
            return StitchStatus::NoChange;
        }
        if self.stitched_height >= self.max_total_height {
            return StitchStatus::NoChange;
        }

        // 1. 粗略检查与锚点帧整体差异，未滚动则跳过
        let global_mad = self.compute_frame_mad(&self.anchor, &frame);
        if global_mad < 1.2 {
            return StitchStatus::NoChange;
        }

        // 2. 首次明显滚动时自动探测固定顶栏与固定底栏，并裁剪掉锚点已放入的固定底栏
        if !self.sticky_locked {
            let (st, sb) = self.detect_sticky_bars(&self.anchor, &frame);
            if st + sb < self.frame_height / 2 {
                self.sticky_top = st;
                self.sticky_bottom = sb;
                if sb > 0 && self.stitched_height > sb {
                    self.stitched_height -= sb;
                    let keep_bytes = (self.stitched_height as usize) * (self.width as usize) * 4;
                    self.stitched_rows.truncate(keep_bytes);
                }
            }
            self.sticky_locked = true;
        }

        let body_top = self.sticky_top as usize;
        let body_bottom = (self.frame_height - self.sticky_bottom) as usize;
        if body_bottom <= body_top + 24 {
            return StitchStatus::NoChange;
        }
        let body_h = body_bottom - body_top;

        // 3. 计算水平采样行签名用于快速粗搜
        let anchor_sig = self.build_row_signatures(&self.anchor, body_top, body_bottom);
        let frame_sig = self.build_row_signatures(&frame, body_top, body_bottom);

        // 最小重叠区要求：至少占主体高度的 20% 或 32 行
        let min_overlap = (body_h / 5).max(32).min(body_h - 4);
        let max_dy = body_h.saturating_sub(min_overlap);
        let min_dy = 4usize;

        if max_dy < min_dy {
            return StitchStatus::NoChange;
        }

        // 3a. 搜索向下滚动（内容向上移动 dy：anchor[body_top + dy..] 对齐 frame[body_top..]）
        let best_down = self.find_best_shift(&anchor_sig, &frame_sig, min_dy, max_dy, true);
        // 3b. 同时检查是否为向上回滚（内容向下移动）
        let best_up = self.find_best_shift(&anchor_sig, &frame_sig, min_dy, max_dy, false);

        if let (Some((dy_d, err_d)), Some((_, err_u))) = (best_down, best_up) {
            if err_u + 1.5 < err_d && err_u < 8.0 {
                return StitchStatus::IgnoredUpward;
            }
            let _ = dy_d;
        } else if best_down.is_none() {
            if let Some((_, err_u)) = best_up {
                if err_u < 8.0 {
                    return StitchStatus::IgnoredUpward;
                }
            }
        }

        // 4. 对向下滚动 Top 候选做全像素带精确验证
        let candidates = self.top_shift_candidates(&anchor_sig, &frame_sig, min_dy, max_dy, 6);
        let mut verified: Option<(usize, f64)> = None;
        for (dy, _) in candidates {
            let exact_err = self.verify_downward_shift(&self.anchor, &frame, body_top, body_bottom, dy);
            if exact_err < 9.5 {
                if verified.map_or(true, |(_, best)| exact_err < best) {
                    verified = Some((dy, exact_err));
                }
            }
        }

        let Some((dy, _)) = verified else {
            return StitchStatus::ScrolledTooFast;
        };

        // 避免滚出纯空白导致的极小假位移
        if dy < min_dy {
            return StitchStatus::NoChange;
        }

        // 5. 将新帧主体底部新增的 dy 行追加到长图缓冲
        let append_start_row = body_bottom - dy;
        let stride = (self.width as usize) * 4;
        let src_start = append_start_row * stride;
        let src_end = body_bottom * stride;
        self.stitched_rows
            .extend_from_slice(&frame.data[src_start..src_end]);
        self.stitched_height += dy as u32;
        self.anchor = frame.clone();
        self.last_frame = frame;

        StitchStatus::Appended {
            added_px: dy as u32,
            total_height: self.stitched_height,
        }
    }

    /// 结束滚动，补回尾帧的固定底栏，生成最终无损长图
    pub fn finalize(mut self) -> BgraImage {
        if self.sticky_locked && self.sticky_bottom > 0 {
            let stride = (self.width as usize) * 4;
            let start_row = (self.frame_height - self.sticky_bottom) as usize;
            self.stitched_rows
                .extend_from_slice(&self.last_frame.data[start_row * stride..]);
            self.stitched_height += self.sticky_bottom;
        }
        BgraImage::new(self.width, self.stitched_height, self.stitched_rows)
    }

    fn compute_frame_mad(&self, a: &BgraImage, b: &BgraImage) -> f64 {
        let w = self.width as usize;
        let h = self.frame_height as usize;
        let step_x = (w / 64).max(1);
        let step_y = (h / 64).max(1);
        let mut sum = 0u64;
        let mut cnt = 0u64;
        for y in (0..h).step_by(step_y) {
            let row = y * w * 4;
            for x in (0..w).step_by(step_x) {
                let i = row + x * 4;
                sum += a.data[i].abs_diff(b.data[i]) as u64
                    + a.data[i + 1].abs_diff(b.data[i + 1]) as u64
                    + a.data[i + 2].abs_diff(b.data[i + 2]) as u64;
                cnt += 3;
            }
        }
        if cnt == 0 {
            0.0
        } else {
            sum as f64 / cnt as f64
        }
    }

    /// 检测顶部与底部在滚动前后完全静止的固定栏（Sticky Header / Footer）
    fn detect_sticky_bars(&self, a: &BgraImage, b: &BgraImage) -> (u32, u32) {
        let w = self.width as usize;
        let h = self.frame_height as usize;
        let step_x = (w / 96).max(1);

        let row_diff = |y: usize| -> f64 {
            let off = y * w * 4;
            let mut sum = 0u64;
            let mut cnt = 0u64;
            for x in (0..w).step_by(step_x) {
                let i = off + x * 4;
                sum += a.data[i].abs_diff(b.data[i]) as u64
                    + a.data[i + 1].abs_diff(b.data[i + 1]) as u64
                    + a.data[i + 2].abs_diff(b.data[i + 2]) as u64;
                cnt += 3;
            }
            sum as f64 / cnt.max(1) as f64
        };

        let max_bar = h / 3;
        let mut top = 0usize;
        while top < max_bar && row_diff(top) < 1.8 {
            top += 1;
        }
        // 只有顶部静止高度达到一定像素且紧随其后有明显变化，才判定为固定顶栏（避免误把普通纯白页边距当顶栏）
        let top_bar = if top >= 12 && top < max_bar {
            // 检查是否含真实内容差异（至少有一行不是纯单色背景，或者直接按静止区截断）
            top as u32
        } else {
            0
        };

        let mut bottom = 0usize;
        while bottom < max_bar && row_diff(h - 1 - bottom) < 1.8 {
            bottom += 1;
        }
        let bottom_bar = if bottom >= 12 && bottom < max_bar {
            bottom as u32
        } else {
            0
        };

        (top_bar, bottom_bar)
    }

    /// 每行提取 64 采样点的 RGB 特征向量
    fn build_row_signatures(&self, img: &BgraImage, y_start: usize, y_end: usize) -> Vec<[u8; 64]> {
        let w = self.width as usize;
        let mut sigs = Vec::with_capacity(y_end - y_start);
        // 避开最右 20px（滚动条滑块位置变动会干扰匹配！）
        let usable_w = w.saturating_sub(24).max(w / 2);

        for y in y_start..y_end {
            let mut sig = [0u8; 64];
            let row = y * w * 4;
            for k in 0..64 {
                let x = (k * usable_w) / 64;
                let i = row + x * 4;
                // 计算加权亮度
                let b = img.data[i] as u32;
                let g = img.data[i + 1] as u32;
                let r = img.data[i + 2] as u32;
                sig[k] = ((r * 77 + g * 150 + b * 29) >> 8) as u8;
            }
            sigs.push(sig);
        }
        sigs
    }

    fn shift_signature_error(
        anchor_sig: &[[u8; 64]],
        frame_sig: &[[u8; 64]],
        dy: usize,
        downward: bool,
    ) -> f64 {
        let h = anchor_sig.len();
        let overlap = h - dy;
        let step = (overlap / 48).max(1);
        let mut sum = 0u64;
        let mut cnt = 0u64;

        for r in (0..overlap).step_by(step) {
            let (ra, rb) = if downward {
                (&anchor_sig[r + dy], &frame_sig[r])
            } else {
                (&anchor_sig[r], &frame_sig[r + dy])
            };
            for k in 0..64 {
                sum += ra[k].abs_diff(rb[k]) as u64;
            }
            cnt += 64;
        }
        if cnt == 0 {
            255.0
        } else {
            sum as f64 / cnt as f64
        }
    }

    fn find_best_shift(
        &self,
        anchor_sig: &[[u8; 64]],
        frame_sig: &[[u8; 64]],
        min_dy: usize,
        max_dy: usize,
        downward: bool,
    ) -> Option<(usize, f64)> {
        let mut best: Option<(usize, f64)> = None;
        for dy in min_dy..=max_dy {
            let err = Self::shift_signature_error(anchor_sig, frame_sig, dy, downward);
            if best.map_or(true, |(_, b_err)| err < b_err) {
                best = Some((dy, err));
            }
        }
        best
    }

    fn top_shift_candidates(
        &self,
        anchor_sig: &[[u8; 64]],
        frame_sig: &[[u8; 64]],
        min_dy: usize,
        max_dy: usize,
        k: usize,
    ) -> Vec<(usize, f64)> {
        let mut scores: Vec<(usize, f64)> = (min_dy..=max_dy)
            .map(|dy| (dy, Self::shift_signature_error(anchor_sig, frame_sig, dy, true)))
            .collect();
        scores.sort_by(|a, b| a.1.total_cmp(&b.1));
        scores.truncate(k);
        scores
    }

    /// 对候选 dy 做彩色全主体带精确校验（自动排除最右侧 24px 滚动条区域）
    fn verify_downward_shift(
        &self,
        anchor: &BgraImage,
        frame: &BgraImage,
        body_top: usize,
        body_bottom: usize,
        dy: usize,
    ) -> f64 {
        let w = self.width as usize;
        let usable_w = w.saturating_sub(24).max(w / 2);
        let overlap = (body_bottom - body_top) - dy;
        let step_y = (overlap / 80).max(1);
        let step_x = (usable_w / 128).max(1);

        let mut sum = 0u64;
        let mut cnt = 0u64;
        for r in (0..overlap).step_by(step_y) {
            let ya = body_top + dy + r;
            let yb = body_top + r;
            let row_a = ya * w * 4;
            let row_b = yb * w * 4;
            for x in (0..usable_w).step_by(step_x) {
                let ia = row_a + x * 4;
                let ib = row_b + x * 4;
                sum += anchor.data[ia].abs_diff(frame.data[ib]) as u64
                    + anchor.data[ia + 1].abs_diff(frame.data[ib + 1]) as u64
                    + anchor.data[ia + 2].abs_diff(frame.data[ib + 2]) as u64;
                cnt += 3;
            }
        }
        if cnt == 0 {
            255.0
        } else {
            sum as f64 / cnt as f64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造高纹理合成网页长图，并模拟带 Sticky Header(40px) 与 Sticky Footer(30px) 的滚动视口
    fn make_synthetic_page(w: u32, content_h: u32) -> BgraImage {
        let mut data = vec![0u8; (w as usize) * (content_h as usize) * 4];
        for y in 0..content_h as usize {
            for x in 0..w as usize {
                let i = (y * (w as usize) + x) * 4;
                // 非周期纹理，模拟文档段落与彩色图形
                let v1 = ((x * 7 + y * 13 + (y / 17) * 53) % 251) as u8;
                let v2 = ((x * 3 + y * 29 + (x / 19) * 37) % 241) as u8;
                let v3 = ((y * 11 + ((x ^ y) % 97) * 3) % 233) as u8;
                data[i] = v1;
                data[i + 1] = v2;
                data[i + 2] = v3;
                data[i + 3] = 255;
            }
        }
        BgraImage::new(w, content_h, data)
    }

    fn render_viewport(
        page: &BgraImage,
        view_h: u32,
        sticky_top: u32,
        sticky_bottom: u32,
        scroll_y: u32,
    ) -> BgraImage {
        let w = page.width as usize;
        let stride = w * 4;
        let mut out = vec![0u8; (view_h as usize) * stride];
        // 固定顶栏
        for y in 0..sticky_top as usize {
            for x in 0..w {
                let i = y * stride + x * 4;
                out[i] = 220;
                out[i + 1] = 80;
                out[i + 2] = 40;
                out[i + 3] = 255;
            }
        }
        // 中间滚动内容
        let body_h = (view_h - sticky_top - sticky_bottom) as usize;
        for r in 0..body_h {
            let src_y = (scroll_y as usize) + r;
            let dst_y = (sticky_top as usize) + r;
            out[dst_y * stride..(dst_y + 1) * stride]
                .copy_from_slice(&page.data[src_y * stride..(src_y + 1) * stride]);
        }
        // 固定底栏
        for r in 0..sticky_bottom as usize {
            let y = (view_h - sticky_bottom) as usize + r;
            for x in 0..w {
                let i = y * stride + x * 4;
                out[i] = 40;
                out[i + 1] = 180;
                out[i + 2] = 90;
                out[i + 3] = 255;
            }
        }
        BgraImage::new(page.width, view_h, out)
    }

    #[test]
    fn test_stitch_with_sticky_header_footer_and_edge_cases() {
        let w = 240;
        let view_h = 300;
        let sticky_top = 40;
        let sticky_bottom = 30;
        let body_h = view_h - sticky_top - sticky_bottom; // 230
        let page = make_synthetic_page(w, 900);

        let f0 = render_viewport(&page, view_h, sticky_top, sticky_bottom, 0);
        let mut stitcher = VerticalStitcher::new(f0.clone());

        // 1. 静止帧 -> NoChange
        assert_eq!(stitcher.push_frame(f0), StitchStatus::NoChange);

        // 2. 正常向下滚动 80px
        let f1 = render_viewport(&page, view_h, sticky_top, sticky_bottom, 80);
        assert_eq!(
            stitcher.push_frame(f1),
            StitchStatus::Appended {
                added_px: 80,
                total_height: sticky_top + body_h + 80
            }
        );

        // 3. 不等步进继续向下滚动 +120px (scroll_y = 200)
        let f2 = render_viewport(&page, view_h, sticky_top, sticky_bottom, 200);
        assert_eq!(
            stitcher.push_frame(f2),
            StitchStatus::Appended {
                added_px: 120,
                total_height: sticky_top + body_h + 200
            }
        );

        // 4. 向上回滚到 scroll_y = 140 -> 应被忽略
        let f_up = render_viewport(&page, view_h, sticky_top, sticky_bottom, 140);
        assert_eq!(stitcher.push_frame(f_up), StitchStatus::IgnoredUpward);

        // 5. 滚动过快（跳到 500，无重叠） -> ScrolledTooFast
        let f_fast = render_viewport(&page, view_h, sticky_top, sticky_bottom, 500);
        assert_eq!(stitcher.push_frame(f_fast), StitchStatus::ScrolledTooFast);

        // 6. 回滚到有重叠位置 scroll_y = 310 -> 顺利续接 +110px
        let f3 = render_viewport(&page, view_h, sticky_top, sticky_bottom, 310);
        assert_eq!(
            stitcher.push_frame(f3),
            StitchStatus::Appended {
                added_px: 110,
                total_height: sticky_top + body_h + 310
            }
        );

        // 7. 完成拼接并逐像素验证与真实合成页面 100% 一致
        let final_img = stitcher.finalize();
        let expected_h = sticky_top + body_h + 310 + sticky_bottom;
        assert_eq!(final_img.height, expected_h);

        // 校验中间滚动内容带与原始 page[0 .. body_h + 310] 完全零误差
        let stride = (w as usize) * 4;
        for r in 0..(body_h + 310) as usize {
            let got = &final_img.data[(sticky_top as usize + r) * stride
                ..(sticky_top as usize + r + 1) * stride];
            let exp = &page.data[r * stride..(r + 1) * stride];
            assert_eq!(got, exp, "mismatch at content row {r}");
        }
    }
}
