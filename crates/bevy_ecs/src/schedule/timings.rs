mod stream;
pub(super) use stream::TimingCapture;
use stream::TimingStream;

use alloc::vec::Vec;
use bevy_platform::{sync::{Arc, OnceLock}, time::Instant};
#[cfg(test)]
use bevy_platform::{collections::HashMap, sync::Weak};
use core::{
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use crate::{resource::Resource, system::RunSystemError, world::World};

const DEFERRED_NAME: &str = "bevy_ecs::schedule::ApplyDeferred";
static NEXT_METADATA_ID: AtomicUsize = AtomicUsize::new(1);
static TIMING_EPOCH: OnceLock<Instant> = OnceLock::new();

fn allocate_timing_metadata_id() -> usize {
    NEXT_METADATA_ID.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("timing metadata identity exhausted")
}

/// Opt-in execution timing for systems run by Bevy's built-in executors.
///
/// Insert this resource to start recording. Call [`Self::snapshot_and_reset`] only
/// after the schedules being measured have completed. Each schedule invocation
/// appends to preallocated per-system timestamp arrays; drain regularly to bound
/// memory usage. Nested schedules
/// are measured independently, so an exclusive system that runs a schedule also
/// includes the nested work in its own elapsed time.
#[derive(Resource)]
pub struct SystemExecutionTimings {
    origin: Instant,
    #[cfg(test)]
    slots: Vec<Arc<TimingSlot>>,
    #[cfg(test)]
    retired: Vec<Arc<TimingSlot>>,
    #[cfg(test)]
    ready: Vec<Arc<TimingSlot>>,
    owner: usize,
    streams: Vec<Arc<TimingStream>>,
    #[cfg(test)]
    batches: Vec<Arc<TimingBatch>>,
    #[cfg(test)]
    retained_batches: Vec<Arc<TimingBatch>>,
    #[cfg(test)]
    retired_batches: Vec<Arc<TimingBatch>>,
    #[cfg(test)]
    ready_batches: HashMap<usize, Vec<Arc<TimingBatch>>>,
    allocations: usize,
    last_registered_slots: usize,
    tag_cache_misses: usize,
}

impl Default for SystemExecutionTimings {
    fn default() -> Self {
        Self {
            origin: Self::epoch(),
            #[cfg(test)]
            slots: Vec::new(),
            #[cfg(test)]
            retired: Vec::new(),
            #[cfg(test)]
            ready: Vec::new(),
            owner: allocate_timing_metadata_id(),
            streams: Vec::new(),
            #[cfg(test)]
            batches: Vec::new(),
            #[cfg(test)]
            retained_batches: Vec::new(),
            #[cfg(test)]
            retired_batches: Vec::new(),
            #[cfg(test)]
            ready_batches: HashMap::default(),
            allocations: 0,
            last_registered_slots: 0,
            tag_cache_misses: 0,
        }
    }
}

/// The accumulated execution time of one system in one schedule invocation.
#[derive(Debug, Clone)]
pub struct SystemExecutionSample {
    /// Debug representation of the schedule label.
    pub schedule: Arc<str>,
    /// Shared system name.
    pub name: Arc<str>,
    /// Instant immediately before the system execution call.
    pub start: Instant,
    /// Instant immediately after the system execution call.
    pub end: Instant,
    /// Time spent executing the system, excluding executor queue wait.
    pub elapsed: Duration,
    /// Number of executions, excluding systems skipped by conditions or validation.
    pub calls: u64,
}

impl SystemExecutionTimings {
    /// Returns the process-wide timing epoch, initializing it on first use.
    /// Initialize it before capturing any instants that will be passed to
    /// [`Self::timestamp`], preferably before starting measured tasks.
    pub fn epoch() -> Instant {
        *TIMING_EPOCH.get_or_init(Instant::now)
    }

    /// Converts an instant to nanoseconds since the shared epoch.
    ///
    /// Initialize [`Self::epoch`] before capturing `instant`. Panics if the
    /// instant precedes the epoch or its offset cannot be represented in `u64`.
    pub fn timestamp(instant: Instant) -> u64 {
        let duration = instant.checked_duration_since(Self::epoch())
            .expect("timing instant precedes the process epoch");
        u64::try_from(duration.as_nanos()).expect("timing timestamp exceeds u64 nanoseconds")
    }

    /// Allocates a process-unique timing metadata identity shared by timing producers.
    /// Panics rather than reusing an identity if the numeric space is exhausted.
    pub fn allocate_metadata_id() -> usize {
        allocate_timing_metadata_id()
    }

    /// Number of newly allocated timing slots since this collector was created.
    /// A stable value across repeated snapshots establishes pool reuse.
    pub fn slot_allocation_count(&self) -> usize { self.allocations }

    /// Published records available in the last numeric drain.
    pub fn last_registered_slot_count(&self) -> usize { self.last_registered_slots }

    /// Classification callbacks performed by the cached-tag drain since creation.
    pub fn tag_cache_miss_count(&self) -> usize { self.tag_cache_misses }

    /// Drains registered samples. Call only when measured schedules have finished.
    /// Slots for systems that did not execute are omitted.
    pub fn snapshot_and_reset(&mut self) -> Vec<SystemExecutionSample> {
        let mut samples = Vec::new();
        self.snapshot_and_reset_into(&mut samples);
        samples
    }

    /// Replaces `samples` with the current snapshot, retaining its allocation for reuse.
    /// Call only when measured schedules have finished.
    pub fn snapshot_and_reset_into(&mut self, samples: &mut Vec<SystemExecutionSample>) {
        samples.clear();
        let epoch = self.origin;
        self.drain_records::<false, true>(0, |_, _, _| 0, |_, schedule, name, start, end, elapsed, calls, _| {
            samples.push(SystemExecutionSample {
                schedule: schedule.clone(), name: name.clone(),
                start: epoch + Duration::from_nanos(start), end: epoch + Duration::from_nanos(end),
                elapsed: Duration::from_nanos(elapsed), calls,
            });
        });
    }

    /// Visits executed intervals directly, without allocating samples or cloning
    /// their names. Call only after measured schedules have completed. Borrowed
    /// metadata is valid only during the callback; retain an Arc on cache misses.
    /// The first callback argument is a process-unique metadata identity, stable
    /// across invocations and never reused after a schedule graph is rebuilt.
    /// Returns the number of executed records, including repeated invocations.
    pub fn drain_intervals(
        &mut self,
        mut visit: impl FnMut(usize, &Arc<str>, &Arc<str>, Instant, Instant),
    ) -> usize {
        let epoch = Self::epoch();
        self.drain_numeric_intervals(|id, schedule, name, start, end| {
            visit(id, schedule, name, epoch + Duration::from_nanos(start), epoch + Duration::from_nanos(end));
        })
    }

    /// Drains executed intervals as nanoseconds since [`Self::epoch`], without
    /// reconstructing instants or cloning names. Metadata is borrowed only for
    /// the callback. Call only after measured schedules have completed.
    /// Returns the number of executed records, including repeated invocations.
    #[inline]
    pub fn drain_numeric_intervals(
        &mut self,
        mut visit: impl FnMut(usize, &Arc<str>, &Arc<str>, u64, u64),
    ) -> usize {
        self.drain_records::<false, false>(0, |_, _, _| 0,
            |id, schedule, name, start, end, _, _, _| visit(id, schedule, name, start, end))
    }

    /// Classifies metadata once per reusable batch and cache key. The steady-state
    /// callback receives only a cached opaque tag and two numeric timestamps.
    /// Change the nonzero cache key whenever the meaning of classification changes.
    #[inline(always)]
    pub fn drain_tagged_intervals(
        &mut self, cache_key: usize,
        classify: impl FnMut(usize, &Arc<str>, &Arc<str>) -> u64,
        mut visit: impl FnMut(u64, u64, u64),
    ) -> usize {
        assert_ne!(cache_key, 0, "timing classification cache keys must be nonzero");
        self.drain_records::<true, false>(cache_key, classify,
            |_, _, _, start, end, _, _, tag| visit(tag, start, end))
    }

    #[inline(always)]
    fn drain_records<const TAGGED: bool, const FULL: bool>(
        &mut self, cache_key: usize,
        mut classify: impl FnMut(usize, &Arc<str>, &Arc<str>) -> u64,
        mut visit: impl FnMut(usize, &Arc<str>, &Arc<str>, u64, u64, u64, u64, u64),
    ) -> usize {
        let mut records = 0;
        self.last_registered_slots = 0;
        for stream in &self.streams {
            records += stream.drain::<TAGGED, FULL>(cache_key, &mut classify, &mut visit,
                &mut self.tag_cache_misses, &mut self.last_registered_slots);
        }
        self.streams.retain(|stream| Arc::strong_count(stream) != 1 || !stream.is_empty());
        #[cfg(test)]
        {
        let mut retained = core::mem::take(&mut self.retained_batches);
        retained.clear();
        self.last_registered_slots += self.slots.len();
        for mut batch in self.batches.drain(..) {
            self.last_registered_slots += batch.deferred_next.load(Ordering::Relaxed);
            if let Some(data) = Arc::get_mut(&mut batch) {
                if TAGGED && data.tag_cache_key != cache_key {
                    data.tags.clear();
                    for (&id, name) in data.ids.iter().zip(&data.names) {
                        data.tags.push(classify(id, &data.schedule, name));
                        self.tag_cache_misses += 1;
                    }
                    data.tag_cache_key = cache_key;
                }
                // Completed executors release the batch handle. Unique ownership
                // permits ordinary reads; retained/in-flight batches use atomics.
                let words = data.deferred_next.get_mut().div_ceil(64);
                for (word_index, word) in data.active.iter_mut().take(words).enumerate() {
                    let mut bits = *word.get_mut() & !*data.emitted[word_index].get_mut();
                    *data.emitted[word_index].get_mut() |= bits;
                    while bits != 0 {
                        let index = word_index * 64 + bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let slot = &mut data.slots[index];
                        visit(data.ids[index], &data.schedule, &data.names[index],
                            *slot.start.get_mut(), *slot.end.get_mut(), *slot.nanos.get_mut(), 1,
                            if TAGGED { data.tags[index] } else { 0 });
                        records += 1;
                    }
                }
                self.retired_batches.push(batch);
            } else {
                for index in batch.active_indices() {
                    let slot = &batch.slots[index];
                    let tag = if !TAGGED { 0 } else if batch.tag_cache_key == cache_key {
                        batch.tags[index]
                    } else {
                        self.tag_cache_misses += 1;
                        classify(batch.ids[index], &batch.schedule, &batch.names[index])
                    };
                    visit(batch.ids[index], &batch.schedule, &batch.names[index],
                        slot.start.load(Ordering::Relaxed), slot.end.load(Ordering::Relaxed),
                        slot.nanos.load(Ordering::Relaxed), 1, tag);
                    records += 1;
                }
                retained.push(batch);
            }
        }
        core::mem::swap(&mut self.batches, &mut retained);
        self.retained_batches = retained;
        #[cfg(test)]
        for slot in self.slots.drain(..) {
            if slot.calls.load(Ordering::Relaxed) != 0 {
                visit(
                    slot.metadata_id,
                    &slot.schedule,
                    &slot.name,
                    slot.start.load(Ordering::Relaxed),
                    slot.end.load(Ordering::Relaxed),
                    slot.nanos.load(Ordering::Relaxed), slot.calls.load(Ordering::Relaxed),
                    if TAGGED { classify(slot.metadata_id, &slot.schedule, &slot.name) } else { 0 },
                );
                records += 1;
            }
            self.retired.push(slot);
        }
        self.recycle_slots();
        }
        records
    }

    pub(super) fn register_capture(&mut self, metadata: &mut TimingMetadata) {
        if let Some(stream) = &metadata.stream
            && stream.owner == self.owner
            && stream.has_capacity() { return; }
        let capacity = metadata.stream.as_ref().filter(|stream| stream.owner == self.owner)
            .map_or(16, |stream| stream.capacity().checked_mul(2).expect("timing ring capacity overflow"));
        let stream = Arc::new(TimingStream::new(self.owner, self.origin, metadata, capacity));
        self.allocations += stream.slot_capacity();
        self.streams.push(stream.clone());
        metadata.stream = Some(stream);
    }

    #[cfg(test)]
    fn recycle_slots(&mut self) {
        for index in (0..self.retired_batches.len()).rev() {
            if Arc::strong_count(&self.retired_batches[index]) == 1 {
                let batch = self.retired_batches.swap_remove(index);
                if batch.metadata_lifetime.strong_count() != 0 {
                    self.ready_batches.entry(batch.key).or_default().push(batch);
                }
            }
        }
        #[cfg(test)]
        for index in (0..self.retired.len()).rev() {
            if Arc::strong_count(&self.retired[index]) == 1 {
                self.ready.push(self.retired.swap_remove(index));
            }
        }
    }

    #[cfg(test)]
    fn register_batch(&mut self, metadata: &TimingMetadata) -> Arc<TimingBatch> {
        if !self.ready_batches.contains_key(&metadata.deferred_id) {
            self.ready_batches.retain(|_, batches| batches.first()
                .is_some_and(|batch| batch.metadata_lifetime.strong_count() != 0));
        }
        let mut batch = self.ready_batches.get_mut(&metadata.deferred_id).and_then(Vec::pop)
            .unwrap_or_else(|| {
                let count = metadata.names.len() * 2 + 1;
                self.allocations += count;
                let slots = (0..count).map(|_| TimingRecord {
                    start: AtomicU64::new(0), end: AtomicU64::new(0),
                    nanos: AtomicU64::new(0),
                }).collect();
                let active = (0..count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
                let emitted = (0..count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
                let mut names = metadata.names.clone();
                names.resize(count, metadata.deferred_name.clone());
                let mut ids = metadata.ids.clone();
                ids.resize(count, metadata.deferred_id);
                Arc::new(TimingBatch {
                    key: metadata.deferred_id, metadata_lifetime: Arc::downgrade(&metadata.lifetime),
                    origin: self.origin, schedule: metadata.schedule.clone(),
                    names, ids, slots, active, emitted,
                    normal_count: metadata.names.len(), deferred_next: AtomicUsize::new(metadata.names.len()),
                    tags: Vec::new(), tag_cache_key: 0,
                })
            });
        let data = Arc::get_mut(&mut batch).expect("ready timing batches must be uniquely owned");
        for word in &mut data.active { *word.get_mut() = 0; }
        for word in &mut data.emitted { *word.get_mut() = 0; }
        *data.deferred_next.get_mut() = data.normal_count;
        self.batches.push(batch.clone());
        batch
    }

    #[cfg(test)]
    fn register(&mut self, metadata: &TimingMetadata) -> Vec<Arc<TimingSlot>> {
        let mut slots = Vec::new();
        self.register_into(metadata, &mut slots);
        slots
    }

    #[cfg(test)]
    fn register_into(&mut self, metadata: &TimingMetadata, slots: &mut Vec<Arc<TimingSlot>>) {
        slots.clear();

        slots.reserve(metadata.names.len());
        for (name, id) in metadata.names.iter().zip(&metadata.ids) {
            slots.push(self.register_one(*id, &metadata.schedule, name));
        }
    }

    #[cfg(test)]
    fn register_one(&mut self, metadata_id: usize, schedule: &Arc<str>, name: &Arc<str>) -> Arc<TimingSlot> {
            let mut slot = self.ready.pop().unwrap_or_else(|| {
                self.allocations += 1;
                Arc::new(TimingSlot {
                    metadata_id,
                    schedule: schedule.clone(),
                    name: name.clone(),
                    origin: self.origin,
                    start: AtomicU64::new(0),
                    end: AtomicU64::new(0),
                    nanos: AtomicU64::new(0),
                    calls: AtomicU64::new(0),
                })
            });
            let data = Arc::get_mut(&mut slot).expect("ready timing slots must be uniquely owned");
            if !Arc::ptr_eq(&data.schedule, schedule) {
                data.schedule = schedule.clone();
            }
            if !Arc::ptr_eq(&data.name, name) {
                data.name = name.clone();
            }
            data.metadata_id = metadata_id;
            data.origin = self.origin;
            *data.start.get_mut() = 0;
            *data.end.get_mut() = 0;
            *data.nanos.get_mut() = 0;
            *data.calls.get_mut() = 0;
            self.slots.push(slot.clone());
            slot
    }
}

pub(super) fn measure_deferred<R>(
    world: &mut World,
    batch: Option<TimingCapture<'_>>,
    run: impl FnOnce(&mut World) -> R,
) -> R {
    if let Some(batch) = batch { batch.measure_deferred(|| run(world)) }
    else { run(world) }
}

pub(super) struct TimingMetadata {
    pub(super) schedule: Arc<str>,
    pub(super) names: Vec<Arc<str>>,
    pub(super) deferred_name: Arc<str>,
    ids: Vec<usize>,
    deferred_id: usize,
    stream: Option<Arc<TimingStream>>,
    #[cfg(test)]
    lifetime: Arc<()>,
}

impl TimingMetadata {
    pub(super) fn capture(&self) -> TimingCapture<'_> {
        self.stream.as_ref().expect("timing capture has an observer stream").capture()
    }

    pub(super) fn clear_stream(&mut self) { self.stream = None; }

    pub(super) fn new(schedule: Arc<str>, names: Vec<Arc<str>>) -> Self {
        let next_id = allocate_timing_metadata_id;
        let ids = names.iter().map(|_| next_id()).collect();
        Self { schedule, names, deferred_name: DEFERRED_NAME.into(), ids, deferred_id: next_id(),
                    stream: None, #[cfg(test)] lifetime: Arc::new(()) }
    }
}

#[cfg(test)]
struct TimingBatch {
    key: usize,
    metadata_lifetime: Weak<()>,
    origin: Instant,
    schedule: Arc<str>,
    names: Vec<Arc<str>>,
    ids: Vec<usize>,
    slots: Vec<TimingRecord>,
    active: Vec<AtomicU64>,
    emitted: Vec<AtomicU64>,
    normal_count: usize,
    deferred_next: AtomicUsize,
    tags: Vec<u64>,
    tag_cache_key: usize,
}

// Cold names and clock metadata stay out of the sequential numeric read stream.
pub(super) struct TimingRecord {
    start: AtomicU64,
    end: AtomicU64,
    nanos: AtomicU64,
}

const _: () = assert!(core::mem::size_of::<TimingRecord>() == 24);

#[cfg(test)]
impl TimingBatch {
    fn active_indices(&self) -> impl Iterator<Item = usize> + '_ {
        let words = self.deferred_next.load(Ordering::Relaxed).div_ceil(64);
        self.active.iter().take(words).enumerate().flat_map(|(word_index, word)| {
            let active = word.load(Ordering::Acquire);
            let mut bits = active & !self.emitted[word_index].fetch_or(active, Ordering::Relaxed);
            core::iter::from_fn(move || {
                if bits == 0 { return None; }
                let index = word_index * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(index)
            })
        })
    }

    pub(super) fn measure<T>(&self, index: usize, run: impl FnOnce() -> Result<T, RunSystemError>) -> Result<T, RunSystemError> {
        let start = Instant::now();
        let result = run();
        let end = Instant::now();
        if !matches!(result, Err(RunSystemError::Skipped(_))) { self.record(index, start, end); }
        result
    }

    fn measure_deferred<R>(&self, run: impl FnOnce() -> R) -> R {
        let index = self.deferred_next.fetch_add(1, Ordering::Relaxed);
        assert!(index < self.slots.len(), "deferred flushes exceed the invocation's system-count bound");
        let start = Instant::now();
        let result = run();
        self.record(index, start, Instant::now());
        result
    }

    fn record(&self, index: usize, start: Instant, end: Instant) {
        let slot = &self.slots[index];
        let offset = |instant: Instant| instant.duration_since(self.origin).as_nanos().min(u64::MAX as u128) as u64;
        slot.start.store(offset(start), Ordering::Relaxed);
        slot.end.store(offset(end), Ordering::Relaxed);
        slot.nanos.store(end.duration_since(start).as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
        self.active[index / 64].fetch_or(1 << (index % 64), Ordering::Release);
    }
}

#[cfg(test)]
impl core::ops::Deref for TimingBatch {
    type Target = [TimingRecord];
    fn deref(&self) -> &Self::Target { &self.slots }
}

#[cfg(test)]
struct TimingSlot {
    metadata_id: usize,
    schedule: Arc<str>,
    name: Arc<str>,
    origin: Instant,
    start: AtomicU64,
    end: AtomicU64,
    nanos: AtomicU64,
    calls: AtomicU64,
}

#[cfg(test)]
impl TimingSlot {
    fn measure_infallible<T>(&self, run: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = run();
        let end = Instant::now();
        self.record(start, end);
        result
    }

    fn record(&self, start: Instant, end: Instant) {
        let offset = |instant: Instant| instant.duration_since(self.origin).as_nanos().min(u64::MAX as u128) as u64;
        self.start.store(offset(start), Ordering::Relaxed);
        self.end.store(offset(end), Ordering::Relaxed);
        self.nanos.fetch_add(end.duration_since(start).as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn measure<T>(&self, run: impl FnOnce() -> Result<T, RunSystemError>) -> Result<T, RunSystemError> {
        let start = Instant::now();
        let result = run();
        let end = Instant::now();
        if !matches!(result, Err(RunSystemError::Skipped(_))) {
            self.record(start, end);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        prelude::{ApplyDeferred, Commands, IntoScheduleConfigs, ResMut, Resource, Schedule, World},
        schedule::SingleThreadedExecutor,
    };


    #[derive(Resource, Default)]
    struct Count(u32);

    fn counted(mut count: ResMut<Count>) { count.0 += 1; }
    fn exclusive(world: &mut World) { world.resource_mut::<Count>().0 += 1; }
    fn skipped(mut count: ResMut<Count>) { count.0 += 100; }

    fn check(mut schedule: Schedule) {
        let mut world = World::new();
        world.init_resource::<Count>();
        schedule.add_systems((counted, exclusive, skipped.run_if(|| false)));
        schedule.run(&mut world);
        assert_eq!(world.resource::<Count>().0, 2);
        world.init_resource::<SystemExecutionTimings>();
        schedule.run(&mut world);
        let samples = world.resource_mut::<SystemExecutionTimings>().snapshot_and_reset();
        assert_eq!(world.resource::<Count>().0, 4);
        assert_eq!(samples.len(), 2);
        for sample in &samples {
            assert!(sample.start <= sample.end);
            assert_eq!(sample.end.duration_since(sample.start), sample.elapsed);
        }
        assert!(samples.iter().any(|sample| sample.name.contains("counted") && sample.calls == 1));
        assert!(samples.iter().any(|sample| sample.name.contains("exclusive") && sample.calls == 1));
        assert!(world.resource_mut::<SystemExecutionTimings>().snapshot_and_reset().is_empty());
        world.remove_resource::<SystemExecutionTimings>();
        schedule.run(&mut world);
        assert_eq!(world.resource::<Count>().0, 6);
    }

    #[test]
    fn single_threaded_execution() {
        let mut schedule = Schedule::default();
        schedule.set_executor(SingleThreadedExecutor::new());
        check(schedule);
    }

    #[cfg(feature = "std")]
    #[test]
    fn multi_threaded_execution() {
        let mut schedule = Schedule::default();
        schedule.set_executor(crate::schedule::MultiThreadedExecutor::new());
        check(schedule);
    }

    fn first_commands(mut commands: Commands) { commands.insert_resource(Count(11)); }
    fn second_commands(mut commands: Commands) { commands.insert_resource(Count(22)); }

    fn check_deferred(mut schedule: Schedule) {
        let mut world = World::new();
        schedule.add_systems((first_commands, ApplyDeferred, second_commands).chain());
        schedule.run(&mut world);
        assert_eq!(world.resource::<Count>().0, 22);
        world.init_resource::<SystemExecutionTimings>();
        schedule.run(&mut world);
        assert_eq!(world.resource::<Count>().0, 22);
        let samples = world.resource_mut::<SystemExecutionTimings>().snapshot_and_reset();
        let flushes: Vec<_> = samples.iter().filter(|sample| &*sample.name == DEFERRED_NAME).collect();
        assert_eq!(flushes.len(), 2);
        for flush in &flushes {
            assert_eq!(flush.calls, 1);
            assert!(flush.start <= flush.end);
            assert_eq!(flush.end.duration_since(flush.start), flush.elapsed);
            assert!(samples.iter().any(|sample| sample.name.contains("first_commands") && sample.schedule == flush.schedule));
        }
        assert!(flushes[0].end <= flushes[1].start);
    }

    #[test]
    fn deferred_flushes_single_threaded() {
        let mut schedule = Schedule::default();
        schedule.set_executor(SingleThreadedExecutor::new());
        check_deferred(schedule);
    }

    #[cfg(feature = "std")]
    #[test]
    fn deferred_flushes_multi_threaded() {
        let mut schedule = Schedule::default();
        schedule.set_executor(crate::schedule::MultiThreadedExecutor::new());
        check_deferred(schedule);
    }

    #[test]
    fn slots_are_reused_only_after_executable_releases_them() {
        let mut timings = SystemExecutionTimings::default();
        let metadata = TimingMetadata::new("first".into(), alloc::vec!["system".into()]);
        let held = timings.register(&metadata);
        assert_eq!(timings.allocations, 1);
        timings.snapshot_and_reset();
        assert!(timings.ready.is_empty());
        let second = timings.register(&metadata);
        assert_eq!(timings.allocations, 2);
        assert!(!Arc::ptr_eq(&held[0], &second[0]));
        drop(held);
        drop(second);
        timings.snapshot_and_reset();
        assert_eq!(timings.ready.len(), 2);
        let changed = TimingMetadata::new("second".into(), alloc::vec!["other".into()]);
        let reused = timings.register(&changed);
        assert_eq!(timings.allocations, 2);
        assert_eq!(&*reused[0].schedule, "second");
        assert_eq!(&*reused[0].name, "other");
        assert_eq!(reused[0].calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn separate_schedule_invocations_preserve_intervals() {
        let mut world = World::new();
        world.init_resource::<Count>();
        world.init_resource::<SystemExecutionTimings>();
        let mut schedule = Schedule::default();
        schedule.set_executor(SingleThreadedExecutor::new());
        schedule.add_systems(counted);
        schedule.run(&mut world);
        schedule.run(&mut world);
        let samples = world.resource_mut::<SystemExecutionTimings>().snapshot_and_reset();
        assert_eq!(samples.len(), 2);
        assert!(samples[0].end <= samples[1].start);
        assert!(samples.iter().all(|sample| sample.calls == 1));
        assert_eq!(world.resource::<SystemExecutionTimings>().allocations, 2);
        schedule.run(&mut world);
        assert_eq!(world.resource::<SystemExecutionTimings>().allocations, 2);
    }

    #[test]
    fn metadata_cache_tracks_graph_rebuild_and_resource_lifetime() {
        let mut world = World::new();
        world.init_resource::<Count>();
        let mut schedule = Schedule::default();
        schedule.set_executor(SingleThreadedExecutor::new());
        schedule.add_systems(counted);
        schedule.run(&mut world);
        assert!(schedule.executable().timing_metadata.is_none());
        world.init_resource::<SystemExecutionTimings>();
        schedule.run(&mut world);
        let original = schedule.executable().timing_metadata.as_ref().unwrap().names[0].clone();
        schedule.run(&mut world);
        assert!(Arc::ptr_eq(&original, &schedule.executable().timing_metadata.as_ref().unwrap().names[0]));
        world.remove_resource::<SystemExecutionTimings>();
        schedule.add_systems(exclusive);
        schedule.run(&mut world);
        assert!(schedule.executable().timing_metadata.is_none());
        world.init_resource::<SystemExecutionTimings>();
        schedule.run(&mut world);
        let samples = world.resource_mut::<SystemExecutionTimings>().snapshot_and_reset();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().any(|sample| sample.name.contains("counted")));
        assert!(samples.iter().any(|sample| sample.name.contains("exclusive")));
    }

    #[test]
    fn contiguous_batches_preserve_held_invocations_and_reuse_storage() {
        let mut timings = SystemExecutionTimings::default();
        let metadata = TimingMetadata::new("schedule".into(), alloc::vec!["a".into(), "b".into()]);
        let first = timings.register_batch(&metadata);
        assert_eq!(first.slots.as_ptr().wrapping_add(1), &first.slots[1] as *const TimingRecord);
        first[0].start.store(10, Ordering::Relaxed);
        first[0].end.store(20, Ordering::Relaxed);
        first.active[0].fetch_or(1, Ordering::Release);
        let second = timings.register_batch(&metadata);
        assert!(!Arc::ptr_eq(&first, &second));
        second[0].start.store(30, Ordering::Relaxed);
        second[0].end.store(40, Ordering::Relaxed);
        second.active[0].fetch_or(1, Ordering::Release);
        let mut intervals = Vec::new();
        timings.drain_numeric_intervals(|id, _, _, start, end| intervals.push((id, start, end)));
        assert_eq!(intervals, alloc::vec![(metadata.ids[0], 10, 20), (metadata.ids[0], 30, 40)]);
        assert!(timings.ready_batches.is_empty());
        drop(first);
        drop(second);
        timings.drain_numeric_intervals(|_, _, _, _, _| panic!("already consumed"));
        let allocations = timings.slot_allocation_count();
        let reused = timings.register_batch(&metadata);
        assert_eq!(timings.slot_allocation_count(), allocations);
        assert!(reused.active.iter().all(|word| word.load(Ordering::Relaxed) == 0));
        reused[1].start.store(50, Ordering::Relaxed);
        reused[1].end.store(60, Ordering::Relaxed);
        reused.active[0].fetch_or(2, Ordering::Release);
        drop(reused);
        let mut unique = Vec::new();
        timings.drain_numeric_intervals(|id, _, _, start, end| unique.push((id, start, end)));
        assert_eq!(unique, alloc::vec![(metadata.ids[1], 50, 60)]);
    }

    #[test]
    fn executed_bitmap_skips_inactive_records_across_word_boundaries() {
        let mut timings = SystemExecutionTimings::default();
        let names = (0..130).map(|index| alloc::format!("system_{index}").into()).collect();
        let metadata = TimingMetadata::new("schedule".into(), names);
        let batch = timings.register_batch(&metadata);
        let selected = [0usize, 63, 64, 129];
        for &index in &selected {
            batch.slots[index].start.store(index as u64, Ordering::Relaxed);
            batch.slots[index].end.store(index as u64 + 1, Ordering::Relaxed);
            batch.active[index / 64].fetch_or(1 << (index % 64), Ordering::Release);
        }
        drop(batch);
        let mut intervals = Vec::new();
        timings.drain_numeric_intervals(|id, _, _, start, end| intervals.push((id, start, end)));
        assert_eq!(timings.last_registered_slot_count(), 130);
        assert_eq!(intervals, selected.map(|index| (metadata.ids[index], index as u64, index as u64 + 1)));
        let allocations = timings.slot_allocation_count();
        let batch = timings.register_batch(&metadata);
        assert_eq!(timings.slot_allocation_count(), allocations);
        assert!(batch.active.iter().all(|word| word.load(Ordering::Relaxed) == 0));
    }

    #[test]
    fn late_deferred_records_survive_partial_drains_without_repeating_systems() {
        let mut timings = SystemExecutionTimings::default();
        let metadata = TimingMetadata::new("schedule".into(), alloc::vec!["system".into()]);
        let batch = timings.register_batch(&metadata);
        batch.slots[0].start.store(0, Ordering::Relaxed);
        batch.slots[0].end.store(1, Ordering::Relaxed);
        batch.active[0].fetch_or(1, Ordering::Release);
        let mut ids = Vec::new();
        timings.drain_numeric_intervals(|id, _, _, _, _| ids.push(id));
        assert_eq!(ids, alloc::vec![metadata.ids[0]]);
        batch.measure_deferred(|| {});
        ids.clear();
        timings.drain_numeric_intervals(|id, _, _, start, end| {
            assert!(end >= start);
            ids.push(id);
        });
        assert_eq!(ids, alloc::vec![metadata.deferred_id]);
        drop(batch);
        assert_eq!(timings.drain_numeric_intervals(|_, _, _, _, _| panic!("duplicate interval")), 0);
        assert_eq!(timings.retained_batches.len(), 0);
        assert_eq!(timings.batches.len(), 0);
        assert!(!timings.ready_batches.is_empty());
    }

    #[test]
    fn tagged_drain_reuses_classification_and_invalidates_changed_keys() {
        let mut timings = SystemExecutionTimings::default();
        let metadata = TimingMetadata::new("schedule".into(), alloc::vec!["system".into()]);
        let mut classification_calls = 0;
        for (key, tag) in [(1, 11), (1, 11), (2, 22)] {
            let batch = timings.register_batch(&metadata);
            batch.slots[0].start.store(10, Ordering::Relaxed);
            batch.slots[0].end.store(20, Ordering::Relaxed);
            batch.active[0].fetch_or(1, Ordering::Release);
            drop(batch);
            let before = classification_calls;
            let mut records = Vec::new();
            timings.drain_tagged_intervals(key,
                |_, _, _| { classification_calls += 1; tag },
                |tag, start, end| records.push((tag, start, end)));
            assert_eq!(records, alloc::vec![(tag, 10, 20)]);
            if key == 1 && before != 0 { assert_eq!(classification_calls, before); }
            else { assert!(classification_calls > before); }
        }
    }

    #[test]
    fn registration_reuses_vector_without_overwriting_undrained_intervals() {
        let mut timings = SystemExecutionTimings::default();
        let metadata = TimingMetadata::new("schedule".into(), alloc::vec!["system".into()]);
        let mut slots = Vec::with_capacity(8);
        let allocation = slots.as_ptr();
        for (start, end) in [(10, 20), (30, 40)] {
            timings.register_into(&metadata, &mut slots);
            assert_eq!(slots.as_ptr(), allocation);
            assert_eq!(slots.capacity(), 8);
            slots[0].start.store(start, Ordering::Relaxed);
            slots[0].end.store(end, Ordering::Relaxed);
            slots[0].calls.store(1, Ordering::Relaxed);
        }
        let mut intervals = Vec::new();
        timings.drain_intervals(|id, _, _, start, end| intervals.push((id, start, end)));
        assert_eq!(intervals, alloc::vec![
            (metadata.ids[0], timings.origin + Duration::from_nanos(10), timings.origin + Duration::from_nanos(20)),
            (metadata.ids[0], timings.origin + Duration::from_nanos(30), timings.origin + Duration::from_nanos(40)),
        ]);
    }

    #[test]
    fn numeric_and_legacy_drains_share_epoch_and_intervals() {
        let epoch = SystemExecutionTimings::epoch();
        assert_eq!(SystemExecutionTimings::timestamp(epoch), 0);
        let metadata = TimingMetadata::new("schedule".into(), alloc::vec!["system".into(), "skipped".into()]);
        let mut numeric = SystemExecutionTimings::default();
        let mut legacy = SystemExecutionTimings::default();
        assert_eq!(numeric.origin, epoch);
        assert_eq!(legacy.origin, epoch);
        for timings in [&mut numeric, &mut legacy] {
            for (start, end) in [(10, 20), (30, 40)] {
                let slots = timings.register(&metadata);
                slots[0].start.store(start, Ordering::Relaxed);
                slots[0].end.store(end, Ordering::Relaxed);
                slots[0].calls.store(1, Ordering::Relaxed);
            }
        }
        let mut raw = Vec::new();
        assert_eq!(numeric.drain_numeric_intervals(|id, schedule, name, start, end| {
            raw.push((id, schedule.clone(), name.clone(), start, end));
        }), 2);
        let mut instants = Vec::new();
        assert_eq!(legacy.drain_intervals(|id, schedule, name, start, end| {
            instants.push((id, schedule.clone(), name.clone(), start, end));
        }), 2);
        assert_eq!(raw.len(), instants.len());
        for (raw, legacy) in raw.iter().zip(&instants) {
            assert_eq!((raw.0, &raw.1, &raw.2), (legacy.0, &legacy.1, &legacy.2));
            assert_eq!((raw.3, raw.4), (SystemExecutionTimings::timestamp(legacy.3), SystemExecutionTimings::timestamp(legacy.4)));
        }
        assert_eq!((raw[0].3, raw[0].4, raw[1].3, raw[1].4), (10, 20, 30, 40));
        assert_eq!(numeric.drain_numeric_intervals(|_, _, _, _, _| panic!("already drained")), 0);
    }

    #[test]
    fn atomic_accumulation_and_reset() {
        let mut timings = SystemExecutionTimings::default();
        let metadata = TimingMetadata::new("schedule".into(), alloc::vec!["system".into()]);
        let slots = timings.register(&metadata);
        slots[0].start.store(10, Ordering::Relaxed);
        slots[0].end.store(52, Ordering::Relaxed);
        slots[0].nanos.fetch_add(12, Ordering::Relaxed);
        slots[0].nanos.fetch_add(30, Ordering::Relaxed);
        slots[0].calls.fetch_add(2, Ordering::Relaxed);
        let samples = timings.snapshot_and_reset();
        assert_eq!(samples[0].start, timings.origin + Duration::from_nanos(10));
        assert_eq!(samples[0].end, timings.origin + Duration::from_nanos(52));
        assert_eq!(samples[0].elapsed, Duration::from_nanos(42));
        assert_eq!(samples[0].calls, 2);
        assert!(timings.snapshot_and_reset().is_empty());
    }
}
