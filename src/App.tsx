import { open, save } from "@tauri-apps/plugin-dialog";
import { useCallback, useEffect, useRef, useState } from "react";
import { EqCurve } from "./components/EqCurve";
import { audioApi } from "./services/api";
import type {
  AudioMetrics,
  DemoSignalKind,
  DspParams,
  EqBandParams,
  EqCurveResponse,
  FilterKind,
  OutputDeviceInfo,
  PlaybackStatus,
  StoragePaths,
  SystemDiagnosticsReport,
  WavComparisonReport,
  WavInfo,
  WavOutputFormat,
} from "./types/audio";

const BAND_LABELS = ["LOW", "MID", "HIGH"] as const;
const FILTER_KINDS: FilterKind[] = [
  "LowShelf",
  "Peak",
  "HighShelf",
  "LowPass",
  "HighPass",
];
const EXPORT_FORMATS: { value: WavOutputFormat; label: string }[] = [
  { value: "Pcm16", label: "PCM 16-bit" },
  { value: "Pcm24", label: "PCM 24-bit" },
  { value: "Float32", label: "Float 32-bit" },
];
const DEMO_SIGNALS: { value: DemoSignalKind; label: string }[] = [
  { value: "PinkNoise", label: "Ruido rosa (48 kHz)" },
  { value: "Sine1k", label: "Senoide 1 kHz (-6 dBFS)" },
  { value: "LogSweep", label: "Barrido 20 Hz–20 kHz" },
  { value: "InterSamplePeak", label: "Pico inter-muestra (fs/4)" },
];

const INITIAL_PARAMS: DspParams = {
  bypass: false,
  input_gain_db: 0,
  output_gain_db: 0,
  smoothing_ms: 10,
  eq_bands: [
    { enabled: true, kind: "LowShelf", freq_hz: 100, gain_db: 0, q: 0.707 },
    { enabled: true, kind: "Peak", freq_hz: 1000, gain_db: 0, q: 1.0 },
    { enabled: true, kind: "HighShelf", freq_hz: 6000, gain_db: 0, q: 0.707 },
  ],
  limiter: {
    enabled: true,
    ceiling_db: -1.0,
    attack_ms: 0.0,
    release_ms: 60.0,
    lookahead_ms: 1.5,
  },
};

function fmtDb(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "—";
  return `${v.toFixed(2)} dBFS`;
}

function fmtSecs(frames: number, sr: number): string {
  if (sr <= 0) return "0:00.0";
  const total = Math.max(0, frames / sr);
  const mins = Math.floor(total / 60);
  const secs = total % 60;
  return `${mins}:${secs.toFixed(1).padStart(4, "0")}`;
}

