//! The screen-switching state machine.
//!
//! One engine runs on the server (the machine owning the physical keyboard and mouse).
//! It tracks which screen is active and converts raw pointer deltas into either local
//! motion or a switch to a neighbouring screen.

use crate::screen::{Edge, ScreenGeometry, ScreenId, ScreenLayout};
use std::collections::{HashMap, HashSet};

/// Pixels of continued push past an edge required before the pointer crosses over.
///
/// Without resistance, aiming at a window's close button in the top-right corner would
/// fling the pointer onto the next machine. The overshoot must be *sustained*, so a
/// single fast flick that overshoots by a few pixels does not trigger a switch.
pub const DEFAULT_EDGE_RESISTANCE: i32 = 24;

/// Along-edge motion, in pixels per event, that counts as sliding rather than pushing.
///
/// A real mouse pushing into a bezel still jitters by one or two pixels on the other
/// axis. More than this in a single event is the user tracking towards a corner button.
const ALONG_SLIDE: i32 = 8;

/// What the caller must do as a result of feeding input to the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    /// Pointer stayed on the active screen; `at` is its new position there.
    Stay { at: (i32, i32) },
    /// Pointer crossed onto another screen.
    Switch {
        from: ScreenId,
        to: ScreenId,
        /// Where the pointer should appear on the destination screen.
        entry: (i32, i32),
        /// True when `to` is this machine's own screen, meaning the local cursor must
        /// be unpinned and warped back to `entry`.
        to_local: bool,
    },
}

#[derive(Debug)]
pub struct SwitchEngine {
    local: ScreenId,
    active: ScreenId,
    layout: ScreenLayout,
    geometries: HashMap<ScreenId, ScreenGeometry>,
    cursor: (i32, i32),
    /// Accumulated push beyond the current edge, reset whenever the pointer comes back
    /// inside or changes which edge it is pressing against.
    overshoot: i32,
    pressing: Option<Edge>,
    resistance: i32,
    locked: bool,
    /// Screens that currently have a live connection and can accept input.
    ///
    /// A configured neighbour is not necessarily reachable - the machine may be off, or
    /// not started yet. Handing the pointer to one would strand it: input would be sent
    /// into a dead connection while the user sees no cursor anywhere.
    available: HashSet<ScreenId>,
}

impl SwitchEngine {
    pub fn new(local: ScreenId, local_geometry: ScreenGeometry) -> Self {
        let mut geometries = HashMap::new();
        geometries.insert(local.clone(), local_geometry);
        Self {
            active: local.clone(),
            local,
            layout: ScreenLayout::new(),
            geometries,
            cursor: (local_geometry.width / 2, local_geometry.height / 2),
            overshoot: 0,
            pressing: None,
            resistance: DEFAULT_EDGE_RESISTANCE,
            locked: false,
            available: HashSet::new(),
        }
    }

    pub fn with_layout(mut self, layout: ScreenLayout) -> Self {
        self.layout = layout;
        self
    }

    pub fn with_resistance(mut self, pixels: i32) -> Self {
        self.resistance = pixels.max(0);
        self
    }

    /// Registers a client screen's geometry, learned during its handshake, and marks it
    /// reachable.
    pub fn register_screen(&mut self, id: ScreenId, geometry: ScreenGeometry) {
        self.geometries.insert(id.clone(), geometry);
        self.available.insert(id);
    }

    /// Marks a screen unreachable after its connection drops.
    ///
    /// If the pointer is currently on that screen it is brought straight home, otherwise
    /// it would be stranded on a machine that can no longer be driven.
    pub fn drop_screen(&mut self, id: &ScreenId) -> Option<Transition> {
        self.available.remove(id);
        if &self.active != id {
            return None;
        }

        let from = std::mem::replace(&mut self.active, self.local.clone());
        let geom = self.geometry_of(&self.local);
        let entry = (geom.width / 2, geom.height / 2);
        self.cursor = entry;
        self.reset_edge_pressure();

        Some(Transition::Switch {
            from,
            to: self.local.clone(),
            entry,
            to_local: true,
        })
    }

