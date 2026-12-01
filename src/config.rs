use cosmic_config::{Config, ConfigGet};

const AUDIO_CONFIG: &str = "com.system76.CosmicAudio";
const AMPLIFICATION_SINK: &str = "amplification_sink";
const AMPLIFICATION_SOURCE: &str = "amplification_source";
const SYSTEM_SOUNDS_ENABLED: &str = "system_sounds_enabled";
const SYSTEM_SOUNDS_VOLUME: &str = "system_sounds_volume";

pub fn amplification_sink() -> bool {
    Config::new(AUDIO_CONFIG, 1)
        .ok()
        .and_then(|config| config.get::<bool>(AMPLIFICATION_SINK).ok())
        .unwrap_or(true)
}

pub fn amplification_source() -> bool {
    Config::new(AUDIO_CONFIG, 1)
        .ok()
        .and_then(|config| config.get::<bool>(AMPLIFICATION_SOURCE).ok())
        .unwrap_or(false)
}

pub fn system_sounds_enabled() -> bool {
    Config::new(AUDIO_CONFIG, 1)
        .ok()
        .and_then(|config| config.get::<bool>(SYSTEM_SOUNDS_ENABLED).ok())
        .unwrap_or(true)
}

pub fn system_sounds_volume() -> f32 {
    Config::new(AUDIO_CONFIG, 1)
        .ok()
        .and_then(|config| config.get::<f32>(SYSTEM_SOUNDS_VOLUME).ok())
        .unwrap_or(1.0)
}
