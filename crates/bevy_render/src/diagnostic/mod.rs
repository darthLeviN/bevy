//! Infrastructure for recording render diagnostics.
//!
//! For more info, see [`RenderDiagnosticsPlugin`].

mod erased_render_asset_diagnostic_plugin;
pub(crate) mod frame_timings;
mod material_preparation;
pub(crate) mod internal;
mod mesh_allocator_diagnostic_plugin;
mod render_asset_diagnostic_plugin;
#[cfg(feature = "tracing-tracy")]
mod tracy_gpu;

use alloc::{borrow::Cow, sync::Arc};
use bevy_ecs::{
    schedule::IntoScheduleConfigs,
    system::{Res, ResMut},
    world::{FromWorld, World},
};
use core::marker::PhantomData;
use wgpu::{BufferSlice, CommandEncoder};

use bevy_app::{App, Plugin, PreUpdate};

use crate::{
    renderer::{PendingCommandBuffers, RenderGraph, RenderGraphSystems},
    GpuResourceAppExt, Render, RenderApp, RenderSystems,
};

use self::internal::{sync_diagnostics, Pass, RenderDiagnosticsMutex, WriteTimestamp};
pub use self::{
    erased_render_asset_diagnostic_plugin::ErasedRenderAssetDiagnosticPlugin,
    frame_timings::{RenderFrameSample, RenderFrameTimings},
    material_preparation::MaterialPreparation,
    internal::{DiagnosticsRecorder, GpuFrameTiming}, mesh_allocator_diagnostic_plugin::MeshAllocatorDiagnosticPlugin,
    render_asset_diagnostic_plugin::RenderAssetDiagnosticPlugin,
};

use crate::renderer::RenderDevice;

/// Enables collecting render diagnostics, such as CPU/GPU elapsed time per render pass,
/// as well as pipeline statistics (number of primitives, number of shader invocations, etc).
///
/// To access the diagnostics, you can use the [`DiagnosticsStore`](bevy_diagnostic::DiagnosticsStore) resource,
/// add [`LogDiagnosticsPlugin`](bevy_diagnostic::LogDiagnosticsPlugin), or use [Tracy](https://github.com/bevyengine/bevy/blob/main/docs/profiling.md#tracy-renderqueue).
///
/// To record diagnostics in your own passes:
///  1. First, obtain the diagnostic recorder using [`RenderContext::diagnostic_recorder`](crate::renderer::RenderContext::diagnostic_recorder).
///
///     It won't do anything unless [`RenderDiagnosticsPlugin`] is present,
///     so you're free to omit `#[cfg]` clauses.
///     ```ignore
///     let diagnostics = render_context.diagnostic_recorder();
///     ```
///  2. Begin the span inside a command encoder, or a render/compute pass encoder.
///     ```ignore
///     let time_span = diagnostics.time_span(render_context.command_encoder(), "shadows");
///     ```
///  3. End the span, providing the encoder (or the same render/compute pass).
///     ```ignore
///     time_span.end(render_context.command_encoder());
///     ```
///
/// # Supported platforms
/// Pass-boundary timestamps require the optional `TIMESTAMP_QUERY` device feature,
/// including on WebGPU. Tracked render passes and `RenderContext::begin_compute_pass`
/// use this path. Arbitrary encoder/in-pass spans still require their respective
/// native-only timestamp features. Without these features CPU diagnostics remain available.
#[derive(Default)]
pub struct RenderDiagnosticsPlugin;

impl Plugin for RenderDiagnosticsPlugin {
    fn build(&self, app: &mut App) {
        let render_diagnostics_mutex = RenderDiagnosticsMutex::default();
        let gpu_timings = GpuFrameTimings::default();
        app.insert_resource(gpu_timings.clone());
        app.insert_resource(render_diagnostics_mutex.clone())
            .add_systems(PreUpdate, sync_diagnostics);

        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app.insert_resource(render_diagnostics_mutex).insert_resource(gpu_timings);
        }
    }

    fn finish(&self, app: &mut App) {
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app.init_gpu_resource::<DiagnosticsRecorder>();

        render_app
            .add_systems(
                Render,
                begin_diagnostics_frame
                    .after(RenderSystems::ExtractCommands)
                    .before(RenderSystems::PrepareAssets),
            )
            .add_systems(
                RenderGraph,
                (
                    resolve_encoder
                        .after(RenderGraphSystems::Render)
                        .before(RenderGraphSystems::Submit),
                    finish_diagnostics_frame.in_set(RenderGraphSystems::Finish),
                ),
            );
    }
}

impl FromWorld for DiagnosticsRecorder {
    fn from_world(world: &mut World) -> Self {
        DiagnosticsRecorder::new(world.resource(), world.resource(), world.resource())
    }
}

/// Starts the diagnostics recorder for the frame.
pub fn begin_diagnostics_frame(mut recorder: ResMut<DiagnosticsRecorder>) {
    recorder.begin_frame();
}

/// Resolves the encoder used for diagnostic recording
pub fn resolve_encoder(
    mut recorder: ResMut<DiagnosticsRecorder>,
    render_device: Res<RenderDevice>,
    mut pending_buffers: ResMut<PendingCommandBuffers>,
) {
    let mut encoder =
        render_device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    recorder.resolve(&mut encoder);
    pending_buffers.push_encoder(encoder, "resolve_diagnostics");
}

