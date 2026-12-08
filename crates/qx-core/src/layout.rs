//! 1-4 pane layout engine with draggable splitters (pure Rust, unit-tested).

/// Supported 1-4 pane layouts (docs/architecture.md §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    Single,
    TwoSideBySide,
    TwoStacked,
    Three,
    #[default]
    Four,
}

impl LayoutMode {
    pub const fn pane_count(self) -> usize {
        match self {
            Self::Single => 1,
            Self::TwoSideBySide | Self::TwoStacked => 2,
            Self::Three => 3,
            Self::Four => 4,
        }
    }

    pub fn from_arg(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "1" | "single" => Some(Self::Single),
            "2" | "2h" | "side" | "side-by-side" => Some(Self::TwoSideBySide),
            "2v" | "stacked" => Some(Self::TwoStacked),
            "3" | "three" => Some(Self::Three),
            "4" | "quad" => Some(Self::Four),
            _ => None,
        }
    }

    pub const fn from_path_count(n: usize) -> Self {
        match n {
            1 => Self::Single,
            2 => Self::TwoSideBySide,
            3 => Self::Three,
            _ => Self::Four,
        }
    }
}

/// Integer pixel rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Which splitter axis is being hovered or dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitterAxis {
    Vertical,
    Horizontal,
    Both,
}

/// A visible splitter bar rectangle and its drag axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitterRect {
    pub axis: SplitterAxis,
    pub rect: Rect,
}

/// Computed pane and splitter rectangles for a given client size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutGeometry {
    pub panes: Vec<Rect>,
    pub splitters: Vec<SplitterRect>,
}

const MIN_RATIO: f32 = 0.15;
const MAX_RATIO: f32 = 0.85;

/// Stateful 1-4 pane layout holding splitter ratios.
#[derive(Debug, Clone, Copy)]
pub struct PaneLayout {
    pub mode: LayoutMode,
    pub split_x: f32,
    pub split_y: f32,
}

impl Default for PaneLayout {
    fn default() -> Self {
        Self::new(LayoutMode::Four)
    }
}

impl PaneLayout {
    pub const fn new(mode: LayoutMode) -> Self {
        Self {
            mode,
            split_x: 0.5,
            split_y: 0.5,
        }
    }

    pub fn set_mode(&mut self, mode: LayoutMode) {
        self.mode = mode;
    }

    pub fn reset_splitter(&mut self, axis: SplitterAxis) {
        match axis {
            SplitterAxis::Vertical => self.split_x = 0.5,
            SplitterAxis::Horizontal => self.split_y = 0.5,
            SplitterAxis::Both => {
                self.split_x = 0.5;
                self.split_y = 0.5;
            }
        }
    }

    /// Computes exact pixel rectangles for all active panes and splitters.
    pub fn compute(&self, width: i32, height: i32, splitter_px: i32) -> LayoutGeometry {
        let w = width.max(0);
        let h = height.max(0);
        let sp = splitter_px.max(1);

        let split_pos = |total: i32, ratio: f32| -> i32 {
            let avail = (total - sp).max(0);
            ((avail as f32 * ratio.clamp(MIN_RATIO, MAX_RATIO)).round() as i32).clamp(0, avail)
        };

        match self.mode {
            LayoutMode::Single => LayoutGeometry {
                panes: vec![Rect::new(0, 0, w, h)],
                splitters: Vec::new(),
            },
            LayoutMode::TwoSideBySide => {
                let sx = split_pos(w, self.split_x);
                let right_x = (sx + sp).min(w);
                LayoutGeometry {
                    panes: vec![Rect::new(0, 0, sx, h), Rect::new(right_x, 0, w, h)],
                    splitters: vec![SplitterRect {
                        axis: SplitterAxis::Vertical,
                        rect: Rect::new(sx, 0, right_x, h),
                    }],
                }
            }
            LayoutMode::TwoStacked => {
                let sy = split_pos(h, self.split_y);
                let bot_y = (sy + sp).min(h);
                LayoutGeometry {
                    panes: vec![Rect::new(0, 0, w, sy), Rect::new(0, bot_y, w, h)],
                    splitters: vec![SplitterRect {
                        axis: SplitterAxis::Horizontal,
                        rect: Rect::new(0, sy, w, bot_y),
                    }],
                }
            }
            LayoutMode::Three => {
                let sx = split_pos(w, self.split_x);
                let right_x = (sx + sp).min(w);
                let sy = split_pos(h, self.split_y);
                let bot_y = (sy + sp).min(h);
                LayoutGeometry {
                    panes: vec![
                        Rect::new(0, 0, sx, h),
                        Rect::new(right_x, 0, w, sy),
                        Rect::new(right_x, bot_y, w, h),
                    ],
                    splitters: vec![
                        SplitterRect {
                            axis: SplitterAxis::Vertical,
                            rect: Rect::new(sx, 0, right_x, h),
                        },
                        SplitterRect {
                            axis: SplitterAxis::Horizontal,
                            rect: Rect::new(right_x, sy, w, bot_y),
                        },
                    ],
                }
            }
            LayoutMode::Four => {
                let sx = split_pos(w, self.split_x);
                let right_x = (sx + sp).min(w);
                let sy = split_pos(h, self.split_y);
                let bot_y = (sy + sp).min(h);
                LayoutGeometry {
                    panes: vec![
                        Rect::new(0, 0, sx, sy),
                        Rect::new(right_x, 0, w, sy),
                        Rect::new(0, bot_y, sx, h),
                        Rect::new(right_x, bot_y, w, h),
                    ],
                    splitters: vec![
                        SplitterRect {
                            axis: SplitterAxis::Vertical,
                            rect: Rect::new(sx, 0, right_x, h),
                        },
                        SplitterRect {
                            axis: SplitterAxis::Horizontal,
                            rect: Rect::new(0, sy, w, bot_y),
                        },
                    ],
                }
            }
        }
    }

