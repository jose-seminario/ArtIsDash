export type FilterKind =
  | "Peak"
  | "LowShelf"
  | "HighShelf"
  | "LowPass"
  | "HighPass";

export type WavOutputFormat = "Pcm16" | "Pcm24" | "Float32";

export type PlaybackSource = "Original" | "Processed";

export type PlaybackState = "Stopped" | "Playing" | "Paused";

export type PlaybackAction = "Play" | "Pause" | "Stop" | "Seek";

export type DemoSignalKind =
  | "Sine1k"
  | "PinkNoise"
  | "LogSweep"
  | "InterSamplePeak";

export interface EqBandParams {
  enabled: boolean;
  kind: FilterKind;
  freq_hz: number;
  gain_db: number;
  q: number;
}

export interface LimiterParams {
  enabled: boolean;
  ceiling_db: number;
  attack_ms: number;
  release_ms: number;
  lookahead_ms: number;
}

export interface DspParams {
  bypass: boolean;
  input_gain_db: number;
  output_gain_db: number;
  smoothing_ms: number;
  eq_bands: [EqBandParams, EqBandParams, EqBandParams];
  limiter: LimiterParams;
}

export interface AudioMetrics {
  frames: number;
  channels: number;
  sample_peak_lin: number;
  sample_peak_db: number;
  true_peak_lin: number;
  true_peak_db: number;
  rms_lin: number;
  rms_db: number;
  clipping_samples: number;
  non_finite_samples: number;
}

export interface WavInfo {
  label: string;
  path: string | null;
  sample_rate: number;
  channels: number;
  frames: number;
  duration_secs: number;
  format: WavOutputFormat;
  metrics: AudioMetrics;
}

export interface WavComparisonReport {
  sample_rate: number;
  channels: number;
  frames: number;
  input_format: WavOutputFormat;
  output_format: WavOutputFormat;
  bypassed: boolean;
  normalized_to_db: number | null;
  normalization_gain_db: number;
  original: AudioMetrics;
  processed: AudioMetrics;
  max_gain_reduction_db: number;
  encoded_clipping_samples: number;
}

export interface ConversionInfo {
  source_sample_rate: number;
  device_sample_rate: number;
  source_channels: number;
  device_channels: number;
  resampling_active: boolean;
  channel_mode: string;
  device_sample_format: string;
}

export interface OutputDeviceInfo {
  name: string;
  is_default: boolean;
  default_sample_rate: number;
  default_channels: number;
  default_format: string;
}

export interface PlaybackStatus {
  state: PlaybackState;
  active_source: PlaybackSource;
  position_frames: number;
  total_frames: number;
  sample_rate: number;
  channels: number;
  has_processed: boolean;
  device_name: string | null;
  conversion: ConversionInfo | null;
  stream_errors: number;
  contention_silences: number;
  end_reached: boolean;
}

export type StorageMode = "Portable" | "Installed";

export interface StoragePaths {
  mode: StorageMode;
  base_dir: string;
  data_dir: string;
  profiles_dir: string;
  webview_data_dir: string;
  exe_dir: string;
}

export type CheckStatus = "Ok" | "Warning" | "Missing";

export interface DiagnosticCheck {
  id: string;
  label: string;
  status: CheckStatus;
  detail: string;
  official_url: string | null;
}

export interface SystemDiagnosticsReport {
  os: string;
  arch: string;
  storage_mode: StorageMode;
  data_dir: string;
  profiles_dir: string;
  webview_data_dir: string;
  webview2_version: string | null;
  audio_output_count: number;
  default_audio_output: string | null;
  checks: DiagnosticCheck[];
}

export interface EngineStatus {
  dsp_version: string;
  processing_busy: boolean;
  storage: StoragePaths;
  wav: WavInfo | null;
  params: DspParams;
  last_comparison: WavComparisonReport | null;
  playback: PlaybackStatus;
}

export interface EqCurveResponse {
  sample_rate: number;
  freqs_hz: number[];
  total_db: number[];
  band_db: [number[], number[], number[]];
}

export interface ExportResult {
  output_path: string;
  format: WavOutputFormat;
  encoded_clipping_samples: number;
}
