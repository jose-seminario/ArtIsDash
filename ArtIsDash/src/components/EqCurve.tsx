import type { EqCurveResponse } from "../types/audio";

interface EqCurveProps {
  curve: EqCurveResponse | null;
  bypassed: boolean;
}

const WIDTH = 720;
const HEIGHT = 180;
const PAD_L = 42;
const PAD_R = 16;
const PAD_T = 14;
const PAD_B = 26;
const DB_MIN = -18;
const DB_MAX = 18;
const FREQ_TICKS = [20, 50, 100, 250, 500, 1000, 2000, 5000, 10000, 20000];
const DB_TICKS = [-18, -12, -6, 0, 6, 12, 18];

function mapX(freq: number, minF: number, maxF: number): number {
  const t = (Math.log(freq) - Math.log(minF)) / (Math.log(maxF) - Math.log(minF));
  return PAD_L + Math.max(0, Math.min(1, t)) * (WIDTH - PAD_L - PAD_R);
}

function mapY(db: number): number {
  const clamped = Math.max(DB_MIN, Math.min(DB_MAX, db));
  const t = (clamped - DB_MIN) / (DB_MAX - DB_MIN);
  return HEIGHT - PAD_B - t * (HEIGHT - PAD_T - PAD_B);
}

function buildPath(freqs: number[], values: number[]): string {
  if (freqs.length === 0 || values.length === 0) return "";
  const minF = freqs[0];
  const maxF = freqs[freqs.length - 1];
  return freqs
    .map((f, i) => {
      const x = mapX(f, minF, maxF).toFixed(2);
      const y = mapY(values[i] ?? 0).toFixed(2);
      return `${i === 0 ? "M" : "L"}${x},${y}`;
    })
    .join(" ");
}

function formatFreq(freq: number): string {
  return freq >= 1000 ? `${freq / 1000}k` : `${freq}`;
}

export function EqCurve({ curve, bypassed }: EqCurveProps) {
  const minF = curve && curve.freqs_hz.length > 0 ? curve.freqs_hz[0] : 20;
  const maxF =
    curve && curve.freqs_hz.length > 0
      ? curve.freqs_hz[curve.freqs_hz.length - 1]
      : 20000;
  const totalPath = curve ? buildPath(curve.freqs_hz, curve.total_db) : "";
  const zeroY = mapY(0);

  return (
    <div className="rounded-lg border border-edge bg-obsidian/90 p-3">
      <div className="mb-2 flex items-center justify-between text-[11px] uppercase tracking-wider text-muted">
        <span>Respuesta de frecuencia calculada por artisdash-dsp</span>
        <span className="font-mono tabular-nums">
          {curve ? `${curve.sample_rate} Hz` : "Sin datos"}
          {bypassed ? " · BYPASS" : ""}
        </span>
      </div>
      <svg
        viewBox={`0 0 ${WIDTH} ${HEIGHT}`}
        className="h-44 w-full select-none"
        role="img"
        aria-label="Curva de respuesta en frecuencia del ecualizador"
      >
        {/* Grid vertical (frecuencias) */}
        {FREQ_TICKS.filter((f) => f >= minF && f <= maxF).map((f) => {
          const x = mapX(f, minF, maxF);
          return (
            <g key={f}>
              <line
                x1={x}
                y1={PAD_T}
                x2={x}
                y2={HEIGHT - PAD_B}
                stroke="#1E222B"
                strokeWidth={1}
              />
              <text
                x={x}
                y={HEIGHT - 8}
                fill="#737B8C"
                fontSize={10}
                textAnchor="middle"
                className="font-mono"
              >
                {formatFreq(f)}
              </text>
            </g>
          );
        })}

        {/* Grid horizontal (dB) */}
        {DB_TICKS.map((db) => {
          const y = mapY(db);
          return (
            <g key={db}>
              <line
                x1={PAD_L}
                y1={y}
                x2={WIDTH - PAD_R}
                y2={y}
                stroke={db === 0 ? "#363B48" : "#1E222B"}
                strokeWidth={db === 0 ? 1.25 : 1}
              />
              <text
                x={PAD_L - 8}
                y={y + 3}
                fill="#737B8C"
                fontSize={10}
                textAnchor="end"
                className="font-mono"
              >
                {db > 0 ? `+${db}` : db}
              </text>
            </g>
          );
        })}

        {/* Curvas individuales sutiles */}
        {curve && !bypassed
          ? curve.band_db.map((bandVals, idx) => (
              <path
                key={idx}
                d={buildPath(curve.freqs_hz, bandVals)}
                fill="none"
                stroke={["#64748B", "#94A3B8", "#64748B"][idx]}
                strokeWidth={1}
                strokeDasharray="3 3"
                opacity={0.55}
              />
            ))
          : null}

        {/* Curva total */}
        {totalPath ? (
          <path
            d={totalPath}
            fill="none"
            stroke={bypassed ? "#6B7280" : "#E11D2E"}
            strokeWidth={2.25}
          />
        ) : (
          <line
            x1={PAD_L}
            y1={zeroY}
            x2={WIDTH - PAD_R}
            y2={zeroY}
            stroke="#363B48"
            strokeWidth={1.5}
          />
        )}
      </svg>
    </div>
  );
}
