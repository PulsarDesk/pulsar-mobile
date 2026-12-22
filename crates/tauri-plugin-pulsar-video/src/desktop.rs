use serde::de::DeserializeOwned;
use tauri::{plugin::PluginApi, AppHandle, Runtime};

use crate::models::*;

pub fn init<R: Runtime, C: DeserializeOwned>(
  app: &AppHandle<R>,
  _api: PluginApi<R, C>,
) -> crate::Result<PulsarVideo<R>> {
  Ok(PulsarVideo(app.clone()))
}

/// Access to the pulsar-video APIs.
pub struct PulsarVideo<R: Runtime>(AppHandle<R>);

/// Desktop has no native-surface-under-webview path — the desktop app renders
/// video in the separate `pulsar-render` binary. These are no-ops so the plugin
/// still compiles for desktop sanity builds of the mobile crate (`cargo run`).
impl<R: Runtime> PulsarVideo<R> {
  fn noop(detail: &str) -> crate::Result<AttachResponse> {
    Ok(AttachResponse { ok: false, detail: detail.into() })
  }

  pub fn attach(&self, _payload: AttachRequest) -> crate::Result<AttachResponse> {
    Self::noop("no native video surface on desktop")
  }
  pub fn detach(&self) -> crate::Result<AttachResponse> {
    Self::noop("no native video surface on desktop")
  }
  pub fn play_test(&self) -> crate::Result<AttachResponse> {
    Self::noop("no native decode on desktop")
  }
  pub fn start_stream(&self, _mime: &str, _slot: u8) -> crate::Result<AttachResponse> {
    Self::noop("no native decode on desktop")
  }
  pub fn feed_au(&self, _au: &[u8], _slot: u8) -> crate::Result<AttachResponse> {
    Self::noop("no native decode on desktop")
  }
  pub fn feed_audio(&self, _packet: &[u8], _pt: u8) -> crate::Result<AttachResponse> {
    Self::noop("no native audio on desktop")
  }
  pub fn stop_stream(&self, _slot: u8) -> crate::Result<AttachResponse> {
    Self::noop("no native decode on desktop")
  }
  pub fn decoder_failed(&self, _slot: u8) -> crate::Result<bool> {
    Ok(false)
  }
  pub fn decoder_status(&self, _slot: u8) -> crate::Result<DecoderStatus> {
    Ok(DecoderStatus::default())
  }
  #[allow(clippy::too_many_arguments)]
  pub fn start_host(&self, _port: u16, _audio_port: u16, _codec: &str, _w: u32, _h: u32, _fps: u32, _kbps: u32, _loss_recovery: &str, _epoch: u64) -> crate::Result<AttachResponse> {
    Self::noop("no screen capture host on desktop")
  }
  pub fn stop_host(&self) -> crate::Result<AttachResponse> {
    Self::noop("no screen capture host on desktop")
  }
  pub fn host_gesture(&self, _x1: f64, _y1: f64, _x2: f64, _y2: f64) -> crate::Result<AttachResponse> {
    Self::noop("no gesture injection on desktop")
  }
  pub fn host_request_sync(&self) -> crate::Result<AttachResponse> {
    Self::noop("no host encoder on desktop")
  }
  pub fn host_pointer_abs(&self, _x: f64, _y: f64) -> crate::Result<AttachResponse> {
    Self::noop("no cursor injection on desktop")
  }
  pub fn host_pointer_rel(&self, _dx: f64, _dy: f64) -> crate::Result<AttachResponse> {
    Self::noop("no cursor injection on desktop")
  }
  pub fn host_pointer_button(&self, _button: u8, _down: bool) -> crate::Result<AttachResponse> {
    Self::noop("no cursor injection on desktop")
  }
  pub fn host_pointer_let_go(&self, _button: u8) -> crate::Result<AttachResponse> {
    Self::noop("no cursor injection on desktop")
  }
  pub fn host_encoder_caps(&self) -> crate::Result<HostEncoderCaps> {
    Ok(HostEncoderCaps::default())
  }
  pub fn host_scroll(&self, _dx: f64, _dy: f64) -> crate::Result<AttachResponse> {
    Self::noop("no cursor injection on desktop")
  }
  pub fn host_key(&self, _code: u32, _down: bool) -> crate::Result<AttachResponse> {
    Self::noop("no key injection on desktop")
  }
  pub fn host_char(&self, _text: &str) -> crate::Result<AttachResponse> {
    Self::noop("no key injection on desktop")
  }
  pub fn overlay_granted(&self) -> crate::Result<AttachResponse> {
    Self::noop("no overlay permission on desktop")
  }
  pub fn request_overlay(&self) -> crate::Result<AttachResponse> {
    Self::noop("no overlay permission on desktop")
  }
  pub fn open_a11y_settings(&self) -> crate::Result<AttachResponse> {
    Self::noop("no accessibility settings on desktop")
  }
  pub fn a11y_enabled(&self) -> crate::Result<AttachResponse> {
    Self::noop("no accessibility on desktop")
  }
  pub fn a11y_available(&self) -> crate::Result<AttachResponse> {
    Self::noop("no accessibility on desktop")
  }
  pub fn a11y_restricted(&self) -> crate::Result<AttachResponse> {
    Self::noop("no restricted settings on desktop")
  }
  pub fn open_app_info(&self) -> crate::Result<AttachResponse> {
    Self::noop("no app info page on desktop")
  }
  pub fn notify_request(&self, _peer: &str) -> crate::Result<AttachResponse> {
    Self::noop("no request notification on desktop")
  }
  pub fn notif_permission(&self) -> crate::Result<AttachResponse> {
    Self::noop("no notification permission on desktop")
  }
  pub fn cancel_notify_request(&self) -> crate::Result<AttachResponse> {
    Self::noop("no request notification on desktop")
  }
  pub fn set_notif_lang(&self, _lang: &str) -> crate::Result<AttachResponse> {
    Self::noop("no notifications on desktop")
  }