/// Ends the current frame for the diagnostics recorder and syncs it with the main world.
fn finish_diagnostics_frame(
    mut recorder: ResMut<DiagnosticsRecorder>,
    render_device: Res<RenderDevice>,
    mutex: Res<RenderDiagnosticsMutex>,
    gpu_timings: Res<GpuFrameTimings>,
    cpu_timings: Option<Res<RenderCpuTimings>>,
) {
    if let Some(cpu_timings) = cpu_timings.filter(|timings| timings.is_enabled()) {
        recorder.write_cpu_spans(&cpu_timings);
    }
    let gpu_timings = gpu_timings.clone();
    let mutex = mutex.0.clone();
    recorder.finish_frame(&render_device, move |diagnostics| {
        let mut pending = gpu_timings.0.lock().unwrap();
        if pending.len() == 256 { pending.pop_front(); }
        pending.push_back(diagnostics.gpu.clone());
        *mutex.lock().unwrap() = Some(diagnostics);
    });
}

/// Installs CPU encoding-span collection and, if necessary, render diagnostics.
/// Add this after `RenderPlugin` and after `RenderDiagnosticsPlugin` if the latter
/// is explicitly installed. No GPU readback is needed to publish CPU spans.
#[derive(Default)]
pub struct RenderCpuTimingsPlugin;

impl Plugin for RenderCpuTimingsPlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<RenderDiagnosticsPlugin>() {
            app.add_plugins(RenderDiagnosticsPlugin);
        }
        let timings = RenderCpuTimings::default();
        let frame_timings = RenderFrameTimings::default();
        app.insert_resource(timings.clone());
        app.insert_resource(frame_timings.clone());
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app.insert_resource(timings);
            render_app.insert_resource(frame_timings);
            render_app.init_resource::<frame_timings::RenderFrameClock>();
            if let Some(mut extract) = render_app.take_extract() {
                render_app.set_extract(move |main_world, render_world| {
                    prepare_cpu_profiling(render_world);
                    let enabled = render_world.resource::<RenderCpuTimings>().is_enabled();
                    let start = enabled.then(bevy_platform::time::Instant::now);
                    extract(main_world, render_world);
                    if let Some(start) = start {
                        if let Some(timings) = render_world.get_resource::<RenderCpuTimings>() {
                            if timings.is_enabled() {
                                timings.append_literal(0, start, bevy_platform::time::Instant::now());
                            }
                        }
                    }
                });
            }
        }
    }
}

/// A real CPU execution interval, not GPU execution time.
/// Pass names are slash-separated diagnostic paths; system names include their
/// schedule and system name. Intervals can nest or overlap across threads;
/// consumers must resolve overlaps rather than sum durations.
#[derive(Clone, Debug)]
pub struct RenderCpuSpan {
    /// Process-unique ECS metadata identity, or zero for non-system intervals.
    pub system_id: usize,
    pub name: Arc<str>,
    pub start: bevy_platform::time::Instant,
    pub end: bevy_platform::time::Instant,
}

/// A CPU interval identified by process-unique timing metadata.
#[derive(Clone, Copy, Debug)]
pub struct RenderCpuInterval {
    /// Process-unique metadata identity, resolved with [`RenderCpuTimings::numeric_name`].
    pub name_id: usize,
    /// Start in nanoseconds from the shared ECS profiling epoch.
    pub start_ns: u64,
    /// End in nanoseconds from the shared ECS profiling epoch.
    pub end_ns: u64,
}

impl RenderCpuInterval {
    fn from_instants(name_id: usize, start: bevy_platform::time::Instant, end: bevy_platform::time::Instant) -> Self {
        Self { name_id,
            start_ns: bevy_ecs::schedule::SystemExecutionTimings::timestamp(start),
            end_ns: bevy_ecs::schedule::SystemExecutionTimings::timestamp(end) }
    }
}

/// Collector-local counts, not global allocation or string-processing measurements.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderCpuCollectionCounters {
    /// Growth events for collector-owned interval buffers and the frame queue.
    pub buffer_growths: u64,
    /// New ECS timing slots, including newly allocated contiguous batches.
    pub timing_slot_allocations: u64,
    /// Names inserted into this collector's lifetime catalog.
    pub metadata_registrations: u64,
    /// Formatted system names created on first registration.
    pub string_formats: u64,
    /// Diagnostic paths formatted by the numeric path producer.
    pub path_formats: u64,
    /// Formatted paths containing at least one owned label.
    pub owned_label_fallbacks: u64,
}

#[derive(Default)]
struct RenderCpuTimingsState {
    frames: alloc::collections::VecDeque<Vec<RenderCpuInterval>>,
    pending: Vec<RenderCpuInterval>,
    spare: Option<Vec<RenderCpuInterval>>,
    active_sync: Option<bevy_platform::time::Instant>,
    watermark: Option<bevy_platform::time::Instant>,
    dropped_frames: u64,
    names: alloc::collections::BTreeMap<usize, Arc<str>>,
    named_ids: alloc::collections::BTreeMap<Arc<str>, usize>,
    system_ids: Vec<Option<bool>>,
    counters: RenderCpuCollectionCounters,
    last_slot_allocations: usize,
    collection_details: bool,
    literals: [usize; 7],
    static_ids: alloc::collections::BTreeMap<(usize, usize), usize>,
}

impl RenderCpuTimingsState {
    fn recycle(&mut self, mut frame: Vec<RenderCpuInterval>) {
        frame.clear();
        if self.spare.as_ref().is_none_or(|spare| spare.capacity() < frame.capacity()) {
            self.spare = Some(frame);
        }
    }

    fn register_name(&mut self, name: Arc<str>) -> usize {
        if let Some(id) = self.named_ids.get(name.as_ref()) { return *id; }
        let id = bevy_ecs::schedule::SystemExecutionTimings::allocate_metadata_id();
        self.named_ids.insert(name.clone(), id);
        self.names.insert(id, name);
        self.counters.metadata_registrations += 1;
        id
    }

    fn literal_id(&mut self, name: &'static str) -> usize {
        if let Some(id) = self.named_ids.get(name) { return *id; }
        self.register_name(name.into())
    }

