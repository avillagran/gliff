//! Play Opus packets from the current RustDesk view.
//! On Linux this decodes via `libopus` and streams to PipeWire (`pw-play`);
//! on other platforms it reports audio playback as unavailable.

#[cfg(target_os = "linux")]
pub use crate::rustdesk_audio_linux::Playback;

#[cfg(not(target_os = "linux"))]
pub struct Playback {
    pub format: (u32, u32),
}

#[cfg(not(target_os = "linux"))]
impl Playback {
    pub fn start(
        _host: &str,
        _sample_rate: u32,
        _channels: u32,
        _failed: impl FnOnce(String) + 'static,
    ) -> std::io::Result<Self> {
        Err(std::io::Error::other(
            "RustDesk audio playback is only supported on Linux",
        ))
    }

    pub fn packet(&self, _packet: Vec<u8>) {}

    pub async fn finish(self) {}
}