export default function App() {
  const [dspVersion, setDspVersion] = useState<string>("—");
  const [storage, setStorage] = useState<StoragePaths | null>(null);
  const [diagnostics, setDiagnostics] =
    useState<SystemDiagnosticsReport | null>(null);
  const [showDiagnostics, setShowDiagnostics] = useState(false);
  const [params, setParams] = useState<DspParams>(INITIAL_PARAMS);
  const [eqCurve, setEqCurve] = useState<EqCurveResponse | null>(null);
  const [wav, setWav] = useState<WavInfo | null>(null);
  const [comparison, setComparison] = useState<WavComparisonReport | null>(null);
  const [playback, setPlayback] = useState<PlaybackStatus | null>(null);
  const [devices, setDevices] = useState<OutputDeviceInfo[]>([]);
  const [selectedDevice, setSelectedDevice] = useState<string>("");
  const [exportFormat, setExportFormat] = useState<WavOutputFormat>("Pcm24");
  const [demoKind, setDemoKind] = useState<DemoSignalKind>("PinkNoise");
  const [isProcessing, setIsProcessing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const curveReqId = useRef(0);

  const refreshCurve = useCallback(async (next: DspParams, sr?: number) => {
    const id = ++curveReqId.current;
    try {
      const result = await audioApi.computeEqCurve(next, sr, 96);
      if (id === curveReqId.current) {
        setEqCurve(result);
      }
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const refreshDiagnostics = useCallback(async () => {
    try {
      const diag = await audioApi.getSystemDiagnostics();
      setDiagnostics(diag);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const syncInitial = useCallback(async () => {
    try {
      const [status, devList, diag] = await Promise.all([
        audioApi.getEngineStatus(),
        audioApi.listOutputDevices(),
        audioApi.getSystemDiagnostics(),
      ]);
      setDspVersion(status.dsp_version);
      setStorage(status.storage);
      setDiagnostics(diag);
      setParams(status.params);
      setWav(status.wav);
      setComparison(status.last_comparison);
      setPlayback(status.playback);
      setDevices(devList);
      const def = devList.find((d) => d.is_default) ?? devList[0];
      if (def) setSelectedDevice(def.name);
      await refreshCurve(status.params, status.wav?.sample_rate);
    } catch (e) {
      setError(String(e));
    }
  }, [refreshCurve]);

  useEffect(() => {
    void syncInitial();
  }, [syncInitial]);

  // Sondeo ligero del estado de reproduccion real solo mientras esta activo o cargado.
  useEffect(() => {
    if (!wav) return;
    const timer = window.setInterval(async () => {
      try {
        const pb = await audioApi.getPlaybackStatus();
        setPlayback(pb);
      } catch {
        // Silencio controlado; errores criticos se reportan en comandos directos.
      }
    }, 150);
    return () => window.clearInterval(timer);
  }, [wav]);

  const applyParams = useCallback(
    async (next: DspParams) => {
      setParams(next);
      try {
        const sanitized = await audioApi.updateDspParams(next);
        setParams(sanitized);
        await refreshCurve(sanitized, wav?.sample_rate);
      } catch (e) {
        setError(String(e));
      }
    },
    [refreshCurve, wav?.sample_rate]
  );

  const handleOpenWav = async () => {
    setError(null);
    setNotice(null);
    try {
      const selected = await open({
        multiple: false,
        directory: false,
        filters: [{ name: "Audio WAV", extensions: ["wav", "WAV"] }],
      });
      if (!selected || Array.isArray(selected)) return;
      const info = await audioApi.loadWav(selected);
      setWav(info);
      setComparison(null);
      setPlayback(await audioApi.getPlaybackStatus());
      await refreshCurve(params, info.sample_rate);
      setNotice(`WAV cargado: ${info.label}`);
    } catch (e) {
      setError(String(e));
    }
  };

  const handleLoadDemo = async () => {
    setError(null);
    setNotice(null);
    try {
      const info = await audioApi.loadDemoSignal(demoKind, 48000, 2, 3.0);
      setWav(info);
      setComparison(null);
      setPlayback(await audioApi.getPlaybackStatus());
      await refreshCurve(params, info.sample_rate);
      setNotice(`Senal determinista generada por Rust: ${info.label}`);
    } catch (e) {
      setError(String(e));
    }
  };

  const handleProcess = async () => {
    if (!wav || isProcessing) return;
    setError(null);
    setNotice(null);
    setIsProcessing(true);
    try {
      const report = await audioApi.processLoadedWav(params, exportFormat);
      setComparison(report);
      setPlayback(await audioApi.getPlaybackStatus());
      setNotice(
        report.bypassed
          ? "Procesado en modo BYPASS bit-exact (sin normalizacion)."
          : `Procesamiento completado (${report.frames} frames, GR max ${report.max_gain_reduction_db.toFixed(2)} dB).`
      );
    } catch (e) {
      setError(String(e));
    } finally {
      setIsProcessing(false);
    }
  };

  const handleExport = async () => {
    if (!comparison) return;
    setError(null);
    setNotice(null);
    try {
      const baseName = wav ? wav.label.replace(/\.wav$/i, "") : "artisdash";
      const target = await save({
        defaultPath: `${baseName}_processed.wav`,
        filters: [{ name: "Audio WAV", extensions: ["wav"] }],
      });
      if (!target) return;
      const result = await audioApi.exportProcessedWav(target, exportFormat);
      setNotice(
        `Exportado: ${result.output_path} (${result.format}, recortes codificacion: ${result.encoded_clipping_samples})`
      );
    } catch (e) {
      setError(String(e));
    }
  };

  const handleBypass = async () => {
    setError(null);
    try {
      const next = await audioApi.setBypass(!params.bypass);
      setParams(next);
      await refreshCurve(next, wav?.sample_rate);
    } catch (e) {
      setError(String(e));
    }
  };

  const handlePlayback = async (
    action: "Play" | "Pause" | "Stop" | "Seek",
    seekFrame?: number
  ) => {
    setError(null);
    try {
      const pb = await audioApi.playbackControl(
        action,
        seekFrame,
        selectedDevice || null
      );
      setPlayback(pb);
    } catch (e) {
      setError(String(e));
    }
  };

  const handleSwitchSource = async (source: "Original" | "Processed") => {
    setError(null);
    try {
      const pb = await audioApi.setPlaybackSource(source);
      setPlayback(pb);
    } catch (e) {
      setError(String(e));
    }
  };

  const updateBand = (index: number, patch: Partial<EqBandParams>) => {
    const nextBands = params.eq_bands.map((b, i) =>
      i === index ? { ...b, ...patch } : b
    ) as [EqBandParams, EqBandParams, EqBandParams];
    void applyParams({ ...params, eq_bands: nextBands });
  };

  const eqActive = params.eq_bands.some((b) => b.enabled);
  const toggleAllEq = () => {
    const target = !eqActive;
    const nextBands = params.eq_bands.map((b) => ({
      ...b,
      enabled: target,
    })) as [EqBandParams, EqBandParams, EqBandParams];
    void applyParams({ ...params, eq_bands: nextBands });
  };

  const resetEq = () => {
    void applyParams({
      ...params,
      eq_bands: INITIAL_PARAMS.eq_bands.map((b) => ({ ...b })) as [
        EqBandParams,
        EqBandParams,
        EqBandParams,
      ],
    });
  };

  const refreshDevices = async () => {
    try {
      const list = await audioApi.listOutputDevices();
      setDevices(list);
    } catch (e) {
      setError(String(e));
    }
  };

  const originalMetrics: AudioMetrics | null =
    comparison?.original ?? wav?.metrics ?? null;
  const processedMetrics: AudioMetrics | null = comparison?.processed ?? null;

  const statusText = isProcessing
    ? "PROCESSING"
    : playback?.state === "Playing"
      ? `PLAYING · ${playback.active_source.toUpperCase()}`
      : params.bypass
        ? "BYPASS"
        : wav
          ? "READY"
          : "IDLE";

  return (
    <div className="min-h-screen bg-obsidian text-[#ECEEF2]">
      {/* Header */}
      <header className="border-b border-edge bg-graphite/95 px-5 py-3">
        <div className="mx-auto flex max-w-7xl flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-8 w-8 items-center justify-center rounded border border-edge bg-panel">
              <svg viewBox="0 0 24 24" className="h-5 w-5" aria-hidden="true">
                <rect x="4" y="10" width="3.5" height="9" fill="#ECEEF2" />
                <rect x="10.25" y="4" width="3.5" height="15" fill="#E11D2E" />
                <rect x="16.5" y="8" width="3.5" height="11" fill="#ECEEF2" />
              </svg>
            </div>
            <div>
              <h1 className="text-base font-semibold tracking-tight">
                ArtIsDash
              </h1>
              <p className="text-[11px] uppercase tracking-wider text-muted">
                DSP Engine v{dspVersion} · Offline WAV MVP
              </p>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2 text-[11px] font-mono">
            {storage ? (
              <span className="rounded border border-edge bg-panel px-2.5 py-1 text-[#CBD2DF]">
                {storage.mode.toUpperCase()}
              </span>
            ) : null}
            <button
              onClick={() => setShowDiagnostics((v) => !v)}
              className="rounded border border-edge bg-panel px-2.5 py-1 text-muted hover:text-[#ECEEF2]"
            >
              Diagnostico
              {diagnostics &&
              diagnostics.checks.some((c) => c.status !== "Ok")
                ? " (!)"
                : ""}
            </button>
            <span className="rounded border border-edge bg-panel px-2.5 py-1 text-muted">
              SIN CAPTURA WASAPI EN VIVO (ETAPA 6)
            </span>
            <span
              className={`rounded border px-2.5 py-1 ${
                isProcessing
                  ? "border-accent bg-accent/20 text-[#FF8A94]"
                  : playback?.state === "Playing"
                    ? "border-emerald-600/60 bg-emerald-950/60 text-emerald-300"
                    : "border-edge bg-panel text-[#ECEEF2]"
              }`}
            >
              {statusText}
            </span>
          </div>
        </div>
      </header>

      <main className="mx-auto grid max-w-7xl gap-4 p-5">
        {/* Alertas reales */}
        {error ? (
          <div className="rounded-lg border border-accent/70 bg-accent/15 px-4 py-2.5 text-sm text-[#FFB4BA]">
            <span className="font-semibold">Error:</span> {error}
          </div>
        ) : null}
        {notice ? (
          <div className="rounded-lg border border-edge bg-panel px-4 py-2 text-xs text-[#CBD2DF]">
            {notice}
          </div>
        ) : null}

        {showDiagnostics && diagnostics ? (
          <section className="rounded-xl border border-edge bg-graphite p-4">
            <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
              <div>
                <h2 className="text-xs font-semibold uppercase tracking-widest text-muted">
                  Diagnostico del Sistema (solo lectura)
                </h2>
                <p className="font-mono text-[11px] text-muted">
                  Modo: {diagnostics.storage_mode} · {diagnostics.os} (
                  {diagnostics.arch})
                </p>
              </div>
              <button
                onClick={() => void refreshDiagnostics()}
                className="rounded border border-edge bg-panel px-3 py-1.5 text-xs hover:border-accent"
              >
                Volver a comprobar
              </button>
            </div>
            <div className="grid gap-2 md:grid-cols-2">
              {diagnostics.checks.map((chk) => (
                <div
                  key={chk.id}
                  className="rounded-lg border border-edge bg-obsidian/70 p-3 text-xs"
                >
                  <div className="mb-1 flex items-center justify-between gap-2">
                    <span className="font-medium text-[#ECEEF2]">
                      {chk.label}
                    </span>
                    <span
                      className={`font-mono text-[10px] uppercase ${
                        chk.status === "Ok"
                          ? "text-emerald-400"
                          : chk.status === "Warning"
                            ? "text-amber-300"
                            : "text-[#FF8A94]"
                      }`}
                    >
                      {chk.status}
                    </span>
                  </div>
                  <p className="text-[#9BA3B4]">{chk.detail}</p>
                  {chk.official_url ? (
                    <a
                      href={chk.official_url}
                      target="_blank"
                      rel="noreferrer"
                      className="mt-1 inline-block font-mono text-[11px] text-[#FF8A94] underline hover:text-accent-hover"
                    >
                      Enlace oficial
                    </a>
                  ) : null}
                </div>
              ))}
            </div>
          </section>
        ) : null}

        {/* A. Panel de procesamiento y reproduccion */}
        <section className="rounded-xl border border-edge bg-graphite p-4">
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <h2 className="text-xs font-semibold uppercase tracking-widest text-muted">
              A. Archivo WAV y Reproduccion (CPAL)
            </h2>
            <div className="flex flex-wrap items-center gap-2">
              <select
                value={demoKind}
                onChange={(e) => setDemoKind(e.target.value as DemoSignalKind)}
                className="rounded border border-edge bg-panel px-2 py-1.5 text-xs text-[#ECEEF2] outline-none"
                aria-label="Senal de prueba determinista"
              >
                {DEMO_SIGNALS.map((d) => (
                  <option key={d.value} value={d.value}>
                    {d.label}
                  </option>
                ))}
              </select>
              <button
                onClick={() => void handleLoadDemo()}
                className="rounded border border-edge bg-panel px-3 py-1.5 text-xs hover:border-muted/60"
              >
                Generar prueba
              </button>
              <button
                onClick={() => void handleOpenWav()}
                className="rounded border border-edge bg-[#222631] px-3 py-1.5 text-xs font-medium hover:border-accent"
              >
                Abrir WAV
              </button>
            </div>
          </div>

          <div className="grid gap-4 lg:grid-cols-[1.2fr_1fr]">
            {/* Metadata & Device */}
            <div className="space-y-3 rounded-lg border border-edge bg-obsidian/70 p-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="min-w-0">
                  <div className="truncate text-sm font-medium">
                    {wav ? wav.label : "Ningun archivo WAV cargado"}
                  </div>
                  <div className="font-mono text-[11px] text-muted tabular-nums">
                    {wav
                      ? `${wav.sample_rate} Hz · ${wav.channels} ch · ${wav.format} · ${wav.frames} frames (${wav.duration_secs.toFixed(2)} s)`
                      : "Carga un archivo WAV (PCM16 / PCM24 / Float32) o genera una senal determinista."}
                  </div>
                </div>
              </div>

              <div className="flex flex-wrap items-center gap-2">
                <label className="text-[11px] uppercase tracking-wider text-muted">
                  Salida CPAL
                </label>
                <select
                  value={selectedDevice}
                  onChange={(e) => setSelectedDevice(e.target.value)}
                  className="min-w-0 flex-1 rounded border border-edge bg-panel px-2.5 py-1.5 text-xs text-[#ECEEF2] outline-none"
                >
                  {devices.length === 0 ? (
                    <option value="">Sin dispositivos detectados</option>
                  ) : (
                    devices.map((d) => (
                      <option key={d.name} value={d.name}>
                        {d.name}
                        {d.is_default ? " (predeterminado)" : ""} ·{" "}
                        {d.default_sample_rate} Hz / {d.default_channels} ch /{" "}
                        {d.default_format}
                      </option>
                    ))
                  )}
                </select>
                <button
                  onClick={() => void refreshDevices()}
                  className="rounded border border-edge bg-panel px-2.5 py-1.5 text-xs text-muted hover:text-[#ECEEF2]"
                >
                  Refrescar
                </button>
              </div>

              {playback?.conversion ? (
                <div className="rounded border border-edge bg-panel/70 px-2.5 py-1.5 font-mono text-[11px] text-[#CBD2DF]">
                  Salida real: {playback.conversion.device_sample_rate} Hz ·{" "}
                  {playback.conversion.device_channels} ch ·{" "}
                  {playback.conversion.device_sample_format} · canales:{" "}
                  <span className="text-[#ECEEF2]">
                    {playback.conversion.channel_mode}
                  </span>
                  {playback.conversion.resampling_active ? (
                    <span className="ml-2 text-amber-300">
                      [Resampling lineal{" "}
                      {playback.conversion.source_sample_rate}→
                      {playback.conversion.device_sample_rate} Hz]
                    </span>
                  ) : (
                    <span className="ml-2 text-emerald-400">
                      [Sin resampling]
                    </span>
                  )}
                </div>
              ) : null}
            </div>

            {/* Transport + A/B + Process/Export */}
            <div className="flex flex-col justify-between gap-3 rounded-lg border border-edge bg-obsidian/70 p-3">
              {/* Seek */}
              <div className="space-y-1">
                <input
                  type="range"
                  min={0}
                  max={Math.max(1, wav?.frames ?? 1)}
                  value={Math.min(
                    playback?.position_frames ?? 0,
                    wav?.frames ?? 0
                  )}
                  disabled={!wav}
                  onChange={(e) =>
                    void handlePlayback("Seek", Number(e.target.value))
                  }
                  className="w-full"
                  aria-label="Posicion de reproduccion"
                />
                <div className="flex justify-between font-mono text-[11px] text-muted tabular-nums">
                  <span>
                    {fmtSecs(playback?.position_frames ?? 0, wav?.sample_rate ?? 0)}
                  </span>
                  <span>
                    {fmtSecs(wav?.frames ?? 0, wav?.sample_rate ?? 0)}
                  </span>
                </div>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-1.5">
                  <button
                    disabled={!wav}
                    onClick={() => void handlePlayback("Play")}
                    className="rounded border border-edge bg-panel px-3 py-1.5 text-xs font-medium hover:border-emerald-500 disabled:opacity-40"
                  >
                    Play
                  </button>
                  <button
                    disabled={!wav}
                    onClick={() => void handlePlayback("Pause")}
                    className="rounded border border-edge bg-panel px-3 py-1.5 text-xs hover:border-muted disabled:opacity-40"
                  >
                    Pause
                  </button>
                  <button
                    disabled={!wav}
                    onClick={() => void handlePlayback("Stop")}
                    className="rounded border border-edge bg-panel px-3 py-1.5 text-xs hover:border-muted disabled:opacity-40"
                  >
                    Stop
                  </button>
                </div>

                {/* A/B playback switch */}
                <div className="flex overflow-hidden rounded border border-edge">
                  <button
                    disabled={!wav}
                    onClick={() => void handleSwitchSource("Original")}
                    className={`px-3 py-1.5 text-xs font-medium transition ${
                      playback?.active_source === "Original" || !playback
                        ? "bg-[#2A2F3D] text-[#ECEEF2]"
                        : "bg-panel text-muted hover:text-[#ECEEF2]"
                    } disabled:opacity-40`}
                  >
                    A · Original
                  </button>
                  <button
                    disabled={!comparison}
                    onClick={() => void handleSwitchSource("Processed")}
                    className={`px-3 py-1.5 text-xs font-medium transition ${
                      playback?.active_source === "Processed"
                        ? "bg-accent text-white"
                        : "bg-panel text-muted hover:text-[#ECEEF2]"
                    } disabled:opacity-40`}
                  >
                    B · Processed
                  </button>
                </div>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2 border-t border-edge pt-2.5">
                <button
                  onClick={() => void handleBypass()}
                  className={`rounded border px-3 py-1.5 text-xs font-semibold tracking-wide transition ${
                    params.bypass
                      ? "border-accent bg-accent/20 text-[#FF8A94]"
                      : "border-edge bg-panel text-[#CBD2DF] hover:border-muted"
                  }`}
                >
                  Bypass: {params.bypass ? "ON (Bit-Exact)" : "OFF"}
                </button>

                <div className="flex flex-wrap items-center gap-2">
                  <select
                    value={exportFormat}
                    onChange={(e) =>
                      setExportFormat(e.target.value as WavOutputFormat)
                    }
                    className="rounded border border-edge bg-panel px-2 py-1.5 text-xs outline-none"
                    aria-label="Formato de exportacion WAV"
                  >
                    {EXPORT_FORMATS.map((f) => (
                      <option key={f.value} value={f.value}>
                        {f.label}
                      </option>
                    ))}
                  </select>
                  <button
                    disabled={!wav || isProcessing}
                    onClick={() => void handleProcess()}
                    className="rounded bg-accent px-3.5 py-1.5 text-xs font-semibold text-white transition hover:bg-accent-hover disabled:opacity-40"
                  >
                    {isProcessing ? "Procesando..." : "Procesar"}
                  </button>
                  <button
                    disabled={!comparison}
                    onClick={() => void handleExport()}
                    className="rounded border border-edge bg-panel px-3 py-1.5 text-xs font-medium hover:border-muted disabled:opacity-40"
                  >
                    Exportar
                  </button>
                </div>
              </div>
            </div>
          </div>
        </section>

        {/* B. Ecualizador */}
        <section className="rounded-xl border border-edge bg-graphite p-4">
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <h2 className="text-xs font-semibold uppercase tracking-widest text-muted">
              B. Ecualizador Parametrico (3 bandas)
            </h2>
            <div className="flex items-center gap-2">
              <button
                onClick={toggleAllEq}
                className={`rounded border px-2.5 py-1 text-xs ${
                  eqActive
                    ? "border-accent/70 bg-accent/15 text-[#FF8A94]"
                    : "border-edge bg-panel text-muted"
                }`}
              >
                EQ: {eqActive ? "ON" : "OFF"}
              </button>
              <button
                onClick={resetEq}
                className="rounded border border-edge bg-panel px-2.5 py-1 text-xs text-muted hover:text-[#ECEEF2]"
              >
                Reset
              </button>
            </div>
          </div>

          <EqCurve curve={eqCurve} bypassed={params.bypass} />

          <div className="mt-3 grid gap-3 md:grid-cols-3">
            {params.eq_bands.map((band, idx) => (
              <div
                key={BAND_LABELS[idx]}
                className="space-y-2.5 rounded-lg border border-edge bg-panel/70 p-3"
              >
                <div className="flex items-center justify-between gap-2">
                  <div className="flex items-center gap-2">
                    <button
                      onClick={() =>
                        updateBand(idx, { enabled: !band.enabled })
                      }
                      className={`h-2.5 w-2.5 rounded-full transition ${
                        band.enabled ? "bg-accent" : "bg-[#3A404F]"
                      }`}
                      aria-label={`Activar banda ${BAND_LABELS[idx]}`}
                    />
                    <span className="text-xs font-semibold tracking-wider">
                      {BAND_LABELS[idx]}
                    </span>
                  </div>
                  <select
                    value={band.kind}
                    onChange={(e) =>
                      updateBand(idx, { kind: e.target.value as FilterKind })
                    }
                    className="rounded border border-edge bg-obsidian px-2 py-1 text-[11px] outline-none"
                  >
                    {FILTER_KINDS.map((k) => (
                      <option key={k} value={k}>
                        {k}
                      </option>
                    ))}
                  </select>
                </div>

                <ControlSlider
                  label="Frecuencia"
                  value={band.freq_hz}
                  min={20}
                  max={18000}
                  step={1}
                  display={`${Math.round(band.freq_hz)} Hz`}
                  onChange={(v) => updateBand(idx, { freq_hz: v })}
                />
                <ControlSlider
                  label="Ganancia"
                  value={band.gain_db}
                  min={-18}
                  max={18}
                  step={0.1}
                  disabled={band.kind === "LowPass" || band.kind === "HighPass"}
                  display={`${band.gain_db > 0 ? "+" : ""}${band.gain_db.toFixed(1)} dB`}
                  onChange={(v) => updateBand(idx, { gain_db: v })}
                />
                <ControlSlider
                  label="Q"
                  value={band.q}
                  min={0.2}
                  max={12}
                  step={0.05}
                  display={band.q.toFixed(2)}
                  onChange={(v) => updateBand(idx, { q: v })}
                />
              </div>
            ))}
          </div>
        </section>

        {/* C + D: Dinamica y Medidores */}
        <div className="grid gap-4 lg:grid-cols-2">
          {/* C. Dinamica */}
          <section className="rounded-xl border border-edge bg-graphite p-4">
            <div className="mb-3 flex items-center justify-between">
              <h2 className="text-xs font-semibold uppercase tracking-widest text-muted">
                C. Dinamica y Limitador
              </h2>
              <button
                onClick={() =>
                  void applyParams({
                    ...params,
                    limiter: {
                      ...params.limiter,
                      enabled: !params.limiter.enabled,
                    },
                  })
                }
                className={`rounded border px-2.5 py-1 text-xs ${
                  params.limiter.enabled
                    ? "border-accent/70 bg-accent/15 text-[#FF8A94]"
                    : "border-edge bg-panel text-muted"
                }`}
              >
                Limiter: {params.limiter.enabled ? "ON" : "OFF"}
              </button>
            </div>

            <div className="grid gap-3 sm:grid-cols-2">
              <ControlSlider
                label="Input Gain"
                value={params.input_gain_db}
                min={-24}
                max={24}
                step={0.5}
                display={`${params.input_gain_db > 0 ? "+" : ""}${params.input_gain_db.toFixed(1)} dB`}
                onChange={(v) => void applyParams({ ...params, input_gain_db: v })}
              />
              <ControlSlider
                label="Output Gain"
                value={params.output_gain_db}
                min={-24}
                max={24}
                step={0.5}
                display={`${params.output_gain_db > 0 ? "+" : ""}${params.output_gain_db.toFixed(1)} dB`}
                onChange={(v) =>
                  void applyParams({ ...params, output_gain_db: v })
                }
              />
              <ControlSlider
                label="Ceiling"
                value={params.limiter.ceiling_db}
                min={-24}
                max={0}
                step={0.1}
                disabled={!params.limiter.enabled}
                display={`${params.limiter.ceiling_db.toFixed(1)} dBFS`}
                onChange={(v) =>
                  void applyParams({
                    ...params,
                    limiter: { ...params.limiter, ceiling_db: v },
                  })
                }
              />
              <ControlSlider
                label="Attack"
                value={params.limiter.attack_ms}
                min={0}
                max={25}
                step={0.5}
                disabled={!params.limiter.enabled}
                display={`${params.limiter.attack_ms.toFixed(1)} ms`}
                onChange={(v) =>
                  void applyParams({
                    ...params,
                    limiter: { ...params.limiter, attack_ms: v },
                  })
                }
              />
              <ControlSlider
                label="Release"
                value={params.limiter.release_ms}
                min={5}
                max={500}
                step={5}
                disabled={!params.limiter.enabled}
                display={`${params.limiter.release_ms.toFixed(0)} ms`}
                onChange={(v) =>
                  void applyParams({
                    ...params,
                    limiter: { ...params.limiter, release_ms: v },
                  })
                }
              />
              <ControlSlider
                label="Lookahead"
                value={params.limiter.lookahead_ms}
                min={0}
                max={10}
                step={0.5}
                disabled={!params.limiter.enabled}
                display={`${params.limiter.lookahead_ms.toFixed(1)} ms`}
                onChange={(v) =>
                  void applyParams({
                    ...params,
                    limiter: { ...params.limiter, lookahead_ms: v },
                  })
                }
              />
            </div>

            {/* Real Gain Reduction readout */}
            <div className="mt-4 rounded-lg border border-edge bg-obsidian/80 p-3">
              <div className="mb-1.5 flex items-center justify-between text-[11px] uppercase tracking-wider">
                <span className="text-muted">Gain Reduction Max (real)</span>
                <span className="font-mono text-[#ECEEF2] tabular-nums">
                  {comparison
                    ? `-${comparison.max_gain_reduction_db.toFixed(2)} dB`
                    : "—"}
                </span>
              </div>
              <div className="h-2 w-full overflow-hidden rounded bg-[#1E222B]">
                <div
                  className="h-full bg-accent transition-all duration-150"
                  style={{
                    width: `${
                      comparison
                        ? Math.min(100, (comparison.max_gain_reduction_db / 24) * 100)
                        : 0
                    }%`,
                  }}
                />
              </div>
            </div>
          </section>

          {/* D. Medidores reales */}
          <section className="rounded-xl border border-edge bg-graphite p-4">
            <div className="mb-3 flex items-center justify-between">
              <h2 className="text-xs font-semibold uppercase tracking-widest text-muted">
                D. Medidores Reales (Original vs. Processed)
              </h2>
              <span className="font-mono text-[11px] text-muted">
                Sin normalizacion automatica
              </span>
            </div>

            <div className="overflow-hidden rounded-lg border border-edge bg-obsidian/80">
              <table className="w-full text-left text-xs">
                <thead className="border-b border-edge bg-panel text-[11px] uppercase tracking-wider text-muted">
                  <tr>
                    <th className="px-3 py-2 font-medium">Metrica</th>
                    <th className="px-3 py-2 text-right font-medium">
                      Original
                    </th>
                    <th className="px-3 py-2 text-right font-medium">
                      Processed
                    </th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-edge/70 font-mono tabular-nums">
                  <MetricRow
                    label="Sample Peak"
                    a={fmtDb(originalMetrics?.sample_peak_db)}
                    b={fmtDb(processedMetrics?.sample_peak_db)}
                  />
                  <MetricRow
                    label="True Peak (est. 4x FIR)"
                    a={fmtDb(originalMetrics?.true_peak_db)}
                    b={fmtDb(processedMetrics?.true_peak_db)}
                  />
                  <MetricRow
                    label="RMS"
                    a={fmtDb(originalMetrics?.rms_db)}
                    b={fmtDb(processedMetrics?.rms_db)}
                  />
                  <MetricRow
                    label="Clipping (|x| >= 1.0)"
                    a={
                      originalMetrics
                        ? String(originalMetrics.clipping_samples)
                        : "—"
                    }
                    b={
                      processedMetrics
                        ? String(processedMetrics.clipping_samples)
                        : "—"
                    }
                    warn={
                      (processedMetrics?.clipping_samples ?? 0) > 0
                    }
                  />
                  <MetricRow
                    label="No finitas (NaN / Inf)"
                    a={
                      originalMetrics
                        ? String(originalMetrics.non_finite_samples)
                        : "—"
                    }
                    b={
                      processedMetrics
                        ? String(processedMetrics.non_finite_samples)
                        : "—"
                    }
                    warn={
                      (processedMetrics?.non_finite_samples ?? 0) > 0
                    }
                  />
                  <MetricRow
                    label="Recortes al codificar"
                    a="—"
                    b={
                      comparison
                        ? String(comparison.encoded_clipping_samples)
                        : "—"
                    }
                    warn={(comparison?.encoded_clipping_samples ?? 0) > 0}
                  />
                </tbody>
              </table>
            </div>

            {playback && (playback.stream_errors > 0 || playback.contention_silences > 0) ? (
              <div className="mt-2 font-mono text-[11px] text-amber-300">
                Alertas CPAL: errores={playback.stream_errors} · contencion=
                {playback.contention_silences}
              </div>
            ) : null}
          </section>
        </div>
      </main>
    </div>
  );
}

interface ControlSliderProps {
  label: string;
  value: number;
  min: number;
  max: number;
  step: number;
  display: string;
  disabled?: boolean;
  onChange: (v: number) => void;
}

function ControlSlider({
  label,
  value,
  min,
  max,
  step,
  display,
  disabled,
  onChange,
}: ControlSliderProps) {
  return (
    <div className={disabled ? "opacity-45" : ""}>
      <div className="mb-1 flex items-center justify-between text-[11px]">
        <span className="text-muted">{label}</span>
        <span className="font-mono text-[#ECEEF2] tabular-nums">{display}</span>
      </div>
      <input
        type="range"
        min={min}
        max={max}
        step={step}
        value={value}
        disabled={disabled}
        onChange={(e) => onChange(Number(e.target.value))}
        className="w-full"
      />
    </div>
  );
}

interface MetricRowProps {
  label: string;
  a: string;
  b: string;
  warn?: boolean;
}

function MetricRow({ label, a, b, warn }: MetricRowProps) {
  return (
    <tr>
      <td className="px-3 py-2 font-sans text-[#CBD2DF]">{label}</td>
      <td className="px-3 py-2 text-right text-[#CBD2DF]">{a}</td>
      <td
        className={`px-3 py-2 text-right ${
          warn ? "font-semibold text-[#FF8A94]" : "text-[#ECEEF2]"
        }`}
      >
        {b}
      </td>
    </tr>
  );
}