    fn push(&mut self, interval: RenderCpuInterval) {
        if self.pending.len() == self.pending.capacity() { self.counters.buffer_growths += 1; }
        self.pending.push(interval);
    }

    fn push_frame(&mut self, frame: Vec<RenderCpuInterval>) {
        if self.frames.len() == self.frames.capacity() { self.counters.buffer_growths += 1; }
        self.frames.push_back(frame);
    }

    fn system_id(&mut self, id: usize, schedule: &Arc<str>, name: &Arc<str>) -> Option<usize> {
        if let Some(Some(included)) = self.system_ids.get(id) { return included.then_some(id); }
        let included = !(name.ends_with("::renderer::render_system")
            || name.ends_with("::run_render_schedule")
            || name.ends_with("::schedule::camera_driver"));
        if self.system_ids.len() <= id { self.system_ids.resize(id + 1, None); }
        self.system_ids[id] = Some(included);
        if included {
            self.names.insert(id, Arc::from(alloc::format!("system/{schedule}/{name}")));
            self.counters.metadata_registrations += 1;
            self.counters.string_formats += 1;
        }
        included.then_some(id)
    }
}

#[cfg(test)]
#[derive(Default)]
struct SystemSpanNames {
    entries: Vec<Option<(usize, Option<Arc<str>>)>>,
}

#[cfg(test)]
impl SystemSpanNames {
    fn get(&mut self, id: usize, schedule: &Arc<str>, name: &Arc<str>) -> Option<Arc<str>> {
        if self.entries.is_empty() { self.entries.resize_with(4096, || None); }
        let index = id % self.entries.len();
        if let Some((cached_id, cached)) = &self.entries[index]
            && *cached_id == id { return cached.clone(); }
        let filtered = name.ends_with("::renderer::render_system")
            || name.ends_with("::run_render_schedule")
            || name.ends_with("::schedule::camera_driver");
        let formatted = (!filtered).then(|| Arc::from(alloc::format!("system/{schedule}/{name}")));
        self.entries[index] = Some((id, formatted.clone()));
        formatted
    }
}

/// Shared, bounded CPU renderer telemetry. Install [`RenderCpuTimingsPlugin`]
/// and enable it with [`Self::set_enabled`]. Collection is disabled by default.
///
/// The watermark is captured after the render schedules return, including CPU
/// presentation and cleanup, but does not imply GPU completion. Intervals may
/// overlap; uninstrumented work remains unattributed. Drain regularly: the loss
/// counter reports frames discarded when more than 256 accumulate.
#[derive(bevy_ecs::resource::Resource, Clone)]
pub struct RenderCpuTimings(
    Arc<std::sync::Mutex<RenderCpuTimingsState>>,
    Arc<core::sync::atomic::AtomicBool>,
);

impl Default for RenderCpuTimings {
    fn default() -> Self {
        bevy_ecs::schedule::SystemExecutionTimings::epoch();
        Self(Arc::default(), Arc::default())
    }
}

impl RenderCpuTimings {
    /// Enables or disables CPU collection. Disabling invalidates the watermark
    /// and pending intervals; already published frames remain available to drain.
    pub fn set_enabled(&self, enabled: bool) {
        use core::sync::atomic::Ordering;
        let mut state = self.0.lock().unwrap();
        self.1.store(enabled, Ordering::Release);
        if enabled && state.pending.capacity() == 0 {
            state.pending.reserve(8192);
            state.spare = Some(Vec::with_capacity(8192));
            state.frames.reserve(256);
        }
        if enabled && state.literals[0] == 0 {
            for (index, name) in ["extract", "render-thread synchronization", "profiler collection", "profiler_collection::preview_work_profile::render::lock", "profiler_collection::preview_work_profile::render::snapshot_and_export", "submit/readback", "present/cleanup"].into_iter().enumerate() {
                let id = state.literal_id(name);
                state.literals[index] = id;
                state.static_ids.insert((name.as_ptr() as usize, name.len()), id);
            }
        }
        if !enabled {
            state.pending.clear();
            state.active_sync = None;
            state.watermark = None;
        }
    }

    /// Enables extra collector-substage spans for an explicit diagnostic capture.
    /// Disabled by default; normal collection adds no substage clocks.
    pub fn set_collection_details(&self, enabled: bool) {
        self.0.lock().unwrap().collection_details = enabled;
    }

    /// Whether collection is requested.
    pub fn is_enabled(&self) -> bool {
        self.1.load(core::sync::atomic::Ordering::Acquire)
    }

    // The render thread may publish while the main thread is still waiting.
    // Hold its watermark at the wait's start until the interval can be reported.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn begin_render_sync(&self) -> Option<bevy_platform::time::Instant> {
        let mut state = self.0.lock().unwrap();
        if !self.is_enabled() {
            return None;
        }
        let start = bevy_platform::time::Instant::now();
        state.active_sync = Some(start);
        Some(start)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn end_render_sync(&self, start: Option<bevy_platform::time::Instant>, end: bevy_platform::time::Instant) {
        let Some(start) = start else { return };
        let mut state = self.0.lock().unwrap();
        if self.is_enabled() && state.active_sync == Some(start) {
            let name_id = state.literals[1];
            state.push(RenderCpuInterval::from_instants(name_id, start, end));
            state.active_sync = None;
        }
    }

    pub(crate) fn append_literal(&self, literal: usize, start: bevy_platform::time::Instant, end: bevy_platform::time::Instant) {
        let mut state = self.0.lock().unwrap();
        if self.is_enabled() {
            let name_id = state.literals[literal];
            state.push(RenderCpuInterval::from_instants(name_id, start, end));
        }
    }

    pub(crate) fn append_submit_interval(&self, start: bevy_platform::time::Instant, end: bevy_platform::time::Instant) {
        self.append_literal(5, start, end);
    }

