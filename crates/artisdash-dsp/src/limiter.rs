use crate::params::{db_to_linear_f64, linear_to_db_f64, LimiterParams};

/// Limitador de picos vinculado entre canales con lookahead opcional preasignado.
///
/// Importante: este modulo limita **sample peak** (no implementa sobre-muestreo
/// en la cadena de reduccion de ganancia). La deteccion de **true peak** (4x FIR)
/// se mide por separado en `meters.rs` para verificar posibles picos inter-muestra.
/// Ademas, cuando `lookahead_ms == 0.0` y `attack_ms > 0.0`, los transitorios abruptos
/// pueden presentar un sobreimpulso transitorio medible; no se oculta ni se maquilla.
pub struct PeakLimiter {
    sample_rate: f64,
    channels: usize,
    enabled: bool,
    ceiling_lin: f64,
    attack_coeff: f64,
    release_coeff: f64,
    lookahead_frames: usize,
    max_lookahead_frames: usize,
    fixed_lookahead: bool,
    delay_buf: Vec<f64>,
    write_pos: usize,
    envelope: f64,
    gain: f64,
    last_gr_db: f64,
    max_gr_db: f64,
}

impl PeakLimiter {
    /// Maximo lookahead preasignado (10 ms) para garantizar cero asignaciones al cambiar parametros.
    pub const MAX_LOOKAHEAD_MS: f64 = 10.0;

    pub fn new(params: LimiterParams, sample_rate: f64, channels: usize) -> Self {
        let max_lookahead_frames =
            ((Self::MAX_LOOKAHEAD_MS * 0.001 * sample_rate).ceil() as usize).max(1);
        let delay_len = (max_lookahead_frames + 1) * channels;
        let mut limiter = Self {
            sample_rate,
            channels,
            enabled: params.enabled,
            ceiling_lin: 1.0,
            attack_coeff: 0.0,
            release_coeff: 0.0,
            lookahead_frames: 0,
            max_lookahead_frames,
            fixed_lookahead: false,
            delay_buf: vec![0.0; delay_len],
            write_pos: 0,
            envelope: 0.0,
            gain: 1.0,
            last_gr_db: 0.0,
            max_gr_db: 0.0,
        };
        limiter.set_params(params);
        limiter
    }

    pub fn set_params(&mut self, params: LimiterParams) {
        let p = params.sanitized();
        self.enabled = p.enabled;
        self.ceiling_lin = db_to_linear_f64(f64::from(p.ceiling_db));
        self.attack_coeff = time_coeff(f64::from(p.attack_ms), self.sample_rate);
        self.release_coeff = time_coeff(f64::from(p.release_ms), self.sample_rate);
        if !self.fixed_lookahead {
            let desired_frames =
                (f64::from(p.lookahead_ms) * 0.001 * self.sample_rate).round() as usize;
            self.lookahead_frames = desired_frames.min(self.max_lookahead_frames);
        }
    }

    /// Bloquea `lookahead_frames` al valor actual para toda la sesion en tiempo real.
    /// Mientras este activo, la linea de retardo avanza incluso si `enabled == false`,
    /// garantizando latencia constante.
    pub fn lock_lookahead_frames(&mut self) {
        self.fixed_lookahead = true;
    }

    /// Calcula cuantos frames corresponderian a `lookahead_ms` en esta instancia.
    pub fn lookahead_frames_for_ms(&self, lookahead_ms: f32) -> usize {
        let ms = if lookahead_ms.is_finite() {
            lookahead_ms.clamp(0.0, Self::MAX_LOOKAHEAD_MS as f32)
        } else {
            0.0
        };
        ((f64::from(ms) * 0.001 * self.sample_rate).round() as usize).min(self.max_lookahead_frames)
    }

    pub fn lookahead_frames(&self) -> usize {
        if self.enabled || self.fixed_lookahead {
            self.lookahead_frames
        } else {
            0
        }
    }

    pub fn last_gain_reduction_db(&self) -> f64 {
        self.last_gr_db
    }

    pub fn max_gain_reduction_db(&self) -> f64 {
        self.max_gr_db
    }

    pub fn reset_max_gr(&mut self) {
        self.max_gr_db = 0.0;
    }

    pub fn reset(&mut self) {
        self.delay_buf.fill(0.0);
        self.write_pos = 0;
        self.envelope = 0.0;
        self.gain = 1.0;
        self.last_gr_db = 0.0;
        self.max_gr_db = 0.0;
    }