    /// Whether a screen can currently receive input. The local screen always can.
    pub fn is_available(&self, id: &ScreenId) -> bool {
        id == &self.local || self.available.contains(id)
    }

    pub fn layout_mut(&mut self) -> &mut ScreenLayout {
        &mut self.layout
    }

    pub fn active(&self) -> &ScreenId {
        &self.active
    }

    pub fn local(&self) -> &ScreenId {
        &self.local
    }

    /// True while input is being forwarded to another machine.
    pub fn is_remote(&self) -> bool {
        self.active != self.local
    }

    pub fn cursor(&self) -> (i32, i32) {
        self.cursor
    }

    /// Accumulated push past the current edge. Exposed so the server can log why a
    /// crossing has not happened yet.
    pub fn overshoot(&self) -> i32 {
        self.overshoot
    }

    pub fn local_size(&self) -> (i32, i32) {
        let g = self.geometry_of(&self.local);
        (g.width, g.height)
    }

    /// Pins the pointer to the active screen (the Scroll Lock behaviour users expect
    /// from KVM software). While locked, edges do not switch.
    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
        if locked {
            self.reset_edge_pressure();
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Re-syncs the tracked position with the real local cursor, without edge detection.
    ///
    /// Used when the position is known to have jumped for reasons unrelated to the user
    /// pushing at an edge - a `SetCursorPos` from another application, or the pointer
    /// being warped home after a disconnect.
    pub fn sync_cursor(&mut self, x: i32, y: i32) {
        if !self.is_remote() {
            self.cursor = (x, y);
            self.reset_edge_pressure();
        }
    }

    /// True when the local cursor is sitting on a screen border.
    ///
    /// Used by the server to decide whether a hardware delta (from Raw Input) should
    /// count as a push past that border. Interior deltas are ignored so they cannot
    /// desynchronise the tracked position from the real cursor.
    pub fn against_local_edge(&self) -> bool {
        if self.is_remote() {
            return false;
        }
        edge_at(
            &self.geometry_of(&self.local),
            self.cursor.0,
            self.cursor.1,
        )
        .is_some()
    }

    /// Feeds an absolute local cursor position and reports whether to hand over.
    ///
    /// This is the local-screen counterpart of [`Self::on_pointer_delta`], and it exists
    /// because the two situations give fundamentally different information.
    ///
    /// While a remote screen is active the pointer is pinned, so the hook reports genuine
    /// hardware deltas. While the *local* screen is active the pointer is free, and the
    /// OS clamps its reported position at the screen border. A real mouse almost never
    /// repeats the exact same `(x, y)` though: pushing right still jitters up and down
    /// by a pixel or two. Treating any change as "not a push" made crossing impossible.
    ///
    /// Sliding *along* the edge by more than [`ALONG_SLIDE`] pixels in one event is
    /// still ignored, so aiming for a corner button does not hand the pointer over.
    pub fn on_local_cursor(&mut self, x: i32, y: i32) -> Transition {
        if self.is_remote() {
            return Transition::Stay { at: self.cursor };
        }

        let prev = self.cursor;
        self.cursor = (x, y);

        if self.locked {
            return Transition::Stay { at: self.cursor };
        }

        let geom = self.geometry_of(&self.local);
        let Some(edge) = edge_at(&geom, x, y) else {
            self.reset_edge_pressure();
            return Transition::Stay { at: self.cursor };
        };

        let along = match edge {
            Edge::Left | Edge::Right => (y - prev.1).abs(),
            Edge::Top | Edge::Bottom => (x - prev.0).abs(),
        };
        if along > ALONG_SLIDE {
            self.pressing = Some(edge);
            self.overshoot = 0;
            return Transition::Stay { at: self.cursor };
        }

        // First contact with this edge: start the press but do not count the arrival
        // itself, so merely touching a border control does not cross.
        if self.pressing != Some(edge) {
            self.pressing = Some(edge);
            self.overshoot = 0;
            if edge_at(&geom, prev.0, prev.1) != Some(edge) {
                return Transition::Stay { at: self.cursor };
            }
        }

        self.overshoot += self.stall_step();

        if self.overshoot < self.resistance {
            return Transition::Stay { at: self.cursor };
        }

        let Some(target) = self.layout.neighbour(&self.active, edge).cloned() else {
            self.overshoot = self.resistance;
            return Transition::Stay { at: self.cursor };
        };
        if !self.is_available(&target) {
            self.overshoot = self.resistance;
            return Transition::Stay { at: self.cursor };
        }

        let ratio = geom.exit_ratio(edge, x, y);
        let target_geom = self.geometry_of(&target);
        let entry = target_geom.entry_point(edge.opposite(), ratio);

        let from = std::mem::replace(&mut self.active, target.clone());
        self.cursor = entry;
        self.reset_edge_pressure();

        Transition::Switch {
            from,
            to: target,
            entry,
            to_local: false,
        }
    }

    /// Pressure contributed by one stalled motion event.
    ///
    /// Scaled so roughly six events cross at the default resistance: at typical mouse
    /// report rates that is a push of well under a tenth of a second, which feels
    /// immediate while still being clearly deliberate.
    fn stall_step(&self) -> i32 {
        (self.resistance / 6).max(1)
    }

    fn reset_edge_pressure(&mut self) {
        self.overshoot = 0;
        self.pressing = None;
    }

    fn geometry_of(&self, id: &ScreenId) -> ScreenGeometry {
        // A screen is registered before it can become active, so the fallback only
        // guards against a malformed configuration rather than normal operation.
        self.geometries
            .get(id)
            .copied()
            .unwrap_or(ScreenGeometry::new(1920, 1080))
    }

    /// Feeds one pointer delta and reports what should happen.
    pub fn on_pointer_delta(&mut self, dx: i32, dy: i32) -> Transition {
        let geom = self.geometry_of(&self.active);
        let raw_x = self.cursor.0 + dx;
        let raw_y = self.cursor.1 + dy;

        let Some(edge) = detect_edge(&geom, raw_x, raw_y) else {
            // Fully inside: clear any pressure built up against a previous edge.
            self.cursor = (raw_x, raw_y);
            self.reset_edge_pressure();
            return Transition::Stay { at: self.cursor };
        };

        // Clamp so the pointer visually rests against the edge while pressure builds.
        self.cursor = geom.clamp(raw_x, raw_y);

        if self.locked {
            return Transition::Stay { at: self.cursor };
        }

        // Switching edges restarts the count, so sliding along the top edge and then
        // pushing left does not inherit the top edge's accumulated pressure.
        if self.pressing != Some(edge) {
            self.pressing = Some(edge);
            self.overshoot = 0;
        }
        // Cap how much a single event may contribute. A fast flick can report a delta of
        // hundreds of pixels in one packet, which would punch through the resistance
        // instantly and defeat its purpose. Requiring several events makes crossing a
        // sustained gesture rather than an accident of pointer speed.
        let step_cap = self.resistance / 2 + 1;
        self.overshoot += overshoot_amount(&geom, edge, raw_x, raw_y).min(step_cap);

        if self.overshoot < self.resistance {
            return Transition::Stay { at: self.cursor };
        }

        let Some(target) = self.layout.neighbour(&self.active, edge).cloned() else {
            // No neighbour in that direction: stay put and stop accumulating so the
            // counter cannot silently overflow while the user works near the edge.
            self.overshoot = self.resistance;
            return Transition::Stay { at: self.cursor };
        };

        if !self.is_available(&target) {
            // The neighbour is configured but not connected. Treat the edge as solid:
            // crossing would move the pointer onto a machine that cannot show it, and
            // the user would be left with no visible cursor on either screen.
            self.overshoot = self.resistance;
            return Transition::Stay { at: self.cursor };
        }

        let ratio = geom.exit_ratio(edge, self.cursor.0, self.cursor.1);
        let target_geom = self.geometry_of(&target);
        let entry = target_geom.entry_point(edge.opposite(), ratio);

        let from = std::mem::replace(&mut self.active, target.clone());
        self.cursor = entry;
        self.reset_edge_pressure();

        Transition::Switch {
            from,
            to: target,
            entry,
            to_local: self.active == self.local,
        }
    }
}

/// Which edge, if any, the point lies beyond. Horizontal overrun wins over vertical so
/// a corner behaves as a left/right crossing, matching the usual side-by-side setup.
fn detect_edge(geom: &ScreenGeometry, x: i32, y: i32) -> Option<Edge> {
    if x < 0 {
        Some(Edge::Left)
    } else if x >= geom.width {
        Some(Edge::Right)
    } else if y < 0 {
        Some(Edge::Top)
    } else if y >= geom.height {
        Some(Edge::Bottom)
    } else {
        None
    }
}

/// Which edge the point is resting *on*, if any.
///
/// Distinct from [`detect_edge`], which tests for coordinates beyond the screen. A free
/// local cursor is clamped by the OS and never leaves the screen, so resting exactly on
/// the border is the only observable signal that it has run out of room.
fn edge_at(geom: &ScreenGeometry, x: i32, y: i32) -> Option<Edge> {
    // A few pixels of slop: some mice and DPI configurations never report the
    // outermost column, so requiring `width - 1` exactly made crossing impossible.
    const ZONE: i32 = 4;
    if x <= ZONE - 1 {
        Some(Edge::Left)
    } else if x >= geom.width - ZONE {
        Some(Edge::Right)
    } else if y <= ZONE - 1 {
        Some(Edge::Top)
    } else if y >= geom.height - ZONE {
        Some(Edge::Bottom)
    } else {
        None
    }
}

/// How far past `edge` the point sits, always non-negative.
fn overshoot_amount(geom: &ScreenGeometry, edge: Edge, x: i32, y: i32) -> i32 {
    match edge {
        Edge::Left => (-x).max(0),
        Edge::Right => (x - geom.width + 1).max(0),
        Edge::Top => (-y).max(0),
        Edge::Bottom => (y - geom.height + 1).max(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_screen_engine() -> SwitchEngine {
        let win = ScreenId::new("win");
        let mac = ScreenId::new("mac");
        let mut layout = ScreenLayout::new();
        layout.link(win.clone(), Edge::Right, mac.clone());

        let mut engine = SwitchEngine::new(win, ScreenGeometry::new(1920, 1080))
            .with_layout(layout)
            .with_resistance(24);
        engine.register_screen(mac, ScreenGeometry::new(1440, 900));
        engine
    }

    #[test]
    fn stays_local_until_resistance_is_overcome() {
        let mut e = two_screen_engine();
        e.sync_cursor(1900, 500);

        // Reaching the edge is not enough on its own.
        assert!(matches!(e.on_pointer_delta(30, 0), Transition::Stay { .. }));
        assert!(!e.is_remote());

        // Sustained push past the edge crosses over.
        assert!(matches!(e.on_pointer_delta(30, 0), Transition::Switch { .. }));
        assert!(e.is_remote());
    }

    #[test]
    fn a_brief_overshoot_that_returns_inside_does_not_switch() {
        let mut e = two_screen_engine();
        e.sync_cursor(1900, 500);

        e.on_pointer_delta(25, 0); // presses the edge
        e.on_pointer_delta(-200, 0); // user pulls back inside
        e.on_pointer_delta(25, 0); // presses again from scratch

        // Pressure was reset on the way back, so it is still local.
        assert!(!e.is_remote());
    }

    #[test]
    fn one_violent_flick_cannot_cross_on_its_own() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 500); // already resting against the edge

        // A single packet reporting a huge delta, as a fast mouse sweep produces.
        assert!(matches!(
            e.on_pointer_delta(800, 0),
            Transition::Stay { .. }
        ));
        assert!(!e.is_remote(), "a lone flick must not hand over the pointer");
    }

    #[test]
    fn switching_edges_restarts_the_pressure_count() {
        let mut e = two_screen_engine();
        e.sync_cursor(1900, 5);

        e.on_pointer_delta(20, 0); // 20px against the right edge
        e.on_pointer_delta(0, -20); // now against the top edge instead

        // The right-edge pressure must not carry over to the top edge.
        assert!(!e.is_remote());
    }

    #[test]
    fn entry_point_lands_inside_the_target_screen() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 539); // halfway down the right edge

