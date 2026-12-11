//! Session driver: builds engine `Config` from a `Profile`, runs `RdpClient` on a
//! dedicated thread, and pumps framebuffer/control events to the GUI.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Context as _;

use crate::profile::Profile;

/// Full framebuffer in egui colors. The UI copies only the dirty rectangle.
pub struct SharedFrame {
    inner: Mutex<FrameInner>,
    dirty: AtomicBool,
}

struct FrameInner {
    width: u16,
    height: u16,
    pixels: Vec<egui::Color32>,
    /// Inclusive dirty box. `None` once the UI has copied it.
    region: Option<DirtyRect>,
}

#[derive(Clone, Copy)]
struct DirtyRect {
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
}

impl DirtyRect {
    fn full(width: u16, height: u16) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width.saturating_sub(1),
            bottom: height.saturating_sub(1),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn covers(self, width: u16, height: u16) -> bool {
        self.left == 0
            && self.top == 0
            && u32::from(self.right) + 1 == u32::from(width)
            && u32::from(self.bottom) + 1 == u32::from(height)
    }
}

pub struct FrameBuf {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<egui::Color32>,
}

/// Pixels the UI should upload. `full` replaces the texture; otherwise the
/// rectangle is blitted at `(x, y)`.
pub struct FrameUpload {
    pub width: u16,
    pub height: u16,
    pub full: bool,
    pub x: usize,
    pub y: usize,
    pub region_width: usize,
    pub region_height: usize,
    pub pixels: Vec<egui::Color32>,
}

impl SharedFrame {
    fn new() -> Self {
        Self {
            inner: Mutex::new(FrameInner {
                width: 0,
                height: 0,
                pixels: Vec::new(),
                region: None,
            }),
            dirty: AtomicBool::new(false),
        }
    }

    fn blit(&self, update: ironrdp::client::rdp::DesktopUpdate) {
        let (buffer, width, height, region) = update.into_parts();
        let mut frame = self.inner.lock().expect("frame lock");
        let resized = frame.width != width.get() || frame.height != height.get();
        if resized {
            frame.width = width.get();
            frame.height = height.get();
            frame.pixels =
                vec![egui::Color32::BLACK; usize::from(width.get()) * usize::from(height.get())];
        }
        let stride = usize::from(frame.width);
        for (row, y) in (region.top..=region.bottom).enumerate() {
            let row_width = usize::from(region.right - region.left + 1);
            let src = &buffer[row * row_width..(row + 1) * row_width];
            let dst_start = usize::from(y) * stride + usize::from(region.left);
            let dst = &mut frame.pixels[dst_start..dst_start + src.len()];
            for (d, s) in dst.iter_mut().zip(src.iter()) {
                // Engine packs 0x00RRGGBB; egui wants RGBA.
                *d = egui::Color32::from_rgb(
                    ((s >> 16) & 0xFF) as u8,
                    ((s >> 8) & 0xFF) as u8,
                    (s & 0xFF) as u8,
                );
            }
        }
        let piece = DirtyRect {
            left: region.left,
            top: region.top,
            right: region.right,
            bottom: region.bottom,
        };
        // A resize leaves the rest of the buffer black; the UI has to upload
        // that too, not just the rectangle that arrived.
        frame.region = Some(if resized {
            DirtyRect::full(frame.width, frame.height)
        } else {
            match frame.region {
                Some(have) => have.union(piece),
                None => piece,
            }
        });
        self.dirty.store(true, Ordering::Release);
    }

    /// Copies the dirty rectangle and clears it. The shared buffer stays: the
    /// next update is a diff against it.
    pub fn take_upload(&self) -> Option<FrameUpload> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        let mut frame = self.inner.lock().expect("frame lock");
        let rect = frame.region.take()?;
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        let stride = usize::from(frame.width);
        let region_width = usize::from(rect.right - rect.left) + 1;
        let region_height = usize::from(rect.bottom - rect.top) + 1;
        let mut pixels = Vec::with_capacity(region_width * region_height);
        for y in usize::from(rect.top)..=usize::from(rect.bottom) {
            let start = y * stride + usize::from(rect.left);
            pixels.extend_from_slice(&frame.pixels[start..start + region_width]);
        }
        Some(FrameUpload {
            width: frame.width,
            height: frame.height,
            full: rect.covers(frame.width, frame.height),
            x: usize::from(rect.left),
            y: usize::from(rect.top),
            region_width,
            region_height,
            pixels,
        })
    }

    /// Full framebuffer copy for the `RDP_DUMP_FRAME` diagnostic.
    pub fn copy_full(&self) -> Option<FrameBuf> {
        let frame = self.inner.lock().expect("frame lock");
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        Some(FrameBuf {
            width: frame.width,
            height: frame.height,
            pixels: frame.pixels.clone(),
        })
    }

    pub fn inner_size(&self) -> (u16, u16) {
        let frame = self.inner.lock().expect("frame lock");
        (frame.width, frame.height)
    }
}

