use serde::{Deserialize, Serialize};

/// 整数像素矩形（统一表示 X11 帧缓冲坐标系中的位置与尺寸）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    Move,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn from_points(x1: i32, y1: i32, x2: i32, y2: i32) -> Self {
        let left = x1.min(x2);
        let top = y1.min(y2);
        let right = x1.max(x2);
        let bottom = y1.max(y2);
        Self {
            x: left,
            y: top,
            w: (right - left).max(1) as u32,
            h: (bottom - top).max(1) as u32,
        }
    }

    pub const fn right(&self) -> i32 {
        self.x + self.w as i32
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.h as i32
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    /// 判断点是否位于矩形内且靠近四条边缘（距离任一边界 < threshold）
    pub fn is_near_edge(&self, px: i32, py: i32, threshold: i32) -> bool {
        if !self.contains(px, py) || threshold <= 0 {
            return false;
        }
        let d_left = px - self.x;
        let d_right = (self.right() - 1) - px;
        let d_top = py - self.y;
        let d_bottom = (self.bottom() - 1) - py;
        d_left < threshold || d_right < threshold || d_top < threshold || d_bottom < threshold
    }

    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right > left && bottom > top {
            Some(Rect::new(left, top, (right - left) as u32, (bottom - top) as u32))
        } else {
            None
        }
    }

    pub fn clamp_to(&self, bounds: &Rect) -> Rect {
        let mut r = *self;
        if r.w > bounds.w {
            r.w = bounds.w;
        }
        if r.h > bounds.h {
            r.h = bounds.h;
        }
        if r.x < bounds.x {
            r.x = bounds.x;
        }
        if r.y < bounds.y {
            r.y = bounds.y;
        }
        if r.right() > bounds.right() {
            r.x = bounds.right() - r.w as i32;
        }
        if r.bottom() > bounds.bottom() {
            r.y = bounds.bottom() - r.h as i32;
        }
        r
    }

    pub fn inset(&self, left: i32, right: i32, top: i32, bottom: i32) -> Option<Rect> {
        let nx = self.x + left;
        let ny = self.y + top;
        let nr = self.right() - right;
        let nb = self.bottom() - bottom;
        if nr > nx && nb > ny {
            Some(Rect::new(nx, ny, (nr - nx) as u32, (nb - ny) as u32))
        } else {
            None
        }
    }

    /// 命中检测 8 方向缩放手柄及内部移动区域
    pub fn hit_test_handle(&self, px: i32, py: i32, hit_radius: i32) -> Option<ResizeHandle> {
        let x1 = self.x;
        let x2 = self.right();
        let xm = (x1 + x2) / 2;
        let y1 = self.y;
        let y2 = self.bottom();
        let ym = (y1 + y2) / 2;

        let near = |ax: i32, ay: i32| (px - ax).abs() <= hit_radius && (py - ay).abs() <= hit_radius;

        if near(x1, y1) {
            return Some(ResizeHandle::TopLeft);
        }
        if near(x2, y1) {
            return Some(ResizeHandle::TopRight);
        }
        if near(x2, y2) {
            return Some(ResizeHandle::BottomRight);
        }
        if near(x1, y2) {
            return Some(ResizeHandle::BottomLeft);
        }
        if near(xm, y1) || ((py - y1).abs() <= hit_radius && px > x1 && px < x2) {
            return Some(ResizeHandle::Top);
        }
        if near(xm, y2) || ((py - y2).abs() <= hit_radius && px > x1 && px < x2) {
            return Some(ResizeHandle::Bottom);
        }
        if near(x1, ym) || ((px - x1).abs() <= hit_radius && py > y1 && py < y2) {
            return Some(ResizeHandle::Left);
        }
        if near(x2, ym) || ((px - x2).abs() <= hit_radius && py > y1 && py < y2) {
            return Some(ResizeHandle::Right);
        }
        if self.contains(px, py) {
            return Some(ResizeHandle::Move);
        }
        None
    }

    /// 根据手柄和位移调整矩形，并限制在 bounds 内且最小尺寸为 min_size
    pub fn apply_handle_drag(
        &self,
        handle: ResizeHandle,
        dx: i32,
        dy: i32,
        bounds: &Rect,
        min_size: i32,
    ) -> Rect {
        let min_s = min_size.max(4);
        if handle == ResizeHandle::Move {
            let moved = Rect::new(self.x + dx, self.y + dy, self.w, self.h);
            return moved.clamp_to(bounds);
        }

        let mut l = self.x;
        let mut r = self.right();
        let mut t = self.y;
        let mut b = self.bottom();

        match handle {
            ResizeHandle::TopLeft => {
                l = (l + dx).clamp(bounds.x, (r - min_s).max(bounds.x));
                t = (t + dy).clamp(bounds.y, (b - min_s).max(bounds.y));
            }
            ResizeHandle::Top => {
                t = (t + dy).clamp(bounds.y, (b - min_s).max(bounds.y));
            }
            ResizeHandle::TopRight => {
                r = (r + dx).clamp((l + min_s).min(bounds.right()), bounds.right());
                t = (t + dy).clamp(bounds.y, (b - min_s).max(bounds.y));
            }
            ResizeHandle::Right => {
                r = (r + dx).clamp((l + min_s).min(bounds.right()), bounds.right());
            }
            ResizeHandle::BottomRight => {
                r = (r + dx).clamp((l + min_s).min(bounds.right()), bounds.right());
                b = (b + dy).clamp((t + min_s).min(bounds.bottom()), bounds.bottom());
            }
            ResizeHandle::Bottom => {
                b = (b + dy).clamp((t + min_s).min(bounds.bottom()), bounds.bottom());
            }
            ResizeHandle::BottomLeft => {
                l = (l + dx).clamp(bounds.x, (r - min_s).max(bounds.x));
                b = (b + dy).clamp((t + min_s).min(bounds.bottom()), bounds.bottom());
            }
            ResizeHandle::Left => {
                l = (l + dx).clamp(bounds.x, (r - min_s).max(bounds.x));
            }
            ResizeHandle::Move => unreachable!(),
        }

        Rect::new(l, t, (r - l) as u32, (b - t) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_points_and_edge() {
        let r = Rect::from_points(100, 200, 20, 50);
        assert_eq!(r, Rect::new(20, 50, 80, 150));
        assert!(r.is_near_edge(25, 100, 10));
        assert!(!r.is_near_edge(50, 100, 10));
        assert!(r.is_near_edge(99, 100, 10));
        assert!(!r.is_near_edge(100, 100, 10)); // outside right bound
    }

    #[test]
    fn test_handle_drag_and_clamp() {
        let bounds = Rect::new(0, 0, 1000, 800);
        let r = Rect::new(100, 100, 200, 150);
        let moved = r.apply_handle_drag(ResizeHandle::Move, -150, 900, &bounds, 10);
        assert_eq!(moved, Rect::new(0, 650, 200, 150));

        let resized = r.apply_handle_drag(ResizeHandle::TopLeft, 195, 10, &bounds, 20);
        assert_eq!(resized, Rect::new(280, 110, 20, 140));
    }

    #[test]
    fn test_intersect_and_inset() {
        let a = Rect::new(0, 0, 500, 500);
        let b = Rect::new(400, 450, 200, 200);
        assert_eq!(a.intersect(&b), Some(Rect::new(400, 450, 100, 50)));
        assert_eq!(a.inset(20, 20, 10, 30), Some(Rect::new(20, 10, 460, 460)));
    }
}
