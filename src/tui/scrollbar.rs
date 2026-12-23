//! Minimal, auto-hiding 1-column vertical scrollbars for window panels and scrollable modals.
//!
//! Renders strictly inside a view's rightmost inner column (`container.right() - 1`) so outer pane
//! borders and `HitTarget::Divider` resize seams remain untouched. Uses overflow-safe `u128`
//! proportional math suitable for 200k+ line files and extreme terminal dimensions.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::app::{HitTarget, Region, Tab};
use super::theme::Theme;

/// Minimum container width (columns) required before rendering a 1-column vertical scrollbar.
pub const MIN_SCROLLBAR_WIDTH: u16 = 8;
/// Minimum vertical track height (rows) required to provide at least 1 cell of thumb travel.
pub const MIN_SCROLLBAR_HEIGHT: u16 = 2;

/// Identifies which scrollable panel or modal owns a vertical scrollbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollbarId {
    Code { rev: u64 },
    Markdown { rev: u64 },
    SidebarFiles,
    SidebarOutline,
    DrawerList(Tab),
    DrawerGraphTree(Tab),
    DrawerCommit,
    GraphCanvas(Tab),
    Ai,
    PickerList,
    PickerPreview,
    ModelPicker,
    Settings,
    Help,
    LspStatus,
    Hover,
    ContextMenu { depth: usize },
}

/// Snapshot attached to `HitTarget::Scrollbar` for click/drag dispatch on the next event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarHit {
    pub id: ScrollbarId,
    pub thumb_offset: u16,
    pub thumb_len: u16,
    pub viewport: usize,
    pub max_scroll: usize,
}

/// Computed 1-column vertical scrollbar geometry for one rendered frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarMetrics {
    pub track: Rect,
    pub thumb_offset: u16,
    pub thumb_len: u16,
    pub viewport: usize,
    pub max_scroll: usize,
}

impl ScrollbarMetrics {
    /// Computes scrollbar geometry inside `container.right() - 1`.
    ///
    /// Returns `None` (auto-hidden) when scrollbars are disabled, content fits within `viewport`,
    /// or `container` is too small to spare a track with travel.
    pub fn compute(enabled: bool, container: Rect, total: usize, viewport: usize, pos: usize) -> Option<Self> {
        if !enabled
            || viewport == 0
            || total <= viewport
            || container.width < MIN_SCROLLBAR_WIDTH
            || container.height < MIN_SCROLLBAR_HEIGHT
        {
            return None;
        }
        let track_h = container.height;
        let max_scroll = total - viewport;
        let clamped_pos = pos.min(max_scroll);

        let raw_thumb = (((track_h as u128) * (viewport as u128)) / (total as u128)) as u16;
        let thumb_len = raw_thumb.clamp(1, track_h - 1);
        let travel = track_h - thumb_len;

        let thumb_offset = if clamped_pos == 0 {
            0
        } else if clamped_pos >= max_scroll {
            travel
        } else {
            let num = (clamped_pos as u128) * (travel as u128) + (max_scroll as u128) / 2;
            ((num / (max_scroll as u128)) as u16).clamp(0, travel)
        };

        let track = Rect::new(container.right() - 1, container.y, 1, track_h);
        Some(ScrollbarMetrics { track, thumb_offset, thumb_len, viewport, max_scroll })
    }
}

/// Maps a pointer `mouse_y` (adjusted by `grab_offset` within the thumb) back to `0..=max_scroll`.
pub fn offset_to_scroll(
    track_y: u16,
    track_h: u16,
    thumb_len: u16,
    grab_offset: u16,
    mouse_y: u16,
    max_scroll: usize,
) -> usize {
    let travel = track_h.saturating_sub(thumb_len) as isize;
    if travel <= 0 || max_scroll == 0 {
        return 0;
    }
    let want = ((mouse_y as isize) - (track_y as isize) - (grab_offset as isize)).clamp(0, travel) as u128;
    let travel_u = travel as u128;
    let num = want * (max_scroll as u128) + travel_u / 2;
    ((num / travel_u) as usize).min(max_scroll)
}

