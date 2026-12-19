use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};
use core_foundation::{base::TCFType, string::CFString, uuid::{CFUUID, CFUUIDCreateString, CFUUIDRef}};
use core_graphics::display::CGDisplay;
use screencapturekit::prelude::SCWindow;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};

use crate::{AudioFrame, CaptureConfig, CaptureEvent, CapturePixelFormat, CapturedFrame,
    CgFallbackCapturer, FrameData, Rect, ScreenCapturer};

/// Persist a display UUID: CoreGraphics display IDs can change after reconnection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DisplayTarget {
    #[default]
    Primary,
    All,
    Display { uuid: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub primary: bool,
    pub x: f64,
    pub y: f64,
    pub width: u32,
    pub height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

/// Read desktop topology without changing display modes or asking for capture access.
pub fn list_displays() -> Result<Vec<DisplayInfo>> {
    active_displays()?.context("No active displays")
}

fn active_displays() -> Result<Option<Vec<DisplayInfo>>> {
    let ids = CGDisplay::active_displays().map_err(|e| anyhow::anyhow!("List displays: {e:?}"))?;
    let displays = describe_displays(ids)?;
    Ok((!displays.is_empty()).then_some(displays))
}

/// Connected desktop geometry is available while displays sleep, before capture begins.
pub fn list_connected_displays() -> Result<Vec<DisplayInfo>> {
    extern "C" {
        fn CGGetOnlineDisplayList(max_displays: u32, displays: *mut u32, count: *mut u32) -> i32;
    }
    let mut count = 0;
    let result = unsafe { CGGetOnlineDisplayList(0, std::ptr::null_mut(), &mut count) };
    anyhow::ensure!(result == 0, "List connected displays: {result}");
    let mut ids = vec![0; count as usize];
    let result = unsafe { CGGetOnlineDisplayList(count, ids.as_mut_ptr(), &mut count) };
    anyhow::ensure!(result == 0, "List connected displays: {result}");
    ids.truncate(count as usize);
    let displays = describe_displays(ids)?;
    anyhow::ensure!(!displays.is_empty(), "No connected displays");
    Ok(displays)
}

fn describe_displays(ids: Vec<u32>) -> Result<Vec<DisplayInfo>> {
    extern "C" {
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> CFUUIDRef;
    }
    let main = CGDisplay::main().id;
    let mut displays = Vec::new();
    for id in ids {
        let display = CGDisplay::new(id);
        // A mirror presents the same desktop, not an additional workspace.
        if display.mirrors_display() != 0 { continue; }
        let bounds = display.bounds();
        let mode = display.display_mode().context("Display mode unavailable")?;
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 { continue; }
        let uuid = unsafe {
            let raw = CGDisplayCreateUUIDFromDisplayID(id);
            anyhow::ensure!(!raw.is_null(), "Display UUID unavailable");
            let uuid = CFUUID::wrap_under_create_rule(raw);
            CFString::wrap_under_create_rule(CFUUIDCreateString(std::ptr::null(), uuid.as_concrete_TypeRef())).to_string()
        };
        displays.push(DisplayInfo {
            id, uuid, primary: id == main, x: bounds.origin.x, y: bounds.origin.y,
            width: bounds.size.width as u32, height: bounds.size.height as u32,
            pixel_width: mode.pixel_width() as u32, pixel_height: mode.pixel_height() as u32,
        });
    }
    displays.sort_by(|a, b| b.primary.cmp(&a.primary).then_with(|| a.x.total_cmp(&b.x)).then_with(|| a.y.total_cmp(&b.y)));
    Ok(displays)
}

#[derive(Debug, Clone)]
pub struct DisplayArea {
    pub display: DisplayInfo,
    pub rect: Rect,
}

/// Source bounds use signed global macOS points; destination bounds use RDP pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayGeometry {
    pub pixels: (f64, f64, f64, f64),
    pub logical: (f64, f64, f64, f64),
}