    /// Hit-tests `(x, y)` against splitters (including the 4-pane center intersection).
    pub fn hit_test_splitter(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        splitter_px: i32,
    ) -> Option<SplitterAxis> {
        let geom = self.compute(width, height, splitter_px);
        let mut hit_v = false;
        let mut hit_h = false;
        for s in &geom.splitters {
            if s.rect.contains(x, y) {
                match s.axis {
                    SplitterAxis::Vertical => hit_v = true,
                    SplitterAxis::Horizontal => hit_h = true,
                    SplitterAxis::Both => {
                        hit_v = true;
                        hit_h = true;
                    }
                }
            }
        }
        match (hit_v, hit_h) {
            (true, true) => Some(SplitterAxis::Both),
            (true, false) => Some(SplitterAxis::Vertical),
            (false, true) => Some(SplitterAxis::Horizontal),
            (false, false) => None,
        }
    }

    /// Updates splitter ratio(s) during a mouse drag, clamped to `[0.15, 0.85]`.
    pub fn drag_splitter(
        &mut self,
        axis: SplitterAxis,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        splitter_px: i32,
    ) {
        let sp = splitter_px.max(1);
        if matches!(axis, SplitterAxis::Vertical | SplitterAxis::Both) {
            let avail = (width - sp).max(1) as f32;
            self.split_x = ((x - sp / 2) as f32 / avail).clamp(MIN_RATIO, MAX_RATIO);
        }
        if matches!(axis, SplitterAxis::Horizontal | SplitterAxis::Both) {
            let avail = (height - sp).max(1) as f32;
            self.split_y = ((y - sp / 2) as f32 / avail).clamp(MIN_RATIO, MAX_RATIO);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects_overlap(a: Rect, b: Rect) -> bool {
        a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
    }

    #[test]
    fn all_five_layouts_produce_valid_non_overlapping_panes() {
        let modes = [
            LayoutMode::Single,
            LayoutMode::TwoSideBySide,
            LayoutMode::TwoStacked,
            LayoutMode::Three,
            LayoutMode::Four,
        ];
        for mode in modes {
            let layout = PaneLayout::new(mode);
            let geom = layout.compute(1200, 800, 6);
            assert_eq!(geom.panes.len(), mode.pane_count());
            for p in &geom.panes {
                assert!(p.width() > 0 && p.height() > 0);
                assert!(p.left >= 0 && p.top >= 0 && p.right <= 1200 && p.bottom <= 800);
            }
            for i in 0..geom.panes.len() {
                for j in (i + 1)..geom.panes.len() {
                    assert!(
                        !rects_overlap(geom.panes[i], geom.panes[j]),
                        "panes {i} and {j} overlap in {mode:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn splitter_hit_test_and_drag_clamping() {
        let mut layout = PaneLayout::new(LayoutMode::Four);
        let geom = layout.compute(1006, 806, 6);
        let vx = geom.splitters[0].rect.left + 2;
        let hy = geom.splitters[1].rect.top + 2;

        assert_eq!(
            layout.hit_test_splitter(vx, 100, 1006, 806, 6),
            Some(SplitterAxis::Vertical)
        );
        assert_eq!(
            layout.hit_test_splitter(100, hy, 1006, 806, 6),
            Some(SplitterAxis::Horizontal)
        );
        assert_eq!(
            layout.hit_test_splitter(vx, hy, 1006, 806, 6),
            Some(SplitterAxis::Both)
        );
        assert_eq!(layout.hit_test_splitter(10, 10, 1006, 806, 6), None);

        layout.drag_splitter(SplitterAxis::Vertical, 10, 10, 1006, 806, 6);
        assert!((layout.split_x - MIN_RATIO).abs() < 1e-5);
        layout.drag_splitter(SplitterAxis::Vertical, 9999, 10, 1006, 806, 6);
        assert!((layout.split_x - MAX_RATIO).abs() < 1e-5);
    }
}