#[derive(Debug)]
pub enum SessionEvent {
    Connected,
    LoginComplete,
    Failed {
        error: String,
    },
    Terminated {
        reason: String,
    },
    Pointer(ironrdp::client::rdp::RdpOutputEvent),
    AutoReconnecting {
        attempt: u32,
        maximum: u32,
    },
    AutoReconnected,
    ResizeFallback {
        reason: ironrdp::client::rdp::DisplayResizeFallbackReason,
    },
    Note {
        text: String,
    },
}

pub struct SessionHandle {
    pub input: ironrdp::client::rdp::RdpInputSender,
    pub frame: Arc<SharedFrame>,
    pub events: std::sync::mpsc::Receiver<SessionEvent>,
    /// Keeps the OS clipboard bridge (and its thread) alive for the session.
    pub _clipboard: Option<crate::cliprdr::LinuxClipboard>,
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        // Hard cancel: works during connect and when the queue is full.
        self.input.request_close();
    }
}

pub fn start(profile: &Profile, ctx: egui::Context) -> anyhow::Result<SessionHandle> {
    let config = build_config(profile)?;

    let (output_tx, mut output_rx) = ironrdp::client::output_channel::output_channel(64);
    let mut client = ironrdp::client::rdp::RdpClient::new(config, output_tx)
        .with_desktop_updates()
        .with_auto_reconnect(profile.reconnect_attempts.max(1));

    let (event_tx, event_rx) = std::sync::mpsc::channel::<SessionEvent>();

    // Drive redirection: share a local folder as a drive on the remote side.
    let mut clipboard_staging_root = None;
    if let Some(root) = share_folder(profile) {
        match std::fs::canonicalize(&root) {
            Ok(canonical) => {
                let factory = ironrdp_rdpdr_native::backend::NixRdpdrBackendFactory::new(
                    canonical.to_string_lossy().into_owned(),
                )
                .with_drive(1, "RDPShare".to_owned());
                client = client.with_rdpdr_backend_factory(Box::new(factory));
                clipboard_staging_root = Some(canonical.clone());
                tracing::info!(
                    "sharing local folder {} as drive RDPShare",
                    canonical.display()
                );
            }
            Err(error) => {
                let message = format!(
                    "Shared folder {root:?} unavailable: {error}; drive redirection disabled"
                );
                tracing::warn!("{message}");
                let _ = event_tx.send(SessionEvent::Note { text: message });
            }
        }
    }

    // Clipboard: OS bridge thread forwards engine messages into the session.
    let mut clipboard = None;
    if profile.clipboard {
        let (proxy, rx) = crate::clipboard::QueuedCliprdrProxy::new();
        match crate::cliprdr::LinuxClipboard::with_staging_root(proxy, clipboard_staging_root) {
            Ok(os_clipboard) => {
                crate::clipboard::spawn_clipboard_forwarder(rx, client.input_sender());
                client = client.with_cliprdr_backend_factory(os_clipboard.backend_factory());
                clipboard = Some(os_clipboard);
            }
            Err(error) => {
                let message = format!("Clipboard redirection unavailable: {error}");
                tracing::warn!(%message);
                let _ = event_tx.send(SessionEvent::Note { text: message });
            }
        }
    }

    let input = client.input_sender();
    let frame = Arc::new(SharedFrame::new());
    let frame_pump = Arc::clone(&frame);

    std::thread::Builder::new()
        .name("rdp-session".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                // `run()` is not Send (holds the clipboard backend factory across
                // awaits), so drive it on a LocalSet alongside the output pump.
                let local = tokio::task::LocalSet::new();
                local
                    .run_until(async move {
                        let runner = tokio::task::spawn_local(client.run());
                        while let Some(event) = output_rx.recv().await {
                            let (mut stop, mut paint) =
                                apply_output_event(event, &frame_pump, &event_tx);
                            // AVC444 is two planes. Apply what is already queued, then
                            // wake the UI once. Cap it so a saturated queue still paints.
                            let mut drained = 1u8;
                            while !stop && drained < 8 {
                                let next = tokio::select! {
                                    biased;
                                    event = output_rx.recv() => Drain::Event(event),
                                    _ = std::future::ready(()) => Drain::Idle,
                                };
                                match next {
                                    Drain::Event(Some(event)) => {
                                        drained += 1;
                                        let (next_stop, next_paint) =
                                            apply_output_event(event, &frame_pump, &event_tx);
                                        stop |= next_stop;
                                        paint |= next_paint;
                                    }
                                    Drain::Event(None) => stop = true,
                                    Drain::Idle => break,
                                }
                            }
                            if paint {
                                ctx.request_repaint();
                            }
                            if stop {
                                break;
                            }
                        }
                        // Pump broke (session ended); make sure the engine task is joined.
                        let _ = runner.await;
                    })
                    .await;
            });
        })
        .context("spawn session thread")?;

    Ok(SessionHandle {
        input,
        frame,
        events: event_rx,
        _clipboard: clipboard,
    })
}

