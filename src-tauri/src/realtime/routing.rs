use crate::realtime::types::{
    CaptureSourceKind, EndpointDirection, EndpointInfo, RealtimeError, RoutingConfig,
    RoutingWarning, ValidatedRouting,
};

const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 384_000;
const MIN_CHANNELS: usize = 1;
const MAX_CHANNELS: usize = 16;

/// Validador puro de reglas de enrutamiento de audio en tiempo real.
///
/// Separa de forma estricta:
/// - **Errores bloqueantes** (`Err(RealtimeError)`): configuraciones invalidas o peligrosas.
/// - **Advertencias** (`ValidatedRouting::warnings`): configuraciones validas que requieren
///   atencion explicita del usuario (como posible doble audio o resampling).
pub struct RoutingGuard;

impl RoutingGuard {
    /// Valida una configuracion contra los metadatos de los endpoints seleccionados.
    pub fn validate(
        config: &RoutingConfig,
        capture_endpoint: Option<&EndpointInfo>,
        render_endpoint: Option<&EndpointInfo>,
    ) -> Result<ValidatedRouting, RealtimeError> {
        let mut warnings = Vec::new();

        // 1. Validar parametros numericos generales de la sesion.
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&config.sample_rate) {
            return Err(RealtimeError::InvalidSampleRate(config.sample_rate));
        }
        if !(MIN_CHANNELS..=MAX_CHANNELS).contains(&config.channels) {
            return Err(RealtimeError::InvalidChannelCount(config.channels));
        }
        if let Some(period) = config.requested_period_frames {
            if period == 0 {
                return Err(RealtimeError::InvalidPeriodFrames(0));
            }
            warnings.push(RoutingWarning::UnverifiedLowLatencyPeriod {
                requested_frames: period,
            });
        }

        // 2. Validar salida (`render_endpoint_id`), obligatoria en cualquier modo RT.
        let render_id = match config.render_endpoint_id.as_deref() {
            Some(id) => validate_endpoint_id("render", id)?,
            None => {
                return Err(RealtimeError::IncompleteConfig(
                    "falta render_endpoint_id",
                ));
            }
        };

        let render_info = render_endpoint.ok_or(RealtimeError::IncompleteConfig(
            "faltan metadatos del endpoint de salida",
        ))?;
        if render_info.direction != EndpointDirection::Render {
            return Err(RealtimeError::IncompatibleDirection {
                role: "render",
                expected: EndpointDirection::Render,
                actual: render_info.direction,
            });
        }
        validate_endpoint_format(render_info)?;

        // 3. Reglas especificas segun el tipo de fuente de captura.
        let mut requires_asrc = false;
        let mut requires_channel_remap = false;

