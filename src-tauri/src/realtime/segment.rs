#![forbid(unsafe_code)]
//! Cola SPSC auxiliar de fronteras de segmento (`SegmentBoundary`) sobre `rtrb 0.4.1`.
//!
//! Permite demarcar con exactitud de frame las transiciones de segmento y epoca en
//! `SPSC_in` (`SPSC_in_markers`) y `SPSC_out` (`SPSC_out_markers`) sin alterar el
//! formato `f32` del ring buffer de audio ni introducir `unsafe`, locks o asignaciones
//! por operacion.
//!
//! # Orden de memoria (verificado en `rtrb 0.4.1`)
//!
//! - Productor: `Producer::push()` escribe el slot y publica `tail.store(Release)`
//!   (`rtrb-0.4.1/src/lib.rs:346-357`).
//! - Consumidor: `Consumer::peek()` / `next_head()` ejecuta `tail.load(Acquire)` cuando
//!   la cache local esta vacia (`rtrb-0.4.1/src/lib.rs:778-793`), y `Consumer::slots()`
//!   siempre ejecuta `tail.load(Acquire)` (`rtrb-0.4.1/src/lib.rs:666-670`).
//! - En conjunto con el productor de audio (`P1: push(marker)` -> `P2: push_frames()`),
//!   la lectura del consumidor (`C1: available_frames()` -> `C2: peek()`) garantiza que
//!   observar cualquier frame de `P2` en `C1` hace visible `P1` (o una marca FIFO previa)
//!   en `C2`.

use rtrb::{Consumer, Producer, RingBuffer};

/// Marca de discontinuidad de captura o reinicio de segmento por discontinuidad.
pub const BOUNDARY_DISCONTINUITY: u8 = 0b0000_0001;
/// Marca de recuperacion tras estado `Faulted` (`recover()`).
pub const BOUNDARY_RECOVERY: u8 = 0b0000_0010;
/// Marca de reconstruccion coordinada de canales fuera del hilo realtime.
pub const BOUNDARY_REBUILD: u8 = 0b0000_0100;

const BOUNDARY_KNOWN_MASK: u8 = BOUNDARY_DISCONTINUITY | BOUNDARY_RECOVERY | BOUNDARY_REBUILD;

/// Capacidad por defecto recomendada para colas de fronteras.
pub const DEFAULT_BOUNDARY_CAPACITY: usize = 128;
/// Limite superior defensivo para evitar preasignaciones desmedidas.
pub const MAX_BOUNDARY_CAPACITY: usize = 4096;

/// Mascara de bits de semantica de frontera.
///
/// Usar un bitmask (en lugar de un enum excluyente) permite colapsar varias marcas
/// consecutivas con el mismo `frame_index` sin perder informacion semantica.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoundaryFlags(u8);

