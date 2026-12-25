#![forbid(unsafe_code)]

pub mod params_sync;
pub mod pipeline;
pub mod telemetry;

pub use params_sync::{dsp_param_triple_buffer, ParamReader, ParamWriter};
pub use pipeline::{
    PipelineBuildError, ProcessBlockOutcome, ProcessingPipeline, ProcessingPipelineConfig,
    DEFAULT_DISCARD_CHUNK_FRAMES, DEFAULT_DISCONTINUITY_FADE_FRAMES,
};
pub use telemetry::{
    processor_telemetry_channel, PipelineErrorCode, PipelineState, ProcessorBlockSample,
    ProcessorTelemetryReader, ProcessorTelemetrySnapshot, ProcessorTelemetryWriter,
};
