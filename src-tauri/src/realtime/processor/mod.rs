// `params_sync`, `pipeline` y `telemetry` conservan `#![forbid(unsafe_code)]` individualmente.
// `worker` encapsula exclusivamente `WaitForSingleObject` / `WaitForMultipleObjects` en `win_wait`.

pub mod params_sync;
pub mod pipeline;
pub mod telemetry;
pub mod worker;

pub use params_sync::{dsp_param_triple_buffer, ParamReader, ParamWriter};
pub use pipeline::{
    DiscontinuityWaitReason, PipelineBuildError, ProcessBlockOutcome, ProcessingPipeline,
    ProcessingPipelineConfig, DEFAULT_DISCARD_CHUNK_FRAMES, DEFAULT_DISCONTINUITY_FADE_FRAMES,
};
pub use telemetry::{
    processor_telemetry_channel, PipelineErrorCode, PipelineState, ProcessorBlockSample,
    ProcessorTelemetryReader, ProcessorTelemetrySnapshot, ProcessorTelemetryWriter,
};
#[cfg(windows)]
pub use worker::DataReadyNotifier;
pub use worker::{
    ProcessorWorkerConfig, ProcessorWorkerError, ProcessorWorkerState, RealtimeProcessorEngine,
    WorkerExitSummary, DEFAULT_MAX_BLOCKS_PER_WAKE, DEFAULT_WORKER_WAIT_TIMEOUT_MS,
};
