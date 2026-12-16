use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use bevy_platform::{sync::Arc, time::Instant};

use crate::system::RunSystemError;
use super::TimingMetadata;

/// Persistent numeric arrays, one independently written lane per system.
/// Built-in executors never run a system concurrently with itself; deferred
/// flushes are serialized by exclusive world access and use the final lane.
/// Readers may run inside the measured schedule, so cursor publication and
/// endpoint storage remain atomic. No invocation objects or ready bitmaps exist.
pub(crate) struct TimingStream {
    pub(super) owner: usize,
    origin: Instant,
    schedule: Arc<str>,
    names: Vec<Arc<str>>,
    ids: Vec<usize>,
    lanes: Vec<TimingLane>,
    capacity: usize,
    tags: Vec<AtomicU64>,
    tag_key: AtomicUsize,
}

struct TimingLane {
    records: Vec<NumericRecord>,
    write: AtomicUsize,
    read: AtomicUsize,
}

struct NumericRecord {
    start: AtomicU64,
    end: AtomicU64,
}

#[derive(Clone, Copy)]
pub(crate) struct TimingCapture<'a> {
    stream: &'a TimingStream,
}

impl TimingStream {
    pub(super) fn new(owner: usize, origin: Instant, metadata: &TimingMetadata, capacity: usize) -> Self {
        assert!(capacity.is_power_of_two());
        let mut names = metadata.names.clone();
        names.push(metadata.deferred_name.clone());
        let mut ids = metadata.ids.clone();
        ids.push(metadata.deferred_id);
        let deferred_capacity = metadata.names.len().checked_add(1)
            .and_then(|count| count.checked_next_power_of_two())
            .and_then(|count| count.checked_mul(capacity))
            .expect("timing array capacity overflow");
        let lanes = (0..ids.len()).map(|index| {
            let count = if index == metadata.names.len() { deferred_capacity } else { capacity };
            TimingLane {
                records: (0..count).map(|_| NumericRecord {
                    start: AtomicU64::new(0), end: AtomicU64::new(0),
                }).collect(),
                write: AtomicUsize::new(0), read: AtomicUsize::new(0),
            }
        }).collect();
        Self {
            owner, origin, schedule: metadata.schedule.clone(), names, ids,
            lanes, capacity,
            tags: (0..metadata.names.len() + 1).map(|_| AtomicU64::new(0)).collect(),
            tag_key: AtomicUsize::new(0),
        }
    }

    pub(super) fn capacity(&self) -> usize { self.capacity }
    pub(super) fn slot_capacity(&self) -> usize {
        self.lanes.iter().map(|lane| lane.records.len()).sum()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.lanes.iter().all(|lane| lane.read.load(Ordering::Relaxed) == lane.write.load(Ordering::Acquire))
    }

    /// Cold-path growth is decided before execution, never while recording.
    /// Normal systems append at most once; deferred flushes at most N + 1 times.
    pub(super) fn has_capacity(&self) -> bool {
        self.lanes.iter().enumerate().all(|(index, lane)| {
            let needed = if index + 1 == self.lanes.len() { self.lanes.len() } else { 1 };
            lane.write.load(Ordering::Relaxed).wrapping_sub(lane.read.load(Ordering::Acquire))
                <= lane.records.len() - needed
        })
    }

    pub(super) fn capture(&self) -> TimingCapture<'_> { TimingCapture { stream: self } }

    #[inline(always)]
    pub(super) fn drain<const TAGGED: bool, const FULL: bool>(
        &self, key: usize,
        classify: &mut impl FnMut(usize, &Arc<str>, &Arc<str>) -> u64,
        visit: &mut impl FnMut(usize, &Arc<str>, &Arc<str>, u64, u64, u64, u64, u64),
        cache_misses: &mut usize, registered: &mut usize,
    ) -> usize {
        if TAGGED && self.tag_key.load(Ordering::Relaxed) != key {
            for (index, (&id, name)) in self.ids.iter().zip(&self.names).enumerate() {
                self.tags[index].store(classify(id, &self.schedule, name), Ordering::Relaxed);
                *cache_misses += 1;
            }
            self.tag_key.store(key, Ordering::Release);
        }
        let mut count = 0;
        for (index, lane) in self.lanes.iter().enumerate() {
            let mut read = lane.read.load(Ordering::Relaxed);
            let write = lane.write.load(Ordering::Acquire);
            *registered += write.wrapping_sub(read);
            let tag = if TAGGED { self.tags[index].load(Ordering::Relaxed) } else { 0 };
            while read != write {
                let record = &lane.records[read & (lane.records.len() - 1)];
                let start = record.start.load(Ordering::Relaxed);
                let end = record.end.load(Ordering::Relaxed);
                visit(self.ids[index], &self.schedule, &self.names[index], start, end,
                    if FULL { end - start } else { 0 }, 1, tag);
                read = read.wrapping_add(1);
                count += 1;
            }
            lane.read.store(read, Ordering::Release);
        }
        count
    }
}

