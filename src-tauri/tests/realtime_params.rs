// Pruebas deterministas y concurrentes del Triple Buffer de parametros DSP (6D-2 / Paso 5).
// Nota: las pruebas concurrentes en x86-64 (TSO) validan integridad funcional, ausencia de
// snapshots mezclados y monotonicidad; la validez formal en arquitecturas debiles descansa
// en la demostracion Release/Acquire (AcqRel) documentada en `processor/params_sync.rs`.
use artisdash_app_lib::realtime::dsp_param_triple_buffer;
use artisdash_dsp::{DspParams, EqBandParams, FilterKind, LimiterParams};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

fn kind_for_seq(seq: u64) -> FilterKind {
    match seq % 5 {
        0 => FilterKind::Peak,
        1 => FilterKind::LowShelf,
        2 => FilterKind::HighShelf,
        3 => FilterKind::LowPass,
        _ => FilterKind::HighPass,
    }
}

/// Codifica una generacion `seq` en TODOS los campos de `DspParams` para detectar
/// cualquier mezcla (*tearing*) entre snapshots distintos.
fn encode_generation(seq: u64) -> DspParams {
    let base = seq as f32;
    DspParams {
        bypass: (seq & 1) == 1,
        input_gain_db: base,
        output_gain_db: base + 0.25,
        smoothing_ms: base + 0.5,
        eq_bands: [
            EqBandParams {
                enabled: (seq % 2) == 0,
                kind: kind_for_seq(seq),
                freq_hz: base + 100.0,
                gain_db: base + 1.0,
                q: base + 1.5,
            },
            EqBandParams {
                enabled: (seq % 3) == 0,
                kind: kind_for_seq(seq + 1),
                freq_hz: base + 200.0,
                gain_db: base + 2.0,
                q: base + 2.5,
            },
            EqBandParams {
                enabled: (seq % 5) == 0,
                kind: kind_for_seq(seq + 2),
                freq_hz: base + 300.0,
                gain_db: base + 3.0,
                q: base + 3.5,
            },
        ],
        limiter: LimiterParams {
            enabled: (seq & 2) != 0,
            ceiling_db: base + 4.0,
            attack_ms: base + 4.25,
            release_ms: base + 4.5,
            lookahead_ms: base + 4.75,
        },
    }
}

/// Extrae `seq` y verifica que absolutamente todos los campos pertenecen a esa misma generacion.
fn decode_and_verify_generation(p: &DspParams) -> u64 {
    assert!(p.input_gain_db.is_finite());
    let seq = p.input_gain_db as u64;
    let expected = encode_generation(seq);
    assert_eq!(
        p.bypass, expected.bypass,
        "bypass mezclado en seq={seq}: {p:?}"
    );
    assert_eq!(p.input_gain_db.to_bits(), expected.input_gain_db.to_bits());
    assert_eq!(
        p.output_gain_db.to_bits(),
        expected.output_gain_db.to_bits()
    );
    assert_eq!(p.smoothing_ms.to_bits(), expected.smoothing_ms.to_bits());
    for (idx, (got, exp)) in p.eq_bands.iter().zip(expected.eq_bands.iter()).enumerate() {
        assert_eq!(
            got.enabled, exp.enabled,
            "band[{idx}].enabled mezclado en seq={seq}"
        );
        assert_eq!(got.kind, exp.kind, "band[{idx}].kind mezclado en seq={seq}");
        assert_eq!(
            got.freq_hz.to_bits(),
            exp.freq_hz.to_bits(),
            "band[{idx}].freq_hz mezclado"
        );
        assert_eq!(
            got.gain_db.to_bits(),
            exp.gain_db.to_bits(),
            "band[{idx}].gain_db mezclado"
        );
        assert_eq!(got.q.to_bits(), exp.q.to_bits(), "band[{idx}].q mezclado");
    }
    assert_eq!(p.limiter.enabled, expected.limiter.enabled);
    assert_eq!(
        p.limiter.ceiling_db.to_bits(),
        expected.limiter.ceiling_db.to_bits()
    );
    assert_eq!(
        p.limiter.attack_ms.to_bits(),
        expected.limiter.attack_ms.to_bits()
    );
    assert_eq!(
        p.limiter.release_ms.to_bits(),
        expected.limiter.release_ms.to_bits()
    );
    assert_eq!(
        p.limiter.lookahead_ms.to_bits(),
        expected.limiter.lookahead_ms.to_bits()
    );
    seq
}