#[derive(Debug, Clone)]
pub struct DesktopLayout {
    pub available: Vec<DisplayInfo>,
    pub target: DisplayTarget,
    pub areas: Vec<DisplayArea>,
    pub width: u32,
    pub height: u32,
    pub logical_size: (u32, u32),
    pub native_size: (u32, u32),
}

impl DesktopLayout {
    pub fn new(available: Vec<DisplayInfo>, target: &DisplayTarget, width: u32, height: u32) -> Result<Self> {
        let mut selected: Vec<_> = available.iter().filter(|d| match target {
            DisplayTarget::Primary => d.primary,
            DisplayTarget::All => true,
            DisplayTarget::Display { uuid } => d.uuid == *uuid,
        }).cloned().collect();
        let target = if selected.is_empty() {
            // A disconnected selection must not make the remaining desktop inaccessible.
            selected.push(available.iter().find(|d| d.primary).or(available.first()).context("No active displays")?.clone());
            DisplayTarget::Primary
        } else { target.clone() };
        let left = selected.iter().map(|d| d.x).fold(f64::INFINITY, f64::min);
        let top = selected.iter().map(|d| d.y).fold(f64::INFINITY, f64::min);
        let right = selected.iter().map(|d| d.x + d.width as f64).fold(f64::NEG_INFINITY, f64::max);
        let bottom = selected.iter().map(|d| d.y + d.height as f64).fold(f64::NEG_INFINITY, f64::max);
        let logical_size = ((right - left) as u32, (bottom - top) as u32);
        let density = selected.iter().map(|d| d.pixel_width as f64 / d.width as f64).fold(1.0, f64::max);
        let native_size = ((logical_size.0 as f64 * density) as u32, (logical_size.1 as f64 * density) as u32);
        let width = if width == 0 { native_size.0 } else { width };
        let height = if height == 0 { native_size.1 } else { height };
        let scale = (width as f64 / logical_size.0 as f64).min(height as f64 / logical_size.1 as f64);
        let ox = (width as f64 - logical_size.0 as f64 * scale) / 2.0;
        let oy = (height as f64 - logical_size.1 as f64 * scale) / 2.0;
        let single = selected.len() == 1;
        let areas = selected.into_iter().map(|display| {
            // SCK supplies the exact letterbox geometry in single-display mode.
            let rect = if single { Rect { x: 0, y: 0, width, height } } else {
                let x = (ox + (display.x - left) * scale).round() as u32;
                let y = (oy + (display.y - top) * scale).round() as u32;
                let right = (ox + (display.x + display.width as f64 - left) * scale).round() as u32;
                let bottom = (oy + (display.y + display.height as f64 - top) * scale).round() as u32;
                Rect { x, y, width: right - x, height: bottom - y }
            };
            DisplayArea { display, rect }
        }).collect();
        Ok(Self { available, target, areas, width, height, logical_size, native_size })
    }
}

// The encoder and the idle repaint cache can still hold the last immutable image.
// Each alternating buffer needs this frame's changes plus those from the previous frame.
#[derive(Default)]
struct CompositeCanvas {
    buffers: [Bytes; 2],
    previous: Vec<Rect>,
    pending: Vec<Rect>,
}

/// One stream per selected display. Single-display NV12 stays zero-copy; multiple
/// BGRA streams are placed into one canvas so every RDP client can access all screens.
pub struct DesktopCapturer {
    pub layout: DesktopLayout,
    streams: Vec<ScreenCapturer>,
    frames: Vec<Option<CapturedFrame>>,
    canvas: CompositeCanvas,
    geometry: Vec<DisplayGeometry>,
    config: CaptureConfig,
    excluded_window_ids: Vec<u32>,
    next_composite_at: tokio::time::Instant,
}