    pub(crate) fn append_present_interval(&self, start: bevy_platform::time::Instant, end: bevy_platform::time::Instant) {
        self.append_literal(6, start, end);
    }

    /// Appends already-registered numeric intervals under one lock, without looking up names.
    /// Every ID must have been registered with this collector before publication.
    pub fn append_numeric_intervals(&self, intervals: impl IntoIterator<Item = RenderCpuInterval>) {
        let mut state = self.0.lock().unwrap();
        if self.is_enabled() {
            for interval in intervals { state.push(interval); }
        }
    }

    /// Records one of the fixed collector names without constructing an owned name.
    /// Supported names are `extract`, `submit/readback`, `present/cleanup`,
    /// `render-thread synchronization`, `profiler collection`, and the two
    /// `profiler_collection::preview_work_profile::render` substage names.
    /// A new static string identity is compared by content once and then cached.
    /// Panics for an unsupported name while collection is enabled.
    pub fn append_static_interval(&self, name: &'static str, start: bevy_platform::time::Instant, end: bevy_platform::time::Instant) {
        let mut state = self.0.lock().unwrap();
        if !self.is_enabled() { return; }
        let key = (name.as_ptr() as usize, name.len());
        let name_id = if let Some(id) = state.static_ids.get(&key) {
            *id
        } else {
            let index = match name {
                "extract" => 0,
                "render-thread synchronization" => 1,
                "profiler collection" => 2,
                "profiler_collection::preview_work_profile::render::lock" => 3,
                "profiler_collection::preview_work_profile::render::snapshot_and_export" => 4,
                "submit/readback" => 5,
                "present/cleanup" => 6,
                _ => panic!("unsupported static render timing name: {name}"),
            };
            let id = state.literals[index];
            state.static_ids.insert(key, id);
            id
        };
        state.push(RenderCpuInterval::from_instants(name_id, start, end));
    }

    /// Records one diagnostic path formatting operation; `owned` marks a path
    /// containing owned labels. This counts only calls reported by the producer.
    pub fn note_path_format(&self, owned: bool) {
        let mut state = self.0.lock().unwrap();
        state.counters.path_formats += 1;
        if owned { state.counters.owned_label_fallbacks += 1; }
    }

    /// Registers a non-system name for this collector. IDs share the ECS timing namespace.
    pub fn register_name(&self, name: Arc<str>) -> usize {
        self.0.lock().unwrap().register_name(name)
    }

    /// Records an interval using an existing process-unique ID allocated by
    /// [`bevy_ecs::schedule::SystemExecutionTimings::allocate_metadata_id`] or ECS.
    /// The name is cloned only when that ID is first observed. Callers must not
    /// reuse IDs for different names.
    pub fn append_named_interval(&self, id: usize, name: &Arc<str>, start: bevy_platform::time::Instant, end: bevy_platform::time::Instant) {
        assert_ne!(id, 0, "timing metadata IDs must be nonzero");
        let mut state = self.0.lock().unwrap();
        if self.is_enabled() {
            if !state.names.contains_key(&id) {
                state.names.insert(id, name.clone());
                state.counters.metadata_registrations += 1;
            }
            state.push(RenderCpuInterval::from_instants(id, start, end));
        }
    }

    /// Resolves metadata retained for the lifetime of this resource, including
    /// across disable/enable cycles. This catalog is not bounded by the frame queue.
    pub fn numeric_name(&self, id: usize) -> Option<Arc<str>> {
        self.0.lock().unwrap().names.get(&id).cloned()
    }

    /// Visits the cold metadata catalog without cloning its names.
    pub fn visit_numeric_names(&self, mut visit: impl FnMut(usize, &Arc<str>)) {
        let state = self.0.lock().unwrap();
        for (&id, name) in &state.names { visit(id, name); }
    }

    pub(crate) fn note_buffer_growth(&self) {
        self.0.lock().unwrap().counters.buffer_growths += 1;
    }

    /// Returns collector-local counters; these do not count allocations elsewhere.
    pub fn collection_counters(&self) -> RenderCpuCollectionCounters {
        self.0.lock().unwrap().counters
    }

    pub(crate) fn append_pending(&self, spans: Vec<RenderCpuSpan>) {
        let mut state = self.0.lock().unwrap();
        if self.is_enabled() {
            for span in spans {
                let name_id = if span.system_id == 0 {
                    state.register_name(span.name)
                } else {
                    if !state.names.contains_key(&span.system_id) {
                        state.names.insert(span.system_id, span.name);
                        state.counters.metadata_registrations += 1;
                    }
                    span.system_id
                };
                state.push(RenderCpuInterval::from_instants(name_id, span.start, span.end));
            }
        }
    }

    #[cfg(test)]
    fn publish(&self, spans: Vec<RenderCpuSpan>, watermark: bevy_platform::time::Instant) {
        let mut state = self.0.lock().unwrap();
        if state.frames.len() == 256 {
            state.frames.pop_front();
            state.dropped_frames += 1;
        }
        let mut frame = Vec::new();
        for span in spans {
            let name_id = state.register_name(span.name);
            frame.push(RenderCpuInterval::from_instants(name_id, span.start, span.end));
        }
        state.push_frame(frame);
        state.watermark = Some(watermark);
    }

    /// Drains completed spans. Use [`Self::drain_snapshot`] when using the
    /// watermark to decide whether a time window is complete.
    pub fn drain(&self) -> Vec<RenderCpuSpan> {
        self.drain_snapshot().0
    }

    /// Atomically drains spans and reads the corresponding watermark and
    /// cumulative dropped-frame count, avoiding a race with publication.
    pub fn drain_snapshot(&self) -> (Vec<RenderCpuSpan>, Option<bevy_platform::time::Instant>, u64) {
        let mut spans = Vec::new();
        let (watermark, dropped_frames) = self.drain_snapshot_into(&mut spans);
        (spans, watermark, dropped_frames)
    }

