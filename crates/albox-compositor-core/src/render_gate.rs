//! Decides when the screen is rendered. No DRM types, so host tests cover it.
//!
//! A commit or a scene change marks the gate dirty; one dirty state gives one
//! render, at once when no flip is pending, otherwise when the flip completes.
//! Whether a flip is pending is asked of the target, never stored here.

use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::compositor::{with_surface_tree_downward, TraversalAction};

use crate::state::AlboxState;

/// What one render attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderOutcome {
    /// A frame was queued for a flip.
    Queued,
    /// No pixels changed; nothing was queued.
    Empty,
}

pub trait RenderTarget {
    fn flip_pending(&self) -> bool;
    fn render(&mut self, state: &mut AlboxState) -> Result<RenderOutcome, String>;
    /// Forget buffer contents so that the next render repaints everything.
    fn reset_buffers(&mut self);
}

/// What is on screen apart from the buffer contents. Changes without a commit
/// (error screen, app switch, client gone) show up here.
#[derive(Debug, PartialEq)]
struct SceneKey {
    error: Option<String>,
    size: (i32, i32),
    surfaces: Vec<ObjectId>,
}

impl SceneKey {
    fn of(state: &AlboxState) -> Self {
        let mut surfaces = Vec::new();
        for root in state.mapped_surfaces() {
            with_surface_tree_downward(
                &root,
                (),
                |_, _, &()| TraversalAction::DoChildren(()),
                |surface, _, &()| surfaces.push(surface.id()),
                |_, _, &()| true,
            );
        }
        let size = state.output_logical_size();
        Self {
            error: state.error_text().map(str::to_owned),
            size: (size.w, size.h),
            surfaces,
        }
    }
}

pub struct RenderGate {
    dirty: bool,
    /// The last render changed no pixels: its frame callbacks still have to go
    /// out, throttled by the tick.
    pub callbacks_due: bool,
    retry_wait: bool,
    scene: Option<SceneKey>,
}

impl Default for RenderGate {
    fn default() -> Self {
        Self {
            dirty: true,
            callbacks_due: false,
            retry_wait: false,
            scene: None,
        }
    }
}

impl RenderGate {
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn should_render(&self, active: bool, flip_pending: bool) -> bool {
        active && self.dirty && !flip_pending && !self.retry_wait
    }

    /// The loop tick allows one retry after a failed frame.
    pub fn on_tick(&mut self) {
        self.retry_wait = false;
    }

    /// A rendered frame did not reach the screen: repaint fully on the next tick.
    pub fn frame_lost(&mut self, target: &mut impl RenderTarget) {
        self.dirty = true;
        self.retry_wait = true;
        target.reset_buffers();
    }