enum Drain {
    Event(Option<ironrdp::client::rdp::RdpOutputEvent>),
    Idle,
}

/// `(stop the pump, wake the UI)`.
fn apply_output_event(
    event: ironrdp::client::rdp::RdpOutputEvent,
    frame: &SharedFrame,
    event_tx: &std::sync::mpsc::Sender<SessionEvent>,
) -> (bool, bool) {
    use ironrdp::client::rdp::RdpOutputEvent as E;
    match event {
        E::DesktopUpdate(update) => {
            frame.blit(update);
            (false, true)
        }
        E::Image {
            buffer,
            width,
            height,
        } => {
            let full = ironrdp::pdu::geometry::InclusiveRectangle {
                left: 0,
                top: 0,
                right: width.get().saturating_sub(1),
                bottom: height.get().saturating_sub(1),
            };
            if let Some(update) =
                ironrdp::client::rdp::DesktopUpdate::new(buffer, width, height, full)
            {
                frame.blit(update);
            }
            (false, true)
        }
        E::Connected => {
            let _ = event_tx.send(SessionEvent::Connected);
            (false, true)
        }
        E::LoginComplete => {
            let _ = event_tx.send(SessionEvent::LoginComplete);
            (false, false)
        }
        E::ConnectionFailure(error) => {
            let message = anyhow_error_string(&error);
            tracing::error!("connection failed: {message}");
            let _ = event_tx.send(SessionEvent::Failed { error: message });
            (false, true)
        }
        E::Terminated(result) => {
            let reason = match result {
                Ok(reason) => format!("disconnected: {reason:?}"),
                Err(error) => anyhow_error_string(&error),
            };
            tracing::warn!("session ended: {reason}");
            let _ = event_tx.send(SessionEvent::Terminated { reason });
            (true, true)
        }
        E::AutoReconnecting {
            attempt,
            maximum_attempts,
            response,
            ..
        } => {
            let _ = response.send(ironrdp::client::rdp::AutoReconnectDecision::Continue);
            let _ = event_tx.send(SessionEvent::AutoReconnecting {
                attempt,
                maximum: maximum_attempts,
            });
            (false, false)
        }
        E::AutoReconnected => {
            let _ = event_tx.send(SessionEvent::AutoReconnected);
            (false, true)
        }
        E::PostLogonDisplayRedraw => {
            tracing::debug!("engine: post-logon display redraw");
            (false, false)
        }
        E::MalformedBitmapDisplayRedraw => {
            tracing::warn!("engine: malformed bitmap → full redraw");
            (false, false)
        }
        E::DisplayResizeFallback(reason) => {
            tracing::debug!("resize fallback: {reason:?}");
            let _ = event_tx.send(SessionEvent::ResizeFallback { reason });
            (false, false)
        }
        // Pointer, RAIL windowing, RDPEI state, redraw notices: pass through.
        other => {
            let _ = event_tx.send(SessionEvent::Pointer(other));
            (false, false)
        }
    }
}