    /// Replaces `spans` with completed spans while retaining its allocation, and
    /// atomically returns their watermark and cumulative dropped-frame count.
    pub fn drain_snapshot_into(&self, spans: &mut Vec<RenderCpuSpan>) -> (Option<bevy_platform::time::Instant>, u64) {
        let mut state = self.0.lock().unwrap();
        spans.clear();
        while let Some(frame) = state.frames.pop_front() {
            for interval in &frame {
                let name = state.names.get(&interval.name_id).expect("missing render timing metadata").clone();
                let system_id = if state.system_ids.get(interval.name_id).is_some_and(Option::is_some)
                    || !state.named_ids.values().any(|id| *id == interval.name_id) { interval.name_id } else { 0 };
                let epoch = bevy_ecs::schedule::SystemExecutionTimings::epoch();
                spans.push(RenderCpuSpan { system_id, name,
                    start: epoch + core::time::Duration::from_nanos(interval.start_ns),
                    end: epoch + core::time::Duration::from_nanos(interval.end_ns) });
            }
            state.recycle(frame);
        }
        (state.watermark, state.dropped_frames)
    }

    /// Explicitly allocating legacy adapter for named frame batches.
    pub fn drain_frame_batches_into(&self, batches: &mut alloc::collections::VecDeque<Vec<RenderCpuSpan>>)
        -> (Option<bevy_platform::time::Instant>, u64)
    {
        let mut state = self.0.lock().unwrap();
        batches.clear();
        while let Some(frame) = state.frames.pop_front() {
            let mut named = Vec::with_capacity(frame.len());
            for interval in &frame {
                let name = state.names.get(&interval.name_id).expect("missing render timing metadata").clone();
                let system_id = if state.system_ids.get(interval.name_id).is_some_and(Option::is_some)
                    || !state.named_ids.values().any(|id| *id == interval.name_id) { interval.name_id } else { 0 };
                let epoch = bevy_ecs::schedule::SystemExecutionTimings::epoch();
                named.push(RenderCpuSpan { system_id, name,
                    start: epoch + core::time::Duration::from_nanos(interval.start_ns),
                    end: epoch + core::time::Duration::from_nanos(interval.end_ns) });
            }
            batches.push_back(named);
            state.recycle(frame);
        }
        (state.watermark, state.dropped_frames)
    }

    /// Exchanges numeric batches without copying intervals. Previous batches are
    /// recycled on the next call; process them before draining again.
    pub fn drain_numeric_frame_batches_into(&self, batches: &mut alloc::collections::VecDeque<Vec<RenderCpuInterval>>)
        -> (Option<bevy_platform::time::Instant>, u64)
    {
        let mut state = self.0.lock().unwrap();
        while let Some(frame) = batches.pop_front() { state.recycle(frame); }
        core::mem::swap(&mut state.frames, batches);
        (state.watermark, state.dropped_frames)
    }

    /// End of the most recently published CPU render schedule.
    pub fn watermark(&self) -> Option<bevy_platform::time::Instant> {
        self.0.lock().unwrap().watermark
    }

    /// Total frames discarded because the consumer did not drain in time.
    pub fn dropped_frames(&self) -> u64 {
        self.0.lock().unwrap().dropped_frames
    }
}

#[derive(bevy_ecs::resource::Resource, Default)]
struct CpuProfilingOwned;

pub(crate) fn prepare_cpu_profiling(world: &mut World) {
    let Some(timings) = world.get_resource::<RenderCpuTimings>() else { return };
    let enabled = timings.is_enabled();
    if enabled && !world.contains_resource::<bevy_ecs::schedule::SystemExecutionTimings>() {
        world.init_resource::<bevy_ecs::schedule::SystemExecutionTimings>();
        world.init_resource::<CpuProfilingOwned>();
    } else if !enabled && world.contains_resource::<CpuProfilingOwned>() {
        world.remove_resource::<CpuProfilingOwned>();
        world.remove_resource::<bevy_ecs::schedule::SystemExecutionTimings>();
    }
}

#[cfg(test)]
fn system_cpu_spans(samples: impl IntoIterator<Item = bevy_ecs::schedule::SystemExecutionSample>, names: &mut SystemSpanNames, output: &mut Vec<RenderCpuSpan>) {
    output.extend(samples.into_iter().enumerate().filter_map(|(id, sample)| {
        // Exclude nested drivers so they do not hide their timed children.
        names.get(id, &sample.schedule, &sample.name).map(|name| RenderCpuSpan {
            system_id: id, name,
            start: sample.start,
            end: sample.end,
        })
    }));
}

pub(crate) fn finish_cpu_render_frame(world: &mut World) {
    let Some(timings) = world.get_resource::<RenderCpuTimings>().cloned() else { return };
    if !timings.is_enabled() {
        prepare_cpu_profiling(world);
        return;
    }
    let collection_start = bevy_platform::time::Instant::now();
    let mut state = timings.0.lock().unwrap();
    if !timings.is_enabled() {
        return;
    }
    let locked = state.collection_details.then(bevy_platform::time::Instant::now);
    if world.contains_resource::<CpuProfilingOwned>() {
        world.resource_mut::<bevy_ecs::schedule::SystemExecutionTimings>().drain_numeric_intervals(|id, schedule, name, start_ns, end_ns| {
            if let Some(name_id) = state.system_id(id, schedule, name) {
                state.push(RenderCpuInterval { name_id, start_ns, end_ns });
            }
        });
        if let Some(locked) = locked {
            let export_end = bevy_platform::time::Instant::now();
            for (index, start, end) in [(3, collection_start, locked), (4, locked, export_end)] {
                let name_id = state.literals[index];
                state.push(RenderCpuInterval::from_instants(name_id, start, end));
            }
        }
    }
    let allocations = world.get_resource::<bevy_ecs::schedule::SystemExecutionTimings>()
        .map_or(0, |timings| timings.slot_allocation_count());
    state.counters.timing_slot_allocations += allocations.saturating_sub(state.last_slot_allocations) as u64;
    state.last_slot_allocations = allocations;
    if state.frames.len() == 256 {
        state.frames.pop_front();
        state.dropped_frames += 1;
    }
    let collection_end = bevy_platform::time::Instant::now();
    let name_id = state.literals[2];
    state.push(RenderCpuInterval::from_instants(name_id, collection_start, collection_end));
    let replacement = state.spare.take().unwrap_or_default();
    let spans = core::mem::replace(&mut state.pending, replacement);
    state.push_frame(spans);
    let watermark = bevy_platform::time::Instant::now();
    state.watermark = Some(state.active_sync.map_or(watermark, |start| start.min(watermark)));
}

