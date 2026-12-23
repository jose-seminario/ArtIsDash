use atomic_float::AtomicF64;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// Instantanea serializable de metricas de sincronizacion (sin interfaz grafica en 6B).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SyncTelemetrySnapshot {
    pub occupancy_ratio: f64,
    pub underruns: u64,
    pub overruns: u64,
    pub estimated_drift_ppm: f64,
    pub nominal_ratio: f64,
    pub corrected_ratio: f64,
    pub pi_correction_ppm: f64,
    pub blocks_processed: u64,
}

/// Telemetria atomica lock-free para el pipeline `rtrb + PI + ASRC`.
pub struct AtomicSyncTelemetry {
    occupancy_ratio: AtomicF64,
    underruns: AtomicU64,
    overruns: AtomicU64,
    estimated_drift_ppm: AtomicF64,
    nominal_ratio: AtomicF64,
    corrected_ratio: AtomicF64,
    pi_correction_ppm: AtomicF64,
    blocks_processed: AtomicU64,
}

impl AtomicSyncTelemetry {
    pub fn new(nominal_ratio: f64) -> Self {
        Self {
            occupancy_ratio: AtomicF64::new(0.0),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            estimated_drift_ppm: AtomicF64::new(0.0),
            nominal_ratio: AtomicF64::new(nominal_ratio),
            corrected_ratio: AtomicF64::new(nominal_ratio),
            pi_correction_ppm: AtomicF64::new(0.0),
            blocks_processed: AtomicU64::new(0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_block(
        &self,
        occupancy_ratio: f64,
        underruns: u64,
        overruns: u64,
        estimated_drift_ppm: f64,
        nominal_ratio: f64,
        corrected_ratio: f64,
        pi_correction_ppm: f64,
    ) {
        self.occupancy_ratio
            .store(occupancy_ratio, Ordering::Relaxed);
        self.underruns.store(underruns, Ordering::Relaxed);
        self.overruns.store(overruns, Ordering::Relaxed);
        self.estimated_drift_ppm
            .store(estimated_drift_ppm, Ordering::Relaxed);
        self.nominal_ratio.store(nominal_ratio, Ordering::Relaxed);
        self.corrected_ratio
            .store(corrected_ratio, Ordering::Relaxed);
        self.pi_correction_ppm
            .store(pi_correction_ppm, Ordering::Relaxed);
        self.blocks_processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> SyncTelemetrySnapshot {
        SyncTelemetrySnapshot {
            occupancy_ratio: self.occupancy_ratio.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            estimated_drift_ppm: self.estimated_drift_ppm.load(Ordering::Relaxed),
            nominal_ratio: self.nominal_ratio.load(Ordering::Relaxed),
            corrected_ratio: self.corrected_ratio.load(Ordering::Relaxed),
            pi_correction_ppm: self.pi_correction_ppm.load(Ordering::Relaxed),
            blocks_processed: self.blocks_processed.load(Ordering::Relaxed),
        }
    }
}
