use windows_sys::Win32::Foundation::{POINT, RECT};

pub const DEFAULT_SIZE: [i32; 2] = [328, 164];
pub const MIN_SIZE: [i32; 2] = [224, 110];
const SNAP_DISTANCE: i32 = 12;
const HEIGHT_ALIGNMENT_REACH: i32 = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drag {
    Move,
    Resize { x: Option<Edge>, y: Option<Edge> },
}

pub fn px(dip: i32, dpi: i32) -> i32 {
    (dip as i64 * dpi as i64 / 96) as i32
}

pub fn sized(x: i32, y: i32, width: i32, height: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    }
}

pub fn dimensions(rect: RECT) -> [i32; 2] {
    [rect.right - rect.left, rect.bottom - rect.top]
}

pub fn fit(rect: RECT, work: RECT) -> RECT {
    let [width, height] = dimensions(rect);
    let width = width.clamp(1, (work.right - work.left).max(1));
    let height = height.clamp(1, (work.bottom - work.top).max(1));
    sized(
        rect.left
            .clamp(work.left, (work.right - width).max(work.left)),
        rect.top
            .clamp(work.top, (work.bottom - height).max(work.top)),
        width,
        height,
    )
}

pub fn overlaps(a: RECT, b: RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

#[derive(Clone, Copy)]
struct Span {
    start: i32,
    end: i32,
}

impl Span {
    fn new(start: i32, end: i32) -> Self {
        Self { start, end }
    }

    fn size(self) -> i32 {
        self.end - self.start
    }

    fn gap(self, other: Self) -> i32 {
        (self.start - other.end).max(other.start - self.end)
    }
}

#[derive(Clone, Copy)]
enum Adjustment {
    Move,
    Resize(Edge),
    Keep,
}

fn snap_axis(
    origin: Span,
    limit: Span,
    offset: i32,
    minimum: i32,
    adjustment: Adjustment,
    neighbors: impl Iterator<Item = (Span, i32)>,
    threshold: i32,
    alignment_reach: i32,
) -> Span {
    let min_size = minimum.min(limit.size()).max(1);
    let (shifted, allowed, start, end) = match adjustment {
        Adjustment::Move => {
            let size = origin.size().min(limit.size());
            let left = (origin.start + offset).clamp(limit.start, limit.end - size);
            let span = Span::new(left, left + size);
            (
                span,
                Span::new(limit.start - span.start, limit.end - span.end),
                true,
                true,
            )
        }
        Adjustment::Resize(Edge::Start) => {
            let right = origin.end.clamp(limit.start + min_size, limit.end);
            let left = (origin.start + offset).clamp(limit.start, right - min_size);
            (
                Span::new(left, right),
                Span::new(limit.start - left, right - min_size - left),
                true,
                false,
            )
        }
        Adjustment::Resize(Edge::End) => {
            let left = origin.start.clamp(limit.start, limit.end - min_size);
            let right = (origin.end + offset).clamp(left + min_size, limit.end);
            (
                Span::new(left, right),
                Span::new(left + min_size - right, limit.end - right),
                false,
                true,
            )
        }
        Adjustment::Keep => return origin,
    };
    let mut best: Option<i32> = None;
    let mut consider = |delta: i32| {
        if delta.abs() <= threshold
            && (allowed.start..=allowed.end).contains(&delta)
            && best.is_none_or(|previous| delta.abs() < previous.abs())
        {
            best = Some(delta);
        }
    };
    if start {
        consider(limit.start - shifted.start);
    }
    if end {
        consider(limit.end - shifted.end);
    }
    for (peer, perpendicular_gap) in neighbors {
        if (-threshold..=alignment_reach).contains(&perpendicular_gap) {
            if start {
                consider(peer.start - shifted.start);
            }
            if end {
                consider(peer.end - shifted.end);
            }
        }
        if perpendicular_gap <= threshold {
            if start {
                consider(peer.end - shifted.start);
            }
            if end {
                consider(peer.start - shifted.end);
            }
        }
    }
    let delta = best.unwrap_or(0);
    Span::new(
        shifted.start + if start { delta } else { 0 },
        shifted.end + if end { delta } else { 0 },
    )
}

pub fn drag_bounds(
    origin: RECT,
    work: RECT,
    delta: POINT,
    action: Drag,
    minimum_size: [i32; 2],
    dpi: i32,
    peers: &[RECT],
) -> RECT {
    let (x, y) = match action {
        Drag::Move => (Adjustment::Move, Adjustment::Move),
        Drag::Resize { x, y } => (
            x.map_or(Adjustment::Keep, Adjustment::Resize),
            y.map_or(Adjustment::Keep, Adjustment::Resize),
        ),
    };
    let horizontal = Span::new(origin.left, origin.right);
    let vertical = Span::new(origin.top, origin.bottom);
    let limit_x = Span::new(work.left, work.right);
    let limit_y = Span::new(work.top, work.bottom);
    // Project both axes first, so moving diagonally can still snap on either axis.
    let project_x = snap_axis(
        horizontal,
        limit_x,
        delta.x,
        px(minimum_size[0], dpi),
        x,
        std::iter::empty(),
        0,
        0,
    );
    let project_y = snap_axis(
        vertical,
        limit_y,
        delta.y,
        px(minimum_size[1], dpi),
        y,
        std::iter::empty(),
        0,
        0,
    );
    let threshold = px(SNAP_DISTANCE, dpi);
    let height_alignment_reach = if matches!(y, Adjustment::Resize(_)) {
        px(HEIGHT_ALIGNMENT_REACH, dpi)
    } else {
        threshold
    };
    let x = snap_axis(
        horizontal,
        limit_x,
        delta.x,
        px(minimum_size[0], dpi),
        x,
        peers.iter().map(|peer| {
            (
                Span::new(peer.left, peer.right),
                project_y.gap(Span::new(peer.top, peer.bottom)),
            )
        }),
        threshold,
        threshold,
    );
    let y = snap_axis(
        vertical,
        limit_y,
        delta.y,
        px(minimum_size[1], dpi),
        y,
        peers.iter().map(|peer| {
            (
                Span::new(peer.top, peer.bottom),
                project_x.gap(Span::new(peer.left, peer.right)),
            )
        }),
        threshold,
        height_alignment_reach,
    );
    RECT {
        left: x.start,
        top: y.start,
        right: x.end,
        bottom: y.end,
    }
}

pub fn next_slot(work: RECT, source: RECT, dpi: i32, peers: &[RECT]) -> RECT {
    let [width, height] = DEFAULT_SIZE.map(|value| px(value, dpi));
    let gap = px(8, dpi);
    let free = |&rect: &RECT| peers.iter().all(|&peer| !overlaps(rect, peer));
    let adjacent = [
        (source.left, source.bottom + gap),
        (source.left - width - gap, source.top),
        (source.right + gap, source.top),
        (source.left, source.top - height - gap),
    ];
    for (x, y) in adjacent {
        let rect = sized(x, y, width, height);
        if rect.left >= work.left
            && rect.top >= work.top
            && rect.right <= work.right
            && rect.bottom <= work.bottom
            && free(&rect)
        {
            return rect;
        }
    }
    let base = fit(
        sized(
            work.right - width - px(28, dpi),
            work.top + px(40, dpi),
            width,
            height,
        ),
        work,
    );
    for y in (work.top..=(work.bottom - height)).step_by((height + gap) as usize) {
        for x in (work.left..=(work.right - width))
            .rev()
            .step_by((width + gap) as usize)
        {
            let rect = sized(x, y, width, height);
            if free(&rect) {
                return rect;
            }
        }
    }
    fit(
        sized(
            base.left - px(24, dpi),
            base.top + px(24, dpi),
            width,
            height,
        ),
        work,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_to_the_work_edge_and_aligns_with_a_neighbor() {
        let work = sized(-1000, 0, 1000, 760);
        let peer = sized(-680, 260, 230, 140);
        let pane = sized(-900, 80, 230, 140);
        let aligned = drag_bounds(
            pane,
            work,
            POINT { x: 217, y: 37 },
            Drag::Move,
            MIN_SIZE,
            96,
            &[peer],
        );
        assert_eq!([aligned.left, aligned.bottom], [peer.left, peer.top]);
        assert!(!overlaps(aligned, peer));
        let edge = drag_bounds(
            pane,
            work,
            POINT { x: -93, y: 0 },
            Drag::Move,
            MIN_SIZE,
            96,
            &[],
        );
        assert_eq!(edge.left, -1000);
    }

    #[test]
    fn panes_snap_flush_from_either_side_at_high_dpi() {
        let work = sized(0, 0, 1600, 1000);
        let peer = sized(650, 300, 400, 300);
        const DPI: i32 = 144;
        let gap = px(8, DPI);
        let from_left = sized(peer.left - gap - 400, peer.top + 3, 400, 300);
        let from_right = sized(peer.right + gap, peer.top + 3, 400, 300);
        let left = drag_bounds(
            from_left,
            work,
            POINT::default(),
            Drag::Move,
            MIN_SIZE,
            DPI,
            &[peer],
        );
        let right = drag_bounds(
            from_right,
            work,
            POINT::default(),
            Drag::Move,
            MIN_SIZE,
            DPI,
            &[peer],
        );
        assert_eq!([left.right, right.left], [peer.left, peer.right]);
        assert_eq!([left.top, right.top], [peer.top, peer.top]);
        assert!(!overlaps(left, peer) && !overlaps(right, peer));

        let resize = Drag::Resize {
            x: None,
            y: Some(Edge::Start),
        };
        let below = sized(peer.left, peer.bottom + gap, 400, 300);
        let resized = drag_bounds(
            below,
            work,
            POINT::default(),
            resize,
            MIN_SIZE,
            DPI,
            &[peer],
        );
        assert_eq!([resized.top, resized.bottom], [peer.bottom, below.bottom]);
    }

    #[test]
    fn resizes_only_the_held_edges_and_honors_the_minimum() {
        let work = sized(0, 0, 1000, 760);
        let pane = sized(100, 100, 300, 240);
        let action = Drag::Resize {
            x: Some(Edge::Start),
            y: Some(Edge::End),
        };
        let rect = drag_bounds(
            pane,
            work,
            POINT { x: 150, y: 414 },
            action,
            MIN_SIZE,
            96,
            &[],
        );
        assert_eq!(
            [rect.left, rect.right, rect.top, rect.bottom],
            [176, 400, 100, 760]
        );
    }

    #[test]
    fn height_resize_aligns_top_and_bottom_across_a_gap() {
        let work = sized(0, 0, 1600, 1000);
        let pane = sized(100, 150, 300, 280);
        let peer = sized(480, 100, 300, 400);

        let bottom = drag_bounds(
            pane,
            work,
            POINT { x: 0, y: 63 },
            Drag::Resize {
                x: None,
                y: Some(Edge::End),
            },
            MIN_SIZE,
            96,
            &[peer],
        );
        assert_eq!([bottom.top, bottom.bottom], [pane.top, peer.bottom]);
        assert_eq!([bottom.left, bottom.right], [pane.left, pane.right]);

        let top = drag_bounds(
            pane,
            work,
            POINT { x: 0, y: -43 },
            Drag::Resize {
                x: None,
                y: Some(Edge::Start),
            },
            MIN_SIZE,
            96,
            &[peer],
        );
        assert_eq!([top.top, top.bottom], [peer.top, pane.bottom]);
        assert_eq!([top.left, top.right], [pane.left, pane.right]);
    }

    #[test]
    fn height_alignment_reach_scales_with_dpi_and_ignores_distant_edges() {
        let work = sized(0, 0, 1600, 1000);
        let pane = sized(100, 120, 360, 300);
        let nearby = sized(pane.right + px(120, 144), 120, 360, 400);
        let distant = sized(pane.right + px(180, 144), 120, 360, 400);
        let action = Drag::Resize {
            x: None,
            y: Some(Edge::End),
        };
        let delta = POINT { x: 0, y: 88 };
        let bottom = drag_bounds(pane, work, delta, action, MIN_SIZE, 144, &[nearby]);
        assert_eq!(bottom.bottom, nearby.bottom);
        let unsnapped = drag_bounds(pane, work, delta, action, MIN_SIZE, 144, &[distant]);
        assert_eq!(unsnapped.bottom, pane.bottom + delta.y);

        // Widen the same-edge search for height resizing only. A nearby pane's
        // opposite vertical edge must still require immediate adjacency.
        let opposite = sized(nearby.left, 520, 360, 300);
        let unsnapped = drag_bounds(pane, work, delta, action, MIN_SIZE, 144, &[opposite]);
        assert_eq!(unsnapped.bottom, pane.bottom + delta.y);
    }

    #[test]
    fn adds_next_to_the_source_without_covering_an_existing_box() {
        let work = sized(0, 0, 1000, 760);
        let pane = sized(662, 40, 310, 254);
        let below = next_slot(work, pane, 96, &[pane]);
        assert_eq!([below.left, below.top], [662, 302]);
        let left = next_slot(work, pane, 96, &[pane, below]);
        assert_eq!([left.left, left.top], [pane.left - DEFAULT_SIZE[0] - 8, 40]);
    }
}