/// Completed asynchronous pass timings. Drain regularly; retains at most 256 frames.
/// Frame tags are captured during encoding, never assigned at readback time.
#[derive(bevy_ecs::resource::Resource, Clone, Default)]
pub struct GpuFrameTimings(Arc<std::sync::Mutex<alloc::collections::VecDeque<GpuFrameTiming>>>);

impl GpuFrameTimings {
    pub fn drain(&self) -> Vec<GpuFrameTiming> {
        self.0.lock().unwrap().drain(..).collect()
    }

}

#[cfg(test)]
mod cpu_timing_tests {
    use super::*;

    #[test]
    fn enable_controls_world_profiling_and_completed_publication() {
        let mut world = World::new();
        let timings = RenderCpuTimings::default();
        world.insert_resource(timings.clone());
        prepare_cpu_profiling(&mut world);
        assert!(!world.contains_resource::<bevy_ecs::schedule::SystemExecutionTimings>());
        finish_cpu_render_frame(&mut world);
        assert!(timings.watermark().is_none());
        timings.set_enabled(true);
        prepare_cpu_profiling(&mut world);
        assert!(world.contains_resource::<bevy_ecs::schedule::SystemExecutionTimings>());
        let start = bevy_platform::time::Instant::now();
        timings.append_pending(vec![RenderCpuSpan { system_id: 0, name: "opaque".into(), start, end: start }]);
        assert!(timings.watermark().is_none());
        finish_cpu_render_frame(&mut world);
        let (spans, watermark, _) = timings.drain_snapshot();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].name.as_ref(), "opaque");
        assert_eq!(spans[1].name.as_ref(), "profiler collection");
        assert!(spans[1].start <= spans[1].end);
        assert!(spans[1].end <= watermark.unwrap());
        assert!(watermark.unwrap() >= start);
        timings.set_enabled(false);
        prepare_cpu_profiling(&mut world);
        assert!(!world.contains_resource::<bevy_ecs::schedule::SystemExecutionTimings>());
        assert!(timings.watermark().is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn synchronization_wait_is_gated_and_delays_watermark_until_reported() {
        let mut world = World::new();
        let timings = RenderCpuTimings::default();
        world.insert_resource(timings.clone());
        assert!(timings.begin_render_sync().is_none());
        timings.set_enabled(true);
        let start = timings.begin_render_sync().unwrap();
        finish_cpu_render_frame(&mut world);
        let (_, watermark, _) = timings.drain_snapshot();
        assert_eq!(watermark, Some(start));
        let end = start + core::time::Duration::from_nanos(1);
        timings.end_render_sync(Some(start), end);
        finish_cpu_render_frame(&mut world);
        let (spans, watermark, _) = timings.drain_snapshot();
        let sync = spans.iter().find(|span| span.name.as_ref() == "render-thread synchronization").unwrap();
        assert_eq!((sync.start, sync.end), (start, end));
        assert!(watermark.unwrap() >= start);
        let interrupted = timings.begin_render_sync();
        timings.set_enabled(false);
        timings.end_render_sync(interrupted, end);
        assert!(timings.0.lock().unwrap().pending.is_empty());
        assert!(timings.watermark().is_none());
    }

    #[test]
    fn filters_nested_driver_but_preserves_real_system_intervals() {
        let start = bevy_platform::time::Instant::now();
        let sample = |name: &str| bevy_ecs::schedule::SystemExecutionSample {
            schedule: "Render".into(), name: name.into(), start, end: start,
            elapsed: core::time::Duration::ZERO, calls: 1,
        };
        let mut names = SystemSpanNames::default();
        let mut spans = Vec::new();
        system_cpu_spans(vec![sample("bevy_render::renderer::render_system"), sample("bevy_render::mesh::prepare")], &mut names, &mut spans);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name.as_ref(), "system/Render/bevy_render::mesh::prepare");
    }

    #[test]
    fn system_name_cache_reuses_names_and_bounds_dynamic_keys() {
        let mut names = SystemSpanNames::default();
        let schedule: Arc<str> = "Render".into();
        let name: Arc<str> = "prepare".into();
        let first = names.get(1, &schedule, &name).unwrap();
        let same = names.get(1, &schedule, &name).unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        assert_eq!(first.as_ref(), "system/Render/prepare");
        let other = names.get(2, &Arc::from("Render/prepare"), &Arc::from("other")).unwrap();
        assert_eq!(other.as_ref(), "system/Render/prepare/other");
        for i in 0..4096 {
            let dynamic: Arc<str> = alloc::format!("dynamic{i}").into();
            assert_eq!(names.get(i + 3, &schedule, &dynamic).unwrap().as_ref(), alloc::format!("system/Render/dynamic{i}"));
        }
        assert!(names.entries.len() <= 4096);
        assert_eq!(first.as_ref(), "system/Render/prepare");
    }

    #[test]
    fn numeric_batches_reuse_names_and_remain_resolvable_when_disabled() {
        let mut world = World::new();
        let timings = RenderCpuTimings::default();
        world.insert_resource(timings.clone());
        timings.set_enabled(true);
        let id = timings.register_name(Arc::from("test pass"));
        let name = timings.numeric_name(id).unwrap();
        let initial = timings.collection_counters();
        let start = bevy_platform::time::Instant::now();
        timings.append_named_interval(id, &name, start, start);
        timings.append_named_interval(id, &name, start, start);
        finish_cpu_render_frame(&mut world);
        let mut batches = alloc::collections::VecDeque::new();
        let (watermark, dropped) = timings.drain_numeric_frame_batches_into(&mut batches);
        assert_eq!(dropped, 0);
        assert!(watermark.is_some());
        assert_eq!(batches[0][0].name_id, id);
        assert_eq!(batches[0][1].name_id, id);
        assert_eq!(timings.collection_counters().metadata_registrations, initial.metadata_registrations);
        timings.set_enabled(false);
        assert_eq!(timings.numeric_name(id).unwrap().as_ref(), "test pass");
        assert_eq!(timings.drain_numeric_frame_batches_into(&mut batches).0, None);
        assert!(batches.is_empty());
    }

    #[test]
    fn numeric_and_static_appends_preserve_intervals_and_counters() {
        let mut world = World::new();
        let timings = RenderCpuTimings::default();
        world.insert_resource(timings.clone());
        timings.set_enabled(true);
        let id = timings.register_name(Arc::from("numeric pass"));
        let start = bevy_platform::time::Instant::now();
        let end = start + core::time::Duration::from_nanos(1);
        let expected = RenderCpuInterval::from_instants(id, start, end);
        timings.append_numeric_intervals([expected]);
        timings.append_static_interval("submit/readback", start, end);
        timings.note_path_format(false);
        timings.note_path_format(true);
        let counters = timings.collection_counters();
        assert_eq!(counters.path_formats, 2);
        assert_eq!(counters.owned_label_fallbacks, 1);
        finish_cpu_render_frame(&mut world);
        let mut batches = alloc::collections::VecDeque::new();
        timings.drain_numeric_frame_batches_into(&mut batches);
        let actual = batches[0][0];
        assert_eq!((actual.name_id, actual.start_ns, actual.end_ns), (id, expected.start_ns, expected.end_ns));
        assert_eq!(timings.numeric_name(batches[0][1].name_id).unwrap().as_ref(), "submit/readback");
        timings.set_enabled(false);
        timings.append_numeric_intervals([RenderCpuInterval::from_instants(id, start, end)]);
        timings.append_static_interval("present/cleanup", start, end);
        assert!(timings.0.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn system_metadata_formats_only_on_first_registration() {
        let mut state = RenderCpuTimingsState::default();
        let id = bevy_ecs::schedule::SystemExecutionTimings::allocate_metadata_id();
        let schedule = Arc::from("Render");
        let name = Arc::from("prepare");
        assert_eq!(state.system_id(id, &schedule, &name), Some(id));
        assert_eq!(state.system_id(id, &schedule, &name), Some(id));
        assert_eq!(state.names.get(&id).unwrap().as_ref(), "system/Render/prepare");
        assert_eq!(state.counters.metadata_registrations, 1);
        assert_eq!(state.counters.string_formats, 1);
    }

    #[test]
    fn bounded_frames_and_atomic_snapshot_report_loss() {
        let timings = RenderCpuTimings::default();
        let start = bevy_platform::time::Instant::now();
        for i in 0..257 {
            let end = start + core::time::Duration::from_millis(i);
            timings.publish(vec![RenderCpuSpan { system_id: 0, name: i.to_string().into(), start, end }], end);
        }
        let mut spans = Vec::with_capacity(512);
        let capacity = spans.capacity();
        let (watermark, dropped) = timings.drain_snapshot_into(&mut spans);
        assert_eq!(spans.capacity(), capacity);
        assert_eq!(spans.len(), 256);
        assert_eq!(spans[0].name.as_ref(), "1");
        assert_eq!(watermark, Some(start + core::time::Duration::from_millis(256)));
        assert_eq!(dropped, 1);
        let (watermark_again, dropped_again) = timings.drain_snapshot_into(&mut spans);
        assert!(spans.is_empty());
        assert_eq!(spans.capacity(), capacity);
        assert_eq!((watermark_again, dropped_again), (watermark, dropped));
        assert!(timings.drain().is_empty());
    }
}

/// Allows recording diagnostic spans.
pub trait RecordDiagnostics: Send + Sync {
    /// Begin a time span, which will record elapsed CPU and GPU time.
    ///
    /// Returns a guard, which will panic on drop unless you end the span.
    fn time_span<E, N>(&self, encoder: &mut E, name: N) -> TimeSpanGuard<'_, Self, E>
    where
        E: WriteTimestamp,
        N: Into<Cow<'static, str>>,
    {
        self.begin_time_span(encoder, name.into());
        TimeSpanGuard {
            recorder: self,
            marker: PhantomData,
        }
    }

    /// Begin a pass span, which will record elapsed CPU and GPU time,
    /// as well as pipeline statistics on supported platforms.
    ///
    /// Returns a guard, which will panic on drop unless you end the span.
    fn pass_span<P, N>(&self, pass: &mut P, name: N) -> PassSpanGuard<'_, Self, P>
    where
        P: Pass,
        N: Into<Cow<'static, str>>,
    {
        let name = name.into();
        self.begin_pass_span(pass, name.clone());
        PassSpanGuard {
            recorder: self,
            name,
            marker: PhantomData,
        }
    }

    /// Reads an `f32` from the specified buffer and uploads it as a diagnostic.
    ///
    /// The provided buffer slice must be 4 bytes long, and the buffer must have [`wgpu::BufferUsages::COPY_SRC`];
    fn record_f32<N>(&self, command_encoder: &mut CommandEncoder, buffer: &BufferSlice, name: N)
    where
        N: Into<Cow<'static, str>>;

    /// Reads a `u32` from the specified buffer and uploads it as a diagnostic.
    ///
    /// The provided buffer slice must be 4 bytes long, and the buffer must have [`wgpu::BufferUsages::COPY_SRC`];
    fn record_u32<N>(&self, command_encoder: &mut CommandEncoder, buffer: &BufferSlice, name: N)
    where
        N: Into<Cow<'static, str>>;

    #[doc(hidden)]
    fn begin_time_span<E: WriteTimestamp>(&self, encoder: &mut E, name: Cow<'static, str>);

    #[doc(hidden)]
    fn end_time_span<E: WriteTimestamp>(&self, encoder: &mut E);

    #[doc(hidden)]
    fn begin_pass_span<P: Pass>(&self, pass: &mut P, name: Cow<'static, str>);

    #[doc(hidden)]
    fn end_pass_span<P: Pass>(&self, pass: &mut P);
}

/// Guard returned by [`RecordDiagnostics::time_span`].
///
/// Will panic on drop unless [`TimeSpanGuard::end`] is called.
pub struct TimeSpanGuard<'a, R: ?Sized, E> {
    recorder: &'a R,
    marker: PhantomData<E>,
}

impl<R: RecordDiagnostics + ?Sized, E: WriteTimestamp> TimeSpanGuard<'_, R, E> {
    /// End the span.
    pub fn end(self, encoder: &mut E) {
        self.recorder.end_time_span(encoder);
        core::mem::forget(self);
    }
}

impl<R: ?Sized, E> Drop for TimeSpanGuard<'_, R, E> {
    fn drop(&mut self) {
        bevy_log::error!("TimeSpanScope::end was never called");
    }
}