        match config.source_kind {
            CaptureSourceKind::EndpointLoopback => {
                let capture_id = match config.capture_endpoint_id.as_deref() {
                    Some(id) => validate_endpoint_id("capture", id)?,
                    None => {
                        return Err(RealtimeError::IncompleteConfig(
                            "falta capture_endpoint_id para EndpointLoopback",
                        ));
                    }
                };
                let capture_info = capture_endpoint.ok_or(RealtimeError::IncompleteConfig(
                    "faltan metadatos del endpoint de captura",
                ))?;
                if capture_info.direction != EndpointDirection::Render {
                    return Err(RealtimeError::IncompatibleDirection {
                        role: "capture (EndpointLoopback)",
                        expected: EndpointDirection::Render,
                        actual: capture_info.direction,
                    });
                }
                validate_endpoint_format(capture_info)?;

                // Bloqueo duro A == B unicamente para Endpoint Loopback.
                if normalize_id(capture_id) == normalize_id(render_id) {
                    return Err(RealtimeError::FeedbackLoopBlocked {
                        endpoint_id: capture_id.to_string(),
                    });
                }

                // A != B no garantiza por si solo ausencia de doble audio.
                if capture_info.is_default {
                    warnings.push(RoutingWarning::PotentialDoubleAudio {
                        reason: "El endpoint de captura es el predeterminado del sistema; si tus auriculares escuchan ese endpoint directamente oiras audio duplicado.".to_string(),
                    });
                } else if capture_info.is_isolated_sink != Some(true) {
                    warnings.push(RoutingWarning::PotentialDoubleAudio {
                        reason: "Aunque captura y salida son distintos (A != B), no esta verificado que A este aislado fisicamente de los auriculares.".to_string(),
                    });
                }

                check_format_compatibility(
                    config,
                    capture_info,
                    render_info,
                    &mut requires_asrc,
                    &mut requires_channel_remap,
                    &mut warnings,
                )?;
            }
            CaptureSourceKind::PhysicalInput => {
                let _capture_id = match config.capture_endpoint_id.as_deref() {
                    Some(id) => validate_endpoint_id("capture", id)?,
                    None => {
                        return Err(RealtimeError::IncompleteConfig(
                            "falta capture_endpoint_id para PhysicalInput",
                        ));
                    }
                };
                let capture_info = capture_endpoint.ok_or(RealtimeError::IncompleteConfig(
                    "faltan metadatos del endpoint de entrada fisica",
                ))?;
                if capture_info.direction != EndpointDirection::Capture {
                    return Err(RealtimeError::IncompatibleDirection {
                        role: "capture (PhysicalInput)",
                        expected: EndpointDirection::Capture,
                        actual: capture_info.direction,
                    });
                }
                validate_endpoint_format(capture_info)?;

                check_format_compatibility(
                    config,
                    capture_info,
                    render_info,
                    &mut requires_asrc,
                    &mut requires_channel_remap,
                    &mut warnings,
                )?;
            }
            CaptureSourceKind::ProcessLoopbackExperimental => {
                let pid = config
                    .target_process_id
                    .ok_or(RealtimeError::IncompleteConfig(
                        "falta target_process_id para ProcessLoopbackExperimental",
                    ))?;
                if pid == 0 {
                    return Err(RealtimeError::InvalidTargetProcessId(0));
                }
                warnings.push(RoutingWarning::ExperimentalProcessLoopback);
                warnings.push(RoutingWarning::PotentialDoubleAudio {
                    reason: "Process Loopback no silencia automaticamente el stream original del juego; puede producir doble audio.".to_string(),
                });
            }
            CaptureSourceKind::OfflineBuffer => {
                if config.sample_rate != render_info.mix_sample_rate {
                    if !config.allow_resampling {
                        return Err(RealtimeError::IncompatibleSampleRate {
                            capture_hz: config.sample_rate,
                            render_hz: render_info.mix_sample_rate,
                        });
                    }
                    requires_asrc = true;
                    warnings.push(RoutingWarning::SampleRateConversionRequired {
                        capture_hz: config.sample_rate,
                        render_hz: render_info.mix_sample_rate,
                    });
                }
                if config.channels != render_info.mix_channels {
                    if !config.allow_channel_remap {
                        return Err(RealtimeError::IncompatibleChannels {
                            capture_channels: config.channels,
                            render_channels: render_info.mix_channels,
                        });
                    }
                    requires_channel_remap = true;
                    warnings.push(RoutingWarning::ChannelRemapRequired {
                        capture_channels: config.channels,
                        render_channels: render_info.mix_channels,
                    });
                }
            }
        }

        Ok(ValidatedRouting {
            config: config.clone(),
            requires_asrc,
            requires_channel_remap,
            warnings,
        })
    }
}

fn validate_endpoint_id<'a>(role: &'static str, raw: &'a str) -> Result<&'a str, RealtimeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(RealtimeError::InvalidEndpointId { role });
    }
    Ok(trimmed)
}

fn normalize_id(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

fn validate_endpoint_format(info: &EndpointInfo) -> Result<(), RealtimeError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&info.mix_sample_rate) {
        return Err(RealtimeError::InvalidSampleRate(info.mix_sample_rate));
    }
    if !(MIN_CHANNELS..=MAX_CHANNELS).contains(&info.mix_channels) {
        return Err(RealtimeError::InvalidChannelCount(info.mix_channels));
    }
    Ok(())
}

fn check_format_compatibility(
    config: &RoutingConfig,
    capture_info: &EndpointInfo,
    render_info: &EndpointInfo,
    requires_asrc: &mut bool,
    requires_channel_remap: &mut bool,
    warnings: &mut Vec<RoutingWarning>,
) -> Result<(), RealtimeError> {
    if capture_info.mix_sample_rate != render_info.mix_sample_rate {
        if !config.allow_resampling {
            return Err(RealtimeError::IncompatibleSampleRate {
                capture_hz: capture_info.mix_sample_rate,
                render_hz: render_info.mix_sample_rate,
            });
        }
        *requires_asrc = true;
        warnings.push(RoutingWarning::SampleRateConversionRequired {
            capture_hz: capture_info.mix_sample_rate,
            render_hz: render_info.mix_sample_rate,
        });
    }

    if capture_info.mix_channels != render_info.mix_channels {
        if !config.allow_channel_remap {
            return Err(RealtimeError::IncompatibleChannels {
                capture_channels: capture_info.mix_channels,
                render_channels: render_info.mix_channels,
            });
        }
        *requires_channel_remap = true;
        warnings.push(RoutingWarning::ChannelRemapRequired {
            capture_channels: capture_info.mix_channels,
            render_channels: render_info.mix_channels,
        });
    }

    Ok(())
}
