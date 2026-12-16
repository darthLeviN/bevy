use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use bevy_ecs::{prelude::Resource, schedule::SystemExecutionTimings, world::World};
use bevy_platform::{sync::Mutex, time::Instant};
use std::thread::{self, ThreadId};

/// A completed render-thread CPU wall-time envelope, in the shared ECS timing epoch.
/// Consecutive boundaries partition preparation, render graph, auxiliary submission,
/// presentation, and cleanup. These are not GPU execution or physical presentation times.
#[derive(Clone, Copy, Debug)]
pub struct RenderFrameSample {
    /// Sequence of successfully published samples.
    pub sequence: u64,
    /// Six adjacent phase boundaries, in nanoseconds since the ECS timing epoch.
    pub boundaries_ns: [u64; 6],
    /// Thread on which every boundary was recorded.
    pub thread_id: ThreadId,
}

#[derive(Default)]
struct Shared {
    enabled: AtomicBool,
    generation: AtomicUsize,
    latest: Mutex<Option<RenderFrameSample>>,
}

/// Shared latest render-frame timing; disabled by default and independent of system profiling.
#[derive(Resource, Clone)]
pub struct RenderFrameTimings(Arc<Shared>);

impl Default for RenderFrameTimings {
    fn default() -> Self {
        SystemExecutionTimings::epoch();
        Self(Arc::default())
    }
}

impl RenderFrameTimings {
    /// Enables or disables capture. Changing state discards the previous sample.
    pub fn set_enabled(&self, enabled: bool) {
        if self.0.enabled.load(Ordering::Acquire) == enabled { return; }
        let mut latest = self.0.latest.lock().unwrap();
        if self.0.enabled.load(Ordering::Relaxed) != enabled {
            self.0.generation.fetch_add(1, Ordering::Relaxed);
            *latest = None;
            self.0.enabled.store(enabled, Ordering::Release);
        }
    }

    /// Returns the most recent complete, valid frame, if any.
    pub fn latest(&self) -> Option<RenderFrameSample> {
        *self.0.latest.lock().unwrap()
    }
}

#[derive(Resource, Default)]
pub(crate) struct RenderFrameClock {
    active: Option<Capture>,
    sequence: u64,
}

struct Capture {
    thread: ThreadId,
    generation: usize,
    boundaries: [u64; 6],
    next: usize,
    valid: bool,
}

impl Capture {
    fn new(thread: ThreadId, generation: usize, timestamp: u64) -> Self {
        let mut boundaries = [0; 6];
        boundaries[0] = timestamp;
        Self { thread, generation, boundaries, next: 1, valid: true }
    }

    fn record(&mut self, index: usize, thread: ThreadId, timestamp: u64) {
        if !self.valid || thread != self.thread || index != self.next || index >= 6
            || timestamp < self.boundaries[index.saturating_sub(1)]
        {
            self.valid = false;
            return;
        }
        self.boundaries[index] = timestamp;
        self.next += 1;
    }

    fn complete(self, sequence: u64) -> Option<RenderFrameSample> {
        (self.valid && self.next == 6).then_some(RenderFrameSample {
            sequence, boundaries_ns: self.boundaries, thread_id: self.thread,
        })
    }
}

fn timestamp() -> u64 {
    SystemExecutionTimings::timestamp(Instant::now())
}

/// Starts an envelope only when no outer envelope is active. Returns ownership of it.
pub(crate) fn begin(world: &mut World) -> bool {
    let Some(shared) = world.get_resource::<RenderFrameTimings>() else { return false };
    if !shared.0.enabled.load(Ordering::Acquire) { return false; }
    let generation = shared.0.generation.load(Ordering::Relaxed);
    let Some(mut clock) = world.get_resource_mut::<RenderFrameClock>() else { return false };
    if clock.active.is_some() { return false; }
    clock.active = Some(Capture::new(thread::current().id(), generation, timestamp()));
    true
}

/// Records one of the four renderer boundaries without touching shared state.
pub(crate) fn boundary(world: &mut World, index: usize) {
    let Some(mut clock) = world.get_resource_mut::<RenderFrameClock>() else { return };
    if let Some(capture) = &mut clock.active {
        let thread = thread::current().id();
        if thread != capture.thread {
            capture.valid = false;
        } else {
            capture.record(index, thread, timestamp());
        }
    }
}

/// Completes only the envelope owned by this caller and publishes one fixed-size copy.
pub(crate) fn end(world: &mut World, owned: bool) {
    if !owned { return; }
    let Some(mut clock) = world.get_resource_mut::<RenderFrameClock>() else { return };
    let Some(mut capture) = clock.active.take() else { return };
    let thread = thread::current().id();
    if thread != capture.thread { return; }
    capture.record(5, thread, timestamp());
    let generation = capture.generation;
    let sequence = clock.sequence.wrapping_add(1);
    let Some(sample) = capture.complete(sequence) else { return };
    clock.sequence = sequence;
    let Some(shared) = world.get_resource::<RenderFrameTimings>() else { return };
    let mut latest = shared.0.latest.lock().unwrap();
    if shared.0.enabled.load(Ordering::Acquire)
        && shared.0.generation.load(Ordering::Relaxed) == generation
    {
        *latest = Some(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_boundaries_cover_the_whole_frame() {
        let thread = thread::current().id();
        let mut capture = Capture::new(thread, 0, 10);
        for (index, time) in [12, 20, 25, 30, 40].into_iter().enumerate() {
            capture.record(index + 1, thread, time);
        }
        let sample = capture.complete(7).unwrap();
        assert_eq!(sample.sequence, 7);
        assert_eq!(sample.thread_id, thread);
        assert_eq!(sample.boundaries_ns, [10, 12, 20, 25, 30, 40]);
        assert_eq!(sample.boundaries_ns.windows(2).map(|w| w[1] - w[0]).sum::<u64>(), 30);
    }

    #[test]
    fn rejects_missing_out_of_order_and_wrong_thread() {
        let thread = thread::current().id();
        let other = std::thread::spawn(|| thread::current().id()).join().unwrap();
        let mut missing = Capture::new(thread, 0, 10);
        missing.record(1, thread, 11);
        assert!(missing.complete(1).is_none());
        let mut skipped = Capture::new(thread, 0, 10);
        skipped.record(2, thread, 11);
        assert!(skipped.complete(1).is_none());
        let mut backwards = Capture::new(thread, 0, 10);
        backwards.record(1, thread, 9);
        assert!(backwards.complete(1).is_none());
        let mut wrong = Capture::new(thread, 0, 10);
        wrong.record(1, other, 11);
        assert!(wrong.complete(1).is_none());
    }

    #[test]
    fn nested_envelope_and_disabled_publication() {
        let shared = RenderFrameTimings::default();
        let mut world = World::new();
        world.insert_resource(shared.clone());
        world.init_resource::<RenderFrameClock>();
        assert!(!begin(&mut world));
        shared.set_enabled(true);
        SystemExecutionTimings::epoch();
        assert!(begin(&mut world));
        assert!(!begin(&mut world));
        for index in 1..5 { boundary(&mut world, index); }
        shared.set_enabled(false);
        shared.set_enabled(true);
        end(&mut world, true);
        assert!(shared.latest().is_none());
        assert!(begin(&mut world));
        for index in 1..5 { boundary(&mut world, index); }
        end(&mut world, true);
        let sample = shared.latest().unwrap();
        assert_eq!(sample.thread_id, thread::current().id());
        assert!(sample.boundaries_ns.windows(2).all(|w| w[0] <= w[1]));
        shared.set_enabled(false);
        assert!(shared.latest().is_none());
    }
}
