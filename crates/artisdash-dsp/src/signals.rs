use serde::{Deserialize, Serialize};
use std::f64::consts::{FRAC_PI_4, PI};

/// Tipos de senales de prueba deterministas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum TestSignal {
    Silence,
    Sine {
        freq_hz: f32,
        amplitude: f32,
    },
    /// Senoidal a `fs / 4` desfasada `pi / 4`: pico de muestra `amp / sqrt(2)`,
    /// pico inter-muestra real `amp` (~+3.01 dB sobre sample peak).
    InterSamplePeakSine {
        amplitude: f32,
    },
    /// Barrido logaritmico de frecuencia.
    LogSweep {
        start_hz: f32,
        end_hz: f32,
        amplitude: f32,
    },
    /// Impulso unitario escalado en `at_frame`.
    Impulse {
        at_frame: usize,
        amplitude: f32,
    },
    /// Ruido rosa determinista (filtro de Paul Kellet sobre xorshift64*).
    PinkNoise {
        amplitude: f32,
        seed: u64,
    },
}

/// Genera un buffer interleaved `f32` de `frames * channels` muestras.
pub fn generate_signal(
    signal: TestSignal,
    sample_rate: u32,
    channels: usize,
    frames: usize,
) -> Vec<f32> {
    if channels == 0 || frames == 0 || sample_rate == 0 {
        return Vec::new();
    }

    let sr = f64::from(sample_rate);
    let mut out = vec![0.0_f32; frames * channels];

    match signal {
        TestSignal::Silence => {}
        TestSignal::Sine { freq_hz, amplitude } => {
            let amp = f64::from(amplitude);
            let f = f64::from(freq_hz);
            for frame in 0..frames {
                let s = (amp * (2.0 * PI * f * (frame as f64) / sr).sin()) as f32;
                fill_frame(&mut out, frame, channels, s);
            }
        }
        TestSignal::InterSamplePeakSine { amplitude } => {
            let amp = f64::from(amplitude);
            for frame in 0..frames {
                let s = (amp * (0.5 * PI * (frame as f64) + FRAC_PI_4).sin()) as f32;
                fill_frame(&mut out, frame, channels, s);
            }
        }
        TestSignal::LogSweep {
            start_hz,
            end_hz,
            amplitude,
        } => {
            let amp = f64::from(amplitude);
            let f0 = f64::from(start_hz).max(1.0);
            let f1 = f64::from(end_hz).max(f0 + 1.0);
            let duration = (frames as f64) / sr;
            let k = (f1 / f0).ln() / duration.max(1e-6);
            for frame in 0..frames {
                let t = (frame as f64) / sr;
                let phase = 2.0 * PI * f0 * ((k * t).exp() - 1.0) / k;
                let s = (amp * phase.sin()) as f32;
                fill_frame(&mut out, frame, channels, s);
            }
        }
        TestSignal::Impulse {
            at_frame,
            amplitude,
        } => {
            if at_frame < frames {
                fill_frame(&mut out, at_frame, channels, amplitude);
            }
        }
        TestSignal::PinkNoise { amplitude, seed } => {
            let mut rng = XorShift64::new(seed);
            let mut pink = PinkFilter::default();
            let scale = f64::from(amplitude) * 0.12;
            for frame in 0..frames {
                let white = rng.next_signed_f64();
                let s = (pink.process(white) * scale) as f32;
                fill_frame(&mut out, frame, channels, s);
            }
        }
    }

    out
}

#[inline]
fn fill_frame(out: &mut [f32], frame: usize, channels: usize, sample: f32) {
    let start = frame * channels;
    for dst in &mut out[start..start + channels] {
        *dst = sample;
    }
}

struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    #[inline]
    fn next_signed_f64(&mut self) -> f64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        // Normaliza a [-1.0, 1.0].
        ((v >> 11) as f64) * (2.0 / ((1_u64 << 53) as f64)) - 1.0
    }
}

#[derive(Default)]
struct PinkFilter {
    b0: f64,
    b1: f64,
    b2: f64,
    b3: f64,
    b4: f64,
    b5: f64,
    b6: f64,
}

impl PinkFilter {
    #[inline]
    fn process(&mut self, white: f64) -> f64 {
        self.b0 = 0.99886 * self.b0 + white * 0.0555179;
        self.b1 = 0.99332 * self.b1 + white * 0.0750759;
        self.b2 = 0.96900 * self.b2 + white * 0.1538520;
        self.b3 = 0.86650 * self.b3 + white * 0.3104856;
        self.b4 = 0.55000 * self.b4 + white * 0.5329522;
        self.b5 = -0.7616 * self.b5 - white * 0.0168980;
        let out = self.b0
            + self.b1
            + self.b2
            + self.b3
            + self.b4
            + self.b5
            + self.b6
            + white * 0.5362;
        self.b6 = white * 0.115926;
        out
    }
}