fn anyhow_error_string(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

pub fn monitor_layout(
    count: u8,
    width: u32,
    height: u32,
) -> anyhow::Result<ironrdp::displaycontrol::pdu::DisplayControlMonitorLayout> {
    use ironrdp::displaycontrol::pdu::{DisplayControlMonitorLayout, MonitorLayoutEntry};

    let count = count.clamp(1, 4);
    let (width, height) = MonitorLayoutEntry::adjust_display_size(width, height);
    let mut monitors = Vec::with_capacity(usize::from(count));
    for index in 0..count {
        let left = i32::from(index) * i32::try_from(width)?;
        let monitor = if index == 0 {
            MonitorLayoutEntry::new_primary(width, height)?
        } else {
            MonitorLayoutEntry::new_secondary(width, height)?
        }
        .with_position(left, 0)?;
        monitors.push(monitor);
    }
    Ok(DisplayControlMonitorLayout::new(&monitors)?)
}

pub fn initial_monitor_data(
    count: u8,
    width: u32,
    height: u32,
) -> anyhow::Result<ironrdp::pdu::gcc::ClientMonitorData> {
    use ironrdp::pdu::gcc::{ClientMonitorData, Monitor, MonitorFlags};

    let layout = monitor_layout(count, width, height)?;
    let monitors = layout
        .monitors()
        .iter()
        .map(|monitor| {
            let (left, top) = monitor.position().unwrap_or_default();
            let (width, height) = monitor.dimensions();
            Monitor {
                left,
                top,
                right: left
                    .saturating_add(i32::try_from(width).unwrap_or(i32::MAX))
                    .saturating_sub(1),
                bottom: top
                    .saturating_add(i32::try_from(height).unwrap_or(i32::MAX))
                    .saturating_sub(1),
                flags: if monitor.is_primary() {
                    MonitorFlags::PRIMARY
                } else {
                    MonitorFlags::empty()
                },
            }
        })
        .collect();
    Ok(ClientMonitorData { monitors })
}

/// `Profile` → engine `ConfigBuilder`.
pub fn desktop_size(profile: &Profile) -> (u16, u16) {
    let count = profile.monitor_count.clamp(1, 4);
    let (mut width, height) = match profile.desktop {
        crate::profile::DesktopMode::FitWindow => (1600u16, 900u16),
        crate::profile::DesktopMode::Fixed { width, height } => (width, height),
    };
    width = width.min(u16::MAX / u16::from(count));
    (width * u16::from(count), height)
}

pub fn build_config(profile: &Profile) -> anyhow::Result<ironrdp::client::config::Config> {
    use ironrdp::client::config::{ConfigBuilder, Destination, TransportKind};

    let destination = Destination::new(&profile.address)
        .with_context(|| format!("invalid address: {}", profile.address))?;

    let (username, domain) = split_username(&profile.username);

    let (width, height) = desktop_size(profile);

    let mut builder = ConfigBuilder::new()
        .with_destination(destination)
        .with_username(username.clone())
        .with_password(profile.password.clone())
        .with_color_depth(profile.color_depth)
        .with_desktop_width(width)
        .with_desktop_height(height)
        .with_monitor_layout(initial_monitor_data(
            profile.monitor_count,
            u32::from(width) / u32::from(profile.monitor_count.clamp(1, 4)),
            u32::from(height),
        )?)
        .with_compression(profile.compression)
        .with_lossy_compression(true)
        .with_performance_flags(perf_flags(&profile.perf))
        // mstsc-style client identification (required by the engine).
        .with_client_build(22621)
        .with_client_name(client_name())
        .with_client_dir("C:\\Windows\\System32\\mstscax.dll".to_owned())
        .with_platform(ironrdp::pdu::rdp::capability_sets::MajorPlatformType::UNIX)
        // Advertise EGFX and attach the bundled OpenH264 decoder. Without this the
        // server is forced onto raw bitmaps, which stall the socket on scroll.
        .with_h264_decoder(ironrdp::client::h264::H264DecoderFactory::platform_default());

    builder = builder.with_clipboard(if profile.clipboard {
        ironrdp::client::config::ClipboardType::Enable
    } else {
        ironrdp::client::config::ClipboardType::Disable
    });

    tracing::debug!(
        "NLA credentials: user={username:?} domain={domain:?} password={} chars",
        profile.password.chars().count()
    );

    if !domain.is_empty() {
        builder = builder.with_domain(domain);
    }

    if profile.validate_tls {
        builder = builder.with_certificate_validation(ironrdp_tls::CertificateValidation::Strict);
    }

    #[cfg(feature = "audio")]
    {
        builder = builder
            .with_sound(profile.audio)
            .with_audio_capture(profile.audio_capture);
    }

    if let Some(gateway) = &profile.gateway {
        builder = builder
            .with_transport(TransportKind::Gateway {
                endpoint: gateway.address.clone(),
                prefer_direct: false,
            })
            .with_gateway_username(gateway.username.clone())
            .with_gateway_password(gateway.password.clone());
    }

    if !profile.remote_app.is_empty() {
        builder = builder
            .with_remote_application_mode(true)
            .with_alternate_shell(profile.remote_app.clone());
        if !profile.remote_app_dir.is_empty() {
            builder = builder.with_work_dir(profile.remote_app_dir.clone());
        }
    }

    if profile.administrative_session {
        builder = builder.with_administrative_session(true);
    }

    if share_folder(profile).is_some() {
        builder = builder.with_rdpdr(true);
    }

    let config = builder.build()?;
    Ok(config)
}

/// `DOMAIN\user` → (user, domain). UPN form (`user@domain`) is passed through as-is.
fn split_username(username: &str) -> (String, String) {
    match username.rsplit_once('\\') {
        Some((domain, user)) if !domain.is_empty() && !user.is_empty() => {
            (user.to_owned(), domain.to_owned())
        }
        _ => (username.to_owned(), String::new()),
    }
}

/// The local folder to redirect, if configured (empty string → none).
fn share_folder(profile: &Profile) -> Option<String> {
    profile
        .share_folder
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(|f| {
            if let Some(rest) = f.strip_prefix('~') {
                let rest = rest.strip_prefix('/').unwrap_or(rest);
                dirs::home_dir()
                    .unwrap_or_default()
                    .join(rest)
                    .to_string_lossy()
                    .into_owned()
            } else {
                f.to_owned()
            }
        })
}

/// Local hostname for the RDP client-name field (mstsc sends its host name).
fn client_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rstsc".to_owned())
}

