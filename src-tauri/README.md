# src-tauri (reservado para Etapa 5 y 6)

Este directorio alojará la aplicación de escritorio **Tauri 2** y la integración nativa **WASAPI** (`AudioBackend`, enumeración de dispositivos, `IAudioClient3`, y módulo experimental `Process Loopback`).

Se mantiene separado de `crates/artisdash-dsp` para que el motor DSP pueda probarse de forma independiente antes de integrar la capa de Windows/UI.