impl DesktopCapturer {
    pub async fn new(config: CaptureConfig, target: &DisplayTarget, audio_tx: Option<mpsc::Sender<AudioFrame>>,
        stop_requested: Arc<Notify>, wait_for_wake: bool, excluded_window_ids: &[u32]) -> Result<Self> {
        Self::with_window_source(config, target, audio_tx, stop_requested, wait_for_wake,
            || std::future::ready(Ok(excluded_window_ids.to_vec()))).await
    }

    /// Resolve all covers before opening any stream. During wake or mirroring,
    /// AppKit may replace a window before ScreenCaptureKit lists its replacement.
    pub async fn with_window_source<Fut>(
        config: CaptureConfig, target: &DisplayTarget, audio_tx: Option<mpsc::Sender<AudioFrame>>,
        stop_requested: Arc<Notify>, wait_for_wake: bool, mut window_ids: impl FnMut() -> Fut,
    ) -> Result<Self>
    where
        Fut: std::future::Future<Output = Result<Vec<u32>>>,
    {
        let mut excluded_window_ids = window_ids().await?;
        let excluded_windows = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !excluded_window_ids.is_empty() {
                let content = tokio::task::spawn_blocking(crate::shareable_content).await??;
                let windows: Vec<SCWindow> = content.windows().into_iter()
                    .filter(|window| excluded_window_ids.contains(&window.window_id()))
                    .collect();
                if windows.len() == excluded_window_ids.len() {
                    return Ok::<_, anyhow::Error>(windows);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                excluded_window_ids = window_ids().await?;
            }
            Ok(Vec::new())
        }).await.context("Privacy windows are not available for capture exclusion")??;