impl TimingCapture<'_> {
    pub(crate) fn measure<T>(&self, index: usize, run: impl FnOnce() -> Result<T, RunSystemError>) -> Result<T, RunSystemError> {
        let start = Instant::now();
        let result = run();
        let end = Instant::now();
        if !matches!(result, Err(RunSystemError::Skipped(_))) { self.record(index, start, end); }
        result
    }

    pub(super) fn measure_deferred<R>(&self, run: impl FnOnce() -> R) -> R {
        let start = Instant::now();
        let result = run();
        self.record(self.stream.lanes.len() - 1, start, Instant::now());
        result
    }

    #[inline]
    fn record(&self, index: usize, start: Instant, end: Instant) {
        let lane = &self.stream.lanes[index];
        let write = lane.write.load(Ordering::Relaxed);
        let record = &lane.records[write & (lane.records.len() - 1)];
        let offset = |instant: Instant| instant.duration_since(self.stream.origin).as_nanos()
            .min(u64::MAX as u128) as u64;
        record.start.store(offset(start), Ordering::Relaxed);
        record.end.store(offset(end), Ordering::Relaxed);
        lane.write.store(write.wrapping_add(1), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::SystemExecutionTimings;

    fn metadata() -> TimingMetadata {
        TimingMetadata::new("schedule".into(), alloc::vec!["a".into(), "b".into()])
    }

    fn drain(stream: &TimingStream) -> Vec<usize> {
        let mut ids = Vec::new();
        stream.drain::<false, true>(0, &mut |_, _, _| 0,
            &mut |id, _, _, start, end, elapsed, calls, _| {
                assert!(end >= start);
                assert_eq!(elapsed, end - start);
                assert_eq!(calls, 1);
                ids.push(id);
            }, &mut 0, &mut 0);
        ids
    }

    #[test]
    fn preserves_unread_records_and_reuses_consumed_storage() {
        let metadata = metadata();
        let stream = TimingStream::new(1, SystemExecutionTimings::epoch(), &metadata, 2);
        let capture = stream.capture();
        for _ in 0..2 { capture.measure(0, || Ok(())).unwrap(); }
        assert!(!stream.has_capacity());
        assert_eq!(drain(&stream), alloc::vec![metadata.ids[0], metadata.ids[0]]);
        assert!(stream.has_capacity());
        capture.measure(1, || Ok(())).unwrap();
        assert_eq!(drain(&stream), alloc::vec![metadata.ids[1]]);
        assert!(stream.is_empty());
    }

    #[test]
    fn collection_inside_a_system_preserves_its_later_record() {
        let metadata = metadata();
        let stream = TimingStream::new(1, SystemExecutionTimings::epoch(), &metadata, 2);
        let capture = stream.capture();
        capture.measure(0, || {
            assert!(drain(&stream).is_empty());
            Ok(())
        }).unwrap();
        assert_eq!(drain(&stream), alloc::vec![metadata.ids[0]]);
        capture.measure_deferred(|| {});
        assert_eq!(drain(&stream), alloc::vec![metadata.deferred_id]);
        assert!(drain(&stream).is_empty());
    }

    #[test]
    fn cursors_wrap_without_losing_or_repeating_records() {
        let metadata = metadata();
        let stream = TimingStream::new(1, SystemExecutionTimings::epoch(), &metadata, 2);
        stream.lanes[0].read.store(usize::MAX - 1, Ordering::Relaxed);
        stream.lanes[0].write.store(usize::MAX - 1, Ordering::Relaxed);
        for _ in 0..2 { stream.capture().measure(0, || Ok(())).unwrap(); }
        assert!(!stream.has_capacity());
        assert_eq!(drain(&stream), alloc::vec![metadata.ids[0], metadata.ids[0]]);
        assert!(stream.is_empty());
        assert!(stream.has_capacity());
    }

    #[test]
    fn deferred_array_holds_the_full_flush_bound() {
        let metadata = metadata();
        let stream = TimingStream::new(1, SystemExecutionTimings::epoch(), &metadata, 1);
        for _ in 0..3 { stream.capture().measure_deferred(|| {}); }
        assert!(!stream.has_capacity());
        assert_eq!(drain(&stream), alloc::vec![metadata.deferred_id; 3]);
        assert!(stream.has_capacity());
    }

    #[test]
    fn classification_is_cached_and_invalidated_by_key() {
        let metadata = metadata();
        let stream = TimingStream::new(1, SystemExecutionTimings::epoch(), &metadata, 2);
        let mut misses = 0;
        for (key, tag) in [(1, 11), (1, 11), (2, 22)] {
            stream.capture().measure(0, || Ok(())).unwrap();
            let before = misses;
            let mut tags = Vec::new();
            stream.drain::<true, false>(key, &mut |_, _, _| tag,
                &mut |_, _, _, _, _, _, _, tag| tags.push(tag), &mut misses, &mut 0);
            assert_eq!(tags, alloc::vec![tag]);
            if key == 1 && before != 0 { assert_eq!(misses, before); }
            else { assert!(misses > before); }
        }
    }
}