/// Guard returned by [`RecordDiagnostics::pass_span`].
///
/// Will panic on drop unless [`PassSpanGuard::end`] is called.
pub struct PassSpanGuard<'a, R: ?Sized, P> {
    recorder: &'a R,
    name: Cow<'static, str>,
    marker: PhantomData<P>,
}

impl<R: RecordDiagnostics + ?Sized, P: Pass> PassSpanGuard<'_, R, P> {
    /// End the span. You have to provide the same pass which was used to begin the span.
    pub fn end(self, pass: &mut P) {
        self.recorder.end_pass_span(pass);
        core::mem::forget(self);
    }
}

impl<R: ?Sized, P> Drop for PassSpanGuard<'_, R, P> {
    fn drop(&mut self) {
        panic!("PassSpanGuard::end was never called for {}", self.name)
    }
}

impl<T: RecordDiagnostics> RecordDiagnostics for Option<Arc<T>> {
    fn record_f32<N>(&self, command_encoder: &mut CommandEncoder, buffer: &BufferSlice, name: N)
    where
        N: Into<Cow<'static, str>>,
    {
        if let Some(recorder) = &self {
            recorder.record_f32(command_encoder, buffer, name);
        }
    }

    fn record_u32<N>(&self, command_encoder: &mut CommandEncoder, buffer: &BufferSlice, name: N)
    where
        N: Into<Cow<'static, str>>,
    {
        if let Some(recorder) = &self {
            recorder.record_u32(command_encoder, buffer, name);
        }
    }