fn assert_dsp_params_bits_eq(got: &DspParams, expected: &DspParams) {
    assert_eq!(got.bypass, expected.bypass);
    assert_eq!(
        got.input_gain_db.to_bits(),
        expected.input_gain_db.to_bits()
    );
    assert_eq!(
        got.output_gain_db.to_bits(),
        expected.output_gain_db.to_bits()
    );
    assert_eq!(got.smoothing_ms.to_bits(), expected.smoothing_ms.to_bits());
    for (a, b) in got.eq_bands.iter().zip(expected.eq_bands.iter()) {
        assert_eq!(a.enabled, b.enabled);
        assert_eq!(a.kind, b.kind);
        assert_eq!(a.freq_hz.to_bits(), b.freq_hz.to_bits());
        assert_eq!(a.gain_db.to_bits(), b.gain_db.to_bits());
        assert_eq!(a.q.to_bits(), b.q.to_bits());
    }
    assert_eq!(got.limiter.enabled, expected.limiter.enabled);
    assert_eq!(
        got.limiter.ceiling_db.to_bits(),
        expected.limiter.ceiling_db.to_bits()
    );
    assert_eq!(
        got.limiter.attack_ms.to_bits(),
        expected.limiter.attack_ms.to_bits()
    );
    assert_eq!(
        got.limiter.release_ms.to_bits(),
        expected.limiter.release_ms.to_bits()
    );
    assert_eq!(
        got.limiter.lookahead_ms.to_bits(),
        expected.limiter.lookahead_ms.to_bits()
    );
}

#[test]
fn clean_init_roundtrip_and_bit_pattern_preservation() {
    let initial = encode_generation(1);
    let (mut writer, mut reader) = dsp_param_triple_buffer(initial);

    // 1. Inicializacion limpia: sin disparo espurio y `current()` exacto.
    assert!(reader.try_read().is_none());
    assert_dsp_params_bits_eq(&reader.current(), &initial);

    // 2. Round-trip exacto de los 24 campos.
    let updated = encode_generation(42);
    writer.publish(&updated);
    let got = reader.try_read().expect("debe devolver snapshot publicado");
    assert_dsp_params_bits_eq(&got, &updated);
    assert_dsp_params_bits_eq(&reader.current(), &updated);
    assert!(reader.try_read().is_none());

    // 3. Conservacion exacta de patrones de bits: -0.0, NaN (con payload), +Inf, -Inf.
    let qnan_payload = f32::from_bits(0x7FC0_1234);
    let special = DspParams {
        bypass: true,
        input_gain_db: -0.0_f32,
        output_gain_db: f32::INFINITY,
        smoothing_ms: f32::NEG_INFINITY,
        eq_bands: [
            EqBandParams {
                enabled: false,
                kind: FilterKind::HighPass,
                freq_hz: qnan_payload,
                gain_db: f32::NAN,
                q: -0.0_f32,
            },
            EqBandParams {
                enabled: true,
                kind: FilterKind::LowPass,
                freq_hz: f32::from_bits(0x0000_0001), // subnormal minimo
                gain_db: f32::NEG_INFINITY,
                q: f32::INFINITY,
            },
            EqBandParams {
                enabled: false,
                kind: FilterKind::HighShelf,
                freq_hz: f32::from_bits(0x7FC0_ABCD),
                gain_db: -0.0_f32,
                q: f32::from_bits(0x8000_0001), // subnormal negativo
            },
        ],
        limiter: LimiterParams {
            enabled: false,
            ceiling_db: f32::NAN,
            attack_ms: -0.0_f32,
            release_ms: f32::INFINITY,
            lookahead_ms: f32::NEG_INFINITY,
        },
    };
    writer.publish(&special);
    let got_special = reader.try_read().expect("debe devolver snapshot especial");
    assert_dsp_params_bits_eq(&got_special, &special);
    assert_dsp_params_bits_eq(&reader.current(), &special);
}

#[test]
fn latest_wins_coalescing_and_repeated_cycles() {
    let initial = encode_generation(0);
    let (mut writer, mut reader) = dsp_param_triple_buffer(initial);

    // Multiples publicaciones sin lectura intermedia -> solo prevalece la ultima.
    for seq in 1..=5_u64 {
        writer.publish(&encode_generation(seq));
    }
    let got = reader.try_read().expect("debe devolver P5");
    assert_eq!(decode_and_verify_generation(&got), 5);
    assert!(reader.try_read().is_none());
    assert_eq!(decode_and_verify_generation(&reader.current()), 5);

    // Ciclos repetidos intercalados.
    let mut seq = 6_u64;
    for round in 0..200_u64 {
        let count = (round % 5) + 1;
        for _ in 0..count {
            writer.publish(&encode_generation(seq));
            seq += 1;
        }
        let expected_seq = seq - 1;
        let read = reader.try_read().expect("debe leer la ultima publicacion");
        assert_eq!(decode_and_verify_generation(&read), expected_seq);
        assert!(reader.try_read().is_none());
    }
}