    /// Render if something changed and the target can take a frame; returns
    /// whether it rendered. Takes the state because the gate lives inside it.
    pub fn try_render(
        state: &mut AlboxState,
        target: &mut impl RenderTarget,
        active: bool,
    ) -> Result<bool, String> {
        let scene = SceneKey::of(state);
        if state.gate.scene.as_ref() != Some(&scene) {
            state.gate.scene = Some(scene);
            state.gate.dirty = true;
        }
        if !state.gate.should_render(active, target.flip_pending()) {
            return Ok(false);
        }
        state.gate.dirty = false;
        match target.render(state) {
            Ok(outcome) => {
                state.gate.callbacks_due = outcome == RenderOutcome::Empty;
                Ok(true)
            }
            Err(error) => {
                state.gate.frame_lost(target);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::reexports::wayland_server::Display;

    use super::*;
    use crate::state::SharedState;

    #[derive(Clone, Copy, Default)]
    struct Slot {
        age: usize,
        generation: u64,
    }

    /// Two swapchain slots with smithay's age and damage-history rules.
    #[derive(Default)]
    struct Fake {
        slots: [Slot; 2],
        on_screen: Option<usize>,
        pending: Option<usize>,
        /// New damage of each rendered frame, newest first.
        history: Vec<bool>,
        content: u64,
        rendered: u64,
        renders: usize,
        queued: usize,
        fail_queue: usize,
        ignore_reset: bool,
    }

    impl Fake {
        fn vblank(&mut self) {
            if let Some(slot) = self.pending.take() {
                self.on_screen = Some(slot);
            }
        }

        fn screen_generation(&self) -> u64 {
            self.on_screen.map_or(0, |i| self.slots[i].generation)
        }
    }

    impl RenderTarget for Fake {
        fn flip_pending(&self) -> bool {
            self.pending.is_some()
        }

        fn render(&mut self, _state: &mut AlboxState) -> Result<RenderOutcome, String> {
            assert!(self.pending.is_none(), "render while a flip is pending");
            self.renders += 1;
            let slot = (0..2)
                .find(|i| Some(*i) != self.on_screen)
                .expect("free slot");
            let age = self.slots[slot].age;
            let new_damage = self.content != self.rendered;
            let full = age == 0 || self.history.len() < age;
            if !full && !new_damage && !self.history.iter().take(age - 1).any(|d| *d) {
                return Ok(RenderOutcome::Empty);
            }
            self.history.insert(0, new_damage);
            self.rendered = self.content;
            self.slots[slot].generation = self.content;
            // smithay marks the slot submitted before the flip can fail.
            let other = &mut self.slots[1 - slot];
            if other.age > 0 {
                other.age += 1;
            }
            self.slots[slot].age = 1;
            if self.fail_queue > 0 {
                self.fail_queue -= 1;
                return Err("queue failed".into());
            }
            self.pending = Some(slot);
            self.queued += 1;
            Ok(RenderOutcome::Queued)
        }

        fn reset_buffers(&mut self) {
            if !self.ignore_reset {
                self.slots.iter_mut().for_each(|s| s.age = 0);
            }
        }
    }

    struct Rig {
        _display: Display<AlboxState>,
        state: AlboxState,
        fake: Fake,
    }

    impl Rig {
        fn new() -> Self {
            let display: Display<AlboxState> = Display::new().unwrap();
            let state = AlboxState::new(&display.handle(), SharedState::new());
            Self {
                _display: display,
                state,
                fake: Fake::default(),
            }
        }

        fn commit(&mut self) {
            self.fake.content += 1;
            self.state.gate.mark_dirty();
        }

        fn try_render(&mut self) -> Result<bool, String> {
            RenderGate::try_render(&mut self.state, &mut self.fake, true)
        }

        fn tick(&mut self) -> Result<bool, String> {
            self.state.gate.on_tick();
            self.try_render()
        }

        /// Complete the flip the way the backend does, then tick a few times.
        fn settle(&mut self) {
            for _ in 0..4 {
                self.fake.vblank();
                self.try_render().unwrap();
                self.tick().unwrap();
            }
        }

        /// Two good frames, so that both slots hold history.
        fn warmed() -> Self {
            let mut rig = Self::new();
            for _ in 0..2 {
                rig.commit();
                rig.try_render().unwrap();
                rig.settle();
            }
            rig
        }
    }

    #[test]
    fn one_flip_per_commit() {
        let mut rig = Rig::new();
        for _ in 0..10 {
            rig.commit();
            rig.try_render().unwrap();
            rig.settle();
        }
        assert_eq!(rig.fake.queued, 10);
        assert_eq!(rig.fake.screen_generation(), 10);

        // The old policy, a render on every tick, flips twice per commit.
        let mut old = Rig::new();
        for _ in 0..10 {
            old.fake.content += 1;
            for _ in 0..4 {
                old.fake.render(&mut old.state).unwrap();
                old.fake.vblank();
            }
        }
        assert_eq!(old.fake.queued, 20);
    }

    #[test]
    fn commit_renders_without_a_tick() {
        let mut rig = Rig::warmed();
        let before = rig.fake.renders;
        rig.commit();
        assert_eq!(rig.try_render(), Ok(true));
        assert_eq!(rig.fake.renders, before + 1);
    }

    #[test]
    fn commit_during_flip_renders_on_completion() {
        let mut rig = Rig::warmed();
        rig.commit();
        rig.try_render().unwrap();
        let before = rig.fake.renders;
        for _ in 0..2 {
            rig.commit();
            assert_eq!(rig.try_render(), Ok(false));
            assert_eq!(rig.tick(), Ok(false));
        }
        rig.fake.vblank();
        assert_eq!(rig.try_render(), Ok(true));
        assert_eq!(rig.try_render(), Ok(false));
        assert_eq!(rig.fake.renders, before + 1);
    }

    #[test]
    fn idle_tick_skips_render() {
        let mut rig = Rig::warmed();
        let renders = rig.fake.renders;
        let events = rig.state.shared.events_len();
        for _ in 0..1000 {
            assert_eq!(rig.tick(), Ok(false));
        }
        assert_eq!(rig.fake.renders, renders);
        assert_eq!(rig.state.shared.events_len(), events);
    }

    #[test]
    fn failed_queue_without_reset_loses_the_frame() {
        let mut rig = Rig::warmed();
        rig.fake.ignore_reset = true;
        let shown = rig.fake.screen_generation();
        rig.fake.fail_queue = 1;
        rig.commit();
        assert!(rig.try_render().is_err());
        let queued = rig.fake.queued;
        assert_eq!(rig.tick(), Ok(true));
        assert!(rig.state.gate.callbacks_due, "the retry was Empty");
        assert_eq!(rig.fake.queued, queued);
        assert_eq!(rig.fake.screen_generation(), shown);
    }

    /// After a lost frame: nothing before the tick, then one full repaint.
    fn assert_repainted_on_tick(rig: &mut Rig) {
        let renders = rig.fake.renders;
        let queued = rig.fake.queued;
        for _ in 0..3 {
            rig.commit();
            assert_eq!(rig.try_render(), Ok(false));
        }
        assert_eq!(rig.fake.renders, renders);
        assert_eq!(rig.tick(), Ok(true));
        assert_eq!(rig.fake.queued, queued + 1);
        rig.fake.vblank();
        assert_eq!(rig.fake.screen_generation(), rig.fake.content);
        for _ in 0..100 {
            rig.tick().unwrap();
        }
        assert_eq!(rig.fake.renders, renders + 1);
    }

    #[test]
    fn failed_queue_is_repainted_on_the_next_tick() {
        let mut rig = Rig::warmed();
        rig.fake.fail_queue = 1;
        rig.commit();
        assert!(rig.try_render().is_err());
        assert_repainted_on_tick(&mut rig);
    }

    #[test]
    fn lost_flip_is_repainted() {
        let mut rig = Rig::warmed();
        rig.commit();
        rig.try_render().unwrap();
        rig.fake.pending = None;
        rig.state.gate.frame_lost(&mut rig.fake);
        assert_repainted_on_tick(&mut rig);
    }

    #[test]
    fn inactive_never_renders() {
        let mut rig = Rig::new();
        for _ in 0..10 {
            rig.commit();
            rig.state.gate.on_tick();
            assert_eq!(
                RenderGate::try_render(&mut rig.state, &mut rig.fake, false),
                Ok(false)
            );
        }
        assert_eq!(rig.fake.renders, 0);
        assert_eq!(rig.try_render(), Ok(true));
    }

    #[test]
    fn pending_cleared_elsewhere_recovers() {
        let mut rig = Rig::warmed();
        rig.commit();
        rig.try_render().unwrap();
        rig.fake.pending = None;
        rig.commit();
        assert_eq!(rig.try_render(), Ok(true));
    }
}