  // ---- W3-media-native no-ops (desktop has no native AudioTrack / SurfaceView) ----

  pub fn set_audio_muted(&self, _muted: bool) -> crate::Result<AttachResponse> {
    Self::noop("no native audio on desktop")
  }
  pub fn set_aspect(&self, _slot: u8, _mode: &str) -> crate::Result<AttachResponse> {
    Self::noop("no native surface on desktop")
  }

  pub fn set_video_transform(&self, _slot: u8, _x: f32, _y: f32, _w: f32, _h: f32) -> crate::Result<AttachResponse> {
    Self::noop("no native surface on desktop")
  }
  pub fn set_orientation(&self, _landscape: bool) -> crate::Result<AttachResponse> {
    Self::noop("no orientation lock on desktop")
  }
  pub fn set_status_bar(&self, _light_theme: bool, _setting: Option<String>) -> crate::Result<AttachResponse> {
    Self::noop("no system bars on desktop")
  }
  pub fn read_clipboard(&self) -> crate::Result<AttachResponse> {
    Self::noop("no native clipboard on desktop")
  }
  pub fn clipboard_poll(&self, _seq: i64, _since: i64) -> crate::Result<ClipPoll> {
    Ok(ClipPoll::default())
  }
  pub fn write_clipboard(&self, _text: &str) -> crate::Result<AttachResponse> {
    Self::noop("no native clipboard on desktop")
  }
  pub fn received_dirs(&self) -> crate::Result<ReceivedDirs> {
    Ok(ReceivedDirs::default())
  }
  pub fn finish_received(&self, _paths: &[std::path::PathBuf], _name: &str) -> crate::Result<PublishedFile> {
    Ok(PublishedFile { error: "no public Downloads on desktop".into(), ..Default::default() })
  }
  pub fn copy_awake(&self, _on: bool) -> crate::Result<()> {
    Ok(())
  }
  pub fn open_download(&self, _uri: &str, _mime: &str) -> crate::Result<AttachResponse> {
    Self::noop("no file opener on desktop")
  }
  pub fn share_download(&self, _uri: &str, _mime: &str) -> crate::Result<AttachResponse> {
    Self::noop("no share sheet on desktop")
  }
  pub fn screen_refresh_rate(&self) -> crate::Result<AttachResponse> {
    Self::noop("no native display query on desktop")
  }
  pub fn gamepad_battery(&self) -> crate::Result<AttachResponse> {
    Self::noop("no native gamepad battery on desktop")
  }
  pub fn get_video_size(&self, _slot: u8) -> crate::Result<AttachResponse> {
    Self::noop("no native surface on desktop")
  }
  pub fn set_pointer_capture(&self, _on: bool) -> crate::Result<AttachResponse> {
    Self::noop("no pointer capture on desktop")
  }
  pub fn pip_supported(&self) -> crate::Result<AttachResponse> {
    Self::noop("no picture-in-picture on desktop")
  }
  pub fn pip_enter(&self) -> crate::Result<AttachResponse> {
    Self::noop("no picture-in-picture on desktop")
  }
  pub fn pip_set_auto(&self, _on: bool) -> crate::Result<AttachResponse> {
    Self::noop("no picture-in-picture on desktop")
  }
  pub fn get_wallpaper_avatar(&self) -> crate::Result<AttachResponse> {
    Self::noop("no wallpaper avatar on desktop")
  }

