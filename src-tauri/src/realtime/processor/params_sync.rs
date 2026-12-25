#![forbid(unsafe_code)]
//! Transporte lock-free de parametros DSP (`DspParams`) desde el plano de control
//! hacia el hilo de tiempo real mediante un Triple Buffer de tres slots `AtomicDspParams`.
//!
//! # Protocolo de propiedad y ausencia de carreras
//!
//! Los tres indices `{write_idx, middle_idx, read_idx}` forman en todo instante una
//! **biyeccion** (permutacion) de `{0, 1, 2}`:
//! - Estado inicial: `write_idx = 0`, `middle = 1` (`DIRTY_BIT = 0`), `read_idx = 2`.
//! - `ParamWriter::publish()` aplica la transposicion `(write_idx, middle_idx)`.
//! - `ParamReader::try_read()` aplica la transposicion `(read_idx, middle_idx)`.
//!
//! Por tanto, el escritor y el lector nunca acceden al mismo slot simultaneamente.
//! Ademas, al almacenar `[AtomicDspParams; 3]` (todos sus campos son atomicos y se
//! acceden via `&self`), no se requiere `UnsafeCell` ni `unsafe`.
//!
//! # Ordenes de memoria (justificacion formal)
//!
//! 1. **Writer -> Reader (sin snapshots parciales):**
//!    Las 24 escrituras `Relaxed` en `slots[w]` estan *sequenced-before*
//!    `middle.swap(w | DIRTY_BIT, AcqRel)`. Cuando `ParamReader::try_read()` ejecuta
//!    `middle.swap(r, AcqRel)` y obtiene `w | DIRTY_BIT`, la mitad `Release` del escritor
//!    *synchronizes-with* la mitad `Acquire` del lector; por transitividad, todas las
//!    escrituras en `slots[w]` *happen-before* las lecturas `Relaxed` en `slots[w]`.
//! 2. **Reader -> Writer (sin sobrescribir un slot en lectura):**
//!    Las lecturas previas en `slots[r]` estan *sequenced-before*
//!    `middle.swap(r, AcqRel)`. Cuando el escritor recupera `r` en un `swap(AcqRel)`
//!    posterior, la mitad `Release` del lector *synchronizes-with* la mitad `Acquire`
//!    del escritor antes de que este vuelva a escribir en `slots[r]`.
//! 3. **Fast-check `Relaxed` del lector:**
//!    `middle.load(Ordering::Relaxed)` solo decide si omitir el `swap` (evitando
//!    operaciones RMW e invalidacion de linea de cache cuando no hay cambios). Un
//!    `load(Relaxed)` puede posponer momentaneamente la observacion de una publicacion,
//!    pero nunca expone un slot parcialmente escrito ni invalida la sincronizacion
//!    `AcqRel` cuando se consume.
//!
//! # Propiedad logica y limites
//!
//! - `ParamWriter` no implementa `Clone` y exige `&mut self`: debe tener un unico
//!   propietario logico. Si varios hilos de control (UI/IPC) necesitan publicar,
//!   deben serializar exclusivamente el escritor mediante `Mutex<ParamWriter>` fuera
//!   del hilo realtime.
//! - `ParamReader` no implementa `Clone` y exige `&mut self` en `try_read()`: se
//!   mueve al futuro worker realtime (Pasos 6 y 7) y nunca adquiere `Mutex` ni `RwLock`.
//! - Este modulo **no** afirma garantias *wait-free* ni cotas temporales no medidas.
//! - `publish()`, `try_read()` y `current()` no clonan `Arc` ni realizan asignaciones
//!   dinamicas.
//! - Este modulo es un transporte fiel sin conocer `sample_rate`: la sanitizacion de
//!   rangos, `RT_MIN_SMOOTHING_MS` y el bloqueo de `fixed_lookahead_frames` se realizan
//!   en `DspEngine::set_params_rt()` en el lado realtime.

use artisdash_dsp::{AtomicDspParams, DspParams};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

const INDEX_MASK: u8 = 0b0000_0011;
const DIRTY_BIT: u8 = 0b1000_0000;
const SLOT_COUNT: usize = 3;

struct SharedParamSlots {
    slots: [AtomicDspParams; SLOT_COUNT],
    middle: AtomicU8,
}

/// Extremo escritor exclusivo del Triple Buffer (plano de control).
///
/// No implementa `Clone`; si multiples hilos de control necesitan publicar, deben
/// serializar exclusivamente el acceso a `ParamWriter` (por ejemplo con
/// `Mutex<ParamWriter>`) fuera del hilo de audio en tiempo real.
pub struct ParamWriter {
    shared: Arc<SharedParamSlots>,
    write_idx: u8,
}

impl ParamWriter {
    /// Publica un snapshot completo de `DspParams` bajo semantica *latest-wins*.
    ///
    /// Si se realizan varias publicaciones antes de que el lector consuma, los snapshots
    /// intermedios se reemplazan de forma segura sin bloquear ni acumular cola.
    #[inline]
    pub fn publish(&mut self, params: &DspParams) {
        let idx = self.write_idx as usize;
        debug_assert!(idx < SLOT_COUNT);
        self.shared.slots[idx].store(params);

        let prev = self
            .shared
            .middle
            .swap(self.write_idx | DIRTY_BIT, Ordering::AcqRel);
        let next_write = prev & INDEX_MASK;
        debug_assert!((next_write as usize) < SLOT_COUNT);
        self.write_idx = next_write;
    }
}