    fn begin_time_span<E: WriteTimestamp>(&self, encoder: &mut E, name: Cow<'static, str>) {
        if let Some(recorder) = &self {
            recorder.begin_time_span(encoder, name);
        }
    }

    fn end_time_span<E: WriteTimestamp>(&self, encoder: &mut E) {
        if let Some(recorder) = &self {
            recorder.end_time_span(encoder);
        }
    }

    fn begin_pass_span<P: Pass>(&self, pass: &mut P, name: Cow<'static, str>) {
        if let Some(recorder) = &self {
            recorder.begin_pass_span(pass, name);
        }
    }

    fn end_pass_span<P: Pass>(&self, pass: &mut P) {
        if let Some(recorder) = &self {
            recorder.end_pass_span(pass);
        }
    }
}

impl<'a, T: RecordDiagnostics> RecordDiagnostics for Option<&'a T> {
    fn record_f32<N>(&self, command_encoder: &mut CommandEncoder, buffer: &BufferSlice, name: N)
    where
        N: Into<Cow<'static, str>>,
    {
        if let Some(recorder) = self {
            recorder.record_f32(command_encoder, buffer, name);
        }
    }

    fn record_u32<N>(&self, command_encoder: &mut CommandEncoder, buffer: &BufferSlice, name: N)
    where
        N: Into<Cow<'static, str>>,
    {
        if let Some(recorder) = self {
            recorder.record_u32(command_encoder, buffer, name);
        }
    }

    fn begin_time_span<E: WriteTimestamp>(&self, encoder: &mut E, name: Cow<'static, str>) {
        if let Some(recorder) = self {
            recorder.begin_time_span(encoder, name);
        }
    }

    fn end_time_span<E: WriteTimestamp>(&self, encoder: &mut E) {
        if let Some(recorder) = self {
            recorder.end_time_span(encoder);
        }
    }

    fn begin_pass_span<P: Pass>(&self, pass: &mut P, name: Cow<'static, str>) {
        if let Some(recorder) = self {
            recorder.begin_pass_span(pass, name);
        }
    }

    fn end_pass_span<P: Pass>(&self, pass: &mut P) {
        if let Some(recorder) = self {
            recorder.end_pass_span(pass);
        }
    }
}