/// Profile booleans → PDU performance flags. Most bits *disable* a feature when
/// set, while font smoothing has an *enable* bit.
fn perf_flags(
    perf: &crate::profile::PerfFlags,
) -> ironrdp::pdu::rdp::client_info::PerformanceFlags {
    use ironrdp::pdu::rdp::client_info::PerformanceFlags as F;
    let mut flags = F::empty();
    if !perf.wallpaper {
        flags |= F::DISABLE_WALLPAPER;
    }
    if perf.font_smoothing {
        flags |= F::ENABLE_FONT_SMOOTHING;
    }
    if !perf.window_dragging {
        flags |= F::DISABLE_FULLWINDOWDRAG;
    }
    if !perf.menu_animations {
        flags |= F::DISABLE_MENUANIMATIONS;
    }
    if !perf.themes {
        flags |= F::DISABLE_THEMING;
    }
    if !perf.cursor_settings {
        flags |= F::DISABLE_CURSORSETTINGS;
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Full-frame update must not index out of bounds (regression: `..=` range
    /// panicked on the last row while holding the frame lock, which poisoned the
    /// mutex and aborted the UI thread → silent process exit after login).
    #[test]
    fn blit_full_frame() {
        let frame = SharedFrame::new();
        let w = 3u16;
        let h = 2u16;
        // 0x00RRGGBB packed: row 0 = red/green/blue, row 1 = white/black/gray.
        let buffer = vec![0xFF0000, 0x00FF00, 0x0000FF, 0xFFFFFF, 0x000000, 0x808080];
        let region = ironrdp::pdu::geometry::InclusiveRectangle {
            left: 0,
            top: 0,
            right: w - 1,
            bottom: h - 1,
        };
        let update = ironrdp::client::rdp::DesktopUpdate::new(
            buffer,
            w.try_into().unwrap(),
            h.try_into().unwrap(),
            region,
        )
        .expect("valid update");
        frame.blit(update);

        assert_eq!(frame.inner_size(), (w, h));
        let buf = frame.inner.lock().unwrap();
        assert_eq!(buf.pixels[0], egui::Color32::from_rgb(0xFF, 0x00, 0x00));
        assert_eq!(buf.pixels[5], egui::Color32::from_rgb(0x80, 0x80, 0x80));
    }

    /// A partial update must land at the right offset in the framebuffer.
    #[test]
    fn blit_partial_region() {
        let frame = SharedFrame::new();
        let (w, h) = (4u16, 4u16);
        let full = ironrdp::pdu::geometry::InclusiveRectangle {
            left: 0,
            top: 0,
            right: w - 1,
            bottom: h - 1,
        };
        frame.blit(
            ironrdp::client::rdp::DesktopUpdate::new(
                vec![0x112233; usize::from(w) * usize::from(h)],
                w.try_into().unwrap(),
                h.try_into().unwrap(),
                full,
            )
            .unwrap(),
        );
        let patch = ironrdp::pdu::geometry::InclusiveRectangle {
            left: 1,
            top: 2,
            right: 2,
            bottom: 2,
        };
        frame.blit(
            ironrdp::client::rdp::DesktopUpdate::new(
                vec![0xABCDEF; 2],
                w.try_into().unwrap(),
                h.try_into().unwrap(),
                patch,
            )
            .unwrap(),
        );
        let buf = frame.inner.lock().unwrap();
        assert_eq!(
            buf.pixels[2 * 4 + 1],
            egui::Color32::from_rgb(0xAB, 0xCD, 0xEF)
        );
        assert_eq!(
            buf.pixels[2 * 4 + 2],
            egui::Color32::from_rgb(0xAB, 0xCD, 0xEF)
        );
        assert_eq!(
            buf.pixels[2 * 4 + 3],
            egui::Color32::from_rgb(0x11, 0x22, 0x33)
        );
        assert_eq!(
            buf.pixels[1 * 4 + 1],
            egui::Color32::from_rgb(0x11, 0x22, 0x33)
        );
    }

    /// The upload copies the dirty box and leaves the shared buffer in place
    /// (regression: `take` reset it, so the next blit reallocated black and
    /// the UI flickered). Two regions before the UI reads become one box.
    #[test]
    fn upload_unions_dirty_rect_and_keeps_buffer() {
        let frame = SharedFrame::new();
        let (w, h) = (4u16, 4u16);
        let full = ironrdp::pdu::geometry::InclusiveRectangle {
            left: 0,
            top: 0,
            right: w - 1,
            bottom: h - 1,
        };
        frame.blit(
            ironrdp::client::rdp::DesktopUpdate::new(
                vec![0x111111; 16],
                w.try_into().unwrap(),
                h.try_into().unwrap(),
                full,
            )
            .unwrap(),
        );
        let first = frame.take_upload().unwrap();
        assert!(first.full);
        assert_eq!(first.pixels.len(), 16);
        assert!(frame.take_upload().is_none());

        let pixel = |x, y| ironrdp::pdu::geometry::InclusiveRectangle {
            left: x,
            top: y,
            right: x,
            bottom: y,
        };
        frame.blit(
            ironrdp::client::rdp::DesktopUpdate::new(
                vec![0xFFFFFF],
                w.try_into().unwrap(),
                h.try_into().unwrap(),
                pixel(0, 0),
            )
            .unwrap(),
        );
        frame.blit(
            ironrdp::client::rdp::DesktopUpdate::new(
                vec![0xFFFFFF],
                w.try_into().unwrap(),
                h.try_into().unwrap(),
                pixel(2, 1),
            )
            .unwrap(),
        );
        let second = frame.take_upload().unwrap();
        assert!(!second.full);
        assert_eq!((second.x, second.y), (0, 0));
        assert_eq!((second.region_width, second.region_height), (3, 2));
        assert_eq!(second.pixels[0], egui::Color32::from_rgb(0xFF, 0xFF, 0xFF));
        assert_eq!(
            second.pixels[1 * 3 + 2],
            egui::Color32::from_rgb(0xFF, 0xFF, 0xFF)
        );
        let buf = frame.inner.lock().unwrap();
        assert_eq!(buf.pixels[3], egui::Color32::from_rgb(0x11, 0x11, 0x11));
    }
}
#[cfg(test)]
mod monitor_tests {
    use super::*;

    #[test]
    fn monitor_layout_is_horizontal_and_clamped_to_supported_count() {
        let layout = monitor_layout(99, 1280, 720).unwrap();
        assert_eq!(layout.monitors().len(), 4);
        assert!(layout.monitors()[0].is_primary());
        assert_eq!(layout.monitors()[0].position(), Some((0, 0)));
        assert_eq!(layout.monitors()[1].position(), Some((1280, 0)));
        assert_eq!(layout.desktop_size(), (5120, 720));
    }
}
#[cfg(test)]
mod config_monitor_tests {
    use super::*;

    #[test]
    fn multi_monitor_config_uses_combined_width() {
        let mut profile = Profile::new("host");
        profile.monitor_count = 2;
        let config = build_config(&profile).unwrap();
        assert_eq!(desktop_size(&profile), (3200, 900));
    }
}