/// Renders the 1-column vertical scrollbar into `f` and records its `HitTarget::Scrollbar` region.
pub fn draw_scrollbar(
    f: &mut Frame,
    theme: &Theme,
    base: Style,
    id: ScrollbarId,
    m: ScrollbarMetrics,
    active: bool,
    hits: &mut Vec<Region>,
) {
    let track_style = base.patch(theme.border);
    let thumb_style = base.patch(if active { theme.border_focus } else { theme.dim });
    let buf = f.buffer_mut();
    let x = m.track.x;
    let thumb_start = m.thumb_offset;
    let thumb_end = m.thumb_offset.saturating_add(m.thumb_len);
    for row in 0..m.track.height {
        let y = m.track.y.saturating_add(row);
        if let Some(cell) = buf.cell_mut((x, y)) {
            if row >= thumb_start && row < thumb_end {
                cell.set_char('█').set_style(thumb_style);
            } else {
                cell.set_char('│').set_style(track_style);
            }
        }
    }
    hits.push(Region::new(
        m.track,
        HitTarget::Scrollbar(ScrollbarHit {
            id,
            thumb_offset: m.thumb_offset,
            thumb_len: m.thumb_len,
            viewport: m.viewport,
            max_scroll: m.max_scroll,
        }),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_hides_when_disabled_fits_or_too_small() {
        let r = Rect::new(0, 0, 40, 20);
        assert!(ScrollbarMetrics::compute(false, r, 100, 20, 0).is_none());
        assert!(ScrollbarMetrics::compute(true, r, 20, 20, 0).is_none());
        assert!(ScrollbarMetrics::compute(true, r, 10, 20, 0).is_none());
        assert!(ScrollbarMetrics::compute(true, r, 100, 0, 0).is_none());
        assert!(ScrollbarMetrics::compute(true, Rect::new(0, 0, 7, 20), 100, 20, 0).is_none());
        assert!(ScrollbarMetrics::compute(true, Rect::new(0, 0, 40, 1), 100, 1, 0).is_none());
    }

    #[test]
    fn thumb_bounds_and_endpoints_are_exact() {
        let r = Rect::new(10, 2, 30, 20);
        let top = ScrollbarMetrics::compute(true, r, 200, 20, 0).unwrap();
        assert_eq!(top.track, Rect::new(39, 2, 1, 20));
        assert_eq!(top.thumb_len, 2);
        assert_eq!(top.thumb_offset, 0);
        assert_eq!(top.max_scroll, 180);

        let mid = ScrollbarMetrics::compute(true, r, 200, 20, 90).unwrap();
        assert_eq!(mid.thumb_offset, 9);

        let bot = ScrollbarMetrics::compute(true, r, 200, 20, 180).unwrap();
        assert_eq!(bot.thumb_offset, 18);
        assert_eq!(bot.thumb_offset + bot.thumb_len, 20);

        // Almost-fitting file still leaves at least 1 row of thumb travel.
        let almost = ScrollbarMetrics::compute(true, r, 21, 20, 1).unwrap();
        assert_eq!(almost.thumb_len, 19);
        assert_eq!(almost.thumb_offset, 1);
    }

    #[test]
    fn offset_to_scroll_is_monotonic_and_overflow_safe() {
        let track_y = 5u16;
        let track_h = 20u16;
        let thumb_len = 2u16;
        let max_scroll = 1_000_000usize;
        assert_eq!(offset_to_scroll(track_y, track_h, thumb_len, 0, 0, max_scroll), 0);
        assert_eq!(offset_to_scroll(track_y, track_h, thumb_len, 0, track_y, max_scroll), 0);
        assert_eq!(offset_to_scroll(track_y, track_h, thumb_len, 0, track_y + 18, max_scroll), max_scroll);
        assert_eq!(offset_to_scroll(track_y, track_h, thumb_len, 0, 200, max_scroll), max_scroll);

        // Grab offset preserves relative position inside a multi-row thumb.
        assert_eq!(offset_to_scroll(track_y, track_h, 4, 2, track_y + 2, 100), 0);
        assert_eq!(offset_to_scroll(track_y, track_h, 4, 2, track_y + 18, 100), 100);

        // Monotonic across all rows and safe at extreme dimensions.
        let mut prev = 0;
        for y in track_y..=(track_y + track_h) {
            let s = offset_to_scroll(track_y, track_h, thumb_len, 0, y, max_scroll);
            assert!(s >= prev);
            prev = s;
        }
        let big = ScrollbarMetrics::compute(true, Rect::new(0, 0, u16::MAX, u16::MAX), 2_000_000, 100, 1_000_000);
        assert!(big.is_some());
    }
}
