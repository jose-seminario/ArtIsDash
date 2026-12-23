import { invoke } from "@tauri-apps/api/core";
import type {
  DemoSignalKind,
  DspParams,
  EngineStatus,
  EqCurveResponse,
  ExportResult,
  OutputDeviceInfo,
  PlaybackAction,
  PlaybackSource,
  PlaybackStatus,
  SystemDiagnosticsReport,
  WavComparisonReport,
  WavInfo,
  WavOutputFormat,
} from "../types/audio";

export const audioApi = {
  getEngineStatus: () => invoke<EngineStatus>("get_engine_status"),

  getSystemDiagnostics: () =>
    invoke<SystemDiagnosticsReport>("get_system_diagnostics"),

  listOutputDevices: () => invoke<OutputDeviceInfo[]>("list_output_devices"),

  loadWav: (path: string) => invoke<WavInfo>("load_wav", { path }),

  loadDemoSignal: (
    kind: DemoSignalKind,
    sampleRate: number,
    channels: number,
    durationSecs: number
  ) =>
    invoke<WavInfo>("load_demo_signal", {
      kind,
      sampleRate,
      channels,
      durationSecs,
    }),

  updateDspParams: (params: DspParams) =>
    invoke<DspParams>("update_dsp_params", { params }),

  setBypass: (bypass: boolean) => invoke<DspParams>("set_bypass", { bypass }),

  computeEqCurve: (params: DspParams, sampleRate?: number, points = 96) =>
    invoke<EqCurveResponse>("compute_eq_curve", {
      params,
      sampleRate: sampleRate ?? null,
      points,
    }),

  processLoadedWav: (params?: DspParams, outputFormat?: WavOutputFormat) =>
    invoke<WavComparisonReport>("process_loaded_wav", {
      params: params ?? null,
      outputFormat: outputFormat ?? null,
    }),

  exportProcessedWav: (outputPath: string, outputFormat: WavOutputFormat) =>
    invoke<ExportResult>("export_processed_wav", {
      outputPath,
      outputFormat,
    }),

  setPlaybackSource: (source: PlaybackSource) =>
    invoke<PlaybackStatus>("set_playback_source", { source }),

  playbackControl: (
    action: PlaybackAction,
    seekFrame?: number,
    deviceName?: string | null
  ) =>
    invoke<PlaybackStatus>("playback_control", {
      action,
      seekFrame: seekFrame ?? null,
      deviceName: deviceName ?? null,
    }),

  getPlaybackStatus: () => invoke<PlaybackStatus>("get_playback_status"),
};