        e.on_pointer_delta(30, 0);
        let t = e.on_pointer_delta(30, 0);

        match t {
            Transition::Switch {
                entry,
                to_local,
                to,
                ..
            } => {
                assert_eq!(to.as_str(), "mac");
                assert!(!to_local);
                // Entered from the left edge of a 1440x900 screen, near its midpoint.
                assert_eq!(entry.0, 1);
                assert!((entry.1 - 449).abs() <= 2, "entry={entry:?}");
            }
            other => panic!("expected a switch, got {other:?}"),
        }
    }

    #[test]
    fn pointer_can_come_back_to_the_local_screen() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 539);
        e.on_pointer_delta(30, 0);
        e.on_pointer_delta(30, 0);
        assert!(e.is_remote());

        // Push back out through the left edge of the Mac screen.
        e.on_pointer_delta(-30, 0);
        let t = e.on_pointer_delta(-30, 0);

        match t {
            Transition::Switch { to_local, to, .. } => {
                assert!(to_local, "must report a return to the local machine");
                assert_eq!(to.as_str(), "win");
            }
            other => panic!("expected a switch home, got {other:?}"),
        }
        assert!(!e.is_remote());
    }

    #[test]
    fn a_configured_but_disconnected_screen_is_not_reachable() {
        let win = ScreenId::new("win");
        let mac = ScreenId::new("mac");
        let mut layout = ScreenLayout::new();
        layout.link(win.clone(), Edge::Right, mac.clone());

        // Linked in the layout, but never registered - the machine is not running.
        let mut e = SwitchEngine::new(win, ScreenGeometry::new(1920, 1080))
            .with_layout(layout)
            .with_resistance(24);
        e.sync_cursor(1900, 500);

        for _ in 0..20 {
            e.on_pointer_delta(50, 0);
        }
        assert!(
            !e.is_remote(),
            "the pointer must not cross onto a machine that is not connected"
        );
        assert_eq!(e.cursor().0, 1919, "pointer should rest against the edge");
    }

    #[test]
    fn a_screen_becomes_reachable_once_it_connects() {
        let mut e = two_screen_engine();
        e.sync_cursor(1900, 500);

        // `two_screen_engine` registers the Mac, so crossing works.
        e.on_pointer_delta(30, 0);
        e.on_pointer_delta(30, 0);
        assert!(e.is_remote());
    }

    #[test]
    fn losing_the_active_screen_brings_the_pointer_home() {
        let mut e = two_screen_engine();
        e.sync_cursor(1900, 500);
        e.on_pointer_delta(30, 0);
        e.on_pointer_delta(30, 0);
        assert!(e.is_remote(), "precondition: pointer is on the Mac");

        let transition = e.drop_screen(&ScreenId::new("mac"));

        match transition {
            Some(Transition::Switch { to_local, .. }) => assert!(to_local),
            other => panic!("a dropped active screen must return the pointer, got {other:?}"),
        }
        assert!(!e.is_remote(), "pointer must not be stranded on a dead link");
    }

    #[test]
    fn losing_an_inactive_screen_does_not_move_the_pointer() {
        let mut e = two_screen_engine();
        assert!(!e.is_remote());

        assert_eq!(e.drop_screen(&ScreenId::new("mac")), None);
        assert!(!e.is_remote());
    }

    #[test]
    fn a_dropped_screen_cannot_be_entered_again_until_it_returns() {
        let mut e = two_screen_engine();
        e.drop_screen(&ScreenId::new("mac"));
        e.sync_cursor(1900, 500);

        for _ in 0..20 {
            e.on_pointer_delta(50, 0);
        }
        assert!(!e.is_remote());
    }

    #[test]
    fn pushing_against_a_local_edge_eventually_crosses() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 500); // resting on the right edge

        // The OS clamps the cursor, so every further push reports the same coordinates.
        let mut crossed = false;
        for _ in 0..12 {
            if matches!(e.on_local_cursor(1919, 500), Transition::Switch { .. }) {
                crossed = true;
                break;
            }
        }
        assert!(crossed, "a sustained push at the edge must hand the pointer over");
        assert!(e.is_remote());
    }

    #[test]
    fn a_perpendicular_push_with_axis_jitter_still_crosses() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 500);

        // Real mice almost never repeat the same pixel. Pushing right still wanders
        // up and down by a pixel or two; that must not reset the pressure counter.
        let mut crossed = false;
        for i in 0..12 {
            let y = 500 + (i % 3) - 1; // 499, 500, 501, ...
            if matches!(e.on_local_cursor(1919, y), Transition::Switch { .. }) {
                crossed = true;
                break;
            }
        }
        assert!(
            crossed,
            "a push into the edge must cross even when the other axis jitters"
        );
    }

    #[test]
    fn merely_touching_the_edge_does_not_cross() {
        let mut e = two_screen_engine();
        e.sync_cursor(1000, 500);

        // Arrive at the edge in one movement, then stop moving entirely.
        assert!(matches!(
            e.on_local_cursor(1919, 500),
            Transition::Stay { .. }
        ));
        assert!(!e.is_remote(), "reaching the edge is not itself a request to cross");
    }

    #[test]
    fn sliding_along_an_edge_never_accumulates_pressure() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 200);

        // Tracking down the right edge towards a corner button: large along-edge
        // steps, as a real swipe to the close button produces. One-pixel steps would
        // be indistinguishable from the jitter of a perpendicular push.
        for y in (200..400).step_by(16) {
            e.on_local_cursor(1919, y);
        }
        assert!(
            !e.is_remote(),
            "moving along an edge must not trigger a handover"
        );
    }

    #[test]
    fn pressure_resets_when_the_pointer_leaves_the_edge() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 500);

        e.on_local_cursor(1919, 500);
        e.on_local_cursor(1919, 500);
        // User pulls back into the screen.
        e.on_local_cursor(1000, 500);
        // And returns to the edge; the earlier pressure must not still be counted.
        e.on_local_cursor(1919, 500);
        assert!(!e.is_remote());
    }

    #[test]
    fn a_stall_in_the_middle_of_the_screen_is_ignored() {
        let mut e = two_screen_engine();
        e.sync_cursor(1000, 500);

        for _ in 0..50 {
            e.on_local_cursor(1000, 500);
        }
        assert!(!e.is_remote(), "only edges may hand the pointer over");
    }

    #[test]
    fn a_locked_screen_ignores_edge_pushes() {
        let mut e = two_screen_engine();
        e.sync_cursor(1919, 500);
        e.set_locked(true);

        for _ in 0..30 {
            e.on_local_cursor(1919, 500);
        }
        assert!(!e.is_remote());
    }

    #[test]
    fn an_edge_push_towards_a_disconnected_screen_does_nothing() {
        let win = ScreenId::new("win");
        let mac = ScreenId::new("mac");
        let mut layout = ScreenLayout::new();
        layout.link(win.clone(), Edge::Right, mac);

        // Configured but never registered, so not reachable.
        let mut e = SwitchEngine::new(win, ScreenGeometry::new(1920, 1080))
            .with_layout(layout)
            .with_resistance(24);
        e.sync_cursor(1919, 500);

        for _ in 0..30 {
            e.on_local_cursor(1919, 500);
        }
        assert!(!e.is_remote());
    }

    #[test]
    fn locking_pins_the_pointer_to_the_active_screen() {
        let mut e = two_screen_engine();
        e.sync_cursor(1900, 500);
        e.set_locked(true);

        for _ in 0..10 {
            e.on_pointer_delta(50, 0);
        }
        assert!(
            !e.is_remote(),
            "locked screen must never hand over the pointer"
        );
    }

    #[test]
    fn an_edge_without_a_neighbour_never_switches() {
        let mut e = two_screen_engine();
        e.sync_cursor(10, 500);

        // Nothing is linked to the left of the local screen.
        for _ in 0..20 {
            e.on_pointer_delta(-50, 0);
        }
        assert!(!e.is_remote());
        assert_eq!(e.cursor().0, 0, "pointer should rest against the edge");
    }
}