    /// Procesa un frame multicanal in-place sin asignaciones dinamicas.
    /// Todos los canales comparten la misma ganancia para conservar la imagen estereo.
    #[inline]
    pub fn process_frame(&mut self, frame: &mut [f64]) {
        if !self.enabled {
            if self.fixed_lookahead && self.lookahead_frames > 0 {
                let cap_len = self.max_lookahead_frames + 1;
                let read_pos = (self.write_pos + cap_len - self.lookahead_frames) % cap_len;
                let write_offset = self.write_pos * self.channels;
                let read_offset = read_pos * self.channels;
                for (ch, sample) in frame.iter_mut().enumerate().take(self.channels) {
                    let incoming = *sample;
                    self.delay_buf[write_offset + ch] = incoming;
                    *sample = self.delay_buf[read_offset + ch];
                }
                self.write_pos = (self.write_pos + 1) % cap_len;
            }
            self.envelope = 0.0;
            self.gain = 1.0;
            self.last_gr_db = 0.0;
            return;
        }

        // Pico enlazado entre todos los canales de la muestra entrante.
        let mut input_peak = 0.0_f64;
        for &s in frame.iter().take(self.channels) {
            let a = s.abs();
            if a.is_finite() && a > input_peak {
                input_peak = a;
            }
        }

        // Cuando hay lookahead activo, calculamos la ganancia sobre el pico entrante
        // mientras la senal de audio espera `lookahead_frames` en la linea de retardo.
        let cap_len = self.max_lookahead_frames + 1;
        if self.lookahead_frames > 0 {
            let read_pos = (self.write_pos + cap_len - self.lookahead_frames) % cap_len;
            let write_offset = self.write_pos * self.channels;
            let read_offset = read_pos * self.channels;

            for (ch, sample) in frame.iter_mut().enumerate().take(self.channels) {
                let incoming = *sample;
                self.delay_buf[write_offset + ch] = incoming;
                *sample = self.delay_buf[read_offset + ch];
            }
            self.write_pos = (self.write_pos + 1) % cap_len;
        }

        let required_gain = if input_peak > self.ceiling_lin && input_peak > 0.0 {
            self.ceiling_lin / input_peak
        } else {
            1.0
        };

        // Seguimiento de ganancia con ataque/release independientes.
        if required_gain < self.gain {
            if self.attack_coeff <= 0.0 {
                self.gain = required_gain;
            } else {
                self.gain =
                    self.attack_coeff * self.gain + (1.0 - self.attack_coeff) * required_gain;
            }
        } else {
            self.gain = self.release_coeff * self.gain + (1.0 - self.release_coeff) * required_gain;
            if self.gain > 1.0 {
                self.gain = 1.0;
            }
        }

        // Seguimiento auxiliar de envolvente para evitar subidas bruscas con lookahead.
        if input_peak > self.envelope {
            self.envelope = input_peak;
        } else {
            self.envelope =
                self.release_coeff * self.envelope + (1.0 - self.release_coeff) * input_peak;
        }

        let mut applied_gain = self.gain;
        if self.lookahead_frames > 0 && self.envelope > self.ceiling_lin && self.envelope > 0.0 {
            let env_gain = self.ceiling_lin / self.envelope;
            if env_gain < applied_gain {
                applied_gain = env_gain;
            }
        }

        if self.lookahead_frames > 0 {
            // Verificar tambien la muestra saliente del delay por seguridad si hubo cambio brusco de ceiling.
            let mut delayed_peak = 0.0_f64;
            for &s in frame.iter().take(self.channels) {
                let a = s.abs();
                if a.is_finite() && a > delayed_peak {
                    delayed_peak = a;
                }
            }
            if delayed_peak * applied_gain > self.ceiling_lin && delayed_peak > 0.0 {
                applied_gain = self.ceiling_lin / delayed_peak;
            }
        }

        applied_gain = applied_gain.clamp(0.0, 1.0);
        for s in frame.iter_mut().take(self.channels) {
            *s *= applied_gain;
        }

        let gr_db = if applied_gain < 1.0 {
            (-linear_to_db_f64(applied_gain)).max(0.0)
        } else {
            0.0
        };
        self.last_gr_db = gr_db;
        if gr_db > self.max_gr_db {
            self.max_gr_db = gr_db;
        }
    }
}

#[inline]
fn time_coeff(time_ms: f64, sample_rate: f64) -> f64 {
    if time_ms <= 0.0 || sample_rate <= 0.0 {
        return 0.0;
    }
    let samples = time_ms * 0.001 * sample_rate;
    if samples <= 0.0 {
        0.0
    } else {
        (-1.0 / samples).exp()
    }
}