#[test]
fn concurrent_single_writer_reader_has_no_tearing_is_monotonic_and_observes_final() {
    let initial = encode_generation(0);
    let (mut writer, mut reader) = dsp_param_triple_buffer(initial);

    let done = Arc::new(AtomicBool::new(false));
    let done_writer = Arc::clone(&done);
    let total_updates = 200_000_u64;

    let writer_handle = thread::spawn(move || {
        for seq in 1..=total_updates {
            let p = encode_generation(seq);
            writer.publish(&p);
        }
        done_writer.store(true, Ordering::Release);
        total_updates
    });

    let mut last_seq = 0_u64;
    let mut observed_count = 0_u64;
    loop {
        let finished = done.load(Ordering::Acquire);
        if let Some(snapshot) = reader.try_read() {
            let seq = decode_and_verify_generation(&snapshot);
            assert!(
                seq > last_seq,
                "regresion o duplicado de generacion: prev={last_seq}, got={seq}"
            );
            last_seq = seq;
            observed_count += 1;
        } else if finished {
            // Reintento tras sincronizacion Acquire con `done == true` para garantizar
            // observacion de la ultima generacion publicada.
            if let Some(snapshot) = reader.try_read() {
                let seq = decode_and_verify_generation(&snapshot);
                assert!(seq > last_seq);
                last_seq = seq;
                observed_count += 1;
            }
            break;
        } else {
            thread::yield_now();
        }
    }

    let final_published = writer_handle.join().unwrap();
    assert_eq!(final_published, total_updates);
    assert!(observed_count >= 1);
    assert_eq!(
        last_seq, total_updates,
        "el lector debe observar la ultima generacion publicada tras la barrera de cierre"
    );
    assert_eq!(
        decode_and_verify_generation(&reader.current()),
        total_updates
    );
}

#[test]
fn two_mutex_serialized_writers_and_lock_free_reader_stay_coherent() {
    let initial = encode_generation(0);
    let (writer, mut reader) = dsp_param_triple_buffer(initial);
    let shared_writer = Arc::new(Mutex::new((writer, 0_u64)));
    let remaining_writers = Arc::new(AtomicU64::new(2));
    let updates_per_writer = 50_000_u64;

    let mut handles = Vec::new();
    for _ in 0..2 {
        let sw = Arc::clone(&shared_writer);
        let rem = Arc::clone(&remaining_writers);
        handles.push(thread::spawn(move || {
            for _ in 0..updates_per_writer {
                // La serializacion vive exclusivamente en el plano de control.
                let mut guard = sw.lock().unwrap();
                guard.1 += 1;
                let seq = guard.1;
                let p = encode_generation(seq);
                guard.0.publish(&p);
            }
            rem.fetch_sub(1, Ordering::Release);
        }));
    }

    // El hilo lector RT nunca adquiere el Mutex.
    let mut last_seq = 0_u64;
    let mut observed_count = 0_u64;
    loop {
        let writers_left = remaining_writers.load(Ordering::Acquire);
        if let Some(snapshot) = reader.try_read() {
            let seq = decode_and_verify_generation(&snapshot);
            assert!(
                seq > last_seq,
                "generacion no estrictamente creciente: prev={last_seq}, got={seq}"
            );
            last_seq = seq;
            observed_count += 1;
        } else if writers_left == 0 {
            if let Some(snapshot) = reader.try_read() {
                let seq = decode_and_verify_generation(&snapshot);
                assert!(seq > last_seq);
                last_seq = seq;
                observed_count += 1;
            }
            break;
        } else {
            thread::yield_now();
        }
    }

    for h in handles {
        h.join().unwrap();
    }
    let expected_final = 2 * updates_per_writer;
    assert_eq!(shared_writer.lock().unwrap().1, expected_final);
    assert!(observed_count >= 1);
    assert_eq!(last_seq, expected_final);
    assert_eq!(
        decode_and_verify_generation(&reader.current()),
        expected_final
    );
}