        // CoreGraphics can still report no active screen during the same wake-up
        // interval in which ScreenCaptureKit reports no shareable display.
        let wake_timeout = std::time::Duration::from_secs(5);
        let start = tokio::time::Instant::now();
        let displays = if wait_for_wake {
            crate::wait_for_display(|| std::future::ready(active_displays()), wake_timeout).await?
        } else {
            list_displays()?
        };
        let layout = DesktopLayout::new(displays, target, config.width, config.height)?;
        let mut streams = Vec::new();
        let mut audio_tx = audio_tx;
        for area in &layout.areas {
            let id = area.display.id;
            let display = if wait_for_wake {
                let timeout = if streams.is_empty() { wake_timeout.saturating_sub(start.elapsed()) } else { wake_timeout };
                crate::wait_for_display(|| crate::query_display(Some(id)), timeout).await?
            } else {
                crate::query_display(Some(id)).await?.context("Selected display is not shareable")?
            };
            let mut tile_config = config.clone();
            tile_config.width = area.rect.width;
            tile_config.height = area.rect.height;
            if layout.areas.len() > 1 { tile_config.pixel_format = CapturePixelFormat::Bgra; }
            streams.push(ScreenCapturer::for_display(tile_config, audio_tx.take(), Arc::clone(&stop_requested), display, &excluded_windows).await?);
        }
        let frames = (0..streams.len()).map(|_| None).collect();
        Ok(Self { layout, streams, frames, canvas: CompositeCanvas::default(), geometry: Vec::new(), config,
            excluded_window_ids, next_composite_at: tokio::time::Instant::now() })
    }

    pub fn geometry(&self) -> &[DisplayGeometry] { &self.geometry }
    pub fn excluded_window_ids(&self) -> &[u32] { &self.excluded_window_ids }
    pub fn is_composite(&self) -> bool { self.streams.len() > 1 }
    pub fn pixel_format(&self) -> CapturePixelFormat {
        if self.is_composite() { CapturePixelFormat::Bgra } else { self.config.pixel_format }
    }

    fn record(&mut self, index: usize, frame: CapturedFrame, fallback: bool) {
        let area = &self.layout.areas[index];
        let (x, y, w, h) = if fallback { None } else { self.streams[index].content_rect() }
            .unwrap_or((0.0, 0.0, frame.width as f64, frame.height as f64));
        let (lw, lh) = if fallback { None } else { self.streams[index].logical_size() }
            .unwrap_or((area.display.width as f64, area.display.height as f64));
        if self.geometry.is_empty() {
            self.geometry = self.layout.areas.iter().map(|a| DisplayGeometry {
                pixels: (a.rect.x as f64, a.rect.y as f64, a.rect.width as f64, a.rect.height as f64),
                logical: (a.display.x, a.display.y, a.display.width as f64, a.display.height as f64),
            }).collect();
        }
        let geometry = DisplayGeometry {
            pixels: (area.rect.x as f64 + x, area.rect.y as f64 + y, w, h),
            logical: (area.display.x, area.display.y, lw, lh),
        };
        if self.frames.len() > 1 {
            let tile = &area.rect;
            let pending = &mut self.canvas.pending;
            let before = pending.len();
            if self.geometry[index] == geometry && self.frames[index].as_ref()
                .is_some_and(|old| (old.width, old.height) == (frame.width, frame.height))
            {
                for rect in &frame.dirty_rects {
                    let width = rect.width.min(tile.width.saturating_sub(rect.x));
                    let height = rect.height.min(tile.height.saturating_sub(rect.y));
                    if width != 0 && height != 0 {
                        pending.push(Rect { x: tile.x + rect.x, y: tile.y + rect.y, width, height });
                    }
                }
            }
            // Unknown damage or new geometry invalidates only this screen.
            if pending.len() == before { pending.push(tile.clone()); }
            crate::compact_dirty_rects(pending);
        }
        self.geometry[index] = geometry;
        self.frames[index] = Some(frame);
    }

    fn compose(&mut self) -> Option<CaptureEvent> {
        if self.frames.iter().any(Option::is_none) { return None; }
        if self.frames.len() == 1 { return self.frames[0].take().map(CaptureEvent::Frame); }
        let stride = self.layout.width as usize * 4;
        let canvas = &mut self.canvas;
        let first = canvas.buffers[0].is_empty();
        let mut changes = std::mem::take(&mut canvas.pending);
        let mut redraw = std::mem::take(&mut canvas.previous);
        let mut pixels = std::mem::take(&mut canvas.buffers[1]).try_into_mut().unwrap_or_default();
        if pixels.is_empty() {
            // First use, or an older frame is still in flight. Start with black gaps.
            pixels = BytesMut::zeroed(stride * self.layout.height as usize);
            redraw.clear();
            redraw.push(Rect { x: 0, y: 0, width: self.layout.width, height: self.layout.height });
        } else {
            redraw.extend_from_slice(&changes);
            crate::compact_dirty_rects(&mut redraw);
        }
        let mut timestamp_us = 0;
        for (area, frame) in self.layout.areas.iter().zip(&self.frames) {
            let frame = frame.as_ref().unwrap();
            let data = frame.data.as_bgra_bytes()?;
            let tile = &area.rect;
            for rect in &redraw {
                let x = tile.x.max(rect.x);
                let y = tile.y.max(rect.y);
                let right = (tile.x + tile.width).min(rect.x + rect.width);
                let bottom = (tile.y + tile.height).min(rect.y + rect.height);
                if x >= right || y >= bottom { continue; }
                let local_x = x - tile.x;
                let copy = (right - x).min(frame.width.saturating_sub(local_x)) as usize * 4;
                for row in y..bottom {
                    let start = row as usize * stride + x as usize * 4;
                    let dst = &mut pixels[start..start + (right - x) as usize * 4];
                    let local_y = row - tile.y;
                    if local_y >= frame.height || copy == 0 {
                        dst.fill(0);
                        continue;
                    }
                    let src = local_y as usize * frame.stride + local_x as usize * 4;
                    dst[..copy].copy_from_slice(&data[src..src + copy]);
                    dst[copy..].fill(0);
                }
            }
            timestamp_us = timestamp_us.max(frame.timestamp_us);
        }
        canvas.buffers[1] = std::mem::replace(&mut canvas.buffers[0], pixels.freeze());
        canvas.previous.clone_from(&changes);
        // Empty is the full-frame signal used by uncompressed GFX pacing.
        if first || self.layout.areas.iter().all(|area| changes.contains(&area.rect)) {
            changes.clear();
        }
        Some(CaptureEvent::Frame(CapturedFrame {
            width: self.layout.width, height: self.layout.height, stride, timestamp_us,
            data: FrameData::Raw(canvas.buffers[0].clone()), dirty_rects: changes,
        }))
    }

    pub async fn next_frame(&mut self) -> Option<CaptureEvent> {
        if self.is_composite() { tokio::time::sleep_until(self.next_composite_at).await; }
        loop {
            let (event, index, _) = futures_util::future::select_all(
                self.streams.iter_mut().map(|stream| Box::pin(stream.next_frame()))
            ).await;
            match event? {
                CaptureEvent::Idle => return Some(CaptureEvent::Idle),
                CaptureEvent::Frame(frame) => self.record(index, frame, false),
            }
            // The single-screen sender merges pending dirty rects with this frame.
            // Replacing it here would lose the older frame's changes.
            if !self.is_composite() {
                return self.compose();
            }
            // Use the most recent frame from each screen; one idle screen must not
            // hold back changes on another, nor erase its last complete image.
            for index in 0..self.streams.len() {
                if let Some(CaptureEvent::Frame(frame)) = self.streams[index].try_next_frame() {
                    self.record(index, frame, false);
                }
            }
            if let Some(frame) = self.compose() {
                self.next_composite_at = tokio::time::Instant::now()
                    + std::time::Duration::from_micros(1_000_000 / self.config.frame_rate.max(1) as u64);
                return Some(frame);
            }
        }
    }

    pub fn try_next_frame(&mut self) -> Option<CaptureEvent> {
        let mut changed = false;
        for index in 0..self.streams.len() {
            if let Some(CaptureEvent::Frame(frame)) = self.streams[index].try_next_frame() {
                self.record(index, frame, false);
                changed = true;
            }
        }
        if changed { self.compose() } else { None }
    }

    pub async fn set_frame_rate_async(&mut self, fps: u32) -> Result<()> {
        for stream in &self.streams { stream.set_frame_rate_async(fps).await?; }
        self.config.frame_rate = fps;
        Ok(())
    }

    pub fn close(&mut self) { for stream in &mut self.streams { stream.close(); } }

    /// Recovery must keep capturing the selected displays, including global origins.
    pub fn capture_fallback(&mut self) -> Option<CapturedFrame> {
        for index in 0..self.layout.areas.len() {
            let area = &self.layout.areas[index];
            let mut config = self.config.clone();
            config.width = area.rect.width;
            config.height = area.rect.height;
            let mut fallback = CgFallbackCapturer::new(&config);
            fallback.display_id = area.display.id;
            let frame = fallback.capture_frame()?;
            self.record(index, frame, true);
        }
        match self.compose()? { CaptureEvent::Frame(frame) => Some(frame), CaptureEvent::Idle => None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "uses real ScreenCaptureKit windows and capture; requires Screen Recording permission"]
    async fn capture_recovers_when_a_privacy_window_is_replaced() {
        assert!(crate::check_screen_recording_permission());
        let content = crate::shareable_content().unwrap();
        let visible = content.windows().into_iter().find(|window| window.is_on_screen() && window.window_layer() == 0)
            .expect("an on-screen window").window_id();
        // The old list still contains a retired window. A partial match must
        // neither start the stream nor fail the session before the next report.
        let mut reported = vec![visible, 0];
        let config = CaptureConfig { width: 640, height: 480, frame_rate: 5,
            pixel_format: CapturePixelFormat::Bgra, show_cursor: false };
        let mut capture = DesktopCapturer::with_window_source(
            config.clone(), &DisplayTarget::Primary, None, Arc::new(Notify::new()), false,
            || std::future::ready(Ok(std::mem::replace(&mut reported, vec![visible]))),
        ).await.unwrap();
        assert_eq!(capture.excluded_window_ids(), &[visible]);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let CaptureEvent::Idle = capture.next_frame().await.expect("capture stopped") {}
        }).await.expect("no frame after the window list was updated");
        drop(capture);

        let stale = [visible, 0];
        let missing = DesktopCapturer::new(
            config, &DisplayTarget::Primary, None, Arc::new(Notify::new()), false, &stale,
        );
        let result = tokio::time::timeout(std::time::Duration::from_secs(7), missing).await.unwrap();
        assert!(result.is_err_and(|error| error.to_string().contains("Privacy windows")));
    }

    #[tokio::test]
    #[ignore = "captures real screens; run explicitly with Screen Recording permission"]
    async fn selected_display_streams_report_matching_frame_geometry() {
        assert!(crate::check_screen_recording_permission(), "Screen Recording access is required; this test does not request it");
        let displays = list_displays().unwrap();
        let mut targets = displays.iter().map(|d| DisplayTarget::Display { uuid: d.uuid.clone() }).collect::<Vec<_>>();
        targets.push(DisplayTarget::All);
        for target in targets {
            let config = CaptureConfig { width: 640, height: 480, frame_rate: 5,
                pixel_format: CapturePixelFormat::Nv12Full, show_cursor: false };
            let mut capture = DesktopCapturer::new(config, &target, None, Arc::new(Notify::new()), false, &[]).await.unwrap();
            let frame = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if let CaptureEvent::Frame(frame) = capture.next_frame().await.expect("capture stopped") { break frame; }
                }
            }).await.expect("no captured frame");
            assert_eq!((frame.width, frame.height), (640, 480));
            assert_eq!(capture.geometry().len(), capture.layout.areas.len());
            for (geometry, area) in capture.geometry().iter().zip(&capture.layout.areas) {
                assert_eq!(geometry.logical, (area.display.x, area.display.y,
                    area.display.width as f64, area.display.height as f64));
                assert!(geometry.pixels.2 > 0.0 && geometry.pixels.3 > 0.0);
            }
            if capture.is_composite() {
                assert_eq!(frame.data.as_bgra_bytes().unwrap().len(), frame.stride * frame.height as usize);
            } else { assert!(matches!(frame.data, FrameData::PixelBuffer(_))); }
            // Exercise the same selected-display topology on the lock-screen fallback.
            let fallback = capture.capture_fallback().expect("CoreGraphics frame unavailable");
            assert_eq!((fallback.width, fallback.height), (640, 480));
            eprintln!("verified target={target:?} regions={}", capture.geometry().len());
        }
    }

    fn displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo { id: 1, uuid: "main".into(), primary: true, x: 0.0, y: 0.0,
                width: 1920, height: 1280, pixel_width: 3840, pixel_height: 2560 },
            DisplayInfo { id: 2, uuid: "left".into(), primary: false, x: -1920.0, y: 61.0,
                width: 1920, height: 1080, pixel_width: 1920, pixel_height: 1080 },
        ]
    }

    #[test]
    fn layout_preserves_negative_origins_mixed_density_and_letterboxing() {
        let layout = DesktopLayout::new(displays(), &DisplayTarget::All, 3840, 2160).unwrap();
        assert_eq!(layout.native_size, (7680, 2560));
        assert_eq!(layout.areas[0].rect, Rect { x: 1920, y: 440, width: 1920, height: 1280 });
        assert_eq!(layout.areas[1].rect, Rect { x: 0, y: 501, width: 1920, height: 1080 });
        let single = DesktopLayout::new(displays(), &DisplayTarget::Display { uuid: "left".into() }, 0, 0).unwrap();
        assert_eq!((single.width, single.height), (1920, 1080));
        assert_eq!(single.areas[0].display.x, -1920.0);
        let unplugged = DesktopLayout::new(vec![displays().remove(0)], &single.target, 1920, 1080).unwrap();
        assert_eq!(unplugged.target, DisplayTarget::Primary);
    }

    #[test]
    fn composition_keeps_an_idle_screen_and_places_new_pixels_in_the_correct_tile() {
        let available = vec![
            DisplayInfo { id: 1, uuid: "1".into(), primary: true, x: 0.0, y: 0.0, width: 2, height: 2, pixel_width: 2, pixel_height: 2 },
            DisplayInfo { id: 2, uuid: "2".into(), primary: false, x: -2.0, y: 1.0, width: 2, height: 1, pixel_width: 2, pixel_height: 1 },
        ];
        let layout = DesktopLayout::new(available, &DisplayTarget::All, 4, 2).unwrap();
        let mut cap = DesktopCapturer { layout, streams: vec![], frames: vec![None, None], canvas: CompositeCanvas::default(), geometry: vec![],
            config: CaptureConfig { width: 4, height: 2, frame_rate: 30, pixel_format: CapturePixelFormat::Bgra, show_cursor: false },
            excluded_window_ids: Vec::new(), next_composite_at: tokio::time::Instant::now() };
        let frame = |height, value| CapturedFrame { width: 2, height, stride: 12, timestamp_us: 1,
            data: FrameData::Raw(vec![value; 12 * height as usize].into()), dirty_rects: vec![] };
        cap.record(0, frame(2, 10), true);
        assert!(cap.compose().is_none());
        cap.record(1, frame(1, 20), true);
        let CaptureEvent::Frame(first) = cap.compose().unwrap() else { panic!() };
        assert_eq!(&first.data.as_bgra_bytes().unwrap()[0..16], &[0,0,0,0,0,0,0,0,10,10,10,10,10,10,10,10]);
        cap.record(0, frame(2, 30), true);
        let CaptureEvent::Frame(second) = cap.compose().unwrap() else { panic!() };
        assert_eq!(&second.data.as_bgra_bytes().unwrap()[16..32], &[20,20,20,20,20,20,20,20,30,30,30,30,30,30,30,30]);
        assert_eq!(second.dirty_rects, [Rect { x: 2, y: 0, width: 2, height: 2 }]);
        let original = first.data.as_bgra_bytes().unwrap().as_ptr();
        drop(first);
        let mut left = frame(1, 20);
        left.data = FrameData::Raw(vec![20,20,20,20,40,40,40,40,0,0,0,0].into());
        left.dirty_rects.push(Rect { x: 1, y: 0, width: 1, height: 1 });
        cap.record(1, left, true);
        let CaptureEvent::Frame(third) = cap.compose().unwrap() else { panic!() };
        let pixels = third.data.as_bgra_bytes().unwrap();
        assert_eq!(pixels.as_ptr(), original, "reuse the released canvas");
        assert_eq!(third.dirty_rects, [Rect { x: 1, y: 1, width: 1, height: 1 }]);
        assert_eq!(&pixels[16..32], &[20,20,20,20,40,40,40,40,30,30,30,30,30,30,30,30]);
        // Both buffers are still in use when the next full refresh arrives.
        cap.record(0, frame(2, 50), true);
        cap.record(1, frame(1, 60), true);
        let CaptureEvent::Frame(full) = cap.compose().unwrap() else { panic!() };
        assert!(full.dirty_rects.is_empty());
        assert_eq!(&full.data.as_bgra_bytes().unwrap()[20..24], &[60; 4]);
        assert_eq!(&second.data.as_bgra_bytes().unwrap()[20..24], &[20; 4]);
        assert_eq!(&pixels[20..24], &[40; 4]);
    }
}
