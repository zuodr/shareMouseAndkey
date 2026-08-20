//! Screen identity, geometry, and the edge-adjacency layout that drives switching.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Stable identifier for one participating machine's desktop.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ScreenId(pub String);

impl ScreenId {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ScreenId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    /// The edge a pointer arrives at after crossing out of this one.
    /// Leaving to the right means entering from the left.
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// The bounding box of a machine's whole desktop, in that machine's own pixels.
///
/// Multi-monitor setups are flattened into a single virtual rectangle, matching how
/// both Windows and macOS expose their virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenGeometry {
    pub width: i32,
    pub height: i32,
}

impl ScreenGeometry {
    pub const fn new(width: i32, height: i32) -> Self {
        Self { width, height }
    }

    /// Clamps a point into this geometry. Injection targets reject out-of-range
    /// coordinates, so every computed entry point passes through here.
    pub const fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        let cx = if x < 0 {
            0
        } else if x >= self.width {
            self.width - 1
        } else {
            x
        };
        let cy = if y < 0 {
            0
        } else if y >= self.height {
            self.height - 1
        } else {
            y
        };
        (cx, cy)
    }

    /// Where the pointer should appear when entering through `edge`, given how far
    /// along the *departure* edge it was (`ratio` in 0.0..=1.0).
    ///
    /// Using a ratio rather than raw pixels keeps the crossing point visually
    /// continuous between machines with different resolutions — leaving a 1080p screen
    /// at its vertical midpoint arrives at the midpoint of a 4K screen, not a quarter
    /// of the way down it.
    pub fn entry_point(&self, edge: Edge, ratio: f32) -> (i32, i32) {
        let r = ratio.clamp(0.0, 1.0);
        // Inset by one pixel so the pointer lands *inside* the screen rather than on the
        // outermost row, which would immediately re-trigger edge detection.
        const INSET: i32 = 1;
        match edge {
            Edge::Left => (INSET, (r * (self.height - 1) as f32).round() as i32),
            Edge::Right => (
                self.width - 1 - INSET,
                (r * (self.height - 1) as f32).round() as i32,
            ),
            Edge::Top => ((r * (self.width - 1) as f32).round() as i32, INSET),
            Edge::Bottom => (
                (r * (self.width - 1) as f32).round() as i32,
                self.height - 1 - INSET,
            ),
        }
    }

    /// How far along `edge` the point `(x, y)` sits, as a 0.0..=1.0 ratio.
    /// This is the value handed to [`Self::entry_point`] on the receiving screen.
    pub fn exit_ratio(&self, edge: Edge, x: i32, y: i32) -> f32 {
        let (pos, span) = if edge.is_horizontal() {
            (y, self.height - 1)
        } else {
            (x, self.width - 1)
        };
        if span <= 0 {
            return 0.0;
        }
        (pos as f32 / span as f32).clamp(0.0, 1.0)
    }
}

/// Which screen sits on each side of each screen.
///
/// Adjacency is stored per-edge rather than as a grid so that non-rectangular
/// arrangements (an L of three machines, say) are expressible.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScreenLayout {
    links: HashMap<(ScreenId, Edge), ScreenId>,
}

impl ScreenLayout {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that leaving `from` through `edge` arrives at `to`, and installs the
    /// reverse link so the pointer can always get back.
    pub fn link(&mut self, from: ScreenId, edge: Edge, to: ScreenId) -> &mut Self {
        self.links
            .insert((from.clone(), edge), to.clone());
        self.links.insert((to, edge.opposite()), from);
        self
    }

    pub fn neighbour(&self, from: &ScreenId, edge: Edge) -> Option<&ScreenId> {
        self.links.get(&(from.clone(), edge))
    }

    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linking_installs_the_return_path() {
        let (a, b) = (ScreenId::new("win"), ScreenId::new("mac"));
        let mut layout = ScreenLayout::new();
        layout.link(a.clone(), Edge::Right, b.clone());

        assert_eq!(layout.neighbour(&a, Edge::Right), Some(&b));
        // Without the reverse link the pointer could never come back.
        assert_eq!(layout.neighbour(&b, Edge::Left), Some(&a));
        assert_eq!(layout.neighbour(&a, Edge::Left), None);
    }

    #[test]
    fn entry_point_stays_inside_and_off_the_edge() {
        let g = ScreenGeometry::new(1920, 1080);
        let (x, y) = g.entry_point(Edge::Left, 0.5);
        assert_eq!(x, 1);
        // Midpoint of the 0..=1079 span, rounded half away from zero.
        assert_eq!(y, 540);

        let (x, _) = g.entry_point(Edge::Right, 0.0);
        assert_eq!(x, 1918);
    }

    #[test]
    fn crossing_preserves_relative_position_across_resolutions() {
        let hd = ScreenGeometry::new(1920, 1080);
        let uhd = ScreenGeometry::new(3840, 2160);

        // Leave the 1080p screen exactly halfway down its right edge.
        let ratio = hd.exit_ratio(Edge::Right, 1919, 539);
        let (_, y) = uhd.entry_point(Edge::Left, ratio);

        // It must arrive halfway down the 4K screen, not a quarter of the way.
        let midpoint = (uhd.height - 1) / 2;
        assert!((y - midpoint).abs() <= 1, "y={y} midpoint={midpoint}");
    }

    #[test]
    fn clamp_bounds_coordinates() {
        let g = ScreenGeometry::new(800, 600);
        assert_eq!(g.clamp(-5, 900), (0, 599));
        assert_eq!(g.clamp(400, 300), (400, 300));
    }
}