  // ---- W4-mic no-ops (desktop has no AudioRecord) ----------------------------

  pub fn mic_start(&self) -> crate::Result<AttachResponse> {
    Self::noop("no microphone capture on desktop")
  }

  pub fn mic_stop(&self) -> crate::Result<AttachResponse> {
    Self::noop("no microphone capture on desktop")
  }

  pub fn poll_mic_frame(&self) -> crate::Result<Vec<u8>> {
    Ok(Vec::new())
  }

  // ---- Voice-call no-ops (the desktop app has its own SDL3 player and ringer) ----

  pub fn voice_feed(&self, _pcm: &[u8]) -> crate::Result<AttachResponse> {
    Self::noop("no call audio on desktop")
  }

  pub fn voice_stop(&self) -> crate::Result<AttachResponse> {
    Self::noop("no call audio on desktop")
  }

  pub fn ring_start(&self, _pcm: &[u8], _system: bool) -> crate::Result<AttachResponse> {
    Self::noop("no ringer on desktop")
  }

  pub fn ring_stop(&self) -> crate::Result<AttachResponse> {
    Self::noop("no ringer on desktop")
  }

  pub fn call_notify(&self, _title: &str, _body: &str) -> crate::Result<AttachResponse> {
    Self::noop("no call notification on desktop")
  }

  pub fn call_service(&self, _on: bool) -> crate::Result<AttachResponse> {
    Self::noop("no call service on desktop")
  }

  pub fn call_notify_clear(&self) -> crate::Result<AttachResponse> {
    Self::noop("no call notification on desktop")
  }

  // ---- In-app update no-ops (Android-only; the UI never offers it elsewhere) ----

  pub fn update_download(&self, _url: &str, _version: &str, _size: u64) -> crate::Result<AttachResponse> {
    Self::noop("no in-app update on desktop")
  }
  pub fn update_cancel(&self) -> crate::Result<AttachResponse> {
    Self::noop("no in-app update on desktop")
  }
  pub fn update_status(&self, _version: &str, _size: u64) -> crate::Result<UpdateStatus> {
    Ok(UpdateStatus::default())
  }
  pub fn update_install(&self, _version: &str) -> crate::Result<UpdateInstall> {
    Ok(UpdateInstall { error: "no in-app update on desktop".into(), ..Default::default() })
  }
}
