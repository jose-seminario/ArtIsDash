pub mod asrc;
pub mod backend;
pub mod buffer;
pub mod capture;
pub mod devices;
pub mod drift;
pub mod processor;
pub mod routing;
pub mod segment;
pub mod session;
pub mod simulation;
pub mod telemetry;
pub mod types;

pub use asrc::{AdaptiveResampler, AsrcConfig, AsrcError, AsrcProcessStatus, MAX_ASRC_CHANNELS};
pub use backend::AudioBackend;
pub use buffer::{audio_ring_buffer, AudioRingConsumer, AudioRingProducer, BufferMetrics};
pub use capture::{
    AtomicCaptureTelemetry, BackoffPolicy, CaptureConfig, CaptureEngine, CaptureError,
    CaptureErrorKind, CaptureMode, CapturePacketProcessor, CaptureState, CaptureTelemetrySnapshot,
    PacketConversionStats, SampleLayout,
};
pub use drift::{corrected_ratio_from, ClockDriftController, DriftControllerConfig, DriftStep};
#[cfg(windows)]
pub use processor::DataReadyNotifier;
pub use processor::{
    dsp_param_triple_buffer, processor_telemetry_channel, DiscontinuityWaitReason, ParamReader,
    ParamWriter, PipelineBuildError, PipelineErrorCode, PipelineState, ProcessBlockOutcome,
    ProcessingPipeline, ProcessingPipelineConfig, ProcessorBlockSample, ProcessorTelemetryReader,
    ProcessorTelemetrySnapshot, ProcessorTelemetryWriter, ProcessorWorkerConfig,
    ProcessorWorkerError, ProcessorWorkerState, RealtimeProcessorEngine, WorkerExitSummary,
    DEFAULT_DISCARD_CHUNK_FRAMES, DEFAULT_DISCONTINUITY_FADE_FRAMES, DEFAULT_MAX_BLOCKS_PER_WAKE,
    DEFAULT_WORKER_WAIT_TIMEOUT_MS,
};
pub use routing::RoutingGuard;
pub use segment::{
    segment_boundary_channel, BoundaryFlags, SegmentBoundary, SegmentBoundaryConsumer,
    SegmentBoundaryProducer, BOUNDARY_DISCONTINUITY, BOUNDARY_REBUILD, BOUNDARY_RECOVERY,
    DEFAULT_BOUNDARY_CAPACITY, MAX_BOUNDARY_CAPACITY,
};
pub use session::{
    RealtimeCapturePipelineSession, RealtimeOutputHandle, RealtimeSessionConfig,
    RealtimeSessionError, RealtimeSessionReport, DEFAULT_SESSION_CHUNK_FRAMES,
    DEFAULT_SESSION_PREFILL_FRAMES, DEFAULT_SESSION_RING_FRAMES, DEFAULT_WORKER_DRAIN_TIMEOUT,
};
pub use simulation::{run_drift_simulation, DriftSimulationConfig, DriftSimulationResult};
pub use telemetry::{AtomicSyncTelemetry, SyncTelemetrySnapshot};
pub use types::{
    AudioSampleFormat, CaptureSourceKind, EndpointDirection, EndpointInfo, RealtimeEngineState,
    RealtimeError, RealtimeTelemetry, RoutingConfig, RoutingWarning, ValidatedRouting,
};