impl BoundaryFlags {
    pub const NONE: Self = Self(0);
    pub const DISCONTINUITY: Self = Self(BOUNDARY_DISCONTINUITY);
    pub const RECOVERY: Self = Self(BOUNDARY_RECOVERY);
    pub const REBUILD: Self = Self(BOUNDARY_REBUILD);

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[inline]
    pub const fn from_bits_truncate(bits: u8) -> Self {
        Self(bits & BOUNDARY_KNOWN_MASK)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub fn merge(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Frontera absoluta de segmento/epoca en un flujo SPSC de audio.
///
/// - `frame_index`: total acumulado de frames publicados **antes** de iniciar `epoch`
///   (no decreciente: `b_{k+1}.frame_index >= b_k.frame_index`).
/// - `epoch`: identificador de epoca estrictamente creciente (`b_{k+1}.epoch > b_k.epoch`).
/// - `flags`: mascara de motivos asociados a esta frontera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentBoundary {
    pub frame_index: u64,
    pub epoch: u64,
    pub flags: BoundaryFlags,
}

impl SegmentBoundary {
    #[inline]
    pub const fn new(frame_index: u64, epoch: u64, flags: BoundaryFlags) -> Self {
        Self {
            frame_index,
            epoch,
            flags,
        }
    }
}

/// Extremo productor exclusivo de la cola SPSC de fronteras (no implementa `Clone`).
pub struct SegmentBoundaryProducer {
    producer: Producer<SegmentBoundary>,
    capacity: usize,
}

impl SegmentBoundaryProducer {
    /// Publica una frontera sin bloquear ni asignar memoria.
    ///
    /// Si la cola esta llena, devuelve `Err(boundary)` sin descartar ni sobrescribir marcas.
    #[inline]
    pub fn push(&mut self, boundary: SegmentBoundary) -> Result<(), SegmentBoundary> {
        self.producer.push(boundary).map_err(|e| match e {
            rtrb::PushError::Full(b) => b,
        })
    }

    #[inline]
    pub fn free_slots(&self) -> usize {
        self.producer.slots()
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.producer.is_full()
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Extremo consumidor exclusivo de la cola SPSC de fronteras (no implementa `Clone`).
pub struct SegmentBoundaryConsumer {
    consumer: Consumer<SegmentBoundary>,
    capacity: usize,
}

impl SegmentBoundaryConsumer {
    /// Consulta la siguiente frontera FIFO sin retirarla ni asignar memoria.
    #[inline]
    pub fn peek(&self) -> Option<SegmentBoundary> {
        self.consumer.peek().ok().copied()
    }

    /// Retira la siguiente frontera FIFO sin bloquear ni asignar memoria.
    #[inline]
    pub fn pop(&mut self) -> Option<SegmentBoundary> {
        self.consumer.pop().ok()
    }

    /// Colapsa en orden FIFO todas las fronteras consecutivas con `b.frame_index <= frame_index`.
    ///
    /// Conserva todas las banderas mediante OR bit a bit (`BoundaryFlags::merge`) y
    /// devuelve `(ultima_epoch, flags_combinadas)` si se consumio al menos una frontera.
    #[inline]
    pub fn collapse_up_to(&mut self, frame_index: u64) -> Option<(u64, BoundaryFlags)> {
        let mut last_epoch = None;
        let mut merged_flags = BoundaryFlags::NONE;
        while let Some(b) = self.peek() {
            if b.frame_index <= frame_index {
                last_epoch = Some(b.epoch);
                merged_flags.merge(b.flags);
                let _ = self.pop();
            } else {
                break;
            }
        }
        last_epoch.map(|epoch| (epoch, merged_flags))
    }

    #[inline]
    pub fn available(&self) -> usize {
        self.consumer.slots()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.consumer.is_empty()
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Crea un canal SPSC preasignado `(productor, consumidor)` para fronteras de segmento.
///
/// Devuelve `None` si `capacity == 0` o `capacity > MAX_BOUNDARY_CAPACITY`.
pub fn segment_boundary_channel(
    capacity: usize,
) -> Option<(SegmentBoundaryProducer, SegmentBoundaryConsumer)> {
    if capacity == 0 || capacity > MAX_BOUNDARY_CAPACITY {
        return None;
    }
    let (producer, consumer) = RingBuffer::<SegmentBoundary>::new(capacity);
    Some((
        SegmentBoundaryProducer { producer, capacity },
        SegmentBoundaryConsumer { consumer, capacity },
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        segment_boundary_channel, BoundaryFlags, SegmentBoundary, BOUNDARY_DISCONTINUITY,
        BOUNDARY_REBUILD, BOUNDARY_RECOVERY, DEFAULT_BOUNDARY_CAPACITY, MAX_BOUNDARY_CAPACITY,
    };
    use crate::realtime::buffer::audio_ring_buffer;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn validates_capacity_and_enforces_full_backpressure() {
        assert!(segment_boundary_channel(0).is_none());
        assert!(segment_boundary_channel(MAX_BOUNDARY_CAPACITY + 1).is_none());
        assert!(segment_boundary_channel(usize::MAX).is_none());

        let (prod, cons) = segment_boundary_channel(DEFAULT_BOUNDARY_CAPACITY).unwrap();
        assert_eq!(prod.capacity(), DEFAULT_BOUNDARY_CAPACITY);
        assert_eq!(cons.capacity(), DEFAULT_BOUNDARY_CAPACITY);
        assert!(cons.is_empty());

        let (mut p2, mut c2) = segment_boundary_channel(2).unwrap();
        let b1 = SegmentBoundary::new(100, 1, BoundaryFlags::DISCONTINUITY);
        let b2 = SegmentBoundary::new(200, 2, BoundaryFlags::RECOVERY);
        let b3 = SegmentBoundary::new(300, 3, BoundaryFlags::REBUILD);

        assert!(p2.push(b1).is_ok());
        assert!(p2.push(b2).is_ok());
        assert!(p2.is_full());
        assert_eq!(p2.free_slots(), 0);
        assert_eq!(p2.push(b3), Err(b3));
        assert_eq!(c2.available(), 2);
        assert_eq!(c2.pop(), Some(b1));
        assert_eq!(p2.free_slots(), 1);
        assert!(p2.push(b3).is_ok());
        assert_eq!(c2.pop(), Some(b2));
        assert_eq!(c2.pop(), Some(b3));
        assert!(c2.is_empty());
    }

    #[test]
    fn preserves_fifo_order_and_merges_flags_on_same_frame_index() {
        let (mut prod, mut cons) = segment_boundary_channel(8).unwrap();

        let b0 = SegmentBoundary::new(480, 1, BoundaryFlags::DISCONTINUITY);
        let b1 = SegmentBoundary::new(480, 2, BoundaryFlags::RECOVERY);
        let b2 = SegmentBoundary::new(960, 3, BoundaryFlags::REBUILD);

        prod.push(b0).unwrap();
        prod.push(b1).unwrap();
        prod.push(b2).unwrap();

        // No debe consumir nada antes de llegar a 480.
        assert_eq!(cons.collapse_up_to(479), None);
        assert_eq!(cons.peek(), Some(b0));

        // Al llegar a 480 colapsa b0 y b1 preservando ambas banderas y dejando b2 intacta.
        let collapsed = cons.collapse_up_to(480).unwrap();
        assert_eq!(collapsed.0, 2);
        assert!(collapsed.1.contains(BoundaryFlags::DISCONTINUITY));
        assert!(collapsed.1.contains(BoundaryFlags::RECOVERY));
        assert!(!collapsed.1.contains(BoundaryFlags::REBUILD));
        assert_eq!(
            collapsed.1.bits(),
            BOUNDARY_DISCONTINUITY | BOUNDARY_RECOVERY
        );

        // La siguiente frontera en 960 permanece en cola intacta.
        assert_eq!(cons.peek(), Some(b2));
        let last = cons.collapse_up_to(960).unwrap();
        assert_eq!(last.0, 3);
        assert_eq!(last.1.bits(), BOUNDARY_REBUILD);
        assert!(cons.is_empty());

        // Verificar `from_bits_truncate` ignora bits desconocidos.
        let trunc = BoundaryFlags::from_bits_truncate(0xFF);
        assert_eq!(
            trunc.bits(),
            BOUNDARY_DISCONTINUITY | BOUNDARY_RECOVERY | BOUNDARY_REBUILD
        );
        assert!(!BoundaryFlags::NONE.contains(BoundaryFlags::DISCONTINUITY));
        assert!(BoundaryFlags::DISCONTINUITY
            .union(BoundaryFlags::REBUILD)
            .contains(BoundaryFlags::REBUILD));
    }

    #[test]
    fn cross_queue_visibility_is_deterministic_with_rendezvous() {
        let (mut audio_prod, audio_cons, _) = audio_ring_buffer(512, 2).unwrap();
        let (mut marker_prod, marker_cons) = segment_boundary_channel(8).unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(0);
        let (go_tx, go_rx) = mpsc::sync_channel::<()>(0);
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);

        let marker = SegmentBoundary::new(16, 1, BoundaryFlags::DISCONTINUITY);
        let handle = thread::spawn(move || {
            // Segmento antiguo: 16 frames.
            let old = [0.25_f32; 16 * 2];
            assert_eq!(audio_prod.push_frames(&old), 16);
            ready_tx.send(()).unwrap();
            // Esperar a que el consumidor verifique la fotografia de 16 frames.
            go_rx.recv().unwrap();

            // P1: marca antes de P2 (frames nuevos).
            marker_prod.push(marker).unwrap();
            let new_frames = [0.75_f32; 32 * 2];
            assert_eq!(audio_prod.push_frames(&new_frames), 32);
            done_tx.send(()).unwrap();
        });

        ready_rx.recv().unwrap();
        assert_eq!(audio_cons.available_frames(), 16);
        go_tx.send(()).unwrap();
        done_rx.recv().unwrap();

        // C1 observa los 48 frames (16 antiguos + 32 nuevos); C2 debe ver la marca.
        assert_eq!(audio_cons.available_frames(), 48);
        assert_eq!(marker_cons.peek(), Some(marker));
        handle.join().unwrap();
    }
}