/// Extremo lector exclusivo del Triple Buffer (hilo realtime).
///
/// No implementa `Clone`, no bloquea, no clona `Arc` y no asigna memoria en heap.
pub struct ParamReader {
    shared: Arc<SharedParamSlots>,
    read_idx: u8,
}

impl ParamReader {
    /// Intenta adquirir el ultimo snapshot publicado.
    ///
    /// Devuelve `Some(params)` si existe una publicacion nueva desde la ultima lectura;
    /// `None` si el fast-check `Relaxed` indica que no hay cambios pendientes.
    /// El fast-check puede posponer la observacion de una publicacion reciente, pero el
    /// intercambio `AcqRel` garantiza visibilidad completa del snapshot al consumir.
    #[inline]
    pub fn try_read(&mut self) -> Option<DspParams> {
        if (self.shared.middle.load(Ordering::Relaxed) & DIRTY_BIT) == 0 {
            return None;
        }

        let prev = self.shared.middle.swap(self.read_idx, Ordering::AcqRel);
        let next_read = prev & INDEX_MASK;
        debug_assert!((next_read as usize) < SLOT_COUNT);
        // Actualizar `read_idx` incondicionalmente para preservar la biyeccion {0, 1, 2}.
        self.read_idx = next_read;

        if (prev & DIRTY_BIT) == 0 {
            return None;
        }

        Some(self.shared.slots[self.read_idx as usize].load())
    }

    /// Lee el ultimo snapshot ya adquirido por el lector propietario sin intercambiar slots.
    ///
    /// Operacion exclusiva del hilo consumidor realtime; **no** debe usarse como API de
    /// consulta desde la UI u otros hilos.
    #[inline]
    pub fn current(&self) -> DspParams {
        let idx = self.read_idx as usize;
        debug_assert!(idx < SLOT_COUNT);
        self.shared.slots[idx].load()
    }
}

/// Crea un Triple Buffer lock-free de parametros DSP inicializando los tres slots
/// con `initial` y `DIRTY_BIT = 0` para evitar un disparo espurio en la primera lectura.
pub fn dsp_param_triple_buffer(initial: DspParams) -> (ParamWriter, ParamReader) {
    let shared = Arc::new(SharedParamSlots {
        slots: [
            AtomicDspParams::new(initial),
            AtomicDspParams::new(initial),
            AtomicDspParams::new(initial),
        ],
        middle: AtomicU8::new(1),
    });

    let writer = ParamWriter {
        shared: Arc::clone(&shared),
        write_idx: 0,
    };
    let reader = ParamReader {
        shared,
        read_idx: 2,
    };
    (writer, reader)
}

#[cfg(test)]
mod tests {
    use super::{dsp_param_triple_buffer, DIRTY_BIT, INDEX_MASK};
    use artisdash_dsp::DspParams;
    use std::sync::atomic::Ordering;

    fn assert_bijection(w: u8, m: u8, r: u8) {
        let mid_idx = m & INDEX_MASK;
        assert!(
            w < 3 && mid_idx < 3 && r < 3,
            "indice fuera de rango: w={w}, m={mid_idx}, r={r}"
        );
        assert_ne!(w, mid_idx, "w y m colisionan en slot {w}");
        assert_ne!(w, r, "w y r colisionan en slot {w}");
        assert_ne!(mid_idx, r, "m y r colisionan en slot {mid_idx}");
    }

    #[test]
    fn slot_indices_preserve_bijection_across_repeated_exchanges() {
        let initial = DspParams::default();
        let (mut writer, mut reader) = dsp_param_triple_buffer(initial);

        let mid = writer.shared.middle.load(Ordering::Relaxed);
        assert_eq!(mid & DIRTY_BIT, 0);
        assert_bijection(writer.write_idx, mid, reader.read_idx);

        let mut p = initial;
        for cycle in 0..256_u32 {
            // Varias escrituras seguidas sin lectura intermedia.
            let burst = (cycle % 4) + 1;
            for j in 0..burst {
                p.input_gain_db = (cycle * 10 + j) as f32 * 0.01;
                writer.publish(&p);
                let m = writer.shared.middle.load(Ordering::Relaxed);
                assert_ne!(m & DIRTY_BIT, 0);
                assert_bijection(writer.write_idx, m, reader.read_idx);
            }

            let read = reader.try_read().expect("debe haber snapshot nuevo");
            assert_eq!(read.input_gain_db.to_bits(), p.input_gain_db.to_bits());
            let m_after = writer.shared.middle.load(Ordering::Relaxed);
            assert_eq!(m_after & DIRTY_BIT, 0);
            assert_bijection(writer.write_idx, m_after, reader.read_idx);

            // Lectura inmediata adicional sin nueva escritura -> None y biyeccion intacta.
            assert!(reader.try_read().is_none());
            assert_bijection(
                writer.write_idx,
                writer.shared.middle.load(Ordering::Relaxed),
                reader.read_idx,
            );
        }
    }
}
